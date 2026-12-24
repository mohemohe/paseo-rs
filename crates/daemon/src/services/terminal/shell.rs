//! The environment that ties a terminal to its daemon: the Paseo CLI its agent hooks run, the
//! credentials they report with, and the zsh integration (upstream `buildTerminalEnvironment`).

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use paseo_core::private_files::{ensure_private_directory, write_private_file_atomic};
use portable_pty::CommandBuilder;

const ZSHENV: &str = include_str!("zsh/zshenv");
const ZSH_INTEGRATION: &str = include_str!("zsh/paseo-integration.zsh");

/// What every terminal of this daemon is told about it.
pub(crate) struct Host {
    /// Where agent hooks report; `None` when no loopback listener serves them.
    pub(crate) activity_url: Option<String>,
    pub(crate) cli: Option<PathBuf>,
    zsh: ZshIntegration,
}

impl Host {
    pub(crate) fn new(activity_url: Option<String>) -> Self {
        Self {
            activity_url,
            cli: cli_path(),
            zsh: ZshIntegration(
                std::env::temp_dir().join(format!("paseo-zsh-{}", uuid::Uuid::new_v4())),
            ),
        }
    }

    /// Runs last: it extends the `PATH` and `ZDOTDIR` the terminal would otherwise start with.
    pub(super) fn apply(&self, builder: &mut CommandBuilder, program: &str, token: &str) {
        builder.env("PASEO_ACTIVITY_TOKEN", token);
        // A daemon started from a Paseo terminal inherits that terminal's reporting address.
        builder.env_remove("PASEO_TERMINAL_ACTIVITY_URL");
        builder.env_remove("PASEO_HOOK_CLI");
        if let Some(url) = &self.activity_url {
            builder.env("PASEO_TERMINAL_ACTIVITY_URL", url);
        }
        if let Some(cli) = &self.cli {
            if let Some(path) = cli
                .parent()
                .and_then(|dir| prepend_path(builder.get_env("PATH"), dir))
            {
                builder.env("PATH", path);
            }
            builder.env("PASEO_HOOK_CLI", cli);
        }
        if Path::new(program)
            .file_name()
            .is_some_and(|name| name == "zsh")
        {
            match self.zsh.prepare() {
                Ok(dir) => {
                    let original = builder.get_env("ZDOTDIR").map(OsString::from);
                    builder.env("PASEO_ZSH_ZDOTDIR", original.unwrap_or_default());
                    builder.env("ZDOTDIR", dir);
                }
                Err(error) => {
                    tracing::warn!(%error, "Failed to prepare the zsh integration");
                }
            }
        }
    }
}

fn prepend_path(current: Option<&std::ffi::OsStr>, dir: &Path) -> Option<OsString> {
    let current = current.unwrap_or_default();
    let rest = std::env::split_paths(current)
        .filter(|entry| !entry.as_os_str().is_empty() && entry != dir);
    std::env::join_paths(std::iter::once(dir.to_owned()).chain(rest)).ok()
}

/// `PASEO_CLI`, else the command shipped beside this executable.
fn cli_path() -> Option<PathBuf> {
    if let Some(configured) = std::env::var("PASEO_CLI")
        .ok()
        .map(|path| path.trim().to_owned())
        .filter(|path| !path.is_empty())
    {
        return std::path::absolute(configured).ok();
    }
    bundled_cli()
}

pub(super) fn bundled_cli() -> Option<PathBuf> {
    let cli = std::env::current_exe()
        .ok()?
        .with_file_name(format!("paseo-rs{}", std::env::consts::EXE_SUFFIX));
    cli.is_file().then_some(cli)
}

/// The directory zsh starts from. Its `.zshenv` restores the user's own `ZDOTDIR` first.
struct ZshIntegration(PathBuf);

impl ZshIntegration {
    /// Written for each terminal: the system may clean its temporary directory meanwhile.
    fn prepare(&self) -> io::Result<&Path> {
        ensure_private_directory(&self.0)?;
        write_private_file_atomic(&self.0.join(".zshenv"), ZSHENV)?;
        write_private_file_atomic(&self.0.join("paseo-integration.zsh"), ZSH_INTEGRATION)?;
        Ok(&self.0)
    }
}

impl Drop for ZshIntegration {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_get_the_cli_and_the_zsh_integration() {
        let path = |dirs: &[&str]| std::env::join_paths(dirs).unwrap();
        let mut host = Host::new(Some("http://127.0.0.1:1/api/terminal-activity".into()));
        host.cli = Some("/opt/paseo/paseo-rs".into());
        let mut builder = CommandBuilder::new("/bin/zsh");
        builder.env("PATH", path(&["/usr/bin", "/opt/paseo", "/bin"]));
        builder.env("ZDOTDIR", "/home/me/zsh");
        host.apply(&mut builder, "/bin/zsh", "secret");
        let env = |name: &str| {
            builder
                .get_env(name)
                .map(|value| value.to_str().unwrap().to_owned())
        };
        assert_eq!(
            builder.get_env("PATH").unwrap(),
            path(&["/opt/paseo", "/usr/bin", "/bin"])
        );
        assert_eq!(
            env("PASEO_HOOK_CLI").as_deref(),
            Some("/opt/paseo/paseo-rs")
        );
        assert_eq!(env("PASEO_ACTIVITY_TOKEN").as_deref(), Some("secret"));
        assert_eq!(env("PASEO_ZSH_ZDOTDIR").as_deref(), Some("/home/me/zsh"));
        let dir = PathBuf::from(env("ZDOTDIR").unwrap());
        assert!(dir.join(".zshenv").is_file());
        drop(host);
        assert!(!dir.exists());

        let host = Host::new(None);
        let mut builder = CommandBuilder::new("bash");
        builder.env("PASEO_TERMINAL_ACTIVITY_URL", "http://outer");
        builder.env_remove("ZDOTDIR");
        host.apply(&mut builder, "bash", "secret");
        assert_eq!(builder.get_env("PASEO_TERMINAL_ACTIVITY_URL"), None);
        assert_eq!(builder.get_env("ZDOTDIR"), None);
    }
}
