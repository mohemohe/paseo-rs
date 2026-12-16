use super::{BrowserWebview, BrowserWebviewFactory, WebviewEvent, WebviewEventSink, WebviewSpec};
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder,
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

fn bounds([x, y, width, height]: [f32; 4]) -> Rect {
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(width, height).into(),
    }
}

impl BrowserWebviewFactory for WryWebviewFactory {
    fn create(
        &self,
        spec: WebviewSpec,
        events: WebviewEventSink,
    ) -> Result<Box<dyn BrowserWebview>, String> {
        let ipc = events.clone();
        let page = events.clone();
        let title = events.clone();
        let view = self
            .window
            .with_raw_handle(|handle| {
                WebViewBuilder::new()
                    .with_url(spec.url.as_deref().unwrap_or("about:blank"))
                    .with_bounds(bounds(spec.initial_bounds))
                    .with_visible(false)
                    .with_initialization_script(spec.init_script)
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
                        events(WebviewEvent::NewWindowRequested(url));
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
        Ok(Box::new(view))
    }
}

impl BrowserWebview for WebView {
    fn load_url(&self, url: &str) -> Result<(), String> {
        WebView::load_url(self, url).map_err(|e| e.to_string())
    }
    fn can_go_back(&self) -> Result<bool, String> {
        WebView::can_go_back(self).map_err(|e| e.to_string())
    }
    fn can_go_forward(&self) -> Result<bool, String> {
        WebView::can_go_forward(self).map_err(|e| e.to_string())
    }
    fn reload(&self) -> Result<(), String> {
        WebView::reload(self).map_err(|e| e.to_string())
    }
    fn evaluate(&self, script: &str) -> Result<(), String> {
        self.evaluate_script(script).map_err(|e| e.to_string())
    }
    fn set_bounds(&self, rect: [f32; 4]) -> Result<(), String> {
        WebView::set_bounds(self, bounds(rect)).map_err(|e| e.to_string())
    }
    fn set_visible(&self, visible: bool) -> Result<(), String> {
        WebView::set_visible(self, visible).map_err(|e| e.to_string())
    }
    fn focus(&self) -> Result<(), String> {
        WebView::focus(self).map_err(|e| e.to_string())
    }
}
