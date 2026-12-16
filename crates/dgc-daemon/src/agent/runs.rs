//! A single dispatcher serializes slot claims across user runs. Only the
//! process that durably reserved an attempt may enqueue its dispatch ticket.
use super::{AgentError, AgentManager, ledger::unavailable, lock};
use crate::{
    handlers::{encode, parse},
    provider::non_auto_default_mode,
    script::ScriptManager,
    workspace::WorkspaceManager,
};
use dgc_protocol::{
    event::TurnOutcome,
    ids::{AttemptId, RunId, WorkspaceId},
    methods::{AgentCreateParams, RpcMethod, WorkspaceCreateParams},
    model::Isolation,
    rpc::{INVALID_PARAMS, INVALID_STATE, RpcError},
    run::*,
    truncate_title,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};

type Ticket = (RunId, AttemptId);
pub(crate) struct Runs {
    pub(super) agents: Arc<AgentManager>,
    pub(super) workspaces: Arc<WorkspaceManager>,
    pub(super) scripts: Arc<ScriptManager>,
    pub(super) admission: tokio::sync::Mutex<()>,
    pub(super) limit: usize,
    queue: mpsc::UnboundedSender<Ticket>,
}
fn invalid(message: &str) -> RpcError {
    RpcError::new(INVALID_STATE, message)
}
fn branch(task: &Task) -> String {
    format!("dgc/{}", task.id)
}

impl Runs {
    pub(crate) fn start(
        agents: Arc<AgentManager>,
        workspaces: Arc<WorkspaceManager>,
        scripts: Arc<ScriptManager>,
        limit: usize,
        mut shutdown: watch::Receiver<bool>,
    ) -> (Arc<Self>, tokio::task::JoinHandle<()>) {
        let (queue, mut rx) = mpsc::unbounded_channel();
        let runs = Arc::new(Self {
            agents,
            workspaces,
            scripts,
            queue,
            limit,
            admission: tokio::sync::Mutex::new(()),
        });
        let worker = runs.clone();
        let handle = tokio::spawn(async move {
            loop {
                let ticket = tokio::select! {
                    biased;
                    _=shutdown.wait_for(|stopped| *stopped)=>return,
                    Some(ticket)=rx.recv()=>ticket,
                };
                let _admission = loop {
                    let guard = worker.admission.lock().await;
                    if worker.has_capacity(limit).unwrap_or(false) {
                        break guard;
                    }
                    drop(guard);
                    tokio::select! {
                        _=shutdown.wait_for(|stopped| *stopped)=>return,
                        _=worker.agents.shared.slot_changed.notified()=>{},
                        // Retry a temporary storage failure without busy-polling.
                        _=tokio::time::sleep(Duration::from_secs(10))=>{}
                    }
                };
                if *shutdown.borrow() {
                    return;
                }
                let (id, attempt) = ticket;
                if let Err(error) = worker.dispatch(&id, &attempt).await {
                    tracing::warn!(run_id=%id,attempt_id=%attempt,error_kind=error.code,"run dispatch blocked");
                    // A failed preflight never spawned anything. A failed launch
                    // after the durable Starting claim stays uncertain.
                    let _ = worker.agents.shared.change_attempt(&id, &attempt, |a| {
                        if a.state == AttemptState::Reserved {
                            a.state = AttemptState::Finished {
                                outcome: TurnOutcome::Failed,
                            };
                            a.stop_confirmed = true;
                        }
                        Ok(())
                    });
                }
            }
        });
        (runs, handle)
    }

    pub(super) fn records(&self) -> Result<Vec<Run>, AgentError> {
        self.agents.reconciled_runs()
    }

    pub(super) fn has_capacity(&self, limit: usize) -> Result<bool, AgentError> {
        let records = self.records()?;
        let live = lock(&self.agents.shared.live);
        let count = records
            .iter()
            .filter(|r| r.origin.is_some())
            .flat_map(|r| &r.tasks)
            .filter_map(|t| t.attempts.last())
            .filter(|a| {
                a.state != AttemptState::Reserved
                    && (!a.stop_confirmed || live.contains_key(&a.agent_id))
            })
            .count();
        Ok(count < limit)
    }

    fn enqueue(&self, id: &RunId, attempt: &AttemptId) -> Result<(), RpcError> {
        self.queue
            .send((id.clone(), attempt.clone()))
            .map_err(|_| invalid("run dispatcher unavailable"))
    }

    pub(crate) async fn call(&self, method: RpcMethod, params: Value) -> Result<Value, RpcError> {
        match method {
            RpcMethod::ReviewDiff => encode(&self.review(parse(params)?).await?),
            RpcMethod::ReviewVerify => self.verify(parse(params)?).await,
            RpcMethod::ReviewSend => self.feedback(parse(params)?).await,
            RpcMethod::RunStart => Ok(json!({"id":self.reserve(parse(params)?).await?})),
            RpcMethod::RunList => {
                #[derive(serde::Deserialize)]
                struct Query {
                    id: Option<RunId>,
                }
                let query: Query = parse(params)?;
                encode(&self.page(query.id)?)
            }
            RpcMethod::RunRetry | RpcMethod::RunStop => {
                let RunAction { id, attempt } = parse(params)?;
                let mut run = self.agents.run_record(&id)?;
                if method == RpcMethod::RunRetry && !target(&run, &attempt)?.2.stop_confirmed {
                    // The user can retry directly without first refreshing the list.
                    self.agents.reconciled_runs()?;
                    run = self.agents.run_record(&id)?;
                }
                let (origin, task, a) = target(&run, &attempt)?;
                if method == RpcMethod::RunStop {
                    self.agents.request_attempt_stop(&id, &attempt).await?;
                } else {
                    if !a.stop_confirmed
                        || a.state
                            != (AttemptState::Finished {
                                outcome: TurnOutcome::Failed,
                            })
                    {
                        return Err(invalid(
                            "only a failed attempt with confirmed shutdown can be retried",
                        ));
                    }
                    let _admission = self.admission.lock().await;
                    self.check_checkout(origin, task).await?;
                    let next = self.agents.reserve_retry(&id, &attempt)?;
                    self.enqueue(&id, &next)?;
                }
                Ok(json!({"id":id}))
            }
            _ => Err(invalid("unexpected run method")),
        }
    }

    async fn reserve(&self, p: StartRun) -> Result<RunId, RpcError> {
        if p.request_id.trim().is_empty()
            || p.request_id.len() > 256
            || p.base.trim().is_empty()
            || p.base.len() > 1024
            || !(1..=32).contains(&p.tasks.len())
            || p.tasks.iter().any(|s| s.trim().is_empty())
        {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "supply request_id, explicit base and 1..32 nonempty tasks",
            ));
        }
        // Lookup before resolving a moving or deleted ref. Recheck after
        // resolution under the same ledger lock as the durable write.
        if let Some(run) = self
            .records()?
            .iter()
            .find(|r| r.request_id == p.request_id)
        {
            return replay(run, &p);
        }
        self.agents.adapter(p.provider)?;
        let base_commit = self.workspaces.run_base(&p.project_id, &p.base).await?;
        let shared = &self.agents.shared;
        let _guard = lock(&shared.ledger);
        if let Some(run) = shared
            .store
            .list_runs()
            .map_err(unavailable)?
            .iter()
            .find(|r| r.request_id == p.request_id)
        {
            return replay(run, &p);
        }
        let inputs = p
            .tasks
            .into_iter()
            .map(|prompt| AgentCreateParams {
                workspace_id: WorkspaceId::generate(),
                title: truncate_title(prompt.lines().next().unwrap_or_default()),
                provider: Some(p.provider),
                profile: None,
                model: None,
                mode: Some(non_auto_default_mode(p.provider).into()),
                initial_prompt: prompt,
                labels: Default::default(),
                parent_id: None,
                mcp: false,
            })
            .collect();
        let mut run = AgentManager::new_run(&p.request_id, inputs);
        run.origin = Some(RunOrigin {
            project_id: p.project_id,
            base: p.base,
            base_commit,
        });
        shared.store.put_run(&run).map_err(unavailable)?;
        for task in &run.tasks {
            self.enqueue(&run.id, &task.attempts[0].id)?;
        }
        Ok(run.id)
    }

    async fn check_checkout(&self, origin: &RunOrigin, task: &Task) -> Result<(), RpcError> {
        self.check_quiet(task)?;
        self.workspaces
            .check_run_checkout(&task.input.workspace_id, &origin.base_commit, &branch(task))
            .await?;
        Ok(())
    }

    pub(super) fn check_quiet(&self, task: &Task) -> Result<(), RpcError> {
        let ws = &task.input.workspace_id;
        if self.scripts.has_running(ws) {
            return Err(invalid("workspace script still running"));
        }
        // Check actual live identities. A best-effort agent listing can omit
        // an unreadable record and must never authorize checkout reuse.
        {
            let live = lock(&self.agents.shared.live);
            for id in live.keys() {
                if self.agents.get(id)?.workspace_id == *ws {
                    return Err(invalid("workspace agent still running"));
                }
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        for (id, previous) in &self.agents.previous_providers {
            if previous.iter().any(|p| p.possibly_alive())
                && (task.attempts.iter().any(|a| a.agent_id == *id)
                    || self.agents.get(id)?.workspace_id == *ws)
            {
                return Err(invalid("previous provider may still be running"));
            }
        }
        Ok(())
    }

    async fn dispatch(&self, id: &RunId, attempt: &AttemptId) -> Result<(), RpcError> {
        let run = self.agents.run_record(id)?;
        let (origin, task, a) = target(&run, attempt)?;
        if a.state != AttemptState::Reserved {
            return Ok(());
        }
        let ws = &task.input.workspace_id;
        let gate = self.agents.workspace_start_gate(ws);
        let _starts = gate.write().await;
        if task.attempts.len() == 1 {
            self.workspaces
                .create_reserved(
                    WorkspaceCreateParams {
                        project_id: origin.project_id.clone(),
                        isolation: Isolation::Worktree,
                        branch: Some(branch(task)),
                        base_ref: Some(origin.base_commit.clone()),
                        slug: None,
                    },
                    ws.clone(),
                )
                .await?;
        }
        // Same lock order as archive. Recheck at dispatch even if the retry
        // was accepted before another task consumed the last slot.
        let _scripts = self.scripts.exclude_starts().await;
        self.check_checkout(origin, task).await?;
        self.agents
            .launch_under_gate(id, attempt, task.input.clone(), true)
            .await?;
        Ok(())
    }

    fn page(&self, id: Option<RunId>) -> Result<RunPage, AgentError> {
        let mut records = self.records()?;
        records.retain(|r| r.origin.is_some());
        records.reverse();
        let index = match id {
            Some(id) => records
                .iter()
                .position(|r| r.id == id)
                .ok_or(AgentError::NotFound("run"))?,
            None => 0,
        };
        let older = records.get(index + 1).map(|r| r.id.clone());
        let newer = index
            .checked_sub(1)
            .and_then(|i| records.get(i))
            .map(|r| r.id.clone());
        let pending = lock(&self.agents.shared.permissions);
        let run = records.into_iter().nth(index).and_then(|run| {
            Some(RunView {
                id: run.id,
                origin: run.origin?,
                tasks: run
                    .tasks
                    .into_iter()
                    .map(|task| {
                        let attempts = task
                            .attempts
                            .into_iter()
                            .map(|attempt| {
                                let waiting = pending
                                    .values()
                                    .any(|p| p.permission.agent_id == attempt.agent_id);
                                AttemptView {
                                    status: status(&attempt, waiting),
                                    attempt,
                                }
                            })
                            .collect();
                        TaskView {
                            id: task.id,
                            title: task.input.title,
                            workspace_id: task.input.workspace_id,
                            attempts,
                        }
                    })
                    .collect(),
            })
        });
        Ok(RunPage { run, older, newer })
    }
}

fn replay(run: &Run, p: &StartRun) -> Result<RunId, RpcError> {
    if run
        .origin
        .as_ref()
        .is_some_and(|o| o.project_id == p.project_id && o.base == p.base)
        && run
            .tasks
            .iter()
            .map(|t| (&t.input.initial_prompt, t.input.provider))
            .eq(p.tasks.iter().map(|s| (s, Some(p.provider))))
    {
        Ok(run.id.clone())
    } else {
        Err(RpcError::new(
            INVALID_PARAMS,
            "request_id already reserved with different input",
        ))
    }
}

fn target<'a>(
    run: &'a Run,
    id: &AttemptId,
) -> Result<(&'a RunOrigin, &'a Task, &'a Attempt), RpcError> {
    let origin = run
        .origin
        .as_ref()
        .ok_or_else(|| invalid("not a worktree run"))?;
    run.tasks
        .iter()
        .find_map(|t| {
            t.attempts
                .last()
                .filter(|a| a.id == *id)
                .map(|a| (origin, t, a))
        })
        .ok_or_else(|| invalid("attempt is no longer current"))
}

fn status(a: &Attempt, waiting: bool) -> AttemptStatus {
    use AttemptStatus::*;
    match a.state {
        AttemptState::Reserved => Queued,
        AttemptState::NeedsReview
        | AttemptState::Finished {
            outcome: TurnOutcome::Unknown,
        } => NeedsReview,
        _ if !a.stop_confirmed
            && (a.stop_requested || matches!(a.state, AttemptState::Finished { .. })) =>
        {
            Stopping
        }
        AttemptState::Starting => Starting,
        AttemptState::Running if waiting => WaitingPermission,
        AttemptState::Running => Running,
        AttemptState::Finished {
            outcome: TurnOutcome::Succeeded,
        } => Succeeded,
        AttemptState::Finished {
            outcome: TurnOutcome::Failed,
        } => Failed,
        AttemptState::Finished {
            outcome: TurnOutcome::Interrupted,
        } => Interrupted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DaemonConfig;
    use dgc_protocol::ids::{AgentId, TurnId};

    #[test]
    fn parallel_runs_stop_pending_and_unknown_are_distinct() {
        let mut a = Attempt {
            id: AttemptId::generate(),
            agent_id: AgentId::generate(),
            turn_id: TurnId::generate(),
            state: AttemptState::Running,
            stop_requested: false,
            stop_confirmed: false,
        };
        assert_eq!(status(&a, false), AttemptStatus::Running);
        assert_eq!(status(&a, true), AttemptStatus::WaitingPermission);
        a.stop_requested = true;
        assert_eq!(status(&a, true), AttemptStatus::Stopping);
        a.state = AttemptState::Finished {
            outcome: TurnOutcome::Interrupted,
        };
        assert_eq!(status(&a, false), AttemptStatus::Stopping);
        a.stop_confirmed = true;
        assert_eq!(status(&a, false), AttemptStatus::Interrupted);
        a.state = AttemptState::NeedsReview;
        assert_eq!(status(&a, false), AttemptStatus::NeedsReview);
    }

    #[test]
    fn parallel_runs_limit_can_only_be_lowered() {
        assert_eq!(DaemonConfig::default().run_concurrency, 2);
        for limit in 0..=3 {
            let c = DaemonConfig {
                run_concurrency: limit,
                ..Default::default()
            };
            assert_eq!(c.validate().is_ok(), matches!(limit, 1 | 2));
        }
    }
}
