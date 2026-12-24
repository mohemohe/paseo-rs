use super::{
    BrowserWebview, BrowserWebviewFactory, Document, NativeCapabilities, NativeInput,
    ScreenshotTarget, WebviewEvent, WebviewEventSink, WebviewSpec, native_macos,
};
use objc2::rc::Retained;
use std::cell::Cell;
use wry::{
    NewWindowResponse, PageLoadEvent, ProxyConfig, ProxyEndpoint, Rect, WebView, WebViewBuilder,
    WebViewBuilderExtDarwin, WebViewExtMacOS,
    dpi::{LogicalPosition, LogicalSize},
};

pub struct WryWebviewFactory {
    window: rune::WindowHandle,
}

impl WryWebviewFactory {
    pub fn new(window: rune::WindowHandle) -> Self {
        Self { window }
    }
}

/// Per-webview proxy configuration requires macOS 14.
fn proxy_config_supported() -> bool {
    use objc2_foundation::NSProcessInfo;
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        NSProcessInfo::processInfo()
            .operatingSystemVersion()
            .majorVersion
            >= 14
    })
}

fn bounds([x, y, width, height]: [f32; 4]) -> Rect {
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(width, height).into(),
    }
}

impl BrowserWebviewFactory for WryWebviewFactory {
    fn native_capabilities(&self) -> NativeCapabilities {
        NativeCapabilities {
            screenshot: true,
            input: true,
            dialogs: true,
        }
    }

    fn create(
        &self,
        spec: WebviewSpec,
        events: WebviewEventSink,
    ) -> Result<Box<dyn BrowserWebview>, String> {
        let ipc = events.clone();
        let page = events.clone();
        let title = events.clone();
        let new_window = events.clone();
        let view = self
            .window
            .with_raw_handle(|handle| {
                let mut builder = WebViewBuilder::new();
                if let Some(id) = spec.data_store_identifier {
                    builder = builder.with_data_store_identifier(id);
                }
                if let Some(port) = spec.proxy_port
                    && proxy_config_supported()
                {
                    builder = builder.with_proxy_config(ProxyConfig::Socks5(ProxyEndpoint {
                        host: "127.0.0.1".into(),
                        port: port.to_string(),
                    }));
                }
                builder
                    .with_url(spec.url.as_deref().unwrap_or("about:blank"))
                    .with_bounds(bounds(spec.initial_bounds))
                    .with_visible(false)
                    .with_initialization_script(format!(
                        "window.__paseoNativeDialogs = true;\n{}",
                        spec.init_script
                    ))
                    .with_ipc_handler(move |request| ipc(WebviewEvent::Ipc(request.into_body())))
                    .with_on_page_load_handler(move |event, url| {
                        page(match event {
                            PageLoadEvent::Started => WebviewEvent::PageLoadStarted(url),
                            PageLoadEvent::Finished => WebviewEvent::PageLoadFinished(url),
                        })
                    })
                    .with_document_title_changed_handler(move |value| {
                        title(WebviewEvent::TitleChanged(value))
                    })
                    .with_new_window_req_handler(move |url, _| {
                        new_window(WebviewEvent::NewWindowRequested(url));
                        NewWindowResponse::Deny
                    })
                    .with_navigation_handler(|url| {
                        url.split_once(':').is_some_and(|(scheme, _)| {
                            ["http", "https", "about"]
                                .iter()
                                .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
                        })
                    })
                    .with_devtools(cfg!(debug_assertions))
                    .build_as_child(&handle)
            })?
            .map_err(|e| e.to_string())?;
        let dialogs = native_macos::DialogProxy::install(&view.webview(), events.clone());
        Ok(Box::new(WryBrowserWebview {
            view,
            clip: None,
            dialogs,
            events,
        }))
    }

    fn create_document(
        &self,
        _: &str,
        document: &Document,
        rect: [f32; 4],
        events: Option<WebviewEventSink>,
    ) -> Result<Box<dyn BrowserWebview>, String> {
        let loaded = Cell::new(false);
        let view = self
            .window
            .with_raw_handle(|handle| {
                let mut builder = WebViewBuilder::new();
                if !document.scripts {
                    builder = builder.with_javascript_disabled();
                }
                if let Some(events) = events {
                    // Like a frame on the web, it has only the background it gives itself.
                    builder = builder
                        .with_background_color((0, 0, 0, 0))
                        .with_ipc_handler(move |request| {
                            events(WebviewEvent::Ipc(request.into_body()));
                        });
                }
                builder
                    .with_bounds(bounds(rect))
                    .with_visible(false)
                    .with_incognito(true)
                    .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
                    // The document itself loads under this URL, once; its links only move
                    // within it.
                    .with_navigation_handler(move |url| match url.strip_prefix(DOCUMENT_URL) {
                        Some("") => !loaded.replace(true),
                        Some(rest) => rest.starts_with('#'),
                        None => false,
                    })
                    .with_devtools(cfg!(debug_assertions))
                    .build_as_child(&handle)
            })?
            .map_err(|e| e.to_string())?;
        let clip = native_macos::Clip::around(&view.webview())?;
        native_macos::load_document(&view.webview(), document, DOCUMENT_URL)?;
        let events: WebviewEventSink = std::sync::Arc::new(|_| {});
        let dialogs = native_macos::DialogProxy::install(&view.webview(), events.clone());
        let view = WryBrowserWebview {
            view,
            clip: Some((clip, Cell::new([0., 0., rect[2], rect[3]]))),
            dialogs,
            events,
        };
        view.set_bounds(rect)?;
        Ok(Box::new(view))
    }
}

const DOCUMENT_URL: &str = "about:blank";

struct WryBrowserWebview {
    view: WebView,
    /// What shows of a document, and where all of it is from there.
    clip: Option<(native_macos::Clip, Cell<[f32; 4]>)>,
    // WKWebView holds its delegate weakly. Drop the view first.
    dialogs: Retained<native_macos::DialogProxy>,
    events: WebviewEventSink,
}

impl BrowserWebview for WryBrowserWebview {
    fn load_url(&self, url: &str) -> Result<(), String> {
        self.view.load_url(url).map_err(|e| e.to_string())
    }
    fn can_go_back(&self) -> Result<bool, String> {
        self.view.can_go_back().map_err(|e| e.to_string())
    }
    fn can_go_forward(&self) -> Result<bool, String> {
        self.view.can_go_forward().map_err(|e| e.to_string())
    }
    fn reload(&self) -> Result<(), String> {
        self.view.reload().map_err(|e| e.to_string())
    }
    fn evaluate(&self, script: &str) -> Result<(), String> {
        self.view.evaluate_script(script).map_err(|e| e.to_string())
    }
    fn set_bounds(&self, rect: [f32; 4]) -> Result<(), String> {
        let mut rect = rect;
        if let Some((clip, whole)) = &self.clip {
            clip.set_bounds(rect);
            // AppKit keeps the distance to the bottom.
            rect = whole.get();
        }
        self.view
            .set_bounds(bounds(rect))
            .map_err(|e| e.to_string())
    }
    fn set_whole(&self, rect: [f32; 4]) -> Result<(), String> {
        if let Some((_, whole)) = &self.clip {
            whole.set(rect);
        }
        self.view
            .set_bounds(bounds(rect))
            .map_err(|e| e.to_string())
    }
    fn set_visible(&self, visible: bool) -> Result<(), String> {
        if let Some((clip, _)) = &self.clip {
            clip.set_visible(visible);
        }
        self.view.set_visible(visible).map_err(|e| e.to_string())
    }
    fn focus(&self) -> Result<(), String> {
        self.view.focus().map_err(|e| e.to_string())
    }
    fn take_screenshot(&self, call_id: &str, target: ScreenshotTarget) -> Result<(), String> {
        let events = self.events.clone();
        let call_id = call_id.to_owned();
        native_macos::take_screenshot(&self.view.webview(), target, move |result| {
            events(WebviewEvent::Screenshot {
                call_id: call_id.clone(),
                result,
            });
        });
        Ok(())
    }
    fn send_input(&self, input: &[NativeInput]) -> Result<(), String> {
        native_macos::send_input(&self.view.webview(), input)
    }
    fn insert_text(&self, text: &str) -> Result<(), String> {
        native_macos::insert_text(&self.view.webview(), text)
    }
    fn set_dialog_capture(&self, active: bool) -> Result<(), String> {
        self.dialogs.set_capture(active);
        Ok(())
    }
}
