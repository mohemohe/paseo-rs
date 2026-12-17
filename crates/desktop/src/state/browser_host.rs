use super::{BridgeCommand, State, WorkspaceTab, WorkspaceTabSlot, close_workspace_tab};
use crate::browser_automation::{
    AutomationHost, Capture, DialogCapture, Input, SendInput, TabInfo,
};
use paseo_protocol::browser::{
    BrowserAutomationCommandName, BrowserAutomationExecuteRequest as Request,
    BrowserAutomationExecuteResponsePayload as Response,
};
use std::time::{Duration, Instant};

pub(super) fn now_ms() -> u64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64
}

impl State {
    pub(super) fn reply_browser(&self, responses: impl IntoIterator<Item = Response>) {
        if let Some(commands) = &self.bridge_commands {
            for response in responses {
                let _ = commands.send(BridgeCommand::BrowserAutomationResponse(response));
            }
        }
    }

    pub(crate) fn start_browser_automation(&mut self, request: Request) {
        // Idle events predate this command and cannot complete its navigation.
        if self.browser_automation.is_idle() {
            self.browser_ipc_inbox.clear();
            self.browser_page_loads.clear();
        }
        let closing = request.command.command == BrowserAutomationCommandName::CloseTab;
        let mut runner = std::mem::take(&mut self.browser_automation);
        let reply = runner.start(request, now_ms(), self);
        self.browser_automation = runner;
        // During dispatch the tab close hook saw the temporary empty runner.
        if closing
            && let Some(Ok(result)) = reply.as_ref().map(|r| &r.outcome)
            && let Some(id) = result["browserId"].as_str()
        {
            self.browser_tab_closed(id);
        }
        self.reply_browser(reply);
    }

    pub(super) fn drain_browser_events(&mut self) {
        if self.browser_automation.is_idle() {
            return;
        }
        let now = now_ms();
        for (id, body) in std::mem::take(&mut self.browser_ipc_inbox) {
            let replies = self.browser_automation.on_ipc(&id, &body, now);
            self.reply_browser(replies);
        }
        for (id, url) in std::mem::take(&mut self.browser_page_loads) {
            let replies = self
                .browser_automation
                .on_page_load_finished(&id, &url, now);
            self.reply_browser(replies);
        }
    }

    pub(super) fn browser_load_started(&mut self, id: &str) {
        let replies = self.browser_automation.on_page_load_started(id, now_ms());
        self.reply_browser(replies);
    }

    pub(super) fn browser_tab_closed(&mut self, id: &str) {
        let replies = self.browser_automation.on_tab_closed(id);
        self.reply_browser(replies);
    }

    pub(super) fn remove_browser(&mut self, id: &str) {
        if let Some(host) = self.browsers.remove(id).map(|browser| browser.server_id)
            && !self
                .browsers
                .values()
                .any(|browser| browser.server_id == host)
        {
            self.pending_browser_proxy_hosts.remove(&host);
            self.pending_browser_proxy_feature_requests.remove(&host);
        }
        self.browser_tab_closed(id);
        self.browser_tabs.borrow_mut().remove(id);
    }

    pub(crate) fn poll_browser_loads(&mut self) -> (bool, Option<Duration>) {
        self.poll_browser_loads_at(now_ms())
    }

    fn poll_browser_loads_at(&mut self, now: u64) -> (bool, Option<Duration>) {
        let mut changed = false;
        let next = self
            .browsers
            .values_mut()
            .filter_map(|browser| {
                let loading = browser.loading;
                let remaining = browser.poll_loading(now);
                changed |= loading != browser.loading;
                remaining
            })
            .min();
        (changed, next.map(Duration::from_millis))
    }

    pub(crate) fn poll_browser_automation(&mut self) -> Option<Duration> {
        if self.browser_automation.is_idle() {
            return None;
        }
        let now = now_ms();
        let replies = self.browser_automation.tick(now);
        self.reply_browser(replies);
        self.browser_automation
            .next_deadline_ms()
            .map(|deadline| Duration::from_millis(deadline.saturating_sub(now)))
    }

    fn ensure_browser_view(&self, id: &str, restore: bool) -> Result<(), String> {
        let browser = self.browsers.get(id).ok_or("Browser tab not found")?;
        let server_id = browser.server_id.clone();
        if self.pending_browser_proxy_hosts.contains(&server_id) {
            // Creating the webview now would load a restored loopback URL against this Mac
            // instead of the remote host (#652).
            return Err("Browser proxy is not ready for this host".into());
        }
        let mut tabs = self.browser_tabs.borrow_mut();
        let sink = tabs.sinks()(id);
        let url = (restore && !browser.url.is_empty()).then(|| browser.url.clone());
        tabs.ensure(id, &server_id, url, sink)
    }
}

impl AutomationHost for State {
    fn native_input(&self, id: &str) -> Option<SendInput> {
        if !self.browser_tabs.borrow().native_capabilities().input {
            return None;
        }
        let tabs = self.browser_tabs.clone();
        let id = id.to_owned();
        Some(Box::new(move |input| {
            let tabs = tabs.borrow();
            let view = tabs.view(&id)?;
            match input {
                Input::Text(text) => view.insert_text(&text),
                Input::Events(events) => view.send_input(&events),
            }
        }))
    }

    fn dialog_capture(&self, id: &str, restore: bool) -> Option<DialogCapture> {
        if !self.browser_tabs.borrow().native_capabilities().dialogs {
            return None;
        }
        self.ensure_browser_view(id, restore).ok()?;
        let tabs = self.browser_tabs.clone();
        tabs.borrow().view(id).ok()?.set_dialog_capture(true).ok()?;
        let id = id.to_owned();
        Some(DialogCapture(Box::new(move || {
            if let Ok(view) = tabs.borrow().view(&id) {
                let _ = view.set_dialog_capture(false);
            }
        })))
    }

    fn capture(&self, id: &str, call_id: &str) -> Result<Option<Capture>, String> {
        if !self.browser_tabs.borrow().native_capabilities().screenshot {
            return Ok(None);
        }
        self.ensure_browser_view(id, true)?;
        let tabs = self.browser_tabs.clone();
        let id = id.to_owned();
        let call_id = call_id.to_owned();
        Ok(Some(Box::new(move |target| {
            tabs.borrow().take_screenshot(&id, &call_id, target)
        })))
    }

    fn resize(&mut self, id: &str, width: u32, height: u32) {
        self.browser_tabs.borrow_mut().resize(id, width, height);
    }

    fn upload_root(&self, workspace_id: &str) -> Option<&str> {
        self.workspaces
            .iter()
            .find(|w| self.row_actions.local && w.id == workspace_id && !w.path.trim().is_empty())
            .map(|w| w.path.as_str())
    }

    fn tabs(&self) -> Vec<TabInfo> {
        let mut tabs = Vec::new();
        // Layout keys are daemon workspace descriptor ids, shared by all panes.
        for (workspace_id, layout) in &self.workspace_tabs {
            for (pane, focused) in layout.panes() {
                for slot in &pane.slots {
                    let WorkspaceTabSlot::Other(WorkspaceTab::Browser { browser_id }) = slot else {
                        continue;
                    };
                    let Some(browser) = self.browsers.get(browser_id) else {
                        continue;
                    };
                    tabs.push(TabInfo {
                        browser_id: browser_id.clone(),
                        workspace_id: Some(workspace_id.clone()),
                        url: if browser.url.is_empty() {
                            "about:blank".into()
                        } else {
                            browser.url.clone()
                        },
                        title: browser.title(),
                        is_active: focused
                            && workspace_id == &self.selected_workspace
                            && pane.selected.as_ref() == Some(slot),
                        is_loading: browser.loading,
                    });
                }
            }
        }
        tabs
    }

    fn evaluate(&mut self, id: &str, script: &str) -> Result<(), String> {
        self.ensure_browser_view(id, true)?;
        self.browser_tabs.borrow().evaluate(id, script)
    }

    fn history_available(&mut self, id: &str, forward: bool) -> Option<bool> {
        self.ensure_browser_view(id, true).ok()?;
        let tabs = self.browser_tabs.borrow();
        if forward {
            tabs.can_go_forward(id)
        } else {
            tabs.can_go_back(id)
        }
    }

    fn reload(&mut self, id: &str) -> Result<(), String> {
        self.ensure_browser_view(id, true)?;
        self.browser_tabs.borrow().reload(id)
    }

    fn load_url(&mut self, id: &str, url: &str) -> Result<(), String> {
        self.ensure_browser_view(id, false)?;
        let browser = self.browsers.get_mut(id).ok_or("Browser tab not found")?;
        browser.address = rune::TextEdit::new(url);
        if !browser.commit_in(self.settings.lang()) {
            return Err("Invalid browser URL".into());
        }
        self.layout.dirty = true;
        let result = self.browser_tabs.borrow_mut().navigate(id, &browser.url);
        browser.webview_error = result.as_ref().err().cloned();
        result
    }

    fn new_tab(
        &mut self,
        workspace_id: Option<&str>,
        url: Option<&str>,
    ) -> Result<(String, Option<String>), String> {
        let workspace = workspace_id.unwrap_or(&self.selected_workspace);
        if !self.workspaces.iter().any(|w| w.id == workspace) {
            return Err("workspace is not open in this window".into());
        }
        let workspace = workspace.to_owned();
        let id = self.insert_browser_tab(workspace.clone(), url.map(str::to_owned));
        if let Err(error) = self.ensure_browser_view(&id, true) {
            self.close_tab(&id);
            return Err(error);
        }
        if let Some(browser) = self.browsers.get_mut(&id) {
            browser.load_started(now_ms());
        }
        Ok((id, Some(workspace)))
    }

    fn close_tab(&mut self, id: &str) -> bool {
        let tab = WorkspaceTab::Browser {
            browser_id: id.into(),
        };
        let slot = WorkspaceTabSlot::Other(tab.clone());
        if self.selected_workspace_tabs().contains(&slot) {
            close_workspace_tab(self, &tab);
            return true;
        }
        // Closing a background tab must not switch the user's workspace or pane.
        for layout in self.workspace_tabs.values_mut() {
            if layout.panes().any(|(pane, _)| pane.slots.contains(&slot)) {
                layout.update_panes(|pane| pane.slots.retain(|s| s != &slot));
                self.layout.dirty = true;
                self.remove_browser(id);
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_webview::{
        WebviewEvent,
        fake::{FakeCall, FakeWebviews},
    };
    use paseo_protocol::browser::{BrowserAutomationCommand, BrowserAutomationCommandName::*};
    use serde_json::json;

    fn request(command: BrowserAutomationCommandName, id: &str, call: &str) -> Request {
        Request {
            request_id: call.into(),
            subscription_id: None,
            agent_id: None,
            cwd: None,
            workspace_id: None,
            command: BrowserAutomationCommand {
                command,
                args: json!({"browserId":id}),
            },
        }
    }

    fn with_views() -> (State, FakeWebviews) {
        let state = State::default();
        let fake = FakeWebviews::new();
        state
            .browser_tabs
            .borrow_mut()
            .set_factory(Some(fake.factory()));
        (state, fake)
    }

    #[test]
    fn pending_browser_proxy_host_blocks_webview_creation_on_operations() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let workspace = state.selected_workspace.clone();
        let id = "pending-tab".to_owned();
        state.browsers.insert(
            id.clone(),
            crate::browser::BrowserState::new(
                &workspace,
                "peer",
                Some("http://127.0.0.1:8080/".into()),
            ),
        );
        state.pending_browser_proxy_hosts.insert("peer".into());

        assert!(state.reload(&id).is_err());
        assert!(state.load_url(&id, "http://127.0.0.1:8080/next").is_err());
        assert!(
            fake.calls().is_empty(),
            "a pending host must not create a webview through browser operations"
        );
        Ok(())
    }

    #[test]
    fn browser_load_timeout_restarts_and_history_is_directional() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        fake.set_history(&id, true, false);
        assert_eq!(state.history_available(&id, false), Some(true));
        assert_eq!(state.history_available(&id, true), Some(false));
        let browser = state.browsers.get_mut(&id).unwrap();
        browser.load_started(0);
        browser.load_started(20);
        assert_eq!(
            state.poll_browser_loads_at(30_020),
            (false, Some(Duration::from_millis(1)))
        );
        assert_eq!(state.poll_browser_loads_at(30_021), (true, None));
        assert!(!state.browsers[&id].loading);
        Ok(())
    }

    #[test]
    fn browser_host_targets_background_workspace_without_changing_focus() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let selected = state.selected_workspace.clone();
        let other = state
            .workspaces
            .iter()
            .find(|w| w.id != selected)
            .unwrap()
            .id
            .clone();
        let (first, _) = state.new_tab(None, None)?;
        assert!(state.split_pane(crate::state::PaneDirection::Right));
        let (second, _) = state.new_tab(None, None)?;
        let active = state.active_tab.clone();
        fake.take_calls();
        let (background, owner) = state.new_tab(Some(&other), Some("https://example.org/"))?;
        assert!(
            matches!(fake.take_calls().as_slice(), [(target, FakeCall::Create(spec))]
            if target == &background && spec.url.as_deref() == Some("https://example.org/")
            && spec.initial_bounds == [0., 0., 1280., 800.])
        );
        assert_eq!(owner.as_ref(), Some(&other));
        assert_eq!(state.selected_workspace, selected);
        assert_eq!(state.active_tab, active);
        let tabs = state.tabs();
        assert!(tabs.iter().any(|t| t.browser_id == background
            && t.workspace_id == owner
            && t.url == "https://example.org/"
            && t.is_loading
            && !t.is_active));
        state.apply_browser_event(
            &background,
            WebviewEvent::PageLoadFinished("https://example.org/".into()),
        );
        assert!(
            state
                .tabs()
                .iter()
                .any(|t| t.browser_id == background && !t.is_loading)
        );
        assert!(tabs.iter().any(|t| t.browser_id == first && !t.is_active));
        assert!(tabs.iter().any(|t| t.browser_id == second && t.is_active));
        Ok(())
    }

    #[test]
    fn browser_focus_ipc_targets_only_displayed_tabs() -> Result<(), String> {
        let (mut state, _) = with_views();
        let (hidden, _) = state.new_tab(None, None)?;
        let (first, _) = state.new_tab(None, None)?;
        assert!(state.split_pane(crate::state::PaneDirection::Right));
        let (second, _) = state.new_tab(None, None)?;
        let focus = || WebviewEvent::Ipc(r#"{"paseoFocus":1}"#.into());
        state.apply_browser_event(&hidden, focus());
        assert!(
            state
                .tabs()
                .iter()
                .any(|t| t.browser_id == second && t.is_active)
        );
        state.apply_browser_event(&first, focus());
        assert!(
            state
                .tabs()
                .iter()
                .any(|t| t.browser_id == first && t.is_active)
        );
        assert!(state.browser_ipc_inbox.is_empty());
        Ok(())
    }

    #[test]
    fn browser_host_lists_pane_selection_and_committed_addresses() -> Result<(), String> {
        let (mut state, _) = with_views();
        let ws = state.selected_workspace.clone();
        assert!(state.new_tab(Some("missing"), None).is_err());
        let (first, owner) = state.new_tab(Some(&ws), Some("https://example.org/"))?;
        assert_eq!(owner.as_ref(), Some(&ws));
        state.apply_browser_event(&first, WebviewEvent::TitleChanged("Example".into()));
        state.apply_browser_event(
            &first,
            WebviewEvent::PageLoadStarted("https://example.org/".into()),
        );
        let (second, _) = state.new_tab(None, None)?;
        let tabs = state.tabs();
        assert_eq!(
            tabs[0],
            TabInfo {
                browser_id: first.clone(),
                workspace_id: Some(ws),
                url: "https://example.org/".into(),
                title: "Example".into(),
                is_active: false,
                is_loading: true,
            }
        );
        assert_eq!(tabs[1].url, "about:blank");
        assert!(tabs[1].is_active);
        assert!(state.close_tab(&first));
        assert!(!state.close_tab(&first));
        assert!(state.close_tab(&second));
        assert!(state.tabs().is_empty());
        Ok(())
    }

    #[test]
    fn browser_host_dispatches_ipc_and_cancels_on_close() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.start_browser_automation(request(Snapshot, &id, "snapshot-1"));
        assert!(state.poll_browser_automation().is_some());
        assert!(fake.calls().iter().any(|(target, call)| target == &id
            && matches!(call, FakeCall::Evaluate(script) if script.contains("snapshot-1"))));
        state.apply_browser_event(
            &id,
            WebviewEvent::Ipc(
                json!({
                    "paseoAutomation":1, "callId":"snapshot-1", "ok":true, "result":{"text":"page"}
                })
                .to_string(),
            ),
        );
        let BridgeCommand::BrowserAutomationResponse(reply) = rx.try_recv().unwrap() else {
            panic!("expected snapshot response")
        };
        assert_eq!(reply.request_id, "snapshot-1");
        assert_eq!(reply.outcome.unwrap()["text"], "page");
        assert!(state.poll_browser_automation().is_none());

        state.start_browser_automation(request(Snapshot, &id, "snapshot-2"));
        state.start_browser_automation(request(CloseTab, &id, "close"));
        let BridgeCommand::BrowserAutomationResponse(reply) = rx.try_recv().unwrap() else {
            panic!("expected cancellation")
        };
        assert_eq!(reply.request_id, "snapshot-2");
        assert_eq!(
            reply.outcome.unwrap_err().code,
            paseo_protocol::browser::BrowserAutomationErrorCode::BrowserTabClosed
        );
        assert!(state.poll_browser_automation().is_none());
        Ok(())
    }

    #[test]
    fn browser_host_navigation_waits_for_a_fresh_load() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        state.apply_browser_event(
            &id,
            WebviewEvent::PageLoadFinished("https://example.com/".into()),
        );
        let url = "https://example.org/";
        let mut navigate = request(Navigate, &id, "navigate");
        navigate.command.args["url"] = json!(url);
        state.layout.dirty = false;
        state.start_browser_automation(navigate);
        assert!(state.layout.dirty);
        assert_eq!(state.browsers[&id].url, url);
        assert_eq!(state.browsers[&id].address.text, url);
        assert!(
            fake.calls()
                .contains(&(id.clone(), FakeCall::LoadUrl(url.into())))
        );
        assert!(state.poll_browser_automation().is_some());
        state.apply_browser_event(&id, WebviewEvent::PageLoadStarted(url.into()));
        let startup = "https://example.org/start";
        state.apply_browser_event(
            &id,
            WebviewEvent::Ipc(json!({"paseoLocation":1,"href":startup}).to_string()),
        );
        assert_eq!(state.browsers[&id].address.text, startup);
        assert!(state.poll_browser_automation().is_some());
        state.apply_browser_event(&id, WebviewEvent::PageLoadFinished(startup.into()));
        assert!(state.poll_browser_automation().is_none());
        Ok(())
    }

    #[test]
    fn browser_fragment_navigation_completes_without_focusing_visible_view() -> Result<(), String> {
        let (mut state, fake) = with_views();
        state.browser_webview_available = true;
        let url = "https://example.org/";
        let (id, _) = state.new_tab(None, Some(url))?;
        let server_id = state.browsers[&id].server_id.clone();
        state.apply_browser_event(&id, WebviewEvent::PageLoadFinished(url.into()));
        {
            let mut views = state.browser_tabs.borrow_mut();
            let sinks = views.sinks();
            views.reconcile(
                &[crate::browser_tabs::TabView {
                    browser_id: id.clone(),
                    server_id,
                    url: Some(url.into()),
                    rect: Some([0., 0., 640., 480.]),
                }],
                sinks,
            );
        }
        fake.take_calls();
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        let href = "https://example.org/#next";
        let mut navigate = request(Navigate, &id, "fragment");
        navigate.command.args["url"] = json!(href);
        state.start_browser_automation(navigate);
        assert!(state.poll_browser_automation().is_some());
        state.apply_browser_event(
            &id,
            WebviewEvent::Ipc(json!({"paseoLocation":1,"href":href}).to_string()),
        );
        let BridgeCommand::BrowserAutomationResponse(reply) = rx.try_recv().unwrap() else {
            panic!("expected navigate response")
        };
        assert_eq!(reply.outcome.unwrap()["url"], href);
        assert_eq!(
            fake.take_calls(),
            [(id.clone(), FakeCall::LoadUrl(href.into()))]
        );
        state.commit_browser_address(&id);
        assert_eq!(
            fake.take_calls(),
            [
                (id.clone(), FakeCall::LoadUrl(href.into())),
                (id, FakeCall::Focus)
            ]
        );
        Ok(())
    }

    #[test]
    fn browser_wait_restarts_on_both_page_events() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        let mut wait = request(Wait, &id, "pending-wait");
        wait.command.args["text"] = json!("ready");
        state.start_browser_automation(wait);
        for event in [
            WebviewEvent::PageLoadStarted("https://example.org/".into()),
            WebviewEvent::PageLoadFinished("https://example.org/".into()),
        ] {
            fake.take_calls();
            state.apply_browser_event(&id, event);
            assert!(
                matches!(fake.take_calls().as_slice(), [(target, FakeCall::Evaluate(script))] if target == &id && script.contains("pending-wait"))
            );
        }
        Ok(())
    }

    #[test]
    fn browser_workspace_removal_closes_pending_requests_and_drops_the_view() -> Result<(), String>
    {
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        state.start_browser_automation(request(Snapshot, &id, "pending"));
        assert!(state.poll_browser_automation().is_some());

        state
            .workspaces
            .retain(|ws| ws.id != state.selected_workspace);
        state.reconcile_workspace_tabs();
        assert!(state.browsers.is_empty());
        assert!(state.tabs().is_empty());
        let BridgeCommand::BrowserAutomationResponse(reply) = rx.try_recv().unwrap() else {
            panic!("expected cancellation")
        };
        assert_eq!(reply.request_id, "pending");
        assert_eq!(
            reply.outcome.unwrap_err().code,
            paseo_protocol::browser::BrowserAutomationErrorCode::BrowserTabClosed
        );
        assert!(fake.calls().contains(&(id, FakeCall::Drop)));
        Ok(())
    }

    fn bridge(state: &mut State) -> impl Fn() -> Response + use<> {
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(tx);
        move || {
            let BridgeCommand::BrowserAutomationResponse(reply) = rx.try_recv().unwrap() else {
                panic!("expected browser response")
            };
            reply
        }
    }

    #[test]
    fn browser_screenshot_waits_for_matching_native_completion() -> Result<(), String> {
        use crate::browser_webview::{FullDocumentSize, NativeCapabilities, ScreenshotImage};
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        let reply = bridge(&mut state);
        fake.set_native_capabilities(NativeCapabilities {
            screenshot: true,
            ..Default::default()
        });
        for (full, width, height) in [
            (false, 800, 600),
            (true, 481, 16_384),
            (true, 481, 600),
            (true, 400, 16_384),
        ] {
            fake.take_calls();
            let mut req = request(Screenshot, &id, "shot");
            req.command.args["fullPage"] = json!(full);
            state.start_browser_automation(req);
            let ipc = WebviewEvent::Ipc(
                json!({"paseoAutomation":1,"callId":"shot","ok":true,
                "result":{"width":480.2,"height":20000}})
                .to_string(),
            );
            if full {
                assert!(
                    matches!(fake.take_calls().as_slice(), [(_,FakeCall::Evaluate(script))] if script.contains("scrollWidth"))
                );
                state.apply_browser_event(&id, ipc.clone());
            }
            state.apply_browser_event(&id, ipc);
            assert_eq!(
                fake.take_calls(),
                [(
                    id.clone(),
                    FakeCall::TakeScreenshot(
                        "shot".into(),
                        full.then_some(FullDocumentSize {
                            width: 481,
                            height: 16_384
                        })
                    )
                )]
            );
            let shot = |call: &str| WebviewEvent::Screenshot {
                call_id: call.into(),
                result: Ok(ScreenshotImage {
                    png: vec![255, 0],
                    width,
                    height,
                }),
            };
            state.apply_browser_event(&id, shot("other"));
            assert!(state.poll_browser_automation().is_some());
            state.apply_browser_event(&id, shot("shot"));
            assert_eq!(
                reply().outcome.unwrap(),
                json!({"command":"screenshot","browserId":id,"dataBase64":"/wA=","mimeType":"image/png","width":width,"height":height})
            );
            assert!(state.poll_browser_automation().is_none());
        }
        Ok(())
    }

    #[test]
    fn browser_screenshot_missing_full_page_spi_does_not_retry_viewport() -> Result<(), String> {
        use crate::browser_webview::{FullDocumentSize, NativeCapabilities, ScreenshotError};
        use paseo_protocol::browser::BrowserAutomationErrorCode::BrowserUnsupported;
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        let reply = bridge(&mut state);
        fake.set_native_capabilities(NativeCapabilities {
            screenshot: true,
            ..Default::default()
        });
        let mut req = request(Screenshot, &id, "shot");
        req.command.args["fullPage"] = json!(true);
        state.start_browser_automation(req);
        fake.take_calls();
        state.apply_browser_event(
            &id,
            WebviewEvent::Ipc(
                json!({"paseoAutomation":1,"callId":"shot","ok":true,
                    "result":{"width":1465,"height":3851}})
                .to_string(),
            ),
        );
        state.apply_browser_event(
            &id,
            WebviewEvent::Screenshot {
                call_id: "shot".into(),
                result: Err(ScreenshotError::FullPageUnsupported),
            },
        );
        let err = reply().outcome.unwrap_err();
        assert_eq!(err.code, BrowserUnsupported);
        assert!(!err.retryable);
        assert_eq!(
            fake.take_calls(),
            [(
                id,
                FakeCall::TakeScreenshot(
                    "shot".into(),
                    Some(FullDocumentSize {
                        width: 1465,
                        height: 3851
                    })
                )
            )]
        );
        assert!(state.poll_browser_automation().is_none());
        Ok(())
    }

    #[test]
    fn browser_screenshot_errors() -> Result<(), String> {
        use crate::browser_webview::{NativeCapabilities, ScreenshotError};
        use paseo_protocol::browser::BrowserAutomationErrorCode::*;
        let (mut state, fake) = with_views();
        let (id, _) = state.new_tab(None, None)?;
        let reply = bridge(&mut state);
        let req = || request(Screenshot, &id, "shot");
        state.start_browser_automation(req());
        assert_eq!(reply().outcome.unwrap_err().code, BrowserUnsupported);
        fake.set_native_capabilities(NativeCapabilities {
            screenshot: true,
            ..Default::default()
        });
        fake.fail_next_native("cannot start");
        state.start_browser_automation(req());
        assert_eq!(reply().outcome.unwrap_err().message, "cannot start");
        for (failure, code, message, retry) in [
            (
                ScreenshotError::NoFrame,
                ScreenshotNoFrame,
                "The tab has not painted yet. Retry the screenshot.",
                true,
            ),
            (
                ScreenshotError::Failed("failed".into()),
                BrowserUnknownError,
                "failed",
                false,
            ),
        ] {
            state.start_browser_automation(req());
            state.apply_browser_event(
                &id,
                WebviewEvent::Screenshot {
                    call_id: "shot".into(),
                    result: Err(failure),
                },
            );
            let err = reply().outcome.unwrap_err();
            assert_eq!(
                (err.code, err.message.as_str(), err.retryable),
                (code, message, retry)
            );
        }
        let mut full = req();
        full.command.args["fullPage"] = json!(true);
        state.start_browser_automation(full);
        state.apply_browser_event(
            &id,
            WebviewEvent::Ipc(
                json!({"paseoAutomation":1,"callId":"shot","ok":true,
            "result":{"width":0,"height":1}})
                .to_string(),
            ),
        );
        assert_eq!(
            reply().outcome.unwrap_err().message,
            "browser_screenshot fullPage returned no data"
        );
        Ok(())
    }

    #[test]
    fn browser_upload_uses_local_workspace_and_returns_host_paths() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let (id, ws) = state.new_tab(None, None)?;
        let reply = bridge(&mut state);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "abc").unwrap();
        state
            .workspaces
            .iter_mut()
            .find(|w| w.id == state.selected_workspace)
            .unwrap()
            .path = root.to_str().unwrap().into();
        let mut req = request(Upload, &id, "upload");
        req.workspace_id = ws;
        req.command.args = json!({"browserId":id,"ref":"@e1","filePaths":["a.txt"]});
        fake.take_calls();
        state.row_actions.local = crate::bridge::local_workspace_endpoint("192.168.0.5:1234");
        state.start_browser_automation(req.clone());
        assert_eq!(
            reply().outcome.unwrap_err().message,
            "browser_upload is only supported for local workspaces."
        );
        assert!(fake.calls().is_empty());
        for endpoint in [
            "127.0.0.1:1234",
            #[cfg(unix)]
            "unix:///tmp/paseo.sock",
        ] {
            state.row_actions.local = crate::bridge::local_workspace_endpoint(endpoint);
            state.start_browser_automation(req.clone());
            assert!(
                matches!(fake.take_calls().as_slice(), [(_,FakeCall::Evaluate(script))] if script.contains("YWJj") && !script.contains(root.to_str().unwrap()))
            );
            state.apply_browser_event(
                &id,
                WebviewEvent::Ipc(
                    json!({"paseoAutomation":1,"callId":"upload","ok":true,"result":{}})
                        .to_string(),
                ),
            );
            assert_eq!(
                reply().outcome.unwrap(),
                json!({"command":"upload","browserId":id,"ref":"@e1","filePaths":[root.join("a.txt")]})
            );
        }
        Ok(())
    }

    #[test]
    fn browser_resize_requires_workspace_and_replies_immediately() -> Result<(), String> {
        let (mut state, fake) = with_views();
        let (id, ws) = state.new_tab(None, None)?;
        let reply = bridge(&mut state);
        let mut req = request(Resize, &id, "size");
        req.command.args = json!({"browserId":id,"width":500,"height":300});
        state.start_browser_automation(req.clone());
        assert_eq!(
            reply().outcome.unwrap_err().code,
            paseo_protocol::browser::BrowserAutomationErrorCode::BrowserDenied
        );
        fake.take_calls();
        req.workspace_id = ws;
        state.start_browser_automation(req);
        assert_eq!(
            reply().outcome.unwrap(),
            json!({"command":"resize","browserId":id,"width":500,"height":300})
        );
        assert_eq!(
            fake.take_calls(),
            [(id, FakeCall::SetBounds([0., 0., 500., 300.]))]
        );
        Ok(())
    }
    mod native_tests {
        use super::*;

        use crate::browser_webview::{
            InputModifiers, MouseButton::*, NativeCapabilities, NativeDialog, NativeInput::*,
            WebviewEvent, fake::FakeCall::*,
        };
        use paseo_protocol::browser::{
            BrowserAutomationCommandName::{Click, Drag, Hover, Keypress, Logs, Navigate, Type},
            BrowserAutomationErrorCode, BrowserDialogAction, BrowserDialogType,
        };
        use serde_json::{Value, json};

        fn ipc(call: &str, result: Value) -> WebviewEvent {
            WebviewEvent::Ipc(
                json!({"paseoAutomation":1,"callId":call,"ok":true,"result":result}).to_string(),
            )
        }

        fn hover_ack(call: &str) -> WebviewEvent {
            WebviewEvent::Ipc(
                json!({"paseoAutomation":1,"callId":call,"hoverDelivered":true}).to_string(),
            )
        }

        #[test]
        fn browser_native_input_sequences_and_results() -> Result<(), String> {
            let (mut state, fake) = with_views();
            let (id, _) = state.new_tab(None, None)?;
            let reply = bridge(&mut state);
            fake.set_native_capabilities(NativeCapabilities {
                input: true,
                ..Default::default()
            });
            let flags = InputModifiers {
                alt: true,
                control: true,
                meta: true,
                shift: true,
            };
            let modifiers = InputModifiers::default();
            let point = json!({"ref":"@e1","x":2,"y":4});
            let down = |click_count| MouseDown {
                x: 2.,
                y: 4.,
                button: Right,
                click_count,
                modifiers: flags,
            };
            let up = |click_count| MouseUp {
                x: 2.,
                y: 4.,
                button: Right,
                click_count,
                modifiers: flags,
            };
            for (cmd, mut args, mut result, expected) in [
                (
                    Click,
                    json!({"ref":"@e1","button":"right","doubleClick":true,"modifiers":["Control","Alt","Meta","Shift"]}),
                    point.clone(),
                    SendInput(vec![
                        MouseMove {
                            x: 2.,
                            y: 4.,
                            pressed: None,
                            modifiers: flags,
                        },
                        down(1),
                        up(1),
                        down(2),
                        up(2),
                    ]),
                ),
                (
                    Hover,
                    json!({"ref":"@e1"}),
                    point.clone(),
                    SendInput(vec![MouseMove {
                        x: 2.,
                        y: 4.,
                        pressed: None,
                        modifiers,
                    }]),
                ),
                (
                    Drag,
                    json!({"sourceRef":"@e1","targetRef":"@e2"}),
                    json!({"sourceRef":"@e1","targetRef":"@e2","sourceX":2,"sourceY":4,"targetX":7,"targetY":10}),
                    SendInput(vec![
                        MouseMove {
                            x: 2.,
                            y: 4.,
                            pressed: None,
                            modifiers,
                        },
                        MouseDown {
                            x: 2.,
                            y: 4.,
                            button: Left,
                            click_count: 1,
                            modifiers,
                        },
                        MouseMove {
                            x: 4.5,
                            y: 7.,
                            pressed: Some(Left),
                            modifiers,
                        },
                        MouseMove {
                            x: 7.,
                            y: 10.,
                            pressed: Some(Left),
                            modifiers,
                        },
                        MouseUp {
                            x: 7.,
                            y: 10.,
                            button: Left,
                            click_count: 1,
                            modifiers,
                        },
                    ]),
                ),
                (
                    Keypress,
                    json!({"key":"Control+Enter"}),
                    json!({"key":"Control+Enter"}),
                    SendInput(vec![Key {
                        key: "Enter".into(),
                        modifiers: InputModifiers {
                            control: true,
                            ..modifiers
                        },
                    }]),
                ),
                (
                    Type,
                    json!({"ref":"@e1","text":"日本語"}),
                    point,
                    InsertText("日本語".into()),
                ),
            ] {
                fake.take_calls();
                let mut req = request(cmd, &id, "input");
                args["browserId"] = json!(id);
                req.command.args = args;
                state.start_browser_automation(req);
                assert!(
                    matches!(fake.take_calls().as_slice(),[(_,FakeCall::Evaluate(script))] if script.contains("prepare = true"))
                );
                state.apply_browser_event(&id, ipc("input", result.clone()));
                assert_eq!(fake.take_calls(), [(id.clone(), expected)]);
                match cmd {
                    Hover => {
                        state.apply_browser_event(&id, hover_ack("other"));
                        assert!(!state.browser_automation.is_idle());
                        state.apply_browser_event(&id, hover_ack("input"));
                    }
                    Click | Drag => {
                        let until = state.browser_automation.next_deadline_ms().unwrap();
                        assert!(state.browser_automation.tick(until - 1).is_empty());
                        let replies = state.browser_automation.tick(until);
                        state.reply_browser(replies);
                    }
                    _ => {}
                }
                assert!(fake.take_calls().is_empty());
                assert!(state.browser_automation.is_idle());
                result["browserId"] = json!(id);
                result["command"] = json!(cmd);
                assert_eq!(reply().outcome.unwrap(), result);
            }
            Ok(())
        }

        #[test]
        fn browser_input_fallback_and_no_capability() -> Result<(), String> {
            let (mut state, fake) = with_views();
            let (id, _) = state.new_tab(None, None)?;
            let reply = bridge(&mut state);
            for (cmd, input) in [(Click, false), (Click, true), (Hover, true), (Type, true)] {
                fake.set_native_capabilities(NativeCapabilities {
                    input,
                    ..Default::default()
                });
                fake.take_calls();
                let mut req = request(cmd, &id, "fallback");
                req.command.args["ref"] = json!("@e1");
                if cmd == Type {
                    req.command.args["text"] = json!("abc");
                }
                state.start_browser_automation(req);
                assert!(
                    matches!(fake.take_calls().as_slice(),[(_,FakeCall::Evaluate(script))] if script.contains(&format!("prepare = {input}")))
                );
                if input {
                    fake.fail_next_native(if cmd == Hover {
                        "unsupported _simulateMouseMove:"
                    } else {
                        "failed"
                    });
                    state.apply_browser_event(
                        &id,
                        ipc("fallback", json!({"ref":"@e1","x":1,"y":2})),
                    );
                    assert!(
                        matches!(fake.take_calls().as_slice(),[(_,SendInput(_) | InsertText(_)),(_,FakeCall::Evaluate(script))] if script.contains("prepare = false"))
                    );
                }
                state.apply_browser_event(&id, ipc("fallback", json!({"ref":"@e1","x":3,"y":4})));
                assert_eq!(reply().outcome.unwrap()["x"], 3);
                assert!(fake.take_calls().is_empty());
            }
            Ok(())
        }

        #[test]
        fn browser_hover_without_ack_retries_once_at_host_deadline() -> Result<(), String> {
            let (mut state, fake) = with_views();
            let (id, _) = state.new_tab(None, None)?;
            let reply = bridge(&mut state);
            fake.set_native_capabilities(NativeCapabilities {
                input: true,
                dialogs: true,
                ..Default::default()
            });
            let mut req = request(Hover, &id, "hover");
            req.command.args["ref"] = json!("@e1");
            state.start_browser_automation(req);
            fake.take_calls();
            let point = json!({"ref":"@e1","x":1,"y":2});
            let before = now_ms();
            state.apply_browser_event(&id, ipc("hover", point.clone()));
            assert!(matches!(fake.take_calls().as_slice(), [(_, SendInput(_))]));
            let runner = &mut state.browser_automation;
            let until = runner.next_deadline_ms().unwrap();
            assert!((before + 400..=now_ms() + 400).contains(&until));
            assert!(runner.tick(until - 1).is_empty());
            assert!(fake.take_calls().is_empty());
            assert!(runner.tick(until).is_empty());
            assert!(
                matches!(fake.take_calls().as_slice(), [(_, FakeCall::Evaluate(script))]
                if script.contains("prepare = false") && script.contains("runtime.takeHover(callId)"))
            );
            assert!(runner.tick(until + 1).is_empty());
            assert!(!state.browser_automation.is_idle());
            state.apply_browser_event(&id, ipc("hover", point));
            assert_eq!(
                reply().outcome.unwrap(),
                json!({"command":"hover","browserId":id,"ref":"@e1","x":1,"y":2})
            );
            assert_eq!(fake.take_calls(), [(id, SetDialogCapture(false))]);
            Ok(())
        }

        #[test]
        fn browser_native_pointer_finishes_on_new_document() -> Result<(), String> {
            let (mut state, fake) = with_views();
            let (id, _) = state.new_tab(None, None)?;
            let reply = bridge(&mut state);
            fake.set_native_capabilities(NativeCapabilities {
                input: true,
                dialogs: true,
                ..Default::default()
            });
            for (cmd, queued_fallback) in [(Click, false), (Hover, false), (Hover, true)] {
                let mut req = request(cmd, &id, "pointer");
                req.command.args["ref"] = json!("@e1");
                state.start_browser_automation(req);
                state.apply_browser_event(&id, ipc("pointer", json!({"ref":"@e1","x":2,"y":3})));
                if queued_fallback {
                    let runner = &mut state.browser_automation;
                    assert!(runner.tick(runner.next_deadline_ms().unwrap()).is_empty());
                }
                assert!(!state.browser_automation.is_idle());
                fake.take_calls();
                state.apply_browser_event(
                    &id,
                    WebviewEvent::PageLoadStarted("https://example.org/".into()),
                );
                assert_eq!(
                    reply().outcome.unwrap(),
                    json!({"command":cmd,"browserId":id,"ref":"@e1","x":2,"y":3})
                );
                assert!(state.browser_automation.is_idle());
                assert_eq!(fake.take_calls(), [(id.clone(), SetDialogCapture(false))]);
            }
            Ok(())
        }
        fn dialog(kind: BrowserDialogType, timestamp_ms: u64) -> WebviewEvent {
            WebviewEvent::Dialog(NativeDialog {
                kind,
                action: BrowserDialogAction::Dismissed,
                message: "message".into(),
                default_value: Some("default".into()),
                timestamp_ms,
            })
        }

        #[test]
        fn browser_dialog_fanout_cap_and_cancellation() -> Result<(), String> {
            let (mut state, fake) = with_views();
            let (id, _) = state.new_tab(None, None)?;
            let (other, _) = state.new_tab(None, None)?;
            let reply = bridge(&mut state);
            fake.set_native_capabilities(NativeCapabilities {
                dialogs: true,
                ..Default::default()
            });
            fake.take_calls();
            state.apply_browser_event(&id, dialog(BrowserDialogType::Prompt, 0));
            state.start_browser_automation(request(Logs, &other, "other"));
            state.start_browser_automation(request(Logs, &id, "logs"));
            let mut nav = request(Navigate, &id, "nav");
            nav.command.args["url"] = json!("https://example.org/");
            state.start_browser_automation(nav);
            assert_eq!(
                fake.take_calls()
                    .iter()
                    .filter(|(tab, c)| tab == &id && *c == SetDialogCapture(true))
                    .count(),
                1
            );
            state.apply_browser_event(&id, dialog(BrowserDialogType::Prompt, 1));
            state.apply_browser_event(&id, dialog(BrowserDialogType::BeforeUnload, 2));
            let cancelled = reply();
            assert_eq!(cancelled.request_id, "nav");
            let err = cancelled.outcome.unwrap_err();
            assert_eq!(err.code, BrowserAutomationErrorCode::BrowserUnknownError);
            assert_eq!(
                err.message,
                "Navigation was cancelled by the page's beforeunload handler."
            );
            let dialogs = cancelled.dialogs.unwrap();
            assert_eq!(dialogs.len(), 2);
            assert_eq!(dialogs[0].timestamp, 1.);
            assert_eq!(dialogs[0].default_value.as_deref(), Some("default"));
            assert_eq!(dialogs[0].prompt_text, None);
            assert!(fake.take_calls().is_empty());
            state.apply_browser_event(&other, ipc("other", json!({})));
            assert!(reply().dialogs.is_none());
            assert_eq!(fake.take_calls(), [(other, SetDialogCapture(false))]);
            for i in 3..=25 {
                state.apply_browser_event(&id, dialog(BrowserDialogType::Prompt, i));
            }
            state.apply_browser_event(&id, ipc("logs", json!({})));
            let dialogs = reply().dialogs.unwrap();
            assert_eq!(dialogs.len(), 20);
            assert_eq!(dialogs[19].timestamp, 20.);
            assert_eq!(fake.take_calls(), [(id, SetDialogCapture(false))]);
            Ok(())
        }

        #[test]
        fn browser_dialog_merge_timeout_and_close() -> Result<(), String> {
            let (mut state, fake) = with_views();
            let (id, _) = state.new_tab(None, None)?;
            let reply = bridge(&mut state);
            fake.set_native_capabilities(NativeCapabilities {
                dialogs: true,
                ..Default::default()
            });
            state.start_browser_automation(request(Logs, &id, "merge"));
            state.apply_browser_event(&id, dialog(BrowserDialogType::Prompt, 1));
            state.apply_browser_event(&id,WebviewEvent::Ipc(json!({"paseoAutomation":1,"callId":"merge","ok":true,"result":{},"dialogs":[{"type":"alert","message":"page","timestamp":2,"action":"accepted"}]}).to_string()));
            let dialogs = reply().dialogs.unwrap();
            assert_eq!(dialogs.len(), 2);
            assert_eq!(dialogs[1].message, "page");
            state.start_browser_automation(request(Logs, &id, "timeout"));
            fake.take_calls();
            assert_eq!(state.browser_automation.tick(u64::MAX).len(), 1);
            assert_eq!(fake.take_calls(), [(id.clone(), SetDialogCapture(false))]);
            state.start_browser_automation(request(Logs, &id, "close"));
            fake.take_calls();
            state.remove_browser(&id);
            assert_eq!(
                fake.take_calls(),
                [(id.clone(), SetDialogCapture(false)), (id, Drop)]
            );
            Ok(())
        }
    }
}
