//! Claude tool-result images, following providers/provider-image-output.ts.
use serde_json::Value;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(crate) const MAX_BYTES: usize = 128 * 1024 * 1024;
const OMITTED: &str =
    "Image output was omitted because it was not available as a file path or URL.";

/// Bound to a daemon, never to the child process's environment. The daemon
/// supplies its existing SHA-256 implementation and native user ID.
#[derive(Clone)]
pub struct ProviderImageStore {
    directory: PathBuf,
    #[cfg(unix)]
    uid: u32,
    sha256_hex: fn(&mut dyn Read) -> io::Result<String>,
}

impl ProviderImageStore {
    pub fn new(home: &Path, uid: u32, sha256_hex: fn(&mut dyn Read) -> io::Result<String>) -> Self {
        #[cfg(not(unix))]
        let _ = uid;
        Self {
            directory: home.join("paseo-attachments"),
            #[cfg(unix)]
            uid,
            sha256_hex,
        }
    }

    fn materialize(&self, image: Image<'_>) -> io::Result<PathBuf> {
        let (mut bytes, mime) = decoder(image, MAX_BYTES)?;
        let hash = (self.sha256_hex)(&mut bytes.clone())?;
        let dir = std::path::absolute(&self.directory)?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != self.uid || meta.mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let path = dir.join(format!("{hash}.{}", extension(mime)));
        if path.try_exists()? {
            return Ok(path);
        }

        // Publish only complete files, including when concurrent turns
        // return the same screenshot.
        let staging = dir.join(format!(".pending-{}", uuid::Uuid::new_v4()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&staging)?;
        let result = (|| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            io::copy(&mut bytes, &mut file)?;
            drop(file);
            fs::rename(&staging, &path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(staging);
            return Err(error);
        }
        Ok(path)
    }
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "bin",
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Image<'a> {
    data: &'a str,
    mime: Option<&'a str>,
}

impl<'a> Image<'a> {
    pub(crate) fn new(data: &'a str, mime: Option<&'a str>) -> Self {
        Self {
            data: data.trim(),
            mime,
        }
    }

    pub(crate) fn from_block(block: &'a Value) -> Option<Self> {
        if block["type"] != "image" {
            return None;
        }
        // Claude normally wraps MCP images in an Anthropic source block.
        let source = &block["source"];
        let (data, mime) = if source["type"] == "base64" {
            (&source["data"], &source["media_type"])
        } else {
            (&block["data"], &block["mimeType"])
        };
        Some(Self {
            data: data.as_str()?.trim(),
            mime: mime.as_str(),
        })
    }

    pub(crate) fn data(&self) -> &'a str {
        self.data
    }

    pub(crate) fn markdown(self, store: Option<&ProviderImageStore>) -> Option<String> {
        if self.data.is_empty() {
            return None;
        }
        let render = || {
            store?
                .materialize(self)
                .ok()
                .and_then(|path| file_markdown(&path))
        };
        // Live translation runs inside the session actor. Let Tokio replace
        // its worker while hashing and writing. Transcript replay is blocking.
        let result = if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            tokio::task::block_in_place(render)
        } else {
            render()
        };
        Some(result.unwrap_or_else(|| OMITTED.into()))
    }
}

/// Join text just as Claude's coerceToolResultContentToString does. Preserve
/// the position of every image, even for an image-only tool result.
pub(crate) fn split(content: &Value) -> Option<(String, Vec<Image<'_>>)> {
    let blocks = content.as_array()?;
    let images: Vec<_> = blocks.iter().filter_map(Image::from_block).collect();
    if images.is_empty() {
        return None;
    }
    let mut text = String::new();
    for block in blocks {
        if Image::from_block(block).is_some() {
            text.push_str("[image]");
        } else if let Some(part) = block["text"].as_str() {
            text.push_str(part);
        }
    }
    Some((text, images))
}

/// Hash first and decode again only for new files. Neither pass needs a
/// second full-size copy of the provider payload.
fn decoder(image: Image<'_>, limit: usize) -> io::Result<(impl Read + Clone + '_, &str)> {
    let max_chars = limit.div_ceil(3) * 4;
    let mut data = image.data;
    let mut mime = image
        .mime
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("image/png");
    if data.len() > max_chars + 256 {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    if data.starts_with("data:")
        && let Some(separator) = data.find(";base64,").filter(|&pos| pos < 256)
    {
        mime = &data[5..separator];
        data = &data[separator + 8..];
    }
    if data.len() > max_chars {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut buffer = 0u32;
    let mut bits = 0;
    // Buffer.from(data, "base64") accepts both alphabets and line breaks.
    let bytes = data
        .bytes()
        .take_while(|&b| b != b'=')
        .filter_map(move |byte| {
            let digit = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return None,
            };
            buffer = (buffer << 6) | u32::from(digit);
            bits += 6;
            if bits < 8 {
                return None;
            }
            bits -= 8;
            Some((buffer >> bits) as u8)
        });
    Ok((
        DecodedImage {
            bytes,
            remaining: limit,
        },
        mime,
    ))
}

#[derive(Clone)]
struct DecodedImage<I> {
    bytes: I,
    remaining: usize,
}

impl<I: Iterator<Item = u8>> Read for DecodedImage<I> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut count = 0;
        for (slot, byte) in out.iter_mut().zip(&mut self.bytes) {
            *slot = byte;
            count += 1;
        }
        // The last base64 quartet may exceed the decoded limit.
        self.remaining = self
            .remaining
            .checked_sub(count)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(count)
    }
}

pub(crate) fn file_markdown(path: &Path) -> Option<String> {
    Some(format!("\n\n![Image]({})\n\n", file_url(path)?))
}

pub(crate) fn file_url(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    #[cfg(windows)]
    let normalized = path.replace('\\', "/");
    #[cfg(windows)]
    let path = normalized.as_str();
    let mut url = String::from("file://");
    #[cfg(windows)]
    let path = if let Some(unc) = path.strip_prefix("//") {
        unc
    } else {
        url.push('/');
        url.push_str(&path[..2]);
        &path[2..]
    };
    // Encode both parentheses so Markdown cannot interpret them as delimiters.
    for byte in path.bytes() {
        match byte {
            b'/' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' => url.push(byte as char),
            _ if byte.is_ascii_alphanumeric() => url.push(byte as char),
            _ => write!(url, "%{byte:02X}").unwrap(),
        }
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(image: Image<'_>, limit: usize) -> io::Result<(Vec<u8>, &str)> {
        let (mut reader, mime) = decoder(image, limit)?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok((bytes, mime))
    }

    #[test]
    fn image_extensions_and_data_uri_override() {
        for (mime, ext) in [
            ("image/jpeg", "jpg"),
            ("image/png", "png"),
            ("image/webp", "webp"),
            ("image/gif", "gif"),
            ("image/bmp", "bmp"),
            ("image/tiff", "tiff"),
            ("image/svg+xml", "bin"),
        ] {
            assert_eq!(extension(mime), ext);
        }
        let image = Image {
            data: "data:image/gif;base64,-_\n8=",
            mime: Some("image/png"),
        };
        assert_eq!(decode(image, 4).unwrap(), (vec![251, 255], "image/gif"));
    }

    #[test]
    fn admission_bounds_encoded_and_decoded_sizes() {
        assert_eq!(MAX_BYTES, 134_217_728);
        let image = Image {
            data: "YWI=",
            mime: None,
        };
        assert_eq!(decode(image, 2).unwrap(), (b"ab".to_vec(), "image/png"));
        for data in ["YWJj", "YWI= ", &"x".repeat(261)] {
            assert_eq!(
                decode(Image { data, mime: None }, 2).unwrap_err().kind(),
                io::ErrorKind::FileTooLarge
            );
        }
    }

    #[test]
    fn file_url_encodes_segments_and_escapes_markdown() {
        #[cfg(not(windows))]
        let path = Path::new("/tmp/猫 #1%+Paseo (Work)/test.png");
        #[cfg(windows)]
        let path = Path::new(r"C:\tmp\猫 #1%+Paseo (Work)\test.png");
        let drive = if cfg!(windows) { "C:/" } else { "" };
        assert_eq!(
            file_markdown(path).unwrap(),
            format!(
                "\n\n![Image](file:///{drive}tmp/%E7%8C%AB%20%231%25%2BPaseo%20%28Work%29/test.png)\n\n"
            )
        );
    }

    #[test]
    fn unavailable_directory_yields_omission_prose() {
        let home = tempfile::tempdir().unwrap();
        let store = ProviderImageStore::new(home.path(), 0, |_| Ok("unused".into()));
        fs::write(&store.directory, b"occupied").unwrap();
        let image = Image {
            data: "YWI=",
            mime: None,
        };
        assert_eq!(
            image.markdown(Some(&store)).unwrap(),
            "Image output was omitted because it was not available as a file path or URL."
        );
    }
}
