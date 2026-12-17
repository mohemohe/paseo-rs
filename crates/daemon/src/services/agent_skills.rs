//! Paseo v0.20.3 orchestration skills. Only catalog names become filesystem paths.
use paseo_core::{
    config::AgentSkillSelection as Stored, read_persisted_config, save_persisted_config,
};
use paseo_protocol::{
    AgentSkillOperation, AgentSkillOperationKind as Kind, AgentSkillSelection as Selection,
    AgentSkillsConfirmation, AgentSkillsImportPayload, AgentSkillsSavePayload,
    AgentSkillsState as State, AgentSkillsStatusPayload as Status,
    SessionInboundMessage as Request, SessionOutboundMessage as Response,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, RwLock};

const MANIFEST: &str = ".paseo-managed-files.json";
const SKILL: &str = "SKILL.md";

macro_rules! bundle {
 ($($name:literal),*) => {[$(($name,include_bytes!(concat!("../../assets/agent-skills/",$name,"/SKILL.md")).as_slice())),*]};
}
const BUNDLE: &[(&str, &[u8])] = &bundle!(
    "paseo",
    "paseo-advisor",
    "paseo-committee",
    "paseo-handoff",
    "paseo-help",
    "paseo-plugin"
);
const RETIRED: &[&str] = &[
    "paseo-chat",
    "paseo-epic",
    "paseo-loop",
    "paseo-orchestrate",
    "paseo-orchestrator",
];

fn catalog() -> BTreeMap<&'static str, Option<&'static [u8]>> {
    BUNDLE
        .iter()
        .map(|&(name, data)| (name, Some(data)))
        .chain(RETIRED.iter().map(|&name| (name, None)))
        .collect()
}

fn normalize(selection: Selection) -> Selection {
    match selection {
        Selection::All => Selection::All,
        Selection::Custom { skills } => {
            let mut skills: Vec<_> = skills
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            skills.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            skills.dedup();
            Selection::Custom { skills }
        }
    }
}

#[derive(Clone)]
pub(crate) struct AgentSkills {
    config_home: PathBuf,
    home: Option<PathBuf>,
    queue: Arc<Mutex<()>>,
    config_gate: Arc<RwLock<()>>,
}

impl AgentSkills {
    pub(crate) fn new(
        config_home: PathBuf,
        home: Option<PathBuf>,
        config_gate: Arc<RwLock<()>>,
    ) -> Self {
        Self {
            config_home,
            home,
            queue: Arc::new(Mutex::new(())),
            config_gate,
        }
    }

    pub(crate) async fn handle(&self, request: Request) -> Result<Response, String> {
        self.enqueue(request, false).await
    }

    pub(crate) async fn auto_update(&self) -> Result<(), String> {
        let request = Request::AgentSkillsReconcile {
            request_id: String::new(),
        };
        self.enqueue(request, true).await.map(|_| ())
    }

    async fn enqueue(&self, request: Request, drift_only: bool) -> Result<Response, String> {
        let service = self.clone();
        // The blocking task owns both guards even if its requester disconnects.
        let queue = self.queue.clone().lock_owned().await;
        let config = if matches!(
            request,
            Request::AgentSkillsSaveSelection { .. }
                | Request::AgentSkillsImportLegacySelection { .. }
        ) {
            Some(self.config_gate.clone().write_owned().await)
        } else {
            None
        };
        tokio::task::spawn_blocking(move || {
            let _guards = (queue, config);
            service.run(request, drift_only).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn run(
        &self,
        request: Request,
        drift_only: bool,
    ) -> Result<Response, Box<dyn std::error::Error>> {
        let mut config = read_persisted_config(&self.config_home, true)?;
        let saved = config
            .agents
            .as_ref()
            .and_then(|a| a.skills.as_ref())
            .and_then(|s| s.selection.clone());
        let unset = saved.is_none();
        let previous = match saved {
            Some(Stored::Custom { skills }) => normalize(Selection::Custom { skills }),
            _ => Selection::All,
        };
        let mut persist = |selection: &Selection| {
            let stored = match selection {
                Selection::All => Stored::All {},
                Selection::Custom { skills } => Stored::Custom {
                    skills: skills.clone(),
                },
            };
            config
                .agents
                .get_or_insert_default()
                .skills
                .get_or_insert_default()
                .selection = Some(stored);
            save_persisted_config(&self.config_home, &config)
        };
        if let Request::AgentSkillsImportLegacySelection {
            request_id,
            selection,
        } = request
        {
            let selection = if unset {
                let next = normalize(selection);
                persist(&next)?;
                next
            } else {
                previous
            };
            return Ok(Response::AgentSkillsImportLegacySelectionResponse {
                payload: Box::new(AgentSkillsImportPayload {
                    request_id,
                    selection,
                    imported: unset,
                }),
            });
        }
        let targets = Targets::new(self.home.as_deref().ok_or("cannot resolve skills home")?);
        Ok(match request {
            Request::AgentSkillsGetStatus { request_id } => {
                Response::AgentSkillsGetStatusResponse {
                    payload: Box::new(targets.scan(request_id, previous)?),
                }
            }
            Request::AgentSkillsReconcile { request_id } => {
                let plan = targets.scan(request_id, previous)?;
                let status = if drift_only && plan.state != State::Drift {
                    plan
                } else {
                    targets.apply(plan, false)?
                };
                Response::AgentSkillsReconcileResponse {
                    payload: Box::new(status),
                }
            }
            Request::AgentSkillsUninstall { request_id } => {
                attempt_all(catalog().keys().map(|name| targets.remove(name)))?;
                Response::AgentSkillsUninstallResponse {
                    payload: Box::new(targets.scan(request_id, previous)?),
                }
            }
            Request::AgentSkillsSaveSelection {
                request_id,
                selection,
                confirmed_removals,
            } => {
                let plan = targets.scan(request_id, normalize(selection))?;
                let removals: Vec<_> = plan
                    .ops
                    .iter()
                    .filter(|op| op.kind == Kind::Delete)
                    .map(|op| op.name.clone())
                    .collect();
                let confirmed = confirmed_removals.unwrap_or_default();
                let (status, confirmation_required) = if removals
                    .iter()
                    .any(|name| !confirmed.iter().any(|s| s.trim() == name))
                {
                    (
                        targets.scan(plan.request_id, previous)?,
                        Some(AgentSkillsConfirmation { removals }),
                    )
                } else {
                    let status = targets.apply(plan, true)?;
                    if !status.ops.is_empty() {
                        return Err("skills changed during save".into());
                    }
                    persist(&status.selection)?;
                    (status, None)
                };
                Response::AgentSkillsSaveSelectionResponse {
                    payload: Box::new(AgentSkillsSavePayload {
                        status,
                        confirmation_required: confirmation_required.into(),
                    }),
                }
            }
            _ => unreachable!("router dispatches only skill requests"),
        })
    }
}

struct Targets {
    active: [PathBuf; 3],
    legacy: PathBuf,
}

impl Targets {
    fn new(home: &Path) -> Self {
        Self {
            active: [".agents/skills", ".claude/skills", ".gemini/config/skills"]
                .map(|p| home.join(p)),
            legacy: home.join(".codex/skills"),
        }
    }
    fn distinct_legacy(&self, name: &str) -> bool {
        if self.legacy.join(name).is_symlink() {
            return false;
        }
        let Ok(path) = self.legacy.join(name).canonicalize() else {
            return false;
        };
        !self
            .active
            .iter()
            .any(|root| root.join(name).canonicalize().ok().as_ref() == Some(&path))
    }

    fn scan(&self, request_id: String, selection: Selection) -> io::Result<Status> {
        let mut installed = vec![];
        let mut ops = vec![];
        let mut any = false;
        for (name, data) in catalog() {
            let active = self.active.each_ref().map(|root| root.join(name));
            let active: Vec<_> = active.into_iter().filter(|dir| !dir.is_symlink()).collect();
            let legacy = self.legacy.join(name);
            let present =
                (!legacy.is_symlink() && legacy.is_dir()) || active.iter().any(|dir| dir.is_dir());
            if present {
                installed.push(name.to_owned());
                any |= data.is_some();
            }
            let desired = data.filter(|_| match &selection {
                Selection::All => true,
                Selection::Custom { skills } => skills.iter().any(|s| s == name),
            });
            let kind = if let Some(bytes) = desired {
                if active.iter().any(|dir| !dir.is_dir()) {
                    Kind::Add
                } else if active
                    .iter()
                    .any(|dir| fs::read(dir.join(SKILL)).as_deref().ok() != Some(bytes))
                    || (self.distinct_legacy(name) && manifest(&legacy)?.is_some())
                {
                    Kind::Update
                } else {
                    continue;
                }
            } else if present {
                Kind::Delete
            } else {
                continue;
            };
            ops.push(AgentSkillOperation {
                kind,
                name: name.to_owned(),
            });
        }
        let state = if !any {
            State::NotInstalled
        } else if ops.is_empty() {
            State::UpToDate
        } else {
            State::Drift
        };
        Ok(Status {
            request_id,
            state,
            ops,
            installed,
            available: BUNDLE.iter().map(|(n, _)| n.to_string()).collect(),
            selection,
        })
    }

    fn apply(&self, plan: Status, delete: bool) -> io::Result<Status> {
        let names = catalog();
        attempt_all(
            plan.ops
                .iter()
                .filter(|op| op.kind != Kind::Delete)
                .map(|op| {
                    let data = names[op.name.as_str()].expect("write requires bundled skill");
                    attempt_all(
                        self.active
                            .iter()
                            .map(|root| sync(&root.join(&op.name), Some(data))),
                    )?;
                    if self.distinct_legacy(&op.name) {
                        sync(&self.legacy.join(&op.name), None)?;
                    }
                    Ok(())
                }),
        )?;
        if delete {
            attempt_all(
                plan.ops
                    .iter()
                    .filter(|op| op.kind == Kind::Delete)
                    .map(|op| self.remove(&op.name)),
            )?;
        }
        self.scan(plan.request_id, plan.selection)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        attempt_all(self.active.iter().chain([&self.legacy]).map(|root| {
            let path = root.join(name);
            match fs::symlink_metadata(&path) {
                Ok(info) if info.is_dir() => fs::remove_dir_all(path),
                Ok(_) => Ok(()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }))
    }
}

// Keep attempting healthy targets after a failure, returning the first error.
fn attempt_all(results: impl Iterator<Item = io::Result<()>>) -> io::Result<()> {
    let mut first = Ok(());
    for result in results {
        first = first.and(result);
    }
    first
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    version: u8,
    files: BTreeMap<String, String>,
}

fn checked_path(dir: &Path, rel: &str) -> io::Result<PathBuf> {
    let mut path = dir.to_owned();
    for component in Path::new(rel).components() {
        let Component::Normal(part) = component else {
            return Err(io::Error::other("invalid managed path"));
        };
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_symlink() => {
                return Err(io::Error::other(format!(
                    "managed path is a symlink: {}",
                    path.display()
                )));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(path)
}

fn manifest(dir: &Path) -> io::Result<Option<Manifest>> {
    let path = checked_path(dir, MANIFEST)?;
    Ok(fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok())
        .filter(|m| m.version == 1))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_changed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if fs::read(path).as_deref().ok() != Some(bytes) {
        fs::write(path, bytes)?;
    }
    Ok(())
}

/// None retires only unchanged, previously managed files in the legacy root.
fn sync(dir: &Path, data: Option<&[u8]>) -> io::Result<()> {
    // Configured roots may alias one another, but a linked skill belongs to the user.
    match fs::symlink_metadata(dir) {
        Ok(info) if info.is_symlink() => return Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if data.is_some() {
        fs::create_dir_all(dir)?;
    } else if !fs::symlink_metadata(dir)?.is_dir() {
        return Ok(());
    }
    let previous = manifest(dir)?;
    let mut obsolete = vec![];
    if let Some(old) = previous {
        for (rel, digest) in old.files {
            if rel == MANIFEST || (data.is_some() && rel == SKILL) {
                continue;
            }
            obsolete.push((checked_path(dir, &rel)?, digest));
        }
    } else if data.is_none() {
        return Ok(());
    }
    if let Some(bytes) = data {
        write_changed(&checked_path(dir, SKILL)?, bytes)?;
    }
    for (path, digest) in obsolete {
        if fs::read(&path).is_ok_and(|bytes| hash(&bytes) == digest) {
            fs::remove_file(&path)?;
            for parent in path.ancestors().skip(1).take_while(|p| *p != dir) {
                if fs::remove_dir(parent).is_err() {
                    break;
                }
            }
        }
    }
    let path = dir.join(MANIFEST);
    if let Some(bytes) = data {
        let next = Manifest {
            version: 1,
            files: BTreeMap::from([(SKILL.to_owned(), hash(bytes))]),
        };
        write_changed(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&next)?).as_bytes(),
        )
    } else {
        fs::remove_file(path)?;
        match fs::remove_dir(dir) {
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
            result => result,
        }
    }
}
