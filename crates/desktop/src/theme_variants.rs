//! Upstream's other built-in themes: dark ones in other tints (`styles/theme.ts`).

use std::sync::OnceLock;

use rune::color::hex;

use crate::plugin_themes::{DARK, step, translucent};
use crate::preferences::ThemeSetting;
use crate::theme::{Palette, Theme, built_in};

pub(crate) struct ThemeVariant {
    pub setting: ThemeSetting,
    /// The Japanese label.
    pub label: &'static str,
    colors: Colors,
}

struct Colors {
    /// `surface0` to `surface4`.
    surfaces: [&'static str; 5],
    sidebar: &'static str,
    /// The text, then muted, then the tertiary text.
    foregrounds: [&'static str; 3],
    accent: &'static str,
    accent_bright: &'static str,
    accent_foreground: &'static str,
    destructive: &'static str,
    /// The terminal's black and bright black.
    blacks: [&'static str; 2],
}

pub(crate) const VARIANTS: [ThemeVariant; 6] = [
    ThemeVariant {
        setting: ThemeSetting::Zinc,
        label: "Zinc",
        colors: Colors {
            surfaces: ["#18181b", "#1f1f22", "#27272a", "#3f3f46", "#52525b"],
            sidebar: "#131316",
            foregrounds: ["#fafafa", "#a1a1aa", "#71717a"],
            accent: "#e4e4e7",
            accent_bright: "#fafafa",
            accent_foreground: "#18181b",
            destructive: "#c44a4a",
            blacks: ["#131316", "#3f3f46"],
        },
    },
    ThemeVariant {
        setting: ThemeSetting::Midnight,
        label: "Midnight",
        colors: Colors {
            surfaces: ["#161820", "#1c1e27", "#252731", "#3c3e4c", "#535564"],
            sidebar: "#121420",
            foregrounds: ["#fafafa", "#9a9db0", "#6b6e82"],
            accent: "#3b6fcf",
            accent_bright: "#7eaaeb",
            accent_foreground: "#ffffff",
            destructive: "#c44a52",
            blacks: ["#121420", "#3c3e4c"],
        },
    },
    ThemeVariant {
        setting: ThemeSetting::Claude,
        label: "Claude",
        colors: Colors {
            surfaces: ["#1f1f1e", "#262523", "#2f2d2b", "#4a4745", "#605d5b"],
            sidebar: "#1a1918",
            foregrounds: ["#fafafa", "#ada9a5", "#78746f"],
            accent: "#d97757",
            accent_bright: "#e89a7f",
            accent_foreground: "#ffffff",
            destructive: "#cf513e",
            blacks: ["#1a1918", "#4a4745"],
        },
    },
    ThemeVariant {
        setting: ThemeSetting::Ghostty,
        label: "Ghostty",
        colors: Colors {
            surfaces: ["#282c34", "#2f333d", "#383c48", "#4a4f5e", "#5b6175"],
            sidebar: "#21252d",
            foregrounds: ["#fafafa", "#c8ccd8", "#a0a4b2"],
            accent: "#3570e0",
            accent_bright: "#b4d0fc",
            accent_foreground: "#ffffff",
            destructive: "#c44a55",
            blacks: ["#21252d", "#4a4f5e"],
        },
    },
    ThemeVariant {
        setting: ThemeSetting::Nikus,
        label: "Nikus",
        colors: Colors {
            surfaces: ["#222222", "#262626", "#2f2e2c", "#42403c", "#58554f"],
            sidebar: "#222222",
            foregrounds: ["#dad7cb", "#9b968c", "#75716a"],
            accent: "#e1cd81",
            accent_bright: "#ecdca0",
            accent_foreground: "#1e1d1b",
            destructive: "#c75044",
            blacks: ["#1b1b19", "#4e4c47"],
        },
    },
    ThemeVariant {
        setting: ThemeSetting::PureBlack,
        label: "ピュアブラック",
        colors: Colors {
            surfaces: ["#000000", "#0a0a0a", "#181818", "#303030", "#454545"],
            sidebar: "#000000",
            foregrounds: ["#fafafa", "#a1a1aa", "#71717a"],
            accent: "#20744A",
            accent_bright: "#7ccba0",
            accent_foreground: "#ffffff",
            destructive: "#c44a4a",
            blacks: ["#595959", "#8a8a8a"],
        },
    },
];

/// The palette of a variant; none for the themes that are not one.
pub(crate) fn palette(setting: ThemeSetting) -> Option<Palette> {
    static PALETTES: [OnceLock<Theme>; VARIANTS.len()] =
        [const { OnceLock::new() }; VARIANTS.len()];
    let index = VARIANTS.iter().position(|v| v.setting == setting)?;
    let theme = PALETTES[index].get_or_init(|| build(&VARIANTS[index].colors));
    Some(Palette(theme))
}

/// Upstream `buildDarkSemanticColors`.
fn build(colors: &Colors) -> Theme {
    let color = |value: &str| hex(value).unwrap_or_else(|| panic!("{value} is a hex color"));
    let [surface0, surface1, surface2, surface3, surface4] = colors.surfaces.map(color);
    let [foreground, foreground_muted, foreground_extra_muted] = colors.foregrounds.map(color);
    let [terminal_black, terminal_bright_black] = colors.blacks.map(color);
    let surface_sidebar = color(colors.sidebar);
    let [hover, selected] = DARK.page.map(|ratio| step(surface0, foreground, ratio));
    let [sidebar_hover, sidebar_selected] =
        (DARK.sidebar).map(|ratio| step(surface_sidebar, foreground, ratio));
    // Upstream `BORDER_STEPS`.
    let [border, border_accent, border_focus] =
        [1.09, 1.16, 1.36].map(|ratio| translucent(surface0, foreground, ratio));
    Theme {
        surface0,
        surface1,
        surface2,
        surface3,
        surface4,
        surface_hover: hover,
        surface_selected: selected,
        surface_sidebar,
        surface_sidebar_hover: sidebar_hover,
        surface_sidebar_selected: sidebar_selected,
        foreground,
        foreground_muted,
        foreground_extra_muted,
        foreground_sidebar_hover: foreground_extra_muted,
        foreground_sidebar_selected: foreground_extra_muted,
        border,
        border_accent,
        border_focus,
        accent: color(colors.accent),
        accent_bright: color(colors.accent_bright),
        accent_foreground: color(colors.accent_foreground),
        destructive: color(colors.destructive),
        terminal_black,
        terminal_bright_black,
        ..*built_in(true)
    }
}

#[cfg(test)]
#[path = "theme_variants_tests.rs"]
mod tests;
