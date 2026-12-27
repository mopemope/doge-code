//! dgc orchestrator daemon: supervises Claude Code and Codex agents over a
//! private Unix socket. Implemented in milestone M1.

pub mod agent;
pub mod answer;
#[cfg(target_os = "linux")]
mod cgroup;
pub mod config;
pub mod events_log;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod generation;
pub mod handlers;
mod handoff;
pub mod lock;
pub mod paths;
mod peer;
pub mod process;
pub mod provider;
pub mod schedule;
pub mod script;
pub mod server;
mod spawn_registry;
pub mod store;
pub mod subscription;
pub mod time;
pub mod workspace;

pub use server::{ConnCtx, DaemonDispatcher, DaemonError, run_daemon};

/// Run in the dedicated daemon process, which can adopt and reap Linux
/// orphans without affecting callers embedding the server in another process.
pub async fn run_daemon_process(
    paths: paths::DaemonPaths,
    config: config::DaemonConfig,
    shutdown: tokio::sync::watch::Sender<bool>,
) -> Result<(), DaemonError> {
    #[cfg(target_os = "linux")]
    {
        spawn_registry::linux::enable_subreaper()?;
        let mut reaper = tokio::task::JoinSet::new();
        reaper.spawn(spawn_registry::linux::reap_orphans());
        server::run_daemon_with_cleanup(paths, config, shutdown, true, async {
            reaper.shutdown().await;
            spawn_registry::linux::stop_orphans().await
        })
        .await
    }
    #[cfg(target_os = "macos")]
    {
        server::run_daemon_with_cleanup(paths, config, shutdown, true, std::future::ready(Ok(())))
            .await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        run_daemon(paths, config, shutdown).await
    }
}

/// Whether SIGHUP is currently ignored (an inherited `SIG_IGN`, as under
/// `nohup`). The foreground daemon then keeps ignoring it.
pub fn sighup_ignored() -> bool {
    // SAFETY: a zeroed sigaction is a valid out-parameter; a null new action
    // only queries the current disposition.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

/// Longest piece of untrusted input echoed back in an error message, in chars.
const ECHO_LIMIT: usize = 64;

fn clip_error_detail(text: &str) -> String {
    text.chars().take(ECHO_LIMIT).collect()
}
