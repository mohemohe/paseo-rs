//! `client.addTheme`: color themes that plugins contribute, and the palette built from one.
//!
//! The steps between a theme's colors are upstream's (`styles/derive-colors.ts`): each is a WCAG
//! contrast ratio from the color it starts at, toward the foreground.

use std::collections::HashMap;
use std::sync::Mutex;

use paseo_plugin_ui::{PluginThemeAppearance, PluginThemeContribution};
use rune::Color;
use rune::color::{hex, srgb_decode, srgb_encode};
use serde::{Deserialize, Serialize};

use crate::preferences::ThemeSetting;
use crate::state::{
    PluginInstallation, PluginStatus, State, host_id, split_host_plugin, update_settings,
};
use crate::theme::{Palette, Theme, built_in};

/// A contributed theme as the settings keep it, so a start can paint it before any plugin has
/// loaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginThemeSnapshot {
    /// `<plugin>/theme/<theme>`.
    pub id: String,
    /// The host that contributed it.
    pub server_id: String,
    pub contribution: PluginThemeContribution,
}

impl PluginThemeSnapshot {
    fn plugin_id(&self) -> &str {
        let id = self.id.split_once("/theme/");
        id.map_or(self.id.as_str(), |(plugin, _)| plugin)
    }
}

/// The themes of the plugins that run now, on any host. One that several hosts have is that of
/// the host whose theme paints the app, or of the first (upstream `collectPluginThemes`).
pub(crate) fn options(state: &State) -> Vec<PluginThemeSnapshot> {
    let Some(manager) = host_id(state) else {
        return Vec::new();
    };
    let painted = state.settings.plugin_theme_snapshot.as_ref();
    let mut themes: Vec<PluginThemeSnapshot> = Vec::new();
    for plugin in &state.plugin_runtime_snapshots {
        let (plugin_id, server_id) = split_host_plugin(&plugin.plugin_id);
        for theme in plugin.themes.iter().flatten() {
            let theme = PluginThemeSnapshot {
                id: format!("{plugin_id}/theme/{}", theme.id),
                server_id: server_id.unwrap_or(manager).to_owned(),
                contribution: theme.clone(),
            };
            match themes.iter_mut().find(|other| other.id == theme.id) {
                None => themes.push(theme),
                Some(other) => {
                    let paints = |painted: &PluginThemeSnapshot| {
                        painted.id == theme.id && painted.server_id == theme.server_id
                    };
                    if painted.is_some_and(paints) {
                        *other = theme;
                    }
                }
            }
        }
    }
    themes
}

/// The theme that paints the app, if it is a plugin's.
pub(crate) fn selected(state: &State) -> Option<&str> {
    let theme = state.settings.plugin_theme_snapshot.as_ref()?;
    Some(&theme.id)
}

pub(crate) fn select(state: &mut State, id: &str) {
    let Some(theme) = options(state).into_iter().find(|theme| theme.id == id) else {
        return;
    };
    update_settings(state, |settings| {
        settings.theme = ThemeSetting::Plugin;
        settings.plugin_theme_id = Some(theme.id.clone());
        settings.plugin_theme_snapshot = Some(theme);
    });
}

/// Whether the plugin runs, or can still come up. Turning all plugins off keeps each one's own
/// switch, and reports it as disabled. One that is still starting has failed without an error.
pub(crate) fn is_on(installed: &[PluginInstallation], plugin_id: &str) -> bool {
    let mut installed = installed.iter();
    installed.any(|plugin| {
        let up = match plugin.status {
            PluginStatus::Running => true,
            PluginStatus::Disabled => false,
            PluginStatus::Failed => plugin.error.is_none(),
        };
        plugin.id == plugin_id && plugin.enabled && up
    })
}

/// Upstream `resolveContributedTheme`: follows what the plugins contribute now, and gives up a
/// theme that is gone. Until its plugin runs, the stored one stays. `listed` tells that the
/// host has just reported its plugins.
pub(crate) fn reconcile(state: &mut State, listed: bool) {
    if listed {
        // The clients of the plugins that were removed or turned off stop a little later.
        for plugin in &mut state.plugin_runtime_snapshots {
            let own = split_host_plugin(&plugin.plugin_id).1.is_none();
            if own && !is_on(&state.plugins, &plugin.plugin_id) {
                plugin.themes = None;
            }
        }
    }
    if state.settings.theme != ThemeSetting::Plugin {
        return;
    }
    let Some(id) = &state.settings.plugin_theme_id else {
        return;
    };
    let stored = state.settings.plugin_theme_snapshot.as_ref();
    let next = options(state).into_iter().find(|theme| theme.id == *id);
    let next = match (next, stored) {
        // Another host's theme of the same id can have other colors.
        (next, Some(stored))
            if next
                .as_ref()
                .is_none_or(|next| next.server_id != stored.server_id) =>
        {
            let plugin_id = state.plugin_id_on(&stored.server_id, stored.plugin_id());
            let mut running = state.plugin_runtime_snapshots.iter();
            let own = host_id(state) == Some(stored.server_id.as_str());
            let gone = running
                .any(|plugin| plugin.plugin_id == plugin_id && plugin.themes.is_some())
                || if own {
                    listed && !is_on(&state.plugins, &plugin_id)
                } else {
                    state.lacks_host_plugin(&stored.server_id, stored.plugin_id())
                };
            if gone { next } else { Some(stored.clone()) }
        }
        (next, _) => next,
    };
    if next.as_ref() != stored {
        update_settings(state, |settings| settings.plugin_theme_snapshot = next);
    }
}

/// Gives up the theme of a host that is no longer registered, once the hosts are known.
pub(crate) fn forget_removed_host(state: &mut State) {
    let Some(stored) = &state.settings.plugin_theme_snapshot else {
        return;
    };
    let server = &stored.server_id;
    // A host that was never reached has no id yet.
    let registered = host_id(state) == Some(server.as_str())
        || state.connected_hosts.iter().any(|host| {
            let id = host.server_id.as_option();
            id.is_none_or(|id| id == server)
        });
    if registered {
        return;
    }
    let mut themes = options(state).into_iter();
    let next = themes.find(|theme| theme.id == stored.id && theme.server_id != *server);
    update_settings(state, |settings| settings.plugin_theme_snapshot = next);
}

/// The palette of a contributed theme. Each is built once and kept: views borrow it for good,
/// and a session sees only a handful.
pub(crate) fn palette(theme: &PluginThemeContribution) -> Palette {
    static PALETTES: Mutex<Option<HashMap<String, Palette>>> = Mutex::new(None);
    let key = serde_json::to_string(&(&theme.appearance, &theme.colors)).unwrap_or_default();
    let mut palettes = PALETTES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let palettes = palettes.get_or_insert_default();
    if let Some(palette) = palettes.get(&key) {
        return *palette;
    }
    let palette = Palette(Box::leak(Box::new(build(theme))));
    palettes.insert(key, palette);
    palette
}

/// The contrast ratios of the steps, for a dark theme and a light one.
pub(crate) struct Steps {
    /// A hovered and a selected row on the sidebar.
    pub sidebar: [f32; 2],
    /// The same on the page.
    pub page: [f32; 2],
    /// `surface3` and `surface4` on the page.
    fills: [f32; 2],
}

pub(crate) const DARK: Steps = Steps {
    sidebar: [1.11, 1.245],
    page: [1.11, 1.245],
    fills: [1.8, 2.5],
};
const LIGHT: Steps = Steps {
    sidebar: [1.15, 1.35],
    page: [1.11, 1.21],
    fills: [1.27, 1.48],
};
/// Text on `surface3` keeps this contrast, unless the fill would step less than the minimum.
const FILL_TEXT_FLOOR: f32 = 3.05;
const FILL_MIN_STEP: f32 = 1.25;
/// Tertiary text: muted text this far toward the background, but never quieter than the floor.
const TERTIARY_FADE: f32 = 0.35;
const TERTIARY_FLOOR: f32 = 2.55;
const BORDER_FOCUS_STEP: f32 = 1.3;

/// Upstream `buildPluginTheme`.
fn build(theme: &PluginThemeContribution) -> Theme {
    let dark = theme.appearance == PluginThemeAppearance::Dark;
    let steps = if dark { DARK } else { LIGHT };
    let colors = &theme.colors;
    let base = *built_in(dark);
    let read = |value: &str, fallback: Color| hex(value).unwrap_or(fallback);
    let own = |value: &Option<String>| value.as_deref().and_then(hex);
    let background = read(&colors.background, base.surface0);
    let foreground = read(&colors.foreground, base.foreground);
    let raised = read(&colors.raised, base.surface1);
    let control = read(&colors.control, base.surface2);
    let border = read(&colors.border, base.border);
    let muted = read(&colors.muted_foreground, base.foreground_muted);
    let accent = own(&colors.accent).unwrap_or(foreground);
    let sidebar = own(&colors.sidebar).unwrap_or(if dark { background } else { control });
    let toward = |surface: Color, [hover, selected]: [f32; 2]| {
        [
            step(surface, foreground, hover),
            step(surface, foreground, selected),
        ]
    };
    let [page_hover, page_selected] = toward(background, steps.page);
    let [sidebar_hover, sidebar_selected] = toward(sidebar, steps.sidebar);
    let hovered = own(&colors.sidebar_hover).unwrap_or(sidebar_hover);
    let selected = own(&colors.sidebar_selected).unwrap_or(sidebar_selected);
    let quiet = own(&colors.foreground_extra_muted);
    let extra_muted = quiet.unwrap_or_else(|| tertiary(muted, background));
    // Upstream `deriveSidebarStateText`.
    let on_row = |row: Color| {
        if quiet.is_some() || contrast(extra_muted, row) >= TERTIARY_FLOOR {
            extra_muted
        } else {
            step(row, foreground, TERTIARY_FLOOR)
        }
    };
    let bound = contrast(background, foreground) / FILL_TEXT_FLOOR;
    let surface3 = steps.fills[0].min(bound).max(FILL_MIN_STEP);
    Theme {
        surface0: background,
        surface1: raised,
        surface2: control,
        surface3: own(&colors.surface3).unwrap_or_else(|| step(background, foreground, surface3)),
        surface4: own(&colors.surface4)
            .unwrap_or_else(|| step(background, foreground, steps.fills[1])),
        surface_hover: page_hover,
        surface_selected: page_selected,
        surface_sidebar: sidebar,
        surface_sidebar_hover: hovered,
        surface_sidebar_selected: selected,
        foreground,
        foreground_muted: muted,
        foreground_extra_muted: extra_muted,
        foreground_sidebar_hover: on_row(hovered),
        foreground_sidebar_selected: on_row(selected),
        border,
        border_accent: border,
        border_focus: border_focus(border, foreground, [background, raised, control]),
        accent,
        accent_bright: accent,
        accent_foreground: background,
        terminal_black: if dark { control } else { foreground },
        terminal_bright_black: read(&colors.ring, base.terminal_bright_black),
        ..base
    }
}

fn luminance(color: Color) -> f32 {
    0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b
}

fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `color` in the 8-bit channels upstream computes with.
fn rounded(color: Color) -> Color {
    hex(&color.hex()).unwrap_or(color)
}

/// Upstream `stepContrast`: `from` moved toward `goal` until it has `ratio` contrast to where it
/// started, blended in linear light.
pub(crate) fn step(from: Color, goal: Color, ratio: f32) -> Color {
    let (start, end) = (luminance(from), luminance(goal));
    if start == end {
        return from;
    }
    let target = if end > start {
        ratio * (start + 0.05) - 0.05
    } else {
        (start + 0.05) / ratio - 0.05
    };
    let amount = ((target - start) / (end - start)).clamp(0.0, 1.0);
    rounded(from.alpha(1.0).mix(goal.alpha(1.0), amount))
}

/// Upstream `mixHexColors`: a blend in sRGB.
fn blend(from: Color, goal: Color, amount: f32) -> Color {
    let mix = |from: f32, goal: f32| {
        let (from, goal) = (srgb_encode(from), srgb_encode(goal));
        srgb_decode(from + (goal - from) * amount)
    };
    rounded(Color {
        r: mix(from.r, goal.r),
        g: mix(from.g, goal.g),
        b: mix(from.b, goal.b),
        a: 1.0,
    })
}

/// Upstream `deriveTertiaryText`.
fn tertiary(muted: Color, background: Color) -> Color {
    let faded = blend(muted, background, TERTIARY_FADE);
    let floor = contrast(background, muted).min(TERTIARY_FLOOR);
    if contrast(background, faded) >= floor {
        faded
    } else {
        step(background, muted, floor)
    }
}

/// Upstream `deriveBorderFocus` for a theme that sets its border.
fn border_focus(border: Color, foreground: Color, [page, raised, control]: [Color; 3]) -> Color {
    let over = |surface: Color, color: Color| {
        if color.a < 1.0 {
            blend(surface, color, color.a)
        } else {
            color
        }
    };
    let (raised, control) = (over(page, raised), over(page, control));
    if border.a < 1.0 {
        let goal = step(over(raised, border), foreground, BORDER_FOCUS_STEP);
        return translucent(raised, foreground, contrast(raised, goal));
    }
    let closest = [border, raised, control]
        .into_iter()
        .reduce(|best, next| {
            if contrast(next, foreground) < contrast(best, foreground) {
                next
            } else {
                best
            }
        })
        .unwrap_or(border);
    step(closest, foreground, BORDER_FOCUS_STEP)
}

/// Upstream `translucentStep`: `ink` with the alpha that gives it `ratio` contrast on `surface`.
pub(crate) fn translucent(surface: Color, ink: Color, ratio: f32) -> Color {
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..8 {
        let middle = (low + high) / 2.0;
        if contrast(surface, blend(surface, ink, middle)) < ratio {
            low = middle;
        } else {
            high = middle;
        }
    }
    ink.alpha((high * 1000.0).round() / 1000.0)
}

#[cfg(test)]
#[path = "plugin_themes_tests.rs"]
mod tests;
