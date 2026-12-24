//! Whether and where the daemon waits at a relay (the relay parts of upstream's `config`).
use paseo_core::config::PersistedConfig;
use qrcode::render::unicode::Dense1x2;
use qrcode::{EcLevel, QrCode};
use serde_json::{Value, json};

use crate::offer::{DEFAULT_RELAY_ENDPOINT, Offer, Relay, relay_endpoint};

const DEFAULT_APP_BASE_URL: &str = "https://app.paseo.sh";

/// What the environment of the daemon says instead of `config.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overrides {
    pub enabled: Option<bool>,
    pub endpoint: Option<String>,
    pub public_endpoint: Option<String>,
    pub use_tls: Option<bool>,
    pub public_use_tls: Option<bool>,
    pub app_base_url: Option<String>,
}

fn boolean(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

impl Overrides {
    /// The error names a TLS variable that makes no sense: taking it for "false" would silently
    /// give up the protection the config asks for.
    pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let text = |name| env(name).filter(|value| !value.trim().is_empty());
        let tls = |name| {
            text(name)
                .map(|value| {
                    boolean(&value).ok_or_else(|| {
                        format!(
                            "Invalid {name} value {value:?}. \
                             Use true, false, 1, 0, yes, no, on, or off."
                        )
                    })
                })
                .transpose()
        };
        Ok(Self {
            enabled: text("PASEO_RELAY_ENABLED").and_then(|value| boolean(&value)),
            endpoint: text("PASEO_RELAY_ENDPOINT"),
            public_endpoint: text("PASEO_RELAY_PUBLIC_ENDPOINT"),
            use_tls: tls("PASEO_RELAY_USE_TLS")?,
            public_use_tls: tls("PASEO_RELAY_PUBLIC_USE_TLS")?,
            app_base_url: text("PASEO_APP_BASE_URL"),
        })
    }

    /// The settings of `config.json` that have no effect.
    pub fn controlled(&self) -> Vec<&'static str> {
        [
            ("daemon.relay.enabled", self.enabled.is_some()),
            ("daemon.relay.endpoint", self.endpoint.is_some()),
            (
                "daemon.relay.publicEndpoint",
                self.public_endpoint.is_some(),
            ),
            ("daemon.relay.useTls", self.use_tls.is_some()),
            ("daemon.relay.publicUseTls", self.public_use_tls.is_some()),
            ("app.baseUrl", self.app_base_url.is_some()),
        ]
        .into_iter()
        .filter_map(|(path, controlled)| controlled.then_some(path))
        .collect()
    }

    /// `fallback` is what the config means when it does not say.
    pub fn enabled(&self, config: &PersistedConfig, fallback: bool) -> bool {
        self.enabled
            .or_else(|| saved_enabled(config))
            .unwrap_or(fallback)
    }
}

/// What the config says, if it does. Configs from before the setting mean "on".
pub fn saved_enabled(config: &PersistedConfig) -> Option<bool> {
    config.daemon.as_ref()?.relay.as_ref()?.enabled
}

/// Where the daemon waits, and where its clients look for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub endpoint: String,
    pub public_endpoint: String,
    pub use_tls: bool,
    pub public_use_tls: bool,
    pub app_base_url: String,
}

impl Settings {
    pub fn resolve(config: &PersistedConfig, overrides: &Overrides) -> Self {
        let none = Default::default();
        let saved = config
            .daemon
            .as_ref()
            .and_then(|daemon| daemon.relay.as_ref())
            .unwrap_or(&none);
        let pick = |own: &Option<String>, saved: &Option<String>| own.clone().or(saved.clone());
        let endpoint = pick(&overrides.endpoint, &saved.endpoint)
            .unwrap_or_else(|| DEFAULT_RELAY_ENDPOINT.to_owned());
        let use_tls = overrides
            .use_tls
            .or(saved.use_tls)
            .unwrap_or(endpoint == DEFAULT_RELAY_ENDPOINT);
        let base_url = config.app.as_ref().and_then(|app| app.base_url.clone());
        Self {
            enabled: overrides.enabled(config, true),
            public_endpoint: pick(&overrides.public_endpoint, &saved.public_endpoint)
                .unwrap_or_else(|| endpoint.clone()),
            public_use_tls: overrides
                .public_use_tls
                .or(saved.public_use_tls)
                .unwrap_or(use_tls),
            app_base_url: pick(&overrides.app_base_url, &base_url)
                .unwrap_or_else(|| DEFAULT_APP_BASE_URL.to_owned()),
            endpoint,
            use_tls,
        }
    }

    /// As `daemon.get_status` tells.
    pub fn status(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "endpoint": self.endpoint,
            "publicEndpoint": self.public_endpoint,
            "useTls": self.use_tls,
            "publicUseTls": self.public_use_tls,
        })
    }

    /// What pairs a client with the daemon.
    pub fn offer(&self, server_id: &str, daemon_public_key_b64: &str) -> Result<Offer, String> {
        let endpoint = relay_endpoint(&self.public_endpoint)
            .ok_or_else(|| format!("Invalid relay endpoint: {}", self.public_endpoint))?;
        Ok(Offer {
            server_id: server_id.to_owned(),
            daemon_public_key_b64: daemon_public_key_b64.to_owned(),
            relay: Relay {
                endpoint,
                use_tls: Some(self.public_use_tls),
                route_id: None,
            },
            protected: true,
            invite: None,
        })
    }
}

/// A QR code for a terminal, dark on light whatever its colors are.
pub fn terminal_qr(text: &str) -> Option<String> {
    let code = QrCode::with_error_correction_level(text, EcLevel::M).ok()?;
    let lines = code.render::<Dense1x2>().build();
    let lines = lines
        .lines()
        .map(|line| format!("\x1b[47m\x1b[30m{line}\x1b[0m"));
    Some(lines.collect::<Vec<_>>().join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: &str) -> PersistedConfig {
        paseo_core::config::parse_persisted_config_str(json).unwrap()
    }

    fn env(pairs: &'static [(&str, &str)]) -> Result<Overrides, String> {
        Overrides::from_env(|name| {
            let found = pairs.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn the_environment_wins_over_the_config_and_its_defaults() {
        let hosted = Settings::resolve(&config("{}"), &Overrides::default());
        assert!(hosted.enabled && hosted.use_tls && hosted.public_use_tls);
        assert_eq!(hosted.public_endpoint, "relay.paseo.sh:443");

        let own = config(
            r#"{"daemon":{"relay":{"enabled":false,"endpoint":"10.0.0.1:80","publicUseTls":true}}}"#,
        );
        let settings = Settings::resolve(&own, &Overrides::default());
        assert_eq!(
            settings.status(),
            json!({"enabled":false,"endpoint":"10.0.0.1:80","publicEndpoint":"10.0.0.1:80",
                "useTls":false,"publicUseTls":true})
        );

        let overrides = env(&[
            ("PASEO_RELAY_ENABLED", "on"),
            ("PASEO_RELAY_PUBLIC_ENDPOINT", "relay.example:443"),
            ("PASEO_RELAY_USE_TLS", " "),
        ])
        .unwrap();
        let settings = Settings::resolve(&own, &overrides);
        assert!(settings.enabled && !settings.use_tls);
        assert_eq!(settings.public_endpoint, "relay.example:443");
        assert_eq!(
            overrides.controlled(),
            ["daemon.relay.enabled", "daemon.relay.publicEndpoint"]
        );
        assert!(env(&[("PASEO_RELAY_USE_TLS", "maybe")]).is_err());
    }

    #[test]
    fn the_offer_can_be_scanned() {
        let settings = Settings::resolve(&config("{}"), &Overrides::default());
        let offer = settings.offer("srv_example", "a2V5").unwrap();
        let link = offer.link(&settings.app_base_url);
        assert!(link.starts_with("https://app.paseo.sh/#offer="));
        assert_eq!(Offer::parse(&link), Some(Ok((offer, None))));
        let qr = terminal_qr(&link).unwrap();
        assert!(qr.lines().count() > 20);
        assert!(qr.lines().all(|line| line.ends_with("\x1b[0m")));
    }
}
