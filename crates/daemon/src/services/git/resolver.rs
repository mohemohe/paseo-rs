//! Daemon-local caches. Only the per-key lock is held across CLI calls.
use super::{
    GH_AUTH_TTL,
    forge::{ForgeAuthState, ForgeTarget, GhCli, direct_target},
    gitlab, ssh_alias,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(super) const RETRY: Duration = Duration::from_secs(60);
type Cell<T> = Arc<Mutex<Option<(Instant, T)>>>;

struct Cache<T>(Mutex<HashMap<String, (Instant, Cell<T>)>>);

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}
impl<T: Clone> Cache<T> {
    fn get(&self, key: &str, valid: impl Fn(&T, Duration) -> bool, load: impl FnOnce() -> T) -> T {
        let cell = {
            let mut entries = self.0.lock().expect("forge cache");
            if entries.len() >= 512
                && !entries.contains_key(key)
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest);
            }
            let entry = entries
                .entry(key.to_owned())
                .or_insert_with(|| (Instant::now(), Arc::default()));
            entry.0 = Instant::now();
            entry.1.clone()
        };
        let mut cached = cell.lock().expect("forge cache entry");
        if let Some((at, value)) = &*cached
            && valid(value, at.elapsed())
        {
            return value.clone();
        }
        let value = load();
        *cached = Some((Instant::now(), value.clone()));
        value
    }
}

type Alias = Arc<OnceLock<Option<String>>>;
#[derive(Default)]
pub(super) struct Resolver {
    aliases: Mutex<HashMap<String, Alias>>,
    probes: Cache<Option<ForgeTarget>>,
    auth: Cache<ForgeAuthState>,
    parents: Cache<Option<Option<String>>>,
}

fn probe_key(host: &str, base: Option<&str>, repo: Option<&str>) -> String {
    match (base, repo) {
        (Some(base), _) => base.to_owned(),
        // SSH probes accept a login only when the repository is reachable there.
        (None, Some(repo)) => format!("ssh\0{host}\0{repo}"),
        (None, None) => host.to_owned(),
    }
}

impl Resolver {
    pub fn invalidate_auth(&self, host: &str) {
        self.auth.0.lock().expect("auth cache").remove(host);
    }
    pub fn github_auth(&self, gh: &GhCli<'_>) -> ForgeAuthState {
        self.auth.get(
            gh.host,
            |state, age| *state == ForgeAuthState::Authenticated && age < GH_AUTH_TTL,
            || gh.auth_state(),
        )
    }

    pub fn parent(&self, gh: &GhCli<'_>, url: &str) -> Option<Option<String>> {
        self.parents.get(
            &format!("github\0{url}"),
            |result, age| result.is_some() || age < RETRY,
            || {
                gh.reference_repository(&super::forge::origin_repo(url)?)
                    .ok()
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resolve(
        &self,
        url: &str,
        target: ForgeTarget,
        gh: &Path,
        glab: &Path,
        tea: &Path,
        ssh: &Path,
        cwd: &Path,
    ) -> ForgeTarget {
        let ForgeTarget::Unresolved { host } = &target else {
            return target;
        };
        let mut resolved = host.clone();
        if !url.contains("://")
            || url
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.trim().eq_ignore_ascii_case("ssh"))
        {
            let alias = self
                .aliases
                .lock()
                .expect("ssh aliases")
                .entry(host.clone())
                .or_default()
                .clone();
            if let Some(name) = alias.get_or_init(|| ssh_alias::resolve(ssh, host)) {
                resolved = name.clone();
                let direct = direct_target(resolved.clone());
                if !matches!(direct, ForgeTarget::Unresolved { .. }) {
                    return direct;
                }
            }
        }
        let base = super::gitea::remote_base(url);
        let repo = super::forge::gitea_repo(url);
        self.probes
            .get(
                &probe_key(&resolved, base.as_deref(), repo.as_deref()),
                |result, age| result.is_some() || age < RETRY,
                || {
                    let cli = GhCli {
                        program: gh,
                        cwd,
                        host: &resolved,
                    };
                    let (github, gitlab, family) = std::thread::scope(|scope| {
                        let family = scope.spawn(|| super::gitea::probe(tea, cwd, &resolved, url));
                        let lab = scope.spawn(|| gitlab::auth_state(glab, cwd, &resolved));
                        (
                            self.github_auth(&cli) == ForgeAuthState::Authenticated,
                            matches!(lab.join(), Ok(ForgeAuthState::Authenticated)),
                            family.join().ok().flatten(),
                        )
                    });
                    match (github, gitlab, family) {
                        (false, false, Some(brand)) => Some(ForgeTarget::Gitea {
                            web_host: resolved.clone(),
                            brand,
                        }),
                        (true, false, None) => Some(ForgeTarget::GitHub {
                            web_host: resolved.clone(),
                        }),
                        (false, true, None) => Some(ForgeTarget::GitLab {
                            web_host: resolved.clone(),
                        }),
                        _ => None,
                    }
                },
            )
            .unwrap_or(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_cache_is_per_installation() {
        let key = |url| {
            let base = super::super::gitea::remote_base(url);
            let repo = super::super::forge::gitea_repo(url);
            probe_key("h", base.as_deref(), repo.as_deref())
        };
        let root = key("https://h/o/r");
        assert_eq!(root, key("https://h:443/other/repo.git"));
        assert_ne!(root, key("https://h:3000/o/r"));
        assert_ne!(root, key("https://h/gitea/o/r"));
    }

    #[test]
    fn ssh_probe_cache_is_per_repository() {
        let key = |url| {
            let base = super::super::gitea::remote_base(url);
            let repo = super::super::forge::gitea_repo(url);
            probe_key("h", base.as_deref(), repo.as_deref())
        };
        let gitea = key("git@h:gitea/one.git");
        let forgejo = key("git@h:forgejo/two.git");
        assert_ne!(gitea, forgejo);
        assert_ne!(gitea, key("h"));
        assert_eq!(key("ssh://git@h/gitea/one.git"), gitea);
    }
}
