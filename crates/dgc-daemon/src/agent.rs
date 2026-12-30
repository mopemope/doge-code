//! AgentManager: the agent state machine over provider sessions.
//!
//! - Each live agent (from `create`/`resume` until it fails, stops or is
//!   archived) has one tokio task, its actor (`actor.rs`), that owns the
//!   `ProviderSession` and the message queue. The manager sends it
//!   `Command`s over an mpsc channel and gets the answer on a oneshot, so a
//!   command sent while the agent is starting is handled once the start ends.
//! - Agent records live in the [`Store`] and are rewritten on every change;
//!   `get`/`list` read them from there.
//! - Every event is appended to the agent's [`EventLog`] first, then sent on
//!   one global broadcast channel (capacity [`EVENTS_CHANNEL_CAPACITY`]), so a
//!   subscriber can always backfill from the log by `seq`. Broadcast sends
//!   never block: a subscriber that stops reading only lags itself.
//! - The message queue is persisted to `<state>/agents/<id>/queue.json` on
//!   every change and loaded again by `resume`.
//! - Open log handles are bounded (see [`LogCache`]): live agents keep theirs,
//!   at most [`MAX_IDLE_LOG_HANDLES`] other agents' handles are cached.
//! - `live` precedes the log cache and per-agent log locks. The cache lock
//!   is released before waiting on a log slot or doing file I/O.
//!   `permissions` is never held while taking another lock, and no lock
//!   is held across an `.await`.
//!   Agents that are not live are changed only while holding `live`, so such a
//!   change cannot race with a resume or with an actor's final transition.
//! - Provider calls are bounded by [`ProviderTimeouts`]; a call that times
//!   out fails the agent, so a wedged session never blocks archive.
//! - Tracing carries ids and states only, never prompt or output text.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::time::{Duration, SystemTime};

use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::{AgentId, PermissionId, TurnId, WorkspaceId};
use dgc_protocol::methods::{
    AgentCreateParams, AgentEventsParams, AgentHandoffParams, AgentHandoffResult, AgentPurgeParams,
    AgentPurgeResult, AgentSendParams, HANDOFF_CHANGED, MAX_EVENTS_LIMIT, PermissionRespondParams,
    PurgeSkipReason, PurgeSkipped,
};
use dgc_protocol::model::{
    Agent, AgentState, PendingPermission, ProviderKind, Resolution, SendBehavior, SendOutcome,
    Workspace, WorkspaceState,
};
use dgc_protocol::rpc::{INTERNAL, INVALID_PARAMS, INVALID_STATE, NOT_FOUND};
use dgc_protocol::{
    AGENT_LIST_PAGE_BYTES, MAX_AGENT_DEPTH, MAX_AGENT_LABELS, MAX_LABEL_KEY_BYTES,
    MAX_LABEL_VALUE_BYTES, chunk_text, truncate_title,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, RwLockWriteGuard, broadcast, mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};

mod actor;
pub(crate) mod delivery;
pub(crate) mod integration;
mod ledger;
mod queue;
mod receipt;
mod retention;
pub(crate) mod review;
pub(crate) mod runs;
pub(crate) mod workflow;

use self::actor::{Command, Launch, Start, run_actor};
use crate::config::{DaemonConfig, ProfileConfig};
use crate::events_log::{EventHistory, EventLog, EventLogError};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::generation::PreviousProviders;
use crate::paths::{DaemonPaths, ensure_private_dir};
use crate::provider::{
    McpLaunch, PermissionResponse, ProviderAdapter, ProviderError, non_auto_default_mode,
};
use crate::store::{Store, write_atomic};
use crate::time::{now_rfc3339, parse_rfc3339, rfc3339_before_at};

/// Capacity of the global event broadcast channel.
pub const EVENTS_CHANNEL_CAPACITY: usize = 1024;
const COMMAND_CHANNEL_CAPACITY: usize = 64;
const QUEUE_VERSION: u32 = 1;
// A v1-only reader ignores new item fields and would silently send held input.
const HELD_QUEUE_VERSION: u32 = 2;
const QUEUE_FILE: &str = "queue.json";
/// Most event log handles kept open for agents that are not live (read
/// through `events_page`), beyond the handles of live agents.
const MAX_IDLE_LOG_HANDLES: usize = 64;
/// Directory under the state dir holding agent records (same as `Store`).
const AGENTS_DIR: &str = "agents";
const PURGE_CHUNK_SIZE: usize = 256;

/// Walk stored parent IDs, including archived intermediates. Bound the walk
/// even when a malformed record contains a cycle.
pub(crate) fn ancestors<'a>(
    parents: &'a HashMap<AgentId, AgentId>,
    id: &AgentId,
) -> impl Iterator<Item = &'a AgentId> {
    std::iter::successors(parents.get(id), |parent| parents.get(*parent))
        .take(MAX_AGENT_DEPTH as usize)
}
const MAX_MODEL_BYTES: usize = 256;
/// How long archive (and a failing agent) waits for its session to end.
const SESSION_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// Extra time `shutdown_all` gives actors beyond the session grace.
pub(crate) const SHUTDOWN_MARGIN: Duration = Duration::from_millis(500);
/// After the shutdown deadline, aborted actors get this long to drop their
/// provider sessions (which kills each provider's process group).
pub const ACTOR_ABORT_WAIT: Duration = Duration::from_secs(2);
/// Default bound on `ProviderAdapter::start`.
pub const PROVIDER_START_TIMEOUT: Duration = Duration::from_secs(60);
/// Default bound on each `ProviderSession` call other than `shutdown`.
pub const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds on provider calls. A call that exceeds its bound fails the agent,
/// so one wedged session cannot block the agent's later commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderTimeouts {
    pub start: Duration,
    pub call: Duration,
}

impl Default for ProviderTimeouts {
    fn default() -> Self {
        Self {
            start: PROVIDER_START_TIMEOUT,
            call: PROVIDER_CALL_TIMEOUT,
        }
    }
}

/// Agent operation failures. Messages never contain prompt or agent text.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// The named entity (`agent`, `workspace`, `permission`) does not exist.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// Not allowed now; `state` is the agent state in snake_case, or
    /// `workspace_archived`.
    #[error("operation not allowed in state {state}")]
    InvalidState { state: String },
    #[error("operation not allowed in state agent_limit_reached")]
    Capacity,
    #[error("a process started by the previous daemon for this agent is still running (pid {0})")]
    PreviousProvider(libc::pid_t),
    #[error(transparent)]
    McpLaunch(#[from] McpLaunchError),
    #[error("{}", HANDOFF_CHANGED)]
    HandoffChanged,
    #[error("{0}")]
    InvalidParams(String),
    #[error("provider error: {0}")]
    Provider(String),
    #[error("storage error: {0}")]
    Storage(String),
}

impl AgentError {
    /// JSON-RPC error code for this failure.
    pub fn code(&self) -> i32 {
        match self {
            Self::NotFound(_) => NOT_FOUND,
            Self::Capacity
            | Self::InvalidState { .. }
            | Self::PreviousProvider(_)
            | Self::McpLaunch(_)
            | Self::HandoffChanged => INVALID_STATE,
            Self::InvalidParams(_) => INVALID_PARAMS,
            Self::Provider(_) | Self::Storage(_) => INTERNAL,
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::Capacity | Self::InvalidState { .. } | Self::PreviousProvider(_) => {
                "invalid_state"
            }
            Self::McpLaunch(_) => "mcp_launch",
            Self::HandoffChanged => "handoff_changed",
            Self::InvalidParams(_) => "invalid_params",
            Self::Provider(_) => "provider",
            Self::Storage(_) => "storage",
        }
    }

    fn state(state: AgentState) -> Self {
        Self::InvalidState {
            state: state_label(state).to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum McpLaunchError {
    #[error("cannot attach the dgc MCP server: daemon executable path is unavailable or not UTF-8")]
    ExecutableUnavailable,
    #[error("cannot attach the dgc MCP server: a daemon path environment variable is not UTF-8")]
    EnvironmentNotUtf8,
    #[error(
        "cannot attach the dgc MCP server: could not resolve DGC_STATE_ROOT to an absolute path"
    )]
    StateRootUnavailable,
}

fn state_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Starting => "starting",
        AgentState::Idle => "idle",
        AgentState::Running => "running",
        AgentState::WaitingPermission => "waiting_permission",
        AgentState::Stopped => "stopped",
        AgentState::Failed => "failed",
        AgentState::Archived => "archived",
    }
}

fn storage(err: impl std::fmt::Display) -> AgentError {
    AgentError::Storage(err.to_string())
}

fn provider(err: ProviderError) -> AgentError {
    AgentError::Provider(err.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueueItem {
    #[serde(default)]
    id: Option<dgc_protocol::ids::MessageId>,
    #[serde(default)]
    held: bool,
    text: String,
    behavior: SendBehavior,
}

#[derive(Serialize)]
struct QueueFileRef<'a> {
    version: u32,
    items: &'a VecDeque<QueueItem>,
}

#[derive(Deserialize)]
struct QueueFile {
    version: u32,
    items: VecDeque<QueueItem>,
}

/// Read a persisted queue; a missing file is an empty queue.
fn read_queue(path: &Path) -> Result<VecDeque<QueueItem>, AgentError> {
    let read_error = |e: io::Error| storage(format_args!("cannot read {}: {e}", path.display()));
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(err) => return Err(read_error(err)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(read_error)?;
    let parsed: QueueFile = serde_json::from_slice(&bytes)
        .map_err(|e| storage(format_args!("invalid {}: {e}", path.display())))?;
    if !matches!(parsed.version, QUEUE_VERSION | HELD_QUEUE_VERSION) {
        return Err(storage(format_args!(
            "{} has unsupported version {}",
            path.display(),
            parsed.version
        )));
    }
    if parsed
        .items
        .iter()
        .any(|item| item.held != (parsed.version == HELD_QUEUE_VERSION))
    {
        return Err(storage("inconsistent queue hold state"));
    }
    Ok(parsed.items)
}

fn load_queue(path: &Path) -> Result<VecDeque<QueueItem>, AgentError> {
    let mut items = read_queue(path)?;
    let mut ids = std::collections::HashSet::new();
    let mut migrated = false;
    for item in &mut items {
        if item.id.is_none() {
            item.id = Some(dgc_protocol::ids::MessageId::generate());
            migrated = true;
        }
        if !ids.insert(item.id.clone()) {
            return Err(storage("duplicate message ID"));
        }
    }
    if migrated {
        save_queue(path, &items)?;
    }
    Ok(items)
}

fn save_queue(path: &Path, items: &VecDeque<QueueItem>) -> Result<(), AgentError> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir).map_err(storage)?;
    }
    let bytes = serde_json::to_vec(&QueueFileRef {
        version: if items.front().is_some_and(|i| i.held) {
            HELD_QUEUE_VERSION
        } else {
            QUEUE_VERSION
        },
        items,
    })
    .map_err(storage)?;
    write_atomic(path, &bytes).map_err(storage)
}

struct PendingEntry {
    // Unique for the lifetime of a provider session, including across resume.
    generation: Arc<()>,
    permission: PendingPermission,
    provider_request_id: String,
}

type LogSlot = Arc<Mutex<Option<EventLog>>>;

struct CachedLog {
    log: LogSlot,
    /// Value of [`LogCache::tick`] at the last use.
    last_used: u64,
}

/// One slot per agent, shared by appends and reads, with an append handle
/// opened on first use by the writer or ordinary event paging.
///
/// Handles of live agents are never evicted: a live agent appends through
/// its handle, and a second handle for the same file would hand out `seq`
/// numbers twice. Handles of agents that are not live are evicted least
/// recently used first beyond [`MAX_IDLE_LOG_HANDLES`], and dropped when the
/// agent is archived.
///
/// Log-lock invariant (the subscription seam relies on it): `emit` appends
/// and broadcasts under the agent's log lock, and `events_page` reads under
/// the same lock. Eviction keeps that intact because it only removes a handle
/// that nothing else holds (`Arc::strong_count == 1`, checked under the
/// `logs` lock, which also guards every clone), so no append or read can be
/// in flight on an evicted handle. Re-opening the log of an agent that is not
/// live is safe: the only appends to such an agent are state changes made
/// while holding `live`, each through whichever single handle is cached.
#[derive(Default)]
struct LogCache {
    logs: HashMap<AgentId, CachedLog>,
    /// Agents with an actor; maintained under `live` by `register_live` and
    /// `Shared::finish`.
    live: HashSet<AgentId>,
    tick: u64,
}

impl LogCache {
    fn get_or_insert(&mut self, id: &AgentId) -> LogSlot {
        self.tick += 1;
        let tick = self.tick;
        if let Some(cached) = self.logs.get_mut(id) {
            cached.last_used = tick;
            return Arc::clone(&cached.log);
        }
        let log = Arc::new(Mutex::new(None));
        self.logs.insert(
            id.clone(),
            CachedLog {
                log: Arc::clone(&log),
                last_used: tick,
            },
        );
        self.evict();
        log
    }

    /// Drop least recently used handles of non-live agents beyond the bound.
    /// Handles in use are skipped; the cache may exceed the bound until they
    /// are released.
    fn evict(&mut self) {
        let mut idle = self
            .logs
            .iter()
            .filter(|(id, _)| !self.live.contains(*id))
            .map(|(id, cached)| (cached.last_used, id.clone(), Arc::strong_count(&cached.log)))
            .collect::<Vec<_>>();
        if idle.len() <= MAX_IDLE_LOG_HANDLES {
            return;
        }
        idle.sort_by_key(|(last_used, ..)| *last_used);
        let excess = idle.len() - MAX_IDLE_LOG_HANDLES;
        let mut removed = 0;
        for (_, id, holders) in idle {
            if removed == excess {
                break;
            }
            if holders == 1 {
                self.logs.remove(&id);
                removed += 1;
            }
        }
    }

    fn mark_live(&mut self, id: &AgentId) {
        self.live.insert(id.clone());
    }

    fn mark_not_live(&mut self, id: &AgentId) {
        self.live.remove(id);
        self.evict();
    }

    /// Forget the agent's handle (it was archived; nothing appends again).
    fn forget(&mut self, id: &AgentId) {
        self.live.remove(id);
        self.logs.remove(id);
    }
}

/// Runtime facts needed for drain and workspace coordination. The on-disk
/// record can lag the actor or be absent from a best-effort listing.
struct LiveAgent {
    sender: mpsc::Sender<Command>,
    workspace_id: WorkspaceId,
    state: AgentState,
}

/// Bind a heartbeat to the actor whose workspace and state were checked.
/// A concurrent resume can replace the actor under the same agent ID.
pub(crate) struct HeartbeatTarget {
    pub(crate) workspace_id: WorkspaceId,
    pub(crate) state: AgentState,
    sender: Option<mpsc::Sender<Command>>,
}

/// State shared by the manager and every actor.
struct Shared {
    max_queued_messages: Option<usize>,
    ledger: Mutex<()>,
    slot_changed: tokio::sync::Notify,
    store: Arc<Store>,
    agents_dir: PathBuf,
    events_max_bytes: u64,
    events: broadcast::Sender<AgentEvent>,
    removals: watch::Sender<()>,
    live: Mutex<HashMap<AgentId, LiveAgent>>,
    // Read and advanced only under `live`. Every first record write goes
    // through create_in_workspace, including schedules and handoffs.
    create_generation: AtomicU64,
    logs: Mutex<LogCache>,
    permissions: Mutex<BTreeMap<PermissionId, PendingEntry>>,
    /// Actor tasks by agent. Lock order: `live` before `actors`.
    actors: Mutex<HashMap<AgentId, AbortHandle>>,
    /// Set by `shutdown_all`; actors cancelled after it are stopped, not failed.
    shutting_down: AtomicBool,
}

impl Shared {
    fn agent_dir(&self, id: &AgentId) -> PathBuf {
        self.agents_dir.join(id.as_str())
    }

    fn queue_path(&self, id: &AgentId) -> PathBuf {
        self.agent_dir(id).join(QUEUE_FILE)
    }

    fn log_slot(&self, id: &AgentId) -> LogSlot {
        lock(&self.logs).get_or_insert(id)
    }

    fn open_log<'a>(
        &self,
        id: &AgentId,
        slot: &'a mut Option<EventLog>,
    ) -> Result<&'a mut EventLog, AgentError> {
        match slot {
            Some(log) => Ok(log),
            None => Ok(slot.insert(
                EventLog::open(&self.agent_dir(id), id.clone(), self.events_max_bytes)
                    .map_err(storage)?,
            )),
        }
    }

    /// Register and supervise the actor while the caller holds `live`.
    fn spawn_actor(self: &Arc<Self>, live: &mut HashMap<AgentId, LiveAgent>, launch: Launch) {
        let id = launch.agent.id.clone();
        let (sender, commands) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        // Keep the channel's identity without keeping its send side alive.
        let identity = sender.downgrade();
        live.insert(
            id.clone(),
            LiveAgent {
                sender,
                workspace_id: launch.agent.workspace_id.clone(),
                state: launch.agent.state,
            },
        );
        lock(&self.logs).mark_live(&id);
        let shared = Arc::clone(self);
        let binding = launch.binding.clone();
        let actor = tokio::spawn(run_actor(Arc::clone(self), launch, commands));
        let abort = actor.abort_handle();
        let task = abort.id();
        lock(&self.actors).insert(id.clone(), abort);
        tokio::spawn(async move {
            // The actor future (including the provider session) has dropped
            // by the time the join completes.
            let outcome = actor.await;
            if outcome.is_err()
                && let Some(binding) = binding
            {
                binding.lost(&shared);
            }
            let kind = match &outcome {
                Ok(()) => "returned",
                Err(err) if err.is_panic() => "panic",
                Err(_) => "cancelled",
            };
            shared.actor_stopped(&id, &identity, kind);
            let mut actors = lock(&shared.actors);
            if actors.get(&id).is_some_and(|handle| handle.id() == task) {
                actors.remove(&id);
            }
        });
    }

    fn actor_stopped(&self, id: &AgentId, identity: &mpsc::WeakSender<Command>, kind: &str) {
        let mut live = lock(&self.live);
        let Some(current) = live.get(id) else {
            return;
        };
        if !identity
            .upgrade()
            .is_some_and(|sender| current.sender.same_channel(&sender))
        {
            // This actor finished normally and a resume already replaced it.
            return;
        }
        let aborted_at_shutdown = kind == "cancelled" && self.shutting_down.load(Ordering::SeqCst);
        if aborted_at_shutdown {
            info!(agent_id = %id, "agent actor aborted at shutdown");
        } else {
            warn!(agent_id = %id, kind, "agent actor stopped unexpectedly");
        }
        // The live permission map below is authoritative for an actor exit.
        if self.recover_history(id, false).is_err() {
            warn!(agent_id = %id, "cannot record lost turn");
        }
        self.cancel_pending(id);
        self.unregister_live(&mut live, id);
        match self.store.get_agent(id) {
            Ok(Some(mut agent)) if aborted_at_shutdown => {
                self.record_final_state(&mut agent, AgentState::Stopped);
            }
            Ok(Some(mut agent)) => {
                agent.last_error = Some("actor stopped unexpectedly".to_owned());
                self.record_final_state(&mut agent, AgentState::Failed);
            }
            _ => warn!(agent_id = %id, "could not load agent record after actor exit"),
        }
    }

    /// Append `kind` to the agent's log, then broadcast it. Broadcasting under
    /// the log lock keeps the live stream in `seq` order.
    fn emit(&self, id: &AgentId, kind: EventKind) -> Result<AgentEvent, AgentError> {
        self.emit_for(id, kind, None)
    }

    fn emit_for(
        &self,
        id: &AgentId,
        kind: EventKind,
        turn_id: Option<TurnId>,
    ) -> Result<AgentEvent, AgentError> {
        let slot = self.log_slot(id);
        let mut slot = lock(&slot);
        let event = self
            .open_log(id, &mut slot)?
            .append_for(kind, turn_id)
            .map_err(storage)?;
        // An error only means nobody is subscribed.
        let _ = self.events.send(event.clone());
        Ok(event)
    }

    /// Record a user message as one `UserMessage` event per chunk of at most
    /// [`MAX_EVENT_TEXT_BYTES`](dgc_protocol::MAX_EVENT_TEXT_BYTES), all with
    /// the same `behavior`.
    fn emit_user(
        &self,
        id: &AgentId,
        text: &str,
        behavior: SendBehavior,
        turn_id: Option<TurnId>,
    ) -> Result<(), AgentError> {
        for chunk in chunk_text(text) {
            self.emit_for(
                id,
                EventKind::UserMessage {
                    text: chunk,
                    behavior,
                },
                turn_id.clone(),
            )?;
        }
        Ok(())
    }

    /// Record the message that starts a turn: its `UserMessage` chunks, then
    /// one `TurnStarted`.
    fn emit_turn_start(
        &self,
        id: &AgentId,
        turn_id: TurnId,
        text: &str,
        behavior: SendBehavior,
    ) -> Result<(), AgentError> {
        self.emit_user(id, text, behavior, Some(turn_id.clone()))?;
        self.emit_for(id, EventKind::TurnStarted, Some(turn_id))
            .map(drop)
    }

    fn emit_or_warn(&self, id: &AgentId, kind: EventKind) {
        if let Err(err) = self.emit(id, kind) {
            warn!(agent_id = %id, error = %err, "could not record agent event");
        }
    }

    fn put_agent(&self, agent: &Agent) -> Result<(), AgentError> {
        self.store.put_agent(agent).map_err(storage)
    }

    /// Set, store and announce `state`.
    fn store_state(&self, agent: &mut Agent, state: AgentState) -> Result<(), AgentError> {
        agent.state = state;
        let stored = self.put_agent(agent);
        let emitted = self.emit(&agent.id, EventKind::StateChanged { state });
        stored.and(emitted.map(drop))
    }

    /// Resolve every still-pending permission of this agent as cancelled.
    fn cancel_pending(&self, agent_id: &AgentId) {
        let mut cancelled = Vec::new();
        lock(&self.permissions).retain(|id, entry| {
            let mine = entry.permission.agent_id == *agent_id;
            if mine {
                cancelled.push(id.clone());
            }
            !mine
        });
        cancelled.sort();
        for id in cancelled {
            self.emit_or_warn(
                agent_id,
                EventKind::PermissionResolved {
                    id,
                    resolution: Resolution::Cancelled,
                },
            );
        }
    }

    // The caller holds the lifecycle lock. Snapshot both decisions before
    // appending anything: even one recovery event can rotate out requests
    // or push them beyond the bounded permission scan.
    fn recover_history(&self, id: &AgentId, scan_permissions: bool) -> Result<(), AgentError> {
        let slot = self.log_slot(id);
        let mut slot = lock(&slot);
        let log = self.open_log(id, &mut slot)?;
        // Never synthesize a result from an agent state or a legacy record.
        let turn = log
            .read_tail(1)
            .map_err(storage)?
            .pop()
            .filter(|event| !matches!(event.kind, EventKind::TurnCompleted { .. }))
            .and_then(|event| event.turn_id);
        let requests = if scan_permissions {
            log.unresolved_permissions().map_err(storage)?
        } else {
            Vec::new()
        };
        // Include the caller's final state event.
        log.sequence_after(u64::from(turn.is_some()) + requests.len() as u64 + 1)
            .map_err(storage)?;
        let unknown = EventKind::TurnCompleted {
            outcome: dgc_protocol::event::TurnOutcome::Unknown,
            usage: None,
        };
        if requests.is_empty() {
            if turn.is_some() {
                let event = log.append_for(unknown, turn).map_err(storage)?;
                let _ = self.events.send(event);
            }
            return Ok(());
        }

        // Only restart recovery with pending requests needs a replacement.
        // Defer rotation to the next ordinary append (the stopped state).
        let mut events = Vec::with_capacity(requests.len() + 1);
        let mut push = |kind, turn_id| {
            events.push(AgentEvent {
                agent_id: id.clone(),
                turn_id,
                seq: log
                    .sequence_after(events.len() as u64 + 1)
                    .map_err(storage)?,
                at: now_rfc3339(),
                kind,
            });
            Ok::<_, AgentError>(())
        };
        if turn.is_some() {
            push(unknown, turn)?;
        }
        for request in requests {
            push(
                EventKind::PermissionResolved {
                    id: request,
                    resolution: Resolution::Cancelled,
                },
                None,
            )?;
        }
        slot.take()
            .ok_or_else(|| storage("missing recovery log"))?
            .commit_recovery(&events)
            .map_err(storage)?;
        for event in events {
            let _ = self.events.send(event);
        }
        Ok(())
    }

    /// Final transition of a live agent: leave the live set and store `state`
    /// in one step under `live`, so a concurrent resume or archive sees either
    /// the live actor or the final state.
    fn finish(&self, agent: &mut Agent, state: AgentState) {
        self.finish_with_archive(agent, state, false);
    }

    fn finish_with_archive(&self, agent: &mut Agent, state: AgentState, archive_when_done: bool) {
        let mut live = lock(&self.live);
        self.unregister_live(&mut live, &agent.id);
        let recorded = self.record_final_state(agent, state);
        if recorded
            && archive_when_done
            && let Err(err) = self.archive_record(agent)
        {
            warn!(agent_id = %agent.id, error_kind = err.kind(), "could not archive finished schedule agent");
        }
    }

    fn unregister_live(&self, live: &mut HashMap<AgentId, LiveAgent>, id: &AgentId) {
        live.remove(id);
        self.slot_changed.notify_one();
        lock(&self.logs).mark_not_live(id);
    }

    fn record_final_state(&self, agent: &mut Agent, state: AgentState) -> bool {
        let result = self.store_state(agent, state);
        if let Err(err) = &result {
            warn!(agent_id = %agent.id, ?state, error = %err, "could not store final agent state");
        }
        info!(agent_id = %agent.id, ?state, "agent is no longer live");
        result.is_ok()
    }

    fn archive_live(&self, agent: &mut Agent) -> Result<(), AgentError> {
        let mut live = lock(&self.live);
        self.unregister_live(&mut live, &agent.id);
        self.archive_record(agent)
    }

    /// The lifecycle lock excludes a new actor, child creation and purge.
    fn archive_record(&self, agent: &mut Agent) -> Result<(), AgentError> {
        // Only announce an archive after the record has been persisted.
        agent.state = AgentState::Archived;
        agent.archived_at = Some(now_rfc3339());
        let archived = self.put_agent(agent).and_then(|()| {
            self.emit(
                &agent.id,
                EventKind::StateChanged {
                    state: AgentState::Archived,
                },
            )
        });
        lock(&self.logs).forget(&agent.id);
        archived?;
        info!(agent_id = %agent.id, "agent archived");
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CreateOptions {
    pub stop_when_idle: bool,
    pub archive_when_done: bool,
}

type WorkspaceStartGates = Mutex<HashMap<WorkspaceId, Weak<WorkspaceStartGate>>>;

pub(crate) struct WorkspaceStartGate {
    lock: RwLock<()>,
    workspace_id: WorkspaceId,
    gates: Weak<WorkspaceStartGates>,
}

impl WorkspaceStartGate {
    /// Drain in-flight starts before listing the agents to archive.
    pub(crate) async fn write(&self) -> RwLockWriteGuard<'_, ()> {
        self.lock.write().await
    }
}

impl Drop for WorkspaceStartGate {
    fn drop(&mut self) {
        if let Some(gates) = self.gates.upgrade() {
            let mut gates = lock(&gates);
            // Another caller may have replaced this entry after our last
            // strong reference went away. Keep any gate that is still in use.
            if gates
                .get(&self.workspace_id)
                .is_some_and(|gate| gate.strong_count() == 0)
            {
                gates.remove(&self.workspace_id);
            }
        }
    }
}

struct PurgeSnapshot {
    stored: BTreeMap<AgentId, Agent>,
    protected: HashSet<AgentId>,
}

impl PurgeSnapshot {
    fn read(store: &Store) -> Result<Self, AgentError> {
        // Missing an unreadable record could hide an unarchived descendant
        // or a link in its ancestry. Require a complete snapshot.
        let agents = store.list_agents_for_purge().map_err(storage)?;
        let parents = agents
            .iter()
            .filter_map(|agent| {
                agent
                    .parent_id
                    .clone()
                    .map(|parent| (agent.id.clone(), parent))
            })
            .collect();
        let protected = agents
            .iter()
            .filter(|agent| agent.state != AgentState::Archived)
            .flat_map(|agent| ancestors(&parents, &agent.id).cloned())
            .collect();
        let stored = agents
            .into_iter()
            .map(|agent| (agent.id.clone(), agent))
            .collect();
        Ok(Self { stored, protected })
    }

    fn skip_reason(&self, id: &AgentId) -> Option<PurgeSkipReason> {
        match self.stored.get(id) {
            None => Some(PurgeSkipReason::NotFound),
            Some(agent) if agent.state != AgentState::Archived => {
                Some(PurgeSkipReason::NotArchived)
            }
            Some(_) if self.protected.contains(id) => Some(PurgeSkipReason::HasLiveDescendant),
            Some(_) => None,
        }
    }
}

/// Reserves a target from detachment until its chunk finishes. The log slot
/// can be dropped between the two phases, so the reservation is by ID, and it
/// also covers targets that never had a state directory.
struct DetachedPurge<'a> {
    id: &'a AgentId,
    trash: Option<PathBuf>,
    pending: &'a Mutex<HashSet<AgentId>>,
}

impl Drop for DetachedPurge<'_> {
    fn drop(&mut self) {
        lock(self.pending).remove(self.id);
    }
}

type PurgeTarget<'a> = Result<Option<DetachedPurge<'a>>, PurgeSkipReason>;

struct PurgeReport {
    result: AgentPurgeResult,
    remaining: usize,
}

impl PurgeReport {
    fn new() -> Result<Self, AgentError> {
        let result = AgentPurgeResult::default();
        // Reserve the empty JSON envelope and enough digits for both totals.
        let overhead =
            serde_json::to_vec(&result).map_err(storage)?.len() + 2 * u64::MAX.ilog10() as usize;
        Ok(Self {
            result,
            remaining: AGENT_LIST_PAGE_BYTES - overhead,
        })
    }

    fn purged(&mut self, id: AgentId) -> Result<(), AgentError> {
        self.result.purged_total += 1;
        self.result.truncated |= !Self::push(&mut self.remaining, &mut self.result.purged, id)?;
        Ok(())
    }

    fn skipped(&mut self, skipped: PurgeSkipped) -> Result<(), AgentError> {
        self.result.skipped_total += 1;
        self.result.truncated |=
            !Self::push(&mut self.remaining, &mut self.result.skipped, skipped)?;
        Ok(())
    }

    fn push<T: Serialize>(
        remaining: &mut usize,
        entries: &mut Vec<T>,
        entry: T,
    ) -> Result<bool, AgentError> {
        let bytes =
            serde_json::to_vec(&entry).map_err(storage)?.len() + usize::from(!entries.is_empty());
        if bytes > *remaining {
            return Ok(false);
        }
        *remaining -= bytes;
        entries.push(entry);
        Ok(true)
    }
}

#[cfg(test)]
enum PurgeStage {
    Detach,
    Cleanup,
}

#[cfg(test)]
type PurgeStageHook = Box<dyn FnMut(PurgeStage) + Send>;

enum LaunchSource<'a> {
    Receipt(&'a AgentId, &'a TurnId),
    Handoff(&'a AgentId),
    IsolatedChild,
}

/// Supervises agents. Cheap to share behind an `Arc`.
pub struct AgentManager {
    shared: Arc<Shared>,
    workspace_starts: Arc<WorkspaceStartGates>,
    // Reserved under `live`; both locks are released before the directory sync.
    pending_purges: Mutex<HashSet<AgentId>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    previous_providers: PreviousProviders,
    #[cfg(test)]
    handoff_prepared: Mutex<Option<oneshot::Sender<()>>>,
    #[cfg(test)]
    create_recorded: Mutex<Option<oneshot::Sender<bool>>>,
    #[cfg(test)]
    purge_snapshot_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    purge_staged: Mutex<Option<PurgeStageHook>>,
    #[cfg(test)]
    purge_before_unlink: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    adapters: HashMap<ProviderKind, Arc<dyn ProviderAdapter>>,
    timeouts: ProviderTimeouts,
    profiles: BTreeMap<String, ProfileConfig>,
    max_agent_depth: u32,
    limits: crate::config::AgentLimits,
    mcp_program: Option<PathBuf>,
    mcp_env: Result<Vec<(String, String)>, McpLaunchError>,
}

fn mcp_environment() -> Result<Vec<(String, String)>, McpLaunchError> {
    let mut paths = Vec::new();
    // The provider runs in the workspace. Resolve the override in the
    // daemon's cwd so its meaning survives a change of cwd.
    if let Some(root) = std::env::var_os("DGC_STATE_ROOT").filter(|root| !root.is_empty()) {
        let absolute =
            std::path::absolute(root).map_err(|_| McpLaunchError::StateRootUnavailable)?;
        paths.push(("DGC_STATE_ROOT", absolute));
    }
    // DaemonPaths ignores empty and relative home and XDG paths.
    for name in [
        "HOME",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        if let Some(path) = std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            paths.push((name, path));
        }
    }
    paths
        .into_iter()
        .map(|(name, path)| {
            let value = path
                .into_os_string()
                .into_string()
                .map_err(|_| McpLaunchError::EnvironmentNotUtf8)?;
            Ok((name.to_owned(), value))
        })
        .collect()
}

impl AgentManager {
    pub fn new(
        store: Arc<Store>,
        paths: DaemonPaths,
        config: DaemonConfig,
        adapters: HashMap<ProviderKind, Arc<dyn ProviderAdapter>>,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENTS_CHANNEL_CAPACITY);
        Self {
            shared: Arc::new(Shared {
                max_queued_messages: config.limits.max_queued_messages,
                ledger: Mutex::new(()),
                slot_changed: tokio::sync::Notify::new(),
                store,
                agents_dir: paths.state_dir.join(AGENTS_DIR),
                events_max_bytes: config.events_max_bytes,
                events,
                removals: watch::Sender::new(()),
                live: Mutex::new(HashMap::new()),
                create_generation: AtomicU64::new(0),
                logs: Mutex::new(LogCache::default()),
                permissions: Mutex::new(BTreeMap::new()),
                actors: Mutex::new(HashMap::new()),
                shutting_down: AtomicBool::new(false),
            }),
            workspace_starts: Arc::default(),
            pending_purges: Mutex::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            previous_providers: PreviousProviders::new(),
            #[cfg(test)]
            handoff_prepared: Mutex::new(None),
            #[cfg(test)]
            create_recorded: Mutex::new(None),
            #[cfg(test)]
            purge_snapshot_read: Mutex::new(None),
            #[cfg(test)]
            purge_staged: Mutex::new(None),
            #[cfg(test)]
            purge_before_unlink: Mutex::new(None),
            adapters,
            timeouts: ProviderTimeouts::default(),
            profiles: config.profiles,
            max_agent_depth: config.max_agent_depth,
            limits: config.limits,
            mcp_program: std::env::current_exe()
                .ok()
                .filter(|path| path.to_str().is_some()),
            mcp_env: mcp_environment(),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_previous_providers(mut self, providers: PreviousProviders) -> Self {
        self.previous_providers = providers;
        self
    }

    /// Replace the provider call bounds (tests use short ones).
    pub fn with_timeouts(mut self, timeouts: ProviderTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    fn load(&self, id: &AgentId) -> Result<Agent, AgentError> {
        self.shared
            .store
            .get_agent(id)
            .map_err(storage)?
            .ok_or(AgentError::NotFound("agent"))
    }

    fn active_workspace(&self, id: &WorkspaceId) -> Result<Workspace, AgentError> {
        let workspace = self
            .shared
            .store
            .get_workspace(id)
            .map_err(storage)?
            .ok_or(AgentError::NotFound("workspace"))?;
        if workspace.id != *id {
            return Err(storage("workspace ID does not match its record"));
        }
        if workspace.state != WorkspaceState::Active {
            return Err(AgentError::InvalidState {
                state: "workspace_archived".to_owned(),
            });
        }
        Ok(workspace)
    }

    pub(crate) fn workspace_start_gate(&self, id: &WorkspaceId) -> Arc<WorkspaceStartGate> {
        let mut gates = lock(&self.workspace_starts);
        if let Some(gate) = gates.get(id).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(WorkspaceStartGate {
            lock: RwLock::new(()),
            workspace_id: id.clone(),
            gates: Arc::downgrade(&self.workspace_starts),
        });
        gates.insert(id.clone(), Arc::downgrade(&gate));
        gate
    }

    fn adapter(&self, kind: ProviderKind) -> Result<Arc<dyn ProviderAdapter>, AgentError> {
        self.adapters
            .get(&kind)
            .cloned()
            .ok_or_else(|| AgentError::InvalidParams(format!("provider {kind:?} is not available")))
    }

    pub(crate) fn provider_available(&self, kind: ProviderKind) -> bool {
        self.adapters.contains_key(&kind)
    }

    pub(crate) fn resolve_target(
        &self,
        params: &mut AgentCreateParams,
    ) -> Result<ProviderKind, AgentError> {
        let kind = self.resolve_profile(params)?;
        if params
            .model
            .as_ref()
            .is_some_and(|model| model.starts_with('-') || model.len() > MAX_MODEL_BYTES)
        {
            return Err(AgentError::InvalidParams(
                "model must be at most 256 bytes and must not start with '-'".to_owned(),
            ));
        }
        Ok(kind)
    }

    fn resolve_profile(&self, params: &mut AgentCreateParams) -> Result<ProviderKind, AgentError> {
        let Some(name) = &params.profile else {
            return params.provider.ok_or_else(|| {
                AgentError::InvalidParams("provider is required without a profile".to_owned())
            });
        };
        let profile = self.profiles.get(name).ok_or_else(|| {
            let name = crate::clip_error_detail(name);
            AgentError::InvalidParams(format!("unknown profile {name:?}"))
        })?;
        if params.provider.is_some_and(|kind| kind != profile.provider) {
            let provider = crate::provider::resolve::executable_name(profile.provider);
            return Err(AgentError::InvalidParams(format!(
                "profile {name} is for {provider}"
            )));
        }
        if params.model.is_none() {
            params.model.clone_from(&profile.model);
        }
        if params.mode.is_none() {
            params.mode.clone_from(&profile.mode);
        }
        params.mcp |= profile.mcp.unwrap_or_default();
        Ok(profile.provider)
    }

    pub(crate) async fn create_isolated_child(
        &self,
        params: AgentCreateParams,
    ) -> Result<Agent, AgentError> {
        if params.parent_id.is_none()
            || params.profile.is_none()
            || params.initial_prompt.trim().is_empty()
        {
            return Err(AgentError::InvalidParams(
                "parent, profile and prompt required".into(),
            ));
        }
        let gate = self.workspace_start_gate(&params.workspace_id);
        let _starts = gate.lock.read().await;
        let ws = self.active_workspace(&params.workspace_id)?;
        self.create_in_workspace(
            params,
            CreateOptions::default(),
            ws,
            Some(LaunchSource::IsolatedChild),
            None,
            None,
        )
        .await
    }

    // Called with the live registry locked, before writing any new prompt or queue.
    fn check_capacity(
        &self,
        live: &HashMap<AgentId, LiveAgent>,
        project: &dgc_protocol::ids::ProjectId,
        parent: Option<&AgentId>,
    ) -> Result<(), AgentError> {
        let limits = &self.limits;
        if limits
            .max_running_agents
            .is_some_and(|max| live.len() >= max)
        {
            return Err(AgentError::Capacity);
        }
        if let Some(max) = limits.max_running_per_project {
            let mut count = 0;
            for current in live.values() {
                if self.active_workspace(&current.workspace_id)?.project_id == *project {
                    count += 1;
                }
            }
            if count >= max {
                return Err(AgentError::Capacity);
            }
        }
        if let (Some(parent), Some(max)) = (parent, limits.max_children_per_agent) {
            let mut count = 0;
            for id in live.keys() {
                if self.load(id)?.parent_id.as_ref() == Some(parent) {
                    count += 1;
                }
            }
            if count >= max {
                return Err(AgentError::Capacity);
            }
        }
        Ok(())
    }

    fn child_depth(
        &self,
        params: &AgentCreateParams,
        auto_approve: bool,
        isolated: bool,
    ) -> Result<u32, AgentError> {
        let Some(parent_id) = &params.parent_id else {
            return Ok(0);
        };
        let parent = self.load(parent_id).map_err(|err| match err {
            AgentError::NotFound(_) => {
                AgentError::InvalidParams("parent agent not found".to_owned())
            }
            other => other,
        })?;
        if parent.state == AgentState::Archived {
            return Err(AgentError::InvalidParams(
                "parent agent is archived".to_owned(),
            ));
        }
        if isolated {
            let source = self.active_workspace(&parent.workspace_id)?;
            let target = self.active_workspace(&params.workspace_id)?;
            if auto_approve
                || source.id == target.id
                || source.path == target.path
                || !target.owned
                || target.isolation != dgc_protocol::model::Isolation::Worktree
                || source.project_id != target.project_id
            {
                return Err(AgentError::InvalidParams(
                    "need a separate managed project worktree and non-auto profile".into(),
                ));
            }
        } else if parent.workspace_id != params.workspace_id {
            return Err(AgentError::InvalidParams(
                "parent agent is in a different workspace".to_owned(),
            ));
        }
        if auto_approve && !parent.auto_approve {
            return Err(AgentError::InvalidParams(
                "parent agent does not use auto-approval".to_owned(),
            ));
        }
        let depth = parent
            .depth
            .checked_add(1)
            .filter(|depth| *depth <= self.max_agent_depth)
            .ok_or_else(|| AgentError::InvalidParams("child exceeds max_agent_depth".to_owned()))?;
        if params.mcp && depth == self.max_agent_depth {
            return Err(AgentError::InvalidParams(
                "MCP is unavailable at max_agent_depth".to_owned(),
            ));
        }
        Ok(depth)
    }

    fn mcp_launch(&self, id: &AgentId, enabled: bool) -> Result<Option<McpLaunch>, AgentError> {
        if !enabled {
            return Ok(None);
        }
        let command = self
            .mcp_program
            .as_ref()
            .ok_or(McpLaunchError::ExecutableUnavailable)?;
        let env = self.mcp_env.as_ref().map_err(|&err| err)?;
        Ok(Some(McpLaunch {
            command: command.clone(),
            args: vec!["mcp".to_owned(), "--agent".to_owned(), id.to_string()],
            env: env.clone(),
        }))
    }

    /// Store a new agent, record its initial prompt and start it. Returns once
    /// the start has been initiated; the agent becomes `running` (or `failed`)
    /// asynchronously.
    pub async fn create(&self, params: AgentCreateParams) -> Result<Agent, AgentError> {
        self.create_with(params, CreateOptions::default()).await
    }

    /// Scheduled launches wait until the provider accepts the first prompt
    /// so the scheduler counts only launches that actually start a turn.
    pub async fn create_with(
        &self,
        params: AgentCreateParams,
        options: CreateOptions,
    ) -> Result<Agent, AgentError> {
        let gate = self.workspace_start_gate(&params.workspace_id);
        let _starts = gate.lock.read().await;
        let workspace = self.active_workspace(&params.workspace_id)?;
        self.create_in_workspace(params, options, workspace, None, None, None)
            .await
    }

    /// The caller holds the start gate and has checked that the workspace is active.
    async fn create_in_workspace(
        &self,
        mut params: AgentCreateParams,
        options: CreateOptions,
        workspace: Workspace,
        source: Option<LaunchSource<'_>>,
        pending: Option<(ledger::Binding, &mut bool)>,
        reviewer: Option<review::ReviewerStart>,
    ) -> Result<Agent, AgentError> {
        if workspace.id != params.workspace_id {
            return Err(storage("workspace changed before agent launch"));
        }
        let kind = self.resolve_target(&mut params)?;
        if params.labels.len() > MAX_AGENT_LABELS
            || params.labels.iter().any(|(key, value)| {
                key.len() > MAX_LABEL_KEY_BYTES || value.len() > MAX_LABEL_VALUE_BYTES
            })
        {
            return Err(AgentError::InvalidParams(format!(
                "labels allow at most {MAX_AGENT_LABELS} entries, with keys of up to \
                 {MAX_LABEL_KEY_BYTES} bytes and values of up to {MAX_LABEL_VALUE_BYTES} bytes"
            )));
        }
        if params.parent_id.is_some() && params.mode.is_none() {
            params.mode = Some(non_auto_default_mode(kind).to_owned());
        }
        let adapter = self.adapter(kind)?;
        let auto_approve = adapter
            .validate_mode(params.mode.as_deref())
            .map_err(AgentError::InvalidParams)?;
        let (id, turn_id) = if let Some(LaunchSource::Receipt(id, turn)) = &source {
            ((*id).clone(), (*turn).clone())
        } else {
            match &pending {
                Some((b, _)) => (b.attempt.agent_id.clone(), b.attempt.turn_id.clone()),
                None => (
                    AgentId::generate(),
                    reviewer
                        .as_ref()
                        .map_or_else(TurnId::generate, |r| r.link.reviewer_turn_id.clone()),
                ),
            }
        };
        let (agent, answer) = {
            // Keep the source/parent check, initial writes and actor registration
            // in the same critical section as archive and purge.
            let mut live = lock(&self.shared.live);
            if pending.is_some()
                && (live.contains_key(&id)
                    || self.shared.store.get_agent(&id).map_err(storage)?.is_some())
            {
                return Err(AgentError::InvalidState {
                    state: "attempt_agent_exists".into(),
                });
            }
            self.check_capacity(&live, &workspace.project_id, params.parent_id.as_ref())?;
            // Capacity, durable claim and live registration share one critical section.
            let binding = if let Some((mut b, claimed)) = pending {
                self.shared
                    .change_attempt(&b.run_id, &b.attempt.id.clone(), |a| {
                        if a.state != dgc_protocol::run::AttemptState::Reserved || a.stop_requested
                        {
                            return Err(AgentError::InvalidState {
                                state: "attempt_not_reserved".into(),
                            });
                        }
                        a.state = dgc_protocol::run::AttemptState::Starting;
                        b.attempt = a.clone();
                        Ok(())
                    })?;
                *claimed = true;
                Some(b)
            } else {
                None
            };
            if let Some(LaunchSource::Handoff(source)) = source {
                let (current, _) = self.handoff_source(source)?;
                if current.workspace_id != params.workspace_id
                    || live
                        .get(source)
                        .is_some_and(|entry| entry.workspace_id != params.workspace_id)
                {
                    return Err(AgentError::HandoffChanged);
                }
            }
            let depth = self.child_depth(
                &params,
                auto_approve,
                matches!(source, Some(LaunchSource::IsolatedChild)),
            )?;
            let mcp = self.mcp_launch(&id, params.mcp)?;
            let mut agent = Agent {
                id,
                workspace_id: params.workspace_id,
                title: truncate_title(&params.title),
                provider: kind,
                model: params.model,
                mode: params.mode,
                auto_approve,
                stop_when_idle: options.stop_when_idle,
                provider_session_id: None,
                state: AgentState::Starting,
                parent_id: params.parent_id,
                mcp: params.mcp,
                depth,
                labels: params.labels,
                created_at: now_rfc3339(),
                archived_at: None,
                last_error: None,
            };
            // put_agent can rename the record successfully and then fail to
            // sync the directory. Invalidate purge snapshots even on error.
            self.shared
                .create_generation
                .fetch_add(1, Ordering::Relaxed);
            self.shared.put_agent(&agent)?;
            #[cfg(test)]
            if let Some(recorded) = lock(&self.create_recorded).take() {
                let _ = recorded.send(self.shared.live.try_lock().is_err());
            }
            let recorded = self
                .shared
                .emit(
                    &agent.id,
                    EventKind::StateChanged {
                        state: AgentState::Starting,
                    },
                )
                .and_then(|_| {
                    self.shared.emit_turn_start(
                        &agent.id,
                        turn_id.clone(),
                        &params.initial_prompt,
                        SendBehavior::Queue,
                    )
                })
                .and_then(|()| {
                    if let Some(r) = &reviewer {
                        self.shared
                            .store
                            .put_review_link(&agent.id, &r.link)
                            .map_err(storage)?;
                    }
                    Ok(())
                });
            if let Err(err) = recorded {
                // Do not leave a record that claims to be starting.
                agent.state = AgentState::Failed;
                agent.last_error = Some(err.to_string());
                let _ = self.shared.put_agent(&agent);
                return Err(err);
            }
            info!(agent_id = %agent.id, provider = ?agent.provider, auto_approve, "agent created");
            let review_guard = reviewer
                .as_ref()
                .map(|r| (Box::new(workspace.clone()), r.link.snapshot.clone()));
            let (started, answer) = if let Some(r) = reviewer {
                // The caller drops admission and workspace gates before awaiting startup.
                (Some(r.started), None)
            } else if options.stop_when_idle && binding.is_none() {
                let (started, answer) = oneshot::channel();
                (Some(started), Some(answer))
            } else {
                (None, None)
            };
            let launch = Launch {
                adapter,
                agent: agent.clone(),
                cwd: workspace.path,
                mcp,
                started,
                archive_when_done: options.archive_when_done,
                binding,
                resumed: None,
                start: Start::Create {
                    review_guard,
                    turn_id,
                    prompt: params.initial_prompt,
                },
                queue: VecDeque::new(),
                timeouts: self.timeouts,
            };
            self.shared.spawn_actor(&mut live, launch);
            (agent, answer)
        };
        if let Some(answer) = answer {
            answer
                .await
                .map_err(|_| provider(ProviderError::Exited))??;
        }
        Ok(agent)
    }

    /// Preview or start a new agent in the source agent's workspace.
    pub async fn handoff(
        &self,
        params: AgentHandoffParams,
    ) -> Result<AgentHandoffResult, AgentError> {
        let (source, workspace) = self.handoff_source(&params.agent_id)?;
        let title = crate::handoff::strip_controls(source.title.lines().next().unwrap_or_default());
        let mut create = AgentCreateParams {
            workspace_id: workspace.id.clone(),
            title: format!("handoff: {title}"),
            provider: params
                .provider
                .or_else(|| params.profile.is_none().then(|| source.provider.other())),
            profile: params.profile,
            model: params.model,
            mode: params.mode,
            initial_prompt: String::new(),
            labels: BTreeMap::from([("handoff_from".to_owned(), source.id.to_string())]),
            parent_id: None,
            mcp: false,
        };
        let provider = self.resolve_target(&mut create)?;
        // Handoffs use resolved provider settings and start as standalone agents.
        create.provider = Some(provider);
        create.profile = None;
        create.mcp = false;
        self.adapter(provider)?
            .validate_mode(create.mode.as_deref())
            .map_err(AgentError::InvalidParams)?;
        let dir = self.shared.agent_dir(&source.id);
        let log_path =
            std::path::absolute(dir.join(crate::events_log::CURRENT_FILE)).map_err(storage)?;
        let slot = self.shared.log_slot(&source.id);
        let source_id = source.id.clone();
        let (first_page, tail) = tokio::task::spawn_blocking(move || {
            // Use the source's slot even before it has an append handle.
            // A simultaneous resume must wait here before opening or rotating
            // the log. Other agents never need this lock.
            let _guard = lock(&slot);
            EventHistory::open(&dir, source_id)?.handoff(crate::handoff::SCAN_LIMIT)
        })
        .await
        .map_err(storage)?
        .map_err(storage)?;
        let (status, diff) = crate::handoff::git_state(&workspace.path).await;
        let prompt =
            crate::handoff::build_prompt(&source, &first_page, &tail, &status, &diff, &log_path)
                .ok_or_else(|| AgentError::InvalidState {
                    state: "handoff title and log path exceed the 32 KiB budget".to_owned(),
                })?;
        let agent = if params.dry_run {
            self.handoff_source(&source.id)?;
            None
        } else {
            #[cfg(test)]
            if let Some(prepared) = lock(&self.handoff_prepared).take() {
                let _ = prepared.send(());
            }
            // The source or workspace may have been archived during preparation.
            let gate = self.workspace_start_gate(&source.workspace_id);
            let _starts = gate.lock.read().await;
            let (_, workspace) = self.handoff_source(&source.id)?;
            if workspace.id != gate.workspace_id {
                return Err(AgentError::HandoffChanged);
            }
            if params
                .expected_prompt
                .is_some_and(|expected| expected != prompt)
            {
                return Err(AgentError::HandoffChanged);
            }
            create.initial_prompt.clone_from(&prompt);
            Some(
                self.create_in_workspace(
                    create,
                    CreateOptions::default(),
                    workspace,
                    Some(LaunchSource::Handoff(&source.id)),
                    None,
                    None,
                )
                .await?,
            )
        };
        Ok(AgentHandoffResult { prompt, agent })
    }

    fn handoff_source(&self, id: &AgentId) -> Result<(Agent, Workspace), AgentError> {
        let source = self.load(id)?;
        if lock(&self.pending_purges).contains(id) {
            return Err(AgentError::NotFound("agent"));
        }
        let workspace = self.active_workspace(&source.workspace_id)?;
        if source.state == AgentState::Archived {
            return Err(AgentError::state(source.state));
        }
        Ok((source, workspace))
    }

    /// Restart a stopped or failed agent from its provider session. The first
    /// queued message, if any, is sent; otherwise the agent becomes idle.
    /// A manual resume keeps the session available for follow-up input.
    pub async fn resume(&self, id: &AgentId) -> Result<Agent, AgentError> {
        if self.is_run_agent(id)? {
            return Err(AgentError::InvalidState {
                state: "run agents require run admission".into(),
            });
        }
        self.resume_standalone(id, false).await
    }

    async fn resume_standalone(&self, id: &AgentId, hold: bool) -> Result<Agent, AgentError> {
        let workspace_id = self.load(id)?.workspace_id;
        let gate = self.workspace_start_gate(&workspace_id);
        let _starts = gate.lock.read().await;
        self.resume_under_gate(
            &gate,
            id,
            if hold { Start::Hold } else { Start::Resume },
            None,
            None,
        )
    }

    fn resume_under_gate(
        &self,
        gate: &WorkspaceStartGate,
        id: &AgentId,
        start: Start,
        target: Option<(dgc_protocol::ids::RunId, dgc_protocol::run::Attempt)>,
        started: Option<oneshot::Sender<Result<(), AgentError>>>,
    ) -> Result<Agent, AgentError> {
        let mut live = lock(&self.shared.live);
        let mut agent = self.load(id)?;
        if agent.workspace_id != gate.workspace_id {
            return Err(storage("workspace changed before agent resume"));
        }
        let workspace = self.active_workspace(&agent.workspace_id)?;
        if live.contains_key(id) || !matches!(agent.state, AgentState::Stopped | AgentState::Failed)
        {
            return Err(AgentError::state(agent.state));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(previous) = self.previous_providers.get(id)
            && let Some(survivor) = previous.iter().find(|identity| identity.possibly_alive())
        {
            return Err(AgentError::PreviousProvider(survivor.pid));
        }
        self.check_capacity(&live, &workspace.project_id, agent.parent_id.as_ref())?;
        let adapter = self.adapter(agent.provider)?;
        let mcp = self.mcp_launch(&agent.id, agent.mcp)?;
        let mut queue = load_queue(&self.shared.queue_path(id))?;
        if matches!(start, Start::Hold) && !queue.is_empty() {
            for item in &mut queue {
                item.held = true;
            }
            save_queue(&self.shared.queue_path(id), &queue)?;
        }
        let review = matches!(start, Start::Review { .. });
        if target.is_some()
            && (agent
                .provider_session_id
                .as_deref()
                .is_none_or(str::is_empty)
                || !queue.is_empty()
                || agent.auto_approve
                || agent.mcp)
        {
            return Err(AgentError::InvalidState {
                state: "run resume needs original session with empty queue".into(),
            });
        }
        let previous = agent.clone();
        agent.last_error = None;
        agent.stop_when_idle = review;
        // No actor can finish this transition if registration fails. Restore
        // the entire record, including the previous error and idle policy.
        // Even a failed put may already have renamed the file before sync.
        agent.state = AgentState::Starting;
        if let Err(error) = self.shared.put_agent(&agent).and_then(|()| {
            self.shared
                .emit(id, EventKind::StateChanged { state: agent.state })
        }) {
            self.shared.put_agent(&previous)?;
            return Err(error);
        }
        let resumed = if let Some((run_id, attempt)) = target {
            match self.claim_resume(&run_id, &attempt) {
                Ok(token) => Some((attempt, token)),
                Err(error) => {
                    let state = previous.state;
                    agent = previous;
                    self.shared.store_state(&mut agent, state)?;
                    return Err(error);
                }
            }
        } else {
            None
        };
        info!(agent_id = %agent.id, queued = queue.len(), "agent resuming");
        let launch = Launch {
            adapter,
            agent: agent.clone(),
            cwd: workspace.path,
            mcp,
            started,
            archive_when_done: false,
            binding: None,
            resumed,
            start,
            queue,
            timeouts: self.timeouts,
        };
        self.shared.spawn_actor(&mut live, launch);
        Ok(agent)
    }

    /// Hand a command to the agent's actor and wait for its answer.
    async fn request<T>(
        &self,
        id: &AgentId,
        make: impl FnOnce(oneshot::Sender<Result<T, AgentError>>) -> Command,
    ) -> Result<T, AgentError> {
        let sender = {
            let live = lock(&self.shared.live);
            live.get(id)
                .map(|entry| entry.sender.clone())
                .ok_or_else(|| self.not_live(id))?
        };
        Self::request_via(sender, make, || self.not_live(id)).await
    }

    async fn request_via<T>(
        sender: mpsc::Sender<Command>,
        make: impl FnOnce(oneshot::Sender<Result<T, AgentError>>) -> Command,
        closed: impl FnOnce() -> AgentError,
    ) -> Result<T, AgentError> {
        let (reply, answer) = oneshot::channel();
        let command = make(reply);
        let send = matches!(
            command,
            Command::Send {
                only_idle: false,
                ..
            }
        );
        if sender.send(command).await.is_err() {
            return Err(closed());
        }
        answer.await.unwrap_or_else(|_| {
            if send {
                Err(AgentError::Provider(
                    "send outcome unknown after actor exit".into(),
                ))
            } else {
                Err(closed())
            }
        })
    }

    /// Error for an agent without an actor: its stored state, or not found.
    fn not_live(&self, id: &AgentId) -> AgentError {
        match self.load(id) {
            Ok(agent) => AgentError::state(agent.state),
            Err(err) => err,
        }
    }

    pub async fn send(&self, params: AgentSendParams) -> Result<SendOutcome, AgentError> {
        self.send_detail(params).await.map(|r| r.outcome)
    }
    async fn send_detail(&self, params: AgentSendParams) -> Result<receipt::Sent, AgentError> {
        let AgentSendParams {
            agent_id,
            text,
            behavior,
        } = params;
        self.request(&agent_id, |reply| Command::Send {
            text,
            behavior,
            only_idle: false,
            reply,
        })
        .await
    }

    pub(crate) fn heartbeat_target(&self, id: &AgentId) -> Result<HeartbeatTarget, AgentError> {
        let live = lock(&self.shared.live);
        let actor = live.get(id);
        let agent = match self.load(id) {
            Err(AgentError::NotFound(_)) if actor.is_some() => {
                // A missing record alone cannot prove a live target disappeared.
                return Err(storage("missing live heartbeat target record"));
            }
            result => result?,
        };
        let Some(actor) = actor else {
            return Ok(HeartbeatTarget {
                workspace_id: agent.workspace_id,
                state: match agent.state {
                    AgentState::Archived | AgentState::Failed => agent.state,
                    _ => AgentState::Stopped,
                },
                sender: None,
            });
        };
        if actor.workspace_id != agent.workspace_id
            || matches!(
                agent.state,
                AgentState::Archived | AgentState::Stopped | AgentState::Failed
            )
        {
            return Err(storage("inconsistent live heartbeat target record"));
        }
        Ok(HeartbeatTarget {
            workspace_id: actor.workspace_id.clone(),
            state: actor.state,
            sender: Some(actor.sender.clone()),
        })
    }

    /// A heartbeat must never queue behind a turn that started concurrently.
    pub(crate) async fn send_if_idle(
        &self,
        id: &AgentId,
        target: HeartbeatTarget,
        text: String,
    ) -> Result<SendOutcome, AgentError> {
        let sender = target
            .sender
            .ok_or_else(|| AgentError::state(target.state))?;
        Self::request_via(
            sender,
            |reply| Command::Send {
                text,
                behavior: SendBehavior::Queue,
                only_idle: true,
                reply,
            },
            || {
                // Never resend to a replacement. Check the live registry again
                // before treating a missing or archived record as final.
                match self.heartbeat_target(id) {
                    Ok(current) => AgentError::state(current.state),
                    Err(err) => err,
                }
            },
        )
        .await
        .map(|r| r.outcome)
    }

    /// Stop the running turn; pending permissions are cancelled and the agent
    /// becomes idle.
    pub async fn interrupt(&self, id: &AgentId) -> Result<(), AgentError> {
        self.request(id, |reply| Command::Interrupt { reply }).await
    }

    pub async fn respond_permission(
        &self,
        params: PermissionRespondParams,
    ) -> Result<(), AgentError> {
        let agent_id = lock(&self.shared.permissions)
            .get(&params.id)
            .map(|entry| entry.permission.agent_id.clone())
            .ok_or(AgentError::NotFound("permission"))?;
        let result = self
            .request(&agent_id, |reply| Command::RespondPermission {
                id: params.id,
                response: PermissionResponse {
                    decision: params.decision,
                    answers: params.answers,
                    message: params.message,
                },
                reply,
            })
            .await;
        match result {
            // The agent ended meanwhile, cancelling the request.
            Err(AgentError::InvalidState { .. }) => Err(AgentError::NotFound("permission")),
            other => other,
        }
    }

    /// Shut the agent's session down (if live) and mark it archived.
    pub async fn archive(&self, id: &AgentId) -> Result<Agent, AgentError> {
        self.archive_matching(id, None).await
    }

    /// A workspace scan may have waited on other actors. Recheck ownership
    /// under the lifecycle lock both when selecting a sender and when falling
    /// back to a stored record after the actor has exited.
    pub(crate) async fn archive_matching(
        &self,
        id: &AgentId,
        workspace: Option<&WorkspaceId>,
    ) -> Result<Agent, AgentError> {
        let sender = {
            let live = lock(&self.shared.live);
            let current = live.get(id);
            if let (Some(expected), Some(entry)) = (workspace, current)
                && (entry.workspace_id != *expected || self.load(id)?.workspace_id != *expected)
            {
                return Err(storage("live agent workspace changed before archive"));
            }
            current.map(|entry| entry.sender.clone())
        };
        if let Some(sender) = sender {
            let (reply, answer) = oneshot::channel();
            if sender.send(Command::Archive { reply }).await.is_ok()
                && let Ok(result) = answer.await
            {
                return result;
            }
            // The actor ended before handling the request: archive the
            // stored record instead.
        }
        let live = lock(&self.shared.live);
        let mut agent = self.load(id)?;
        if workspace.is_some_and(|expected| agent.workspace_id != *expected) {
            return Err(storage("agent workspace changed before archive"));
        }
        if live.contains_key(id) || agent.state == AgentState::Archived {
            return Err(AgentError::state(agent.state));
        }
        self.shared.archive_record(&mut agent)?;
        Ok(agent)
    }

    pub fn get(&self, id: &AgentId) -> Result<Agent, AgentError> {
        self.load(id)
    }

    pub(crate) fn is_strict_descendant(&self, caller: &AgentId, target: &AgentId) -> bool {
        if caller == target {
            return false;
        }
        let mut current = target.clone();
        for _ in 0..MAX_AGENT_DEPTH {
            let Some(parent) = self.load(&current).ok().and_then(|agent| agent.parent_id) else {
                return false;
            };
            if &parent == caller {
                return true;
            }
            current = parent;
        }
        false
    }

    pub fn list(&self) -> Result<Vec<Agent>, AgentError> {
        self.shared.store.list_agents().map_err(storage)
    }

    pub(crate) fn busy_count(&self) -> usize {
        lock(&self.shared.live)
            .values()
            .filter(|entry| entry.state != AgentState::Idle)
            .count()
    }

    pub(crate) fn live_state(&self, id: &AgentId) -> Option<AgentState> {
        lock(&self.shared.live).get(id).map(|entry| entry.state)
    }

    pub(crate) fn has_live_agent(&self, workspace: &WorkspaceId) -> bool {
        lock(&self.shared.live)
            .values()
            .any(|entry| entry.workspace_id == *workspace)
    }

    /// The caller holds the workspace start gate through archival. Require
    /// agreement in both directions before stopping any of these sessions.
    pub(crate) fn workspace_archive_targets(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<BTreeSet<AgentId>, AgentError> {
        let targets: BTreeSet<_> = self
            .list_after(None)?
            .filter(|a| a.workspace_id == *workspace && a.state != AgentState::Archived)
            .map(|a| a.id)
            .collect();
        if lock(&self.shared.live)
            .iter()
            .any(|(id, entry)| (entry.workspace_id == *workspace) != targets.contains(id))
        {
            return Err(AgentError::Storage(
                "live agent record missing or inconsistent; check storage before archiving".into(),
            ));
        }
        Ok(targets)
    }

    pub(crate) fn list_after(
        &self,
        after: Option<&AgentId>,
    ) -> Result<impl Iterator<Item = Agent> + use<>, AgentError> {
        self.shared.store.list_agents_after(after).map_err(storage)
    }

    pub(crate) fn list_parent(&self, id: &AgentId) -> Option<AgentId> {
        self.shared.store.list_agent_parent(id)
    }

    /// Remove archived records and their state, or return the same selection
    /// without deleting it. Call from a blocking worker.
    pub fn purge(&self, params: AgentPurgeParams) -> Result<AgentPurgeResult, AgentError> {
        let cutoff = match (params.ids.is_empty(), params.archived_before.as_deref()) {
            (false, None) => None,
            (true, Some(at)) => Some(parse_rfc3339(at).ok_or_else(|| {
                AgentError::InvalidParams(
                    "archived_before must be an RFC 3339 timestamp".to_owned(),
                )
            })?),
            _ => {
                return Err(AgentError::InvalidParams(
                    "specify exactly one of ids or archived_before".to_owned(),
                ));
            }
        };
        let snapshot = self.purge_snapshot()?;
        let mut ids = match cutoff {
            Some(cutoff) => snapshot
                .stored
                .values()
                .filter(|agent| {
                    agent.state == AgentState::Archived
                        && agent
                            .archived_at
                            .as_deref()
                            .and_then(parse_rfc3339)
                            .is_some_and(|at| at < cutoff)
                })
                .map(|agent| agent.id.clone())
                .collect(),
            None => params.ids,
        };
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        let mut report = PurgeReport::new()?;
        for ids in ids.chunks(PURGE_CHUNK_SIZE) {
            let mut targets = Vec::with_capacity(ids.len());
            for id in ids {
                let result = match snapshot.skip_reason(id) {
                    Some(reason) => Err(reason),
                    None => self.stage_purge_target(id, params.dry_run)?,
                };
                targets.push(result);
            }
            self.finish_purge_chunk(&mut targets)?;
            for (id, result) in ids.iter().cloned().zip(targets) {
                match result {
                    Ok(_) => report.purged(id)?,
                    Err(reason) => report.skipped(PurgeSkipped { id, reason })?,
                }
            }
        }
        Ok(report.result)
    }

    fn purge_snapshot(&self) -> Result<PurgeSnapshot, AgentError> {
        for _ in 0..=3 {
            let generation = {
                let _live = lock(&self.shared.live);
                self.check_purge_running()?;
                self.shared.create_generation.load(Ordering::Relaxed)
            };
            let snapshot = PurgeSnapshot::read(&self.shared.store)?;
            #[cfg(test)]
            if let Some(read) = lock(&self.purge_snapshot_read).take() {
                read();
            }
            let _live = lock(&self.shared.live);
            if generation == self.shared.create_generation.load(Ordering::Relaxed) {
                // Only records already archived in the validated snapshot
                // qualify. Archive is terminal, and creation checks the
                // parent under live. A later create cannot add a live
                // descendant to an all-archived subtree.
                return Ok(snapshot);
            }
        }
        let _live = lock(&self.shared.live);
        self.check_purge_running()?;
        PurgeSnapshot::read(&self.shared.store)
    }

    fn check_purge_running(&self) -> Result<(), AgentError> {
        if self.shared.shutting_down.load(Ordering::SeqCst) {
            return Err(AgentError::InvalidState {
                state: "daemon_shutting_down".to_owned(),
            });
        }
        Ok(())
    }

    fn with_purge_locks<T>(
        &self,
        id: &AgentId,
        action: impl FnOnce(bool, &mut Option<EventLog>) -> T,
    ) -> Result<T, AgentError> {
        loop {
            let live = lock(&self.shared.live);
            // A blocking RPC worker can outlive its connection. Once shutdown
            // starts, it cannot detach any additional state or records.
            self.check_purge_running()?;
            // Archive drops the slot, so take it again under `live` after waiting.
            let slot = self.shared.log_slot(id);
            let mut log = match slot.try_lock() {
                Ok(log) => log,
                Err(TryLockError::Poisoned(err)) => err.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    // A history read can be slow. Wait without the lifecycle
                    // lock, then recheck the record and reacquire both locks.
                    drop(live);
                    drop(lock(&slot));
                    continue;
                }
            };
            return Ok(action(live.contains_key(id), &mut log));
        }
    }

    fn check_purge_target(&self, id: &AgentId, live: bool) -> Result<(), PurgeSkipReason> {
        if lock(&self.pending_purges).contains(id) {
            return Err(PurgeSkipReason::NotFound);
        }
        match self.load(id) {
            Ok(agent) if agent.state == AgentState::Archived && !live => Ok(()),
            Ok(_) => Err(PurgeSkipReason::NotArchived),
            Err(AgentError::NotFound(_)) => Err(PurgeSkipReason::NotFound),
            Err(err) => {
                warn!(agent_id = %id, error_kind = err.kind(), "could not load purge target");
                Err(PurgeSkipReason::Error)
            }
        }
    }

    fn stage_purge_target<'a>(
        &'a self,
        id: &'a AgentId,
        dry_run: bool,
    ) -> Result<PurgeTarget<'a>, AgentError> {
        if dry_run {
            let live = lock(&self.shared.live);
            self.check_purge_running()?;
            return Ok(self
                .check_purge_target(id, live.contains_key(id))
                .map(|()| None));
        }
        self.with_purge_locks(id, |live, log| {
            self.check_purge_target(id, live)?;
            #[cfg(test)]
            if let Some(staged) = lock(&self.purge_staged).as_mut() {
                staged(PurgeStage::Detach);
            }
            *log = None;
            let trash = self.shared.store.detach_agent_state(id).map_err(|err| {
                warn!(agent_id = %id, error_kind = err.kind(), "could not stage agent purge");
                PurgeSkipReason::Error
            })?;
            lock(&self.pending_purges).insert(id.clone());
            // Drop the cached slot when only the cache and this purge hold it.
            let mut logs = lock(&self.shared.logs);
            if logs
                .logs
                .get(id)
                .is_some_and(|cached| Arc::strong_count(&cached.log) == 2)
            {
                logs.forget(id);
            }
            Ok(Some(DetachedPurge {
                id,
                trash,
                pending: &self.pending_purges,
            }))
        })
    }

    fn finish_purge_chunk(&self, targets: &mut [PurgeTarget<'_>]) -> Result<(), AgentError> {
        if !targets.iter().any(|target| matches!(target, Ok(Some(_)))) {
            return Ok(());
        }
        // Make every detachment in the chunk durable before unlinking records.
        // Both syncs run outside the locks.
        if !self.sync_purge_chunk(targets, "detach") {
            return Ok(());
        }
        #[cfg(test)]
        {
            let hook = lock(&self.purge_before_unlink).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        for target in targets.iter_mut() {
            let Ok(Some(staged)) = target else { continue };
            let id = staged.id;
            // Archived is terminal, and the reservation keeps other purges out.
            let result = self.with_purge_locks(id, |_, _| {
                self.shared
                    .store
                    .unlink_purged_agent(id, staged.trash.as_deref())?;
                lock(&self.shared.logs).forget(id);
                self.shared.removals.send_replace(());
                Ok::<_, crate::store::StoreError>(())
            })?;
            if let Err(err) = result {
                warn!(agent_id = %id, error_kind = err.kind(), "could not unlink purged agent record");
                *target = Err(PurgeSkipReason::Error);
            }
        }
        // If the unlinks cannot be made durable, leave the trash for startup
        // recovery.
        if self.sync_purge_chunk(targets, "unlink") {
            for target in targets {
                if let Ok(Some(staged)) = target
                    && let Some(trash) = &staged.trash
                {
                    #[cfg(test)]
                    if let Some(mut hook) = lock(&self.purge_staged).take() {
                        hook(PurgeStage::Cleanup);
                    }
                    if let Err(err) = self.shared.store.delete_purge_trash(trash) {
                        warn!(agent_id = %staged.id, error_kind = err.kind(), "could not remove staged agent state");
                    }
                }
            }
        }
        Ok(())
    }

    fn sync_purge_chunk(&self, targets: &mut [PurgeTarget<'_>], phase: &'static str) -> bool {
        if let Err(err) = self.shared.store.sync_agents_dir() {
            warn!(
                phase,
                error_kind = err.kind(),
                "could not sync agent purge chunk"
            );
            for target in targets {
                if matches!(target, Ok(Some(_))) {
                    *target = Err(PurgeSkipReason::Error);
                }
            }
            return false;
        }
        true
    }

    /// Finish crash-interrupted logical deletion before connections are
    /// served. Recursive cleanup of the detached paths is a separate step.
    pub(crate) fn recover_purge_trash(&self) -> Result<Vec<PathBuf>, AgentError> {
        let store = &self.shared.store;
        let mut ready = Vec::new();
        let mut snapshot = None;
        let mut changed = false;
        let entries = store.purge_trash().map_err(storage)?;
        if !entries.is_empty() {
            // A previous worker may have unlinked the record and crashed
            // before syncing the directory. Persist that before cleanup.
            store.sync_agents_dir().map_err(storage)?;
        }
        for trash in entries {
            if let Some(id) = Store::staged_agent(&trash).map_err(storage)?
                && store.get_agent(&id).map_err(storage)?.is_some()
            {
                let snapshot = match &snapshot {
                    Some(snapshot) => snapshot,
                    None => snapshot.insert(PurgeSnapshot::read(store)?),
                };
                changed = true;
                if snapshot.skip_reason(&id).is_some() {
                    Store::restore_purge_trash(&trash, &id).map_err(storage)?;
                    continue;
                }
                store.remove_purged_record(&id).map_err(storage)?;
            }
            ready.push(trash);
        }
        // Sync recovery's unlinks and restores once before removing trash.
        if changed {
            store.sync_agents_dir().map_err(storage)?;
        }
        Ok(ready)
    }

    pub(crate) fn clean_purge_trash(&self, trash: Vec<PathBuf>) {
        for path in trash {
            if self.shared.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            if let Err(err) = self.shared.store.delete_purge_trash(&path) {
                warn!(
                    error_kind = err.kind(),
                    "could not remove leftover agent state"
                );
            }
        }
    }

    pub(crate) fn permission_summaries(
        &self,
        params: &dgc_protocol::methods::PermissionListParams,
        count: usize,
    ) -> Vec<dgc_protocol::model::PermissionSummary> {
        use std::ops::Bound::{Excluded, Unbounded};
        let start = params.after.as_ref().map_or(Unbounded, Excluded);
        lock(&self.shared.permissions)
            .range((start, Unbounded))
            .map(|(_, entry)| &entry.permission)
            .filter(|p| params.agent_id.as_ref().is_none_or(|id| *id == p.agent_id))
            .take(count)
            .map(Into::into)
            .collect()
    }

    pub(crate) fn pending_permission(&self, id: &PermissionId) -> Option<PendingPermission> {
        lock(&self.shared.permissions)
            .get(id)
            .map(|entry| entry.permission.clone())
    }

    /// Unresolved permission requests, oldest first, optionally of one agent.
    pub fn pending_permissions(&self, agent: Option<AgentId>) -> Vec<PendingPermission> {
        lock(&self.shared.permissions)
            .values()
            .filter(|entry| {
                agent
                    .as_ref()
                    .is_none_or(|id| *id == entry.permission.agent_id)
            })
            .map(|entry| entry.permission.clone())
            .collect()
    }

    /// Receiver of every agent's events. `agent` is advisory: the receiver
    /// carries all agents' events and the consumer filters by `agent_id`. A
    /// receiver that falls more than [`EVENTS_CHANNEL_CAPACITY`] events
    /// behind gets `Lagged` and should backfill with [`Self::events_page`].
    pub fn subscribe(&self, agent: Option<AgentId>) -> broadcast::Receiver<AgentEvent> {
        let _ = agent;
        self.shared.events.subscribe()
    }

    pub(crate) fn watch_removals(&self, id: &AgentId) -> Result<watch::Receiver<()>, AgentError> {
        let _live = lock(&self.shared.live);
        self.load(id)?;
        Ok(self.shared.removals.subscribe())
    }

    /// Number of cached event log slots. For tests.
    #[doc(hidden)]
    pub fn open_log_handles(&self) -> usize {
        lock(&self.shared.logs).logs.len()
    }

    /// One page of stored events, from a sequence cursor or the end of the log.
    pub fn events_page(&self, params: &AgentEventsParams) -> Result<Vec<AgentEvent>, AgentError> {
        self.read_events(&params.agent_id, |history| match params.tail {
            Some(n) => history.tail(n.min(MAX_EVENTS_LIMIT), None),
            None => history.page(params.since_seq, params.clamped_limit()),
        })
    }

    pub(crate) fn events_before(
        &self,
        params: &AgentEventsParams,
    ) -> Result<Vec<AgentEvent>, AgentError> {
        self.read_events(&params.agent_id, |history| {
            history.tail(params.clamped_limit(), Some(params.since_seq))
        })
    }

    pub(crate) fn review_events(&self, id: &AgentId) -> Result<Vec<AgentEvent>, AgentError> {
        self.read_events(id, EventHistory::review_tail)
    }

    fn read_events(
        &self,
        id: &AgentId,
        read: impl FnOnce(&EventHistory) -> Result<Vec<AgentEvent>, EventLogError>,
    ) -> Result<Vec<AgentEvent>, AgentError> {
        self.load(id)?;
        let slot = self.shared.log_slot(id);
        // Keep both generations stable while reading, without creating or
        // repairing logs merely because a client requested history.
        let _guard = lock(&slot);
        self.load(id)?;
        let history =
            EventHistory::open(&self.shared.agent_dir(id), id.clone()).map_err(storage)?;
        read(&history).map_err(storage)
    }

    /// Restore interrupted agents and backfill legacy archive timestamps.
    pub fn recover_on_startup(&self) -> Result<(), AgentError> {
        let recovered = self.recover_live_on_startup(&workflow::Recovery::default());
        let backfilled = self
            .archive_maintenance_time(None, SystemTime::now)
            .map(drop);
        recovered.and(backfilled)
    }

    /// Mark records left live at daemon startup as stopped. Cancel unresolved
    /// permissions in the latest turn within the event log's tail budget.
    pub(crate) fn recover_live_on_startup(
        &self,
        recovery: &workflow::Recovery,
    ) -> Result<(), AgentError> {
        let mut first_error = self
            .shared
            .recover_runs(recovery)
            .and_then(|()| self.reconciled_runs().map(drop))
            .err();
        let live = lock(&self.shared.live);
        for mut agent in self.list()? {
            let previous = agent.state;
            if live.contains_key(&agent.id)
                || !matches!(
                    previous,
                    AgentState::Starting
                        | AgentState::Running
                        | AgentState::WaitingPermission
                        | AgentState::Idle
                )
            {
                continue;
            }
            // The actor starts handling provider events after Starting. An
            // Idle actor can log a request before saving WaitingPermission.
            let cancelled = self
                .shared
                .recover_history(&agent.id, previous != AgentState::Starting);
            // Keep the old state if a cancellation could not be recorded,
            // so a later restart can retry without duplicating resolutions.
            let recovered =
                cancelled.and_then(|()| self.shared.store_state(&mut agent, AgentState::Stopped));
            match recovered {
                Ok(()) => info!(agent_id = %agent.id, from = ?previous, "agent stopped by restart"),
                Err(err) => {
                    warn!(agent_id = %agent.id, error = %err, "could not recover agent on restart");
                    first_error.get_or_insert(err);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Check the clock before recording new archive dates or computing a
    /// retention cutoff. Call on a blocking worker while serving connections.
    pub(crate) fn archive_maintenance_time(
        &self,
        started_at: Option<&str>,
        clock: impl FnOnce() -> SystemTime,
    ) -> Result<Option<SystemTime>, AgentError> {
        let records = self.list()?;
        // Read the clock after scanning: a creation during the scan shouldn't
        // look newer merely because the scan began before it.
        let now = clock();
        let stamp =
            rfc3339_before_at(now, Duration::ZERO).ok_or_else(|| AgentError::InvalidState {
                state: "clock_out_of_range".to_owned(),
            })?;
        let newest = records
            .iter()
            .filter_map(|agent| parse_rfc3339(&agent.created_at))
            .max();
        let instant = parse_rfc3339(&stamp);
        if instant < newest {
            warn!(error_kind = "clock_behind", "archive maintenance deferred");
            return Ok(None);
        }
        // Use the initial startup time, provided it too passed the clock
        // check. A retry after a bad clock uses the current time.
        let backfill_at = started_at
            .filter(|start| {
                let start = parse_rfc3339(start);
                start >= newest && start <= instant
            })
            .unwrap_or(&stamp);
        for legacy in records
            .into_iter()
            .filter(|agent| agent.state == AgentState::Archived && agent.archived_at.is_none())
        {
            let _live = lock(&self.shared.live);
            self.check_purge_running()?;
            // Purge could have removed it during the scan. Reload under
            // live so backfill never recreates a deleted record.
            if let Some(mut agent) = self.shared.store.get_agent(&legacy.id).map_err(storage)?
                && agent.state == AgentState::Archived
                && agent.archived_at.is_none()
            {
                agent.archived_at = Some(backfill_at.to_owned());
                self.shared.put_agent(&agent)?;
            }
        }
        Ok(Some(now))
    }

    pub(crate) fn begin_shutdown(&self) {
        self.shared.shutting_down.store(true, Ordering::SeqCst);
    }

    /// Shut down every live session (daemon exit). Agents become `stopped`.
    /// Waits at most `grace` plus a short margin, then aborts actors that
    /// did not answer and waits up to `ACTOR_ABORT_WAIT` for all actors.
    pub async fn shutdown_all(&self, grace: Duration) {
        self.begin_shutdown();
        let senders: Vec<(AgentId, mpsc::Sender<Command>)> = lock(&self.shared.live)
            .iter()
            .map(|(id, entry)| (id.clone(), entry.sender.clone()))
            .collect();
        let deadline = Instant::now() + grace + SHUTDOWN_MARGIN;
        let mut answers = Vec::with_capacity(senders.len());
        let mut stuck = Vec::new();
        for (id, sender) in senders {
            let (reply, answer) = oneshot::channel();
            match timeout_at(deadline, sender.send(Command::Shutdown { grace, reply })).await {
                Ok(Ok(())) => answers.push((id, answer)),
                Ok(Err(_)) => {} // Already ended.
                Err(_) => {
                    warn!(agent_id = %id, "agent did not accept shutdown in time");
                    stuck.push(id);
                }
            }
        }
        for (id, answer) in answers {
            if timeout_at(deadline, answer).await.is_err() {
                warn!(agent_id = %id, "agent did not shut down in time");
                stuck.push(id);
            }
        }
        // An actor stuck in a provider call still owns its session. Aborting
        // it drops the session, which kills the provider's process group, so
        // detached descendants are reparented to the daemon (a subreaper on
        // Linux) while it can still stop them.
        {
            let actors = lock(&self.shared.actors);
            for id in &stuck {
                if let Some(handle) = actors.get(id) {
                    handle.abort();
                }
            }
        }
        let abort_deadline = Instant::now() + ACTOR_ABORT_WAIT;
        loop {
            let remaining = lock(&self.shared.actors).len();
            if remaining == 0 {
                break;
            }
            if Instant::now() >= abort_deadline {
                warn!(remaining, "agent actors still running after shutdown");
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::pin::pin;
    use std::task::Poll;

    use dgc_protocol::ids::ProjectId;
    use dgc_protocol::model::Isolation;
    use serde_json::json;
    use tokio::time::timeout;

    use super::*;
    use crate::handlers::workspace_archive;
    use crate::provider::{AgentSpec, BoxFut, ProviderSession};
    use crate::script::ScriptManager;
    use crate::workspace::{WorkspaceManager, local_command};

    // Synthetic adapter for validating handoff parameters without starting a CLI.
    struct HandoffAdapter;

    impl ProviderAdapter for HandoffAdapter {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Codex
        }

        fn validate_mode(&self, _: Option<&str>) -> Result<bool, String> {
            Ok(false)
        }

        fn start(
            &self,
            _: AgentSpec,
        ) -> BoxFut<'_, Result<Box<dyn ProviderSession>, ProviderError>> {
            Box::pin(async {
                Err(ProviderError::Spawn(
                    "synthetic unexpected launch".to_owned(),
                ))
            })
        }
    }

    #[tokio::test]
    async fn prepared_handoff_waits_for_workspace_archive() {
        const WAIT: Duration = Duration::from_secs(5);
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let workspace_path = dir.path().join("workspace");
        std::fs::create_dir(&workspace_path).expect("workspace directory");
        assert!(
            local_command("git", &workspace_path)
                .configure(|git| {
                    git.args(["init", "-q"]);
                })
                .spawn(None)
                .expect("spawn git init")
                .wait()
                .await
                .expect("git init")
                .success()
        );
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            path: workspace_path,
            isolation: Isolation::Local,
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: String::new(),
        };
        store.put_workspace(&workspace).expect("save workspace");
        let source = Agent {
            id: AgentId::generate(),
            workspace_id: workspace.id.clone(),
            title: "handoff test".to_owned(),
            provider: ProviderKind::Codex,
            model: None,
            mode: None,
            auto_approve: false,
            stop_when_idle: false,
            provider_session_id: None,
            state: AgentState::Stopped,
            parent_id: None,
            mcp: false,
            depth: 0,
            labels: BTreeMap::new(),
            created_at: String::new(),
            archived_at: None,
            last_error: None,
        };
        store.put_agent(&source).expect("save handoff source");

        let workspaces = Arc::new(WorkspaceManager::new(
            Arc::clone(&store),
            paths.worktrees_dir.clone(),
        ));
        let scripts =
            ScriptManager::new(&paths.state_dir, Arc::clone(&workspaces)).expect("script manager");
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(HandoffAdapter);
        let manager = AgentManager::new(
            store,
            paths,
            DaemonConfig::default(),
            HashMap::from([(adapter.kind(), adapter)]),
        );
        manager
            .shared
            .emit_user(
                &source.id,
                "synthetic handoff input",
                SendBehavior::Queue,
                None,
            )
            .expect("source event log");

        let script_starts = scripts.exclude_starts().await;
        let mut archive = pin!(workspace_archive(
            &workspaces,
            &manager,
            &scripts,
            json!({"id": workspace.id})
        ));
        assert!(
            poll_fn(|cx| Poll::Ready(archive.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let gate = manager.workspace_start_gate(&workspace.id);
        assert!(
            gate.lock.try_read().is_err(),
            "archive holds the workspace gate"
        );

        let (announce, prepared) = oneshot::channel();
        *lock(&manager.handoff_prepared) = Some(announce);
        let mut prepared = pin!(prepared);
        let mut handoff = pin!(manager.handoff(AgentHandoffParams {
            agent_id: source.id.clone(),
            provider: Some(ProviderKind::Codex),
            profile: None,
            model: None,
            mode: None,
            dry_run: false,
            expected_prompt: None,
        }));
        timeout(
            WAIT,
            poll_fn(|cx| {
                let handoff = handoff.as_mut().poll(cx);
                let prepared = prepared.as_mut().poll(cx);
                assert!(
                    handoff.is_pending(),
                    "handoff completed before archive committed (prepared: {prepared:?})"
                );
                prepared
            }),
        )
        .await
        .expect("handoff completes log and Git reads")
        .expect("preparation signal");

        drop(script_starts);
        let archived = timeout(WAIT, archive)
            .await
            .expect("archive completes")
            .expect("archive succeeds");
        assert_eq!(archived["state"], "archived");
        let err = timeout(WAIT, handoff)
            .await
            .expect("archive releases handoff")
            .expect_err("handoff refused");
        assert_eq!(err.code(), INVALID_STATE);
        assert!(matches!(err, AgentError::InvalidState { state } if state == "workspace_archived"));
        let agents = manager.list().expect("list agents");
        assert!(
            matches!(agents.as_slice(), [agent] if agent.id == source.id && agent.state == AgentState::Archived)
        );
    }

    #[test]
    fn workspace_start_gate_releases_unused_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let manager = AgentManager::new(store, paths, DaemonConfig::default(), HashMap::new());
        let first_id = WorkspaceId::generate();
        let first = manager.workspace_start_gate(&first_id);
        let same = manager.workspace_start_gate(&first_id);
        let second = manager.workspace_start_gate(&WorkspaceId::generate());
        assert!(Arc::ptr_eq(&first, &same));
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(lock(&manager.workspace_starts).len(), 2);

        drop(first);
        assert_eq!(lock(&manager.workspace_starts).len(), 2);
        drop(same);
        assert_eq!(
            lock(&manager.workspace_starts).len(),
            1,
            "last user removes the entry"
        );
        drop(second);
        assert!(lock(&manager.workspace_starts).is_empty());
    }

    #[tokio::test]
    async fn create_excludes_archive_until_initial_actor_registration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            path: dir.path().to_owned(),
            isolation: Isolation::Local,
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: String::new(),
        };
        store.put_workspace(&workspace).expect("store workspace");
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(HandoffAdapter);
        let manager = AgentManager::new(
            store,
            paths,
            DaemonConfig::default(),
            HashMap::from([(ProviderKind::Codex, adapter)]),
        );
        let (recorded, check) = oneshot::channel();
        *lock(&manager.create_recorded) = Some(recorded);
        manager
            .create(AgentCreateParams {
                workspace_id: workspace.id,
                title: "t".to_owned(),
                provider: Some(ProviderKind::Codex),
                profile: None,
                model: None,
                mode: None,
                initial_prompt: "test".to_owned(),
                labels: BTreeMap::new(),
                parent_id: None,
                mcp: false,
            })
            .await
            .expect("create agent");
        manager.shutdown_all(Duration::from_secs(5)).await;
        assert!(
            check.await.expect("initial record stored"),
            "archive must wait for actor registration"
        );
    }

    #[tokio::test]
    async fn purge_retries_snapshot_after_child_creation_and_parent_archive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            path: dir.path().to_owned(),
            isolation: Isolation::Local,
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: String::new(),
        };
        store.put_workspace(&workspace).expect("workspace");
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(HandoffAdapter);
        let manager = Arc::new(AgentManager::new(
            store,
            paths,
            DaemonConfig::default(),
            HashMap::from([(ProviderKind::Codex, adapter)]),
        ));
        let create = |parent_id| AgentCreateParams {
            workspace_id: workspace.id.clone(),
            title: "fixture".to_owned(),
            provider: Some(ProviderKind::Codex),
            profile: None,
            model: None,
            mode: None,
            initial_prompt: "fixture".to_owned(),
            labels: BTreeMap::new(),
            parent_id,
            mcp: false,
        };
        let parent = manager.create(create(None)).await.expect("create parent");
        let (announce, snapshot_read) = oneshot::channel();
        let (proceed, wait) = std::sync::mpsc::channel();
        *lock(&manager.purge_snapshot_read) = Some(Box::new(move || {
            announce.send(()).expect("snapshot signal");
            wait.recv_timeout(Duration::from_secs(5))
                .expect("creation and archive completed");
        }));
        let target = parent.id.clone();
        let purging = Arc::clone(&manager);
        let purge = tokio::task::spawn_blocking(move || {
            purging.purge(AgentPurgeParams {
                ids: vec![target],
                ..AgentPurgeParams::default()
            })
        });
        snapshot_read.await.expect("first snapshot read");
        let child = manager
            .create(create(Some(parent.id.clone())))
            .await
            .expect("create child");
        manager.archive(&parent.id).await.expect("archive parent");
        proceed.send(()).expect("validate first snapshot");
        let result = purge.await.expect("worker").expect("purge result");
        assert!(result.purged.is_empty());
        assert_eq!(
            result.skipped,
            [PurgeSkipped {
                id: parent.id.clone(),
                reason: PurgeSkipReason::HasLiveDescendant,
            }]
        );
        assert_eq!(
            manager.get(&parent.id).expect("parent retained").state,
            AgentState::Archived
        );
        assert!(manager.get(&child.id).is_ok());
        manager.shutdown_all(Duration::from_secs(5)).await;
    }

    #[test]
    fn purge_detaches_state_and_record_before_unlocked_recursive_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let manager = Arc::new(AgentManager::new(
            Arc::clone(&store),
            paths.clone(),
            DaemonConfig::default(),
            HashMap::new(),
        ));
        let id = AgentId::generate();
        let agent = serde_json::from_value(json!({
            "id":id, "workspace_id":WorkspaceId::generate(), "title":"fixture",
            "provider":"codex", "state":"archived", "created_at":"2000-01-01T00:00:00Z",
            "auto_approve":false, "labels":{},
        }))
        .expect("fixture");
        store.put_agent(&agent).expect("archive");
        let original = paths.state_dir.join("agents").join(id.as_str());
        std::fs::create_dir(&original).expect("state dir");
        std::fs::write(original.join("queue.json"), b"fixture").expect("state file");
        let observed = Arc::clone(&manager);
        let target = id.clone();
        let slot = manager.shared.log_slot(&id);
        *lock(&manager.purge_staged) = Some(Box::new(move |staging| {
            if matches!(staging, PurgeStage::Detach) {
                assert!(
                    observed.shared.live.try_lock().is_err(),
                    "staging must hold live"
                );
                assert!(slot.try_lock().is_err(), "staging must hold the log slot");
                return;
            }
            assert!(
                observed.shared.live.try_lock().is_ok(),
                "recursive cleanup held live"
            );
            assert!(
                slot.try_lock().is_ok(),
                "recursive cleanup held the log slot"
            );
            assert!(
                store.get_agent(&target).expect("lookup").is_none(),
                "record still visible before recursive cleanup"
            );
            assert!(!original.exists(), "state not detached");
            let trash = store.purge_trash().expect("trash");
            assert_eq!(trash.len(), 1);
            assert!(
                trash[0].join("queue.json").exists(),
                "recursive cleanup occurred too early"
            );
        }));
        let result = manager
            .purge(AgentPurgeParams {
                ids: vec![id.clone()],
                ..AgentPurgeParams::default()
            })
            .expect("purge");
        assert_eq!(result.purged, [id]);
        assert!(
            manager
                .shared
                .store
                .purge_trash()
                .expect("trash")
                .is_empty()
        );
    }

    #[test]
    fn purge_syncs_the_directory_twice_per_chunk() {
        let (_dir, manager) = purge_test_manager();
        let ids = (0..600).map(|_| purge_test_agent(&manager)).collect();
        let result = manager
            .purge(AgentPurgeParams {
                ids,
                ..AgentPurgeParams::default()
            })
            .expect("purge");
        assert_eq!((result.purged_total, result.skipped_total), (600, 0));
        assert_eq!(manager.shared.store.purge_syncs.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn purge_window_serves_empty_history_and_excludes_overlapping_purge() {
        let (_dir, manager) = purge_test_manager();
        let first = purge_test_agent(&manager);
        let second = purge_test_agent(&manager);
        manager
            .shared
            .emit(
                &first,
                EventKind::TurnCompleted {
                    usage: None,
                    outcome: dgc_protocol::event::TurnOutcome::Succeeded,
                },
            )
            .expect("seed history");
        let original = manager.shared.agent_dir(&first);
        let observed = Arc::downgrade(&manager);
        let target = first.clone();
        let other = second.clone();
        *lock(&manager.purge_before_unlink) = Some(Box::new(move || {
            let observed = observed.upgrade().expect("manager in use");
            assert!(observed.shared.live.try_lock().is_ok());
            assert!(observed.shared.log_slot(&target).try_lock().is_ok());
            assert_eq!(
                observed.shared.store.purge_syncs.load(Ordering::Relaxed),
                1,
                "detachment must be synced before record unlink"
            );
            assert!(
                !original.exists(),
                "state still attached before record unlink"
            );
            assert!(!observed.shared.agent_dir(&other).exists());
            let params = json!({"id": target});
            let record = crate::handlers::agent_get(&observed, params.clone()).expect("get");
            assert_eq!(record["state"], "archived");
            for query in [
                json!({"agent_id":target,"since_seq":0}),
                json!({"agent_id":target,"tail":10}),
                json!({"agent_id":target,"since_seq":10,"reverse":true}),
            ] {
                let events = crate::handlers::agent_events(&observed, query).expect("history");
                assert_eq!(events, json!({"events":[]}));
            }
            assert!(matches!(
                observed.handoff_source(&target),
                Err(AgentError::NotFound("agent"))
            ));
            let removals = observed.watch_removals(&target).expect("subscribe");
            assert!(!removals.has_changed().expect("removal channel"));
            assert!(!original.exists(), "readers recreated state");
            let overlap = observed
                .purge(AgentPurgeParams {
                    ids: vec![target.clone(), other],
                    ..AgentPurgeParams::default()
                })
                .expect("overlapping purge");
            assert_eq!(overlap.purged_total, 0);
            assert_eq!(overlap.skipped_total, 2);
            assert!(
                overlap
                    .skipped
                    .iter()
                    .all(|s| s.reason == PurgeSkipReason::NotFound)
            );
        }));
        let result = manager
            .purge(AgentPurgeParams {
                ids: vec![first.clone(), second.clone()],
                ..AgentPurgeParams::default()
            })
            .expect("purge");
        assert_eq!(result.purged, [first, second]);
        assert!(
            lock(&manager.purge_before_unlink).is_none(),
            "missed the two-phase window"
        );
    }

    #[test]
    fn purge_first_sync_failure_leaves_the_chunk_for_startup() {
        let (_dir, manager) = purge_test_manager();
        let ids = vec![purge_test_agent(&manager), purge_test_agent(&manager)];
        let store = &manager.shared.store;
        store.fail_purge_sync_at.store(1, Ordering::Relaxed);
        let result = manager
            .purge(AgentPurgeParams {
                ids: ids.clone(),
                ..AgentPurgeParams::default()
            })
            .expect("purge");
        assert_eq!((result.purged_total, result.skipped_total), (0, 2));
        assert!(
            result
                .skipped
                .iter()
                .all(|s| s.reason == PurgeSkipReason::Error)
        );
        assert_eq!(store.purge_syncs.load(Ordering::Relaxed), 1);
        for id in &ids {
            assert!(!manager.shared.agent_dir(id).exists());
            assert!(store.get_agent(id).expect("record").is_some());
        }
        assert_eq!(store.purge_trash().expect("trash").len(), 2);
        let trash = manager.recover_purge_trash().expect("startup recovery");
        manager.clean_purge_trash(trash);
        assert!(store.list_agents().expect("records").is_empty());
        assert!(store.purge_trash().expect("trash").is_empty());
    }

    #[test]
    fn purge_unlink_failure_restores_only_the_failed_target() {
        let (_dir, manager) = purge_test_manager();
        let blocked = purge_test_agent(&manager);
        let good = purge_test_agent(&manager);
        let record = manager.shared.agents_dir.join(format!("{blocked}.json"));
        let obstructed = record.clone();
        *lock(&manager.purge_before_unlink) = Some(Box::new(move || {
            std::fs::rename(&obstructed, obstructed.with_extension("backup")).expect("move record");
            std::fs::create_dir(&obstructed).expect("obstruct unlink");
        }));
        let result = manager
            .purge(AgentPurgeParams {
                ids: vec![blocked.clone(), good.clone()],
                ..AgentPurgeParams::default()
            })
            .expect("purge");
        assert_eq!(result.purged, [good]);
        assert_eq!(
            result.skipped,
            [PurgeSkipped {
                id: blocked.clone(),
                reason: PurgeSkipReason::Error
            }]
        );
        std::fs::remove_dir(&record).expect("clear obstruction");
        std::fs::rename(record.with_extension("backup"), &record).expect("restore record fixture");
        assert!(
            manager.shared.agent_dir(&blocked).is_dir(),
            "state not restored"
        );
        assert!(
            manager
                .shared
                .store
                .purge_trash()
                .expect("trash")
                .is_empty()
        );
    }

    fn purge_test_manager() -> (tempfile::TempDir, Arc<AgentManager>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let manager = Arc::new(AgentManager::new(
            store,
            paths,
            DaemonConfig::default(),
            HashMap::new(),
        ));
        (dir, manager)
    }

    fn purge_test_agent(manager: &AgentManager) -> AgentId {
        let id = AgentId::generate();
        let agent = serde_json::from_value(json!({
            "id":id, "workspace_id":WorkspaceId::generate(), "title":"fixture",
            "provider":"codex", "state":"archived", "created_at":"2000-01-01T00:00:00Z",
            "auto_approve":false, "labels":{},
        }))
        .expect("fixture");
        manager.shared.store.put_agent(&agent).expect("archive");
        std::fs::create_dir(manager.shared.agent_dir(&id)).expect("agent state");
        id
    }

    #[test]
    fn archive_backfill_waits_for_wall_clock_recovery() {
        let dir = tempfile::tempdir().expect("root");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let manager = AgentManager::new(
            Arc::clone(&store),
            paths,
            DaemonConfig::default(),
            HashMap::new(),
        );
        let id = AgentId::generate();
        let agent = serde_json::from_value(json!({
            "id":id, "workspace_id":WorkspaceId::generate(), "title":"fixture",
            "provider":"codex", "state":"archived", "created_at":"2000-01-01T00:00:00Z",
            "auto_approve":false, "labels":{},
        }))
        .expect("fixture");
        store.put_agent(&agent).expect("legacy record");

        assert!(
            manager
                .archive_maintenance_time(None, || std::time::UNIX_EPOCH)
                .expect("slow clock")
                .is_none()
        );
        assert!(
            manager.get(&id).expect("record").archived_at.is_none(),
            "clock behind must skip backfill"
        );
        let recovered = std::time::UNIX_EPOCH + Duration::from_secs(946_771_200);
        assert_eq!(
            manager
                .archive_maintenance_time(None, || recovered)
                .expect("retry backfill"),
            Some(recovered)
        );
        assert_eq!(
            manager.get(&id).expect("record").archived_at.as_deref(),
            Some("2000-01-02T00:00:00.000Z")
        );
    }

    #[tokio::test]
    async fn dispatch_state_heartbeat_keeps_the_checked_actor() {
        let (_dir, manager) = purge_test_manager();
        let id = purge_test_agent(&manager);
        let mut record = manager.get(&id).unwrap();
        let (original, commands) = mpsc::channel(1);
        lock(&manager.shared.live).insert(
            id.clone(),
            LiveAgent {
                sender: original,
                workspace_id: record.workspace_id.clone(),
                state: AgentState::Idle,
            },
        );
        // The saved archive conflicts with the actor. Do not end the schedule.
        assert!(matches!(
            manager.heartbeat_target(&id),
            Err(AgentError::Storage(_))
        ));
        record.state = AgentState::Idle;
        manager.shared.put_agent(&record).unwrap();
        let target = manager.heartbeat_target(&id).unwrap();
        let (replacement, replacement_commands) = mpsc::channel(1);
        lock(&manager.shared.live).get_mut(&id).unwrap().sender = replacement;
        drop(commands);
        record.state = AgentState::Archived;
        manager.shared.put_agent(&record).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            manager.send_if_idle(&id, target, "heartbeat".into()),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(AgentError::Storage(_))));
        assert!(replacement_commands.is_empty());
    }

    #[test]
    fn actor_exit_cleanup_leaves_a_replacement_actor_registered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let manager = AgentManager::new(store, paths, DaemonConfig::default(), HashMap::new());
        let id = AgentId::generate();

        // An in-flight request can retain a sender after the actor finishes
        // and resume has registered its replacement.
        let (old, _old_commands) = mpsc::channel(1);
        let (replacement, _new_commands) = mpsc::channel(1);
        lock(&manager.shared.live).insert(
            id.clone(),
            LiveAgent {
                sender: replacement.clone(),
                workspace_id: WorkspaceId::generate(),
                state: AgentState::Starting,
            },
        );
        manager
            .shared
            .actor_stopped(&id, &old.downgrade(), "returned");
        assert!(
            lock(&manager.shared.live)
                .get(&id)
                .is_some_and(|entry| entry.sender.same_channel(&replacement)),
            "old supervisor removed the replacement"
        );
    }

    #[test]
    fn mcp_unavailable_executable_reports_invalid_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let mut manager = AgentManager::new(store, paths, DaemonConfig::default(), HashMap::new());
        manager.mcp_program = None;

        let id = AgentId::generate();
        assert!(
            manager
                .mcp_launch(&id, false)
                .expect("MCP disabled")
                .is_none()
        );
        let err = manager
            .mcp_launch(&id, true)
            .expect_err("unavailable executable");
        assert_eq!(err.code(), INVALID_STATE);
        assert_eq!(
            err.to_string(),
            "cannot attach the dgc MCP server: daemon executable path is unavailable or not UTF-8"
        );
    }
}
