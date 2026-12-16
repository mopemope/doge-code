//! Serialize native child creation with orphan-only reaping. Raw process
//! commands stay here so a daemon-owned child is registered before reaping is
//! possible, including children eventually reaped by Tokio after drop.
use std::ffi::OsStr;
use std::io;
#[cfg(target_os = "linux")]
use std::io::{PipeReader, Read, pipe};
use std::os::fd::AsRawFd;
use std::process::{ExitStatus, Output};
use std::time::Duration;

use dgc_protocol::ids::AgentId;
use dgc_protocol::methods::{ContainmentReason, ContainmentStatus};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    crate::generation::{Generation, Identity, PreviousProviders, Record},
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
static GENERATION: Mutex<Option<Generation>> = Mutex::new(None);

/// Only installed by the dedicated daemon, never by an embedded server.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct GenerationGuard;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl GenerationGuard {
    pub(crate) fn install(generation: Generation) -> Self {
        #[cfg(not(target_os = "linux"))]
        tracing::warn!(
            reason = "unsupported",
            "using process groups for process containment"
        );
        *active_generation() = Some(generation);
        Self
    }

    pub(crate) fn finish(&self, clean: bool) -> io::Result<()> {
        if let Some(generation) = active_generation().as_mut() {
            generation.finish(clean)?;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for GenerationGuard {
    fn drop(&mut self) {
        active_generation().take();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn active_generation() -> std::sync::MutexGuard<'static, Option<Generation>> {
    GENERATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn containment() -> ContainmentStatus {
    #[cfg(target_os = "linux")]
    if let Some(generation) = active_generation().as_ref() {
        return generation.containment_status();
    }
    ContainmentStatus::process_groups(ContainmentReason::Unsupported)
}

#[cfg(target_os = "linux")]
pub(crate) fn cgroup_policy(path: Option<&std::path::Path>) -> (Option<bool>, bool) {
    active_generation()
        .as_ref()
        .map_or((None, false), |generation| {
            let containment = &generation.containment;
            (
                path.map(|path| containment.supervised(path)),
                containment.tracks_cgroups(),
            )
        })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn previous_providers() -> PreviousProviders {
    active_generation()
        .as_ref()
        .map_or_else(PreviousProviders::new, Generation::previous_providers)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn maintain_generation() {
    if let Some(generation) = active_generation().as_mut()
        && let Err(error) = generation.maintain()
    {
        tracing::warn!(error_kind = ?error.kind(), "could not maintain generation records");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn record_spawn(pid: Pid, agent_id: Option<AgentId>) -> io::Result<Option<Identity>> {
    let mut generation = active_generation();
    let Some(generation) = generation.as_mut() else {
        return Ok(None);
    };
    let identity = Identity::read(pid)?;
    generation.register(Record {
        identity,
        pgid: pid,
        agent_id,
    })?;
    Ok(Some(identity))
}

#[cfg(target_os = "linux")]
fn prepare_migration(command: &mut tokio::process::Command) -> io::Result<Option<PipeReader>> {
    let mut generation = active_generation();
    let Some(generation) = generation.as_mut() else {
        return Ok(None);
    };
    generation
        .containment
        .migration_file()?
        .map(|procs| configure_migration(command, procs, pipe))
        .transpose()
}

#[cfg(target_os = "linux")]
fn configure_migration(
    command: &mut tokio::process::Command,
    procs: std::fs::File,
    make_pipe: impl FnOnce() -> io::Result<(PipeReader, std::io::PipeWriter)>,
) -> io::Result<PipeReader> {
    let (reader, writer) = make_pipe()?;
    // SAFETY: the closure owns both descriptors. In the child it only calls
    // async-signal-safe write to migrate itself or report a failed move.
    unsafe {
        command.pre_exec(move || {
            if libc::write(procs.as_raw_fd(), c"0".as_ptr().cast(), 1) != 1 {
                libc::write(writer.as_raw_fd(), c"1".as_ptr().cast(), 1);
            }
            Ok(())
        });
    }
    Ok(reader)
}

#[cfg(target_os = "linux")]
fn migration_failed(reader: &mut impl Read) -> bool {
    loop {
        match reader.read(&mut [0]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return !matches!(result, Ok(0)),
        }
    }
}

#[cfg(all(target_os = "linux", test))]
#[test]
fn migration_feedback_retries_interrupted_read() {
    struct InterruptedOnce(bool);
    impl Read for InterruptedOnce {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, false) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(0)
        }
    }
    assert!(!migration_failed(&mut InterruptedOnce(true)));
    assert!(migration_failed(&mut b"1".as_slice()));
}

#[cfg(all(target_os = "linux", test))]
#[test]
fn migration_pipe_exhaustion_aborts_the_spawn() {
    let mut command = tokio::process::Command::new("/bin/false");
    let fixture = std::fs::File::open("/dev/null").expect("test migration descriptor");
    let result = configure_migration(&mut command, fixture, || {
        Err(io::Error::from_raw_os_error(libc::EMFILE))
    });
    assert_eq!(
        result.expect_err("one spawn must fail").raw_os_error(),
        Some(libc::EMFILE)
    );
}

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
    identity: Option<Identity>,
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

/// Scope the observation to one actor's provider startup. A generic adapter
/// error (including registration failure after spawn) is not proof of no child.
type SpawnObserver = Box<dyn Fn(&AgentId, ProviderSpawn) + Send + Sync>;
tokio::task_local! {
    pub(crate) static RUN_SPAWN: SpawnObserver;
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum ProviderSpawn {
    NoChild,
    Group { pid: libc::pid_t },
}

fn spawn_evidence(reader: impl io::Read, failed: bool) -> Option<ProviderSpawn> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(size_of::<libc::pid_t>() as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() && failed {
        return Some(ProviderSpawn::NoChild);
    }
    let pid = libc::pid_t::from_ne_bytes(bytes.try_into().ok()?);
    (pid > 1).then_some(ProviderSpawn::Group { pid })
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
        let Some(id) = agent
            .as_ref()
            .filter(|_| RUN_SPAWN.try_with(|_| ()).is_ok())
        else {
            return self.spawn_inner(agent);
        };
        // Tokio can return an error *after* the OS started a child (e.g. pipe
        // setup). Record its group before exec, even for failed launches.
        // The writer is close-on-exec and is dropped in the parent by spawn_inner.
        let (reader, writer) = std::io::pipe().inspect_err(|_| {
            let _ = RUN_SPAWN.try_with(|observe| observe(id, ProviderSpawn::NoChild));
        })?;
        // SAFETY: only async-signal-safe getpid and write in the child. A short
        // write prevents exec and a partial record never confirms a stop.
        unsafe {
            self.0.pre_exec(move || {
                let bytes = libc::getpid().to_ne_bytes();
                if libc::write(writer.as_raw_fd(), bytes.as_ptr().cast(), bytes.len())
                    != bytes.len() as isize
                {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(())
            });
        }
        let result = self.spawn_inner(agent.clone());
        if let Some(proof) = spawn_evidence(reader, result.is_err()) {
            let _ = RUN_SPAWN.try_with(|observe| observe(id, proof));
        }
        result
    }

    fn spawn_inner(mut self, agent: Option<AgentId>) -> io::Result<Child> {
        self.0.env("DGC_SUPERVISED", "1");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut children = children();
        self.0.process_group(0);
        #[cfg(target_os = "linux")]
        let migration = prepare_migration(&mut self.0)?;
        let raw = self.0.spawn();
        // Closing the parent's pipe writer makes EOF mean the child moved.
        drop(self.0);
        #[cfg(target_os = "linux")]
        if let Some(mut reader) = migration
            && migration_failed(&mut reader)
            && let Some(generation) = active_generation().as_mut()
        {
            generation
                .containment
                .fall_back(ContainmentReason::MoveFailed);
        }
        let raw = raw?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let key = if let Some(pid) = raw.id().and_then(|pid| Pid::try_from(pid).ok()) {
            let key = RegistrationKey {
                pid,
                generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            };
            let child = Registration {
                key,
                identity: match record_spawn(pid, agent.clone()) {
                    Ok(identity) => identity,
                    Err(error) => {
                        // SAFETY: this unreaped child leads its own group.
                        unsafe { libc::killpg(pid, libc::SIGKILL) };
                        return Err(error);
                    }
                },
                agent,
                #[cfg(target_os = "linux")]
                directory: std::fs::File::open(format!("/proc/{pid}")).ok(),
                #[cfg(target_os = "macos")]
                started: crate::peer::process_info(pid).ok().map(|info| info.started),
            };
            children.insert(pid, child);
            Some(key)
        } else {
            None
        };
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
            remove_registration(&mut registered, key.pid);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_registration(registered: &mut BTreeMap<Pid, Registration>, pid: Pid) {
    if let Some(identity) = registered.remove(&pid).and_then(|child| child.identity)
        && let Some(generation) = active_generation().as_mut()
        && let Err(error) = generation.unregister(identity)
    {
        tracing::warn!(pid, error_kind = ?error.kind(), "could not remove child from generation record");
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux;

/// Upper bound for stopping adopted orphans at shutdown (Linux).
pub(crate) const ORPHAN_STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    fn unmanaged_spawn(source: &str) -> Option<&'static str> {
        let code: String = source.split_whitespace().collect();
        // This is the one raw syscall used by the daemon. Reject other raw
        // syscall forms, including literal syscall numbers.
        let code = code.replace("libc::syscall(libc::SYS_pidfd_send_signal,", "");
        let raw_operations = [
            "process::Command",
            "process::*",
            "libc::fork",
            "libc::vfork",
            "libc::clone",
            "libc::posix_spawn",
            "libc::syscall",
            "SYS_fork",
            "SYS_vfork",
            "SYS_clone",
            ".spawn()",
            ".output()",
            ".status()",
        ];
        if let Some(operation) = raw_operations
            .into_iter()
            .find(|operation| code.contains(operation))
        {
            return Some(operation);
        }
        for statement in code.split(';') {
            if statement.contains("processas") || statement.contains("libcas") {
                return Some("aliased native process module");
            }
            if statement.contains("process::{")
                && statement
                    .split(['{', ',', '}'])
                    .any(|name| name == "*" || name == "Command" || name.starts_with("Commandas"))
            {
                return Some("unmanaged process command import");
            }
            if statement.contains("libc::*")
                || statement.contains("libc::{")
                    && statement.split(['{', ',', '}']).any(|name| {
                        name == "*"
                            || [
                                "fork",
                                "vfork",
                                "clone",
                                "clone3",
                                "posix_spawn",
                                "posix_spawnp",
                                "syscall",
                            ]
                            .iter()
                            .any(|operation| {
                                name == *operation
                                    || name
                                        .strip_prefix(operation)
                                        .is_some_and(|suffix| suffix.starts_with("as"))
                            })
                    })
            {
                return Some("unmanaged libc process import");
            }
        }
        None
    }

    #[test]
    fn socket_auth_spawn_guard_checks_aliases_and_native_spawns() {
        for source in [
            "use std::process as run; use run::Command;",
            "use std::{process::{Command as Raw}};",
            "use tokio::process::{Child, Command as Raw};",
            "use libc::{clone as call};",
            "use libc::syscall as call;",
            "libc::syscall(libc::SYS_clone3, args, size);",
            "libc::syscall(number, args);",
            "libc::fork();",
            "libc::clone(callback, stack, flags, arg);",
        ] {
            assert!(unmanaged_spawn(source).is_some(), "{source}");
        }
        assert_eq!(
            unmanaged_spawn("libc::syscall(libc::SYS_pidfd_send_signal, fd, 0, info, 0);"),
            None
        );
        assert_eq!(
            unmanaged_spawn(
                "use crate::spawn_registry::Command; Command::new(program).spawn(None);"
            ),
            None
        );
    }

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
                if let Some(operation) = unmanaged_spawn(&code) {
                    panic!("{} uses {operation}", path.display());
                }
            }
        }
        check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    }
}

#[test]
fn slot_recovery_distinguishes_exec_from_later_setup_failure() {
    let pid: libc::pid_t = 1234;
    let bytes = pid.to_ne_bytes();
    for failed in [false, true] {
        assert!(matches!(
            spawn_evidence(&bytes[..], failed),
            Some(ProviderSpawn::Group { pid: 1234 })
        ));
        assert!(spawn_evidence(&bytes[..1], failed).is_none());
        assert!(spawn_evidence(&[0u8; 4][..], failed).is_none());
    }
    assert!(spawn_evidence(io::empty(), false).is_none());
    assert!(matches!(
        spawn_evidence(io::empty(), true),
        Some(ProviderSpawn::NoChild)
    ));
}
