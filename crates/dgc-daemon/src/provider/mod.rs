//! Provider adapter abstraction: how the agent manager drives one provider CLI
//! (Claude Code, Codex) without knowing its wire format.
//!
//! An adapter starts sessions; a session accepts user input and control
//! requests and reports normalized [`ProviderEvent`]s on its channel. The
//! traits return [`BoxFut`] instead of using `async fn` so they stay
//! dyn-compatible without `async-trait`.
//!
//! Contract for implementations:
//! - Error messages (`ProviderError`) must not contain prompt or agent output
//!   text; they are stored in `Agent::last_error` and may be logged.
//! - `ProviderEvent::Exited` is emitted once when the provider process ends
//!   for any reason other than [`ProviderSession::shutdown`]; the manager then
//!   marks the agent failed. Closing the event channel without it counts as an
//!   unexpected exit.
//! - `TurnCompleted` reports the active turn's explicit outcome. Ignore stale
//!   provider IDs. Missing or unrecognized outcomes are unknown.
//! - After [`ProviderSession::interrupt`] returns `Ok`, the adapter must not emit
//!   `TurnCompleted` or `PermissionRequested` for the interrupted turn: the
//!   manager is about to mark the agent idle or start another turn. It first
//!   takes the snapshot from [`ProviderSession::drain_interrupt_events`].
//!   The manager records the interruption with the matching completion's
//!   usage and discards buffered `PermissionRequested`. An unknown result
//!   for the active turn stops the session for review before replacement.
//!   An idle-skip
//!   interrupt can invalidate an applied completion that the reader has yet
//!   to publish. Permission requests
//!   outstanding at interrupt are treated as cancelled; the adapter answers
//!   them to the provider if its protocol needs that.
//!   On `AmbiguousTurn` the manager stops the session for review.
//!   On other errors the turn continues and later events, including its completion
//!   and new permission requests, are delivered normally.
//! - `start` and every session method must complete in bounded time. The
//!   manager enforces bounds (`agent::ProviderTimeouts`): a call that exceeds
//!   its bound fails the agent and the session is shut down.

pub mod claude;
pub mod codex;
pub mod resolve;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use dgc_protocol::event::{EventKind, TurnOutcome};
use dgc_protocol::ids::AgentId;
use dgc_protocol::model::{
    Decision, PermissionKind, PermissionQuestion, ProviderKind, QuestionAnswer,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Explicit mode for launches that must not inherit provider defaults.
pub(crate) fn non_auto_default_mode(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Claude => "manual",
        ProviderKind::Codex => "workspace-write",
    }
}

/// Validate a provider mode and classify auto-approval without a running CLI.
pub fn validate_mode(kind: ProviderKind, mode: Option<&str>) -> Result<bool, String> {
    match kind {
        ProviderKind::Claude => claude::validate_mode(mode),
        ProviderKind::Codex => codex::validate_mode(mode),
    }
}

/// Boxed `Send` future returned by the provider traits.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a session is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpec {
    pub effort: Option<String>,
    pub agent_id: AgentId,
    /// Working directory (the workspace path).
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub mode: Option<String>,
    /// Provider session (Claude session id / Codex thread id) to continue.
    pub resume_session_id: Option<String>,
    pub mcp: Option<McpLaunch>,
}

/// Local stdio command used to attach the dgc MCP server to a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpLaunch {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// A user's response to one pending permission request.
#[derive(Clone, PartialEq, Eq)]
pub struct PermissionResponse {
    pub decision: Decision,
    pub answers: Option<Vec<QuestionAnswer>>,
    pub message: Option<String>,
}

impl From<Decision> for PermissionResponse {
    fn from(decision: Decision) -> Self {
        Self {
            decision,
            answers: None,
            message: None,
        }
    }
}

/// Structured fields with a provider-specific source.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionDetails {
    pub session_scope: bool,
    pub questions: Option<Vec<PermissionQuestion>>,
    pub body: Option<String>,
    pub body_truncated: bool,
    pub plan_file_path: Option<String>,
}

impl McpLaunch {
    fn command_str(&self) -> Result<&str, ProviderError> {
        self.command
            .to_str()
            .ok_or_else(|| ProviderError::Spawn("dgc MCP executable path is not UTF-8".to_owned()))
    }
}

/// Normalized output of a provider session.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    /// The provider assigned (or confirmed) its session id.
    SessionStarted { session_id: String },
    /// A normalized event recorded as-is in the agent's log.
    Event(EventKind),
    /// The provider asks the user to approve an action.
    PermissionRequested {
        provider_request_id: String,
        kind: PermissionKind,
        summary: String,
        raw: Value,
        details: PermissionDetails,
    },
    /// The provider withdrew a single outstanding permission.
    PermissionCancelled { provider_request_id: String },
    /// Conflicting provider events prevent reliable turn attribution.
    /// Stop even if there is no active turn to complete.
    AmbiguousTurn,
    /// The current turn ended.
    TurnCompleted {
        turn_id: Option<dgc_protocol::ids::TurnId>,
        usage: Option<Value>,
        outcome: TurnOutcome,
    },
    /// The provider process ended unexpectedly.
    Exited { success: bool, stderr_tail: String },
}

fn rate_limited_event(
    provider: ProviderKind,
    reason: &str,
    resets_at: Option<i64>,
) -> ProviderEvent {
    let reason: String = reason
        .chars()
        .take(48)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut detail = json!({"provider": provider, "reason": reason});
    if let Some(resets_at) = resets_at {
        detail["resets_at"] = json!(resets_at);
    }
    ProviderEvent::Event(EventKind::RateLimited { detail })
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("failed to start provider: {0}")]
    Spawn(String),
    #[error("provider I/O failed: {0}")]
    Io(String),
    #[error("provider protocol error: {0}")]
    Protocol(String),
    #[error("turn outcome unknown; review required before resuming")]
    AmbiguousTurn,
    #[error("permission request is no longer pending")]
    PermissionNotFound,
    #[error("provider session has exited")]
    Exited,
    /// The session had already exited when send_turn checked, before any write.
    #[error("provider exited before sending the turn")]
    ExitedBeforeSend,
    /// The named call did not complete within its bound.
    #[error("provider {0} timed out")]
    TimedOut(&'static str),
}

pub trait ProviderAdapter: Send + Sync {
    fn kind(&self) -> ProviderKind;

    /// Check `mode`; `Ok(true)` when it lets the provider act without asking.
    fn validate_mode(&self, mode: Option<&str>) -> Result<bool, String>;

    /// Start a new session, or resume `spec.resume_session_id`. Must not hang:
    /// a provider that cannot start returns an error in bounded time.
    fn start(&self, spec: AgentSpec)
    -> BoxFut<'_, Result<Box<dyn ProviderSession>, ProviderError>>;
}

pub trait ProviderSession: Send {
    /// Start a new turn with `text` (the agent is idle).
    fn send_user<'a>(&'a mut self, text: &'a str) -> BoxFut<'a, Result<(), ProviderError>> {
        self.send_turn(None, text)
    }

    /// Echo the local identity on completion. Actor calls always supply an ID.
    /// On this call only, `Protocol` means an explicit rejection and
    /// `AmbiguousTurn` or `ExitedBeforeSend` blocks the input before writing.
    /// The actor can restore those queued inputs. Use a transport error
    /// (including `Exited`) for a lost reply.
    fn send_turn<'a>(
        &'a mut self,
        turn_id: Option<dgc_protocol::ids::TurnId>,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), ProviderError>>;

    /// Add `text` to the running turn. `Ok(false)` when the provider cannot
    /// steer; nothing was sent then.
    fn steer<'a>(&'a mut self, text: &'a str) -> BoxFut<'a, Result<bool, ProviderError>>;

    /// Stop the running turn (see the module contract).
    fn interrupt(&mut self) -> BoxFut<'_, Result<(), ProviderError>>;

    /// Take the buffered events in order immediately after a successful
    /// interrupt. Adapters that settle interrupted output in a reader backlog
    /// must include that backlog in the snapshot and prevent later output
    /// from the interrupted turn from being recorded in the next turn.
    /// Session wrappers must forward this method to the wrapped session.
    /// The default only takes a snapshot of the event channel.
    fn drain_interrupt_events(&mut self) -> Vec<ProviderEvent> {
        drain_ready_events(self.events())
    }

    /// Whether a buffered permission request still needs a response. Adapters
    /// may override this when their reader can queue events for requests that
    /// are cleared before the actor sees them.
    fn permission_is_pending(&self, _provider_request_id: &str) -> bool {
        true
    }

    fn respond_permission<'a>(
        &'a mut self,
        provider_request_id: &'a str,
        response: PermissionResponse,
    ) -> BoxFut<'a, Result<(), ProviderError>>;

    /// The session's event stream.
    fn events(&mut self) -> &mut mpsc::Receiver<ProviderEvent>;

    /// End the session and its process; no `Exited` event is expected after.
    fn shutdown(&mut self) -> BoxFut<'_, Result<(), ProviderError>>;
}

fn drain_ready_events(events: &mut mpsc::Receiver<ProviderEvent>) -> Vec<ProviderEvent> {
    (0..events.len())
        .map_while(|_| events.try_recv().ok())
        .collect()
}
