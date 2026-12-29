//! Versioned JSON store for projects, workspaces, agents, schedules, and script trust.
//!
//! Ordinary lists skip unreadable entries with a warning. Direct reads and
//! inventories for destructive operations report errors.
//! Files hold `{"version":1,"data":{...}}`. Writes are atomic (temp file in the
//! same directory, fsync, rename), created 0600, and never follow symlinks.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dgc_protocol::ids::{AgentId, ProjectId, ScheduleId, WorkspaceId};
use dgc_protocol::model::{Agent, Project, Schedule, Workspace};
use dgc_protocol::review::{Evidence, Finding, TurnChange};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::paths::{ensure_private_dir, open_owned_dir};
use crate::script::trust::TrustHistory;

/// Version written to, and the only one accepted from, entity files.
pub const STORE_VERSION: u32 = 1;

const PROJECTS_DIR: &str = "projects";
const WORKSPACES_DIR: &str = "workspaces";
const AGENTS_DIR: &str = "agents";
const PURGE_TRASH_PREFIX: &str = ".purging-";
const RUNS_DIR: &str = "runs";

/// Keep the most recent entry at the original path in the JSON envelope.
/// Existing one-check records read as an empty previous list.
#[derive(serde::Deserialize, Serialize)]
struct CheckHistory {
    #[serde(flatten)]
    latest: Evidence,
    #[serde(default)]
    previous: Vec<Evidence>,
}

#[derive(serde::Deserialize, Serialize)]
pub(crate) struct ReviewLink {
    #[serde(default)]
    pub reviewed_turn: Option<dgc_protocol::ids::TurnId>,
    pub target_id: AgentId,
    pub target_turn_id: dgc_protocol::ids::TurnId,
    pub reviewer_turn_id: dgc_protocol::ids::TurnId,
    pub snapshot: String,
}

/// Private evidence, never sent over the run RPC. Each attempt owns a fresh agent.
#[derive(serde::Deserialize, Serialize)]
pub(crate) struct RunProcess {
    pub agent_id: AgentId,
    pub attempt_id: dgc_protocol::ids::AttemptId,
    pub turn_id: dgc_protocol::ids::TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<dgc_protocol::ids::ResumeId>,
    pub spawn: crate::spawn_registry::ProviderSpawn,
}
// Keep the dispatch boundary in the same atomic write as next_run_at, but
// out of the public schedule RPC. The older record format had no timing field.
#[derive(Clone, Copy, Default, serde::Deserialize, Serialize)]
pub(crate) struct ScheduleTiming {
    pub consumed_through: Option<i64>,
}

#[derive(serde::Deserialize, Serialize)]
pub(crate) struct ScheduleRecord<T> {
    #[serde(flatten)]
    pub schedule: T,
    timing: Option<ScheduleTiming>,
}

impl ScheduleRecord<Schedule> {
    pub fn timing(&self) -> ScheduleTiming {
        // An older daemon may have advanced next_run_at just before a
        // crash, without recording the launch. Preserve that boundary.
        self.timing.unwrap_or_else(|| {
            let saved = self.schedule.next_run_at.map(|next| next.saturating_sub(1));
            // Old versions could already have rewound next_run_at. Only
            // late runs are unambiguous: manual runs always use at as due.
            let timed = self
                .schedule
                .recent_runs
                .iter()
                .filter(|run| run.scheduled_for < run.at)
                .map(|run| run.scheduled_for)
                .max();
            ScheduleTiming {
                consumed_through: saved.max(timed),
            }
        })
    }
}

const SCHEDULES_DIR: &str = "schedules";
const SCRIPT_TRUST_DIR: &str = "script-trust";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot read agent record {} ({kind})", name.to_string_lossy())]
    UnreadableAgent { name: OsString, kind: &'static str },
    #[error("record ID does not match its filename")]
    IdMismatch,
    #[error("store I/O error at {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("refusing to write through symlink {}", path.display())]
    Symlink { path: PathBuf },
    #[error("invalid store file {}: {source}", path.display())]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("store file {} has unsupported version {found} (expected {STORE_VERSION})", path.display())]
    UnsupportedVersion { path: PathBuf, found: u64 },
}

impl StoreError {
    /// Short, content-free label for logs.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::UnreadableAgent { kind, .. } => kind,
            Self::IdMismatch => "id_mismatch",
            Self::Io { .. } => "io",
            Self::Symlink { .. } => "symlink",
            Self::Json { .. } => "json",
            Self::UnsupportedVersion { .. } => "unsupported_version",
        }
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> StoreError + '_ {
    move |source| StoreError::Io {
        path: path.to_owned(),
        source,
    }
}

#[derive(Serialize)]
struct EnvelopeRef<'a, T> {
    version: u32,
    data: &'a T,
}

#[derive(serde::Deserialize)]
struct EnvelopeIn {
    version: u64,
    data: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct Store {
    state_dir: PathBuf,
    #[cfg(test)]
    pub(crate) purge_syncs: std::sync::Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) fail_purge_sync_at: std::sync::Arc<AtomicU64>,
}

pub(crate) enum CheckKey {
    Agent(AgentId),
    Verification(dgc_protocol::ids::TurnId),
}
impl CheckKey {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Agent(a) => a.as_str(),
            Self::Verification(t) => t.as_str(),
        }
    }
}

impl Store {
    /// Open the store under `state_dir`, creating it and the entity directories
    /// with mode 0700. Symlinked or foreign-owned directories are refused.
    pub fn open(state_dir: &Path) -> Result<Self, StoreError> {
        ensure_private_dir(state_dir).map_err(io_err(state_dir))?;
        for sub in [
            PROJECTS_DIR,
            WORKSPACES_DIR,
            AGENTS_DIR,
            RUNS_DIR,
            "deliveries",
            "workflows",
            "integrations",
            "receipts",
            "checks",
            "retention",
            SCHEDULES_DIR,
            SCRIPT_TRUST_DIR,
        ] {
            let dir = state_dir.join(sub);
            ensure_private_dir(&dir).map_err(io_err(&dir))?;
        }
        Ok(Self {
            state_dir: state_dir.to_owned(),
            #[cfg(test)]
            purge_syncs: Default::default(),
            #[cfg(test)]
            fail_purge_sync_at: Default::default(),
        })
    }

    fn file_path(&self, sub: &str, id: &str) -> PathBuf {
        // Ids are validated on construction (prefix + hex), so they cannot
        // contain path separators.
        self.state_dir.join(sub).join(format!("{id}.json"))
    }

    fn put<T: Serialize>(&self, sub: &str, id: &str, value: &T) -> Result<(), StoreError> {
        let path = self.file_path(sub, id);
        let bytes = serde_json::to_vec_pretty(&EnvelopeRef {
            version: STORE_VERSION,
            data: value,
        })
        .map_err(|source| StoreError::Json {
            path: path.clone(),
            source,
        })?;
        write_atomic(&path, &bytes)
    }

    fn get<T: DeserializeOwned>(&self, sub: &str, id: &str) -> Result<Option<T>, StoreError> {
        read_entity(&self.file_path(sub, id))
    }

    fn list<T: DeserializeOwned>(
        &self,
        sub: &str,
        id: fn(&T) -> &str,
    ) -> Result<Vec<T>, StoreError> {
        let dir = self.state_dir.join(sub);
        let files = entity_names(&dir, None)?;
        let mut out = Vec::with_capacity(files.len());
        for name in files {
            if let Some(value) = read_list_entry(&dir, &name, id) {
                out.push(value);
            }
        }
        Ok(out)
    }

    fn remove(&self, sub: &str, id: &str) -> Result<bool, StoreError> {
        let path = self.file_path(sub, id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(io_err(&path)(err)),
        }
    }

    pub fn put_project(&self, project: &Project) -> Result<(), StoreError> {
        self.put(PROJECTS_DIR, project.id.as_str(), project)
    }
    pub fn get_project(&self, id: &ProjectId) -> Result<Option<Project>, StoreError> {
        read_record(&self.file_path(PROJECTS_DIR, id.as_str()), |entry| {
            entry.id.as_str()
        })
    }
    pub fn list_projects(&self) -> Result<Vec<Project>, StoreError> {
        self.list(PROJECTS_DIR, |entry| entry.id.as_str())
    }
    /// Returns whether a file was removed.
    pub fn remove_project(&self, id: &ProjectId) -> Result<bool, StoreError> {
        self.remove(PROJECTS_DIR, id.as_str())
    }

    pub fn put_workspace(&self, workspace: &Workspace) -> Result<(), StoreError> {
        self.put(WORKSPACES_DIR, workspace.id.as_str(), workspace)
    }
    pub fn get_workspace(&self, id: &WorkspaceId) -> Result<Option<Workspace>, StoreError> {
        read_record(&self.file_path(WORKSPACES_DIR, id.as_str()), |entry| {
            entry.id.as_str()
        })
    }
    pub fn list_workspaces(&self) -> Result<Vec<Workspace>, StoreError> {
        self.list(WORKSPACES_DIR, |entry| entry.id.as_str())
    }
    /// An unreadable record could hide an active workspace of this project.
    pub(crate) fn list_workspaces_for_removal(&self) -> Result<Vec<Workspace>, StoreError> {
        let dir = self.state_dir.join(WORKSPACES_DIR);
        entity_names(&dir, None)?
            .into_iter()
            .map(|name| {
                let path = dir.join(name);
                read_record(&path, |w: &Workspace| w.id.as_str())?
                    .ok_or_else(|| io_err(&path)(io::ErrorKind::NotFound.into()))
            })
            .collect()
    }
    /// Returns whether a file was removed.
    pub fn remove_workspace(&self, id: &WorkspaceId) -> Result<bool, StoreError> {
        self.remove(WORKSPACES_DIR, id.as_str())
    }

    pub fn put_agent(&self, agent: &Agent) -> Result<(), StoreError> {
        self.put(AGENTS_DIR, agent.id.as_str(), agent)
    }
    pub fn get_agent(&self, id: &AgentId) -> Result<Option<Agent>, StoreError> {
        read_record(&self.file_path(AGENTS_DIR, id.as_str()), |a: &Agent| {
            a.id.as_str()
        })
        .map_err(|err| match err {
            StoreError::IdMismatch => StoreError::UnreadableAgent {
                name: format!("{id}.json").into(),
                kind: err.kind(),
            },
            other => other,
        })
    }
    pub fn list_agents(&self) -> Result<Vec<Agent>, StoreError> {
        Ok(self.list_agents_after(None)?.collect())
    }

    /// Read agent records lazily in ID order. The cursor also works when its
    /// record has been deleted. The returned iterator owns only the names.
    pub(crate) fn list_agents_after(
        &self,
        after: Option<&AgentId>,
    ) -> Result<impl Iterator<Item = Agent> + use<>, StoreError> {
        let dir = self.state_dir.join(AGENTS_DIR);
        let cursor = after.map(|id| OsString::from(format!("{id}.json")));
        let files = entity_names(&dir, cursor.as_deref())?;
        Ok(files
            .into_iter()
            .filter_map(move |name| read_list_entry(&dir, &name, |a: &Agent| a.id.as_str())))
    }

    pub(crate) fn list_agent_parent(&self, id: &AgentId) -> Option<AgentId> {
        self.get_agent(id).ok().flatten()?.parent_id
    }

    pub(crate) fn list_agents_for_purge(&self) -> Result<Vec<Agent>, StoreError> {
        let dir = self.state_dir.join(AGENTS_DIR);
        entity_names(&dir, None)?
            .into_iter()
            .filter_map(|name| {
                read_record(&dir.join(&name), |a: &Agent| a.id.as_str())
                    .map_err(|err| StoreError::UnreadableAgent {
                        name,
                        kind: err.kind(),
                    })
                    .transpose()
            })
            .collect()
    }
    fn owned_agents_dir(&self) -> Result<PathBuf, StoreError> {
        let agents = self.state_dir.join(AGENTS_DIR);
        open_owned_dir(&self.state_dir).map_err(io_err(&self.state_dir))?;
        open_owned_dir(&agents).map_err(io_err(&agents))?;
        Ok(agents)
    }

    /// Detach the agent's state directory to a trash path. The caller has
    /// excluded writers and syncs the agents directory before any record is
    /// unlinked.
    pub(crate) fn detach_agent_state(&self, id: &AgentId) -> Result<Option<PathBuf>, StoreError> {
        let agents = self.owned_agents_dir()?;
        let dir = agents.join(id.as_str());
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {
                let trash = agents.join(format!(
                    "{PURGE_TRASH_PREFIX}{id}-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                fs::rename(&dir, &trash).map_err(io_err(&dir))?;
                Ok(Some(trash))
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                fs::remove_file(&dir).map_err(io_err(&dir))?;
                Ok(None)
            }
            Ok(_) => Err(io_err(&dir)(io::Error::new(
                io::ErrorKind::NotADirectory,
                "agent state is not a directory",
            ))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io_err(&dir)(err)),
        }
    }

    /// Unlink the record after the detachment is durable. If the unlink fails,
    /// move the state directory back while the caller still holds the log lock.
    pub(crate) fn unlink_purged_agent(
        &self,
        id: &AgentId,
        trash: Option<&Path>,
    ) -> Result<(), StoreError> {
        if let Err(err) = self.remove_purged_record(id) {
            if let Some(trash) = trash
                && let Err(restore) = Self::restore_purge_trash(trash, id)
            {
                tracing::warn!(agent_id = %id, error_kind = restore.kind(), "could not restore staged agent state");
            }
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn purge_trash(&self) -> Result<Vec<PathBuf>, StoreError> {
        let dir = self.owned_agents_dir()?;
        let mut trash = Vec::new();
        for entry in fs::read_dir(&dir).map_err(io_err(&dir))? {
            let entry = entry.map_err(io_err(&dir))?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(PURGE_TRASH_PREFIX.as_bytes())
            {
                trash.push(entry.path());
            }
        }
        Ok(trash)
    }

    /// A staged directory whose original location is still absent might have
    /// been left by a crash before the record was unlinked.
    pub(crate) fn staged_agent(trash: &Path) -> Result<Option<AgentId>, StoreError> {
        let Some((id, nonce)) = trash
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(PURGE_TRASH_PREFIX))
            .and_then(|name| name.split_once('-'))
        else {
            return Ok(None);
        };
        let Ok(id) = id.parse::<AgentId>() else {
            return Ok(None);
        };
        if nonce.len() != 32
            || uuid::Uuid::parse_str(nonce).is_err()
            || !fs::symlink_metadata(trash).map_err(io_err(trash))?.is_dir()
        {
            return Ok(None);
        }
        let original = trash.with_file_name(id.as_str());
        match fs::symlink_metadata(&original) {
            Ok(_) => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Some(id)),
            Err(err) => Err(io_err(&original)(err)),
        }
    }

    pub(crate) fn remove_purged_record(&self, id: &AgentId) -> Result<(), StoreError> {
        self.remove(AGENTS_DIR, id.as_str()).map(drop)
    }

    pub(crate) fn sync_agents_dir(&self) -> Result<(), StoreError> {
        let dir = self.state_dir.join(AGENTS_DIR);
        #[cfg(test)]
        if self.purge_syncs.fetch_add(1, Ordering::Relaxed) + 1
            == self.fail_purge_sync_at.load(Ordering::Relaxed)
        {
            return Err(io_err(&dir)(io::Error::other(
                "injected purge sync failure",
            )));
        }
        sync_dir(&dir)
    }

    pub(crate) fn restore_purge_trash(trash: &Path, id: &AgentId) -> Result<(), StoreError> {
        fs::rename(trash, trash.with_file_name(id.as_str())).map_err(io_err(trash))
    }

    pub(crate) fn delete_purge_trash(&self, trash: &Path) -> Result<(), StoreError> {
        self.owned_agents_dir()?;
        let removed = match fs::symlink_metadata(trash) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(trash),
            Ok(_) => fs::remove_file(trash),
            Err(err) => Err(err),
        };
        match removed {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_err(trash)(err)),
        }
    }

    /// Verification is exclusive per workspace until the exit is recorded.
    /// Both the initial invalidation and the final result replace one script.
    pub(crate) fn put_check(&self, id: &CheckKey, check: &Evidence) -> Result<(), StoreError> {
        let mut previous = self.get_checks(id)?;
        previous.retain(|old| old.turn_id == check.turn_id && old.script != check.script);
        previous.truncate(31);
        self.put(
            "checks",
            id.as_str(),
            &CheckHistory {
                latest: check.clone(),
                previous,
            },
        )
    }

    pub(crate) fn get_checks(&self, id: &CheckKey) -> Result<Vec<Evidence>, StoreError> {
        let dir = self.state_dir.join("checks");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        let Some(history) = self.get::<CheckHistory>("checks", id.as_str())? else {
            return Ok(Vec::new());
        };
        Ok(std::iter::once(history.latest)
            .chain(history.previous)
            .take(32)
            .collect())
    }

    pub(crate) fn turn_changes(&self, id: &AgentId) -> Result<Vec<TurnChange>, StoreError> {
        Ok(self
            .get(&self.process_dir(id)?, "turns")?
            .unwrap_or_default())
    }

    // The agent actor is the sole writer. Keep starts visible across crashes.
    pub(crate) fn put_change(&self, id: &AgentId, entry: TurnChange) -> Result<(), StoreError> {
        let mut history = self.turn_changes(id)?;
        history.retain(|row| row.turn_id != entry.turn_id);
        history.truncate(23);
        history.insert(0, entry);
        self.put(&self.process_dir(id)?, "turns", &history)
    }

    pub(crate) fn findings(&self, id: &AgentId) -> Result<Vec<Finding>, StoreError> {
        Ok(self
            .get(&self.process_dir(id)?, "findings")?
            .unwrap_or_default())
    }

    pub(crate) fn put_findings(&self, id: &AgentId, entries: &[Finding]) -> Result<(), StoreError> {
        self.put(&self.process_dir(id)?, "findings", &entries)
    }

    pub(crate) fn put_review_link(
        &self,
        id: &AgentId,
        link: &ReviewLink,
    ) -> Result<(), StoreError> {
        // Pin the newest request on the target before starting the reviewer.
        // A missing review (purged, interrupted write) must never revive an older approval.
        self.put(
            &self.process_dir(&link.target_id)?,
            "latest-review",
            &(id, &link.reviewer_turn_id),
        )?;
        self.put(&self.process_dir(id)?, "review", link)
    }

    pub(crate) fn latest_review(
        &self,
        target: &AgentId,
    ) -> Result<Option<(AgentId, dgc_protocol::ids::TurnId)>, StoreError> {
        self.get(&self.process_dir(target)?, "latest-review")
    }

    pub(crate) fn review_link(&self, id: &AgentId) -> Result<Option<ReviewLink>, StoreError> {
        self.get(&self.process_dir(id)?, "review")
    }

    fn process_dir(&self, id: &AgentId) -> Result<String, StoreError> {
        let sub = format!("{AGENTS_DIR}/{id}");
        let dir = self.state_dir.join(&sub);
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        Ok(sub)
    }

    pub(crate) fn put_run_process(&self, record: &RunProcess) -> Result<(), StoreError> {
        self.put(&self.process_dir(&record.agent_id)?, "run-process", record)
    }

    pub(crate) fn run_process(&self, id: &AgentId) -> Result<Option<RunProcess>, StoreError> {
        self.get(&self.process_dir(id)?, "run-process")
    }

    pub(crate) fn delivery(
        &self,
        id: &dgc_protocol::ids::RunId,
    ) -> Result<Option<crate::agent::delivery::Link>, StoreError> {
        let dir = self.state_dir.join("deliveries");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        self.get("deliveries", id.as_str())
    }
    pub(crate) fn link(
        &self,
        id: &dgc_protocol::ids::RunId,
        link: &crate::agent::delivery::Link,
    ) -> Result<(), StoreError> {
        self.put("deliveries", id.as_str(), link)
    }
    pub(crate) fn workflow(
        &self,
        id: &str,
    ) -> Result<Option<crate::agent::workflow::Flow>, StoreError> {
        let dir = self.state_dir.join("workflows");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        self.get("workflows", id)
    }
    pub(crate) fn workflows(&self) -> Result<Vec<crate::agent::workflow::Flow>, StoreError> {
        let dir = self.state_dir.join("workflows");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        self.list("workflows", |r: &crate::agent::workflow::Flow| &r.id)
    }
    pub(crate) fn save_workflow(&self, r: &crate::agent::workflow::Flow) -> Result<(), StoreError> {
        self.put("workflows", &r.id, r)
    }

    pub(crate) fn integrations(
        &self,
    ) -> Result<Vec<crate::agent::integration::Integration>, StoreError> {
        let dir = self.state_dir.join("integrations");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        self.list(
            "integrations",
            |r: &crate::agent::integration::Integration| r.workspace_id.as_str(),
        )
    }
    pub(crate) fn save_integration(
        &self,
        r: &crate::agent::integration::Integration,
    ) -> Result<(), StoreError> {
        self.put("integrations", r.workspace_id.as_str(), r)
    }

    pub(crate) fn receipt<T: DeserializeOwned>(&self, hash: &str) -> Result<Option<T>, StoreError> {
        let dir = self.state_dir.join("receipts");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        self.get("receipts", hash)
    }
    pub(crate) fn save_receipt<T: Serialize>(&self, hash: &str, r: &T) -> Result<(), StoreError> {
        self.put("receipts", hash, r)
    }

    pub(crate) fn retained(
        &self,
        id: &ProjectId,
    ) -> Result<std::collections::BTreeMap<String, usize>, StoreError> {
        let dir = self.state_dir.join("retention");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        Ok(self.get("retention", id.as_str())?.unwrap_or_default())
    }
    pub(crate) fn archive_history(
        &self,
        id: &ProjectId,
        runs: &[&dgc_protocol::run::Run],
        index: &std::collections::BTreeMap<String, usize>,
    ) -> Result<(), StoreError> {
        // Compact the original envelope in place. Preserve unknown fields and
        // keep deterministic run receipts addressable after a partial failure.
        for run in runs {
            self.compact_record(RUNS_DIR, run.id.as_str())?;
            for a in run.tasks.iter().flat_map(|t| &t.attempts) {
                self.compact_record("checks", a.agent_id.as_str())?;
            }
        }
        let dir = self.state_dir.join("retention");
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        self.put("retention", id.as_str(), index)
    }
    fn compact_record(&self, sub: &str, id: &str) -> Result<(), StoreError> {
        let dir = self.state_dir.join(sub);
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        let path = self.file_path(sub, id);
        if let Some(data) = read_entity::<serde_json::Value>(&path)? {
            let bytes = serde_json::to_vec(&EnvelopeRef {
                version: STORE_VERSION,
                data: &data,
            })
            .map_err(|source| StoreError::Json {
                path: path.clone(),
                source,
            })?;
            write_atomic(&path, &bytes)?;
        }
        Ok(())
    }

    pub(crate) fn put_run(&self, run: &dgc_protocol::run::Run) -> Result<(), StoreError> {
        self.put(RUNS_DIR, run.id.as_str(), run)
    }

    pub(crate) fn get_run(
        &self,
        id: &dgc_protocol::ids::RunId,
    ) -> Result<Option<dgc_protocol::run::Run>, StoreError> {
        open_owned_dir(&self.state_dir.join(RUNS_DIR))
            .map_err(io_err(&self.state_dir.join(RUNS_DIR)))?;
        self.get(RUNS_DIR, id.as_str())
    }

    // Never skip an unreadable reservation: it may own the incoming request ID.
    pub(crate) fn list_runs(&self) -> Result<Vec<dgc_protocol::run::Run>, StoreError> {
        let dir = self.state_dir.join(RUNS_DIR);
        open_owned_dir(&dir).map_err(io_err(&dir))?;
        entity_names(&dir, None)?
            .into_iter()
            .map(|name| {
                let path = dir.join(&name);
                let run: dgc_protocol::run::Run = read_entity(&path)?
                    .ok_or_else(|| io_err(&path)(io::ErrorKind::NotFound.into()))?;
                if self.file_path(RUNS_DIR, run.id.as_str()) != path {
                    return Err(io_err(&path)(io::ErrorKind::InvalidData.into()));
                }
                Ok(run)
            })
            .collect()
    }

    pub fn put_schedule(&self, schedule: &Schedule) -> Result<(), StoreError> {
        // An update through the public model has no dispatch history of its
        // own. Preserve the existing timing, including legacy records.
        let timing = self
            .get_schedule_record(&schedule.id)?
            .map_or_else(ScheduleTiming::default, |record| record.timing());
        self.put_schedule_record(schedule, timing)
    }
    pub(crate) fn put_schedule_record(
        &self,
        schedule: &Schedule,
        timing: ScheduleTiming,
    ) -> Result<(), StoreError> {
        self.put(
            SCHEDULES_DIR,
            schedule.id.as_str(),
            &ScheduleRecord {
                schedule,
                timing: Some(timing),
            },
        )
    }
    pub fn get_schedule(&self, id: &ScheduleId) -> Result<Option<Schedule>, StoreError> {
        Ok(self.get_schedule_record(id)?.map(|entry| entry.schedule))
    }
    fn get_schedule_record(
        &self,
        id: &ScheduleId,
    ) -> Result<Option<ScheduleRecord<Schedule>>, StoreError> {
        read_record(&self.file_path(SCHEDULES_DIR, id.as_str()), |entry| {
            entry.schedule.id.as_str()
        })
    }
    pub fn list_schedules(&self) -> Result<Vec<Schedule>, StoreError> {
        Ok(self
            .list_schedule_records()?
            .into_iter()
            .map(|entry| entry.schedule)
            .collect())
    }
    pub(crate) fn list_schedule_records(
        &self,
    ) -> Result<Vec<ScheduleRecord<Schedule>>, StoreError> {
        self.list(SCHEDULES_DIR, |entry| entry.schedule.id.as_str())
    }
    pub fn remove_schedule(&self, id: &ScheduleId) -> Result<bool, StoreError> {
        self.remove(SCHEDULES_DIR, id.as_str())
    }
    pub(crate) fn get_script_trust(&self, id: &ProjectId) -> Result<TrustHistory, StoreError> {
        let dir = self.state_dir.join(SCRIPT_TRUST_DIR);
        ensure_private_dir(&dir).map_err(io_err(&dir))?;
        Ok(self.get(SCRIPT_TRUST_DIR, id.as_str())?.unwrap_or_default())
    }

    pub(crate) fn put_script_trust(
        &self,
        id: &ProjectId,
        trust: &TrustHistory,
    ) -> Result<(), StoreError> {
        let dir = self.state_dir.join(SCRIPT_TRUST_DIR);
        ensure_private_dir(&dir).map_err(io_err(&dir))?;
        self.put(SCRIPT_TRUST_DIR, id.as_str(), trust)
    }
}

fn entity_names(dir: &Path, after: Option<&OsStr>) -> Result<Vec<OsString>, StoreError> {
    let mut files = Vec::new();
    let agents = dir.ends_with(AGENTS_DIR);
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        let name = entry.map_err(io_err(dir))?.file_name();
        if agents
            && name
                .as_encoded_bytes()
                .starts_with(PURGE_TRASH_PREFIX.as_bytes())
        {
            continue;
        }
        if after.is_none_or(|cursor| name.as_os_str() > cursor)
            && Path::new(&name)
                .extension()
                .is_some_and(|ext| ext == "json")
        {
            files.push(name);
        }
    }
    // IDs embed time-ordered UUIDs.
    files.sort_unstable();
    Ok(files)
}

// Use the same identity check for direct reads, recovery and inventories.
// A valid record restored under another name must never redirect an operation.
fn read_record<T: DeserializeOwned>(
    path: &Path,
    id: fn(&T) -> &str,
) -> Result<Option<T>, StoreError> {
    let value = read_entity::<T>(path)?;
    if let Some(record) = &value
        && path.file_stem() != Some(OsStr::new(id(record)))
    {
        return Err(StoreError::IdMismatch);
    }
    Ok(value)
}

fn read_list_entry<T: DeserializeOwned>(dir: &Path, name: &OsStr, id: fn(&T) -> &str) -> Option<T> {
    match read_record(&dir.join(name), id) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                file = %name.to_string_lossy(), error_kind = err.kind(),
                "skipping unreadable store entry"
            );
            None
        }
    }
}

/// Read one entity file; `None` if it does not exist. Symlinks are refused.
fn read_entity<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StoreError> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(StoreError::Symlink {
                path: path.to_owned(),
            });
        }
        Err(err) => return Err(io_err(path)(err)),
    };
    if !file.metadata().map_err(io_err(path))?.is_file() {
        return Err(io_err(path)(io::Error::new(
            io::ErrorKind::InvalidData,
            "state file is not regular",
        )));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(io_err(path))?;

    let json_err = |source| StoreError::Json {
        path: path.to_owned(),
        source,
    };
    let envelope: EnvelopeIn = serde_json::from_slice(&bytes).map_err(json_err)?;
    if envelope.version != u64::from(STORE_VERSION) {
        return Err(StoreError::UnsupportedVersion {
            path: path.to_owned(),
            found: envelope.version,
        });
    }
    serde_json::from_value(envelope.data)
        .map(Some)
        .map_err(json_err)
}

fn refuse_symlink(path: &Path) -> Result<(), StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(StoreError::Symlink {
            path: path.to_owned(),
        }),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_err(path)(err)),
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with `bytes` atomically: write a 0600 temp file next to it
/// (`O_NOFOLLOW | O_CREAT | O_EXCL`), fsync, then rename over the target.
///
/// Fails, leaving everything untouched, if `path` or its parent directory is a
/// symlink (a plain rename would otherwise silently replace the link).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io_err(path)(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no parent directory or file name",
        )));
    };
    refuse_symlink(parent)?;
    refuse_symlink(path)?;

    let mut attempt = 0;
    let (temp_path, file) = loop {
        let mut temp_name = OsString::from(".tmp-");
        temp_name.push(name);
        temp_name.push(format!(
            ".{}.{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let temp_path = parent.join(temp_name);
        match create_temp(&temp_path) {
            Ok(file) => break (temp_path, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => attempt += 1,
            Err(err) => return Err(io_err(&temp_path)(err)),
        }
    };

    commit_temp(parent, path, temp_path, file, |file| file.write_all(bytes))
}

fn create_temp(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Only called under the agent log lock during startup. A fixed private
/// staging name lets a retry reclaim an interrupted copy before allocating
/// another log's worth of space.
pub(crate) fn write_recovery_atomic(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), StoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| io_err(path)(io::ErrorKind::InvalidInput.into()))?;
    let owner = open_owned_dir(parent)
        .and_then(|dir| dir.metadata())
        .map_err(io_err(parent))?
        .uid();
    refuse_symlink(path)?;
    let temp_path = parent.join(".events.jsonl.recovering");
    match fs::symlink_metadata(&temp_path) {
        Ok(meta)
            if meta.is_file()
                && meta.uid() == owner
                && meta.nlink() == 1
                && meta.mode() & 0o777 == 0o600 =>
        {
            fs::remove_file(&temp_path).map_err(io_err(&temp_path))?;
        }
        Ok(_) => return Err(io_err(&temp_path)(io::ErrorKind::AlreadyExists.into())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(io_err(&temp_path)(err)),
    }
    let file = create_temp(&temp_path).map_err(io_err(&temp_path))?;
    commit_temp(parent, path, temp_path, file, write)
}

fn commit_temp(
    parent: &Path,
    path: &Path,
    temp_path: PathBuf,
    mut file: File,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), StoreError> {
    let result = write_and_rename(&mut file, &temp_path, path, write);
    if result.is_err() {
        // Best effort: the original error is what matters.
        let _ = fs::remove_file(&temp_path);
    }
    result?;

    // Persist the rename itself.
    sync_dir(parent)
}

fn sync_dir(path: &Path) -> Result<(), StoreError> {
    open_owned_dir(path)
        .and_then(|dir| dir.sync_all())
        .map_err(io_err(path))
}

fn write_and_rename(
    file: &mut File,
    temp_path: &Path,
    target: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), StoreError> {
    write(file).map_err(io_err(temp_path))?;
    file.sync_all().map_err(io_err(temp_path))?;
    // Re-check just before the rename: it would replace a symlink silently.
    refuse_symlink(target)?;
    fs::rename(temp_path, target).map_err(io_err(target))
}
