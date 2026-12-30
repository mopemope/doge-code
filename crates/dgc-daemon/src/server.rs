//! The daemon's private Unix-socket JSON-RPC server.
//!
//! This is the security boundary: the daemon listens only on a socket inside a
//! 0700 directory (socket mode 0600) and drops any peer whose effective UID
//! differs from its own. Nothing listens on the network.
//!
//! Wire format: one JSON message per line (`\n`), at most
//! [`MAX_MESSAGE_BYTES`] bytes. The first request on a connection must be a
//! valid `hello`.

use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use dgc_protocol::methods::{
    AgentPurgeParams, DAEMON_DRAIN, DAEMON_SHUTDOWN, DaemonStatus, HELLO, HelloParams,
    ProviderStatus, RpcMethod,
};
use dgc_protocol::model::ProviderKind;
use dgc_protocol::rpc::{
    INTERNAL, INVALID_REQUEST, INVALID_STATE, JSONRPC_VERSION, METHOD_NOT_FOUND, Notification,
    PARSE_ERROR, Request, Response, RpcError, VERSION_MISMATCH,
};
use dgc_protocol::{MAX_MESSAGE_BYTES, PROTOCOL_VERSION};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use crate::agent::{AgentError, AgentManager};
use crate::clip_error_detail;
use crate::config::{ConfigError, DaemonConfig};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::generation::Generation;
use crate::handlers;
use crate::lock::{InstanceLock, LockError};
use crate::paths::{DaemonPaths, PathsError, ensure_private_dir};
use crate::peer::{ConnectionContext, Peer};
use crate::provider::ProviderAdapter;
use crate::provider::claude::ClaudeAdapter;
use crate::provider::codex::CodexAdapter;
use crate::provider::resolve::resolve_providers;
use crate::schedule::{ScheduleManager, localtime::SystemClock};
use crate::script::{STOP_GRACE, ScriptManager};
use crate::spawn_registry;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::spawn_registry::GenerationGuard;
use crate::store::{Store, StoreError};
use crate::subscription::Subscriptions;
use crate::time::{now_rfc3339, rfc3339_before_at};
use crate::workspace::WorkspaceManager;

#[cfg(test)]
mod auth_tests;
mod authorization;

/// Capacity of each connection's outbound queue (responses and notifications).
pub const OUTBOUND_CAPACITY: usize = 1024;

const RETENTION_INTERVAL: Duration = Duration::from_secs(3600);

/// How long shutdown waits for in-flight responses to flush.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// How long daemon shutdown gives live agent sessions to end.
pub const AGENT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Upper bound of a graceful shutdown after the stop request: flushing
/// connections, stopping scripts and agents, aborting stuck actors and
/// stopping adopted orphans, plus a second of slack. `dgc daemon stop`
/// waits this long. A scheduled run that is still starting its agent is
/// awaited without this bound (provider start timeouts apply instead), as is
/// an in-flight purge.
pub const SHUTDOWN_BOUND: Duration = FLUSH_TIMEOUT
    .saturating_add(crate::script::STOP_GRACE)
    .saturating_add(crate::script::DRAIN_GRACE)
    .saturating_add(AGENT_SHUTDOWN_GRACE)
    .saturating_add(crate::agent::SHUTDOWN_MARGIN)
    .saturating_add(crate::agent::ACTOR_ABORT_WAIT)
    .saturating_add(crate::spawn_registry::ORPHAN_STOP_TIMEOUT)
    .saturating_add(Duration::from_secs(1));

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Paths(#[from] PathsError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("generation.jsonl: {0}")]
    Generation(#[source] io::Error),
    #[error("{} exists and is not a socket; refusing to replace it", .0.display())]
    SocketPathOccupied(PathBuf),
}

/// One queued outbound line. `written` fires once the line was handed to the
/// socket (or dropped if the writer failed).
struct Outbound {
    line: String,
    written: Option<oneshot::Sender<()>>,
}

enum Queued {
    Line(Outbound),
    /// Flush everything queued before this and close the write half.
    Close,
}

/// Per-connection handle given to method handlers.
#[derive(Debug, Clone)]
pub struct ConnCtx {
    id: u64,
    out: mpsc::Sender<Queued>,
    subscriptions: Arc<Subscriptions>,
    context: ConnectionContext,
}

impl std::fmt::Debug for Queued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Line(_) => f.write_str("Line"),
            Self::Close => f.write_str("Close"),
        }
    }
}

impl ConnCtx {
    fn new(id: u64, capacity: usize, context: ConnectionContext) -> (Self, mpsc::Receiver<Queued>) {
        let (out, rx) = mpsc::channel(capacity);
        let subscriptions = Arc::new(Subscriptions::default());
        (
            Self {
                id,
                out,
                subscriptions,
                context,
            },
            rx,
        )
    }

    /// This connection's event subscriptions.
    pub fn subscriptions(&self) -> &Subscriptions {
        &self.subscriptions
    }

    /// Resolves once the connection's writer is gone.
    pub async fn closed(&self) {
        self.out.closed().await;
    }

    /// Daemon-local connection number, for logs.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Queue a notification without waiting. Returns false when the queue is
    /// full (the subscriber is lagging) or the connection is gone; the caller
    /// then drops the subscription and later sends `lagged`.
    pub fn notify(&self, notification: &Notification) -> bool {
        let Some(line) = encode(notification) else {
            return false;
        };
        self.out
            .try_send(Queued::Line(Outbound {
                line,
                written: None,
            }))
            .is_ok()
    }

    /// Queue a notification, waiting for room (backfill and the `lagged`
    /// notice). Returns false if the connection is gone.
    pub async fn notify_wait(&self, notification: &Notification) -> bool {
        match encode(notification) {
            Some(line) => self.send_line(line, false).await,
            None => false,
        }
    }

    /// Queue a line, waiting for room: responses must never be dropped.
    /// Returns false if the connection's writer is gone. With `wait_written`
    /// also waits (bounded) until the line was written to the socket.
    async fn send_line(&self, line: String, wait_written: bool) -> bool {
        let (written, ack) = if wait_written {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        if self
            .out
            .send(Queued::Line(Outbound { line, written }))
            .await
            .is_err()
        {
            return false;
        }
        if let Some(ack) = ack {
            let _ = timeout(FLUSH_TIMEOUT, ack).await;
        }
        true
    }

    async fn send_response(&self, response: &Response, wait_written: bool) -> bool {
        match encode(response) {
            Some(line) => self.send_line(line, wait_written).await,
            None => false,
        }
    }
}

fn encode<T: Serialize>(message: &T) -> Option<String> {
    match serde_json::to_string(message) {
        Ok(line) => Some(line),
        Err(err) => {
            tracing::error!(%err, "failed to serialize an outbound message");
            None
        }
    }
}

/// Routes method calls to their handlers.
pub struct DaemonDispatcher {
    launches: tokio::sync::RwLock<()>,
    config: DaemonConfig,
    started_at: String,
    shutdown: watch::Sender<bool>,
    workspaces: Arc<WorkspaceManager>,
    agents: Arc<AgentManager>,
    runs: Arc<crate::agent::runs::Runs>,
    schedules: Arc<ScheduleManager>,
    scripts: Arc<ScriptManager>,
    providers: Vec<ProviderStatus>,
}

impl DaemonDispatcher {
    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    /// Ask the daemon to stop. Used after the `daemon.shutdown` response has
    /// been written.
    pub fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Handle one request after the handshake. Handlers return JSON objects,
    /// never `null`.
    pub async fn call(
        &self,
        conn: &ConnCtx,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let registered = RpcMethod::from_name(method);
        if let Err(error) = conn.context.authorize(registered, &params, &self.agents) {
            tracing::debug!(
                conn = conn.id(),
                method = registered.map_or("<unregistered>", RpcMethod::name),
                context = conn.context.kind(),
                agent_id = ?conn.context.agent_id(),
                "request authorization denied"
            );
            return Err(error);
        }
        let registered = registered.ok_or_else(|| {
            RpcError::new(
                METHOD_NOT_FOUND,
                format!("unknown method: {}", clip_error_detail(method)),
            )
        })?;
        // Drain takes the exclusive side across its last check and the
        // shutdown acknowledgment. Recheck shutdown before admitting a launch.
        let _launch = if matches!(
            registered,
            RpcMethod::AgentCreate
                | RpcMethod::AgentChild
                | RpcMethod::Receipt
                | RpcMethod::IntegrationCheck
                | RpcMethod::Workflow
                | RpcMethod::RunIntegrate
                | RpcMethod::AgentQueue
                | RpcMethod::AgentResume
                | RpcMethod::AgentSend
                | RpcMethod::AgentHandoff
                | RpcMethod::ReviewSend
                | RpcMethod::ReviewRequest
                | RpcMethod::ReviewVerify
                | RpcMethod::RunStart
                | RpcMethod::RunRetry
                | RpcMethod::ScheduleRun
                | RpcMethod::ScriptStart
        ) {
            let guard = self.launches.read().await;
            if *self.shutdown.borrow() {
                return Err(RpcError::new(INVALID_STATE, "daemon shutting down"));
            }
            Some(guard)
        } else {
            None
        };
        let workspaces = self.workspaces.as_ref();
        let agents = &self.agents;
        let schedules = &self.schedules;
        let scripts = &self.scripts;
        match registered {
            RpcMethod::DaemonStatus => self.daemon_status(),
            RpcMethod::DaemonShutdown => Ok(json!({})),
            RpcMethod::DaemonDrain => self.drain_status(),
            RpcMethod::WorkspaceArchivePreview => {
                let p: dgc_protocol::methods::ArchivePreviewParams = handlers::parse(params)?;
                workspaces
                    .preview_archive(&p.id, p.into.as_deref())
                    .await
                    .map_err(Into::into)
            }
            RpcMethod::ProjectAdd => handlers::project_add(workspaces, params).await,
            RpcMethod::ProjectList => handlers::project_list(workspaces).await,
            RpcMethod::ProjectRemove => handlers::project_remove(workspaces, params).await,
            RpcMethod::WorkspaceCreate => handlers::workspace_create(workspaces, params).await,
            RpcMethod::WorkspaceList => handlers::workspace_list(workspaces, params).await,
            RpcMethod::WorkspaceArchive => {
                let _gate = schedules.exclude_runs().await;
                handlers::workspace_archive(workspaces, agents, scripts, params).await
            }
            RpcMethod::ProfileList => handlers::profile_list(&self.config),
            RpcMethod::AgentCreate => handlers::agent_create(agents, params).await,
            RpcMethod::AgentHandoff => handlers::agent_handoff(agents, params).await,
            RpcMethod::AgentList => handlers::agent_list(agents, params),
            RpcMethod::AgentGet => handlers::agent_get(agents, params),
            RpcMethod::AgentSend => handlers::agent_send(agents, params).await,
            RpcMethod::AgentInterrupt => handlers::agent_interrupt(agents, params).await,
            RpcMethod::AgentArchive => handlers::agent_archive(agents, params).await,
            RpcMethod::AgentPurge => handlers::agent_purge(agents, params).await,
            RpcMethod::AgentEvents => handlers::agent_events(agents, params),
            RpcMethod::AgentQueue
            | RpcMethod::AgentResume
            | RpcMethod::ReviewStatus
            | RpcMethod::ReviewNote
            | RpcMethod::TurnList
            | RpcMethod::RunCapacity
            | RpcMethod::Receipt
            | RpcMethod::ReceiptShow
            | RpcMethod::Integrations
            | RpcMethod::IntegrationCheck
            | RpcMethod::Workflow
            | RpcMethod::Delivery
            | RpcMethod::RunCompare
            | RpcMethod::RunIntegrate
            | RpcMethod::ReviewDiff
            | RpcMethod::ReviewRequest
            | RpcMethod::ReviewShow
            | RpcMethod::ReviewVerify
            | RpcMethod::ReviewSend
            | RpcMethod::RunStart
            | RpcMethod::RunRetention
            | RpcMethod::RunList
            | RpcMethod::RunRetry
            | RpcMethod::RunStop => self.runs.call(registered, params).await,
            RpcMethod::ScheduleUpdate => {
                handlers::encode(&schedules.update(handlers::parse(params)?).await?)
            }
            RpcMethod::ScheduleNext => handlers::encode(&schedules.next(handlers::parse(params)?)?),
            RpcMethod::AgentChild => {
                let request: dgc_protocol::methods::AgentCreateParams = handlers::parse(params)?;
                workspaces
                    .check_review_checkout(&workspaces.get_workspace(&request.workspace_id)?)
                    .await?;
                handlers::encode(&handlers::agent_for_response(
                    agents.create_isolated_child(request).await?,
                ))
            }
            RpcMethod::ScheduleCreate => handlers::schedule_create(schedules, params).await,
            RpcMethod::ScheduleList => handlers::schedule_list(schedules, params),
            RpcMethod::ScheduleGet => handlers::schedule_get(schedules, params),
            RpcMethod::SchedulePause => handlers::schedule_pause(schedules, params).await,
            RpcMethod::ScheduleResume => handlers::schedule_resume(schedules, params).await,
            RpcMethod::ScheduleRun => {
                handlers::schedule_run(schedules, params, self.shutdown.subscribe()).await
            }
            RpcMethod::ScheduleRemove => handlers::schedule_remove(schedules, params).await,
            RpcMethod::ScriptList => handlers::script_list(scripts, params).await,
            RpcMethod::ScriptTrust => handlers::script_trust(scripts, params).await,
            RpcMethod::ScriptStart => handlers::script_start(scripts, params).await,
            RpcMethod::ScriptStop => handlers::script_stop(scripts, params).await,
            RpcMethod::ScriptLogs => handlers::script_logs(scripts, params).await,
            RpcMethod::PermissionGet => handlers::permission_get(agents, params),
            RpcMethod::PermissionList => handlers::permission_list(agents, params),
            RpcMethod::PermissionRespond => handlers::permission_respond(agents, params).await,
            RpcMethod::Subscribe => handlers::subscribe(agents, conn, params),
            RpcMethod::Unsubscribe => handlers::unsubscribe(conn, params),
            RpcMethod::Hello => Err(RpcError::new(INVALID_STATE, "hello was already completed")),
        }
    }

    fn drain_status(&self) -> Result<Value, RpcError> {
        let busy = self.agents.busy_count();
        let pending = self.agents.pending_permissions(None).len();
        let queued = self.runs.unfinished_count()?;
        let scripts = self.scripts.running_count();
        let workflows = self.runs.has_active_workflows();
        Ok(
            json!({"ready":busy+pending+queued+scripts==0 && !workflows,"active_workflows":workflows,"busy":busy,"pending":pending,"unfinished_attempts":queued,"scripts":scripts}),
        )
    }

    fn daemon_status(&self) -> Result<Value, RpcError> {
        let status = DaemonStatus {
            pid: std::process::id(),
            protocol_version: PROTOCOL_VERSION,
            started_at: self.started_at.clone(),
            providers: self.providers.clone(),
            path_env: std::env::var_os("PATH")
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            containment: Some(spawn_registry::containment()),
        };
        serde_json::to_value(status)
            .map_err(|err| RpcError::new(INTERNAL, format!("cannot encode status: {err}")))
    }
}

/// At most one running turn per workflow. A turn that waits for GitHub does
/// not delay the others; local state changes stay serialized by the workflow
/// lock inside each turn.
#[derive(Default)]
struct WorkflowTurns {
    tasks: JoinSet<()>,
    running: HashMap<tokio::task::Id, String>,
}

impl WorkflowTurns {
    fn start(&mut self, id: String, turn: impl Future<Output = ()> + Send + 'static) {
        if !self.running.values().any(|running| *running == id) {
            let task = self.tasks.spawn(turn);
            self.running.insert(task.id(), id);
        }
    }

    /// Forget finished turns and return the workflows whose turn panicked.
    #[must_use]
    fn reap(&mut self) -> Vec<String> {
        let mut failed = Vec::new();
        while let Some(done) = self.tasks.try_join_next_with_id() {
            match done {
                Ok((task, ())) => {
                    self.running.remove(&task);
                }
                Err(error) => {
                    tracing::warn!("workflow turn stopped unexpectedly");
                    failed.extend(self.running.remove(&error.id()));
                }
            }
        }
        failed
    }
}

async fn advance_workflows(dispatcher: Arc<DaemonDispatcher>, mut shutdown: watch::Receiver<bool>) {
    let mut turns = WorkflowTurns::default();
    // A delay between passes avoids catch-up bursts after slow Git operations.
    loop {
        let active = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => break,
            active = async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                for id in turns.reap() {
                    dispatcher.runs.abandon_workflow(&id).await;
                }
                dispatcher.runs.active_workflows().await
            } => active,
        };
        for id in active {
            let dispatcher = Arc::clone(&dispatcher);
            turns.start(id.clone(), async move {
                let _launch = dispatcher.launches.read().await;
                if *dispatcher.shutdown.borrow() {
                    return;
                }
                if let Err(e) = dispatcher.runs.drive_workflow(&id).await {
                    tracing::warn!(error_kind = e.code, "workflow advance stopped");
                }
            });
        }
    }
    // Cancel turns and wait, so none outlives the provider shutdown.
    turns.tasks.shutdown().await;
}

/// Run the daemon until `shutdown` becomes true (a signal handler or the
/// `daemon.shutdown` method sends it). Removes the socket file on exit.
pub async fn run_daemon(
    paths: DaemonPaths,
    config: DaemonConfig,
    shutdown: watch::Sender<bool>,
) -> Result<(), DaemonError> {
    run_daemon_with_cleanup(paths, config, shutdown, false, std::future::ready(Ok(()))).await
}

pub(crate) async fn run_daemon_with_cleanup(
    paths: DaemonPaths,
    config: DaemonConfig,
    shutdown: watch::Sender<bool>,
    dedicated: bool,
    cleanup: impl Future<Output = io::Result<()>>,
) -> Result<(), DaemonError> {
    let started_at = now_rfc3339();
    config.validate()?;
    ensure_private_dir(&paths.state_dir)?;
    let _lock = InstanceLock::acquire(&paths.state_dir)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = dedicated;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let generation = if dedicated {
        let state_dir = paths.state_dir.clone();
        let started = tokio::task::spawn_blocking(move || Generation::begin(&state_dir))
            .await
            .map_err(io::Error::other)?
            .map_err(DaemonError::Generation)?;
        Some(GenerationGuard::install(started))
    } else {
        None
    };
    let store = Arc::new(Store::open(&paths.state_dir)?);
    let workspaces = Arc::new(WorkspaceManager::new(
        Arc::clone(&store),
        paths.worktrees_dir.clone(),
    ));
    let scripts = Arc::new(ScriptManager::new(
        &paths.state_dir,
        Arc::clone(&workspaces),
    )?);
    let socket_dir = paths
        .socket
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent"))?;
    ensure_private_dir(socket_dir)?;
    remove_stale_socket(&paths.socket)?;

    // Bind before the slow part of startup (provider probes, bounded by
    // `VERSION_TIMEOUT` each and run concurrently) so an autostarting client
    // sees the socket at once. Its connection waits in the listen backlog
    // until the accept loop starts below; the client's hello timeout covers
    // that wait (see `dgc_client`'s `HELLO_TIMEOUT`).
    let listener = UnixListener::bind(&paths.socket)?;
    if let Err(err) = fs::set_permissions(&paths.socket, Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&paths.socket);
        return Err(err.into());
    }

    let providers = resolve_providers(&config, std::env::var_os("PATH").as_deref()).await;
    let agents = AgentManager::new(
        Arc::clone(&store),
        paths.clone(),
        config.clone(),
        adapters(&providers),
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let agents = if dedicated {
        agents.with_previous_providers(spawn_registry::previous_providers())
    } else {
        agents
    };
    let agents = Arc::new(agents);
    let startup_trash = agents.recover_purge_trash().unwrap_or_else(|err| {
        tracing::warn!(
            error_kind = err.kind(),
            "could not recover interrupted agent purges"
        );
        Vec::new()
    });
    let trash_agents = Arc::clone(&agents);
    let trash_task =
        tokio::task::spawn_blocking(move || trash_agents.clean_purge_trash(startup_trash));
    // Restore interrupted agents before accepting commands. Archive
    // maintenance runs separately while the listener is accepting.
    let recovery = crate::agent::workflow::Recovery::load(&agents);
    if let Err(err) = agents.recover_live_on_startup(&recovery) {
        tracing::warn!(
            error_kind = err.code(),
            "could not restore every agent record"
        );
    }
    let schedules = match ScheduleManager::new(
        store,
        Arc::clone(&agents),
        Arc::clone(&workspaces),
        Arc::new(SystemClock),
    ) {
        Ok(schedules) => Arc::new(schedules),
        Err(err) => {
            let _ = fs::remove_file(&paths.socket);
            return Err(err.into());
        }
    };
    let maintenance = tokio::spawn(run_retention(
        Arc::clone(&agents),
        config.archived_retention_days,
        started_at.clone(),
        shutdown.subscribe(),
    ));
    let schedule_loop = Arc::clone(&schedules).spawn_loop(shutdown.subscribe());
    tracing::info!(pid = std::process::id(), "daemon listening");

    let (runs, dispatch_loop) = crate::agent::runs::Runs::start(
        agents.clone(),
        workspaces.clone(),
        scripts.clone(),
        config.run_concurrency,
        shutdown.subscribe(),
        recovery,
    );
    let dispatcher = Arc::new(DaemonDispatcher {
        launches: Default::default(),
        runs,
        config,
        started_at,
        shutdown: shutdown.clone(),
        workspaces,
        agents: Arc::clone(&agents),
        schedules: Arc::clone(&schedules),
        scripts: Arc::clone(&scripts),
        providers,
    });
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let journal_task = generation
        .as_ref()
        .map(|_| tokio::spawn(maintain_generation(shutdown.subscribe())));
    let workflow_loop = tokio::spawn(advance_workflows(dispatcher.clone(), shutdown.subscribe()));
    accept_loop(listener, dispatcher, shutdown.subscribe()).await;
    agents.begin_shutdown();
    if workflow_loop.await.is_err() {
        tracing::warn!("workflow driver stopped unexpectedly");
    }
    if dispatch_loop.await.is_err() {
        tracing::warn!("run dispatcher stopped unexpectedly");
    }
    if trash_task.await.is_err() {
        tracing::warn!(
            error_kind = "task",
            "agent trash cleanup stopped unexpectedly"
        );
    }
    if schedule_loop.await.is_err() {
        tracing::warn!(error_kind = "task", "scheduler stopped unexpectedly");
    }
    if maintenance.await.is_err() {
        tracing::warn!(
            error_kind = "task",
            "archive retention stopped unexpectedly"
        );
    }
    drop(schedules.exclude_runs().await);
    scripts.shutdown_all(STOP_GRACE).await;
    agents.shutdown_all(AGENT_SHUTDOWN_GRACE).await;
    // Retain the instance lock until the dedicated daemon finishes cleanup.
    let cleanup_result = cleanup.await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(task) = journal_task {
        let _ = task.await;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let generation_result = match &generation {
        Some(generation) => generation.finish(cleanup_result.is_ok()),
        None => Ok(()),
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let generation_result: io::Result<()> = Ok(());
    if let Err(error) = &generation_result {
        tracing::warn!(error_kind = ?error.kind(), "could not finish process generation cleanup");
    }

    match fs::remove_file(&paths.socket) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(%err, "could not remove the socket file"),
    }
    tracing::info!("daemon stopped");
    cleanup_result
        .and(generation_result)
        .map_err(DaemonError::from)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn maintain_generation(mut shutdown: watch::Receiver<bool>) {
    let mut ticks = interval(Duration::from_secs(1));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => break,
            _ = ticks.tick() => {
                if tokio::task::spawn_blocking(spawn_registry::maintain_generation).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn run_retention(
    agents: Arc<AgentManager>,
    days: Option<u32>,
    started_at: String,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut timer = interval(RETENTION_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut first_start = Some(started_at);
    loop {
        tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => return,
            _ = timer.tick() => {}
        }
        let agents = Arc::clone(&agents);
        let started_at = first_start.take();
        let result = tokio::task::spawn_blocking(move || {
            archive_maintenance_pass(&agents, days, started_at.as_deref(), SystemTime::now)
        })
        .await;
        if *shutdown.borrow() {
            return;
        }
        match result {
            Ok(Ok(true)) if days.is_none() => return,
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!(error_kind = err.kind(), "archive maintenance failed"),
            Err(_) => tracing::warn!(error_kind = "task", "archive maintenance failed"),
        }
    }
}

/// Return whether backfill completed. A clock-behind result retries both
/// operations on the next tick, including when retention is disabled.
fn archive_maintenance_pass(
    agents: &AgentManager,
    days: Option<u32>,
    started_at: Option<&str>,
    clock: impl FnOnce() -> SystemTime,
) -> Result<bool, AgentError> {
    let Some(now) = agents.archive_maintenance_time(started_at, clock)? else {
        return Ok(false);
    };
    if let Some(days) = days {
        let archived_before = rfc3339_before_at(now, Duration::from_secs(u64::from(days) * 86_400))
            .ok_or_else(|| AgentError::InvalidState {
                state: "clock_out_of_range".to_owned(),
            })?;
        let result = agents.purge(AgentPurgeParams {
            archived_before: Some(archived_before),
            ..AgentPurgeParams::default()
        })?;
        tracing::info!(
            purged = result.purged_total,
            skipped = result.skipped_total,
            "archive retention finished"
        );
    }
    Ok(true)
}

/// An adapter for every provider that was found.
fn adapters(providers: &[ProviderStatus]) -> HashMap<ProviderKind, Arc<dyn ProviderAdapter>> {
    providers
        .iter()
        .filter_map(|status| {
            let path = status.path.clone()?;
            let adapter: Arc<dyn ProviderAdapter> = match status.kind {
                ProviderKind::Claude => Arc::new(ClaudeAdapter::new(path)),
                ProviderKind::Codex => Arc::new(CodexAdapter::new(path)),
            };
            Some((status.kind, adapter))
        })
        .collect()
}

/// Remove a leftover socket file from a previous run. Anything that is not a
/// socket is left alone and reported. Safe only while holding the instance
/// lock, which proves no other daemon owns the file.
fn remove_stale_socket(path: &Path) -> Result<(), DaemonError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(path)?;
            Ok(())
        }
        Ok(_) => Err(DaemonError::SocketPathOccupied(path.to_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    // An error means every sender is gone; treat that as shutdown too.
    let _ = rx.wait_for(|stop| *stop).await;
}

async fn accept_loop(
    listener: UnixListener,
    dispatcher: Arc<DaemonDispatcher>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    let mut next_id = 0u64;
    loop {
        tokio::select! {
            () = wait_shutdown(&mut shutdown) => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _addr)) => {
                    next_id += 1;
                    let Some(peer) = capture_peer(&stream, next_id) else {
                        continue;
                    };
                    connections.spawn(serve_connection(
                        stream,
                        next_id,
                        peer,
                        Arc::clone(&dispatcher),
                        shutdown.clone(),
                    ));
                }
                Err(err) => {
                    tracing::warn!(%err, "accept failed");
                    sleep(Duration::from_millis(50)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    // Stop accepting, then give in-flight connections a bounded time to flush.
    drop(listener);
    let drain = async { while connections.join_next().await.is_some() {} };
    if timeout(FLUSH_TIMEOUT, drain).await.is_err() {
        tracing::warn!("connections did not finish in time; aborting them");
        connections.abort_all();
    }
}

fn capture_peer(stream: &UnixStream, id: u64) -> Option<Peer> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == euid => Some(Peer::capture(stream, cred.pid())),
        Ok(cred) => {
            tracing::warn!(conn = id, peer_uid = cred.uid(), "rejected a foreign UID");
            None
        }
        Err(err) => {
            tracing::warn!(conn = id, %err, "cannot read peer credentials; dropping");
            None
        }
    }
}

async fn serve_connection(
    stream: UnixStream,
    id: u64,
    peer: Peer,
    dispatcher: Arc<DaemonDispatcher>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Credentials and proof were captured at accept. A slow ancestry read in
    // this connection cannot stall accepts or race its own handshake.
    let context = peer.context().await;
    let (read_half, write_half) = stream.into_split();
    let (ctx, queue) = ConnCtx::new(id, OUTBOUND_CAPACITY, context);
    let writer = tokio::spawn(write_loop(write_half, queue));
    tracing::debug!(conn = id, "connection opened");
    session(read_half, &ctx, &dispatcher, &mut shutdown).await;
    ctx.subscriptions().clear();
    // Queued responses are flushed before the writer sees `Close`.
    let _ = ctx.out.send(Queued::Close).await;
    let _ = writer.await;
    tracing::debug!(conn = id, "connection closed");
}

async fn write_loop(mut socket: OwnedWriteHalf, mut queue: mpsc::Receiver<Queued>) {
    while let Some(item) = queue.recv().await {
        let Queued::Line(Outbound { mut line, written }) = item else {
            break;
        };
        line.push('\n');
        let result = socket.write_all(line.as_bytes()).await;
        if let Some(written) = written {
            let _ = written.send(());
        }
        if result.is_err() {
            break;
        }
    }
    let _ = socket.shutdown().await;
}

enum LineRead {
    Line,
    Eof,
    Oversized,
}

/// Read one `\n`-terminated line into `buf` (terminator excluded), never
/// buffering more than `max` bytes of it. A final line without a terminator is
/// delivered at EOF.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<LineRead> {
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(end) => {
                if buf.len() + end > max {
                    return Ok(LineRead::Oversized);
                }
                buf.extend_from_slice(&chunk[..end]);
                reader.consume(end + 1);
                return Ok(LineRead::Line);
            }
            None => {
                let len = chunk.len();
                if buf.len() + len > max {
                    return Ok(LineRead::Oversized);
                }
                buf.extend_from_slice(chunk);
                reader.consume(len);
            }
        }
    }
}

/// Decode one request line. The error carries the best-known id (0 if none).
fn parse_request(line: &[u8]) -> Result<Request, Response> {
    let value: Value = serde_json::from_slice(line)
        .map_err(|_| Response::err(0, RpcError::new(PARSE_ERROR, "malformed JSON")))?;
    let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
    let request: Request = serde_json::from_value(value)
        .map_err(|_| Response::err(id, RpcError::new(INVALID_REQUEST, "not a valid request")))?;
    if request.jsonrpc != JSONRPC_VERSION {
        return Err(Response::err(
            id,
            RpcError::new(
                INVALID_REQUEST,
                format!("jsonrpc must be \"{JSONRPC_VERSION}\""),
            ),
        ));
    }
    Ok(request)
}

fn invalid_request(id: u64, message: &str) -> Response {
    Response::err(id, RpcError::new(INVALID_REQUEST, message))
}

/// Validate the handshake. `Ok` is the response to send; `Err` is the refusal
/// after which the connection closes.
fn handshake(request: &Request) -> Result<Response, Response> {
    if request.method != HELLO {
        return Err(invalid_request(request.id, "first request must be hello"));
    }
    let Ok(hello) = serde_json::from_value::<HelloParams>(request.params.clone()) else {
        return Err(invalid_request(request.id, "invalid hello params"));
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(Response::err(
            request.id,
            RpcError::new(
                VERSION_MISMATCH,
                format!(
                    "protocol version {} is not supported; daemon speaks {PROTOCOL_VERSION}",
                    hello.protocol_version
                ),
            ),
        ));
    }
    Ok(Response::ok(
        request.id,
        json!({"protocol_version": PROTOCOL_VERSION, "daemon_pid": std::process::id()}),
    ))
}

async fn session(
    reader: OwnedReadHalf,
    ctx: &ConnCtx,
    dispatcher: &DaemonDispatcher,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut greeted = false;
    loop {
        line.clear();
        let read = tokio::select! {
            read = read_bounded_line(&mut reader, &mut line, MAX_MESSAGE_BYTES) => read,
            () = wait_shutdown(shutdown) => return,
        };
        match read {
            Ok(LineRead::Line) => {}
            Ok(LineRead::Eof) => return,
            Ok(LineRead::Oversized) => {
                tracing::warn!(conn = ctx.id(), "oversized message; closing");
                return;
            }
            Err(err) => {
                tracing::debug!(conn = ctx.id(), %err, "read failed");
                return;
            }
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }

        let parsed = parse_request(&line);
        if !greeted {
            let outcome = match &parsed {
                Ok(request) => handshake(request),
                Err(response) => Err(invalid_request(
                    response.id,
                    "first request must be a valid hello",
                )),
            };
            match outcome {
                Ok(response) => {
                    if !ctx.send_response(&response, false).await {
                        return;
                    }
                    greeted = true;
                }
                Err(response) => {
                    ctx.send_response(&response, false).await;
                    return;
                }
            }
            continue;
        }

        let request = match parsed {
            Ok(request) => request,
            Err(response) => {
                if !ctx.send_response(&response, false).await {
                    return;
                }
                continue;
            }
        };
        // A failed probe is read-only. Keep new submissions, the scheduler
        // and the Run dispatcher out until the success reply is flushed.
        let drain = request.method == DAEMON_DRAIN && ctx.context.permits(RpcMethod::DaemonDrain);
        let guards = if drain {
            let acquired = dispatcher
                .launches
                .try_write()
                .ok()
                .zip(dispatcher.schedules.try_exclude_runs())
                .zip(dispatcher.runs.try_exclude_dispatch());
            if acquired.is_none() {
                let busy = Response::ok(request.id, json!({"ready":false,"transition":true}));
                if !ctx.send_response(&busy, false).await {
                    return;
                }
                continue;
            }
            acquired
        } else {
            None
        };
        let response = match dispatcher.call(ctx, &request.method, request.params).await {
            // `null` cannot round-trip through `Response.result`.
            Ok(Value::Null) => Response::ok(request.id, json!({})),
            Ok(value) => Response::ok(request.id, value),
            Err(error) => Response::err(request.id, error),
        };
        let stop_after = response.error.is_none()
            && (request.method == DAEMON_SHUTDOWN
                || (drain && response.result.as_ref().is_some_and(|v| v["ready"] == true)));
        if !stop_after {
            drop(guards);
        }
        if !ctx.send_response(&response, stop_after).await {
            return;
        }
        // A `subscribe` just answered may start sending now.
        ctx.subscriptions().release();
        if stop_after {
            tracing::info!(conn = ctx.id(), "shutdown requested");
            dispatcher.request_shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_workflow_turn_does_not_delay_others() {
        let mut turns = WorkflowTurns::default();
        let (release, held) = oneshot::channel::<()>();
        turns.start("slow".into(), async {
            let _ = held.await;
        });
        for _ in 0..2 {
            let (done, finished) = oneshot::channel();
            turns.start("other".into(), async {
                let _ = done.send(());
            });
            timeout(Duration::from_secs(5), finished)
                .await
                .expect("the other workflow must advance")
                .expect("turn must run");
            while turns.running.len() > 1 {
                tokio::task::yield_now().await;
                assert!(turns.reap().is_empty());
            }
        }
        // The waiting turn is neither repeated nor forgotten.
        turns.start("slow".into(), async { panic!("overlapping turn") });
        assert_eq!(turns.tasks.len(), 1);
        release.send(()).expect("slow turn must still wait");
        timeout(Duration::from_secs(5), async {
            while !turns.running.is_empty() {
                tokio::task::yield_now().await;
                assert!(turns.reap().is_empty());
            }
        })
        .await
        .expect("slow turn must finish");
        assert!(turns.tasks.is_empty());
    }

    #[tokio::test]
    async fn panicked_workflow_turn_is_reported_and_can_restart() {
        let mut turns = WorkflowTurns::default();
        turns.start("broken".into(), async { panic!("synthetic") });
        let failed = timeout(Duration::from_secs(5), async {
            loop {
                let failed = turns.reap();
                if !failed.is_empty() {
                    return failed;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("panic must be reported");
        assert_eq!(failed, ["broken"]);
        let (done, finished) = oneshot::channel();
        turns.start("broken".into(), async {
            let _ = done.send(());
        });
        timeout(Duration::from_secs(5), finished)
            .await
            .expect("the workflow must be able to restart")
            .expect("turn must run");
    }

    #[test]
    fn retention_skips_entire_pass_when_clock_is_behind() {
        use dgc_protocol::ids::{AgentId, WorkspaceId};

        let dir = tempfile::tempdir().expect("root");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let agents = AgentManager::new(
            Arc::clone(&store),
            paths,
            DaemonConfig::default(),
            HashMap::new(),
        );
        let write_agent = |created_at, archived_at: Option<&str>| {
            let id = AgentId::generate();
            let agent = serde_json::from_value(json!({
                "id":id, "workspace_id":WorkspaceId::generate(), "title":"fixture",
                "provider":"codex", "state":"archived", "created_at":created_at,
                "archived_at":archived_at, "auto_approve":false, "labels":{},
            }))
            .expect("fixture");
            store.put_agent(&agent).expect("record");
            id
        };
        let old = write_agent("1980-01-01T00:00:00Z", Some("1980-01-02T00:00:00Z"));
        let legacy = write_agent("2000-01-01T00:00:00Z", None);
        let slow = std::time::UNIX_EPOCH + Duration::from_secs(631_152_000);
        assert!(
            !archive_maintenance_pass(&agents, Some(7), None, || slow).expect("check slow clock")
        );
        assert!(
            agents.get(&old).is_ok(),
            "retention must defer even for already dated records"
        );
        assert!(
            agents
                .get(&legacy)
                .expect("legacy retained")
                .archived_at
                .is_none()
        );

        let corrected = std::time::UNIX_EPOCH + Duration::from_secs(946_771_200);
        assert!(archive_maintenance_pass(&agents, Some(7), None, || corrected).expect("retry"));
        assert!(matches!(agents.get(&old), Err(AgentError::NotFound(_))));
        assert_eq!(
            agents
                .get(&legacy)
                .expect("legacy retained")
                .archived_at
                .as_deref(),
            Some("2000-01-02T00:00:00.000Z")
        );
    }

    #[test]
    fn notify_reports_false_when_the_queue_is_full() {
        let (ctx, mut rx) = ConnCtx::new(1, 2, ConnectionContext::User);
        let note = Notification::new("event", json!({}));
        assert!(ctx.notify(&note));
        assert!(ctx.notify(&note));
        assert!(!ctx.notify(&note), "third notification must not fit");
        // Draining makes room again.
        assert!(rx.try_recv().is_ok());
        assert!(ctx.notify(&note));
    }

    #[test]
    fn notify_reports_false_when_the_connection_is_gone() {
        let (ctx, rx) = ConnCtx::new(1, 2, ConnectionContext::User);
        drop(rx);
        assert!(!ctx.notify(&Notification::new("event", json!({}))));
    }

    #[tokio::test]
    async fn responses_wait_for_room_instead_of_dropping() {
        let (ctx, mut rx) = ConnCtx::new(1, 1, ConnectionContext::User);
        assert!(ctx.notify(&Notification::new("event", json!({}))));
        let sender = ctx.clone();
        let send = tokio::spawn(async move {
            sender
                .send_response(&Response::ok(7, json!({})), false)
                .await
        });
        sleep(Duration::from_millis(50)).await;
        assert!(
            !send.is_finished(),
            "response must wait while the queue is full"
        );
        assert!(rx.recv().await.is_some());
        assert!(send.await.expect("send task"));
        assert!(rx.recv().await.is_some(), "the response was queued");
    }

    #[test]
    fn clip_limits_chars_not_bytes() {
        let text = "あ".repeat(100);
        assert_eq!(clip_error_detail(&text).chars().count(), crate::ECHO_LIMIT);
    }

    #[tokio::test]
    async fn bounded_reader_rejects_long_lines_without_buffering_them() {
        let data = [b'a'; 100];
        let mut reader = BufReader::with_capacity(8, &data[..]);
        let mut buf = Vec::new();
        let res = read_bounded_line(&mut reader, &mut buf, 20)
            .await
            .expect("read");
        assert!(matches!(res, LineRead::Oversized));
        assert!(buf.len() <= 20 + 8);
    }

    #[tokio::test]
    async fn bounded_reader_splits_lines_and_delivers_unterminated_tail() {
        let mut reader = BufReader::with_capacity(4, &b"ab\ncde"[..]);
        let mut buf = Vec::new();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 10)
                .await
                .expect("read"),
            LineRead::Line
        ));
        assert_eq!(buf, b"ab");
        buf.clear();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 10)
                .await
                .expect("read"),
            LineRead::Line
        ));
        assert_eq!(buf, b"cde");
        buf.clear();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 10)
                .await
                .expect("read"),
            LineRead::Eof
        ));
    }
}
