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
    pub(super) fn clear_browser_tabs(&mut self) {
        self.browser_tabs.borrow_mut().clear();
        for id in std::mem::take(&mut self.browsers).into_keys() {
            self.browser_tab_closed(&id);
        }
        self.browser_ipc_inbox.clear();
        self.browser_page_loads.clear();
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
            WebviewEvent::PageLoadStarted(_) => browser.load_started(),
            WebviewEvent::PageLoadFinished(url) => {
                if browser.load_finished(&url) {
                    self.layout.dirty = true;
                }
                enqueue(&mut self.browser_page_loads, id, url);
            }
            WebviewEvent::TitleChanged(title) => browser.title_changed(title),
            WebviewEvent::Ipc(body) => enqueue(&mut self.browser_ipc_inbox, id, body),
            WebviewEvent::NewWindowRequested(url) => {
                if let Some(url) = validated_url(&url) {
                    self.open_browser_child(id, url);
                }
            }
        }
        self.drain_browser_events();
    }

    fn open_browser_child(&mut self, id: &str, url: String) {
        let opener = WorkspaceTabSlot::Other(WorkspaceTab::Browser {
            browser_id: id.to_owned(),
        });
        let Some(workspace) = self.workspace_tabs.iter().find_map(|(ws, layout)| {
            layout
                .panes()
                .any(|(pane, _)| pane.slots.contains(&opener))
                .then(|| ws.clone())
        }) else {
            return;
        };
        if workspace == self.selected_workspace {
            self.open_browser_tab(Some(url));
        } else {
            // A hidden webview may request a popup after the user switched workspaces.
            let child = self.new_browser_tab(Some(url));
            if let Some(layout) = self.workspace_tabs.get_mut(&workspace) {
                layout
                    .focused_mut()
                    .slots
                    .push(WorkspaceTabSlot::Other(child));
                self.layout.dirty = true;
            }
        }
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
            tabs.ensure(&id, None, std::sync::Arc::new(|_| {}))?;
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
    fn browser_window_requests_only_open_web_urls() {
        let (mut state, id) = with_browser();
        state.apply_browser_event(&id, WebviewEvent::NewWindowRequested("file:///tmp".into()));
        assert_eq!(state.browsers.len(), 1);
        let url = "https://example.org/child";
        state.apply_browser_event(&id, WebviewEvent::NewWindowRequested(url.into()));
        assert_eq!(state.browsers.len(), 2);
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = &state.active_tab else {
            panic!("child tab was not selected");
        };
        assert_ne!(&id, browser_id);
        assert_eq!(state.browsers[browser_id].url, url);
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
