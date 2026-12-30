//! Only the daemon holding the instance lock writes runs. Each mutation
//! replaces one complete record. Lock order: live -> ledger, never across await.
use super::{
    AgentError, AgentManager, Command, CreateOptions, SESSION_SHUTDOWN_GRACE, Shared, lock,
};
use dgc_protocol::event::TurnOutcome;
use dgc_protocol::ids::{AgentId, AttemptId, ResumeId, RunId, TaskId, TurnId};
use dgc_protocol::methods::AgentCreateParams;
use dgc_protocol::run::{Attempt, AttemptState, Run, Task};
use tokio::sync::oneshot;

#[derive(Clone)]
pub(super) struct Binding {
    pub run_id: RunId,
    pub attempt: Attempt,
    pub worktree_run: bool,
}

fn reserved() -> Attempt {
    Attempt {
        failure_stage: None,
        id: AttemptId::generate(),
        agent_id: AgentId::generate(),
        turn_id: TurnId::generate(),
        state: AttemptState::Reserved,
        stop_requested: false,
        stop_confirmed: false,
    }
}

fn invalid(state: &str) -> AgentError {
    AgentError::InvalidState {
        state: state.to_owned(),
    }
}

pub(super) fn unavailable(_: crate::store::StoreError) -> AgentError {
    // Deserialization errors can contain prompt fragments.
    AgentError::Storage("run ledger unavailable".into())
}

impl Shared {
    fn read_run(&self, id: &RunId) -> Result<Run, AgentError> {
        let run = self
            .store
            .get_run(id)
            .map_err(unavailable)?
            .ok_or(AgentError::NotFound("run"))?;
        if run.id != *id {
            return Err(invalid("run_id_mismatch"));
        }
        Ok(run)
    }

    pub(super) fn change_attempt<T>(
        &self,
        run_id: &RunId,
        id: &AttemptId,
        change: impl FnOnce(&mut Attempt) -> Result<T, AgentError>,
    ) -> Result<T, AgentError> {
        let _guard = lock(&self.ledger);
        let mut run = self.read_run(run_id)?;
        let current = run
            .tasks
            .iter_mut()
            .filter_map(|task| task.attempts.last_mut())
            .find(|a| a.id == *id)
            .ok_or(AgentError::NotFound("current attempt"))?;
        let before = current.clone();
        let result = change(current)?;
        if *current != before {
            self.store.put_run(&run).map_err(unavailable)?;
        }
        Ok(result)
    }

    pub(super) fn recover_runs(
        &self,
        recovery: &super::workflow::Recovery,
    ) -> Result<(), AgentError> {
        let _guard = lock(&self.ledger);
        for mut run in self.store.list_runs().map_err(unavailable)? {
            let mut changed = false;
            for a in run
                .tasks
                .iter_mut()
                .filter_map(|task| task.attempts.last_mut())
            {
                if run.origin.is_some() && a.state == AttemptState::Reserved {
                    if recovery.contains(&run.id, &a.id) {
                        continue;
                    }
                    // No confirmed daemon plan owns this ticket.
                    a.state = AttemptState::Finished {
                        outcome: TurnOutcome::Interrupted,
                    };
                    a.stop_confirmed = true;
                    changed = true;
                } else if matches!(a.state, AttemptState::Starting | AttemptState::Running) {
                    a.state = AttemptState::NeedsReview;
                    changed = true;
                }
            }
            if changed {
                self.store.put_run(&run).map_err(unavailable)?;
            }
        }
        Ok(())
    }
}

impl Binding {
    fn update<T>(
        &self,
        shared: &Shared,
        change: impl FnOnce(&mut Attempt) -> T,
    ) -> Result<T, AgentError> {
        shared.change_attempt(&self.run_id, &self.attempt.id, |a| {
            if a.agent_id != self.attempt.agent_id || a.turn_id != self.attempt.turn_id {
                return Err(invalid("attempt_target_changed"));
            }
            Ok(change(a))
        })
    }

    pub(super) fn can_dispatch(&self, shared: &Shared) -> Result<bool, AgentError> {
        self.update(shared, |a| {
            a.state == AttemptState::Starting && !a.stop_requested
        })
    }

    pub(super) fn running(&self, shared: &Shared) -> Result<bool, AgentError> {
        self.update(shared, |a| {
            if a.state != AttemptState::Starting || a.stop_requested {
                return false;
            }
            a.state = AttemptState::Running;
            true
        })
    }

    pub(super) fn finish(
        &self,
        shared: &Shared,
        turn: &TurnId,
        outcome: TurnOutcome,
    ) -> Result<TurnOutcome, AgentError> {
        if *turn != self.attempt.turn_id {
            return Err(invalid("wrong_turn"));
        }
        self.update(shared, |a| {
            let result = match a.state {
                AttemptState::Starting | AttemptState::Running if a.stop_requested => {
                    TurnOutcome::Interrupted
                }
                AttemptState::Running => outcome,
                AttemptState::Starting if outcome == TurnOutcome::Failed => TurnOutcome::Failed,
                _ => TurnOutcome::Unknown,
            };
            if matches!(a.state, AttemptState::Starting | AttemptState::Running) {
                a.state = if result == TurnOutcome::Unknown {
                    AttemptState::NeedsReview
                } else {
                    AttemptState::Finished { outcome: result }
                };
            }
            result
        })
    }

    /// A dropped actor, timeout or failed write is never evidence of success.
    pub(super) fn lost(&self, shared: &Shared) {
        if self
            .update(shared, |a| {
                if matches!(a.state, AttemptState::Starting | AttemptState::Running) {
                    a.state = AttemptState::NeedsReview;
                }
            })
            .is_err()
        {
            tracing::warn!(agent_id=%self.attempt.agent_id,"cannot record uncertain attempt");
        }
    }

    pub(super) fn stopped(&self, shared: &Shared) {
        // A successful session shutdown may have reaped only the leader.
        if self.worktree_run && !shared.stop_evidence(&self.attempt, None) {
            return;
        }
        if self.update(shared, |a| a.stop_confirmed = true).is_err() {
            tracing::warn!(agent_id=%self.attempt.agent_id,"cannot confirm attempt shutdown");
        }
    }
}

/// Both checks must positively report absence. PID reuse, permission
/// failures and a group that outlives its leader all keep the slot occupied.
/// These probes never deliver a signal or try to stop a recycled PID.
fn process_gone(pid: libc::pid_t) -> bool {
    if pid <= 1 {
        return false;
    }
    [pid, -pid].into_iter().all(|target| {
        // SAFETY: signal 0 only probes the process or its process group.
        unsafe {
            libc::kill(target, 0) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    })
}

impl Shared {
    fn stop_evidence(&self, a: &Attempt, resume_id: Option<&ResumeId>) -> bool {
        use crate::spawn_registry::ProviderSpawn;
        let Ok(Some(record)) = self.store.run_process(&a.agent_id) else {
            return false;
        };
        if record.resume_id.as_ref() != resume_id
            || record.agent_id != a.agent_id
            || record.turn_id != a.turn_id
            || record.attempt_id != a.id
        {
            return false;
        }
        match record.spawn {
            ProviderSpawn::NoChild => true,
            ProviderSpawn::Group { pid } => process_gone(pid),
        }
    }
}

impl AgentManager {
    fn confirmed_gone(&self, a: &Attempt, resume_id: Option<&ResumeId>) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self
            .previous_providers
            .get(&a.agent_id)
            .is_some_and(|previous| previous.iter().any(|identity| identity.possibly_alive()))
        {
            return false;
        }
        self.shared.stop_evidence(a, resume_id)
    }

    /// Revisit only terminal attempts. The dispatcher calls this again while
    /// blocked, since shutdown can finish after the startup recovery budget.
    pub(super) fn reconciled_runs(&self) -> Result<Vec<Run>, AgentError> {
        let live: std::collections::HashSet<_> = lock(&self.shared.live).keys().cloned().collect();
        let _guard = lock(&self.shared.ledger);
        let mut runs = self.shared.store.list_runs().map_err(unavailable)?;
        for run in runs.iter_mut().filter(|r| r.origin.is_some()) {
            let mut changed = false;
            for task in &mut run.tasks {
                let Some(a) = task.attempts.last_mut() else {
                    continue;
                };
                if (!a.stop_confirmed || task.resume_id.is_some())
                    && matches!(
                        a.state,
                        AttemptState::NeedsReview | AttemptState::Finished { .. }
                    )
                    && !live.contains(&a.agent_id)
                    && self.confirmed_gone(a, task.resume_id.as_ref())
                {
                    task.resume_id = None;
                    a.stop_confirmed = true;
                    changed = true;
                }
            }
            if changed {
                self.shared.store.put_run(run).map_err(unavailable)?;
                self.shared.slot_changed.notify_one();
            }
        }
        Ok(runs)
    }

    /// Membership never changes for an existing agent, even after a retry.
    pub(super) fn is_run_agent(&self, id: &AgentId) -> Result<bool, AgentError> {
        let _guard = lock(&self.shared.ledger);
        let runs = self.shared.store.list_runs().map_err(unavailable)?;
        Ok(runs
            .iter()
            .filter(|r| r.origin.is_some())
            .flat_map(|r| &r.tasks)
            .flat_map(|t| &t.attempts)
            .any(|a| a.agent_id == *id))
    }

    /// Called under live and the admission gates, just before actor registration.
    /// An old run-process.json can never discharge a newly claimed resume.
    pub(super) fn claim_resume(
        &self,
        run_id: &RunId,
        attempt: &Attempt,
    ) -> Result<ResumeId, AgentError> {
        let _guard = lock(&self.shared.ledger);
        let mut run = self.shared.read_run(run_id)?;
        let task = run
            .tasks
            .iter_mut()
            .find(|task| task.attempts.last() == Some(attempt))
            .ok_or_else(|| invalid("attempt no longer current"))?;
        if task.resume_id.is_some()
            || !attempt.stop_confirmed
            || !matches!(attempt.state, AttemptState::Finished { .. })
        {
            return Err(invalid("attempt unavailable for resume"));
        }
        let id = ResumeId::generate();
        task.resume_id = Some(id.clone());
        self.shared.store.put_run(&run).map_err(unavailable)?;
        Ok(id)
    }

    /// Persist input and every initial identity before any provider side effect.
    /// Replays return the original receipt, even after the run has changed.
    pub fn reserve_run(
        &self,
        request_id: &str,
        inputs: Vec<AgentCreateParams>,
    ) -> Result<RunId, AgentError> {
        if request_id.trim().is_empty() || inputs.is_empty() {
            return Err(AgentError::InvalidParams(
                "request_id and tasks are required".into(),
            ));
        }
        let _guard = lock(&self.shared.ledger);
        let store = &self.shared.store;
        if let Some(run) = store
            .list_runs()
            .map_err(unavailable)?
            .into_iter()
            .find(|r| r.request_id == request_id)
        {
            if run.tasks.iter().map(|t| &t.input).eq(&inputs) {
                return Ok(run.id);
            }
            return Err(AgentError::InvalidParams(
                "request_id already reserved with different input".into(),
            ));
        }
        let run = Self::new_run(request_id, inputs);
        store.put_run(&run).map_err(unavailable)?;
        Ok(run.id)
    }

    pub(super) fn new_run(request_id: &str, inputs: Vec<AgentCreateParams>) -> Run {
        let tasks = inputs
            .into_iter()
            .map(|input| Task {
                id: TaskId::generate(),
                input,
                attempts: vec![reserved()],
                resume_id: None,
            })
            .collect();
        Run {
            origin: None,
            id: RunId::generate(),
            request_id: request_id.into(),
            tasks,
        }
    }

    pub fn run_record(&self, id: &RunId) -> Result<Run, AgentError> {
        let _guard = lock(&self.shared.ledger);
        self.shared.read_run(id)
    }

    /// Claim a reserved attempt once. No automatic launch on lookup or recovery.
    pub async fn launch_attempt(
        &self,
        run_id: &RunId,
        id: &AttemptId,
    ) -> Result<AgentId, AgentError> {
        let run = self.run_record(run_id)?;
        let task = run
            .tasks
            .into_iter()
            .find(|t| t.attempts.last().is_some_and(|a| a.id == *id))
            .ok_or(AgentError::NotFound("current attempt"))?;
        let gate = self.workspace_start_gate(&task.input.workspace_id);
        let _starts = gate.lock.read().await;
        self.launch_under_gate(run_id, id, task.input, run.origin.is_some())
            .await
    }

    pub(super) async fn launch_under_gate(
        &self,
        run_id: &RunId,
        id: &AttemptId,
        input: AgentCreateParams,
        worktree_run: bool,
    ) -> Result<AgentId, AgentError> {
        let (attempt, claimed) = self.shared.change_attempt(run_id, id, |a| {
            let claimed = match a.state {
                AttemptState::Reserved if !a.stop_requested => true,
                AttemptState::Running | AttemptState::Finished { .. } if !a.stop_requested => false,
                _ => return Err(invalid("attempt_requires_review")),
            };
            Ok((a.clone(), claimed))
        })?;
        let agent_id = attempt.agent_id.clone();
        if !claimed {
            return Ok(agent_id);
        }
        let binding = Binding {
            run_id: run_id.clone(),
            attempt,
            worktree_run,
        };
        let mut started = false;
        let launch = async {
            let workspace = self.active_workspace(&input.workspace_id)?;
            self.create_in_workspace(
                input,
                CreateOptions {
                    stop_when_idle: true,
                    archive_when_done: false,
                },
                workspace,
                None,
                Some((binding.clone(), &mut started)),
                None,
            )
            .await
        }
        .await;
        if let Err(err) = launch {
            if started {
                binding.lost(&self.shared);
            }
            return Err(err);
        }
        Ok(agent_id)
    }

    /// Persist intent before signalling the original actor. Only its shutdown
    /// acknowledgement can release the live slot.
    pub async fn request_attempt_stop(
        &self,
        run_id: &RunId,
        id: &AttemptId,
    ) -> Result<(), AgentError> {
        let sender = {
            let live = lock(&self.shared.live);
            self.shared.change_attempt(run_id, id, |a| {
                match a.state {
                    AttemptState::Reserved => {
                        a.state = AttemptState::Finished {
                            outcome: TurnOutcome::Interrupted,
                        };
                        a.stop_confirmed = true;
                    }
                    AttemptState::Starting | AttemptState::Running => {}
                    _ => return Ok(None),
                }
                a.stop_requested = true;
                Ok(live.get(&a.agent_id).map(|entry| entry.sender.clone()))
            })?
        };
        if let Some(sender) = sender {
            let (reply, _) = oneshot::channel();
            sender
                .send(Command::Shutdown {
                    grace: SESSION_SHUTDOWN_GRACE,
                    reply,
                })
                .await
                .map_err(|_| invalid("shutdown_unconfirmed"))?;
        }
        Ok(())
    }

    /// Compare-and-swap against a specific failed attempt, without launching.
    pub fn reserve_retry(
        &self,
        run_id: &RunId,
        failed: &AttemptId,
    ) -> Result<AttemptId, AgentError> {
        let _guard = lock(&self.shared.ledger);
        let mut run = self.shared.read_run(run_id)?;
        let task = run
            .tasks
            .iter_mut()
            .find(|t| t.attempts.last().is_some_and(|a| a.id == *failed))
            .ok_or(AgentError::NotFound("current attempt"))?;
        if task.resume_id.is_some()
            || !task.attempts.last().is_some_and(|a| {
                a.stop_confirmed
                    && matches!(
                        a.state,
                        AttemptState::Finished {
                            outcome: TurnOutcome::Failed
                        }
                    )
            })
        {
            return Err(invalid("attempt_not_retryable"));
        }
        let next = reserved();
        let id = next.id.clone();
        task.attempts.push(next);
        self.shared.store.put_run(&run).map_err(unavailable)?;
        Ok(id)
    }
}
