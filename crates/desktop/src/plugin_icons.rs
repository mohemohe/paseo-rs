//! Plugin glyphs shared by composer pills, tabs and menu rows.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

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
    scale: Cell<f32>,
    images: RefCell<HashMap<Key, (Image, bool)>>,
}

impl GlyphCache {
    pub(crate) fn begin_frame(&self, scale: f32) {
        self.scale.set(scale);
        self.images
            .borrow_mut()
            .retain(|_, (_, used)| std::mem::take(used));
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
    match resolve(state, source, size, ink) {
        Glyph::Symbol(symbol) => icon(symbol, size).color(ink),
        Glyph::Raster(image) => el().size(size, size).pixels(image.pixels()),
    }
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
    fn named_icons() {
        for name in ["rotate-ccw-clock", "RotateCcwClock"] {
            assert_eq!(icons::named(name).name, icons::ROTATE_CCW_CLOCK.name);
        }
        assert_eq!(icons::named("missing").name, icons::BLOCKS.name);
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
