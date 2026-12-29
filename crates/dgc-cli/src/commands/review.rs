//! Local review commands. Both mutations require the exact snapshot displayed.
use super::{CliResult, connect, stdout::write_line};
use crate::output::{escape_json_line, escape_line};
use dgc_protocol::{
    ids::AgentId,
    methods::{REVIEW_DIFF, REVIEW_SEND, REVIEW_VERIFY},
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
            if d.pages > 1 {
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
