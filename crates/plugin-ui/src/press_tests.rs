use serde_json::{Value, json};

use std::time::{Duration, Instant};

use crate::tests::start_synthetic;
use crate::{
    FOCUSED_EVENT, HOVERED_EVENT, NeutralNode, NeutralUiTree, PRESSED_EVENT, PanelRenderInput,
    PluginUiEvent, PluginUiRuntime,
};

const PANEL: &str = r#"
import {createElement as h, useState} from "react";
import {Pressable, Text, TouchableHighlight, TouchableOpacity, View} from "react-native";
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
            h(Text, null, log.join()),
            h(Pressable, {onPress: note("short"), onLongPress: () => note("long" + log.length)(),
                onPressIn: note("down"), delayLongPress: 10, delayPressIn: 0}),
            h(TouchableHighlight, {onPress: note("lit"), underlayColor: "red"}, h(Text, null, "a")),
            h(TouchableHighlight, null, "b"),
            h(Pressable, {delayLongPress: 10, delayPressIn: 0, ...Object.fromEntries(
                ["onPress", "onPressIn", "onLongPress"].map(name => [name, event => {
                    event.stopPropagation();
                    const {pageX, locationY} = event.nativeEvent;
                    note(`${name}:${pageX}:${locationY}`)();
                }]))}));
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
        self.send_json(index, event, payload.map(Value::from));
    }

    /// Waits for what a timer draws.
    fn wait_for_text(&mut self, index: usize, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.text(index) != text {
            assert!(Instant::now() < deadline, "{}", self.text(index));
            for event in self.runtime.drain_events() {
                if let PluginUiEvent::PanelRendered { tree } = event {
                    self.tree = tree;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn send_json(&mut self, index: usize, event: &str, payload: Option<Value>) {
        let events = self.events(index);
        let (_, id) = events.iter().find(|(name, _)| *name == event).unwrap();
        let revision = self.tree.revision;
        let tree = self
            .runtime
            .dispatch_ui_event_with_payload(revision, *id, payload);
        self.tree = tree.unwrap();
    }
}

#[test]
fn a_long_press_is_not_a_click() {
    let mut panel = Panel::new();
    assert_eq!(panel.names(6), ["onPress", PRESSED_EVENT]);
    panel.send_json(6, PRESSED_EVENT, Some(json!({"on": true})));
    // The handler of the last render runs, which knows of the press.
    panel.wait_for_text(5, "down,long1");
    panel.send(6, PRESSED_EVENT, Some(false));
    panel.send(6, "onPress", None);
    assert_eq!(panel.text(5), "down,long1");

    panel.send_json(6, PRESSED_EVENT, Some(json!({"on": true})));
    panel.send_json(6, PRESSED_EVENT, Some(json!({"on": false})));
    panel.send(6, "onPress", None);
    std::thread::sleep(Duration::from_millis(30));
    let input = PanelRenderInput::new("wks", "Workspace");
    panel.tree = panel.runtime.render_workspace_panel("page", input).unwrap();
    assert_eq!(panel.text(5), "down,long1,down,short");
    panel.runtime.shutdown().unwrap();
}

#[test]
fn press_handlers_take_the_point_of_the_pointer() {
    let mut panel = Panel::new();
    let at = |x: i32| json!({"on": true, "x": x, "y": 2, "localX": 3, "localY": 4});
    panel.send_json(9, "onPress", Some(at(5)));
    panel.send(9, "onPress", None);
    panel.send_json(9, PRESSED_EVENT, Some(at(6)));
    let log = "onPress:5:4,onPress:0:0,onPressIn:6:4,onLongPress:6:4";
    panel.wait_for_text(5, log);
    panel.runtime.shutdown().unwrap();
}

#[test]
fn a_touchable_highlight_shows_its_underlay_while_pressed() {
    let mut panel = Panel::new();
    assert_eq!(panel.names(8), [""; 0]);
    panel.send(7, PRESSED_EVENT, Some(true));
    assert_eq!(panel.style(7)["backgroundColor"], "red");
    let NeutralNode::Element { children, .. } = panel.child(7) else {
        panic!("{:?}", panel.child(7));
    };
    assert!(matches!(&children[0], NeutralNode::Element { style, .. } if style["opacity"] == 0.85));
    panel.send(7, PRESSED_EVENT, Some(false));
    assert_eq!(panel.style(7), json!({}));
    panel.runtime.shutdown().unwrap();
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
