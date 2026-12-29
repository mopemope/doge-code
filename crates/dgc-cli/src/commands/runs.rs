use super::{CliResult, agent::Provider, connect, stdout::write_line};
use crate::output::{escape_json_line, escape_line};
use dgc_protocol::{
    ids::{AttemptId, ProjectId, RunId},
    methods::{RUN_LIST, RUN_RETRY, RUN_START, RUN_STOP},
    run::{RunAction, RunPage, StartRun},
};
use serde_json::{Value, json};
use std::process::ExitCode;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Show queued tasks and slots without shutdown evidence.
    Blocked {
        #[arg(long)]
        project: Option<ProjectId>,
    },
    /// Use one explicit base and repeat --task once per independent prompt.
    Start {
        #[arg(long)]
        project: ProjectId,
        #[arg(long)]
        base: String,
        #[arg(long)]
        request_id: String,
        #[arg(long, value_enum)]
        provider: Provider,
        #[arg(long = "task", required = true)]
        tasks: Vec<String>,
        /// Pin the model and non-auto mode from this profile.
        #[arg(long)]
        profile: Option<String>,
        /// Require successful, stopped, clean runs and incorporate their commits.
        #[arg(long)]
        depends_on: Vec<RunId>,
    },
    /// Wait for the attempts current at the first observation.
    Wait {
        id: RunId,
        #[arg(long, value_parser=super::monitor::duration)]
        timeout: Option<std::time::Duration>,
    },
    /// List runs, newest first.
    Ls {
        #[arg(long)]
        project: Option<ProjectId>,
    },
    /// Compare task outcomes and overlapping changes.
    Compare { id: RunId },
    /// Combine successful committed results into a new managed verification worktree.
    Integrate {
        id: RunId,
        #[arg(long)]
        branch: String,
        #[command(flatten)]
        checks: Checks,
    },
    /// Inspect recorded integrations, their source attempts and verification history.
    Integrations { id: RunId },
    /// Verify a previously integrated workspace.
    Verify {
        workspace: dgc_protocol::ids::WorkspaceId,
        #[command(flatten)]
        checks: Checks,
    },
    /// Show task and attempt history.
    Show { id: RunId },
    /// Stop only the current attempt of one task.
    Stop { id: RunId, attempt: AttemptId },
    /// Retry a confirmed failure in its clean worktree.
    Retry { id: RunId, attempt: AttemptId },
}

pub async fn run(command: Command, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    let (method, params) = match command {
        Command::Blocked { project } => return capacity(project, json, true).await,
        Command::Integrations { id } => {
            let mut after = Value::Null;
            let mut all = Vec::new();
            loop {
                let result: Value = client
                    .call(
                        dgc_protocol::methods::INTEGRATIONS,
                        &json!({"run":id,"after":after}),
                    )
                    .await?;
                all.extend(
                    result["integrations"]
                        .as_array()
                        .ok_or("invalid integrations page")?
                        .iter()
                        .cloned(),
                );
                after = result["next"].clone();
                if after.is_null() {
                    break;
                }
            }
            print_history(&json!({"integrations":all}), json)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Verify { workspace, checks } => {
            if checks.script.is_empty() {
                return Err("provide --script NAME".into());
            }
            return checks.run(workspace, json).await;
        }
        Command::Integrate { id, branch, checks } => {
            checks.validate()?;
            let ws: dgc_protocol::model::Workspace = client
                .call(
                    dgc_protocol::methods::RUN_INTEGRATE,
                    &json!({"id":id,"branch":branch,"scripts":checks.script}),
                )
                .await?;
            if !checks.wait {
                if json {
                    write_line!("{}", escape_json_line(&serde_json::to_string(&ws)?))?;
                } else {
                    write_line!("{}  {}", ws.id, escape_line(&ws.path.display().to_string()))?;
                }
            }
            if checks.script.is_empty() {
                return Ok(ExitCode::SUCCESS);
            }
            return checks.run(ws.id, json).await;
        }
        Command::Compare { id } => return super::review::compare(id, json).await,
        Command::Wait { id, timeout } => {
            return super::monitor::wait_run(client, id, timeout, json).await;
        }
        Command::Start {
            project,
            base,
            request_id,
            provider,
            profile,
            depends_on,
            tasks,
        } => (
            RUN_START,
            serde_json::to_value(StartRun {
                development: None,
                profile,
                depends_on,
                workflow_digest: None,
                project_id: project,
                base,
                request_id,
                provider: provider.into(),
                tasks,
            })?,
        ),
        Command::Stop { id, attempt } => {
            (RUN_STOP, serde_json::to_value(RunAction { id, attempt })?)
        }
        Command::Retry { id, attempt } => {
            (RUN_RETRY, serde_json::to_value(RunAction { id, attempt })?)
        }
        Command::Show { .. } | Command::Ls { .. } => {
            let filter = match &command {
                Command::Ls { project } => project.clone(),
                _ => None,
            };
            let mut id = match command {
                Command::Show { id } => Some(id),
                _ => None,
            };
            let single = id.is_some();
            let mut runs = Vec::new();
            loop {
                let page: RunPage = client
                    .call(RUN_LIST, &json!({"id":id,"batch":!single}))
                    .await?;
                if !single
                    && page
                        .older
                        .as_ref()
                        .zip(id.as_ref())
                        .is_some_and(|(next, prev)| next >= prev)
                {
                    return Err("run cursor did not advance".into());
                }
                for run in page.run.into_iter().chain(page.more) {
                    if filter.as_ref().is_some_and(|p| p != &run.origin.project_id) {
                        continue;
                    }
                    if json {
                        runs.push(run);
                    } else {
                        write_line!(
                            "{}  {} @ {}  slots {}/{}",
                            run.id,
                            escape_line(&run.origin.base),
                            escape_line(&run.origin.base_commit),
                            run.slots_used,
                            run.slot_limit
                        )?;
                        for task in run.tasks {
                            write_line!(
                                "  {}  {}  {}",
                                task.id,
                                task.workspace_id,
                                escape_line(&task.title)
                            )?;
                            if let Some(slot) = task.slot {
                                write_line!("    slot: {}", slot.label())?;
                            }
                            for view in task.attempts {
                                let a = view.attempt;
                                if let Some(stage) = a.failure_stage {
                                    write_line!("    {}", stage.label())?;
                                }
                                write_line!(
                                    "    {}  {}  {}  {}{}",
                                    a.id,
                                    a.agent_id,
                                    a.turn_id,
                                    view.status.label(),
                                    if !a.stop_confirmed && a.stop_requested {
                                        " (stop unconfirmed)"
                                    } else {
                                        ""
                                    }
                                )?;
                            }
                        }
                    }
                }
                if single || page.older.is_none() {
                    break;
                }
                id = page.older;
            }
            if json {
                let data = if single {
                    serde_json::to_value(runs.first())?
                } else {
                    json!({"runs":runs})
                };
                write_line!("{}", escape_json_line(&data.to_string()))?;
            }
            return Ok(ExitCode::SUCCESS);
        }
    };
    let receipt: Value = client.call(method, &params).await?;
    let id: RunId = serde_json::from_value(receipt["id"].clone())?;
    if json {
        write_line!("{}", escape_json_line(&receipt.to_string()))?;
    } else {
        write_line!("{id}")?;
    }
    Ok(ExitCode::SUCCESS)
}

pub async fn capacity(
    project: Option<ProjectId>,
    json: bool,
    only_blocked: bool,
) -> CliResult<ExitCode> {
    let report: Value = connect()
        .await?
        .call(
            dgc_protocol::methods::RUN_CAPACITY,
            &json!({"project":project}),
        )
        .await?;
    if json {
        let v = if only_blocked {
            json!({"blocked":report["blocked"]})
        } else {
            report
        };
        write_line!("{}", escape_json_line(&v.to_string()))?;
    } else {
        if !only_blocked {
            let limit = |key: &str| {
                report[key]
                    .as_u64()
                    .map_or_else(|| "unlimited".into(), |n| n.to_string())
            };
            write_line!(
                "run slots {}/{}  agents {}/{}",
                report["slots_used"],
                report["slot_limit"],
                report["agents"],
                limit("agent_limit")
            )?;
            for (id, n) in report["projects"].as_object().into_iter().flatten() {
                write_line!("{}  {}/{}", escape_line(id), n, limit("project_limit"))?;
            }
        }
        for item in report["blocked"].as_array().into_iter().flatten() {
            write_line!(
                "{}",
                escape_line(
                    &["reason", "project", "run", "task", "attempt", "agent"]
                        .map(|key| item[key].as_str().unwrap_or("?"))
                        .join("  ")
                )
            )?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(clap::Args)]
pub struct Checks {
    #[arg(long)]
    script: Vec<String>,
    /// Wait for the exact checks launched here. Required for multiple scripts.
    #[arg(long, requires = "script")]
    wait: bool,
    #[arg(long,requires="wait",value_parser=super::monitor::duration)]
    timeout: Option<std::time::Duration>,
}
impl Checks {
    fn validate(&self) -> CliResult<()> {
        if self.script.len() > 1 && !self.wait {
            return Err("multiple scripts require --wait".into());
        }
        if self.script.len() > 32
            || self
                .script
                .iter()
                .enumerate()
                .any(|(i, n)| self.script[..i].contains(n))
        {
            return Err("expected up to 32 distinct scripts".into());
        }
        Ok(())
    }
    async fn run(
        self,
        workspace: dgc_protocol::ids::WorkspaceId,
        json: bool,
    ) -> CliResult<ExitCode> {
        self.validate()?;
        match self.timeout {
            Some(limit) => tokio::time::timeout(limit, self.execute(workspace, json))
                .await
                .unwrap_or(Ok(ExitCode::from(124))),
            None => self.execute(workspace, json).await,
        }
    }
    async fn execute(
        self,
        workspace: dgc_protocol::ids::WorkspaceId,
        json: bool,
    ) -> CliResult<ExitCode> {
        let mut client = connect().await?;
        let start = std::time::Instant::now();
        let mut ids = Vec::new();
        let mut report = Value::Null;
        for script in &self.script {
            if self.timeout.is_some_and(|d| start.elapsed() >= d) {
                return Ok(ExitCode::from(124));
            }
            let launched: Value = client
                .call(
                    dgc_protocol::methods::INTEGRATION_CHECK,
                    &json!({"workspace":workspace,"script":script}),
                )
                .await?;
            if !self.wait {
                return Ok(ExitCode::SUCCESS);
            }
            ids.push(launched["id"].clone());
            loop {
                report = client
                    .call(
                        dgc_protocol::methods::INTEGRATIONS,
                        &json!({"run":launched["run"],"workspace":workspace}),
                    )
                    .await?;
                if report["integrations"][0]["running"] != true {
                    break;
                }
                if self.timeout.is_some_and(|d| start.elapsed() >= d) {
                    print_history(&report, json)?;
                    return Ok(ExitCode::from(124));
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        print_history(&report, json)?;
        let r = &report["integrations"][0];
        let success = r["current"] == true
            && r["running"] == false
            && ids.iter().all(|id| {
                r["checks"].as_array().is_some_and(|checks| {
                    checks
                        .iter()
                        .any(|c| c["id"] == *id && c["verdict"] == "passed")
                })
            });
        Ok(if success {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}
fn print_history(result: &Value, json: bool) -> CliResult<()> {
    if json {
        write_line!("{}", escape_json_line(&result.to_string()))?;
    } else {
        for r in result["integrations"].as_array().into_iter().flatten() {
            write_line!(
                "{}  {}  current={} passed={}  diff --base {}",
                escape_line(r["workspace_id"].as_str().unwrap_or("?")),
                escape_line(r["head"].as_str().unwrap_or("?")),
                r["current"],
                r["passed"],
                escape_line(r["base"].as_str().unwrap_or("?"))
            )?;
            for c in r["checks"].as_array().into_iter().flatten() {
                write_line!(
                    "  {}  {}  exit={}",
                    escape_line(c["script"].as_str().unwrap_or("?")),
                    escape_line(c["verdict"].as_str().unwrap_or("?")),
                    c["exit_code"]
                )?;
            }
            for a in r["unavailable_sources"].as_array().into_iter().flatten() {
                write_line!(
                    "  {} findings unavailable",
                    escape_line(a.as_str().unwrap_or("?"))
                )?;
            }
            for f in r["findings"].as_array().into_iter().flatten() {
                write_line!(
                    "  {} #{} resolved={}",
                    escape_line(f["agent"].as_str().unwrap_or("?")),
                    f["number"],
                    f["resolved"]
                )?;
            }
        }
    }
    Ok(())
}
