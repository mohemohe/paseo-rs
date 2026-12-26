//! Deterministic Rune view tree for the desktop shell.
//!
//! The layout follows upstream Paseo's desktop app: a 320 pt sidebar that runs up under the
//! macOS traffic lights, and a main pane with a 36 pt header, a 36 pt tab rail and the active
//! tab's content. Settings replaces the whole shell, as upstream's settings route does. Every
//! interactive control has a stable key plus an explicit role or label where the role alone is
//! not self-describing.

mod accounts;
pub(crate) mod add_project;
mod command_center;
pub(crate) mod composer;
mod diagnostics;
mod diff;
mod explorer;
mod header_actions;
mod history;
mod onboarding;
pub(crate) mod pane_find;
mod plugin_approval;
mod plugin_controls;
mod plugin_pills;
mod pull_request;
mod review;
mod schedules;
pub(crate) mod session;
pub(crate) mod settings;
mod setup;
mod sidebar;
pub(crate) mod terminal;
mod theme_picker;
mod tracks;
mod update;
mod workspace;
pub(crate) mod zoom_geometry;
pub(crate) use sidebar::{nav_row_with_icon, plugin_project_icon, shortcut_chord};
pub(crate) use tracks::parent_callout;

#[cfg(test)]
pub(crate) use workspace::RING_TURN;

use rune::{Color, Cx, El, Icon, Tx, col, el, icon, row, text};

pub(crate) use composer::COMPOSER_INPUT_KEY;

use crate::i18n::{Lang, tr};
use crate::state::{Page, State, dismiss_error};
use crate::theme::{self, Theme, kit, metrics, type_scale};
use rune_kit::TextInput;

/// Keep the original keys in an unsplit workspace. Rune resolves layout reads and
/// popup anchors by key across the window, including elements outside the pane.
pub(crate) fn pane_key(id: Option<u64>, key: &str) -> String {
    match id {
        Some(id) => format!("pane-{id}-{key}"),
        None => key.to_owned(),
    }
}

/// Gives a scroll viewport a scroll bar that stays shown while its content overflows, whatever
/// the system "Show scroll bars" preference. Call it last, on the finished viewport: the bar
/// wraps the viewport in an area that takes its outer sizing.
pub(crate) trait ScrollBarExt {
    /// A bar down the end edge of an [`El::scroll`] viewport.
    #[track_caller]
    fn with_scroll_bar(self, t: &Theme) -> El;
    /// A bar along the bottom edge of an [`El::scroll_x`] viewport.
    #[track_caller]
    fn with_scroll_bar_x(self, t: &Theme) -> El;
}

pub(crate) fn scroll_bar_style(t: &Theme) -> rune_kit::ScrollBarStyle {
    rune_kit::ScrollBarStyle::from_kit(&theme::kit(t.dark)).always_visible()
}

impl ScrollBarExt for El {
    #[track_caller]
    fn with_scroll_bar(self, t: &Theme) -> El {
        rune_kit::ScrollBar::scroll_bar_styled(self, scroll_bar_style(t))
    }

    #[track_caller]
    fn with_scroll_bar_x(self, t: &Theme) -> El {
        rune_kit::ScrollBar::scroll_bar_styled(self, scroll_bar_style(t).horizontal())
    }
}

const TAB_WHEEL_RUN_IDLE: f64 = 0.5;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HorizontalWheelState {
    pos: rune::ScrollPos,
    pending_target: Option<f32>,
    pending_at: f64,
    pending_glide: bool,
}

impl HorizontalWheelState {
    fn observe(&mut self, at: rune::ScrollPos) {
        self.pos = at;
        if let Some(target) = self.pending_target {
            if !self.pending_glide {
                self.pending_target = None;
            } else {
                let clamped = target.clamp(0.0, at.max[0].max(0.0));
                if (at.offset[0] - clamped).abs() <= 0.5 || at.source != rune::ScrollSource::Direct
                {
                    self.pending_target = None;
                    self.pending_glide = false;
                }
            }
        }
    }

    fn clear_pending(&mut self) {
        self.pending_target = None;
        self.pending_glide = false;
    }

    fn current_offset(&self, now: f64) -> f32 {
        if let Some(target) = self.pending_target
            && now - self.pending_at <= TAB_WHEEL_RUN_IDLE
        {
            target
        } else {
            self.pos.offset[0]
        }
    }
}

/// Maps a plain vertical mouse-wheel event over an overflowing horizontal tab strip to its next
/// horizontal offset, matching upstream `resolveWorkspaceTabsWheelScroll`.
pub(crate) fn resolve_tab_wheel_scroll(
    current: f32,
    max: f32,
    viewport_width: f32,
    ev: rune::WheelEvent,
) -> Option<f32> {
    if !max.is_finite() || max <= 0.0 {
        return None;
    }
    if ev.touch || ev.mods.shift || ev.mods.ctrl || ev.dx != 0.0 {
        return None;
    }
    let delta = if ev.page
        && let Some(ticks) = ev.ticks
        && viewport_width.is_finite()
        && viewport_width > 0.0
    {
        -ticks * viewport_width
    } else {
        -ev.dy
    };
    if !delta.is_finite() || delta == 0.0 {
        return None;
    }
    let current = current.clamp(0.0, max);
    let next = (current + delta).clamp(0.0, max);
    ((next - current).abs() > 1e-4).then_some(next)
}

#[track_caller]
pub(crate) fn with_tab_wheel_scroll(viewport: El, key: String, state: &State, t: &Theme) -> El {
    let wheel_state = state.tab_wheel_scroll(&key);
    let observe_state = wheel_state.clone();
    viewport
        .chain_scroll_offset(move |pos| {
            let mut st = observe_state.get();
            st.observe(pos);
            observe_state.set(st);
        })
        .with_scroll_bar_x(t)
        .on_wheel(
            move |state: &mut State, ev: rune::WheelEvent, tx: &mut Tx| {
                if ev.touch || ev.mods.shift || ev.mods.ctrl || ev.dx != 0.0 {
                    let mut st = wheel_state.get();
                    st.clear_pending();
                    wheel_state.set(st);
                    return false;
                }
                let now = tx.clock();
                let mut st = wheel_state.get();
                let current = st.current_offset(now);
                let Some(next) =
                    resolve_tab_wheel_scroll(current, st.pos.max[0], st.pos.viewport[0], ev)
                else {
                    return false;
                };
                st.pending_target = Some(next);
                st.pending_at = now;
                st.pending_glide = ev.notch;
                wheel_state.set(st);
                if ev.notch {
                    tx.scroll_to_glide(
                        key.clone(),
                        next,
                        0.0,
                        rune::ScrollGlide::new()
                            .spring(rune::WheelCurve::FAST_START_SPRING)
                            .hand(true)
                            .pre_jump(false),
                    );
                } else {
                    tx.scroll_to_x(key.clone(), next);
                }
                state.attention.activity();
                tx.live_only();
                true
            },
        )
}

pub(crate) fn content_width(element: El) -> El {
    let element = element.w_full();
    match metrics::content_max_width() {
        Some(width) => element.max_w(width),
        None => element,
    }
}

/// Gives Rune the font families of the current settings and text language. True when they changed.
fn apply_fonts(state: &mut State, tx: &mut Tx) -> bool {
    let sans = crate::sans_families(cfg!(windows), state.text_language.as_deref());
    let family = &state.settings.mono_font_family;
    if state
        .applied_fonts
        .as_ref()
        .is_some_and(|(s, m)| *s == sans && m == family)
    {
        return false;
    }
    let mono = if family.is_empty() {
        "ui-monospace".to_owned()
    } else {
        format!("{family}, ui-monospace")
    };
    tx.set_font_families(sans, mono);
    state.applied_fonts = Some((sans, family.clone()));
    true
}

/// Follows a language change, which has no `Tx`, once the root has mounted.
pub(crate) fn poll_fonts(state: &mut State, tx: &mut Tx) -> bool {
    state.applied_fonts.is_some() && apply_fonts(state, tx)
}

pub(crate) fn is_compact(width: f32) -> bool {
    width < 600.0
}

/// Renders the complete desktop shell.
pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    state.plugin_rows.borrow_mut().clear();
    theme::install_appearance(theme::Appearance::from_settings(&state.settings));
    let t = theme::theme(state.theme_preference.is_dark(cx.system_dark()));
    state.sync_plugin_layout(cx.window_size().0);
    state.sync_plugin_composer();
    state.sync_file_panels();
    state.sync_plugin_navigation(state.sidebar_visible());
    let plugin_theme = theme::PluginTheme::new(t.dark, theme::appearance());
    if state.plugin_theme.replace(plugin_theme) != plugin_theme {
        state.notify_plugin_workspace();
    }
    let kit = theme::kit(t.dark);
    let insets = cx.chrome_insets();
    let line = theme::type_scale::content().line_height;
    let input_key = state
        .selected_composer_key()
        .map(|owner| state.composer_input_key(&owner));
    let text_key = state.composer_key("composer-text");
    let toolbar_key = state.composer_key("composer-toolbar");
    let chrome = Chrome {
        window_width: cx.window_size().0,
        // Rune's plain TextArea has zero padding and auto-grows with wrapped lines.
        composer_lines: input_key
            .as_deref()
            .and_then(|key| cx.layout_with(key, move |rect| (rect[3] / line).round() as usize))
            .unwrap_or(1),
        editor_rows: state.compose.fullscreen.then(|| {
            cx.layout_with(&text_key, move |rect| (rect[3] / line).floor() as usize)
                .unwrap_or(1)
                .max(1)
        }),
        leading: insets.leading,
        trailing: insets.trailing,
        // Rounded, so the view re-runs only when the width changes by a point.
        composer_toolbar: cx.layout_with(&toolbar_key, |rect| rect[2].round()),
    };
    let mut layer = Vec::new();
    state.chats.begin(chrome);
    let body = match state.page {
        Page::Workspace | Page::History | Page::Schedules | Page::PluginScreen(_) => {
            let sidebar = state
                .sidebar_visible()
                .then(|| sidebar::sidebar(state, t, &kit, chrome, &mut layer));
            let content = if state.page == Page::Workspace {
                if let Some(remote) = &state.remote_agent {
                    crate::remote_agent_view::panel(state, remote, t, chrome, &mut layer)
                } else {
                    workspace::main_pane(state, t, &kit, chrome, &mut layer)
                }
            } else {
                let pane = if let Page::PluginScreen(route) = &state.page {
                    state.chats.place.set(crate::agent_chat::Place::Screen);
                    plugin_screen(state, route, t, chrome)
                } else if state.page == Page::Schedules {
                    schedules::schedules_pane(state, t, chrome)
                } else {
                    history::history_pane(state, t, chrome)
                };
                if state.focus_mode() {
                    col()
                        .w_full()
                        .h_full()
                        .child(workspace::focus_bar(t, state.settings.lang(), chrome))
                        .child(pane)
                } else {
                    pane
                }
            };
            row()
                .key("desktop-body")
                .w_full()
                .h_full()
                .children(sidebar)
                .child(content)
        }
        Page::Settings => settings::settings_page(state, t, chrome, &kit, &mut layer),
    };
    layer.extend(state.chats.end());
    if (state.page == Page::Workspace || state.chat_composer_key().is_some())
        && state.open_menu.is_none()
        && let Some(popup) = crate::completion::popup(state)
        && let Some(width) =
            cx.layout_with(&state.composer_key("composer-box"), |rect| rect[2].round())
    {
        let compact = cx
            .layout_with("paseo-root", |rect| is_compact(rect[2]))
            .unwrap_or(false);
        let box_key = state.composer_key("composer-box");
        let prefix = state.composer_key("");
        layer.push(composer::autocomplete(
            state.settings.lang(),
            popup,
            width,
            compact,
            t,
            &box_key,
            &prefix,
        ));
    }
    let link_menu = crate::link_menu::menu(state, &kit, &mut layer);
    command_center::command_center(state, t, &kit, &mut layer);
    crate::sidebar_archive::overlay(state, t, &kit, &mut layer);
    crate::external_links::dialog(state, t, &kit, &mut layer);
    layer.extend(crate::workspace_switcher::hud(state, t));
    let compact = is_compact(chrome.window_width);
    onboarding::overlay(state, compact, t, &kit, &mut layer);
    if let Some(lightbox) = &state.compose.lightbox {
        composer::lightbox(
            state.settings.lang(),
            lightbox,
            cx.window_size(),
            t,
            &mut layer,
        );
    }
    add_project::overlay(state, t, &kit, &mut layer);
    crate::import_session_view::overlay(state, t, &kit, &mut layer);
    crate::sidebar_labels::manager_overlay(state, t, &kit, &mut layer);
    diagnostics::overlay(state, t, &kit, &mut layer);
    if let Some((workspace_id, _)) = &state.merge_toast {
        let id = workspace_id.clone();
        let lang = state.settings.lang();
        let message = crate::i18n::tr(lang, "PRがマージされました");
        let archive = crate::i18n::tr(lang, "アーカイブ");
        layer.push(
            col()
                .pin(Some(12.0), Some(48.0), Some(12.0), None)
                .items_center()
                .child(
                    crate::sidebar_archive::toast_card(t)
                        .key("git-merge-toast")
                        .role("alert")
                        .label(message)
                        .px(12.0)
                        .py(8.0)
                        .gap(8.0)
                        .child(text(message).font(type_scale::base()).color(t.foreground))
                        .child(action_button(
                            "git-merge-toast-archive",
                            archive,
                            archive,
                            true,
                            t.surface3,
                            t.foreground,
                            move |state, _| {
                                state.merge_toast = None;
                                crate::sidebar_archive::archive(state, &id);
                            },
                        )),
                ),
        );
    }
    if let Some(toast) = &state.compose.toast {
        layer.push(message_toast(toast, t));
    }
    let root = col()
        .key("paseo-root")
        .on_layout_tx(|state: &mut State, [_, _, width, _], tx| {
            if !crate::sidebar_archive::clear_hidden_selection(state, width) {
                tx.live_only();
            }
        })
        .on_mount(|state: &mut State, tx| {
            apply_fonts(state, tx);
            // Only the applied-family marker changed. Rune invalidates text layouts
            // itself if needed. Avoid rebuilding autofocus overlays on first paint.
            tx.live_only();
        })
        .on_pointer_move_local(crate::plugin_view::keep_pointer)
        .role("main")
        .label("Paseo desktop")
        .w_full()
        .h_full()
        .fill(t.surface0)
        .child(body)
        .children(link_menu);
    if state.plugin_rows.borrow().is_empty()
        && !state.requested_rows.is_empty()
        && let Some(wake) = &state.compose.waker
    {
        wake();
    }
    plugin_approval::overlay(state, t, &kit, &mut layer);
    settings::mcp_server::approval_prompt(state, t, &kit, &mut layer);
    crate::tab_menu::quit_dialog(state, t, &kit, &mut layer);
    state.browser_overlay_visible.set(!layer.is_empty());
    rune_kit::root(root, layer)
        .on_wheel(|state: &mut State, _, _| {
            state.attention.activity();
            false
        })
        .on_any_press(|state: &mut State, _, _, _| state.attention.activity())
        .on_window_focus(|state: &mut State, focused, tx| {
            crate::notifications::window_focus(state, focused, tx);
            // Notification delivery reads this flag outside the view. Rebuilding here
            // would repaint newly autofocused fields during the initial window focus.
            tx.live_only();
        })
}

/// The archive undo card stays at the bottom, including when the sidebar is hidden.
fn message_toast(toast: &crate::composer::Toast, t: &Theme) -> El {
    use crate::{icons, timeline::NoticeLevel};
    use paseo_plugin_ui::ToastVariant;
    let ink = |level| theme::notice_colors(t, level).1;
    let (glyph, border) = match toast.variant {
        ToastVariant::Default => (None, t.border),
        ToastVariant::Info => (
            Some((&icons::INFO, ink(NoticeLevel::Info))),
            ink(NoticeLevel::Info),
        ),
        ToastVariant::Success => (Some((&icons::CIRCLE_CHECK, t.foreground)), t.border),
        ToastVariant::Warning => {
            let ink = ink(NoticeLevel::Warning);
            (Some((&icons::TRIANGLE_ALERT, ink)), ink)
        }
        ToastVariant::Error => {
            let ink = ink(NoticeLevel::Error);
            (Some((&icons::TRIANGLE_ALERT, ink)), ink)
        }
    };
    col()
        .pin(Some(12.0), Some(48.0), Some(12.0), None)
        .items_center()
        .child(
            crate::sidebar_archive::toast_card(t)
                .key("app-toast")
                .role("alert")
                .label(toast.message.clone())
                .max_w(480.0)
                .px(14.0)
                .py(10.0)
                .gap(8.0)
                .border(1.0, border)
                .children(glyph.map(|(glyph, ink)| icon(glyph, metrics::ICON_MD).color(ink)))
                .child(
                    text(toast.message.clone())
                        .font(type_scale::base())
                        .color(t.foreground)
                        .shrink()
                        .min_w(0.0)
                        .wrap(),
                ),
        )
}

/// What the window's own controls take of the titlebar band.
#[derive(Clone, Copy)]
pub(crate) struct Chrome {
    window_width: f32,
    composer_lines: usize,
    editor_rows: Option<usize>,
    /// The trailing edge of the macOS traffic lights (0 where nothing is drawn there).
    leading: f32,
    /// The leading edge of the Windows caption buttons from the window's right edge (0 where
    /// nothing is drawn there).
    trailing: f32,
    /// The composer toolbar's width at the last layout, which picks how much of it shows.
    pub(crate) composer_toolbar: Option<f32>,
}

impl Chrome {
    /// Where a titlebar control may start: past the traffic lights, as upstream pads its window
    /// chrome by the lights' width plus 12 and pulls the toggle back by 8.
    pub(crate) fn content_start(self) -> f32 {
        if self.leading > 0.0 {
            self.leading.max(metrics::TRAFFIC_LIGHT_WIDTH) + 4.0
        } else {
            8.0
        }
    }

    /// The trailing padding of a titlebar row that otherwise keeps `pad`: past the Windows
    /// caption buttons, as upstream pads the region owning the top-right corner by their width.
    pub(crate) fn content_end(self, pad: f32) -> f32 {
        pad + self.trailing
    }

    /// The width of a pane's composer toolbar at the last layout, rounded like the focused
    /// composer's `composer_toolbar`, which picks how much of that toolbar shows.
    pub(crate) fn pane_toolbar_width(self, id: Option<u64>) -> Option<f32> {
        rune::memo::layout_with(&pane_key(id, "composer-toolbar"), |rect| rect[2].round())
    }
}

fn plugin_screen(
    state: &State,
    route: &crate::state::PluginScreenRoute,
    t: &Theme,
    chrome: Chrome,
) -> El {
    let lang = state.settings.lang();
    let (screen_title, body) = crate::plugin_view::screen_content(state, route, t);
    let item = crate::plugin_view::screen_sidebar_item(state, route);
    let title = item.map_or(screen_title, |item| item.title.clone());
    let sidebar_visible = state.sidebar_visible();
    let mut header = row()
        .key("plugin-screen-header")
        .role("toolbar")
        .label(title.clone())
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .pl(if sidebar_visible {
            12.0
        } else {
            chrome.content_start()
        })
        .pr(chrome.content_end(12.0))
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag();
    if !sidebar_visible {
        header.push_child(sidebar::sidebar_toggle(state, t));
        header.push_child(sidebar::connection_status(state, t));
    }
    if let Some(source) = item.and_then(|item| item.icon.as_ref()) {
        // Upstream `HeaderIconBadge`: a header button's slot without the button.
        header.push_child(
            el().key("plugin-screen-icon")
                .size(metrics::HEADER_BUTTON, metrics::HEADER_BUTTON)
                .center()
                .child(crate::plugin_icons::glyph(
                    state,
                    Some(source),
                    metrics::ICON_MD,
                    t.foreground_muted,
                )),
        );
    }
    header.push_child(
        text(title.clone())
            .key("plugin-screen-title")
            .font(type_scale::base_light())
            .color(t.foreground)
            .shrink()
            .truncate(),
    );
    header.push_child(el().grow(1.0));
    header.push_child(
        icon_button(
            "plugin-surface-close",
            &crate::icons::X,
            crate::i18n::tr(lang, "プラグインを閉じる"),
            metrics::HEADER_BUTTON,
            18.0,
            t.foreground_muted,
            t,
        )
        .help(crate::i18n::tr(lang, "閉じる"))
        .on_press(State::close_plugin_screen),
    );
    col()
        .key("plugin-screen")
        .role("region")
        .label(title)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0)
        .child(header)
        .children(error_banner(state, t))
        .children(body)
}

/// A square icon-only button: upstream's header toggles (26 pt) and toolbar buttons (28 pt).
pub(crate) fn icon_button(
    key: impl Into<String>,
    glyph: &'static Icon,
    label: impl Into<String>,
    size: f32,
    icon_size: f32,
    ink: Color,
    t: &Theme,
) -> El {
    let label = label.into();
    el().key(key)
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .size(size, size)
        .center()
        .radius(6.0)
        .hover_fill(t.interaction_highlight)
        .child(icon(glyph, icon_size).color(ink))
}

/// A labelled text button used by cards and banners until the composer and settings rows move
/// to their upstream controls.
pub(crate) fn action_button(
    key: impl Into<String>,
    visible_text: impl Into<String>,
    a11y_label: impl Into<String>,
    enabled: bool,
    fill: Color,
    ink: Color,
    handler: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let fill = if enabled { fill } else { fill.alpha(0.35) };
    let ink = if enabled { ink } else { ink.alpha(0.55) };
    let button = el()
        .key(key)
        .role("button")
        .label(a11y_label.into())
        .disabled(!enabled)
        .focusable(enabled)
        .h(32.0)
        .px(12.0)
        .center()
        .radius(8.0)
        .fill(fill)
        .child(
            text(visible_text.into())
                .font(type_scale::base_medium())
                .color(ink),
        );
    if enabled {
        button.on_press_tx(handler)
    } else {
        button
    }
}

/// The banner above the active content: the latest error, or else the offer of a host that refused the connection.
pub(crate) fn error_banner(state: &State, t: &Theme) -> Option<El> {
    if let Some(error) = &state.visible_error {
        return Some(banner(
            "visible-error",
            &error.title,
            &error.message,
            None,
            t,
            Some(dismiss_error),
        ));
    }
    let refusal = state.refusal.as_ref()?;
    let lang = state.settings.lang();
    let host = &refusal.host;
    let open = host.action.as_ref().map(|action| {
        let label = action.label.as_deref();
        let label = label.unwrap_or_else(|| tr(lang, "サインイン"));
        let url = action.url.clone();
        action_button(
            "refusal-action",
            label,
            label,
            true,
            t.accent,
            t.accent_foreground,
            move |state, _| crate::external_links::launch(state, &url),
        )
    });
    let entry = (host.password || host.invite).then(|| refusal_entry(refusal, lang, t));
    // The host words what only it knows about.
    let known = refusal_copy(&host.reason).filter(|_| host.action.is_none());
    let (title, message) = match known {
        Some((title, message)) => (tr(lang, title), tr(lang, message)),
        None => (tr(lang, "ホストに接続できません"), host.message.as_str()),
    };
    let actions = col().gap(8.).items_end().children(entry).children(open);
    Some(banner(
        "host-refusal",
        title,
        message,
        Some(actions),
        t,
        // It goes away with the connection: there is no other place to get in from.
        None,
    ))
}

/// Upstream `hostRefusal`: the title and what to do.
fn refusal_copy(reason: &str) -> Option<(&'static str, &'static str)> {
    Some(match reason {
        "password_required" => (
            "パスワードが必要です",
            "接続するにはこのホストのパスワードを入力してください。",
        ),
        "incorrect_password" => (
            "パスワードが正しくありません",
            "パスワードがこのホストによって拒否されました。",
        ),
        "auth_required" => (
            "招待が必要です",
            "このホストは招待されたアカウントのみ受け付けます。オーナーに招待を依頼してください。",
        ),
        "account_revoked" => (
            "アクセスが取り消されました",
            "オーナーがこのホストへのアクセスを削除しました。新しい招待をオーナーに依頼してください。",
        ),
        "invalid_credential" => (
            "デバイスを認識できません",
            "このホストはこのデバイスを認識できません。新しい招待をオーナーに依頼してください。",
        ),
        "invite_expired" => (
            "招待の期限が切れました",
            "この招待は無効になっています。新しい招待をオーナーに依頼してください。",
        ),
        "invalid_invite" => (
            "無効な招待リンク",
            "この招待リンクは使用できません。新しい招待をオーナーに依頼してください。",
        ),
        _ => return None,
    })
}

/// Where the user types the password or pastes an invitation.
fn refusal_entry(refusal: &crate::state::Refusal, lang: Lang, t: &Theme) -> El {
    let password = refusal.wants_password();
    let label = tr(
        lang,
        if password {
            "ホストのパスワードを入力"
        } else {
            "招待リンクを貼り付け"
        },
    );
    let mut input = TextInput::new(&refusal.entry)
        .label(label)
        .placeholder(label)
        .width(Some(260.))
        .text_style(type_scale::base())
        .invalid(refusal.error.is_some())
        .read_only(refusal.connecting)
        .on_submit(|state: &mut State, _| crate::state::submit_sign_in(state));
    if password {
        input = input.secure();
    }
    let input = input
        .on_edit(|state: &mut State| {
            let refusal = state.refusal.as_mut().expect("the banner shows a refusal");
            refusal.error = None;
            &mut refusal.entry
        })
        .build(&kit(t.dark))
        .key("refusal-entry");
    let connect = tr(lang, "接続する");
    let submit = action_button(
        "refusal-connect",
        if refusal.connecting {
            tr(lang, "接続中...")
        } else {
            connect
        },
        connect,
        !refusal.connecting,
        t.accent,
        t.accent_foreground,
        |state, _| crate::state::submit_sign_in(state),
    );
    let switch = (refusal.host.password && refusal.host.invite).then(|| {
        let label = tr(
            lang,
            if password {
                "招待リンクを貼り付け"
            } else {
                "パスワードを入力"
            },
        );
        action_button(
            "refusal-switch",
            label,
            label,
            !refusal.connecting,
            t.surface2,
            t.foreground,
            |state, _| {
                if let Some(refusal) = &mut state.refusal {
                    refusal.switch();
                }
            },
        )
    });
    col()
        .gap(4.)
        .child(
            row()
                .gap(8.)
                .center_y()
                .child(input)
                .child(submit)
                .children(switch),
        )
        .children(refusal.error.as_ref().map(|error| {
            text(error.clone())
                .key("refusal-error")
                .role("alert")
                .font(type_scale::sm())
                .color(t.status_danger)
        }))
}

fn banner(
    key: &'static str,
    title: &str,
    message: &str,
    action: Option<El>,
    t: &Theme,
    dismiss: Option<fn(&mut State)>,
) -> El {
    let label = format!("{title}: {message}");
    row()
        .key(key)
        .role("alert")
        .label(label)
        .w_full()
        .px(16.0)
        .py(10.0)
        .center_y()
        .gap(12.0)
        .fill(t.status_danger_tint)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title.to_owned())
                        .font(type_scale::base_medium())
                        .color(t.foreground),
                )
                .child(
                    text(message.to_owned())
                        .font(type_scale::base())
                        .color(t.foreground_muted)
                        .w_full()
                        .wrap(),
                ),
        )
        .children(action)
        .children(dismiss.map(|dismiss| {
            action_button(
                "dismiss-error",
                "閉じる",
                "Dismiss error",
                true,
                t.surface2,
                t.foreground,
                move |state, _| dismiss(state),
            )
        }))
}
