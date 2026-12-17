use super::{State, WorkspaceTab, WorkspaceTabSlot};
use crate::browser::validated_url;
use crate::browser_webview::WebviewEvent;

fn enqueue(queue: &mut Vec<(String, String)>, id: &str, value: String) {
    if queue.len() == 256 {
        queue.remove(0);
    }
    queue.push((id.to_owned(), value));
}

impl State {
    // Sidebar archive takes layouts directly for undo, bypassing directory reconciliation.
    // Keep only committed URLs for the latest undo batch, never the resident views.
    pub(crate) fn prune_workspace_browsers(&mut self, archive: bool) {
        let removed: Vec<_> = self
            .browsers
            .iter()
            .filter(|(_, browser)| !self.workspace_tabs.contains_key(&browser.workspace_id))
            .map(|(id, _)| id.clone())
            .collect();
        if archive && !removed.is_empty() {
            self.archived_browser_urls.clear();
        }
        for id in removed {
            if archive {
                self.archived_browser_urls
                    .insert(id.clone(), self.browsers[&id].url.clone());
            }
            self.remove_browser(&id);
        }
    }

    pub(super) fn clear_browser_tabs(&mut self) {
        self.archived_browser_urls.clear();
        for id in std::mem::take(&mut self.browsers).into_keys() {
            self.browser_tab_closed(&id);
        }
        self.browser_tabs.borrow_mut().clear();
        self.browser_ipc_inbox.clear();
        self.browser_page_loads.clear();
        self.pending_browser_proxy_hosts.clear();
        self.pending_browser_proxy_feature_requests.clear();
    }

    pub(crate) fn browser_webviews_obscured(&self) -> bool {
        // The shared Rune layer includes dialogs, context menus, popovers, the
        // command center and lightboxes. Drag feedback can be outside that layer.
        !self.browser_window_visible
            || self.browser_overlay_visible.get()
            || self.open_menu.is_some()
            || self.command_center.is_some()
            || self.row_menu.is_some()
            || self.tab_drag.is_some()
            || self.sidebar_drop.is_some()
    }

    pub(crate) fn browser_back(&mut self, id: &str) {
        if self.browser_webview_available
            && let Some(browser) = self.browsers.get_mut(id)
        {
            browser.webview_error = self.browser_tabs.borrow().back(id).err();
        }
    }

    pub(crate) fn browser_forward(&mut self, id: &str) {
        if self.browser_webview_available
            && let Some(browser) = self.browsers.get_mut(id)
        {
            browser.webview_error = self.browser_tabs.borrow().forward(id).err();
        }
    }

    pub(crate) fn browser_reload(&mut self, id: &str) {
        if self.browser_webview_available
            && let Some(browser) = self.browsers.get_mut(id)
        {
            browser.webview_error = self.browser_tabs.borrow().reload(id).err();
        }
    }

    pub(crate) fn apply_browser_event(&mut self, id: &str, event: WebviewEvent) {
        let Some(browser) = self.browsers.get_mut(id) else {
            return;
        };
        match event {
            WebviewEvent::Screenshot { call_id, result } => {
                let reply = self.browser_automation.on_screenshot(
                    id,
                    call_id,
                    result,
                    super::browser_host::now_ms(),
                );
                self.reply_browser(reply);
            }
            WebviewEvent::Dialog(dialog) => {
                let replies =
                    self.browser_automation
                        .on_dialog(id, dialog, super::browser_host::now_ms());
                self.reply_browser(replies);
            }
            WebviewEvent::PageLoadStarted(_) => {
                browser.load_started(super::browser_host::now_ms());
                self.browser_load_started(id);
            }
            WebviewEvent::PageLoadFinished(url) => {
                if browser.load_finished(&url) {
                    self.layout.dirty = true;
                }
                enqueue(&mut self.browser_page_loads, id, url);
            }
            WebviewEvent::TitleChanged(title) => browser.title_changed(title),
            WebviewEvent::Ipc(body) => {
                let value = serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default();
                if value["paseoFocus"] == 1 {
                    let displayed = WorkspaceTabSlot::Other(WorkspaceTab::Browser {
                        browser_id: id.into(),
                    });
                    if let Some(pane_id) = self.selected_workspace_layout().and_then(|layout| {
                        layout.panes().find_map(|(pane, _)| {
                            (pane.selected.as_ref() == Some(&displayed)).then_some(pane.id)
                        })
                    }) {
                        self.focus_pane(pane_id);
                    }
                } else if value["paseoLocation"] == 1
                    && let Some(href) = value["href"].as_str()
                    && browser.update_location(href).is_some()
                {
                    self.layout.dirty = true;
                    if !browser.loading && !self.browser_automation.is_idle() {
                        enqueue(&mut self.browser_page_loads, id, href.into());
                    }
                } else {
                    enqueue(&mut self.browser_ipc_inbox, id, body);
                }
            }
            WebviewEvent::NewWindowRequested(url) => {
                if let Some(url) = validated_url(&url) {
                    let workspace = browser.workspace_id.clone();
                    let server_id = browser.server_id.clone();
                    let profile = browser.profile.clone();
                    self.insert_browser_tab_with_profile(workspace, server_id, Some(url), &profile);
                }
            }
        }
        self.drain_browser_events();
    }

    pub(super) fn insert_browser_tab(&mut self, workspace: String, url: Option<String>) -> String {
        let host = self.workspace_host(&workspace);
        self.insert_browser_tab_on_host(workspace, host, url)
    }

    pub(super) fn insert_browser_tab_on_host(
        &mut self,
        workspace: String,
        server_id: String,
        url: Option<String>,
    ) -> String {
        self.insert_browser_tab_with_profile(
            workspace,
            server_id,
            url,
            crate::browser::DEFAULT_PROFILE,
        )
    }

    fn insert_browser_tab_with_profile(
        &mut self,
        workspace: String,
        server_id: String,
        url: Option<String>,
        profile: &str,
    ) -> String {
        let id = self.new_browser_tab(&workspace, &server_id, url);
        self.set_browser_profile(&id, profile);
        let tab = WorkspaceTab::Browser {
            browser_id: id.clone(),
        };
        if workspace == self.selected_workspace {
            super::open_workspace_tab(self, tab);
        } else {
            self.workspace_tabs
                .entry(workspace)
                .or_default()
                .focused_mut()
                .slots
                .push(WorkspaceTabSlot::Other(tab));
            self.layout.dirty = true;
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ActiveTab;
    use rune::TextEdit;

    fn with_browser() -> (State, String) {
        let mut state = State::default();
        state.open_browser_tab(Some("https://example.com/".into()));
        let id = state.browsers.keys().next().unwrap().clone();
        state.layout.dirty = false;
        (state, id)
    }

    #[test]
    fn browser_actions_reach_a_live_view_without_a_redraw() -> Result<(), String> {
        use crate::browser_webview::fake::{FakeCall, FakeWebviews};
        let (mut state, id) = with_browser();
        let fake = FakeWebviews::new();
        state.browser_webview_available = true;
        {
            let mut tabs = state.browser_tabs.borrow_mut();
            tabs.set_factory(Some(fake.factory()));
            tabs.ensure(&id, "", None, std::sync::Arc::new(|_| {}))?;
        }
        fake.take_calls();
        state.browsers.get_mut(&id).unwrap().address = TextEdit::new("https://example.org/");
        state.commit_browser_address(&id);
        state.browser_back(&id);
        state.browser_forward(&id);
        state.browser_reload(&id);
        state.clear_browser_tabs();
        let expected = [
            FakeCall::LoadUrl("https://example.org/".into()),
            FakeCall::Evaluate("history.back()".into()),
            FakeCall::Evaluate("history.forward()".into()),
            FakeCall::Reload,
            FakeCall::Drop,
        ]
        .map(|call| (id.clone(), call));
        assert_eq!(fake.calls(), expected);
        Ok(())
    }

    #[test]
    fn browser_navigation_persists_redirect_and_preserves_drafts() {
        use WebviewEvent::*;
        let (mut state, id) = with_browser();
        let first = "https://example.org/page";
        state.apply_browser_event(&id, PageLoadStarted(first.into()));
        assert!(state.browsers[&id].loading);
        state.apply_browser_event(&id, TitleChanged("Example Page".into()));
        state.apply_browser_event(&id, PageLoadFinished(first.into()));
        let browser = &state.browsers[&id];
        assert!(!browser.loading);
        assert_eq!(browser.url, first);
        assert_eq!(browser.address.text, first);
        assert_eq!(browser.title(), "Example Page");
        assert!(state.layout.dirty);

        state.layout.dirty = false;
        state.apply_browser_event(&id, TitleChanged("   ".into()));
        assert_eq!(state.browsers[&id].title(), "example.org");
        state.apply_browser_event(&id, PageLoadFinished(first.into()));
        state.apply_browser_event(&id, PageLoadFinished("about:blank".into()));
        assert!(!state.layout.dirty);
        assert_eq!(state.browsers[&id].url, first);

        state.browsers.get_mut(&id).unwrap().address = TextEdit::new("draft");
        let next = "http://example.net/";
        state.apply_browser_event(&id, PageLoadFinished(next.into()));
        assert_eq!(state.browsers[&id].address.text, "draft");
        assert_eq!(state.browsers[&id].url, next);
        assert!(state.layout.dirty);
    }

    #[test]
    fn browser_location_ipc_preserves_loading_and_draft() {
        let (mut state, id) = with_browser();
        let location = |href: &str| {
            WebviewEvent::Ipc(serde_json::json!({"paseoLocation":1,"href":href}).to_string())
        };
        state.apply_browser_event(&id, WebviewEvent::PageLoadStarted(String::new()));
        state.apply_browser_event(&id, location("https://example.com/#next"));
        assert_eq!(
            state.browsers[&id].address.text,
            "https://example.com/#next"
        );
        state.browsers.get_mut(&id).unwrap().address = TextEdit::new("draft");
        state.layout.dirty = false;
        state.apply_browser_event(&id, location("http://example.com/path"));
        assert!(state.layout.dirty);
        assert!(state.browsers[&id].loading);
        assert_eq!(state.browsers[&id].address.text, "draft");
        assert!(state.browser_ipc_inbox.is_empty());
        assert!(state.browser_page_loads.is_empty());
        state.apply_browser_event(&id, location("file:///tmp"));
        assert_eq!(state.browsers[&id].url, "http://example.com/path");
        assert_eq!(state.browser_ipc_inbox.len(), 1);
    }

    #[test]
    fn browser_archive_drops_view_and_undo_restores_url() {
        let (mut state, id) = with_browser();
        use crate::browser_webview::fake::{FakeCall, FakeWebviews};
        let fake = FakeWebviews::new();
        {
            let mut tabs = state.browser_tabs.borrow_mut();
            tabs.set_factory(Some(fake.factory()));
            tabs.ensure(&id, "", None, std::sync::Arc::new(|_| {}))
                .unwrap();
        }
        let ws = state.selected_workspace.clone();
        state.row_actions.undo = true;
        state
            .workspaces
            .iter_mut()
            .find(|w| w.id == ws)
            .unwrap()
            .git = None;
        crate::sidebar_archive::archive(&mut state, &ws);
        crate::live::poll(&mut state, 0., &mut Default::default());
        assert!(!state.browsers.contains_key(&id));
        assert!(fake.calls().contains(&(id.clone(), FakeCall::Drop)));
        assert!(crate::sidebar_archive::undo(&mut state));
        assert_eq!(state.browsers[&id].url, "https://example.com/");
    }

    #[test]
    fn browser_picker_dismisses_on_tab_switch() {
        let (mut state, id) = with_browser();
        state.browsers.get_mut(&id).unwrap().profile_input = Some(TextEdit::new("draft"));
        state.remember_workspace_tab();
        assert!(state.browsers[&id].profile_input.is_some());
        state.open_browser_tab(None);
        assert!(state.select_adjacent_workspace_tab(-1));
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::Browser {
                browser_id: id.clone()
            })
        );
        assert!(state.browsers[&id].profile_input.is_none());
    }

    #[test]
    fn browser_window_requests_only_open_web_urls() -> Result<(), String> {
        use crate::browser_webview::fake::{FakeCall, FakeWebviews};
        let (mut state, id) = with_browser();
        state.apply_browser_event(&id, WebviewEvent::NewWindowRequested("file:///tmp".into()));
        assert_eq!(state.browsers.len(), 1);
        let fake = FakeWebviews::new();
        state
            .browser_tabs
            .borrow_mut()
            .set_factory(Some(fake.factory()));
        state.set_browser_profile(&id, "work");
        let url = "https://example.org/child";
        state.apply_browser_event(&id, WebviewEvent::NewWindowRequested(url.into()));
        assert_eq!(state.browsers.len(), 2);
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = &state.active_tab else {
            panic!("child tab was not selected");
        };
        assert_ne!(&id, browser_id);
        assert_eq!(state.browsers[browser_id].url, url);
        assert_eq!(state.browsers[browser_id].profile, "work");
        state.browser_tabs.borrow_mut().ensure(
            browser_id,
            "",
            Some(url.into()),
            std::sync::Arc::new(|_| {}),
        )?;
        let expected = crate::browser::profile_identifier("work");
        assert!(fake.calls().iter().any(|(id, call)| id == browser_id
            && matches!(call, FakeCall::Create(spec) if spec.data_store_identifier == expected)));
        Ok(())
    }

    #[test]
    fn browser_events_keep_the_latest_256_entries_per_queue() {
        let (mut state, id) = with_browser();
        for i in 0..260 {
            state.apply_browser_event(&id, WebviewEvent::Ipc(i.to_string()));
            state.apply_browser_event(
                &id,
                WebviewEvent::PageLoadFinished(format!("https://example.org/{i}")),
            );
        }
        assert_eq!(state.browser_ipc_inbox.len(), 256);
        assert_eq!(state.browser_page_loads.len(), 256);
        assert_eq!(state.browser_ipc_inbox[0], (id.clone(), "4".into()));
        assert_eq!(
            state.browser_page_loads[0],
            (id.clone(), "https://example.org/4".into())
        );
        state.clear_browser_tabs();
        state.apply_browser_event(&id, WebviewEvent::Ipc("stale".into()));
        assert!(state.browser_ipc_inbox.is_empty());
        assert!(state.browser_page_loads.is_empty());
    }
}
