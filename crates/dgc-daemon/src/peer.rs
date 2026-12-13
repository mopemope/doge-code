//! Identify a socket connector before processing any request.
use dgc_protocol::ids::AgentId;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::io;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnectionContext {
    User,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", test)),
        allow(dead_code)
    )]
    Agent(AgentId),
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", test)),
        allow(dead_code)
    )]
    Restricted,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) type Pid = libc::pid_t;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcessInfo {
    pub parent: Pid,
    pub started: u64,
    pub exited: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
const MAX_HOPS: usize = 64;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const ATTEMPTS: usize = 3;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn classify(
    peer: Option<Pid>,
    daemon: Pid,
    latest_start: Option<u64>,
    read: impl Fn(Pid) -> io::Result<ProcessInfo>,
    provider: impl Fn(Pid, ProcessInfo) -> Option<AgentId>,
    alive: impl Fn() -> bool,
) -> ConnectionContext {
    let Some(peer) = peer.filter(|pid| *pid > 0) else {
        return ConnectionContext::Restricted;
    };
    if peer == daemon {
        return ConnectionContext::User;
    }
    for _ in 0..ATTEMPTS {
        let Some((context, hops)) = walk(peer, daemon, latest_start, &read, &provider) else {
            continue;
        };
        // Compare identities and parent links, from the root back to the
        // connector. A reparent higher up need not change the first PPid.
        if hops
            .into_iter()
            .rev()
            .all(|(pid, info)| read(pid).is_ok_and(|current| current == info))
            && alive()
        {
            return context;
        }
    }
    ConnectionContext::Restricted
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn walk(
    peer: Pid,
    daemon: Pid,
    latest_start: Option<u64>,
    read: &impl Fn(Pid) -> io::Result<ProcessInfo>,
    provider: &impl Fn(Pid, ProcessInfo) -> Option<AgentId>,
) -> Option<(ConnectionContext, Vec<(Pid, ProcessInfo)>)> {
    let mut hops = Vec::new();
    let mut pid = peer;
    for _ in 0..MAX_HOPS {
        let info = read(pid).ok()?;
        let invalid = info.parent < 0 || info.exited || info.parent == pid;
        let newer = hops
            .last()
            .is_some_and(|&(_, child): &(Pid, ProcessInfo)| info.started > child.started);
        let beyond_cutoff = pid == peer && latest_start.is_some_and(|cutoff| info.started > cutoff);
        if invalid || newer || beyond_cutoff {
            return None;
        }
        hops.push((pid, info));
        if info.parent == daemon {
            let context =
                provider(pid, info).map_or(ConnectionContext::Restricted, ConnectionContext::Agent);
            return Some((context, hops));
        }
        if matches!(info.parent, 0 | 1) {
            return Some((ConnectionContext::User, hops));
        }
        pid = info.parent;
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub(crate) use linux::Peer;
#[cfg(target_os = "macos")]
pub(crate) use macos::{Peer, process_info};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) struct Peer;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Peer {
    pub(crate) fn capture(_: &tokio::net::UnixStream, _: Option<libc::pid_t>) -> Self {
        Self
    }

    pub(crate) async fn context(self) -> ConnectionContext {
        ConnectionContext::User
    }
}

#[cfg(test)]
mod tests;
