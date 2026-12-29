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
            for task in run.tasks {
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
                items.push(json!({"kind":kind,"run_id":run.id,"agent_id":a.agent_id,"attempt_id":a.id,"failure_stage":a.failure_stage,"status":view.status}));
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
