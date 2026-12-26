//! `dgc daemon {run|start|stop|status}`.

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Subcommand;
use dgc_client::{Client, ClientError};
use dgc_daemon::config::DaemonConfig;
use dgc_daemon::lock::{InstanceLock, LockError, terminate_running_daemon};
use dgc_daemon::paths::DaemonPaths;
use dgc_daemon::run_daemon_process;
use dgc_protocol::methods::{DAEMON_SHUTDOWN, DAEMON_STATUS, DaemonStatus};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing_subscriber::filter::LevelFilter;

use super::stdout::write_line;
use super::{CliResult, connect_or_spawn, resolve_paths};
use crate::output;

/// How long `stop` waits for the daemon to release the socket and the lock:
/// the daemon's whole bounded shutdown.
const STOP_WAIT: Duration = dgc_daemon::server::SHUTDOWN_BOUND;
const STOP_POLL: Duration = Duration::from_millis(25);

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Run the daemon in the foreground, or start it in the background.
    Run {
        /// Start the daemon in a new session, logging to <state>/daemon.log,
        /// and return once it answers.
        #[arg(long)]
        detach: bool,
    },
    /// Start the daemon in the background unless it is already running.
    Start,
    /// Ask the daemon to shut down.
    Stop {
        /// Wait for work and permissions to settle, up to this duration.
        #[arg(long,value_parser=super::monitor::duration)]
        drain: Option<Duration>,
    },
    /// Show daemon status, starting the daemon if needed.
    Status,
}

pub async fn run(command: DaemonCommand, json: bool) -> CliResult<ExitCode> {
    let paths = resolve_paths()?;
    match command {
        DaemonCommand::Run { detach: false } => run_foreground(&paths).await,
        DaemonCommand::Run { detach: true } => {
            connect_or_spawn(&paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        DaemonCommand::Start => start(&paths).await,
        DaemonCommand::Stop { drain } => stop(&paths, drain).await,
        DaemonCommand::Status => status(&paths, json).await,
    }
}

fn log_level() -> LevelFilter {
    match std::env::var("DGC_LOG").as_deref() {
        Ok("error") => LevelFilter::ERROR,
        Ok("warn") => LevelFilter::WARN,
        Ok("debug") => LevelFilter::DEBUG,
        Ok("trace") => LevelFilter::TRACE,
        _ => LevelFilter::INFO,
    }
}

fn init_logging() {
    tracing_subscriber::fmt()
        .with_max_level(log_level())
        .with_writer(std::io::stderr)
        .init();
    // Detached daemons write stderr to daemon.log. The default panic hook
    // would print the payload even when Tokio catches an actor's panic.
    std::panic::set_hook(Box::new(|info| {
        let mut stderr = io::stderr().lock();
        let _ = match info.location() {
            Some(location) => writeln!(stderr, "daemon panicked at {location}"),
            None => writeln!(stderr, "daemon panicked"),
        };
    }));
}

async fn run_foreground(paths: &DaemonPaths) -> CliResult<ExitCode> {
    dgc_client::check_daemon_start_allowed()?;
    init_logging();
    let config = DaemonConfig::load(&paths.config_file)?;
    let (shutdown, _keepalive) = watch::channel(false);

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    // Closing the terminal of a foreground daemon also runs the cleanup,
    // unless SIGHUP was ignored by the parent (`nohup dgc daemon run`).
    let mut sighup = if dgc_daemon::sighup_ignored() {
        None
    } else {
        Some(signal(SignalKind::hangup())?)
    };
    let trigger = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
            _ = async {
                match sighup.as_mut() {
                    Some(sighup) => sighup.recv().await,
                    None => std::future::pending().await,
                }
            } => {}
        }
        trigger.send_replace(true);
    });

    // run_daemon logs through tracing; a failure is also printed by `main`.
    run_daemon_process(paths.clone(), config, shutdown).await?;
    Ok(ExitCode::SUCCESS)
}

async fn start(paths: &DaemonPaths) -> CliResult<ExitCode> {
    match Client::connect(paths).await {
        Ok(client) => {
            write_line!("already running (pid {})", client.daemon_pid())?;
            return Ok(ExitCode::SUCCESS);
        }
        Err(err) if err.is_not_running() => {}
        Err(err) => return Err(err.into()),
    }
    let client = connect_or_spawn(paths).await?;
    write_line!("started (pid {})", client.daemon_pid())?;
    Ok(ExitCode::SUCCESS)
}

async fn status(paths: &DaemonPaths, json: bool) -> CliResult<ExitCode> {
    let mut client = connect_or_spawn(paths).await?;
    let status: DaemonStatus = client.call(DAEMON_STATUS, &serde_json::json!({})).await?;
    if json {
        write_line!("{}", output::daemon_status_json(&status)?)?;
    } else {
        write_line!("{}", output::daemon_status_text(&status))?;
    }
    Ok(ExitCode::SUCCESS)
}

async fn stop(paths: &DaemonPaths, drain: Option<Duration>) -> CliResult<ExitCode> {
    match Client::connect(paths).await {
        Ok(mut client) => {
            if let Some(limit) = drain {
                let started = Instant::now();
                let mut previous = serde_json::Value::Null;
                loop {
                    let state: serde_json::Value = tokio::time::timeout(
                        limit.saturating_sub(started.elapsed()),
                        client.call(dgc_protocol::methods::DAEMON_DRAIN, &serde_json::json!({})),
                    )
                    .await
                    .map_err(|_| "drain response timed out. Shutdown status unknown")??;
                    if state["ready"] == true {
                        break;
                    }
                    if state != previous {
                        eprintln!(
                            "waiting for idle  {}",
                            output::escape_line(&state.to_string())
                        );
                        previous = state;
                    }
                    let left = limit.saturating_sub(started.elapsed());
                    tokio::time::sleep(left.min(Duration::from_millis(250))).await;
                    if started.elapsed() >= limit {
                        eprintln!("drain timed out. Daemon left running");
                        return Ok(ExitCode::from(124));
                    }
                }
            } else {
                let _: serde_json::Value =
                    client.call(DAEMON_SHUTDOWN, &serde_json::json!({})).await?;
            }
        }
        Err(ClientError::VersionMismatch { .. }) if drain.is_none() => {
            terminate_running_daemon(&paths.state_dir)?
        }
        Err(err) if err.is_not_running() => {
            write_line!("daemon is not running")?;
            return Ok(ExitCode::SUCCESS);
        }
        Err(err) => return Err(err.into()),
    }

    // The daemon removes the socket first and releases the instance lock last.
    // Waiting for both means a following autostart cannot lose the lock race
    // to the daemon that is still exiting.
    let deadline = Instant::now() + STOP_WAIT;
    while !(socket_gone(&paths.socket) && lock_free(&paths.state_dir)) {
        if Instant::now() >= deadline {
            return Err(format!(
                "daemon did not stop within {:.1} s",
                STOP_WAIT.as_secs_f64()
            )
            .into());
        }
        tokio::time::sleep(STOP_POLL).await;
    }
    write_line!("daemon stopped")?;
    Ok(ExitCode::SUCCESS)
}

fn socket_gone(socket: &Path) -> bool {
    std::fs::symlink_metadata(socket).is_err()
}

/// True when no daemon holds the instance lock. Taking the lock is only a
/// probe; it is released again immediately.
fn lock_free(state_dir: &Path) -> bool {
    match InstanceLock::acquire(state_dir) {
        Ok(_probe) => true,
        Err(LockError::AlreadyRunning) => false,
        // No state directory or unreadable lock file: nothing is holding it.
        Err(LockError::Io(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    #[track_caller]
    fn panic_probe(payload: &str) {
        println!("panic location: {}", std::panic::Location::caller());
        panic!("{payload}");
    }

    #[test]
    fn daemon_panic_does_not_print_payload() {
        const PROBE: &str = "DGC_TEST_DAEMON_PANIC_HOOK";
        const PAYLOAD: &str = "synthetic-private-panic-payload";
        if std::env::var_os(PROBE).is_some() {
            super::init_logging();
            assert!(std::panic::catch_unwind(|| panic_probe(PAYLOAD)).is_err());
            return;
        }

        // The hook and tracing subscriber are process-global.
        let dir = tempfile::tempdir().expect("tempdir");
        let (_, module) = module_path!().split_once("::").expect("test module path");
        let test = format!("{module}::daemon_panic_does_not_print_payload");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &test, "--nocapture"])
            .env(PROBE, "1")
            .env("DGC_STATE_ROOT", dir.path())
            .output()
            .expect("run panic probe");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains(PAYLOAD), "{stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let location = stdout
            .lines()
            .find_map(|line| line.strip_prefix("panic location: "))
            .expect("probe prints the call site");
        assert_eq!(stderr.trim(), format!("daemon panicked at {location}"));
    }
}
