//! `DocumentFrame`: a plugin shows a local document, such as a PDF, in a native view over its
//! element. The view runs no script, stores nothing and does not leave the document.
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
}

impl Document {
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (header, data) = url.strip_prefix("data:")?.split_once(',')?;
        Some(Self {
            media_type: media_type(header.strip_suffix(";base64")?).to_owned(),
            bytes: STANDARD.decode(data).ok()?,
        })
    }
}

fn media_type(header: &str) -> &str {
    header.split(';').next().unwrap_or_default().trim()
}

/// What one frame was last drawn with.
struct Source {
    plugin_id: String,
    instance_id: u64,
    revision: u64,
    url: Arc<str>,
}

/// The document frames of a window, by the key of their element.
#[derive(Default)]
pub(crate) struct DocumentFrames(RefCell<BTreeMap<String, Source>>);

/// Where a frame is on screen, unless it is hidden.
pub(crate) struct Frame {
    pub(crate) id: String,
    pub(crate) url: Arc<str>,
    pub(crate) rect: Option<[f32; 4]>,
}

impl DocumentFrames {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    /// A document may be large, so it is copied only when it is another one.
    fn show(&self, id: &str, tree: &NeutralUiTree, plugin_id: &str, url: &str) {
        let mut sources = self.0.borrow_mut();
        if let Some(source) = sources.get_mut(id) {
            if source.revision != tree.revision {
                source.revision = tree.revision;
                if *source.url != *url {
                    source.url = url.into();
                }
            }
            return;
        }
        let source = Source {
            plugin_id: plugin_id.to_owned(),
            instance_id: tree.instance_id,
            revision: tree.revision,
            url: url.into(),
        };
        sources.insert(id.to_owned(), source);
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

/// The revision of the tree an instance shows in a tab, on screen or not.
fn shown_revision(state: &State, source: &Source) -> Option<u64> {
    let runtimes = state.plugin_runtime_snapshots.iter();
    let own = runtimes.filter(|runtime| runtime.plugin_id == source.plugin_id);
    let files = own
        .flat_map(|runtime| runtime.file_panels.trees.values().flatten())
        .map(|tree| &**tree);
    let panels = state.plugin_surfaces.iter();
    let panels = panels.filter(|panel| panel.plugin_id == source.plugin_id);
    files
        .chain(panels.filter_map(|panel| panel.tree.as_ref()))
        .find(|tree| tree.instance_id == source.instance_id)
        .map(|tree| tree.revision)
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
    sources.retain(|id, source| {
        rects.contains_key(id) || shown_revision(state, source) == Some(source.revision)
    });
    let obscured = state.browser_webviews_obscured();
    let frames = sources.iter().map(|(id, source)| Frame {
        id: id.clone(),
        url: source.url.clone(),
        rect: rects
            .get(id)
            .copied()
            .filter(|[_, _, w, h]| !obscured && *w > 0. && *h > 0.),
    });
    frames.collect()
}
