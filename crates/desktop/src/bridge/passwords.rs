//! The passwords typed for hosts that cannot remember this device, kept as upstream's host
//! profile keeps them. A host with accounts enrolls the device's key along with the password
//! and asks for neither again, so nothing is kept for those.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use paseo_client::{ClientIdentity, Entered};
use paseo_protocol::ServerInfoStatusPayload;

fn file(home: &Path) -> PathBuf {
    home.join("desktop").join("passwords.json")
}

/// Passwords by the address they are for, without its query, which may hold credentials.
fn read(home: &Path) -> BTreeMap<String, String> {
    std::fs::read(file(home))
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default()
}

fn address(endpoint: &str) -> &str {
    endpoint.split('?').next().unwrap_or_default()
}

pub(super) fn saved(home: &Path, endpoint: &str) -> Option<String> {
    read(home).remove(address(endpoint))
}

/// The host at `endpoint` accepted `identity`. Keeps the password when it was typed: one from
/// the environment is not ours to keep.
pub(super) fn signed_in(
    home: &Path,
    endpoint: &str,
    identity: &ClientIdentity,
    info: &ServerInfoStatusPayload,
) {
    match &identity.entered {
        Some(Entered::Password(password)) => keep(home, endpoint, Some(password), info),
        _ if info.extra.contains_key("currentAccount") => keep(home, endpoint, None, info),
        _ => {}
    }
}

/// The settings changed the password of the host to `password`. It is kept when `identity`
/// signs in with it from now on, rather than with the credential of this machine.
pub(super) fn changed(
    home: &Path,
    endpoint: &str,
    identity: &ClientIdentity,
    password: Option<&String>,
    info: &ServerInfoStatusPayload,
) {
    let used = match &identity.entered {
        Some(Entered::Password(password)) => Some(password),
        _ => identity.password.as_ref(),
    };
    keep(home, endpoint, password.filter(|_| password == used), info);
}

fn keep(home: &Path, endpoint: &str, password: Option<&String>, info: &ServerInfoStatusPayload) {
    let password = password.filter(|_| !info.extra.contains_key("currentAccount"));
    let mut passwords = read(home);
    if passwords.get(address(endpoint)) == password {
        return;
    }
    match password {
        Some(password) => passwords.insert(address(endpoint).to_owned(), password.clone()),
        None => passwords.remove(address(endpoint)),
    };
    let json = serde_json::to_vec(&passwords).unwrap_or_default();
    if let Err(error) = paseo_core::write_private_file_atomic(&file(home), json) {
        eprintln!("could not save the password of a host: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_typed_password_is_kept_only_for_hosts_without_accounts() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let old: ServerInfoStatusPayload =
            serde_json::from_value(json!({"status":"server_info","serverId":"host"})).unwrap();
        let mut new = old.clone();
        new.extra
            .insert("currentAccount".into(), json!({"id":"owner"}));
        let endpoint = "wss://host:6767?ssl=true";
        let mut identity = super::super::identity_with_password(Some("environment".into()));

        signed_in(home, endpoint, &identity, &old);
        assert_eq!(saved(home, endpoint), None);

        identity.entered = Some(Entered::Password("typed".into()));
        signed_in(home, endpoint, &identity, &old);
        assert_eq!(saved(home, endpoint).as_deref(), Some("typed"));
        assert_eq!(saved(home, "wss://other:6767"), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file(home)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // A later start with the environment's password leaves it alone.
        identity.entered = None;
        signed_in(home, endpoint, &identity, &old);
        assert_eq!(saved(home, endpoint).as_deref(), Some("typed"));

        signed_in(home, endpoint, &identity, &new);
        assert_eq!(saved(home, endpoint), None);

        // The first password of a host is kept too, until it is removed.
        let first = "changed".to_owned();
        changed(home, endpoint, &identity, Some(&first), &old);
        assert_eq!(saved(home, endpoint), None, "it is not what signs in");
        identity.password = Some(first.clone());
        changed(home, endpoint, &identity, Some(&first), &new);
        assert_eq!(saved(home, endpoint), None);
        changed(home, endpoint, &identity, Some(&first), &old);
        assert_eq!(saved(home, endpoint).as_deref(), Some("changed"));
        changed(home, endpoint, &identity, None, &old);
        assert_eq!(saved(home, endpoint), None);
    }
}
