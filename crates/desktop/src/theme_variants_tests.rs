use super::*;
use crate::state::{State, ThemePreference, set_theme_preference};

/// The expected colors come from running upstream `styles/derive-colors.ts`.
#[test]
fn the_steps_between_the_colors_are_upstreams() {
    let derived = |setting| {
        let t = palette(setting).unwrap();
        let fills = [
            t.surface_hover,
            t.surface_selected,
            t.surface_sidebar_hover,
            t.surface_sidebar_selected,
        ];
        let borders = [t.border, t.border_accent, t.border_focus];
        for border in borders {
            assert_eq!(border.hex()[..7], t.foreground.hex()[..7]);
        }
        (
            fills.map(|color| color.hex()[..7].to_owned()),
            borders.map(|border| (border.a * 1000.0).round()),
        )
    };
    for (setting, fills, borders) in [
        (
            ThemeSetting::Midnight,
            ["#202228", "#292b2f", "#1d1e27", "#27282f"],
            [35.0, 63.0, 109.0],
        ),
        (
            ThemeSetting::Nikus,
            ["#2a2a29", "#333231", "#2a2a29", "#333231"],
            [39.0, 66.0, 125.0],
        ),
        (
            ThemeSetting::PureBlack,
            ["#111111", "#1d1d1d", "#111111", "#1d1d1d"],
            [59.0, 90.0, 148.0],
        ),
    ] {
        assert_eq!(derived(setting), (fills.map(str::to_owned), borders));
    }
    assert!(palette(ThemeSetting::Dark).is_none());
}

#[test]
fn a_variant_paints_the_app_and_is_kept() {
    let mut state = State::default();
    crate::state::open_settings(&mut state);
    let section = crate::state::SettingsSection::Appearance;
    crate::state::select_settings_section(&mut state, section);
    let mut rt = crate::tests::runtime(state);
    rt.frame(0.0);
    for variant in &VARIANTS {
        let slug = variant.setting.as_str();
        rt.click(&format!("settings-theme-{slug}"));
        rt.frame(0.0);
        let chosen = ThemePreference::Variant(variant.setting);
        assert_eq!(rt.state.theme_preference, chosen);
        assert!(chosen.is_dark(false));
        let drawn = crate::theme::theme(true).surface0;
        assert!(drawn == hex(variant.colors.surfaces[0]).unwrap());
        assert_eq!(rt.state.prefs.app_settings().theme, variant.setting);
    }
    set_theme_preference(&mut rt.state, ThemePreference::Dark);
    assert_eq!(rt.state.settings.palette, None);
}
