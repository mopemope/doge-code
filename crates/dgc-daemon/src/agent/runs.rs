//! A single dispatcher serializes slot claims across user runs. Only
//! a confirmed daemon workflow can restore a never-started reserved ticket.
use super::{AgentError, AgentManager, Start, ledger::unavailable, lock, review};
use crate::{
    handlers::{encode, parse},
    provider::non_auto_default_mode,
    script::ScriptManager,
    workspace::WorkspaceManager,
};
use dgc_protocol::{
    event::TurnOutcome,
    ids::{AgentId, AttemptId, RunId, WorkspaceId},
    methods::{AgentCreateParams, RpcMethod, WorkspaceCreateParams},
    model::{Agent, Isolation, Workspace},
    review::Feedback,
    rpc::{INVALID_PARAMS, INVALID_STATE, RpcError},
    run::*,
    truncate_title,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};

type StartReply = tokio::sync::oneshot::Sender<Result<(), AgentError>>;
type Ticket = (RunId, AttemptId, bool);
pub(crate) struct Runs {
    pub(super) agents: Arc<AgentManager>,
    pub(super) workspaces: Arc<WorkspaceManager>,
    pub(super) scripts: Arc<ScriptManager>,
    pub(super) admission: tokio::sync::Mutex<()>,
    pub(super) flows: tokio::sync::Mutex<std::collections::BTreeSet<String>>,
    pub(super) receipts: super::receipt::Locks,
    limit: usize,
    queue: mpsc::UnboundedSender<Ticket>,
}
fn invalid(message: &str) -> RpcError {
    RpcError::new(INVALID_STATE, message)
}
fn branch(task: &Task) -> String {
    format!("dgc/{}", task.id)
}

impl Runs {
    pub(super) fn enabled(agents: &AgentManager) -> Result<(), RpcError> {
        if agents.limits.max_running_agents == Some(0)
            || agents.limits.max_running_per_project == Some(0)
        {
            return Err(invalid("agent capacity disabled"));
        }
        Ok(())
    }

    pub(crate) fn start(
        agents: Arc<AgentManager>,
        workspaces: Arc<WorkspaceManager>,
        scripts: Arc<ScriptManager>,
        limit: usize,
        mut shutdown: watch::Receiver<bool>,
        recovery: super::workflow::Recovery,
    ) -> (Arc<Self>, tokio::task::JoinHandle<()>) {
        let (queue, mut rx) = mpsc::unbounded_channel();
        let runs = Arc::new(Self {
            agents,
            workspaces,
            scripts,
            queue,
            flows: tokio::sync::Mutex::new(recovery.active),
            receipts: Default::default(),
            limit,
            admission: tokio::sync::Mutex::new(()),
        });
        let worker = runs.clone();
        let handle = tokio::spawn(async move {
            let mut waiting: std::collections::VecDeque<Ticket> =
                recovery.tickets.into_iter().collect();
            loop {
                if *shutdown.borrow() {
                    return;
                }
                while let Ok(t) = rx.try_recv() {
                    waiting.push_back(t);
                }
                let guard = worker.admission.lock().await;
                let ready = worker.next_ready(&waiting).unwrap_or(None);
                if *shutdown.borrow() {
                    return;
                }
                let Some((id, attempt, mut prepared)) = ready.and_then(|i| waiting.remove(i))
                else {
                    drop(guard);
                    tokio::select! {
                        _=shutdown.wait_for(|stopped| *stopped)=>return,
                        Some(t)=rx.recv()=>waiting.push_back(t),
                        _=worker.agents.shared.slot_changed.notified()=>{},
                        _=tokio::time::sleep(Duration::from_secs(5)), if !waiting.is_empty()=>{}
                    }
                    continue;
                };
                let mut stage = FailureStage::Checkout;
                let result = worker
                    .dispatch(&id, &attempt, &mut stage, &mut prepared)
                    .await;
                if matches!(result, Ok(false)) {
                    waiting.push_front((id, attempt, prepared));
                    continue;
                }
                if let Err(error) = result {
                    tracing::warn!(run_id=%id,attempt_id=%attempt,error_kind=error.code,"run dispatch blocked");
                    // A failed preflight never spawned anything. A failed launch
                    // after the durable Starting claim stays uncertain.
                    let _ = worker.agents.shared.change_attempt(&id, &attempt, |a| {
                        if a.state == AttemptState::Reserved {
                            a.failure_stage = Some(stage);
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

    pub(crate) fn try_exclude_dispatch(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.admission.try_lock().ok()
    }

    pub(crate) fn unfinished_count(&self) -> Result<usize, AgentError> {
        let queued = self
            .records()?
            .iter()
            .filter(|r| r.origin.is_some())
            .flat_map(|r| &r.tasks)
            .filter(|t| {
                t.attempts.last().is_some_and(|a| {
                    matches!(
                        a.state,
                        AttemptState::Reserved | AttemptState::Starting | AttemptState::Running
                    )
                })
            })
            .count();
        Ok(queued)
    }

    fn slots(&self, runs: &[Run]) -> Vec<(dgc_protocol::ids::TaskId, Slot)> {
        let live = lock(&self.agents.shared.live);
        runs.iter()
            .filter(|r| r.origin.is_some())
            .flat_map(|r| &r.tasks)
            .filter_map(|task| {
                let active = task.attempts.iter().any(|a| live.contains_key(&a.agent_id));
                let slot = if task.resume_id.is_some() && active {
                    Slot::Resumed
                } else if active
                    || task.attempts.iter().any(|a| {
                        matches!(a.state, AttemptState::Starting | AttemptState::Running)
                            && !a.stop_confirmed
                    })
                {
                    Slot::Active
                } else if task.resume_id.is_some()
                    || task
                        .attempts
                        .iter()
                        .any(|a| a.state != AttemptState::Reserved && !a.stop_confirmed)
                {
                    Slot::StopUnconfirmed
                } else {
                    return None;
                };
                Some((task.id.clone(), slot))
            })
            .collect()
    }

    fn next_ready(
        &self,
        waiting: &std::collections::VecDeque<Ticket>,
    ) -> Result<Option<usize>, AgentError> {
        if waiting.is_empty() {
            return Ok(None);
        }
        let records = self.records()?;
        let full = self.slots(&records).len() >= self.limit;
        let mut projects = std::collections::HashMap::new();
        for run in &records {
            if let Some(o) = &run.origin {
                for a in run
                    .tasks
                    .iter()
                    .filter_map(|t| t.attempts.last())
                    .filter(|a| a.state == AttemptState::Reserved)
                {
                    projects.insert(&a.id, &o.project_id);
                }
            }
        }
        let live = lock(&self.agents.shared.live);
        let mut blocked = std::collections::HashSet::new();
        for (i, (_, attempt, _)) in waiting.iter().enumerate() {
            let Some(&project) = projects.get(attempt) else {
                return Ok(Some(i));
            };
            if full || !blocked.insert(project) {
                continue;
            }
            match self.agents.check_capacity(&live, project, None) {
                Ok(()) => return Ok(Some(i)),
                Err(AgentError::Capacity) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    pub(super) fn has_capacity(&self) -> Result<bool, AgentError> {
        Ok(self.slots(&self.records()?).len() < self.limit)
    }

    fn enqueue(&self, id: &RunId, attempt: &AttemptId) -> Result<(), RpcError> {
        self.queue
            .send((id.clone(), attempt.clone(), false))
            .map_err(|_| invalid("run dispatcher unavailable"))
    }

    pub(crate) async fn call(&self, method: RpcMethod, params: Value) -> Result<Value, RpcError> {
        match method {
            RpcMethod::AgentQueue => Ok(self.agents.queue_control(parse(params)?).await?),
            RpcMethod::AgentResume => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Resume {
                    id: AgentId,
                    #[serde(default)]
                    hold_queue: bool,
                }
                let Resume { id, hold_queue } = parse(params)?;
                let agent = if self.agents.is_run_agent(&id)? {
                    self.resume_run(&id, None).await?
                } else {
                    self.agents.resume_standalone(&id, hold_queue).await?
                };
                encode(&crate::handlers::agent_for_response(agent))
            }
            RpcMethod::ReviewStatus => encode(&self.review_status(parse(params)?).await?),
            RpcMethod::ReviewNote => encode(&self.review_note(parse(params)?).await?),
            RpcMethod::TurnList => encode(&self.turn_list(parse(params)?)?),
            RpcMethod::Receipt => self.submit(parse(params)?).await,
            RpcMethod::ReceiptShow => self.receipt_show(parse(params)?),
            RpcMethod::RunCapacity => {
                #[derive(serde::Deserialize)]
                struct Query {
                    project: Option<dgc_protocol::ids::ProjectId>,
                }
                let Query { project } = parse(params)?;
                let runs = self.records()?;
                let slots = self.slots(&runs);
                let limits = &self.agents.limits;
                let live = lock(&self.agents.shared.live);
                let mut counts = std::collections::HashMap::new();
                for a in live.values() {
                    *counts
                        .entry(self.agents.active_workspace(&a.workspace_id)?.project_id)
                        .or_insert(0usize) += 1;
                }
                let mut blocked = vec![];
                for run in &runs {
                    let Some(o) = &run.origin else { continue };
                    if project.as_ref().is_some_and(|p| p != &o.project_id) {
                        continue;
                    }
                    for t in &run.tasks {
                        let Some(a) = t.attempts.last() else { continue };
                        let reason = if slots.contains(&(t.id.clone(), Slot::StopUnconfirmed)) {
                            "stop_unconfirmed"
                        } else if a.state != AttemptState::Reserved {
                            continue;
                        } else if slots.len() >= self.limit {
                            "run_limit"
                        } else if limits.max_running_agents.is_some_and(|n| live.len() >= n) {
                            "agent_limit"
                        } else if limits
                            .max_running_per_project
                            .is_some_and(|n| counts.get(&o.project_id).copied().unwrap_or(0) >= n)
                        {
                            "project_limit"
                        } else {
                            "queued"
                        };
                        blocked.push(json!({"run":run.id,"task":t.id,"attempt":a.id,"agent":a.agent_id,"project":o.project_id,"reason":reason}));
                    }
                }
                if let Some(p) = project {
                    counts.retain(|id, _| id == &p);
                    counts.entry(p).or_default();
                }
                Ok(
                    json!({"slots_used":slots.len(),"slot_limit":self.limit,"agents":live.len(),"agent_limit":limits.max_running_agents,"project_limit":limits.max_running_per_project,"projects":counts,"blocked":blocked}),
                )
            }
            RpcMethod::Integrations => self.integrations(parse(params)?).await,
            RpcMethod::IntegrationCheck => self.integration_check(parse(params)?).await,
            RpcMethod::RunIntegrate => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Query {
                    id: RunId,
                    branch: String,
                    #[serde(default)]
                    scripts: Vec<String>,
                }
                let Query {
                    id,
                    branch,
                    scripts,
                } = parse(params)?;
                let _guard = self.admission.lock().await;
                super::integration::validate(&scripts)?;
                let run = self.agents.run_record(&id)?;
                let origin = run.origin.ok_or_else(|| invalid("not a parallel run"))?;
                let heads = self
                    .prerequisites(&origin.project_id, std::slice::from_ref(&id))
                    .await?;
                let base = self
                    .combine(&origin.project_id, origin.base_commit.clone(), &heads)
                    .await?;
                let ws = self
                    .workspaces
                    .create_workspace(WorkspaceCreateParams {
                        project_id: origin.project_id,
                        isolation: Isolation::Worktree,
                        base_ref: Some(base.clone()),
                        branch: Some(branch),
                        slug: None,
                    })
                    .await?;
                self.record_integration(id, origin.base_commit, heads, &ws, base, scripts)
                    .await?;
                encode(&ws)
            }
            RpcMethod::RunCompare => {
                #[derive(serde::Deserialize)]
                struct Query {
                    id: RunId,
                }
                encode(&self.compare(parse::<Query>(params)?.id).await?)
            }
            RpcMethod::ReviewDiff => encode(&self.review(parse(params)?).await?),
            RpcMethod::ReviewRequest => self.request_review(parse(params)?).await,
            RpcMethod::ReviewShow => self.show_review(parse(params)?).await,
            RpcMethod::ReviewVerify => self.verify(parse(params)?).await,
            RpcMethod::ReviewSend => self.feedback(parse(params)?).await,
            RpcMethod::Delivery => self.delivery(parse(params)?).await,
            RpcMethod::Workflow => self.workflow(parse(params)?).await,
            RpcMethod::RunStart => {
                let p: StartRun = parse(params)?;
                if p.workflow_digest.is_some() {
                    return Err(invalid("upgrade CLI to use workflow run"));
                }
                Ok(json!({"id":self.reserve(p,&[],None).await?}))
            }
            RpcMethod::RunRetention => self.retention(parse(params)?).await,
            RpcMethod::RunList => {
                #[derive(serde::Deserialize)]
                struct Query {
                    id: Option<RunId>,
                    #[serde(default)]
                    batch: bool,
                }
                let query: Query = parse(params)?;
                encode(&self.page(query.id, query.batch)?)
            }
            RpcMethod::RunStop => {
                let RunAction { id, attempt } = parse(params)?;
                let run = self.agents.run_record(&id)?;
                let (_, task, current) = target(&run, &attempt)?;
                if task.resume_id.is_some() {
                    return Err(invalid(
                        "original attempt ended; inspect the resumed session before archiving its agent",
                    ));
                }
                if matches!(
                    current.state,
                    AttemptState::Finished { .. } | AttemptState::NeedsReview
                ) {
                    return Err(invalid(
                        "attempt already ended; check its stop confirmation",
                    ));
                }
                self.agents.request_attempt_stop(&id, &attempt).await?;
                Ok(json!({"id":id}))
            }
            RpcMethod::RunRetry => {
                let p: RunAction = parse(params)?;
                if self
                    .agents
                    .run_record(&p.id)?
                    .origin
                    .is_some_and(|o| o.workflow_digest.is_some())
                {
                    return Err(invalid("use workflow retry for workflow steps"));
                }
                self.retry(p).await
            }
            _ => Err(invalid("unexpected run method")),
        }
    }

    pub(super) async fn retry(&self, action: RunAction) -> Result<Value, RpcError> {
        Self::enabled(&self.agents)?;
        let RunAction { id, attempt } = action;
        let _admission = self.admission.lock().await;
        let run = self
            .records()?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or(AgentError::NotFound("run"))?;
        let (origin, task, a) = target(&run, &attempt)?;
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
        let gate = self.agents.workspace_start_gate(&task.input.workspace_id);
        let _starts = gate.write().await;
        let _scripts = self.scripts.exclude_starts().await;
        if task
            .attempts
            .iter()
            .all(|a| a.failure_stage == Some(FailureStage::WorktreeCreation))
        {
            self.check_quiet(task)?;
            if self
                .agents
                .shared
                .store
                .get_workspace(&task.input.workspace_id)
                .map_err(unavailable)?
                .is_some()
            {
                return Err(invalid("partial workspace exists; inspect before recovery"));
            }
        } else {
            self.check_checkout(origin, task).await?;
        }
        // A retry may queue at capacity. Only the dispatcher can launch it.
        let next = self.agents.reserve_retry(&id, &attempt)?;
        self.enqueue(&id, &next)?;
        Ok(json!({"id":id}))
    }
    pub(super) fn attempt(
        &self,
        id: &AgentId,
        ws: &Workspace,
        for_action: bool,
    ) -> Result<Option<(RunId, Attempt)>, RpcError> {
        for run in self.records()? {
            let Some(origin) = run.origin else { continue };
            for task in run.tasks {
                if let Some(a) = task.attempts.iter().find(|a| a.agent_id == *id) {
                    if task.input.workspace_id != ws.id
                        || ws.project_id != origin.project_id
                        || ws.base_ref.as_ref() != Some(&origin.base_commit)
                    {
                        return Err(invalid("run workspace changed"));
                    }
                    if for_action
                        && (task.attempts.last() != Some(a)
                            || !a.stop_confirmed
                            || !matches!(a.state, AttemptState::Finished { .. }))
                    {
                        return Err(invalid(
                            "run action needs the latest completed attempt with confirmed shutdown",
                        ));
                    }
                    if for_action {
                        self.check_quiet(&task)?;
                    }
                    return Ok(Some((run.id, a.clone())));
                }
            }
        }
        Ok(None)
    }

    /// Manual and review resumes claim a slot immediately. Keep admission
    /// through registration, then release every gate before waiting for provider IO.
    pub(super) async fn resume_run(
        &self,
        id: &AgentId,
        feedback: Option<(&Feedback, dgc_protocol::ids::TurnId, StartReply)>,
    ) -> Result<Agent, RpcError> {
        let _admission = self.admission.lock().await;
        if !self.has_capacity()? {
            return Err(invalid("no free run slot"));
        }
        let ws_id = self.agents.get(id)?.workspace_id;
        let gate = self.agents.workspace_start_gate(&ws_id);
        let _starts = gate.write().await;
        let _scripts = self.scripts.exclude_starts().await;
        let (target, start, reply) = match feedback {
            Some((p, turn_id, reply)) => {
                let (workspace, target, diff) = self.checked(id, &p.snapshot).await?;
                self.check_expected_turn(&p.agent_id, p.expected_turn.as_ref())?;
                let prompt = match &p.message {
                    Some(text)
                        if p.notes.is_empty()
                            && !text.trim().is_empty()
                            && text.len() <= 32 * 1024 =>
                    {
                        text.clone()
                    }
                    Some(_) => {
                        return Err(invalid(
                            "expected a non-empty follow-up up to 32 KiB without notes",
                        ));
                    }
                    None => review::comments(&diff, &p.notes)?,
                };
                (
                    target,
                    Start::Review {
                        turn_id,
                        workspace: Box::new(workspace),
                        snapshot: p.snapshot.clone(),
                        prompt,
                    },
                    Some(reply),
                )
            }
            None => {
                let ws = self.agents.active_workspace(&ws_id)?;
                let target = self
                    .attempt(id, &ws, true)?
                    .ok_or_else(|| invalid("not a run agent"))?;
                self.workspaces.check_review_checkout(&ws).await?;
                (target, Start::Resume, None)
            }
        };
        Ok(self
            .agents
            .resume_under_gate(&gate, id, start, Some(target), reply)?)
    }

    pub(super) async fn prerequisites(
        &self,
        project: &dgc_protocol::ids::ProjectId,
        ids: &[RunId],
    ) -> Result<Vec<(AttemptId, String)>, RpcError> {
        let mut heads = Vec::new();
        if ids.len() > 32 {
            return Err(invalid("too many prerequisites"));
        }
        for id in ids {
            let run = self.agents.run_record(id)?;
            let origin = run.origin.ok_or_else(|| invalid("not a parallel run"))?;
            if origin.project_id != *project || run.tasks.is_empty() {
                return Err(invalid("wrong prerequisite project or empty run"));
            }
            for task in &run.tasks {
                let a = task.attempts.last().ok_or_else(|| invalid("no attempt"))?;
                if !matches!(
                    a.state,
                    AttemptState::Finished {
                        outcome: TurnOutcome::Succeeded
                    }
                ) || !a.stop_confirmed
                    || a.stop_requested
                    || !matches!(
                        self.latest_result(&a.agent_id),
                        Some((_, Some(TurnOutcome::Succeeded)))
                    )
                {
                    return Err(invalid("prerequisite must succeed and stop"));
                }
                let gate = self.agents.workspace_start_gate(&task.input.workspace_id);
                let _starts = gate.write().await;
                let _scripts = self.scripts.exclude_starts().await;
                self.check_quiet(task)?;
                let ws = self.agents.active_workspace(&task.input.workspace_id)?;
                if ws.project_id != *project
                    || ws.branch.as_deref() != Some(&branch(task))
                    || ws.base_ref.as_ref() != Some(&origin.base_commit)
                {
                    return Err(invalid("prerequisite workspace changed"));
                }
                self.workspaces.check_review_checkout(&ws).await?;
                let head =
                    crate::workspace::prerequisite_head(&ws.path, &origin.base_commit).await?;
                heads.push((a.id.clone(), head));
            }
        }
        Ok(heads)
    }

    pub(super) async fn combine(
        &self,
        project: &dgc_protocol::ids::ProjectId,
        mut base: String,
        heads: &[(AttemptId, String)],
    ) -> Result<String, RpcError> {
        if !heads.is_empty() {
            let repo = self.workspaces.get_project(project)?;
            for (_, head) in heads {
                base = crate::workspace::integration_commit(&repo.path, &base, head).await?;
            }
        }
        Ok(base)
    }

    pub(super) async fn reserve(
        &self,
        mut p: StartRun,
        gates: &[super::workflow::Gate],
        driver: Option<&str>,
    ) -> Result<RunId, RpcError> {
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
        // An ordinary receipt is immutable. Workflow advancement also consumes
        // the recorded result, so bind it to the same source attempts and Git
        // commits used to construct this step, never a synthetic merge timestamp.
        let _admission = self.admission.lock().await;
        let pinned = if let Some(digest) = &p.workflow_digest
            && !p.depends_on.is_empty()
        {
            use sha2::{Digest, Sha256};
            let heads = self.prerequisites(&p.project_id, &p.depends_on).await?;
            self.recheck_gates(gates, &p.request_id, &p.project_id, &p.depends_on, &heads)
                .await?;
            let bytes = serde_json::to_vec(&(digest, &heads))
                .map_err(|_| invalid("cannot identify workflow prerequisites"))?;
            p.workflow_digest = Some(format!("{:x}", Sha256::digest(bytes)));
            Some(heads)
        } else {
            None
        };
        // Lookup before resolving a moving or deleted ref. Recheck after
        // resolution under the same ledger lock as the durable write.
        if let Some(run) = self
            .records()?
            .iter()
            .find(|r| r.request_id == p.request_id)
        {
            return replay(run, &p);
        }
        Self::enabled(&self.agents)?;
        let adapter = self.agents.adapter(p.provider)?;
        let mut template = AgentCreateParams {
            workspace_id: WorkspaceId::generate(),
            title: String::new(),
            provider: Some(p.provider),
            profile: p.profile.clone(),
            model: None,
            mode: None,
            initial_prompt: String::new(),
            labels: Default::default(),
            parent_id: None,
            mcp: false,
        };
        if let Some(dev) = &p.development {
            super::integration::validate(&dev.checks)?;
            if p.tasks.len() != 1 || dev.checks.is_empty() {
                return Err(invalid("development needs one task and at least one check"));
            }
            if dev.checkpoints {
                template
                    .labels
                    .insert("dgc.checkpoints".into(), "true".into());
            }
            template.model = dev.model.clone();
            if let Some(effort) = &dev.effort {
                if p.provider != dgc_protocol::model::ProviderKind::Codex
                    || !dgc_protocol::model::valid_effort(effort)
                {
                    return Err(invalid("invalid Codex reasoning effort"));
                }
                template.labels.insert("dgc.effort".into(), effort.clone());
            }
            if dev.plan {
                template.mode = Some(
                    match p.provider {
                        dgc_protocol::model::ProviderKind::Claude => "plan",
                        dgc_protocol::model::ProviderKind::Codex => "read-only",
                    }
                    .into(),
                );
            }
        }
        self.agents.resolve_target(&mut template)?;
        template.profile = None;
        template
            .mode
            .get_or_insert_with(|| non_auto_default_mode(p.provider).into());
        if template.mcp
            || adapter
                .validate_mode(template.mode.as_deref())
                .map_err(|e| RpcError::new(INVALID_PARAMS, e))?
        {
            return Err(invalid("run profiles cannot enable MCP or auto-approval"));
        }
        let base_commit = self.workspaces.run_base(&p.project_id, &p.base).await?;
        let heads = match pinned {
            Some(heads) => heads,
            None => self.prerequisites(&p.project_id, &p.depends_on).await?,
        };
        let resolution = gates.iter().find_map(|g| match g {
            super::workflow::Gate::Resolution(r) if r.request == p.request_id => Some(r),
            _ => None,
        });
        let base_commit = if let Some(r) = resolution {
            r.commit.clone()
        } else {
            self.combine(&p.project_id, base_commit, &heads).await?
        };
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
                initial_prompt: prompt,
                ..template.clone()
            })
            .collect();
        let mut run = AgentManager::new_run(&p.request_id, inputs);
        run.origin = Some(RunOrigin {
            workflow_ticket: None,
            resolved_by: resolution.map(|r| r.run.clone()),
            development: p.development,
            depends_on: p.depends_on,
            profile: p.profile,
            workflow_digest: p.workflow_digest,
            project_id: p.project_id,
            base: p.base,
            base_commit,
        });
        if let Some(driver) = driver {
            super::workflow::bind_ticket(&mut run, driver)?;
        }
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
        if task.resume_id.is_some() {
            return Err(invalid(
                "resumed provider still running or shutdown unconfirmed",
            ));
        }
        if self.scripts.has_running(ws) {
            return Err(invalid("workspace script still running"));
        }
        if self.agents.has_live_agent(ws) {
            return Err(invalid("workspace agent still running"));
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

    async fn dispatch(
        &self,
        id: &RunId,
        attempt: &AttemptId,
        stage: &mut FailureStage,
        prepared: &mut bool,
    ) -> Result<bool, RpcError> {
        let run = self.agents.run_record(id)?;
        let (origin, task, a) = target(&run, attempt)?;
        if a.state != AttemptState::Reserved {
            return Ok(true);
        }
        let ws = &task.input.workspace_id;
        let gate = self.agents.workspace_start_gate(ws);
        let _starts = gate.write().await;
        // Only repeat setup if every earlier attempt failed before a
        // workspace existed. Never replace a checkout from a launched agent.
        if !*prepared
            && task
                .attempts
                .iter()
                .rev()
                .skip(1)
                .all(|a| a.failure_stage == Some(FailureStage::WorktreeCreation))
        {
            *stage = FailureStage::WorktreeCreation;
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
            *stage = FailureStage::Checkout;
        }
        *prepared = true;
        // Same lock order as archive. Recheck at dispatch even if the retry
        // was accepted before another task consumed the last slot.
        let _scripts = self.scripts.exclude_starts().await;
        self.check_checkout(origin, task).await?;
        match self
            .agents
            .launch_under_gate(id, attempt, task.input.clone(), true)
            .await
        {
            Err(AgentError::Capacity) => Ok(false),
            Err(err) => Err(err.into()),
            Ok(_) => Ok(true),
        }
    }

    pub(super) fn page(&self, id: Option<RunId>, batch: bool) -> Result<RunPage, AgentError> {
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
        let mut older = None;
        let newer = index
            .checked_sub(1)
            .and_then(|i| records.get(i))
            .map(|r| r.id.clone());
        let slots = self.slots(&records);
        let pending: std::collections::HashSet<_> = lock(&self.agents.shared.permissions)
            .values()
            .map(|p| p.permission.agent_id.clone())
            .collect();
        let mut rows = records.into_iter().skip(index).filter_map(|run| {
            Some(RunView {
                workflow: self.workflow_label(&run),
                slots_used: slots.len(),
                slot_limit: self.limit,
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
                                let waiting = pending.contains(&attempt.agent_id);
                                AttemptView {
                                    status: status(&attempt, waiting),
                                    attempt,
                                }
                            })
                            .collect();
                        TaskView {
                            slot: slots
                                .iter()
                                .find(|(id, _)| id == &task.id)
                                .map(|(_, slot)| *slot),
                            id: task.id,
                            title: task.input.title,
                            workspace_id: task.input.workspace_id,
                            attempts,
                        }
                    })
                    .collect(),
            })
        });
        let mut bytes = 256;
        let mut run = None;
        let mut more = Vec::new();
        for row in &mut rows {
            if !batch && run.is_some() {
                older = Some(row.id);
                break;
            }
            bytes += serde_json::to_vec(&row)
                .map_err(|_| AgentError::Storage("cannot encode run".into()))?
                .len()
                + 1;
            if bytes > 768 * 1024 && run.is_some() {
                older = Some(row.id);
                break;
            }
            if run.is_none() {
                run = Some(row)
            } else {
                more.push(row)
            }
        }
        Ok(RunPage {
            run,
            more,
            older,
            newer,
            slots_used: slots.len(),
            slot_limit: self.limit,
        })
    }
}

fn replay(run: &Run, p: &StartRun) -> Result<RunId, RpcError> {
    if run.origin.as_ref().is_some_and(|o| {
        o.project_id == p.project_id
            && o.base == p.base
            && o.development == p.development
            && o.profile == p.profile
            && o.depends_on == p.depends_on
            && o.workflow_digest == p.workflow_digest
    }) && run
        .tasks
        .iter()
        .map(|t| (&t.input.initial_prompt, t.input.provider))
        .eq(p.tasks.iter().map(|s| (s, Some(p.provider))))
    {
        Ok(run.id.clone())
    } else {
        Err(RpcError::new(
            INVALID_PARAMS,
            "request_id already reserved with different input or prerequisite changed; use a new request ID",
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
            failure_stage: None,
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
