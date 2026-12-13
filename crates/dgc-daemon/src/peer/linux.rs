use std::fs::{self, File};
use std::io::{self, Read};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use tokio::net::UnixStream;

use super::{ConnectionContext, Pid, ProcessInfo, classify};
use crate::cgroup::membership_path;
use crate::spawn_registry::{cgroup_policy, provider_for};

pub(crate) struct Peer {
    pid: Option<Pid>,
    proof: PeerProof,
}

enum PeerProof {
    PidFd(OwnedFd),
    AcceptTime(u64),
    Unavailable,
}

impl Peer {
    pub(crate) fn capture(stream: &UnixStream, pid: Option<Pid>) -> Self {
        let proof = match peer_pidfd(stream) {
            Ok(fd) => PeerProof::PidFd(fd),
            Err(err) if err.raw_os_error() == Some(libc::ENOPROTOOPT) => {
                // Capture the cutoff here, before classification is deferred
                // to the blocking pool. Procfs only provides tick precision.
                accept_ticks().map_or(PeerProof::Unavailable, PeerProof::AcceptTime)
            }
            Err(_) => PeerProof::Unavailable,
        };
        Self { pid, proof }
    }

    pub(crate) async fn context(self) -> ConnectionContext {
        let daemon = std::process::id() as Pid;
        if self.pid == Some(daemon) {
            return ConnectionContext::User;
        }
        tokio::task::spawn_blocking(move || {
            let proc_pid = fs::read_link("/proc/self")
                .ok()
                .and_then(|path| path.to_str()?.parse().ok());
            self.context_in_proc_namespace(daemon, proc_pid)
        })
        .await
        .unwrap_or(ConnectionContext::Restricted)
    }

    fn context_in_proc_namespace(self, daemon: Pid, proc_pid: Option<Pid>) -> ConnectionContext {
        // Procfs and the socket credentials must express PIDs in the same namespace.
        if proc_pid != Some(daemon) {
            return ConnectionContext::Restricted;
        }
        // Collect membership before the ancestry walk's final identity check.
        let membership = self
            .pid
            .and_then(|pid| fs::read_to_string(format!("/proc/{pid}/cgroup")).ok());
        let (confined, active) = cgroup_policy(membership.as_deref().and_then(membership_path));
        let context = match self.proof {
            PeerProof::PidFd(fd) => {
                classify(self.pid, daemon, None, process_info, provider_for, || {
                    pidfd_alive(&fd)
                })
            }
            // The procfs snapshots must both identify a live peer.
            PeerProof::AcceptTime(cutoff) => classify(
                self.pid,
                daemon,
                Some(cutoff),
                process_info,
                provider_for,
                || true,
            ),
            PeerProof::Unavailable => ConnectionContext::Restricted,
        };
        apply_cgroup_policy(context, confined, active)
    }
}

fn apply_cgroup_policy(
    context: ConnectionContext,
    confined: Option<bool>,
    active: bool,
) -> ConnectionContext {
    if (active && confined.is_none())
        || (confined == Some(true) && context == ConnectionContext::User)
    {
        ConnectionContext::Restricted
    } else {
        context
    }
}

#[cfg(test)]
#[test]
fn cgroup_membership_unavailable_is_restricted() {
    assert_eq!(
        apply_cgroup_policy(ConnectionContext::User, None, true),
        ConnectionContext::Restricted
    );
    assert_eq!(
        apply_cgroup_policy(ConnectionContext::User, None, false),
        ConnectionContext::User
    );
}

fn peer_pidfd(stream: &UnixStream) -> io::Result<OwnedFd> {
    let mut fd: libc::c_int = -1;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: fd and len are writable and match the socket option's ABI.
    let ret = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &raw mut len,
        )
    };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }
    if fd < 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: on success the kernel returned a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn pidfd_alive(fd: &OwnedFd) -> bool {
    // SAFETY: signal 0 checks identity/liveness without delivering a signal.
    let checked = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            0 as libc::c_int,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    let mut pollfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialized pollfd, nonblocking. A zombie is readable.
    checked == 0 && unsafe { libc::poll(&raw mut pollfd, 1, 0) } == 0
}

/// Accept time in /proc/<pid>/stat start-time units (ticks since boot).
fn accept_ticks() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes a timespec, and sysconf takes a constant.
    let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    if hz == 0 || unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut time) } != 0 {
        return None;
    }
    let seconds = u64::try_from(time.tv_sec).ok()?;
    let nanos = u64::try_from(time.tv_nsec).ok()?;
    seconds
        .checked_mul(hz)?
        .checked_add(nanos.checked_mul(hz)? / 1_000_000_000)
}

pub(crate) fn process_info(pid: Pid) -> io::Result<ProcessInfo> {
    parse_stat(&fs::read(format!("/proc/{pid}/stat"))?)
}

/// Read the original owned child's identity even if the numeric PID is reused.
pub(crate) fn registered_info(directory: &File) -> io::Result<ProcessInfo> {
    // SAFETY: directory is open and the filename is a terminated C string.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c"stat".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful open transferred ownership of this descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    parse_stat(&bytes)
}

fn parse_stat(bytes: &[u8]) -> io::Result<ProcessInfo> {
    let parse = || {
        // comm may contain spaces, parentheses and non-UTF-8 bytes.
        let end = bytes.iter().rposition(|&b| b == b')')?;
        let mut fields = std::str::from_utf8(bytes.get(end + 1..)?)
            .ok()?
            .split_ascii_whitespace();
        let exited = matches!(fields.next()?, "Z" | "X" | "x");
        let parent = fields.next()?.parse().ok()?;
        let started = fields.nth(17)?.parse().ok()?;
        Some(ProcessInfo {
            parent,
            started,
            exited,
        })
    };
    parse().ok_or(io::ErrorKind::InvalidData.into())
}

#[cfg(test)]
#[test]
fn socket_auth_proc_stat_uses_last_parenthesis_and_start_ticks() {
    let bytes = b"22 (some ) \xff) S 21 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 123 24";
    assert_eq!(
        parse_stat(bytes).expect("valid stat"),
        ProcessInfo {
            parent: 21,
            started: 123,
            exited: false
        }
    );
}

#[cfg(test)]
#[tokio::test]
async fn socket_auth_accept_clock_matches_live_proc_start_ticks() {
    use std::process::Stdio;

    use dgc_protocol::ids::AgentId;

    use crate::spawn_registry::Command;

    let daemon = std::process::id() as Pid;
    let own_start = process_info(daemon).expect("test process").started;
    assert!(own_start <= accept_ticks().expect("accept ticks"));

    let agent = AgentId::generate();
    let mut child = Command::new("/bin/cat")
        .configure(|command| {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true);
        })
        .spawn(Some(agent.clone()))
        .expect("start managed child");
    let accepted = accept_ticks().expect("accept ticks after spawn");
    let pid = child.id().expect("managed PID") as Pid;
    let child_start = process_info(pid).expect("live child").started;
    let fallback = || Peer {
        pid: Some(pid),
        proof: PeerProof::AcceptTime(accepted),
    };
    let unavailable = Peer {
        pid: Some(pid),
        proof: PeerProof::Unavailable,
    };
    let actual = fallback().context().await;
    let restricted = unavailable.context().await;
    let wrong_namespace = fallback().context_in_proc_namespace(daemon, Some(0));

    drop(child.take_stdin());
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
        .await
        .expect("managed child exit deadline")
        .expect("reap managed child");
    assert!(status.success());
    assert!(child_start <= accepted);
    assert_eq!(actual, ConnectionContext::Agent(agent));
    assert_eq!(restricted, ConnectionContext::Restricted);
    assert_eq!(wrong_namespace, ConnectionContext::Restricted);
}
