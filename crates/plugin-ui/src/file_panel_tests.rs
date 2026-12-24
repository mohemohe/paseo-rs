use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::tests::synthetic_bundle;
use crate::types::{RpcEventSink, RpcOutput, RpcSubscriptionEvent};
use crate::{
    AgentEventSink, AgentListInvocation, FilePanelInput, HostCallError, HostCompletion,
    NeutralUiTree, PanelRenderInput, PluginClientHost, PluginFileRequest, PluginFileTarget,
    PluginTabChange, PluginUiEvent, PluginUiRuntime, RpcInvocation,
};

/// One file on disk, with a version that counts its writes.
#[derive(Default)]
struct Disk {
    bytes: Option<Vec<u8>>,
    version: u32,
    watchers: Vec<RpcEventSink>,
    cancelled: usize,
}

impl Disk {
    fn stat(&self) -> Value {
        match &self.bytes {
            Some(bytes) => json!({"status": "ready", "size": bytes.len(), "modifiedAt": "now",
                "revision": self.version.to_string(), "kind": "text", "mimeType": "text/plain"}),
            None => json!({"status": "missing"}),
        }
    }
}

#[derive(Default)]
struct FileHost(Mutex<Disk>);

impl FileHost {
    fn change(&self, bytes: Option<&[u8]>) {
        let mut disk = self.0.lock().unwrap();
        disk.bytes = bytes.map(<[u8]>::to_vec);
        disk.version += 1;
        let stat = disk.stat();
        for watcher in &disk.watchers {
            watcher.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(
                stat.clone(),
            ))));
        }
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().bytes.clone().unwrap()).unwrap()
    }
}

impl PluginClientHost for FileHost {
    fn invoke_rpc(&self, _: RpcInvocation, _: HostCompletion<Result<Value, HostCallError>>) {
        unreachable!()
    }

    fn list_agents(
        &self,
        _: AgentListInvocation,
        _: AgentEventSink,
        _: HostCompletion<Result<(), HostCallError>>,
    ) {
        unreachable!()
    }

    fn file_request(
        &self,
        request: PluginFileRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let mut disk = self.0.lock().unwrap();
        let output = match request {
            PluginFileRequest::Read { target } => {
                assert_eq!(
                    (target.cwd.as_str(), target.path.as_str()),
                    ("/w", "a.notes")
                );
                match disk.bytes.clone() {
                    Some(bytes) => RpcOutput::File {
                        bytes,
                        stat: disk.stat(),
                    },
                    None => RpcOutput::Json(Some(json!({"error": "gone"}))),
                }
            }
            PluginFileRequest::Write {
                content,
                expected_revision,
                ..
            } => {
                let current = disk.version.to_string();
                RpcOutput::Json(Some(
                    if disk.bytes.is_some() && expected_revision == Some(current) {
                        disk.bytes = Some(content.into_bytes());
                        disk.version += 1;
                        let mut result = disk.stat();
                        result["status"] = "written".into();
                        result
                    } else {
                        json!({"status": "conflict", "version": disk.stat()})
                    },
                ))
            }
        };
        completion.complete(Ok(output));
    }

    fn watch_file(&self, _: u64, _: PluginFileTarget, events: RpcEventSink) {
        let mut disk = self.0.lock().unwrap();
        events.send(RpcSubscriptionEvent::Ready);
        events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(
            disk.stat(),
        ))));
        disk.watchers.push(events);
    }

    fn cancel_rpc(&self, _: u64) {
        self.0.lock().unwrap().cancelled += 1;
    }
}

fn file_input(tab: &str, line: Option<(u64, u64)>) -> PanelRenderInput {
    let mut input = PanelRenderInput::new("w", "Workspace");
    input.file = Some(FilePanelInput {
        tab_id: tab.into(),
        path: "a.notes".into(),
        absolute_path: "/w/a.notes".into(),
        target: PluginFileTarget {
            cwd: "/w".into(),
            path: "a.notes".into(),
        },
        line,
        revision: 1,
        hold_writes: false,
    });
    input
}

/// Drains events until the panel shows `text`; returns the other events.
fn wait_for(runtime: &PluginUiRuntime, text: &str) -> Vec<PluginUiEvent> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut others = Vec::new();
    let mut last = None;
    while Instant::now() < deadline {
        for event in runtime.drain_events() {
            match event {
                PluginUiEvent::PanelRendered { tree } => last = Some(shown(&tree)),
                event => others.push(event),
            }
        }
        if last.as_deref() == Some(text) {
            return others;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("expected {text:?}, last {last:?}, events {others:?}");
}

fn shown(tree: &NeutralUiTree) -> String {
    match &tree.root {
        crate::NeutralNode::Text { text } => text.clone(),
        other => format!("{other:?}"),
    }
}

const PANEL: &str = r#"
    import {useEffect} from "react";
    import {useFileText, PluginFileConflictError} from "@getpaseo/plugin/client";
    export default client => {
        let current;
        const Component = ({file, tab, params, workspaceId, openScreen}) => {
            if (typeof openScreen !== "function") return "no openScreen";
            const state = useFileText(file);
            current = {file, tab};
            const line = params.lineStart ? `:${params.lineStart}` : "";
            const body = state.status === "ready" ? state.text
                : state.status === "error" ? state.error.name : "...";
            return `${workspaceId} ${params.path}${line} ${file.name} ${file.extension} ${file.mimeType} ${tab.state ?? "-"} ${body}`;
        };
        client.addFilePanel({id: "notes", title: "Notes", icon: "File",
            files: {extensions: ["notes"], filenames: ["NOTES"]}, Component});
        const command = (id, onSelect) => client.addCommandCenterItem({id, title: id, onSelect});
        command("save", async () => {
            current.tab.setModified(true);
            current.tab.setTitle(" Draft ");
            await current.file.writeText("saved");
            current.tab.setModified(false);
            current.tab.setState("kept");
        });
        command("conflict", async () => {
            try { await current.file.writeText("lost"); }
            catch (error) {
                current.tab.setState(error instanceof PluginFileConflictError ? "conflict" : String(error));
            }
            await current.file.writeText("forced", {force: true});
        });
        command("url", async () => { current.tab.setState(await current.file.url()); });
        return () => {};
    };
"#;

#[test]
fn a_file_panel_reads_writes_and_follows_its_file() {
    let host = Arc::new(FileHost::default());
    host.change(Some(b"\xef\xbb\xbfone"));
    let runtime =
        PluginUiRuntime::start_bundle_with_host(synthetic_bundle(PANEL), host.clone()).unwrap();
    let panel = runtime.contributions().file_panels.remove(0);
    assert_eq!(
        (panel.id.as_str(), panel.title.as_str()),
        ("notes", "Notes")
    );
    assert_eq!(panel.extensions, ["notes"]);
    assert_eq!(panel.filenames, ["NOTES"]);

    runtime
        .render_file_panel("notes", file_input("t", Some((3, 4))))
        .unwrap();
    let about = "w a.notes:3 a.notes notes text/plain";
    wait_for(&runtime, &format!("{about} - one"));

    // The panel's own write does not read the file again, and keeps its byte order mark.
    runtime
        .select_command_center_item("save", &Default::default())
        .unwrap();
    let events = wait_for(&runtime, &format!("{about} kept one"));
    assert_eq!(host.text(), "\u{feff}saved");
    let changes: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::TabChanged { tab, change } => {
                assert_eq!(tab.file, Some(("t".to_owned(), "a.notes".to_owned())));
                assert_eq!(tab.panel_id, "notes");
                Some(change)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        changes,
        [
            PluginTabChange::Modified(true),
            PluginTabChange::Title("Draft".to_owned()),
            PluginTabChange::Modified(false),
            PluginTabChange::State(Some("kept".into())),
        ]
    );

    host.change(Some(b"two"));
    wait_for(&runtime, &format!("{about} kept two"));
    runtime
        .select_command_center_item("url", &Default::default())
        .unwrap();
    wait_for(
        &runtime,
        &format!("{about} data:text/plain;base64,dHdv two"),
    );

    // A change the panel has not heard of yet refuses a write, unless it is forced.
    {
        let mut disk = host.0.lock().unwrap();
        disk.version += 1;
    }
    runtime
        .select_command_center_item("conflict", &Default::default())
        .unwrap();
    wait_for(&runtime, &format!("{about} conflict two"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.text() != "forced" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.text(), "forced");

    host.change(None);
    wait_for(
        &runtime,
        &format!("{about} conflict PluginFileDeletedError"),
    );

    let tree = runtime
        .render_file_panel("notes", file_input("t", None))
        .unwrap();
    assert!(shown(&tree).starts_with("w a.notes a.notes"));
    let other = runtime
        .render_file_panel("notes", file_input("other", None))
        .unwrap();
    assert_ne!(other.instance_id, tree.instance_id);
    runtime.unmount_workspace_panel(tree.instance_id).unwrap();
    runtime.shutdown().unwrap();
    assert!(host.0.lock().unwrap().cancelled >= 1);
}

#[test]
fn writes_wait_while_the_tab_asks_to_close() {
    let host = Arc::new(FileHost::default());
    host.change(Some(b"one"));
    let runtime =
        PluginUiRuntime::start_bundle_with_host(synthetic_bundle(PANEL), host.clone()).unwrap();
    let asking = |tab: &str, hold| {
        let mut input = file_input(tab, None);
        input.file.as_mut().unwrap().hold_writes = hold;
        runtime.render_file_panel("notes", input).unwrap()
    };
    let save = || {
        runtime
            .select_command_center_item("save", &Default::default())
            .unwrap();
    };
    asking("t", false);
    wait_for(&runtime, "w a.notes a.notes notes text/plain - one");
    asking("t", true);
    save();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(host.text(), "one");
    asking("t", false);
    wait_for(&runtime, "w a.notes a.notes notes text/plain kept one");
    assert_eq!(host.text(), "saved");

    // Closing the tab drops what waited.
    host.change(Some(b"two"));
    wait_for(&runtime, "w a.notes a.notes notes text/plain kept two");
    let tree = asking("t", true);
    save();
    runtime.close_file_panel(tree.instance_id).unwrap();
    asking("other", false);
    wait_for(&runtime, "w a.notes a.notes notes text/plain - two");
    assert_eq!(host.text(), "two");
    runtime.shutdown().unwrap();
}

#[test]
fn a_document_frame_shows_the_files_url_only() {
    let host = Arc::new(FileHost::default());
    host.change(Some(b"one"));
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(
            r#"import {createElement} from "react";
            import {useFileUrl} from "@getpaseo/plugin/client";
            import {DocumentFrame} from "@getpaseo/plugin/client/ui";
            export default client => {
                client.addFilePanel({id: "notes", title: "Notes", icon: "File", files: {extensions: ["notes"]},
                    Component: ({file, params}) => {
                        const url = useFileUrl(file);
                        if (url.status !== "ready") return "...";
                        return [url.url, "https://paseo.sh"].map(url =>
                            createElement(DocumentFrame, {key: url, url}));
                    }});
                return () => {};
            };"#,
        ),
        host,
    )
    .unwrap();
    runtime
        .render_file_panel("notes", file_input("t", None))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let urls = loop {
        assert!(Instant::now() < deadline);
        let mut trees = runtime
            .drain_events()
            .into_iter()
            .filter_map(|event| match event {
                PluginUiEvent::PanelRendered { tree } => Some(tree.root),
                _ => None,
            });
        if let Some(crate::NeutralNode::Element { children, .. }) = trees.next_back() {
            break children;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let [
        crate::NeutralNode::Element {
            component, props, ..
        },
        crate::NeutralNode::Empty,
    ] = &urls[..]
    else {
        panic!("{urls:?}");
    };
    assert_eq!(*component, crate::HostComponentKind::DocumentFrame);
    assert_eq!(props["url"], "data:text/plain;base64,b25l");
    runtime.shutdown().unwrap();
}

#[test]
fn file_panel_registrations_are_validated() {
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(
            r#"export default client => {
                const panel = {id: "p", title: "P", icon: "File", files: {extensions: ["MD"]}, Component() { return null; }};
                client.addFilePanel(panel);
                const refused = [
                    panel,
                    {...panel, id: "Bad Id"},
                    {...panel, id: "a", title: ""},
                    {...panel, id: "b", icon: undefined},
                    {...panel, id: "c", files: undefined},
                    {...panel, id: "d", files: {extensions: []}},
                    {...panel, id: "e", files: {extensions: [".md"]}},
                    {...panel, id: "f", files: {extensions: ["md"], filenames: ["a/b"]}},
                    {...panel, id: "g", files: {filenames: ["Makefile"]}},
                    {...panel, id: "h", Component: undefined},
                ];
                for (const contribution of refused) {
                    let failed = false;
                    try { client.addFilePanel(contribution); } catch { failed = true; }
                    if (!failed) throw new Error("accepted " + JSON.stringify(contribution));
                }
                client.addFilePanel({...panel, id: "later", files: {globs: ["*.md"]}})();
                const remove = client.addFilePanel({...panel, id: "removed"});
                remove();
                client.addFilePanel({...panel, id: "newer", files: {extensions: ["a"], globs: []}});
                return () => {};
            };"#,
        ),
        Arc::new(FileHost::default()),
    )
    .unwrap();
    let ids: Vec<_> = runtime
        .contributions()
        .file_panels
        .into_iter()
        .map(|panel| panel.id)
        .collect();
    assert_eq!(ids, ["p", "newer"]);
    runtime.shutdown().unwrap();
}

#[test]
fn a_panel_saves_on_its_way_out_and_follows_a_rename_unless_its_tab_closes() {
    let host = Arc::new(FileHost::default());
    host.change(Some(b"one"));
    let runtime = PluginUiRuntime::start_bundle_with_host(
        synthetic_bundle(
            r#"import {useEffect, useRef, useState} from "react";
            export default client => {
                client.addFilePanel({id: "notes", title: "Notes", icon: "File", files: {extensions: ["notes"]},
                    Component: ({file, tab}) => {
                        const [edits] = useState(() => ({count: 0}));
                        const first = useRef(tab);
                        useEffect(() => { tab.setState({page: 1}); edits.count += 1; },
                            [tab.setState, tab.setModified, tab.setTitle]);
                        useEffect(() => () => { file.writeText(`saved ${file.name}`).catch(() => {}); }, []);
                        const [changes, setChanges] = useState(0);
                        useEffect(() => file.watch(() => setChanges(count => count + 1)), [file]);
                        return `${file.path} ${tab.state?.page} ${edits.count} ${changes}`;
                    }});
                return () => {};
            };"#,
        ),
        host.clone(),
    )
    .unwrap();
    runtime
        .render_file_panel("notes", file_input("t", None))
        .unwrap();
    wait_for(&runtime, "/w/a.notes 1 1 0");

    // The rename gives the same instance another path, and is no change of the contents.
    let mut renamed = file_input("t", None);
    let file = renamed.file.as_mut().unwrap();
    file.path = "b.notes".into();
    file.absolute_path = "/w/b.notes".into();
    file.target.path = "b.notes".into();
    let tree = runtime.render_file_panel("notes", renamed.clone()).unwrap();
    assert_eq!(shown(&tree), "/w/b.notes 1 1 0");
    let saved = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.text() != expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(host.text(), expected);
    };
    runtime.unmount_workspace_panel(tree.instance_id).unwrap();
    saved("saved b.notes");

    runtime
        .render_file_panel("notes", file_input("closed", None))
        .unwrap();
    wait_for(&runtime, "/w/a.notes 1 1 0");
    let tree = runtime
        .render_file_panel("notes", file_input("closed", None))
        .unwrap();
    runtime.close_file_panel(tree.instance_id).unwrap();
    // The next request is answered after the cleanup ran.
    runtime
        .render_file_panel("notes", file_input("t", None))
        .unwrap();
    wait_for(&runtime, "/w/a.notes 1 1 0");
    assert_eq!(host.text(), "saved b.notes");

    // Another program's change that comes with the rename is reported and not written over.
    {
        let mut disk = host.0.lock().unwrap();
        disk.bytes = Some(b"theirs".to_vec());
        disk.version += 1;
    }
    let tree = runtime.render_file_panel("notes", renamed).unwrap();
    wait_for(&runtime, "/w/b.notes 1 1 1");
    runtime.unmount_workspace_panel(tree.instance_id).unwrap();
    runtime
        .render_file_panel("notes", file_input("t", None))
        .unwrap();
    assert_eq!(host.text(), "theirs");
    runtime.shutdown().unwrap();
}

#[test]
fn a_workspace_panel_labels_its_tab_and_finds_its_state_again() {
    let start = |min_width: &str| {
        let source = format!(
            r#"import {{useEffect}} from "react";
            import {{useTabState}} from "@getpaseo/plugin/client";
            import {{z}} from "zod";
            export default client => {{
                client.addWorkspacePanel({{id: "p", title: "P", icon: "File", minWidth: {min_width},
                    Component: ({{tab, context}}) => {{
                        const [page, setPage] = useTabState(tab, z.number(), 0);
                        const {{setModified, setTitle}} = tab;
                        useEffect(() => {{ setModified(true); setTitle("Draft"); setPage(page + 1); }},
                            [setModified, setTitle]);
                        return `${{context}} ${{page}}`;
                    }}}});
                return () => {{}};
            }};"#
        );
        PluginUiRuntime::start_bundle_with_host(
            synthetic_bundle(&source),
            Arc::new(FileHost::default()),
        )
    };
    assert!(start("0").is_err());
    let runtime = start("420.5").unwrap();
    assert_eq!(
        runtime.contributions().workspace_panels[0].min_width,
        Some(421)
    );
    let mut input = PanelRenderInput::new("w", "W");
    input.tab_state = Some(json!(4));
    runtime.render_workspace_panel("p", input).unwrap();
    let events = wait_for(&runtime, "workspace 5");
    let changes: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            PluginUiEvent::TabChanged { tab, change } => {
                assert_eq!((tab.panel_id.as_str(), tab.file), ("p", None));
                Some(change)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        changes,
        [
            PluginTabChange::Modified(true),
            PluginTabChange::Title("Draft".to_owned()),
            PluginTabChange::State(Some(json!(5))),
        ]
    );
    runtime.shutdown().unwrap();
}
