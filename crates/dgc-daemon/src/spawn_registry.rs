//! Serialize native child creation with orphan-only reaping. Raw process
//! commands stay here so a daemon-owned child is registered before reaping is
//! possible, including children eventually reaped by Tokio after drop.
use std::ffi::OsStr;
use std::io;
use std::process::{ExitStatus, Output};

use dgc_protocol::ids::AgentId;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    crate::peer::{Pid, ProcessInfo},
    std::collections::BTreeMap,
    std::sync::Mutex,
    std::sync::atomic::{AtomicU64, Ordering},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
static CHILDREN: Mutex<BTreeMap<Pid, Registration>> = Mutex::new(BTreeMap::new());
#[cfg(any(target_os = "linux", target_os = "macos"))]
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegistrationKey {
    pid: Pid,
    generation: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
struct RegistrationOwner(Option<RegistrationKey>);

// Without a separate reaper, releasing the macOS mapping on drop only
// changes classification. Any process still exiting is restricted.
#[cfg(target_os = "macos")]
impl Drop for RegistrationOwner {
    fn drop(&mut self) {
        unregister(self.0.take());
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Registration {
    key: RegistrationKey,
    agent: Option<AgentId>,
    #[cfg(target_os = "linux")]
    directory: Option<std::fs::File>,
    #[cfg(target_os = "macos")]
    started: Option<u64>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn children() -> std::sync::MutexGuard<'static, BTreeMap<Pid, Registration>> {
    CHILDREN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn provider_for(pid: Pid, info: ProcessInfo) -> Option<AgentId> {
    let registered = children();
    let child = registered.get(&pid)?;
    let agent = child.agent.as_ref()?;
    #[cfg(target_os = "linux")]
    let matches = child.directory.as_ref().is_some_and(|dir| {
        crate::peer::linux::registered_info(dir).is_ok_and(|current| current == info)
    });
    #[cfg(target_os = "macos")]
    let matches = child.started == Some(info.started);
    matches.then(|| agent.clone())
}

pub(crate) struct Command(tokio::process::Command);

impl Command {
    pub(crate) fn new(program: impl AsRef<OsStr>) -> Self {
        Self(tokio::process::Command::new(program))
    }

    pub(crate) fn configure(
        mut self,
        configure: impl FnOnce(&mut tokio::process::Command),
    ) -> Self {
        configure(&mut self.0);
        self
    }

    pub(crate) fn spawn(mut self, agent: Option<AgentId>) -> io::Result<Child> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut children = children();
        let raw = self.0.spawn()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let key = raw.id().and_then(|pid| Pid::try_from(pid).ok()).map(|pid| {
            let key = RegistrationKey {
                pid,
                generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            };
            let child = Registration {
                key,
                agent,
                #[cfg(target_os = "linux")]
                directory: std::fs::File::open(format!("/proc/{pid}")).ok(),
                #[cfg(target_os = "macos")]
                started: crate::peer::process_info(pid).ok().map(|info| info.started),
            };
            children.insert(pid, child);
            key
        });
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = agent;
        Ok(Child {
            raw,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            registration: RegistrationOwner(key),
        })
    }
}

#[derive(Debug)]
pub(crate) struct Child {
    raw: tokio::process::Child,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    registration: RegistrationOwner,
}

impl Child {
    pub(crate) fn id(&self) -> Option<u32> {
        self.raw.id()
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.raw.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.raw.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.raw.stderr.take()
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.raw.wait().await?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        unregister(self.registration.0.take());
        Ok(status)
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.raw.try_wait()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if status.is_some() {
            unregister(self.registration.0.take());
        }
        Ok(status)
    }

    pub(crate) async fn wait_with_output(self) -> io::Result<Output> {
        let output = self.raw.wait_with_output().await?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        unregister(self.registration.0);
        Ok(output)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unregister(key: Option<RegistrationKey>) {
    if let Some(key) = key {
        let mut registered = children();
        if registered
            .get(&key.pid)
            .is_some_and(|child| child.key == key)
        {
            registered.remove(&key.pid);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    #[test]
    fn socket_auth_daemon_uses_managed_spawn_only() {
        fn check(path: &Path) {
            for entry in fs::read_dir(path).expect("source directory") {
                let path = entry.expect("source entry").path();
                if path.is_dir() {
                    check(&path);
                    continue;
                }
                if path
                    .file_name()
                    .is_some_and(|name| name == "spawn_registry.rs")
                    || path.extension().is_none_or(|ext| ext != "rs")
                {
                    continue;
                }
                let code = fs::read_to_string(&path).expect("source file");
                let code: String = code.split_whitespace().collect();
                for raw in [
                    "process::Command",
                    "libc::fork(",
                    "libc::vfork(",
                    "libc::posix_spawn",
                    ".spawn()",
                    ".output()",
                    ".status()",
                ] {
                    assert!(!code.contains(raw), "{} uses {raw}", path.display());
                }
                for imports in code.split(';').filter(|line| line.contains("process::{")) {
                    assert!(
                        !imports
                            .split(['{', ',', '}'])
                            .any(|name| name == "Command" || name.starts_with("Commandas")),
                        "{} imports an unmanaged process command",
                        path.display(),
                    );
                }
            }
        }
        check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    }
}
