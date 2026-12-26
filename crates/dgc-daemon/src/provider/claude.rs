//! ClaudeAdapter: drives Claude Code (`claude -p`) over stream-json stdio.
//!
//! The wire format is the one recorded from Claude Code 2.1.334, with the
//! plan-mode notes recorded from 2.1.346 (`tests/fixtures/README.md`,
//! "Wire notes: Claude Code"). One process serves
//! one session for many turns; stdin closes it.
//!
//! - Launch: `-p --input-format stream-json --output-format stream-json
//!   --verbose --permission-prompt-tool stdio` plus `--permission-mode`
//!   (defaults to `manual`), and `--model` and `--resume` when set.
//!   `--permission-prompt-tool stdio` is hidden from `--help` but required.
//!   Without it, actions needing approval are denied without asking.
//! - `start` spawns the CLI and performs the `initialize` control request,
//!   bounded by [`CONTROL_TIMEOUT`]. If the CLI exits meanwhile, the error
//!   carries its stderr tail.
//! - Event mapping (CLI → [`ProviderEvent`]):
//!   - `system/init` (sent at the start of every turn) → `SessionStarted`.
//!   - `assistant`: each `text` block → `AssistantText { final_: true }` (split
//!     into 256 KiB chunks, all but the last `final_: false`), each
//!     `tool_use` block → [`EventKind::tool_call`]; `thinking` is ignored.
//!   - `user` `tool_result` blocks → [`EventKind::tool_result`]; plain text
//!     user blocks (e.g. the interrupt marker) are ignored.
//!   - `result` → `TurnCompleted` with its outcome and usage. A successful
//!     turn has `subtype: "success"` and no `is_error: true`. When `is_error`
//!     is true, an `Error` event with the bounded provider message comes first.
//!   - `control_request` `can_use_tool` → `PermissionRequested` (`Bash` →
//!     Command, `Edit|Write|MultiEdit|NotebookEdit` → FileChange, others →
//!     Tool); other control requests are answered with an error response.
//!   - `rate_limit_event` with `rejected` or an unknown status when overage is
//!     neither available nor in use, or HTTP 429 in an `assistant` or `result`
//!     row, → `RateLimited` once per turn.
//!   - An oversized stdout line → `Error` and the session continues.
//!   - Anything else (hook and thinking-token `system` lines, unknown types)
//!     is ignored with a debug log of its type.
//! - Decisions: Allow → `allow` with `updatedInput` = the
//!   original tool input (no session-wide rule is sent); Deny → `deny` with a
//!   fixed message.
//! - Interrupt: with no turn in flight (its `result` already arrived) nothing
//!   is sent. Otherwise outstanding permission requests are answered `deny`,
//!   then the `interrupt` control request is sent and its response awaited.
//!   A successful response gives the reader up to one second to reach
//!   the interrupted turn's `result`, within the same overall deadline.
//!   Each user message carries a fresh UUID. A matching `still_queued`
//!   entry identifies a prompt that may still start. An empty list is
//!   consistent with the CLI cancelling a queued prompt or already having
//!   taken it and still emitting its init and aborted result. The wait
//!   covers both cases.
//!   Both successful paths invalidate the turn's
//!   unpublished `TurnCompleted` and `PermissionRequested` events. The
//!   actor records any completion already in the channel without changing
//!   state. An applied but unpublished completion, including its usage,
//!   can be discarded by the idle check.
//!   The actor takes the channel and reader backlog together, in wire order.
//!   While the old turn remains tracked, its `result` is swallowed and
//!   its permission requests are answered `deny`. After the deadline,
//!   remaining content is dropped until the result or an inferred boundary.
//!   If an unstarted input has neither a matching queue receipt nor a
//!   result at the deadline, stop the session before sending a replacement.
//!   A second interrupt gets its own wait.
//!   Content from the previous expired window stays suppressed until its
//!   result or until an init is treated as the replacement's start.
//! - The session owns the process group: dropping it (e.g. a manager timeout
//!   cancelling a call) kills the group. `shutdown` closes stdin, waits briefly
//!   and then terminates. Stdout EOF (read errors surface as EOF too) plus the
//!   exit status yields one `Exited`, unless `shutdown` caused it.
//! - Logs carry message types and ids only, never prompt or output text.
//!
//! The reader applies stdout lines in order and forwards events in FIFO order.
//! Normally the backlog applies backpressure to stdout. During initialization
//! or interrupt, including permission denials and the result wait, the reader
//! keeps reading even when the actor is busy. Crossing the backlog cap while
//! awaiting a control response terminates the session, forwards the buffered
//! events, then reports the exit. Crossing it while awaiting a result ends
//! the result wait and drops excess content.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use dgc_protocol::event::{EventKind, TurnOutcome};
use dgc_protocol::model::{
    Decision, PermissionKind, PermissionQuestion, ProviderKind, QuestionAnswer,
};
use dgc_protocol::{
    MAX_PERMISSION_RAW_BYTES, chunk_text, is_bidi_control, plan_body_prefix, truncate_summary,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tracing::{debug, warn};
use uuid::Uuid;

use super::{
    AgentSpec, BoxFut, PermissionDetails, PermissionResponse, ProviderAdapter, ProviderError,
    ProviderEvent, ProviderSession, drain_ready_events, rate_limited_event,
};
use crate::process::{ChildIo, ChildProcess, ChildSpec, LineEvent, TailBuffer};

/// `--permission-mode` choices listed by Claude Code 2.1.334, 2.1.346, and 2.1.347 `--help`.
const MODES: [&str; 6] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "manual",
    "dontAsk",
    "plan",
];
/// Modes that let Claude act without asking.
const AUTO_APPROVE_MODES: [&str; 3] = ["bypassPermissions", "auto", "acceptEdits"];
const PLAN_MODE_SETTINGS: &str = r#"{"useAutoModeDuringPlan":false}"#;

pub(super) fn validate_mode(mode: Option<&str>) -> Result<bool, String> {
    match mode {
        None => Ok(false),
        Some(mode) if MODES.contains(&mode) => Ok(AUTO_APPROVE_MODES.contains(&mode)),
        Some(mode) => Err(format!(
            "unknown Claude permission mode {mode:?}; expected one of {}",
            MODES.join(", ")
        )),
    }
}

/// Bound on waiting for a control response (`initialize`, `interrupt`).
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);
/// Bound on the entire interrupt, including stdin writes.
const INTERRUPT_TIMEOUT: Duration = CONTROL_TIMEOUT;
const _: () = assert!(INTERRUPT_TIMEOUT.as_secs() < crate::agent::PROVIDER_CALL_TIMEOUT.as_secs());
/// Additional wait after a successful interrupt response. A queued prompt
/// may be cancelled before starting and never send a result.
const INTERRUPT_RESULT_GRACE: Duration = Duration::from_secs(1);
/// Bound on writing one line to the CLI.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// After stdout EOF, how long to wait for the exit status before killing.
const EXIT_WAIT: Duration = Duration::from_secs(5);
/// Grace used when a process that closed stdout has to be terminated.
const EXIT_TERMINATE_GRACE: Duration = Duration::from_secs(1);
/// After exit, how long to wait for the stderr reader to drain.
const STDERR_SETTLE: Duration = Duration::from_millis(500);
/// How long a failed `start` waits for the exit report.
const STARTUP_EXIT_WAIT: Duration = Duration::from_secs(7);
/// `shutdown`: wait for a clean exit after closing stdin, then terminate.
const SHUTDOWN_EXIT_WAIT: Duration = Duration::from_secs(1);
const SHUTDOWN_TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// Bound on stopping the reader task during `shutdown`.
const READER_STOP_WAIT: Duration = Duration::from_secs(1);
pub const EVENT_CHANNEL_CAPACITY: usize = 1024;
/// Stop reading more lines at this backlog size during normal operation.
/// A single line can cross this limit. All its buffered events count toward
/// [`CONTROL_WAIT_BACKLOG_LIMIT`].
pub const EVENT_BACKLOG_LIMIT: usize = 1024;
/// Hard cap on buffered events during a control call or interrupt settlement.
pub const CONTROL_WAIT_BACKLOG_LIMIT: usize = 2 * EVENT_BACKLOG_LIMIT;

/// Outbound message shapes, as recorded.
mod wire {
    use serde_json::{Value, json};

    pub(super) const BASE_ARGS: [&str; 8] = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompt-tool",
        "stdio",
    ];
    pub(super) const DENY_MESSAGE: &str = "Denied by dgc user";

    pub(super) fn control_request(request_id: &str, request: Value) -> Value {
        json!({"type": "control_request", "request_id": request_id, "request": request})
    }

    pub(super) fn user_message(text: &str, uuid: super::Uuid) -> Value {
        json!({
            "type": "user",
            "uuid": uuid.to_string(),
            "message": {"role": "user", "content": [{"type": "text", "text": text}]},
            "parent_tool_use_id": null,
            "session_id": "",
        })
    }

    fn control_success(request_id: &str, response: Value) -> Value {
        json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response},
        })
    }

    pub(super) fn permission_allow(request_id: &str, input: Value) -> Value {
        control_success(
            request_id,
            json!({"behavior": "allow", "updatedInput": input}),
        )
    }

    pub(super) fn permission_deny(request_id: &str) -> Value {
        permission_deny_with_message(request_id, DENY_MESSAGE)
    }

    pub(super) fn permission_deny_with_message(request_id: &str, message: &str) -> Value {
        control_success(request_id, json!({"behavior": "deny", "message": message}))
    }

    /// Error answer to a control request dgc does not handle. Not recorded;
    /// this is the Agent SDK's shape.
    pub(super) fn control_error(request_id: &str, error: &str) -> Value {
        json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": request_id, "error": error},
        })
    }
}

pub struct ClaudeAdapter {
    program: PathBuf,
    prefix_args: Vec<String>,
}

impl ClaudeAdapter {
    /// Run `program` (normally `claude`, resolved on `PATH`).
    pub fn new(program: PathBuf) -> Self {
        Self::with_program(program, Vec::new())
    }

    /// Run `program` with `prefix_args` before the Claude arguments (tests
    /// pass the fake provider and its scenario).
    pub fn with_program(program: PathBuf, prefix_args: Vec<String>) -> Self {
        Self {
            program,
            prefix_args,
        }
    }

    fn args(&self, spec: &AgentSpec) -> Result<Vec<String>, ProviderError> {
        let mut args = self.prefix_args.clone();
        args.extend(wire::BASE_ARGS.iter().map(|arg| (*arg).to_owned()));
        let options = [
            ("--model", spec.model.as_deref()),
            (
                "--permission-mode",
                Some(spec.mode.as_deref().unwrap_or("manual")),
            ),
            ("--resume", spec.resume_session_id.as_deref()),
        ];
        for (flag, value) in options {
            if let Some(value) = value {
                args.push(flag.to_owned());
                args.push(value.to_owned());
            }
        }
        if let Some(mcp) = &spec.mcp {
            let env: BTreeMap<_, _> = mcp.env.iter().map(|(key, value)| (key, value)).collect();
            let config = json!({
                "mcpServers": {
                    "dgc": {
                        "type": "stdio",
                        "command": mcp.command_str()?,
                        "args": mcp.args,
                        "env": env,
                    }
                }
            });
            args.extend(["--mcp-config".to_owned(), config.to_string()]);
        }
        args.extend(["--settings".to_owned(), PLAN_MODE_SETTINGS.to_owned()]);
        Ok(args)
    }
}

impl ProviderAdapter for ClaudeAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn validate_mode(&self, mode: Option<&str>) -> Result<bool, String> {
        validate_mode(mode)
    }

    fn start(
        &self,
        spec: AgentSpec,
    ) -> BoxFut<'_, Result<Box<dyn ProviderSession>, ProviderError>> {
        Box::pin(async move {
            let child = ChildSpec {
                program: self.program.clone(),
                args: self.args(&spec)?,
                cwd: spec.cwd,
            };
            let (process, io) = ChildProcess::spawn_provider(child, spec.agent_id.clone())
                .map_err(|e| ProviderError::Spawn(e.to_string()))?;
            debug!(agent_id = %spec.agent_id, "claude process started");
            // From here the session owns the process: an early return or a
            // cancelled future kills it.
            let initial_mode = InitialPermissionMode {
                requested: match spec.mode {
                    Some(mode) if mode != "manual" => mode,
                    _ => "default".to_owned(),
                },
                resumed: spec.resume_session_id.is_some(),
            };
            let mut session = ClaudeSession::new(process, io, initial_mode);
            if let Err(err) = session.initialize().await {
                return Err(session.startup_failure(err).await);
            }
            Ok(Box::new(session) as Box<dyn ProviderSession>)
        })
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy)]
enum Control {
    Initialize,
    Interrupt,
}

impl Control {
    fn name(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Interrupt => "interrupt",
        }
    }
}

struct Settlement {
    deadline: Instant,
    /// Results from earlier interrupts still expected ahead of this turn.
    prior_results: usize,
}

struct InFlightPrompt {
    turn_id: Option<dgc_protocol::ids::TurnId>,
    uuid: Uuid,
    started: bool,
    /// The provider explicitly identified this queued prompt.
    queued: bool,
}

struct InitialPermissionMode {
    requested: String,
    resumed: bool,
}

struct PendingTool {
    wire_id: String,
    kind: PermissionKind,
    input: Value,
}

#[derive(Default)]
struct State {
    /// dgc's control requests awaiting a response.
    controls: HashMap<String, (Control, oneshot::Sender<Value>)>,
    /// Unanswered `can_use_tool` requests keyed by an internal request ID.
    permissions: HashMap<String, PendingTool>,
    /// User messages awaiting a result, in wire order. All have a UUID.
    prompts: VecDeque<InFlightPrompt>,
    rate_limit_emitted: bool,
    initial_mode: Option<InitialPermissionMode>,
    permission_mode: Option<&'static str>,
    /// Reader backlog after the events already in the channel.
    pending: VecDeque<BufferedEvent>,
    /// `result`s still to arrive for interrupted turns; they are dropped.
    swallow_results: usize,
    /// A result lost its input identity. Do not accept another prompt even
    /// if an interrupt invalidates the queued completion before publication.
    review_required: bool,
    /// Deadline for the interrupt control call itself, including denials.
    interrupting: Option<Instant>,
    settlement: Option<Settlement>,
    dropped_content: usize,
    /// Successful interrupts invalidate unpublished turn completions and
    /// permission requests from earlier generations.
    interrupt_generation: u64,
    /// Stdout reached EOF.
    exited: bool,
}

impl State {
    fn withdraw_permission(&mut self, wire_id: &str) -> Option<String> {
        let id = self
            .permissions
            .iter()
            .find_map(|(id, tool)| (tool.wire_id == wire_id).then(|| id.clone()))?;
        self.permissions.remove(&id);
        Some(id)
    }

    fn update_permission_mode(&mut self, mode: &Value, init: bool) -> Option<ProviderEvent> {
        let reported = mode.as_str()?;
        // Claude reports "default" on the wire but doesn't take it as a flag.
        let mode = MODES
            .into_iter()
            .chain(["default"])
            .find(|mode| *mode == reported)
            .unwrap_or("unknown");
        let auto_approve = mode == "unknown" || AUTO_APPROVE_MODES.contains(&mode);
        let previous = self.permission_mode.replace(mode);
        let initial = if init { self.initial_mode.take() } else { None };
        let report = match initial {
            // A notice before the first init already set the baseline.
            Some(initial) if previous.is_none() => {
                let actual = if mode == "manual" { "default" } else { mode };
                initial.resumed || auto_approve || actual != initial.requested
            }
            _ => previous != Some(mode),
        };
        report.then(|| {
            ProviderEvent::Event(EventKind::PermissionModeChanged {
                mode: mode.to_owned(),
                auto_approve,
            })
        })
    }

    fn rate_limited(&mut self, reason: &str, resets_at: Option<i64>) -> Option<ProviderEvent> {
        if self.rate_limit_emitted {
            return None;
        }
        self.rate_limit_emitted = true;
        Some(rate_limited_event(ProviderKind::Claude, reason, resets_at))
    }

    fn awaiting_interrupted_result(&self) -> bool {
        self.settlement
            .as_ref()
            .is_some_and(|wait| Instant::now() < wait.deadline)
    }

    fn reading_through_backpressure(&self) -> bool {
        !self.controls.is_empty() || self.awaiting_interrupted_result()
    }

    fn apply_interrupt_receipt(&mut self, receipt: Option<&[Value]>) {
        for prompt in self.prompts.iter_mut().skip(self.swallow_results) {
            prompt.queued = receipt.is_some_and(|queued| {
                queued.iter().any(|id| {
                    id.as_str().and_then(|s| Uuid::try_parse(s).ok()) == Some(prompt.uuid)
                })
            });
        }
    }

    /// Queue a whole line under the same lock that applies its state changes.
    /// Return true only for overflow while still awaiting a control response.
    fn enqueue(&mut self, events: Vec<ProviderEvent>, generation: u64, settled: &Notify) -> bool {
        let now = Instant::now();
        let mut drop_content = self.swallow_results > 0
            && !self
                .settlement
                .as_ref()
                .is_some_and(|wait| wait.prior_results == 0 && now < wait.deadline);
        let control_wait = !self.controls.is_empty();
        for event in events {
            // A provider's mode still applies after an interrupt.
            let content = matches!(&event, ProviderEvent::Event(kind)
                if !matches!(kind, EventKind::PermissionModeChanged { .. }));
            if self.pending.len() >= CONTROL_WAIT_BACKLOG_LIMIT && !(drop_content && content) {
                if control_wait {
                    return true;
                }
                if let Some(wait) = &mut self.settlement
                    && now < wait.deadline
                {
                    wait.deadline = now;
                    drop_content = true;
                    debug!(
                        limit = CONTROL_WAIT_BACKLOG_LIMIT,
                        "claude interrupt result wait reached the backlog limit"
                    );
                    settled.notify_one();
                }
            }
            if drop_content && content {
                self.dropped_content = self.dropped_content.saturating_add(1);
                continue;
            }
            self.pending.push_back(BufferedEvent { event, generation });
        }
        false
    }

    fn report_dropped_content(&mut self) {
        if self.dropped_content > 0 {
            debug!(
                count = std::mem::take(&mut self.dropped_content),
                "dropped late content of interrupted claude turn"
            );
        }
    }
}

/// State shared by the session and its stdout reader task.
struct Shared {
    stdin: Mutex<Option<ChildStdin>>,
    state: StdMutex<State>,
    control_changed: Notify,
    settlement_changed: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Write one JSON line, bounded by [`WRITE_TIMEOUT`].
    async fn write(&self, message: &Value) -> Result<(), ProviderError> {
        self.write_before(message, Instant::now() + WRITE_TIMEOUT)
            .await
    }

    /// Also respect the deadline of the operation that owns the write.
    async fn write_before(&self, message: &Value, deadline: Instant) -> Result<(), ProviderError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(ProviderError::TimedOut("write"));
        }
        let deadline = deadline.min(now + WRITE_TIMEOUT);
        let write = async {
            let mut stdin = self.stdin.lock().await;
            let stdin = stdin.as_mut().ok_or(ProviderError::Exited)?;
            if message["type"] == "user" && self.state().review_required {
                return Err(ProviderError::AmbiguousTurn);
            }
            write_line(stdin, message).await
        };
        timeout_at(deadline, write)
            .await
            .unwrap_or(Err(ProviderError::TimedOut("write")))
    }
}

async fn write_line(stdin: &mut ChildStdin, message: &Value) -> Result<(), ProviderError> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    stdin.write_all(&line).await.map_err(io_error)?;
    stdin.flush().await.map_err(io_error)
}

fn io_error(err: io::Error) -> ProviderError {
    if err.kind() == io::ErrorKind::BrokenPipe {
        ProviderError::Exited
    } else {
        ProviderError::Io(err.to_string())
    }
}

/// Remove the waiter if its call fails or is cancelled before the reader can
/// handle the response.
struct ControlWait<'a> {
    shared: &'a Shared,
    request_id: &'a str,
}

impl Drop for ControlWait<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.shared.state();
            let waiter = state.controls.remove(self.request_id);
            if matches!(&waiter, Some((Control::Interrupt, _))) {
                state.interrupting = None;
            }
            waiter.is_some()
        };
        if removed {
            self.shared.control_changed.notify_one();
        }
    }
}

struct ClaudeSession {
    shared: Arc<Shared>,
    process: Arc<Mutex<ChildProcess>>,
    events: mpsc::Receiver<ProviderEvent>,
    reader: Option<JoinHandle<()>>,
    shutting_down: Arc<AtomicBool>,
    next_request: u64,
}

impl ClaudeSession {
    fn new(process: ChildProcess, io: ChildIo, initial_mode: InitialPermissionMode) -> Self {
        let ChildIo {
            stdin,
            lines,
            stderr_tail,
        } = io;
        let shared = Arc::new(Shared {
            stdin: Mutex::new(Some(stdin)),
            state: StdMutex::new(State {
                initial_mode: Some(initial_mode),
                ..State::default()
            }),
            control_changed: Notify::new(),
            settlement_changed: Notify::new(),
        });
        let process = Arc::new(Mutex::new(process));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let (tx, events) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let reader = tokio::spawn(read_loop(Reader {
            shared: Arc::clone(&shared),
            process: Arc::clone(&process),
            lines,
            stderr_tail,
            events: tx,
            shutting_down: Arc::clone(&shutting_down),
        }));
        Self {
            shared,
            process,
            events,
            reader: Some(reader),
            shutting_down,
            next_request: 0,
        }
    }

    async fn initialize(&mut self) -> Result<(), ProviderError> {
        let response = self
            .control(
                Control::Initialize,
                json!({"subtype": "initialize"}),
                Instant::now() + WRITE_TIMEOUT + CONTROL_TIMEOUT,
                &[],
            )
            .await?;
        debug!(
            version = response["claude_code_version"]
                .as_str()
                .unwrap_or("unknown"),
            "claude initialized"
        );
        Ok(())
    }

    /// Turn a failed `initialize` into the start error: if the CLI exited,
    /// report its exit with the stderr tail.
    async fn startup_failure(&mut self, err: ProviderError) -> ProviderError {
        if !matches!(err, ProviderError::Exited | ProviderError::Io(_)) {
            return err;
        }
        let deadline = Instant::now() + STARTUP_EXIT_WAIT;
        loop {
            match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Ok(Some(ProviderEvent::Exited {
                    success,
                    stderr_tail,
                })) => {
                    let tail = stderr_tail.trim();
                    return ProviderError::Spawn(if tail.is_empty() {
                        format!("provider exited during startup (success: {success})")
                    } else {
                        format!("provider exited during startup (success: {success}): {tail}")
                    });
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return err,
            }
        }
    }

    /// Send any permission denials, then send a control request and wait for
    /// its response payload. All writes share the caller's deadline.
    async fn control(
        &mut self,
        kind: Control,
        request: Value,
        deadline: Instant,
        denials: &[String],
    ) -> Result<Value, ProviderError> {
        self.next_request += 1;
        let request_id = format!("dgc-{}", self.next_request);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.shared.state();
            if state.exited {
                return Err(ProviderError::Exited);
            }
            state.controls.insert(request_id.clone(), (kind, tx));
        }
        let _wait = ControlWait {
            shared: &self.shared,
            request_id: &request_id,
        };
        // A full stdout pipe can block the CLI before it reads the denials.
        // Enable read-through before the first write.
        self.shared.control_changed.notify_one();
        for request_id in denials {
            self.shared
                .write_before(&wire::permission_deny(request_id), deadline)
                .await?;
        }
        self.shared
            .write_before(&wire::control_request(&request_id, request), deadline)
            .await?;
        let response = match timeout_at(deadline.min(Instant::now() + CONTROL_TIMEOUT), rx).await {
            Ok(Ok(response)) => response,
            // The reader dropped the waiter: stdout ended.
            Ok(Err(_)) => return Err(ProviderError::Exited),
            Err(_) => return Err(ProviderError::TimedOut(kind.name())),
        };
        if response["subtype"] == "success" {
            Ok(response.get("response").cloned().unwrap_or(Value::Null))
        } else {
            Err(ProviderError::Protocol(format!(
                "{} request failed",
                kind.name()
            )))
        }
    }
}

impl ProviderSession for ClaudeSession {
    fn send_turn<'a>(
        &'a mut self,
        turn_id: Option<dgc_protocol::ids::TurnId>,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let uuid = Uuid::new_v4();
            {
                let mut state = self.shared.state();
                if state.exited {
                    return Err(ProviderError::ExitedBeforeSend);
                }
                if state.review_required {
                    return Err(ProviderError::AmbiguousTurn);
                }
                if state.prompts.is_empty() {
                    state.rate_limit_emitted = false;
                }
                state.prompts.push_back(InFlightPrompt {
                    turn_id,
                    uuid,
                    started: false,
                    queued: false,
                });
            }
            let written = self.shared.write(&wire::user_message(text, uuid)).await;
            if written.is_err() {
                self.shared
                    .state()
                    .prompts
                    .retain(|prompt| prompt.uuid != uuid);
            }
            written
        })
    }

    fn steer<'a>(&'a mut self, _text: &'a str) -> BoxFut<'a, Result<bool, ProviderError>> {
        // Claude Code has no way to add input to a running turn.
        Box::pin(async { Ok(false) })
    }

    fn interrupt(&mut self) -> BoxFut<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            let deadline = Instant::now() + INTERRUPT_TIMEOUT;
            let outstanding: Vec<String> = {
                let mut state = self.shared.state();
                if state.review_required {
                    return Err(ProviderError::AmbiguousTurn);
                }
                if state.prompts.is_empty() {
                    // The reader applied the result but may still be waiting
                    // to publish it. Invalidate it under the same lock used
                    // for publication before returning to the actor.
                    state.interrupt_generation += 1;
                    debug!("claude interrupt skipped: no turn in flight");
                    return Ok(());
                }
                state.interrupting = Some(deadline);
                state
                    .permissions
                    .drain()
                    .map(|(_, tool)| tool.wire_id)
                    .collect()
            };
            let result = self
                .control(
                    Control::Interrupt,
                    json!({"subtype": "interrupt"}),
                    deadline,
                    &outstanding,
                )
                .await
                .map(drop);
            self.shared.state().interrupting = None;
            result?;

            // The reader can apply the result while the event channel is
            // full. Waiting for publication here would require the actor.
            loop {
                let settle_deadline = {
                    let state = self.shared.state();
                    state
                        .settlement
                        .as_ref()
                        .filter(|wait| !state.exited && Instant::now() < wait.deadline)
                        .map(|wait| wait.deadline)
                };
                let Some(settle_deadline) = settle_deadline else {
                    break;
                };
                if timeout_at(settle_deadline, self.shared.settlement_changed.notified())
                    .await
                    .is_err()
                {
                    debug!("claude interrupted turn result wait expired");
                    self.shared.control_changed.notify_one();
                    break;
                }
            }
            let mut state = self.shared.state();
            if state.review_required
                || state
                    .prompts
                    .iter()
                    .take(state.swallow_results)
                    .any(|p| !p.started && !p.queued)
            {
                state.review_required = true;
                return Err(ProviderError::AmbiguousTurn);
            }
            Ok(())
        })
    }

    fn drain_interrupt_events(&mut self) -> Vec<ProviderEvent> {
        // Publication also takes this lock, so nothing can move from the
        // backlog to the channel between the two drains.
        let mut state = self.shared.state();
        let mut events = drain_ready_events(&mut self.events);
        let generation = state.interrupt_generation;
        events.extend(
            state
                .pending
                .drain(..)
                .filter_map(|event| event.into_event(generation)),
        );
        self.shared.control_changed.notify_one();
        events
    }

    fn permission_is_pending(&self, provider_request_id: &str) -> bool {
        self.shared
            .state()
            .permissions
            .contains_key(provider_request_id)
    }

    fn respond_permission<'a>(
        &'a mut self,
        provider_request_id: &'a str,
        response: PermissionResponse,
    ) -> BoxFut<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            timeout(WRITE_TIMEOUT, async {
                let mut stdin = self.shared.stdin.lock().await;
                let stdin = stdin.as_mut().ok_or(ProviderError::Exited)?;
                let message = {
                    // Take the request after acquiring the writer, so a withdrawal
                    // while waiting for stdin wins and writes no response.
                    let mut state = self.shared.state();
                    let tool = state
                        .permissions
                        .get(provider_request_id)
                        .ok_or(ProviderError::PermissionNotFound)?;
                    let message = tool.answer(response)?;
                    state.permissions.remove(provider_request_id);
                    message
                };
                write_line(stdin, &message).await
            })
            .await
            .unwrap_or(Err(ProviderError::TimedOut("write")))
        })
    }

    fn events(&mut self) -> &mut mpsc::Receiver<ProviderEvent> {
        &mut self.events
    }

    fn shutdown(&mut self) -> BoxFut<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.shutting_down.store(true, Ordering::SeqCst);
            if let Some(reader) = self.reader.take() {
                reader.abort();
                let _ = timeout(READER_STOP_WAIT, reader).await;
            }
            // Closing stdin asks the CLI to exit.
            if let Ok(mut stdin) = timeout(WRITE_TIMEOUT, self.shared.stdin.lock()).await {
                stdin.take();
            }
            let mut process = self.process.lock().await;
            if let Ok(Ok(_)) = timeout(SHUTDOWN_EXIT_WAIT, process.wait()).await {
                return Ok(());
            }
            process
                .terminate(SHUTDOWN_TERMINATE_GRACE)
                .await
                .map(drop)
                .map_err(|e| ProviderError::Io(e.to_string()))
        })
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        // The reader holds the other reference to the process; once it is
        // gone the `ChildProcess` drop kills the group.
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
    }
}

struct Reader {
    shared: Arc<Shared>,
    process: Arc<Mutex<ChildProcess>>,
    lines: mpsc::Receiver<LineEvent>,
    stderr_tail: Arc<StdMutex<TailBuffer>>,
    events: mpsc::Sender<ProviderEvent>,
    shutting_down: Arc<AtomicBool>,
}

struct BufferedEvent {
    event: ProviderEvent,
    generation: u64,
}

impl BufferedEvent {
    fn into_event(self, generation: u64) -> Option<ProviderEvent> {
        let invalidated = self.generation != generation
            && matches!(
                self.event,
                ProviderEvent::TurnCompleted { .. }
                    | ProviderEvent::PermissionRequested { .. }
                    | ProviderEvent::PermissionCancelled { .. }
            );
        (!invalidated).then_some(self.event)
    }
}

/// Apply stdout lines in order; at EOF report the exit once.
async fn read_loop(mut reader: Reader) {
    let overflow = loop {
        let (has_pending, at_backpressure_limit, can_read) = {
            let state = reader.shared.state();
            let at_limit = state.pending.len() >= EVENT_BACKLOG_LIMIT;
            (
                !state.pending.is_empty(),
                at_limit,
                !at_limit || state.reading_through_backpressure(),
            )
        };
        let line = tokio::select! {
            biased;
            permit = reader.events.reserve(), if has_pending => {
                let Ok(permit) = permit else { return };
                publish_pending(&reader.shared, permit);
                continue;
            }
            // notify_one keeps a permit if the control changes before this
            // branch starts waiting. Recheck the state before reading again.
            () = reader.shared.control_changed.notified(), if at_backpressure_limit => continue,
            line = reader.lines.recv(), if can_read => line,
        };
        let overflow = match line {
            Some(LineEvent::Line(text)) => handle_line(&reader.shared, &text).await,
            Some(LineEvent::Oversized { bytes }) => {
                debug!(bytes, "claude stdout line exceeded the limit");
                let mut state = reader.shared.state();
                let generation = state.interrupt_generation;
                state.enqueue(
                    vec![ProviderEvent::Event(EventKind::Error {
                        message: "provider line exceeded 16 MiB".to_owned(),
                    })],
                    generation,
                    &reader.shared.settlement_changed,
                )
            }
            Some(LineEvent::Eof) | None => break false,
        };
        if overflow {
            break true;
        }
    };
    {
        let mut state = reader.shared.state();
        state.exited = true;
        // Dropping the waiters fails pending control requests.
        state.controls.clear();
        state.permissions.clear();
        state.report_dropped_content();
    }
    reader.shared.settlement_changed.notify_one();
    if reader.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let (success, stderr_tail) = if overflow {
        reader.lines.close();
        if let Err(error) = reader
            .process
            .lock()
            .await
            .terminate(EXIT_TERMINATE_GRACE)
            .await
        {
            debug!(%error, "terminating claude failed");
        }
        (false, "Claude event backlog exceeded the limit".to_owned())
    } else {
        let success = wait_exit(&reader.process).await;
        settle_stderr(&reader.stderr_tail).await;
        (success, lock(&reader.stderr_tail).contents())
    };
    while !reader.shared.state().pending.is_empty() {
        let Ok(permit) = reader.events.reserve().await else {
            return;
        };
        publish_pending(&reader.shared, permit);
    }
    if reader.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    debug!(success, "claude process exited");
    let _ = reader
        .events
        .send(ProviderEvent::Exited {
            success,
            stderr_tail,
        })
        .await;
}

fn publish_pending(shared: &Shared, permit: mpsc::Permit<'_, ProviderEvent>) {
    let mut state = shared.state();
    if let Some(buffered) = state.pending.pop_front()
        && let Some(event) = buffered.into_event(state.interrupt_generation)
    {
        permit.send(event);
    }
}

/// The exit status after stdout EOF; a process that keeps running without
/// stdout is terminated.
async fn wait_exit(process: &Mutex<ChildProcess>) -> bool {
    let mut process = process.lock().await;
    match timeout(EXIT_WAIT, process.wait()).await {
        Ok(Ok(status)) => status.success(),
        Ok(Err(error)) => {
            debug!(%error, "waiting for claude failed");
            false
        }
        Err(_) => {
            if let Err(error) = process.terminate(EXIT_TERMINATE_GRACE).await {
                debug!(%error, "terminating claude failed");
            }
            false
        }
    }
}

/// Wait (bounded) until the stderr reader has drained the pipe; it drops its
/// reference to the tail at stderr EOF.
async fn settle_stderr(tail: &Arc<StdMutex<TailBuffer>>) {
    let deadline = Instant::now() + STDERR_SETTLE;
    while Arc::strong_count(tail) > 1 && Instant::now() < deadline {
        sleep(Duration::from_millis(5)).await;
    }
}

async fn handle_line(shared: &Shared, text: &str) -> bool {
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        debug!("ignoring non-JSON claude line");
        return false;
    };
    let message_type = message["type"].as_str().unwrap_or("");
    if message_type == "control_request" {
        let generation = shared.state().interrupt_generation;
        let events = control_request(shared, &message).await;
        return shared
            .state()
            .enqueue(events, generation, &shared.settlement_changed);
    }
    let mut state = shared.state();
    let generation = state.interrupt_generation;
    let events = match message_type {
        "control_response" => {
            control_response(&mut state, &message);
            Vec::new()
        }
        "control_cancel_request" => message["request_id"]
            .as_str()
            .and_then(|id| state.withdraw_permission(id))
            .map(|provider_request_id| ProviderEvent::PermissionCancelled {
                provider_request_id,
            })
            .into_iter()
            .collect(),
        "system" => match message["subtype"].as_str() {
            Some("init") => {
                turn_started(&mut state);
                let mut events = match message["session_id"].as_str() {
                    Some(id) => vec![ProviderEvent::SessionStarted {
                        session_id: id.to_owned(),
                    }],
                    None => {
                        debug!("claude system/init without session_id");
                        Vec::new()
                    }
                };
                events.extend(state.update_permission_mode(&message["permissionMode"], true));
                events
            }
            Some("status") => state
                .update_permission_mode(&message["permissionMode"], false)
                .into_iter()
                .collect(),
            subtype => {
                debug!(subtype, "ignoring claude system message");
                Vec::new()
            }
        },
        "assistant" => {
            let mut events = assistant_events(&message);
            if message["api_error_status"].as_u64() == Some(429) {
                events.extend(state.rate_limited("http_429", None));
            }
            events
        }
        "user" => tool_results(&message),
        "result" => turn_result(&mut state, &message),
        "rate_limit_event" => {
            let info = &message["rate_limit_info"];
            match info["status"].as_str() {
                status
                    if matches!(status, Some("allowed" | "allowed_warning"))
                        || info["isUsingOverage"].as_bool() == Some(true)
                        || matches!(
                            info["overageStatus"].as_str(),
                            Some("allowed" | "allowed_warning")
                        ) =>
                {
                    debug!("dropped routine claude rate limit update");
                    Vec::new()
                }
                Some(status) => state
                    .rate_limited(status, info["resetsAt"].as_i64())
                    .into_iter()
                    .collect(),
                None => Vec::new(),
            }
        }
        other => {
            debug!(message_type = other, "ignoring unknown claude message");
            Vec::new()
        }
    };
    let overflow = state.enqueue(events, generation, &shared.settlement_changed);
    drop(state);
    if message_type == "result" {
        shared.settlement_changed.notify_one();
    }
    overflow
}

/// With a replacement in flight, infer a boundary from the next init for
/// prompts already started. An unstarted input is never skipped on init.
fn turn_started(state: &mut State) {
    // An init can identify the target of a stacked interrupt even though
    // that target is already counted among the swallowed results.
    let preceding = match &state.settlement {
        Some(wait) if wait.prior_results > 0 => wait.prior_results,
        _ => state.swallow_results,
    };
    let missing = if state.prompts.len() > preceding {
        state
            .prompts
            .iter()
            .take(preceding)
            .take_while(|prompt| prompt.started)
            .count()
    } else {
        0
    };
    if missing > 0 {
        debug!(missing, "interrupted claude turn ended without a result");
        state.prompts.drain(..missing);
        state.swallow_results -= missing;
        if state.swallow_results == 0 {
            state.settlement = None;
        } else if let Some(wait) = &mut state.settlement {
            wait.prior_results = wait.prior_results.saturating_sub(missing);
        }
        state.rate_limit_emitted = false;
        state.report_dropped_content();
    }
    if let Some(prompt) = state.prompts.iter_mut().find(|prompt| !prompt.started) {
        prompt.started = true;
    }
}

fn control_response(state: &mut State, message: &Value) {
    let response = &message["response"];
    let Some(request_id) = response["request_id"].as_str() else {
        debug!("claude control response without request_id");
        return;
    };
    let waiter = state.controls.remove(request_id);
    if let Some((Control::Interrupt, waiter)) = &waiter {
        let deadline = state.interrupting.take();
        if let Some(deadline) = deadline
            && !waiter.is_closed()
            && response["subtype"] == "success"
        {
            state.interrupt_generation += 1;
            let receipt = response["response"]["still_queued"]
                .as_array()
                .map(Vec::as_slice);
            state.apply_interrupt_receipt(receipt);
            let prior_results = state.swallow_results;
            state.settlement = (state.prompts.len() > prior_results).then(|| Settlement {
                deadline: deadline.min(Instant::now() + INTERRUPT_RESULT_GRACE),
                prior_results,
            });
            state.swallow_results = state.prompts.len();
            if state
                .prompts
                .iter()
                .skip(prior_results)
                .any(|prompt| !prompt.started && !prompt.queued)
            {
                warn!(
                    request_id,
                    "claude interrupted a turn that had not started; its result may never come"
                );
            }
        }
    }
    match waiter {
        Some((_, waiter)) => {
            let _ = waiter.send(response.clone());
        }
        None => debug!(request_id, "claude control response without a waiter"),
    }
}

async fn control_request(shared: &Shared, message: &Value) -> Vec<ProviderEvent> {
    let Some(request_id) = message["request_id"].as_str() else {
        debug!("claude control request without request_id");
        return Vec::new();
    };
    let request = &message["request"];
    let subtype = request["subtype"].as_str().unwrap_or("");
    if subtype != "can_use_tool" {
        debug!(subtype, "answering unsupported claude control request");
        if let Err(error) = shared
            .write(&wire::control_error(request_id, "unsupported by dgc"))
            .await
        {
            debug!(%error, "could not answer claude control request");
        }
        return Vec::new();
    }
    let tool = request["tool_name"].as_str().unwrap_or("unknown");
    let input = request.get("input").cloned().unwrap_or_else(|| json!({}));
    let kind = permission_kind(tool);
    let (summary, details) = permission_details(tool, kind, &input);
    // A late answer or cancellation must never address a new request that
    // reuses the CLI's wire ID.
    let provider_request_id = Uuid::new_v4().to_string();
    let (registered, collision) = {
        let mut state = shared.state();
        if state.interrupting.is_some() || state.swallow_results > 0 {
            (false, None)
        } else if let Some(prior) = state.withdraw_permission(request_id) {
            (false, Some(prior))
        } else {
            state.permissions.insert(
                provider_request_id.clone(),
                PendingTool {
                    wire_id: request_id.to_owned(),
                    kind,
                    input,
                },
            );
            (true, None)
        }
    };
    if !registered {
        debug!(
            request_id,
            "denying interrupted or duplicate permission request"
        );
        if let Err(error) = shared.write(&wire::permission_deny(request_id)).await {
            debug!(%error, "could not deny claude permission request");
        }
        return collision
            .map(|provider_request_id| ProviderEvent::PermissionCancelled {
                provider_request_id,
            })
            .into_iter()
            .collect();
    }
    let mut raw = request.clone();
    if let Some(input) = raw.get_mut("input").and_then(Value::as_object_mut) {
        match kind {
            PermissionKind::Plan if details.body.is_some() => input.remove("plan"),
            PermissionKind::Question if details.questions.is_some() => input.remove("questions"),
            _ => None,
        };
    }
    vec![ProviderEvent::PermissionRequested {
        provider_request_id,
        kind,
        summary,
        raw,
        details,
    }]
}

fn permission_kind(tool: &str) -> PermissionKind {
    match tool {
        "Bash" => PermissionKind::Command,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => PermissionKind::FileChange,
        "AskUserQuestion" => PermissionKind::Question,
        "ExitPlanMode" => PermissionKind::Plan,
        _ => PermissionKind::Tool,
    }
}

fn permission_details(
    tool: &str,
    kind: PermissionKind,
    input: &Value,
) -> (String, PermissionDetails) {
    let mut details = PermissionDetails::default();
    let summary = match kind {
        PermissionKind::Question => {
            details.questions = parse_questions(input);
            if details.questions.is_some() {
                "AskUserQuestion: answer the questions".to_owned()
            } else {
                "AskUserQuestion: unsupported questions; only deny is available".to_owned()
            }
        }
        PermissionKind::Plan => {
            details.plan_file_path = input["planFilePath"].as_str().map(truncate_summary);
            if let Some(plan) = input["plan"].as_str() {
                let (body, truncated) = plan_body_prefix(plan);
                details.body = Some(body.to_owned());
                details.body_truncated = truncated;
                "ExitPlanMode: review the plan".to_owned()
            } else {
                "ExitPlanMode: Claude sent no plan text".to_owned()
            }
        }
        _ => format!("{tool}: {}", input_summary(input)),
    };
    (summary, details)
}

fn parse_questions(input: &Value) -> Option<Vec<PermissionQuestion>> {
    let original = input.get("questions")?;
    let entries = original.as_array()?;
    if !(1..=4).contains(&entries.len())
        || serde_json::to_vec(original).ok()?.len() > MAX_PERMISSION_RAW_BYTES
    {
        return None;
    }

    let mut questions: Vec<PermissionQuestion> = Vec::with_capacity(entries.len());
    for entry in entries {
        let question = entry["question"].as_str()?;
        let header = entry["header"].as_str()?;
        let options = entry["options"].as_array()?;
        if questions.iter().any(|known| known.question == question)
            || header.chars().any(|c| c.is_control() || is_bidi_control(c))
            || !(2..=9).contains(&options.len())
        {
            return None;
        }
        for (i, option) in options.iter().enumerate() {
            let label = option["label"].as_str()?;
            if label.trim().is_empty() || options[..i].iter().any(|prior| prior["label"] == label) {
                return None;
            }
        }
        questions.push(PermissionQuestion {
            question: question.to_owned(),
            header: header.to_owned(),
            options: serde_json::from_value(entry["options"].clone()).ok()?,
            multi_select: entry["multiSelect"].as_bool()?,
        });
    }
    Some(questions)
}

impl PendingTool {
    fn answer(&self, response: PermissionResponse) -> Result<Value, ProviderError> {
        let id = &self.wire_id;
        match (self.kind, response.decision) {
            (_, Decision::Deny) => Ok(match response.message {
                Some(message) => wire::permission_deny_with_message(id, &message),
                None => wire::permission_deny(id),
            }),
            (PermissionKind::Question, Decision::Allow) => {
                let updated = response
                    .answers
                    .and_then(|answers| question_input(&self.input, answers))
                    .ok_or_else(invalid_permission_response)?;
                Ok(wire::permission_allow(id, updated))
            }
            (_, Decision::AllowForSession) => Err(invalid_permission_response()),
            _ => Ok(wire::permission_allow(id, self.input.clone())),
        }
    }
}

fn invalid_permission_response() -> ProviderError {
    ProviderError::Protocol("invalid Claude permission response".to_owned())
}

/// Keep Claude's original questions and map the ordered answers by question text.
fn question_input(input: &Value, answers: Vec<QuestionAnswer>) -> Option<Value> {
    let questions = parse_questions(input)?;
    if answers.len() != questions.len() {
        return None;
    }
    let mut selections = serde_json::Map::new();
    for (question, answer) in questions.into_iter().zip(answers) {
        let mut choices = answer.labels.into_iter().chain(answer.other);
        let value = if question.multi_select {
            let choices: Vec<_> = choices.map(Value::String).collect();
            if choices.is_empty() {
                return None;
            }
            Value::Array(choices)
        } else {
            let choice = choices.next()?;
            if choices.next().is_some() {
                return None;
            }
            Value::String(choice)
        };
        selections.insert(question.question, value);
    }
    Some(json!({"questions": input["questions"], "answers": selections}))
}

/// The most telling input field of a tool call, else its compact JSON.
fn input_summary(input: &Value) -> String {
    ["command", "file_path", "notebook_path", "path"]
        .iter()
        .find_map(|key| input[*key].as_str())
        .map_or_else(|| input.to_string(), str::to_owned)
}

fn content_blocks(message: &Value) -> &[Value] {
    message["message"]["content"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// A long text block becomes several `AssistantText` events of at most
/// [`MAX_EVENT_TEXT_BYTES`](dgc_protocol::MAX_EVENT_TEXT_BYTES); all but the
/// last are `final_: false`.
fn assistant_events(message: &Value) -> Vec<ProviderEvent> {
    if message["is_api_error_message"].as_bool() == Some(true)
        || (message["message"]["model"].as_str() == Some("<synthetic>")
            && !message["error"].is_null())
    {
        let error = content_blocks(message)
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str().map(str::trim))
            .find(|text| !text.is_empty())
            .or_else(|| message["error"].as_str())
            .unwrap_or("provider assistant error");
        return vec![ProviderEvent::Event(EventKind::Error {
            message: truncate_summary(error),
        })];
    }
    content_blocks(message)
        .iter()
        .flat_map(|block| match block["type"].as_str() {
            Some("text") => {
                let chunks = chunk_text(block["text"].as_str().unwrap_or(""));
                let last = chunks.len().saturating_sub(1);
                chunks
                    .into_iter()
                    .enumerate()
                    .map(|(n, text)| EventKind::AssistantText {
                        text,
                        final_: n == last,
                    })
                    .collect()
            }
            Some("tool_use") => vec![EventKind::tool_call(
                block["name"].as_str().unwrap_or("unknown"),
                &input_summary(&block["input"]),
            )],
            _ => Vec::new(),
        })
        .map(ProviderEvent::Event)
        .collect()
}

fn tool_results(message: &Value) -> Vec<ProviderEvent> {
    content_blocks(message)
        .iter()
        .filter(|block| block["type"] == "tool_result")
        .map(|block| {
            let summary = match &block["content"] {
                Value::String(text) => text.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            let is_error = block["is_error"].as_bool().unwrap_or(false);
            ProviderEvent::Event(EventKind::tool_result(&summary, is_error))
        })
        .collect()
}

fn turn_result(state: &mut State, message: &Value) -> Vec<ProviderEvent> {
    let Some(prompt) = state.prompts.pop_front() else {
        return Vec::new();
    };
    // A merged or mismatched result cannot establish this one input's outcome.
    // Older CLI versions do not echo an input ID.
    let matches_id =
        |id: &Value| id.as_str().and_then(|s| Uuid::try_parse(s).ok()) == Some(prompt.uuid);
    let mismatch = message
        .get("user_message_uuid")
        .is_some_and(|id| !id.is_null() && !matches_id(id))
        || message.get("user_message_uuids").is_some_and(|ids| {
            !ids.is_null()
                && !ids
                    .as_array()
                    .is_some_and(|ids| ids.len() == 1 && matches_id(&ids[0]))
        });
    if mismatch {
        // Validate even results we expect to discard. A merged result may
        // be the only completion the replacement will ever receive.
        state.review_required = true;
        state.permissions.clear();
        state.settlement = None;
        state.prompts.clear();
        if state.swallow_results > 0 {
            // No replacement may be active. Never publish another completion
            // for the interrupted turn. The actor ends any replacement itself.
            state.swallow_results = 0;
            return vec![ProviderEvent::AmbiguousTurn];
        }
        return vec![ProviderEvent::TurnCompleted {
            turn_id: prompt.turn_id,
            usage: None,
            outcome: TurnOutcome::Unknown,
        }];
    }
    let rate_limited = {
        // Requests of the finished turn can no longer be answered.
        state.permissions.clear();
        if state.swallow_results > 0 {
            state.swallow_results -= 1;
            if let Some(wait) = &mut state.settlement
                && wait.prior_results > 0
            {
                wait.prior_results -= 1;
                if wait.prior_results == 0 {
                    state.report_dropped_content();
                }
            }
            if state.swallow_results == 0 {
                state.settlement = None;
                state.report_dropped_content();
            }
            state.rate_limit_emitted = false;
            debug!("dropped result of interrupted claude turn");
            return Vec::new();
        }
        let rate_limited = if message["api_error_status"].as_u64() == Some(429) {
            state.rate_limited("http_429", None)
        } else {
            None
        };
        state.rate_limit_emitted = false;
        rate_limited
    };
    let deferred =
        message["stop_reason"] == "tool_deferred" || !message["deferred_tool_use"].is_null();
    let mut events = Vec::with_capacity(3);
    events.extend(rate_limited);
    let is_error = message["is_error"].as_bool().unwrap_or(false);
    if is_error {
        let text = message["result"].as_str().unwrap_or("").trim();
        let error = if text.is_empty() {
            format!(
                "provider turn failed ({}, {})",
                message["subtype"].as_str().unwrap_or("unknown"),
                message["terminal_reason"].as_str().unwrap_or("unknown")
            )
        } else {
            truncate_summary(text)
        };
        events.push(ProviderEvent::Event(EventKind::Error { message: error }));
    }
    let outcome = match (message["is_error"].as_bool(), message["subtype"].as_str()) {
        _ if deferred => TurnOutcome::Unknown,
        (Some(true), _) => TurnOutcome::Failed,
        (Some(false), Some("success")) if message["num_turns"] == 0 => TurnOutcome::Unknown,
        (Some(false), Some("success")) => TurnOutcome::Succeeded,
        (_, Some(s)) if s.starts_with("error_") => TurnOutcome::Failed,
        _ => TurnOutcome::Unknown,
    };
    state.review_required |= outcome == TurnOutcome::Unknown;
    events.push(ProviderEvent::TurnCompleted {
        turn_id: prompt.turn_id,
        usage: message.get("usage").cloned(),
        outcome,
    });
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use dgc_protocol::MAX_MESSAGE_BYTES;

    #[test]
    fn stale_permission_cancellation_is_dropped_after_interrupt() {
        let cancellation = || BufferedEvent {
            generation: 1,
            event: ProviderEvent::PermissionCancelled {
                provider_request_id: "request".into(),
            },
        };
        assert!(matches!(
            cancellation().into_event(1),
            Some(ProviderEvent::PermissionCancelled { .. })
        ));
        assert!(cancellation().into_event(2).is_none());
    }

    #[test]
    fn a_huge_assistant_text_is_split_into_bounded_events() {
        let text = "z".repeat(2 * 1024 * 1024);
        let message = serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": text}]}
        });
        let events = assistant_events(&message);
        assert!(events.len() >= 8, "{} events", events.len());
        let mut joined = String::new();
        for (n, event) in events.iter().enumerate() {
            let ProviderEvent::Event(kind @ EventKind::AssistantText { text, final_ }) = event
            else {
                panic!("unexpected event {event:?}");
            };
            let size = serde_json::to_vec(kind).expect("serialize").len();
            assert!(size < MAX_MESSAGE_BYTES / 2, "{size} bytes");
            assert_eq!(
                *final_,
                n + 1 == events.len(),
                "only the last chunk is final"
            );
            joined.push_str(text);
        }
        assert_eq!(joined, text);
    }

    fn reported_mode(event: Option<ProviderEvent>) -> Option<(String, bool)> {
        match event {
            Some(ProviderEvent::Event(EventKind::PermissionModeChanged { mode, auto_approve })) => {
                Some((mode, auto_approve))
            }
            None => None,
            Some(other) => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn a_status_before_the_first_init_sets_the_permission_mode_baseline() {
        let initial = || InitialPermissionMode {
            requested: "default".to_owned(),
            resumed: true,
        };
        let mode = |value: &str| serde_json::json!(value);

        // The same mode in the init after the status is not recorded twice,
        // even for a resumed process.
        let mut state = State {
            initial_mode: Some(initial()),
            ..State::default()
        };
        assert_eq!(
            reported_mode(state.update_permission_mode(&mode("plan"), false)),
            Some(("plan".to_owned(), false))
        );
        assert_eq!(
            reported_mode(state.update_permission_mode(&mode("plan"), true)),
            None
        );

        // An init that matches the requested mode still records the change
        // away from an auto-approve status, so the history is not stale.
        let mut state = State {
            initial_mode: Some(initial()),
            ..State::default()
        };
        assert_eq!(
            reported_mode(state.update_permission_mode(&mode("acceptEdits"), false)),
            Some(("acceptEdits".to_owned(), true))
        );
        assert_eq!(
            reported_mode(state.update_permission_mode(&mode("default"), true)),
            Some(("default".to_owned(), false))
        );
    }
}
