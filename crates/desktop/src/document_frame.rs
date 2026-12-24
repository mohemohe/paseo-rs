//! Native views of local documents over an element: a plugin's `DocumentFrame`, such as a PDF,
//! and the preview of an HTML file. A view stores nothing and does not leave the document. Only an
//! HTML file runs its scripts, which cannot reach anything outside of it.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paseo_plugin_ui::NeutralUiTree;
use rune::{El, Runtime, el, text};

use crate::State;
use crate::i18n::trf;
use crate::theme::{Theme, type_scale};

/// The document of a `data:` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub scripts: bool,
}

/// Upstream `html-preview-csp.ts`: inline styles and scripts run; every request is refused.
const PAGE_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob:; \
    style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; \
    connect-src 'none'; form-action 'none'; base-uri 'none'; frame-src 'none'; object-src 'none'";

/// Upstream `html-preview-storage.ts`: a page without an origin has no storage, and reading it
/// would end its script, so it gets one in memory.
const PAGE_STORAGE: &str = include_str!("document_frame/storage.js");

impl Document {
    /// An HTML file. The doctype and the policy come before anything of the file, so that the
    /// policy is in the head whatever the file starts with.
    fn page(html: &str) -> Self {
        let html = html.strip_prefix('\u{feff}').unwrap_or(html);
        let page = format!(
            "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"{PAGE_POLICY}\">\
             <script>{}</script>{html}",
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
}

impl Content {
    /// Whether it is the very same one, without comparing what may be large.
    pub(crate) fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Url(a), Self::Url(b)) | (Self::Page(a), Self::Page(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn document(&self) -> Option<Document> {
        match self {
            Self::Url(url) => Document::parse(url),
            Self::Page(html) => Some(Document::page(html)),
        }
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
}

/// What one frame was last drawn with.
struct Source {
    owner: Owner,
    content: Content,
}

/// The document frames of a window, by the key of their element.
#[derive(Default)]
pub(crate) struct DocumentFrames(RefCell<BTreeMap<String, Source>>);

/// Where a frame is on screen, unless it is hidden.
pub(crate) struct Frame {
    pub(crate) id: String,
    pub(crate) content: Content,
    pub(crate) rect: Option<[f32; 4]>,
}

impl DocumentFrames {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    /// A document may be large, so it is copied only when it is another one.
    fn show(&self, id: &str, tree: &NeutralUiTree, plugin_id: &str, url: &str) {
        let mut sources = self.0.borrow_mut();
        if let Some(Source { owner, content }) = sources.get_mut(id) {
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
        sources.insert(id.to_owned(), Source { owner, content });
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
        sources.insert(id.to_owned(), Source { owner, content });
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
    let message = trf(
        state.settings.lang(),
        "{0} ファイルはこのデバイスでは表示できません",
        &[&kind.to_uppercase()],
    );
    el().key(id).center().padding(16.).child(
        text(message)
            .font(type_scale::base())
            .color(t.foreground_muted)
            .wrap(),
    )
}

/// The element the native view of an HTML file covers.
pub(crate) fn page(state: &State, tab_id: String, html: &str) -> El {
    let id = format!("html-preview:{tab_id}");
    state.document_frames.show_page(&id, tab_id, html);
    el().key(id)
}

/// Whether a tab still shows what the frame was last drawn with, on screen or not.
fn shown(state: &State, owner: &Owner) -> bool {
    let (plugin_id, instance_id, revision) = match owner {
        Owner::Plugin {
            plugin_id,
            instance_id,
            revision,
        } => (plugin_id, *instance_id, *revision),
        Owner::File(tab_id) => return state.renders_page(tab_id),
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
        .is_some_and(|tree| tree.revision == revision)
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
    for el in rt.elements() {
        if !el.exiting
            && let Some(key) = el.key
            && sources.contains_key(&key)
        {
            rects.insert(key, el.visible);
        }
    }
    sources.retain(|id, source| rects.contains_key(id) || shown(state, &source.owner));
    let obscured = state.browser_webviews_obscured();
    let frames = sources.iter().map(|(id, source)| Frame {
        id: id.clone(),
        content: source.content.clone(),
        rect: rects
            .get(id)
            .copied()
            .filter(|[_, _, w, h]| !obscured && *w > 0. && *h > 0.),
    });
    frames.collect()
}
