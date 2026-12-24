use serde_json::{Value, json};

use crate::tests::start_synthetic;
use crate::{
    FOCUSED_EVENT, HOVERED_EVENT, NeutralNode, NeutralUiTree, PRESSED_EVENT, PanelRenderInput,
    PluginUiRuntime,
};

const PANEL: &str = r#"
import {createElement as h, useState} from "react";
import {Pressable, Text, TouchableOpacity, View} from "react-native";
const Label = ({state}) => h(Text, null, state.hovered ? (state.pressed ? "both" : "over")
    : state.focused ? "focus" : "rest");
export default client => {
    client.addWorkspacePanel({id: "page", title: "Page", Component: () => {
        const [log, setLog] = useState([]);
        const note = name => () => setLog(log => [...log, name]);
        return h(View, null,
            h(Pressable, {onPress: note("press"), style: ({pressed, hovered}) =>
                ({opacity: pressed ? 0.5 : 1, backgroundColor: hovered ? "red" : "blue"})}),
            h(Pressable, {onPress: note("x")}, state =>
                h(Label, {state})),
            h(Pressable, {style: ({hovered}) => ({backgroundColor: hovered ? "red" : "blue"})}),
            h(Pressable, {style: ({focused, hovered}) =>
                ({borderColor: focused ? "red" : hovered ? "green" : "blue"})}),
            h(TouchableOpacity, {onPressIn: note("in"), onPressOut: note("out")}),
            h(Text, null, log.join()));
    }});
    return () => {};
};"#;

struct Panel {
    runtime: PluginUiRuntime,
    tree: NeutralUiTree,
}

impl Panel {
    fn new() -> Self {
        let runtime = start_synthetic(PANEL).unwrap();
        let input = PanelRenderInput::new("wks", "Workspace");
        let tree = runtime.render_workspace_panel("page", input).unwrap();
        Self { runtime, tree }
    }

    fn child(&self, index: usize) -> &NeutralNode {
        let NeutralNode::Element { children, .. } = &self.tree.root else {
            panic!("{:?}", self.tree.root);
        };
        &children[index]
    }

    fn style(&self, index: usize) -> Value {
        match self.child(index) {
            NeutralNode::Element { style, .. } => json!(style),
            other => panic!("{other:?}"),
        }
    }

    fn hover_style(&self, index: usize) -> Value {
        match self.child(index) {
            NeutralNode::Element { props, .. } => json!(props.get("hoverStyle")),
            other => panic!("{other:?}"),
        }
    }

    fn events(&self, index: usize) -> Vec<(&str, u64)> {
        let NeutralNode::Element { events, .. } = self.child(index) else {
            panic!("{:?}", self.child(index));
        };
        let events = events.iter().map(|(name, id)| (name.as_str(), *id));
        events.collect()
    }

    fn names(&self, index: usize) -> Vec<&str> {
        let events = self.events(index).into_iter();
        events.map(|(name, _)| name).collect()
    }

    fn text(&self, index: usize) -> String {
        let mut node = self.child(index);
        loop {
            match node {
                NeutralNode::Element { children, .. } if children.is_empty() => break "".into(),
                NeutralNode::Element { children, .. } => node = &children[0],
                NeutralNode::Text { text } => break text.clone(),
                NeutralNode::Empty => break "".into(),
            }
        }
    }

    fn send(&mut self, index: usize, event: &str, payload: Option<bool>) {
        let events = self.events(index);
        let (_, id) = events.iter().find(|(name, _)| *name == event).unwrap();
        let payload = payload.map(Value::from);
        let revision = self.tree.revision;
        let tree = self
            .runtime
            .dispatch_ui_event_with_payload(revision, *id, payload);
        self.tree = tree.unwrap();
    }
}

#[test]
fn a_pressable_is_drawn_again_for_the_states_it_shows() {
    let mut panel = Panel::new();
    // The host draws colors on its own, except those of the focus.
    let states = [FOCUSED_EVENT, HOVERED_EVENT, PRESSED_EVENT];
    assert_eq!(
        panel.names(0),
        [FOCUSED_EVENT, HOVERED_EVENT, "onPress", PRESSED_EVENT]
    );
    assert_eq!(panel.names(2), [""; 0]);
    assert_eq!(panel.names(3), states);

    // The control keeps its handlers, so the press goes on.
    let before: Vec<_> = panel.events(0).iter().map(|(_, id)| *id).collect();
    panel.send(0, PRESSED_EVENT, Some(true));
    assert_eq!(panel.style(0)["opacity"], 0.5);
    let after: Vec<_> = panel.events(0).iter().map(|(_, id)| *id).collect();
    assert_eq!(before, after);
    panel.send(0, PRESSED_EVENT, Some(false));
    panel.send(0, "onPress", None);
    assert_eq!(panel.style(0)["opacity"], 1.0);
    assert_eq!(panel.text(5), "press");

    assert_eq!(panel.text(1), "rest");
    panel.send(1, HOVERED_EVENT, Some(true));
    assert_eq!(panel.text(1), "over");
    panel.send(1, PRESSED_EVENT, Some(true));
    assert_eq!(panel.text(1), "both");
    // It hears of what it does not read at the time.
    panel.send(1, FOCUSED_EVENT, Some(true));
    assert_eq!(panel.text(1), "both");
    panel.send(1, HOVERED_EVENT, Some(false));
    assert_eq!(panel.text(1), "focus");
    panel.send(1, FOCUSED_EVENT, Some(false));
    assert_eq!(panel.text(1), "rest");
    panel.send(1, PRESSED_EVENT, Some(false));
    panel.send(1, HOVERED_EVENT, Some(true));
    assert_eq!(panel.text(1), "over");

    assert_eq!(panel.hover_style(3), json!({"borderColor": "green"}));
    let ids = |panel: &Panel| {
        panel
            .events(3)
            .iter()
            .map(|(_, id)| *id)
            .collect::<Vec<_>>()
    };
    let before = ids(&panel);
    panel.send(3, FOCUSED_EVENT, Some(true));
    assert_eq!(before, ids(&panel));
    assert_eq!(panel.style(3)["borderColor"], "red");
    assert_eq!(panel.hover_style(3), json!(null));

    panel.send(4, PRESSED_EVENT, Some(true));
    assert_eq!(panel.style(4)["opacity"], 0.2);
    panel.send(4, PRESSED_EVENT, Some(false));
    assert_eq!(panel.style(4), json!({}));
    assert_eq!(panel.text(5), "press,in,out");
    panel.runtime.shutdown().unwrap();
}
