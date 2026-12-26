//! Native Rune desktop application shell for Paseo.
//!
//! Responsibility: own the desktop process's reusable state, view function, daemon
//! bridge startup, and startup entry point. Headless scenes keep deterministic mock
//! state; the real app connects to or starts a daemon on a dedicated bridge thread.
//!
//! MVP boundary: plugin client execution is confined to dedicated worker threads. Network,
//! agent, daemon, Boa, and blocking work must never move onto the Rune UI thread.
// Only the macOS native webview module may opt out.
#![deny(unsafe_code)]

mod accounts;
mod acp_provider_catalog;
mod agent_chat;
mod agent_profile_appearance;
mod agent_usage;
mod app_icon;
mod archive_warnings;
mod autocomplete;
pub mod bridge;
mod bridge_composer;
mod bridge_sidebar;
mod browser;
pub(crate) mod browser_automation;
pub mod browser_proxy;
mod browser_tabs;
pub mod browser_webview;
mod code_keys;
mod command_center;
mod completion;
pub mod composer;
pub mod daemon_host;
mod diagnostics;
mod diff_highlight;
pub mod document_frame;
mod editors;
mod explorer;
mod external_links;
mod file_dialog;
mod file_find;
mod file_links;
mod file_panels;
mod find;
mod forge_url;
mod front_matter;
mod host_appearance;
pub mod i18n;
pub mod icons;
mod import_session;
mod import_session_view;
pub mod internal_link;
mod link_menu;
mod live;
mod locale_time;
mod markdown_html;
mod mcp_apps;
mod model_browser;
mod notifications;
mod plugin_bundle_cache;
mod plugin_composer;
#[cfg(test)]
mod plugin_composer_tests;
mod plugin_composers;
mod plugin_funding;
mod plugin_icons;
mod plugin_notifications;
mod plugin_panel;
mod plugin_shortcuts;
mod plugin_sidebar_view;
mod plugin_themes;
mod plugin_view;
mod preferences;
mod project_icons;
mod provider_catalog_cache;
mod pull_request;
mod qr;
mod remote_agent_view;
mod review;
mod scenes;
pub mod schedules;
mod shortcuts;
#[cfg(test)]
mod shortcuts_tests;
mod sidebar_actions;
mod sidebar_archive;
mod sidebar_labels;
mod sidebar_layout;
#[cfg(test)]
mod sidebar_layout_tests;
pub mod sidebar_model;
mod sidebar_project_menu;
mod sidebar_rows;
pub mod state;
mod tab_menu;
mod terminal;
mod terminal_links;
#[doc(hidden)]
pub mod test_support;
pub mod theme;
mod theme_variants;
pub mod timeline;
pub mod timeline_cache;
mod timeline_images;
pub mod timeline_transform;
#[cfg(test)]
mod timeline_transform_tests;
mod tracks;
#[cfg(test)]
mod tracks_tests;
mod updates;
mod view;
mod vim;
mod workspace_switcher;

use std::sync::atomic::{AtomicUsize, Ordering};

use rune::{App, AppSpec, Cx, El, Key, KeyEvent, Titlebar, Tx};

pub use state::State;

/// Rune routes previews from the root down, stopping at modal boundaries. Give the
/// sidebar first refusal before the focused composer can interrupt a running agent.
pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    state.plugin_icons.begin_frame(cx.env().scale);
    state.compose.frame_images.begin_frame();
    plugin_shortcuts::begin_frame(state);
    plugin_icons::with_frame(state, || view::view(state, cx)).on_key_preview(
        |state: &mut State, event, tx| {
            state.attention.activity();
            if state.support.dialog.is_some() {
                return support_key(state, event, tx);
            }
            if state.import_session.is_some() {
                return false;
            }
            // A focused terminal takes the keyboard. As upstream, only ⌘ chords on macOS and
            // Ctrl+Shift chords stay app shortcuts, and the one that finds.
            if terminal::focused(tx)
                && !shortcuts::finds(state, event, tx)
                && !(event.mods.ctrl && event.mods.shift)
                && !(cfg!(target_os = "macos") && event.mods.cmd)
            {
                return false;
            }
            if shortcuts::preview(state, event, tx) {
                return true;
            }
            let input_key = state
                .selected_composer_key()
                .map(|owner| state.composer_input_key(&owner));
            if event.key != Key::Escape
                || !input_key
                    .as_deref()
                    .is_some_and(|input_key| tx.focus_within(input_key))
            {
                return false;
            }
            state.open_menu.take().is_some()
                || state.command_center.take().is_some()
                || sidebar_rows::on_key(state, event, tx)
        },
    )
}

/// The sans family stack: the bundled Inter for Latin text, then Hiragino Kaku Gothic ProN for
/// Japanese. Upstream's web UI draws `system-ui`, where macOS's CoreText cascade sets Japanese
/// in Hiragino W3 at regular weights and W6 at bold ones. Left to the system fallback, Rune loads
/// Hiragino Sans (W0-W9) and CSS weight matching takes W4 for 400, a step heavier than upstream.
/// ProN ships only W3 and W6, so the same matching picks W3 up to 500 and W6 above, as
/// upstream's text does. Where the family is absent (Linux, Windows) the stack skips it and
/// Japanese text keeps the platform's fallback for its language (`state::apply_language`).
pub const SANS_FAMILIES: &str = "Inter, Hiragino Kaku Gothic ProN";

/// The sans stack for Japanese text on Windows. `system-ui` is Yu Gothic UI there, but Rune's
/// fallback prefers Yu Gothic, the document face with full-width kana in the same font files.
const WINDOWS_JAPANESE_SANS_FAMILIES: &str = "Inter, Yu Gothic UI";

/// The sans stack for text in `language`. Only Japanese names a Windows family, so Chinese and
/// Korean text keep their own fallback fonts.
fn sans_families(windows: bool, language: Option<&str>) -> &'static str {
    let japanese = language.is_some_and(|tag| tag == "ja" || tag.starts_with("ja-"));
    if windows && japanese {
        WINDOWS_JAPANESE_SANS_FAMILIES
    } else {
        SANS_FAMILIES
    }
}

/// Builds the application specification, including deterministic headless scenes.
pub fn spec() -> AppSpec<State> {
    AppSpec::<State> {
        scenes: scenes::SCENES,
        on_key: Some(on_key),
        poll: Some(|state, seconds, tx| {
            let expired = sidebar_actions::expire_git_successes(state, seconds, tx);
            poll_ui(state, seconds, tx) || expired
        }),
        families: (SANS_FAMILIES, "ui-monospace"),
        ..AppSpec::new("Paseo", (1280.0, 800.0), State::default, view)
    }
}

fn poll_ui(state: &mut State, seconds: f64, tx: &mut Tx) -> bool {
    shortcuts::expire(state, seconds);
    let badges_changed = shortcuts::poll_badges(state, seconds);
    let expired = state.timeline_copy.expire(seconds);
    let math_changed = view::session::math_changed();
    let images_changed = state
        .compose
        .markdown_images
        .poll(&state.compose.image_cache)
        | state
            .compose
            .plugin_media_images
            .poll(&state.compose.image_cache)
        | state.compose.frame_images.poll(&state.compose.image_cache);
    let file_images = state.poll_file_images();
    let file_scroll = state.poll_file_scroll(tx);
    let file_saved = state.poll_autosave(seconds, tx);
    let fonts_changed = view::poll_fonts(state, tx);
    workspace_switcher::poll(state, seconds, tx)
        || expired
        || math_changed
        || images_changed
        || file_images
        || badges_changed
        || file_scroll
        || file_saved
        || fonts_changed
}

fn focus_on_defer(response: rune::QuitResponse, tx: &mut rune::Tx) -> rune::QuitResponse {
    // Rune may ask a minimized primary window first, even for a project window's edits.
    if response == rune::QuitResponse::Defer
        && let Some(key) = tx.window_key()
    {
        tx.focus_window(key.to_owned());
    }
    response
}

/// The Rune app for `spec` with the window options the real app and headless snapshots share:
/// the app's own titlebar and upstream's text rendering. Upstream's Electron shell sets
/// `-webkit-font-smoothing: antialiased` (and its GPUI shell turns glyph dilation off to match),
/// which is Rune's `FontSmoothing::Off` on macOS; elsewhere Rune's default already draws without
/// dilation, as Chromium does there.
pub fn app(spec: AppSpec<State>) -> App<State> {
    let app = App::new(spec)
        .titlebar(titlebar())
        .on_close_request(|state, tx| {
            match focus_on_defer(tab_menu::request_window_close(state), tx) {
                rune::QuitResponse::Quit => rune::CloseResponse::Close,
                rune::QuitResponse::Defer => rune::CloseResponse::Defer,
            }
        })
        .on_quit_request(|state, tx| focus_on_defer(tab_menu::request_quit(state), tx))
        .on_ime(terminal::on_ime)
        .on_modifiers(|state, mods, tx| {
            shortcuts::badge_modifiers(state, mods, tx);
            workspace_switcher::modifiers(state, mods, tx);
        })
        .on_focus(|state, focused, _| {
            if !focused {
                state.switcher = None;
                state.badge_hold = Default::default();
                state.sidebar_numbers = false;
                state.shortcut_capture = None;
                state.shortcut_pending = None;
                state.shortcut_mismatch = false;
            }
        });
    #[cfg(target_os = "macos")]
    let app = app.font_smoothing(rune::FontSmoothing::Off);
    app
}

/// The window's own titlebar: the app draws the 36 pt band, the sidebar running up under the
/// macOS traffic lights, which sit inset inside it as upstream's Electron window places them.
pub fn titlebar() -> Titlebar {
    let (x, y) = theme::metrics::TRAFFIC_LIGHTS;
    Titlebar::new(theme::metrics::HEADER_HEIGHT).traffic_lights(x, y)
}

fn support_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape {
        diagnostics::close(state);
        return true;
    }
    // Use the same modal guard as the command center, including ⌘W.
    shortcuts::on_key(state, event, tx)
}

/// Shortcuts no focused control claimed: ⌘B toggles the sidebar, ⌘E the explorer, ⌘K the 検索 overlay, ⌘N
/// starts a new workspace (upstream `workspace-new-cmd-n-mac`, not while 検索 is open), ⌘L
/// focuses the composer (`paseo/message-input.focus`) and Escape interrupts the selected agent
/// (`paseo/agent.interrupt`), as upstream's do.
fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if state.support.dialog.is_some() {
        return support_key(state, event, tx);
    }
    if state.import_session.is_some() {
        if event.key == Key::Escape {
            import_session::close(state);
            return true;
        }
        return false;
    }
    if event.key == Key::Escape && (state.open_menu.is_some() || state.command_center.is_some()) {
        return false;
    }
    if shortcuts::on_key(state, event, tx) || sidebar_rows::on_key(state, event, tx) {
        return true;
    }
    if shortcuts::matches(shortcuts::COMPOSER, state, event, tx)
        && run_fallback(shortcuts::COMPOSER, state, tx)
    {
        return true;
    }
    if event.key == Key::Escape
        && (completion::key(state, event, tx)
            || (state.page == state::Page::Workspace && composer::exit_fullscreen(state)))
    {
        return true;
    }
    [
        shortcuts::INTERRUPT,
        shortcuts::NEW_WORKSPACE,
        shortcuts::SIDEBAR,
        shortcuts::COMMAND_CENTER,
    ]
    .into_iter()
    .any(|id| shortcuts::matches(id, state, event, tx) && run_fallback(id, state, tx))
}

fn fallback_enabled(id: &str, state: &State, tx: &Tx) -> bool {
    use shortcuts::*;
    match id {
        ARCHIVE | UNDO => sidebar_rows::shortcuts_enabled(state, tx),
        COMPOSER => {
            state.command_center.is_none()
                && (state.page == state::Page::Workspace && state.selected_composer_key().is_some()
                    || state.chat_composer_key().is_some()
                    || state.front_chat().is_some())
        }
        INTERRUPT => interrupt_enabled(state),
        NEW_WORKSPACE => state.page != state::Page::Settings && state.command_center.is_none(),
        SIDEBAR => state.page == state::Page::Workspace,
        COMMAND_CENTER => true,
        _ => false,
    }
}

/// Escape interrupts the agent of the plugin's chat in use, or the one the main pane shows: the
/// remote view's agent while one is shown, otherwise the selected local agent.
fn interrupt_enabled(state: &State) -> bool {
    if state.chat_composer_key().is_some() {
        if let Some(remote) = state.active_remote() {
            return remote.session.status.can_interrupt();
        }
        return composer::can_withdraw(state)
            || state
                .composer_agent()
                .is_some_and(|agent| agent.status.can_interrupt());
    }
    if state.page != state::Page::Workspace {
        return false;
    }
    if let Some(remote) = state.remote_agent.as_ref() {
        return remote.session.status.can_interrupt();
    }
    matches!(state.active_tab, state::ActiveTab::Agent)
        && (composer::can_withdraw(state)
            || state
                .selected_agent()
                .is_some_and(|agent| agent.status.can_interrupt()))
}

fn run_fallback(id: &str, state: &mut State, tx: &mut Tx) -> bool {
    use shortcuts::*;
    if !fallback_enabled(id, state, tx) {
        return false;
    }
    match id {
        ARCHIVE => {
            if !tx.key_repeat() {
                sidebar_archive::shortcut(state);
            }
        }
        UNDO => return sidebar_archive::undo(state),
        COMPOSER => {
            if state.chat_composer_key().is_none()
                && let Some(chat) = state.front_chat()
            {
                state.focus_chat(chat);
            }
            let Some(owner) = state.selected_composer_key() else {
                return false;
            };
            let key = state.composer_input_key(&owner);
            tx.focus(&key, false);
        }
        INTERRUPT => state::interrupt_selected_agent(state),
        NEW_WORKSPACE => sidebar_actions::new_workspace(state),
        SIDEBAR => state::toggle_sidebar(state),
        COMMAND_CENTER => sidebar_actions::toggle_command_center(state),
        _ => return false,
    }
    true
}

static HOME_OVERRIDE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

fn home_override_from_args(
    args: impl IntoIterator<Item = String>,
) -> Result<(Option<String>, Vec<String>), String> {
    let mut args = args.into_iter();
    let mut home = None;
    let mut rune_args = Vec::new();
    while let Some(arg) = args.next() {
        let value = if arg == "--home" {
            args.next().filter(|path| !path.starts_with("--"))
        } else if let Some(path) = arg.strip_prefix("--home=") {
            Some(path.to_owned())
        } else {
            rune_args.push(arg);
            continue;
        };
        home = Some(
            value
                .filter(|path| !path.is_empty())
                .ok_or("--home requires a path")?,
        );
    }
    Ok((home, rune_args))
}

#[cfg(test)]
#[test]
fn interrupt_fallback_follows_the_remote_agent_when_its_view_is_shown() {
    let mut state = State::default();
    state
        .agent_by_id_mut("agent-claude")
        .expect("selected mock agent")
        .status = state::AgentStatus::Idle;
    assert!(!interrupt_enabled(&state));
    state.open_remote_agent("remote", "agent-review");
    state
        .remote_agent
        .as_mut()
        .expect("remote view")
        .session
        .status = state::AgentStatus::Streaming;
    assert!(interrupt_enabled(&state));
    state
        .remote_agent
        .as_mut()
        .expect("remote view")
        .session
        .status = state::AgentStatus::Idle;
    assert!(!interrupt_enabled(&state));
    state
        .agent_by_id_mut("agent-claude")
        .expect("selected mock agent")
        .status = state::AgentStatus::Streaming;
    assert!(
        !interrupt_enabled(&state),
        "the displayed remote view ignores the local agent behind it"
    );
}

#[cfg(test)]
#[test]
fn home_override_preserves_rune_flags() {
    let parse = |args: &[&str]| home_override_from_args(args.iter().map(|s| s.to_string()));
    assert_eq!(parse(&[]).unwrap(), (None, vec![]));
    for args in [vec!["--home", "~/my state"], vec!["--home=~/my state"]] {
        let (home, rest) = home_override_from_args(
            ["--scene", "demo"]
                .into_iter()
                .chain(args)
                .chain(["--help"])
                .map(String::from),
        )
        .unwrap();
        assert_eq!(home.as_deref(), Some("~/my state"));
        assert_eq!(rest, ["--scene", "demo", "--help"]);
    }
}

#[cfg(test)]
#[test]
fn home_override_requires_a_path() {
    for args in [
        vec!["--home"],
        vec!["--home="],
        vec!["--home", ""],
        vec!["--home", "--help"],
    ] {
        assert!(home_override_from_args(args.into_iter().map(String::from)).is_err());
    }
}

const ENV_DUMP_FLAG: &str = "--paseo-print-shell-env";

#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn should_probe_shell_env(skip: Option<&str>, imported: Option<&str>, args: &[String]) -> bool {
    skip != Some("1")
        && imported != Some("1")
        && !args
            .iter()
            .any(|arg| arg == "--snap" || arg.starts_with("--snap="))
}

#[test]
fn shell_env_probe_guards() {
    assert!(should_probe_shell_env(None, None, &[]));
    assert!(should_probe_shell_env(
        Some("0"),
        Some("0"),
        &["--snapshot".into()]
    ));
    assert!(!should_probe_shell_env(Some("1"), None, &[]));
    assert!(!should_probe_shell_env(None, Some("1"), &[]));
    for flag in ["--snap", "--snap=out.png"] {
        assert!(!should_probe_shell_env(None, None, &[flag.into()]));
    }
}

#[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
fn load_shell_env(args: &[String]) {
    if !should_probe_shell_env(
        std::env::var("PASEO_SKIP_SHELL_ENV").ok().as_deref(),
        std::env::var("PASEO_SHELL_ENV_IMPORTED").ok().as_deref(),
        args,
    ) {
        return;
    }
    let Some(hooks) = daemon_host::installed().and_then(|host| host.shell_env) else {
        return;
    };
    let result = std::thread::Builder::new()
        .name("login-shell".into())
        .spawn(move || {
            let exe = std::env::current_exe()
                .ok()?
                .into_os_string()
                .into_string()
                .ok()?;
            (hooks.load)(vec![exe, ENV_DUMP_FLAG.into()]).then_some(())
        })
        .ok()
        .and_then(|thread| thread.join().ok().flatten());
    if result.is_none() {
        eprintln!("paseo-desktop: warning: login shell failed, keeping inherited environment");
    }
}

/// Starts the real Rune application. The bridge hooks are deliberately absent from
/// [`spec`] so headless scenes and tests cannot start network or daemon work.
pub fn start_with(
    args: impl IntoIterator<Item = String>,
    host: daemon_host::DesktopHost,
) -> Result<(), String> {
    let args: Vec<_> = args.into_iter().collect();
    if let [flag, marker] = args.as_slice()
        && flag == ENV_DUMP_FLAG
    {
        if let Some(hooks) = host.shell_env {
            (hooks.print)(marker);
        }
        return Ok(());
    }
    let (home, mut rune_args) = home_override_from_args(args)?;
    let mut pending_agent_link = None;
    rune_args.retain(|arg| {
        if let Some(link) = internal_link::parse_agent_link(arg) {
            pending_agent_link = Some(link);
            false
        } else {
            true
        }
    });
    daemon_host::install(host)?;
    HOME_OVERRIDE
        .set(home)
        .map_err(|_| "desktop already started")?;
    // Explicit App::args enables tooling even in release. Keep Rune's default
    // process handling there, where it leaves application arguments alone.
    let headless = if cfg!(debug_assertions) {
        rune::tooling::Args::parse_from(rune_args.clone()).headless()
    } else {
        rune::is_headless()
    };
    let app = if headless {
        app(spec())
    } else {
        #[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
        load_shell_env(&rune_args);
        app_icon::install();
        // Dynamic Rune windows otherwise keep the event loop alive after the
        // primary (which owns any managed daemon) closes.
        browser_tabs::install(live_app(), move || {
            let mut state = State::default();
            state.pending_agent_link = pending_agent_link;
            state
        })
        .on_open_url(|state, url, _| {
            if let Some(link) = internal_link::parse_agent_link(url) {
                state.pending_agent_link = Some(link);
                internal_link::resolve(state);
            }
        })
        .on_close(|_, tx| tx.quit())
    };
    let app = if cfg!(debug_assertions) {
        app.args(rune_args)
    } else {
        app
    };
    app.run();
    Ok(())
}

fn live_app() -> App<State> {
    let mut spec = spec();
    spec.setup = Some(live::setup);
    spec.poll = Some(|state, seconds, tx| {
        let loaded = state.projects_loaded;
        let changed = live::poll(state, seconds, tx);
        if changed {
            internal_link::resolve(state);
            state.follow_clicked_terminal();
        }
        // Projects can arrive independently, after the initial directory.
        if changed
            && state.projects_loaded
            && (!loaded
                || state.projects.iter().any(|p| {
                    !p.view_key.is_empty()
                        && !state.sidebar_order.project_order.contains(&p.view_key)
                }))
        {
            state.sync_sidebar_order();
        }
        poll_ui(state, seconds, tx) || changed
    });
    app(spec).on_quit_cleanup(live::QUIT_DEADLINE, live::quit_cleanup)
}

fn project_window(
    app: App<State>,
    guard: tab_menu::QuitGuard,
    project: String,
    workspace_id: Option<String>,
) -> rune::WindowSpec<State> {
    static NEXT_WINDOW: AtomicUsize = AtomicUsize::new(1);
    let key = format!("project-{}", NEXT_WINDOW.fetch_add(1, Ordering::Relaxed));
    let app = browser_tabs::install(app, move || {
        let mut state = State::for_project_window(project, workspace_id);
        state.quit_guard = guard;
        state
    })
    .on_close(live::disconnect_bridge);
    rune::WindowSpec::from_app(key, app)
}

#[cfg(test)]
mod sidebar_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod timeline_perf_tests;

#[cfg(test)]
#[path = "../../../tests/support/paths.rs"]
mod test_paths;
