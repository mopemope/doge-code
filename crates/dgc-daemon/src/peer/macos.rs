use std::io;
use std::mem::{MaybeUninit, size_of};
use std::time::SystemTime;

use tokio::net::UnixStream;

use super::{ConnectionContext, Pid, ProcessInfo, classify};
use crate::spawn_registry::provider_for;

pub(crate) struct Peer {
    pid: Option<Pid>,
    accepted: Option<u64>,
}

impl Peer {
    pub(crate) fn capture(_: &UnixStream, pid: Option<Pid>) -> Self {
        Self {
            pid,
            accepted: accept_time_micros(),
        }
    }

    pub(crate) async fn context(self) -> ConnectionContext {
        let daemon = std::process::id() as Pid;
        if self.pid == Some(daemon) {
            return ConnectionContext::User;
        }
        let Some(accepted) = self.accepted else {
            return ConnectionContext::Restricted;
        };
        tokio::task::spawn_blocking(move || {
            classify(
                self.pid,
                daemon,
                Some(accepted.saturating_sub(1)),
                process_info,
                provider_for,
                || true,
            )
        })
        .await
        .unwrap_or(ConnectionContext::Restricted)
    }
}

fn accept_time_micros() -> Option<u64> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_micros()
        .try_into()
        .ok()
}

pub(crate) fn process_info(pid: Pid) -> io::Result<ProcessInfo> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info has the correct size and alignment for PROC_PIDTBSDINFO.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: proc_pidinfo filled the complete structure.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid.cast_unsigned() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let started = info
        .pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|seconds| seconds.checked_add(info.pbi_start_tvusec))
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(ProcessInfo {
        parent: info.pbi_ppid as Pid,
        started,
        exited: info.pbi_status == libc::SZOMB,
    })
}
