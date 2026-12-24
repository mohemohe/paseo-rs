//! Each live window shares one UI-thread controller between its hooks and State.
//! State can issue commands synchronously, even when Rune skips an unchanged frame.
//! Only geometry and tab lifetime depend on the presented frame. Native callbacks
//! enqueue AppHandle updates, so they never re-enter a borrowed controller.
use crate::document_frame::{Content, Frame, overflow};
use crate::{
    State,
    browser_webview::{
        BrowserWebview, BrowserWebviewFactory, NativeCapabilities, ScreenshotTarget, WebviewEvent,
        WebviewEventSink, WebviewSpec,
    },
    view::pane_key,
};
use paseo_plugin_ui::HtmlFrameEvent;
use rune::{App, AppHandle, Runtime};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use crate::browser_automation::init_script;

pub(crate) struct TabView {
    pub browser_id: String,
    pub server_id: String,
    pub url: Option<String>,
    pub rect: Option<[f32; 4]>,
}

struct Live {
    view: Box<dyn BrowserWebview>,
    bounds: Option<[f32; 4]>,
    // Keep the unclipped pane so a subsequent resize can grow without a new frame.
    pane: Option<[f32; 4]>,
    url: Option<String>,
}

fn fixed_bounds(pane: Option<[f32; 4]>, [w, h]: [f32; 2]) -> [f32; 4] {
    match pane {
        Some([x, y, width, height]) => [x, y, w.min(width), h.min(height)],
        None => [0., 0., w, h],
    }
}

impl Live {
    fn display(&mut self, pane: Option<[f32; 4]>, fixed: Option<[f32; 2]>) -> Result<(), String> {
        if self.pane.is_some() && pane.is_none() {
            self.view.set_visible(false)?;
            self.pane = None;
        }
        let bounds = fixed.map(|size| fixed_bounds(pane, size)).or(pane);
        if let Some(next) = bounds
            && self
                .bounds
                .is_none_or(|old| old.into_iter().zip(next).any(|(a, b)| (a - b).abs() > 0.5))
        {
            self.view.set_bounds(next)?;
            self.bounds = bounds;
        }
        if self.pane.is_none() && pane.is_some() {
            self.view.set_visible(true)?;
        }
        self.pane = pane;
        Ok(())
    }
}

/// What a document frame shows.
struct DocumentView {
    content: Content,
    scrolls: bool,
    /// Where all of the document is, from what shows of it.
    whole: [f32; 4],
    /// None when no view of it could be made.
    live: Option<Live>,
}

impl DocumentView {
    fn show(&mut self, frame: &Frame) -> Result<(), String> {
        let Some(live) = &mut self.live else {
            return Ok(());
        };
        live.display(frame.rect, None)?;
        let moved = self.whole.iter().zip(frame.whole);
        if frame.rect.is_some() && moved.into_iter().any(|(a, b)| (a - b).abs() > 0.5) {
            live.view.set_whole(frame.whole)?;
            self.whole = frame.whole;
        }
        if self.scrolls != frame.scrolls {
            live.view.evaluate(&format!(
                "document.documentElement.style.overflow=\"{}\";",
                overflow(frame.scrolls)
            ))?;
            self.scrolls = frame.scrolls;
        }
        Ok(())
    }
}

const HIDDEN_BOUNDS: [f32; 4] = [0., 0., 1280., 800.];
const MAX_IPC_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_IPC: usize = 256;

// Held by the queued update until it runs or Rune discards it.
struct IpcSlot(Arc<AtomicUsize>);

impl Drop for IpcSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn ipc_slot(pending: &Arc<AtomicUsize>) -> Option<IpcSlot> {
    pending
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_PENDING_IPC).then_some(n + 1)
        })
        .ok()
        .map(|_| IpcSlot(pending.clone()))
}

fn queue_event(
    pending: &Arc<AtomicUsize>,
    event: WebviewEvent,
    schedule: impl FnOnce(WebviewEvent, Option<IpcSlot>),
) {
    let slot = if let WebviewEvent::Ipc(body) = &event {
        if body.len() > MAX_IPC_BYTES || !body.starts_with(r#"{"paseo"#) {
            return;
        }
        let Some(slot) = ipc_slot(pending) else {
            return;
        };
        Some(slot)
    } else {
        None
    };
    schedule(event, slot);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrowserProxyRoute {
    pub port: u16,
    pub server_id: String,
}

#[derive(Default)]
pub(crate) struct BrowserTabs {
    live: BTreeMap<String, Live>,
    stores: BTreeMap<String, [u8; 16]>,
    fixed_sizes: BTreeMap<String, [f32; 2]>,
    failed: BTreeSet<String>,
    factory: Option<Box<dyn BrowserWebviewFactory>>,
    handle: Option<AppHandle<State>>,
    pending_ipc: Arc<AtomicUsize>,
    /// Proxy routes by host server id. Each host keeps its own route and live views.
    proxies: BTreeMap<String, BrowserProxyRoute>,
    documents: BTreeMap<String, DocumentView>,
    /// The host each live or failed webview was created for.
    hosts: BTreeMap<String, String>,
}

impl BrowserTabs {
    pub fn set_factory(&mut self, factory: Option<Box<dyn BrowserWebviewFactory>>) {
        self.live.clear();
        self.documents.clear();
        self.failed.clear();
        self.factory = factory;
    }

    /// Replaces one host's proxy route; only that host's webviews are recreated.
    pub fn set_proxy(&mut self, server_id: &str, route: Option<BrowserProxyRoute>) {
        if self.proxies.get(server_id) == route.as_ref() {
            return;
        }
        match route {
            Some(route) => {
                self.proxies.insert(server_id.to_owned(), route);
            }
            None => {
                self.proxies.remove(server_id);
            }
        }
        let affected: Vec<String> = self
            .hosts
            .iter()
            .filter(|(_, host)| host.as_str() == server_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in affected {
            self.live.remove(&id);
            self.failed.remove(&id);
        }
    }

    pub fn has_backend(&self) -> bool {
        self.factory.is_some()
    }

    fn has_documents(&self) -> bool {
        !self.documents.is_empty()
    }

    pub fn native_capabilities(&self) -> NativeCapabilities {
        self.factory
            .as_ref()
            .map(|factory| factory.native_capabilities())
            .unwrap_or_default()
    }

    pub fn resize(&mut self, id: &str, width: u32, height: u32) {
        let size = [width as f32, height as f32];
        self.fixed_sizes.insert(id.into(), size);
        if let Some(live) = self.live.get_mut(id) {
            // Reconcile retries any failed bounds change on the next frame.
            let _ = live.display(live.pane, Some(size));
        }
    }

    // Register restored stores before automation can ensure a background view.
    pub fn set_profile(&mut self, id: &str, slug: &str) {
        let store = crate::browser::available_profile(
            slug,
            crate::browser_webview::named_profiles_supported(),
        )
        .and_then(crate::browser::profile_identifier);
        if self.stores.get(id).copied() == store {
            return;
        }
        self.live.remove(id);
        self.failed.remove(id);
        if let Some(store) = store {
            self.stores.insert(id.into(), store);
        } else {
            self.stores.remove(id);
        }
        // The next frame creates the replacement with current URL and geometry.
    }

    pub fn remove(&mut self, id: &str) {
        self.live.remove(id);
        self.stores.remove(id);
        self.fixed_sizes.remove(id);
        self.failed.remove(id);
        self.hosts.remove(id);
    }

    pub fn clear(&mut self) {
        self.live.clear();
        self.stores.clear();
        self.fixed_sizes.clear();
        self.failed.clear();
        self.hosts.clear();
    }

    pub fn hide_all(&mut self) {
        for (id, live) in &mut self.live {
            let _ = live.display(None, self.fixed_sizes.get(id).copied());
        }
        for document in self.documents.values_mut() {
            let live = document.live.as_mut();
            let _ = live.map(|live| live.display(None, None));
        }
    }

    /// Makes, moves and drops the views of document frames.
    pub fn reconcile_documents(&mut self, frames: &[Frame]) -> Result<(), String> {
        let current = |id: &String, content: &Content| {
            let mut frames = frames.iter();
            frames.any(|frame| frame.id == *id && frame.content.is(content))
        };
        self.documents
            .retain(|id, document| current(id, &document.content));
        let Some(factory) = &self.factory else {
            return Ok(());
        };
        let mut result = Ok(());
        for frame in frames {
            if let Some(rect) = frame.rect.or_else(|| frame.loads_hidden())
                && !self.documents.contains_key(&frame.id)
            {
                let view = frame
                    .content
                    .document(frame.scrolls)
                    .ok_or_else(|| "Invalid document URL".to_owned())
                    .and_then(|document| {
                        let talks = frame.content.talks();
                        let events = talks.then(|| self.document_sink(&frame.id));
                        factory.create_document(&frame.id, &document, rect, events)
                    });
                let live = match view {
                    Ok(view) => Some(Live {
                        view,
                        bounds: Some(rect),
                        pane: None,
                        url: None,
                    }),
                    Err(error) => {
                        result = Err(error);
                        None
                    }
                };
                let document = DocumentView {
                    content: frame.content.clone(),
                    scrolls: frame.scrolls,
                    whole: [0., 0., rect[2], rect[3]],
                    live,
                };
                self.documents.insert(frame.id.clone(), document);
            }
            if let Some(document) = self.documents.get_mut(&frame.id) {
                result = result.and(document.show(frame));
            }
        }
        result
    }

    /// Runs a script in the page of a document frame, if it has a view.
    pub fn run_in_document(&self, id: &str, script: &str) {
        let document = self.documents.get(id);
        if let Some(live) = document.and_then(|document| document.live.as_ref())
            && let Err(error) = live.view.evaluate(script)
        {
            eprintln!("paseo-desktop: cannot reach a document: {error}");
        }
    }

    /// Takes the messages of the page of a document frame.
    fn document_sink(&self, id: &str) -> WebviewEventSink {
        let handle = self.handle.clone();
        let pending = self.pending_ipc.clone();
        let id = id.to_owned();
        // As in `sinks`: a successor does not get what its predecessor queued.
        let lifetime = Arc::new(());
        Arc::new(move |event| {
            let (Some(handle), WebviewEvent::Ipc(body)) = (&handle, event) else {
                return;
            };
            let Some(slot) = ipc_slot(&pending) else {
                return;
            };
            let event = if body.len() > MAX_IPC_BYTES {
                HtmlFrameEvent::Oversize
            } else {
                HtmlFrameEvent::Message(body)
            };
            let id = id.clone();
            let source = Arc::downgrade(&lifetime);
            handle.update(move |state, _| {
                if source.upgrade().is_some() {
                    state.html_frame_event(&id, event);
                }
                drop(slot);
            });
        })
    }

    pub fn ensure(
        &mut self,
        id: &str,
        server_id: &str,
        url: Option<String>,
        sink: WebviewEventSink,
    ) -> Result<(), String> {
        self.hosts.insert(id.into(), server_id.into());
        if self.live.contains_key(id) {
            return Ok(());
        }
        let factory = self.factory.as_ref().ok_or("No browser backend")?;
        let initial_bounds = self
            .fixed_sizes
            .get(id)
            .map_or(HIDDEN_BOUNDS, |&size| fixed_bounds(None, size));
        let route = self.proxies.get(server_id);
        let data_store_identifier = match route {
            Some(route) => Some(proxy_data_store_identifier(
                self.stores.get(id).copied(),
                &route.server_id,
            )),
            None => self.stores.get(id).copied(),
        };
        let spec = WebviewSpec {
            initial_bounds,
            browser_id: id.into(),
            url: url.clone(),
            data_store_identifier,
            init_script: init_script(),
            proxy_port: route.map(|route| route.port),
        };
        let view = factory.create(spec, sink).inspect_err(|_| {
            self.failed.insert(id.into());
        })?;
        self.failed.remove(id);
        self.live.insert(
            id.into(),
            Live {
                view,
                bounds: Some(initial_bounds),
                pane: None,
                url,
            },
        );
        Ok(())
    }

    pub fn reconcile(
        &mut self,
        tabs: &[TabView],
        sink_for: impl Fn(&str) -> WebviewEventSink,
    ) -> Vec<(String, String)> {
        let ids: BTreeSet<_> = tabs.iter().map(|t| t.browser_id.as_str()).collect();
        self.live.retain(|id, _| ids.contains(id.as_str()));
        self.stores.retain(|id, _| ids.contains(id.as_str()));
        self.fixed_sizes.retain(|id, _| ids.contains(id.as_str()));
        self.failed.retain(|id| ids.contains(id.as_str()));
        let mut errors = Vec::new();
        if !self.has_backend() {
            return errors;
        }
        for tab in tabs {
            let id = &tab.browser_id;
            if tab.rect.is_some()
                && !self.live.contains_key(id)
                && !self.failed.contains(id)
                && let Err(error) = self.ensure(id, &tab.server_id, tab.url.clone(), sink_for(id))
            {
                errors.push((id.clone(), error));
            }
            if let Some(live) = self.live.get_mut(id) {
                // Redirects and history navigation also update the committed URL.
                // Only explicit commits should send load_url back to the page.
                if live.url != tab.url {
                    live.url.clone_from(&tab.url);
                }
                if let Err(error) = live.display(tab.rect, self.fixed_sizes.get(id).copied()) {
                    errors.push((id.clone(), error));
                }
            }
        }
        errors
    }

    pub fn navigate(&mut self, id: &str, url: &str) -> Result<(), String> {
        self.failed.remove(id);
        // A not-yet-displayed tab will pick up its committed URL at creation.
        if let Some(live) = self.live.get_mut(id) {
            live.view.load_url(url)?;
            live.url = Some(url.into());
        }
        Ok(())
    }

    pub fn commit_address(&mut self, id: &str, url: &str) -> Result<(), String> {
        self.navigate(id, url)?;
        if self.live.get(id).is_some_and(|live| live.pane.is_some()) {
            self.focus(id)?;
        }
        Ok(())
    }

    pub(crate) fn view(&self, id: &str) -> Result<&dyn BrowserWebview, String> {
        self.live
            .get(id)
            .map(|live| live.view.as_ref())
            .ok_or_else(|| "Browser view unavailable".into())
    }

    pub fn can_go_back(&self, id: &str) -> Option<bool> {
        self.view(id).ok()?.can_go_back().ok()
    }
    pub fn can_go_forward(&self, id: &str) -> Option<bool> {
        self.view(id).ok()?.can_go_forward().ok()
    }
    pub fn reload(&self, id: &str) -> Result<(), String> {
        self.view(id)?.reload()
    }
    pub fn evaluate(&self, id: &str, script: &str) -> Result<(), String> {
        self.view(id)?.evaluate(script)
    }
    pub fn take_screenshot(
        &self,
        id: &str,
        call_id: &str,
        target: ScreenshotTarget,
    ) -> Result<(), String> {
        self.view(id)?.take_screenshot(call_id, target)
    }
    pub fn back(&self, id: &str) -> Result<(), String> {
        self.evaluate(id, "history.back()")
    }
    pub fn forward(&self, id: &str) -> Result<(), String> {
        self.evaluate(id, "history.forward()")
    }
    pub fn focus(&self, id: &str) -> Result<(), String> {
        self.view(id)?.focus()
    }

    pub fn sinks(&self) -> impl Fn(&str) -> WebviewEventSink + use<> {
        let handle = self.handle.clone();
        let pending = self.pending_ipc.clone();
        move |id| {
            let pending = pending.clone();
            let handle = handle.clone();
            let id = id.to_owned();
            // Replacements reuse the browser ID. Do not deliver queued events
            // from a released view to its successor.
            let lifetime = Arc::new(());
            Arc::new(move |event| {
                if let Some(handle) = &handle {
                    queue_event(&pending, event, |event, slot| {
                        let id = id.clone();
                        let source = Arc::downgrade(&lifetime);
                        handle.update(move |state, _| {
                            if source.upgrade().is_some() {
                                state.apply_browser_event(&id, event);
                            }
                            drop(slot);
                        });
                    });
                }
            })
        }
    }
}

// Proxy settings live on the shared data store, so proxied tabs use a derived store
// that keeps the user's profile separation without leaking the proxy to local tabs.
fn proxy_data_store_identifier(store: Option<[u8; 16]>, server_id: &str) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"paseo-browser-proxy-store-v1\0");
    match store {
        Some(bytes) => {
            hasher.update([1]);
            hasher.update(bytes);
        }
        None => {
            hasher.update([0]);
        }
    }
    hasher.update(server_id.as_bytes());
    let digest = hasher.finalize();
    let mut identifier = [0u8; 16];
    identifier.copy_from_slice(&digest[..16]);
    identifier
}

pub(crate) fn tab_views(rt: &Runtime<State>) -> Vec<TabView> {
    let state = &rt.state;
    let mut rects = BTreeMap::new();
    if !state.browsers.is_empty() && !state.browser_webviews_obscured() {
        for el in rt.elements() {
            let [_, _, w, h] = el.visible;
            if !el.exiting
                && w > 0.
                && h > 0.
                && let Some(key) = el.key
                && key.contains("browser-viewport-")
            {
                rects.insert(key, el.visible);
            }
        }
    }
    state
        .browsers
        .iter()
        .map(|(id, b)| {
            let key = format!("browser-viewport-{id}");
            let rect = rects
                .get(&key)
                .or_else(|| {
                    state
                        .selected_workspace_layout()?
                        .panes()
                        .find_map(|(pane, _)| rects.get(&pane_key(Some(pane.id), &key)))
                })
                .copied();
            // A restored remote tab waits for its host's proxy instead of loading locally.
            let rect = (!state.pending_browser_proxy_hosts.contains(&b.server_id))
                .then_some(rect)
                .flatten();
            TabView {
                browser_id: id.clone(),
                server_id: b.server_id.clone(),
                url: (!b.url.is_empty()).then(|| b.url.clone()),
                rect,
            }
        })
        .collect()
}

pub(crate) fn install(app: App<State>, init: impl FnOnce() -> State + 'static) -> App<State> {
    let handle = app.handle();
    let controller = Rc::new(RefCell::new(BrowserTabs {
        handle: Some(handle.clone()),
        ..Default::default()
    }));
    let shared = controller.clone();
    let app = app.init(move || {
        let mut state = init();
        state.browser_tabs = shared;
        state
    });
    #[cfg(target_os = "macos")]
    let app = {
        let shared = controller.clone();
        let handle = handle.clone();
        app.on_window(move |window| {
            shared.borrow_mut().set_factory(Some(Box::new(
                crate::browser_webview::WryWebviewFactory::new(window.clone()),
            )));
            handle.update(|state, _| {
                state.browser_webview_available = true;
                crate::live::sync_browser_host(state);
            });
        })
    };
    let released = controller.clone();
    let closing = handle.clone();
    app.on_window_released(move |_| {
        released.borrow_mut().set_factory(None);
        closing.update(|state, _| {
            state.browser_webview_available = false;
            crate::live::sync_browser_host(state);
        });
    })
    .on_visibility(|state, visible, _| {
        state.browser_window_visible = visible;
        if !visible {
            state.browser_tabs.borrow_mut().hide_all();
        }
    })
    .on_frame_drawn(move |rt| {
        if !controller.borrow().has_backend() {
            return;
        }
        if !rt.state.document_frames.is_empty() || controller.borrow().has_documents() {
            let frames = crate::document_frame::frames(rt);
            if let Err(error) = controller.borrow_mut().reconcile_documents(&frames) {
                eprintln!("paseo-desktop: cannot show a document: {error}");
            }
        }
        let tabs = tab_views(rt);
        let sinks = controller.borrow().sinks();
        let errors = controller.borrow_mut().reconcile(&tabs, sinks);
        if !errors.is_empty() {
            handle.update(move |s, _| {
                for (id, error) in errors {
                    if let Some(b) = s.browsers.get_mut(&id) {
                        b.webview_error = Some(error);
                    }
                }
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_webview::fake::{FakeCall::*, FakeWebviews};

    const URL: &str = "https://example.org/";
    const RECT: [f32; 4] = [1., 2., 300., 200.];

    fn tab(rect: Option<[f32; 4]>) -> TabView {
        TabView {
            browser_id: "a".into(),
            server_id: "server-1".into(),
            url: Some(URL.into()),
            rect,
        }
    }

    #[test]
    fn browser_ipc_limits_apply_before_scheduling() {
        let tabs = BrowserTabs::default();
        let pending = &tabs.pending_ipc;
        let ipc = || WebviewEvent::Ipc(r#"{"paseoAutomation":1}"#.into());
        let mut body = r#"{"paseoLocation":1}"#.to_owned();
        body.push_str(&" ".repeat(MAX_IPC_BYTES - body.len()));
        let mut slots = Vec::new();
        queue_event(pending, WebviewEvent::Ipc(body.clone()), |_, slot| {
            slots.push(slot.unwrap())
        });
        body.push(' ');
        for invalid in [body, "other".to_owned()] {
            queue_event(pending, WebviewEvent::Ipc(invalid), |_, _| {
                panic!("unexpected IPC")
            });
        }
        for _ in 1..256 {
            queue_event(pending, ipc(), |_, slot| slots.push(slot.unwrap()));
        }
        assert_eq!(slots.len(), 256);
        queue_event(pending, ipc(), |_, _| panic!("queue is full"));
        let mut delivered = false;
        queue_event(
            pending,
            WebviewEvent::TitleChanged("title".into()),
            |_, slot| {
                assert!(slot.is_none());
                delivered = true;
            },
        );
        assert!(delivered);
        slots.pop();
        queue_event(pending, ipc(), |_, slot| slots.push(slot.unwrap()));
        assert_eq!(slots.len(), 256);
        drop(slots);
        assert_eq!(pending.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn browser_profile_switch_replaces_only_target() -> Result<(), String> {
        use crate::browser_automation::AutomationHost;
        let mut state = State::default();
        let fake = FakeWebviews::new();
        state
            .browser_tabs
            .borrow_mut()
            .set_factory(Some(fake.factory()));
        let (id, _) = state.new_tab(None, Some(URL))?;
        assert_eq!(state.browsers[&id].profile, "default");
        assert!(
            matches!(fake.take_calls().as_slice(), [(_, Create(spec))] if spec.data_store_identifier.is_none())
        );
        let current = "https://example.org/path";
        let browser = state.browsers.get_mut(&id).unwrap();
        browser.load_finished(current);
        browser.address = rune::TextEdit::new("draft");
        state.set_browser_profile(&id, "work");
        let frame = TabView {
            browser_id: id.clone(),
            server_id: state.browsers[&id].server_id.clone(),
            url: Some(state.browsers[&id].url.clone()),
            rect: Some(RECT),
        };
        let mut tabs = state.browser_tabs.borrow_mut();
        let sinks = tabs.sinks();
        tabs.reconcile(&[frame], sinks);
        let calls = fake.take_calls();
        let [
            (_, Drop),
            (_, Create(spec)),
            (_, SetBounds(RECT)),
            (_, SetVisible(true)),
        ] = calls.as_slice()
        else {
            panic!("unexpected profile switch calls: {calls:?}");
        };
        assert_eq!(spec.browser_id, id);
        assert_eq!(spec.url.as_deref(), Some(current));
        assert_eq!(
            spec.data_store_identifier,
            crate::browser::profile_identifier("work")
        );
        drop(tabs);
        state.set_browser_profile(&id, "work");
        state.set_browser_profile(&id, "bad slug");
        assert!(fake.take_calls().is_empty());
        state.set_browser_profile(&id, "default");
        assert!(matches!(fake.take_calls().as_slice(), [(_, Drop)]));
        Ok(())
    }

    #[test]
    fn browser_ensure_starts_hidden_with_a_viewport() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let mut tabs = BrowserTabs::default();
        tabs.set_factory(Some(fake.factory()));
        let sinks = tabs.sinks();
        tabs.ensure("a", "server-1", Some(URL.into()), sinks("a"))?;
        tabs.reconcile(&[tab(None)], &sinks);
        assert!(
            matches!(fake.take_calls().as_slice(), [(_, Create(spec))] if spec.initial_bounds == [0., 0., 1280., 800.])
        );
        assert!(tabs.live["a"].pane.is_none());
        tabs.reconcile(&[tab(Some(RECT))], &sinks);
        assert_eq!(
            fake.take_calls(),
            [
                ("a".into(), SetBounds(RECT)),
                ("a".into(), SetVisible(true))
            ]
        );
        Ok(())
    }

    #[test]
    fn browser_resize_tracks_tab_and_clips_only_while_visible() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let mut tabs = BrowserTabs::default();
        tabs.resize("a", 640, 480);
        tabs.set_factory(Some(fake.factory()));
        let sinks = tabs.sinks();
        tabs.reconcile(&[tab(None)], &sinks);
        assert!(fake.calls().is_empty());
        tabs.ensure("a", "server-1", None, sinks("a"))?;
        assert!(
            matches!(fake.take_calls().as_slice(), [(_, Create(spec))] if spec.initial_bounds == [0., 0., 640., 480.])
        );

        tabs.resize("a", 150, 400);
        tabs.reconcile(&[tab(Some(RECT))], &sinks);
        tabs.resize("a", 500, 100);
        tabs.reconcile(&[tab(None)], &sinks);
        assert_eq!(
            fake.take_calls(),
            [
                ("a".into(), SetBounds([0., 0., 150., 400.])),
                ("a".into(), SetBounds([1., 2., 150., 200.])),
                ("a".into(), SetVisible(true)),
                ("a".into(), SetBounds([1., 2., 300., 100.])),
                ("a".into(), SetVisible(false)),
                ("a".into(), SetBounds([0., 0., 500., 100.])),
            ]
        );
        tabs.remove("a");
        tabs.ensure("a", "server-1", None, sinks("a"))?;
        assert!(
            matches!(fake.take_calls().as_slice(), [(_, Drop), (_, Create(spec))] if spec.initial_bounds == HIDDEN_BOUNDS)
        );
        Ok(())
    }

    #[test]
    fn browser_lifetime_tracks_display_and_window() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let mut tabs = BrowserTabs::default();
        tabs.set_factory(Some(fake.factory()));
        let sinks = tabs.sinks();
        let calls = || {
            fake.take_calls()
                .into_iter()
                .map(|(_, call)| call)
                .collect::<Vec<_>>()
        };
        tabs.reconcile(&[tab(None)], &sinks);
        assert!(calls().is_empty());
        tabs.reconcile(&[tab(Some(RECT))], &sinks);
        assert_eq!(
            calls(),
            [
                Create(WebviewSpec {
                    initial_bounds: HIDDEN_BOUNDS,
                    browser_id: "a".into(),
                    url: Some(URL.into()),
                    data_store_identifier: None,
                    init_script: init_script(),
                    proxy_port: None
                }),
                SetBounds(RECT),
                SetVisible(true)
            ]
        );
        tabs.reconcile(&[tab(Some(RECT))], &sinks);
        let mut moved = RECT;
        moved[1] += 0.5;
        tabs.reconcile(&[tab(Some(moved))], &sinks);
        assert!(calls().is_empty());
        moved[1] += 0.1;
        tabs.reconcile(&[tab(Some(moved))], &sinks);
        tabs.reconcile(&[tab(None)], &sinks);
        tabs.reconcile(&[tab(None)], &sinks);
        tabs.reconcile(&[tab(Some(moved))], &sinks);
        assert_eq!(
            calls(),
            [SetBounds(moved), SetVisible(false), SetVisible(true)]
        );
        tabs.evaluate("a", "1+1")?;
        tabs.focus("a")?;
        tabs.hide_all();
        tabs.reconcile(&[], &sinks);
        assert_eq!(
            calls(),
            [Evaluate("1+1".into()), Focus, SetVisible(false), Drop]
        );
        tabs.ensure("a", "server-1", None, sinks("a"))?;
        tabs.ensure("b", "server-1", None, sinks("b"))?;
        assert_eq!(fake.live_ids(), ["a", "b"]);
        tabs.set_factory(None);
        assert!(!tabs.has_backend());
        assert!(fake.live_ids().is_empty());
        Ok(())
    }

    #[test]
    fn browser_creation_retries_only_after_commit() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let mut tabs = BrowserTabs::default();
        tabs.set_factory(Some(fake.factory()));
        let sinks = tabs.sinks();
        fake.fail_next_create("failed");
        let displayed = [tab(Some(RECT))];
        assert_eq!(
            tabs.reconcile(&displayed, &sinks),
            [("a".into(), "failed".into())]
        );
        assert!(tabs.reconcile(&displayed, &sinks).is_empty());
        assert_eq!(fake.calls().len(), 1);
        tabs.navigate("a", URL)?;
        assert!(tabs.reconcile(&displayed, &sinks).is_empty());
        assert_eq!(fake.live_ids(), ["a"]);
        Ok(())
    }

    #[test]
    fn browser_proxy_route_sets_port_and_derived_store() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let mut tabs = BrowserTabs::default();
        tabs.set_factory(Some(fake.factory()));
        let original = [7u8; 16];
        tabs.stores.insert("a".into(), original);
        let sinks = tabs.sinks();
        let route = |server_id: &str| BrowserProxyRoute {
            port: 4311,
            server_id: server_id.into(),
        };
        tabs.set_proxy("server-1", Some(route("server-1")));
        tabs.ensure("a", "server-1", Some(URL.into()), sinks("a"))?;
        let calls = fake.take_calls();
        let [(_, Create(spec))] = calls.as_slice() else {
            panic!("unexpected calls: {calls:?}");
        };
        assert_eq!(spec.proxy_port, Some(4311));
        let derived = proxy_data_store_identifier(Some(original), "server-1");
        assert_ne!(derived, original);
        assert_eq!(spec.data_store_identifier, Some(derived));

        tabs.set_proxy("server-1", Some(route("server-1")));
        assert_eq!(fake.live_ids(), ["a"]);

        tabs.set_proxy("server-1", None);
        assert!(fake.live_ids().is_empty());
        assert!(matches!(fake.take_calls().as_slice(), [(_, Drop)]));
        tabs.ensure("a", "server-1", Some(URL.into()), sinks("a"))?;
        let calls = fake.take_calls();
        let [(_, Create(spec))] = calls.as_slice() else {
            panic!("unexpected calls: {calls:?}");
        };
        assert_eq!(spec.proxy_port, None);
        assert_eq!(spec.data_store_identifier, Some(original));

        tabs.remove("a");
        fake.take_calls();
        tabs.set_proxy("server-2", Some(route("server-2")));
        tabs.ensure("a", "server-2", Some(URL.into()), sinks("a"))?;
        let calls = fake.take_calls();
        let [(_, Create(spec))] = calls.as_slice() else {
            panic!("unexpected calls: {calls:?}");
        };
        assert_eq!(spec.proxy_port, Some(4311));
        assert_eq!(
            spec.data_store_identifier,
            Some(proxy_data_store_identifier(None, "server-2"))
        );
        assert_ne!(
            spec.data_store_identifier,
            Some(proxy_data_store_identifier(None, "server-1"))
        );

        tabs.set_proxy("server-2", None);
        assert!(matches!(fake.take_calls().as_slice(), [(_, Drop)]));
        tabs.ensure("a", "server-2", Some(URL.into()), sinks("a"))?;
        let calls = fake.take_calls();
        let [(_, Create(spec))] = calls.as_slice() else {
            panic!("unexpected calls: {calls:?}");
        };
        assert_eq!(spec.proxy_port, None);
        assert_eq!(spec.data_store_identifier, None);
        Ok(())
    }

    #[test]
    fn browser_proxy_route_changes_leave_other_hosts_tabs_live() -> Result<(), String> {
        let fake = FakeWebviews::new();
        let mut tabs = BrowserTabs::default();
        tabs.set_factory(Some(fake.factory()));
        let sinks = tabs.sinks();
        let route = |server_id: &str, port: u16| BrowserProxyRoute {
            port,
            server_id: server_id.into(),
        };
        tabs.set_proxy("server-1", Some(route("server-1", 4311)));
        tabs.set_proxy("server-2", Some(route("server-2", 4312)));
        tabs.ensure("a", "server-1", Some(URL.into()), sinks("a"))?;
        tabs.ensure("b", "server-2", Some(URL.into()), sinks("b"))?;
        fake.take_calls();

        // Changing one host's route recreates only that host's webview.
        tabs.set_proxy("server-2", Some(route("server-2", 9999)));
        assert_eq!(fake.live_ids(), ["a"]);
        tabs.reconcile(
            &[
                TabView {
                    browser_id: "a".into(),
                    server_id: "server-1".into(),
                    url: Some(URL.into()),
                    rect: None,
                },
                TabView {
                    browser_id: "b".into(),
                    server_id: "server-2".into(),
                    url: Some(URL.into()),
                    rect: Some(RECT),
                },
            ],
            &sinks,
        );
        assert_eq!(fake.live_ids(), ["a", "b"]);
        let calls = fake.take_calls();
        let created = calls
            .iter()
            .find_map(|(id, call)| match call {
                Create(spec) if id == "b" => Some(spec.proxy_port),
                _ => None,
            })
            .expect("b recreated");
        assert_eq!(created, Some(9999));

        // Clearing one host's route drops only its webview.
        tabs.set_proxy("server-1", None);
        assert_eq!(fake.live_ids(), ["b"]);
        tabs.set_proxy("server-2", None);
        assert!(fake.live_ids().is_empty());
        Ok(())
    }
}
