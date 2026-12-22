//! Plugin glyphs shared by composer pills, tabs and menu rows.
#[path = "provider_icons.rs"]
mod provider_icons;
use provider_icons::{builtin_provider_icon_svg, provider_icon_svg};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use paseo_plugin_ui::PluginIcon;
use rune::{Color, El, Image, el, icon};

use crate::{icons, state::State};

#[derive(Hash, PartialEq, Eq)]
struct Key {
    svg: u64,
    size: u32,
    color: String,
    scale: u32,
}

// ImageCache holds weak references. Keep the handles (including failed decodes)
// while visible, releasing stale theme and scale variants after a frame.
#[derive(Default)]
pub(crate) struct GlyphCache {
    snapshots: RefCell<HashMap<String, HashMap<String, String>>>,
    scale: Cell<f32>,
    images: RefCell<HashMap<Key, (Image, bool)>>,
    /// `Image` data URIs by hash; `None` for a source that is not one.
    sources: RefCell<HashMap<u64, (Option<Image>, bool)>>,
}

pub(crate) fn snapshot_icons<M>(
    entries: &[paseo_protocol::ProviderSnapshotEntry<M>],
) -> HashMap<String, String> {
    entries
        .iter()
        .filter_map(|entry| {
            let svg = entry.icon_svg.as_ref()?;
            paseo_plugin_ui::validate_icon_svg(svg).then(|| (entry.provider.clone(), svg.clone()))
        })
        .collect()
}

// All panel surfaces share the same tree renderer, including timeline and settings.
// Scope its image handles to this window's synchronous view pass.
struct Frame {
    glyphs: Rc<GlyphCache>,
    images: Rc<rune::ImageCache>,
}

thread_local! {
    static FRAME: RefCell<Option<Frame>> = const { RefCell::new(None) };
}

pub(crate) fn with_frame(state: &State, draw: impl FnOnce() -> El) -> El {
    let previous = FRAME.replace(Some(Frame {
        glyphs: state.plugin_icons.clone(),
        images: state.compose.image_cache.clone(),
    }));
    let result = draw();
    FRAME.set(previous);
    result
}

fn provider_svg<'a>(
    provider: &str,
    snapshot: Option<&'a HashMap<String, String>>,
) -> Option<&'a str> {
    builtin_provider_icon_svg(provider)
        .or_else(|| snapshot?.get(provider).map(String::as_str))
        .or_else(|| provider_icon_svg(provider))
}

fn resolve_provider(provider: &str, host: Option<&str>, size: f32, ink: Color) -> Glyph {
    FRAME.with_borrow(|frame| {
        if let Some(frame) = frame {
            let snapshots = frame.glyphs.snapshots.borrow();
            let snapshot = host.and_then(|id| snapshots.get(id));
            if let Some(svg) = provider_svg(provider, snapshot) {
                let image = frame.glyphs.image(&frame.images, svg, size, ink);
                if image.is_ready() && image.error().is_none() {
                    return Glyph::Raster(image);
                }
            }
        }
        Glyph::Symbol(&icons::BOT)
    })
}

fn agent_provider_svg<'a>(
    provider: &str,
    snapshot: Option<&'a HashMap<String, String>>,
) -> Option<&'a str> {
    provider_svg(provider, snapshot).or_else(|| {
        let id = provider_icons::agent_provider_id(provider);
        (id != provider)
            .then(|| provider_svg(id, snapshot))
            .flatten()
    })
}

fn resolve_agent_provider(
    provider: &str,
    host: Option<&str>,
    size: f32,
    ink: Color,
) -> Option<Glyph> {
    FRAME.with_borrow(|frame| {
        let frame = frame.as_ref()?;
        let snapshots = frame.glyphs.snapshots.borrow();
        let snapshot = host.and_then(|id| snapshots.get(id));
        let svg = agent_provider_svg(provider, snapshot)?;
        let image = frame.glyphs.image(&frame.images, svg, size, ink);
        (image.is_ready() && image.error().is_none()).then_some(Glyph::Raster(image))
    })
}

/// The decoded picture of an `Image` whose source is a data URI. Remote sources are not fetched.
pub(crate) fn source_image(uri: &str) -> Option<Image> {
    FRAME.with_borrow(|frame| {
        let frame = frame.as_ref()?;
        let image = frame.glyphs.source(&frame.images, uri)?;
        (image.is_ready() && image.error().is_none()).then_some(image)
    })
}

impl GlyphCache {
    pub(crate) fn replace_snapshot(&self, host: &str, icons: HashMap<String, String>) {
        self.snapshots.borrow_mut().insert(host.to_owned(), icons);
    }

    pub(crate) fn begin_frame(&self, scale: f32) {
        self.scale.set(scale);
        self.images
            .borrow_mut()
            .retain(|_, (_, used)| std::mem::take(used));
        self.sources
            .borrow_mut()
            .retain(|_, (_, used)| std::mem::take(used));
    }

    fn source(&self, cache: &rune::ImageCache, uri: &str) -> Option<Image> {
        let mut hash = DefaultHasher::new();
        uri.hash(&mut hash);
        let mut sources = self.sources.borrow_mut();
        let (image, used) = sources.entry(hash.finish()).or_insert_with(|| {
            let bytes = crate::timeline_images::data_payload(uri)
                .and_then(|data| STANDARD.decode(data).ok());
            (bytes.map(|bytes| cache.load(bytes)), true)
        });
        *used = true;
        image.clone()
    }

    fn image(&self, cache: &rune::ImageCache, svg: &str, size: f32, ink: Color) -> Image {
        let scale = self.scale.get();
        let mut hash = DefaultHasher::new();
        svg.hash(&mut hash);
        let key = Key {
            svg: hash.finish(),
            size: size.to_bits(),
            color: ink.hex(),
            scale: scale.to_bits(),
        };
        let mut images = self.images.borrow_mut();
        let (image, used) = images.entry(key).or_insert_with_key(|key| {
            let bytes = painted_svg(svg, &key.color).into_bytes();
            (cache.svg(bytes, size, scale), true)
        });
        *used = true;
        image.clone()
    }
}

// Headless snapshots can capture the first frame before the image worker finishes.
pub(crate) fn prepare_scene_icons(
    glyphs: &GlyphCache,
    cache: &rune::ImageCache,
    providers: &[&str],
) {
    glyphs.begin_frame(1.);
    for svg in providers.iter().filter_map(|id| provider_icon_svg(id)) {
        glyphs
            .image(cache, svg, 32., crate::theme::theme(true).foreground)
            .wait()
            .expect("provider scene SVG");
    }
}

fn painted_svg(svg: &str, color: &str) -> String {
    let mut painted = svg.replace("currentColor", color);
    // Plugin fragments such as local-plugin's counter omit the standalone namespace.
    if let Some(start) = painted.find("<svg")
        && !painted[start..]
            .split('>')
            .next()
            .unwrap_or_default()
            .contains("xmlns=")
    {
        painted.insert_str(start + 4, r#" xmlns="http://www.w3.org/2000/svg""#);
    }
    painted
}

enum Glyph {
    Symbol(&'static rune::Icon),
    Raster(Image),
}

fn resolve(state: &State, source: Option<&PluginIcon>, size: f32, ink: Color) -> Glyph {
    match source {
        Some(PluginIcon::Named(name)) => Glyph::Symbol(icons::named(name)),
        Some(PluginIcon::InlineSvg(svg)) => {
            let image = state
                .plugin_icons
                .image(&state.compose.image_cache, svg, size, ink);
            if image.is_ready() && image.error().is_none() {
                Glyph::Raster(image)
            } else {
                Glyph::Symbol(&icons::BLOCKS)
            }
        }
        None => Glyph::Symbol(&icons::BLOCKS),
    }
}

pub(crate) fn glyph(state: &State, source: Option<&PluginIcon>, size: f32, ink: Color) -> El {
    glyph_with_fallback(state, source, size, ink, &icons::BLOCKS)
}

pub(crate) fn glyph_with_fallback(
    state: &State,
    source: Option<&PluginIcon>,
    size: f32,
    ink: Color,
    fallback: &'static rune::Icon,
) -> El {
    match resolve(state, source, size, ink) {
        Glyph::Symbol(symbol)
            if symbol.name == icons::BLOCKS.name
                && !matches!(source, Some(PluginIcon::Named(_))) =>
        {
            icon(fallback, size).color(ink)
        }
        Glyph::Symbol(symbol) => icon(symbol, size).color(ink),
        Glyph::Raster(image) => el().size(size, size).pixels(image.pixels()),
    }
}

pub(crate) fn provider_glyph(provider: &str, host: Option<&str>, size: f32, ink: Color) -> El {
    match resolve_provider(provider, host, size, ink) {
        Glyph::Symbol(symbol) => icon(symbol, size).color(ink),
        Glyph::Raster(image) => el()
            .size(size, size)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
    }
}

/// A provider glyph for agent views, resolving display labels such as "Claude Code"
/// and "Kimi Code CLI" to their public provider ID before drawing the SVG logo.
pub(crate) fn agent_provider_glyph(
    provider: &str,
    host: Option<&str>,
    size: f32,
    ink: Color,
) -> El {
    agent_provider_glyph_or(provider, host, size, ink, &icons::BOT)
}

/// An agent provider glyph with a caller-chosen fallback when the provider has no
/// usable SVG (or its raster is not ready yet).
pub(crate) fn agent_provider_glyph_or(
    provider: &str,
    host: Option<&str>,
    size: f32,
    ink: Color,
    fallback: &'static rune::Icon,
) -> El {
    match resolve_agent_provider(provider, host, size, ink) {
        Some(Glyph::Raster(image)) => el()
            .size(size, size)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
        _ => icon(fallback, size).color(ink),
    }
}

/// The stable key fragment for an agent provider glyph.
pub(crate) fn agent_provider_key(provider: &str) -> &str {
    provider_icons::agent_provider_id(provider)
}

/// Whether a bundled SVG exists for a provider or usage source name.
pub(crate) fn has_agent_provider_icon(provider: &str) -> bool {
    provider_icons::provider_icon_svg(provider_icons::agent_provider_id(provider)).is_some()
}

#[cfg(test)]
pub(crate) fn counter_icon() -> PluginIcon {
    let source = include_str!(
        "../../../tests/fixtures/upstream/plugin-examples/local-plugin/client/icons.ts"
    );
    let svg = source
        .split('`')
        .find(|part| part.starts_with("<svg"))
        .unwrap();
    PluginIcon::InlineSvg(svg.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_svg_falls_back_after_decode() {
        let state = State::default();
        state.plugin_icons.begin_frame(1.);
        let svg = "<svg><";
        let image = state
            .plugin_icons
            .image(&state.compose.image_cache, svg, 14., Color::WHITE);
        assert!(image.wait().is_err());
        let source = PluginIcon::InlineSvg(svg.into());
        let Glyph::Symbol(symbol) = resolve(&state, Some(&source), 14., Color::WHITE) else {
            panic!("invalid raster")
        };
        assert_eq!(symbol.name, icons::BLOCKS.name);
    }

    #[test]
    fn source_images_decode_data_uris_only() {
        let state = State::default();
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        state.plugin_icons.begin_frame(1.);
        let cache = &state.compose.image_cache;
        let image = state.plugin_icons.source(cache, png).unwrap();
        assert_eq!(image.wait(), Ok([1, 1]));
        for other in ["https://example.com/a.png", "data:image/png;base64,?"] {
            assert!(state.plugin_icons.source(cache, other).is_none());
        }
        let shown = std::cell::Cell::new(false);
        let _ = with_frame(&state, || {
            shown.set(source_image(png).is_some());
            el()
        });
        assert!(shown.get());
        // Unused for a whole frame, so the second one releases it.
        state.plugin_icons.begin_frame(1.);
        state.plugin_icons.begin_frame(1.);
        assert!(state.plugin_icons.sources.borrow().is_empty());
    }

    #[test]
    fn provider_icon_precedence() {
        let snapshot = HashMap::from([
            ("claude".into(), "custom".into()),
            ("cursor".into(), "custom".into()),
        ]);
        assert_eq!(
            provider_svg("claude", Some(&snapshot)),
            builtin_provider_icon_svg("claude")
        );
        assert_eq!(provider_svg("cursor", Some(&snapshot)), Some("custom"));
        assert_eq!(provider_svg("cursor", None), provider_icon_svg("cursor"));
        assert_eq!(provider_svg("Cursor", Some(&snapshot)), None);
    }

    #[test]
    fn agent_provider_svg_resolves_labels_and_aliases() {
        assert_eq!(
            agent_provider_svg("Claude Code", None),
            provider_icon_svg("claude")
        );
        assert_eq!(
            agent_provider_svg("Kimi Code CLI", None),
            provider_icon_svg("kimi")
        );
        assert_eq!(
            agent_provider_svg("Codex", None),
            provider_icon_svg("codex")
        );
        assert_eq!(agent_provider_svg("unknown-provider", None), None);
        assert_eq!(agent_provider_key("Claude Code"), "claude");
        assert_eq!(agent_provider_key("Kimi Code CLI"), "kimi");
        for provider in ["claude", "codex", "kimi", "fireworks-nexus-pro"] {
            assert!(has_agent_provider_icon(provider), "{provider}");
        }
        assert!(!has_agent_provider_icon("acme"));
        let snapshot = HashMap::from([("custom".into(), "custom-svg".into())]);
        assert_eq!(
            agent_provider_svg("custom", Some(&snapshot)),
            Some("custom-svg")
        );
    }

    #[test]
    fn provider_icon_snapshot_is_validated_and_host_scoped() {
        let state = State::default();
        state.plugin_icons.begin_frame(1.);
        let svg = r#"<svg viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;
        let entries: Vec<paseo_protocol::ProviderSnapshotEntry> =
            serde_json::from_value(serde_json::json!([
                {"provider":"custom","status":"ready","iconSvg":svg},
                {"provider":"unsafe","status":"ready","iconSvg":"<svg><script/></svg>"}
            ]))
            .unwrap();
        let icons = snapshot_icons(&entries);
        assert_eq!(icons.len(), 1);
        state.plugin_icons.replace_snapshot("a", icons);
        state
            .plugin_icons
            .image(&state.compose.image_cache, svg, 24., Color::WHITE)
            .wait()
            .unwrap();
        with_frame(&state, || {
            let resolve = |host| resolve_provider("custom", Some(host), 24., Color::WHITE);
            assert!(matches!(resolve("a"), Glyph::Raster(_)));
            let Glyph::Symbol(symbol) = resolve("b") else {
                panic!("unexpected cross-host icon")
            };
            assert_eq!(symbol.name, icons::BOT.name);
            state.plugin_icons.replace_snapshot("a", HashMap::new());
            assert!(matches!(resolve("a"), Glyph::Symbol(_)));
            el()
        });
    }

    #[test]
    fn bundled_plugin_icon_names() {
        assert_eq!(icons::named("BookOpen").name, icons::BOOK_OPEN.name);
        for symbol in [
            &icons::EXTERNAL_LINK,
            &icons::DISCORD,
            &icons::GITHUB,
            &icons::KEYBOARD,
            &icons::GIFT,
            &icons::ACTIVITY,
            &icons::FILE_PLUS,
            &icons::EYE_OFF,
            &icons::TRASH_2,
            &icons::CODE,
            &icons::HAMMER,
            &icons::FLASK_CONICAL,
            &icons::TEST_TUBE,
            &icons::MICROSCOPE,
            &icons::FEATHER,
            &icons::BOOK_OPEN,
            &icons::ROCKET,
            &icons::PACKAGE,
            &icons::BOXES,
            &icons::DATABASE,
            &icons::CPU,
            &icons::CLOUD,
            &icons::LAYERS,
            &icons::COMPASS,
        ] {
            let name = symbol.name.trim_start_matches("lucide-");
            assert_eq!(icons::named(name).name, symbol.name);
        }
    }

    #[test]
    fn named_icons() {
        for name in ["rotate-ccw-clock", "RotateCcwClock"] {
            assert_eq!(icons::named(name).name, icons::ROTATE_CCW_CLOCK.name);
        }
    }

    #[test]
    fn unknown_name_uses_plug_and_preserves_blocks() {
        let state = State::default();
        for (name, expected) in [("missing", &icons::PLUG), ("Blocks", &icons::BLOCKS)] {
            let source = PluginIcon::Named(name.into());
            let Glyph::Symbol(symbol) = resolve(&state, Some(&source), 14., Color::WHITE) else {
                panic!("expected a symbol for {name}")
            };
            assert_eq!(symbol.name, expected.name);
        }
    }

    #[test]
    fn counter_uses_foreground_and_device_scale() {
        let PluginIcon::InlineSvg(svg) = counter_icon() else {
            unreachable!()
        };
        let painted = painted_svg(&svg, "#123456");
        assert!(painted.contains("stroke=\"#123456\""));
        assert!(!painted.contains("currentColor"));
        let state = State::default();
        state.plugin_icons.begin_frame(2.0);
        let image = state
            .plugin_icons
            .image(&state.compose.image_cache, &svg, 14., Color::WHITE);
        assert_eq!(image.wait().unwrap(), [28, 28]);
    }
}
