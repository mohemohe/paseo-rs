use paseo_core::config::ServicePortAllocation;
use std::{collections::HashSet, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

pub(super) struct Allocator<'a> {
    pub policy: Option<&'a ServicePortAllocation>,
    pub cwd: &'a str,
    pub workspace_id: &'a str,
    #[cfg(test)]
    pub available_port: Option<u16>,
    pub branch: &'a str,
}

impl Allocator<'_> {
    pub async fn allocate(&self, name: &str, reserved: &HashSet<u16>) -> Result<u16, String> {
        if let Some(program) = self.policy.and_then(|p| p.port_script.as_deref()) {
            let prefix = format!("Service port script '{program}'");
            let args = [name, self.workspace_id, self.branch, self.cwd];
            let mut cmd = Command::new(program);
            paseo_core::bounded_command::configure_background_command(cmd.as_std_mut());
            cmd.current_dir(self.cwd)
                .args(args)
                .env_remove("BASH_ENV")
                .env_remove("PASEO_PASSWORD")
                .envs(
                    [
                        "PASEO_SCRIPTNAME",
                        "PASEO_WORKSPACE_ID",
                        "PASEO_BRANCH_NAME",
                        "PASEO_WORKTREE_PATH",
                    ]
                    .into_iter()
                    .zip(args),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let output = timeout(Duration::from_secs(10), run(cmd))
                .await
                .map_err(|_| format!("{prefix} failed: timed out"))?
                .map_err(|e| format!("{prefix} failed: {e}"))?;
            let output = output.trim();
            if output.is_empty() || !output.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{prefix} must print exactly one TCP port"));
            }
            let port = output
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("{prefix} returned invalid TCP port '{output}'"))?;
            if reserved.contains(&port) {
                return Err(format!("{prefix} returned reserved port {port}"));
            }
            return Ok(port);
        }
        if let Some(range) = self.policy.and_then(|p| p.range.as_deref()) {
            let (start, end) = range
                .split_once('-')
                .and_then(|(a, b)| Some((a.parse::<u16>().ok()?, b.parse::<u16>().ok()?)))
                .filter(|&(a, b)| a > 0 && a <= b)
                .ok_or_else(|| format!("Invalid service port range '{range}'"))?;
            let pivot =
                start + (uuid::Uuid::new_v4().as_u128() % u128::from(end - start + 1)) as u16;
            for port in (pivot..=end).chain(start..pivot) {
                if reserved.contains(&port) {
                    continue;
                }
                #[cfg(test)]
                if self.available_port == Some(port) {
                    return Ok(port);
                }
                if tokio::net::TcpListener::bind(("127.0.0.1", port))
                    .await
                    .is_ok()
                {
                    return Ok(port);
                }
            }
            return Err(format!(
                "No available service port in configured range {start}-{end}"
            ));
        }
        super::scripts::free_port()
    }
}

async fn bounded(stream: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    if stream.take(1025).read_to_end(&mut bytes).await? > 1024 {
        return Err(std::io::Error::other("maxBuffer length exceeded"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn run(mut cmd: Command) -> std::io::Result<String> {
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, out, err) = tokio::try_join!(child.wait(), bounded(stdout), bounded(stderr))?;
    if !status.success() {
        return Err(std::io::Error::other(format!("{status}: {}", err.trim())));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn occupied_or_reserved_range_fails() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let policy = ServicePortAllocation {
            range: Some(format!("{port}-{port}")),
            port_script: None,
        };
        let a = Allocator {
            policy: Some(&policy),
            cwd: ".",
            available_port: None,
            workspace_id: "id",
            branch: "",
        };
        assert!(
            a.allocate("web", &HashSet::new())
                .await
                .unwrap_err()
                .contains("No available")
        );
        drop(listener);
        assert!(a.allocate("web", &HashSet::from([port])).await.is_err());
        assert!(bounded(&[0; 1025][..]).await.is_err());
    }
}
