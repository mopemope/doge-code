//! Read-only snapshot for status, attention, and the TUI.
use crate::output::state_name;
use dgc_client::{Client, list_agents, list_permissions};
use dgc_protocol::{
    event::{AgentEvent, EventKind, TurnOutcome},
    ids::AgentId,
    methods::{
        AGENT_EVENTS, AgentEventsParams, AgentEventsQuery, RUN_LIST, SCHEDULE_LIST,
        ScheduleListResult,
    },
    model::{Agent, AgentState},
    run::{AttemptStatus, RunPage, Slot},
};
use serde_json::{Value, json};
use std::collections::HashMap;
type CliResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) struct Report {
    pub items: Vec<Value>,
    pub agents: Vec<Agent>,
    pub pending: usize,
    pub used: usize,
    pub limit: usize,
    pub queued: usize,
}
async fn latest_completion(client: &mut Client, id: &AgentId) -> CliResult<Option<AgentEvent>> {
    let mut before = None;
    loop {
        let query = AgentEventsQuery {
            page: AgentEventsParams {
                agent_id: id.clone(),
                since_seq: before.unwrap_or(0),
                limit: 128,
                tail: before.is_none().then_some(16),
            },
            reverse: before.is_some(),
        };
        let mut data: Value = client.call(AGENT_EVENTS, &query).await?;
        let events: Vec<AgentEvent> = serde_json::from_value(data["events"].take())?;
        if events.is_empty() {
            return Ok(None);
        }
        for e in events.into_iter().rev() {
            if e.agent_id != *id || before.is_some_and(|n| e.seq.checked_add(1) != Some(n)) {
                return Ok(None);
            }
            before = Some(e.seq);
            match e.kind {
                EventKind::TurnCompleted { .. } => return Ok(e.turn_id.is_some().then_some(e)),
                EventKind::TurnStarted
                | EventKind::UserMessage { .. }
                | EventKind::StateChanged {
                    state: AgentState::Starting | AgentState::Running,
                } => return Ok(None),
                _ => {}
            }
        }
        if before == Some(1) {
            return Ok(None);
        }
    }
}

pub(crate) async fn observe(client: &mut Client, a: &Agent) -> CliResult<Value> {
    let mut item =
        json!({"agent_id":a.id,"state":a.state,"status":state_name(a.state),"at":a.created_at});
    if matches!(
        a.state,
        AgentState::Idle | AgentState::Stopped | AgentState::Archived | AgentState::Failed
    ) {
        let event = latest_completion(client, &a.id).await?;
        // Archiving changes the state but preserves the last session's error.
        // Only a new session clears it.
        let failed = a.state == AgentState::Failed
            || (a.state == AgentState::Archived && a.last_error.is_some());
        let result = match event.as_ref().map(|e| &e.kind) {
            Some(EventKind::TurnCompleted { outcome, .. }) => match outcome {
                TurnOutcome::Succeeded if !failed => "succeeded",
                TurnOutcome::Succeeded | TurnOutcome::Failed => "failed",
                // A late provider failure can invalidate the interrupt receipt.
                TurnOutcome::Interrupted if failed => "needs_review",
                TurnOutcome::Interrupted => "interrupted",
                TurnOutcome::Unknown => "needs_review",
            },
            _ if failed => "failed",
            _ => "needs_review",
        };
        item["status"] = json!(result);
        if let Some(e) = event {
            item["turn_id"] = json!(e.turn_id);
            item["at"] = json!(e.at);
        }
    }
    Ok(item)
}

pub(crate) async fn collect(
    client: &mut Client,
    attention: bool,
    completed: bool,
) -> CliResult<Report> {
    let agents = list_agents(client, Default::default()).await?;
    let permissions = list_permissions(client, None).await?;
    let mut items = Vec::new();
    for p in &permissions {
        items.push(json!({"kind":crate::output::permission_kind(p.kind),"permission_id":p.id,"agent_id":p.agent_id,"at":p.created_at}));
    }
    let mut run_turns = HashMap::new();
    let mut queued = 0;
    let mut cursor = None;
    let mut capacity = None;
    loop {
        let page: RunPage = client
            .call(RUN_LIST, &json!({"id":cursor,"batch":true}))
            .await?;
        capacity.get_or_insert((page.slots_used, page.slot_limit));
        if page
            .older
            .as_ref()
            .zip(cursor.as_ref())
            .is_some_and(|(next, prev)| next >= prev)
        {
            return Err("run cursor did not advance".into());
        }
        for run in page.run.into_iter().chain(page.more) {
            for task in &run.tasks {
                let Some(view) = task.attempts.last() else {
                    continue;
                };
                let a = &view.attempt;
                if attention {
                    run_turns.extend(
                        task.attempts
                            .iter()
                            .map(|v| (v.attempt.agent_id.clone(), v.attempt.turn_id.clone())),
                    );
                }
                if attention
                    && view.status == AttemptStatus::Succeeded
                    && task.slot.is_none()
                    && development(&run)
                    && agents.iter().any(|v| v.id == a.agent_id)
                {
                    let report = inspect(client, &run, task)
                        .await
                        .ok()
                        .map(|v| v.0)
                        .unwrap_or_default();
                    let reason = report["state"].as_str().unwrap_or("unavailable");
                    if matches!(
                        reason,
                        "needs_review" | "needs_verification" | "check_failed" | "unavailable"
                    ) {
                        items.push(json!({"kind":reason,"task_id":task.id,"agent_id":a.agent_id,"run_id":run.id}));
                    }
                }
                let kind = match task.slot {
                    Some(Slot::Resumed) => "resumed",
                    Some(Slot::StopUnconfirmed) => "stop_unconfirmed",
                    _ => match view.status {
                        AttemptStatus::NeedsReview => "needs_review",
                        AttemptStatus::Failed => "failed",
                        AttemptStatus::Queued => {
                            queued += 1;
                            if page.slots_used >= page.slot_limit {
                                "capacity"
                            } else {
                                "queued"
                            }
                        }
                        _ => continue,
                    },
                };
                items.push(json!({"kind":kind,"run_id":run.id,"task_id":task.id,"agent_id":a.agent_id,"attempt_id":a.id,"failure_stage":a.failure_stage,"status":view.status}));
            }
        }
        cursor = page.older;
        if cursor.is_none() {
            break;
        }
    }
    let (used, limit) = capacity.ok_or("missing run capacity")?;
    let schedules: ScheduleListResult = client.call(SCHEDULE_LIST, &json!({})).await?;
    for s in schedules.schedules {
        if let Some(at) = s.last_issue_at {
            items.push(json!({"kind":"schedule_issue","schedule_id":s.id,"consecutive":s.consecutive_issues,"at":dgc_daemon::time::format_rfc3339(i128::from(at)*1000)}));
        }
    }
    if attention {
        for a in &agents {
            if matches!(
                a.state,
                AgentState::Idle | AgentState::Failed | AgentState::Stopped
            ) {
                let mut item = observe(client, a).await?;
                if completed && item["status"] == "succeeded" {
                    item["kind"] = json!("completed");
                    items.push(item);
                    continue;
                }
                // A resume can fail before its first turn. With no turn ID,
                // suppress idle resumes, but keep an actual session failure.
                if let Some(original) = run_turns.get(&a.id)
                    && item["turn_id"]
                        .as_str()
                        .map_or(a.state != AgentState::Failed, |id| id == original.as_str())
                {
                    continue;
                }
                if matches!(item["status"].as_str(), Some("failed" | "needs_review")) {
                    item["kind"] = item["status"].clone();
                    items.push(item);
                }
            }
        }
        items.sort_by(|a, b| b["at"].as_str().cmp(&a["at"].as_str()));
    }
    Ok(Report {
        items,
        agents,
        pending: permissions.len(),
        used,
        limit,
        queued,
    })
}

use dgc_protocol::run::{RunView, TaskView};
pub(crate) fn development(r: &RunView) -> bool {
    r.origin.development.as_ref().is_some_and(|v| !v.plan)
        || r.workflow
            .as_deref()
            .is_some_and(|s| s.starts_with("plan.run_"))
}

pub(crate) async fn inspect(c: &mut Client, r: &RunView, t: &TaskView) -> CliResult<(Value, u8)> {
    use dgc_protocol::{
        event::TurnOutcome,
        methods::*,
        review::{ReviewStatus, Verdict},
    };
    let a = t.attempts.last().ok_or("missing attempt")?;
    let id = &a.attempt.agent_id;
    let required = r
        .origin
        .development
        .as_ref()
        .map(|d| d.checks.clone())
        .unwrap_or_else(|| vec!["check".into()]);
    let mut result = json!({"run_id":r.id,"task_id":t.id,"workspace_id":t.workspace_id,"agent_id":id,"attempt_id":a.attempt.id,"required_checks":required,"complete":false,"state":a.status});
    let code = match a.status {
        _ if t.slot == Some(dgc_protocol::run::Slot::StopUnconfirmed) => {
            result["state"] = json!("stop_unconfirmed");
            5
        }
        _ if t.slot == Some(dgc_protocol::run::Slot::Resumed)
            || (a.status == AttemptStatus::Succeeded && t.slot.is_some()) =>
        {
            let agent: dgc_protocol::model::Agent =
                c.call(AGENT_GET, &AgentIdParams { id: id.clone() }).await?;
            use dgc_protocol::model::AgentState;
            result["state"] = match agent.state {
                AgentState::WaitingPermission => {
                    result["state"] = json!("waiting_permission");
                    return Ok((result, 4));
                }
                AgentState::Idle if !agent.stop_when_idle => json!("follow_up"),
                // One-shot turns publish Idle before closing the provider. Read
                // the final outcome only once the run ledger releases the slot.
                _ => json!("running"),
            };
            1
        }
        AttemptStatus::Failed => 3,
        AttemptStatus::WaitingPermission => 4,
        AttemptStatus::NeedsReview => 5,
        AttemptStatus::Interrupted => 6,
        AttemptStatus::Succeeded
            if a.attempt.stop_confirmed && !a.attempt.stop_requested && t.slot.is_none() =>
        {
            let s: ReviewStatus = c
                .call(REVIEW_STATUS, &AgentIdParams { id: id.clone() })
                .await?;
            result["latest_outcome"] = json!(s.latest_outcome);
            result["latest_turn"] = json!(s.latest_turn);
            result["snapshot"] = json!(s.snapshot);
            result["open_findings"] = json!(s.open_findings);
            result["checks"] = json!(s.checks);
            result["verdict"] = if s.reviews_incomplete {
                json!("inconclusive")
            } else {
                json!(s.reviews.first().map(|v| &v.verdict))
            };
            let scripts: ScriptListResult = c
                .call(SCRIPT_LIST, &json!({"workspace_id":t.workspace_id}))
                .await?;
            result["script_file"] = json!(scripts.file);
            result["script_trust"] = json!(scripts.trust);
            result["missing_checks"] = json!(
                required
                    .iter()
                    .filter(|name| !scripts
                        .scripts
                        .iter()
                        .any(|entry| entry.in_file && &entry.name == *name))
                    .collect::<Vec<_>>()
            );
            // One-shot reviewers publish Idle before the process exits. Wait
            // for the terminal state, but never hang on a manual idle session.
            let review_stopping = if let Some(review) = s
                .reviews
                .first()
                .filter(|r| r.state == dgc_protocol::model::AgentState::Idle)
            {
                let reviewer: dgc_protocol::model::Agent = c
                    .call(
                        AGENT_GET,
                        &AgentIdParams {
                            id: review.agent_id.clone(),
                        },
                    )
                    .await?;
                reviewer.stop_when_idle
            } else {
                false
            };
            let (state, code) = match s.latest_outcome {
                _ if scripts
                    .scripts
                    .iter()
                    .any(|s| s.state == ScriptState::Running) =>
                {
                    ("running", 1)
                }
                _ if s.reviews.first().is_some_and(|r| {
                    r.state == dgc_protocol::model::AgentState::WaitingPermission
                }) =>
                {
                    ("waiting_permission", 4)
                }
                _ if review_stopping
                    || s.reviews.first().is_some_and(|r| {
                        matches!(
                            r.state,
                            dgc_protocol::model::AgentState::Running
                                | dgc_protocol::model::AgentState::Starting
                        )
                    }) =>
                {
                    ("running", 1)
                }
                Some(TurnOutcome::Failed) => ("failed", 3),
                Some(TurnOutcome::Interrupted) => ("interrupted", 6),
                Some(TurnOutcome::Succeeded) if s.snapshot.is_some() => {
                    if s.checks
                        .iter()
                        .any(|v| v.verdict == Verdict::Failed && required.contains(&v.script))
                    {
                        ("check_failed", 3)
                    } else if !required.iter().all(|name| {
                        s.checks.iter().any(|v| {
                            v.script == *name
                                && v.verdict == Verdict::Passed
                                && Some(&v.snapshot) == s.snapshot.as_ref()
                        })
                    }) {
                        ("needs_verification", 1)
                    } else if !s.approved() {
                        ("needs_review", 5)
                    } else {
                        ("complete", 0)
                    }
                }
                _ => ("needs_review", 5),
            };
            result["state"] = json!(state);
            result["complete"] = json!(code == 0);
            code
        }
        _ => {
            result["state"] = json!("running");
            1
        }
    };
    Ok((result, code))
}
