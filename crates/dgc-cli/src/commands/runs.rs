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
        Command::Wait { id, timeout } => {
            return super::monitor::wait_run(client, id, timeout, json).await;
        }
        Command::Start {
            project,
            base,
            request_id,
            provider,
            tasks,
        } => (
            RUN_START,
            serde_json::to_value(StartRun {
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
