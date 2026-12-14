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

use std::rc::Rc;
use std::sync::OnceLock;

use rune::Color;
use rune::color::hex;
use rune_kit::{Kit, MarkdownStyle, PaletteSeed, TextAreaMetrics};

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
    /// Rules: the sidebar edge, the header and tab rail bottoms, tables.
    pub border: Color,
    /// Framed controls: the composer, pills, split buttons.
    pub border_accent: Color,
    /// Upstream `borderFocus` (`deriveBorderFocus` of `borderAccent` toward the foreground at
    /// a 1.3 contrast ratio), the focused composer's border.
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
}

fn color(value: &str) -> Color {
    hex(value).unwrap_or_else(|| panic!("theme colour {value} is a valid hex colour"))
}

fn build_light() -> Theme {
    let status_success = color("#3e704a");
    let status_danger = color("#9d433b");
    let status_warning = color("#7b5d39");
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
        border: color("#e4e4e7"),
        border_accent: color("#ececf1"),
        border_focus: color("#d0d0d5"),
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
    }
}

fn build_dark() -> Theme {
    let status_success = color("#6cb17b");
    let status_danger = color("#d8847b");
    let status_warning = color("#c09664");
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
        border: color("#252B2A"),
        border_accent: color("#2F3534"),
        border_focus: color("#424645"),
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
    }
}

/// The palette for the system appearance.
pub fn theme(dark: bool) -> &'static Theme {
    static LIGHT: OnceLock<Theme> = OnceLock::new();
    static DARK: OnceLock<Theme> = OnceLock::new();
    if dark {
        DARK.get_or_init(build_dark)
    } else {
        LIGHT.get_or_init(build_light)
    }
}

/// A rune-kit token set painted with Paseo's palette, for the kit components the shell uses
/// (menus and their surfaces). Built once per appearance on the UI thread.
pub fn kit(dark: bool) -> Rc<Kit> {
    thread_local! {
        static KITS: [Rc<Kit>; 2] = [Rc::new(build_kit(theme(false))), Rc::new(build_kit(theme(true)))];
    }
    KITS.with(|kits| kits[usize::from(dark)].clone())
}

/// The shell kit with the composer's text style: upstream's `content` 15 pt on a 21 pt line,
/// with no inner padding, since the composer box pads the text.
pub fn composer_kit(dark: bool) -> Rc<Kit> {
    thread_local! {
        static KITS: [Rc<Kit>; 2] = [
            Rc::new(build_composer_kit(theme(false))),
            Rc::new(build_composer_kit(theme(true))),
        ];
    }
    KITS.with(|kits| kits[usize::from(dark)].clone())
}

fn build_composer_kit(t: &Theme) -> Kit {
    let mut kit = build_kit(t);
    kit.metrics.text_area = Some(TextAreaMetrics {
        style: type_scale::CONTENT,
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
    kit.ty.ui_compact = type_scale::BASE;
    kit
}

/// Upstream's assistant Markdown (`components/markdown/styles.ts` and the enriched-markdown web
/// CSS): 15/21 body, bold 24/21/18 headings, inline code on a `surface2` chip at 0.8em, code
/// blocks on `surface2` with 12 padding and radius 8, 20 pt list indents with 4 between items,
/// full-width tables with 1 pt rules and a `surface2` header, `accentBright` links, a 3 pt quote
/// bar, and GitHub-like syntax colours (`packages/highlight/src/colors.ts`).
pub fn markdown_style(t: &Theme, kit: &Kit) -> MarkdownStyle {
    use rune::TextStyle;
    use rune_kit::syntax::Syntax;

    let heading = |size: f32, line: f32| TextStyle::new(size, 700.0).lh(line);
    let syntax: [(Syntax, &str); 12] = if t.dark {
        [
            (Syntax::Keyword, "#ff7b72"),
            (Syntax::Comment, "#8b949e"),
            (Syntax::String, "#a5d6ff"),
            (Syntax::Number, "#79c0ff"),
            (Syntax::Property, "#79c0ff"),
            (Syntax::Operator, "#79c0ff"),
            (Syntax::Attribute, "#79c0ff"),
            (Syntax::Function, "#d2a8ff"),
            (Syntax::Type, "#ffa657"),
            (Syntax::Variable, "#c9d1d9"),
            (Syntax::Punctuation, "#c9d1d9"),
            (Syntax::Parameter, "#c9d1d9"),
        ]
    } else {
        [
            (Syntax::Keyword, "#cf222e"),
            (Syntax::Comment, "#6e7781"),
            (Syntax::String, "#0a3069"),
            (Syntax::Number, "#0550ae"),
            (Syntax::Property, "#0550ae"),
            (Syntax::Operator, "#0550ae"),
            (Syntax::Attribute, "#0550ae"),
            (Syntax::Function, "#8250df"),
            (Syntax::Type, "#953800"),
            (Syntax::Variable, "#24292f"),
            (Syntax::Punctuation, "#24292f"),
            (Syntax::Parameter, "#24292f"),
        ]
    };
    let mut style = MarkdownStyle::from_kit(kit)
        .text(t.foreground)
        // List markers take the text colour, as upstream's web markers do.
        .muted(t.foreground)
        .body_font(type_scale::CONTENT)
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
        .inline_code_font(0.8, 400.0)
        .inline_code_pad(4.0)
        .code_block(t.surface2, Color::TRANSPARENT)
        .code_block_padding(12.0, 12.0)
        .code_block_radius(8.0)
        .code_block_font(type_scale::CODE)
        .code_block_text(t.foreground)
        .list(20.0, 4.0)
        .list_markers_outside(true)
        .list_nested_indent(20.0, 20.0)
        .quote(t.surface2, 3.0, 12.0, t.foreground.alpha(0.8))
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
