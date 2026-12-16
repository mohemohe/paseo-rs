//! Browser tabs keep an editable address separate from the last committed URL.
use rune::TextEdit;

pub(crate) struct BrowserState {
    pub address: TextEdit,
    pub url: String,
    pub error: Option<String>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self::new(None)
    }
}

impl BrowserState {
    pub fn new(url: Option<String>) -> Self {
        let url = url.as_deref().and_then(validated_url).unwrap_or_default();
        Self {
            address: TextEdit::new(&url),
            url,
            error: None,
        }
    }

    pub fn title(&self) -> String {
        host(&self.url).unwrap_or("ブラウザ").to_owned()
    }

    pub fn commit(&mut self) -> bool {
        let input = self.address.text.trim();
        let url = validated_url(input).or_else(|| {
            // A single label followed by a colon can be a non-web scheme
            // (e.g. tel:123). Only infer a port for localhost or dotted hosts.
            let authority = input.split(['/', '?', '#']).next()?;
            if let Some((label, _)) = authority.split_once(':')
                && !label.eq_ignore_ascii_case("localhost")
                && !label.contains('.')
                && !label.starts_with('[')
            {
                return None;
            }
            validated_url(&format!("https://{input}"))
        });
        let Some(url) = url else {
            self.error = Some("HTTP または HTTPS の URL を入力してください".into());
            return false;
        };
        self.address = TextEdit::new(&url);
        self.url = url;
        self.error = None;
        true
    }
}

/// Only explicit web schemes are permitted for plugins, saved tabs and external opens.
/// Keep the path, query and fragment intact, including signed query parameters.
pub(crate) fn validated_url(input: &str) -> Option<String> {
    host(input)?;
    Some(input.to_owned())
}

fn host(input: &str) -> Option<&str> {
    let (scheme, rest) = input.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || input
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    // Accept DNS names, IPv4 and bracketed IPv6, with an optional numeric port.
    let (name, suffix) = if authority.starts_with('[') {
        let end = authority.find(']')?;
        authority[1..end].parse::<std::net::Ipv6Addr>().ok()?;
        authority.split_at(end + 1)
    } else {
        let name = authority.split(':').next()?;
        let domain = name.strip_suffix('.').unwrap_or(name);
        if domain.split('.').any(|label| {
            label.is_empty()
                || !label
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        }) {
            return None;
        }
        if domain.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            domain.parse::<std::net::Ipv4Addr>().ok()?;
        }
        authority.split_at(name.len())
    };
    if !suffix.is_empty() {
        let port = suffix.strip_prefix(':')?;
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        port.parse::<u16>().ok()?;
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ActiveTab, State, WorkspaceTab, close_workspace_tab};

    #[test]
    fn browser_commit_keeps_identity_and_close_only_removes_its_address() {
        let mut s = State::default();
        s.open_browser_tab(None);
        let ActiveTab::Other(tab @ WorkspaceTab::Browser { .. }) = s.active_tab.clone() else {
            panic!()
        };
        let WorkspaceTab::Browser { browser_id: id } = &tab else {
            unreachable!()
        };
        assert_eq!(s.browsers[id].title(), "ブラウザ");
        s.browsers.get_mut(id).unwrap().address = TextEdit::new(" localhost:8080/path?q=a#b ");
        s.commit_browser_address(id);
        assert_eq!(s.browsers[id].url, "https://localhost:8080/path?q=a#b");
        assert_eq!(s.browsers[id].title(), "localhost");
        assert_eq!(s.active_tab, ActiveTab::Other(tab.clone()));
        for bad in [
            "",
            "file:///tmp/a",
            "javascript:alert(1)",
            "tel:123",
            "http://",
            "https:///a",
            "ftp://example.org",
            "bad host",
            "https://host:65536",
            "http://[oops]",
        ] {
            s.browsers.get_mut(id).unwrap().address = TextEdit::new(bad);
            s.commit_browser_address(id);
            assert!(s.browsers[id].error.is_some(), "{bad}");
            assert_eq!(s.browsers[id].address.text, bad);
            assert_eq!(s.browsers[id].url, "https://localhost:8080/path?q=a#b");
        }
        s.browsers.get_mut(id).unwrap().address = TextEdit::new("http://[::1]:80");
        s.commit_browser_address(id);
        assert!(s.browsers[id].error.is_none());
        assert_eq!(s.browsers[id].title(), "[::1]");
        s.open_browser_tab(Some("http://[::1]:80".into()));
        assert_eq!(s.browsers.len(), 2);
        close_workspace_tab(&mut s, &tab);
        assert!(!s.browsers.contains_key(id));
        assert_eq!(s.browsers.values().next().unwrap().url, "http://[::1]:80");
    }
}
