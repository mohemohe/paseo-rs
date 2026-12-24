//! Markdown images are resolved lazily by the row that actually renders them.
//! A file source always belongs to the session's daemon, never the UI filesystem.
use crate::bridge::{BridgeCommand, MarkdownImageRequest, ProjectReply};
use crate::bridge_composer::{MAX_MESSAGE_IMAGE_BYTES, image_root};
use crate::file_links;
use crate::state::file_tab;
use base64::prelude::*;
use rune::{Image, ImageCache, ImageLimits};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

#[derive(Clone)]
pub(crate) struct Images(Rc<RefCell<Cache>>);

impl Default for Images {
    fn default() -> Self {
        Self::with_limits(64 * 1024 * 1024, 64)
    }
}

#[derive(Default)]
struct Cache {
    limit_bytes: usize,
    limit_images: usize,
    placeholder: Option<Image>,
    pending: HashMap<Source, Pending>,
    finished: VecDeque<Finished>,
    /// Counts rendered frames where the store tracks what is on screen, else stays 0.
    frame: u64,
    versions: HashMap<u64, u64>,
    decoder: Option<Sender<ImageJob>>,
    downloader: Option<Sender<ImageJob>>,
    local_loader: Option<Sender<ImageJob>>,
    reconnect_generation: u64,
    failed_urls: HashMap<String, HashSet<u64>>,
}

struct Finished {
    source: Source,
    image: Option<Image>,
    /// The frame that last looked it up.
    shown: u64,
}

#[derive(Eq, PartialEq, Hash)]
enum Source {
    // Keep a digest rather than a second copy of each embedded image.
    Data([u8; 32]),
    Web(String),
    File {
        server_id: String,
        cwd: String,
        path: String,
    },
    Local(String),
}

struct Pending {
    generation: u64,
    replies: HashSet<u64>,
    load: Load,
}

enum Load {
    Fetching(Receiver<Option<Vec<u8>>>),
    Decoding(Image),
}

fn load_preview(cache: &ImageCache, bytes: Vec<u8>) -> Image {
    // Browser captures can span 16,384 CSS px at 2x. Allow that long edge but
    // retain Rune's 8192² pixel and 256 MiB allocation caps for wide captures.
    let limits = ImageLimits::new().with_max_source_side(32_768);
    cache.load_scaled_with_limits(bytes, 960.0, 2.0, limits)
}

/// What the daemon reads for `source`: a relative path is one of `base`, which is `cwd` unless given.
fn file_target(source: &str, cwd: &str, base: Option<&str>) -> Option<(String, String)> {
    let mut path = file_links::file_link_path(source)?;
    // A Windows file URL spells the drive as file:///C:/...
    if source.starts_with("file:")
        && matches!(path.as_bytes(), [b'/', drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
    {
        path.remove(0);
    }
    if let Some(base) = base
        && !file_tab::is_home_relative_path(&path)
        && !file_links::is_absolute_link_path(&path)
    {
        path = file_tab::collapsed_absolute(&format!("{base}/{path}"));
    }
    let root = image_root(&path);
    let normalized = path.replace('\\', "/");
    let workspace = cwd.replace('\\', "/");
    let inside = !workspace.is_empty()
        && normalized
            .strip_prefix(workspace.trim_end_matches('/'))
            .is_some_and(|rest| rest.starts_with('/'));
    if normalized.starts_with("//") && !inside {
        return None;
    }
    let base = if inside || root.is_none() {
        image_root(cwd)?;
        cwd.to_owned()
    } else {
        root?
    };
    Some((base, path))
}

pub(crate) fn data_payload(source: &str) -> Option<&str> {
    let (header, data) = source.split_once(',')?;
    let kind = header
        .strip_prefix("data:image/")?
        .strip_suffix(";base64")?;
    (!kind.is_empty() && data.len() as u64 <= MAX_MESSAGE_IMAGE_BYTES.div_ceil(3) * 4)
        .then_some(data)
}

const MAX_WEB_BYTES: u64 = 20 * 1024 * 1024;

fn read_web_image(input: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(MAX_WEB_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_WEB_BYTES).then_some(bytes)
}

fn download(url: &str) -> Option<Vec<u8>> {
    if !file_links::is_web_link(url) {
        return None;
    }
    // Ignore curlrc and disable URL globbing so one source yields one response.
    let mut command = Command::new("curl");
    paseo_core::bounded_command::configure_background_command(&mut command);
    let mut child = command
        .args([
            "--disable",
            "--globoff",
            "--silent",
            "--fail",
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-time",
            "20",
            "--max-filesize",
        ])
        .arg(MAX_WEB_BYTES.to_string())
        .args(["--output", "-", "--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let bytes = child.stdout.take().and_then(read_web_image);
    if bytes.is_none() {
        let _ = child.kill();
    }
    child.wait().ok()?.success().then_some(())?;
    bytes
}

fn decode_data(data: &str) -> Option<Vec<u8>> {
    BASE64_STANDARD
        .decode(data)
        .ok()
        .filter(|v| v.len() as u64 <= MAX_MESSAGE_IMAGE_BYTES)
}

pub(crate) type ImageJob = (String, ProjectReply<Option<Vec<u8>>>);

// Separate queues keep slow downloads from blocking embedded images.
fn worker(wake: Option<rune::Waker>, load: fn(&str) -> Option<Vec<u8>>) -> Sender<ImageJob> {
    let (tx, rx) = mpsc::channel::<ImageJob>();
    std::thread::spawn(move || {
        for (source, reply) in rx {
            reply.send(load(&source));
            if let Some(wake) = &wake {
                wake();
            }
        }
    });
    tx
}

impl Cache {
    fn finished(&mut self, source: &Source) -> Option<Option<Image>> {
        let entry = self
            .finished
            .iter_mut()
            .find(|entry| entry.source == *source)?;
        entry.shown = self.frame;
        Some(entry.image.clone())
    }

    // Rune Kit treats unready handles as broken, and MissingImage is document-wide.
    fn placeholder(&mut self, cache: &ImageCache) -> Image {
        self.placeholder
            .get_or_insert_with(|| {
                let image = cache.rgba(64, 24, [128, 128, 128, 64].repeat(64 * 24));
                image.wait().expect("valid placeholder pixels");
                image
            })
            .clone()
    }
}

impl Images {
    pub(crate) fn with_limits(limit_bytes: usize, limit_images: usize) -> Self {
        Self(Rc::new(RefCell::new(Cache {
            limit_bytes,
            limit_images,
            ..Default::default()
        })))
    }

    /// Takes over the downloads, so that a test never reaches the network.
    #[cfg(test)]
    pub(crate) fn capture_downloads(&self) -> Receiver<ImageJob> {
        let (tx, rx) = mpsc::channel();
        self.0.borrow_mut().downloader = Some(tx);
        rx
    }

    pub(crate) fn clear(&self) {
        let mut cache = self.0.borrow_mut();
        *cache = Cache {
            limit_bytes: cache.limit_bytes,
            limit_images: cache.limit_images,
            ..Default::default()
        };
    }

    /// Keeps what the last frame showed out of eviction, for views that look their images up on
    /// every frame: they would download an evicted one again right away.
    pub(crate) fn begin_frame(&self) {
        self.0.borrow_mut().frame += 1;
    }

    /// Only deterministic scenes block on decoding before the first frame.
    pub(crate) fn preload_scene_png(&self, cache: &ImageCache, png: Vec<u8>) -> String {
        let data = BASE64_STANDARD.encode(&png);
        let key = Source::Data(Sha256::digest(data.as_bytes()).into());
        let image = load_preview(cache, png);
        image.wait().expect("valid scene PNG");
        self.0.borrow_mut().finished.push_back(Finished {
            source: key,
            image: Some(image),
            shown: 0,
        });
        format!("data:image/png;base64,{data}")
    }

    /// Rune Kit decides whether to build the glyph or the picture during render.
    /// Only rows that received a placeholder need to invalidate their Markdown memo.
    pub(crate) fn version(&self, reply: u64) -> u64 {
        self.0
            .borrow()
            .versions
            .get(&reply)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn retry_failed_web_images(&self) {
        let mut cache = self.0.borrow_mut();
        cache.reconnect_generation += 1;
        for replies in std::mem::take(&mut cache.failed_urls).into_values() {
            for reply in replies {
                *cache.versions.entry(reply).or_default() += 1;
            }
        }
    }

    pub(crate) fn resolver(
        &self,
        reply_id: u64,
        server: Option<&str>,
        cwd: &str,
        state: &crate::State,
    ) -> impl Fn(&str) -> Option<Image> + 'static {
        self.resolver_from(reply_id, server, cwd, None, state)
    }

    /// [`Self::resolver`] for a file in `cwd`, whose relative images are in its directory `base`.
    pub(crate) fn resolver_from(
        &self,
        reply_id: u64,
        server: Option<&str>,
        cwd: &str,
        base: Option<&str>,
        state: &crate::State,
    ) -> impl Fn(&str) -> Option<Image> + 'static {
        let base = base.map(str::to_owned);
        let image_cache = state.compose.image_cache.clone();
        let images = self.clone();
        let commands = state.bridge_commands.clone();
        let wake = state.compose.waker.clone();
        let server = server.map(str::to_owned);
        let cwd = cwd.to_owned();
        move |src| {
            let src = src.trim();
            let data = data_payload(src);
            let key = if let Some(data) = data {
                Source::Data(Sha256::digest(data.as_bytes()).into())
            } else if file_links::is_web_link(src) {
                if let Some(replies) = images.0.borrow_mut().failed_urls.get_mut(src) {
                    replies.insert(reply_id);
                    return None;
                }
                Source::Web(src.to_owned())
            } else {
                if src.starts_with("data:") || src.starts_with("blob:") {
                    return None;
                }
                let (cwd, path) = file_target(src, &cwd, base.as_deref())?;
                Source::File {
                    server_id: server.clone()?,
                    cwd,
                    path,
                }
            };
            let mut cache = images.0.borrow_mut();
            if let Some(finished) = cache.finished(&key) {
                return finished;
            }
            if let Some(pending) = cache.pending.get_mut(&key) {
                pending.replies.insert(reply_id);
                return Some(cache.placeholder(&image_cache));
            }
            let (reply, rx) = ProjectReply::channel();
            match &key {
                Source::Data(_) => cache
                    .decoder
                    .get_or_insert_with(|| worker(wake.clone(), decode_data))
                    .send((data?.into(), reply))
                    .ok()?,
                Source::Web(url) => cache
                    .downloader
                    .get_or_insert_with(|| worker(wake.clone(), download))
                    .send((url.clone(), reply))
                    .ok()?,
                Source::File {
                    server_id,
                    cwd,
                    path,
                } => commands
                    .as_ref()?
                    .send(BridgeCommand::FetchMarkdownImage(MarkdownImageRequest {
                        server_id: server_id.clone(),
                        cwd: cwd.clone(),
                        path: path.clone(),
                        reply,
                    }))
                    .ok()?,
                Source::Local(_) => return None,
            }
            let generation = cache.reconnect_generation;
            cache.pending.insert(
                key,
                Pending {
                    generation,
                    replies: HashSet::from([reply_id]),
                    load: Load::Fetching(rx),
                },
            );
            Some(cache.placeholder(&image_cache))
        }
    }

    /// Resolves an image from the desktop's own filesystem. Used for plugin manifest icons,
    /// which live beside the local daemon's plugin files rather than inside a workspace.
    pub(crate) fn local_resolver(
        &self,
        reply_id: u64,
        state: &crate::State,
    ) -> impl Fn(&str) -> Option<Image> + 'static {
        let image_cache = state.compose.image_cache.clone();
        let images = self.clone();
        let wake = state.compose.waker.clone();
        move |src| {
            let src = src.trim();
            if src.is_empty() {
                return None;
            }
            let key = Source::Local(src.to_owned());
            let mut cache = images.0.borrow_mut();
            if let Some(finished) = cache.finished(&key) {
                return finished;
            }
            if let Some(pending) = cache.pending.get_mut(&key) {
                pending.replies.insert(reply_id);
                return Some(cache.placeholder(&image_cache));
            }
            let (reply, rx) = ProjectReply::channel();
            cache
                .local_loader
                .get_or_insert_with(|| worker(wake.clone(), |path| std::fs::read(path).ok()))
                .send((src.to_owned(), reply))
                .ok()?;
            let generation = cache.reconnect_generation;
            cache.pending.insert(
                key,
                Pending {
                    generation,
                    replies: HashSet::from([reply_id]),
                    load: Load::Fetching(rx),
                },
            );
            Some(cache.placeholder(&image_cache))
        }
    }

    pub(crate) fn poll(&self, cache: &ImageCache) -> bool {
        let mut images = self.0.borrow_mut();
        let Cache {
            limit_bytes,
            limit_images,
            pending,
            finished,
            frame,
            versions,
            failed_urls,
            reconnect_generation,
            downloader,
            ..
        } = &mut *images;
        let mut changed = false;
        for (key, request) in pending.extract_if(|key, request| {
            if let Load::Fetching(rx) = &request.load {
                match rx.try_recv() {
                    Err(TryRecvError::Empty) => return false,
                    Err(TryRecvError::Disconnected) | Ok(None) => {}
                    Ok(Some(bytes)) => {
                        // Keep screenshots legible at timeline width on a Retina screen.
                        request.load = Load::Decoding(load_preview(cache, bytes));
                    }
                }
            }
            if let Load::Decoding(image) = &request.load {
                if !image.is_ready() {
                    return false;
                }
                if image.error().is_none() {
                    return true;
                }
            }
            // A reconnect missed this failure while the URL was still pending.
            if request.generation != *reconnect_generation
                && let Source::Web(url) = key
                && let Some(tx) = downloader.as_ref()
            {
                let (reply, rx) = ProjectReply::channel();
                if tx.send((url.clone(), reply)).is_ok() {
                    request.generation = *reconnect_generation;
                    request.load = Load::Fetching(rx);
                    return false;
                }
            }
            true
        }) {
            for &reply in &request.replies {
                *versions.entry(reply).or_default() += 1;
            }
            changed = true;
            let image = match request.load {
                Load::Decoding(image) if image.error().is_none() => Some(image),
                _ => None,
            };
            // Failed URLs survive eviction from the decoded image cache.
            if image.is_none()
                && let Source::Web(url) = key
            {
                failed_urls.insert(url, request.replies);
                continue;
            }
            finished.push_back(Finished {
                source: key,
                image,
                shown: *frame,
            });
            while finished.len() > *limit_images
                || finished
                    .iter()
                    .filter_map(|entry| entry.image.as_ref())
                    .map(Image::decoded_bytes)
                    .sum::<usize>()
                    > *limit_bytes
            {
                let Some(unused) = finished
                    .iter()
                    .position(|entry| *frame == 0 || entry.shown + 1 < *frame)
                else {
                    break;
                };
                finished.remove(unused);
            }
        }
        changed
    }
}

#[test]
fn daemon_read_targets() {
    for (src, expected_cwd, expected_path) in [
        ("file:///tmp/a.png?v=2#x", "/", "/tmp/a.png"),
        ("file:///tmp/a%3Fb.png?v=2", "/", "/tmp/a?b.png"),
        ("file:///tmp/a%20b.png", "/", "/tmp/a b.png"),
        (
            "file:///Paseo%20%28Work%29/a.png",
            "/",
            "/Paseo (Work)/a.png",
        ),
        ("file://localhost/repo/x.png", "/repo", "/repo/x.png"),
        ("/repo-other/x.png", "/", "/repo-other/x.png"),
        ("img/a%20b.png", "/repo", "img/a b.png"),
        ("file:///D:/shots/x.png", "D:/", "D:/shots/x.png"),
    ] {
        assert_eq!(
            file_target(src, "/repo", None),
            Some((expected_cwd.into(), expected_path.into()))
        );
    }
    assert!(file_target("file://foreign/x.png", "/repo", None).is_none());
    assert!(file_target("a.png", "", None).is_none());
    assert_eq!(
        file_target("/tmp/a.png", "", None),
        Some(("/".into(), "/tmp/a.png".into()))
    );
    // An image of a file in `docs` may be anywhere in the workspace, or outside of it.
    for (src, base, expected_cwd, expected_path) in [
        ("a%20b.png", "/repo/docs", "/repo", "/repo/docs/a b.png"),
        (
            "../assets/x.png",
            "/repo/docs",
            "/repo",
            "/repo/assets/x.png",
        ),
        ("../../x.png", "/repo/docs", "/", "/x.png"),
        ("/tmp/x.png", "/repo/docs", "/", "/tmp/x.png"),
        ("../x.png", "~/docs", "~", "~/x.png"),
    ] {
        assert_eq!(
            file_target(src, "/repo", Some(base)),
            Some((expected_cwd.into(), expected_path.into()))
        );
    }
}

#[test]
fn tall_screenshot_fits_retina_preview() {
    let png = rune::FramePixels {
        width: 64,
        height: 9000,
        scale: 1.0,
        rgba: vec![255; 64 * 9000 * 4].into(),
    }
    .to_png()
    .unwrap();
    let cache = ImageCache::new(std::sync::Arc::new(|| {}));
    let [width, height] = load_preview(&cache, png).wait().unwrap();
    assert!(width > 0 && width < 64);
    assert_eq!(height, 1920);
}

#[test]
fn file_requests_deduplicate_within_one_daemon_and_directory() {
    let mut state = crate::State::default();
    let (tx, rx) = mpsc::channel();
    state.bridge_commands = Some(tx);
    let images = &state.compose.markdown_images;
    let resolve = |reply, server, cwd| images.resolver(reply, Some(server), cwd, &state);
    let first = resolve(1, "a", "/one");
    for unsupported in [
        "ftp://host/image",
        "blob:test",
        "data:text/plain;base64,eA==",
    ] {
        assert!(first(unsupported).is_none());
    }
    assert!(rx.try_recv().is_err());
    assert!(first("x.png").is_some());
    assert!(resolve(2, "a", "/one")("x.png").is_some());
    assert!(resolve(3, "b", "/one")("x.png").is_some());
    assert!(resolve(4, "a", "/two")("x.png").is_some());

    let mut requests = rx.try_iter();
    for (server, cwd) in [("a", "/one"), ("b", "/one"), ("a", "/two")] {
        let Some(BridgeCommand::FetchMarkdownImage(request)) = requests.next() else {
            panic!("missing file request")
        };
        assert_eq!(request.server_id, server);
        assert_eq!(request.cwd, cwd);
        assert_eq!(request.path, "x.png");
        request.reply.send(None);
    }
    assert!(requests.next().is_none());
    assert!(images.poll(&state.compose.image_cache));
    for reply in 1..=4 {
        assert_eq!(images.version(reply), 1);
    }
    assert!(first("x.png").is_none());
    assert!(rx.try_recv().is_err(), "a failed read stays a glyph");
}

#[test]
fn failed_web_images_retry_after_reconnect() {
    let state = crate::State::default();
    let images = &state.compose.markdown_images;
    let (tx, rx) = mpsc::channel();
    images.0.borrow_mut().downloader = Some(tx);
    let resolve = images.resolver(1, None, "", &state);
    let url = "https://host/image.png";
    assert!(resolve(url).is_some());
    rx.try_recv().unwrap().1.send(None);
    assert!(images.poll(&state.compose.image_cache));
    let version = images.version(1);
    assert!(resolve(url).is_none());
    assert!(images.resolver(2, None, "", &state)(url).is_none());
    assert!(rx.try_recv().is_err());

    images.retry_failed_web_images();
    assert!(images.version(1) > version);
    assert_eq!(images.version(2), 1);
    assert!(resolve(url).is_some());
    assert_eq!(rx.try_recv().unwrap().0, url);
}

#[test]
fn pending_web_image_retries_once_after_reconnect() {
    let state = crate::State::default();
    let images = &state.compose.markdown_images;
    let (tx, rx) = mpsc::channel();
    images.0.borrow_mut().downloader = Some(tx);
    let resolve = images.resolver(1, None, "", &state);
    let url = "https://host/image.png";
    assert!(resolve(url).is_some());
    let (_, first) = rx.try_recv().unwrap();
    images.retry_failed_web_images();
    first.send(None);
    images.poll(&state.compose.image_cache);
    assert!(!images.0.borrow().failed_urls.contains_key(url));
    let (retried_url, retry) = rx.try_recv().unwrap();
    assert_eq!(retried_url, url);

    retry.send(None);
    assert!(images.poll(&state.compose.image_cache));
    assert!(images.0.borrow().failed_urls.contains_key(url));
    assert!(resolve(url).is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn web_images_use_bounded_downloads_and_cache_failures() {
    assert!(download("file:///tmp/image.png").is_none());
    assert!(read_web_image(std::io::repeat(0)).is_none());
    let state = crate::State::default();
    let images = &state.compose.markdown_images;
    let (tx, rx) = mpsc::channel();
    images.0.borrow_mut().downloader = Some(tx);
    let resolve = images.resolver(1, None, "", &state);
    let png = rune::FramePixels {
        width: 1,
        height: 1,
        scale: 1.0,
        rgba: vec![255; 4].into(),
    }
    .to_png()
    .unwrap();
    let cache = &state.compose.image_cache;
    assert!(
        load_preview(cache, read_web_image(&png[..]).unwrap())
            .wait()
            .is_ok()
    );
    for url in ["http://host/a.png", "HTTPS://host/b.png?q=1"] {
        assert!(resolve(url).is_some());
        assert!(resolve(url).is_some());
        let (source, reply) = rx.try_recv().unwrap();
        assert_eq!(source, url);
        reply.send(None);
        assert!(images.poll(cache));
        assert!(resolve(url).is_none());
        assert!(rx.try_recv().is_err());
    }
    assert_eq!(images.version(1), 2);
}

#[test]
fn plugin_images_download_once_while_they_are_shown() {
    use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree};
    let state = crate::State::default();
    let images = &state.compose.frame_images;
    let rx = images.capture_downloads();
    let url = "https://host/avatar.png";
    let tree = NeutralUiTree {
        panel_id: "panel".into(),
        instance_id: 1,
        revision: 1,
        root: NeutralNode::Element {
            component: HostComponentKind::View,
            key: None,
            props: [("src".to_owned(), serde_json::json!({ "uri": url }))].into(),
            style: Default::default(),
            accessibility_role: None,
            accessibility_label: None,
            events: Default::default(),
            children: Vec::new(),
        },
        shortcuts: Default::default(),
    };
    let palette = crate::plugin_view::PluginPalette::new(crate::theme::theme(true));
    let render = || {
        crate::plugin_view::render_panel_tree(&state, &tree, "plugin", &palette, "root");
    };
    render();
    render();
    let (source, reply) = rx.try_recv().unwrap();
    assert_eq!(source, url);
    let cache = &state.compose.image_cache;
    let png = rune::FramePixels {
        width: 1,
        height: 1,
        scale: 1.0,
        rgba: vec![255; 4].into(),
    }
    .to_png()
    .unwrap();
    reply.send(Some(png.clone()));
    while !images.poll(cache) {
        std::thread::yield_now();
    }
    render();
    assert!(rx.try_recv().is_err());
    assert!(images.resolver(0, None, "", &state)(url).is_some());

    // Over the limit, what the last frame showed stays and the rest goes.
    images.0.borrow_mut().limit_images = 1;
    images.begin_frame();
    render();
    let other = images.resolver(0, None, "", &state);
    for (name, kept) in [("https://host/b.png", 2), ("https://host/c.png", 2)] {
        images.begin_frame();
        images.begin_frame();
        render();
        assert!(other(name).is_some());
        rx.try_recv().unwrap().1.send(Some(png.clone()));
        while !images.poll(cache) {
            std::thread::yield_now();
        }
        let cache = images.0.borrow();
        assert_eq!(cache.finished.len(), kept);
        assert!(
            cache
                .finished
                .iter()
                .any(|entry| entry.source == Source::Web(url.into()))
        );
    }
}
