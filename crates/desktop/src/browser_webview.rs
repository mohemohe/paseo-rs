//! Native browser views and a recording implementation for headless tests.

#[cfg(target_os = "macos")]
mod wry_backend;
#[cfg(target_os = "macos")]
pub use wry_backend::WryWebviewFactory;

/// What a webview needs at creation time.
#[derive(Debug, Clone, PartialEq)]
pub struct WebviewSpec {
    /// Initial logical bounds while hidden, before the first pane layout.
    pub initial_bounds: [f32; 4],
    pub browser_id: String,
    /// Committed http(s) URL, or None for about:blank.
    pub url: Option<String>,
    /// JavaScript injected at document start on every page load.
    pub init_script: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebviewEvent {
    /// Body of a `window.ipc.postMessage(body)` call from the page.
    Ipc(String),
    PageLoadStarted(String),
    PageLoadFinished(String),
    TitleChanged(String),
    /// The page asked for a new window/tab (window.open, target=_blank). Always denied natively.
    NewWindowRequested(String),
}

/// Called on the UI thread by the real backend; must be cheap and must not re-enter the webview.
pub type WebviewEventSink = std::sync::Arc<dyn Fn(WebviewEvent) + Send + Sync>;

/// One native webview. UI-thread only (not Send).
pub trait BrowserWebview {
    fn load_url(&self, url: &str) -> Result<(), String>;
    fn can_go_back(&self) -> Result<bool, String>;
    fn can_go_forward(&self) -> Result<bool, String>;
    fn reload(&self) -> Result<(), String>;
    /// Fire-and-forget JavaScript evaluation. Results come back as `WebviewEvent::Ipc`.
    fn evaluate(&self, script: &str) -> Result<(), String>;
    /// Window-local logical points `[x, y, width, height]`, origin at the top-left of the window content.
    fn set_bounds(&self, rect: [f32; 4]) -> Result<(), String>;
    fn set_visible(&self, visible: bool) -> Result<(), String>;
    fn focus(&self) -> Result<(), String>;
}

pub trait BrowserWebviewFactory {
    fn create(
        &self,
        spec: WebviewSpec,
        events: WebviewEventSink,
    ) -> Result<Box<dyn BrowserWebview>, String>;
}

#[doc(hidden)]
pub mod fake {
    use super::{
        BrowserWebview, BrowserWebviewFactory, WebviewEvent, WebviewEventSink, WebviewSpec,
    };
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    #[derive(Debug, Clone, PartialEq)]
    pub enum FakeCall {
        Create(WebviewSpec),
        LoadUrl(String),
        Reload,
        Evaluate(String),
        SetBounds([f32; 4]),
        SetVisible(bool),
        Focus,
        Drop,
    }

    #[derive(Default)]
    struct State {
        calls: Vec<(String, FakeCall)>,
        live: BTreeMap<String, WebviewEventSink>,
        history: BTreeMap<String, (bool, bool)>,
        failure: Option<String>,
    }

    /// Cloneable handle sharing one log and the live webviews' event sinks.
    #[derive(Clone, Default)]
    pub struct FakeWebviews(Rc<RefCell<State>>);
    impl FakeWebviews {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn set_history(&self, browser_id: &str, can_back: bool, can_forward: bool) {
            self.0
                .borrow_mut()
                .history
                .insert(browser_id.into(), (can_back, can_forward));
        }
        pub fn factory(&self) -> Box<dyn BrowserWebviewFactory> {
            Box::new(self.clone())
        }
        pub fn calls(&self) -> Vec<(String, FakeCall)> {
            self.0.borrow().calls.clone()
        }
        pub fn take_calls(&self) -> Vec<(String, FakeCall)> {
            std::mem::take(&mut self.0.borrow_mut().calls)
        }
        pub fn emit(&self, browser_id: &str, event: WebviewEvent) -> bool {
            let sink = self.0.borrow().live.get(browser_id).cloned();
            if let Some(sink) = sink {
                sink(event);
                true
            } else {
                false
            }
        }
        pub fn live_ids(&self) -> Vec<String> {
            self.0.borrow().live.keys().cloned().collect()
        }
        /// When set, the next create() fails with this error.
        pub fn fail_next_create(&self, error: &str) {
            self.0.borrow_mut().failure = Some(error.into());
        }
    }

    impl BrowserWebviewFactory for FakeWebviews {
        fn create(
            &self,
            spec: WebviewSpec,
            events: WebviewEventSink,
        ) -> Result<Box<dyn BrowserWebview>, String> {
            let id = spec.browser_id.clone();
            let mut state = self.0.borrow_mut();
            state.calls.push((id.clone(), FakeCall::Create(spec)));
            if let Some(error) = state.failure.take() {
                return Err(error);
            }
            state.live.insert(id.clone(), events);
            Ok(Box::new(View {
                id,
                shared: self.clone(),
            }))
        }
    }

    struct View {
        id: String,
        shared: FakeWebviews,
    }
    impl View {
        fn record(&self, call: FakeCall) {
            self.shared
                .0
                .borrow_mut()
                .calls
                .push((self.id.clone(), call));
        }
    }
    impl Drop for View {
        fn drop(&mut self) {
            self.record(FakeCall::Drop);
            self.shared.0.borrow_mut().live.remove(&self.id);
        }
    }
    impl BrowserWebview for View {
        fn load_url(&self, url: &str) -> Result<(), String> {
            self.record(FakeCall::LoadUrl(url.into()));
            Ok(())
        }
        fn can_go_back(&self) -> Result<bool, String> {
            Ok(self
                .shared
                .0
                .borrow()
                .history
                .get(&self.id)
                .is_some_and(|h| h.0))
        }
        fn can_go_forward(&self) -> Result<bool, String> {
            Ok(self
                .shared
                .0
                .borrow()
                .history
                .get(&self.id)
                .is_some_and(|h| h.1))
        }
        fn reload(&self) -> Result<(), String> {
            self.record(FakeCall::Reload);
            Ok(())
        }
        fn evaluate(&self, script: &str) -> Result<(), String> {
            self.record(FakeCall::Evaluate(script.into()));
            Ok(())
        }
        fn set_bounds(&self, rect: [f32; 4]) -> Result<(), String> {
            self.record(FakeCall::SetBounds(rect));
            Ok(())
        }
        fn set_visible(&self, visible: bool) -> Result<(), String> {
            self.record(FakeCall::SetVisible(visible));
            Ok(())
        }
        fn focus(&self) -> Result<(), String> {
            self.record(FakeCall::Focus);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        WebviewEvent, WebviewSpec,
        fake::{FakeCall, FakeWebviews},
    };
    use std::sync::{Arc, mpsc};

    #[test]
    fn records_calls_and_routes_events_until_drop() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let factory = fake.factory();
        let spec = WebviewSpec {
            initial_bounds: [0., 0., 1280., 800.],
            browser_id: "a".into(),
            url: None,
            init_script: String::new(),
        };
        fake.fail_next_create("failed");
        assert_eq!(
            factory
                .create(spec.clone(), Arc::new(|_| {}))
                .err()
                .as_deref(),
            Some("failed")
        );
        assert!(fake.live_ids().is_empty());
        let (tx, rx) = mpsc::channel();
        let view = factory.create(spec.clone(), Arc::new(move |event| tx.send(event).unwrap()))?;
        assert_eq!(fake.live_ids(), ["a"]);
        let event = WebviewEvent::Ipc("ok".into());
        assert!(!fake.emit("b", event.clone()));
        assert!(fake.emit("a", event.clone()));
        assert_eq!(rx.try_recv(), Ok(event.clone()));
        let rect = [1., 2., 3., 4.];
        view.load_url("about:blank")?;
        view.reload()?;
        view.evaluate("1")?;
        view.set_bounds(rect)?;
        view.set_visible(true)?;
        view.focus()?;
        drop(view);
        assert!(!fake.emit("a", event));
        assert!(fake.live_ids().is_empty());
        let expected = [
            FakeCall::Create(spec.clone()),
            FakeCall::Create(spec),
            FakeCall::LoadUrl("about:blank".into()),
            FakeCall::Reload,
            FakeCall::Evaluate("1".into()),
            FakeCall::SetBounds(rect),
            FakeCall::SetVisible(true),
            FakeCall::Focus,
            FakeCall::Drop,
        ]
        .map(|call| ("a".into(), call));
        assert_eq!(fake.calls(), expected);
        assert_eq!(fake.take_calls(), expected);
        assert!(fake.calls().is_empty());
        Ok(())
    }
}
