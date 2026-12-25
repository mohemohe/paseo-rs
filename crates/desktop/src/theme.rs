//! Paseo's design tokens for the native shell.
//!
//! The colours are upstream Paseo's two default themes (v0.20.3,
//! `packages/app/src/styles/theme.ts`): the light theme and the default dark "paseo" theme. The
//! hover and selected fills upstream derives at run time (`styles/derive-colors.ts`: a WCAG
//! contrast step from the surface toward the foreground) are precomputed here with the same
//! steps. The view picks the palette with `Cx::system_dark()`, as upstream follows the system
//! appearance by default.
//!
//! The metrics and the type scale are upstream's too (`FONT_SIZE`, `ICON_SIZE`,
//! `constants/layout.ts`, `components/ui/control-geometry.ts`).

use std::cell::{Cell, RefCell};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::preferences::{AppSettings, SyntaxThemeId};
use rune::Color;
use rune::color::hex;
use rune_kit::syntax::Syntax;
use rune_kit::{Kit, MarkdownStyle, PaletteSeed, TextAreaMetrics};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Appearance {
    pub ui_base_font_size: f32,
    pub content_font_size: f32,
    pub code_font_size: f32,
    pub content_max_width: Option<f32>,
    pub syntax_theme: SyntaxThemeId,
    /// Another theme, in place of the two default ones.
    pub palette: Option<Palette>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self::from_settings(&AppSettings::default())
    }
}

impl Appearance {
    pub fn from_settings(settings: &AppSettings) -> Self {
        Self {
            ui_base_font_size: settings.ui_base_font_size,
            content_font_size: settings.content_font_size,
            code_font_size: settings.code_font_size,
            content_max_width: settings.content_width.max_width(),
            syntax_theme: settings.syntax_theme,
            palette: settings.palette,
        }
    }

    fn revision(self) -> u64 {
        let mut hash = DefaultHasher::new();
        self.ui_base_font_size.to_bits().hash(&mut hash);
        self.content_font_size.to_bits().hash(&mut hash);
        self.code_font_size.to_bits().hash(&mut hash);
        self.content_max_width.map(f32::to_bits).hash(&mut hash);
        (self.syntax_theme as u8).hash(&mut hash);
        self.palette.hash(&mut hash);
        hash.finish()
    }
}

/// A palette built at run time, which is the same one only while it is the same place in memory.
#[derive(Clone, Copy, Debug)]
pub struct Palette(pub(crate) &'static Theme);

impl PartialEq for Palette {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for Palette {}

impl Hash for Palette {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(self.0, state);
    }
}

impl std::ops::Deref for Palette {
    type Target = Theme;

    fn deref(&self) -> &Theme {
        self.0
    }
}

thread_local! {
    static CURRENT: Cell<(Appearance, u64)> = {
        let a = Appearance::default();
        Cell::new((a, a.revision()))
    };
}

pub fn install_appearance(appearance: Appearance) {
    CURRENT.set((appearance, appearance.revision()));
}

pub fn appearance() -> Appearance {
    CURRENT.get().0
}

pub fn appearance_revision() -> u64 {
    CURRENT.get().1
}

/// Snapshot the UI thread's appearance for the plugin supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PluginTheme {
    dark: bool,
    palette: Option<Palette>,
    base: u32,
    content: u32,
    code: u32,
}

impl Default for PluginTheme {
    fn default() -> Self {
        Self::new(true, Appearance::default())
    }
}

impl PluginTheme {
    pub(crate) fn new(dark: bool, a: Appearance) -> Self {
        Self {
            dark,
            palette: a.palette,
            base: a.ui_base_font_size.round() as u32,
            content: a.content_font_size.round() as u32,
            code: a.code_font_size.round() as u32,
        }
    }

    pub(crate) fn panel_theme(self) -> paseo_plugin_ui::PanelTheme {
        let t = pick(self.palette, self.dark);
        let colors = [
            ("surface0", t.surface0),
            ("surface1", t.surface1),
            ("surface2", t.surface2),
            ("border", t.border),
            ("foreground", t.foreground),
            ("foregroundMuted", t.foreground_muted),
            ("accent", t.accent),
            ("accentForeground", t.accent_foreground),
            ("statusSuccess", t.status_success),
            ("statusWarning", t.status_warning),
            ("statusDanger", t.status_danger),
        ]
        .into_iter()
        .map(|(name, c)| (name.to_owned(), c.hex()))
        .collect();
        let scale = self.base as f32 / type_scale::BASE.size;
        let mut font_size = paseo_plugin_ui::PanelTheme::default().font_size;
        for (name, size) in &mut font_size {
            *size = match name.as_str() {
                "content" => self.content,
                "code" => self.code,
                _ => (*size as f32 * scale).round() as u32,
            };
        }
        paseo_plugin_ui::PanelTheme { colors, font_size }
    }
}

/// One appearance's colour tokens, named after upstream's semantic colours.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    /// The page: main pane, header and tab rail.
    pub surface0: Color,
    /// Raised fills on the page: composer, table rows, settings cards.
    pub surface1: Color,
    /// Inline code, code blocks, popovers, hovered framed controls.
    pub surface2: Color,
    /// User message bubbles, segmented thumbs.
    pub surface3: Color,
    pub surface4: Color,
    /// Rows and chips on the page while hovered.
    pub surface_hover: Color,
    /// Rows and chips on the page while selected (the active tab chip).
    pub surface_selected: Color,
    /// The left sidebar and the settings sidebar.
    pub surface_sidebar: Color,
    pub surface_sidebar_hover: Color,
    pub surface_sidebar_selected: Color,
    pub foreground: Color,
    pub foreground_muted: Color,
    pub foreground_extra_muted: Color,
    /// The tertiary text on a hovered and on a selected row of the sidebar.
    pub foreground_sidebar_hover: Color,
    pub foreground_sidebar_selected: Color,
    /// Rules: the sidebar edge, the header and tab rail bottoms, tables.
    pub border: Color,
    /// Framed controls: the composer, pills, split buttons.
    pub border_accent: Color,
    /// Upstream `borderFocus`, the focused composer's border.
    pub border_focus: Color,
    pub accent: Color,
    /// Links and file-path links.
    pub accent_bright: Color,
    pub accent_foreground: Color,
    pub destructive: Color,
    pub status_success: Color,
    pub status_danger: Color,
    pub status_warning: Color,
    pub status_merged: Color,
    /// Status badge fills: the status colour at 12 % (light) or 16 % (dark).
    pub status_success_tint: Color,
    pub status_danger_tint: Color,
    pub status_warning_tint: Color,
    /// The small solid status discs on sidebar rows.
    pub status_dot_success: Color,
    pub status_dot_danger: Color,
    pub status_dot_warning: Color,
    pub status_dot_running: Color,
    pub diff_addition: Color,
    pub diff_deletion: Color,
    /// Icon-button hover highlight.
    pub interaction_highlight: Color,
    /// The terminal's black and bright black.
    pub terminal_black: Color,
    pub terminal_bright_black: Color,
}

fn color(value: &str) -> Color {
    hex(value).unwrap_or_else(|| panic!("theme colour {value} is a valid hex colour"))
}

/// Upstream `BORDER_STEPS`: the contrast of the border, its accent and its focus on `surface0`.
pub(crate) const DARK_BORDERS: [f32; 3] = [1.09, 1.16, 1.36];
const LIGHT_BORDERS: [f32; 3] = [1.12, 1.2, 1.44];

/// Upstream `deriveBorderLadder`.
pub(crate) fn borders(surface0: Color, foreground: Color, steps: [f32; 3]) -> [Color; 3] {
    steps.map(|ratio| crate::plugin_themes::translucent(surface0, foreground, ratio))
}

fn build_light() -> Theme {
    let status_success = color("#3e704a");
    let status_danger = color("#9d433b");
    let status_warning = color("#7b5d39");
    let [border, border_accent, border_focus] =
        borders(color("#ffffff"), color("#1a1a1e"), LIGHT_BORDERS);
    Theme {
        dark: false,
        surface0: color("#ffffff"),
        surface1: color("#fafafa"),
        surface2: color("#f4f4f5"),
        surface3: color("#e4e4e7"),
        surface4: color("#d4d4d8"),
        surface_hover: color("#f3f3f3"),
        surface_selected: color("#e9e9e9"),
        surface_sidebar: color("#f4f4f5"),
        surface_sidebar_hover: color("#e5e5e6"),
        surface_sidebar_selected: color("#d4d4d5"),
        foreground: color("#1a1a1e"),
        foreground_muted: color("#71717a"),
        foreground_extra_muted: color("#a1a1aa"),
        foreground_sidebar_hover: color("#a1a1aa"),
        foreground_sidebar_selected: color("#a1a1aa"),
        border,
        border_accent,
        border_focus,
        accent: color("#20744A"),
        accent_bright: color("#239956"),
        accent_foreground: color("#ffffff"),
        destructive: color("#b04138"),
        status_success,
        status_danger,
        status_warning,
        status_merged: color("#7347af"),
        status_success_tint: status_success.alpha(0x1f as f32 / 255.0),
        status_danger_tint: status_danger.alpha(0x1f as f32 / 255.0),
        status_warning_tint: status_warning.alpha(0x1f as f32 / 255.0),
        status_dot_success: color("#299f51"),
        status_dot_danger: color("#f12e2f"),
        status_dot_warning: color("#b37824"),
        status_dot_running: color("#268ae0"),
        diff_addition: color("#15803d"),
        diff_deletion: color("#b91c1c"),
        interaction_highlight: Color::BLACK.alpha(0.06),
        terminal_black: color("#1a1a1e"),
        terminal_bright_black: color("#3f3f46"),
    }
}

fn build_dark() -> Theme {
    let status_success = color("#6cb17b");
    let status_danger = color("#d8847b");
    let status_warning = color("#c09664");
    let [border, border_accent, border_focus] =
        borders(color("#181B1A"), color("#fafafa"), DARK_BORDERS);
    Theme {
        dark: true,
        surface0: color("#181B1A"),
        surface1: color("#1E2120"),
        surface2: color("#272A29"),
        surface3: color("#434645"),
        surface4: color("#595B5B"),
        surface_hover: color("#222423"),
        surface_selected: color("#2b2d2c"),
        surface_sidebar: color("#141716"),
        surface_sidebar_hover: color("#1f2120"),
        surface_sidebar_selected: color("#282a29"),
        foreground: color("#fafafa"),
        foreground_muted: color("#A1A5A4"),
        foreground_extra_muted: color("#717574"),
        foreground_sidebar_hover: color("#717574"),
        foreground_sidebar_selected: color("#717574"),
        border,
        border_accent,
        border_focus,
        accent: color("#20744A"),
        accent_bright: color("#7ccba0"),
        accent_foreground: color("#ffffff"),
        destructive: color("#c64f43"),
        status_success,
        status_danger,
        status_warning,
        status_merged: color("#a890d5"),
        status_success_tint: status_success.alpha(0x29 as f32 / 255.0),
        status_danger_tint: status_danger.alpha(0x29 as f32 / 255.0),
        status_warning_tint: status_warning.alpha(0x29 as f32 / 255.0),
        status_dot_success: color("#35c264"),
        status_dot_danger: color("#f7796d"),
        status_dot_warning: color("#db932e"),
        status_dot_running: color("#5caaf6"),
        diff_addition: color("#4ade80"),
        diff_deletion: color("#ef4444"),
        interaction_highlight: Color::WHITE.alpha(0.08),
        terminal_black: color("#141716"),
        terminal_bright_black: color("#434645"),
    }
}

/// The palette to draw with: the chosen theme's, else the default one for `dark`.
pub fn theme(dark: bool) -> &'static Theme {
    pick(appearance().palette, dark)
}

pub(crate) fn pick(palette: Option<Palette>, dark: bool) -> &'static Theme {
    match palette {
        Some(Palette(theme)) if theme.dark == dark => theme,
        _ => built_in(dark),
    }
}

pub(crate) fn built_in(dark: bool) -> &'static Theme {
    static LIGHT: OnceLock<Theme> = OnceLock::new();
    static DARK: OnceLock<Theme> = OnceLock::new();
    if dark {
        DARK.get_or_init(build_dark)
    } else {
        LIGHT.get_or_init(build_light)
    }
}

// Keep only the latest revision per palette and kit on this render thread.
fn cached_kit(dark: bool, composer: bool) -> Rc<Kit> {
    type Slot = Option<(u64, Rc<Kit>)>;
    thread_local! {
        static KITS: RefCell<[[Slot; 2]; 2]> = RefCell::default();
    }
    let revision = appearance_revision();
    KITS.with_borrow_mut(|kits| {
        let slot = &mut kits[composer as usize][dark as usize];
        if let Some((previous, kit)) = slot
            && *previous == revision
        {
            return kit.clone();
        }
        let t = theme(dark);
        let kit = Rc::new(if composer {
            build_composer_kit(t)
        } else {
            build_kit(t)
        });
        *slot = Some((revision, kit.clone()));
        kit
    })
}

pub fn kit(dark: bool) -> Rc<Kit> {
    cached_kit(dark, false)
}

pub fn composer_kit(dark: bool) -> Rc<Kit> {
    cached_kit(dark, true)
}

fn build_composer_kit(t: &Theme) -> Kit {
    let mut kit = build_kit(t);
    kit.metrics.text_area = Some(TextAreaMetrics {
        style: type_scale::content(),
        padding: 0.0,
    });
    kit
}

fn build_kit(t: &Theme) -> Kit {
    let mut kit = Kit::from_palette(PaletteSeed {
        bg: t.surface0,
        fg: t.foreground,
        accent: t.accent,
    });
    let c = &mut kit.c;
    c.page = t.surface0;
    c.bg_base = t.surface0;
    c.bg_deep = t.surface_sidebar;
    // Upstream's popovers and menus sit on surface0 (light) or surface2 (dark).
    c.layer_01 = if t.dark { t.surface2 } else { t.surface0 };
    c.layer_02 = t.surface2;
    c.layer_03 = t.surface3;
    c.layer_04 = t.surface4;
    c.text_base = t.foreground;
    c.text_muted = t.foreground_muted;
    c.text_faint = t.foreground_extra_muted;
    c.text_strong = t.foreground;
    c.icon_base = t.foreground_muted;
    c.icon_muted = t.foreground_muted;
    c.icon_faint = t.foreground_extra_muted;
    c.border_muted = t.border;
    c.border_base = t.border_accent;
    c.border_weak = t.border;
    c.bg_accent = t.accent;
    c.text_accent = t.accent_bright;
    c.hover = t.interaction_highlight;
    c.success.fg = t.status_success;
    c.danger.fg = t.status_danger;
    c.warning.fg = t.status_warning;
    let ty = &mut kit.ty;
    ty.ui_compact = type_scale::base();
    // Keep the kit's fractional line heights (e.g. 19.5 pt) at the default scale.
    let scale = appearance().ui_base_font_size / type_scale::BASE.size;
    for style in [
        &mut ty.ui,
        &mut ty.ui_medium,
        &mut ty.small,
        &mut ty.small_medium,
        &mut ty.body,
        &mut ty.body_medium,
        &mut ty.text_small,
        &mut ty.text_small_medium,
        &mut ty.text_xsmall,
        &mut ty.text_xsmall_medium,
        &mut ty.mono,
    ] {
        style.size *= scale;
        style.line_height *= scale;
    }
    kit
}

/// Map the roles from packages/highlight/src/{themes,colors}.ts to Rune's Markdown tokens.
/// Dracula uses its single dark palette in both modes.
fn syntax_palette(id: SyntaxThemeId, dark: bool) -> [(Syntax, &'static str); 17] {
    use SyntaxThemeId::*;

    #[rustfmt::skip]
    let [base, keyword, comment, string, number, function, ty, attribute, operator, inserted, deleted] = match (id, dark) {
        (Github, false)     => ["#24292f", "#cf222e", "#6e7781", "#0a3069", "#0550ae", "#8250df", "#cf222e", "#0550ae", "#0550ae", "#1a7f37", "#cf222e"],
        (Github, true)      => ["#c9d1d9", "#ff7b72", "#8b949e", "#a5d6ff", "#79c0ff", "#d2a8ff", "#ff7b72", "#79c0ff", "#79c0ff", "#3fb950", "#f85149"],
        (Catppuccin, false) => ["#4c4f69", "#8839ef", "#8c8fa1", "#40a02b", "#fe640b", "#1e66f5", "#df8e1d", "#df8e1d", "#04a5e5", "#348921", "#d20f39"],
        (Catppuccin, true)  => ["#cdd6f4", "#cba6f7", "#9399b2", "#a6e3a1", "#fab387", "#89b4fa", "#f9e2af", "#f9e2af", "#89dceb", "#a6e3a1", "#e78284"],
        (Dracula, _)        => ["#f8f8f2", "#ff79c6", "#6272a4", "#f1fa8c", "#bd93f9", "#50fa7b", "#8be9fd", "#50fa7b", "#ff79c6", "#50fa7b", "#ff5555"],
        (TokyoNight, false) => ["#3760bf", "#9854f1", "#848cb5", "#587539", "#b15c00", "#2e7de9", "#007197", "#8c6c3e", "#006a83", "#4a6b2b", "#d91c54"],
        (TokyoNight, true)  => ["#c0caf5", "#bb9af7", "#565f89", "#9ece6a", "#ff9e64", "#7aa2f7", "#2ac3de", "#e0af68", "#89ddff", "#9ece6a", "#f7768e"],
        (One, false)        => ["#383a42", "#a626a4", "#a0a1a7", "#50a14f", "#986801", "#4078f2", "#c18401", "#986801", "#0184bc", "#348233", "#d63b2f"],
        (One, true)         => ["#abb2bf", "#c678dd", "#5c6370", "#98c379", "#d19a66", "#61afef", "#e5c07b", "#d19a66", "#56b6c2", "#98c379", "#e06c75"],
        (Nord, false)       => ["#2e3440", "#5e81ac", "#6b7280", "#4f6f3a", "#8f5e91", "#2e6f8e", "#3b7f87", "#8f5e91", "#5e81ac", "#4f6f3a", "#b54953"],
        (Nord, true)        => ["#d8dee9", "#81a1c1", "#616e88", "#a3be8c", "#b48ead", "#88c0d0", "#8fbcbb", "#8fbcbb", "#81a1c1", "#a3be8c", "#bf616a"],
        (Gruvbox, false)    => ["#3c3836", "#9d0006", "#928374", "#79740e", "#8f3f71", "#427b58", "#b57614", "#b57614", "#af3a03", "#79740e", "#9d0006"],
        (Gruvbox, true)     => ["#ebdbb2", "#fb4934", "#928374", "#b8bb26", "#d3869b", "#8ec07c", "#fabd2f", "#fabd2f", "#fe8019", "#b8bb26", "#fb4934"],
        (Solarized, false)  => ["#657b83", "#859900", "#93a1a1", "#2aa198", "#d33682", "#268bd2", "#b58900", "#b58900", "#859900", "#6c7c00", "#dc322f"],
        (Solarized, true)   => ["#839496", "#859900", "#586e75", "#2aa198", "#d33682", "#268bd2", "#b58900", "#b58900", "#859900", "#859900", "#dc322f"],
    };
    let heading = if id == Github { number } else { function };
    [
        (Syntax::Regex, string),
        (Syntax::Heading, heading),
        (Syntax::Link, string),
        (Syntax::Inserted, inserted),
        (Syntax::Deleted, deleted),
        (Syntax::Keyword, keyword),
        (Syntax::Comment, comment),
        (Syntax::String, string),
        (Syntax::Number, number),
        (Syntax::Property, attribute),
        (Syntax::Operator, operator),
        (Syntax::Attribute, attribute),
        (Syntax::Function, function),
        (Syntax::Type, ty),
        (Syntax::Variable, base),
        (Syntax::Punctuation, base),
        (Syntax::Parameter, base),
    ]
}

/// Background and unhighlighted text for code blocks with a dark background.
pub(crate) fn code_colors(t: &Theme, background: Color) -> (Color, Color) {
    match appearance().syntax_theme {
        SyntaxThemeId::Dracula => (color("#282a36"), color("#f8f8f2")),
        SyntaxThemeId::Nord if t.dark => (color("#2e3440"), color("#d8dee9")),
        _ => (background, t.foreground),
    }
}

fn syntax_theme_for(id: SyntaxThemeId, dark: bool, kit: &Kit) -> rune_kit::syntax::SyntaxTheme {
    let mut syntax = rune_kit::syntax::SyntaxTheme::from_kit(kit);
    for (kind, value) in syntax_palette(id, dark) {
        syntax = syntax.with(kind, color(value));
    }
    syntax
}

pub(crate) fn preview_syntax(t: &Theme, kit: &Kit) -> rune_kit::syntax::SyntaxTheme {
    syntax_theme_for(appearance().syntax_theme, t.dark, kit)
}

/// The `class` and `tag` diff token colours from upstream's syntax themes
/// (`packages/highlight/src/{colors,themes}.ts`): GitHub's hand-tuned values, and for the other
/// themes the role palette's `tag` alongside the existing `type` colour.
pub(crate) fn syntax_class_tag(id: SyntaxThemeId, dark: bool) -> (Color, Color) {
    use SyntaxThemeId::*;
    let tag = match (id, dark) {
        (Github, false) => "#116329",
        (Github, true) => "#7ee787",
        (Catppuccin, false) => "#8839ef",
        (Catppuccin, true) => "#cba6f7",
        (Dracula, _) => "#ff79c6",
        (TokyoNight, false) => "#f52a65",
        (TokyoNight, true) => "#f7768e",
        (One, false) => "#e45649",
        (One, true) => "#e06c75",
        (Nord, false) => "#5e81ac",
        (Nord, true) => "#81a1c1",
        (Gruvbox, false) => "#076678",
        (Gruvbox, true) => "#83a598",
        (Solarized, _) => "#268bd2",
    };
    let class = if id == Github {
        if dark { "#ffa657" } else { "#953800" }
    } else {
        syntax_palette(id, dark)
            .into_iter()
            .find(|(kind, _)| *kind == Syntax::Type)
            .map(|(_, value)| value)
            .expect("every syntax palette has a type colour")
    };
    (color(class), color(tag))
}

/// Upstream's assistant Markdown (`components/markdown/styles.ts` and the enriched-markdown web
/// CSS): 15/21 body, bold 24/21/18 headings, inline code on a `surface2` chip at 0.8em, code
/// blocks on `surface2` with 12 padding and radius 8, 20 pt list indents with 4 between items,
/// full-width tables with 1 pt rules and a `surface2` header, `accentBright` links, a 3 pt quote
/// bar, and the selected syntax colours.
pub fn markdown_style(t: &Theme, kit: &Kit) -> MarkdownStyle {
    use rune::TextStyle;

    let a = appearance();
    let scale = a.content_font_size / 15.0;
    let heading = |size: f32, line: f32| TextStyle::new(size * scale, 700.0).lh(line * scale);
    let (code_bg, code_fg) = code_colors(t, t.surface2);
    let syntax = syntax_palette(a.syntax_theme, t.dark);
    let mut style = MarkdownStyle::from_kit(kit)
        .text(t.foreground)
        // List markers take the text colour, as upstream's web markers do.
        .muted(t.foreground)
        .body_font(type_scale::content())
        .heading_font(1, heading(24.0, 31.0))
        .heading_font(2, heading(21.0, 27.0))
        .heading_font(3, heading(18.0, 23.0))
        .heading_font(4, heading(17.0, 21.0))
        .heading_color(t.foreground)
        .strong_weight(700.0)
        .strong_color(t.foreground)
        .link(t.accent_bright)
        .link_underline(Color::TRANSPARENT)
        .link_hover(t.accent_bright)
        .inline_code_bg(t.surface2)
        .inline_code_text(t.foreground)
        .inline_code_font(a.code_font_size / a.content_font_size, 400.0)
        .inline_code_pad(4.0)
        .code_block(code_bg, Color::TRANSPARENT)
        .code_block_padding(12.0, 12.0)
        .code_block_radius(8.0)
        .code_block_font(type_scale::code())
        .code_block_text(code_fg)
        .list(20.0, 4.0)
        .list_markers_outside(true)
        .list_nested_indent(20.0, 20.0)
        .diagram_surface(t.surface2, Color::TRANSPARENT, t.surface1)
        .diagram_min_scale(0.0)
        .quote(t.surface2, 3.0, 20.0, t.foreground.alpha(0.8))
        .rule(t.border)
        .table(t.border, t.surface2)
        .table_outline(Some(t.border))
        .table_column_rules(Some(t.border))
        .table_full_width(true)
        .table_cell_padding(12.0, 8.0)
        .table_header_text(t.foreground)
        .table_header_weight(700.0)
        .paragraph_margin(0.0, 16.0)
        .heading_margin(1, 0.0, 16.0)
        .heading_margin(2, 0.0, 16.0)
        .heading_margin(3, 0.0, 16.0)
        .list_margin(0.0, 16.0)
        .code_margin(0.0, 16.0)
        .quote_margin(0.0, 16.0)
        .rule_margin(16.0, 16.0)
        .table_margin(0.0, 16.0)
        .selection(if t.dark {
            Color::WHITE.alpha(0.2)
        } else {
            Color::BLACK.alpha(0.15)
        });
    if code_bg != t.surface2 {
        // Rune paints diff/patch rows separately from highlighted code tokens.
        let token = |role| color(syntax.iter().find(|(kind, _)| *kind == role).unwrap().1);
        let added = token(Syntax::Inserted);
        let removed = token(Syntax::Deleted);
        style = style
            .diff(added.alpha(0.1), removed.alpha(0.1))
            .diff_text(added, removed)
            .diff_hunk(code_fg);
    }
    for (kind, value) in syntax {
        style = style.syntax(kind, color(value));
    }
    style
}

/// Upstream notification rows (`message.tsx` notification styles): a 10 % tint of the level's
/// colour behind the row, and the colour itself for its icon; an error's icon takes the theme's
/// `destructive` (`destructiveColorMapping`).
pub fn notice_colors(t: &Theme, level: crate::timeline::NoticeLevel) -> (Color, Color) {
    use crate::timeline::NoticeLevel;
    match level {
        NoticeLevel::Info => {
            let ink = color("#93c5fd");
            (ink.alpha(0.1), ink)
        }
        NoticeLevel::Warning => {
            let ink = color("#f59e0b");
            (ink.alpha(0.1), ink)
        }
        NoticeLevel::Error => (color("#ef4444").alpha(0.1), t.destructive),
    }
}

/// Upstream's type scale (`FONT_SIZE`, theme.ts): UI copy is 14, chat content 15, code 12.
pub mod type_scale {
    use rune::TextStyle;

    /// 12: code, captions, secondary rows.
    pub const SM: TextStyle = TextStyle::new(12.0, 400.0).lh(16.0);
    pub const SM_MEDIUM: TextStyle = TextStyle::new(12.0, 500.0).lh(16.0);
    /// 14: navigation, controls, labels, the header title.
    pub const BASE: TextStyle = TextStyle::new(14.0, 400.0).lh(20.0);
    pub const BASE_MEDIUM: TextStyle = TextStyle::new(14.0, 500.0).lh(20.0);
    /// 14 / 300: the desktop header title (upstream `ScreenTitle`).
    pub const BASE_LIGHT: TextStyle = TextStyle::new(14.0, 300.0).lh(20.0);
    /// 13: stream metadata such as a turn's working time (`STREAM_METADATA_FONT_SIZE`).
    pub const META: TextStyle = TextStyle::new(13.0, 400.0).lh(18.0);
    /// 15 on 21: chat content.
    pub const CONTENT: TextStyle = TextStyle::new(15.0, 400.0).lh(21.0);
    pub const LG: TextStyle = TextStyle::new(16.0, 400.0).lh(22.0);
    pub const XL: TextStyle = TextStyle::new(18.0, 600.0).lh(24.0);
    /// 26 / 500: settings page titles.
    pub const PAGE_TITLE: TextStyle = TextStyle::new(26.0, 500.0).lh(32.0);
    /// 12 monospace: code, paths, ids.
    pub const CODE: TextStyle = TextStyle::new(12.0, 400.0).lh(17.0).mono();
    fn ui(mut style: TextStyle) -> TextStyle {
        let scale = super::appearance().ui_base_font_size / BASE.size;
        style.size = (style.size * scale).round();
        style.line_height = (style.line_height * scale).round();
        style
    }

    pub fn sm() -> TextStyle {
        ui(SM)
    }
    pub fn sm_medium() -> TextStyle {
        ui(SM_MEDIUM)
    }
    pub fn base() -> TextStyle {
        ui(BASE)
    }
    pub fn base_medium() -> TextStyle {
        ui(BASE_MEDIUM)
    }
    pub fn base_light() -> TextStyle {
        ui(BASE_LIGHT)
    }
    pub fn meta() -> TextStyle {
        ui(META)
    }
    pub fn lg() -> TextStyle {
        ui(LG)
    }
    pub fn xl() -> TextStyle {
        ui(XL)
    }
    pub fn page_title() -> TextStyle {
        ui(PAGE_TITLE)
    }

    pub fn content() -> TextStyle {
        let size = super::appearance().content_font_size;
        TextStyle {
            size,
            line_height: (size * 1.4).round(),
            ..CONTENT
        }
    }

    pub fn code() -> TextStyle {
        let size = super::appearance().code_font_size;
        TextStyle {
            size,
            line_height: (size * 1.4).round(),
            ..CODE
        }
    }
}

/// Upstream's shell metrics, in points.
pub mod metrics {
    /// The header bar and the tab rail (`HEADER_INNER_HEIGHT`).
    pub const HEADER_HEIGHT: f32 = 36.0;
    /// A tab chip (`CONTROL_HEIGHTS.sm`).
    pub const TAB_HEIGHT: f32 = 28.0;
    pub const TAB_MIN_WIDTH: f32 = 64.0;
    pub const TAB_MAX_WIDTH: f32 = 160.0;
    /// The default sidebar width (`DEFAULT_SIDEBAR_WIDTH`), its right rule included.
    pub const SIDEBAR_WIDTH: f32 = 320.0;
    /// Header icon buttons (`ICON_BUTTON_SIZES.large`).
    pub const HEADER_BUTTON: f32 = 26.0;
    /// Toolbar and sidebar footer buttons (`TOOLBAR_CONTROL_HEIGHT`).
    pub const TOOLBAR_BUTTON: f32 = 28.0;
    /// The chat column's maximum width (`DEFAULT_CONTENT_MAX_WIDTH`).
    pub const CONTENT_MAX_WIDTH: f32 = 820.0;

    pub fn content_max_width() -> Option<f32> {
        super::appearance().content_max_width
    }
    /// macOS: the close button's top-left, matching upstream's Electron window (x 16, and y 10
    /// after the renderer's -4 offset) for 14 pt traffic lights centred on the 36 pt band.
    pub const TRAFFIC_LIGHTS: (f32, f32) = (16.0, 11.0);
    /// The leading space upstream reserves for the traffic lights when nothing reports them
    /// (`DESKTOP_TRAFFIC_LIGHT_WIDTH`).
    pub const TRAFFIC_LIGHT_WIDTH: f32 = 78.0;
    /// The band upstream keeps clear under the traffic lights above a sidebar's first row
    /// (`DESKTOP_TRAFFIC_LIGHT_HEIGHT`).
    pub const TRAFFIC_LIGHT_HEIGHT: f32 = 45.0;

    /// Icon sizes (`ICON_SIZE`).
    pub const ICON_XS: f32 = 12.0;
    pub const ICON_SM: f32 = 14.0;
    pub const ICON_MD: f32 = 16.0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use type_scale::*;

    #[test]
    fn timeline_and_panel_theme_follow_appearance() {
        let appearance = Appearance {
            ui_base_font_size: 18.,
            content_font_size: 20.,
            code_font_size: 16.,
            ..Default::default()
        };
        for dark in [true, false] {
            let sdk = PluginTheme::new(dark, appearance).panel_theme();
            assert_eq!(sdk.colors.len(), 11);
            assert_eq!(sdk.colors["surface1"], theme(dark).surface1.hex());
            assert_eq!(sdk.colors["border"], theme(dark).border.hex());
            assert_eq!(
                sdk.colors["statusSuccess"],
                theme(dark).status_success.hex()
            );
            assert_eq!(
                [
                    "sm", "base", "lg", "xl", "2xl", "3xl", "4xl", "content", "code"
                ]
                .map(|key| sdk.font_size[key]),
                [15, 18, 21, 23, 26, 28, 33, 20, 16]
            );
        }
    }

    #[test]
    fn markdown_frames_follow_both_palettes() {
        let fingerprint = |style: &MarkdownStyle| {
            let mut hash = DefaultHasher::new();
            style.hash(&mut hash);
            hash.finish()
        };
        for dark in [false, true] {
            let t = theme(dark);
            let style = markdown_style(t, &kit(dark));
            let expected = style
                .clone()
                .quote(t.surface2, 3.0, 20.0, t.foreground.alpha(0.8))
                .diagram_surface(t.surface2, Color::TRANSPARENT, t.surface1)
                .table_header_fill(t.surface2)
                .inline_code_pad(4.0);
            assert_eq!(fingerprint(&style), fingerprint(&expected));
        }
    }

    #[test]
    fn default_styles_match_tokens() {
        install_appearance(Appearance::default());
        assert_eq!(
            metrics::content_max_width(),
            Some(metrics::CONTENT_MAX_WIDTH)
        );
        assert_eq!(sm(), SM);
        assert_eq!(sm_medium(), SM_MEDIUM);
        assert_eq!(base(), BASE);
        assert_eq!(base_medium(), BASE_MEDIUM);
        assert_eq!(base_light(), BASE_LIGHT);
        assert_eq!(meta(), META);
        assert_eq!(content(), CONTENT);
        assert_eq!(lg(), LG);
        assert_eq!(xl(), XL);
        assert_eq!(page_title(), PAGE_TITLE);
        assert_eq!(code(), CODE);
    }

    #[test]
    fn width_and_syntax_invalidate_the_render_cache() {
        use crate::preferences::ContentWidth;

        let original = appearance();
        let mut settings = AppSettings::default();
        let mut previous = appearance_revision();
        for width in [
            ContentWidth::Wide,
            ContentWidth::Full,
            ContentWidth::Default,
        ] {
            settings.content_width = width;
            install_appearance(Appearance::from_settings(&settings));
            assert_eq!(metrics::content_max_width(), width.max_width());
            assert_ne!(appearance_revision(), previous);
            previous = appearance_revision();
        }
        settings.syntax_theme = SyntaxThemeId::Github;
        install_appearance(Appearance::from_settings(&settings));
        assert_ne!(appearance_revision(), previous);
        install_appearance(original);
    }

    #[test]
    fn one_and_github_use_their_own_keyword_and_type_colors() {
        use SyntaxThemeId::*;

        for (id, dark, keyword, ty) in [
            (One, false, "#a626a4", "#c18401"),
            (One, true, "#c678dd", "#e5c07b"),
            (Github, false, "#cf222e", "#cf222e"),
            (Github, true, "#ff7b72", "#ff7b72"),
        ] {
            let palette = syntax_palette(id, dark);
            assert!(palette.contains(&(Syntax::Keyword, keyword)));
            assert!(palette.contains(&(Syntax::Type, ty)));
        }
    }

    #[test]
    fn syntax_roles_cover_both_modes_of_every_palette() {
        for id in SyntaxThemeId::ALL {
            for dark in [false, true] {
                let palette = syntax_palette(id, dark);
                let token = |role| palette.iter().find(|(kind, _)| *kind == role).unwrap().1;
                assert_eq!(token(Syntax::Regex), token(Syntax::String));
                assert_eq!(token(Syntax::Link), token(Syntax::String));
                let heading = if id == SyntaxThemeId::Github {
                    Syntax::Number
                } else {
                    Syntax::Function
                };
                assert_eq!(token(Syntax::Heading), token(heading));
                assert_ne!(token(Syntax::Inserted), token(Syntax::Deleted));
            }
        }
    }

    #[test]
    fn dracula_light_diff_colors() {
        let original = appearance();
        install_appearance(Appearance {
            syntax_theme: SyntaxThemeId::Dracula,
            ..original
        });
        let style = markdown_style(theme(false), &kit(false));
        install_appearance(original);

        // Rune keeps the style fields private but includes them in its cache key.
        let fingerprint = |style: &MarkdownStyle| {
            let mut hash = DefaultHasher::new();
            style.hash(&mut hash);
            hash.finish()
        };
        let expected = style
            .clone()
            .code_block(color("#282a36"), Color::TRANSPARENT)
            .diff_hunk(color("#f8f8f2"))
            .diff_text(color("#50fa7b"), color("#ff5555"));
        assert_eq!(fingerprint(&style), fingerprint(&expected));
    }

    #[test]
    fn code_surface_matches_palette_mode() {
        let original = appearance();
        for (syntax_theme, bg, fg) in [
            (SyntaxThemeId::Dracula, "#282a36", "#f8f8f2"),
            (SyntaxThemeId::Nord, "#2e3440", "#d8dee9"),
        ] {
            install_appearance(Appearance {
                syntax_theme,
                ..original
            });
            for t in [theme(false), theme(true)] {
                for surface in [t.surface0, t.surface2] {
                    if syntax_theme == SyntaxThemeId::Nord && !t.dark {
                        assert_eq!(code_colors(t, surface), (surface, t.foreground));
                    } else {
                        assert_eq!(code_colors(t, surface), (color(bg), color(fg)));
                    }
                }
            }
        }
        install_appearance(original);
    }

    #[test]
    fn appearance_updates_styles_and_kits() {
        let original = appearance();
        let revision = appearance_revision();
        let previous = composer_kit(false);
        install_appearance(Appearance {
            content_font_size: 20.,
            ..original
        });
        assert_ne!(appearance_revision(), revision);
        assert_eq!(content().size, 20.);
        assert_eq!(content().line_height, 28.);
        assert!(!Rc::ptr_eq(&previous, &composer_kit(false)));
        install_appearance(Appearance {
            ui_base_font_size: 21.,
            ..original
        });
        assert_eq!(base().size, 21.);
        for kit in [kit(false), composer_kit(false)] {
            assert_eq!(kit.ty.ui_compact.size, 21.);
            assert_eq!(kit.ty.ui_medium.size, 19.5);
            assert_eq!(kit.ty.small.size, 16.5);
            assert_eq!(kit.ty.text_small.line_height, 29.25);
            assert_eq!(kit.ty.mono.size, 18.);
        }
        install_appearance(original);
        assert_eq!(appearance_revision(), revision);
    }
}
