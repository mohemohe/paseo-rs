use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::tests::start_synthetic;
use crate::{
    HostComponentKind, HtmlFrameEvent, NeutralNode, PanelRenderInput, PluginUiEvent,
    PluginUiRuntime,
};

const PANEL: &str = r#"
import {createElement, useRef, useState} from "react";
import {HtmlFrame} from "@getpaseo/plugin/client/ui";
import {Text, Pressable, View} from "react-native";
export default client => {
    client.addWorkspacePanel({id: "page", title: "Page", Component: () => {
        const [first, second] = [useRef(null), useRef(null)];
        const [log, setLog] = useState([]);
        const [props, setProps] = useState(PROPS);
        const ref = props.active === false ? second : first;
        const note = name => value => setLog(log => [...log, [name, value]]);
        return createElement(View, null,
            createElement(HtmlFrame, {ref, ...props, onLoad: note("load"), onMessage: note("message"),
                onError: note("error"), onContentHeight: note("height")}),
            createElement(Pressable, {onPress: () => ref.current.postMessage({n: log.length})}),
            createElement(Pressable, {onPress: () => setProps({...props, active: false})}),
            createElement(Text, null, JSON.stringify(log)));
    }});
    return () => {};
};"#;

struct Panel {
    runtime: PluginUiRuntime,
    children: Vec<NeutralNode>,
    revision: u64,
    posts: Vec<String>,
}

impl Panel {
    fn new(props: Value) -> Self {
        let runtime = start_synthetic(&PANEL.replace("PROPS", &props.to_string())).unwrap();
        let input = PanelRenderInput::new("wks", "Workspace");
        let tree = runtime.render_workspace_panel("page", input).unwrap();
        let mut panel = Self {
            runtime,
            children: Vec::new(),
            revision: 0,
            posts: Vec::new(),
        };
        panel.show(tree);
        panel.drain();
        panel
    }

    fn show(&mut self, tree: crate::NeutralUiTree) {
        let NeutralNode::Element { children, .. } = tree.root else {
            panic!("{:?}", tree.root);
        };
        self.children = children;
        self.revision = tree.revision;
    }

    fn drain(&mut self) {
        for event in self.runtime.drain_events() {
            match event {
                PluginUiEvent::PanelRendered { tree } => self.show(tree),
                PluginUiEvent::HtmlFramePost { frame, text } => {
                    let (component, props, _) = self.frame();
                    let gone = *component == HostComponentKind::View;
                    assert!(gone || props["frame"] == frame);
                    self.posts.push(text);
                }
                _ => {}
            }
        }
    }

    fn frame(&self) -> (&HostComponentKind, Value, Value) {
        let NeutralNode::Element {
            component,
            props,
            style,
            ..
        } = &self.children[0]
        else {
            panic!("{:?}", self.children);
        };
        (component, json!(props), json!(style))
    }

    fn prop(&self, name: &str) -> String {
        self.frame().1[name].as_str().unwrap().to_owned()
    }

    fn log(&self) -> Value {
        let NeutralNode::Element { children, .. } = &self.children[3] else {
            panic!("{:?}", self.children);
        };
        let [NeutralNode::Text { text }] = &children[..] else {
            panic!("{children:?}");
        };
        serde_json::from_str(text).unwrap()
    }

    /// Sends an event and waits until what it changes is drawn.
    fn event(&mut self, event: HtmlFrameEvent, until: impl Fn(&Self) -> bool) {
        let frame = self.prop("frame");
        self.runtime.html_frame_event(frame, event).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            if until(self) {
                break;
            }
            assert!(Instant::now() < deadline, "{:?}", self.children);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn page(&mut self, message: Value, until: impl Fn(&Self) -> bool) {
        self.event(HtmlFrameEvent::Message(message.to_string()), until);
    }

    fn internal(&mut self, message: Value, until: impl Fn(&Self) -> bool) {
        self.page(json!({"__paseoHtmlFrame": message}), until);
    }

    fn press(&mut self, index: usize) {
        let NeutralNode::Element { events, .. } = &self.children[index] else {
            panic!("{:?}", self.children);
        };
        let tree = self
            .runtime
            .dispatch_ui_event(self.revision, events["onPress"]);
        self.show(tree.unwrap());
        self.drain();
    }
}

#[test]
fn a_page_and_its_plugin_exchange_messages() {
    let mut panel = Panel::new(json!({"html": "<p>Hi</p>"}));
    let (component, props, style) = panel.frame();
    assert_eq!(*component, HostComponentKind::HtmlFrame);
    assert_eq!(props["html"], "<p>Hi</p>");
    assert_eq!(props["scroll"], false);
    assert_eq!(style["height"], 80.0);

    // What is posted before the page loaded waits for it.
    panel.press(1);
    assert!(panel.posts.is_empty());
    panel.internal(json!({"type": "ready", "token": "forged"}), |_| true);
    let token = panel.prop("token");
    let ready = json!({"type": "ready", "token": token});
    panel.internal(ready.clone(), |panel| {
        panel.log() == json!([["load", null]])
    });
    assert_eq!(panel.posts, [r#"{"n":0}"#]);
    panel.press(1);
    assert_eq!(panel.posts.pop().unwrap(), r#"{"n":1}"#);

    panel.page(json!({"a": [1]}), |panel| {
        panel.log()[1] == json!(["message", {"a": [1]}])
    });
    let height = json!({"type": "height", "height": 200.2});
    panel.internal(height, |panel| panel.frame().2["height"] == 201.0);
    assert_eq!(panel.log()[2], json!(["height", {"height": 201}]));
    let height = json!({"type": "height", "height": 5000});
    panel.internal(height, |panel| panel.frame().2["height"] == 1400.0);
    assert_eq!(panel.frame().1["scroll"], true);

    let error = json!({"type": "error", "message": "x is not defined"});
    let script = json!(["error", {"type": "script", "message": "x is not defined"}]);
    panel.internal(error, |panel| panel.log()[4] == script);
    panel.internal(json!({"type": "height", "height": -1}), |panel| {
        panel.log()[5][1]["message"] == "malformed internal message"
    });
    panel.event(HtmlFrameEvent::Oversize, |panel| {
        panel.log()[6][1]["message"] == "page message is larger than 4 MB"
    });

    // A view that is gone takes nothing until its successor loaded.
    panel.event(HtmlFrameEvent::Unloaded, |_| true);
    let posts = panel.posts.len();
    panel.press(1);
    assert_eq!(panel.posts.len(), posts);
    panel.internal(ready, |panel| panel.log()[7][0] == "load");
    assert_eq!(panel.posts.len(), posts + 1);

    // An inactive frame leaves its room.
    panel.press(2);
    let (component, _, style) = panel.frame();
    assert_eq!(*component, HostComponentKind::View);
    assert_eq!(style["height"], 1400.0);
    // It has another ref now, which can post as well.
    panel.press(1);
    panel.runtime.shutdown().unwrap();
}

#[test]
fn only_plain_web_origins_reach_the_policy() {
    let panel = Panel::new(json!({
        "html": "",
        "height": 300,
        "csp": {
            "resourceDomains": ["https://CDN.example.org/npm/", "https://cdn.example.org/npm/",
                "https://*.example.org:8443", "wss://a.example.org", "http://example.org",
                "https://127.0.0.1", "https://0x7f.0x1", "https://example.org/../", "*", 1],
            "connectDomains": "https://example.org",
        },
    }));
    let (_, props, style) = panel.frame();
    assert_eq!(
        props["resourceSources"],
        json!(["https://cdn.example.org/npm/", "https://*.example.org:8443"])
    );
    assert_eq!(props["connectSources"], json!([]));
    assert_eq!(
        (&style["height"], &props["scroll"]),
        (&json!(300.0), &json!(true))
    );
    let log = panel.log();
    let dropped: Vec<_> = log.as_array().unwrap().iter().map(|row| &row[1]).collect();
    assert_eq!(dropped.len(), 8, "{log}");
    assert_eq!(
        dropped[0],
        &json!({
            "type": "csp",
            "list": "resourceDomains",
            "entry": "wss://a.example.org",
            "message": "resourceDomains: dropped \"wss://a.example.org\" (resources load over https only)",
        })
    );
    let reasons = [
        "with no other characters)",
        "(IP addresses are not allowed)",
        "(IP addresses are not allowed)",
        "(path segments must not be . or ..)",
        "with no other characters)",
        "dropped a number value (not a string)",
        "connectDomains: expected an array",
    ];
    for (dropped, reason) in dropped[1..].iter().zip(reasons) {
        let message = dropped["message"].as_str().unwrap();
        assert!(message.ends_with(reason), "{message}");
    }
    panel.runtime.shutdown().unwrap();
}

#[test]
fn an_agent_chat_names_its_agent_and_composer() {
    let runtime = start_synthetic(
        r#"import {createElement} from "react";
        import {AgentChat} from "@getpaseo/plugin/client/ui";
        import {View} from "react-native";
        const chat = props => createElement(AgentChat, {agentId: "a", ...props});
        export default client => {
            client.addWorkspacePanel({id: "page", title: "Page", Component: () =>
                createElement(View, null, chat(), chat({composer: false}),
                    chat({hostId: "h", composer: {controls: "none", placeholder: "Ask"}}))});
            return () => {};
        };"#,
    )
    .unwrap();
    let input = PanelRenderInput::new("wks", "Workspace");
    let tree = runtime.render_workspace_panel("page", input).unwrap();
    let NeutralNode::Element { children, .. } = tree.root else {
        panic!("{:?}", tree.root);
    };
    let chats = children.iter().map(|node| match node {
        NeutralNode::Element {
            component: HostComponentKind::AgentChat,
            props,
            style,
            ..
        } => {
            assert_eq!(style["flex"], json!(1));
            json!(props)
        }
        node => panic!("{node:?}"),
    });
    let composer = json!({"controls": "none", "placeholder": "Ask"});
    assert_eq!(
        chats.collect::<Vec<_>>(),
        [
            json!({"agentId": "a", "composer": {}}),
            json!({"agentId": "a"}),
            json!({"agentId": "a", "hostId": "h", "composer": composer}),
        ]
    );
    runtime.shutdown().unwrap();
}
