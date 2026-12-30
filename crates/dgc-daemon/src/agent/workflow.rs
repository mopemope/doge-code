//! A single lock serializes explicit advances and opted-in daemon turns.
//! Deterministic run receipts also recover a lost workflow reply.
mod cycle;
mod driver;
mod ship;
pub(crate) use driver::Recovery;
pub(super) use driver::bind_ticket;
mod resolution;
use super::{integration, ledger::unavailable, runs::Runs};
use dgc_protocol::{
    event::TurnOutcome,
    ids::{AttemptId, ProjectId, RunId, WorkspaceId},
    methods::AgentIdParams,
    model::ProviderKind,
    review::{Verdict, Verify},
    rpc::{INVALID_STATE, RpcError},
    run::{AttemptStatus, Run, RunAction, StartRun},
};
use resolution::{Conflict, Resolve};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Step {
    name: String,
    depends_on: Vec<String>,
    script: Option<String>,
    profile: Option<String>,
    provider: Option<ProviderKind>,
    require_user: bool,
    require_review: bool,
    require_integration: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    required_checks: Vec<String>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Flow {
    pub(crate) id: String,
    project: ProjectId,
    base: String,
    digest: String,
    steps: Vec<Step>,
    phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<driver::Driver>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cycle: Option<cycle::Cycle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery: Option<ship::Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_stop: Option<String>,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(super) enum Action {
    Capabilities,
    List,
    Inspect {
        id: String,
        preview: resolution::Preview,
        #[serde(default)]
        confirm: Vec<String>,
    },
    Show {
        id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Cancel {
        id: String,
    },
    Retry {
        id: String,
        step: String,
        attempt: AttemptId,
        confirm: Vec<String>,
    },
    StopAuto {
        id: String,
    },
    Ship(Plan),
    Cycle(Plan),
    Drive(Plan),
    Advance(Plan),
}
#[derive(Deserialize)]
pub(super) struct Plan {
    publish: Option<ship::Target>,
    cycle_check: Option<String>,
    id: String,
    project: ProjectId,
    digest: String,
    base: String,
    steps: Vec<Step>,
    prompts: Vec<Option<String>>,
    confirm: Vec<String>,
    start_checks: bool,
    #[serde(default)]
    continuous: bool,
    #[serde(default)]
    resolve: Option<Box<Resolve>>,
}
fn invalid(s: &str) -> RpcError {
    RpcError::new(INVALID_STATE, s)
}
fn valid(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}
fn valid_id(id: &str) -> bool {
    id.split_once('.')
        .is_some_and(|(a, b)| valid(a) && valid(b))
}
struct Input {
    prompts: Vec<Option<String>>,
    confirm: Vec<String>,
    start_checks: bool,
    resolve: Option<Resolve>,
}
impl Flow {
    fn resolver_key(&self, index: usize) -> String {
        format!("resolve.{}.{index}", self.id)
    }
    fn key(&self, index: usize) -> String {
        format!("workflow.{}.{index}", self.id)
    }
    fn validate(&self, input: &Input) -> Result<(), RpcError> {
        if !(1..=32).contains(&self.steps.len())
            || input.prompts.len() != self.steps.len()
            || self.digest.len() != 64
        {
            return Err(invalid("invalid workflow"));
        }
        for (i, s) in self.steps.iter().enumerate() {
            let prior = &self.steps[..i];
            if (!s.required_checks.is_empty() && !s.require_integration)
                || s.required_checks.len() > 32
                || s.required_checks
                    .iter()
                    .enumerate()
                    .any(|(i, c)| c.len() > 32 || !valid(c) || s.required_checks[..i].contains(c))
                || !valid(&s.name)
                || prior.iter().any(|p| p.name == s.name)
                || s.depends_on
                    .iter()
                    .any(|d| !prior.iter().any(|p| p.name == *d))
                || [
                    s.script.is_some(),
                    s.require_user,
                    s.require_review,
                    s.require_integration,
                    s.profile.is_some(),
                ]
                .into_iter()
                .filter(|v| *v)
                .count()
                    != 1
                || (s.profile.is_some()
                    && (s.provider.is_none()
                        || input.prompts[i]
                            .as_ref()
                            .is_none_or(|p| p.trim().is_empty())))
                || (s.require_user && s.depends_on.is_empty())
                || (s.profile.is_none()
                    && !s.require_user
                    && (s.depends_on.len() != 1
                        || !prior
                            .iter()
                            .any(|p| p.name == s.depends_on[0] && p.profile.is_some())))
            {
                return Err(invalid("invalid workflow step"));
            }
        }
        Ok(())
    }
}
pub(super) enum Gate {
    Cycle(RunId, cycle::Approval),
    Resolution(resolution::Verified),
    Integration(RunId, WorkspaceId, Vec<String>),
    Snapshot(RunId, dgc_protocol::ids::AgentId, String, Option<String>),
}
impl Runs {
    pub(super) async fn recheck_gates(
        &self,
        gates: &[Gate],
        request: &str,
        project: &ProjectId,
        deps: &[RunId],
        heads: &[(AttemptId, String)],
    ) -> Result<(), RpcError> {
        for gate in gates {
            let ok = match gate {
                Gate::Cycle(run, proof) if deps.contains(run) => proof.current(self).await?,
                Gate::Resolution(result) if result.request == request => {
                    result.current(self, heads).await?
                }
                Gate::Integration(run, ws, required) if deps.contains(run) => {
                    self.integration_gate(run, project, required)
                        .await?
                        .as_ref()
                        == Some(ws)
                }
                Gate::Snapshot(run, agent, snapshot, script) if deps.contains(run) => {
                    let report = self
                        .review_status(AgentIdParams { id: agent.clone() })
                        .await?;
                    report.snapshot.as_ref() == Some(snapshot)
                        && match script {
                            Some(script) => report.checks.iter().any(|c| {
                                &c.script == script
                                    && &c.snapshot == snapshot
                                    && c.verdict == Verdict::Passed
                            }),
                            None => report.approved(),
                        }
                }
                _ => continue,
            };
            if !ok {
                return Err(invalid("workflow evidence changed"));
            }
        }
        if self.prerequisites(project, deps).await? != heads {
            return Err(invalid("workflow prerequisite changed"));
        }
        Ok(())
    }

    pub(super) fn workflow_label(&self, run: &Run) -> Option<String> {
        run.origin.as_ref()?.workflow_digest.as_ref()?;
        let (id, index) = run.request_id.strip_prefix("workflow.")?.rsplit_once('.')?;
        if !valid_id(id) {
            return None;
        }
        let f = self.agents.shared.store.workflow(id).ok()??;
        let i: usize = index.parse().ok()?;
        Some(format!(
            "{id}  {}/{} {}  {}",
            i + 1,
            f.steps.len(),
            f.steps.get(i)?.name,
            f.phase
        ))
    }
    pub(super) async fn workflow(&self, action: Action) -> Result<Value, RpcError> {
        let store = &self.agents.shared.store;
        let id = match &action {
            Action::Capabilities => {
                return Ok(
                    json!({"guarded_turns":true,"daemon_drive":true,"github_delivery":true,"development_cycle":true,"resolution":true}),
                );
            }
            Action::List => {
                let active = self.flows.lock().await;
                let workflows=store.workflows().map_err(unavailable)?.into_iter().map(|mut f|{
                    f.reconcile_view(&active);
                    json!({"id":f.id,"project":f.project,"phase":f.phase,
                        "auto_advance":f.driver.is_some(),"auto_stop":f.auto_stop,"steps":f.steps.len()})
                }).collect::<Vec<_>>();
                return Ok(json!({"guarded_turns":true,"daemon_drive":true,"workflows":workflows}));
            }
            Action::Inspect { id, .. }
            | Action::Show { id }
            | Action::Ship(Plan { id, .. })
            | Action::Cycle(Plan { id, .. })
            | Action::Drive(Plan { id, .. })
            | Action::Advance(Plan { id, .. })
            | Action::StopAuto { id }
            | Action::Retry { id, .. }
            | Action::Pause { id }
            | Action::Resume { id }
            | Action::Cancel { id } => id,
        };
        if !valid_id(id) {
            return Err(invalid("expected workflow ID NAME.REQUEST"));
        }
        let mut active = self.flows.lock().await;
        let saved = store.workflow(id).map_err(unavailable)?;
        if saved.as_ref().is_some_and(|r| r.id != *id) {
            return Err(invalid("workflow ID mismatch"));
        }
        let shipping = matches!(action, Action::Ship(_));
        let cycle = shipping || matches!(action, Action::Cycle(_));
        let background = cycle || matches!(action, Action::Drive(_));
        if let Action::Advance(plan)
        | Action::Drive(plan)
        | Action::Cycle(plan)
        | Action::Ship(plan) = action
        {
            if plan.publish.is_some() != shipping {
                return Err(invalid("explicit delivery action required"));
            }
            if plan.cycle_check.is_some() != cycle {
                return Err(invalid("explicit cycle action and test name required"));
            }
            let Plan {
                publish,
                cycle_check,
                id,
                project,
                base,
                steps,
                digest,
                prompts,
                confirm,
                start_checks,
                continuous,
                resolve,
            } = plan;
            if background
                && (resolve.is_some() || !confirm.is_empty() || start_checks || continuous)
            {
                return Err(invalid(
                    "daemon drive cannot confirm gates, resolve or start checks",
                ));
            }
            if let Some(r) = &resolve {
                integration::validate(std::slice::from_ref(&r.check))?;
                if saved.is_none()
                    || continuous
                    || start_checks
                    || !steps.iter().any(|s| {
                        s.name == r.step && s.profile.is_some() && !s.depends_on.is_empty()
                    })
                {
                    return Err(invalid("resolve an existing dependent workflow step"));
                }
            }
            let mut input = Input {
                resolve: resolve.map(|r| *r),
                prompts,
                confirm,
                start_checks,
            };
            let delivery = publish
                .map(|t| ship::Delivery::new(t, &base, &steps))
                .transpose()?;
            let mut f = Flow {
                delivery,
                cycle: cycle_check
                    .map(|check| cycle::Cycle::new(check, steps.len()))
                    .transpose()?,
                driver: None,
                auto_stop: None,
                id,
                project,
                base,
                steps,
                digest,
                phase: "active".into(),
            };
            if let Some(old) = &saved {
                if old.delivery.as_ref().map(|d| &d.target)
                    != f.delivery.as_ref().map(|d| &d.target)
                {
                    return Err(invalid("workflow delivery target changed"));
                }
                f.delivery = old.delivery.clone();
                f.restore_repairs(&mut input)?;
            }
            f.validate(&input)?;
            if background {
                f.enable(&self.agents, &input)?;
            }
            if let Some(mut old) = saved {
                if old.phase != "active"
                    || old.digest != f.digest
                    || old.cycle.as_ref().map(|c| &c.check) != f.cycle.as_ref().map(|c| &c.check)
                    || old.steps != f.steps
                    || old.project != f.project
                    || old.base != f.base
                {
                    return Err(invalid("workflow paused, cancelled or changed"));
                }
                if let Some(driver) = &old.driver {
                    if background
                        && f.driver
                            .as_ref()
                            .is_some_and(|new| new.binding == driver.binding)
                    {
                        if !active.contains(&old.id) {
                            return self.drive_once(&mut old, &mut active).await;
                        }
                        return self.evaluate(&old, None, &[], None).await;
                    }
                    return Err(invalid("stop automatic advancement first"));
                }
                f.cycle = old.cycle;
                if let Some(d) = &mut f.delivery {
                    d.rearm();
                }
                if let Some(c) = &mut f.cycle {
                    c.rearm();
                }
            } else {
                // On upgrade, a mismatched plan must not take ownership of an
                // older run merely by spelling its deterministic key.
                for r in self.records()?.iter().filter(|r| r.request_id == f.key(0)) {
                    if !r.origin.as_ref().is_some_and(|o| {
                        o.project_id == f.project
                            && o.workflow_digest.as_ref() == Some(&f.digest)
                            && o.base == f.base
                    }) {
                        return Err(invalid("workflow definition changed"));
                    }
                }
                // Make partial reservations discoverable. Arm only after
                // the first turn has durably recorded its receipts.
                let driver = f.driver.take();
                store.save_workflow(&f).map_err(unavailable)?;
                f.driver = driver;
            }
            if background {
                return self.drive_once(&mut f, &mut active).await;
            }
            if continuous {
                // Only admit a new wave when the previous one is fully settled.
                // A ready sibling does not override a failure or permission gate.
                let state = self.evaluate(&f, None, &[], None).await?;
                if !can_advance(&state) {
                    return Ok(state);
                }
            }
            return self.evaluate(&f, Some(input), &[], None).await;
        }
        let mut f = saved.ok_or_else(|| invalid("workflow missing"))?;
        if matches!(action, Action::Inspect { .. } | Action::Show { .. }) {
            f.reconcile_view(&active);
        }
        match action {
            Action::Inspect {
                preview, confirm, ..
            } => {
                let mut state = self.evaluate(&f, None, &confirm, Some(&preview)).await?;
                if let Some(rows) = state["steps"].as_array_mut() {
                    for (row, step) in rows.iter_mut().zip(&f.steps) {
                        row["profile"] = json!(step.profile);
                        row["provider"] = json!(step.provider);
                    }
                }
                state["source_base"] = json!(f.base);
                state["project"] = json!(f.project);
                return Ok(state);
            }
            Action::Show { .. } => return self.evaluate(&f, None, &[], None).await,
            Action::Pause { .. } if f.phase == "active" => {
                if let Some(d) = &mut f.delivery {
                    d.invalidate_reads();
                }
                f.phase = "paused".into();
            }
            Action::Resume { .. } if f.phase == "paused" => f.phase = "active".into(),
            Action::Cancel { .. } => {
                f.phase = "cancelled".into();
                f.disable("cancelled");
            }
            Action::StopAuto { .. } => f.disable("stopped"),
            Action::Retry {
                step,
                attempt,
                confirm,
                ..
            } if f.phase == "active" && f.driver.is_none() => {
                let report = self.evaluate(&f, None, &confirm, None).await?;
                let row = report["steps"]
                    .as_array()
                    .and_then(|rows| {
                        rows.iter()
                            .find(|s| s["name"] == step && s["eligible"] != false)
                            .map(|s| {
                                if s["status"] == "resolution_failed" {
                                    &s["resolver"]
                                } else {
                                    s
                                }
                            })
                            .filter(|s| {
                                s["status"] == "failed" && s["attempt_id"] == json!(attempt)
                            })
                    })
                    .ok_or_else(|| invalid("expected current failed workflow attempt"))?;
                let id = serde_json::from_value(row["run_id"].clone())
                    .map_err(|_| invalid("workflow run missing"))?;
                self.retry(RunAction { id, attempt }).await?;
                return self.evaluate(&f, None, &[], None).await;
            }
            _ => return Err(invalid("workflow transition refused")),
        }
        self.persist(&f, &mut active)?;
        Ok(self.evaluate(&f,None,&[],None).await.unwrap_or_else(|_|json!({"id":f.id,"phase":f.phase,"reason":"observation_unavailable","complete":false})))
    }

    async fn integration_gate(
        &self,
        run: &RunId,
        project: &ProjectId,
        required: &[String],
    ) -> Result<Option<WorkspaceId>, RpcError> {
        let heads = match self.prerequisites(project, std::slice::from_ref(run)).await {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let mut after = None;
        let mut latest = None;
        loop {
            let result = self
                .integrations(integration::Query {
                    run: run.clone(),
                    workspace: None,
                    after,
                })
                .await?;
            let row = &result["integrations"][0];
            if row["heads"] == json!(heads) {
                latest = if row["passed"] == true
                    && required.iter().all(|n| {
                        row["scripts"]
                            .as_array()
                            .is_some_and(|scripts| scripts.iter().any(|s| s == n))
                    }) {
                    serde_json::from_value(row["workspace_id"].clone()).ok()
                } else {
                    None
                };
            }
            after = serde_json::from_value(result["next"].clone())
                .map_err(|_| invalid("integration cursor unavailable"))?;
            if after.is_none() {
                return Ok(latest);
            }
        }
    }

    async fn evaluate(
        &self,
        f: &Flow,
        input: Option<Input>,
        confirm: &[String],
        preview: Option<&resolution::Preview>,
    ) -> Result<Value, RpcError> {
        let records = self.records()?;
        let mut ready = HashMap::<String, Vec<RunId>>::new();
        let mut rows = vec![];
        let mut pinned = f.base.clone();
        let mut gates = Vec::new();
        for (i, s) in f.steps.iter().enumerate() {
            let mut row = json!({"name":s.name,"status":"blocked","depends_on":s.depends_on});
            if !s.depends_on.iter().all(|d| ready.contains_key(d)) {
                // Never hide an already submitted step when a manual or
                // evidence gate has since closed. Observation grants no retry.
                if let Some(record) = records.iter().find(|r| {
                    r.request_id == f.key(i)
                        && r.origin.as_ref().is_some_and(|o| {
                            o.workflow_digest.is_some() && o.project_id == f.project
                        })
                }) && let Some(view) = self.page(Some(record.id.clone()), false)?.run
                    && let Some(a) = view.tasks.first().and_then(|t| t.attempts.last())
                {
                    row["eligible"] = json!(false);
                    row["run_id"] = json!(record.id);
                    row["attempt_id"] = json!(a.attempt.id);
                    row["agent_id"] = json!(a.attempt.agent_id);
                    row["status"] = json!(a.status);
                }
                rows.push(row);
                continue;
            }
            let mut deps = vec![];
            for d in &s.depends_on {
                for r in &ready[d] {
                    if !deps.contains(r) {
                        deps.push(r.clone())
                    }
                }
            }
            let key = f.key(i);
            if let Some(provider) = s.provider.filter(|_| s.profile.is_some()) {
                let request = input.as_ref().and_then(|v| v.resolve.as_ref());
                let active = input
                    .as_ref()
                    .filter(|_| request.is_none_or(|r| r.step == s.name));
                let existing = records.iter().find(|r| r.request_id == key);
                let resolver_key = f.resolver_key(i);
                let resolver = records.iter().find(|r| r.request_id == resolver_key);
                if let Some(record) = existing {
                    let resolved_by = record.origin.as_ref().and_then(|o| o.resolved_by.as_ref());
                    if let Some(req) = active.and(request) {
                        let r = resolver
                            .filter(|r| resolved_by == Some(&r.id))
                            .ok_or_else(|| invalid("step already submitted without resolution"))?;
                        resolution::check_request(r, req)?;
                    }
                }
                if !deps.is_empty() && existing.is_none() {
                    let ctx = Conflict {
                        flow: f,
                        index: i,
                        pinned: &pinned,
                        deps: &deps,
                        resolver,
                        request: active.and(request),
                        preview: preview.filter(|p| p.step == s.name),
                        gates: &gates,
                    };
                    let result = self.conflict(ctx, &mut row).await?;
                    let clean = row["status"] == "ready";
                    if active.is_none()
                        || (request.is_some() && result.is_none())
                        || (!clean && request.is_none())
                    {
                        rows.push(row);
                        continue;
                    }
                    if let Some(gate) = result {
                        gates.push(gate);
                    }
                }
                let id = if let Some(input) = active {
                    self.reserve(
                        StartRun {
                            development: None,
                            project_id: f.project.clone(),
                            request_id: key,
                            base: f.repair_base(i).unwrap_or(&pinned).to_owned(),
                            workflow_digest: Some(f.digest.clone()),
                            provider,
                            profile: s.profile.clone(),
                            depends_on: deps,
                            tasks: vec![
                                input.prompts[i]
                                    .clone()
                                    .ok_or_else(|| invalid("prompt missing"))?,
                            ],
                        },
                        &gates,
                        f.driver.as_ref().map(|d| d.binding.as_str()),
                    )
                    .await?
                } else if let Some(r) = records.iter().find(|r| {
                    r.request_id == key
                        && r.origin.as_ref().is_some_and(|o| {
                            o.workflow_digest.is_some() && o.project_id == f.project
                        })
                }) {
                    if deps.is_empty()
                        && r.origin.as_ref().and_then(|o| o.workflow_digest.as_ref())
                            != Some(&f.digest)
                    {
                        return Err(invalid("workflow digest mismatch"));
                    }
                    if !deps.is_empty() {
                        use sha2::{Digest, Sha256};
                        let expected =
                            if let Ok(heads) = self.prerequisites(&f.project, &deps).await {
                                let data = serde_json::to_vec(&(&f.digest, &heads))
                                    .map_err(|_| invalid("cannot identify prerequisites"))?;
                                Some(format!("{:x}", Sha256::digest(data)))
                            } else {
                                None
                            };
                        if expected.is_none()
                            || r.origin.as_ref().and_then(|o| o.workflow_digest.as_ref())
                                != expected.as_ref()
                        {
                            row["stale_dependencies"] = json!(true);
                            row["eligible"] = json!(false);
                            if let Some(view) = self.page(Some(r.id.clone()), false)?.run
                                && let Some(a) = view.tasks.first().and_then(|t| t.attempts.last())
                            {
                                row["run_id"] = json!(r.id);
                                row["attempt_id"] = json!(a.attempt.id);
                                row["agent_id"] = json!(a.attempt.agent_id);
                                row["status"] = json!(a.status);
                            }
                            rows.push(row);
                            continue;
                        }
                    }
                    r.id.clone()
                } else {
                    row["status"] = json!("ready");
                    rows.push(row);
                    continue;
                };
                let run = self
                    .page(Some(id.clone()), false)?
                    .run
                    .ok_or_else(|| invalid("workflow run missing"))?;
                if let Some(resolver) = &run.origin.resolved_by {
                    row["resolved_by"] = json!(resolver);
                }
                if i == 0 {
                    pinned = run.origin.base_commit;
                }
                let t = run
                    .tasks
                    .first()
                    .ok_or_else(|| invalid("workflow task missing"))?;
                let a = t
                    .attempts
                    .last()
                    .ok_or_else(|| invalid("attempt missing"))?;
                row["run_id"] = json!(id);
                row["attempt_id"] = json!(a.attempt.id);
                row["agent_id"] = json!(a.attempt.agent_id);
                row["status"] = json!(a.status);
                if a.status == AttemptStatus::Succeeded {
                    if a.attempt.stop_confirmed && !a.attempt.stop_requested && t.slot.is_none() {
                        match self
                            .latest_result(&a.attempt.agent_id)
                            .and_then(|(_, outcome)| outcome)
                        {
                            Some(TurnOutcome::Succeeded) => {
                                let mut accepted = true;
                                if let Some(cycle) = &f.cycle {
                                    let decision =
                                        self.cycle_decision(cycle, i, &a.attempt).await?;
                                    row["status"] = json!(decision.step_status());
                                    if let cycle::Decision::Approved(proof) = decision {
                                        gates.push(Gate::Cycle(id.clone(), proof));
                                    } else {
                                        accepted = false;
                                    }
                                }
                                if accepted {
                                    ready.insert(s.name.clone(), vec![id]);
                                }
                            }
                            Some(TurnOutcome::Failed) => row["status"] = json!("failed"),
                            Some(TurnOutcome::Interrupted) => row["status"] = json!("interrupted"),
                            _ => row["status"] = json!("needs_review"),
                        }
                    } else {
                        row["status"] = json!("awaiting_stop");
                    }
                }
                if let Some(cycle) = &f.cycle {
                    cycle.annotate(self, i, &a.attempt, &mut row)?;
                }
            } else if s.require_user {
                if confirm.contains(&s.name)
                    || input.as_ref().is_some_and(|p| p.confirm.contains(&s.name))
                {
                    row["status"] = json!("confirmed");
                    ready.insert(s.name.clone(), deps);
                } else {
                    row["status"] = json!("needs_confirmation");
                }
            } else {
                let run = deps
                    .first()
                    .ok_or_else(|| invalid("missing prerequisite"))?;
                let a = self
                    .agents
                    .run_record(run)?
                    .tasks
                    .into_iter()
                    .next()
                    .and_then(|t| t.attempts.last().cloned())
                    .ok_or_else(|| invalid("missing prerequisite attempt"))?;
                let agent = a.agent_id;
                row["agent_id"] = json!(agent);
                if s.require_integration {
                    if let Some(ws) = self
                        .integration_gate(run, &f.project, &s.required_checks)
                        .await?
                    {
                        gates.push(Gate::Integration(
                            run.clone(),
                            ws.clone(),
                            s.required_checks.clone(),
                        ));
                        row["workspace_id"] = json!(ws);
                        row["status"] = json!("passed");
                        ready.insert(s.name.clone(), deps);
                    } else {
                        row["status"] = json!("needs_integration");
                    }
                } else {
                    let report = self
                        .review_status(AgentIdParams { id: agent.clone() })
                        .await?;
                    row["snapshot"] = json!(report.snapshot);
                    if s.require_review {
                        row["open_findings"] = json!(report.open_findings);
                        if report.approved() {
                            gates.push(Gate::Snapshot(
                                run.clone(),
                                agent.clone(),
                                report
                                    .snapshot
                                    .clone()
                                    .ok_or_else(|| invalid("missing gate snapshot"))?,
                                s.script.clone(),
                            ));
                            row["status"] = json!("passed");
                            ready.insert(s.name.clone(), deps);
                        } else {
                            row["status"] = json!("needs_review");
                        }
                    } else if let Some(script) = &s.script {
                        let check = report.checks.iter().find(|c| {
                            c.script == *script && report.snapshot.as_ref() == Some(&c.snapshot)
                        });
                        if check.is_some_and(|c| c.verdict == Verdict::Passed) {
                            gates.push(Gate::Snapshot(
                                run.clone(),
                                agent.clone(),
                                report
                                    .snapshot
                                    .clone()
                                    .ok_or_else(|| invalid("missing gate snapshot"))?,
                                s.script.clone(),
                            ));
                            row["status"] = json!("passed");
                            ready.insert(s.name.clone(), deps);
                        } else if input.as_ref().is_some_and(|p| p.start_checks) && check.is_none()
                        {
                            self.verify(Verify {
                                expected_turn: None,
                                agent_id: agent,
                                script: script.clone(),
                                snapshot: report
                                    .snapshot
                                    .ok_or_else(|| invalid("verification snapshot unavailable"))?,
                            })
                            .await?;
                            row["status"] = json!("verification_started");
                        } else if check.is_some_and(|c| c.verdict == Verdict::Failed) {
                            row["status"] = json!("failed");
                        } else if self
                            .scripts
                            .has_running(&self.agents.get(&agent)?.workspace_id)
                        {
                            row["status"] = json!("verification_started");
                        } else {
                            row["status"] = json!("needs_verification");
                        }
                    }
                }
            }
            rows.push(row);
        }
        let all_ready = ready.len() == rows.len() && f.phase == "active";
        let integration = if let Some(cycle) = &f.cycle {
            self.cycle_integration(f, cycle, &rows, all_ready).await?
        } else {
            Value::Null
        };
        let local_pass = all_ready && (f.cycle.is_none() || integration["status"] == "passed");
        let complete = local_pass && f.delivery.as_ref().is_none_or(ship::Delivery::merged);
        let has = |status: &str| rows.iter().any(|r| r["status"] == status);
        let reason = if f.phase != "active" {
            &f.phase
        } else if complete {
            "complete"
        } else if local_pass && let Some(d) = &f.delivery {
            d.reason(f.driver.is_some())
        } else if has("waiting_permission") {
            "waiting_permission"
        } else if integration["status"] == "merge_unavailable"
            || has("conflict")
            || has("manual_conflict")
        {
            "conflict"
        } else if integration["status"] == "failed" || has("failed") || has("resolution_failed") {
            "failed"
        } else if has("interrupted") {
            "interrupted"
        } else if integration["status"] == "stale"
            || has("needs_review")
            || rows.iter().any(|r| r["stale_dependencies"] == true)
        {
            "needs_review"
        } else if f
            .cycle
            .as_ref()
            .is_some_and(|cycle| cycle.blocked(&rows, &integration))
        {
            "action_required"
        } else if (f.driver.is_some()
            && f.cycle.is_some()
            && (all_ready || has("test_ready") || has("review_ready") || has("fix_ready")))
            || [
                "testing",
                "reviewing",
                "fixing",
                "queued",
                "starting",
                "running",
                "stopping",
                "awaiting_stop",
                "verification_started",
                "resolving",
                "verifying",
            ]
            .into_iter()
            .any(has)
        {
            "running"
        } else {
            "action_required"
        };
        Ok(
            json!({"id":f.id,"digest":f.digest,"phase":f.phase,"base":pinned,"cycle_check":f.cycle.as_ref().map(|c|&c.check),"integration":integration,"delivery":f.delivery.as_ref().map(ship::Delivery::view),"auto_advance":f.driver.is_some(),"auto_stop":f.auto_stop,"steps":rows,"complete":complete,"reason":reason}),
        )
    }
}

fn can_advance(state: &Value) -> bool {
    state["reason"] == "action_required"
        && state["steps"].as_array().is_some_and(|rows| {
            rows.iter().any(|r| r["status"] == "ready")
                && rows.iter().all(|r| {
                    matches!(
                        r["status"].as_str(),
                        Some("ready" | "blocked" | "succeeded")
                    )
                })
        })
}

#[test]
fn m20_sibling_gate_precedes_ready_work() {
    for reason in [
        "failed",
        "waiting_permission",
        "running",
        "interrupted",
        "needs_review",
        "action_required",
    ] {
        let state = json!({"reason":reason,"steps":[{"status":"succeeded"},{"status":"ready"}]});
        assert_eq!(can_advance(&state), reason == "action_required");
    }
}
