//! Linux cgroup v2 containment. Control files are opened relative to a
//! validated directory descriptor, never from paths stored in the journal.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use dgc_protocol::methods::{ContainmentMode, ContainmentReason, ContainmentStatus};

const ROOT: &str = "/sys/fs/cgroup";
use crate::generation::Identity;

pub(crate) const RECOVERY_WAIT: Duration = Duration::from_secs(3);
const FREEZE_WAIT: Duration = Duration::from_millis(200);
const TERM_WAIT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(20);
const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

pub(crate) struct Planned {
    parent: File,
    name: CString,
    path: PathBuf,
}

impl Planned {
    pub(crate) fn new(generation: &str) -> Result<Self, ContainmentReason> {
        let membership = fs::read_to_string("/proc/self/cgroup").map_err(setup_reason)?;
        let relative = membership_path(&membership).ok_or(ContainmentReason::Unsupported)?;
        let parent = open_directory(relative).map_err(setup_reason)?;
        let name = format!("dgc-{generation}");
        let path = Path::new(ROOT).join(relative).join(&name);
        let name = CString::new(name).map_err(|_| ContainmentReason::CreateFailed)?;
        Ok(Self { parent, name, path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn create(self) -> Result<Cgroup, ContainmentReason> {
        let Self { parent, name, path } = self;
        // SAFETY: the name is one component below the daemon's own cgroup.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } == -1 {
            return Err(setup_reason(io::Error::last_os_error()));
        }
        let group = match Cgroup::open_child(&parent, &name, path) {
            Ok(group) => group,
            Err(error) => {
                let _ = remove_at(&parent, &name);
                return Err(setup_reason(error));
            }
        };
        match open_at(&group.dir, c"cgroup.kill", libc::O_WRONLY) {
            Ok(_) => Ok(group),
            Err(error) => {
                let _ = group.remove(Instant::now() + POLL);
                Err(if error.kind() == io::ErrorKind::NotFound {
                    ContainmentReason::KillUnavailable
                } else {
                    setup_reason(error)
                })
            }
        }
    }
}

fn setup_reason(error: io::Error) -> ContainmentReason {
    match error.kind() {
        io::ErrorKind::Unsupported => ContainmentReason::Unsupported,
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            ContainmentReason::PermissionDenied
        }
        _ => ContainmentReason::CreateFailed,
    }
}

pub(crate) struct Containment {
    pub(crate) current: Option<Cgroup>,
    previous: BTreeSet<PathBuf>,
    reason: Option<ContainmentReason>,
}

impl Containment {
    pub(crate) fn new(current: Result<Cgroup, ContainmentReason>, recovery: Recovery) -> Self {
        let mut containment = Self {
            current: None,
            previous: recovery.remaining,
            reason: None,
        };
        match current {
            Ok(group) => containment.current = Some(group),
            Err(reason) => containment.fall_back(reason),
        }
        containment
    }

    pub(crate) fn status_snapshot(&self) -> ContainmentStatus {
        self.reason.map_or(
            ContainmentStatus {
                mode: ContainmentMode::Cgroup,
                reason: None,
            },
            ContainmentStatus::process_groups,
        )
    }

    pub(crate) fn fall_back(&mut self, reason: ContainmentReason) {
        if self.reason.is_none() {
            self.reason = Some(reason);
            tracing::warn!(
                reason = reason.as_str(),
                "using process groups for process containment"
            );
        }
    }

    pub(crate) fn migration_file(&mut self) -> io::Result<Option<File>> {
        if self.reason.is_some() {
            return Ok(None);
        }
        let Some(current) = &self.current else {
            return Ok(None);
        };
        match open_at(&current.dir, c"cgroup.procs", libc::O_WRONLY) {
            Ok(procs) => Ok(Some(procs)),
            Err(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                Err(error)
            }
            Err(_) => {
                self.fall_back(ContainmentReason::MoveFailed);
                Ok(None)
            }
        }
    }

    pub(crate) fn supervised(&self, path: &Path) -> bool {
        self.current.iter().any(|group| group.contains(path))
            || self
                .previous
                .iter()
                .any(|group| relative_group_path(group).is_some_and(|group| is_member(group, path)))
    }

    pub(crate) fn tracks_cgroups(&self) -> bool {
        self.current.is_some() || !self.previous.is_empty()
    }

    pub(crate) fn remove_empty_previous(&mut self, deadline: Instant) -> bool {
        self.previous.retain(|path| match Cgroup::open(path) {
            Ok(group) => group.remove(deadline).is_err(),
            Err(error) => error.kind() != io::ErrorKind::NotFound,
        });
        self.previous.is_empty()
    }
}

pub(crate) struct Cgroup {
    parent: File,
    name: CString,
    path: PathBuf,
    dir: File,
}

#[derive(Default)]
pub(crate) struct Recovery {
    pub(crate) remaining: BTreeSet<PathBuf>,
    pub(crate) nested: bool,
}

pub(crate) fn recover(recorded: &[PathBuf], live_owner: bool, deadline: Instant) -> Recovery {
    let pid = std::process::id() as libc::pid_t;
    recover_from(
        recorded,
        live_owner,
        deadline,
        process_membership(pid).ok(),
        Cgroup::open,
        |target| {
            let dir = open_directory(target)?;
            open_at(&dir, c"cgroup.procs", libc::O_WRONLY)?
                .write_all(pid.to_string().as_bytes())?;
            process_membership(pid)
        },
    )
}

fn recover_from(
    recorded: &[PathBuf],
    live_owner: bool,
    deadline: Instant,
    mut own: Option<PathBuf>,
    open: impl Fn(&Path) -> io::Result<Cgroup>,
    migrate: impl FnOnce(&Path) -> io::Result<PathBuf>,
) -> Recovery {
    if live_owner {
        return Recovery::default();
    }
    let mut groups = BTreeMap::new();
    let mut recovery = Recovery::default();
    for path in recorded {
        match open(path) {
            Ok(group) => {
                if let Some(relative) = relative_group_path(path) {
                    groups.entry(relative.to_owned()).or_insert(group);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                if relative_group_path(path).is_some()
                    && error.kind() != io::ErrorKind::InvalidInput
                {
                    // An inaccessible path can still restrict a matching peer.
                    // Revalidate the directory before attempting any future write.
                    recovery.remaining.insert(path.clone());
                    tracing::warn!(error_kind = ?error.kind(), "could not open previous generation cgroup");
                } else {
                    tracing::warn!(error_kind = ?error.kind(), "rejected previous generation cgroup");
                }
            }
        }
    }
    if let Some(start) = own.clone() {
        let unavailable = recovery
            .remaining
            .iter()
            .any(|path| relative_group_path(path).is_some_and(|path| is_member(path, &start)));
        recovery.nested = unavailable
            || escape_to_parent(
                &start,
                groups
                    .keys()
                    .map(PathBuf::as_path)
                    .filter(|path| is_member(path, &start)),
                |target| {
                    let actual = migrate(target)?;
                    let reached_target = actual == target;
                    own = Some(actual);
                    if !reached_target {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok(())
                },
            )
            .is_err();
    }
    for (path, group) in groups {
        // Never signal an enclosing cgroup, even if migration was denied.
        if own.as_ref().is_none_or(|own| is_member(&path, own)) {
            recovery.remaining.insert(group.path);
        } else if let Err(error) = group.stop(deadline) {
            tracing::warn!(error_kind = ?error.kind(), "previous generation cgroup remains");
            recovery.remaining.insert(group.path);
        }
    }
    recovery
}

fn escape_to_parent<'a>(
    own: &Path,
    enclosing: impl Iterator<Item = &'a Path>,
    migrate: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), ContainmentReason> {
    let enclosing: BTreeSet<_> = enclosing.collect();
    let Some(outer) = enclosing
        .iter()
        .min_by_key(|path| path.components().count())
    else {
        return Ok(());
    };
    let target = outer.parent().ok_or(ContainmentReason::Nested)?;
    // The destination can be foreign, but the move must stop inside it.
    if own
        .ancestors()
        .take_while(|path| *path != target)
        .any(|path| named_group(path) && !enclosing.contains(path))
    {
        return Err(ContainmentReason::Nested);
    }
    migrate(target).map_err(|_| ContainmentReason::Nested)
}

fn named_group(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name.as_encoded_bytes()
            .strip_prefix(b"dgc-")
            .is_some_and(|id| {
                id.len() == 32
                    && id
                        .iter()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
            })
    })
}

fn process_membership(pid: libc::pid_t) -> io::Result<PathBuf> {
    let membership = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    membership_path(&membership)
        .map(Path::to_owned)
        .ok_or_else(|| io::ErrorKind::Unsupported.into())
}

impl Cgroup {
    fn open_child(parent: &File, name: &CStr, path: PathBuf) -> io::Result<Self> {
        let dir = open_at(parent, name, DIR_FLAGS)?;
        require_cgroup2(&dir)?;
        // SAFETY: geteuid takes no arguments and has no failure mode.
        if !valid_path(&path, dir.metadata()?.uid(), unsafe { libc::geteuid() }) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self {
            parent: parent.try_clone()?,
            name: name.to_owned(),
            path,
            dir,
        })
    }

    fn open(path: &Path) -> io::Result<Self> {
        let relative = relative_group_path(path).ok_or(io::ErrorKind::InvalidInput)?;
        let name = CString::new(
            relative
                .file_name()
                .ok_or(io::ErrorKind::InvalidInput)?
                .as_bytes(),
        )?;
        let parent = open_directory(relative.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        Self::open_child(&parent, &name, path.to_owned())
    }

    fn contains(&self, path: &Path) -> bool {
        self.path
            .strip_prefix(ROOT)
            .is_ok_and(|ours| is_member(ours, path))
    }

    fn stop(&self, deadline: Instant) -> io::Result<()> {
        if !self.populated()? {
            return self.remove(deadline);
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Freeze before checking credentials so the processes we inspect
        // cannot fork or change credentials between inspection and bulk kill.
        let frozen = self.freeze(deadline).ok();
        let mut pids = BTreeSet::new();
        collect_pids(&self.dir, &mut pids, deadline)?;
        let identities: BTreeMap<_, _> = pids
            .iter()
            .filter_map(|&pid| Identity::read(pid).ok().map(|identity| (pid, identity)))
            .collect();
        let eligible = |pid| {
            identities
                .get(&pid)
                .map(|&identity| self.may_signal(identity))
        };
        stop_members_with(
            frozen,
            pids,
            eligible,
            || open_at(&self.dir, c"cgroup.kill", libc::O_WRONLY)?.write_all(b"1"),
            |allowed, frozen| {
                let allowed: Vec<_> = allowed.into_iter().map(|pid| identities[&pid]).collect();
                if frozen {
                    // The confirmed freeze covers the final identity check and signal.
                    self.signal_members(&allowed, libc::SIGKILL, deadline);
                    return;
                }
                let now = Instant::now();
                let term = (deadline - deadline.saturating_duration_since(now).min(POLL * 3))
                    .min(now + TERM_WAIT);
                self.signal_members(&allowed, libc::SIGTERM, term);
                while Instant::now() < term
                    && allowed.iter().any(|&identity| self.may_signal(identity))
                {
                    sleep_until(term);
                }
                self.signal_members(&allowed, libc::SIGKILL, deadline);
            },
        )?;

        while self.populated()? {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            sleep_until(deadline);
        }
        self.remove(deadline)
    }

    fn may_signal(&self, identity: Identity) -> bool {
        is_our_process(identity)
            && process_membership(identity.pid).is_ok_and(|path| self.contains(&path))
            && identity.alive()
    }

    fn signal_members(&self, processes: &[Identity], signal: libc::c_int, deadline: Instant) {
        for &identity in processes {
            if Instant::now() >= deadline {
                break;
            }
            if self.may_signal(identity) {
                // SAFETY: the process was just re-verified by identity, UID and membership.
                unsafe { libc::kill(identity.pid, signal) };
            }
        }
    }

    fn freeze(&self, deadline: Instant) -> io::Result<Thaw> {
        let deadline = deadline.min(Instant::now() + FREEZE_WAIT);
        let thaw = Thaw(open_at(&self.dir, c"cgroup.freeze", libc::O_WRONLY)?);
        open_at(&self.dir, c"cgroup.freeze", libc::O_WRONLY)?.write_all(b"1")?;
        wait_for_freeze(deadline, || self.event("frozen "), sleep_until)?;
        Ok(thaw)
    }

    fn populated(&self) -> io::Result<bool> {
        self.event("populated ")
    }

    fn event(&self, name: &str) -> io::Result<bool> {
        let mut text = String::new();
        open_at(&self.dir, c"cgroup.events", libc::O_RDONLY)?.read_to_string(&mut text)?;
        match text.lines().find_map(|line| line.strip_prefix(name)) {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub(crate) fn remove(&self, deadline: Instant) -> io::Result<()> {
        match self.remove_if_empty(deadline) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn remove_if_empty(&self, deadline: Instant) -> io::Result<()> {
        if self.populated()? {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        remove_descendants(&self.dir, deadline)?;
        // Check the same directory is still at this name before removing it.
        let current = open_at(&self.parent, &self.name, DIR_FLAGS)?.metadata()?;
        let original = self.dir.metadata()?;
        if current.ino() != original.ino() || current.dev() != original.dev() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        remove_at(&self.parent, &self.name)
    }
}

struct Thaw(File);

impl Drop for Thaw {
    fn drop(&mut self) {
        if let Err(error) = self.0.write_all(b"0")
            && !matches!(error.raw_os_error(), Some(libc::ENODEV | libc::ENOENT))
        {
            tracing::warn!(error_kind = ?error.kind(), "could not thaw previous generation cgroup");
        }
    }
}

fn sleep_until(deadline: Instant) {
    std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
}

fn wait_for_freeze(
    deadline: Instant,
    mut observed: impl FnMut() -> io::Result<bool>,
    mut wait: impl FnMut(Instant),
) -> io::Result<()> {
    while !observed()? {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        wait(deadline);
    }
    Ok(())
}

fn stop_members_with(
    frozen: Option<impl Sized>,
    pids: impl IntoIterator<Item = libc::pid_t>,
    check: impl Fn(libc::pid_t) -> Option<bool>,
    kill_cgroup: impl FnOnce() -> io::Result<()>,
    signal: impl FnOnce(Vec<libc::pid_t>, bool),
) -> io::Result<()> {
    let (allowed, skipped) = match_processes(pids, check);
    if frozen.is_some() && skipped == 0 {
        return kill_cgroup();
    }
    if frozen.is_some() || skipped == 0 {
        signal(allowed, frozen.is_some());
    }
    if skipped != 0 {
        tracing::warn!(
            count = skipped,
            "preserved processes with different or unverified credentials"
        );
        return Err(io::ErrorKind::ResourceBusy.into());
    }
    Ok(())
}

fn match_processes(
    pids: impl IntoIterator<Item = libc::pid_t>,
    check: impl Fn(libc::pid_t) -> Option<bool>,
) -> (Vec<libc::pid_t>, usize) {
    let mut allowed = Vec::new();
    let mut skipped = 0;
    for pid in pids {
        if check(pid) == Some(true) {
            allowed.push(pid);
        } else {
            skipped += 1;
        }
    }
    (allowed, skipped)
}

fn uids_match(status: &str, uid: libc::uid_t) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .is_some_and(|line| {
            let mut ids = line.split_ascii_whitespace();
            [ids.next(), ids.next()]
                .iter()
                .all(|id| id.and_then(|id| id.parse().ok()) == Some(uid))
        })
}

pub(crate) fn is_our_process(identity: Identity) -> bool {
    // SAFETY: reading the effective UID has no preconditions.
    let uid = unsafe { libc::geteuid() };
    identity.alive()
        && fs::read_to_string(format!("/proc/{}/status", identity.pid))
            .is_ok_and(|status| uids_match(&status, uid))
        && identity.alive()
}

fn relative_group_path(path: &Path) -> Option<&Path> {
    let relative = path.strip_prefix(ROOT).ok()?;
    let named = named_group(relative);
    (named
        && relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))))
    .then_some(relative)
}

fn valid_path(path: &Path, owner: libc::uid_t, euid: libc::uid_t) -> bool {
    owner == euid && relative_group_path(path).is_some()
}

fn is_member(group: &Path, peer: &Path) -> bool {
    peer.starts_with(group)
}

pub(crate) fn membership_path(contents: &str) -> Option<&Path> {
    contents.lines().find_map(|line| {
        let path = Path::new(line.strip_prefix("0::/")?);
        path.components()
            .all(|part| matches!(part, Component::Normal(_)))
            .then_some(path)
    })
}

fn open_directory(relative: &Path) -> io::Result<File> {
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(ROOT)?;
    require_cgroup2(&dir)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let name = CString::new(name.as_bytes())?;
        dir = open_at(&dir, &name, DIR_FLAGS)?;
        require_cgroup2(&dir)?;
    }
    Ok(dir)
}

fn require_cgroup2(dir: &File) -> io::Result<()> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: stat provides writable storage for the specified descriptor.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful fstatfs initialized the structure.
    if unsafe { stat.assume_init() }.f_type != libc::CGROUP2_SUPER_MAGIC {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: the directory fd is open and name is a terminated component.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn remove_at(dir: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: remove only one directory entry in this open parent.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remove_descendants(dir: &File, deadline: Instant) -> io::Result<()> {
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let name = CString::new(entry.file_name().as_bytes())?;
            let child = open_at(dir, &name, DIR_FLAGS)?;
            require_cgroup2(&child)?;
            remove_descendants(&child, deadline)?;
            remove_at(dir, &name)?;
        }
    }
    Ok(())
}

fn collect_pids(dir: &File, pids: &mut BTreeSet<libc::pid_t>, deadline: Instant) -> io::Result<()> {
    let file = open_at(dir, c"cgroup.procs", libc::O_RDONLY)?;
    for line in BufReader::new(file).lines() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let pid = line?.parse().map_err(|_| io::ErrorKind::InvalidData)?;
        pids.insert(pid);
    }
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let name = CString::new(entry.file_name().as_bytes())?;
            let child = open_at(dir, &name, DIR_FLAGS)?;
            require_cgroup2(&child)?;
            collect_pids(&child, pids, deadline)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    #[test]
    fn foreign_enclosing_cgroup_is_not_opened_or_supervised() {
        let foreign = PathBuf::from("delegation/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let recovery = recover_from(
            &[],
            false,
            Instant::now() + RECOVERY_WAIT,
            Some(foreign.clone()),
            |_| panic!("opened an unrecorded cgroup"),
            |_| panic!("attempted to migrate out of an unrecorded cgroup"),
        );
        assert!(!recovery.nested);
        assert!(recovery.remaining.is_empty());
        let containment = Containment::new(Err(ContainmentReason::Unsupported), recovery);
        assert!(!containment.supervised(&foreign.join("peer")));
        assert!(!containment.tracks_cgroups());
    }

    #[test]
    fn generation_cgroup_name_requires_exact_lowercase_hex() {
        assert!(named_group(Path::new(
            "dgc-0123456789abcdef0123456789abcdef"
        )));
        for name in [
            "dgc-reviewtest-123.scope",
            "dgc-0123456789abcdef0123456789abcde",
            "dgc-0123456789abcdef0123456789abcdef0",
            "dgc-0123456789abcdef0123456789ABCDEf",
        ] {
            assert!(!named_group(Path::new(name)), "accepted {name}");
        }
    }

    #[test]
    fn recorded_group_cannot_escape_across_foreign_group() {
        let outer = Path::new("scope/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let own = outer.join("dgc-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(
            escape_to_parent(&own, [outer].into_iter(), |_| panic!(
                "crossed a foreign cgroup"
            )),
            Err(ContainmentReason::Nested),
        );
    }

    #[test]
    fn recorded_child_escapes_to_foreign_parent() {
        let parent = Path::new("scope/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let own = parent.join("dgc-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        escape_to_parent(&own, [&own as &Path].into_iter(), |target| {
            assert_eq!(target, parent);
            Ok(())
        })
        .expect("escape to the immediate foreign parent");
    }

    #[test]
    fn enclosing_cgroups_escape_to_outer_parent() {
        let outer = Path::new("delegation/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let inner = Path::new(
            "delegation/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/sub/dgc-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        let mut target = None;
        escape_to_parent(inner, [inner, outer].into_iter(), |path| {
            target = Some(path.to_owned());
            Ok(())
        })
        .expect("escape");
        assert_eq!(target.as_deref(), Some(Path::new("delegation")));
    }

    #[test]
    fn enclosing_cgroup_with_denied_escape_stays_supervised() {
        let group = Path::new("delegation/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let result = escape_to_parent(group, [group].into_iter(), |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(result, Err(ContainmentReason::Nested));
        let containment = Containment {
            current: None,
            previous: BTreeSet::from([Path::new(ROOT).join(group)]),
            reason: result.err(),
        };
        assert_eq!(
            containment.status_snapshot().reason,
            Some(ContainmentReason::Nested)
        );
        assert!(containment.supervised(Path::new(
            "delegation/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/worker"
        )));
        assert!(!containment.supervised(Path::new("delegation/other")));
    }

    #[test]
    fn mixed_cgroup_credentials_allow_only_same_uid_signals() {
        let check = |pid| match pid {
            10 => Some(true),
            11 => Some(false),
            _ => None,
        };
        let (allowed, skipped) = match_processes([10, 11, 12], check);
        assert_eq!(allowed, vec![10]);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn cgroup_stop_mixed_members_keeps_the_freeze_until_signal() {
        use std::cell::Cell;
        struct ThawTest<'a>(&'a Cell<bool>);
        impl Drop for ThawTest<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        let frozen = Cell::new(true);
        let result = stop_members_with(
            Some(ThawTest(&frozen)),
            [10, 11],
            |pid| Some(pid == 10),
            || panic!("bulk kill with an unverified member"),
            |pids, confirmed_frozen| {
                assert_eq!(pids, [10]);
                assert!(confirmed_frozen && frozen.get(), "group was already thawed");
            },
        );
        assert_eq!(
            result.expect_err("member remains").kind(),
            io::ErrorKind::ResourceBusy
        );
        assert!(!frozen.get(), "freeze guard not released");
    }

    #[test]
    fn cgroup_stop_waits_for_the_kernel_freeze_confirmation() {
        use std::cell::Cell;
        let waits = Cell::new(0);
        wait_for_freeze(
            Instant::now() + Duration::from_secs(1),
            || Ok(waits.get() >= 2),
            |_| waits.set(waits.get() + 1),
        )
        .expect("kernel confirmed freeze");
        assert_eq!(waits.get(), 2);
        let pending = wait_for_freeze(Instant::now(), || Ok(false), |_| panic!("wait past budget"));
        assert_eq!(
            pending.expect_err("confirmation missing").kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn cgroup_thaw_guard_clears_freeze_request() {
        let dir = tempfile::tempdir().expect("control file fixture");
        let fixture = dir.path().join("cgroup.freeze");
        fs::write(&fixture, b"1").expect("freeze fixture");
        let writer = OpenOptions::new()
            .write(true)
            .open(&fixture)
            .expect("thaw descriptor");
        drop(Thaw(writer));
        assert_eq!(fs::read(&fixture).expect("thaw fixture"), b"0");
    }

    #[test]
    fn cgroup_uid_requires_real_and_effective_match() {
        assert!(uids_match("Name:\tfixture\nUid:\t1000\t1000\t0\t0\n", 1000));
        assert!(!uids_match("Uid:\t1000\t0\t0\t0\n", 1000));
        assert!(!uids_match("Uid:\t0\t1000\t0\t0\n", 1000));
        assert!(!uids_match("Uid:\t1000\n", 1000));
    }

    #[test]
    fn cgroup_path_validation_rejects_foreign_paths() {
        for (path, owner) in [
            ("/tmp/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 1000),
            (
                "/sys/fs/cgroup/test/../dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1000,
            ),
            ("/sys/fs/cgroup/test/unrelated", 1000),
            (
                "/sys/fs/cgroup/test/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1001,
            ),
            (
                "/sys/fs/cgroup-other/test/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1000,
            ),
        ] {
            assert!(
                !valid_path(Path::new(path), owner, 1000),
                "accepted {path} owned by {owner}"
            );
        }
        assert!(valid_path(
            Path::new("/sys/fs/cgroup/test/dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            1000,
            1000
        ));
    }

    #[test]
    fn cgroup_peer_is_supervised() {
        let ours = Path::new("/test/dgc-abc");
        assert!(is_member(ours, ours));
        assert!(is_member(ours, Path::new("/test/dgc-abc/nested")));
        assert!(!is_member(ours, Path::new("/test/dgc-abcdef")));
        assert!(!is_member(ours, Path::new("/test/other/dgc-abc")));
    }

    #[test]
    fn falls_back_to_process_groups_when_cgroup_unavailable() {
        struct Warnings(Arc<AtomicUsize>);
        impl Subscriber for Warnings {
            fn enabled(&self, _: &Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
                span::Id::from_u64(1)
            }
            fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
            fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
            fn event(&self, event: &Event<'_>) {
                if *event.metadata().level() == Level::WARN {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
            fn enter(&self, _: &span::Id) {}
            fn exit(&self, _: &span::Id) {}
        }
        let warnings = Arc::new(AtomicUsize::new(0));
        let status = tracing::subscriber::with_default(Warnings(Arc::clone(&warnings)), || {
            let create = || -> io::Result<Cgroup> { Err(io::ErrorKind::PermissionDenied.into()) };
            Containment::new(create().map_err(setup_reason), Recovery::default()).status_snapshot()
        });
        assert_eq!(
            serde_json::to_value(status).expect("containment JSON"),
            serde_json::json!({
                "mode": "process_groups",
                "reason": "permission_denied",
            })
        );
        assert_eq!(warnings.load(Ordering::Relaxed), 1, "fallback warning");
    }
}
