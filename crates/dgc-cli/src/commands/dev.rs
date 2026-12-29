//! Development tasks share the persistent run ledger, including retry identity.
mod drive;
use super::{CliResult, agent::Provider, connect, stdout::write_line};
use crate::output::{escape_json_line, escape_line};
use dgc_client::Client;
use dgc_protocol::{
    event::TurnOutcome,
    ids::{AgentId, AttemptId, RunId, TaskId},
    methods::*,
    model::{Project, ProviderKind},
    review::{Review, ReviewStatus, Verdict},
    run::{AttemptStatus, Development, RunPage, RunView, StartRun, TaskView},
};
use serde_json::{Value, json};
use std::{process::ExitCode, time::Duration};

#[derive(clap::Args)]
pub struct Dev {
    #[arg(long, value_enum)]
    provider: Option<Provider>,
    #[arg(long)]
    profile: Option<String>,
    #[arg(long)]
    model: Option<String>,
    /// Codex reasoning effort for this task and subsequent turns.
    #[arg(long,value_parser=["minimal","low","medium","high","xhigh"])]
    effort: Option<String>,
    /// Use read-only Codex or Claude plan mode.
    #[arg(long)]
    plan: bool,
    /// Managed worktree isolation is always enabled.
    #[arg(long)]
    worktree: bool,
    #[arg(long)]
    base: Option<String>,
    #[arg(long)]
    request_id: Option<String>,
    /// Required verification, repeat for multiple scripts.
    #[arg(long = "check", default_value = "check")]
    checks: Vec<String>,
    prompt: String,
}

#[derive(clap::Subcommand)]
pub enum Task {
    /// Run verification, independent review and bounded fixes in the foreground.
    Drive(drive::Drive),
    /// Start from the committed HEAD of an existing agent's checkout.
    Create {
        #[arg(long)]
        from_agent: AgentId,
        #[command(flatten)]
        args: Dev,
    },
    Status {
        id: TaskId,
    },
    History {
        id: TaskId,
    },
    Wait {
        id: TaskId,
        #[arg(long,value_parser=super::monitor::duration)]
        timeout: Option<Duration>,
    },
    Retry {
        id: TaskId,
        attempt: AttemptId,
    },
    /// Resume for a single additional turn and release the slot.
    Send {
        id: TaskId,
        message: String,
    },
    Verify {
        id: TaskId,
        script: String,
    },
    Review {
        id: TaskId,
        #[arg(long, value_enum)]
        provider: Provider,
    },
}

pub(super) fn display(value: &Value, json: bool) -> CliResult<()> {
    if json {
        write_line!("{}", escape_json_line(&value.to_string()))?;
    } else {
        for (k, v) in value.as_object().ok_or("invalid task response")? {
            let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            write_line!("{}  {}", escape_line(k), escape_line(&text))?;
        }
    }
    Ok(())
}

impl Dev {
    pub(super) fn planning(&mut self, roles: &[&str]) -> CliResult<()> {
        if self.prompt.trim().is_empty() || roles.is_empty() {
            return Err("need a goal and at least one non-auto, non-MCP profile".into());
        }
        self.plan = true;
        self.prompt = format!(
            r#"Break down this request. Reply only with one JSON object under 16 KiB.
Schema example {{"tasks":[{{"name":"code","role":"profile","files":["src"],"prompt":"Implement and commit","depends_on":[]}}]}}
Use 1-32 tasks, unique ASCII identifiers, roles from {}, literal relative files or directories, disjoint between concurrent tasks. Specify dependencies by name. Goal follows.
{}"#,
            serde_json::to_string(roles)?,
            self.prompt
        );
        Ok(())
    }
}
pub async fn start(mut args: Dev, source: Option<AgentId>, json: bool) -> CliResult<ExitCode> {
    if args.prompt.trim().is_empty() {
        return Err("empty prompt".into());
    }
    let mut c = connect().await?;
    let mut provider = args.provider.map(ProviderKind::from);
    if let Some(name) = &args.profile {
        let profiles: ProfileListResult = c.call(PROFILE_LIST, &json!({})).await?;
        let profile = profiles
            .profiles
            .iter()
            .find(|p| p.name == *name && !p.mcp && !p.auto_approve)
            .ok_or("unknown, auto-approve or MCP profile")?;
        provider.get_or_insert(profile.provider);
    }
    let (project, base) = if let Some(id) = &source {
        if args.base.is_some() {
            return Err("cannot override the source checkout base".into());
        }
        let diff: Review = c
            .call(REVIEW_DIFF, &json!({"target":id,"base":"HEAD"}))
            .await?;
        let diff = diff.diff;
        if diff.snapshot.is_none()
            || diff.pages > 1
            || !diff.staged.is_empty()
            || !diff.unstaged.is_empty()
            || !diff.untracked.is_empty()
        {
            return Err("inspect changes and commit the source first".into());
        }
        let ws = super::workspace::lookup(&mut c, &diff.workspace_id)
            .await?
            .ok_or("source workspace unavailable")?;
        (ws.project_id, diff.head)
    } else {
        let cwd = std::env::current_dir()?;
        let root = cwd
            .ancestors()
            .find(|p| p.join(".git").exists())
            .ok_or("start in a Git checkout")?;
        let known = dgc_client::list_workspaces(&mut c, WorkspaceListParams::default()).await?;
        if let Some(ws) = known.iter().find(|w| w.path == root) {
            let mut base = args.base.unwrap_or_else(|| "HEAD".into());
            if ws.owned {
                // Resolve HEAD and relative refs in the selected worktree,
                // before run creation switches to the project directory.
                let r: Review = c
                    .call(REVIEW_DIFF, &json!({"target":ws.id,"base":base}))
                    .await?;
                base = r.diff.base;
            }
            (ws.project_id.clone(), base)
        } else {
            let p: Project = c
                .call(
                    PROJECT_ADD,
                    &ProjectAddParams {
                        path: root.to_owned(),
                    },
                )
                .await?;
            (p.id, args.base.unwrap_or_else(|| "HEAD".into()))
        }
    };
    if args.plan {
        args.prompt = format!("Plan only. Do not edit files.\n{}", args.prompt);
    }
    let key = args
        .request_id
        .unwrap_or_else(|| RunId::generate().to_string());
    if !json {
        eprintln!(
            "Request {}  ·  new worktree from committed {} (local edits excluded)",
            escape_line(&key),
            escape_line(&base)
        );
    }
    let result: Value = c
        .call(
            RUN_START,
            &StartRun {
                development: Some(Development {
                    checks: args.checks,
                    model: args.model,
                    effort: args.effort,
                    plan: args.plan,
                    from_agent: source,
                }),
                profile: args.profile,
                provider: provider.unwrap_or(ProviderKind::Codex),
                project_id: project.clone(),
                request_id: key.clone(),
                base,
                workflow_digest: None,
                depends_on: vec![],
                tasks: vec![args.prompt],
            },
        )
        .await?;
    let page: RunPage = c.call(RUN_LIST, &json!({"id":result["id"]})).await?;
    let run = page.run.ok_or("missing receipt")?;
    let t = run.tasks.first().ok_or("missing task")?;
    let a = t.attempts.last().ok_or("missing attempt")?;
    display(
        &json!({"request_id":key,"project_id":project,"run_id":run.id,"task_id":t.id,"workspace_id":t.workspace_id,"agent_id":a.attempt.agent_id,"attempt_id":a.attempt.id,"base":run.origin.base_commit}),
        json,
    )?;
    Ok(ExitCode::SUCCESS)
}

pub(super) async fn find(
    c: &mut Client,
    id: &TaskId,
    mut cursor: Option<RunId>,
) -> CliResult<(RunView, TaskView)> {
    loop {
        let page: RunPage = c.call(RUN_LIST, &json!({"id":cursor,"batch":true})).await?;
        for r in page.run.into_iter().chain(page.more) {
            if let Some(t) = r.tasks.iter().find(|t| t.id == *id).cloned() {
                return Ok((r, t));
            }
        }
        cursor = page.older;
        if cursor.is_none() {
            return Err("task not found".into());
        }
    }
}

pub(super) async fn inspect(c: &mut Client, r: &RunView, t: &TaskView) -> CliResult<(Value, u8)> {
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
                _ if s.reviews.first().is_some_and(|r| {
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

pub async fn task(cmd: Task, json: bool) -> CliResult<ExitCode> {
    let id = match &cmd {
        Task::Drive(args) => return drive::run(args, json).await,
        Task::Create { .. } => {
            let Task::Create { args, from_agent } = cmd else {
                return Err("missing source".into());
            };
            return start(args, Some(from_agent), json).await;
        }
        Task::Status { id }
        | Task::Wait { id, .. }
        | Task::History { id }
        | Task::Send { id, .. }
        | Task::Verify { id, .. }
        | Task::Review { id, .. }
        | Task::Retry { id, .. } => id,
    };
    let mut c = connect().await?;
    let (r, t) = find(&mut c, id, None).await?;
    let a = t.attempts.last().ok_or("missing attempt")?;
    let agent = &a.attempt.agent_id;
    let output: Value = match cmd {
        Task::Create { .. } => return Err("invalid action".into()),
        Task::Status { .. } => inspect(&mut c, &r, &t).await?.0,
        Task::Wait { timeout, .. } => {
            let poll = async {
                loop {
                    let (run, task) = find(&mut c, id, Some(r.id.clone())).await?;
                    if task
                        .attempts
                        .last()
                        .is_none_or(|v| v.attempt.id != a.attempt.id)
                    {
                        return Err("task retried while waiting".into());
                    }
                    let (v, code) = inspect(&mut c, &run, &task).await?;
                    if v["state"] != "running" {
                        display(&v, json)?;
                        return Ok(ExitCode::from(code));
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            };
            return match timeout {
                Some(d) => tokio::time::timeout(d, poll)
                    .await
                    .unwrap_or(Ok(ExitCode::from(124))),
                None => poll.await,
            };
        }
        Task::History { .. } => {
            let turns: Value = c
                .call(TURN_LIST, &AgentIdParams { id: agent.clone() })
                .await?;
            json!({"attempts":t.attempts,"turns":turns})
        }
        Task::Retry { attempt, .. } => {
            if attempt != a.attempt.id {
                return Err("stale attempt".into());
            }
            c.call(RUN_RETRY, &json!({"id":r.id,"attempt":attempt}))
                .await?
        }
        _ => {
            let report: Review = c.call(REVIEW_DIFF, &json!({"target":agent})).await?;
            let snapshot = report.diff.snapshot.ok_or("incomplete checkout")?;
            let mut params = json!({"agent_id":agent,"snapshot":snapshot});
            let method = match cmd {
                Task::Verify { script, .. } => {
                    params["script"] = json!(script);
                    REVIEW_VERIFY
                }
                Task::Review { provider, .. } => {
                    params["provider"] = json!(ProviderKind::from(provider));
                    REVIEW_REQUEST
                }
                Task::Send { message, .. } => {
                    params["notes"] = json!([]);
                    params["message"] = json!(message);
                    REVIEW_SEND
                }
                _ => return Err("invalid action".into()),
            };
            c.call(method, &params).await?
        }
    };
    display(&output, json)?;
    Ok(ExitCode::SUCCESS)
}
