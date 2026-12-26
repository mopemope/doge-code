//! Read-only observation. A successful RPC or an idle agent is not a turn result.
use super::{CliResult, connect, stdout::write_line};
use crate::output::{escape_json_line, escape_line, state_name};
use dgc_client::{Client, list_agents, list_permissions};
use dgc_protocol::{
    event::{AgentEvent, EventKind, TurnOutcome},
    ids::{AgentId, AttemptId, RunId},
    methods::{
        AGENT_EVENTS, AGENT_GET, AgentEventsParams, AgentEventsQuery, AgentIdParams, RUN_LIST,
        SCHEDULE_LIST, ScheduleListResult,
    },
    model::{Agent, AgentState},
    run::{AttemptStatus, RunPage, Slot},
};
use serde_json::{Value, json};
use std::{collections::HashMap, process::ExitCode, time::Duration};

#[derive(clap::Args)]
pub struct Wait {
    #[arg(required=true,num_args=1..)]
    ids: Vec<AgentId>,
    /// Require every agent to finish (default).
    #[arg(long, conflicts_with = "any")]
    all: bool,
    /// Stop on the first result.
    #[arg(long)]
    any: bool,
    #[arg(long,value_parser=duration)]
    timeout: Option<Duration>,
}

pub(super) fn duration(s: &str) -> Result<Duration, &'static str> {
    if let Some(n) = s.strip_suffix('s') {
        return n
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .map(Duration::from_secs)
            .ok_or("expected positive seconds");
    }
    super::parse_duration(s).map_err(|_| "expected a positive duration such as 30s, 10m, 2h or 1d")
}

/// Queue discards and permission cancellations can span multiple pages
/// after completion. Do not cross a gap or an unfinished turn to find one.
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

async fn observe(client: &mut Client, a: &Agent) -> CliResult<Value> {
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

pub async fn wait(args: Wait, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    let mut targets = Vec::new();
    for id in args.ids {
        if targets.iter().any(|v: &Value| v["agent_id"] == id.as_str()) {
            return Err("duplicate agent ID".into());
        }
        targets.push(json!({"agent_id":id,"status":"pending"}));
    }
    let poll = async {
        loop {
            for target in &mut targets {
                if finished(target) {
                    continue;
                }
                let id = serde_json::from_value(target["agent_id"].clone())?;
                let agent: Agent = client.call(AGENT_GET, &AgentIdParams { id }).await?;
                *target = observe(&mut client, &agent).await?;
            }
            if let Some(reason) = decision(&targets, args.any) {
                return Ok::<_, Box<dyn std::error::Error>>(reason);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    let reason = with_timeout(args.timeout, poll).await?;
    report(reason, targets, json)
}

pub(super) async fn wait_run(
    mut client: Client,
    id: RunId,
    timeout: Option<Duration>,
    json: bool,
) -> CliResult<ExitCode> {
    let mut pinned: Vec<AttemptId> = Vec::new();
    let mut targets = Vec::new();
    let poll = async {
        loop {
            let page: RunPage = client.call(RUN_LIST, &json!({"id":id})).await?;
            let run = page
                .run
                .filter(|run| run.id == id)
                .ok_or("run unavailable")?;
            if pinned.is_empty() {
                for task in &run.tasks {
                    pinned.push(
                        task.attempts
                            .last()
                            .ok_or("missing attempt")?
                            .attempt
                            .id
                            .clone(),
                    );
                }
            }
            let mut current = Vec::new();
            for attempt in &pinned {
                let view = run
                    .tasks
                    .iter()
                    .flat_map(|t| &t.attempts)
                    .find(|a| a.attempt.id == *attempt)
                    .ok_or("original attempt unavailable")?;
                let a = &view.attempt;
                current.push(json!({"run_id":id,"attempt_id":attempt,"turn_id":a.turn_id,"agent_id":a.agent_id,"status":view.status,"stop_confirmed":a.stop_confirmed}));
            }
            targets = current;
            if let Some(reason) = decision(&targets, false) {
                return Ok::<_, Box<dyn std::error::Error>>(reason);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    let reason = with_timeout(timeout, poll).await?;
    report(reason, targets, json)
}

async fn with_timeout(
    timeout: Option<Duration>,
    poll: impl Future<Output = CliResult<&'static str>>,
) -> CliResult<&'static str> {
    match timeout {
        Some(limit) => tokio::time::timeout(limit, poll)
            .await
            .unwrap_or(Ok("timeout")),
        None => poll.await,
    }
}
fn finished(row: &Value) -> bool {
    matches!(
        row["status"].as_str(),
        Some("failed" | "interrupted" | "succeeded" | "needs_review")
    )
}
fn decision(rows: &[Value], any: bool) -> Option<&'static str> {
    let has = |s: &str| rows.iter().any(|v| v["status"] == s);
    if rows.is_empty() || has("needs_review") {
        return Some("needs_review");
    }
    if has("waiting_permission") {
        return Some("waiting_permission");
    }
    if if any {
        rows.iter().any(finished)
    } else {
        rows.iter().all(finished)
    } {
        return Some(if has("failed") {
            "failed"
        } else if has("interrupted") {
            "interrupted"
        } else {
            "succeeded"
        });
    }
    None
}
fn report(reason: &str, targets: Vec<Value>, json: bool) -> CliResult<ExitCode> {
    if json {
        write_line!(
            "{}",
            escape_json_line(&json!({"reason":reason,"targets":targets}).to_string())
        )?;
    } else {
        for t in targets {
            write_line!(
                "{}  {}  {}",
                escape_line(t["agent_id"].as_str().unwrap_or("-")),
                escape_line(t["attempt_id"].as_str().unwrap_or("")),
                escape_line(t["status"].as_str().unwrap_or("-"))
            )?;
        }
        write_line!("{reason}")?;
    }
    Ok(ExitCode::from(match reason {
        "succeeded" => 0,
        "failed" => 3,
        "waiting_permission" => 4,
        "needs_review" => 5,
        "interrupted" => 6,
        "timeout" => 124,
        _ => 1,
    }))
}

pub async fn overview(attention: bool, storage: bool, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    let agents = list_agents(&mut client, Default::default()).await?;
    let permissions = list_permissions(&mut client, None).await?;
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
                let mut item = observe(&mut client, a).await?;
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
        if json {
            write_line!("{}", escape_json_line(&json!({"items":items}).to_string()))?;
        } else if items.is_empty() {
            write_line!("No items need attention")?;
        } else {
            for row in items {
                let fields = [
                    "at",
                    "kind",
                    "agent_id",
                    "permission_id",
                    "run_id",
                    "attempt_id",
                    "failure_stage",
                    "schedule_id",
                ]
                .into_iter()
                .filter_map(|k| row[k].as_str())
                .map(escape_line)
                .collect::<Vec<_>>();
                write_line!("{}", fields.join("  "))?;
            }
        }
    } else {
        let count = |state| agents.iter().filter(|a| a.state == state).count();
        let running = count(AgentState::Running) + count(AgentState::Starting);
        let idle = count(AgentState::Idle);
        let failed = count(AgentState::Failed);
        let pending = permissions.len();
        let issues = items
            .iter()
            .filter(|i| i["kind"] == "schedule_issue")
            .count();
        let usage = if storage {
            Some(storage_report(&super::resolve_paths()?.state_dir)?)
        } else {
            None
        };
        if json {
            let mut summary = json!({"running":running,"idle":idle,"failed":failed,"pending":pending,"queued":queued,"slots_used":used,"slot_limit":limit,"schedule_issues":issues});
            if let Some(usage) = usage {
                summary["storage_bytes"] = usage;
            }
            write_line!("{}", summary)?;
        } else {
            if let Some(usage) = usage {
                write_line!("Retained bytes  {usage}")?;
            }
            write_line!(
                "Agents  {running} running  {idle} idle  {failed} failed\nPermissions  {pending} pending\nRuns  {used}/{limit} slots  {queued} queued\nSchedules  {issues} with recent issues"
            )?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

// Count logical sizes only, never opening the logs or inspecting worktrees.
// Stop at known state depths. A rotation or purge can remove a listed file.
fn storage_report(root: &std::path::Path) -> std::io::Result<Value> {
    fn size(path: &std::path::Path, depth: u8) -> std::io::Result<u64> {
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        if meta.is_file() {
            return Ok(meta.len());
        }
        if !meta.is_dir() || depth == 0 {
            return Ok(0);
        }
        let mut bytes = 0u64;
        for entry in path.read_dir()? {
            bytes = bytes.saturating_add(size(&entry?.path(), depth - 1)?);
        }
        Ok(bytes)
    }
    let mut report = json!({});
    for (name, depth) in [
        ("agents", 2),
        ("runs", 1),
        ("workspaces", 1),
        ("schedules", 1),
        ("scripts", 2),
        ("daemon.log", 0),
    ] {
        report[name] = json!(size(&root.join(name), depth)?);
    }
    Ok(report)
}
