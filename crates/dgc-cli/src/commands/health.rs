//! Operator diagnostics. Never print provider output, configuration, agent
//! titles, paths, environment variables or raw usage objects.
use std::{
    collections::{HashMap, HashSet},
    os::unix::fs::{FileTypeExt, PermissionsExt},
    process::ExitCode,
    time::Duration,
};

use dgc_client::{Client, ClientError, list_agents, list_workspaces};
use dgc_daemon::{
    paths::DaemonPaths,
    schedule::localtime::{LocalClock, SystemClock},
    time::{parse_rfc3339, rfc3339_before},
};
use dgc_protocol::{
    event::{AgentEvent, EventKind},
    ids::{AgentId, ProjectId, RunId, TurnId},
    methods::{
        AGENT_EVENTS, AGENT_PURGE, AgentEventsParams, AgentListParams, AgentPurgeParams,
        AgentPurgeResult, DAEMON_STATUS, DaemonStatus, MAX_EVENTS_LIMIT, PROJECT_LIST, RUN_LIST,
        WorkspaceListParams,
    },
    model::{Agent, AgentState, Project, ProviderKind},
    run::RunPage,
};
use serde_json::{Value, json};

use super::{CliResult, monitor::storage_report, resolve_paths, stdout::write_line};
use crate::output::{escape_json_line, escape_line, provider_name};

#[derive(clap::Args)]
pub struct Doctor {
    /// Also check the current checkout for a valid default verification script.
    #[arg(long)]
    development: bool,
    /// Check this registered project and its active workspaces.
    #[arg(long)]
    project: Option<ProjectId>,
}

#[derive(clap::Args)]
pub struct Storage {
    /// Warn when retained state reaches this many bytes (default 1 GiB).
    #[arg(long, default_value_t = 1 << 30, value_parser = clap::value_parser!(u64).range(1..))]
    warn_bytes: u64,
    /// Preview agents archived longer than this age.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=3650))]
    archived_days: u32,
}

#[derive(clap::Args)]
pub struct Usage {
    /// Include only turns completed today in the client's local timezone.
    #[arg(long)]
    today: bool,
    /// Limit to the active workspaces of this project.
    #[arg(long, conflicts_with_all = ["run", "agent"])]
    project: Option<ProjectId>,
    /// Limit to the original turns of all attempts of this run.
    #[arg(long, conflicts_with = "agent")]
    run: Option<RunId>,
    /// Limit to this agent.
    #[arg(long)]
    agent: Option<AgentId>,
    /// Include descendants when selecting an agent or a run.
    #[arg(long)]
    include_children: bool,
}

fn emit_json(value: &Value) -> CliResult<()> {
    write_line!("{}", escape_json_line(&value.to_string()))
}

fn total_bytes(sizes: &Value) -> u64 {
    sizes
        .as_object()
        .into_iter()
        .flat_map(|v| v.values())
        .filter_map(Value::as_u64)
        .fold(0, u64::saturating_add)
}

pub async fn storage(args: Storage, json: bool) -> CliResult<ExitCode> {
    let paths = resolve_paths()?;
    let sizes = storage_report(&paths.state_dir)?;
    let total = total_bytes(&sizes);
    let warn = total >= args.warn_bytes;
    let days = args.archived_days;
    let cutoff = rfc3339_before(Duration::from_secs(u64::from(days) * 86400))
        .ok_or("archive cutoff outside date range")?;
    // Do not start a daemon just to preview cleanup. Startup retention can delete data.
    let preview = async {
        let mut client = Client::connect(&paths).await?;
        client
            .call::<_, AgentPurgeResult>(
                AGENT_PURGE,
                &AgentPurgeParams {
                    ids: vec![],
                    archived_before: Some(cutoff),
                    dry_run: true,
                },
            )
            .await
    };
    let candidates = tokio::time::timeout(Duration::from_secs(10), preview)
        .await
        .ok()
        .and_then(Result::ok)
        .map(|p| p.purged_total);
    let hint = format!("dgc purge --archived-before {days}d --dry-run");
    if json {
        emit_json(&json!({"storage_bytes":sizes,"total_bytes":total,
            "warn_bytes":args.warn_bytes,"warning":warn,"archived_days":days,
            "purge_candidates":candidates,"preview":hint}))?;
    } else {
        if let Some(items) = sizes.as_object() {
            for (name, size) in items {
                write_line!("{name}  {size} bytes")?;
            }
        }
        write_line!("Total  {total} bytes")?;
        if warn {
            write_line!("warning: retained state reached {} bytes", args.warn_bytes)?;
        }
        write_line!(
            "Cleanup candidates  {}  ({hint})",
            display_count(candidates)
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

async fn daemon_checks(
    paths: &DaemonPaths,
    project: Option<ProjectId>,
    report: &mut Value,
) -> Result<(), &'static str> {
    let mut client = Client::connect(paths).await.map_err(|e| match e {
        ClientError::VersionMismatch { .. } => "protocol_mismatch",
        e if e.is_not_running() => "not_running",
        _ => "connection_failed",
    })?;
    let status: DaemonStatus = client
        .call(DAEMON_STATUS, &json!({}))
        .await
        .map_err(|_| "status_failed")?;
    report["protocol"] = json!(status.protocol_version);
    report["containment"] = json!(status.containment);
    let mut available = 0;
    for provider in status.providers {
        let found = provider.path.is_some();
        available += usize::from(found);
        report["providers"][provider_name(provider.kind)] = json!({
            "found":found,"version_detected":provider.version.is_some(),"tested":provider.tested,
            "authenticated":null
        });
    }
    report["providers_available"] = json!(available);
    let mut result: Value = client
        .call(PROJECT_LIST, &json!({}))
        .await
        .map_err(|_| "project_list_failed")?;
    let projects: Vec<Project> =
        serde_json::from_value(result["projects"].take()).map_err(|_| "project_list_failed")?;
    let selected: Vec<_> = projects
        .iter()
        .filter(|p| project.as_ref().is_none_or(|id| id == &p.id))
        .collect();
    report["projects"] = json!(selected.len());
    report["missing_projects"] = json!(
        selected
            .iter()
            .filter(|p| !p.path.is_dir())
            .map(|p| &p.id)
            .collect::<Vec<_>>()
    );
    let workspaces = list_workspaces(
        &mut client,
        WorkspaceListParams {
            project_id: project,
            ..Default::default()
        },
    )
    .await
    .map_err(|_| "workspace_list_failed")?;
    report["workspaces"] = json!(workspaces.len());
    report["missing_workspaces"] = json!(
        workspaces
            .iter()
            .filter(|w| !w.path.is_dir())
            .map(|w| &w.id)
            .collect::<Vec<_>>()
    );
    let snapshot = crate::attention::collect(&mut client, false, false)
        .await
        .map_err(|_| "recovery_check_failed")?;
    report["needs_review"] = json!(
        snapshot
            .items
            .iter()
            .filter(|i| i["kind"] == "needs_review" || i["kind"] == "stop_unconfirmed")
            .count()
    );
    report["pending_permissions"] = json!(snapshot.pending);
    Ok(())
}

pub async fn doctor(args: Doctor, json: bool) -> CliResult<ExitCode> {
    let paths = resolve_paths()?;
    let private = |path: &std::path::Path| {
        path.symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o777 == 0o700)
    };
    let socket_ok = paths.socket.parent().is_some_and(private)
        && paths
            .socket
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket() && m.permissions().mode() & 0o777 == 0o600);
    let state_ok = private(&paths.state_dir);
    let bytes = state_ok
        .then(|| storage_report(&paths.state_dir).ok())
        .flatten()
        .map(|v| total_bytes(&v));
    let mut report = json!({"client_protocol":dgc_protocol::PROTOCOL_VERSION,
        "state_private":state_ok,"socket_private":socket_ok,"storage_bytes":bytes,
        "project":args.project, "providers":{"claude":null,"codex":null},
        "workspaces":null, "needs_review":null, "pending_permissions":null});
    let requested = args.project.is_some();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        daemon_checks(&paths, args.project, &mut report),
    )
    .await
    .unwrap_or(Err("timeout"));
    let mut actions = Vec::new();
    if args.development {
        let cwd = std::env::current_dir()?;
        let valid = cwd.join(".git").exists()
            && dgc_daemon::script::file::ScriptFile::read(&cwd)
                .is_ok_and(|s| s.scripts.contains_key("check"));
        report["development_check"] = json!(valid);
        if !valid {
            actions.push("At the Git root add dgc.json with a check script (dgc init --check COMMAND), review and commit it");
        }
    }
    if let Err(reason) = result {
        actions.push(match reason {
            "not_running" => "Run dgc daemon start",
            "protocol_mismatch" => {
                "Check active work before restarting the daemon with the matching dgc version"
            }
            _ => "Check the daemon and socket, then retry dgc doctor",
        });
    }
    if !state_ok || bytes.is_none() || !socket_ok && result.is_ok() {
        actions.push("Check the private state and socket directories (0700) and socket (0600)");
    }
    if report["providers_available"] == 0 {
        actions.push("Check provider installation and configured paths");
    }
    if requested && report["projects"] == 0 {
        actions.push("Check the project ID with dgc project ls");
    }
    if ["missing_projects", "missing_workspaces"]
        .iter()
        .any(|k| report[k].as_array().is_some_and(|v| !v.is_empty()))
    {
        actions.push("Restore missing directories before resuming work");
    }
    if report["needs_review"].as_u64().is_some_and(|n| n > 0) {
        actions.push("Inspect dgc attention before retrying interrupted work");
    }
    let ok = actions.is_empty();
    report["daemon"] = json!(result.err().unwrap_or("connected"));
    report["ok"] = json!(ok);
    report["actions"] = json!(actions);
    if json {
        emit_json(&report)?;
    } else {
        if let Some(items) = report.as_object() {
            for (key, value) in items {
                if value.is_null() {
                    write_line!("{key}  unknown")?;
                } else if key != "actions" {
                    write_line!("{key}  {}", escape_line(&value.to_string()))?;
                }
            }
        }
        for action in actions {
            write_line!("warning: {action}")?;
        }
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn display_count(count: Option<u64>) -> String {
    count.map_or_else(|| "unknown".into(), |n| n.to_string())
}

// Sum only values actually present. A missing measurement is never a zero.
#[derive(Default)]
struct Metric {
    observed: Option<u64>,
    missing: u64,
}
impl Metric {
    fn record(&mut self, value: Option<u64>) -> CliResult<()> {
        if let Some(n) = value {
            self.observed = Some(
                self.observed
                    .unwrap_or(0)
                    .checked_add(n)
                    .ok_or("usage counter exceeds supported range")?,
            );
        } else {
            self.missing += 1;
        }
        Ok(())
    }

    fn summary(&self) -> Value {
        json!({"observed":self.observed,"unknown_turns":self.missing})
    }
}

#[derive(Default)]
struct Totals {
    latest: Option<dgc_protocol::event::TurnOutcome>,
    active: usize,
    agents: usize,
    gaps: usize,
    turns: usize,
    input: Metric,
    output: Metric,
    duration: Metric,
}

impl Totals {
    fn record(
        &mut self,
        provider: ProviderKind,
        usage: Option<Value>,
        elapsed: Option<u64>,
    ) -> CliResult<()> {
        self.turns += 1;
        self.duration.record(elapsed)?;
        let v = usage.unwrap_or_default();
        // Only the adapter can establish the thread baseline.
        let (input, output) = match provider {
            ProviderKind::Claude => (&v["input_tokens"], &v["output_tokens"]),
            ProviderKind::Codex => (&v["turn"]["inputTokens"], &v["turn"]["outputTokens"]),
        };
        self.input.record(input.as_u64())?;
        self.output.record(output.as_u64())
    }

    fn summary(&self, unit: &str) -> Value {
        json!({"agents":self.agents,"active":self.active,"completed_turns":self.turns,
            "agents_with_incomplete_history":self.gaps,"token_scope":unit,
            "input_tokens":self.input.summary(),"output_tokens":self.output.summary(),
            "duration_ms":self.duration.summary()})
    }
}

fn millis(at: &str) -> Option<i64> {
    let (seconds, leap, fraction) = parse_rfc3339(at)?;
    if leap {
        return None;
    }
    let ms = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(3)
        .fold(0, |n, b| n * 10 + i64::from(b - b'0'));
    Some(seconds * 1000 + ms)
}

type Day = (i32, u32, u32);
fn day(seconds: i64) -> Option<Day> {
    let date = SystemClock.to_local(seconds);
    (date.month != 0).then_some((date.year, date.month, date.day))
}

#[derive(Default)]
struct History {
    baseline: Option<Value>,
    cursor: u64,
    gap: bool,
    start: Option<(TurnId, i64)>,
}

impl History {
    // Only bridge consecutive, matched turns of one persistent Codex thread.
    fn bridge(&mut self, usage: &mut Option<Value>, matched: bool) {
        let prior = self.baseline.take();
        let Some(current) = usage.as_mut().filter(|_| matched && !self.gap) else {
            return;
        };
        if current["dgcThread"].as_str().is_none_or(str::is_empty) {
            return;
        }
        self.baseline = Some(current.clone());
        let Some(old) = prior.filter(|p| p["dgcThread"] == current["dgcThread"]) else {
            return;
        };
        if !current["turn"].as_object().is_some_and(|m| m.is_empty()) {
            return;
        }
        let mut delta = json!({});
        for k in ["inputTokens", "outputTokens", "totalTokens"] {
            let Some(n) = old["total"][k]
                .as_u64()
                .zip(current["total"][k].as_u64())
                .and_then(|(a, b)| b.checked_sub(a))
            else {
                return;
            };
            delta[k] = json!(n);
        }
        current["turn"] = delta;
    }

    fn visit(
        &mut self,
        event: AgentEvent,
        provider: ProviderKind,
        turn: Option<&TurnId>,
        today: Option<Day>,
        totals: &mut Totals,
    ) -> CliResult<()> {
        if event.seq <= self.cursor {
            return Err("usage event cursor did not advance".into());
        }
        if event.seq != self.cursor + 1 {
            self.gap = true;
            self.start = None;
        }
        self.cursor = event.seq;
        if turn.is_some() && turn != event.turn_id.as_ref() {
            return Ok(());
        }
        match event.kind {
            EventKind::TurnStarted => {
                totals.latest = None;
                if self.start.is_some() {
                    self.baseline = None;
                }
                self.start = event.turn_id.zip(millis(&event.at))
            }
            EventKind::TurnCompleted { mut usage, outcome } => {
                totals.latest = Some(outcome);
                let end = millis(&event.at);
                let elapsed = self
                    .start
                    .take()
                    .zip(end)
                    .filter(|((id, _), _)| Some(id) == event.turn_id.as_ref())
                    .and_then(|((_, start), end)| u64::try_from(end - start).ok());
                if provider == ProviderKind::Codex {
                    self.bridge(&mut usage, elapsed.is_some());
                }
                if let Some(filter) = today {
                    match end.and_then(|ms| day(ms.div_euclid(1000))) {
                        Some(d) if d == filter => (),
                        Some(_) => return Ok(()),
                        None => {
                            self.gap = true;
                            return Ok(());
                        }
                    }
                }
                totals.record(provider, usage, elapsed)?;
            }
            _ => (),
        }
        Ok(())
    }
}

pub(super) async fn dashboard(
    client: &mut Client,
    workspaces: &HashSet<dgc_protocol::ids::WorkspaceId>,
    attempts: &HashSet<AgentId>,
) -> CliResult<(Value, HashMap<AgentId, dgc_protocol::event::TurnOutcome>)> {
    let agents = list_agents(
        client,
        AgentListParams {
            include_archived: true,
            ..Default::default()
        },
    )
    .await?;
    let mut totals = Totals::default();
    let mut found = HashSet::new();
    let mut waiting = vec![];
    let mut outcomes = HashMap::new();
    for agent in agents
        .iter()
        .filter(|a| workspaces.contains(&a.workspace_id))
    {
        if agent.state == AgentState::WaitingPermission {
            waiting.push(&agent.id);
        }
        found.insert(agent.id.clone());
        totals.latest = None;
        measure(client, agent, None, None, &mut totals).await?;
        if let Some(o) = totals.latest {
            outcomes.insert(agent.id.clone(), o);
        }
    }
    let mut v = totals.summary("project task workspaces");
    v["waiting_permission"] = json!(waiting);
    v["missing_attempts"] = json!(attempts.difference(&found).count());
    Ok((v, outcomes))
}

pub(super) async fn output_total<'a>(
    client: &mut Client,
    ids: impl Iterator<Item = &'a dgc_protocol::ids::AgentId>,
) -> CliResult<Option<u64>> {
    let mut totals = Totals::default();
    for id in ids {
        let agent: Agent = client
            .call(
                dgc_protocol::methods::AGENT_GET,
                &serde_json::json!({"id":id}),
            )
            .await?;
        let before = totals.turns;
        measure(client, &agent, None, None, &mut totals).await?;
        if totals.turns == before || totals.gaps != 0 || totals.output.missing != 0 {
            return Ok(None);
        }
    }
    Ok(totals.output.observed)
}

async fn measure(
    client: &mut Client,
    agent: &Agent,
    turn: Option<&TurnId>,
    today: Option<Day>,
    totals: &mut Totals,
) -> CliResult<()> {
    totals.agents += 1;
    totals.active += usize::from(matches!(
        agent.state,
        AgentState::Starting
            | AgentState::Running
            | AgentState::WaitingPermission
            | AgentState::Idle
    ));
    // Pin each agent's last sequence once, so an active writer cannot
    // extend the query indefinitely. Byte-limited pages can be short.
    let mut params = AgentEventsParams {
        agent_id: agent.id.clone(),
        since_seq: 0,
        limit: MAX_EVENTS_LIMIT,
        tail: Some(1),
    };
    let mut result: Value = client.call(AGENT_EVENTS, &params).await?;
    let tail: Vec<AgentEvent> = serde_json::from_value(result["events"].take())?;
    let Some(last) = tail.last() else {
        totals.gaps += 1;
        return Ok(());
    };
    if last.agent_id != agent.id {
        return Err("unexpected agent in usage history".into());
    }
    params.tail = None;
    let mut history = History::default();
    while history.cursor < last.seq {
        params.since_seq = history.cursor;
        let mut result: Value = client.call(AGENT_EVENTS, &params).await?;
        let events: Vec<AgentEvent> = serde_json::from_value(result["events"].take())?;
        if events.is_empty() || events[0].seq > last.seq {
            history.gap = true;
            break;
        }
        for e in events {
            if e.agent_id != agent.id {
                return Err("unexpected agent in usage history".into());
            }
            if e.seq > last.seq {
                break;
            }
            history.visit(e, agent.provider, turn, today, totals)?;
        }
    }
    totals.gaps += usize::from(history.gap);
    Ok(())
}

async fn select_agents(
    client: &mut Client,
    args: &Usage,
) -> CliResult<(Vec<Agent>, HashMap<AgentId, TurnId>)> {
    let mut turns = HashMap::new();
    let mut agents = list_agents(
        client,
        AgentListParams {
            include_archived: true,
            ..Default::default()
        },
    )
    .await?;
    if let Some(id) = &args.project {
        let workspaces = list_workspaces(
            client,
            WorkspaceListParams {
                project_id: Some(id.clone()),
                ..Default::default()
            },
        )
        .await?;
        let ids: HashSet<_> = workspaces.into_iter().map(|w| w.id).collect();
        agents.retain(|a| ids.contains(&a.workspace_id));
    }
    if let Some(id) = &args.run {
        let page: RunPage = client.call(RUN_LIST, &json!({"id":id})).await?;
        let run = page.run.filter(|r| &r.id == id).ok_or("run unavailable")?;
        for attempt in run
            .tasks
            .into_iter()
            .flat_map(|t| t.attempts)
            .map(|v| v.attempt)
        {
            turns.insert(attempt.agent_id, attempt.turn_id);
        }
    }
    if let Some(id) = &args.agent
        && !agents.iter().any(|a| &a.id == id)
    {
        return Err("agent unavailable".into());
    }
    if args.agent.is_some() || args.run.is_some() {
        let mut ids: HashSet<_> = turns.keys().chain(args.agent.iter()).collect();
        if args.include_children {
            let mut children: HashMap<&AgentId, Vec<&AgentId>> = HashMap::new();
            for a in &agents {
                if let Some(parent) = &a.parent_id {
                    children.entry(parent).or_default().push(&a.id);
                }
            }
            let mut stack: Vec<_> = ids.iter().copied().collect();
            while let Some(next) = stack.pop() {
                for &child in children.get(next).into_iter().flatten() {
                    if ids.insert(child) {
                        stack.push(child);
                    }
                }
            }
        }
        let selected: HashSet<AgentId> = ids.into_iter().cloned().collect();
        agents.retain(|a| selected.contains(&a.id));
    }
    Ok((agents, turns))
}

pub async fn usage(args: Usage, json: bool) -> CliResult<ExitCode> {
    if args.include_children && args.agent.is_none() && args.run.is_none() {
        return Err("--include-children requires --agent or --run".into());
    }
    let today = if args.today {
        Some(day(SystemClock.now_unix()).ok_or("local date unavailable")?)
    } else {
        None
    };
    let mut client = super::connect().await?;
    let (agents, turns) = select_agents(&mut client, &args).await?;
    let missing = turns
        .len()
        .saturating_sub(agents.iter().filter(|a| turns.contains_key(&a.id)).count());
    let mut claude = Totals::default();
    let mut codex = Totals::default();
    for agent in &agents {
        let totals = match agent.provider {
            ProviderKind::Claude => &mut claude,
            ProviderKind::Codex => &mut codex,
        };
        measure(&mut client, agent, turns.get(&agent.id), today, totals).await?;
    }
    let active = claude.active + codex.active;
    let completed = claude.turns + codex.turns;
    if json {
        emit_json(
            &json!({"agents":agents.len(),"active":active,"completed_turns":completed,
            "unavailable_attempt_agents":missing,"local_day":today,
            "project":args.project,"agent":args.agent,"run":args.run,"include_children":args.include_children,
            "claude":claude.summary("turn"),"codex":codex.summary("turn")}),
        )?;
    } else {
        write_line!(
            "Retained history  {} agents  {active} active  {completed} completed turns  {missing} unavailable attempt agents",
            agents.len()
        )?;
        for (name, t) in [("Claude (turn)", claude), ("Codex (turn)", codex)] {
            write_line!(
                "{name}  {} turns  {} agents with incomplete history",
                t.turns,
                t.gaps
            )?;
            for (label, m) in [
                ("input tokens", t.input),
                ("output tokens", t.output),
                ("duration ms", t.duration),
            ] {
                write_line!(
                    "  {label}  {}  ({} unknown turns)",
                    display_count(m.observed),
                    m.missing
                )?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dgc_protocol::event::TurnOutcome;

    #[test]
    fn m23_bridge_only_contiguous_matching_thread() {
        let usage = |id: &str, n| {
            Some(
                json!({"dgcThread":id,"total":{"inputTokens":n,"outputTokens":n,"totalTokens":n},"turn":{}}),
            )
        };
        let mut h = History::default();
        for (id, n, gap, expected) in [
            ("a", 10, false, None),
            ("a", 17, false, Some(7)),
            ("b", 22, false, None),
            ("b", 2, false, None),
            ("b", 30, true, None),
        ] {
            h.gap = gap;
            let mut u = usage(id, n);
            h.bridge(&mut u, true);
            assert_eq!(u.unwrap()["turn"]["outputTokens"].as_u64(), expected);
        }
    }

    #[test]
    fn health_usage_never_sums_codex_thread_totals_or_guesses_missing_fields() {
        let mut totals = Totals::default();
        for (cumulative, last) in [(500, 25), (600, 31)] {
            totals
                .record(
                    ProviderKind::Codex,
                    Some(json!({
                        "total":{"inputTokens":cumulative,"outputTokens":50},
                        "last":{"inputTokens":1}, "turn":{"inputTokens":last,"outputTokens":0},
                        "secret":"DO-NOT-DISPLAY"
                    })),
                    Some(400),
                )
                .unwrap();
        }
        totals.record(ProviderKind::Codex, None, None).unwrap();
        let v = totals.summary("turn");
        assert_eq!(v["input_tokens"], json!({"observed":56,"unknown_turns":1}));
        assert_eq!(v["output_tokens"], json!({"observed":0,"unknown_turns":1}));
        assert_eq!(v["duration_ms"]["observed"], 800);
        assert!(!v.to_string().contains("DO-NOT-DISPLAY"));
    }

    #[test]
    fn health_usage_durations_require_matching_turn_and_contiguous_history() {
        let agent_id = AgentId::generate();
        let id = TurnId::generate();
        let mut totals = Totals::default();
        let mut h = History::default();
        let mut add = |seq, turn_id, at: &str, kind| {
            h.visit(
                AgentEvent {
                    agent_id: agent_id.clone(),
                    turn_id: Some(turn_id),
                    seq,
                    at: at.into(),
                    kind,
                },
                ProviderKind::Claude,
                None,
                None,
                &mut totals,
            )
            .unwrap();
        };
        let done = || EventKind::TurnCompleted {
            outcome: TurnOutcome::Succeeded,
            usage: None,
        };
        for (start, end, finish) in [
            (1, 2, id.clone()),
            (3, 5, id.clone()),
            (6, 7, TurnId::generate()),
        ] {
            add(
                start,
                id.clone(),
                "2025-01-31T23:59:59.234Z",
                EventKind::TurnStarted,
            );
            add(end, finish, "2025-02-01T00:00:00.4Z", done());
        }
        add(
            8,
            id.clone(),
            "2025-02-01T01:00:00Z",
            EventKind::TurnStarted,
        );
        add(9, id, "2025-02-01T00:00:00Z", done());
        assert_eq!(totals.duration.observed, Some(1166));
        assert_eq!(totals.duration.missing, 3);
        assert!(h.gap);
    }

    #[test]
    fn health_usage_excludes_later_run_followups_and_other_days() {
        let mut h = History::default();
        let mut totals = Totals::default();
        let id = TurnId::generate();
        for (seq, turn_id, at) in [
            (1, id.clone(), "2025-01-10T12:00:00Z"),
            (2, TurnId::generate(), "2025-01-10T12:00:00Z"),
            (3, id.clone(), "2025-01-15T12:00:00Z"),
        ] {
            h.visit(
                AgentEvent {
                    agent_id: AgentId::generate(),
                    turn_id: Some(turn_id),
                    seq,
                    at: at.into(),
                    kind: EventKind::TurnCompleted {
                        outcome: TurnOutcome::Succeeded,
                        usage: Some(json!({"output_tokens":seq})),
                    },
                },
                ProviderKind::Claude,
                Some(&id),
                day(millis("2025-01-10T12:00:00Z").unwrap() / 1000),
                &mut totals,
            )
            .unwrap();
        }
        assert_eq!(totals.turns, 1);
        assert_eq!(totals.output.observed, Some(1));
    }
}
