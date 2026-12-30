//! `dgc`: command-line client for the dgc orchestrator daemon.

mod attention;
mod commands;
mod endpoint;
mod mcp;
mod output;
mod tui;
mod workflow_input;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "dgc", version, about = "dgc orchestrator client")]
struct Cli {
    /// Use only this private SSH-forwarded Unix socket. Never start a daemon.
    #[arg(long)]
    remote_socket: Option<std::path::PathBuf>,
    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// Without a subcommand the TUI opens.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new dgc.json at a Git root without executing or trusting it.
    Init {
        #[arg(long)]
        check: String,
    },
    /// Search project tasks, track goals, and manage retained history.
    Ops {
        #[command(subcommand)]
        command: commands::ops::Command,
    },
    /// Inspect, stage, commit and explicitly publish a task branch.
    Publish {
        #[command(subcommand)]
        command: commands::delivery::publish::Command,
    },
    /// Propose, inspect and approve a development plan.
    Plan {
        #[command(subcommand)]
        command: commands::workflow::plan::Command,
    },
    /// Start one development task in a managed worktree.
    Dev(commands::dev::Dev),
    /// Inspect and continue a development task.
    Task {
        #[command(subcommand)]
        command: commands::dev::Task,
    },
    /// Observe GitHub PRs, checks and post-merge builds.
    Delivery {
        #[command(subcommand)]
        command: commands::delivery::Command,
    },
    /// Run a named workflow from an explicit TOML file.
    Workflow {
        #[command(subcommand)]
        command: commands::workflow::Command,
    },
    /// Launch a child in another managed worktree in the same project.
    Child(commands::agent::Child),
    /// Show recorded changes by turn.
    Turns(commands::review::Turns),
    /// Summarize recorded usage.
    Usage(commands::health::Usage),
    /// Inspect storage and cleanup candidates.
    Storage(commands::health::Storage),
    /// Diagnose daemon, storage and recovery issues.
    Doctor(commands::health::Doctor),
    /// Open the terminal UI (the default without a subcommand).
    Tui,
    /// List requests, failed work and blocked run slots.
    Attention(commands::monitor::Attention),
    /// Summarize agents, pending permissions and run capacity.
    Status {
        /// Include sizes of retained local records and logs.
        #[arg(long)]
        storage: bool,
    },
    /// Wait for explicit results from one or more agents.
    Wait(commands::monitor::Wait),
    /// Manage the background daemon.
    Daemon {
        #[command(subcommand)]
        command: commands::daemon::DaemonCommand,
    },
    /// Register and remove projects.
    Project {
        #[command(subcommand)]
        command: commands::project::ProjectCommand,
    },
    /// Create, list and archive workspaces.
    Workspace {
        #[command(subcommand)]
        command: commands::workspace::WorkspaceCommand,
    },
    #[command(flatten)]
    Agent(commands::agent::AgentCommand),
    /// Continue an agent’s work with another provider.
    Handoff(commands::handoff::HandoffCommand),
    /// List named launch profiles.
    Profile {
        #[command(subcommand)]
        command: commands::profile::ProfileCommand,
    },
    /// Compare committed, staged, unstaged and untracked work.
    Diff(commands::review::DiffArgs),
    /// Verify or send feedback on the reviewed snapshot.
    Review {
        #[command(subcommand)]
        command: commands::review::Action,
    },
    /// Inspect execution limits, queued tasks and uncertain shutdowns.
    Capacity {
        #[arg(long)]
        project: Option<dgc_protocol::ids::ProjectId>,
    },
    /// Start and inspect independent tasks in separate worktrees.
    Runs {
        #[command(subcommand)]
        command: commands::runs::Command,
    },
    /// Schedule new agents to run on a cron expression.
    Schedule {
        #[command(subcommand)]
        command: commands::schedule::ScheduleCommand,
    },
    /// Send periodic prompts to existing agents.
    Heartbeat {
        #[command(subcommand)]
        command: commands::schedule::HeartbeatCommand,
    },
    /// List, trust and run workspace scripts.
    Script {
        #[command(subcommand)]
        command: commands::script::ScriptCommand,
    },
    /// Serve the MCP tools attached to an agent.
    #[command(hide = true)]
    Mcp {
        #[arg(long)]
        agent: dgc_protocol::ids::AgentId,
    },
    /// List and answer agents' permission requests.
    Permit {
        #[command(subcommand)]
        command: commands::permit::PermitCommand,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(socket) = cli.remote_socket {
        if matches!(
            &cli.command,
            Some(
                Command::Init { .. }
                    | Command::Daemon { .. }
                    | Command::Mcp { .. }
                    | Command::Doctor(_)
                    | Command::Storage(_)
                    | Command::Status { storage: true }
                    | Command::Plan { .. }
                    | Command::Publish { .. }
                    | Command::Ops { .. }
                    | Command::Dev(_)
                    | Command::Task { .. }
                    | Command::Project { .. }
                    | Command::Delivery { .. }
                    | Command::Workflow { .. }
            )
        ) {
            eprintln!("error: this command requires a local connection");
            return ExitCode::FAILURE;
        }
        if let Err(e) = endpoint::use_forward(socket) {
            eprintln!("error: {}", output::escape_line(&e.to_string()));
            return ExitCode::FAILURE;
        }
    }
    let result = match cli.command {
        Some(Command::Init { check }) => commands::dev::init(&check, cli.json),
        Some(Command::Plan { command }) => commands::workflow::plan::run(command, cli.json).await,
        Some(Command::Publish { command }) => {
            commands::delivery::publish::run(command, cli.json).await
        }
        Some(Command::Ops { command }) => commands::ops::run(command, cli.json).await,
        Some(Command::Dev(args)) => commands::dev::start(args, None, cli.json).await,
        Some(Command::Task { command }) => commands::dev::task(command, cli.json).await,
        None | Some(Command::Tui) => run_tui(cli.json).await,
        Some(Command::Status { storage }) => {
            commands::monitor::overview(false, storage, cli.json).await
        }
        Some(Command::Attention(args)) => commands::monitor::attention(args, cli.json).await,
        Some(Command::Wait(args)) => commands::monitor::wait(args, cli.json).await,
        Some(Command::Daemon { command }) => commands::daemon::run(command, cli.json).await,
        Some(Command::Project { command }) => commands::project::run(command, cli.json).await,
        Some(Command::Workspace { command }) => commands::workspace::run(command, cli.json).await,
        Some(Command::Handoff(command)) => commands::handoff::run(command, cli.json).await,
        Some(Command::Agent(command)) => commands::agent::run(command, cli.json).await,
        Some(Command::Profile { command }) => commands::profile::run(command, cli.json).await,
        Some(Command::Diff(args)) => commands::review::diff(args, cli.json).await,
        Some(Command::Doctor(args)) => commands::health::doctor(args, cli.json).await,
        Some(Command::Storage(args)) => commands::health::storage(args, cli.json).await,
        Some(Command::Usage(args)) => commands::health::usage(args, cli.json).await,
        Some(Command::Turns(args)) => commands::review::turns(args, cli.json).await,
        Some(Command::Child(args)) => commands::agent::child(args, cli.json).await,
        Some(Command::Delivery { command }) => commands::delivery::run(command, cli.json).await,
        Some(Command::Workflow { command }) => commands::workflow::run(command, cli.json).await,
        Some(Command::Review { command }) => commands::review::action(command, cli.json).await,
        Some(Command::Capacity { project }) => {
            commands::runs::capacity(project, cli.json, false).await
        }
        Some(Command::Runs { command }) => commands::runs::run(command, cli.json).await,
        Some(Command::Schedule { command }) => commands::schedule::run(command, cli.json).await,
        Some(Command::Heartbeat { command }) => {
            commands::schedule::heartbeat(command, cli.json).await
        }
        Some(Command::Script { command }) => commands::script::run(command, cli.json).await,
        Some(Command::Mcp { agent }) => mcp::run(agent).await,
        Some(Command::Permit { command }) => commands::permit::run(command, cli.json).await,
    };
    match result {
        Ok(code) => code,
        Err(err) if commands::stdout::is_closed(err.as_ref()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {}", output::escape_text(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// `dgc tui`: the terminal is restored before an error is printed.
async fn run_tui(json: bool) -> commands::CliResult<ExitCode> {
    if json {
        return Err("the TUI has no JSON mode".into());
    }
    let paths = commands::resolve_paths()?;
    let exe = std::env::current_exe()?;
    tui::run(paths, exe).await?;
    Ok(ExitCode::SUCCESS)
}
