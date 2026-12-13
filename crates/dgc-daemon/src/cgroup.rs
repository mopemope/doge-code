//! Linux cgroup v2 containment. Control files are opened relative to a
//! validated directory descriptor, never from paths stored in the journal.

use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use dgc_protocol::methods::{ContainmentMode, ContainmentReason, ContainmentStatus};

const ROOT: &str = "/sys/fs/cgroup";
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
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
    pub(crate) previous: Option<Cgroup>,
    reason: Option<ContainmentReason>,
}

impl Containment {
    pub(crate) fn new(
        current: Result<Cgroup, ContainmentReason>,
        previous: Option<Cgroup>,
    ) -> Self {
        let mut containment = Self {
            current: None,
            previous,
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

    pub(crate) fn migration_file(&mut self) -> Option<File> {
        if self.reason.is_some() {
            return None;
        }
        let current = self.current.as_ref()?;
        match open_at(&current.dir, c"cgroup.procs", libc::O_WRONLY) {
            Ok(procs) => Some(procs),
            Err(_) => {
                self.fall_back(ContainmentReason::MoveFailed);
                None
            }
        }
    }

    pub(crate) fn supervised(&self, path: &Path) -> bool {
        self.current
            .iter()
            .chain(self.previous.iter())
            .any(|group| group.contains(path))
    }
}

pub(crate) struct Cgroup {
    parent: File,
    name: CString,
    path: PathBuf,
    dir: File,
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
        let own = fs::read_to_string("/proc/self/cgroup")?;
        // A generation cgroup contains managed children, never the successor
        // daemon or its inherited children.
        if membership_path(&own).is_none_or(|own| is_member(relative, own)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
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

    pub(crate) fn stop_previous(path: &Path, deadline: Instant) -> Option<Self> {
        let group = match Self::open(path) {
            Ok(group) => group,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(error_kind = ?error.kind(), "rejected previous generation cgroup");
                return None;
            }
        };
        let kill_deadline = deadline.min(Instant::now() + KILL_TIMEOUT);
        let result = if Instant::now() < kill_deadline {
            group.kill_and_remove(kill_deadline)
        } else {
            Err(io::ErrorKind::TimedOut.into())
        };
        match result {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(error_kind = ?error.kind(), "previous generation cgroup remains");
                Some(group)
            }
        }
    }

    fn kill_and_remove(&self, deadline: Instant) -> io::Result<()> {
        open_at(&self.dir, c"cgroup.kill", libc::O_WRONLY)?.write_all(b"1")?;
        while self.populated()? {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(POLL.min(remaining));
        }
        self.remove(deadline)
    }

    fn populated(&self) -> io::Result<bool> {
        let mut text = String::new();
        open_at(&self.dir, c"cgroup.events", libc::O_RDONLY)?.read_to_string(&mut text)?;
        match text
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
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

fn relative_group_path(path: &Path) -> Option<&Path> {
    let relative = path.strip_prefix(ROOT).ok()?;
    let named = relative
        .file_name()?
        .as_encoded_bytes()
        .starts_with(b"dgc-");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    #[test]
    fn cgroup_path_validation_rejects_foreign_paths() {
        for (path, owner) in [
            ("/tmp/dgc-ours", 1000),
            ("/sys/fs/cgroup/test/../dgc-ours", 1000),
            ("/sys/fs/cgroup/test/unrelated", 1000),
            ("/sys/fs/cgroup/test/dgc-ours", 1001),
            ("/sys/fs/cgroup-other/test/dgc-ours", 1000),
        ] {
            assert!(
                !valid_path(Path::new(path), owner, 1000),
                "accepted {path} owned by {owner}"
            );
        }
        assert!(valid_path(
            Path::new("/sys/fs/cgroup/test/dgc-ours"),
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
            Containment::new(create().map_err(setup_reason), None).status_snapshot()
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
