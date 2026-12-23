//! The release update feed published on GitHub Pages.
//!
//! `scripts/generate-pages.py` writes `update.json` from the latest published GitHub
//! release; the desktop reads it over HTTPS and tells the user in the sidebar when that
//! release is newer than this build. A signed macOS app and an unpacked Linux or Windows
//! archive download and install the release themselves (`install`); other builds open the
//! release page in the system browser. Network work runs on background threads (`flow`),
//! never on the Rune UI thread.

pub(crate) mod flow;
mod folder;
mod install;
pub(crate) mod pacing;

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use install::Installation;

/// The releases page the indicator falls back to when the feed has no release URL.
pub(crate) const RELEASES_URL: &str = "https://github.com/mohemohe/paseo-rs/releases";
/// Where the files of a release are downloaded from.
const DOWNLOADS_URL: &str = "https://github.com/mohemohe/paseo-rs/releases/download/";
const FEED_HOST: &str = "mohemohe.github.io";
const FEED_PATH: &str = "/paseo-rs/update.json";
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// How often a running app looks whether it is time to ask GitHub Pages for a newer release.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// A published release newer than the running build.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AvailableUpdate {
    /// The dotted version, without a leading `v`.
    pub version: String,
    /// The release page to open.
    pub url: String,
    /// The app to replace and what replaces it, if this build can update itself.
    pub install: Option<(Installation, Download)>,
    /// Set while the release is meant to reach the apps gradually.
    pub rollout: Option<pacing::Rollout>,
}

/// A file of a release.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct Download {
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(serde::Deserialize)]
struct Asset {
    name: String,
    #[serde(flatten)]
    download: Download,
}

#[derive(serde::Deserialize)]
struct Feed {
    #[serde(default)]
    assets: Vec<Asset>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default, rename = "publishedAt")]
    published_at: serde_json::Value,
    #[serde(default, rename = "rolloutHours")]
    rollout_hours: serde_json::Value,
}

/// Fetches the feed and returns the newer release, or `None` when this build is current.
/// Errors are reported only to the caller: a failed check must not disturb the UI.
pub(crate) fn check() -> Result<Option<AvailableUpdate>, String> {
    let response = request_feed()?;
    parse_feed(&response, env!("CARGO_PKG_VERSION"), Installation::detect)
}

/// How the name of the release file for this build ends. Running the Intel app on Apple
/// silicon keeps it Intel.
fn asset_suffix() -> String {
    let arch = std::env::consts::ARCH;
    match std::env::consts::OS {
        "macos" if arch == "aarch64" => "-macos-arm64.dmg".to_owned(),
        "macos" => format!("-macos-{arch}.dmg"),
        "windows" => format!("-windows-{arch}.zip"),
        os => format!("-{os}-{arch}.tar.gz"),
    }
}

fn installable(assets: Vec<Asset>) -> Option<Download> {
    let suffix = asset_suffix();
    assets
        .into_iter()
        .find(|asset| asset.name.ends_with(&suffix))
        .map(|asset| asset.download)
        .filter(|download| {
            download.url.starts_with(DOWNLOADS_URL)
                && download.sha256.len() == 64
                && download.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn parse_feed(
    bytes: &[u8],
    current: &str,
    installation: impl FnOnce() -> Option<Installation>,
) -> Result<Option<AvailableUpdate>, String> {
    let feed: Feed =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid update feed: {error}"))?;
    let raw_version = feed
        .version
        .as_deref()
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .ok_or_else(|| "update feed has no version".to_owned())?;
    let latest = raw_version.strip_prefix('v').unwrap_or(raw_version);
    let latest = semver::Version::parse(latest)
        .map_err(|error| format!("invalid update version: {error}"))?;
    let Ok(current) = semver::Version::parse(current) else {
        return Ok(None);
    };
    if latest <= current {
        return Ok(None);
    }
    let url = feed
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| url.starts_with("https://"))
        .map(str::to_owned)
        .or_else(|| {
            feed.tag
                .as_deref()
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(|tag| format!("{RELEASES_URL}/tag/{tag}"))
        })
        .unwrap_or_else(|| RELEASES_URL.to_owned());
    let hours = feed.rollout_hours.as_f64().filter(|hours| *hours > 0.);
    let rollout = hours.map(|hours| pacing::Rollout {
        hours,
        published: feed
            .published_at
            .as_str()
            .and_then(crate::sidebar_model::iso_millis),
    });
    Ok(Some(AvailableUpdate {
        rollout,
        version: latest.to_string(),
        url,
        install: installable(feed.assets).and_then(|download| Some((installation()?, download))),
    }))
}

fn request_feed() -> Result<Vec<u8>, String> {
    let config = paseo_core::tls::client_config()
        .map_err(|error| format!("could not initialize TLS for the update feed: {error}"))?;
    let name = paseo_core::tls::server_name(FEED_HOST)
        .map_err(|error| format!("invalid update host: {error}"))?;
    let connection = rustls::ClientConnection::new(config, name)
        .map_err(|error| format!("could not start the update connection: {error}"))?;
    let socket = connect_feed()?;
    // A stalled read or write must not hold the background thread forever. Name
    // resolution stays with the OS resolver.
    socket.set_read_timeout(Some(IO_TIMEOUT)).ok();
    socket.set_write_timeout(Some(IO_TIMEOUT)).ok();
    let mut stream = rustls::StreamOwned::new(connection, socket);
    let request = format!(
        "GET {FEED_PATH} HTTP/1.1\r\n\
         Host: {FEED_HOST}\r\n\
         Accept: application/json\r\n\
         Accept-Encoding: identity\r\n\
         User-Agent: paseo-rs/{}\r\n\
         Connection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("could not write the update request: {error}"))?;
    stream
        .flush()
        .map_err(|error| format!("could not send the update request: {error}"))?;
    read_http_body(&mut stream)
}

fn connect_feed() -> Result<TcpStream, String> {
    let addresses: Vec<_> = (FEED_HOST, 443)
        .to_socket_addrs()
        .map_err(|error| format!("could not resolve the update host: {error}"))?
        .collect();
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, IO_TIMEOUT) {
            Ok(socket) => return Ok(socket),
            Err(error) => last_error = Some(error),
        }
    }
    Err(match last_error {
        Some(error) => format!("could not connect to the update feed: {error}"),
        None => "the update host resolved to no addresses".to_owned(),
    })
}

fn read_http_body(stream: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut buffer = [0u8; 8192];
    let mut raw = Vec::new();
    let header_end = loop {
        if let Some(position) = find_bytes(&raw, b"\r\n\r\n") {
            break position + 4;
        }
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err("update response is too large".to_owned());
        }
        let read = read_some(stream, &mut buffer)?;
        if read == 0 {
            return Err("the update feed closed before its headers".to_owned());
        }
        raw.extend_from_slice(&buffer[..read]);
    };
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|error| format!("invalid update headers: {error}"))?;
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    let status_code = status
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status_code != 200 {
        return Err(format!("the update feed returned HTTP {status_code}"));
    }
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|encoding| encoding.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }
    let mut body = raw[header_end..].to_vec();
    if chunked {
        loop {
            if let Some(decoded) = decode_chunked(&body)? {
                return Ok(decoded);
            }
            let read = read_some(stream, &mut buffer)?;
            if read == 0 {
                return Err("the update feed ended inside a chunked body".to_owned());
            }
            body.extend_from_slice(&buffer[..read]);
            if body.len() > MAX_RESPONSE_BYTES {
                return Err("update response is too large".to_owned());
            }
        }
    }
    if let Some(length) = content_length {
        if length > MAX_RESPONSE_BYTES {
            return Err("update response is too large".to_owned());
        }
        while body.len() < length {
            let read = read_some(stream, &mut buffer)?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..read]);
        }
        if body.len() < length {
            return Err("the update feed ended before its body".to_owned());
        }
        body.truncate(length);
        return Ok(body);
    }
    loop {
        let read = read_some(stream, &mut buffer)?;
        if read == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&buffer[..read]);
        if body.len() > MAX_RESPONSE_BYTES {
            return Err("update response is too large".to_owned());
        }
    }
}

fn read_some(stream: &mut impl Read, buffer: &mut [u8]) -> Result<usize, String> {
    loop {
        match stream.read(buffer) {
            Ok(read) => return Ok(read),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            // HTTP/1.1 `Connection: close` peers may omit TLS close_notify; the body
            // framing above already tells us where the response ends.
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(0),
            Err(error) => return Err(format!("could not read the update feed: {error}")),
        }
    }
}

/// Decodes a chunked body, returning `None` while the final chunk is still missing.
fn decode_chunked(body: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut decoded = Vec::new();
    let mut offset = 0;
    loop {
        let Some(line_end) = find_bytes(&body[offset..], b"\r\n") else {
            return Ok(None);
        };
        let size_text = std::str::from_utf8(&body[offset..offset + line_end])
            .map_err(|error| format!("invalid chunk header: {error}"))?;
        let size_text = size_text.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|error| format!("invalid chunk size: {error}"))?;
        offset += line_end + 2;
        if size == 0 {
            loop {
                let Some(trailer_end) = find_bytes(&body[offset..], b"\r\n") else {
                    return Ok(None);
                };
                let trailer = &body[offset..offset + trailer_end];
                offset += trailer_end + 2;
                if trailer.is_empty() {
                    return Ok(Some(decoded));
                }
            }
        }
        if size > MAX_RESPONSE_BYTES || decoded.len().saturating_add(size) > MAX_RESPONSE_BYTES {
            return Err("update response is too large".to_owned());
        }
        let Some(end) = offset.checked_add(size).and_then(|end| end.checked_add(2)) else {
            return Err("invalid chunk size".to_owned());
        };
        if body.len() < end {
            return Ok(None);
        }
        decoded.extend_from_slice(&body[offset..offset + size]);
        if &body[offset + size..end] != b"\r\n" {
            return Err("invalid chunk terminator".to_owned());
        }
        offset = end;
        if decoded.len() > MAX_RESPONSE_BYTES {
            return Err("update response is too large".to_owned());
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8], current: &str) -> Result<Option<AvailableUpdate>, String> {
        parse_feed(bytes, current, || Some(Installation::example()))
    }

    fn feed(version: &str, url: Option<&str>, tag: Option<&str>) -> Vec<u8> {
        serde_json::json!({
            "version": version,
            "url": url,
            "tag": tag,
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn only_a_newer_published_version_is_an_update() {
        assert_eq!(parse(&feed("0.1.0", None, None), "0.1.0").unwrap(), None);
        assert_eq!(parse(&feed("0.0.9", None, None), "0.1.0").unwrap(), None);
        assert_eq!(
            parse(&feed("0.2.0-rc.1", None, None), "0.2.0").unwrap(),
            None
        );
        let update = parse(&feed("v0.2.0", None, None), "0.1.0")
            .unwrap()
            .expect("a newer release");
        assert_eq!(update.version, "0.2.0");
        assert_eq!(update.url, RELEASES_URL);
    }

    #[test]
    fn a_release_is_paced_only_with_usable_rollout_hours() {
        let rollout = |hours: serde_json::Value| {
            let feed = serde_json::json!({
                "version": "0.2.0",
                "publishedAt": "2026-12-01T00:00:00Z",
                "rolloutHours": hours,
            });
            let update = parse(feed.to_string().as_bytes(), "0.1.0").unwrap();
            update.unwrap().rollout
        };
        let paced = rollout(serde_json::json!(18)).unwrap();
        assert_eq!(paced.hours, 18.);
        assert_eq!(paced.published, Some(1_796_083_200_000));
        assert_eq!(rollout(serde_json::json!(0)), None);
        assert_eq!(rollout(serde_json::json!("soon")), None);
    }

    #[test]
    fn the_release_url_falls_back_to_the_tag() {
        let update = parse(
            &feed(
                "0.2.0",
                Some("http://insecure.example/release"),
                Some("v0.2.0"),
            ),
            "0.1.0",
        )
        .unwrap()
        .expect("a newer release");
        assert_eq!(update.url, format!("{RELEASES_URL}/tag/v0.2.0"));

        let update = parse(
            &feed("0.2.0", Some("https://example.com/release"), None),
            "0.1.0",
        )
        .unwrap()
        .expect("a newer release");
        assert_eq!(update.url, "https://example.com/release");
    }

    #[test]
    fn only_a_released_file_for_this_platform_is_installed() {
        let install = |name: &str, url: &str, sha256: &str| {
            let feed = serde_json::json!({
                "version": "0.2.0",
                "assets": [
                    {"name": "SHA256SUMS.txt", "url": url, "size": 1, "sha256": sha256},
                    {"name": name, "url": url, "size": 7, "sha256": sha256},
                ],
            });
            parse(feed.to_string().as_bytes(), "0.1.0")
                .unwrap()
                .expect("a newer release")
                .install
        };
        let name = format!("Paseo.rs-0.2.0{}", asset_suffix());
        let url = format!("{DOWNLOADS_URL}v0.2.0/{name}");
        let sha256 = "ab".repeat(32);
        assert_eq!(
            install(&name, &url, &sha256),
            Some((
                Installation::example(),
                Download {
                    url: url.clone(),
                    size: 7,
                    sha256: sha256.clone(),
                }
            ))
        );
        assert_eq!(
            install("Paseo.rs-0.2.0-macos-other.dmg", &url, &sha256),
            None
        );
        assert_eq!(install(&name, "https://example.com/a.dmg", &sha256), None);
        assert_eq!(install(&name, &url, "ab"), None);
    }

    #[test]
    fn a_feed_without_a_usable_version_is_an_error() {
        assert!(parse(b"{}", "0.1.0").is_err());
        assert!(parse(b"not json", "0.1.0").is_err());
        assert!(parse(&feed("latest", None, None), "0.1.0").is_err());
    }

    #[test]
    fn reads_a_content_length_response() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        let mut reader: &[u8] = response;
        assert_eq!(read_http_body(&mut reader).unwrap(), b"{}");
    }

    #[test]
    fn reads_a_chunked_response() {
        let response =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut reader: &[u8] = response;
        assert_eq!(read_http_body(&mut reader).unwrap(), b"Wikipedia");
    }

    #[test]
    fn decodes_an_incomplete_chunked_body_as_pending() {
        assert_eq!(decode_chunked(b"4\r\nWiki").unwrap(), None);
        assert_eq!(
            decode_chunked(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n").unwrap(),
            None
        );
        assert_eq!(
            decode_chunked(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap(),
            Some(b"Wikipedia".to_vec())
        );
    }

    #[test]
    fn rejects_an_oversized_chunk_without_panicking() {
        assert!(decode_chunked(b"ffffffffffffffff\r\n").is_err());
    }

    #[test]
    fn rejects_a_non_200_response() {
        let response = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let mut reader: &[u8] = response;
        assert!(read_http_body(&mut reader).is_err());
    }
}
