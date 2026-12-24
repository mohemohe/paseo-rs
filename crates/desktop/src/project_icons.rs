use crate::bridge::{BridgeCommand, ProjectAction, ProjectHeaders, ProjectReply};
use base64::prelude::*;
use paseo_protocol::ProjectIconSource;
use rune::{Image, ImageCache};
use std::{
    collections::HashMap,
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
            if let Entry::Fetching(rx) = entry {
                match rx.try_recv() {
                    Err(TryRecvError::Empty) => {
                        pending = true;
                        continue;
                    }
                    Ok(Ok(Some(data))) => {
                        *entry = match BASE64_STANDARD.decode(data) {
                            Ok(bytes) => Entry::Decoding(cache.load_scaled(bytes, 16., 2.)),
                            Err(_) => Entry::Missing,
                        }
                    }
                    // A null icon is a cache hit until the effective revision changes.
                    Ok(Ok(None)) => *entry = Entry::Missing,
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => *entry = Entry::Missing,
                }
            }
            if let Entry::Decoding(image) = entry {
                if image.is_ready() {
                    *entry = if image.error().is_none() {
                        Entry::Ready(image.clone())
                    } else {
                        Entry::Missing
                    };
                    changed = true;
                } else {
                    pending = true;
                }
            }
        }
        (changed, pending)
    }

    pub(crate) fn image(&self, id: &str) -> Option<&Image> {
        match &self.entries.get(id)?.1 {
            Entry::Ready(image) => Some(image),
            _ => None,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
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

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
pub(crate) fn pick() -> Picker {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let picked =
            choose("Change icon").and_then(|bytes| bytes.map(|bytes| upload(&bytes)).transpose());
        let _ = tx.send(picked);
    });
    rx
}

#[cfg(target_os = "macos")]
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
