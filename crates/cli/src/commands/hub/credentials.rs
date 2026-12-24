//! The logins of the CLI at Hubs, in the file upstream keeps them in.
use std::collections::HashSet;
use std::path::PathBuf;

use paseo_core::private_files::{ensure_private_file, write_private_file_atomic};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::home::{GlobalOptions, env_var_raw};
use crate::output::CliError;

const VERSION: u64 = 1;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Login {
    pub origin: String,
    pub credential: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct File {
    version: u64,
    active_origin: Option<String>,
    credentials: Vec<Login>,
}

impl File {
    fn valid(&self) -> bool {
        let mut origins = HashSet::new();
        let logins = self.credentials.iter().all(|login| {
            normalize_origin(&login.origin).is_ok_and(|origin| origin == login.origin)
                && !login.credential.is_empty()
                && origins.insert(login.origin.as_str())
        });
        let active = self.active_origin.as_deref();
        self.version == VERSION && logins && active.is_none_or(|origin| origins.contains(origin))
    }
}

pub struct Credentials {
    path: PathBuf,
}

impl Credentials {
    /// Those of this computer, whichever daemon `global` names.
    pub fn new(global: &GlobalOptions) -> Self {
        let home = global.home.clone().or_else(|| env_var_raw("PASEO_HOME"));
        Self {
            path: paseo_client::resolve_home(home.as_deref()).join("hub-credentials.json"),
        }
    }

    pub fn active(&self) -> Result<Option<Login>, CliError> {
        let file = self.read()?;
        let Some(active) = file.active_origin else {
            return Ok(None);
        };
        let mut logins = file.credentials.into_iter();
        Ok(logins.find(|login| login.origin == active))
    }

    pub fn get(&self, origin: &str) -> Result<Option<Login>, CliError> {
        let mut logins = self.read()?.credentials.into_iter();
        Ok(logins.find(|login| login.origin == origin))
    }

    /// Makes `login` the active one.
    pub fn save(&self, login: Login) -> Result<(), CliError> {
        let mut file = self.read()?;
        file.credentials.retain(|own| own.origin != login.origin);
        file.active_origin = Some(login.origin.clone());
        file.credentials.push(login);
        self.write(&file)
    }

    pub fn logout_active(&self) -> Result<(), CliError> {
        let mut file = self.read()?;
        let Some(active) = file.active_origin.take() else {
            return Ok(());
        };
        file.credentials.retain(|own| own.origin != active);
        self.write(&file)
    }

    fn read(&self) -> Result<File, CliError> {
        let text = match std::fs::read(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(File {
                    version: VERSION,
                    active_origin: None,
                    credentials: Vec::new(),
                });
            }
            Err(error) => return Err(unavailable(&error)),
        };
        ensure_private_file(&self.path);
        serde_json::from_slice(&text)
            .ok()
            .filter(File::valid)
            .ok_or_else(|| {
                CliError::new(
                    "HUB_CREDENTIALS_INVALID",
                    format!(
                        "Stored Hub login is invalid. Remove {} and run `paseo-rs hub login <origin>`.",
                        self.path.display()
                    ),
                )
            })
    }

    fn write(&self, file: &File) -> Result<(), CliError> {
        let text = serde_json::to_string_pretty(file)
            .map_err(|error| CliError::unknown(error.to_string()))?;
        write_private_file_atomic(&self.path, text + "\n").map_err(|error| unavailable(&error))
    }
}

fn unavailable(error: &std::io::Error) -> CliError {
    CliError::new(
        "HUB_CREDENTIALS_UNAVAILABLE",
        "Could not access the private Hub credential store under PASEO_HOME.",
    )
    .with_details(error.to_string())
}

pub fn normalize_origin(value: &str) -> Result<String, CliError> {
    Url::parse(value)
        .ok()
        .filter(|url| {
            let scheme = match url.scheme() {
                "https" => true,
                "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
                _ => false,
            };
            scheme
                && url.username().is_empty()
                && url.password().is_none_or(str::is_empty)
                && url.path() == "/"
                && url.query().is_none_or(str::is_empty)
                && url.fragment().is_none_or(str::is_empty)
        })
        .map(|url| url.origin().ascii_serialization())
        .ok_or_else(|| {
            CliError::new(
                "HUB_INVALID_ORIGIN",
                "Hub URL must be an HTTPS origin without credentials, path, query, or hash. \
                 HTTP is allowed only for localhost, 127.0.0.1, or [::1].",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_origin_is_https_or_on_this_computer() {
        for (value, origin) in [
            ("https://hub.example.org", "https://hub.example.org"),
            ("https://Hub.example.org:443/", "https://hub.example.org"),
            ("http://localhost:3000", "http://localhost:3000"),
            ("http://[::1]:3000/", "http://[::1]:3000"),
        ] {
            assert_eq!(normalize_origin(value).as_deref(), Ok(origin));
        }
        for value in [
            "hub.example.org",
            "http://hub.example.org",
            "ftp://localhost",
            "https://me@hub.example.org",
            "https://hub.example.org/api",
            "https://hub.example.org/?a",
            "https://hub.example.org/#a",
        ] {
            let error = normalize_origin(value).expect_err(value);
            assert_eq!(error.code, "HUB_INVALID_ORIGIN");
        }
    }

    #[test]
    fn logins_are_kept_per_hub_and_one_is_active() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let store = Credentials {
            path: home.path().join("home/hub-credentials.json"),
        };
        let login = |origin: &str, credential: &str| Login {
            origin: origin.into(),
            credential: credential.into(),
        };
        assert_eq!(store.active()?, None);
        store.logout_active()?;
        assert!(!store.path.exists());
        let (one, two) = ("https://one.example", "https://two.example");
        store.save(login(one, "old"))?;
        store.save(login(two, "second"))?;
        store.save(login(one, "new"))?;
        assert_eq!(store.active()?, Some(login(one, "new")));
        assert_eq!(store.get(two)?, Some(login(two, "second")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&store.path)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.logout_active()?;
        assert_eq!(store.active()?, None);
        assert_eq!(store.get(one)?, None);
        assert_eq!(
            std::fs::read_to_string(&store.path)?,
            "{\n  \"version\": 1,\n  \"activeOrigin\": null,\n  \"credentials\": [\n    {\n      \
             \"origin\": \"https://two.example\",\n      \"credential\": \"second\"\n    }\n  ]\n}\n"
        );
        for broken in [
            "",
            r#"{"version":2,"activeOrigin":null,"credentials":[]}"#,
            r#"{"version":1,"activeOrigin":"https://one.example","credentials":[]}"#,
            r#"{"version":1,"activeOrigin":null,"credentials":[{"origin":"https://one.example/","credential":"a"}]}"#,
        ] {
            std::fs::write(&store.path, broken)?;
            let error = store.active().expect_err(broken);
            assert_eq!(error.code, "HUB_CREDENTIALS_INVALID");
        }
        Ok(())
    }
}
