use super::*;
use crate::state::ServerInfoView;
use std::sync::mpsc::{Receiver, channel};

fn entry(path: &str, kind: Kind, size: u64, date: &str) -> Entry {
    Entry {
        path: path.into(),
        name: path.rsplit('/').next().unwrap().into(),
        kind,
        size,
        modified_at: date.into(),
    }
}

fn root() -> Listing {
    Listing::Loaded(vec![
        entry("Beta", Kind::File, 5, "2024"),
        entry("z", Kind::Directory, 0, "2021"),
        entry("alpha", Kind::File, 2, "2027"),
        entry(".env", Kind::File, 3, "2026"),
    ])
}

fn names(model: &Model) -> Vec<String> {
    visible_rows(model).into_iter().map(|r| r.name).collect()
}

#[test]
fn sorted_tree_and_inline_drafts() {
    let mut m = Model::default();
    m.listings.insert(ROOT.into(), root());
    m.listings.insert(
        "z".into(),
        Listing::Loaded(vec![entry("z/a", Kind::File, 0, "")]),
    );
    m.expanded.insert("z".into());
    assert_eq!(names(&m), ["z", "a", ".env", "alpha", "Beta"]);
    m.sort = Sort::Size;
    assert_eq!(names(&m), ["z", "a", "Beta", ".env", "alpha"]);
    m.sort = Sort::Modified;
    assert_eq!(names(&m), ["z", "a", "alpha", ".env", "Beta"]);
    m.show_hidden = false;
    m.draft = Some(Draft::Create {
        parent: "z".into(),
        kind: Kind::Directory,
        text: "new".into(),
    });
    assert_eq!(names(&m), ["z", "new", "a", "alpha", "Beta"]);
    let rows = visible_rows(&m);
    assert!(rows[0].expanded && rows[1].editing);
    assert_eq!(rows[1].depth, 1);
    m.draft = Some(Draft::Rename {
        path: "z/a".into(),
        text: "edit".into(),
    });
    assert_eq!(names(&m), ["z", "edit", "alpha", "Beta"]);
    assert_eq!(visible_rows(&m)[1].path, "z/a");
}

fn fixture() -> (State, Receiver<BridgeCommand>) {
    let (tx, rx) = channel();
    let mut s = State::default();
    s.live_mode = true;
    s.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    s.server_info = Some(ServerInfoView {
        features: ["fsEntryOps".into()].into(),
        ..Default::default()
    });
    s.bridge_commands = Some(tx);
    (s, rx)
}

fn listing(rx: &Receiver<BridgeCommand>, expected: &str) -> u64 {
    rx.try_iter()
        .find_map(|cmd| match cmd {
            BridgeCommand::ExplorerList {
                path, generation, ..
            } => {
                assert_eq!(path, expected);
                Some(generation)
            }
            _ => None,
        })
        .expect("listing request")
}

#[test]
fn a_download_goes_where_the_user_chose() {
    let (mut state, rx) = fixture();
    let workspace = state.explorer_workspace().unwrap();
    // Another workspace may be selected by the time the dialog closes.
    state.selected_workspace = "elsewhere".into();
    state.explorer_download_to(workspace.clone(), "src/test.txt", "copy.txt".into());
    assert!(!state.explorers[&workspace.0].mutations.is_empty());
    let BridgeCommand::ExplorerDownload {
        workspace: id,
        path,
        destination,
        ..
    } = rx.try_recv().unwrap()
    else {
        panic!("expected download")
    };
    assert_eq!((id, path.as_str()), (workspace.0.clone(), "src/test.txt"));
    assert_eq!(destination, std::path::Path::new("copy.txt"));

    // Outside the workspace the daemon reads from the filesystem root, or from home.
    for (outside, root) in [("/tmp/report.csv", "/"), ("~/report.csv", "~")] {
        state.explorer_download_to(workspace.clone(), outside, "copy.csv".into());
        let BridgeCommand::ExplorerDownload { cwd, path, .. } = rx.try_recv().unwrap() else {
            panic!("expected download")
        };
        assert_eq!((cwd.as_str(), path.as_str()), (root, outside));
    }
}

#[test]
fn changes_refresh_on_selection_button_and_workspace_update_is_independent_of_tree() {
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    s.toggle_explorer();
    let tree_request = listing(&rx, ROOT);
    let next_changes = || {
        rx.try_iter().find_map(|command| match command {
            BridgeCommand::ExplorerChanges {
                workspace,
                generation,
                ..
            } => {
                assert_eq!(workspace, id);
                Some(generation)
            }
            _ => None,
        })
    };
    s.select_explorer_tab(ExplorerTab::Changes);
    assert_eq!(s.explorer_tab(), ExplorerTab::Changes);
    let first = next_changes().unwrap();
    s.explorer_refresh();
    let second = next_changes().unwrap();
    s.apply_explorer(&id, ROOT, tree_request, Ok(ExplorerReply::Listed(vec![])));
    s.apply_explorer(
        &id,
        ROOT,
        second,
        Ok(ExplorerReply::Changes {
            files: vec![],
            diff_too_large: false,
            subscribed: false,
        }),
    );
    s.apply_explorer(&id, ROOT, first, Err("stale".into()));
    let model = s.explorer_model().unwrap();
    assert_eq!(model.changes, Some(Ok(vec![])));
    assert_eq!(model.listings[ROOT], Listing::Loaded(vec![]));
    s.apply_explorer("elsewhere", ROOT, 0, Ok(ExplorerReply::CheckoutUpdated));
    assert!(next_changes().is_none());
    s.apply_explorer(&id, ROOT, 0, Ok(ExplorerReply::CheckoutUpdated));
    let third = next_changes().unwrap();
    s.apply_explorer(&id, ROOT, third, Err("Not a git repository".into()));
    assert_eq!(
        s.explorer_model().unwrap().changes,
        Some(Err("Not a git repository".into()))
    );
    s.select_explorer_tab(ExplorerTab::Files);
    s.apply_explorer(&id, ROOT, 0, Ok(ExplorerReply::CheckoutUpdated));
    assert!(next_changes().is_none());
}

#[test]
fn changes_compare_every_change_until_another_comparison_is_chosen() {
    use paseo_protocol::CheckoutDiffMode::{All, Base, Uncommitted};
    let (mut s, rx) = fixture();
    let requested = || {
        rx.try_iter().find_map(|command| match command {
            BridgeCommand::ExplorerChanges { mode, .. } => Some(mode),
            _ => None,
        })
    };
    // An older daemon only compares the working tree.
    s.open_changes();
    assert_eq!(requested(), Some(Uncommitted));
    let server = s.server_info.as_mut().unwrap();
    server.features.insert("checkoutDiffAll".into());
    s.explorer_refresh();
    assert_eq!(requested(), Some(All));
    s.select_diff_comparison(Base);
    assert_eq!(requested(), Some(Base));
    assert!(s.explorer_model().unwrap().changes.is_none());
    s.select_diff_comparison(Base);
    assert_eq!(requested(), None);
}

#[test]
fn an_empty_comparison_leads_to_the_one_with_changes() {
    use paseo_protocol::CheckoutDiffMode::{All, Base, Uncommitted};
    let (mut s, rx) = fixture();
    let features = &mut s.server_info.as_mut().unwrap().features;
    features.insert("checkoutDiffAll".into());
    let id = s.selected_workspace.clone();
    let ws = s.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
    ws.git = Some(crate::state::GitSummary {
        is_dirty: true,
        ahead_of_base: 2,
        ..Default::default()
    });
    s.open_changes();
    assert_eq!((s.diff_comparison(), s.other_comparison()), (All, None));
    s.select_diff_comparison(Base);
    assert_eq!(s.other_comparison(), Some(Uncommitted));
    s.select_diff_comparison(Uncommitted);
    assert_eq!(s.other_comparison(), Some(Base));
    // Whitespace may be what is hidden, so the other comparison is no better guess.
    rx.try_iter().for_each(drop);
    s.toggle_diff_whitespace();
    assert_eq!(s.other_comparison(), None);
    assert!(rx.try_iter().any(|command| matches!(
        command,
        BridgeCommand::ExplorerChanges {
            ignore_whitespace: true,
            ..
        }
    )));
}

#[test]
fn uncommitted_changes_are_discarded_after_a_confirmation() {
    use paseo_protocol::CheckoutDiffMode::Uncommitted;
    let (tx, rx) = channel();
    let mut s = State::default();
    crate::scenes::working_diff_scene(&mut s);
    s.live_mode = true;
    s.bridge_commands = Some(tx);
    s.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    s.server_info = Some(ServerInfoView {
        features: ["checkoutDiffAll".into(), "checkoutDiscardChanges".into()].into(),
        ..Default::default()
    });
    assert!(!s.can_discard_changes());
    s.explorer_model_mut().comparison = Uncommitted;
    let id = s.selected_workspace.clone();
    let mut rt = rune::Runtime::new(s, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    // A deleted file has nothing to open, but it can be restored.
    let ([x, y, w, h], _) = rt.presented("explorer-change-config/dev.env").unwrap();
    rt.secondary_down(x + w / 2., y + h / 2.);
    rt.secondary_up(x + w / 2., y + h / 2.);
    rt.frame(0.2);
    assert!(rt.find("changes-open-file").is_none());
    rt.click("changes-discard-file");
    rt.frame(0.4);
    let discarded = || {
        rx.try_iter().find_map(|command| match command {
            BridgeCommand::ExplorerDiscard {
                path, generation, ..
            } => Some((path, generation)),
            _ => None,
        })
    };
    assert_eq!(discarded(), None);
    rt.click("changes-discard-confirm");
    let (path, generation) = discarded().unwrap();
    assert_eq!(path, "config/dev.env");
    rt.state
        .apply_explorer(&id, &path, generation, Err("denied".into()));
    assert_eq!(
        rt.state.explorer_model().unwrap().error.as_deref(),
        Some("denied")
    );

    // The diff asks for itself, so it also works with the explorer closed.
    rt.state.explorer_open = false;
    rt.frame(1.);
    rt.click("working-diff-discard-src/main.rs");
    rt.frame(1.2);
    rt.click("changes-discard-confirm");
    assert_eq!(discarded().unwrap().0, "src/main.rs");
}

#[test]
fn discarding_a_rename_leaves_a_new_file_at_the_old_path_and_relists_both_directories() {
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    let pending = PendingDiscard {
        surface: ChangesSurface::List,
        path: "lib/a.rs".into(),
        old_path: Some("src/a.rs".into()),
    };
    let features = &mut s.server_info.as_mut().unwrap().features;
    features.insert("checkoutDiscardChanges".into());
    let file = |path: &str| paseo_protocol::ParsedDiffFile {
        path: path.into(),
        old_path: None,
        is_new: true,
        is_deleted: false,
        additions: 1.,
        deletions: 0.,
        hunks: vec![],
        status: None,
    };
    let discard = |s: &mut State, files| {
        s.explorer_model_mut().changes = Some(Ok(files));
        s.request_discard(pending.clone());
        s.confirm_discard_changes();
        match rx.try_iter().last().unwrap() {
            BridgeCommand::ExplorerDiscard {
                old_path,
                generation,
                ..
            } => (old_path, generation),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(discard(&mut s, vec![file("src/a.rs")]).0, None);
    let (old_path, generation) = discard(&mut s, vec![]);
    assert_eq!(old_path.as_deref(), Some("src/a.rs"));
    for dir in ["src", "lib"] {
        let m = s.explorer_model_mut();
        m.listings.insert(dir.into(), Listing::Loaded(vec![]));
    }
    s.apply_explorer(
        &id,
        "lib/a.rs",
        generation,
        Ok(ExplorerReply::Discarded(old_path)),
    );
    let listed: Vec<_> = rx
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::ExplorerList { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    assert_eq!(listed, ["lib", "src"]);
}

#[test]
fn both_changes_surfaces_have_their_own_comparison_menu() {
    use paseo_protocol::CheckoutDiffMode::Base;
    let mut s = State::default();
    crate::scenes::working_diff_scene(&mut s);
    let mut rt = rune::Runtime::new(s, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.click("working-diff-status-trigger");
    rt.frame(0.2);
    assert!(rt.find("changes-diff-mode-base").is_none());
    rt.click("working-diff-mode-base");
    assert_eq!(rt.state.explorer_model().unwrap().comparison, Base);
}

#[test]
fn explorer_f12_page_visibility_releases_and_restores_changes() {
    for diff_only in [false, true] {
        let (mut s, rx) = fixture();
        if diff_only {
            s.open_working_diff("example");
        } else {
            s.select_explorer_tab(ExplorerTab::Changes);
            s.toggle_explorer();
        }
        let subscribe = || {
            rx.try_iter().find_map(|cmd| match cmd {
                BridgeCommand::ExplorerChanges { generation, .. } => Some(generation),
                _ => None,
            })
        };
        let mut generation = subscribe().unwrap();
        for page in [Page::History, Page::Schedules, Page::Settings] {
            s.page = page;
            s.sync_explorer_page();
            assert!(rx.try_iter().any(|cmd| matches!(cmd,
                BridgeCommand::ExplorerChangesUnsubscribe { workspace } if workspace == s.selected_workspace
            )));
            s.page = Page::Workspace;
            s.sync_explorer_page();
            let next = subscribe().unwrap();
            assert_ne!(next, generation);
            generation = next;
        }
    }
}

#[test]
fn changes_subscription_replaces_snapshots_and_releases_the_last_surface() {
    use crate::state::{WorkspaceTab, close_workspace_tab, open_setup_tab};
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    s.select_explorer_tab(ExplorerTab::Changes);
    let subscribe = || {
        rx.try_iter().find_map(|command| match command {
            BridgeCommand::ExplorerChanges { generation, .. } => Some(generation),
            _ => None,
        })
    };
    assert_eq!(subscribe(), None);
    s.toggle_explorer();
    let first = subscribe().unwrap();
    let snapshot = |diff_too_large| {
        Ok(ExplorerReply::Changes {
            files: vec![],
            diff_too_large,
            subscribed: true,
        })
    };
    s.apply_explorer(&id, ROOT, first, snapshot(false));
    s.apply_explorer(&id, ROOT, first, snapshot(true));
    assert!(s.explorer_model().unwrap().diff_too_large);
    s.apply_explorer(&id, ROOT, 0, Ok(ExplorerReply::CheckoutUpdated));
    s.open_working_diff("removed");
    s.toggle_explorer();
    assert!(!rx.try_iter().any(|cmd| matches!(
        cmd,
        BridgeCommand::ExplorerChangesUnsubscribe { .. } | BridgeCommand::ExplorerChanges { .. }
    )));
    s.fail_explorer("offline");
    s.reconnect_explorer();
    let second = subscribe().unwrap();
    assert_ne!(first, second);
    s.apply_explorer(&id, ROOT, second, snapshot(false));
    s.apply_explorer(&id, ROOT, first, snapshot(true));
    assert!(!s.explorer_model().unwrap().diff_too_large);
    open_setup_tab(&mut s);
    assert!(rx.try_iter().any(|cmd| matches!(cmd,
        BridgeCommand::ExplorerChangesUnsubscribe { workspace } if workspace == id
    )));
    s.apply_explorer(&id, ROOT, second, snapshot(true));
    assert!(!s.explorer_model().unwrap().diff_too_large);
    close_workspace_tab(&mut s, &WorkspaceTab::Setup);
    assert!(subscribe().is_some());
    close_workspace_tab(&mut s, &WorkspaceTab::WorkingDiff);
    assert!(rx.try_iter().any(|cmd| matches!(cmd,
        BridgeCommand::ExplorerChangesUnsubscribe { workspace } if workspace == id
    )));
}

#[test]
fn changes_click_opens_one_diff_and_reveals_deleted_files() {
    use crate::state::{ActiveTab, WorkspaceTab, WorkspaceTabSlot, close_workspace_tab};
    let mut s = State::default();
    crate::scenes::working_diff_scene(&mut s);
    close_workspace_tab(&mut s, &WorkspaceTab::WorkingDiff);
    let mut rt = rune::Runtime::new(s, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.click("explorer-change-src/lib.rs");
    rt.frame(0.);
    assert_eq!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::WorkingDiff)
    );
    rt.click("working-diff-header-config/dev.env");
    rt.frame(0.);
    assert!(
        rt.state
            .explorer_model()
            .unwrap()
            .collapsed_diffs
            .contains("config/dev.env")
    );
    rt.click("explorer-change-config/dev.env");
    rt.frame(0.);
    assert!(
        !rt.state
            .explorer_model()
            .unwrap()
            .collapsed_diffs
            .contains("config/dev.env")
    );
    assert_eq!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::WorkingDiff)
    );
    assert_eq!(
        rt.state
            .selected_workspace_tabs()
            .iter()
            .filter(|slot| matches!(slot, WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff)))
            .count(),
        1
    );
}

#[test]
fn changes_row_menu_opens_the_regular_file() {
    use crate::state::{ActiveTab, WorkspaceTab};
    let mut s = State::default();
    crate::scenes::working_diff_scene(&mut s);
    let mut rt = rune::Runtime::new(s, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    let ([x, y, w, h], _) = rt.presented("explorer-change-src/lib.rs").unwrap();
    rt.secondary_down(x + w / 2., y + h / 2.);
    rt.secondary_up(x + w / 2., y + h / 2.);
    rt.frame(0.2);
    rt.click("changes-open-file");
    assert_eq!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::File {
            path: "src/lib.rs".into(),
        })
    );
}

#[test]
fn changes_subscription_follows_workspace_selection_and_removal() {
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    let other = s.workspaces.iter().find(|w| w.id != id).unwrap().clone();
    s.open_working_diff("example");
    let subscribed = || {
        rx.try_iter().any(|cmd| {
            matches!(cmd,
                BridgeCommand::ExplorerChanges { workspace, .. } if workspace == id
            )
        })
    };
    let released = || {
        rx.try_iter().any(|cmd| {
            matches!(cmd,
                BridgeCommand::ExplorerChangesUnsubscribe { workspace } if workspace == id
            )
        })
    };
    assert!(subscribed());
    crate::state::select_workspace(&mut s, &other.id);
    assert!(released());
    crate::state::select_workspace(&mut s, &id);
    assert!(subscribed());
    s.replace_live_workspaces(vec![other]);
    assert!(released());
}

#[test]
fn explorer_search_debounces_and_reveals_nested_matches() {
    use paseo_protocol::{DirectorySuggestionEntry, DirectorySuggestionKind};
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    let now = Instant::now();
    let m = s.explorer_model_mut();
    m.search = rune::TextEdit::new("a");
    m.search_changed(now);
    assert!(!s.poll_explorer_search(now + Duration::from_millis(99)));
    assert!(rx.try_recv().is_err());
    assert!(s.poll_explorer_search(now + SEARCH_DELAY));
    let BridgeCommand::ExplorerSearch {
        generation: first, ..
    } = rx.try_recv().unwrap()
    else {
        panic!("missing search");
    };
    let m = s.explorer_model_mut();
    m.search = rune::TextEdit::new(" api ");
    m.search_changed(now + SEARCH_DELAY);
    s.apply_explorer(&id, "a", first, Err("stale".into()));
    let model = s.explorer_model().unwrap();
    assert_eq!(model.empty_search_message(Lang::Ja), "ファイルを検索中…");
    assert_eq!(model.empty_search_message(Lang::En), "Searching files...");
    assert!(s.poll_explorer_search(now + SEARCH_DELAY * 2));
    let BridgeCommand::ExplorerSearch {
        query,
        cwd,
        generation,
        ..
    } = rx.try_recv().unwrap()
    else {
        panic!("missing second search");
    };
    assert_eq!(query, "api");
    assert_eq!(cwd, s.selected_workspace().unwrap().path);
    s.apply_explorer(
        &id,
        &query,
        generation,
        Ok(ExplorerReply::Matches(vec![
            DirectorySuggestionEntry {
                path: "src/api.rs".into(),
                kind: DirectorySuggestionKind::File,
            },
            DirectorySuggestionEntry {
                path: "src/api".into(),
                kind: DirectorySuggestionKind::Directory,
            },
        ])),
    );
    assert_eq!(names(s.explorer_model().unwrap()), ["api.rs", "api"]);
    s.explorer_press_row("src/api.rs");
    assert!(s.file_tab("src/api.rs").is_some());
    s.explorer_press_row("src/api");
    let m = s.explorer_model().unwrap();
    assert!(!m.filtering());
    assert!(m.expanded.contains("src") && m.expanded.contains("src/api"));
    assert_eq!(m.selected.as_deref(), Some("src/api"));
    listing(&rx, "src/api");
    listing(&rx, "src");
}

#[test]
fn explorer_search_escape_restores_tree() {
    let mut state = State::default();
    state.toggle_explorer();
    let m = state.explorer_model_mut();
    m.listings.insert(ROOT.into(), root());
    m.search = rune::TextEdit::new("beta");
    m.search_changed(Instant::now());
    let mut rt = rune::Runtime::new(
        state,
        crate::view,
        (1280.0, 800.0),
        rune::Env::new(true, 1.0),
    );
    rt.frame(0.);
    rt.update(|_, tx| tx.focus("explorer-search", false));
    rt.key(rune::Key::Escape.into());
    rt.frame(0.);
    let m = rt.state.explorer_model().unwrap();
    assert!(m.search.text.is_empty() && m.search_due.is_none());
    assert_eq!(names(m), ["z", ".env", "alpha", "Beta"]);
}

#[test]
fn lazy_loading_refresh_and_stale_results() {
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    s.toggle_explorer();
    let generation = listing(&rx, ROOT);
    let Listing::Loaded(entries) = root() else {
        unreachable!()
    };
    s.apply_explorer(&id, ROOT, generation, Ok(ExplorerReply::Listed(entries)));
    s.explorer_press_row("z");
    let first = listing(&rx, "z");
    s.explorer_press_row("z");
    s.explorer_press_row("z");
    assert!(rx.try_iter().next().is_none());
    s.explorer_refresh();
    listing(&rx, ROOT);
    let second = listing(&rx, "z");
    s.apply_explorer(&id, "z", first, Err("stale".into()));
    assert_eq!(s.explorers[&id].listings["z"], Listing::Loading);
    s.apply_explorer(&id, "z", second, Ok(ExplorerReply::Listed(vec![])));
    s.fail_explorer("offline");
    assert_eq!(s.explorers[&id].listings["z"], Listing::Loaded(vec![]));
    assert_eq!(
        s.explorers[&id].listings[ROOT],
        Listing::Failed("offline".into())
    );
}

#[test]
fn mutations_relist_and_remap_only_descendants() {
    let (mut s, rx) = fixture();
    let id = s.selected_workspace.clone();
    s.explorer_model_mut().listings.insert(ROOT.into(), root());
    s.explorer_begin_create("alpha", Kind::File);
    s.explorer_draft_edit("  new ".into());
    s.explorer_draft_submit();
    let BridgeCommand::ExplorerCreate {
        generation,
        name,
        path,
        ..
    } = rx.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!((name, path), ("new".into(), ROOT.into()));
    s.apply_explorer(
        &id,
        ROOT,
        generation,
        Ok(ExplorerReply::Created("new".into())),
    );
    assert_eq!(s.explorers[&id].selected.as_deref(), Some("new"));
    listing(&rx, ROOT);
    for path in ["z/one", "zz/two", "z/sub/name"] {
        s.open_file_tab(path);
    }
    rx.try_iter().for_each(drop);
    let m = s.explorer_model_mut();
    m.selected = Some("z/sub/name".into());
    m.expanded = ["z".into(), "z/sub".into(), "zz".into()].into();
    s.explorer_begin_rename("z");
    s.explorer_draft_edit("moved".into());
    s.explorer_draft_submit();
    let BridgeCommand::ExplorerRename { generation, .. } = rx.try_recv().unwrap() else {
        panic!()
    };
    s.apply_explorer(
        &id,
        "z",
        generation,
        Ok(ExplorerReply::Renamed("moved".into())),
    );
    assert_eq!(s.explorers[&id].selected.as_deref(), Some("moved/sub/name"));
    assert!(s.file_tab("z/one").is_none());
    assert!(s.file_tab("moved/one").is_some());
    assert!(s.file_tab("moved/sub/name").is_some());
    assert!(s.file_tab("zz/two").is_some());
    assert_eq!(
        s.explorers[&id].expanded,
        ["moved".into(), "moved/sub".into(), "zz".into()].into()
    );
    for path in [ROOT, "moved", "moved/sub"] {
        listing(&rx, path);
    }
    s.explorer_request_delete("moved");
    assert!(rx.try_recv().is_err());
    s.explorer_confirm_delete();
    let BridgeCommand::ExplorerDelete { generation, .. } = rx.try_recv().unwrap() else {
        panic!()
    };
    s.apply_explorer(&id, "moved", generation, Err("denied".into()));
    assert_eq!(s.explorers[&id].error.as_deref(), Some("denied"));
}

#[test]
fn explorer_menu_capabilities() {
    use crate::state::{ActiveTab, WorkspaceTab};
    use Action::*;
    let (mut s, _rx) = fixture();
    assert_eq!(s.explorer_actions(None, true), [File, Folder]);
    assert_eq!(
        s.explorer_actions(Some(&Kind::Directory), true),
        [File, Folder, External, Copy, Relative, Rename, Delete]
    );
    s.server_info
        .as_mut()
        .unwrap()
        .features
        .insert("fsEntryDuplicate".into());
    assert_eq!(
        s.explorer_actions(Some(&Kind::File), true),
        [
            File, Folder, Open, Side, DefaultApp, External, Copy, Relative, Download, AddToChat,
            Rename, Duplicate, Delete
        ]
    );
    assert!(
        s.explorer_actions(Some(&Kind::File), false)
            .contains(&DefaultApp)
    );
    s.row_actions.local = false;
    s.active_tab = ActiveTab::Other(WorkspaceTab::File { path: "a".into() });
    s.server_info.as_mut().unwrap().features = ["fsEntryDuplicate".into()].into();
    assert!(s.explorer_actions(None, false).is_empty());
    assert_eq!(
        s.explorer_actions(Some(&Kind::File), false),
        [Open, Side, Copy, Relative, Download, Duplicate]
    );
    s.server_info = None;
    assert_eq!(
        s.explorer_actions(Some(&Kind::Directory), false),
        [Copy, Relative]
    );
    s.active_tab = ActiveTab::Other(WorkspaceTab::NewAgent { id: 1 });
    assert!(
        s.explorer_actions(Some(&Kind::File), false)
            .contains(&AddToChat)
    );
}

#[test]
fn explorer_d1_chat_preserves_selection_text_and_skips_non_chat_tabs() {
    use crate::state::{ActiveTab, WorkspaceTab};
    let mut s = State::default();
    let edit = s.selected_composer_mut();
    edit.replace_text("See this now".to_owned());
    edit.set_selection(3, 8);
    let focused = edit.focused;
    let key = s.selected_composer_key().unwrap();
    s.explorer_add_to_chat("src/lib.rs");
    assert_eq!(s.composer.text, "See this now");
    assert_eq!((s.composer.anchor, s.composer.focus), (3, 8));
    assert_eq!(s.composer.focused, focused);
    assert_eq!(s.compose.attachments[&key][0].name, "lib.rs");
    s.active_tab = ActiveTab::Other(WorkspaceTab::Setup);
    s.explorer_add_to_chat("other");
    assert_eq!(s.compose.attachments[&key].len(), 1);
    assert_eq!(s.composer.text, "See this now");
}

#[test]
fn explorer_external_open_records_only_local_targets() {
    use crate::state::MockOutgoingAction;
    let mut s = State::default();
    let folder = s.explorer_copy_path("src", false);
    let file = s.explorer_copy_path("src/lib.rs", false);
    assert_eq!(
        s.explorer_external_label(true).as_deref(),
        Some("VS Codeで開く")
    );
    s.explorer_open_external("src", true);
    s.explorer_open_external("src/lib.rs", false);
    s.explorer_open_default_app("src/lib.rs");
    assert!(matches!(
        s.outgoing_actions.as_slice(),
        [MockOutgoingAction::OpenInEditorRequested { path: dir, .. },
         MockOutgoingAction::OpenFileRequested { path, editor_id: Some(_) },
         MockOutgoingAction::OpenFileRequested { path: default_path, editor_id: None }]
            if dir == &folder && path == &file && default_path == &file
    ));
    s.row_actions.local = false;
    assert!(s.explorer_external_label(false).is_none());
    s.explorer_open_external("src", true);
    s.explorer_open_default_app("src/lib.rs");
    assert_eq!(s.outgoing_actions.len(), 3);
}

#[test]
fn independent_capabilities_and_mock_isolation() {
    let (mut s, rx) = fixture();
    assert!(s.explorer_can_edit() && !s.explorer_can_duplicate());
    s.explorer_duplicate("x");
    s.server_info.as_mut().unwrap().features = ["fsEntryDuplicate".into()].into();
    assert!(!s.explorer_can_edit() && s.explorer_can_duplicate());
    s.explorer_begin_rename("x");
    assert!(s.explorer_model_mut().draft.is_none());
    s.live_mode = false;
    s.toggle_explorer();
    s.explorer_duplicate("x");
    s.explorer_refresh();
    assert!(rx.try_recv().is_err());
}

#[test]
fn refresh_defers_expanded_descendants_until_visible() {
    let (mut s, rx) = fixture();
    s.explorer_open = true;
    let id = s.selected_workspace.clone();
    let m = s.explorer_model_mut();
    m.listings.insert(ROOT.into(), root());
    m.listings.insert(
        "z".into(),
        Listing::Loaded(vec![entry("z/a", Kind::Directory, 0, "")]),
    );
    m.expanded.insert("z/a".into());
    m.listings.insert("z/a".into(), Listing::Loaded(vec![]));
    s.explorer_refresh();
    let generation = listing(&rx, ROOT);
    assert!(rx.try_recv().is_err());
    assert!(!s.explorers[&id].listings.contains_key("z/a"));
    let Listing::Loaded(entries) = root() else {
        panic!()
    };
    s.apply_explorer(&id, ROOT, generation, Ok(ExplorerReply::Listed(entries)));
    s.explorer_press_row("z");
    listing(&rx, "z/a");
}

#[test]
fn reconnect_retries_visible_failed_and_missing_expansions() {
    let (mut s, rx) = fixture();
    s.explorer_open = true;
    let m = s.explorer_model_mut();
    m.listings.insert(ROOT.into(), root());
    s.explorer_press_row("z");
    listing(&rx, "z");
    s.explorer_refresh();
    listing(&rx, ROOT);
    listing(&rx, "z");
    s.fail_explorer("offline");
    s.reconnect_explorer();
    listing(&rx, ROOT);
    listing(&rx, "z");
    s.reconnect_explorer();
    assert!(rx.try_recv().is_err());
    s.fail_explorer("offline");
    s.explorer_model_mut().listings.remove("z");
    s.reconnect_explorer();
    listing(&rx, ROOT);
    listing(&rx, "z");
}

#[test]
fn failed_child_has_indented_retry_row() {
    let (mut s, rx) = fixture();
    let m = s.explorer_model_mut();
    m.listings.insert(ROOT.into(), root());
    m.expanded.insert("z".into());
    m.listings
        .insert("z".into(), Listing::Failed("denied".into()));
    let rows = visible_rows(m);
    assert!(rows[1].error);
    assert_eq!((rows[1].depth, rows[1].name.as_str()), (1, "denied"));
    s.ensure_directory(&rows[1].path);
    listing(&rx, "z");
    assert!(visible_rows(s.explorer_model().unwrap())[0].loading);
}

fn plugin_fixture() -> (State, Receiver<BridgeCommand>) {
    let (mut s, rx) = fixture();
    s.plugin_runtime_snapshots = vec![crate::state::PluginRuntimeSnapshot {
        sidebar_items: Vec::new(),
        row_badges: Vec::new(),
        plugin_id: "p".into(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        timeline_transformers: Vec::new(),
        timeline_renderers: Vec::new(),
        panels: vec![crate::state::PluginWorkspacePanelSnapshot {
            modified: false,
            min_width: None,
            agent_id: None,
            locations: vec!["explorer".into()],
            location: "explorer".into(),
            plugin_id: "p".into(),
            panel_id: "a".into(),
            workspace_id: s.selected_workspace.clone(),
            title: "Example".into(),
            icon: None,
            tree: None,
            error: None,
        }],
        diagnostics: vec![],
        command_center_items: vec![],
        shortcuts: Default::default(),
        timeline: Default::default(),
        composer_pills: vec![],
        composer: Default::default(),
        file_panels: Default::default(),
        attachment_sources: vec![],
    }];
    (s, rx)
}

#[test]
fn explorer_agent_plugin_requests_its_target_before_the_first_snapshot() {
    let (mut s, rx) = plugin_fixture();
    let agent = s.selected_agent.clone();
    let workspace = s.selected_workspace.clone();
    crate::state::open_requested_panel(
        &mut s,
        "p",
        "details",
        Some(&workspace),
        Some(&agent),
        true,
        "explorer",
    );
    assert!(s.explorer_open);
    assert!(rx.try_iter().any(|cmd| matches!(cmd,
        BridgeCommand::PluginWorkspaceInput { open_panels, .. }
        if open_panels.iter().any(|(_, target, location)| {
            target.panel_id == "details"
                && target.agent_id.as_ref() == Some(&agent)
                && location == "explorer"
        })
    )));
    let mut details = s.plugin_runtime_snapshots[0].panels[0].clone();
    details.panel_id = "details".into();
    details.agent_id = Some(agent.clone());
    s.plugin_runtime_snapshots[0].panels.push(details);
    assert_eq!(s.explorer_plugin_panels().count(), 1);
    assert_eq!(
        s.explorer_tab(),
        ExplorerTab::Plugin {
            plugin_id: "p".into(),
            panel_id: "details".into(),
            agent_id: Some(agent),
        }
    );
    s.select_explorer_tab(ExplorerTab::Files);
    assert_eq!(s.explorer_tab(), ExplorerTab::Files);
}

#[test]
fn explorer_plugin_agent_tabs_stay_mounted_until_closed() {
    let (mut s, rx) = plugin_fixture();
    s.toggle_explorer();
    let tab = |agent: &str| ExplorerTab::Plugin {
        plugin_id: "p".into(),
        panel_id: "details".into(),
        agent_id: Some(agent.into()),
    };
    let mounted = || {
        rx.try_iter()
            .filter_map(|cmd| match cmd {
                BridgeCommand::PluginWorkspaceInput { open_panels, .. } => Some(open_panels.len()),
                _ => None,
            })
            .last()
            .unwrap()
    };
    for agent in ["a", "b", "a"] {
        s.select_explorer_tab(tab(agent));
    }
    assert_eq!(s.explorer_tab(), tab("a"));
    assert_eq!(mounted(), 2);
    let tabs: Vec<_> = s.open_explorer_agent_tabs().cloned().collect();
    assert_eq!(tabs.len(), 2);
    s.select_explorer_tab(ExplorerTab::Files);
    assert_eq!(mounted(), 2);
    s.select_explorer_tab(tab("b"));
    s.request_explorer_agent_tab_close(&tabs[0]);
    assert_eq!(s.explorer_tab(), tab("b"));
    assert_eq!(mounted(), 1);
    // Unsaved changes are asked about, and keep the app from quitting unasked.
    let mut panel = s.plugin_runtime_snapshots[0].panels[0].clone();
    panel.panel_id = "details".into();
    panel.agent_id = Some("b".into());
    panel.modified = true;
    s.plugin_runtime_snapshots[0].panels.push(panel);
    s.request_explorer_agent_tab_close(&tabs[1]);
    assert_eq!(s.explorer_tab(), tab("b"));
    let quit = crate::tab_menu::request_quit(&mut s);
    assert_eq!(quit, rune::QuitResponse::Defer);
    let mut rt = rune::Runtime::new(s, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.state.quit_confirmation = None;
    rt.frame(0.);
    rt.click("tab-cancel");
    assert!(rt.state.explorer_discard.is_none());
    assert_eq!(rt.state.explorer_tab(), tab("b"));
    rt.state.request_explorer_agent_tab_close(&tabs[1]);
    rt.frame(1.);
    rt.click("tab-archive");
    assert_eq!(rt.state.explorer_tab(), ExplorerTab::Files);
    assert_eq!(mounted(), 0);
}

#[test]
fn removed_plugin_initializes_files() {
    let (mut s, rx) = plugin_fixture();
    s.select_explorer_tab(ExplorerTab::Plugin {
        agent_id: None,
        plugin_id: "p".into(),
        panel_id: "a".into(),
    });
    s.toggle_explorer();
    assert_ne!(s.explorer_tab(), ExplorerTab::Files);
    s.replace_plugin_runtime_snapshots(vec![]);
    assert_eq!(s.explorer_tab(), ExplorerTab::Files);
    listing(&rx, ROOT);
}

#[test]
fn plugin_visibility_follows_open_and_active_tab() {
    let (mut s, rx) = plugin_fixture();
    let visible = || {
        rx.try_iter()
            .filter_map(|cmd| match cmd {
                BridgeCommand::PluginWorkspaceInput { open_panels, .. } => {
                    Some(open_panels.contains(&("p".into(), "a".into(), "explorer".into())))
                }
                _ => None,
            })
            .last()
            .unwrap()
    };
    s.select_explorer_tab(ExplorerTab::Plugin {
        agent_id: None,
        plugin_id: "p".into(),
        panel_id: "a".into(),
    });
    assert!(!visible());
    s.toggle_explorer();
    assert!(visible());
    s.toggle_explorer();
    assert!(!visible());
    s.toggle_explorer();
    assert!(visible());
    s.open_schedules();
    assert!(!visible());
    s.page = crate::state::Page::Workspace;
    s.sync_explorer_page();
    assert!(visible());
    crate::sidebar_actions::open_history(&mut s);
    s.sync_explorer_page();
    assert!(!visible());
    s.page = crate::state::Page::Workspace;
    s.sync_explorer_page();
    assert!(visible());
    s.select_explorer_tab(ExplorerTab::Files);
    listing(&rx, ROOT);
    assert!(!visible());
}

#[test]
fn live_poll_routes_to_original_workspace_and_prunes_removed_trees() {
    let (mut s, commands) = fixture();
    let (events, receiver) = channel();
    s.bridge_events = Some(receiver);
    let first = s.selected_workspace.clone();
    let second = s
        .workspaces
        .iter()
        .find(|w| w.id != first)
        .unwrap()
        .id
        .clone();
    s.toggle_explorer();
    let generation = listing(&commands, ROOT);
    crate::state::select_workspace(&mut s, &second);
    assert_ne!(generation, listing(&commands, ROOT));
    events
        .send(crate::bridge::BridgeEvent::Explorer {
            workspace: first.clone(),
            path: ROOT.into(),
            generation,
            result: Ok(ExplorerReply::Listed(vec![])),
        })
        .unwrap();
    let mut rt = rune::Runtime::new(s, crate::view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
        assert_eq!(
            state.explorers[&first].listings[ROOT],
            Listing::Loaded(vec![])
        );
        assert_eq!(state.explorers[&second].listings[ROOT], Listing::Loading);
        state.replace_live_workspaces(vec![state.selected_workspace().unwrap().clone()]);
        assert!(!state.explorers.contains_key(&first));
    });
}

#[test]
fn explorer_overlay_and_dock_at_compact_breakpoint() {
    use rune::{Env, Runtime};

    let mut state = State::default();
    crate::scenes::explorer_files(&mut state);
    state.sidebar_open = false;
    let mut rt = Runtime::new(state, crate::spec().view, (599., 720.), Env::new(true, 1.));
    for width in [599., 600.] {
        rt.set_viewport((width, 720.), 1.);
        rt.frame(0.);
        rt.settle_all();
        rt.frame(0.016);
        let [left, _, available, _] = rt.presented("main-pane").unwrap().0;
        let [x, _, panel, _] = rt.presented("explorer").unwrap().0;
        let content = rt.presented("workspace-content").unwrap().0[2];
        if width == 599. {
            assert_eq!((x, panel, content), (left, available, available));
        } else {
            assert_eq!(
                (x, panel, content),
                (left + available - 320., 320., available - 320.)
            );
        }
        rt.click("explorer-toggle");
        rt.frame(0.016);
        assert!(!rt.state.explorer_open);
        assert!(rt.find("explorer").is_none());
        rt.click("explorer-toggle");
    }
}

#[test]
fn explorer_sheet_discard_restores_agent() {
    use rune::{Env, Runtime};

    let mut state = State::default();
    crate::scenes::explorer_files(&mut state);
    state.sidebar_open = false;
    state.open_file_tab("other.rs");
    state.active_tab = ActiveTab::Agent;
    let mut rt = Runtime::new(state, crate::spec().view, (599., 720.), Env::new(true, 1.));
    rt.frame(0.);
    rt.settle_all();
    rt.frame(0.016);
    rt.click("explorer-row-src/main.rs");
    rt.frame(0.016);
    assert!(rt.find("explorer-sheet").is_some());
    let state = &mut rt.state;
    crate::state::file_tab::open_dirty_file(state, "src/main.rs");
    state.close_explorer_sheet();
    assert!(state.file_discard.is_some());
    state.resolve_file_discard(true);
    assert_eq!(state.active_tab, ActiveTab::Agent);
    assert!(state.file_tab("src/main.rs").is_none());
    assert!(state.file_tab("other.rs").is_some());
}

#[test]
fn explorer_sheet_keeps_files_and_changes_open_at_compact_width() {
    use rune::{Env, Runtime};

    for width in [599., 600.] {
        for (changes, key) in [
            (false, "explorer-row-src/main.rs"),
            (true, "explorer-change-src/lib.rs"),
        ] {
            let mut state = State::default();
            if changes {
                crate::scenes::working_diff_scene(&mut state);
            } else {
                crate::scenes::explorer_files(&mut state);
            }
            state.sidebar_open = false;
            let mut rt = Runtime::new(state, crate::spec().view, (width, 720.), Env::new(true, 1.));
            rt.frame(0.);
            rt.settle_all();
            rt.frame(0.016);
            rt.click(key);
            rt.frame(0.016);
            assert!(rt.find("explorer").is_some(), "{key}");
            assert_eq!(rt.find("explorer-sheet").is_some(), width < 600., "{key}");
            let panel = if changes {
                "working-diff-header-src/lib.rs"
            } else {
                "file-panel"
            };
            assert!(rt.find(panel).is_some());
            if width < 600. {
                rt.click("explorer-sheet-close");
                rt.frame(0.016);
                assert!(rt.find("explorer-sheet").is_none());
                assert!(rt.state.explorer_open);
                rt.click(key);
                rt.frame(0.016);
                assert!(rt.find("explorer-sheet").is_some());
            }
        }
    }
}

#[test]
fn desktop_t1_picker_checks_missing_upstream_base() {
    use crate::composer;
    use rune::{Env, Runtime, accesskit::Toggled};

    let mut state = State::default();
    crate::sidebar_actions::new_workspace(&mut state);
    let key = state.selected_composer_key().unwrap();
    let form = composer::workspace_form_mut(&mut state, &key).unwrap();
    form.project.is_git = true;
    form.isolation = composer::WorkspaceIsolation::Worktree;
    form.worktree.default_ref = Some("refs/remotes/upstream/main".into());
    let inputs = state.compose.branches.entry(key).or_default();
    inputs
        .suggestions
        .set(Ok(vec!["refs/remotes/origin/main".into()]))
        .unwrap();
    state.open_menu = Some(crate::state::ShellMenu::WorkspaceRef);
    let mut rt = Runtime::new(state, crate::spec().view, (1280., 900.), Env::new(true, 1.));
    rt.frame(0.);
    assert!(rt.find("new-workspace-ref-main").is_some());
    let tree = rt.accessibility_tree();
    let row = tree
        .nodes
        .iter()
        .find(|(_, node)| node.author_id() == Some("new-workspace-ref-main (upstream)"))
        .unwrap();
    assert_eq!(row.1.toggled(), Some(Toggled::True));
}

/// Each pane's id, tabs and whether it has the focus.
fn panes(s: &State) -> Vec<(u64, Vec<WorkspaceTabSlot>, bool)> {
    s.selected_workspace_layout()
        .unwrap()
        .panes()
        .map(|(pane, focused)| (pane.id, pane.slots.clone(), focused))
        .collect()
}

#[test]
fn what_the_user_chose_opens_in_the_side_panel() {
    let file = |path: &str| WorkspaceTabSlot::Other(WorkspaceTab::File { path: path.into() });
    let diff = WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff);
    let (mut s, _rx) = fixture();
    s.narrow_window.set(Some(false));
    let chat = s.active_slot().unwrap();
    s.open_explorer_target("main.rs", false, OpenSource::ExplorerFiles, false);
    assert_eq!(panes(&s).len(), 1);

    s.settings.open_in_side_pane = [OpenSource::ExplorerFiles, OpenSource::Diffs].into();
    // An open file shows where it is.
    s.open_explorer_target("main.rs", false, OpenSource::ExplorerFiles, false);
    assert_eq!(panes(&s).len(), 1);
    s.open_explorer_target("a.rs", false, OpenSource::ExplorerFiles, false);
    let [(main, tabs, false), (side, beside, true)] = &panes(&s)[..] else {
        panic!("{:?}", panes(&s))
    };
    assert!(tabs.contains(&chat) && tabs.contains(&file("main.rs")));
    assert_eq!(beside, &[file("a.rs")]);
    assert_eq!(s.active_slot(), Some(file("a.rs")));

    // The next ones join it, wherever the focus is; the others stay with the focus.
    s.focus_pane(*main);
    s.open_working_diff("");
    s.focus_pane(*main);
    s.open_file_tab_from_link("b.rs", None);
    assert!(panes(&s)[0].1.contains(&file("b.rs")));
    assert_eq!(panes(&s)[1].1, [file("a.rs"), diff]);

    // Once closed, the panel comes back for the next one.
    s.focus_pane(*side);
    while panes(&s).iter().any(|(id, ..)| id == side) {
        assert!(s.close_active_tab());
    }
    assert_eq!(panes(&s).len(), 1);
    s.open_explorer_target("c.rs", false, OpenSource::ExplorerFiles, false);
    assert_eq!(panes(&s)[1].1, [file("c.rs")]);

    // A narrow window has no room for it.
    s.narrow_window.set(Some(true));
    s.focus_pane(*main);
    s.open_explorer_target("d.rs", false, OpenSource::ExplorerFiles, true);
    assert!(panes(&s)[0].1.contains(&file("d.rs")));
}

#[test]
fn the_side_panel_leaves_a_draft_without_a_tab_in_its_pane() {
    let (mut s, _rx) = fixture();
    let id = s.selected_workspace.clone();
    s.workspace_tabs.insert(id, Default::default());
    s.selected_agent.clear();
    s.sync_composer_owner();
    s.composer.replace_text("draft");
    s.settings.open_in_side_pane = [OpenSource::Diffs].into();
    s.open_working_diff("");
    let panes = panes(&s);
    assert!(matches!(
        &panes[0].1[..],
        [WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { .. })]
    ));
    s.focus_pane(panes[0].0);
    assert_eq!(s.composer.text, "draft");
}

#[test]
fn the_diff_pill_opens_the_diff_beside_an_open_explorer() {
    let (mut s, _rx) = fixture();
    let diff = ActiveTab::Other(WorkspaceTab::WorkingDiff);
    s.explorer_open = false;
    s.open_changes();
    assert_eq!(s.explorer_tab(), ExplorerTab::Changes);
    assert_ne!(s.active_tab, diff);
    s.open_changes();
    assert_eq!(s.active_tab, diff);
}

#[test]
fn a_file_opens_from_its_diff() {
    let mut s = State::default();
    crate::scenes::working_diff_scene(&mut s);
    let files = s
        .explorer_model()
        .unwrap()
        .changes
        .clone()
        .unwrap()
        .unwrap();
    let path = files.iter().find(|f| !f.is_deleted).unwrap().path.clone();
    s.settings.open_in_side_pane = [OpenSource::DiffFiles].into();
    let mut rt = rune::Runtime::new(s, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.click(&format!("working-diff-open-{path}"));
    let panes = panes(&rt.state);
    assert_eq!(
        panes.last().unwrap().1,
        [WorkspaceTabSlot::Other(WorkspaceTab::File { path })]
    );
    assert_eq!(panes.len(), 2);
}

#[test]
fn a_file_replaces_the_unmodified_one_that_shows() {
    let file = |path: &str| WorkspaceTabSlot::Other(WorkspaceTab::File { path: path.into() });
    let open = |s: &mut State, path: &str| {
        s.open_explorer_target(path, false, OpenSource::ExplorerFiles, false);
    };
    let (mut s, _rx) = fixture();
    let count = panes(&s)[0].1.len();
    open(&mut s, "a.rs");
    open(&mut s, "b.rs");
    let tabs = panes(&s).remove(0).1;
    assert_eq!(tabs.len(), count + 1);
    assert!(tabs.contains(&file("b.rs")) && s.file_tab("a.rs").is_none());
    assert_eq!(s.active_slot(), Some(file("b.rs")));

    // Edits, and tabs that show something else, stay.
    crate::state::file_tab::open_dirty_file(&mut s, "b.rs");
    open(&mut s, "c.rs");
    s.open_working_diff("");
    open(&mut s, "d.rs");
    let tabs = panes(&s).remove(0).1;
    for path in ["b.rs", "c.rs", "d.rs"] {
        assert!(tabs.contains(&file(path)), "{path}");
    }
    // An open one only shows.
    open(&mut s, "c.rs");
    assert_eq!(panes(&s)[0].1, tabs);
}

#[test]
fn opening_to_the_side_takes_an_open_tab_along() {
    let file = WorkspaceTabSlot::Other(WorkspaceTab::File {
        path: "a.rs".into(),
    });
    let diff = WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff);
    let (mut s, _rx) = fixture();
    let main = panes(&s).remove(0).1;
    let shown = |s: &State| {
        let layout = s.selected_workspace_layout().unwrap();
        layout.panes().next().unwrap().0.selected.clone()
    };
    s.open_file_tab("a.rs");
    let workspace = s.selected_workspace.clone();
    crate::state::select_agent(&mut s, &workspace, main[1].agent_id().unwrap());
    s.open_explorer_beside("a.rs", false);
    // The pane it left shows what it did.
    assert_eq!(shown(&s).as_ref(), Some(&main[1]));
    s.open_explorer_beside("a.rs", true);
    let [(_, left, false), (_, right, true)] = &panes(&s)[..] else {
        panic!("{:?}", panes(&s))
    };
    assert_eq!((left, &right[..]), (&main, &[file, diff.clone()][..]));
    assert_eq!(s.active_slot(), Some(diff));
}

#[test]
fn revealing_a_file_scrolls_to_its_row() {
    let mut state = State::default();
    crate::scenes::explorer_files(&mut state);
    let entries = (0..100).map(|n| entry(&format!("src/{n:03}.rs"), Kind::File, 0, ""));
    state
        .explorer_model_mut()
        .listings
        .insert("src".into(), Listing::Loaded(entries.collect()));
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    for path in ["src/090.rs", "src/002.rs"] {
        rt.update(|state, _| state.reveal_explorer_entry(path, false));
        for _ in 0..60 {
            rt.frame(1. / 60.);
        }
        assert!(rt.state.explorer_model().unwrap().reveal.is_none());
        let key = format!("explorer-row-{path}");
        let elements = rt.elements();
        let row = elements.iter().find(|e| e.key.as_ref() == Some(&key));
        let [_, y, _, h] = row.unwrap().rect;
        assert!(y > 0. && y + h <= 800., "{path} at {y}");
    }
}

#[test]
fn revealing_a_file_reads_its_folders_again() {
    let (mut state, rx) = fixture();
    let m = state.explorer_model_mut();
    m.listings.insert(ROOT.into(), root());
    m.listings.insert("src".into(), Listing::Loaded(vec![]));
    rx.try_iter().for_each(drop);
    state.reveal_explorer_entry("src/deep/new.rs", false);
    let mut listed: Vec<_> = rx
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::ExplorerList { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    listed.sort();
    assert_eq!(listed, [ROOT, "src", "src/deep"]);
}
