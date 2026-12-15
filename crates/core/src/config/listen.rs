//! Daemon listen-address resolution.
//!
//! Mirrors upstream `resolveListenAddress`
//! (`packages/server/src/server/config.ts:467-483` at `becf0945`):
//!
//! ```text
//! cli.listen ?? env.PASEO_LISTEN ?? persisted.daemon.listen ?? `127.0.0.1:${env.PORT ?? 6767}`
//! ```
//!
//! Upstream uses nullish coalescing, so an *empty* environment value still wins
//! its precedence level and is rejected later by the listen parser instead of
//! silently falling through. `PORT` only shapes the final default; it never
//! overrides an explicit `daemon.listen` in `config.json`.

use super::model::PersistedConfig;

/// Upstream `DEFAULT_PORT` (`packages/server/src/server/config.ts:40`).
pub const DEFAULT_DAEMON_PORT: u16 = 6767;

const PASEO_LISTEN_ENV: &str = "PASEO_LISTEN";
const PORT_ENV: &str = "PORT";

/// Resolve the daemon listen string from, in order: an explicit CLI override,
/// `PASEO_LISTEN`, `config.json` `daemon.listen`, then
/// `127.0.0.1:${PORT ?? 6767}`.
///
/// `env_var` returns the raw value of an environment variable, or `None` when
/// it is unset. Callers inject it so tests never mutate the process
/// environment.
pub fn resolve_listen_address(
    cli_listen: Option<&str>,
    env_var: impl Fn(&str) -> Option<String>,
    persisted: &PersistedConfig,
) -> String {
    if let Some(listen) = cli_listen {
        return listen.to_owned();
    }
    if let Some(listen) = env_var(PASEO_LISTEN_ENV) {
        return listen;
    }
    if let Some(listen) = persisted
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.listen.as_deref())
    {
        return listen.to_owned();
    }
    let port = env_var(PORT_ENV).unwrap_or_else(|| DEFAULT_DAEMON_PORT.to_string());
    format!("127.0.0.1:{port}")
}

/// Managed launches ignore both PASEO_LISTEN and PORT.
pub fn resolve_managed_listen_address(persisted: &PersistedConfig) -> String {
    resolve_listen_address(None, |_| None, persisted)
}

/// Mirror parse_loopback_tcp_listen's invalid-listen checks, without imposing
/// paseo-rs transport restrictions on a config shared with upstream.
pub(super) fn validate_listen_syntax(listen: &str) -> Result<(), String> {
    let entries = crate::split_listen(listen).map_err(|error| error.to_string())?;
    if let [entry, ..] = entries.as_slice()
        && let crate::ListenTarget::Tcp { port, .. } =
            crate::parse_listen_string(entry).map_err(|error| error.to_string())?
        && (port.fract() != 0.0 || !(0.0..=65_535.0).contains(&port))
    {
        return Err(format!("invalid TCP port {port}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::DaemonConfig;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let values = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>();
        move |name| values.get(name).cloned()
    }

    fn persisted_with_listen(listen: Option<&str>) -> PersistedConfig {
        PersistedConfig {
            daemon: Some(DaemonConfig {
                listen: listen.map(str::to_owned),
                ..DaemonConfig::default()
            }),
            ..PersistedConfig::default()
        }
    }

    #[test]
    fn listen_syntax_rejects_invalid_primary_with_extras() {
        for listen in [
            "localhost:bad,localhost:6768",
            "localhost:65536,localhost:6768",
        ] {
            assert!(validate_listen_syntax(listen).is_err(), "{listen}");
        }
    }

    #[test]
    fn listen_syntax_accepts_upstream_targets() {
        for listen in [
            "0.0.0.0:6767",
            "/tmp/paseo.sock",
            "pipe://paseo",
            "0.0.0.0:6767,localhost:6768,localhost:6769",
        ] {
            validate_listen_syntax(listen).unwrap_or_else(|error| panic!("{listen}: {error}"));
        }
    }

    #[test]
    fn daemon_ops_managed_listen() {
        assert_eq!(
            resolve_managed_listen_address(&PersistedConfig::default()),
            "127.0.0.1:6767"
        );
        assert_eq!(
            resolve_managed_listen_address(&persisted_with_listen(Some("0"))),
            "0"
        );
    }

    const ALL_ENV: &[(&str, &str)] = &[("PASEO_LISTEN", "127.0.0.1:7001"), ("PORT", "7002")];

    #[test]
    fn cli_override_wins_over_env_config_and_port() {
        let persisted = persisted_with_listen(Some("127.0.0.1:7003"));
        assert_eq!(
            resolve_listen_address(Some("127.0.0.1:7000"), env(ALL_ENV), &persisted),
            "127.0.0.1:7000"
        );
    }

    #[test]
    fn paseo_listen_wins_over_config_and_port() {
        let persisted = persisted_with_listen(Some("127.0.0.1:7003"));
        assert_eq!(
            resolve_listen_address(None, env(ALL_ENV), &persisted),
            "127.0.0.1:7001"
        );
    }

    #[test]
    fn config_listen_wins_over_port() {
        let persisted = persisted_with_listen(Some("127.0.0.1:7003"));
        assert_eq!(
            resolve_listen_address(None, env(&[("PORT", "7002")]), &persisted),
            "127.0.0.1:7003"
        );
    }

    #[test]
    fn port_shapes_the_default_when_config_has_no_listen() {
        for persisted in [PersistedConfig::default(), persisted_with_listen(None)] {
            assert_eq!(
                resolve_listen_address(None, env(&[("PORT", "7002")]), &persisted),
                "127.0.0.1:7002"
            );
        }
    }

    #[test]
    fn falls_back_to_upstream_default_port() {
        assert_eq!(
            resolve_listen_address(None, env(&[]), &PersistedConfig::default()),
            "127.0.0.1:6767"
        );
    }

    #[test]
    fn empty_env_values_are_not_nullish_like_upstream() {
        let persisted = persisted_with_listen(Some("127.0.0.1:7003"));
        assert_eq!(
            resolve_listen_address(None, env(&[("PASEO_LISTEN", "")]), &persisted),
            ""
        );
        assert_eq!(
            resolve_listen_address(None, env(&[("PORT", "")]), &PersistedConfig::default()),
            "127.0.0.1:"
        );
    }

    #[test]
    fn values_are_passed_through_verbatim_for_the_listen_parser() {
        assert_eq!(
            resolve_listen_address(
                None,
                env(&[("PASEO_LISTEN", "127.0.0.1:7001,127.0.0.1:7004")]),
                &PersistedConfig::default()
            ),
            "127.0.0.1:7001,127.0.0.1:7004"
        );
        assert_eq!(
            resolve_listen_address(
                None,
                env(&[]),
                &persisted_with_listen(Some("unix:///tmp/paseo.sock"))
            ),
            "unix:///tmp/paseo.sock"
        );
    }
}
