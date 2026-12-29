//! Rendering shared by subcommands.

use std::collections::HashMap;

use dgc_daemon::schedule::localtime::format_local;
use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::AgentId;
use dgc_protocol::is_bidi_control;
use dgc_protocol::methods::{
    ContainmentMode, DaemonStatus, ProviderStatus, ScheduleListEntry, ScriptState, ScriptStatus,
    WorkspaceArchiveResult,
};
use dgc_protocol::model::{
    Agent, AgentState, Decision, Isolation, PendingPermission, PermissionKind, PermissionSummary,
    Project, ProviderKind, Resolution, RunOutcome, Schedule, ScheduleRun, ScheduleState,
    ScheduleTarget, SendBehavior, SendOutcome, Workspace, WorkspaceState,
};

/// `text` with every control character except `\n` written as a visible
/// escape (`\r`, `\t`, `\x1b`, `\u{9b}`), and Unicode bidirectional
/// overrides as `\u{202e}` etc., so daemon-supplied text (agent output,
/// permission summaries, errors) cannot move the cursor, erase or recolor
/// what the terminal shows, or reorder it.
pub fn escape_text(text: &str) -> String {
    escape(text, true, false)
}

/// Like [`escape_text`] but also escapes `\n`: for fields that must stay on
/// one line (a newline there could imitate another list row).
pub fn escape_line(text: &str) -> String {
    escape(text, false, false)
}

/// Preserve newlines and tabs in a script log while escaping other controls.
pub fn escape_script_log(text: &str) -> String {
    escape(text, true, true)
}

/// Escape additional terminal control characters in a serialized JSON line
/// while preserving the original values for JSON readers.
pub fn escape_json_line(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_control() || is_bidi_control(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

fn escape(text: &str, keep_newline: bool, keep_tab: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' if keep_newline => out.push('\n'),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' if keep_tab => out.push('\t'),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_control() || is_bidi_control(c) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

pub fn script_definition(script: &ScriptStatus) -> String {
    let cwd = script.cwd.as_deref().map_or_else(
        || ".".to_owned(),
        |path| escape_line(&path.to_string_lossy()),
    );
    format!(
        "{}  cwd: {cwd}  command: {}",
        escape_line(&script.name),
        escape_line(&script.command)
    )
}

pub fn script_line(script: &ScriptStatus) -> String {
    let state = match script.state {
        ScriptState::NotRunning => "not_running".to_owned(),
        ScriptState::Running => script.pid.map_or_else(
            || "running".to_owned(),
            |pid| format!("running (pid {pid})"),
        ),
        ScriptState::Exited => match (script.exit_code, script.signal) {
            (Some(code), _) => format!("exited (code {code})"),
            (_, Some(signal)) => format!("exited (signal {signal})"),
            _ => "exited".to_owned(),
        },
    };
    if script.in_file {
        format!("{state}  {}", script_definition(script))
    } else {
        format!("{state}  {} (not in dgc.json)", escape_line(&script.name))
    }
}

/// One compact JSON line.
pub fn daemon_status_json(status: &DaemonStatus) -> serde_json::Result<String> {
    serde_json::to_string(status)
}

pub fn daemon_status_text(status: &DaemonStatus) -> String {
    let mut text = format!(
        "pid: {}\nprotocol_version: {}\nstarted_at: {}\nPATH: {}",
        status.pid,
        status.protocol_version,
        escape_line(&status.started_at),
        escape_line(&status.path_env)
    );
    if let Some(containment) = &status.containment {
        match containment.mode {
            ContainmentMode::Cgroup => text.push_str("\ncontainment: cgroup"),
            ContainmentMode::ProcessGroups => {
                text.push_str("\ncontainment: process groups");
                if let Some(reason) = containment.reason {
                    text.push_str(" (");
                    text.push_str(reason.as_str());
                    text.push(')');
                }
            }
        }
    }
    for provider in &status.providers {
        text.push('\n');
        text.push_str(&provider_line(provider));
    }
    text
}

/// `claude: <path> (<version> (tested|untested))` or `codex: not found`.
fn provider_line(status: &ProviderStatus) -> String {
    let name = provider_name(status.kind);
    let Some(path) = &status.path else {
        return format!("{name}: not found");
    };
    let version = escape_line(status.version.as_deref().unwrap_or("unknown version"));
    let tested = if status.tested { "tested" } else { "untested" };
    format!(
        "{name}: {} ({version} ({tested}))",
        escape_line(&path.display().to_string())
    )
}

pub fn provider_name(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Claude => "claude",
        ProviderKind::Codex => "codex",
    }
}

pub fn state_name(state: AgentState) -> &'static str {
    match state {
        AgentState::Starting => "starting",
        AgentState::Idle => "idle",
        AgentState::Running => "running",
        AgentState::WaitingPermission => "waiting_permission",
        AgentState::Stopped => "stopped",
        AgentState::Failed => "failed",
        AgentState::Archived => "archived",
    }
}

fn behavior_name(behavior: SendBehavior) -> &'static str {
    match behavior {
        SendBehavior::Queue => "queue",
        SendBehavior::Steer => "steer",
        SendBehavior::Interrupt => "interrupt",
    }
}

pub fn outcome_name(outcome: SendOutcome) -> &'static str {
    match outcome {
        SendOutcome::Sent => "sent",
        SendOutcome::Queued => "queued",
        SendOutcome::Steered => "steered",
        SendOutcome::InterruptedAndSent => "interrupted_and_sent",
    }
}

pub fn kind_name(kind: PermissionKind) -> &'static str {
    match kind {
        PermissionKind::Command => "command",
        PermissionKind::FileChange => "file_change",
        PermissionKind::Tool => "tool",
        PermissionKind::Other => "other",
        PermissionKind::Question => "question",
        PermissionKind::Plan => "plan",
    }
}

fn resolution_name(resolution: Resolution) -> &'static str {
    match resolution {
        Resolution::Decided(Decision::Allow) => "allow",
        Resolution::Decided(Decision::AllowForSession) => "allow_for_session",
        Resolution::Decided(Decision::Deny) => "deny",
        Resolution::Cancelled => "cancelled",
    }
}

pub struct AgentTreeEntry<'a> {
    pub agent: &'a Agent,
    pub missing_parent: Option<&'a AgentId>,
}

impl AgentTreeEntry<'_> {
    pub fn indent_depth(&self) -> usize {
        // The daemon permits up to eight levels. Bound indentation even for
        // a persisted record with a depth outside that range.
        self.agent.depth.min(8) as usize
    }
}

/// Parent-first traversal, preserving input order among siblings. An agent
/// with a hidden parent or an invalid link starts a subtree at its recorded depth.
pub fn agent_tree<'a>(agents: impl IntoIterator<Item = &'a Agent>) -> Vec<AgentTreeEntry<'a>> {
    let agents: Vec<_> = agents.into_iter().collect();
    let by_id: HashMap<_, _> = agents.iter().map(|&agent| (&agent.id, agent)).collect();
    let mut children: HashMap<&AgentId, Vec<_>> = HashMap::new();
    let mut pending = Vec::new();
    for agent in agents {
        let parent = agent
            .parent_id
            .as_ref()
            .and_then(|id| by_id.get(id).copied())
            .filter(|parent| {
                // A valid edge cannot cross workspaces or form a cycle.
                parent.workspace_id == agent.workspace_id
                    && parent.depth.checked_add(1) == Some(agent.depth)
            });
        if let Some(parent) = parent {
            children
                .entry(&parent.id)
                .or_default()
                .push(AgentTreeEntry {
                    agent,
                    missing_parent: None,
                });
        } else {
            pending.push(AgentTreeEntry {
                agent,
                missing_parent: agent.parent_id.as_ref(),
            });
        }
    }

    let mut ordered = Vec::with_capacity(by_id.len());
    pending.reverse();
    while let Some(entry) = pending.pop() {
        if let Some(children) = children.remove(&entry.agent.id) {
            pending.extend(children.into_iter().rev());
        }
        ordered.push(entry);
    }
    ordered
}

/// The ID prefix and its last six characters. Agent IDs validate as ASCII.
pub fn short_id(id: &AgentId) -> String {
    let s = id.as_str();
    format!("{}…{}", AgentId::PREFIX, escape_line(&s[s.len() - 6..]))
}

pub fn missing_parent_note(id: &AgentId) -> String {
    format!("↳ parent {}", short_id(id))
}

pub fn agent_tree_line(entry: &AgentTreeEntry<'_>) -> String {
    let agent = entry.agent;
    let indent = "  ".repeat(entry.indent_depth());
    let mut line = format!("{indent}{}", agent_line(agent));
    if agent.mcp {
        line.push_str("  mcp");
    }
    if let Some(parent) = entry.missing_parent {
        line.push_str("  ");
        line.push_str(&missing_parent_note(parent));
    }
    line.push_str(&format!("  depth={}", agent.depth));
    line
}

/// `<id>  <workspace>  <provider>  <state>  <title>[  auto-approve]`
pub fn agent_line(agent: &Agent) -> String {
    let mut line = format!(
        "{}  {}  {}  {}  {}",
        agent.id,
        agent.workspace_id,
        provider_name(agent.provider),
        state_name(agent.state),
        escape_line(&agent.title)
    );
    if agent.auto_approve {
        line.push_str("  auto-approve");
    }
    line
}

/// `key: value` lines for `show`.
pub fn agent_details(agent: &Agent) -> String {
    let optional =
        |value: &Option<String>| value.as_deref().map_or_else(|| "-".to_owned(), escape_line);
    let parent = agent
        .parent_id
        .as_ref()
        .map_or_else(|| "-".to_owned(), |id| escape_line(id.as_str()));
    let mut text = format!(
        "id: {}\nworkspace: {}\nparent_id: {parent}\ntitle: {}\nprovider: {}\nmodel: {}\nmode: {}\n\
         auto_approve: {}\nstate: {}\nprovider_session: {}\ncreated_at: {}",
        agent.id,
        agent.workspace_id,
        escape_line(&agent.title),
        provider_name(agent.provider),
        optional(&agent.model),
        optional(&agent.mode),
        agent.auto_approve,
        state_name(agent.state),
        optional(&agent.provider_session_id),
        escape_line(&agent.created_at),
    );
    if let Some(error) = &agent.last_error {
        text.push_str(&format!("\nlast_error: {}", escape_line(error)));
    }
    text
}

pub fn schedule_state_name(state: ScheduleState) -> &'static str {
    match state {
        ScheduleState::Active => "active",
        ScheduleState::Paused => "paused",
        ScheduleState::Ended => "ended",
    }
}

fn schedule_target_label(target: &ScheduleTarget, auto_approve: bool) -> String {
    let mut label = match target {
        ScheduleTarget::NewAgent {
            workspace_id,
            provider,
            ..
        } => format!("{workspace_id}  {}", provider_name(*provider)),
        ScheduleTarget::Agent { agent_id } => agent_id.to_string(),
    };
    if auto_approve {
        label.push_str("  auto-approve");
    }
    label
}

fn schedule_run_count(runs: u32, max_runs: Option<u32>) -> String {
    let max = max_runs.map_or_else(|| "-".to_owned(), |n| n.to_string());
    format!("{runs}/{max}")
}

fn optional_local_time(time: Option<i64>) -> String {
    time.map_or_else(|| "-".to_owned(), format_local)
}

fn schedule_next_run(state: ScheduleState, time: Option<i64>) -> String {
    optional_local_time(time.filter(|_| state != ScheduleState::Paused))
}

/// `<id>  <name>  <cron>  <state>  <next run>  <runs/max>  <target>`
pub fn schedule_line(entry: &ScheduleListEntry, auto_approve: bool) -> String {
    format!(
        "{}  {}  {}  {}  {}  {}  {}",
        entry.id,
        escape_line(entry.name.as_deref().unwrap_or("-")),
        escape_line(&entry.cron),
        schedule_state_name(entry.state),
        schedule_next_run(entry.state, entry.next_run_at),
        schedule_run_count(entry.runs, entry.max_runs),
        schedule_target_label(&entry.target, auto_approve),
    )
}

pub fn schedule_details(schedule: &Schedule, auto_approve: bool) -> String {
    let optional = |value: &Option<String>| escape_line(value.as_deref().unwrap_or("-"));
    let mut text = format!(
        "id: {}\nname: {}\ncron: {}\nstate: {}\nnext_run_at: {}\nruns: {}\nexpires_at: {}\ntarget: {}",
        schedule.id,
        optional(&schedule.name),
        escape_line(&schedule.cron),
        schedule_state_name(schedule.state),
        schedule_next_run(schedule.state, schedule.next_run_at),
        schedule_run_count(schedule.runs, schedule.max_runs),
        optional_local_time(schedule.expires_at),
        schedule_target_label(&schedule.target, auto_approve),
    );
    if let ScheduleTarget::NewAgent { model, mode, .. } = &schedule.target {
        text.push_str(&format!(
            "\nmodel: {}\nmode: {}",
            optional(model),
            optional(mode)
        ));
        if schedule.archive_when_done {
            text.push_str("\narchive when done: yes");
        }
    }
    if let Some(reason) = &schedule.end_reason {
        text.push_str(&format!("\nend_reason: {}", escape_line(reason)));
    }
    if let Some(agent_id) = &schedule.last_agent_id {
        text.push_str(&format!("\nlast_agent_id: {agent_id}"));
    }
    text.push_str("\nprompt:\n  ");
    text.push_str(&escape_text(&schedule.prompt).replace('\n', "\n  "));
    text.push_str("\nrecent_runs:");
    if schedule.recent_runs.is_empty() {
        text.push_str(" -");
    }
    for run in &schedule.recent_runs {
        text.push_str(&format!("\n  {}", schedule_run_line(run)));
    }
    text
}

pub fn schedule_run_line(run: &ScheduleRun) -> String {
    let outcome = match &run.outcome {
        RunOutcome::Started { agent_id } => format!("started  {agent_id}"),
        RunOutcome::Sent { agent_id, outcome } => {
            format!("{}  {agent_id}", outcome_name(*outcome))
        }
        RunOutcome::Skipped { reason } => format!("skipped  {}", escape_line(reason)),
        RunOutcome::Missed => "missed".to_owned(),
        RunOutcome::Failed { error_kind } => format!("failed  {}", escape_line(error_kind)),
    };
    format!("{}  {outcome}", format_local(run.at))
}

/// `<permission id>  <agent id>  <kind>  <summary>`
pub fn permission_line(permission: &PermissionSummary) -> String {
    format!(
        "{}  {}  {}  {}",
        permission.id,
        permission.agent_id,
        kind_name(permission.kind),
        escape_line(&permission.summary)
    )
}

/// Show the structured question or plan details under the permission summary.
pub fn permission_details(permission: &PendingPermission) -> String {
    let mut text = permission_line(&permission.into());
    if permission.session_scope {
        text.push_str("\nSession approval available (--session)");
    }
    if let Some(questions) = &permission.questions {
        for (index, question) in questions.iter().enumerate() {
            let mode = if question.multi_select {
                " (multiple choices)"
            } else {
                ""
            };
            text.push_str(&format!(
                "\nQ{}/{} [{}] {}{mode}",
                index + 1,
                questions.len(),
                escape_line(&question.header),
                escape_line(&question.question),
            ));
            for (number, option) in question.options.iter().enumerate() {
                let label = escape_line(&option.label).replace('\'', r"'\''");
                text.push_str(&format!(
                    "\n  {}. '{label}' — {}",
                    number + 1,
                    escape_line(&option.description),
                ));
            }
        }
        text.push_str(&format!(
            "\nanswer with: dgc permit answer {} --choice N='LABEL' [--other N='TEXT']",
            permission.id
        ));
    }
    if let Some(path) = &permission.plan_file_path {
        text.push_str("\nPlan file: ");
        text.push_str(&escape_line(path));
    }
    if let Some(body) = &permission.body {
        text.push('\n');
        text.push_str(&escape_text(body));
    }
    if permission.body_truncated {
        text.push_str("\nPlan text was truncated at the 64 KiB limit.");
    }
    text
}

/// One event as `[seq] <description>`. Continuation lines of multi-line text
/// are indented by four spaces, so every event starts with `[`.
pub fn event_line(event: &AgentEvent) -> String {
    let body = match &event.kind {
        EventKind::Progress { text } => format!("progress: {text}"),
        EventKind::TurnStarted => "turn started".to_owned(),
        EventKind::AssistantText { text, final_: true } => format!("assistant: {text}"),
        EventKind::AssistantText {
            text,
            final_: false,
        } => {
            format!("assistant (partial): {text}")
        }
        EventKind::ToolCall { name, summary } => format!("tool: {name} {summary}"),
        EventKind::ToolResult {
            summary,
            is_error: false,
        } => format!("tool result: {summary}"),
        EventKind::ToolResult {
            summary,
            is_error: true,
        } => format!("tool error: {summary}"),
        EventKind::PermissionRequested { permission } => format!(
            "permission requested {} ({}): {}",
            permission.id,
            kind_name(permission.kind),
            permission.summary
        ),
        EventKind::PermissionResolved { id, resolution } => {
            format!("permission resolved {id}: {}", resolution_name(*resolution))
        }
        EventKind::PermissionModeChanged { mode, auto_approve } => {
            let mode = escape_line(mode);
            if *auto_approve {
                format!(
                    "warning: [auto] permission mode: {mode} (the provider can act without asking)"
                )
            } else {
                format!("permission mode: {mode}")
            }
        }
        EventKind::TurnCompleted { outcome, .. } => {
            use dgc_protocol::event::TurnOutcome;
            match outcome {
                TurnOutcome::Succeeded => "turn completed (succeeded)",
                TurnOutcome::Failed => "turn failed",
                TurnOutcome::Interrupted => "turn interrupted",
                TurnOutcome::Unknown => "turn ended (outcome unknown)",
            }
            .to_owned()
        }
        EventKind::RateLimited { detail } => format!("rate limited: {detail}"),
        EventKind::Error { message } => format!("error: {message}"),
        EventKind::StateChanged { state } => format!("state: {}", state_name(*state)),
        EventKind::UserMessage { text, behavior } => {
            format!("user ({}): {text}", behavior_name(*behavior))
        }
        EventKind::QueueDiscarded { text, .. } => {
            format!("queued message discarded: {text}")
        }
    };
    format!(
        "[{}] {}",
        event.seq,
        escape_text(&body).replace('\n', "\n    ")
    )
}

/// `<id>  <name>  <path>`
pub fn project_line(project: &Project) -> String {
    format!(
        "{}  {}  {}",
        project.id,
        escape_line(&project.name),
        escape_line(&project.path.display().to_string())
    )
}

/// `<id>  <project>  <isolation>  <state>  <branch or ->  <path>`
pub fn workspace_line(workspace: &Workspace) -> String {
    let isolation = match workspace.isolation {
        Isolation::Local => "local",
        Isolation::Worktree => "worktree",
    };
    let state = match workspace.state {
        WorkspaceState::Active => "active",
        WorkspaceState::Archived => "archived",
    };
    format!(
        "{}  {}  {}  {}  {}  {}",
        workspace.id,
        workspace.project_id,
        isolation,
        state,
        escape_line(workspace.branch.as_deref().unwrap_or("-")),
        escape_line(&workspace.path.display().to_string())
    )
}

/// The archived workspace's line, then for a worktree what stayed on disk:
/// `worktree kept on disk: <path>` and/or `branch kept: <branch>`.
pub fn archive_text(result: &WorkspaceArchiveResult) -> String {
    let workspace = &result.workspace;
    let mut text = workspace_line(workspace);
    if workspace.isolation == Isolation::Worktree {
        if !result.worktree_removed && workspace.path.exists() {
            text.push_str(&format!(
                "\nworktree kept on disk: {}",
                escape_line(&workspace.path.display().to_string())
            ));
        }
        if result.branch_kept
            && let Some(branch) = &workspace.branch
        {
            text.push_str(&format!("\nbranch kept: {}", escape_line(branch)));
        }
    }
    text
}

pub(crate) fn review_summary(review: &dgc_protocol::review::Review) -> Vec<String> {
    let mut lines = Vec::new();
    if review.diff.pages > 1 {
        lines.push(format!(
            "Page {} of {}",
            review.diff.page, review.diff.pages
        ));
    }
    if review.diff.truncated {
        lines.push("Truncated diff — feedback disabled".into());
    } else if review.diff.snapshot.is_none() {
        lines.push("Preview only — no complete snapshot".into());
    }
    if let Some(turn) = &review.turn_id {
        lines.push(format!(
            "Turn {turn}  {}",
            review
                .outcome
                .map_or_else(|| "pending".into(), |o| format!("{o:?}"))
        ));
        let count = |n: Option<u64>| n.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        let u = &review.usage;
        lines.push(format!(
            "Tokens  input {}  output {}  total {}",
            count(u.input_tokens),
            count(u.output_tokens),
            count(u.total_tokens)
        ));
        if review.checks.len() > 1 {
            lines.push(format!(
                "Checks  {}",
                review
                    .checks
                    .iter()
                    .map(|c| format!("{} {}", escape_line(&c.script), c.verdict.label()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            lines.push(format!(
                "Latest verification  {}",
                review.verification.label()
            ));
        } else {
            lines.push(format!("Verification  {}", review.verification.label()));
        }
        if let Some(e) = &review.evidence {
            lines.push(format!(
                "{}  {}  exit {}  signal {}",
                escape_line(&e.script),
                escape_line(&e.environment),
                e.exit_code
                    .map_or_else(|| "unknown".to_owned(), |n| n.to_string()),
                e.signal.map_or_else(|| "-".to_owned(), |n| n.to_string())
            ));
            lines.push(format!("cwd  {}", escape_line(&e.cwd)));
            lines.push(format!("command  {}", escape_line(&e.command)));
        }
        lines.push(format!(
            "Model report (unverified)  {}",
            review
                .model_report
                .as_deref()
                .map(escape_line)
                .unwrap_or_else(|| "unavailable".into())
        ));
    }
    lines
}

pub(crate) fn permission_kind(kind: dgc_protocol::model::PermissionKind) -> &'static str {
    use dgc_protocol::model::PermissionKind;
    match kind {
        PermissionKind::Question => "question",
        PermissionKind::Plan => "plan",
        _ => "approval",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dgc_protocol::ids::{ProjectId, WorkspaceId};

    use super::*;

    #[test]
    fn event_lines_are_prefixed_and_indent_continuations() {
        let event = AgentEvent {
            turn_id: None,
            agent_id: dgc_protocol::ids::AgentId::generate(),
            seq: 7,
            at: String::new(),
            kind: EventKind::AssistantText {
                text: "a\nb".into(),
                final_: true,
            },
        };
        assert_eq!(event_line(&event), "[7] assistant: a\n    b");
        let state = AgentEvent {
            kind: EventKind::StateChanged {
                state: AgentState::WaitingPermission,
            },
            ..event
        };
        assert_eq!(event_line(&state), "[7] state: waiting_permission");
    }

    #[test]
    fn permission_line_escapes_terminal_control_sequences() {
        let permission = PendingPermission::new(
            dgc_protocol::ids::PermissionId::generate(),
            dgc_protocol::ids::AgentId::generate(),
            PermissionKind::Command,
            "Bash: \rrm -rf ~\x1b[2K\nperm_fake  line\u{7f}\u{9b}\u{202e}".to_owned(),
            serde_json::Value::Null,
            String::new(),
        );
        let line = permission_line(&(&permission).into());
        assert!(
            line.ends_with("Bash: \\rrm -rf ~\\x1b[2K\\nperm_fake  line\\x7f\\u{9b}\\u{202e}"),
            "{line:?}"
        );
        assert!(!line.chars().any(char::is_control), "{line:?}");
    }

    #[test]
    fn event_lines_escape_controls_but_keep_newlines() {
        let event = AgentEvent {
            turn_id: None,
            agent_id: dgc_protocol::ids::AgentId::generate(),
            seq: 3,
            at: String::new(),
            kind: EventKind::AssistantText {
                text: "ok\x1b[31m\tred\r\nnext".into(),
                final_: true,
            },
        };
        assert_eq!(
            event_line(&event),
            "[3] assistant: ok\\x1b[31m\\tred\\r\n    next"
        );
        let error = AgentEvent {
            kind: EventKind::Error {
                message: "bad\x07".into(),
            },
            ..event
        };
        assert_eq!(event_line(&error), "[3] error: bad\\x07");
    }

    #[test]
    fn discarded_queue_items_are_shown() {
        let event = AgentEvent {
            turn_id: None,
            agent_id: dgc_protocol::ids::AgentId::generate(),
            seq: 9,
            at: String::new(),
            kind: EventKind::QueueDiscarded {
                text: "later".into(),
                behavior: SendBehavior::Queue,
            },
        };
        assert_eq!(event_line(&event), "[9] queued message discarded: later");
    }

    fn idle_agent() -> Agent {
        Agent {
            id: AgentId::generate(),
            workspace_id: WorkspaceId::generate(),
            title: "agent".into(),
            provider: ProviderKind::Claude,
            model: None,
            mode: None,
            auto_approve: false,
            stop_when_idle: false,
            provider_session_id: None,
            state: AgentState::Idle,
            parent_id: None,
            mcp: false,
            depth: 0,
            labels: Default::default(),
            created_at: String::new(),
            archived_at: None,
            last_error: None,
        }
    }

    #[test]
    fn agent_tree_keeps_each_record_with_corrupt_parent_links() {
        let mut agents: [Agent; 7] = std::array::from_fn(|_| idle_agent());
        let [
            self_parent,
            cycle_a,
            cycle_b,
            other_ws,
            cross_workspace,
            max_depth,
            overflow,
        ] = &mut agents;
        self_parent.parent_id = Some(self_parent.id.clone());
        cycle_a.depth = 4;
        cycle_b.workspace_id = cycle_a.workspace_id.clone();
        cycle_b.depth = 5;
        cycle_a.parent_id = Some(cycle_b.id.clone());
        cycle_b.parent_id = Some(cycle_a.id.clone());
        cross_workspace.parent_id = Some(other_ws.id.clone());
        cross_workspace.depth = 1;
        max_depth.depth = u32::MAX;
        overflow.workspace_id = max_depth.workspace_id.clone();
        overflow.parent_id = Some(max_depth.id.clone());

        let entries = agent_tree(&agents);
        assert_eq!(entries.len(), agents.len());
        for agent in &agents {
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| entry.agent.id == agent.id)
                    .count(),
                1,
                "agent {} must appear once",
                agent.id
            );
        }
        let entry = |index: usize| {
            entries
                .iter()
                .find(|entry| entry.agent.id == agents[index].id)
                .expect("entry")
        };
        assert_eq!(entry(0).missing_parent, Some(&agents[0].id));
        assert_eq!(entry(1).missing_parent, Some(&agents[2].id));
        assert_eq!(entry(2).missing_parent, None);
        assert_eq!(entry(4).missing_parent, Some(&agents[3].id));
        assert_eq!(entry(5).indent_depth(), 8);
        assert_eq!(entry(6).missing_parent, Some(&agents[5].id));
    }

    #[test]
    fn single_line_fields_escape_newlines_too() {
        let agent = Agent {
            title: "t\nfake\x1b".into(),
            archived_at: None,
            last_error: Some("e\r".into()),
            ..idle_agent()
        };
        assert!(agent_line(&agent).ends_with("idle  t\\nfake\\x1b"));
        let details = agent_details(&agent);
        assert!(details.contains("\ntitle: t\\nfake\\x1b\n"), "{details:?}");
        assert!(details.ends_with("\nlast_error: e\\r"), "{details:?}");
    }

    #[test]
    fn workspace_line_shows_branch_or_dash() {
        let mut ws = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            isolation: Isolation::Worktree,
            path: PathBuf::from("/w/a"),
            branch: Some("feat/x".into()),
            base_ref: None,
            state: WorkspaceState::Active,
            owned: true,
            created_at: String::new(),
        };
        let line = workspace_line(&ws);
        assert!(line.ends_with("worktree  active  feat/x  /w/a"), "{line}");
        ws.branch = None;
        ws.isolation = Isolation::Local;
        ws.state = WorkspaceState::Archived;
        assert!(workspace_line(&ws).ends_with("local  archived  -  /w/a"));
    }
}
