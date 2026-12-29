//! Commands for cron launches and heartbeat prompts.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{ArgGroup, Args, Subcommand};
use dgc_client::{Client, ClientError};
use dgc_daemon::schedule::localtime::format_local;
use dgc_protocol::ids::{AgentId, ScheduleId, WorkspaceId};
use dgc_protocol::methods::{
    AGENT_GET, AgentIdParams, SCHEDULE_CREATE, SCHEDULE_GET, SCHEDULE_LIST, SCHEDULE_NEXT,
    SCHEDULE_PAUSE, SCHEDULE_REMOVE, SCHEDULE_RESUME, SCHEDULE_RUN, SCHEDULE_UPDATE,
    ScheduleCreateParams, ScheduleIdParams, ScheduleKind, ScheduleListParams, ScheduleListResult,
    ScheduleNextParams, ScheduleNextResult, ScheduleTargetParams, ScheduleUpdateParams,
};
use dgc_protocol::model::{Agent, Schedule, ScheduleRun, ScheduleTarget};
use dgc_protocol::rpc::NOT_FOUND;
use serde_json::Value;

use super::stdout::write_line;
use super::{CliResult, agent::Provider, connect, parse_duration};
use crate::output;

#[derive(Args)]
pub struct CreateOptions {
    /// Five-field cron expression or a supported macro.
    #[arg(long, value_name = "EXPR")]
    cron: String,
    /// Name displayed in the schedule list.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// End after this many successful launches or sends.
    #[arg(long, value_name = "N")]
    max_runs: Option<u32>,
    /// End after a duration such as 30m, 6h, or 2d.
    #[arg(long, value_name = "DUR", value_parser = parse_expiry)]
    expires_in: Option<i64>,
    /// Prompt to send on each run.
    prompt: String,
}

#[derive(Args)]
#[command(group(ArgGroup::new("changes").required(true).multiple(true)
    .args(["cron", "name", "prompt", "max_runs", "expires_in"])))]
pub struct UpdateOptions {
    id: ScheduleId,
    /// New five-field cron expression or macro.
    #[arg(long, value_name = "EXPR")]
    cron: Option<String>,
    /// New display name.
    #[arg(long)]
    name: Option<String>,
    /// Prompt for subsequent runs.
    #[arg(long)]
    prompt: Option<String>,
    /// Total successful runs, including previous ones.
    #[arg(long, value_name = "N")]
    max_runs: Option<u32>,
    /// Set a new expiry relative to now.
    #[arg(long, value_name = "DUR", value_parser = parse_expiry)]
    expires_in: Option<i64>,
}

#[derive(Args)]
pub struct NextOptions {
    id: ScheduleId,
    /// Number of future times to show, from 1 to 100.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=100))]
    count: u32,
}

#[derive(Subcommand)]
pub enum ScheduleCommand {
    /// Register a schedule that starts new agents.
    #[command(group(ArgGroup::new("launch").required(true).args(["provider", "profile"])))]
    Create {
        /// Workspace where each new agent runs.
        #[arg(long, value_name = "WS")]
        workspace: WorkspaceId,
        /// Provider to launch.
        #[arg(long, value_enum, value_name = "P")]
        provider: Option<Provider>,
        /// Named launch profile from the daemon's config.
        #[arg(long, value_name = "N")]
        profile: Option<String>,
        /// Provider model name.
        #[arg(long, value_name = "M")]
        model: Option<String>,
        /// Provider permission mode.
        #[arg(long, value_name = "MODE")]
        mode: Option<String>,
        /// Archive each new agent after its scheduled run finishes successfully.
        #[arg(long)]
        archive_when_done: bool,
        #[command(flatten)]
        options: CreateOptions,
    },
    /// List schedules that start new agents.
    Ls,
    /// Show a schedule's settings and recent runs.
    Show { id: ScheduleId },
    /// Edit a schedule without changing its target or permission mode.
    Update(UpdateOptions),
    /// List recent run outcomes, oldest first.
    History { id: ScheduleId },
    /// Preview future automatic runs.
    Next(NextOptions),
    /// Pause automatic runs.
    Pause { id: ScheduleId },
    /// Resume automatic runs.
    Resume { id: ScheduleId },
    /// Trigger a run now, including while paused.
    Run { id: ScheduleId },
    /// Remove a schedule.
    Rm { id: ScheduleId },
}

#[derive(Subcommand)]
pub enum HeartbeatCommand {
    /// Register a schedule that sends a prompt to an idle agent.
    Create {
        /// Existing agent that receives the prompt.
        agent: AgentId,
        #[command(flatten)]
        options: CreateOptions,
    },
    /// List heartbeats.
    Ls,
    /// Show a heartbeat's settings and recent runs.
    Show { id: ScheduleId },
    /// Edit a heartbeat without changing its target.
    Update(UpdateOptions),
    /// List recent run outcomes, oldest first.
    History { id: ScheduleId },
    /// Preview future automatic sends.
    Next(NextOptions),
    /// Remove a heartbeat.
    Rm { id: ScheduleId },
}

pub async fn run(command: ScheduleCommand, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    match command {
        ScheduleCommand::Create {
            workspace,
            provider,
            profile,
            model,
            mode,
            archive_when_done,
            options,
        } => {
            let target = ScheduleTargetParams::NewAgent {
                workspace_id: workspace,
                provider: provider.map(Into::into),
                profile,
                model,
                mode,
            };
            create(&mut client, target, options, archive_when_done, json).await?;
        }
        ScheduleCommand::Ls => list(&mut client, ScheduleKind::NewAgent, json).await?,
        ScheduleCommand::Show { id } => show(&mut client, id, json).await?,
        ScheduleCommand::Update(options) => {
            update(&mut client, ScheduleKind::NewAgent, options, json).await?
        }
        ScheduleCommand::History { id } => history(&mut client, id, json).await?,
        ScheduleCommand::Next(options) => next(&mut client, options, json).await?,
        ScheduleCommand::Pause { id } => set_state(&mut client, SCHEDULE_PAUSE, id, json).await?,
        ScheduleCommand::Resume { id } => set_state(&mut client, SCHEDULE_RESUME, id, json).await?,
        ScheduleCommand::Run { id } => {
            let result: ScheduleRun = client.call(SCHEDULE_RUN, &ScheduleIdParams { id }).await?;
            if json {
                write_line!(
                    "{}",
                    output::escape_json_line(&serde_json::to_string(&result)?)
                )?;
            } else {
                write_line!("{}", output::schedule_run_line(&result))?;
            }
        }
        ScheduleCommand::Rm { id } => remove(&mut client, id, json).await?,
    }
    Ok(ExitCode::SUCCESS)
}

pub async fn heartbeat(command: HeartbeatCommand, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    match command {
        HeartbeatCommand::Create { agent, options } => {
            let target = ScheduleTargetParams::Agent { agent_id: agent };
            create(&mut client, target, options, false, json).await?;
        }
        HeartbeatCommand::Ls => list(&mut client, ScheduleKind::Agent, json).await?,
        HeartbeatCommand::Show { id } => show(&mut client, id, json).await?,
        HeartbeatCommand::Update(options) => {
            update(&mut client, ScheduleKind::Agent, options, json).await?
        }
        HeartbeatCommand::History { id } => history(&mut client, id, json).await?,
        HeartbeatCommand::Next(options) => next(&mut client, options, json).await?,
        HeartbeatCommand::Rm { id } => remove(&mut client, id, json).await?,
    }
    Ok(ExitCode::SUCCESS)
}

fn parse_expiry(value: &str) -> Result<i64, &'static str> {
    const OVERFLOW: &str = "expiry is too far in the future";
    let seconds = i64::try_from(parse_duration(value)?.as_secs()).map_err(|_| OVERFLOW)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch")?;
    let now = i64::try_from(now.as_secs()).map_err(|_| OVERFLOW)?;
    now.checked_add(seconds).ok_or(OVERFLOW)
}

async fn create(
    client: &mut Client,
    target: ScheduleTargetParams,
    options: CreateOptions,
    archive_when_done: bool,
    json: bool,
) -> CliResult<()> {
    let heartbeat_mode = match &target {
        ScheduleTargetParams::Agent { agent_id } => {
            agent_auto_approve_mode(client, agent_id).await?
        }
        ScheduleTargetParams::NewAgent { .. } => None,
    };
    let params = ScheduleCreateParams {
        name: options.name,
        target,
        prompt: options.prompt,
        cron: options.cron,
        max_runs: options.max_runs,
        archive_when_done,
        expires_at: options.expires_in,
    };
    let schedule: Schedule = client.call(SCHEDULE_CREATE, &params).await?;
    write_registration(&schedule, heartbeat_mode.as_deref(), json)
}

async fn update(
    client: &mut Client,
    kind: ScheduleKind,
    options: UpdateOptions,
    json: bool,
) -> CliResult<()> {
    // The target never changes in place. Finish the warning lookup before
    // mutating so a failed lookup cannot make a committed update look failed.
    let heartbeat_mode = if kind == ScheduleKind::Agent {
        let schedule: Schedule = client
            .call(
                SCHEDULE_GET,
                &ScheduleIdParams {
                    id: options.id.clone(),
                },
            )
            .await?;
        match &schedule.target {
            ScheduleTarget::Agent { agent_id } => agent_auto_approve_mode(client, agent_id).await?,
            ScheduleTarget::NewAgent { .. } => None,
        }
    } else {
        None
    };
    let params = ScheduleUpdateParams {
        id: options.id,
        kind,
        name: options.name,
        prompt: options.prompt,
        cron: options.cron,
        max_runs: options.max_runs,
        expires_at: options.expires_in,
    };
    let schedule: Schedule = client.call(SCHEDULE_UPDATE, &params).await?;
    write_registration(&schedule, heartbeat_mode.as_deref(), json)
}

fn write_registration(
    schedule: &Schedule,
    heartbeat_mode: Option<&str>,
    json: bool,
) -> CliResult<()> {
    let auto_approve_mode = match &schedule.target {
        ScheduleTarget::NewAgent {
            auto_approve: true,
            mode,
            ..
        } => Some(mode.as_deref().unwrap_or("-")),
        _ => heartbeat_mode,
    };
    if let Some(mode) = auto_approve_mode {
        eprintln!(
            "warning: schedule {} runs in auto-approve mode {}: the provider acts \
             without asking for permission",
            schedule.id,
            output::escape_line(mode)
        );
    }
    if json {
        write_line!(
            "{}",
            output::escape_json_line(&serde_json::to_string(schedule)?)
        )?;
    } else {
        write_line!("{}", schedule.id)?;
    }
    Ok(())
}

async fn history(client: &mut Client, id: ScheduleId, json: bool) -> CliResult<()> {
    let schedule: Schedule = client.call(SCHEDULE_GET, &ScheduleIdParams { id }).await?;
    if json {
        write_line!(
            "{}",
            output::escape_json_line(&serde_json::to_string(&schedule.recent_runs)?)
        )?;
    } else {
        for run in &schedule.recent_runs {
            write_line!(
                "scheduled {}  actual {}",
                format_local(run.scheduled_for),
                output::schedule_run_line(run)
            )?;
        }
    }
    Ok(())
}

async fn next(client: &mut Client, options: NextOptions, json: bool) -> CliResult<()> {
    let result: ScheduleNextResult = client
        .call(
            SCHEDULE_NEXT,
            &ScheduleNextParams {
                id: options.id,
                count: options.count,
            },
        )
        .await?;
    if json {
        write_line!("{}", serde_json::to_string(&result)?)?;
    } else {
        for time in result.times {
            write_line!("{}", format_local(time))?;
        }
    }
    Ok(())
}

async fn list(client: &mut Client, kind: ScheduleKind, json: bool) -> CliResult<()> {
    let params = ScheduleListParams { kind: Some(kind) };
    let result: ScheduleListResult = client.call(SCHEDULE_LIST, &params).await?;
    if json {
        write_line!(
            "{}",
            output::escape_json_line(&serde_json::to_string(&result)?)
        )?;
    } else {
        for entry in &result.schedules {
            let auto_approve = target_auto_approve(client, &entry.target).await?;
            let mut line = output::schedule_line(entry, auto_approve);
            if let Some(at) = entry.last_issue_at {
                line.push_str(&format!(
                    "  consecutive issues: {}  last: {}",
                    entry.consecutive_issues,
                    format_local(at)
                ));
            }
            write_line!("{line}")?;
        }
    }
    Ok(())
}

async fn show(client: &mut Client, id: ScheduleId, json: bool) -> CliResult<()> {
    let schedule: Schedule = client.call(SCHEDULE_GET, &ScheduleIdParams { id }).await?;
    if json {
        write_line!(
            "{}",
            output::escape_json_line(&serde_json::to_string(&schedule)?)
        )?;
    } else {
        let auto_approve = target_auto_approve(client, &schedule.target).await?;
        write_line!("{}", output::schedule_details(&schedule, auto_approve))?;
    }
    Ok(())
}

async fn target_auto_approve(client: &mut Client, target: &ScheduleTarget) -> CliResult<bool> {
    match target {
        ScheduleTarget::NewAgent { auto_approve, .. } => Ok(*auto_approve),
        ScheduleTarget::Agent { agent_id } => {
            Ok(agent_auto_approve_mode(client, agent_id).await?.is_some())
        }
    }
}

async fn agent_auto_approve_mode(client: &mut Client, id: &AgentId) -> CliResult<Option<String>> {
    let params = AgentIdParams { id: id.clone() };
    match client.call::<_, Agent>(AGENT_GET, &params).await {
        Ok(agent) => Ok(agent
            .auto_approve
            .then(|| agent.mode.unwrap_or_else(|| "-".into()))),
        Err(ClientError::Rpc(err)) if err.code == NOT_FOUND => Ok(None),
        Err(err) => Err(err.into()),
    }
}

async fn set_state(client: &mut Client, method: &str, id: ScheduleId, json: bool) -> CliResult<()> {
    let schedule: Schedule = client.call(method, &ScheduleIdParams { id }).await?;
    if json {
        write_line!(
            "{}",
            output::escape_json_line(&serde_json::to_string(&schedule)?)
        )?;
    } else {
        write_line!(
            "{} {}",
            output::schedule_state_name(schedule.state),
            schedule.id
        )?;
    }
    Ok(())
}

async fn remove(client: &mut Client, id: ScheduleId, json: bool) -> CliResult<()> {
    let params = ScheduleIdParams { id };
    let result: Value = client.call(SCHEDULE_REMOVE, &params).await?;
    if json {
        write_line!("{result}")?;
    } else {
        write_line!("removed {}", params.id)?;
    }
    Ok(())
}
