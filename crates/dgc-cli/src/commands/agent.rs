//! Agent commands: `run`, `ls`, `show`, `send`, `interrupt`, `archive`,
//! `purge`, `resume`, `logs`.

use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgGroup, Subcommand, ValueEnum};
use dgc_client::{Client, list_agents};
use dgc_daemon::time::rfc3339_before;
use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::{AgentId, WorkspaceId};
use dgc_protocol::methods::{
    AGENT_ARCHIVE, AGENT_CREATE, AGENT_EVENTS, AGENT_GET, AGENT_INTERRUPT, AGENT_PURGE,
    AGENT_RESUME, AGENT_SEND, AgentCreateParams, AgentEventsParams, AgentIdParams, AgentListParams,
    AgentPurgeParams, AgentPurgeResult, AgentSendParams, LaggedParams, MAX_EVENTS_LIMIT,
    NOTIFY_EVENT, NOTIFY_LAGGED, NOTIFY_SUBSCRIPTION_ENDED, SubscribeParams,
    SubscriptionEndedParams,
};
use dgc_protocol::model::{Agent, AgentState, ProviderKind, SendBehavior, SendOutcome};
use serde_json::Value;

use super::stdout::write_line;
use super::{CliResult, connect, parse_duration};
use crate::output;

/// Longest default title taken from the prompt, in chars.
const DEFAULT_TITLE_CHARS: usize = 60;

#[derive(Clone, Copy, ValueEnum)]
pub enum Provider {
    Claude,
    Codex,
}

impl From<Provider> for ProviderKind {
    fn from(provider: Provider) -> Self {
        match provider {
            Provider::Claude => ProviderKind::Claude,
            Provider::Codex => ProviderKind::Codex,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Behavior {
    Queue,
    Steer,
    Interrupt,
}

impl From<Behavior> for SendBehavior {
    fn from(behavior: Behavior) -> Self {
        match behavior {
            Behavior::Queue => SendBehavior::Queue,
            Behavior::Steer => SendBehavior::Steer,
            Behavior::Interrupt => SendBehavior::Interrupt,
        }
    }
}

#[derive(Subcommand)]
pub enum AgentCommand {
    /// Inspect an earlier request.
    Receipt {
        #[command(subcommand)]
        command: ReceiptCommand,
    },
    /// Start an agent in a workspace and print its id.
    Run {
        /// Reuse only with identical inputs to recover a receipt.
        #[arg(long)]
        request_id: Option<String>,
        /// Workspace the agent works in.
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long, value_enum, required_unless_present = "profile")]
        provider: Option<Provider>,
        /// Named launch profile from the daemon's config.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Provider model name.
        #[arg(long)]
        model: Option<String>,
        /// Provider permission mode (Claude `--permission-mode`; Codex
        /// `read-only`, `workspace-write`, `untrusted`, `full-access`).
        #[arg(long)]
        mode: Option<String>,
        /// Title (default: the first line of the prompt, cut to 60 chars).
        #[arg(long)]
        title: Option<String>,
        /// Enable the dgc MCP server for this agent.
        #[arg(long)]
        mcp: bool,
        /// Stream the agent's events until it is idle, stopped, failed or
        /// archived (exit status 0 only when idle).
        #[arg(long)]
        follow: bool,
        /// The initial prompt.
        #[arg(required_unless_present = "file", conflicts_with = "file")]
        prompt: Option<String>,
        /// Read the exact UTF-8 prompt from PATH, or - for stdin.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
    },
    /// List agents, including archived ones with --all or --state archived.
    Ls {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
        #[arg(long,value_parser=["starting","running","waiting_permission","idle","stopped","failed","archived"])]
        state: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Show one agent.
    Show { id: AgentId },
    /// Send a message to an agent.
    Send {
        /// Reuse only with identical inputs to recover a receipt.
        #[arg(long)]
        request_id: Option<String>,
        id: AgentId,
        /// What to do when the agent is busy.
        #[arg(long, value_enum, default_value = "queue")]
        behavior: Behavior,
        #[arg(required_unless_present = "file", conflicts_with = "file")]
        text: Option<String>,
        /// Read the exact UTF-8 message from PATH, or - for stdin.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// Follow new events until the agent settles.
        #[arg(long)]
        follow: bool,
    },
    /// Stop the agent's running turn.
    Interrupt { id: AgentId },
    /// Stop the agent and archive it.
    Archive { id: AgentId },
    /// Permanently delete archived agent records and history.
    #[command(group(ArgGroup::new("selection").required(true).args(["ids", "archived_before"])))]
    Purge {
        /// Archived agent IDs to delete.
        #[arg(value_name = "ID", num_args = 1..)]
        ids: Vec<AgentId>,
        /// Select records archived more than this long ago (e.g. 7d).
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        archived_before: Option<Duration>,
        /// List the selected agents without deleting them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect and control pending messages.
    Queue {
        #[command(subcommand)]
        command: QueueCommand,
    },
    /// Restart a stopped or failed agent from its provider session.
    Resume {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<AgentId>,
        /// Preview stopped and failed agents. Never resume them in bulk.
        #[arg(long, requires = "dry_run")]
        all: bool,
        #[arg(long)]
        dry_run: bool,
        /// Keep queued messages on hold until explicit release.
        #[arg(long,conflicts_with_all=["all","dry_run"])]
        hold_queue: bool,
    },
    /// Print the agent's events (with --follow, keep streaming new ones).
    Logs {
        id: AgentId,
        /// Only events after this seq.
        #[arg(long, default_value_t = 0)]
        since: u64,
        /// Print the newest N stored events, ignoring --since.
        #[arg(long, value_name = "N")]
        tail: Option<u32>,
        #[arg(long)]
        follow: bool,
    },
}

fn read_input(text: Option<String>, file: Option<std::path::PathBuf>) -> CliResult<String> {
    use std::io::Read;
    let Some(path) = file else {
        return text.ok_or_else(|| "provide text or --file".into());
    };
    let reader: Box<dyn Read> = if path == std::path::Path::new("-") {
        Box::new(std::io::stdin())
    } else {
        Box::new(std::fs::File::open(path)?)
    };
    let mut bytes = Vec::new();
    reader
        .take(dgc_protocol::MAX_MESSAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > dgc_protocol::MAX_MESSAGE_BYTES {
        return Err("input exceeds the RPC limit".into());
    }
    let input = String::from_utf8(bytes).map_err(|_| "expected UTF-8 input")?;
    if input.trim().is_empty() {
        return Err("empty input".into());
    }
    Ok(input)
}

#[derive(Subcommand)]
pub enum QueueCommand {
    Ls {
        id: AgentId,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    Show {
        id: AgentId,
        message: dgc_protocol::ids::MessageId,
    },
    Cancel {
        id: AgentId,
        message: dgc_protocol::ids::MessageId,
    },
    Release {
        id: AgentId,
    },
}

#[derive(clap::Args)]
pub struct Child {
    parent: AgentId,
    #[arg(long)]
    workspace: WorkspaceId,
    #[arg(long)]
    profile: String,
    prompt: String,
}

pub async fn child(p: Child, json: bool) -> CliResult<ExitCode> {
    let agent: Agent = super::connect().await?.call(dgc_protocol::methods::AGENT_CHILD,
        &serde_json::json!({"parent_id":p.parent,"workspace_id":p.workspace,"profile":p.profile,
        "title":dgc_protocol::truncate_title(p.prompt.lines().next().unwrap_or_default()),"initial_prompt":p.prompt})).await?;
    print_agent(&agent, json)?;
    Ok(ExitCode::SUCCESS)
}

async fn preview(client: &mut Client, agent: &Agent) -> CliResult<Value> {
    let id = &agent.id;
    let mut result: Value = client
        .call(
            dgc_protocol::methods::AGENT_QUEUE,
            &serde_json::json!({"id":id,"action":"preview"}),
        )
        .await?;

    result["last"] = crate::attention::observe(client, agent)
        .await
        .map_err(|e| e.to_string())?;
    result["permissions"] = serde_json::json!(
        dgc_client::list_permissions(client, Some(id.clone()))
            .await?
            .len()
    );
    let review: Result<dgc_protocol::review::Review, _> = client
        .call(
            dgc_protocol::methods::REVIEW_DIFF,
            &serde_json::json!({"target":id,"files":true}),
        )
        .await;
    result["changed_files"] = match review {
        Ok(r) if !r.diff.truncated && r.diff.pages == 1 && r.diff.snapshot.is_some() => {
            let d = r.diff;
            let files = d
                .committed
                .lines()
                .chain(d.staged.lines())
                .chain(d.unstaged.lines())
                .chain(d.untracked.iter().map(String::as_str))
                .collect::<std::collections::BTreeSet<_>>();
            serde_json::json!(files.len())
        }
        _ => Value::Null,
    };

    Ok(result)
}

async fn queue(client: &mut Client, command: QueueCommand, json: bool) -> CliResult<()> {
    use serde_json::json;
    let params = match command {
        QueueCommand::Ls { id, offset } => json!({"action":"list","id":id,"offset":offset}),
        QueueCommand::Show { id, message } => json!({"action":"show","id":id,"message":message}),
        QueueCommand::Cancel { id, message } => {
            json!({"action":"cancel","id":id,"message":message})
        }
        QueueCommand::Release { id } => json!({"action":"release","id":id}),
    };
    let result: Value = client
        .call(dgc_protocol::methods::AGENT_QUEUE, &params)
        .await?;
    if json {
        write_line!("{}", output::escape_json_line(&result.to_string()))?;
    } else if let Some(items) = result["items"].as_array() {
        write_line!("{} queued  held={}", result["count"], result["held"])?;
        for item in items {
            write_line!(
                "{}  {} bytes",
                item["id"].as_str().unwrap_or_default(),
                item["bytes"]
            )?;
        }
        if let Some(next) = result["next"].as_u64() {
            write_line!("More: --offset {next}")?;
        }
    } else if let Some(text) = result["text"].as_str() {
        write_line!("{}", output::escape_text(text))?;
        if result["truncated"] == true {
            write_line!("(truncated)")?;
        }
    } else if let Some(id) = result["cancelled"].as_str() {
        write_line!("Cancelled {id}")?;
    } else {
        write_line!("Queue released")?;
    }
    Ok(())
}

#[derive(Subcommand)]
pub enum ReceiptCommand {
    /// Inspect a request without submitting it again.
    Show { key: String },
}

pub async fn run(command: AgentCommand, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    match command {
        AgentCommand::Receipt {
            command: ReceiptCommand::Show { key },
        } => {
            let r: Value = client
                .call(
                    dgc_protocol::methods::RECEIPT_SHOW,
                    &serde_json::json!({"key":key}),
                )
                .await?;
            if json {
                write_line!("{}", output::escape_json_line(&r.to_string()))?;
            } else {
                for field in [
                    "status",
                    "operation",
                    "agent_id",
                    "turn_id",
                    "message_id",
                    "outcome",
                    "created_at",
                ] {
                    if let Some(s) = r[field].as_str() {
                        write_line!("{field}  {}", output::escape_line(s))?;
                    }
                }
            }
        }
        AgentCommand::Run {
            request_id,
            workspace,
            provider,
            profile,
            model,
            mode,
            title,
            mcp,
            follow,
            prompt,
            file,
        } => {
            let prompt = read_input(prompt, file)?;
            let title = title.unwrap_or_else(|| default_title(&prompt));
            let params = AgentCreateParams {
                workspace_id: workspace,
                title,
                provider: provider.map(Into::into),
                profile,
                model,
                mode,
                initial_prompt: prompt,
                labels: Default::default(),
                parent_id: None,
                mcp,
            };
            let agent: Agent = if let Some(key) = request_id {
                client
                    .call(
                        dgc_protocol::methods::RECEIPT,
                        &serde_json::json!({"operation":"run","key":key,"input":params}),
                    )
                    .await?
            } else {
                client.call(AGENT_CREATE, &params).await?
            };
            warn_auto_approve(&agent);
            if json {
                write_line!(
                    "{}",
                    output::escape_json_line(&serde_json::to_string(&agent)?)
                )?;
            } else {
                write_line!("{}", agent.id)?;
            }
            if follow {
                drop(client);
                return follow_until_settled(&agent.id, json).await;
            }
        }
        AgentCommand::Ls {
            all,
            workspace,
            state,
        } => {
            let mut agents = list_agents(
                &mut client,
                AgentListParams {
                    workspace_id: workspace,
                    include_archived: all || state.as_deref() == Some("archived"),
                    ..AgentListParams::default()
                },
            )
            .await?;
            if let Some(state) = state {
                agents.retain(|a| output::state_name(a.state) == state);
            }
            if json {
                let result = serde_json::json!({"agents": agents});
                write_line!("{}", output::escape_json_line(&result.to_string()))?;
            } else {
                for entry in output::agent_tree(&agents) {
                    write_line!("{}", output::agent_tree_line(&entry))?;
                }
            }
        }
        AgentCommand::Show { id } => {
            let agent: Agent = client.call(AGENT_GET, &AgentIdParams { id }).await?;
            let ws = super::workspace::lookup(&mut client, &agent.workspace_id).await?;
            let path = ws.as_ref().map(|w| w.path.to_string_lossy());
            let branch = ws.as_ref().and_then(|w| w.branch.as_deref());
            if json {
                let mut result = serde_json::to_value(&agent)?;
                result["path"] = serde_json::json!(path);
                result["branch"] = serde_json::json!(branch);
                write_line!("{}", output::escape_json_line(&result.to_string()))?;
            } else {
                write_line!("{}", output::agent_details(&agent))?;
                write_line!(
                    "path: {}\nbranch: {}",
                    output::escape_line(path.as_deref().unwrap_or("-")),
                    output::escape_line(branch.unwrap_or("-"))
                )?;
            }
        }
        AgentCommand::Send {
            request_id,
            id,
            behavior,
            text,
            file,
            follow,
        } => {
            let text = read_input(text, file)?;
            let since = if follow {
                latest_seq(&mut client, &id).await?
            } else {
                0
            };
            let params = AgentSendParams {
                agent_id: id.clone(),
                text,
                behavior: behavior.into(),
            };
            let result: Value = if let Some(key) = request_id {
                client
                    .call(
                        dgc_protocol::methods::RECEIPT,
                        &serde_json::json!({"operation":"send","key":key,"input":params}),
                    )
                    .await?
            } else {
                client.call(AGENT_SEND, &params).await?
            };
            if json {
                write_line!("{result}")?;
            } else {
                let outcome: SendOutcome = serde_json::from_value(result["outcome"].clone())?;
                write_line!("{}", output::outcome_name(outcome))?;
            }
            if follow {
                // An earlier turn may have settled between sampling the log and
                // accepting this send. Only stop at or beyond the receipt.
                let watermark = latest_seq(&mut client, &id).await?;
                // A fast provider can already be idle, with later metadata
                // after its last state event. Do not wait for a future turn.
                let current: Agent = client
                    .call(AGENT_GET, &AgentIdParams { id: id.clone() })
                    .await?;
                if settled(current.state) {
                    print_history(&mut client, &id, since, json).await?;
                    return Ok(if current.state == AgentState::Idle {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    });
                }
                drop(client);
                return follow_settlement(&id, json, since, watermark).await;
            }
        }
        AgentCommand::Interrupt { id } => {
            let result: Value = client.call(AGENT_INTERRUPT, &AgentIdParams { id }).await?;
            print_done(json, &result, "interrupted")?;
        }
        AgentCommand::Archive { id } => {
            let agent: Agent = client.call(AGENT_ARCHIVE, &AgentIdParams { id }).await?;
            print_agent(&agent, json)?;
        }
        AgentCommand::Queue { command } => queue(&mut client, command, json).await?,
        AgentCommand::Resume {
            id: Some(id),
            dry_run: true,
            ..
        } => {
            let agent: Agent = client
                .call(AGENT_GET, &AgentIdParams { id: id.clone() })
                .await?;
            let result = preview(&mut client, &agent).await?;
            if json {
                write_line!("{result}")?;
            } else {
                write_line!(
                    "provider={} workspace={} last={} permissions={} changed_files={}",
                    result["provider"],
                    result["workspace_id"],
                    result["last"]["status"],
                    result["permissions"],
                    result["changed_files"]
                        .as_u64()
                        .map_or_else(|| "unknown".to_owned(), |n| n.to_string())
                )?;
                write_line!(
                    "{}  {}  queued={} held={} session={} auto-approve={}",
                    id,
                    result["state"],
                    result["queued"],
                    result["held"],
                    result["has_session"],
                    result["auto_approve"]
                )?;
                write_line!(
                    "Preview only. Resume may send pending input. Use --hold-queue to pause it."
                )?;
            }
        }
        AgentCommand::Resume {
            hold_queue: false,
            id: None,
            all: true,
            dry_run: true,
        } => {
            let mut candidates = list_agents(&mut client, AgentListParams::default()).await?;
            candidates.retain(|a| matches!(a.state, AgentState::Stopped | AgentState::Failed));
            if json {
                let mut rows = Vec::new();
                for agent in &candidates {
                    rows.push(preview(&mut client, agent).await?);
                }
                write_line!("{}", serde_json::json!({"candidates":rows,"dry_run":true}))?;
            } else {
                write_line!("Review candidates only. Resume can send queued input.")?;
                for a in candidates {
                    let row = preview(&mut client, &a).await?;
                    write_line!(
                        "last={} queued={} held={} changed_files={} permissions={}",
                        row["last"]["status"],
                        row["queued"],
                        row["held"],
                        row["changed_files"]
                            .as_u64()
                            .map_or_else(|| "unknown".to_owned(), |n| n.to_string()),
                        row["permissions"]
                    )?;
                    write_line!(
                        "{}  {}  {}  {}{}",
                        a.id,
                        a.workspace_id,
                        output::state_name(a.state),
                        if a.provider_session_id.is_some() {
                            "session recorded"
                        } else {
                            "no session"
                        },
                        if a.auto_approve { "  auto-approve" } else { "" }
                    )?;
                }
            }
        }
        AgentCommand::Resume {
            id: Some(id),
            all: false,
            dry_run: false,
            hold_queue,
        } => {
            let agent: Agent = client
                .call(
                    AGENT_RESUME,
                    &serde_json::json!({"id":id,"hold_queue":hold_queue}),
                )
                .await?;
            print_agent(&agent, json)?;
        }
        AgentCommand::Resume { .. } => return Err("use resume ID or resume --all --dry-run".into()),
        AgentCommand::Purge {
            ids,
            archived_before,
            dry_run,
        } => {
            let archived_before = archived_before
                .map(|age| {
                    rfc3339_before(age).ok_or("archive cutoff is outside the RFC 3339 date range")
                })
                .transpose()?;
            let result: AgentPurgeResult = client
                .call(
                    AGENT_PURGE,
                    &AgentPurgeParams {
                        ids,
                        archived_before,
                        dry_run,
                    },
                )
                .await?;
            if json {
                write_line!(
                    "{}",
                    output::escape_json_line(&serde_json::to_string(&result)?)
                )?;
            } else {
                let more_purged = result
                    .purged_total
                    .saturating_sub(result.purged.len() as u64);
                let more_skipped = result
                    .skipped_total
                    .saturating_sub(result.skipped.len() as u64);
                // A preview must not read as if it deleted anything.
                let (verb, outcome, suffix) = if dry_run {
                    ("would purge", "would be purged", " (dry run)")
                } else {
                    ("purged", "purged", "")
                };
                for id in result.purged {
                    write_line!("{verb} {id}")?;
                }
                for skipped in result.skipped {
                    write_line!("skipped {} ({})", skipped.id, skipped.reason)?;
                }
                if more_purged > 0 {
                    write_line!("... and {more_purged} more {outcome}")?;
                }
                if more_skipped > 0 {
                    write_line!("... and {more_skipped} more skipped")?;
                }
                write_line!(
                    "{} {outcome}, {} skipped{suffix}",
                    result.purged_total,
                    result.skipped_total
                )?;
            }
        }
        AgentCommand::Logs {
            id,
            since,
            tail,
            follow,
        } => {
            let mut output = FollowOutput {
                json,
                suggested: false,
            };
            let since = match tail {
                Some(n) => print_tail(&mut client, &id, n, follow, &mut output).await?,
                None => since,
            };
            if follow {
                drop(client);
                follow_events(&id, since, output, |_| None::<()>).await?;
            } else if tail.is_none() {
                print_history(&mut client, &id, since, json).await?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn default_title(prompt: &str) -> String {
    prompt
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(DEFAULT_TITLE_CHARS)
        .collect()
}

pub(super) fn warn_auto_approve(agent: &Agent) {
    if agent.auto_approve {
        eprintln!(
            "warning: agent {} runs in auto-approve mode {}: the provider acts \
             without asking for permission",
            agent.id,
            output::escape_line(agent.mode.as_deref().unwrap_or("-"))
        );
    }
}

fn print_agent(agent: &Agent, json: bool) -> CliResult<()> {
    if json {
        write_line!("{}", serde_json::to_string(agent)?)?;
    } else {
        write_line!("{}", output::agent_line(agent))?;
    }
    Ok(())
}

/// `{}`-result commands: the JSON result or a fixed word.
pub fn print_done(json: bool, result: &Value, word: &str) -> CliResult<()> {
    if json {
        write_line!("{result}")
    } else {
        write_line!("{word}")
    }
}

fn print_event(event: &AgentEvent, json: bool) -> CliResult<()> {
    if json {
        write_line!("{}", serde_json::to_string(event)?)?;
    } else {
        write_line!("{}", output::event_line(event))?;
    }
    Ok(())
}

/// Print every stored event after `since`, page by page.
async fn print_history(client: &mut Client, id: &AgentId, since: u64, json: bool) -> CliResult<()> {
    let mut cursor = since;
    loop {
        let params = AgentEventsParams {
            agent_id: id.clone(),
            since_seq: cursor,
            limit: MAX_EVENTS_LIMIT,
            tail: None,
        };
        let result: Value = client.call(AGENT_EVENTS, &params).await?;
        let events: Vec<AgentEvent> = serde_json::from_value(result["events"].clone())?;
        // Pages are also cut by size: only an empty page ends the history.
        if events.is_empty() {
            return Ok(());
        }
        for event in &events {
            print_event(event, json)?;
            cursor = event.seq;
        }
    }
}

async fn latest_seq(client: &mut Client, id: &AgentId) -> CliResult<u64> {
    let params = AgentEventsParams {
        agent_id: id.clone(),
        since_seq: 0,
        limit: 1,
        tail: Some(1),
    };
    let mut result: Value = client.call(AGENT_EVENTS, &params).await?;
    let events: Vec<AgentEvent> = serde_json::from_value(result["events"].take())?;
    Ok(events.last().map_or(0, |e| e.seq))
}

/// Print one tail page and return its newest sequence for `--follow`.
async fn print_tail(
    client: &mut Client,
    id: &AgentId,
    n: u32,
    follow: bool,
    output: &mut FollowOutput,
) -> CliResult<u64> {
    let params = AgentEventsParams {
        agent_id: id.clone(),
        since_seq: 0,
        limit: MAX_EVENTS_LIMIT,
        // A zero tail still needs the newest sequence to start following.
        tail: Some(if follow { n.max(1) } else { n }),
    };
    let result: Value = client.call(AGENT_EVENTS, &params).await?;
    let events: Vec<AgentEvent> = serde_json::from_value(result["events"].clone())?;
    if n > 0 {
        for event in &events {
            if follow {
                output.print(event)?;
            } else {
                print_event(event, output.json)?;
            }
        }
    }
    Ok(events.last().map_or(0, |event| event.seq))
}

/// States that end `run --follow`.
fn settled(state: AgentState) -> bool {
    matches!(
        state,
        AgentState::Idle | AgentState::Stopped | AgentState::Failed | AgentState::Archived
    )
}

/// Stream the agent's events from the beginning until it settles; the exit
/// status is 0 when it settled idle.
pub(super) async fn follow_until_settled(id: &AgentId, json: bool) -> CliResult<ExitCode> {
    follow_settlement(id, json, 0, 0).await
}

async fn follow_settlement(
    id: &AgentId,
    json: bool,
    since: u64,
    watermark: u64,
) -> CliResult<ExitCode> {
    let state = follow_events(
        id,
        since,
        FollowOutput {
            json,
            suggested: false,
        },
        |event| match event.kind {
            EventKind::StateChanged { state } if event.seq >= watermark && settled(state) => {
                Some(state)
            }
            _ => None,
        },
    )
    .await?;
    Ok(match state {
        Some(AgentState::Idle) => ExitCode::SUCCESS,
        Some(_) => ExitCode::FAILURE,
        None => {
            eprintln!("error: the daemon closed the connection before agent {id} settled");
            ExitCode::FAILURE
        }
    })
}

struct FollowOutput {
    json: bool,
    suggested: bool,
}

impl FollowOutput {
    fn print(&mut self, event: &AgentEvent) -> CliResult<()> {
        print_event(event, self.json)?;
        if !self.json
            && !self.suggested
            && let EventKind::RateLimited { detail } = &event.kind
        {
            let provider = match detail["provider"].as_str() {
                Some("claude") => ProviderKind::Claude,
                Some("codex") => ProviderKind::Codex,
                _ => return Ok(()),
            };
            let reason = output::escape_line(detail["reason"].as_str().unwrap_or("unknown"));
            write_line!(
                "rate limited by {} ({reason}) — hand off with: dgc handoff {} --to {}",
                output::provider_name(provider),
                event.agent_id,
                output::provider_name(provider.other()),
            )?;
            self.suggested = true;
        }
        Ok(())
    }
}

/// Print events after `since` (backfilled by the daemon), then live ones,
/// until `stop` returns a value or the daemon closes the connection. After a
/// `lagged` notice the stream is re-subscribed from the last printed seq.
async fn follow_events<T>(
    id: &AgentId,
    since: u64,
    mut output: FollowOutput,
    stop: impl Fn(&AgentEvent) -> Option<T>,
) -> CliResult<Option<T>> {
    let mut last = since;
    loop {
        let client = connect().await?;
        let params = SubscribeParams {
            agent_id: Some(id.clone()),
            since_seq: Some(last),
        };
        let mut notifications = client.subscribe(params).await?;
        let mut lagged = false;
        while let Some(notification) = notifications.recv().await {
            match notification.method.as_str() {
                NOTIFY_EVENT => {
                    let event: AgentEvent = serde_json::from_value(notification.params)?;
                    if event.agent_id != *id || event.seq <= last {
                        continue;
                    }
                    last = event.seq;
                    output.print(&event)?;
                    if let Some(done) = stop(&event) {
                        return Ok(Some(done));
                    }
                }
                NOTIFY_LAGGED => {
                    let notice: LaggedParams = serde_json::from_value(notification.params)?;
                    if notice.agent_id.as_ref().is_none_or(|agent| agent == id) {
                        lagged = true;
                        break;
                    }
                }
                NOTIFY_SUBSCRIPTION_ENDED => {
                    let ended: SubscriptionEndedParams =
                        serde_json::from_value(notification.params)?;
                    if ended.agent_id == *id {
                        return Err(format!("agent {id} was purged").into());
                    }
                }
                _ => {}
            }
        }
        if !lagged {
            // The daemon closed the connection (it is shutting down).
            return Ok(None);
        }
    }
}
