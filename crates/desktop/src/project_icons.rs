use crate::bridge::{BridgeCommand, ProjectAction, ProjectHeaders, ProjectReply};
use crate::state::{HostWorkspaceDirectory, State, displayed_host};
use base64::prelude::*;
use paseo_protocol::ProjectIconSource;
use rune::{Image, ImageCache};
use std::{
    collections::{BTreeMap, HashMap},
    sync::mpsc::{Receiver, Sender, TryRecvError},
};

pub(crate) type Response = Receiver<Result<Option<String>, String>>;

pub(crate) fn request(
    commands: Option<&Sender<BridgeCommand>>,
    id: String,
    action: ProjectAction,
) -> Response {
    let (reply, rx) = ProjectReply::channel();
    if let Some(commands) = commands {
        let _ = commands.send(BridgeCommand::ProjectAction {
            project_id: id,
            action,
            reply,
        });
    }
    rx
}

enum Entry {
    Fetching(Response),
    Decoding(Image),
    Ready(Image),
    Missing,
    /// It could not be read.
    Failed,
}

impl Entry {
    /// Whether it became an image, and whether it still waits.
    fn poll(&mut self, cache: &ImageCache) -> (bool, bool) {
        if let Self::Fetching(rx) = self {
            *self = match rx.try_recv() {
                Err(TryRecvError::Empty) => return (false, true),
                Ok(Ok(Some(data))) => match BASE64_STANDARD.decode(data) {
                    Ok(bytes) => Self::Decoding(cache.load_scaled(bytes, 16., 2.)),
                    Err(_) => Self::Missing,
                },
                // A null icon is a cache hit until the effective revision changes.
                Ok(Ok(None)) => Self::Missing,
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => Self::Failed,
            };
        }
        let Self::Decoding(image) = self else {
            return (false, false);
        };
        if !image.is_ready() {
            return (false, true);
        }
        *self = if image.error().is_none() {
            Self::Ready(image.clone())
        } else {
            Self::Missing
        };
        (true, false)
    }

    fn image(&self) -> Option<&Image> {
        match self {
            Self::Ready(image) => Some(image),
            _ => None,
        }
    }

    fn waits(&self) -> bool {
        matches!(self, Self::Fetching(_) | Self::Decoding(_))
    }
}

#[derive(Default)]
pub(crate) struct Icons {
    // Entries belong to one connected host. Keep only each project's current revision.
    host: String,
    entries: HashMap<String, (String, Entry)>,
}

impl Icons {
    pub(crate) fn update(
        &mut self,
        headers: &ProjectHeaders,
        commands: Option<&Sender<BridgeCommand>>,
    ) {
        if self.host != headers.host {
            self.entries.clear();
            self.host.clone_from(&headers.host);
        }
        self.entries.retain(|id, (revision, _)| {
            headers.revisions.get(id).and_then(|v| v.0.as_ref()) == Some(revision)
        });
        for (id, (revision, _)) in &headers.revisions {
            if let Some(revision) = revision {
                self.entries.entry(id.clone()).or_insert_with(|| {
                    (
                        revision.clone(),
                        Entry::Fetching(request(commands, id.clone(), ProjectAction::GetIcon)),
                    )
                });
            }
        }
    }

    pub(crate) fn poll(&mut self, cache: &ImageCache) -> (bool, bool) {
        let mut changed = false;
        let mut pending = false;
        for (_, entry) in self.entries.values_mut() {
            let (ready, waits) = entry.poll(cache);
            changed |= ready;
            pending |= waits;
        }
        (changed, pending)
    }

    pub(crate) fn image(&self, id: &str) -> Option<&Image> {
        self.entries.get(id)?.1.image()
    }

    /// Whether the icon is still being read, or was not asked for yet.
    fn waits(&self, id: &str) -> bool {
        self.entries.get(id).is_none_or(|(_, entry)| entry.waits())
    }
}

/// The icons of the hosts that are not displayed, by host and project.
#[derive(Default)]
pub(crate) struct HostIcons {
    hosts: HashMap<String, HashMap<String, (String, Entry)>>,
}

impl HostIcons {
    /// Reads the icons that changed. Those that could not be read are asked for again once
    /// their host was offline.
    pub(crate) fn update(
        &mut self,
        directories: &BTreeMap<String, HostWorkspaceDirectory>,
        displayed: Option<&str>,
        online: impl Fn(&str) -> bool,
        commands: Option<&Sender<BridgeCommand>>,
    ) {
        self.hosts.retain(|host, _| directories.contains_key(host));
        for (host, directory) in directories {
            if displayed == Some(host) || directory.icon_revisions.is_empty() {
                continue;
            }
            let online = online(host);
            let icons = self.hosts.entry(host.clone()).or_default();
            icons.retain(|id, (revision, entry)| {
                directory.icon_revisions.get(id) == Some(revision)
                    && (online || !matches!(entry, Entry::Failed))
            });
            if !online {
                continue;
            }
            let mut wanted = Vec::new();
            for (id, revision) in &directory.icon_revisions {
                if !icons.contains_key(id) {
                    let (reply, rx) = ProjectReply::channel();
                    icons.insert(id.clone(), (revision.clone(), Entry::Fetching(rx)));
                    wanted.push((id.clone(), reply));
                }
            }
            if let Some(commands) = commands.filter(|_| !wanted.is_empty()) {
                let _ = commands.send(BridgeCommand::HostProjectIcons {
                    server_id: host.clone(),
                    icons: wanted,
                });
            }
        }
    }

    pub(crate) fn poll(&mut self, cache: &ImageCache) -> (bool, bool) {
        let mut changed = false;
        let mut pending = false;
        for (_, entry) in self.hosts.values_mut().flat_map(HashMap::values_mut) {
            let (ready, waits) = entry.poll(cache);
            changed |= ready;
            pending |= waits;
        }
        (changed, pending)
    }

    /// What was asked for will not be answered, so it is asked for again.
    pub(crate) fn disconnected(&mut self) {
        for icons in self.hosts.values_mut() {
            icons.retain(|_, (_, entry)| !matches!(entry, Entry::Fetching(_) | Entry::Failed));
        }
    }

    fn image(&self, host: &str, id: &str) -> Option<&Image> {
        self.hosts.get(host)?.get(id)?.1.image()
    }
}

/// The icon of a project of any host. One of the displayed host keeps the image it had before
/// until its own is read.
pub(crate) fn image<'a>(state: &'a State, server_id: &str, id: &str) -> Option<&'a Image> {
    let project = &state.row_actions.project;
    let displayed = displayed_host(state);
    if server_id.is_empty() || displayed == Some(server_id) || displayed.is_none() {
        let own = project.icons.image(id);
        if own.is_some() || !project.icons.waits(id) {
            return own;
        }
    }
    project.host_icons.image(server_id, id)
}

fn upload(bytes: &[u8]) -> Result<ProjectIconSource, String> {
    if bytes.len() > 512 * 1024 {
        return Err("Project icons must be 512 KiB or smaller".into());
    }
    Ok(ProjectIconSource::Upload {
        data: BASE64_STANDARD.encode(bytes),
    })
}

pub(crate) type Picker = Receiver<Result<Option<ProjectIconSource>, String>>;

/// The bytes of the image the user picked, cut off just past the size a host accepts.
pub(crate) type ImagePicker = Receiver<Result<Option<Vec<u8>>, String>>;

fn choose(title: &str) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let selected = rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp", "ico"])
        .pick_file();
    selected
        .map(|path| {
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .and_then(|file| file.take(512 * 1024 + 1).read_to_end(&mut bytes))
                .map_err(|e| e.to_string())?;
            Ok(bytes)
        })
        .transpose()
}

pub(crate) fn pick() -> Picker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let picked =
            choose("Change icon").and_then(|bytes| bytes.map(|bytes| upload(&bytes)).transpose());
        let _ = tx.send(picked);
    });
    rx
}

pub(crate) fn pick_image(title: &'static str) -> ImagePicker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(choose(title));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_uses_raw_base64() {
        assert_eq!(
            upload(&[255, 254, 253, 0]).unwrap(),
            ProjectIconSource::Upload {
                data: "//79AA==".into()
            }
        );
        assert!(upload(&vec![0; 512 * 1024 + 1]).is_err());
    }

    #[test]
    fn only_decodable_images_replace_the_initial() {
        let images = ImageCache::new(std::sync::Arc::new(|| {}));
        for (data, ok) in [
            (
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                true,
            ),
            ("YmFk", false),
        ] {
            let mut cache = Icons::default();
            let (reply, rx) = ProjectReply::channel();
            cache
                .entries
                .insert("p".into(), ("rev".into(), Entry::Fetching(rx)));
            reply.send(Ok(Some(data.into())));
            cache.poll(&images);
            if let Entry::Decoding(image) = &cache.entries["p"].1 {
                assert_eq!(image.wait().is_ok(), ok);
                cache.poll(&images);
            }
            assert_eq!(cache.image("p").is_some(), ok);
        }
    }

    #[test]
    fn icons_of_other_hosts_are_read_together_and_again_after_a_failure() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let (tx, rx) = std::sync::mpsc::channel();
        let images = ImageCache::new(std::sync::Arc::new(|| {}));
        let mut state = State::default();
        state.active_host = Some("here".into());
        let mut directory = HostWorkspaceDirectory::default();
        for id in ["a", "b"] {
            directory.icon_revisions.insert(id.into(), "1".into());
        }
        let mut directories = BTreeMap::from([("far".to_owned(), directory)]);
        let mut icons = HostIcons::default();
        let update = |icons: &mut HostIcons, directories: &_, online| {
            icons.update(directories, Some("here"), |_| online, Some(&tx));
            let asked = rx.try_iter().next();
            asked.map(|command| match command {
                BridgeCommand::HostProjectIcons { server_id, icons } => {
                    assert_eq!(server_id, "far");
                    icons
                }
                other => panic!("{other:?}"),
            })
        };
        assert!(update(&mut icons, &directories, false).is_none());
        let mut asked = update(&mut icons, &directories, true).unwrap();
        assert_eq!(asked.len(), 2);
        assert!(update(&mut icons, &directories, true).is_none());
        let (id, failed) = asked.pop().unwrap();
        assert_eq!(id, "b");
        failed.send(Err("lost".into()));
        asked.pop().unwrap().1.send(Ok(Some(PNG.into())));
        icons.poll(&images);
        if let Entry::Decoding(image) = &icons.hosts["far"]["a"].1 {
            image.wait().unwrap();
        }
        icons.poll(&images);
        assert!(icons.image("far", "a").is_some());
        assert!(icons.image("far", "b").is_none());

        // The failed one is read again once the host was away, a changed one at once.
        assert!(update(&mut icons, &directories, true).is_none());
        assert!(update(&mut icons, &directories, false).is_none());
        let asked = update(&mut icons, &directories, true).unwrap();
        assert_eq!(asked.iter().map(|(id, _)| &**id).collect::<Vec<_>>(), ["b"]);
        let far = directories.get_mut("far").unwrap();
        far.icon_revisions.remove("b");
        state.row_actions.project.host_icons = icons;
        assert!(image(&state, "far", "a").is_some());
        assert!(image(&state, "here", "a").is_none());
        // Its host is shown now, whose own answer is still to come.
        crate::sidebar_rows::disconnect(&mut state);
        state.active_host = Some("far".into());
        assert!(image(&state, "far", "a").is_some());

        let mut icons = std::mem::take(&mut state.row_actions.project.host_icons);
        far.icon_revisions.insert("a".into(), "2".into());
        let asked = update(&mut icons, &directories, true).unwrap();
        assert_eq!(asked.iter().map(|(id, _)| &**id).collect::<Vec<_>>(), ["a"]);
        // Nobody answers once the connection is gone.
        icons.disconnected();
        assert_eq!(update(&mut icons, &directories, true).unwrap().len(), 1);
        directories.clear();
        assert!(update(&mut icons, &directories, true).is_none());
        assert!(icons.hosts.is_empty());
    }

    #[test]
    fn fetch_once_per_host_project_and_revision_with_initial_fallback() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut cache = Icons::default();
        let images = ImageCache::new(std::sync::Arc::new(|| {}));
        let mut headers = ProjectHeaders::default();
        for (host, revision, custom, data) in [
            ("a", "automatic:none:v1", false, None),
            ("a", "custom:none:1", true, None),
            ("a", "custom:none:2", true, None),
            ("b", "custom:none:2", true, None),
            ("b", "custom:3", true, Some("invalid!")),
        ] {
            headers.host = host.into();
            headers
                .revisions
                .insert("p".into(), (Some(revision.into()), custom));
            cache.update(&headers, Some(&tx));
            cache.update(&headers, Some(&tx));
            let BridgeCommand::ProjectAction {
                project_id,
                action: ProjectAction::GetIcon,
                reply,
            } = rx.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(project_id, "p");
            assert!(cache.image("p").is_none());
            reply.send(Ok(data.map(String::from)));
            assert_eq!(cache.poll(&images), (false, false));
            cache.update(&headers, Some(&tx));
            assert!(cache.image("p").is_none());
            assert!(rx.try_recv().is_err());
        }
    }
}
