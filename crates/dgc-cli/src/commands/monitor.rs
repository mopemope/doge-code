//! Read-only observation. A successful RPC or an idle agent is not a turn result.
use super::{CliResult, connect, stdout::write_line};
use crate::{
    attention::{Report, collect, observe},
    output::{escape_json_line, escape_line},
};
use dgc_client::Client;
use dgc_protocol::{
    ids::{AgentId, AttemptId, RunId},
    methods::{AGENT_GET, AgentIdParams, RUN_LIST},
    model::{Agent, AgentState},
    run::RunPage,
};
use serde_json::{Value, json};
use std::{collections::HashSet, process::ExitCode, time::Duration};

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
                *target = observe(&mut client, &agent)
                    .await
                    .map_err(|e| e.to_string())?;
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
                let (task, view) = run
                    .tasks
                    .iter()
                    .flat_map(|t| t.attempts.iter().map(move |a| (t, a)))
                    .find(|(_, a)| a.attempt.id == *attempt)
                    .ok_or("original attempt unavailable")?;
                let a = &view.attempt;
                current.push(json!({"run_id":id,"task_id":task.id,"workspace_id":task.workspace_id,"attempt_id":attempt,"turn_id":a.turn_id,"agent_id":a.agent_id,"status":view.status,"stop_confirmed":a.stop_confirmed}));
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
    let Report {
        items,
        agents,
        pending,
        used,
        limit,
        queued,
    } = collect(&mut client, attention, false)
        .await
        .map_err(|e| e.to_string())?;
    if attention {
        if json {
            write_line!("{}", escape_json_line(&json!({"items":items}).to_string()))?;
        } else if items.is_empty() {
            write_line!("No items need attention")?;
        } else {
            for row in items {
                write_line!("{}", format_item(&row))?;
            }
        }
    } else {
        let count = |state| agents.iter().filter(|a| a.state == state).count();
        let running = count(AgentState::Running) + count(AgentState::Starting);
        let idle = count(AgentState::Idle);
        let failed = count(AgentState::Failed);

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
pub(super) fn storage_report(root: &std::path::Path) -> std::io::Result<Value> {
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
    if !root.symlink_metadata()?.is_dir() {
        return Err(std::io::Error::other("expected a state directory"));
    }
    let mut report = json!({});
    for (name, depth) in [
        ("agents", 2),
        ("runs", 1),
        ("checks", 1),
        ("projects", 1),
        ("script-trust", 1),
        ("workspaces", 1),
        ("schedules", 1),
        ("scripts", 2),
        ("daemon.log", 0),
    ] {
        report[name] = json!(size(&root.join(name), depth)?);
    }
    Ok(report)
}

fn format_item(row: &Value) -> String {
    let fields = [
        "at",
        "kind",
        "agent_id",
        "permission_id",
        "run_id",
        "task_id",
        "attempt_id",
        "failure_stage",
        "schedule_id",
    ]
    .into_iter()
    .filter_map(|k| row[k].as_str())
    .map(escape_line)
    .collect::<Vec<_>>();
    let mut line = fields.join("  ");
    if let Some(n) = row["consecutive"].as_u64() {
        line.push_str(&format!("  consecutive={n}"));
    }
    line
}

#[derive(clap::Args)]
pub struct Attention {
    /// Poll for new items and successful completions.
    #[arg(long)]
    watch: bool,
    /// Only notify about schedules after this many consecutive issues.
    #[arg(long,requires="watch",value_parser=clap::value_parser!(u32).range(1..=20))]
    schedule_threshold: Option<u32>,
    /// Ring the terminal bell with new notices.
    #[arg(long, requires = "watch", conflicts_with = "json")]
    bell: bool,
    #[arg(long,requires="watch",value_parser=duration)]
    timeout: Option<Duration>,
}

#[derive(Default)]
struct Changes {
    previous: Option<HashSet<String>>,
}
impl Changes {
    fn update(&mut self, items: Vec<Value>) -> Vec<Value> {
        let mut now = HashSet::new();
        let mut added = Vec::new();
        for row in items {
            // One completion may be observed first as idle, then stopped.
            let key = if row["kind"] == "completed" {
                json!(["completed", row["agent_id"], row["turn_id"]]).to_string()
            } else {
                row.to_string()
            };
            if now.insert(key.clone())
                && self
                    .previous
                    .as_ref()
                    .map_or(row["kind"] != "completed", |seen| !seen.contains(&key))
            {
                added.push(row);
            }
        }
        self.previous = Some(now);
        added
    }
}

pub async fn attention(args: Attention, json: bool) -> CliResult<ExitCode> {
    if !args.watch {
        return overview(true, false, json).await;
    }
    let client = connect().await?;
    async fn stream(
        mut client: Client,
        mut changes: Changes,
        threshold: u32,
        bell: bool,
        json: bool,
    ) -> CliResult<()> {
        loop {
            let report = collect(&mut client, true, true)
                .await
                .map_err(|e| e.to_string())?;
            let rows = changes.update(
                report
                    .items
                    .into_iter()
                    .filter(|row| {
                        row["kind"] != "schedule_issue"
                            || row["consecutive"].as_u64().unwrap_or_default()
                                >= u64::from(threshold)
                    })
                    .collect(),
            );
            if !rows.is_empty() && bell {
                eprint!("\x07");
            }
            for row in rows {
                if json {
                    write_line!("{}", escape_json_line(&row.to_string()))?;
                } else {
                    write_line!("{}", format_item(&row))?;
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
    let watch = stream(
        client,
        Changes::default(),
        args.schedule_threshold.unwrap_or(1),
        args.bell,
        json,
    );
    if let Some(limit) = args.timeout {
        if let Ok(result) = tokio::time::timeout(limit, watch).await {
            result?;
        }
    } else {
        watch.await?;
    }
    Ok(ExitCode::SUCCESS)
}

#[test]
fn monitor_changes_deduplicate_and_notice_new_turns() {
    assert!(
        format_item(&json!({"kind":"schedule_issue","consecutive":3})).contains("consecutive=3")
    );
    let mut changes = Changes::default();
    let rows = vec![
        json!({"kind":"completed","turn_id":"a"}),
        json!({"kind":"schedule_issue","consecutive":2}),
        json!({"kind":"stop_unconfirmed"}),
        json!({"kind":"needs_review"}),
    ];
    assert_eq!(changes.update(rows.clone()).len(), 3);
    assert!(changes.update(rows.clone()).is_empty());
    let mut next = rows;
    next[0]["turn_id"] = json!("b");
    next[1]["consecutive"] = json!(3);
    assert_eq!(changes.update(next).len(), 2);
}

#[test]
fn monitor_attention_task_id() {
    let mut row = json!({
        "at":"now","kind":"needs_review","run_id":"run","attempt_id":"attempt","failure_stage":"check"
    });
    assert_eq!(
        format_item(&row),
        "now  needs_review  run  attempt  check",
        "an absent task_id must not change the line"
    );
    row["task_id"] = json!("task\n\t\x1b[2K\u{9b}\u{202e}");
    assert_eq!(
        format_item(&row),
        r"now  needs_review  run  task\n\t\x1b[2K\u{9b}\u{202e}  attempt  check",
        "task_id must be escaped and sit between run_id and attempt_id"
    );
}

#[test]
fn monitor_changes_same_completion_while_stopping_rings_once() {
    let mut changes = Changes::default();
    let _ = changes.update(vec![]);
    let completion = |agent: &str, state: &str| json!({"kind":"completed","agent_id":agent,"turn_id":"a","state":state});
    assert_eq!(changes.update(vec![completion("alpha", "idle")]).len(), 1);
    assert_eq!(
        changes.update(vec![
            completion("alpha", "stopped"),
            completion("beta", "idle")
        ]),
        vec![completion("beta", "idle")]
    );
}
