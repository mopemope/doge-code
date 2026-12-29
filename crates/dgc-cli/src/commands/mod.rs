//! Subcommand implementations.

pub mod agent;
pub mod daemon;
pub mod delivery;
pub mod dev;
pub mod handoff;
pub mod health;
pub mod monitor;
pub mod ops;
pub mod permit;
pub mod profile;
pub mod project;
pub mod review;
pub mod runs;
pub mod schedule;
pub mod script;
pub mod stdout;
pub mod workflow;
pub mod workspace;

use std::error::Error;
use std::time::Duration;

use dgc_client::Client;
use dgc_daemon::paths::{DaemonPaths, PathsError};

pub type CliResult<T> = Result<T, Box<dyn Error>>;

fn parse_duration(value: &str) -> Result<Duration, &'static str> {
    const INVALID: &str = "expected a positive integer followed by m, h, or d";
    let (digits, unit) = value
        .split_at_checked(value.len().saturating_sub(1))
        .ok_or(INVALID)?;
    let seconds_per_unit = match unit {
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(INVALID),
    };
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID);
    }
    let count = digits.parse::<u64>().map_err(|_| INVALID)?;
    if count == 0 {
        return Err(INVALID);
    }
    count
        .checked_mul(seconds_per_unit)
        .map(Duration::from_secs)
        .ok_or("duration is too large")
}

use crate::endpoint::{FORWARDED, remote};

/// Where the daemon lives: `DGC_STATE_ROOT` (tests and development) puts
/// everything under that directory, otherwise the XDG locations apply.
pub fn resolve_paths() -> Result<DaemonPaths, PathsError> {
    if let Some(socket) = FORWARDED.get() {
        let mut paths = DaemonPaths::under(socket);
        paths.socket = socket.clone();
        return Ok(paths);
    }
    match std::env::var_os("DGC_STATE_ROOT") {
        Some(root) if !root.is_empty() => DaemonPaths::from_state_root(std::path::Path::new(&root)),
        _ => DaemonPaths::from_env(),
    }
}

/// Connect to the daemon at `paths`, starting it if it is not running.
pub async fn connect_or_spawn(paths: &DaemonPaths) -> CliResult<Client> {
    if remote() {
        return Ok(Client::connect(paths).await?);
    }
    let exe = std::env::current_exe()?;
    Ok(Client::connect_or_spawn(paths, &exe).await?)
}

/// Connect to the daemon at the resolved paths, starting it if needed.
pub async fn connect() -> CliResult<Client> {
    connect_or_spawn(&resolve_paths()?).await
}
