use std::fs::{self, ReadDir};
use std::io;
use std::ops::Bound::{Excluded, Unbounded};
use std::time::Duration;

use crate::peer::Pid;
use crate::peer::linux::{process_info, registered_info};

use super::{Registration, children};

const SCAN_BATCH: usize = 256;
const CLEANUP_BATCH: usize = 64;
const SCAN_INTERVAL: Duration = Duration::from_millis(100);

/// Only the designated daemon process calls this. Test hosts and other
/// library callers may have children the daemon registry does not own.
pub(crate) fn enable_subreaper() -> io::Result<()> {
    let pid = std::process::id().to_string();
    if fs::read_link("/proc/self")?.as_os_str() != pid.as_str() {
        return Err(io::Error::other("procfs and daemon PID namespaces differ"));
    }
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
            registered.remove(&pid);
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
        registered.remove(&pid);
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
