//! The workspaces, agents and projects last listed by the manager (upstream `replica-cache`),
//! drawn at once at the next start and replaced when the host has answered.

use super::*;
use paseo_protocol::workspace::WorkspaceProjectDescriptor;
use serde::{Deserialize, Serialize};

/// Bumped when a change of the saved types would make old files show something wrong.
const VERSION: u32 = 1;
/// How long after a change the lists are saved. Agents that work change them all the time.
const SAVE_DELAY: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    server_id: String,
    workspaces: Vec<WorkspaceDescriptor>,
    agents: Vec<(AgentSnapshot, Option<ProjectPlacement>)>,
    projects: Vec<WorkspaceProjectDescriptor>,
}

fn file(home: &Path) -> PathBuf {
    crate::preferences::PreferenceStore::cache_dir(home).join("directory.json")
}

pub(super) fn load(home: &Path, lang: &LangHandle) -> Option<BridgeEvent> {
    let saved: Saved = serde_json::from_slice(&std::fs::read(file(home)).ok()?).ok()?;
    if saved.version != VERSION || saved.workspaces.is_empty() && saved.projects.is_empty() {
        return None;
    }
    let mut directory = listed(saved.server_id, lang, saved.workspaces, saved.agents);
    directory.prs.observe(&directory.workspaces);
    Some(BridgeEvent::SavedDirectory {
        timelines: timeline_cache::directory(home, &directory.server_id),
        workspaces: directory_snapshot(&directory),
        projects: listed_projects(&directory, saved.projects.iter()),
        server_id: directory.server_id,
    })
}

/// The directory of a host as it was listed once, without a connection that keeps it.
pub(super) fn listed(
    server_id: String,
    lang: &LangHandle,
    workspaces: Vec<WorkspaceDescriptor>,
    agents: Vec<(AgentSnapshot, Option<ProjectPlacement>)>,
) -> DirectoryState {
    let none = || DirectorySubscription {
        request_id: String::new(),
        requested_id: None,
        subscription_id: None,
        next_page: None,
        continued: false,
    };
    let mut directory = DirectoryState::new(none(), none());
    directory.lang = lang.clone();
    directory.server_id = server_id;
    let workspaces = workspaces.into_iter();
    directory.workspaces = workspaces.map(|own| (own.id.clone(), own)).collect();
    let agents = agents.into_iter();
    directory.agents = agents
        .map(|(snapshot, project)| {
            let record = BridgeAgentRecord { snapshot, project };
            (record.snapshot.id.clone(), record)
        })
        .collect();
    directory
}

/// When and where the lists of a connection are saved.
pub(super) struct Saving {
    home: PathBuf,
    due: Option<time::Instant>,
}

impl Saving {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
            due: None,
        }
    }
}

impl DirectoryState {
    pub(super) fn changed(&mut self) {
        if let Some(saving) = &mut self.saving {
            saving
                .due
                .get_or_insert_with(|| time::Instant::now() + SAVE_DELAY);
        }
    }

    /// Writes the lists when a change of them is old enough.
    pub(super) fn save_due(&mut self) {
        let due = self.saving.as_ref().and_then(|saving| saving.due);
        if due.is_some_and(|due| due <= time::Instant::now())
            && let Some(write) = self.save()
        {
            tokio::task::spawn_blocking(write);
        }
    }

    /// What writes the lists, when they changed since the last time.
    pub(super) fn save(&mut self) -> Option<impl FnOnce() + Send + 'static> {
        if !self.ready() {
            return None;
        }
        let saving = self.saving.as_mut()?;
        saving.due.take()?;
        let path = file(&saving.home);
        let agents = self.agents.values();
        let saved = Saved {
            version: VERSION,
            server_id: self.server_id.clone(),
            workspaces: self.workspaces.values().cloned().collect(),
            agents: agents
                .map(|own| (own.snapshot.clone(), own.project.clone()))
                .collect(),
            projects: self.projects.rows.values().cloned().collect(),
        };
        Some(move || {
            let written = serde_json::to_vec(&saved)
                .map_err(io::Error::from)
                .and_then(|json| paseo_core::write_private_file_atomic(&path, json));
            if let Err(error) = written {
                eprintln!("could not save the list of workspaces: {error}");
            }
        })
    }
}
