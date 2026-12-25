//! The menu of a link in a reply (upstream `components/markdown/link-menu`).

use std::path::PathBuf;

use rune::{El, PointerPress, el};
use rune_kit::{Kit, MenuItem, context_menu};

use crate::i18n::{tr, trf};
use crate::sidebar_actions::{
    LinkAction, LinkPath, describe_timeline_link, drain_link_copy, enter_link_workspace,
    open_agent_link, open_link_in_workspace, open_web_link, run_timeline_link,
};
use crate::state::{Page, State};
use crate::{file_links, icons};

/// A link whose menu is open.
#[derive(Clone)]
pub(crate) struct LinkMenu {
    host: Option<String>,
    target: String,
    /// Where the link's agent runs: its relative paths start there.
    cwd: Option<PathBuf>,
    /// The workspace of that agent.
    workspace: Option<String>,
    point: PointerPress,
    leads_to: Destination,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Web,
    /// An agent of this app.
    Agent,
    /// Another application, by the link's scheme.
    App,
    Path(LinkPath),
}

/// Opens the menu of a link at the press. A link the app does not follow has none.
pub(crate) fn open(
    state: &mut State,
    host: Option<String>,
    target: &str,
    cwd: Option<PathBuf>,
    workspace: Option<String>,
    point: PointerPress,
) {
    let leads_to = if file_links::is_web_link(target) {
        Some(Destination::Web)
    } else if crate::internal_link::parse_agent_link(target).is_some() {
        Some(Destination::Agent)
    } else if crate::external_links::classify(target).is_some() {
        Some(Destination::App)
    } else {
        describe_timeline_link(state, host.as_deref(), target, cwd.as_deref())
            .map(Destination::Path)
    };
    state.link_menu = leads_to.map(|leads_to| LinkMenu {
        host,
        target: target.to_owned(),
        cwd,
        workspace,
        point,
        leads_to,
    });
}

/// What the menu of a path offers, in upstream's order.
fn path_actions(state: &State, path: LinkPath) -> Vec<LinkAction> {
    use LinkAction::*;
    let file = !path.directory;
    // The file manager and the host's applications are out of reach of another machine.
    let local = path.same_host && state.row_actions.local;
    let wide = state.narrow_window.get() != Some(true);
    [
        (Open, file),
        (Side, file && path.same_host && wide),
        (Reveal, path.in_workspace),
        (Finder, local),
        (DefaultApp, local && file),
        (Download, file && path.same_host),
        (CopyPath, true),
        (CopyRelative, path.in_workspace),
    ]
    .into_iter()
    .filter_map(|(action, offered)| offered.then_some(action))
    .collect()
}

/// The open menu, on an anchor for the window's root.
pub(crate) fn menu(state: &State, kit: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let link = state
        .link_menu
        .as_ref()
        .filter(|_| state.page == Page::Workspace)?;
    let lang = state.settings.lang();
    let anchor = el().key("link-menu-anchor").absolute(0.0, 0.0);
    let mut menu =
        context_menu("link-menu", anchor, Some(link.point)).label(tr(lang, "リンクの操作"));
    let item = |key: &str, label: String, glyph| {
        MenuItem::new(label)
            .key(format!("link-menu-{key}"))
            .icon(glyph)
    };
    let copy = |url: &str| {
        let url = url.to_owned();
        item("copy", tr(lang, "リンクをコピー").to_owned(), &icons::COPY).on_select_tx(
            move |state: &mut State, tx| {
                state.link_menu = None;
                state.link_copy = Some(url.clone());
                drain_link_copy(state, tx);
            },
        )
    };
    match link.leads_to {
        Destination::Web => {
            if state.selected_workspace().is_some() {
                let (host, url) = (link.host.clone(), link.target.clone());
                let label = tr(lang, "Paseoで開く").to_owned();
                menu = menu.item(item("browser", label, &icons::GLOBE).on_select(
                    move |state: &mut State| {
                        state.link_menu = None;
                        open_link_in_workspace(state, host.as_deref(), &url);
                    },
                ));
            }
            let url = link.target.clone();
            let label = tr(lang, "既定のブラウザーで開く").to_owned();
            menu = menu
                .item(item("open", label, &icons::EXTERNAL_LINK).on_select(
                    move |state: &mut State| {
                        state.link_menu = None;
                        open_web_link(state, &url);
                    },
                ))
                .item(copy(&link.target));
        }
        Destination::Agent => {
            let url = link.target.clone();
            let label = tr(lang, "Paseoで開く").to_owned();
            menu = menu
                .item(
                    item("open", label, &icons::GLOBE).on_select(move |state: &mut State| {
                        state.link_menu = None;
                        open_agent_link(state, &url);
                    }),
                )
                .item(copy(&link.target));
        }
        Destination::App => {
            let url = link.target.clone();
            let label = tr(lang, "外部アプリで開く").to_owned();
            menu = menu
                .item(item("open", label, &icons::EXTERNAL_LINK).on_select(
                    move |state: &mut State| {
                        state.link_menu = None;
                        crate::external_links::open(state, &url);
                    },
                ))
                .item(copy(&link.target));
        }
        Destination::Path(path) => {
            let actions = path_actions(state, path);
            let mut opens = false;
            for action in actions {
                let (key, label, glyph) = match action {
                    LinkAction::Open => (
                        "open",
                        tr(lang, "ファイルを開く").to_owned(),
                        &icons::FILE_TEXT,
                    ),
                    LinkAction::Side => {
                        ("side", tr(lang, "横に開く").to_owned(), &icons::PANEL_RIGHT)
                    }
                    LinkAction::Reveal => (
                        "reveal",
                        tr(lang, "ファイル一覧で表示").to_owned(),
                        icons::named("folder-tree"),
                    ),
                    LinkAction::Finder => (
                        "finder",
                        trf(lang, "{0}で表示", &[crate::editors::FILE_MANAGER.1]),
                        &icons::FOLDER_OPEN,
                    ),
                    LinkAction::DefaultApp => (
                        "default-app",
                        tr(lang, "既定のアプリで開く").to_owned(),
                        &icons::EXTERNAL_LINK,
                    ),
                    LinkAction::Download => (
                        "download",
                        tr(lang, "ダウンロード").to_owned(),
                        &icons::DOWNLOAD,
                    ),
                    LinkAction::CopyPath => {
                        ("copy", tr(lang, "パスをコピー").to_owned(), &icons::COPY)
                    }
                    LinkAction::CopyRelative => (
                        "copy-relative",
                        tr(lang, "相対パスをコピー").to_owned(),
                        &icons::COPY,
                    ),
                };
                if opens && !action.opens() {
                    menu = menu.separator();
                }
                opens = action.opens();
                let (host, target) = (link.host.clone(), link.target.clone());
                let (cwd, workspace) = (link.cwd.clone(), link.workspace.clone());
                menu = menu.item(item(key, label, glyph).on_select_tx(
                    move |state: &mut State, tx| {
                        state.link_menu = None;
                        if action.opens() {
                            enter_link_workspace(state, workspace.as_deref(), &target);
                        }
                        run_timeline_link(state, host.as_deref(), &target, cwd.as_deref(), action);
                        drain_link_copy(state, tx);
                    },
                ));
            }
        }
    }
    Some(
        menu.on_close(|state: &mut State| state.link_menu = None)
            .build(kit, layer),
    )
}
