//! Profile keys in upstream picker order and identity foreground colours for both themes.

use crate::icons;
use rune::{Color, El, Icon, color::hex};

pub const PROFILE_ICON_KEYS: [&str; 29] = [
    "code",
    "terminal",
    "bug",
    "wrench",
    "hammer",
    "flask",
    "testTube",
    "microscope",
    "search",
    "eye",
    "palette",
    "feather",
    "pencil",
    "fileText",
    "book",
    "rocket",
    "package",
    "boxes",
    "server",
    "database",
    "cpu",
    "cloud",
    "globe",
    "gitBranch",
    "layers",
    "compass",
    "brain",
    "sparkles",
    "shield",
];
pub const PROFILE_COLOR_KEYS: [&str; 10] = [
    "violet", "sky", "emerald", "orange", "pink", "indigo", "teal", "red", "amber", "blue",
];

pub fn profile_icon(key: &str) -> Option<&'static Icon> {
    const GLYPHS: [&Icon; PROFILE_ICON_KEYS.len()] = [
        &icons::CODE,
        &icons::TERMINAL,
        &icons::BUG,
        &icons::WRENCH,
        &icons::HAMMER,
        &icons::FLASK_CONICAL,
        &icons::TEST_TUBE,
        &icons::MICROSCOPE,
        &icons::SEARCH,
        &icons::EYE,
        &icons::PALETTE,
        &icons::FEATHER,
        &icons::PENCIL,
        &icons::FILE_TEXT,
        &icons::BOOK_OPEN,
        &icons::ROCKET,
        &icons::PACKAGE,
        &icons::BOXES,
        &icons::SERVER,
        &icons::DATABASE,
        &icons::CPU,
        &icons::CLOUD,
        &icons::GLOBE,
        &icons::GIT_BRANCH,
        &icons::LAYERS,
        &icons::COMPASS,
        &icons::BRAIN,
        &icons::SPARKLES,
        &icons::SHIELD,
    ];
    let index = PROFILE_ICON_KEYS.iter().position(|&name| name == key)?;
    Some(GLYPHS[index])
}

/// A profile's chosen glyph, or the provider's SVG logo when no glyph is chosen.
pub fn profile_glyph(
    icon_key: Option<&str>,
    provider: &str,
    host: Option<&str>,
    size: f32,
    ink: Color,
) -> El {
    match icon_key.and_then(profile_icon) {
        Some(symbol) => rune::icon(symbol, size).color(ink),
        None => crate::plugin_icons::agent_provider_glyph(provider, host, size, ink),
    }
}

pub fn profile_color(key: &str, dark: bool) -> Option<Color> {
    const PALETTE: [(&str, &str); PROFILE_COLOR_KEYS.len()] = [
        ("#6d49b5", "#a392d5"),
        ("#3d6985", "#6aa6ce"),
        ("#3e6e5d", "#6cae96"),
        ("#845838", "#cc8f64"),
        ("#974168", "#d87da3"),
        ("#5251c2", "#9299d5"),
        ("#3e6d6c", "#6cacab"),
        ("#9c4243", "#d88381"),
        ("#716239", "#b29d64"),
        ("#39649e", "#7ba1d5"),
    ];
    let index = PROFILE_COLOR_KEYS.iter().position(|&name| name == key)?;
    let (light_fg, dark_fg) = PALETTE[index];
    hex(if dark { dark_fg } else { light_fg })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_keys_resolve_and_unknown_keys_fall_back() {
        assert_eq!(PROFILE_ICON_KEYS.len(), 29);
        assert_eq!(PROFILE_COLOR_KEYS.len(), 10);
        for key in PROFILE_ICON_KEYS {
            assert!(profile_icon(key).is_some());
        }
        assert_eq!(profile_icon("flask").unwrap().name, "lucide-flask-conical");
        assert_eq!(profile_icon("book").unwrap().name, "lucide-book-open");
        assert_eq!(profile_color("violet", false), hex("#6d49b5"));
        assert_eq!(profile_color("blue", true), hex("#7ba1d5"));
        assert!(profile_icon("unknown").is_none());
        assert!(profile_color("unknown", true).is_none());
    }
}
