use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock as SyncRwLock};
use std::time::Duration;

use dgc_protocol::ids::{ScheduleId, WorkspaceId};
use dgc_protocol::methods::{
    AgentCreateParams, ScheduleCreateParams, ScheduleKind, ScheduleListEntry, ScheduleNextParams,
    ScheduleNextResult, ScheduleTargetParams, ScheduleUpdateParams,
};
use dgc_protocol::model::{
    AgentState, ProviderKind, RunOutcome, Schedule, ScheduleRun, ScheduleState, ScheduleTarget,
    WorkspaceState,
};
use dgc_protocol::rpc::{INTERNAL, INVALID_PARAMS, INVALID_STATE, NOT_FOUND};
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock, RwLockWriteGuard, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{MissedTickBehavior, interval};

use super::cron::CronExpr;
use super::localtime::LocalClock;
use crate::agent::{AgentError, AgentManager, CreateOptions, HeartbeatTarget};
use crate::provider;
use crate::store::{ScheduleTiming, Store, StoreError};
use crate::time::format_rfc3339;
use crate::workspace::{WorkspaceError, WorkspaceManager};

const MAX_PROMPT_BYTES: usize = 64 * 1024;
const MAX_FIELD_BYTES: usize = 256;
const MAX_SCHEDULES: usize = 256;
const MAX_RECENT_RUNS: usize = 20;
const MISSED_AFTER_SECS: i64 = 120;
const TICK_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("schedule not found")]
    NotFound,
    #[error("{0}")]
    InvalidParams(String),
    #[error("{0}")]
    InvalidState(&'static str),
    #[error("could not access schedule state")]
    Store(#[from] StoreError),
    #[error("could not inspect schedule target")]
    Target,
    #[error("could not finish schedule run")]
    Task,
}

impl ScheduleError {
    pub fn code(&self) -> i32 {
        match self {
            Self::NotFound => NOT_FOUND,
            Self::InvalidParams(_) => INVALID_PARAMS,
            Self::InvalidState(_) => INVALID_STATE,
            Self::Store(_) | Self::Target | Self::Task => INTERNAL,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Store(err) => err.kind(),
            Self::NotFound => "not_found",
            Self::InvalidParams(_) => "invalid_params",
            Self::InvalidState(_) => "invalid_state",
            Self::Target => "target",
            Self::Task => "task",
        }
    }
}

enum TargetStatus {
    Available(Option<HeartbeatTarget>),
    Unavailable(&'static str),
}

impl ScheduleTiming {
    fn search_after(self, now: i64) -> i64 {
        self.consumed_through.map_or(now, |last| now.max(last))
    }
}

struct Entry {
    timing: ScheduleTiming,
    schedule: Option<Arc<Schedule>>,
    // A run cannot be rolled back if the provider accepted it. Retry its
    // write before attempting another run in this daemon.
    dirty: bool,
}

type Entries = BTreeMap<ScheduleId, Arc<Mutex<Entry>>>;
type ScheduleView = BTreeMap<ScheduleId, (Arc<Schedule>, ScheduleTiming)>;

/// Owns schedule mutations and serializes work per schedule.
#[derive(Clone)]
pub struct ScheduleManager {
    store: Arc<Store>,
    agents: Arc<AgentManager>,
    workspaces: Arc<WorkspaceManager>,
    clock: Arc<dyn LocalClock>,
    entries: Arc<RwLock<Entries>>,
    // Mutations publish under the entry lock. RPC reads use these snapshots
    // so a slow provider launch never holds up get/list.
    view: Arc<SyncRwLock<ScheduleView>>,
    run_gate: Arc<RwLock<()>>,
    #[cfg(test)]
    on_target_check: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ScheduleManager {
    pub fn new(
        store: Arc<Store>,
        agents: Arc<AgentManager>,
        workspaces: Arc<WorkspaceManager>,
        clock: Arc<dyn LocalClock>,
    ) -> Result<Self, StoreError> {
        let mut view = ScheduleView::new();
        let mut entries = Entries::new();
        for record in store.list_schedule_records()? {
            let timing = record.timing();
            let schedule = Arc::new(record.schedule);
            view.insert(schedule.id.clone(), (Arc::clone(&schedule), timing));
            entries.insert(schedule.id.clone(), new_entry(schedule, timing));
        }
        Ok(Self {
            store,
            agents,
            workspaces,
            clock,
            entries: Arc::new(RwLock::new(entries)),
            view: Arc::new(SyncRwLock::new(view)),
            run_gate: Arc::new(RwLock::new(())),
            #[cfg(test)]
            on_target_check: None,
        })
    }

    pub async fn create(&self, params: ScheduleCreateParams) -> Result<Schedule, ScheduleError> {
        self.create_inner(params, None).await
    }

    pub async fn create_at(
        &self,
        params: ScheduleCreateParams,
        now: i64,
    ) -> Result<Schedule, ScheduleError> {
        self.create_inner(params, Some(now)).await
    }

    async fn create_inner(
        &self,
        params: ScheduleCreateParams,
        now: Option<i64>,
    ) -> Result<Schedule, ScheduleError> {
        validate_settings(
            &params.prompt,
            params.max_runs,
            params.name.as_deref(),
            &params.cron,
        )?;
        let _gate = self.run_gate.read().await;
        let target = self.resolve_target(params.target)?;
        if params.archive_when_done && matches!(target, ScheduleTarget::Agent { .. }) {
            return Err(invalid("archive_when_done requires a new-agent schedule"));
        }
        if let TargetStatus::Unavailable(reason) = self.target_status(&target)? {
            return Err(invalid(reason));
        }
        let mut entries = self.entries.write().await;
        if entries.len() >= MAX_SCHEDULES {
            return Err(invalid("at most 256 schedules can be stored"));
        }
        let now = now.unwrap_or_else(|| self.clock.now_unix());
        if params.expires_at.is_some_and(|expires| expires <= now) {
            return Err(invalid("expires_at must be in the future"));
        }
        let next_run_at = Some(self.next_run(&params.cron, now)?);
        let schedule = Schedule {
            id: ScheduleId::generate(),
            name: params.name,
            target,
            prompt: params.prompt,
            cron: params.cron,
            state: ScheduleState::Active,
            end_reason: None,
            max_runs: params.max_runs,
            archive_when_done: params.archive_when_done,
            runs: 0,
            expires_at: params.expires_at,
            next_run_at,
            last_agent_id: None,
            recent_runs: Vec::new(),
            created_at: format_rfc3339(i128::from(now.max(0)) * 1000),
        };
        let timing = ScheduleTiming::default();
        self.store.put_schedule_record(&schedule, timing)?;
        let snapshot = Arc::new(schedule.clone());
        entries.insert(
            schedule.id.clone(),
            new_entry(Arc::clone(&snapshot), timing),
        );
        self.publish(&snapshot, timing);
        Ok(schedule)
    }

    pub fn get(&self, id: &ScheduleId) -> Result<Schedule, ScheduleError> {
        self.view
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .map(|(schedule, _)| (**schedule).clone())
            .ok_or(ScheduleError::NotFound)
    }

    pub fn list(
        &self,
        kind: Option<ScheduleKind>,
    ) -> Result<Vec<ScheduleListEntry>, ScheduleError> {
        Ok(self
            .view
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|(schedule, _)| schedule)
            .filter(|schedule| kind.is_none_or(|kind| kind == target_kind(&schedule.target)))
            .map(|schedule| {
                let issues = schedule
                    .recent_runs
                    .iter()
                    .rev()
                    .take_while(|run| {
                        matches!(
                            run.outcome,
                            RunOutcome::Skipped { .. }
                                | RunOutcome::Missed
                                | RunOutcome::Failed { .. }
                        )
                    })
                    .count();
                ScheduleListEntry {
                    consecutive_issues: issues,
                    last_issue_at: schedule
                        .recent_runs
                        .last()
                        .filter(|_| issues > 0)
                        .map(|run| run.at),
                    id: schedule.id.clone(),
                    name: schedule.name.clone(),
                    target: schedule.target.clone(),
                    // Cron separators can expand to six bytes each in JSON.
                    // A single space per separator keeps the whole list bounded.
                    cron: schedule
                        .cron
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    state: schedule.state,
                    next_run_at: schedule.next_run_at,
                    max_runs: schedule.max_runs,
                    runs: schedule.runs,
                }
            })
            .collect())
    }

    /// Edit in place, preserving both launch policy and the timed dispatch cursor.
    pub async fn update(&self, params: ScheduleUpdateParams) -> Result<Schedule, ScheduleError> {
        if params.cron.is_none()
            && params.name.is_none()
            && params.prompt.is_none()
            && params.max_runs.is_none()
            && params.expires_at.is_none()
        {
            return Err(invalid("at least one schedule setting is required"));
        }
        let entry = self.entry(&params.id).await?;
        let mut entry = entry.lock().await;
        let mut schedule = entry
            .schedule
            .as_deref()
            .cloned()
            .ok_or(ScheduleError::NotFound)?;
        if params.kind != target_kind(&schedule.target) {
            return Err(invalid("schedule kind does not match target"));
        }
        let now = self.clock.now_unix();
        if schedule.state == ScheduleState::Ended || limit_reached(&schedule, now).is_some() {
            return Err(ScheduleError::InvalidState("ended"));
        }
        if let Some(prompt) = params.prompt {
            schedule.prompt = prompt;
        }
        if let Some(name) = params.name {
            schedule.name = Some(name);
        }
        if let Some(max) = params.max_runs {
            if max <= schedule.runs {
                return Err(invalid(
                    "max_runs must exceed the number of successful runs",
                ));
            }
            schedule.max_runs = Some(max);
        }
        if let Some(expiry) = params.expires_at {
            if expiry <= now {
                return Err(invalid("expires_at must be in the future"));
            }
            schedule.expires_at = Some(expiry);
        }
        let cron = params.cron.as_deref().unwrap_or(&schedule.cron);
        validate_settings(
            &schedule.prompt,
            schedule.max_runs,
            schedule.name.as_deref(),
            cron,
        )?;
        if cron != schedule.cron {
            schedule.next_run_at = Some(self.next_run(cron, entry.timing.search_after(now))?);
            schedule.cron = cron.to_owned();
        }
        self.save_edit(&mut entry, &schedule)?;
        Ok(schedule)
    }

    /// Future automatic occurrences only. A pending late firing is not a prediction.
    pub fn next(&self, params: ScheduleNextParams) -> Result<ScheduleNextResult, ScheduleError> {
        if !(1..=100).contains(&params.count) {
            return Err(invalid("count must be between 1 and 100"));
        }
        let (schedule, timing) = self
            .view
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&params.id)
            .cloned()
            .ok_or(ScheduleError::NotFound)?;
        let mut times = Vec::new();
        let now = self.clock.now_unix();
        if schedule.state == ScheduleState::Active && limit_reached(&schedule, now).is_none() {
            let cron =
                CronExpr::parse(&schedule.cron).map_err(|_| invalid("invalid cron expression"))?;
            let count = schedule
                .max_runs
                .map_or(params.count, |max| params.count.min(max - schedule.runs));
            let mut after = timing.search_after(now);
            for _ in 0..count {
                let Some(next) = cron.next_after(after, self.clock.as_ref()) else {
                    break;
                };
                if schedule.expires_at.is_some_and(|expiry| next >= expiry) {
                    break;
                }
                times.push(next);
                after = next;
            }
        }
        Ok(ScheduleNextResult { times })
    }

    // Unlike a run, these changes have no external side effects and can
    // remain unpublished if the disk write fails.
    fn save_edit(&self, entry: &mut Entry, schedule: &Schedule) -> Result<(), ScheduleError> {
        self.store.put_schedule_record(schedule, entry.timing)?;
        let snapshot = Arc::new(schedule.clone());
        self.publish(&snapshot, entry.timing);
        entry.schedule = Some(snapshot);
        entry.dirty = false;
        Ok(())
    }

    pub async fn pause(&self, id: &ScheduleId) -> Result<Schedule, ScheduleError> {
        let entry = self.entry(id).await?;
        let mut entry = entry.lock().await;
        let mut schedule = entry
            .schedule
            .as_deref()
            .cloned()
            .ok_or(ScheduleError::NotFound)?;
        if schedule.state == ScheduleState::Ended {
            return Err(ScheduleError::InvalidState("ended"));
        }
        schedule.state = ScheduleState::Paused;
        self.save_edit(&mut entry, &schedule)?;
        Ok(schedule)
    }

    pub async fn resume(&self, id: &ScheduleId) -> Result<Schedule, ScheduleError> {
        self.resume_inner(id, None).await
    }

    pub async fn resume_at(&self, id: &ScheduleId, now: i64) -> Result<Schedule, ScheduleError> {
        self.resume_inner(id, Some(now)).await
    }

    async fn resume_inner(
        &self,
        id: &ScheduleId,
        now: Option<i64>,
    ) -> Result<Schedule, ScheduleError> {
        let entry = self.entry(id).await?;
        let mut entry = entry.lock().await;
        let mut schedule = entry
            .schedule
            .as_deref()
            .cloned()
            .ok_or(ScheduleError::NotFound)?;
        match schedule.state {
            ScheduleState::Ended => return Err(ScheduleError::InvalidState("ended")),
            ScheduleState::Active => return Err(ScheduleError::InvalidState("active")),
            ScheduleState::Paused => {}
        }
        let now = now.unwrap_or_else(|| self.clock.now_unix());
        if let Some(reason) = limit_reached(&schedule, now) {
            end(&mut schedule, reason);
        } else {
            schedule.next_run_at =
                Some(self.next_run(&schedule.cron, entry.timing.search_after(now))?);
            schedule.state = ScheduleState::Active;
        }
        self.save_edit(&mut entry, &schedule)?;
        if schedule.state == ScheduleState::Ended {
            return Err(ScheduleError::InvalidState("ended"));
        }
        Ok(schedule)
    }

    pub async fn remove(&self, id: &ScheduleId) -> Result<(), ScheduleError> {
        let entry = self.entry(id).await?;
        let mut entry = entry.lock().await;
        if entry.schedule.is_none() {
            return Err(ScheduleError::NotFound);
        }
        self.store.remove_schedule(id)?;
        entry.schedule = None;
        self.view
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        self.entries.write().await.remove(id);
        Ok(())
    }

    pub async fn run(
        &self,
        id: ScheduleId,
        shutdown: watch::Receiver<bool>,
    ) -> Result<ScheduleRun, ScheduleError> {
        // The connection may disappear while the provider is handling its
        // request. Keep the operation alive until its result is persisted.
        let manager = self.clone();
        tokio::spawn(async move { manager.run_inner(&id, None, Some(&shutdown)).await })
            .await
            .map_err(|_| ScheduleError::Task)?
    }

    pub async fn run_at(&self, id: &ScheduleId, now: i64) -> Result<ScheduleRun, ScheduleError> {
        self.run_inner(id, Some(now), None).await
    }

    async fn run_inner(
        &self,
        id: &ScheduleId,
        now: Option<i64>,
        shutdown: Option<&watch::Receiver<bool>>,
    ) -> Result<ScheduleRun, ScheduleError> {
        let entry = self.entry(id).await?;
        let mut entry = entry.lock().await;
        let _gate = self.run_gate.read().await;
        if shutdown.is_some_and(stopping) {
            return Err(ScheduleError::InvalidState("daemon_shutting_down"));
        }
        self.flush(&mut entry)?;
        let schedule = Arc::make_mut(entry.schedule.as_mut().ok_or(ScheduleError::NotFound)?);
        if schedule.state == ScheduleState::Ended {
            return Err(ScheduleError::InvalidState("ended"));
        }
        let target = self.target_status(&schedule.target);
        let now = now.unwrap_or_else(|| self.clock.now_unix());
        if let Some(reason) = limit_reached(schedule, now) {
            end(schedule, reason);
            self.persist(&mut entry)?;
            return Err(ScheduleError::InvalidState("ended"));
        }
        let outcome = self.try_run(schedule, target?, true).await?;
        let run = record(schedule, now, now, outcome);
        self.persist(&mut entry)?;
        Ok(run)
    }

    /// Prevent a new schedule run during workspace archival and wait for any
    /// in-flight runs. Shutdown uses the same gate to drain manual runs.
    pub(crate) async fn exclude_runs(&self) -> RwLockWriteGuard<'_, ()> {
        self.run_gate.write().await
    }

    pub(crate) fn try_exclude_runs(&self) -> Option<RwLockWriteGuard<'_, ()>> {
        self.run_gate.try_write().ok()
    }

    pub async fn tick(&self, now: i64) {
        let mut runs = JoinSet::new();
        self.start_tick(Some(now), None, &mut runs).await;
        drain(&mut runs).await;
    }

    pub fn spawn_loop(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut timer = interval(TICK_INTERVAL);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut runs = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown) => break,
                    finished = runs.join_next(), if !runs.is_empty() => log_join(finished),
                    _ = timer.tick() => {
                        self.start_tick(None, Some(&shutdown), &mut runs).await;
                    }
                }
            }
            drain(&mut runs).await;
        })
    }

    async fn start_tick(
        &self,
        now: Option<i64>,
        shutdown: Option<&watch::Receiver<bool>>,
        runs: &mut JoinSet<()>,
    ) {
        let entries = self.entries.read().await;
        for (id, entry) in entries.iter() {
            // The timer keeps checking other schedules during slow provider
            // calls. This entry is already covered by its in-flight operation.
            let Ok(entry) = Arc::clone(entry).try_lock_owned() else {
                continue;
            };
            let manager = self.clone();
            let id = id.clone();
            let shutdown = shutdown.cloned();
            runs.spawn(async move {
                if let Err(err) = manager.tick_entry(now, shutdown.as_ref(), entry).await {
                    tracing::warn!(schedule_id = %id, error_kind = err.kind(), "schedule tick failed");
                }
            });
        }
    }

    async fn tick_entry(
        &self,
        now: Option<i64>,
        shutdown: Option<&watch::Receiver<bool>>,
        mut entry: OwnedMutexGuard<Entry>,
    ) -> Result<(), ScheduleError> {
        let _gate = self.run_gate.read().await;
        if shutdown.is_some_and(stopping) {
            return Ok(());
        }
        let entry = &mut *entry;
        self.flush(entry)?;
        let Some(schedule) = entry.schedule.as_mut() else {
            return Ok(());
        };
        let schedule = Arc::make_mut(schedule);
        if schedule.state == ScheduleState::Ended {
            return Ok(());
        }
        // Both the archive gate and target lookup can block. Check expiry
        // after those waits, even when the target could not be inspected.
        let target = self.target_status(&schedule.target);
        let now = now.unwrap_or_else(|| self.clock.now_unix());
        if let Some(reason) = limit_reached(schedule, now) {
            end(schedule, reason);
            return self.persist(entry);
        }
        let target = target?;
        if let TargetStatus::Unavailable(reason) = target {
            end(schedule, reason);
            return self.persist(entry);
        }
        if schedule.state != ScheduleState::Active {
            return Ok(());
        }
        let Some(saved_due) = schedule.next_run_at else {
            end(schedule, "no_next_run");
            return self.persist(entry);
        };
        let due = if let Some(last) = entry.timing.consumed_through
            && saved_due <= last
        {
            // Recover the first unconsumed time, even if it is already due.
            // The usual grace period still applies.
            let Ok(next) = self.next_run(&schedule.cron, last) else {
                end(schedule, "no_next_run");
                return self.persist(entry);
            };
            if next > now {
                schedule.next_run_at = Some(next);
                return self.persist(entry);
            }
            next
        } else {
            saved_due
        };
        if due > now {
            // A backward clock adjustment can put an earlier cron match back
            // in the future. Reschedule without dispatching a run this tick.
            if let Ok(next) = self.next_run(&schedule.cron, entry.timing.search_after(now))
                && next < due
            {
                schedule.next_run_at = Some(next);
                return self.persist(entry);
            }
            return Ok(());
        }
        schedule.next_run_at = self.next_run(&schedule.cron, now).ok();
        let previous = entry.timing;
        entry.timing.consumed_through = Some(due);
        let outcome = if now.saturating_sub(due) > MISSED_AFTER_SECS {
            RunOutcome::Missed
        } else {
            // Consume the due time on disk before sending anything to a
            // provider, so a restart cannot repeat this timed occurrence.
            if let Err(err) = self.store.put_schedule_record(schedule, entry.timing) {
                // No side effect started. A later tick may retry the write.
                schedule.next_run_at = Some(saved_due);
                entry.timing = previous;
                return Err(err.into());
            }
            self.publish(&Arc::new(schedule.clone()), entry.timing);
            self.try_run(schedule, target, false).await?
        };
        record(schedule, due, now, outcome);
        if schedule.state == ScheduleState::Active && schedule.next_run_at.is_none() {
            end(schedule, "no_next_run");
        }
        self.persist(entry)
    }

    async fn entry(&self, id: &ScheduleId) -> Result<Arc<Mutex<Entry>>, ScheduleError> {
        self.entries
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or(ScheduleError::NotFound)
    }

    fn next_run(&self, cron: &str, now: i64) -> Result<i64, ScheduleError> {
        CronExpr::parse(cron)
            .map_err(|_| invalid("invalid cron expression"))?
            .next_after(now, self.clock.as_ref())
            .ok_or_else(|| invalid("cron has no occurrence within five years"))
    }

    fn resolve_target(
        &self,
        target: ScheduleTargetParams,
    ) -> Result<ScheduleTarget, ScheduleError> {
        let (workspace_id, provider, profile, model, mode) = match target {
            ScheduleTargetParams::NewAgent {
                workspace_id,
                provider,
                profile,
                model,
                mode,
            } => (workspace_id, provider, profile, model, mode),
            ScheduleTargetParams::Agent { agent_id } => {
                return Ok(ScheduleTarget::Agent { agent_id });
            }
        };
        let mut params = agent_params(workspace_id, provider, profile, model, mode);
        let provider = self
            .agents
            .resolve_target(&mut params)
            .map_err(|err| invalid(err.to_string()))?;
        validate_field_len("mode", params.mode.as_deref().unwrap_or_default())?;
        // Fix the safe default explicitly as well as profile overrides.
        // Otherwise a provider setting could supply a different mode at launch.
        params
            .mode
            .get_or_insert_with(|| provider::non_auto_default_mode(provider).to_owned());
        let auto_approve =
            provider::validate_mode(provider, params.mode.as_deref()).map_err(invalid)?;
        Ok(ScheduleTarget::NewAgent {
            workspace_id: params.workspace_id,
            provider,
            model: params.model,
            mode: params.mode,
            auto_approve,
        })
    }

    fn target_status(&self, target: &ScheduleTarget) -> Result<TargetStatus, ScheduleError> {
        #[cfg(test)]
        if let Some(check) = &self.on_target_check {
            check();
        }
        let (workspace_id, heartbeat) = match target {
            ScheduleTarget::NewAgent { workspace_id, .. } => (workspace_id.clone(), None),
            ScheduleTarget::Agent { agent_id } => match self.agents.heartbeat_target(agent_id) {
                Ok(agent) => (agent.workspace_id.clone(), Some(agent)),
                Err(AgentError::NotFound(_)) => {
                    return Ok(TargetStatus::Unavailable("agent_archived"));
                }
                Err(_) => return Err(ScheduleError::Target),
            },
        };
        match self.workspaces.get_workspace(&workspace_id) {
            Ok(workspace) if workspace.state == WorkspaceState::Active => {}
            Ok(_) | Err(WorkspaceError::NotFound(_)) => {
                return Ok(TargetStatus::Unavailable("workspace_unavailable"));
            }
            Err(_) => return Err(ScheduleError::Target),
        }
        if heartbeat
            .as_ref()
            .is_some_and(|agent| agent.state == AgentState::Archived)
        {
            Ok(TargetStatus::Unavailable("agent_archived"))
        } else {
            Ok(TargetStatus::Available(heartbeat))
        }
    }

    async fn try_run(
        &self,
        schedule: &mut Schedule,
        status: TargetStatus,
        manual: bool,
    ) -> Result<RunOutcome, ScheduleError> {
        let heartbeat = match status {
            TargetStatus::Available(heartbeat) => heartbeat,
            TargetStatus::Unavailable(reason) => {
                end(schedule, reason);
                return Ok(skipped(reason));
            }
        };
        match &schedule.target {
            ScheduleTarget::NewAgent {
                workspace_id,
                provider,
                model,
                mode,
                ..
            } => {
                if let Some(id) = &schedule.last_agent_id {
                    let previous = self
                        .agents
                        .live_state(id)
                        .map_or_else(|| self.agents.get(id).map(|agent| agent.state), Ok);
                    match previous {
                        Ok(state) if busy(state) => {
                            if manual {
                                return Err(ScheduleError::InvalidState("previous_run_active"));
                            }
                            return Ok(skipped("previous_run_active"));
                        }
                        Ok(_) | Err(AgentError::NotFound(_)) => {}
                        Err(err) => return Ok(agent_failure(&err)),
                    }
                }
                if !self.agents.provider_available(*provider) {
                    return Ok(failed("provider_unavailable"));
                }
                let first_line = schedule.prompt.lines().next().unwrap_or_default();
                let title = match &schedule.name {
                    Some(name) => format!("{name}: {first_line}"),
                    None => first_line.to_owned(),
                };
                let params = AgentCreateParams {
                    title,
                    initial_prompt: schedule.prompt.clone(),
                    labels: BTreeMap::from([("schedule".to_owned(), schedule.id.to_string())]),
                    ..agent_params(
                        workspace_id.clone(),
                        Some(*provider),
                        None,
                        model.clone(),
                        mode.clone(),
                    )
                };
                match self
                    .agents
                    .create_with(
                        params,
                        CreateOptions {
                            stop_when_idle: true,
                            archive_when_done: schedule.archive_when_done,
                        },
                    )
                    .await
                {
                    Ok(agent) => Ok(RunOutcome::Started { agent_id: agent.id }),
                    Err(err) => Ok(agent_failure(&err)),
                }
            }
            ScheduleTarget::Agent { agent_id } => {
                let target = heartbeat.ok_or(ScheduleError::Target)?;
                let outcome = if target.state == AgentState::Idle {
                    match self
                        .agents
                        .send_if_idle(agent_id, target, schedule.prompt.clone())
                        .await
                    {
                        Ok(outcome) => RunOutcome::Sent {
                            agent_id: agent_id.clone(),
                            outcome,
                        },
                        Err(AgentError::InvalidState { state }) => match state.as_str() {
                            "running" | "starting" | "waiting_permission" => skipped("agent_busy"),
                            "stopped" | "failed" => skipped("agent_not_running"),
                            "archived" => {
                                end(schedule, "agent_archived");
                                skipped("agent_archived")
                            }
                            _ => failed("invalid_state"),
                        },
                        Err(AgentError::NotFound(_)) => {
                            end(schedule, "agent_archived");
                            skipped("agent_archived")
                        }
                        Err(err) => agent_failure(&err),
                    }
                } else if busy(target.state) {
                    skipped("agent_busy")
                } else {
                    skipped("agent_not_running")
                };
                Ok(outcome)
            }
        }
    }

    fn persist(&self, entry: &mut Entry) -> Result<(), ScheduleError> {
        if let Some(schedule) = &entry.schedule {
            self.publish(schedule, entry.timing);
        }
        entry.dirty = true;
        self.flush(entry)
    }

    fn publish(&self, schedule: &Arc<Schedule>, timing: ScheduleTiming) {
        self.view
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(schedule.id.clone(), (Arc::clone(schedule), timing));
    }

    fn flush(&self, entry: &mut Entry) -> Result<(), ScheduleError> {
        if entry.dirty {
            if let Some(schedule) = &entry.schedule {
                self.store.put_schedule_record(schedule, entry.timing)?;
            }
            entry.dirty = false;
        }
        Ok(())
    }
}

fn new_entry(schedule: Arc<Schedule>, timing: ScheduleTiming) -> Arc<Mutex<Entry>> {
    Arc::new(Mutex::new(Entry {
        timing,
        schedule: Some(schedule),
        dirty: false,
    }))
}

fn agent_params(
    workspace_id: WorkspaceId,
    provider: Option<ProviderKind>,
    profile: Option<String>,
    model: Option<String>,
    mode: Option<String>,
) -> AgentCreateParams {
    AgentCreateParams {
        workspace_id,
        provider,
        profile,
        model,
        mode,
        title: String::new(),
        initial_prompt: String::new(),
        labels: BTreeMap::new(),
        parent_id: None,
        mcp: false,
    }
}

fn record(
    schedule: &mut Schedule,
    scheduled_for: i64,
    now: i64,
    outcome: RunOutcome,
) -> ScheduleRun {
    match &outcome {
        RunOutcome::Started { agent_id } | RunOutcome::Sent { agent_id, .. } => {
            schedule.runs = schedule.runs.saturating_add(1);
            schedule.last_agent_id = Some(agent_id.clone());
            if let Some(reason) = limit_reached(schedule, now) {
                end(schedule, reason);
            }
        }
        _ => {}
    }
    let run = ScheduleRun {
        scheduled_for,
        at: now,
        outcome,
    };
    schedule.recent_runs.push(run.clone());
    let excess = schedule.recent_runs.len().saturating_sub(MAX_RECENT_RUNS);
    schedule.recent_runs.drain(..excess);
    run
}

fn limit_reached(schedule: &Schedule, now: i64) -> Option<&'static str> {
    if schedule.max_runs.is_some_and(|max| schedule.runs >= max) {
        Some("max_runs")
    } else if schedule.expires_at.is_some_and(|expiry| now >= expiry) {
        Some("expired")
    } else {
        None
    }
}

fn end(schedule: &mut Schedule, reason: &'static str) {
    schedule.state = ScheduleState::Ended;
    schedule.end_reason = Some(reason.to_owned());
    schedule.next_run_at = None;
}

fn busy(state: AgentState) -> bool {
    matches!(
        state,
        AgentState::Starting | AgentState::Running | AgentState::WaitingPermission
    )
}

fn target_kind(target: &ScheduleTarget) -> ScheduleKind {
    match target {
        ScheduleTarget::NewAgent { .. } => ScheduleKind::NewAgent,
        ScheduleTarget::Agent { .. } => ScheduleKind::Agent,
    }
}

fn validate_settings(
    prompt: &str,
    max_runs: Option<u32>,
    name: Option<&str>,
    cron: &str,
) -> Result<(), ScheduleError> {
    if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
        return Err(invalid("prompt must be nonempty and at most 64 KiB"));
    }
    if max_runs == Some(0) {
        return Err(invalid("max_runs must be positive"));
    }
    validate_field_len("name", name.unwrap_or_default())?;
    validate_field_len("cron", cron)
}

fn validate_field_len(field: &str, value: &str) -> Result<(), ScheduleError> {
    if value.len() > MAX_FIELD_BYTES {
        return Err(invalid(format!(
            "schedule {field} must be at most {MAX_FIELD_BYTES} bytes"
        )));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> ScheduleError {
    ScheduleError::InvalidParams(message.into())
}

fn skipped(reason: &'static str) -> RunOutcome {
    RunOutcome::Skipped {
        reason: reason.to_owned(),
    }
}

fn agent_failure(err: &AgentError) -> RunOutcome {
    let kind = match err {
        AgentError::Provider(_) => "provider",
        AgentError::Storage(_) => "storage",
        AgentError::InvalidParams(_) => "invalid_params",
        AgentError::NotFound(_) => "not_found",
        _ => "invalid_state",
    };
    failed(kind)
}

fn failed(kind: &'static str) -> RunOutcome {
    RunOutcome::Failed {
        error_kind: kind.to_owned(),
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

fn stopping(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

fn log_join(result: Option<Result<(), tokio::task::JoinError>>) {
    if result.is_some_and(|result| result.is_err()) {
        tracing::warn!(error_kind = "task", "schedule worker stopped unexpectedly");
    }
}

async fn drain(runs: &mut JoinSet<()>) {
    while let Some(result) = runs.join_next().await {
        log_join(Some(result));
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::pin::pin;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::task::Poll;

    use dgc_protocol::ids::ProjectId;
    use dgc_protocol::model::{Isolation, Workspace};
    use tokio::time::timeout;

    use super::*;
    use crate::config::DaemonConfig;
    use crate::paths::DaemonPaths;
    use crate::schedule::localtime::LocalDateTime;
    use crate::schedule::localtime::tests::FixedOffsetClock;

    const NOW: i64 = 1_800_000_015;
    const DUE: i64 = 1_800_000_060;

    struct TestClock(AtomicI64);

    impl LocalClock for TestClock {
        fn now_unix(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
        fn to_local(&self, unix: i64) -> LocalDateTime {
            FixedOffsetClock(0).to_local(unix)
        }
        fn from_local(&self, y: i32, mo: u32, d: u32, h: u32, mi: u32) -> Option<i64> {
            FixedOffsetClock(0).from_local(y, mo, d, h, mi)
        }
    }

    fn fixture() -> (
        tempfile::TempDir,
        ScheduleManager,
        Arc<TestClock>,
        ScheduleCreateParams,
    ) {
        let clock = Arc::new(TestClock(AtomicI64::new(NOW)));
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            isolation: Isolation::Local,
            path: dir.path().to_owned(),
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: String::new(),
        };
        store.put_workspace(&workspace).expect("workspace");
        let workspaces = Arc::new(WorkspaceManager::new(
            Arc::clone(&store),
            paths.worktrees_dir.clone(),
        ));
        let agents = Arc::new(AgentManager::new(
            Arc::clone(&store),
            paths,
            DaemonConfig::default(),
            Default::default(),
        ));
        let manager = ScheduleManager::new(
            Arc::clone(&store),
            Arc::clone(&agents),
            workspaces,
            clock.clone(),
        )
        .expect("schedule manager");
        let params = ScheduleCreateParams {
            name: None,
            target: ScheduleTargetParams::NewAgent {
                workspace_id: workspace.id,
                provider: Some(ProviderKind::Codex),
                profile: None,
                model: None,
                mode: None,
            },
            prompt: "synthetic scheduled turn".to_owned(),
            cron: "* * * * *".to_owned(),
            max_runs: None,
            archive_when_done: false,
            expires_at: None,
        };
        (dir, manager, clock, params)
    }

    fn update_params(id: &ScheduleId) -> ScheduleUpdateParams {
        ScheduleUpdateParams {
            id: id.clone(),
            kind: ScheduleKind::NewAgent,
            name: None,
            prompt: None,
            cron: None,
            max_runs: None,
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn schedule_update_preserves_consumed_time_and_history_after_restart() {
        let (_dir, manager, clock, params) = fixture();
        let schedule = manager.create(params).await.expect("create");
        let id = &schedule.id;
        // Consume the first minute, then edit after a backward clock jump.
        manager.tick(DUE + 121).await;
        let mut edit = update_params(id);
        edit.cron = Some("1-4 * * * *".into());
        edit.prompt = Some("new prompt".into());
        edit.expires_at = Some(DUE + 180);
        let updated = manager.update(edit).await.expect("update");
        assert_eq!(updated.next_run_at, Some(DUE + 60));
        assert_eq!(updated.target, schedule.target);
        assert_eq!(updated.recent_runs.len(), 1);
        assert_eq!(updated.recent_runs[0].outcome, RunOutcome::Missed);
        let restarted =
            ScheduleManager::new(manager.store, manager.agents, manager.workspaces, clock)
                .expect("restart");
        restarted.tick(DUE).await;
        let next = restarted
            .next(ScheduleNextParams {
                id: id.clone(),
                count: 10,
            })
            .expect("preview");
        assert_eq!(next.times, [DUE + 60, DUE + 120]);
        assert_eq!(restarted.get(id).expect("snapshot"), updated);
        let row = restarted.list(None).expect("list").pop().expect("entry");
        assert_eq!(row.last_issue_at, Some(DUE + 121));
        assert_eq!(row.consecutive_issues, 1);
    }

    #[tokio::test]
    async fn schedule_update_validates_atomically_and_cannot_revive_expired_entries() {
        let (_dir, manager, clock, mut params) = fixture();
        params.expires_at = Some(DUE);
        let schedule = manager.create(params).await.expect("create");
        let id = &schedule.id;
        let base = update_params(id);
        for invalid in [
            base.clone(),
            ScheduleUpdateParams {
                cron: Some("0 8 31 feb *".into()),
                name: Some("changed".into()),
                ..base.clone()
            },
            ScheduleUpdateParams {
                name: Some("x".repeat(MAX_FIELD_BYTES + 1)),
                ..base.clone()
            },
            ScheduleUpdateParams {
                prompt: Some(" ".into()),
                ..base.clone()
            },
            ScheduleUpdateParams {
                max_runs: Some(0),
                ..base.clone()
            },
            ScheduleUpdateParams {
                expires_at: Some(NOW),
                ..base.clone()
            },
            ScheduleUpdateParams {
                kind: ScheduleKind::Agent,
                name: Some("changed".into()),
                ..base.clone()
            },
        ] {
            assert_eq!(
                manager
                    .update(invalid)
                    .await
                    .expect_err("invalid update")
                    .code(),
                INVALID_PARAMS
            );
        }
        for count in [0, 101] {
            assert_eq!(
                manager
                    .next(ScheduleNextParams {
                        id: id.clone(),
                        count
                    })
                    .expect_err("invalid preview")
                    .code(),
                INVALID_PARAMS
            );
        }
        clock.0.store(DUE, Ordering::SeqCst);
        let extend = ScheduleUpdateParams {
            expires_at: Some(DUE + 600),
            ..base
        };
        assert_eq!(
            manager
                .update(extend.clone())
                .await
                .expect_err("expired before tick")
                .code(),
            INVALID_STATE
        );
        assert_eq!(manager.get(id).expect("view"), schedule);
        assert_eq!(
            manager.store.get_schedule(id).expect("read").as_ref(),
            Some(&schedule)
        );
        manager.tick(DUE).await;
        assert_eq!(
            manager.update(extend).await.expect_err("ended").code(),
            INVALID_STATE
        );
    }

    async fn blocked_tick(delay: i64, expiry: Option<i64>) -> Schedule {
        let (_dir, manager, clock, mut params) = fixture();
        params.expires_at = expiry;
        let schedule = manager.create(params).await.unwrap();
        assert_eq!(schedule.next_run_at, Some(DUE));
        let entry = manager.entry(&schedule.id).await.unwrap();
        let manager = Arc::new(manager);
        let gate = manager.exclude_runs().await;
        let (shutdown, rx) = watch::channel(false);
        clock.0.store(DUE, Ordering::SeqCst);
        let scheduler = manager.clone().spawn_loop(rx);
        // Wait until the scheduler has selected this entry and is blocked
        // behind a workspace archive, without advancing real wall time.
        timeout(Duration::from_secs(5), async {
            while entry.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        clock.0.store(DUE + delay, Ordering::SeqCst);
        drop(gate);
        drop(entry.lock().await);
        shutdown.send(true).unwrap();
        scheduler.await.unwrap();
        manager.store.get_schedule(&schedule.id).unwrap().unwrap()
    }

    #[tokio::test]
    async fn dispatch_state_tick_counts_time_spent_checking_the_target() {
        let (_dir, mut manager, clock, params) = fixture();
        let schedule = manager.create(params).await.unwrap();
        let entry = manager.entry(&schedule.id).await.unwrap();
        clock.0.store(DUE + 120, Ordering::SeqCst);
        manager.on_target_check = Some(Arc::new(move || {
            clock.0.store(DUE + 121, Ordering::SeqCst);
        }));
        manager
            .tick_entry(None, None, entry.lock_owned().await)
            .await
            .unwrap();
        let stored = manager.get(&schedule.id).unwrap();
        assert_eq!(stored.recent_runs[0].outcome, RunOutcome::Missed);
        assert_eq!(stored.recent_runs[0].at, DUE + 121);
    }

    #[tokio::test]
    async fn dispatch_state_manual_run_checks_expiry_after_target_lookup() {
        let (_dir, mut manager, clock, mut params) = fixture();
        params.expires_at = Some(DUE);
        let schedule = manager.create(params).await.unwrap();
        manager.on_target_check = Some(Arc::new(move || {
            clock.0.store(DUE, Ordering::SeqCst);
        }));
        let result = manager.run_inner(&schedule.id, None, None).await;
        assert!(matches!(result, Err(ScheduleError::InvalidState("ended"))));
        let stored = manager.get(&schedule.id).unwrap();
        assert_eq!(stored.end_reason.as_deref(), Some("expired"));
        assert!(stored.recent_runs.is_empty());
    }

    #[tokio::test]
    async fn dispatch_state_tick_checks_expiry_after_archive() {
        let schedule = blocked_tick(1, Some(DUE + 1)).await;
        assert_eq!(schedule.end_reason.as_deref(), Some("expired"));
        assert!(schedule.recent_runs.is_empty());
    }

    #[tokio::test]
    async fn dispatch_state_tick_checks_grace_after_archive() {
        let late = blocked_tick(121, None).await;
        assert_eq!(late.recent_runs[0].outcome, RunOutcome::Missed);
        assert_eq!(late.recent_runs[0].scheduled_for, DUE);
        assert_eq!(late.recent_runs[0].at, DUE + 121);
        assert_eq!(late.next_run_at, Some(DUE + 180));
        let boundary = blocked_tick(120, None).await;
        assert_eq!(
            boundary.recent_runs[0].outcome,
            failed("provider_unavailable")
        );
        assert_eq!(boundary.recent_runs[0].at, DUE + 120);
    }

    #[tokio::test]
    async fn dispatch_state_tick_waits_again_if_clock_moved_back() {
        let schedule = blocked_tick(-1, None).await;
        assert!(schedule.recent_runs.is_empty());
        assert_eq!(schedule.next_run_at, Some(DUE));
    }

    #[tokio::test]
    async fn dispatch_state_create_and_resume_skip_occurrences_during_wait() {
        let (_dir, manager, clock, params) = fixture();
        let gate = manager.exclude_runs().await;
        let mut create = pin!(manager.create(params));
        assert!(
            poll_fn(|cx| Poll::Ready(create.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        clock.0.store(DUE, Ordering::SeqCst);
        drop(gate);
        let schedule = create.await.unwrap();
        assert_eq!(schedule.next_run_at, Some(DUE + 60));
        manager.pause(&schedule.id).await.unwrap();
        let entry = manager.entry(&schedule.id).await.unwrap();
        let guard = entry.lock().await;
        let mut resume = pin!(manager.resume(&schedule.id));
        assert!(
            poll_fn(|cx| Poll::Ready(resume.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        clock.0.store(DUE + 60, Ordering::SeqCst);
        drop(guard);
        assert_eq!(resume.await.unwrap().next_run_at, Some(DUE + 120));
    }

    #[tokio::test]
    async fn dispatch_state_create_rejects_expiry_during_archive() {
        let (_dir, manager, clock, mut params) = fixture();
        params.expires_at = Some(DUE);
        let gate = manager.exclude_runs().await;
        let mut create = pin!(manager.create(params));
        assert!(
            poll_fn(|cx| Poll::Ready(create.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        clock.0.store(DUE, Ordering::SeqCst);
        drop(gate);
        assert!(matches!(create.await, Err(ScheduleError::InvalidParams(_))));
        assert!(manager.store.list_schedules().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_state_resume_checks_time_after_entry_wait() {
        let (_dir, manager, clock, mut params) = fixture();
        params.expires_at = Some(DUE);
        let schedule = manager.create(params).await.unwrap();
        manager.pause(&schedule.id).await.unwrap();
        let entry = manager.entry(&schedule.id).await.unwrap();
        let guard = entry.lock().await;
        let mut resume = pin!(manager.resume(&schedule.id));
        assert!(
            poll_fn(|cx| Poll::Ready(resume.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        clock.0.store(DUE, Ordering::SeqCst);
        drop(guard);
        assert!(matches!(
            resume.await,
            Err(ScheduleError::InvalidState("ended"))
        ));
        assert_eq!(
            manager.get(&schedule.id).unwrap().end_reason.as_deref(),
            Some("expired")
        );
    }

    #[tokio::test]
    async fn schedule_tick_waits_for_a_removal_holding_the_entry() {
        let (_dir, manager, _clock, params) = fixture();
        let store = &manager.store;
        let agents = &manager.agents;
        let schedule = manager.create_at(params, NOW).await.expect("schedule");

        // Hold the registry open after remove has locked and tombstoned its
        // entry. The due tick must pass the queued registry write first.
        let registry = manager.entries.read().await;
        let entry = registry.get(&schedule.id).expect("registered schedule");
        let mut remove = pin!(manager.remove(&schedule.id));
        assert!(
            poll_fn(|cx| Poll::Ready(remove.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        assert!(entry.try_lock().is_err(), "remove holds the entry");
        assert!(
            store
                .get_schedule(&schedule.id)
                .expect("check disk")
                .is_none()
        );
        let mut tick = pin!(manager.tick(schedule.next_run_at.expect("due time")));
        assert!(
            poll_fn(|cx| Poll::Ready(tick.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        drop(registry);
        timeout(Duration::from_secs(5), async {
            remove.await.expect("remove completes");
            tick.await;
        })
        .await
        .expect("removal releases the tick");

        assert_eq!(
            manager
                .get(&schedule.id)
                .expect_err("no resurrection")
                .code(),
            NOT_FOUND
        );
        assert!(
            store
                .get_schedule(&schedule.id)
                .expect("check disk")
                .is_none()
        );
        assert!(agents.list().expect("list agents").is_empty());
    }
}
