//! Local review commands. Mutations require the exact snapshot displayed.
use super::{CliResult, connect, stdout::write_line};
use crate::output::{escape_json_line, escape_line};
use dgc_protocol::{
    ids::AgentId,
    methods::{
        AgentIdParams, REVIEW_DIFF, REVIEW_NOTE, REVIEW_REQUEST, REVIEW_SEND, REVIEW_SHOW,
        REVIEW_STATUS, REVIEW_VERIFY, RUN_COMPARE, TURN_LIST,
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
    /// Compare this attempt with independent reviews, checks and local findings.
    #[command(visible_alias = "ls")]
    Status { agent_id: AgentId },
    /// Record a local finding without contacting a provider.
    Note {
        agent_id: AgentId,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        text: String,
    },
    /// Register structured findings as local notes, without sending them.
    Import {
        reviewer: AgentId,
        #[arg(long)]
        snapshot: String,
    },
    /// Mark one local finding resolved, or reopen it.
    Resolve {
        agent_id: AgentId,
        number: usize,
        #[arg(long)]
        reopen: bool,
    },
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
        Action::Import { reviewer, snapshot } => {
            let review: IndependentReview = client
                .call(REVIEW_SHOW, &AgentIdParams { id: reviewer })
                .await?;
            if review.snapshot != snapshot
                || !review.matches_snapshot
                || review.verdict != "changes_requested"
                || review.issues.is_empty()
            {
                return Err("expected current structured findings".into());
            }
            let mut added = vec![];
            for issue in review.issues {
                let text = issue.note();
                let report: ReviewStatus = client
                    .call(
                        REVIEW_STATUS,
                        &AgentIdParams {
                            id: review.target_id.clone(),
                        },
                    )
                    .await?;
                if report
                    .findings
                    .iter()
                    .flatten()
                    .any(|f| f.snapshot == snapshot && f.text == text)
                {
                    continue;
                }
                let note: Finding = client
                    .call(
                        REVIEW_NOTE,
                        &ReviewNote::Add {
                            agent_id: review.target_id.clone(),
                            snapshot: snapshot.clone(),
                            text,
                        },
                    )
                    .await?;
                added.push(note.number);
            }
            write_line!("{}", serde_json::json!({"added":added}))?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Status { agent_id } => {
            let report: ReviewStatus = client
                .call(REVIEW_STATUS, &AgentIdParams { id: agent_id })
                .await?;
            if json {
                write_line!("{}", escape_json_line(&serde_json::to_string(&report)?))?;
            } else {
                print_report(&report)?;
            }
            return Ok(ExitCode::SUCCESS);
        }
        Action::Note {
            agent_id,
            snapshot,
            text,
        } => (
            REVIEW_NOTE,
            serde_json::to_value(ReviewNote::Add {
                agent_id,
                snapshot,
                text,
            })?,
            "finding added",
        ),
        Action::Resolve {
            agent_id,
            number,
            reopen,
        } => (
            REVIEW_NOTE,
            serde_json::to_value(ReviewNote::Resolve {
                agent_id,
                number,
                resolved: !reopen,
            })?,
            "finding updated",
        ),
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
                expected_turn: None,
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
                expected_turn: None,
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
                    expected_turn: None,
                    message: None,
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
    } else if method == REVIEW_NOTE {
        let finding: Finding = serde_json::from_value(value)?;
        write_line!(
            "{label}  #{}  {}",
            finding.number,
            if finding.resolved { "resolved" } else { "open" }
        )?;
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
        write_line!("Model review (unverified)  {}", field("verdict"))?;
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
        if let Some(body) = &d.preview {
            write_line!("\nUntracked preview")?;
            for line in body.lines() {
                write_line!("+{}", escape_line(line))?;
            }
        }
        if let Some(snapshot) = &d.snapshot {
            write_line!("\nSnapshot {snapshot}")?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(clap::Args)]
pub struct Turns {
    agent_id: AgentId,
}

fn outcome(value: Option<dgc_protocol::event::TurnOutcome>) -> &'static str {
    use dgc_protocol::event::TurnOutcome::*;
    match value {
        Some(Succeeded) => "succeeded",
        Some(Interrupted) => "interrupted",
        Some(Failed) => "failed",
        Some(Unknown) => "unknown",
        None => "no outcome",
    }
}

pub async fn turns(args: Turns, json: bool) -> CliResult<ExitCode> {
    let rows: Vec<TurnChange> = connect()
        .await?
        .call(TURN_LIST, &AgentIdParams { id: args.agent_id })
        .await?;
    if json {
        write_line!("{}", escape_json_line(&serde_json::to_string(&rows)?))?;
    } else if rows.is_empty() {
        write_line!("No turn history recorded")?;
    } else {
        for row in rows {
            write_line!(
                "{}  {}  {}",
                row.turn_id,
                escape_line(&row.started_at),
                outcome(row.outcome)
            )?;
            for (name, state) in [("before", row.before), ("after", row.after)] {
                if let Some(s) = state {
                    write_line!(
                        "  {name}  {}..{}  {}{}",
                        escape_line(&s.base),
                        escape_line(&s.head),
                        escape_line(s.snapshot.as_deref().unwrap_or("unconfirmed")),
                        if s.incomplete { "  incomplete" } else { "" }
                    )?;
                    for file in s.files {
                        write_line!("    {}", escape_line(&file))?;
                    }
                } else {
                    write_line!("  {name}  unavailable")?;
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_report(report: &ReviewStatus) -> CliResult<()> {
    write_line!(
        "  Turn {}  {}  snapshot {}",
        report.turn_id,
        outcome(report.outcome),
        escape_line(report.snapshot.as_deref().unwrap_or("unconfirmed"))
    )?;
    write_line!(
        "  Model report (unverified)  {}",
        escape_line(report.model_report.as_deref().unwrap_or("unavailable"))
    )?;
    for review in &report.reviews {
        write_line!(
            "  Independent review {}  {:?}  {}  {}",
            review.agent_id,
            review.provider,
            escape_line(&review.verdict),
            if review.matches_snapshot {
                "matches checkout"
            } else {
                "outdated or unavailable"
            }
        )?;
        write_line!(
            "    {}",
            escape_line(review.answer.as_deref().unwrap_or("no answer available"))
        )?;
    }
    if report.reviews_incomplete {
        write_line!("  Independent review list incomplete")?;
    } else if report.reviews_truncated {
        write_line!("  Older independent reviews omitted")?;
    } else if report.reviews.is_empty() {
        write_line!("  No independent review recorded")?;
    }
    write_line!("  Open findings  {}", report.open_findings)?;
    for finding in report.findings.iter().flatten() {
        let current = report.turn_id == finding.turn_id
            && report.snapshot.as_ref() == Some(&finding.snapshot);
        write_line!(
            "    #{}  {}  {}  {}",
            finding.number,
            if finding.resolved { "resolved" } else { "open" },
            if current {
                "matches checkout"
            } else {
                "outdated or unavailable"
            },
            escape_line(&finding.text)
        )?;
    }
    if report.checks.is_empty() {
        write_line!("  No verification recorded")?;
    }
    for check in &report.checks {
        write_line!(
            "  Check {}  {}",
            escape_line(&check.script),
            check.verdict.label()
        )?;
    }
    Ok(())
}

pub async fn compare(id: dgc_protocol::ids::RunId, json: bool) -> CliResult<ExitCode> {
    let result: RunComparison = connect()
        .await?
        .call(RUN_COMPARE, &serde_json::json!({"id":id}))
        .await?;
    if json {
        write_line!("{}", escape_json_line(&serde_json::to_string(&result)?))?;
    } else {
        for task in result.tasks {
            write_line!(
                "{}  {}  {}",
                task.task_id,
                task.agent_id,
                task.status.label()
            )?;
            if let Some(report) = task.report {
                print_report(&report)?;
            } else {
                write_line!("  Review unavailable")?;
            }
            if !task.files_available {
                write_line!("  File list incomplete")?;
            }
        }
        write_line!(
            "Overlapping files  {}{}",
            result.overlaps.len(),
            if result.incomplete {
                "  (incomplete comparison)"
            } else {
                ""
            }
        )?;
        for (path, tasks) in result.overlaps {
            let ids = tasks
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            write_line!("  {}  {}", escape_line(&path), ids)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
