//! The form that adds a connected host (upstream `hosts/add-host`): a way to connect first, then
//! what that way asks for.
use super::connected_hosts::normalize_connected_host;
use super::*;
use paseo_client::{DaemonTransport, parse_daemon_endpoint, target_with_password};

const DEFAULT_PORT: &str = "6767";

/// Where the user is in the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddHostStep {
    Method,
    Direct,
    Ssh,
    Link,
}

pub(crate) struct AddHostForm {
    pub step: AddHostStep,
    /// The direct connection is typed as one address instead of host, port and TLS.
    pub uri: bool,
    /// The host, address, SSH target or pairing link.
    pub connection: TextEdit,
    pub port: TextEdit,
    pub use_tls: bool,
    pub password: TextEdit,
    pub label: TextEdit,
}

/// What an address says about the fields of the form.
struct Address {
    host: String,
    port: Option<String>,
    use_tls: Option<bool>,
    password: Option<String>,
}

pub(crate) fn is_pairing_link(text: &str) -> bool {
    let text = text.trim();
    text.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("relay://"))
        || text.contains("#offer=")
        || text.contains("#connect=")
}

/// Whether the fields for host, port and TLS cannot hold the address.
fn only_uri(text: &str) -> bool {
    let text = text.trim();
    let other_scheme = text.split_once("://").is_some_and(|(scheme, _)| {
        !["tcp", "ws", "wss", "http", "https"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
    });
    is_pairing_link(text) || other_scheme || text.starts_with(['/', '~', '\\'])
}

fn split_address(text: &str) -> Address {
    let address = normalize_connected_host(text.trim());
    let (scheme, rest) = address.split_once("://").unwrap_or(("", &address));
    let password = parse_daemon_endpoint(&address)
        .ok()
        .and_then(|endpoint| endpoint.password);
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = rest.split('/').next().unwrap_or_default();
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (host, tail) = rest.split_once(']').unwrap_or((rest, ""));
            (host, tail.strip_prefix(':'))
        }
        None => match authority.split_once(':') {
            Some((host, port)) if !port.contains(':') => (host, Some(port)),
            _ => (authority, None),
        },
    };
    let (use_tls, default_port) = match scheme {
        "wss" => (Some(true), Some("443")),
        "ws" => (Some(false), Some("80")),
        "tcp" => (Some(query.split('&').any(|part| part == "ssl=true")), None),
        _ => (None, None),
    };
    Address {
        host: host.to_owned(),
        port: port
            .filter(|port| !port.is_empty())
            .or(default_port)
            .map(str::to_owned),
        use_tls,
        password: password.filter(|password| !password.is_empty()),
    }
}

impl AddHostForm {
    pub(crate) fn new(step: AddHostStep) -> Self {
        Self {
            step,
            uri: false,
            connection: TextEdit::new(""),
            port: TextEdit::new(DEFAULT_PORT),
            use_tls: false,
            password: TextEdit::default().secure(),
            label: TextEdit::new(""),
        }
    }

    /// Moves what an address in the host field says to the fields it belongs in. An address they
    /// cannot hold becomes a URI.
    fn commit_host(&mut self) {
        if self.uri {
            return;
        }
        if only_uri(&self.connection.text) {
            let uri = target_with_password(self.connection.text.trim(), &self.password.text);
            self.show_uri(uri);
            return;
        }
        let address = split_address(&self.connection.text);
        self.connection = TextEdit::new(address.host);
        if let Some(port) = address.port {
            self.port = TextEdit::new(port);
        }
        self.use_tls = address.use_tls.unwrap_or(self.use_tls);
        if let Some(password) = address.password {
            self.password = TextEdit::new(password).secure();
        }
    }

    fn show_uri(&mut self, uri: String) {
        self.uri = true;
        self.connection = TextEdit::new(uri);
        self.password = TextEdit::default().secure();
    }

    /// The address of the fields. It may not be valid yet.
    fn fields_uri(&self) -> String {
        let host = self.connection.text.trim();
        if host.is_empty() {
            return String::new();
        }
        let port = self.port.text.trim();
        let ssl = if self.use_tls { "?ssl=true" } else { "" };
        let uri = if host.contains(':') {
            format!("tcp://[{host}]:{port}{ssl}")
        } else {
            format!("tcp://{host}:{port}{ssl}")
        };
        target_with_password(&uri, &self.password.text)
    }

    pub(crate) fn can_leave_uri(&self) -> bool {
        !self.uri || !only_uri(&self.connection.text)
    }

    pub(crate) fn set_uri_mode(&mut self, uri: bool) {
        if uri == self.uri || !self.can_leave_uri() {
            return;
        }
        self.commit_host();
        if self.uri == uri {
            return;
        }
        if uri {
            self.show_uri(self.fields_uri());
        } else {
            let text = std::mem::take(&mut self.connection.text);
            *self = Self {
                connection: TextEdit::new(text),
                label: std::mem::take(&mut self.label),
                ..Self::new(self.step)
            };
            self.commit_host();
        }
    }

    pub(crate) fn toggle_tls(&mut self) {
        self.commit_host();
        self.use_tls = !self.use_tls;
    }

    /// The target to register, or why there is none.
    fn target(&mut self) -> Result<String, &'static str> {
        match self.step {
            AddHostStep::Method => Err("無効な接続"),
            AddHostStep::Direct => self.direct_target(),
            AddHostStep::Ssh => {
                let target = self.connection.text.trim();
                if target.is_empty() {
                    return Err("SSH ホストは必須です");
                }
                match parse_daemon_endpoint(target) {
                    Ok(endpoint) if matches!(endpoint.transport, DaemonTransport::Ssh { .. }) => {
                        Ok(target_with_password(target, &self.password.text))
                    }
                    _ => Err("有効な ssh:// ホストを入力してください"),
                }
            }
            AddHostStep::Link => {
                let link = self.connection.text.trim();
                if link.is_empty() {
                    return Err("ペアリングリンクを貼り付けてください（.../#offer=...）");
                }
                if !is_pairing_link(link) {
                    return Err("リンクには#offer=...が必要です");
                }
                parse_daemon_endpoint(link).map_err(|_| "無効なペアリングリンク")?;
                Ok(target_with_password(link, &self.password.text))
            }
        }
    }

    fn direct_target(&mut self) -> Result<String, &'static str> {
        self.commit_host();
        if self.uri {
            let uri = normalize_connected_host(self.connection.text.trim());
            return if uri.is_empty() {
                Err("無効な接続")
            } else {
                Ok(uri)
            };
        }
        if self.connection.text.is_empty() {
            return Err("ホストは必須です");
        }
        let port = self.port.text.trim();
        let valid = port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0);
        if !valid {
            return Err("ポートは1から65535の間である必要があります");
        }
        Ok(self.fields_uri())
    }
}

/// Starts the form, or goes back to its first step.
pub(crate) fn open_add_host(state: &mut State) {
    choose_add_host_step(state, AddHostStep::Method);
}

pub(crate) fn choose_add_host_step(state: &mut State, step: AddHostStep) {
    if !state.host_management.pending {
        state.host_management = HostManagement {
            adding: Some(AddHostForm::new(step)),
            ..Default::default()
        };
    }
}

/// The form for an edit, which outdates the error.
pub(crate) fn edit_add_host(state: &mut State) -> &mut AddHostForm {
    let management = &mut state.host_management;
    management.error = None;
    management
        .adding
        .get_or_insert_with(|| AddHostForm::new(AddHostStep::Method))
}

pub(crate) fn submit_connected_host(state: &mut State) {
    let lang = state.settings.lang();
    let management = &mut state.host_management;
    if management.pending {
        return;
    }
    let Some(form) = &mut management.adding else {
        return;
    };
    let connection = match form.target() {
        Ok(connection) => connection,
        Err(message) => {
            management.error = Some(tr(lang, message).to_owned());
            return;
        }
    };
    let label = form.label.text.trim();
    let label = (!label.is_empty()).then(|| label.to_owned());
    connected_hosts::send_change(state, |server_id| BridgeCommand::AddConnectedHost {
        server_id,
        connection,
        label,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "relay://relay.example:443/srv?key=k&ssl=true";

    fn form(step: AddHostStep, connection: &str) -> AddHostForm {
        AddHostForm {
            connection: TextEdit::new(connection),
            ..AddHostForm::new(step)
        }
    }

    #[test]
    fn direct_fields_make_an_address() {
        for (host, expected) in [
            ("build.local", "tcp://build.local:6767"),
            (" build.local:7000 ", "tcp://build.local:7000"),
            ("::1", "tcp://[::1]:6767"),
            ("[::1]:7000", "tcp://[::1]:7000"),
            ("https://host/path", "tcp://host:443?ssl=true"),
            ("http://host", "tcp://host:80"),
            ("wss://host:8443", "tcp://host:8443?ssl=true"),
            (
                "tcp://host:1?ssl=true&password=a%20b",
                "tcp://host:1?ssl=true&password=a%20b",
            ),
        ] {
            let target = form(AddHostStep::Direct, host).target().unwrap();
            assert_eq!(target, expected, "{host}");
            assert!(parse_daemon_endpoint(&target).is_ok());
        }
        let mut fields = form(AddHostStep::Direct, "host");
        fields.port = TextEdit::new("443");
        fields.toggle_tls();
        fields.password = TextEdit::new("a+b&c").secure();
        let endpoint = parse_daemon_endpoint(&fields.target().unwrap()).unwrap();
        assert_eq!(endpoint.password.as_deref(), Some("a+b&c"));
        assert!(matches!(
            endpoint.transport,
            DaemonTransport::Tcp { tls: true, .. }
        ));
    }

    #[test]
    fn direct_fields_and_address_turn_into_each_other() {
        let mut own = form(AddHostStep::Direct, "host");
        own.password = TextEdit::new("secret").secure();
        own.toggle_tls();
        own.set_uri_mode(true);
        assert_eq!(
            own.connection.text,
            "tcp://host:6767?ssl=true&password=secret"
        );
        assert!(own.password.text.is_empty());
        own.set_uri_mode(false);
        assert_eq!(own.connection.text, "host");
        assert_eq!(own.port.text, "6767");
        assert_eq!(own.password.text, "secret");
        assert!(own.use_tls && !own.uri);

        // The fields cannot hold a pairing link.
        let mut link = form(AddHostStep::Direct, LINK);
        assert_eq!(link.target().as_deref(), Ok(LINK));
        assert!(link.uri && !link.can_leave_uri());
        link.set_uri_mode(false);
        assert!(link.uri);
    }

    #[test]
    fn links_and_ssh_targets_take_a_password() {
        let mut link = form(AddHostStep::Link, &format!(" {LINK} "));
        assert_eq!(link.target().as_deref(), Ok(LINK));
        link.password = TextEdit::new("a b").secure();
        let endpoint = parse_daemon_endpoint(&link.target().unwrap()).unwrap();
        assert_eq!(endpoint.password.as_deref(), Some("a b"));
        assert!(matches!(endpoint.transport, DaemonTransport::Relay(_)));

        let mut ssh = form(AddHostStep::Ssh, "ssh://me@host?daemonPort=7000");
        ssh.password = TextEdit::new("secret").secure();
        assert_eq!(
            ssh.target().as_deref(),
            Ok("ssh://me@host?daemonPort=7000&password=secret")
        );
    }

    #[test]
    fn unusable_input_is_explained() {
        let error = |step, text: &str| form(step, text).target().unwrap_err();
        assert_eq!(error(AddHostStep::Direct, " "), "ホストは必須です");
        for host in ["host:0", "host:70000", "host:x"] {
            assert_eq!(
                error(AddHostStep::Direct, host),
                "ポートは1から65535の間である必要があります"
            );
        }
        assert_eq!(error(AddHostStep::Ssh, ""), "SSH ホストは必須です");
        assert_eq!(
            error(AddHostStep::Ssh, "me@host"),
            "有効な ssh:// ホストを入力してください"
        );
        assert_eq!(
            error(AddHostStep::Link, ""),
            "ペアリングリンクを貼り付けてください（.../#offer=...）"
        );
        assert_eq!(
            error(AddHostStep::Link, "https://app.paseo.sh/"),
            "リンクには#offer=...が必要です"
        );
        assert_eq!(
            error(AddHostStep::Link, "https://app.paseo.sh/#offer=e30"),
            "無効なペアリングリンク"
        );
    }
}
