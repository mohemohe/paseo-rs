//! Native views of local documents over an element: a plugin's `DocumentFrame`, such as a PDF, its
//! `HtmlFrame`, and the preview of an HTML file. A view stores nothing and does not leave the
//! document. Only HTML runs its scripts, which reach nothing outside of it but the origins an
//! `HtmlFrame` names.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paseo_plugin_ui::{HtmlFrameEvent, NeutralNode, NeutralUiTree};
use rune::{El, Runtime, el, text};
use serde_json::Value;

use crate::State;
use crate::bridge::BridgeCommand;
use crate::i18n::trf;
use crate::theme::{Theme, type_scale};

/// The document of a `data:` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub scripts: bool,
}

/// Upstream `html-preview-csp.ts`: inline styles and scripts run; every request is refused, except
/// to the given origins.
fn page_policy(resources: &[String], connects: &[String]) -> String {
    // The origins come from a plugin and end up inside of an attribute.
    let list = |origins: &[String]| {
        let unsafe_char = |c: char| c.is_whitespace() || c.is_control() || ";,<>\"'&".contains(c);
        let safe = |origin: &&String| !origin.is_empty() && !origin.contains(unsafe_char);
        let origins = origins.iter().filter(safe);
        origins
            .map(|origin| format!(" {origin}"))
            .collect::<String>()
    };
    let resources = list(resources);
    let mut connects = list(connects);
    if connects.is_empty() {
        connects = " 'none'".to_owned();
    }
    format!(
        "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob:{resources}; \
         style-src 'unsafe-inline'{resources}; img-src data: blob:{resources}; \
         font-src data:{resources}; media-src data: blob:{resources}; connect-src{connects}; \
         form-action 'none'; base-uri 'none'; frame-src 'none'; object-src 'none'"
    )
}

/// Upstream `html-preview-storage.ts`: a page without an origin has no storage, and reading it
/// would end its script, so it gets one in memory.
const PAGE_STORAGE: &str = include_str!("document_frame/storage.js");

/// Upstream `html-frame/bootstrap.ts`: measures the page of an `HtmlFrame`, reports its errors and
/// gives it a `window.parent` that posts to the plugin.
const FRAME_BOOTSTRAP: &str = include_str!("document_frame/bootstrap.js");

/// What the plugin side of an `HtmlFrame` (`html_frame.js`) wants shown.
#[derive(Debug)]
pub(crate) struct HtmlFrame {
    /// Another one for every document.
    token: String,
    html: String,
    resources: Vec<String>,
    connects: Vec<String>,
}

impl HtmlFrame {
    fn read(props: &BTreeMap<String, Value>) -> Self {
        let text = |name: &str| props.get(name).and_then(Value::as_str).unwrap_or_default();
        let list = |name: &str| {
            let origins = props.get(name).and_then(Value::as_array);
            let origins = origins.into_iter().flatten().filter_map(Value::as_str);
            origins.map(str::to_owned).collect()
        };
        Self {
            token: text("token").to_owned(),
            html: text("html").to_owned(),
            resources: list("resourceSources"),
            connects: list("connectSources"),
        }
    }

    fn document(&self, scrolls: bool) -> Document {
        let head = format!(
            "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\">\
             <style>html{{-webkit-text-size-adjust:100%;overflow:{}}}</style><script>{}</script>",
            overflow(scrolls),
            FRAME_BOOTSTRAP
                .trim_end()
                .replace("__TOKEN__", &Value::from(self.token.as_str()).to_string()),
        );
        Document::page(
            &self.html,
            &page_policy(&self.resources, &self.connects),
            &head,
        )
    }
}

pub(crate) fn overflow(scrolls: bool) -> &'static str {
    if scrolls { "auto" } else { "hidden" }
}

impl Document {
    /// An HTML page. The doctype and the policy come before anything of the page, so that the
    /// policy is in the head whatever the page starts with.
    fn page(html: &str, policy: &str, head: &str) -> Self {
        let html = html.strip_prefix('\u{feff}').unwrap_or(html);
        let page = format!(
            "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"{policy}\">\
             <script>{}</script>{head}{html}",
            PAGE_STORAGE.trim_end()
        );
        Self {
            media_type: "text/html".into(),
            bytes: page.into_bytes(),
            scripts: true,
        }
    }

    fn parse(url: &str) -> Option<Self> {
        let (header, data) = url.strip_prefix("data:")?.split_once(',')?;
        Some(Self {
            media_type: media_type(header.strip_suffix(";base64")?).to_owned(),
            bytes: STANDARD.decode(data).ok()?,
            scripts: false,
        })
    }
}

fn media_type(header: &str) -> &str {
    header.split(';').next().unwrap_or_default().trim()
}

#[derive(Clone)]
pub(crate) enum Content {
    /// A `data:` URL.
    Url(Arc<str>),
    /// An HTML file.
    Page(Arc<str>),
    Frame(Arc<HtmlFrame>),
}

impl Content {
    /// Whether it is the very same one, without comparing what may be large.
    pub(crate) fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Url(a), Self::Url(b)) | (Self::Page(a), Self::Page(b)) => Arc::ptr_eq(a, b),
            (Self::Frame(a), Self::Frame(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn document(&self, scrolls: bool) -> Option<Document> {
        match self {
            Self::Url(url) => Document::parse(url),
            Self::Page(html) => Some(Document::page(html, &page_policy(&[], &[]), "")),
            Self::Frame(frame) => Some(frame.document(scrolls)),
        }
    }

    /// Whether the page talks to its owner.
    pub(crate) fn talks(&self) -> bool {
        matches!(self, Self::Frame(_))
    }
}

/// What a frame belongs to, which decides how long its view lives.
enum Owner {
    Plugin {
        plugin_id: String,
        instance_id: u64,
        revision: u64,
    },
    /// The id of a file's tab.
    File(String),
    /// An `HtmlFrame`, which calls itself `frame`.
    Frame {
        plugin_id: String,
        instance_id: u64,
        frame: String,
    },
}

/// What one frame was last drawn with.
struct Source {
    owner: Owner,
    content: Content,
    /// Whether the page of an `HtmlFrame` scrolls. The other documents always do.
    scrolls: bool,
}

/// The document frames of a window, by the key of their element.
#[derive(Default)]
pub(crate) struct DocumentFrames(RefCell<BTreeMap<String, Source>>);

/// Where a frame is on screen, unless it is hidden.
pub(crate) struct Frame {
    pub(crate) id: String,
    pub(crate) content: Content,
    pub(crate) scrolls: bool,
    /// What shows of it.
    pub(crate) rect: Option<[f32; 4]>,
    /// Where all of it is, from there: a list it scrolls in may cut it off.
    pub(crate) whole: [f32; 4],
}

impl Frame {
    /// Where to load a page nobody sees yet, such as one that has to report its height first.
    pub(crate) fn loads_hidden(&self) -> Option<[f32; 4]> {
        let [_, _, width, height] = self.whole;
        (self.content.talks() && width > 0.).then_some([0., 0., width, height])
    }
}

impl DocumentFrames {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    /// A document may be large, so it is copied only when it is another one.
    fn show(&self, id: &str, tree: &NeutralUiTree, plugin_id: &str, url: &str) {
        let mut sources = self.0.borrow_mut();
        if let Some(Source { owner, content, .. }) = sources.get_mut(id) {
            if let Owner::Plugin { revision, .. } = owner
                && *revision != tree.revision
            {
                *revision = tree.revision;
                if !matches!(content, Content::Url(shown) if **shown == *url) {
                    *content = Content::Url(url.into());
                }
            }
            return;
        }
        let owner = Owner::Plugin {
            plugin_id: plugin_id.to_owned(),
            instance_id: tree.instance_id,
            revision: tree.revision,
        };
        let content = Content::Url(url.into());
        sources.insert(id.to_owned(), Source::new(owner, content));
    }

    fn show_page(&self, id: &str, tab_id: String, html: &str) {
        let mut sources = self.0.borrow_mut();
        if let Some(Content::Page(shown)) = sources.get(id).map(|source| &source.content)
            && **shown == *html
        {
            return;
        }
        let owner = Owner::File(tab_id);
        let content = Content::Page(html.into());
        sources.insert(id.to_owned(), Source::new(owner, content));
    }

    fn show_frame(&self, id: &str, owner: Owner, props: &BTreeMap<String, Value>) {
        let mut sources = self.0.borrow_mut();
        let scrolls = props.get("scroll") != Some(&Value::Bool(false));
        if let Some(source) = sources.get_mut(id)
            && let Content::Frame(shown) = &source.content
            && props.get("token").and_then(Value::as_str) == Some(&shown.token)
        {
            source.scrolls = scrolls;
            return;
        }
        let content = Content::Frame(Arc::new(HtmlFrame::read(props)));
        let mut source = Source::new(owner, content);
        source.scrolls = scrolls;
        sources.insert(id.to_owned(), source);
    }
}

impl Source {
    fn new(owner: Owner, content: Content) -> Self {
        Self {
            owner,
            content,
            scrolls: true,
        }
    }
}

/// The element the native view covers, or why there is none.
pub(crate) fn element(
    state: Option<&State>,
    tree: &NeutralUiTree,
    plugin_id: &str,
    node_path: &str,
    url: &str,
    t: &Theme,
) -> El {
    let id = format!(
        "document-frame:{plugin_id}:{}:{node_path}",
        tree.instance_id
    );
    let Some(state) = state else {
        return el().key(id);
    };
    if state.browser_webview_available {
        state.document_frames.show(&id, tree, plugin_id, url);
        return el().key(id);
    }
    let header = url
        .strip_prefix("data:")
        .and_then(|url| url.split_once(','));
    let media_type = header.map_or("", |(header, _)| media_type(header));
    let kind = media_type.rsplit('/').next().unwrap_or_default();
    unavailable(state, id, &kind.to_uppercase(), t)
}

fn unavailable(state: &State, id: String, kind: &str, t: &Theme) -> El {
    let message = trf(
        state.settings.lang(),
        "{0} ファイルはこのデバイスでは表示できません",
        &[kind],
    );
    el().key(id).center().padding(16.).child(
        text(message)
            .font(type_scale::base())
            .color(t.foreground_muted)
            .wrap(),
    )
}

/// The element the page of an `HtmlFrame` covers, or why there is none.
pub(crate) fn html_frame(
    state: Option<&State>,
    tree: &NeutralUiTree,
    plugin_id: &str,
    props: &BTreeMap<String, Value>,
    t: &Theme,
) -> El {
    let frame = props.get("frame").and_then(Value::as_str);
    let frame = frame.unwrap_or_default().to_owned();
    let id = frame_id(plugin_id, &frame);
    let Some(state) = state else {
        return el().key(id);
    };
    if !state.browser_webview_available {
        return unavailable(state, id, "HTML", t);
    }
    let owner = Owner::Frame {
        plugin_id: plugin_id.to_owned(),
        instance_id: tree.instance_id,
        frame,
    };
    state.document_frames.show_frame(&id, owner, props);
    el().key(id)
}

/// The ID a frame gives itself is random, so it needs no mounted component beside it.
fn frame_id(plugin_id: &str, frame: &str) -> String {
    format!("html-frame:{plugin_id}:{frame}")
}

impl State {
    /// Hands what became of the page of the frame `id` to its plugin.
    pub(crate) fn html_frame_event(&self, id: &str, event: HtmlFrameEvent) {
        let sources = self.document_frames.0.borrow();
        if let Some(source) = sources.get(id) {
            self.send_frame_event(&source.owner, event);
        }
    }

    fn send_frame_event(&self, owner: &Owner, event: HtmlFrameEvent) {
        if let Owner::Frame {
            plugin_id, frame, ..
        } = owner
            && let Some(commands) = &self.bridge_commands
        {
            let _ = commands.send(BridgeCommand::PluginHtmlFrame {
                plugin_id: plugin_id.clone(),
                frame: frame.clone(),
                event,
            });
        }
    }

    /// Hands a message of a plugin to the page of its frame.
    pub(crate) fn post_to_html_frame(&self, plugin_id: &str, frame: &str, text: &str) {
        let script = format!(
            "window.__paseoHtmlFrameReceive&&window.__paseoHtmlFrameReceive({});",
            Value::from(text)
        );
        let id = frame_id(plugin_id, frame);
        self.browser_tabs.borrow().run_in_document(&id, &script);
    }
}

/// The element the native view of an HTML file covers.
pub(crate) fn page(state: &State, tab_id: String, html: &str) -> El {
    let id = format!("html-preview:{tab_id}");
    state.document_frames.show_page(&id, tab_id, html);
    el().key(id)
}

/// Whether a tab still shows what the frame was last drawn with, on screen or not.
fn shown(state: &State, Source { owner, content, .. }: &Source) -> bool {
    let (plugin_id, instance_id) = match owner {
        Owner::File(tab_id) => return state.renders_page(tab_id),
        Owner::Plugin {
            plugin_id,
            instance_id,
            ..
        }
        | Owner::Frame {
            plugin_id,
            instance_id,
            ..
        } => (plugin_id, *instance_id),
    };
    let runtimes = state.plugin_runtime_snapshots.iter();
    let own = runtimes.filter(|runtime| runtime.plugin_id == *plugin_id);
    let files = own
        .flat_map(|runtime| runtime.file_panels.trees.values().flatten())
        .map(|tree| &**tree);
    let panels = state.plugin_surfaces.iter();
    let panels = panels.filter(|panel| panel.plugin_id == *plugin_id);
    files
        .chain(panels.filter_map(|panel| panel.tree.as_ref()))
        .find(|tree| tree.instance_id == instance_id)
        .is_some_and(|tree| match (owner, content) {
            (Owner::Frame { frame, .. }, Content::Frame(page)) => {
                holds_frame(&tree.root, frame, &page.token)
            }
            (Owner::Plugin { revision, .. }, _) => tree.revision == *revision,
            _ => false,
        })
}

/// Whether the frame is there with the document of `token`.
fn holds_frame(node: &NeutralNode, frame: &str, token: &str) -> bool {
    let NeutralNode::Element {
        component,
        props,
        children,
        ..
    } = node
    else {
        return false;
    };
    *component == paseo_plugin_ui::HostComponentKind::HtmlFrame
        && props.get("frame").and_then(Value::as_str) == Some(frame)
        && props.get("token").and_then(Value::as_str) == Some(token)
        || children
            .iter()
            .any(|child| holds_frame(child, frame, token))
}

/// The frames whose views live on. A hidden tab keeps its view, and with it the place the user
/// scrolled to, until its panel draws something else.
pub(crate) fn frames(rt: &Runtime<State>) -> Vec<Frame> {
    let state = &rt.state;
    let mut sources = state.document_frames.0.borrow_mut();
    if sources.is_empty() {
        return Vec::new();
    }
    let mut rects = BTreeMap::new();
    let elements = rt.elements();
    let root = elements.first().map_or("", |root| root.path.as_str());
    // A popover's own frames show, unless something else covers the popover.
    let overlay = elements.iter().rev().find(|el| {
        let child = el.path.strip_prefix(root);
        !el.exiting && child.is_some_and(|path| path.rfind('/') == Some(0))
    });
    let overlay = overlay
        .filter(|el| el.key.as_deref() != Some("paseo-root"))
        .map(|el| format!("{}/", el.path));
    let obscured = state.browser_webviews_obscured();
    for el in elements {
        if !el.exiting
            && let Some(key) = el.key
            && sources.contains_key(&key)
        {
            let over = overlay.as_ref().is_some_and(|top| el.path.starts_with(top));
            let covered = obscured && !(over && state.browser_window_visible);
            rects.insert(key, (el.visible, el.rect, covered));
        }
    }
    sources.retain(|id, source| {
        let lives = rects.contains_key(id) || shown(state, source);
        if !lives {
            state.send_frame_event(&source.owner, HtmlFrameEvent::Unloaded);
        }
        lives
    });
    let frames = sources.iter().map(|(id, source)| {
        let (rect, whole, covered) = rects.get(id).copied().unwrap_or_default();
        let visible = !covered && rect[2] > 0. && rect[3] > 0.;
        Frame {
            id: id.clone(),
            content: source.content.clone(),
            scrolls: source.scrolls,
            rect: visible.then_some(rect),
            whole: [whole[0] - rect[0], whole[1] - rect[1], whole[2], whole[3]],
        }
    });
    frames.collect()
}
