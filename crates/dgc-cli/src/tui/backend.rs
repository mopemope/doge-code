//! Daemon I/O for the TUI.
//!
//! [`Backend::start`] spawns one task that owns two connections to the
//! daemon: an RPC connection that runs [`Effect`]s in order (answering with
//! `Snapshot`, `History` and `RpcDone`), and a subscription to every agent's
//! events (forwarded as `AgentEvent`, ending with `Lagged` when the daemon
//! drops it). When either connection fails it reports
//! `Connection(Disconnected)` once, retries every second and reports
//! `Connection(Connected)` when both are back; `update` reloads then.
//!
//! Every RPC call (and `subscribe`) is bounded by a timeout
//! ([`CALL_TIMEOUTS`]: 15 s for reads, 90 s for calls that change something,
//! which the daemon may spend on provider and git work): a daemon that stops
//! answering counts as a lost connection, and the request waiting on it
//! fails. A snapshot that cannot be loaded (an error answer or
//! a result that does not decode, e.g. a daemon of another version) also
//! counts as lost, so the status line shows why and the backend retries.
//!
//! Only the first connection may start the daemon: after a `daemon stop`
//! the TUI waits for someone to start it again instead of undoing the stop.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;

use std::path::PathBuf;
use std::time::Duration;

use dgc_client::{AutostartPolicy, Client, ClientError, list_agents};
use dgc_daemon::paths::DaemonPaths;
use dgc_protocol::event::AgentEvent;
use dgc_protocol::ids::AgentId;
use dgc_protocol::methods::{
    AGENT_ARCHIVE, AGENT_CREATE, AGENT_EVENTS, AGENT_HANDOFF, AGENT_INTERRUPT, AGENT_RESUME,
    AGENT_SEND, AgentEventsParams, AgentListParams, HANDOFF_CHANGED, MAX_EVENTS_LIMIT,
    NOTIFY_EVENT, NOTIFY_LAGGED, PERMISSION_RESPOND, PROJECT_LIST, SubscribeParams,
    WORKSPACE_ARCHIVE, WORKSPACE_CREATE, WorkspaceListParams,
};
use dgc_protocol::model::Project;
use dgc_protocol::rpc::{INVALID_STATE, NOT_FOUND, Notification};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::{AppEvent, ConnectionState, Effect, RequestTag};

/// Delay between reconnection attempts.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Events waiting for the UI; a full channel holds the subscription back
/// until the daemon reports it lagged.
const EVENT_CAPACITY: usize = 256;
/// Longest waits for the answer to one RPC call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallTimeouts {
    /// Reads: the lists of a snapshot, `agent.events`, `subscribe`.
    pub read: Duration,
    /// Calls that change something ([`is_mutating`]); the daemon's own
    /// limits on provider calls (30 s) and git (30 s) are longer than a
    /// read's, and a call given up on may still take effect.
    pub mutating: Duration,
}

pub const CALL_TIMEOUTS: CallTimeouts = CallTimeouts {
    read: Duration::from_secs(15),
    mutating: Duration::from_secs(90),
};

impl CallTimeouts {
    /// The limit for `method`.
    pub fn of(&self, method: &str) -> Duration {
        if is_mutating(method)
            || matches!(
                method,
                dgc_protocol::methods::REVIEW_DIFF | dgc_protocol::methods::REVIEW_STATUS
            )
        {
            self.mutating
        } else {
            self.read
        }
    }
}

/// Whether `method` changes something (and gets the longer limit).
pub fn is_mutating(method: &str) -> bool {
    matches!(
        method,
        AGENT_SEND
            | dgc_protocol::methods::PROJECT_ADD
            | AGENT_CREATE
            | AGENT_HANDOFF
            | AGENT_INTERRUPT
            | AGENT_RESUME
            | AGENT_ARCHIVE
            | dgc_protocol::methods::WORKFLOW
            | dgc_protocol::methods::RUN_START
            | dgc_protocol::methods::REVIEW_SEND
            | dgc_protocol::methods::REVIEW_VERIFY
            | dgc_protocol::methods::REVIEW_REQUEST
            | dgc_protocol::methods::RUN_STOP
            | dgc_protocol::methods::RUN_RETRY
            | PERMISSION_RESPOND
            | WORKSPACE_CREATE
            | WORKSPACE_ARCHIVE
    )
}

/// Answer to requests made while nothing is connected.
const NOT_CONNECTED: &str = "not connected to the daemon";

pub struct Backend {
    paths: DaemonPaths,
    exe: PathBuf,
    effects: mpsc::UnboundedReceiver<Effect>,
    queued_effects: VecDeque<Effect>,
    events: mpsc::Sender<AppEvent>,
    /// The next connection attempt may start the daemon (the first only).
    may_spawn: bool,
    autostart: AutostartPolicy,
    timeouts: CallTimeouts,
}

/// A failed RPC call.
enum CallError {
    Client(ClientError),
    /// No answer within the call timeout.
    Timeout(Duration),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(err) => write!(f, "{err}"),
            Self::Timeout(limit) => write!(
                f,
                "the daemon did not answer within {} s",
                limit.as_secs_f64()
            ),
        }
    }
}

impl From<ClientError> for CallError {
    fn from(err: ClientError) -> Self {
        Self::Client(err)
    }
}

impl From<serde_json::Error> for CallError {
    fn from(err: serde_json::Error) -> Self {
        Self::Client(ClientError::Json(err))
    }
}

/// Why the backend stops serving a connection.
enum Stop {
    /// The UI dropped its end: the backend ends.
    UiGone,
    /// The connection failed; the text is the cause.
    Lost(String),
}

/// How a subscription task ended.
enum SubscriptionEnd {
    /// The daemon dropped it after `lagged`; a `Resubscribe` replaces it.
    Lagged,
    Closed,
    UiGone,
}

/// Both connections to one daemon.
struct Connection {
    attention: Option<JoinHandle<()>>,
    inspection: Option<JoinHandle<()>>,
    rpc: Client,
    /// `None` after a lag, until `Resubscribe`.
    subscription: Option<JoinHandle<SubscriptionEnd>>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Dropping the task's receiver also closes its connection.
        if let Some(task) = self.inspection.take() {
            task.abort();
        }
        if let Some(task) = self.attention.take() {
            task.abort();
        }
        if let Some(task) = self.subscription.take() {
            task.abort();
        }
    }
}

impl Backend {
    /// Start talking to the daemon at `paths` (starting it with
    /// `exe daemon run` if nothing answers the first time). Effects go in,
    /// events come out; the backend ends when the effect sender is dropped.
    /// Must be called within a tokio runtime.
    pub fn start(
        paths: DaemonPaths,
        exe: PathBuf,
    ) -> (mpsc::UnboundedSender<Effect>, mpsc::Receiver<AppEvent>) {
        Self::start_with_policy(paths, exe, AutostartPolicy::from_environment())
    }

    /// [`Backend::start`] with an explicit daemon launch policy.
    pub fn start_with_policy(
        paths: DaemonPaths,
        exe: PathBuf,
        autostart: AutostartPolicy,
    ) -> (mpsc::UnboundedSender<Effect>, mpsc::Receiver<AppEvent>) {
        Self::start_with_timeouts(paths, exe, CALL_TIMEOUTS, autostart)
    }

    /// Start with explicit RPC limits and a daemon launch policy.
    pub fn start_with_timeouts(
        paths: DaemonPaths,
        exe: PathBuf,
        timeouts: CallTimeouts,
        autostart: AutostartPolicy,
    ) -> (mpsc::UnboundedSender<Effect>, mpsc::Receiver<AppEvent>) {
        let (effects_tx, effects) = mpsc::unbounded_channel();
        let (events, events_rx) = mpsc::channel(EVENT_CAPACITY);
        let backend = Self {
            paths,
            exe,
            effects,
            queued_effects: VecDeque::new(),
            events,
            may_spawn: !crate::endpoint::remote(),
            autostart,
            timeouts,
        };
        tokio::spawn(backend.run());
        (effects_tx, events_rx)
    }

    async fn run(mut self) {
        let mut reported = false;
        loop {
            let Ok(mut connection) = self.connect(reported).await else {
                return;
            };
            if self.emit(connected()).await.is_err() {
                return;
            }
            let cause = match self.serve(&mut connection).await {
                Stop::UiGone => return,
                Stop::Lost(cause) => cause,
            };
            drop(connection);
            if self.emit(disconnected(&cause)).await.is_err() {
                return;
            }
            reported = true;
            // A daemon that accepts connections but fails right after must
            // not be retried as fast as round trips allow.
            if self.wait_disconnected(RETRY_INTERVAL).await.is_err() {
                return;
            }
        }
    }

    /// Connect both connections, retrying every second. The first failure
    /// is reported unless the loss already was.
    async fn connect(&mut self, mut reported: bool) -> Result<Connection, Stop> {
        loop {
            match self.try_connect().await {
                Ok(connection) => return Ok(connection),
                Err(err) if !reported => {
                    self.emit(disconnected(&err.to_string())).await?;
                    reported = true;
                }
                Err(_) => {}
            }
            self.wait_disconnected(RETRY_INTERVAL).await?;
        }
    }

    async fn try_connect(&mut self) -> Result<Connection, CallError> {
        let rpc = if std::mem::take(&mut self.may_spawn) {
            Client::connect_or_spawn_with_policy(&self.paths, &self.exe, self.autostart).await?
        } else {
            Client::connect(&self.paths).await?
        };
        // Subscribed before `Connected`, so the snapshot `update` asks for
        // then misses nothing.
        let subscription = Some(self.subscribe().await?);
        Ok(Connection {
            rpc,
            subscription,
            attention: None,
            inspection: None,
        })
    }

    /// A new connection subscribed to every agent, forwarded by a task.
    async fn subscribe(&self) -> Result<JoinHandle<SubscriptionEnd>, CallError> {
        let client = Client::connect(&self.paths).await?;
        let notifications = self
            .bounded(
                self.timeouts.read,
                client.subscribe(SubscribeParams::default()),
            )
            .await?;
        Ok(tokio::spawn(forward(notifications, self.events.clone())))
    }

    /// `call`, failed with [`CallError::Timeout`] when the daemon takes
    /// longer than `limit`.
    async fn bounded<T>(
        &self,
        limit: Duration,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, CallError> {
        match timeout(limit, call).await {
            Ok(result) => Ok(result?),
            Err(_) => Err(CallError::Timeout(limit)),
        }
    }

    /// Wait `duration` without a connection, failing requests at once.
    async fn wait_disconnected(&mut self, duration: Duration) -> Result<(), Stop> {
        let deadline = sleep(duration);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return Ok(()),
                effect = next_effect(&mut self.effects, &mut self.queued_effects) => match effect {
                    Some(effect) => self.reject(effect).await?,
                    None => return Err(Stop::UiGone),
                },
            }
        }
    }

    async fn reject(&self, effect: Effect) -> Result<(), Stop> {
        match effect {
            Effect::SaveWorkflow(token, ..) | Effect::PrepareWorkflow(token, _) => {
                self.emit(AppEvent::RpcDone {
                    request: RequestTag::Conflict { token },
                    result: Err(NOT_CONNECTED.into()),
                })
                .await
            }
            Effect::ReadFiles(token, ..) => {
                self.emit(AppEvent::Files(token, Err(NOT_CONNECTED.into())))
                    .await
            }
            Effect::LoadAttention(token) => {
                self.emit(AppEvent::Attention(token, Err(NOT_CONNECTED.into())))
                    .await
            }
            Effect::Call { request, .. } => {
                self.emit(AppEvent::RpcDone {
                    request,
                    result: Err(NOT_CONNECTED.to_owned()),
                })
                .await
            }
            Effect::LoadHistory {
                agent_id,
                generation,
                ..
            } => {
                self.history_failed(agent_id, generation, NOT_CONNECTED.to_owned())
                    .await
            }
            // `Connected` reloads, and a connection comes subscribed.
            Effect::LoadSnapshot | Effect::Resubscribe | Effect::Quit => Ok(()),
        }
    }

    /// Run effects until the UI goes away or a connection fails.
    async fn serve(&mut self, connection: &mut Connection) -> Stop {
        loop {
            let result = tokio::select! {
                effect = next_effect(&mut self.effects, &mut self.queued_effects) => match effect {
                    Some(effect) => self.execute(connection, effect).await,
                    None => Err(Stop::UiGone),
                },
                end = subscription_end(&mut connection.subscription) => match end {
                    SubscriptionEnd::Lagged => Ok(()),
                    SubscriptionEnd::Closed => {
                        Err(Stop::Lost("the daemon closed the connection".to_owned()))
                    }
                    SubscriptionEnd::UiGone => Err(Stop::UiGone),
                },
            };
            if let Err(stop) = result {
                return stop;
            }
        }
    }

    async fn execute(&self, connection: &mut Connection, effect: Effect) -> Result<(), Stop> {
        match effect {
            Effect::Call {
                request: request @ RequestTag::Conflict { .. },
                method,
                params,
            } if method == dgc_protocol::methods::WORKFLOW
                && matches!(params["action"].as_str(), Some("list" | "inspect")) =>
            {
                // A merge rehearsal must not block the permission channel.
                if let Some(task) = connection.inspection.take() {
                    task.abort();
                }
                let paths = self.paths.clone();
                let events = self.events.clone();
                let limit = self.timeouts.mutating;
                connection.inspection = Some(tokio::spawn(async move {
                    let result = timeout(limit, async {
                        let mut client =
                            Client::connect(&paths).await.map_err(|e| e.to_string())?;
                        client
                            .call(method, &params)
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|_| Err("Inspection timed out".into()));
                    let _ = events.send(AppEvent::RpcDone { request, result }).await;
                }));
                Ok(())
            }
            Effect::SaveWorkflow(token, path, text) => {
                let events = self.events.clone();
                tokio::spawn(async move {
                    let result =
                        tokio::task::spawn_blocking(move || super::workflows::save(&path, &text))
                            .await
                            .unwrap_or(Err("Workflow writer unavailable"))
                            .map(|()| Value::Null)
                            .map_err(str::to_owned);
                    let _ = events
                        .send(AppEvent::RpcDone {
                            request: RequestTag::Conflict { token },
                            result,
                        })
                        .await;
                });
                Ok(())
            }
            Effect::PrepareWorkflow(token, source) => {
                let paths = self.paths.clone();
                let events = self.events.clone();
                tokio::spawn(async move {
                    let result = timeout(Duration::from_secs(10), async {
                        let mut client = Client::connect(&paths)
                            .await
                            .map_err(|_| "Cannot connect")?;
                        let profiles = client
                            .call(dgc_protocol::methods::PROFILE_LIST, &json!({}))
                            .await
                            .map_err(|_| "Cannot read profiles")?;
                        tokio::task::spawn_blocking(move || source.prepare(&profiles))
                            .await
                            .map_err(|_| "Cannot load workflow")?
                    })
                    .await
                    .unwrap_or(Err("Workflow load timed out"))
                    .map_err(str::to_owned);
                    let _ = events
                        .send(AppEvent::RpcDone {
                            request: RequestTag::Conflict { token },
                            result,
                        })
                        .await;
                });
                Ok(())
            }
            Effect::ReadFiles(token, root, read) => {
                let events = self.events.clone();
                tokio::spawn(async move {
                    let result = timeout(Duration::from_secs(5), super::files::load(root, read))
                        .await
                        .unwrap_or(Err("File read timed out"))
                        .map_err(str::to_owned);
                    let _ = events.send(AppEvent::Files(token, result)).await;
                });
                Ok(())
            }
            Effect::LoadAttention(token) => {
                // A history scan must never delay a permission reply.
                if let Some(task) = connection.attention.take() {
                    task.abort();
                }
                let paths = self.paths.clone();
                let events = self.events.clone();
                let limit = self.timeouts.read;
                connection.attention = Some(tokio::spawn(async move {
                    let result = timeout(limit, async {
                        let mut client = Client::connect(&paths)
                            .await
                            .map_err(|_| "Cannot connect")?;
                        crate::attention::collect(&mut client, true, false)
                            .await
                            .map(|report| report.items)
                            .map_err(|_| "Cannot read attention")
                    })
                    .await
                    .unwrap_or(Err("Attention timed out"))
                    .map_err(str::to_owned);
                    let _ = events.send(AppEvent::Attention(token, result)).await;
                }));
                Ok(())
            }
            // Without a snapshot the tree would be empty without a word.
            Effect::LoadSnapshot => match self.snapshot(&mut connection.rpc).await {
                Ok(snapshot) => self.emit(snapshot).await,
                Err(err) => Err(Stop::Lost(format!("cannot load the snapshot: {err}"))),
            },
            Effect::LoadHistory {
                agent_id,
                since_seq,
                tail,
                generation,
            } => {
                let params = AgentEventsParams {
                    agent_id: agent_id.clone(),
                    since_seq,
                    limit: MAX_EVENTS_LIMIT,
                    tail,
                };
                match self.events_page(&mut connection.rpc, &params).await {
                    // A tail is one page. Forward pages continue until empty.
                    Ok(events) => {
                        self.emit(AppEvent::History {
                            agent_id,
                            done: tail.is_some() || events.is_empty(),
                            events,
                            generation,
                        })
                        .await
                    }
                    Err(err) => {
                        self.history_failed(agent_id, generation, err.to_string())
                            .await?;
                        lost(err).map_or(Ok(()), Err)
                    }
                }
            }
            Effect::Call {
                request,
                method,
                params,
            } => match self
                .bounded(
                    self.timeouts.of(method),
                    connection.rpc.call::<_, Value>(method, &params),
                )
                .await
            {
                Ok(value) => {
                    self.emit(AppEvent::RpcDone {
                        request,
                        result: Ok(value),
                    })
                    .await
                }
                Err(err) => {
                    let event = match (&request, &err) {
                        (
                            RequestTag::Handoff {
                                generation,
                                preview: false,
                            },
                            CallError::Client(ClientError::Rpc(error)),
                        ) if error.code == INVALID_STATE && error.message == HANDOFF_CHANGED => {
                            AppEvent::HandoffChanged {
                                generation: *generation,
                            }
                        }
                        (
                            RequestTag::Respond { permission_id }
                            | RequestTag::PermissionDetail { permission_id },
                            CallError::Client(ClientError::Rpc(error)),
                        ) if error.code == NOT_FOUND => AppEvent::PermissionUnavailable {
                            id: permission_id.clone(),
                        },
                        _ => AppEvent::RpcDone {
                            request,
                            result: Err(err.to_string()),
                        },
                    };
                    self.emit(event).await?;
                    lost(err).map_or(Ok(()), Err)
                }
            },
            Effect::Resubscribe => {
                if let Some(task) = connection.subscription.take() {
                    task.abort();
                }
                let task = self
                    .subscribe()
                    .await
                    .map_err(|err| Stop::Lost(err.to_string()))?;
                connection.subscription = Some(task);
                Ok(())
            }
            Effect::Quit => Ok(()),
        }
    }

    /// A history load that cannot finish: the empty last page (so the
    /// stream stops loading) and the error.
    async fn history_failed(
        &self,
        agent_id: AgentId,
        generation: u64,
        message: String,
    ) -> Result<(), Stop> {
        self.emit(AppEvent::History {
            agent_id: agent_id.clone(),
            events: Vec::new(),
            done: true,
            generation,
        })
        .await?;
        self.emit(AppEvent::RpcDone {
            request: RequestTag::LoadHistory { agent_id },
            result: Err(message),
        })
        .await
    }

    async fn emit(&self, event: AppEvent) -> Result<(), Stop> {
        self.events.send(event).await.map_err(|_| Stop::UiGone)
    }
}

/// Coalesce snapshots waiting in the channel, retaining the order of all
/// other effects. A refresh queued during execution is eligible to run next.
async fn next_effect(
    effects: &mut mpsc::UnboundedReceiver<Effect>,
    queued: &mut VecDeque<Effect>,
) -> Option<Effect> {
    if let Some(effect) = queued.pop_front() {
        return Some(effect);
    }
    let effect = effects.recv().await?;
    if effect == Effect::LoadSnapshot {
        for _ in 0..effects.len() {
            let Ok(effect) = effects.try_recv() else {
                break;
            };
            if effect != Effect::LoadSnapshot {
                queued.push_back(effect);
            }
        }
    }
    Some(effect)
}

fn connected() -> AppEvent {
    AppEvent::Connection(ConnectionState::Connected)
}

fn disconnected(cause: &str) -> AppEvent {
    AppEvent::Connection(ConnectionState::Disconnected {
        reason: format!("{cause} — retrying every second (`dgc daemon start` starts it)"),
    })
}

/// `Some` when `err` means the connection is unusable; an error answer
/// or an undecodable result leaves it working. A timeout does not: a late
/// answer would be taken for the next request's.
fn lost(err: CallError) -> Option<Stop> {
    match err {
        CallError::Client(ClientError::Rpc(_) | ClientError::Json(_)) => None,
        err => Some(Stop::Lost(err.to_string())),
    }
}

/// Resolves when the subscription task ends (never while there is none).
/// Cancel-safe: the task stays in `slot` until it has ended.
async fn subscription_end(slot: &mut Option<JoinHandle<SubscriptionEnd>>) -> SubscriptionEnd {
    let Some(task) = slot else {
        return std::future::pending().await;
    };
    let end = task.await.unwrap_or(SubscriptionEnd::Closed);
    *slot = None;
    end
}

/// Forward a subscription's notifications as events. An event that does not
/// decode is treated like a lag: the UI resubscribes and reloads.
async fn forward(
    mut notifications: mpsc::Receiver<Notification>,
    events: mpsc::Sender<AppEvent>,
) -> SubscriptionEnd {
    while let Some(notification) = notifications.recv().await {
        let event = match notification.method.as_str() {
            NOTIFY_EVENT => match serde_json::from_value::<AgentEvent>(notification.params) {
                Ok(event) => AppEvent::AgentEvent(event),
                Err(_) => AppEvent::Lagged,
            },
            NOTIFY_LAGGED => AppEvent::Lagged,
            _ => continue,
        };
        let lagged = event == AppEvent::Lagged;
        if events.send(event).await.is_err() {
            return SubscriptionEnd::UiGone;
        }
        if lagged {
            return SubscriptionEnd::Lagged;
        }
    }
    SubscriptionEnd::Closed
}

impl Backend {
    /// Everything the tree shows, from four list calls.
    async fn snapshot(&self, client: &mut Client) -> Result<AppEvent, CallError> {
        let limit = self.timeouts.read;
        let mut projects: Value = self
            .bounded(limit, client.call(PROJECT_LIST, &json!({})))
            .await?;
        let workspaces = self
            .bounded(
                limit,
                dgc_client::list_workspaces(client, WorkspaceListParams::default()),
            )
            .await?;
        let agents = self
            .bounded(limit, list_agents(client, AgentListParams::default()))
            .await?;
        let permissions = self
            .bounded(limit, dgc_client::list_permissions(client, None))
            .await?;
        let projects: Vec<Project> = serde_json::from_value(projects["projects"].take())?;
        Ok(AppEvent::Snapshot {
            projects,
            workspaces,
            agents,
            permissions,
        })
    }

    async fn events_page(
        &self,
        client: &mut Client,
        params: &AgentEventsParams,
    ) -> Result<Vec<AgentEvent>, CallError> {
        let mut result: Value = self
            .bounded(self.timeouts.read, client.call(AGENT_EVENTS, params))
            .await?;
        Ok(serde_json::from_value(result["events"].take())?)
    }
}
