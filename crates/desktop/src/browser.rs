//! Browser tabs keep an editable address separate from the last committed URL.
use crate::i18n::{Lang, tr, trf};
use paseo_core::http_url::{HttpUrlError, normalize_address_bar_input, parse_http_url};
use rune::TextEdit;
use sha2::{Digest, Sha256};

pub(crate) const DEFAULT_PROFILE: &str = "default";

pub(crate) fn normalize_profile(slug: &str) -> &str {
    if slug.len() <= 48
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        slug
    } else {
        DEFAULT_PROFILE
    }
}

/// Only expose a profile choice when the backend can honor it.
pub(crate) fn available_profile(slug: &str, supported: bool) -> Option<&str> {
    supported.then_some(slug)
}

/// Named profiles use a stable UUIDv8 derived from SHA-256.
/// The default profile uses the system data store without an identifier.
pub(crate) fn profile_identifier(slug: &str) -> Option<[u8; 16]> {
    let slug = normalize_profile(slug);
    if slug == DEFAULT_PROFILE {
        return None;
    }
    let digest = Sha256::digest(format!("paseo-browser-profile:{slug}"));
    let mut id = [0; 16];
    id.copy_from_slice(&digest[..16]);
    id[6] = (id[6] & 0x0f) | 0x80;
    id[8] = (id[8] & 0x3f) | 0x80;
    Some(id)
}

pub(crate) struct BrowserState {
    pub profile: String,
    pub profile_input: Option<TextEdit>,
    pub workspace_id: String,
    /// The host whose workspaces own this tab (upstream's workspace `serverId`).
    pub server_id: String,
    pub address: TextEdit,
    pub url: String,
    pub error: Option<String>,
    pub page_title: Option<String>,
    pub loading: bool,
    loading_since_ms: u64,
    pub webview_error: Option<String>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self::new("", "", None)
    }
}

impl BrowserState {
    pub fn new(workspace_id: &str, server_id: &str, url: Option<String>) -> Self {
        let url = url.as_deref().and_then(validated_url).unwrap_or_default();
        Self {
            profile: DEFAULT_PROFILE.into(),
            profile_input: None,
            workspace_id: workspace_id.to_owned(),
            server_id: server_id.to_owned(),
            address: TextEdit::new(&url),
            url,
            error: None,
            page_title: None,
            loading: false,
            loading_since_ms: 0,
            webview_error: None,
        }
    }

    pub fn title(&self) -> String {
        if let Some(title) = &self.page_title {
            return title.clone();
        }
        parse_http_url(&self.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| "ブラウザ".to_owned())
    }

    pub(crate) fn title_changed(&mut self, title: String) {
        self.page_title = (!title.trim().is_empty()).then_some(title);
    }

    pub(crate) fn load_started(&mut self, now_ms: u64) {
        self.loading_since_ms = now_ms;
        self.loading = true;
        self.webview_error = None;
    }

    pub(crate) fn poll_loading(&mut self, now_ms: u64) -> Option<u64> {
        if !self.loading {
            return None;
        }
        let elapsed = now_ms.saturating_sub(self.loading_since_ms);
        if elapsed > 30_000 {
            self.loading = false;
            return None;
        }
        Some(30_001 - elapsed)
    }

    pub(crate) fn load_finished(&mut self, url: &str) -> bool {
        self.loading = false;
        self.update_location(url).unwrap_or(false)
    }

    /// Keep drafts intact. None means the URL was rejected.
    pub(crate) fn update_location(&mut self, url: &str) -> Option<bool> {
        parse_http_url(url).ok()?;
        if url == self.url {
            return Some(false);
        }
        if self.address.text == self.url {
            self.address = TextEdit::new(url);
            self.error = None;
        }
        self.url = url.to_owned();
        Some(true)
    }

    pub(crate) fn commit_in(&mut self, lang: Lang) -> bool {
        let url = normalize_address_bar_input(&self.address.text);
        if url.is_empty() {
            return false;
        }
        if let Err(error) = parse_http_url(&url) {
            self.error = Some(match error {
                HttpUrlError::Invalid => tr(lang, "無効なブラウザURL").to_owned(),
                HttpUrlError::UnsupportedProtocol(protocol) => trf(
                    lang,
                    "サポートされていないブラウザURLをブロック: {0}",
                    &[&protocol],
                ),
            });
            return false;
        }
        self.address = TextEdit::new(&url);
        self.url = url;
        self.page_title = None;
        self.webview_error = None;
        self.error = None;
        true
    }
}

/// Only explicit web schemes are permitted for plugins, saved tabs and external opens.
/// Keep the path, query and fragment intact, including signed query parameters.
pub(crate) fn validated_url(input: &str) -> Option<String> {
    parse_http_url(input).ok()?;
    Some(input.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ActiveTab, State, WorkspaceTab, close_workspace_tab};

    #[test]
    fn browser_profile_picker_is_tab_local() {
        use rune::{Env, Key, KeyEvent, Runtime};
        let mut state = State::default();
        state.open_browser_tab(None);
        let first = state.browsers.keys().next().unwrap().clone();
        state.set_browser_profile(&first, "other");
        state.open_browser_tab(None);
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = state.active_tab.clone()
        else {
            panic!()
        };
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        rt.click("browser-profile");
        rt.click("browser-profile-input");
        for ch in "work".chars() {
            rt.key(KeyEvent::from(Key::Text(ch.to_string())));
            rt.frame(1. / 60.);
        }
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1. / 60.);
        assert_eq!(rt.state.browsers[&browser_id].profile, "work");
        assert_eq!(rt.state.browsers[&first].profile, "other");
        rt.click("browser-profile");
        rt.click("browser-profile-option-other");
        assert_eq!(rt.state.browsers[&browser_id].profile, "other");
    }

    #[test]
    fn browser_profile_slugs() {
        for slug in ["a", "0", "work-2-x", &"x".repeat(48)] {
            assert_eq!(normalize_profile(slug), slug);
        }
        for slug in [
            "",
            "A",
            " x",
            "x ",
            "-x",
            "x-",
            "x--y",
            "a_b",
            "あ",
            &"x".repeat(49),
        ] {
            assert_eq!(normalize_profile(slug), "default");
        }
    }

    #[test]
    fn browser_profile_uuid_v8() {
        assert_eq!(available_profile("work", false), None);
        assert_eq!(
            available_profile("work", false).and_then(profile_identifier),
            None
        );
        assert_eq!(available_profile("default", true), Some("default"));
        assert_eq!(profile_identifier("default"), None);
        assert_eq!(profile_identifier("x--y"), None);

        let work = profile_identifier("work").unwrap();
        assert_eq!(
            work,
            0x2dffba93_09e8_8fe6_8737_6374417d34ca_u128.to_be_bytes()
        );
        assert_eq!(profile_identifier("work"), Some(work));
        assert_ne!(profile_identifier(&"x".repeat(48)).unwrap(), work);
        assert_eq!(work[6] >> 4, 8);
        assert_eq!(work[8] & 0xc0, 0x80);
    }

    #[test]
    fn browser_keeps_input_spelling_and_titles_only_show_the_host() {
        for (input, host) in [
            ("https://user:pass@example.com/path", "example.com"),
            ("https://%65xample.com/", "example.com"),
            ("https:///a", "a"),
        ] {
            let browser = BrowserState::new("ws", "server", Some(input.into()));
            assert_eq!(browser.url, input);
            assert_eq!(browser.title(), host);
        }
    }

    #[test]
    fn browser_normalizes_submissions_and_localizes_failures() {
        let mut browser = BrowserState::default();
        for (input, expected) in [
            ("localhost:3000", "http://localhost:3000"),
            ("//example.com/x", "https://example.com/x"),
        ] {
            browser.address = TextEdit::new(input);
            assert!(browser.commit_in(Lang::Ja));
            assert_eq!(browser.url, expected);
            assert_eq!(browser.address.text, expected);
        }
        browser.address = TextEdit::new("  ");
        assert!(!browser.commit_in(Lang::Ja));
        assert!(browser.error.is_none());
        for (input, lang, message) in [
            (
                "example.com:8080",
                Lang::Ja,
                "サポートされていないブラウザURLをブロック: example.com:",
            ),
            ("ftp://x", Lang::En, "Blocked unsupported browser URL: ftp:"),
            ("https://%zz/", Lang::En, "Invalid browser URL"),
            ("bad host", Lang::Ja, "無効なブラウザURL"),
        ] {
            browser.address = TextEdit::new(input);
            assert!(!browser.commit_in(lang));
            assert_eq!(browser.error.as_deref(), Some(message));
            assert_eq!(browser.url, "https://example.com/x");
        }
    }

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
        assert_eq!(s.browsers[id].url, "http://localhost:8080/path?q=a#b");
        assert_eq!(s.browsers[id].title(), "localhost");
        assert_eq!(s.active_tab, ActiveTab::Other(tab.clone()));
        for bad in [
            "file:///tmp/a",
            "javascript:alert(1)",
            "tel:123",
            "http://",
            "https://%zz.example/",
            "ftp://example.org",
            "bad host",
            "https://host:65536",
            "http://[oops]",
        ] {
            s.browsers.get_mut(id).unwrap().address = TextEdit::new(bad);
            s.commit_browser_address(id);
            assert!(s.browsers[id].error.is_some(), "{bad}");
            assert_eq!(s.browsers[id].address.text, bad);
            assert_eq!(s.browsers[id].url, "http://localhost:8080/path?q=a#b");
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
