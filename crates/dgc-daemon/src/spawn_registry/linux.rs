use std::collections::HashSet;
use std::fs::{self, ReadDir};
use std::io;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::peer::Pid;
use crate::peer::linux::{process_info, registered_info};

use super::{Registration, children, remove_registration};

const SCAN_BATCH: usize = 256;
const CLEANUP_BATCH: usize = 64;
const SCAN_INTERVAL: Duration = Duration::from_millis(100);
const STOP_PASSES: usize = 128;
const STOP_POLL: Duration = Duration::from_millis(10);

/// Direct children the process already had when it became the daemon, for
/// example from `job & exec dgc daemon run`. dgc did not start them, so
/// shutdown never signals them. Identified by pid and start time.
static INHERITED: OnceLock<HashSet<(Pid, u64)>> = OnceLock::new();

fn direct_children(daemon: Pid) -> io::Result<Vec<(Pid, u64)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let pid = entry
            .ok()
            .and_then(|entry| entry.file_name().to_str()?.parse::<Pid>().ok());
        if let Some(pid) = pid.filter(|&pid| pid > 0)
            && let Ok(info) = process_info(pid)
            && info.parent == daemon
        {
            found.push((pid, info.started));
        }
    }
    Ok(found)
}

fn inherited(pid: Pid, started: u64) -> bool {
    INHERITED
        .get()
        .is_some_and(|set| set.contains(&(pid, started)))
}

/// Only the designated daemon process calls this. Test hosts and other
/// library callers may have children the daemon registry does not own.
pub(crate) fn enable_subreaper() -> io::Result<()> {
    let pid = std::process::id().to_string();
    if fs::read_link("/proc/self")?.as_os_str() != pid.as_str() {
        return Err(io::Error::other("procfs and daemon PID namespaces differ"));
    }
    let daemon = std::process::id() as Pid;
    let _ = INHERITED.set(direct_children(daemon)?.into_iter().collect());
    // SAFETY: PR_SET_CHILD_SUBREAPER takes one integer flag and no pointers.
    if unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Default)]
struct Scanner {
    proc: Option<ReadDir>,
    last_registration: Option<Pid>,
}

pub(crate) async fn reap_orphans() {
    let mut scanner = Scanner::default();
    loop {
        let Ok(next) = tokio::task::spawn_blocking(move || {
            scanner.scan();
            scanner
        })
        .await
        else {
            tracing::warn!("orphan reaper stopped unexpectedly");
            return;
        };
        scanner = next;
        tokio::time::sleep(SCAN_INTERVAL).await;
    }
}

/// Called after managed sessions have stopped, while the instance lock is held.
pub(crate) async fn stop_orphans() -> io::Result<()> {
    tokio::task::spawn_blocking(stop_orphan_tree).await?
}

fn stop_orphan_tree() -> io::Result<()> {
    let daemon = std::process::id() as Pid;
    let deadline = Instant::now() + super::ORPHAN_STOP_TIMEOUT;
    let mut empty_pass = false;
    // Processes that refused SIGKILL (changed credentials). Logged once.
    let mut refused = HashSet::new();
    for _ in 0..STOP_PASSES {
        let mut found = false;
        for entry in fs::read_dir("/proc")? {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "orphan cleanup deadline",
                ));
            }
            let pid = entry
                .ok()
                .and_then(|entry| entry.file_name().to_str()?.parse::<Pid>().ok());
            if let Some(pid) = pid.filter(|&pid| pid > 0)
                && process_info(pid).is_ok_and(|info| info.parent == daemon)
            {
                found |= stop_orphan(daemon, pid, &mut refused);
            }
        }
        if !found && empty_pass {
            if !refused.is_empty() {
                tracing::warn!(
                    count = refused.len(),
                    error_kind = "permission_denied",
                    "some adopted processes could not be stopped"
                );
            }
            return Ok(());
        }
        empty_pass = !found;
        // Reparenting can expose another generation after a kill.
        std::thread::sleep(STOP_POLL);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "orphan cleanup pass limit",
    ))
}

/// Returns whether cleanup must look again: a child was signalled, or a
/// registered child (an aborted provider whose group kill is still landing)
/// is alive and its detached descendants may yet be reparented here.
fn stop_orphan(daemon: Pid, pid: Pid, refused: &mut HashSet<(Pid, u64)>) -> bool {
    let mut registered = children();
    if let Some(child) = registered.get(&pid) {
        if !original_gone(child) {
            // Never signal or reap a registered child; its owner does.
            return process_info(pid).is_ok_and(|info| !info.exited);
        }
        remove_registration(&mut registered, pid);
    }
    // Recheck under the spawn/reap lock. An unowned direct child keeps its
    // PID until reaped, even if it exits while the signals are being sent.
    let Ok(info) = process_info(pid) else {
        return false;
    };
    if info.parent != daemon
        || inherited(pid, info.started)
        || refused.contains(&(pid, info.started))
    {
        return false;
    }
    // SAFETY: this is a verified direct child. Only signal its group if it
    // leads its own session, so an inherited group cannot affect other
    // processes. Never signal a group containing a registered child.
    unsafe {
        if libc::getsid(pid) == pid
            && libc::getpgid(pid) == pid
            && registered.keys().all(|&child| libc::getpgid(child) != pid)
        {
            libc::killpg(pid, libc::SIGKILL);
        }
        if !info.exited
            && libc::kill(pid, libc::SIGKILL) == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        {
            refused.insert((pid, info.started));
            return false;
        }
        libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
    }
    true
}

impl Scanner {
    fn scan(&mut self) {
        self.clean_registrations();
        let daemon = std::process::id() as Pid;
        let entries = match self
            .proc
            .take()
            .map(Ok)
            .unwrap_or_else(|| fs::read_dir("/proc"))
        {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(error_kind = ?error.kind(), "orphan scan could not read procfs");
                return;
            }
        };
        let mut entries = entries;
        for _ in 0..SCAN_BATCH {
            let Some(entry) = entries.next() else { return };
            let pid = entry
                .ok()
                .and_then(|entry| entry.file_name().to_str()?.parse::<Pid>().ok());
            if let Some(pid) = pid.filter(|&pid| pid > 0)
                && process_info(pid).is_ok_and(|status| status.parent == daemon && status.exited)
            {
                reap_one(pid);
            }
        }
        self.proc = Some(entries);
    }

    fn clean_registrations(&mut self) {
        let mut registered = children();
        let lower = self.last_registration.map_or(Unbounded, Excluded);
        let mut scanned = registered.range((lower, Unbounded)).take(CLEANUP_BATCH);
        let mut remove = Vec::new();
        let mut last = None;
        for (&pid, registration) in &mut scanned {
            last = Some(pid);
            if original_gone(registration) {
                remove.push(pid);
            }
        }
        self.last_registration = last;
        for pid in remove {
            remove_registration(&mut registered, pid);
        }
    }
}

fn original_gone(registration: &Registration) -> bool {
    let status = registration
        .directory
        .as_ref()
        .map_or_else(|| process_info(registration.key.pid), registered_info);
    status.is_err_and(|error| {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    })
}

fn reap_one(pid: Pid) {
    let mut registered = children();
    if let Some(child) = registered.get(&pid) {
        if !original_gone(child) {
            return;
        }
        remove_registration(&mut registered, pid);
    }
    // SAFETY: this exact PID is unowned under the spawn lock. waitpid
    // cannot wait on a process outside the daemon's own children.
    unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
}

#[cfg(test)]
#[tokio::test]
async fn socket_auth_reaper_preserves_owned_exit_status() {
    use super::Command;
    use std::time::Instant;

    let mut owned = Command::new("/bin/sh")
        .configure(|shell| {
            shell.args(["-c", "exit 23"]);
        })
        .spawn(None)
        .expect("spawn owned child");
    let pid = owned.id().expect("owned pid") as Pid;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !process_info(pid).is_ok_and(|status| status.exited) {
        assert!(Instant::now() < deadline, "owned child did not exit");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    reap_one(pid);
    assert_eq!(owned.wait().await.expect("owner can reap").code(), Some(23));
    assert!(!children().contains_key(&pid));
}

#[cfg(test)]
#[tokio::test]
async fn socket_auth_shutdown_leaves_registered_children_to_their_owners() {
    use super::Command;
    use std::process::Stdio;

    let mut owned = Command::new("/bin/cat")
        .configure(|command| {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true);
        })
        .spawn(None)
        .expect("spawn owned child");
    let pid = owned.id().expect("owned pid") as Pid;
    let pending = stop_orphan(std::process::id() as Pid, pid, &mut HashSet::new());
    drop(owned.take_stdin());
    let status = tokio::time::timeout(Duration::from_secs(5), owned.wait())
        .await
        .expect("owned child exit deadline")
        .expect("owner can reap");
    // A live registered child keeps cleanup looking, but is never signalled.
    assert!(pending);
    assert!(status.success());
}
