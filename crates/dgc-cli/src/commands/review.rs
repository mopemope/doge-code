//! Local review commands. Mutations require the exact snapshot displayed.
use super::{CliResult, connect, stdout::write_line};
use crate::output::{escape_json_line, escape_line};
use dgc_protocol::{
    ids::AgentId,
    methods::{
        AgentIdParams, REVIEW_DIFF, REVIEW_REQUEST, REVIEW_SEND, REVIEW_SHOW, REVIEW_VERIFY,
    },
    review::*,
};
use std::{path::PathBuf, process::ExitCode};

#[derive(clap::Args)]
pub struct DiffArgs {
    /// Agent or workspace ID.
    target: String,
    #[arg(long)]
    base: Option<String>,
    #[arg(long)]
    stat: bool,
    /// List paths grouped by section.
    #[arg(long, conflicts_with_all=["file","stat"])]
    files: bool,
    /// Show one literal path, with original section row numbers.
    #[arg(long, conflicts_with = "stat")]
    file: Option<String>,
    /// One-based patch page.
    #[arg(long, default_value_t = 1)]
    page: usize,
    /// Refuse to display a different checkout between pages.
    #[arg(long)]
    snapshot: Option<String>,
}

#[derive(clap::Subcommand)]
pub enum Action {
    /// List the last verification for each script on this run attempt.
    Checks { agent_id: AgentId },
    /// Start a new one-turn review session in the checked workspace.
    Request {
        agent_id: AgentId,
        #[arg(long)]
        provider: super::agent::Provider,
        #[arg(long)]
        snapshot: String,
    },
    /// Compare an independent review with the current checkout.
    Show { reviewer: AgentId },
    /// Start a previously trusted dgc.json script.
    Verify {
        agent_id: AgentId,
        script: String,
        #[arg(long)]
        snapshot: String,
    },
    /// Send a JSON array of section, row and text comments in one turn.
    Send {
        agent_id: AgentId,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        notes: PathBuf,
    },
}

pub async fn action(command: Action, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    let (method, params, label) = match command {
        Action::Checks { agent_id } => {
            let report: Review = client
                .call(REVIEW_DIFF, &serde_json::json!({"target":agent_id}))
                .await?;
            if json {
                let value = serde_json::json!({"agent_id":agent_id,"turn_id":report.turn_id,"snapshot":report.diff.snapshot,"checks":report.checks});
                write_line!("{}", escape_json_line(&value.to_string()))?;
            } else if report.checks.is_empty() {
                write_line!("No verification recorded")?;
            } else {
                for check in &report.checks {
                    write_line!(
                        "{}  {}  exit {}  {}",
                        escape_line(&check.script),
                        check.verdict.label(),
                        check
                            .exit_code
                            .map_or_else(|| "-".to_owned(), |c| c.to_string()),
                        escape_line(&check.snapshot)
                    )?;
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        Action::Request {
            agent_id,
            provider,
            snapshot,
        } => (
            REVIEW_REQUEST,
            serde_json::to_value(ReviewRequest {
                agent_id,
                provider: provider.into(),
                snapshot,
            })?,
            "review started",
        ),
        Action::Show { reviewer } => (
            REVIEW_SHOW,
            serde_json::to_value(AgentIdParams { id: reviewer })?,
            "review",
        ),
        Action::Verify {
            agent_id,
            script,
            snapshot,
        } => (
            REVIEW_VERIFY,
            serde_json::to_value(Verify {
                agent_id,
                script,
                snapshot,
            })?,
            "verification started",
        ),
        Action::Send {
            agent_id,
            snapshot,
            notes,
        } => {
            let notes = serde_json::from_reader(std::fs::File::open(notes)?)?;
            (
                REVIEW_SEND,
                serde_json::to_value(Feedback {
                    agent_id,
                    snapshot,
                    notes,
                })?,
                "feedback sent",
            )
        }
    };
    let value: serde_json::Value = client.call(method, &params).await?;
    if json {
        write_line!("{}", escape_json_line(&value.to_string()))?;
    } else if method == REVIEW_REQUEST {
        write_line!(
            "Review started  {}",
            escape_line(value["agent_id"].as_str().unwrap_or("?"))
        )?;
    } else if method == REVIEW_SHOW {
        let field = |key: &str| escape_line(value[key].as_str().unwrap_or("unknown"));
        write_line!(
            "Review of {}  turn {}  {}  {}",
            field("target_id"),
            field("target_turn_id"),
            field("provider"),
            field("state")
        )?;
        write_line!(
            "Snapshot {}  {}",
            field("snapshot"),
            if value["matches_snapshot"] == true {
                "matches checkout"
            } else {
                "outdated or unavailable"
            }
        )?;
        write_line!("Model review (unverified)  {}", field("outcome"))?;
        if let Some(answer) = value["answer"].as_str() {
            for line in answer.lines() {
                write_line!("{}", escape_line(line))?;
            }
        } else {
            write_line!(
                "No recent review answer available. Check dgc logs {}.",
                field("agent_id")
            )?;
        }
    } else {
        write_line!("{label}")?;
    }
    Ok(ExitCode::SUCCESS)
}

pub async fn diff(args: DiffArgs, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    let report: Review = client
        .call(
            REVIEW_DIFF,
            &DiffQuery {
                target: args.target,
                base: args.base,
                stat: args.stat,
                file: args.file,
                files: args.files,
                page: args.page,
                snapshot: args.snapshot,
            },
        )
        .await?;
    if json {
        write_line!("{}", escape_json_line(&serde_json::to_string(&report)?))?;
    } else {
        let d = &report.diff;
        write_line!(
            "{}  {}..{}",
            d.workspace_id,
            escape_line(&d.base),
            escape_line(&d.head)
        )?;
        for line in crate::output::review_summary(&report) {
            write_line!("{line}")?;
        }
        for (i, section) in Section::ALL.into_iter().enumerate() {
            if d.pages > 1 || d.first_rows[i] != 1 {
                write_line!("\n{} (from row {})", section.label(), d.first_rows[i])?;
            } else {
                write_line!("\n{}", section.label())?;
            }
            for line in d.lines(section) {
                write_line!("{}", escape_line(line))?;
            }
        }
        if let Some(snapshot) = &d.snapshot {
            write_line!("\nSnapshot {snapshot}")?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
