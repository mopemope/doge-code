//! List, inspect, and answer agents' permission requests.

use std::collections::BTreeMap;
use std::process::ExitCode;

use clap::Subcommand;
use dgc_protocol::ids::{AgentId, PermissionId};
use dgc_protocol::methods::{
    PERMISSION_LIST, PERMISSION_RESPOND, PermissionListParams, PermissionRespondParams,
};
use dgc_protocol::model::{Decision, PendingPermission, QuestionAnswer};
use serde_json::Value;

use super::agent::print_done;
use super::stdout::write_line;
use super::{CliResult, connect};
use crate::output;

#[derive(Subcommand)]
pub enum PermitCommand {
    /// List pending permission requests, oldest first.
    Ls {
        /// Only requests of this agent.
        #[arg(long)]
        agent: Option<AgentId>,
    },
    /// Show the details of a pending request.
    Show { id: PermissionId },
    /// Answer a request with one answer per question.
    Answer {
        id: PermissionId,
        /// Select a label for a 1-based question number. Repeat for multiple choices.
        #[arg(long, value_name = "QUESTION=LABEL")]
        choice: Vec<String>,
        /// Give a free-text answer for a 1-based question number.
        #[arg(long, value_name = "QUESTION=TEXT")]
        other: Vec<String>,
    },
    /// Approve a request.
    Allow {
        id: PermissionId,
        /// Approve for the rest of the provider session where the provider
        /// supports it.
        #[arg(long)]
        session: bool,
    },
    /// Refuse a request.
    Deny {
        id: PermissionId,
        /// Explain why you declined a Claude request.
        #[arg(long, value_name = "TEXT")]
        message: Option<String>,
    },
}

pub async fn run(command: PermitCommand, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    let (id, decision, answers, message) = match command {
        PermitCommand::Ls { agent } => {
            let result: Value = client
                .call(PERMISSION_LIST, &PermissionListParams { agent_id: agent })
                .await?;
            if json {
                write_line!("{}", output::escape_json_line(&result.to_string()))?;
            } else {
                let pending: Vec<PendingPermission> =
                    serde_json::from_value(result["permissions"].clone())?;
                for permission in &pending {
                    write_line!("{}", output::permission_line(permission))?;
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        PermitCommand::Show { id } => {
            let mut result: Value = client
                .call(PERMISSION_LIST, &PermissionListParams::default())
                .await?;
            let permissions: Vec<PendingPermission> =
                serde_json::from_value(result["permissions"].take())?;
            let permission = permissions
                .iter()
                .find(|permission| permission.id == id)
                .ok_or("permission not found")?;
            if json {
                write_line!(
                    "{}",
                    output::escape_json_line(&serde_json::to_string(permission)?)
                )?;
            } else {
                write_line!("{}", output::permission_details(permission))?;
            }
            return Ok(ExitCode::SUCCESS);
        }
        PermitCommand::Answer { id, choice, other } => (
            id,
            Decision::Allow,
            Some(order_answers(&choice, &other)?),
            None,
        ),
        PermitCommand::Allow { id, session: false } => (id, Decision::Allow, None, None),
        PermitCommand::Allow { id, session: true } => (id, Decision::AllowForSession, None, None),
        PermitCommand::Deny { id, message } => (id, Decision::Deny, None, message),
    };
    let word = match decision {
        Decision::Allow if answers.is_some() => "answered",
        Decision::Allow => "allowed",
        Decision::AllowForSession => "allowed for the session",
        Decision::Deny => "denied",
    };
    let result: Value = client
        .call(
            PERMISSION_RESPOND,
            &PermissionRespondParams {
                id,
                decision,
                answers,
                message,
            },
        )
        .await?;
    print_done(json, &result, word)?;
    Ok(ExitCode::SUCCESS)
}

fn order_answers(
    choices: &[String],
    others: &[String],
) -> Result<Vec<QuestionAnswer>, &'static str> {
    let mut indexed = BTreeMap::<usize, QuestionAnswer>::new();
    for choice in choices {
        let (number, label) = parse_answer_arg(choice)?;
        indexed
            .entry(number)
            .or_default()
            .labels
            .push(label.to_owned());
    }
    for other in others {
        let (number, value) = parse_answer_arg(other)?;
        if indexed
            .entry(number)
            .or_default()
            .other
            .replace(value.to_owned())
            .is_some()
        {
            return Err("provide at most one --other value for each question");
        }
    }
    if indexed.is_empty() || !indexed.keys().copied().eq(1..=indexed.len()) {
        return Err("provide answers for each question, starting at question 1");
    }
    Ok(indexed.into_values().collect())
}

fn parse_answer_arg(arg: &str) -> Result<(usize, &str), &'static str> {
    let (number, value) = arg
        .split_once('=')
        .ok_or("expected QUESTION=VALUE for an answer")?;
    let number = number
        .parse::<usize>()
        .ok()
        .filter(|&number| number != 0)
        .ok_or("question numbers must start at 1")?;
    Ok((number, value))
}
