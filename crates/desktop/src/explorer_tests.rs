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
        plugin_id: "p".into(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        panels: vec![crate::state::PluginWorkspacePanelSnapshot {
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
        timeline: Default::default(),
        composer_pills: vec![],
        attachment_sources: vec![],
    }];
    (s, rx)
}

#[test]
fn removed_plugin_initializes_files() {
    let (mut s, rx) = plugin_fixture();
    s.select_explorer_tab(ExplorerTab::Plugin {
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
