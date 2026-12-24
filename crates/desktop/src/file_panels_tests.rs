use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::NeutralNode;
use rune::{Env, Runtime};

use super::*;
use crate::state::PluginRuntimeSnapshot;

const PLUGIN: &str = "local-notes";
const PANEL: &str = "plugin:local-notes/notes";

fn panel(id: &str, extensions: &[&str], filenames: &[&str]) -> PluginFilePanel {
    let owned = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    PluginFilePanel {
        id: id.into(),
        title: "Notes".into(),
        icon: None,
        extensions: owned(extensions),
        filenames: owned(filenames),
    }
}

fn snapshot(panels: Vec<PluginFilePanel>) -> PluginRuntimeSnapshot {
    PluginRuntimeSnapshot {
        plugin_id: PLUGIN.into(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        timeline_transformers: Vec::new(),
        timeline_renderers: Vec::new(),
        timeline: BTreeMap::new(),
        panels: Vec::new(),
        sidebar_items: Vec::new(),
        row_badges: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        shortcuts: Default::default(),
        attachment_sources: Vec::new(),
        composer_pills: Vec::new(),
        composer: Default::default(),
        file_panels: FilePanelsSnapshot {
            panels,
            trees: BTreeMap::new(),
        },
    }
}

fn drawn(mount: &FilePanelMount, words: &str) -> PluginRuntimeSnapshot {
    let mut plugin = snapshot(vec![panel("notes", &["memo"], &["Dockerfile"])]);
    let tree = NeutralUiTree {
        panel_id: "file:notes:tab".into(),
        instance_id: 1,
        revision: 1,
        root: NeutralNode::Text { text: words.into() },
        shortcuts: Default::default(),
    };
    let trees = &mut plugin.file_panels.trees;
    trees.insert(mount.key(), Ok(Arc::new(tree)));
    plugin
}

fn runtime() -> (Runtime<State>, Receiver<BridgeCommand>) {
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    state.plugin_runtime_snapshots =
        vec![snapshot(vec![panel("notes", &["memo"], &["Dockerfile"])])];
    let mut rt = Runtime::new(state, crate::view, (1280., 2000.), Env::new(true, 1.));
    rt.frame(0.);
    (rt, rx)
}

fn settle(rt: &mut Runtime<State>) {
    for _ in 0..40 {
        rt.frame(1. / 60.);
    }
}

fn open(rt: &mut Runtime<State>, path: &'static str, kind: FileKind) {
    rt.update(move |state, _| {
        state.open_file_tab(path);
        state.file_panel_mut(path).unwrap().kind = Some(kind);
    });
    settle(rt);
}

fn mounts(rx: &Receiver<BridgeCommand>) -> Option<Vec<FilePanelMount>> {
    sent(rx).map(|sent| sent.panels)
}

fn sent(rx: &Receiver<BridgeCommand>) -> Option<FilePanelMounts> {
    rx.try_iter()
        .filter_map(|command| match command {
            BridgeCommand::PluginFilePanels(mounts) => Some(mounts),
            _ => None,
        })
        .last()
}

fn shows(rt: &Runtime<State>, expected: &str) -> bool {
    rt.elements()
        .iter()
        .any(|el| !el.exiting && el.text.as_deref() == Some(expected))
}

fn shown_panel(rt: &Runtime<State>, path: &str) -> String {
    let resolution = rt.state.file_resolution(path).unwrap();
    resolution.panel.unwrap().id()
}

#[test]
fn plugins_come_before_source_and_a_file_name_wins_over_its_extension() {
    let (notes, other) = (
        panel("notes", &["MEMO", "env"], &["Dockerfile"]),
        panel("other", &["memo"], &[]),
    );
    let rendering = panel("other", &["md", "markdown", "html", "htm"], &[]);
    let plugins = [
        FilePanel::Plugin("a", &notes),
        FilePanel::Plugin("b", &other),
    ];
    let none = BTreeMap::new();
    let ids = |path: &str, kind| {
        let resolution = resolve(path, kind, plugins.into_iter(), &none, &Choice::None);
        let ids: Vec<_> = resolution.candidates.iter().map(FilePanel::id).collect();
        (resolution.selector, ids)
    };
    let (a, b, source) = ("plugin:a/notes", "plugin:b/other", "builtin:source");
    let expect = |selector: &str, ids: &[&str]| {
        let ids = ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        (selector.to_owned(), ids)
    };
    assert_eq!(
        ids("docs/README.memo", FileKind::Text),
        expect("ext:memo", &[a, b, source])
    );
    assert_eq!(
        ids("docs/README.memo", FileKind::Binary),
        expect("ext:memo", &[a, b])
    );
    assert_eq!(
        ids("x/Dockerfile", FileKind::Text),
        expect("name:Dockerfile", &[a, source])
    );
    assert_eq!(ids(".env", FileKind::Text), expect("ext:env", &[a, source]));
    assert_eq!(
        ids("a.png", FileKind::Image),
        expect("ext:png", &["builtin:image"])
    );
    assert_eq!(ids("a.bin", FileKind::Binary), expect("ext:bin", &[]));

    // The panels that render a file come first and show its source themselves.
    let rendering = [FilePanel::Plugin("b", &rendering)];
    for (path, panel) in [
        ("a.MD", "builtin:markdown"),
        ("a.markdown", "builtin:markdown"),
        ("a.html", "builtin:html"),
        ("a.htm", "builtin:html"),
    ] {
        let resolution = resolve(
            path,
            FileKind::Text,
            rendering.into_iter(),
            &none,
            &Choice::None,
        );
        let ids: Vec<_> = resolution.candidates.iter().map(FilePanel::id).collect();
        assert_eq!(ids, [panel, "plugin:b/other"]);
    }

    let remembered = BTreeMap::from([("ext:memo".to_owned(), b.to_owned())]);
    let shown = |choice: &Choice| {
        let plugins = plugins.into_iter();
        let resolution = resolve("a.memo", FileKind::Text, plugins, &remembered, choice);
        resolution.panel.unwrap().id()
    };
    assert_eq!(shown(&Choice::None), b);
    assert_eq!(shown(&Choice::Panel(a.into())), a);
    assert_eq!(shown(&Choice::Panel("plugin:gone/x".into())), b);
    assert_eq!(shown(&Choice::Builtin), source);
}

#[test]
fn an_open_file_asks_once_and_mounts_the_plugins_panel() {
    let (mut rt, rx) = runtime();
    open(&mut rt, "docs/a.memo", FileKind::Text);
    let mounted = mounts(&rx).unwrap();
    assert_eq!(mounted.len(), 1);
    assert_eq!(
        (&*mounted[0].plugin_id, &*mounted[0].panel_id),
        (PLUGIN, "notes")
    );
    let input = &mounted[0].input;
    let tab = input.tab_id.clone();
    assert_eq!((input.path.as_str(), input.revision), ("docs/a.memo", 1));
    assert_eq!(
        input.absolute_path,
        format!("{}/docs/a.memo", input.target.cwd)
    );
    let plugin = drawn(&mounted[0], "Rendered notes");
    rt.update(move |state, _| state.replace_plugin_runtime_snapshots(vec![plugin]));
    settle(&mut rt);
    assert!(shows(&rt, "Rendered notes"));

    // Picking Source for every `.memo` shows it here and in the next file, without asking again.
    assert!(rt.find("file-panel-use").is_some());
    rt.click("file-panel-option-builtin:source");
    rt.click("file-panel-remember");
    rt.click("file-panel-use");
    settle(&mut rt);
    assert!(!shows(&rt, "Rendered notes"));
    assert!(rt.find("file-panel-use").is_none());
    // The panel left a tab that stays open.
    let left = sent(&rx).unwrap();
    assert!(left.panels.is_empty() && left.tabs.contains_key(&tab));
    let saved = rt.state.prefs.app_settings().file_panel_associations;
    assert_eq!(
        saved,
        BTreeMap::from([("ext:memo".into(), "builtin:source".into())])
    );
    open(&mut rt, "b.memo", FileKind::Text);
    assert_eq!(shown_panel(&rt, "b.memo"), "builtin:source");
    assert!(rt.find("file-panel-use").is_none());

    // A line shows in the built-in panel, and asks nothing either.
    open(&mut rt, "Dockerfile", FileKind::Text);
    assert!(rt.find("file-panel-use").is_some());
    rt.update(|state, _| state.open_file_tab_from_link("Dockerfile", Some((3, 3))));
    settle(&mut rt);
    assert_eq!(shown_panel(&rt, "Dockerfile"), "builtin:source");
    assert!(rt.find("file-panel-use").is_none());
}

#[test]
fn a_renamed_file_keeps_its_panel_and_a_closed_tab_is_told_apart() {
    let (mut rt, rx) = runtime();
    open(&mut rt, "a.memo", FileKind::Text);
    rt.update(|state, _| state.file_panel_mut("a.memo").unwrap().picker.set(false));
    let before = mounts(&rx).unwrap().remove(0).input;
    rt.update(|state, _| {
        let workspace = state.selected_workspace.clone();
        state.rename_file_tabs(&workspace, "a.memo", "b.memo");
    });
    settle(&mut rt);
    let after = mounts(&rx).unwrap().remove(0).input;
    assert_eq!(after.tab_id, before.tab_id);
    assert_eq!((&*after.path, &*after.target.path), ("b.memo", "b.memo"));
    // A new file under the old name is another tab.
    open(&mut rt, "a.memo", FileKind::Text);
    assert_eq!(sent(&rx).unwrap().tabs.len(), 2);
    rt.update(|state, _| {
        let tab = WorkspaceTab::File {
            path: "b.memo".into(),
        };
        crate::state::finish_workspace_tab_close(state, &tab);
    });
    settle(&mut rt);
    let left = sent(&rx).unwrap();
    assert!(left.panels.len() == 1 && !left.tabs.contains_key(&before.tab_id));
}

#[test]
fn a_panel_holds_its_writes_while_its_tab_asks_to_close() {
    let (mut rt, rx) = runtime();
    open(&mut rt, "a.memo", FileKind::Text);
    rt.update(|state, _| state.file_panel_mut("a.memo").unwrap().picker.set(false));
    let holds = |rx: &Receiver<BridgeCommand>| mounts(rx).unwrap().remove(0).input.hold_writes;
    assert!(!holds(&rx));
    rt.update(|state, _| state.request_file_discard("a.memo"));
    settle(&mut rt);
    assert!(holds(&rx));
    rt.update(|state, _| state.resolve_file_discard(false));
    settle(&mut rt);
    assert!(!holds(&rx));
}

#[test]
fn a_document_frame_keeps_its_view_while_its_tab_is_hidden() {
    use crate::browser_webview::fake::{FakeCall, FakeWebviews};
    use crate::document_frame::Document;

    let (mut rt, rx) = runtime();
    open(&mut rt, "a.memo", FileKind::Text);
    rt.update(|state, _| state.file_panel_mut("a.memo").unwrap().picker.set(false));
    let mount = mounts(&rx).unwrap().remove(0);
    let document = move |revision, url: &str| {
        let mut plugin = drawn(&mount, "");
        let root = NeutralNode::Element {
            component: paseo_plugin_ui::HostComponentKind::DocumentFrame,
            key: None,
            props: BTreeMap::from([("url".into(), url.into())]),
            style: BTreeMap::from([
                ("flex".into(), 1.into()),
                ("backgroundColor".into(), "white".into()),
            ]),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: Vec::new(),
        };
        let tree = NeutralUiTree {
            panel_id: "file:notes:tab".into(),
            instance_id: 1,
            revision,
            root,
            shortcuts: Default::default(),
        };
        let trees = &mut plugin.file_panels.trees;
        trees.insert(mount.key(), Ok(Arc::new(tree)));
        vec![plugin]
    };
    const PDF: &str = "data:application/pdf;base64,JVBERg==";
    let shown = document(1, PDF);
    rt.update(move |state, _| state.plugin_runtime_snapshots = shown);
    settle(&mut rt);
    assert!(shows(&rt, "PDF ファイルはこのデバイスでは表示できません"));

    let fake = FakeWebviews::new();
    let factory = fake.factory();
    rt.update(move |state, _| {
        state.browser_webview_available = true;
        state.browser_window_visible = true;
        state.browser_tabs.borrow_mut().set_factory(Some(factory));
    });
    let draw = |rt: &mut Runtime<State>| {
        settle(rt);
        let frames = crate::document_frame::frames(rt);
        let mut tabs = rt.state.browser_tabs.borrow_mut();
        tabs.reconcile_documents(&frames).unwrap();
        let calls = fake.take_calls().into_iter();
        calls.map(|(_, call)| call).collect::<Vec<_>>()
    };
    let pdf = |bytes: &[u8]| {
        FakeCall::CreateDocument(Document {
            media_type: "application/pdf".into(),
            bytes: bytes.into(),
            scripts: false,
        })
    };
    assert_eq!(draw(&mut rt), [pdf(b"%PDF"), FakeCall::SetVisible(true)]);
    let rect = crate::document_frame::frames(&rt)[0].rect.unwrap();
    assert!(rect[2] > 300. && rect[3] > 300., "{rect:?}");

    // Hidden by a menu, then by another tab, it stays loaded.
    rt.update(|state, _| state.browser_window_visible = false);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(false)]);
    rt.update(|state, _| state.browser_window_visible = true);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(true)]);
    open(&mut rt, "b.txt", FileKind::Text);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(false)]);
    open(&mut rt, "a.memo", FileKind::Text);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(true)]);

    // The same document drawn again stays; another one replaces it.
    for (next, calls) in [
        (document(2, PDF), vec![]),
        (
            document(3, "data:application/pdf;base64,JVBERjI="),
            vec![FakeCall::Drop, pdf(b"%PDF2"), FakeCall::SetVisible(true)],
        ),
        (snapshot_only(), vec![FakeCall::Drop]),
    ] {
        rt.update(move |state, _| state.plugin_runtime_snapshots = next);
        assert_eq!(draw(&mut rt), calls);
    }
}

#[test]
fn an_html_frame_lives_as_long_as_its_component_and_talks_to_its_plugin() {
    use crate::browser_webview::fake::{FakeCall, FakeWebviews};
    use paseo_plugin_ui::{HostComponentKind, HtmlFrameEvent};
    use serde_json::json;

    let (mut rt, rx) = runtime();
    open(&mut rt, "a.memo", FileKind::Text);
    rt.update(|state, _| state.file_panel_mut("a.memo").unwrap().picker.set(false));
    let mount = mounts(&rx).unwrap().remove(0);
    let page = move |revision, token: &str, scroll: bool| {
        let mut plugin = drawn(&mount, "");
        let props = json!({
            "frame": "f",
            "token": token,
            "html": "<p>Hi</p>",
            "resourceSources": ["https://cdn.example.com", "x; script-src *", "\"><b>"],
            "connectSources": ["https://api.example.com"],
            "scroll": scroll,
        });
        let element = |component, props, style, children| NeutralNode::Element {
            component,
            key: None,
            props: serde_json::from_value(props).unwrap(),
            style: serde_json::from_value(style).unwrap(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children,
        };
        let frame = json!({"height": 5000});
        let frame = element(HostComponentKind::HtmlFrame, props, frame, Vec::new());
        let list = json!({"flex": 1});
        let root = element(
            HostComponentKind::View,
            json!({"scrollEnabled": true}),
            list,
            vec![frame],
        );
        let tree = NeutralUiTree {
            panel_id: "file:notes:tab".into(),
            instance_id: 1,
            revision,
            root,
            shortcuts: Default::default(),
        };
        let trees = &mut plugin.file_panels.trees;
        trees.insert(mount.key(), Ok(Arc::new(tree)));
        vec![plugin]
    };
    let shown = page(1, "one", true);
    rt.update(move |state, _| state.plugin_runtime_snapshots = shown);
    settle(&mut rt);
    assert!(shows(&rt, "HTML ファイルはこのデバイスでは表示できません"));

    let fake = FakeWebviews::new();
    let factory = fake.factory();
    rt.update(move |state, _| {
        state.browser_webview_available = true;
        state.browser_window_visible = true;
        state.browser_tabs.borrow_mut().set_factory(Some(factory));
    });
    let draw = |rt: &mut Runtime<State>| {
        settle(rt);
        let frames = crate::document_frame::frames(rt);
        let mut tabs = rt.state.browser_tabs.borrow_mut();
        tabs.reconcile_documents(&frames).unwrap();
        let calls = fake.take_calls().into_iter();
        calls.map(|(_, call)| call).collect::<Vec<_>>()
    };
    let calls = draw(&mut rt);
    let [
        FakeCall::CreateDocument(document),
        FakeCall::SetVisible(true),
        FakeCall::SetWhole([0., 0., _, 5000.]),
    ] = calls.as_slice()
    else {
        panic!("{calls:?}");
    };
    let html = String::from_utf8(document.bytes.clone()).unwrap();
    assert!(document.scripts);
    let policy = "script-src 'unsafe-inline' 'unsafe-eval' blob: https://cdn.example.com; ";
    assert!(html.contains(policy), "{html}");
    assert!(html.contains("; connect-src https://api.example.com; "));
    assert!(!html.contains("script-src *") && !html.contains("<b>"));
    assert!(html.contains("overflow:auto") && html.contains("var TOKEN = \"one\";"));
    assert!(html.ends_with("</script><p>Hi</p>"));

    let events = |rx: &Receiver<BridgeCommand>| {
        let events = rx.try_iter().filter_map(|command| match command {
            BridgeCommand::PluginHtmlFrame { frame, event, .. } => Some((frame, event)),
            _ => None,
        });
        events.collect::<Vec<_>>()
    };
    let id = "html-frame:local-notes:f";
    let message = HtmlFrameEvent::Message("{}".into());
    rt.state.html_frame_event(id, message.clone());
    assert_eq!(events(&rx), [("f".to_owned(), message)]);
    rt.state.post_to_html_frame(PLUGIN, "f", "{\"a\":1}");
    let calls = fake.take_calls();
    let [(_, FakeCall::Evaluate(script))] = calls.as_slice() else {
        panic!("{calls:?}");
    };
    assert!(script.ends_with("(\"{\\\"a\\\":1}\");"), "{script}");

    // Its plugin draws again all the time, also while another tab hides it.
    let next = page(2, "one", false);
    rt.update(move |state, _| state.plugin_runtime_snapshots = next);
    let calls = draw(&mut rt);
    assert!(
        matches!(calls.as_slice(), [FakeCall::Evaluate(script)] if script.contains("\"hidden\"")),
        "{calls:?}"
    );
    open(&mut rt, "b.txt", FileKind::Text);
    let next = page(3, "one", false);
    rt.update(move |state, _| state.plugin_runtime_snapshots = next);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(false)]);
    open(&mut rt, "a.memo", FileKind::Text);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(true)]);
    assert_eq!(events(&rx), []);

    // Another document replaces it, also a hidden one.
    open(&mut rt, "b.txt", FileKind::Text);
    let next = page(4, "two", false);
    rt.update(move |state, _| state.plugin_runtime_snapshots = next);
    assert_eq!(draw(&mut rt), [FakeCall::Drop]);
    assert_eq!(events(&rx), [("f".to_owned(), HtmlFrameEvent::Unloaded)]);
    open(&mut rt, "a.memo", FileKind::Text);
    let calls = draw(&mut rt);
    assert!(
        matches!(calls.as_slice(), [FakeCall::CreateDocument(_), ..]),
        "{calls:?}"
    );
    let next = page(5, "three", false);
    rt.update(move |state, _| state.plugin_runtime_snapshots = next);
    let calls = draw(&mut rt);
    assert!(
        matches!(
            calls.as_slice(),
            [FakeCall::Drop, FakeCall::CreateDocument(_), ..]
        ),
        "{calls:?}"
    );
    rt.update(|state, _| state.plugin_runtime_snapshots = snapshot_only());
    assert_eq!(draw(&mut rt), [FakeCall::Drop]);
    assert_eq!(events(&rx), [("f".to_owned(), HtmlFrameEvent::Unloaded)]);
}

fn snapshot_only() -> Vec<PluginRuntimeSnapshot> {
    vec![snapshot(vec![panel("notes", &["memo"], &["Dockerfile"])])]
}

#[test]
fn the_tab_menu_switches_and_remembers_the_panel() {
    let (mut rt, _rx) = runtime();
    open(&mut rt, "a.memo", FileKind::Text);
    rt.update(|state, _| state.file_panel_mut("a.memo").unwrap().picker.set(false));
    settle(&mut rt);
    let menu = |rt: &mut Runtime<State>| {
        rt.update(|state, _| {
            let tab = WorkspaceTab::File {
                path: "a.memo".into(),
            };
            crate::tab_menu::open(
                state,
                WorkspaceTabSlot::Other(tab),
                rune::PointerPress { x: 300., y: 40. },
            );
        });
        settle(rt);
        rt.click("tab-menu-open-with");
        settle(rt);
    };
    menu(&mut rt);
    rt.click("tab-menu-open-with-builtin:source");
    settle(&mut rt);
    assert_eq!(shown_panel(&rt, "a.memo"), "builtin:source");
    menu(&mut rt);
    rt.click(&format!("tab-menu-open-with-{PANEL}"));
    settle(&mut rt);
    assert_eq!(shown_panel(&rt, "a.memo"), PANEL);
    let remembered = |rt: &Runtime<State>| {
        let associations = &rt.state.settings.file_panel_associations;
        associations.get("ext:memo").cloned()
    };
    menu(&mut rt);
    rt.click("tab-menu-open-with-always");
    assert_eq!(remembered(&rt).as_deref(), Some(PANEL));
    menu(&mut rt);
    rt.click("tab-menu-open-with-always");
    assert_eq!(remembered(&rt), None);
    assert_eq!(shown_panel(&rt, "a.memo"), PANEL);
}

#[test]
fn the_save_shortcut_leaves_the_hidden_source_alone() {
    let (mut rt, rx) = runtime();
    rt.on_key = crate::spec().on_key;
    open(&mut rt, "a.memo", FileKind::Text);
    rt.update(|state, _| {
        state.file_panel_mut("a.memo").unwrap().picker.set(false);
        crate::state::file_tab::open_dirty_file(state, "a.memo");
    });
    settle(&mut rt);
    assert_eq!(shown_panel(&rt, "a.memo"), PANEL);
    let saves = |rt: &mut Runtime<State>| {
        rx.try_iter().for_each(drop);
        rt.key(rune::KeyEvent {
            key: rune::Key::Command('s'),
            mods: rune::Mods {
                cmd: cfg!(target_os = "macos"),
                ctrl: !cfg!(target_os = "macos"),
                ..Default::default()
            },
        });
        rt.frame(0.);
        rx.try_iter()
            .any(|command| matches!(command, BridgeCommand::File(_)))
    };
    assert!(!saves(&mut rt));
    rt.update(|state, _| {
        let tab = state.file_panel_mut("a.memo").unwrap();
        tab.choice = Choice::Panel("builtin:source".into());
    });
    settle(&mut rt);
    assert!(saves(&mut rt));
}

#[test]
fn a_panel_labels_its_tab_until_it_is_gone() {
    let (mut rt, rx) = runtime();
    open(&mut rt, "a.memo", FileKind::Text);
    let mount = mounts(&rx).unwrap().remove(0);
    let plugin = drawn(&mount, "Notes");
    let update = |plugin: &str, modified, title: Option<&str>| FileTabUpdate {
        plugin_id: plugin.into(),
        tab_id: mount.input.tab_id.clone(),
        modified,
        title: title.map(str::to_owned),
    };
    let state = &mut rt.state;
    state.replace_plugin_runtime_snapshots(vec![plugin.clone()]);
    state.apply_file_tab_update(update("someone-else", Some(true), None));
    assert!(!state.file_tab("a.memo").unwrap().unsaved());
    state.apply_file_tab_update(update(PLUGIN, Some(true), Some("Draft")));
    state.replace_plugin_runtime_snapshots(vec![plugin]);
    assert_eq!(crate::tab_menu::unsaved_tabs(state), 1);
    rt.update(|_, _| ());
    settle(&mut rt);
    assert!(shows(&rt, "● Draft"));

    let state = &mut rt.state;
    crate::state::select_host(state, "another-host");
    assert!(state.active_host.is_none() && state.visible_error.take().is_some());
    // Picking the panel that is already shown leaves its edits alone.
    state.open_file_with("a.memo", PANEL.into());
    assert_eq!(crate::tab_menu::unsaved_tabs(state), 1);
    state.apply_file_tab_update(update(PLUGIN, None, Some("")));
    assert_eq!(state.file_tab("a.memo").unwrap().panel.title(), None);
    state.replace_plugin_runtime_snapshots(vec![snapshot(Vec::new())]);
    assert_eq!(crate::tab_menu::unsaved_tabs(state), 0);
}

#[test]
fn settings_list_what_several_panels_open() {
    let notes = panel("notes", &["md", "memo", "png"], &["Dockerfile"]);
    let associations = BTreeMap::from([("ext:zip".to_owned(), "plugin:gone/x".to_owned())]);
    let rows = settings_rows(&[FilePanel::Plugin(PLUGIN, &notes)], &associations);
    let rows: Vec<_> = rows
        .iter()
        .map(|row| {
            let ids: Vec<_> = row.candidates.iter().map(FilePanel::id).collect();
            (row.selector.as_str(), ids.join(" "))
        })
        .collect();
    let source = format!("{PANEL} builtin:source");
    assert_eq!(
        rows,
        [
            ("ext:md", format!("builtin:markdown {PANEL}")),
            ("ext:memo", source.clone()),
            ("ext:png", format!("builtin:image {PANEL}")),
            ("ext:zip", "builtin:source".into()),
            ("name:Dockerfile", source),
        ]
    );

    let (mut rt, _rx) = runtime();
    rt.update(|state, _| {
        state.settings_section = crate::state::SettingsSection::Chat;
        state.page = Page::Settings;
    });
    settle(&mut rt);
    let associations = |rt: &Runtime<State>| rt.state.settings.file_panel_associations.clone();
    rt.update(|state, _| state.file_panels.settings_menu = Some("ext:memo".into()));
    settle(&mut rt);
    rt.click(&format!("settings-file-panel-ext:memo-{PANEL}"));
    assert_eq!(
        associations(&rt),
        BTreeMap::from([("ext:memo".into(), PANEL.into())])
    );
    settle(&mut rt);
    rt.update(|state, _| state.remember_file_panel("ext:memo".into(), None));
    assert!(associations(&rt).is_empty());
}

fn no_plugins() -> Runtime<State> {
    let mut rt = Runtime::new(
        State::default(),
        crate::view,
        (1280., 800.),
        Env::new(true, 1.),
    );
    rt.frame(0.);
    rt
}

fn open_loaded(rt: &mut Runtime<State>, path: &'static str, content: &str) {
    let content = content.to_owned();
    rt.update(move |state, _| {
        state.open_file_tab(path);
        crate::scenes::load_file(state, path, &content);
    });
    settle(rt);
}

fn pick_view(rt: &mut Runtime<State>, path: &'static str, source: bool) {
    rt.update(move |state, _| state.show_file_source(path, source));
    settle(rt);
}

#[test]
fn a_markdown_file_opens_rendered_and_keeps_edits_and_places_across_views() {
    let mut rt = no_plugins();
    let lines = (1..200).map(|line| format!("Paragraph {line}\n\n"));
    let text = format!(
        "---\ntitle: Plan\n---\n# Heading\n\n{}",
        lines.collect::<String>()
    );
    open_loaded(&mut rt, "docs/a.md", &text);
    assert!(shows(&rt, "Heading") && shows(&rt, "Plan"));
    assert!(rt.find("file-editor").is_none());

    let workspace = rt.state.selected_workspace.clone();
    let preview = preview_viewport_key(&workspace, "docs/a.md");
    rt.update({
        let preview = preview.clone();
        move |_, tx| tx.scroll_to_y(preview, 900.)
    });
    settle(&mut rt);
    pick_view(&mut rt, "docs/a.md", true);
    assert!(rt.find("file-editor").is_some() && !shows(&rt, "Heading"));
    // An edit in the source shows in the preview, which is where it was.
    rt.update(|state, _| {
        let key = (state.selected_workspace.clone(), "docs/a.md".to_owned());
        let file = state.files.get_mut(&key).unwrap();
        file.edit = rune::TextEdit::new(file.edit.text.replace("# Heading", "# Renamed"));
    });
    pick_view(&mut rt, "docs/a.md", false);
    assert!(shows(&rt, "Renamed"));
    let file = rt.state.file_tab("docs/a.md").unwrap();
    assert!(file.dirty());
    assert_eq!(file.panel.preview_offset.get(), 900.);

    // So it is after another tab.
    open_loaded(&mut rt, "b.txt", "words");
    assert!(shows(&rt, "5 B") && shows(&rt, "1 行") && shows(&rt, "Ln 1, Col 1"));
    rt.update(|state, _| state.open_file_tab("docs/a.md"));
    settle(&mut rt);
    let file = rt.state.file_tab("docs/a.md").unwrap();
    assert_eq!(file.panel.preview_offset.get(), 900.);

    // A line shows in the source, also when the tab is already open.
    rt.update(|state, _| state.open_file_tab_from_link("docs/a.md", Some((150, 150))));
    for _ in 0..5 {
        settle(&mut rt);
        rt.update(|state, tx| {
            state.poll_file_scroll(tx);
        });
    }
    assert!(rt.find("file-editor").is_some());
    let file = rt.state.file_tab("docs/a.md").unwrap();
    assert!(file.viewport.get().unwrap().offset > 900.);
    // Opening the file again leaves the view alone.
    let place = file.source_offset.get();
    rt.update(|state, _| state.open_file_tab("b.txt"));
    settle(&mut rt);
    rt.update(|state, _| state.open_file_tab("docs/a.md"));
    settle(&mut rt);
    assert!(rt.find("file-editor").is_some());
    let file = rt.state.file_tab("docs/a.md").unwrap();
    assert_eq!(file.source_offset.get(), place);
}

#[test]
fn an_html_file_is_a_page_only_where_a_web_view_is() {
    use crate::browser_webview::fake::{FakeCall, FakeWebviews};

    let mut rt = no_plugins();
    open_loaded(&mut rt, "a.html", "\u{feff}<p>One</p>");
    assert!(rt.find("file-editor").is_some());
    assert!(rt.find("file-preview-mode").is_none());

    let fake = FakeWebviews::new();
    let factory = fake.factory();
    rt.update(move |state, _| {
        state.browser_webview_available = true;
        state.browser_window_visible = true;
        state.browser_tabs.borrow_mut().set_factory(Some(factory));
    });
    let draw = |rt: &mut Runtime<State>| {
        settle(rt);
        let frames = crate::document_frame::frames(rt);
        let mut tabs = rt.state.browser_tabs.borrow_mut();
        tabs.reconcile_documents(&frames).unwrap();
        let calls = fake.take_calls().into_iter();
        calls.map(|(_, call)| call).collect::<Vec<_>>()
    };
    let calls = draw(&mut rt);
    let [
        FakeCall::CreateDocument(document),
        FakeCall::SetVisible(true),
    ] = calls.as_slice()
    else {
        panic!("{calls:?}");
    };
    let page = String::from_utf8(document.bytes.clone()).unwrap();
    assert!(document.scripts && document.media_type == "text/html");
    assert!(page.starts_with(
        "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; "
    ));
    assert!(page.ends_with("})();</script><p>One</p>"), "{page}");

    // The page stays while its source shows, and loads again once that changed.
    pick_view(&mut rt, "a.html", true);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(false)]);
    pick_view(&mut rt, "a.html", false);
    assert_eq!(draw(&mut rt), [FakeCall::SetVisible(true)]);
    open_loaded(&mut rt, "a.html", "<p>Two</p>");
    let calls = draw(&mut rt);
    assert!(
        matches!(
            calls.as_slice(),
            [FakeCall::Drop, FakeCall::CreateDocument(_), _]
        ),
        "{calls:?}"
    );
    rt.update(|state, _| {
        let tab = WorkspaceTab::File {
            path: "a.html".into(),
        };
        crate::state::finish_workspace_tab_close(state, &tab);
    });
    assert_eq!(draw(&mut rt), [FakeCall::Drop]);
}
