//! Native browser views and a recording implementation for headless tests.

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod native_macos;
#[cfg(target_os = "macos")]
mod wry_backend;
#[cfg(target_os = "macos")]
pub use wry_backend::WryWebviewFactory;

use crate::document_frame::Document;

/// Persistent named WKWebsiteDataStores require macOS 14.
pub fn named_profiles_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};
        static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
                majorVersion: 14,
                minorVersion: 0,
                patchVersion: 0,
            })
        })
    }
    #[cfg(not(target_os = "macos"))]
    true
}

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
    /// Persistent website data store, or None for the default store.
    pub data_store_identifier: Option<[u8; 16]>,
    /// SOCKS5 proxy on 127.0.0.1 to route the webview through, or None for direct connections.
    pub proxy_port: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NativeCapabilities {
    pub screenshot: bool,
    pub input: bool,
    pub dialogs: bool,
}

/// Top-left document extent in CSS pixels, after applying the capture limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullDocumentSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotTarget {
    Viewport,
    FullDocument(FullDocumentSize),
}

impl ScreenshotTarget {
    pub(crate) fn document_size(self) -> Option<FullDocumentSize> {
        match self {
            Self::Viewport => None,
            Self::FullDocument(size) => Some(size),
        }
    }
}

/// Dimensions here are the encoded PNG's pixel dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotError {
    FullPageUnsupported,
    NoFrame,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputModifiers {
    pub alt: bool,
    pub control: bool,
    pub meta: bool,
    pub shift: bool,
}

/// Points are CSS pixels relative to the top-left of the page viewport.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeInput {
    MouseMove {
        x: f64,
        y: f64,
        pressed: Option<MouseButton>,
        modifiers: InputModifiers,
    },
    MouseDown {
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u32,
        modifiers: InputModifiers,
    },
    MouseUp {
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u32,
        modifiers: InputModifiers,
    },
    /// DOM `KeyboardEvent.key` value. Sends keyDown then keyUp.
    Key {
        key: String,
        modifiers: InputModifiers,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDialog {
    pub kind: paseo_protocol::browser::BrowserDialogType,
    pub message: String,
    pub default_value: Option<String>,
    pub action: paseo_protocol::browser::BrowserDialogAction,
    /// Unix epoch milliseconds.
    pub timestamp_ms: u64,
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
    Screenshot {
        call_id: String,
        result: Result<ScreenshotImage, ScreenshotError>,
    },
    Dialog(NativeDialog),
}

/// Called on the UI thread by the real backend; must be cheap and must not re-enter the webview.
pub type WebviewEventSink = std::sync::Arc<dyn Fn(WebviewEvent) + Send + Sync>;

const UNSUPPORTED: &str = "not supported by this webview backend";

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
    /// Where all of a document is, from its bounds, which cut it off.
    fn set_whole(&self, _rect: [f32; 4]) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    fn set_visible(&self, visible: bool) -> Result<(), String>;
    fn focus(&self) -> Result<(), String>;
    /// Start a viewport or full-document PNG capture at native resolution.
    /// Completion arrives as `WebviewEvent::Screenshot` with the same call ID.
    fn take_screenshot(&self, _call_id: &str, _target: ScreenshotTarget) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    /// Deliver native input synchronously, in order.
    fn send_input(&self, _input: &[NativeInput]) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    /// Insert text through the native text input system into the focused element.
    fn insert_text(&self, _text: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    /// Dismiss beforeunload prompts while active (stay on page), accept otherwise.
    fn set_dialog_capture(&self, _active: bool) -> Result<(), String> {
        Ok(())
    }
}

pub trait BrowserWebviewFactory {
    fn create(
        &self,
        spec: WebviewSpec,
        events: WebviewEventSink,
    ) -> Result<Box<dyn BrowserWebview>, String>;
    /// A view of one local document: without storage or navigation, and with scripts only when
    /// the document is to run its own. What its page posts goes to `events`.
    fn create_document(
        &self,
        id: &str,
        document: &Document,
        bounds: [f32; 4],
        events: Option<WebviewEventSink>,
    ) -> Result<Box<dyn BrowserWebview>, String>;
    fn native_capabilities(&self) -> NativeCapabilities {
        NativeCapabilities::default()
    }
}

#[doc(hidden)]
pub mod fake {
    use super::{
        BrowserWebview, BrowserWebviewFactory, Document, FullDocumentSize, NativeCapabilities,
        NativeInput, ScreenshotTarget, WebviewEvent, WebviewEventSink, WebviewSpec,
    };
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    #[derive(Debug, Clone, PartialEq)]
    pub enum FakeCall {
        Create(WebviewSpec),
        CreateDocument(Document),
        LoadUrl(String),
        Reload,
        Evaluate(String),
        SetBounds([f32; 4]),
        SetWhole([f32; 4]),
        SetVisible(bool),
        Focus,
        /// Records the requested CSS size for full documents, None for the viewport.
        TakeScreenshot(String, Option<FullDocumentSize>),
        SendInput(Vec<NativeInput>),
        InsertText(String),
        SetDialogCapture(bool),
        Drop,
    }

    #[derive(Default)]
    struct State {
        calls: Vec<(String, FakeCall)>,
        live: BTreeMap<String, WebviewEventSink>,
        history: BTreeMap<String, (bool, bool)>,
        failure: Option<String>,
        native_capabilities: NativeCapabilities,
        native_failure: Option<String>,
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
        pub fn set_native_capabilities(&self, capabilities: NativeCapabilities) {
            self.0.borrow_mut().native_capabilities = capabilities;
        }
        /// Fail the next screenshot, input batch, or text insertion, after recording it.
        pub fn fail_next_native(&self, error: &str) {
            self.0.borrow_mut().native_failure = Some(error.into());
        }
    }

    impl BrowserWebviewFactory for FakeWebviews {
        fn native_capabilities(&self) -> NativeCapabilities {
            self.0.borrow().native_capabilities
        }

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

        fn create_document(
            &self,
            id: &str,
            document: &Document,
            _: [f32; 4],
            events: Option<WebviewEventSink>,
        ) -> Result<Box<dyn BrowserWebview>, String> {
            let mut state = self.0.borrow_mut();
            let call = FakeCall::CreateDocument(document.clone());
            state.calls.push((id.into(), call));
            if let Some(error) = state.failure.take() {
                return Err(error);
            }
            if let Some(events) = events {
                state.live.insert(id.into(), events);
            }
            Ok(Box::new(View {
                id: id.into(),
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
        fn record_native(&self, call: FakeCall) -> Result<(), String> {
            self.record(call);
            self.shared
                .0
                .borrow_mut()
                .native_failure
                .take()
                .map_or(Ok(()), Err)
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
        fn set_whole(&self, rect: [f32; 4]) -> Result<(), String> {
            self.record(FakeCall::SetWhole(rect));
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
        fn take_screenshot(&self, call_id: &str, target: ScreenshotTarget) -> Result<(), String> {
            self.record_native(FakeCall::TakeScreenshot(
                call_id.into(),
                target.document_size(),
            ))
        }
        fn send_input(&self, input: &[NativeInput]) -> Result<(), String> {
            self.record_native(FakeCall::SendInput(input.to_vec()))
        }
        fn insert_text(&self, text: &str) -> Result<(), String> {
            self.record_native(FakeCall::InsertText(text.into()))
        }
        fn set_dialog_capture(&self, active: bool) -> Result<(), String> {
            self.record(FakeCall::SetDialogCapture(active));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FullDocumentSize, InputModifiers, NativeCapabilities, NativeDialog, NativeInput,
        ScreenshotError, ScreenshotTarget, WebviewEvent, WebviewSpec,
        fake::{FakeCall, FakeWebviews},
    };
    use paseo_protocol::browser::{BrowserDialogAction, BrowserDialogType};
    use std::sync::{Arc, mpsc};

    fn spec() -> WebviewSpec {
        WebviewSpec {
            initial_bounds: [0., 0., 1280., 800.],
            browser_id: "a".into(),
            url: None,
            init_script: String::new(),
            data_store_identifier: None,
            proxy_port: None,
        }
    }

    #[test]
    fn records_calls_and_routes_events_until_drop() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let factory = fake.factory();
        let spec = spec();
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

    #[test]
    fn native_calls_are_recorded_and_events_are_explicit() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let factory = fake.factory();
        assert_eq!(factory.native_capabilities(), NativeCapabilities::default());
        let capabilities = NativeCapabilities {
            screenshot: true,
            input: true,
            dialogs: true,
        };
        fake.set_native_capabilities(capabilities);
        assert_eq!(factory.native_capabilities(), capabilities);
        let (tx, rx) = mpsc::channel();
        let view = factory.create(spec(), Arc::new(move |event| tx.send(event).unwrap()))?;
        let size = FullDocumentSize {
            width: 2000,
            height: 3000,
        };
        let input = vec![
            NativeInput::MouseMove {
                x: 10.,
                y: 20.,
                pressed: None,
                modifiers: InputModifiers::default(),
            },
            NativeInput::Key {
                key: "Tab".into(),
                modifiers: InputModifiers {
                    shift: true,
                    ..Default::default()
                },
            },
        ];
        view.set_dialog_capture(true)?;
        view.take_screenshot("full", ScreenshotTarget::FullDocument(size))?;
        view.send_input(&input)?;
        view.insert_text("日本語")?;
        view.set_dialog_capture(false)?;
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        for event in [
            WebviewEvent::Screenshot {
                call_id: "full".into(),
                result: Err(ScreenshotError::NoFrame),
            },
            WebviewEvent::Dialog(NativeDialog {
                kind: BrowserDialogType::Prompt,
                message: "Name?".into(),
                default_value: Some("A".into()),
                action: BrowserDialogAction::Dismissed,
                timestamp_ms: 123,
            }),
        ] {
            assert!(fake.emit("a", event.clone()));
            assert_eq!(rx.try_recv(), Ok(event));
        }
        let expected = [
            FakeCall::Create(spec()),
            FakeCall::SetDialogCapture(true),
            FakeCall::TakeScreenshot("full".into(), Some(size)),
            FakeCall::SendInput(input),
            FakeCall::InsertText("日本語".into()),
            FakeCall::SetDialogCapture(false),
        ]
        .map(|call| ("a".into(), call));
        assert_eq!(fake.calls(), expected);
        Ok(())
    }

    #[test]
    fn native_failures_are_one_shot_and_still_recorded() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let view = fake
            .factory()
            .create(spec(), Arc::new(|_| panic!("unexpected event")))?;
        fake.fail_next_native("capture");
        view.set_dialog_capture(true)?;
        assert_eq!(
            view.take_screenshot("id", ScreenshotTarget::Viewport),
            Err("capture".into())
        );
        view.take_screenshot("retry", ScreenshotTarget::Viewport)?;
        fake.fail_next_native("input");
        assert_eq!(view.send_input(&[]), Err("input".into()));
        view.send_input(&[])?;
        fake.fail_next_native("text");
        assert_eq!(view.insert_text("a"), Err("text".into()));
        view.insert_text("b")?;
        let expected = [
            FakeCall::Create(spec()),
            FakeCall::SetDialogCapture(true),
            FakeCall::TakeScreenshot("id".into(), None),
            FakeCall::TakeScreenshot("retry".into(), None),
            FakeCall::SendInput(vec![]),
            FakeCall::SendInput(vec![]),
            FakeCall::InsertText("a".into()),
            FakeCall::InsertText("b".into()),
        ]
        .map(|call| ("a".into(), call));
        assert_eq!(fake.calls(), expected);
        Ok(())
    }
}
