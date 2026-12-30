//! Per-agent actor: owns one live agent's provider session and queue, and
//! applies commands and provider events to the agent's state.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::ledger::Binding;
use dgc_protocol::event::{EventKind, TurnOutcome};
use dgc_protocol::ids::PermissionId;
use dgc_protocol::ids::TurnId;
use dgc_protocol::model::{
    Agent, AgentState, Decision, PendingPermission, PermissionKind, ProviderKind, Resolution,
    SendBehavior, SendOutcome,
};
use dgc_protocol::review::{TurnChange, TurnSnapshot};
use dgc_protocol::{MAX_ANSWER_BYTES, MAX_DENY_MESSAGE_BYTES, chunk_text, truncate_summary};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::{debug, warn};

use super::{
    AgentError, PendingEntry, ProviderTimeouts, QueueItem, SESSION_SHUTDOWN_GRACE, Shared, lock,
    provider, save_queue,
};
use crate::provider::{
    AgentSpec, BoxFut, McpLaunch, PermissionDetails, PermissionResponse, ProviderAdapter,
    ProviderError, ProviderEvent, ProviderSession,
};
use crate::time::now_rfc3339;

/// A request from the manager to a live agent's actor.
pub(super) enum Command {
    Send {
        text: String,
        behavior: SendBehavior,
        only_idle: bool,
        reply: oneshot::Sender<Result<super::receipt::Sent, AgentError>>,
    },
    Queue {
        action: super::queue::Action,
        reply: oneshot::Sender<Result<Value, AgentError>>,
    },
    Interrupt {
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    RespondPermission {
        id: PermissionId,
        response: PermissionResponse,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    Archive {
        reply: oneshot::Sender<Result<Agent, AgentError>>,
    },
    Shutdown {
        grace: Duration,
        reply: oneshot::Sender<()>,
    },
}

pub(super) enum Start {
    Create {
        review_guard: Option<(Box<dgc_protocol::model::Workspace>, String)>,
        prompt: String,
        turn_id: TurnId,
    },
    Resume,
    Hold,
    Review {
        turn_id: TurnId,
        workspace: Box<dgc_protocol::model::Workspace>,
        snapshot: String,
        prompt: String,
    },
}

enum Flow {
    Continue,
    Stop,
}

/// Await a provider call for at most `limit`.
async fn bounded<T>(
    limit: Duration,
    call: &'static str,
    future: BoxFut<'_, Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    timeout(limit, future)
        .await
        .unwrap_or(Err(ProviderError::TimedOut(call)))
}

/// Only these send_turn errors guarantee the provider did not accept the input.
fn not_accepted(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Protocol(_) | ProviderError::AmbiguousTurn | ProviderError::ExitedBeforeSend
    )
}

enum Input {
    Command(Option<Command>),
    Event(Option<ProviderEvent>),
}

/// What an actor starts from.
pub(super) struct Launch {
    pub(super) binding: Option<Binding>,
    pub(super) resumed: Option<(dgc_protocol::run::Attempt, dgc_protocol::ids::ResumeId)>,
    pub(super) adapter: Arc<dyn ProviderAdapter>,
    pub(super) agent: Agent,
    /// Workspace path.
    pub(super) cwd: PathBuf,
    pub(super) mcp: Option<McpLaunch>,
    pub(super) start: Start,
    pub(super) started: Option<oneshot::Sender<Result<(), AgentError>>>,
    pub(super) archive_when_done: bool,
    pub(super) queue: VecDeque<QueueItem>,
    pub(super) timeouts: ProviderTimeouts,
}

/// Start the provider session, send the first message, then serve commands
/// and provider events until the agent stops being live.
pub(super) async fn run_actor(
    shared: Arc<Shared>,
    launch: Launch,
    commands: mpsc::Receiver<Command>,
) {
    let Launch {
        binding,
        resumed,
        adapter,
        mut agent,
        cwd,
        mcp,
        start,
        started,
        archive_when_done,
        mut queue,
        timeouts,
    } = launch;
    let resume_session_id = match start {
        Start::Resume | Start::Hold | Start::Review { .. } => agent.provider_session_id.clone(),
        Start::Create { .. } => None,
    };
    let spec = AgentSpec {
        agent_id: agent.id.clone(),
        cwd,
        model: agent.model.clone(),
        effort: agent.labels.get("dgc.effort").cloned(),
        mode: agent.mode.clone(),
        resume_session_id,
        mcp,
    };
    let queue_path = shared.queue_path(&agent.id);
    let mut active = match &start {
        Start::Create { turn_id, .. } => Some(turn_id.clone()),
        Start::Resume | Start::Hold | Start::Review { .. } => None,
    };
    let startup = bounded(timeouts.start, "start", adapter.start(spec));
    // A follow-up shares only process accounting with its original attempt.
    // Never give it the original turn's completion binding.
    let tracked = resumed.map(|(a, id)| (a, Some(id))).or_else(|| {
        binding
            .as_ref()
            .filter(|b| b.worktree_run)
            .map(|b| (b.attempt.clone(), None))
    });
    let checkpoints = tracked.is_some()
        && agent
            .labels
            .get("dgc.checkpoints")
            .is_some_and(|v| v == "true");
    let result = if let Some((attempt, resume_id)) = tracked {
        let store = shared.store.clone();
        let observe = move |id: &dgc_protocol::ids::AgentId, spawn| {
            if *id == attempt.agent_id
                && store
                    .put_run_process(&crate::store::RunProcess {
                        agent_id: id.clone(),
                        attempt_id: attempt.id.clone(),
                        turn_id: attempt.turn_id.clone(),
                        resume_id: resume_id.clone(),
                        spawn,
                    })
                    .is_err()
            {
                warn!(agent_id=%id, "could not persist run process evidence");
            }
        };
        crate::spawn_registry::RUN_SPAWN
            .scope(Box::new(observe), startup)
            .await
    } else {
        startup.await
    };
    let session = match result {
        Ok(session) => session,
        Err(err) => {
            let outcome = if matches!(err, ProviderError::TimedOut(_)) {
                TurnOutcome::Unknown
            } else {
                TurnOutcome::Failed
            };
            end_turn(
                &shared,
                &agent,
                binding.as_ref(),
                &mut active,
                outcome,
                None,
            );
            if binding.is_none()
                && let Start::Create {
                    prompt,
                    review_guard: None,
                    ..
                } = start
            {
                queue.push_front(QueueItem::new(prompt, SendBehavior::Queue));
                if save_queue(&queue_path, &queue).is_err() {
                    warn!(agent_id = %agent.id, "could not persist initial prompt in agent queue");
                }
            }
            let message = truncate_summary(&err.to_string());
            shared.emit_or_warn(
                &agent.id,
                EventKind::Error {
                    message: message.clone(),
                },
            );
            agent.last_error = Some(message);
            shared.finish(&mut agent, AgentState::Failed);
            if let Some(started) = started {
                let _ = started.send(Err(provider(err)));
            }
            return;
        }
    };
    let mut actor = Actor {
        checkpoints,
        before: None,
        history: None,
        // Independent reviewers own no run slot, but their first answer must
        // remain attributable to exactly the review that the user requested.
        independent_review: matches!(
            &start,
            Start::Create {
                review_guard: Some(_),
                ..
            }
        ),
        binding,
        active,
        generation: Arc::new(()),
        shared,
        agent,
        session,
        queue,
        queue_path,
        timeouts,
        deferred_exit: None,
        wedged: None,
        archive_when_done,
    };
    // Finish optional observation *before* the dispatch and snapshot guards.
    // None inside Some means the observation failed. Never retry it between
    // a successful guard and the provider write.
    if matches!(&start, Start::Create { .. } | Start::Review { .. }) {
        actor.before = Some(actor.snapshot().await);
    }
    if let Some(binding) = &actor.binding {
        match binding.can_dispatch(&actor.shared) {
            Ok(true) => {}
            Ok(false) => {
                actor.end(TurnOutcome::Interrupted, None);
                actor.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
                actor.shared.finish(&mut actor.agent, AgentState::Stopped);
                return;
            }
            Err(_) => {
                actor
                    .fail("cannot verify attempt before dispatch".into())
                    .await;
                return;
            }
        }
    }
    let begun = match start {
        Start::Create {
            prompt,
            review_guard,
            ..
        } => {
            if let Some((workspace, snapshot)) = review_guard
                && !super::review::unchanged(&workspace, &snapshot).await
            {
                actor.end(TurnOutcome::Interrupted, None);
                Err(AgentError::InvalidState {
                    state: "diff changed, review again".into(),
                })
            } else {
                actor.send_recorded(&prompt).await.map(|()| true)
            }
        }
        Start::Resume | Start::Hold => actor.send_next_queued().await,
        Start::Review {
            turn_id,
            workspace,
            snapshot,
            prompt,
        } => {
            // Provider initialization can take a minute or change the checkout.
            // Compare again immediately before this session receives the draft.
            if !super::review::unchanged(&workspace, &snapshot).await {
                actor.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
                actor.shared.finish(&mut actor.agent, AgentState::Stopped);
                if let Some(reply) = started {
                    let _ = reply.send(Err(AgentError::InvalidState {
                        state: "diff changed, review again".into(),
                    }));
                }
                return;
            }
            match actor.record_turn_start(&prompt, SendBehavior::Queue, turn_id) {
                Ok(()) => actor.send_recorded(&prompt).await.map(|()| true),
                Err(err) => Err(err),
            }
        }
    };
    match begun {
        Ok(true) => {
            if let Some(binding) = &actor.binding {
                match binding.running(&actor.shared) {
                    Ok(true) => {}
                    Ok(false) => {
                        actor.end(TurnOutcome::Interrupted, None);
                        actor.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
                        actor.shared.finish(&mut actor.agent, AgentState::Stopped);
                        return;
                    }
                    Err(_) => {
                        binding.lost(&actor.shared);
                        actor.fail("cannot record attempt start".into()).await;
                        return;
                    }
                }
                if actor.store_live_state(AgentState::Running).is_err() {
                    actor.fail("cannot persist running agent".into()).await;
                    return;
                }
            } else {
                actor.set_state(AgentState::Running);
            }
        }
        Ok(false) => actor.set_state(AgentState::Idle),
        Err(err) => {
            let message = match &err {
                AgentError::Provider(message) => message.clone(),
                _ => err.to_string(),
            };
            actor.fail(message).await;
            if let Some(started) = started {
                let _ = started.send(Err(err));
            }
            return;
        }
    }
    if let Some(started) = started {
        let _ = started.send(Ok(()));
    }
    actor.run(commands).await;
}

// Consume the ID exactly once. A stop persisted before completion wins,
// even if the provider event beat the shutdown command to the actor.
// Return the outcome actually recorded, including any ledger override.
fn end_turn(
    shared: &Shared,
    agent: &Agent,
    binding: Option<&Binding>,
    active: &mut Option<TurnId>,
    mut outcome: TurnOutcome,
    usage: Option<Value>,
) -> Option<TurnOutcome> {
    let turn_id = active.take()?;
    if let Some(binding) = binding {
        outcome = binding
            .finish(shared, &turn_id, outcome)
            .unwrap_or_else(|_| {
                binding.lost(shared);
                TurnOutcome::Unknown
            });
    }
    if shared
        .emit_for(
            &agent.id,
            EventKind::TurnCompleted { outcome, usage },
            Some(turn_id),
        )
        .is_err()
    {
        warn!(agent_id=%agent.id,"could not record turn outcome");
        return None;
    }
    Some(outcome)
}

const OUTCOME_WRITE_FAILED: &str = "could not record turn outcome; review required before resuming";

struct Actor {
    checkpoints: bool,
    before: Option<Option<TurnSnapshot>>,
    history: Option<TurnChange>,
    independent_review: bool,
    active: Option<TurnId>,
    binding: Option<Binding>,
    generation: Arc<()>,
    shared: Arc<Shared>,
    agent: Agent,
    session: Box<dyn ProviderSession>,
    queue: VecDeque<QueueItem>,
    queue_path: PathBuf,
    timeouts: ProviderTimeouts,
    /// An exit seen while draining events after an interrupt; handled by
    /// the main loop before anything else.
    deferred_exit: Option<(bool, String)>,
    /// A fatal session or queue error to apply after answering the current command.
    wedged: Option<String>,
    /// Disabled for an unsuccessful or interrupted scheduled turn.
    archive_when_done: bool,
}

impl Actor {
    async fn snapshot(&mut self) -> Option<TurnSnapshot> {
        let ws = self
            .shared
            .store
            .get_workspace(&self.agent.workspace_id)
            .ok()??;
        let enabled = ws.owned && self.checkpoints;
        super::review::turn_snapshot(&ws, enabled).await
    }

    fn save_change(&self, change: TurnChange) {
        if self
            .shared
            .store
            .put_change(&self.agent.id, change)
            .is_err()
        {
            warn!(agent_id = %self.agent.id, "could not save turn history");
        }
    }

    fn end(&mut self, outcome: TurnOutcome, usage: Option<Value>) -> Option<TurnOutcome> {
        let result = end_turn(
            &self.shared,
            &self.agent,
            self.binding.as_ref(),
            &mut self.active,
            outcome,
            usage,
        );
        if let Some(mut change) = self.history.take() {
            change.outcome = result;
            self.save_change(change);
        }
        result
    }

    async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        loop {
            if let Some((success, stderr_tail)) = self.deferred_exit.take() {
                self.exited(success, stderr_tail).await;
                break;
            }
            if self.agent.stop_when_idle
                && self.agent.state == AgentState::Idle
                && self.queue.is_empty()
                && commands.is_empty()
                && !self.has_pending()
            {
                let clean = self.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
                self.shared.finish_with_archive(
                    &mut self.agent,
                    AgentState::Stopped,
                    clean && self.archive_when_done,
                );
                break;
            }
            // Biased toward provider events: events already buffered are
            // applied before a command that arrived after them.
            let input = tokio::select! {
                biased;
                event = self.session.events().recv() => Input::Event(event),
                command = commands.recv() => Input::Command(command),
            };
            let mut flow = match input {
                Input::Command(Some(command)) => self.handle_command(command).await,
                // Unreachable while `Shared::live` holds the sender; stop quietly.
                Input::Command(None) => {
                    self.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
                    Flow::Stop
                }
                Input::Event(Some(event)) => self.handle_event(event).await,
                Input::Event(None) => self.exited(false, String::new()).await,
            };
            if matches!(flow, Flow::Continue)
                && let Some(message) = self.wedged.take()
            {
                flow = self.fail(message).await;
            }
            if matches!(flow, Flow::Stop) {
                break;
            }
        }
    }

    /// Fail the actor on a timeout or loss of turn identity.
    fn note<T>(&mut self, result: Result<T, ProviderError>) -> Result<T, ProviderError> {
        if let Err(err @ (ProviderError::TimedOut(_) | ProviderError::AmbiguousTurn)) = &result {
            self.wedged = Some(err.to_string());
        }
        result
    }

    // Publish the actor's state independently of storage success. Final
    // transitions remove the entry under the same lock in Shared::finish.
    fn store_live_state(&mut self, state: AgentState) -> Result<(), AgentError> {
        if let Some(entry) = lock(&self.shared.live).get_mut(&self.agent.id) {
            entry.state = state;
        }
        self.shared.store_state(&mut self.agent, state)
    }

    fn set_state(&mut self, state: AgentState) {
        if self.agent.state == state {
            return;
        }
        if let Err(err) = self.store_live_state(state) {
            warn!(agent_id = %self.agent.id, ?state, error = %err, "could not store agent state");
        }
        debug!(agent_id = %self.agent.id, ?state, "agent state changed");
    }

    /// Record a message merged into the running turn.
    fn record_user(&self, text: String, behavior: SendBehavior) {
        if let Err(err) =
            self.shared
                .emit_user(&self.agent.id, &text, behavior, self.active.clone())
        {
            warn!(agent_id = %self.agent.id, error = %err, "could not record agent event");
        }
    }

    /// Publish the turn ID before calling the provider. Recovery must be able
    /// to identify an in-flight send even if its reply never arrives.
    fn record_turn_start(
        &mut self,
        text: &str,
        behavior: SendBehavior,
        turn: TurnId,
    ) -> Result<(), AgentError> {
        self.active = Some(turn.clone());
        let recorded = self
            .shared
            .emit_turn_start(&self.agent.id, turn, text, behavior)
            .and_then(|()| {
                // A slow acknowledgement must not look like a settled agent
                // or a permission that has already been cancelled.
                if matches!(
                    self.agent.state,
                    AgentState::Idle | AgentState::WaitingPermission
                ) {
                    self.store_live_state(AgentState::Running)?;
                }
                Ok(())
            });
        if let Err(err) = recorded {
            self.end(TurnOutcome::Failed, None);
            self.wedged = Some("could not record turn before sending".into());
            return Err(err);
        }
        Ok(())
    }

    async fn send_active(&mut self, text: &str) -> Result<(), ProviderError> {
        if let Some(turn_id) = self.active.clone() {
            let before = match self.before.take() {
                Some(snapshot) => snapshot,
                None => self.snapshot().await,
            };
            let change = TurnChange {
                turn_id,
                started_at: now_rfc3339(),
                before,
                after: None,
                outcome: None,
            };
            self.history = Some(change);
        }
        let sent = bounded(
            self.timeouts.call,
            "send_user",
            self.session.send_turn(self.active.clone(), text),
        )
        .await;
        // Keep optional persistence outside the snapshot guard / send window.
        if sent.is_ok()
            && let Some(change) = &self.history
        {
            self.save_change(change.clone());
        }
        sent
    }

    async fn send_recorded(&mut self, text: &str) -> Result<(), AgentError> {
        if let Err(err) = self.send_active(text).await {
            self.archive_when_done = false;
            let recorded = self.end(
                if not_accepted(&err) {
                    TurnOutcome::Failed
                } else {
                    TurnOutcome::Unknown
                },
                None,
            );
            // A rejected request leaves a usable session. After transport
            // loss, another send could overlap a turn that actually started.
            if self.agent.state == AgentState::Running {
                if recorded.is_none() {
                    self.wedged = Some(OUTCOME_WRITE_FAILED.into());
                } else if matches!(err, ProviderError::Protocol(_)) {
                    self.set_state(AgentState::Idle);
                } else {
                    self.wedged = Some(err.to_string());
                }
            }
            return Err(provider(err));
        }
        Ok(())
    }

    async fn send_new_turn(
        &mut self,
        text: &str,
        behavior: SendBehavior,
    ) -> Result<(), AgentError> {
        self.record_turn_start(text, behavior, TurnId::generate())?;
        self.send_recorded(text).await
    }

    fn has_pending(&self) -> bool {
        lock(&self.shared.permissions).values().any(|entry| {
            entry.permission.agent_id == self.agent.id
                && Arc::ptr_eq(&entry.generation, &self.generation)
        })
    }

    async fn shutdown_session(&mut self, grace: Duration) -> bool {
        match timeout(grace, self.session.shutdown()).await {
            Ok(Ok(())) => {
                if let Some(binding) = &self.binding {
                    binding.stopped(&self.shared);
                }
                return true;
            }
            Ok(Err(_)) => warn!(agent_id = %self.agent.id, "provider shutdown failed"),
            Err(_) => warn!(agent_id = %self.agent.id, "provider shutdown timed out"),
        }
        false
    }

    /// Mark the agent failed with `message` (also recorded as an `error`
    /// event). The queue stays persisted for a later resume.
    async fn fail(&mut self, message: String) -> Flow {
        self.end(TurnOutcome::Unknown, None);
        let message = truncate_summary(&message);
        self.shared.emit_or_warn(
            &self.agent.id,
            EventKind::Error {
                message: message.clone(),
            },
        );
        self.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
        self.shared.cancel_pending(&self.agent.id);
        self.agent.last_error = Some(message);
        self.shared.finish(&mut self.agent, AgentState::Failed);
        Flow::Stop
    }

    /// Record the attempted turn before removing the only queued copy. A
    /// crash after dequeue leaves an identifiable turn for startup recovery,
    /// never an accepted prompt that resume would dispatch a second time.
    async fn send_next_queued(&mut self) -> Result<bool, AgentError> {
        if self.queue.front().is_some_and(|i| i.held) {
            return Ok(false);
        }
        let Some(item) = self.queue.pop_front() else {
            return Ok(false);
        };
        self.record_turn_start(&item.text, item.behavior, TurnId::generate())?;
        if let Err(err) = save_queue(&self.queue_path, &self.queue) {
            self.end(TurnOutcome::Failed, None);
            return Err(err);
        }
        if let Err(err) = self.send_active(&item.text).await {
            // Only restore a rejected request or a send blocked before the
            // write. Transport errors can also mean the reply was lost.
            if not_accepted(&err) {
                self.queue.push_front(item);
                let restored = save_queue(&self.queue_path, &self.queue);
                self.end(TurnOutcome::Failed, None);
                if restored.is_err() {
                    return Err(AgentError::Storage(format!(
                        "could not restore unsent input. Check logs and queue.json before resuming. {err}"
                    )));
                }
            }
            return Err(provider(err));
        }
        Ok(true)
    }

    /// Drop every queued message (an interrupt cancels what was lined up
    /// behind the interrupted turn): persist the empty queue, then record one
    /// `QueueDiscarded` event per message (split like `UserMessage`).
    fn discard_queue(&mut self) -> Result<(), AgentError> {
        if self.queue.is_empty() {
            return Ok(());
        }
        if save_queue(&self.queue_path, &VecDeque::new()).is_err() {
            let message =
                "turn interrupted but queue discard failed. Check queue.json before resuming";
            self.wedged = Some(message.into());
            return Err(AgentError::Storage(message.into()));
        }
        let discarded = std::mem::take(&mut self.queue);
        debug!(agent_id = %self.agent.id, count = discarded.len(), "discarded queued messages");
        for item in discarded {
            for text in chunk_text(&item.text) {
                self.shared.emit_or_warn(
                    &self.agent.id,
                    EventKind::QueueDiscarded {
                        text,
                        behavior: item.behavior,
                    },
                );
            }
        }
        Ok(())
    }

    async fn handle_command(&mut self, command: Command) -> Flow {
        match command {
            Command::Send {
                text,
                behavior,
                only_idle,
                reply,
            } => {
                let result = if only_idle && self.agent.state != AgentState::Idle {
                    Err(AgentError::state(self.agent.state))
                } else {
                    self.send(text, behavior).await.map(|outcome| {
                        let queued = outcome == SendOutcome::Queued;
                        super::receipt::Sent {
                            message_id: if queued {
                                self.queue.back().and_then(|item| item.id.clone())
                            } else {
                                None
                            },
                            turn_id: if queued { None } else { self.active.clone() },
                            outcome,
                        }
                    })
                };
                let _ = reply.send(result);
                Flow::Continue
            }
            Command::Queue { action, reply } => {
                if matches!(action, super::queue::Action::Release) {
                    if self.agent.state != AgentState::Idle
                        || !self.queue.front().is_some_and(|i| i.held)
                    {
                        let _ = reply.send(Err(AgentError::InvalidState {
                            state: "release needs an idle agent with held input".into(),
                        }));
                        return Flow::Continue;
                    }
                    for item in &mut self.queue {
                        item.held = false;
                    }
                    match self.send_next_queued().await {
                        Ok(true) => {
                            self.set_state(AgentState::Running);
                            let _ = reply.send(Ok(serde_json::json!({"released":true})));
                        }
                        Ok(false) => {
                            let _ = reply.send(Err(AgentError::NotFound("message")));
                        }
                        Err(err) => {
                            let reason = err.to_string();
                            let _ = reply.send(Err(err));
                            return self.fail(reason).await;
                        }
                    }
                } else {
                    let _ = reply.send(super::queue::apply(
                        &self.shared,
                        &self.agent,
                        &mut self.queue,
                        action,
                    ));
                }
                Flow::Continue
            }
            Command::Interrupt { reply } => {
                let _ = reply.send(self.interrupt().await);
                Flow::Continue
            }
            Command::RespondPermission {
                id,
                response,
                reply,
            } => {
                let _ = reply.send(self.respond_permission(id, response).await);
                Flow::Continue
            }
            Command::Archive { reply } => {
                self.end(TurnOutcome::Interrupted, None);
                self.shutdown_session(SESSION_SHUTDOWN_GRACE).await;
                self.shared.cancel_pending(&self.agent.id);
                let result = self.shared.archive_live(&mut self.agent);
                let _ = reply.send(result.map(|()| self.agent.clone()));
                Flow::Stop
            }
            Command::Shutdown { grace, reply } => {
                self.end(TurnOutcome::Interrupted, None);
                self.shutdown_session(grace).await;
                self.shared.cancel_pending(&self.agent.id);
                self.shared.finish(&mut self.agent, AgentState::Stopped);
                let _ = reply.send(());
                Flow::Stop
            }
        }
    }

    async fn send(
        &mut self,
        text: String,
        behavior: SendBehavior,
    ) -> Result<SendOutcome, AgentError> {
        if self.binding.is_some() || self.independent_review {
            return Err(AgentError::InvalidState {
                state: "single_turn_attempt".into(),
            });
        }
        if self.queue.front().is_some_and(|i| i.held) {
            return Err(AgentError::InvalidState {
                state: "queue held; release or cancel pending messages".into(),
            });
        }
        match self.agent.state {
            AgentState::Idle => {
                self.send_new_turn(&text, behavior).await?;
                Ok(SendOutcome::Sent)
            }
            AgentState::Running | AgentState::WaitingPermission => match behavior {
                SendBehavior::Queue => {
                    if self
                        .shared
                        .max_queued_messages
                        .is_some_and(|limit| self.queue.len() >= limit)
                    {
                        return Err(AgentError::InvalidState {
                            state: "queue_limit_reached".into(),
                        });
                    }
                    self.queue.push_back(QueueItem::new(text, behavior));
                    if let Err(err) = save_queue(&self.queue_path, &self.queue) {
                        self.queue.pop_back();
                        return Err(err);
                    }
                    Ok(SendOutcome::Queued)
                }
                SendBehavior::Steer => {
                    let steered =
                        bounded(self.timeouts.call, "steer", self.session.steer(&text)).await;
                    if self.note(steered).map_err(provider)? {
                        self.record_user(text, behavior);
                        Ok(SendOutcome::Steered)
                    } else {
                        self.interrupt_and_send(text, behavior).await
                    }
                }
                SendBehavior::Interrupt => self.interrupt_and_send(text, behavior).await,
            },
            state => Err(AgentError::state(state)),
        }
    }

    async fn interrupt_and_send(
        &mut self,
        text: String,
        behavior: SendBehavior,
    ) -> Result<SendOutcome, AgentError> {
        self.interrupt_session().await?;
        if self.deferred_exit.is_some() {
            self.set_state(AgentState::Idle);
            return Err(provider(ProviderError::Exited));
        }
        self.send_new_turn(&text, behavior).await?;
        Ok(SendOutcome::InterruptedAndSent)
    }

    /// Interrupt the provider, then apply what it emitted before the
    /// interrupt returned. Turn-ending and permission events in that buffer
    /// belong to the interrupted turn: `TurnCompleted` is recorded without a
    /// transition and permission requests are dropped. An exit is deferred to
    /// the main loop.
    async fn interrupt_session(&mut self) -> Result<(), AgentError> {
        let interrupted = bounded(self.timeouts.call, "interrupt", self.session.interrupt()).await;
        if let Err(err) = self.note(interrupted) {
            if matches!(err, ProviderError::AmbiguousTurn) {
                return Err(provider(err));
            }
            self.shared.cancel_pending(&self.agent.id);
            self.shared.emit_or_warn(
                &self.agent.id,
                EventKind::Error {
                    message: "interrupt_failed".to_owned(),
                },
            );
            self.set_state(AgentState::Running);
            return Err(provider(err));
        }
        let mut outcome = TurnOutcome::Interrupted;
        let mut interrupted_usage = None;
        for event in self.session.drain_interrupt_events() {
            match event {
                ProviderEvent::AmbiguousTurn => {
                    return self
                        .note(Err(ProviderError::AmbiguousTurn))
                        .map_err(provider);
                }
                ProviderEvent::TurnCompleted {
                    turn_id,
                    usage,
                    outcome: result,
                } => {
                    // A completion can beat the interrupt reply. An unknown
                    // result for this turn still requires review.
                    if turn_id == self.active {
                        interrupted_usage = usage;
                        if result == TurnOutcome::Unknown {
                            outcome = result;
                        }
                    }
                }
                ProviderEvent::PermissionRequested { .. }
                | ProviderEvent::PermissionCancelled { .. } => {
                    debug!(agent_id = %self.agent.id, "dropped permission request of interrupted turn");
                }
                ProviderEvent::SessionStarted { session_id } => self.session_started(session_id),
                ProviderEvent::Event(kind) => self.shared.emit_or_warn(&self.agent.id, kind),
                ProviderEvent::Exited {
                    success,
                    stderr_tail,
                } => {
                    self.deferred_exit = Some((success, stderr_tail));
                    break;
                }
            }
        }
        let had_turn = self.active.is_some();
        let recorded = self.end(outcome, interrupted_usage);
        // The provider already stopped this turn. Honor the requested queue
        // discard even if we cannot record the interruption.
        self.archive_when_done = false;
        self.shared.cancel_pending(&self.agent.id);
        self.discard_queue()?;
        if had_turn && recorded.is_none() {
            self.wedged = Some(OUTCOME_WRITE_FAILED.into());
            return Err(AgentError::Storage(OUTCOME_WRITE_FAILED.into()));
        }
        if recorded == Some(TurnOutcome::Unknown) {
            return self
                .note(Err(ProviderError::AmbiguousTurn))
                .map_err(provider);
        }
        let events = self.session.events();
        if events.is_closed() && events.is_empty() {
            self.deferred_exit = Some((false, String::new()));
        }
        Ok(())
    }

    async fn interrupt(&mut self) -> Result<(), AgentError> {
        match self.agent.state {
            AgentState::Running | AgentState::WaitingPermission => {
                self.interrupt_session().await?;
                self.set_state(AgentState::Idle);
                Ok(())
            }
            state => Err(AgentError::state(state)),
        }
    }

    async fn respond_permission(
        &mut self,
        id: PermissionId,
        mut response: PermissionResponse,
    ) -> Result<(), AgentError> {
        if self.agent.provider == ProviderKind::Claude
            && response.decision == Decision::Deny
            && response
                .message
                .as_ref()
                .is_some_and(|text| text.trim().is_empty())
        {
            response.message = None;
        }
        let (request_id, validation) = {
            let pending = lock(&self.shared.permissions);
            let entry = pending
                .get(&id)
                .filter(|entry| {
                    entry.permission.agent_id == self.agent.id
                        && Arc::ptr_eq(&entry.generation, &self.generation)
                })
                .ok_or(AgentError::NotFound("permission"))?;
            (
                entry.provider_request_id.clone(),
                validate_permission_response(self.agent.provider, &entry.permission, &response),
            )
        };
        if !self.session.permission_is_pending(&request_id) {
            self.resolve_permission(id, Resolution::Cancelled);
            return Err(AgentError::NotFound("permission"));
        }
        validation.map_err(|message| AgentError::InvalidParams(message.to_owned()))?;
        let decision = response.decision;
        let responded = bounded(
            self.timeouts.call,
            "respond_permission",
            self.session.respond_permission(&request_id, response),
        )
        .await;
        match self.note(responded) {
            Ok(()) => self.resolve_permission(id, Resolution::Decided(decision)),
            Err(ProviderError::PermissionNotFound) => {
                self.resolve_permission(id, Resolution::Cancelled);
                return Err(AgentError::NotFound("permission"));
            }
            Err(err) => return Err(provider(err)),
        }
        Ok(())
    }

    fn resolve_permission(&mut self, id: PermissionId, resolution: Resolution) {
        if lock(&self.shared.permissions).remove(&id).is_none() {
            return;
        }
        self.shared.emit_or_warn(
            &self.agent.id,
            EventKind::PermissionResolved { id, resolution },
        );
        if self.agent.state == AgentState::WaitingPermission && !self.has_pending() {
            self.set_state(AgentState::Running);
        }
    }

    async fn handle_event(&mut self, event: ProviderEvent) -> Flow {
        match event {
            ProviderEvent::SessionStarted { session_id } => {
                self.session_started(session_id);
                Flow::Continue
            }
            ProviderEvent::Event(kind) => {
                if matches!(&kind, EventKind::Error { .. }) {
                    self.archive_when_done = false;
                }
                self.shared.emit_or_warn(&self.agent.id, kind);
                Flow::Continue
            }
            ProviderEvent::PermissionRequested {
                provider_request_id,
                kind,
                summary,
                raw,
                details,
            } => {
                if self.session.permission_is_pending(&provider_request_id) {
                    self.request_permission(provider_request_id, kind, summary, raw, details);
                }
                Flow::Continue
            }
            ProviderEvent::PermissionCancelled {
                provider_request_id,
            } => {
                let id = lock(&self.shared.permissions)
                    .iter()
                    .find_map(|(id, entry)| {
                        (entry.permission.agent_id == self.agent.id
                            && Arc::ptr_eq(&entry.generation, &self.generation)
                            && entry.provider_request_id == provider_request_id)
                            .then(|| id.clone())
                    });
                if let Some(id) = id {
                    self.resolve_permission(id, Resolution::Cancelled);
                }
                Flow::Continue
            }
            ProviderEvent::AmbiguousTurn => {
                self.fail(ProviderError::AmbiguousTurn.to_string()).await
            }
            ProviderEvent::TurnCompleted {
                turn_id,
                usage,
                outcome,
            } => {
                if turn_id.is_none() || self.active != turn_id {
                    return Flow::Continue;
                }
                if outcome != TurnOutcome::Succeeded {
                    self.archive_when_done = false;
                }
                self.turn_completed(usage, outcome).await
            }
            ProviderEvent::Exited {
                success,
                stderr_tail,
            } => self.exited(success, stderr_tail).await,
        }
    }

    fn session_started(&mut self, session_id: String) {
        if self.agent.provider_session_id.as_deref() != Some(session_id.as_str()) {
            self.agent.provider_session_id = Some(session_id);
            if let Err(err) = self.shared.put_agent(&self.agent) {
                warn!(agent_id = %self.agent.id, error = %err, "could not store session id");
            }
        }
    }

    fn request_permission(
        &mut self,
        provider_request_id: String,
        kind: PermissionKind,
        summary: String,
        raw: Value,
        details: PermissionDetails,
    ) {
        let mut permission = PendingPermission::new(
            PermissionId::generate(),
            self.agent.id.clone(),
            kind,
            summary,
            raw,
            now_rfc3339(),
        );
        permission.session_scope = details.session_scope;
        permission.questions = details.questions;
        permission.body = details.body;
        permission.body_truncated = details.body_truncated;
        permission.plan_file_path = details.plan_file_path;
        lock(&self.shared.permissions).insert(
            permission.id.clone(),
            PendingEntry {
                generation: self.generation.clone(),
                permission: permission.clone(),
                provider_request_id,
            },
        );
        debug!(agent_id = %self.agent.id, permission_id = %permission.id, "permission requested");
        self.shared.emit_or_warn(
            &self.agent.id,
            EventKind::PermissionRequested { permission },
        );
        self.set_state(AgentState::WaitingPermission);
    }

    async fn turn_completed(&mut self, usage: Option<Value>, outcome: TurnOutcome) -> Flow {
        if self.active.is_none() {
            return Flow::Continue;
        }
        // Withdrawal must not wait for checkout I/O. Shutdown and interrupt
        // paths deliberately leave the final observation absent.
        self.shared.cancel_pending(&self.agent.id);
        let after = self.snapshot().await;
        if let Some(change) = &mut self.history {
            change.after = after;
        }
        let Some(outcome) = self.end(outcome, usage) else {
            return self.fail(OUTCOME_WRITE_FAILED.into()).await;
        };
        if outcome == TurnOutcome::Unknown {
            return self.fail(ProviderError::AmbiguousTurn.to_string()).await;
        }
        if !matches!(
            self.agent.state,
            AgentState::Running | AgentState::WaitingPermission
        ) {
            return Flow::Continue;
        }
        match self.send_next_queued().await {
            Ok(true) => {
                self.set_state(AgentState::Running);
                Flow::Continue
            }
            Ok(false) => {
                self.set_state(AgentState::Idle);
                Flow::Continue
            }
            Err(err) => self.fail(err.to_string()).await,
        }
    }

    /// The provider ended on its own: the agent failed. The message is the
    /// stderr tail when there is one.
    async fn exited(&mut self, success: bool, stderr_tail: String) -> Flow {
        let message = if stderr_tail.trim().is_empty() {
            format!("provider exited unexpectedly (success: {success})")
        } else {
            stderr_tail
        };
        self.fail(message).await
    }
}

fn validate_permission_response(
    provider: ProviderKind,
    permission: &PendingPermission,
    response: &PermissionResponse,
) -> Result<(), &'static str> {
    if let Some(message) = &response.message {
        if provider != ProviderKind::Claude || response.decision != Decision::Deny {
            return Err("only a Claude denial can include a message");
        }
        if message.len() > MAX_DENY_MESSAGE_BYTES {
            return Err("denial message is too long");
        }
    }
    if response.answers.is_some()
        && (permission.kind != PermissionKind::Question || response.decision != Decision::Allow)
    {
        return Err("answers require a one-time question response");
    }
    let questions =
        if permission.kind == PermissionKind::Question && response.decision != Decision::Deny {
            Some(
                permission
                    .questions
                    .as_deref()
                    .ok_or("this question cannot be answered through dgc; deny it")?,
            )
        } else {
            None
        };
    if response.decision == Decision::AllowForSession
        && matches!(
            permission.kind,
            PermissionKind::Plan | PermissionKind::Question
        )
    {
        return Err("questions and plans cannot be approved for the session");
    }
    if response.decision == Decision::AllowForSession && !permission.session_scope {
        return Err("session approval unavailable for this request; use a one-time decision");
    }
    let Some(questions) = questions else {
        return Ok(());
    };

    let answers = response
        .answers
        .as_deref()
        .ok_or("this request is a question; answer it with dgc permit answer")?;
    if answers.len() != questions.len() {
        return Err("provide one answer for each question");
    }
    for (answer, question) in answers.iter().zip(questions) {
        if answer
            .other
            .as_ref()
            .is_some_and(|text| text.len() > MAX_ANSWER_BYTES || text.trim().is_empty())
        {
            return Err("free-text answers must be non-empty and within the size limit");
        }
        let count = answer.labels.len() + usize::from(answer.other.is_some());
        if count == 0 || (!question.multi_select && count != 1) {
            return Err("invalid number of selections for the question");
        }
        if answer.labels.len() > question.options.len()
            || answer.labels.iter().enumerate().any(|(i, label)| {
                answer.labels[..i].contains(label)
                    || !question.options.iter().any(|option| option.label == *label)
            })
        {
            return Err("select unique labels from the question's options");
        }
    }
    Ok(())
}
