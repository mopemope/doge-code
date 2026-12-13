//! Crash recovery for the dedicated daemon. The instance lock serializes
//! recovery and keeps the socket closed until the old children are handled.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dgc_protocol::ids::AgentId;
#[cfg(target_os = "linux")]
use dgc_protocol::methods::ContainmentStatus;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use crate::cgroup::{self, Containment, Planned};
use crate::paths::{ensure_private_dir, open_owned_dir};
use crate::peer::Pid;
#[cfg(target_os = "linux")]
use crate::peer::linux::process_info;
#[cfg(target_os = "macos")]
use crate::peer::process_info;

const FILE: &CStr = c"generation.jsonl";
const NEXT: &CStr = c".generation.next";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const TERM_TIMEOUT: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(1);
const COMPACT_AFTER: usize = 4096;
const POLL: Duration = Duration::from_millis(20);
const MAX_LINE: usize = 32 * 1024;
const MAX_HEADER: usize = 1024 * 1024;

#[derive(Deserialize, Serialize)]
struct Header {
    generation: String,
    pid: Pid,
    started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
    cgroup: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_cgroups: Vec<PathBuf>,
    clean: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct Identity {
    pub(crate) pid: Pid,
    pub(crate) started: u64,
}

impl Identity {
    pub(crate) fn read(pid: Pid) -> io::Result<Self> {
        Ok(Self {
            pid,
            started: process_info(pid)?.started,
        })
    }

    pub(crate) fn alive(self) -> bool {
        self.pid > 1
            && process_info(self.pid).is_ok_and(|info| info.started == self.started && !info.exited)
    }

    pub(crate) fn possibly_alive(self) -> bool {
        if self.pid <= 1 {
            return false;
        }
        match process_info(self.pid) {
            Ok(info) => info.started == self.started && !info.exited,
            Err(_) => {
                // SAFETY: signal 0 checks existence without delivering a signal.
                unsafe {
                    libc::kill(self.pid, 0) == 0
                        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
                }
            }
        }
    }

    fn in_group(self, pgid: Pid) -> bool {
        self.pid > 1
            && group_of(self.pid) == pgid
            && Self::read(self.pid).is_ok_and(|current| current == self)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Record {
    #[serde(flatten)]
    pub(crate) identity: Identity,
    pub(crate) pgid: Pid,
    pub(crate) agent_id: Option<AgentId>,
}

impl Record {
    fn possibly_live(&self) -> bool {
        self.identity.possibly_alive() || group_exists(self.pgid)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Entry {
    Add { add: Record },
    Remove { remove: Identity },
    Clean { clean: bool },
}

pub(crate) type PreviousProviders = BTreeMap<AgentId, Vec<Identity>>;

pub(crate) struct Generation {
    dir: File,
    file: File,
    header: Header,
    records: BTreeMap<Identity, Record>,
    retired: BTreeSet<Identity>,
    appended: usize,
    survivors: Vec<Record>,
    #[cfg(target_os = "linux")]
    pub(crate) containment: Containment,
}

impl Generation {
    pub(crate) fn begin(state: &Path) -> io::Result<Self> {
        let run = state.join("run");
        ensure_private_dir(&run)?;
        let dir = open_owned_dir(&run)?;
        let boot = boot_id();
        let previous = Previous::read(&dir, boot.as_deref())?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        #[cfg(target_os = "linux")]
        let recovery = cgroup::recover(
            &previous.cgroups,
            previous.owner_alive,
            deadline.min(Instant::now() + cgroup::RECOVERY_WAIT),
        );
        let survivors = previous.stop(deadline);
        let daemon = Identity::read(std::process::id() as Pid)?;
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let header = Header {
            generation: uuid::Uuid::from_bytes(random).simple().to_string(),
            pid: daemon.pid,
            started: daemon.started,
            boot_id: boot,
            cgroup: None,
            previous_cgroups: Vec::new(),
            clean: false,
        };
        #[cfg(target_os = "linux")]
        let (file, header, containment) = {
            let mut header = header;
            let planned = if recovery.nested {
                Err(dgc_protocol::methods::ContainmentReason::Nested)
            } else {
                Planned::new(&header.generation)
            };
            // Publish the name before mkdir so a crash between creation and
            // the first spawn still leaves a usable cgroup record.
            header.cgroup = planned.as_ref().ok().map(|group| group.path().to_owned());
            header.previous_cgroups = recovery.remaining.iter().cloned().collect();
            let file = replace(&dir, &header, &survivors)?;
            let containment = Containment::new(planned.and_then(Planned::create), recovery);
            let file = if containment.current.is_none() && header.cgroup.take().is_some() {
                replace(&dir, &header, &survivors)?
            } else {
                file
            };
            (file, header, containment)
        };
        #[cfg(not(target_os = "linux"))]
        let file = replace(&dir, &header, &survivors)?;
        Ok(Self {
            dir,
            file,
            header,
            records: survivors
                .iter()
                .map(|record| (record.identity, record.clone()))
                .collect(),
            retired: survivors.iter().map(|record| record.identity).collect(),
            appended: 0,
            survivors,
            #[cfg(target_os = "linux")]
            containment,
        })
    }

    pub(crate) fn previous_providers(&self) -> PreviousProviders {
        let mut providers = PreviousProviders::new();
        for survivor in &self.survivors {
            if let Some(agent) = &survivor.agent_id {
                providers
                    .entry(agent.clone())
                    .or_default()
                    .push(survivor.identity);
            }
        }
        providers
    }

    pub(crate) fn register(&mut self, record: Record) -> io::Result<()> {
        write_line(
            &mut self.file,
            &Entry::Add {
                add: record.clone(),
            },
        )?;
        self.records.insert(record.identity, record);
        self.appended += 1;
        if let Err(error) = self.maintain() {
            tracing::warn!(error_kind = ?error.kind(), "could not maintain generation records");
        }
        Ok(())
    }

    pub(crate) fn unregister(&mut self, identity: Identity) -> io::Result<()> {
        if group_exists(identity.pid) {
            // A registered leader can exit before its descendants.
            self.retired.insert(identity);
            return Ok(());
        }
        self.remove_record(identity)
    }

    fn remove_record(&mut self, identity: Identity) -> io::Result<()> {
        write_line(&mut self.file, &Entry::Remove { remove: identity })?;
        self.records.remove(&identity);
        self.retired.remove(&identity);
        self.appended += 1;
        Ok(())
    }

    pub(crate) fn maintain(&mut self) -> io::Result<()> {
        let gone: Vec<_> = self
            .retired
            .iter()
            .copied()
            .filter(|identity| {
                self.records
                    .get(identity)
                    .is_none_or(|record| !record.possibly_live())
            })
            .collect();
        for identity in gone {
            self.remove_record(identity)?;
        }
        if self.appended >= COMPACT_AFTER.max(self.records.len()) {
            // Back off even if the replacement cannot be written.
            self.appended = 0;
            let records: Vec<_> = self
                .records
                .values()
                .filter(|record| record.possibly_live())
                .cloned()
                .collect();
            self.file = replace(&self.dir, &self.header, &records)?;
            self.records = records
                .into_iter()
                .map(|record| (record.identity, record))
                .collect();
            self.retired
                .retain(|identity| self.records.contains_key(identity));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn containment_status(&self) -> ContainmentStatus {
        self.containment.status_snapshot()
    }

    pub(crate) fn finish(&mut self, clean: bool) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(group) = &self.containment.current {
            group.remove(Instant::now() + Duration::from_millis(500))?;
            self.containment.current = None;
        }
        #[cfg(target_os = "linux")]
        let clean = {
            let deadline = Instant::now() + Duration::from_millis(500);
            self.containment.remove_empty_previous(deadline) && clean
        };
        // Carry verified survivors across another restart until they exit.
        if clean
            && self
                .survivors
                .iter()
                .all(|record| !record.identity.possibly_alive())
        {
            write_line(&mut self.file, &Entry::Clean { clean: true })?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Drop for Generation {
    fn drop(&mut self) {
        if let Some(group) = &self.containment.current {
            let _ = group.remove(Instant::now() + POLL);
        }
    }
}

#[derive(Default)]
struct Previous {
    records: BTreeMap<Identity, Record>,
    #[cfg(target_os = "linux")]
    owner_alive: bool,
    #[cfg(target_os = "linux")]
    cgroups: Vec<PathBuf>,
}

impl Previous {
    fn read(dir: &File, boot: Option<&str>) -> io::Result<Self> {
        let file = match open_at(dir, FILE, libc::O_RDONLY) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no arguments or failure mode.
        if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid generation file",
            ));
        }
        let mut previous = Self::default();
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut invalid = 0;
        let mut clean = false;
        let mut header = true;
        while let Some(complete) = read_line(
            &mut reader,
            &mut line,
            if header { MAX_HEADER } else { MAX_LINE },
        )? {
            clean = false;
            if header {
                header = false;
                match complete
                    .then(|| serde_json::from_slice::<Header>(&line).ok())
                    .flatten()
                {
                    Some(record) => {
                        if boot_changed(boot, record.boot_id.as_deref()) {
                            return Ok(Self::default());
                        }
                        if (Identity {
                            pid: record.pid,
                            started: record.started,
                        })
                        .alive()
                        {
                            tracing::warn!("generation records belong to a live daemon");
                            return Ok(Self {
                                #[cfg(target_os = "linux")]
                                owner_alive: true,
                                ..Self::default()
                            });
                        }
                        #[cfg(target_os = "linux")]
                        {
                            previous.cgroups = record.previous_cgroups;
                            previous.cgroups.extend(record.cgroup);
                        }
                    }
                    None => invalid += 1,
                }
                continue;
            }
            match complete
                .then(|| serde_json::from_slice::<Entry>(&line).ok())
                .flatten()
            {
                Some(Entry::Add { add }) => {
                    previous.records.insert(add.identity, add);
                }
                Some(Entry::Remove { remove }) => {
                    previous.records.remove(&remove);
                }
                Some(Entry::Clean { clean: end }) => clean = end,
                None => invalid += 1,
            }
        }
        if invalid != 0 {
            tracing::warn!(count = invalid, "ignored malformed generation records");
        }
        if clean {
            return Ok(Self::default());
        }
        Ok(previous)
    }

    fn stop(self, deadline: Instant) -> Vec<Record> {
        // SAFETY: getpgrp takes no arguments and returns the daemon's own PGID.
        let own_group = unsafe { libc::getpgrp() };
        let mut groups = BTreeMap::new();
        let mut unverified = BTreeSet::new();
        for record in self.records.values() {
            if Instant::now() >= deadline {
                break;
            }
            let pgid = record.pgid;
            if pgid <= 1 || pgid == own_group || record.identity.pid != pgid {
                continue;
            }
            if record.identity.in_group(pgid) {
                groups.insert(
                    pgid,
                    Group {
                        leader: record.identity,
                        witnesses: Vec::new(),
                    },
                );
            } else if group_exists(pgid) {
                unverified.insert(pgid);
            }
        }
        #[cfg(target_os = "macos")]
        collect_witnesses(&mut groups, deadline);
        let term_deadline = deadline.min(Instant::now() + TERM_TIMEOUT);
        signal_groups(&mut groups, libc::SIGTERM, term_deadline);
        wait_for_groups(&groups, term_deadline);
        signal_groups(&mut groups, libc::SIGKILL, deadline);
        wait_for_groups(&groups, deadline.min(Instant::now() + KILL_WAIT));
        #[cfg(target_os = "linux")]
        collect_witnesses(&mut groups, deadline);

        let mut survivors = self.records;
        for group in groups.into_values() {
            let agent_id = survivors
                .get(&group.leader)
                .and_then(|record| record.agent_id.clone());
            for identity in group.witnesses {
                if identity.possibly_alive() {
                    survivors.entry(identity).or_insert_with(|| Record {
                        identity,
                        pgid: group.leader.pid,
                        agent_id: agent_id.clone(),
                    });
                }
            }
        }
        let mut living = Vec::new();
        for record in survivors.into_values() {
            if record.identity.possibly_alive() {
                living.push(record);
            }
        }
        if !unverified.is_empty() {
            tracing::warn!(
                count = unverified.len(),
                "could not verify previous process groups"
            );
        }
        if !living.is_empty() {
            tracing::warn!(
                count = living.len(),
                "previous generation processes are still running"
            );
        }
        if Instant::now() >= deadline {
            tracing::warn!("previous generation stop budget reached");
        }
        living
    }
}

struct Group {
    leader: Identity,
    // Live members observed while the leader's original identity was still
    // verifiable. Such a member can prove continuity if the leader is reaped.
    witnesses: Vec<Identity>,
}

impl Group {
    fn live(&self) -> bool {
        let pgid = self.leader.pid;
        (self.leader.alive() && self.leader.in_group(pgid))
            || self
                .witnesses
                .iter()
                .any(|&member| member.alive() && member.in_group(pgid))
    }
}

fn collect_witnesses(groups: &mut BTreeMap<Pid, Group>, deadline: Instant) -> bool {
    if groups.is_empty() {
        return true;
    }
    let Ok(pids) = process_ids() else {
        return false;
    };
    let mut complete = true;
    for pid in pids {
        if Instant::now() >= deadline {
            return false;
        }
        let Ok(pid) = pid else {
            complete = false;
            continue;
        };
        let pgid = group_of(pid);
        if pid == pgid {
            continue;
        }
        let Some(group) = groups.get_mut(&pgid) else {
            continue;
        };
        if !(group.leader.in_group(pgid) || group.live()) {
            continue;
        }
        match Identity::read(pid) {
            Ok(identity) if identity.started >= group.leader.started && identity.in_group(pgid) => {
                if !group.witnesses.contains(&identity) {
                    group.witnesses.push(identity);
                }
            }
            _ if group_of(pid) == pgid => complete = false,
            _ => {}
        }
    }
    complete
}

#[cfg(target_os = "macos")]
fn signal_groups(groups: &mut BTreeMap<Pid, Group>, signal: libc::c_int, deadline: Instant) {
    for (&pgid, group) in groups.iter() {
        if Instant::now() >= deadline {
            break;
        }
        if group.live() {
            signal_whole_group(pgid, signal);
        }
    }
}

#[cfg(target_os = "linux")]
fn signal_groups(groups: &mut BTreeMap<Pid, Group>, signal: libc::c_int, deadline: Instant) {
    let mut whole_groups = BTreeSet::new();
    let mut individuals = BTreeSet::new();
    while Instant::now() < deadline && whole_groups.len() != groups.len() {
        let complete = collect_witnesses(groups, deadline);
        let mut sent_to_new_member = false;
        for (&pgid, group) in groups.iter() {
            if Instant::now() >= deadline {
                return;
            }
            if whole_groups.contains(&pgid) {
                continue;
            }
            let verified_leader =
                group.leader.in_group(pgid) && cgroup::is_our_process(group.leader);
            let all_ours = group.witnesses.iter().all(|&member| {
                !member.in_group(pgid) || !member.possibly_alive() || cgroup::is_our_process(member)
            });
            if may_signal_whole_group(complete, verified_leader, all_ours)
                && group.leader.in_group(pgid)
            {
                signal_whole_group(pgid, signal);
                whole_groups.insert(pgid);
                continue;
            }

            // Rescan after signalling individual members so forks observed
            // on the next pass are considered before giving up on the group.
            for identity in std::iter::once(group.leader).chain(group.witnesses.iter().copied()) {
                if Instant::now() >= deadline {
                    return;
                }
                if !individuals.contains(&identity)
                    && identity.in_group(pgid)
                    && cgroup::is_our_process(identity)
                    && individuals.insert(identity)
                {
                    // SAFETY: identity, group and credentials were just verified.
                    unsafe { libc::kill(identity.pid, signal) };
                    sent_to_new_member = true;
                }
            }
        }
        if !sent_to_new_member {
            break;
        }
    }
}

#[cfg(target_os = "linux")]
fn may_signal_whole_group(complete: bool, leader_verified: bool, all_ours: bool) -> bool {
    complete && leader_verified && all_ours
}

fn signal_whole_group(pgid: Pid, signal: libc::c_int) {
    // SAFETY: callers verify the identity of the group before sending a signal.
    if unsafe { libc::killpg(pgid, signal) } == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            tracing::warn!(pgid, signal, error_kind = ?error.kind(), "previous process group signal failed");
        }
    }
}

fn wait_for_groups(groups: &BTreeMap<Pid, Group>, deadline: Instant) {
    while Instant::now() < deadline && groups.values().any(Group::live) {
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(all(target_os = "linux", test))]
#[test]
fn linux_group_signal_requires_verified_leader_and_members() {
    assert!(may_signal_whole_group(true, true, true));
    assert!(!may_signal_whole_group(false, true, true));
    assert!(!may_signal_whole_group(true, false, true));
    assert!(!may_signal_whole_group(true, true, false));
}

fn group_of(pid: Pid) -> Pid {
    // SAFETY: getpgid only queries process state.
    unsafe { libc::getpgid(pid) }
}

fn group_exists(pgid: Pid) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only tests the group's existence.
    unsafe {
        libc::killpg(pgid, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(target_os = "linux")]
fn process_ids() -> io::Result<impl Iterator<Item = io::Result<Pid>>> {
    Ok(std::fs::read_dir("/proc")?.filter_map(|entry| match entry {
        Ok(entry) => entry.file_name().to_str()?.parse().ok().map(Ok),
        Err(error) => Some(Err(error)),
    }))
}

#[cfg(target_os = "macos")]
fn process_ids() -> io::Result<impl Iterator<Item = io::Result<Pid>>> {
    // SAFETY: a null buffer asks libproc for the required process count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) }.max(0) as usize;
    let mut pids = vec![0; count + 128];
    let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: pids supplies a writable buffer of the specified size.
    let read = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) }.max(0) as usize;
    pids.truncate(read);
    Ok(pids.into_iter().filter(|&pid| pid > 0).map(Ok))
}

/// Read through a single record, even if it exceeds the buffer limit.
fn read_line(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
    limit: usize,
) -> io::Result<Option<bool>> {
    line.clear();
    let mut oversized = false;
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Ok((!line.is_empty() || oversized).then_some(false));
        }
        let end = bytes.iter().position(|&byte| byte == b'\n');
        let consumed = end.map_or(bytes.len(), |i| i + 1);
        oversized |= line.len() + consumed > limit;
        if !oversized {
            line.extend_from_slice(&bytes[..consumed]);
        }
        input.consume(consumed);
        if end.is_some() {
            return Ok(Some(!oversized));
        }
    }
}

fn boot_changed(current: Option<&str>, old: Option<&str>) -> bool {
    current
        .and_then(|current| uuid::Uuid::parse_str(current).ok())
        .zip(old.and_then(|old| uuid::Uuid::parse_str(old).ok()))
        .is_some_and(|(current, old)| current != old)
}

#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    uuid::Uuid::parse_str(id.trim())
        .ok()
        .map(|id| id.to_string())
}

#[cfg(target_os = "macos")]
fn boot_id() -> Option<String> {
    let mut value = [0u8; 37];
    let mut len = value.len();
    // SAFETY: sysctlbyname receives a NUL-terminated name and a writable buffer.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            value.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let id = CStr::from_bytes_with_nul(value.get(..len)?)
        .ok()?
        .to_str()
        .ok()?;
    uuid::Uuid::parse_str(id).ok().map(|id| id.to_string())
}

fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: the directory fd and terminated name are valid for openat.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600 as libc::c_uint,
        )
    };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn replace(dir: &File, header: &Header, survivors: &[Record]) -> io::Result<File> {
    let fd = dir.as_raw_fd();
    // SAFETY: unlinkat removes only the named entry in the open directory.
    if unsafe { libc::unlinkat(fd, NEXT.as_ptr(), 0) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    let mut file = open_at(dir, NEXT, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    write_line(&mut file, header)?;
    for record in survivors {
        write_line(
            &mut file,
            &Entry::Add {
                add: record.clone(),
            },
        )?;
    }
    // SAFETY: both names are relative to the same verified directory, and
    // renameat replaces a directory entry without following a symlink.
    if unsafe { libc::renameat(fd, NEXT.as_ptr(), fd, FILE.as_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn write_line(file: &mut File, record: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    file.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generation_compaction_failure_waits_for_another_threshold() {
        let dir = tempfile::tempdir().expect("state directory");
        let mut generation = Generation::begin(dir.path()).expect("generation");
        let blocker = dir.path().join("run/.generation.next");
        std::fs::create_dir(&blocker).expect("prevent replacing generation file");
        generation.appended = COMPACT_AFTER;
        assert!(generation.maintain().is_err());
        generation.maintain().expect("defer the next compaction");
        std::fs::remove_dir(blocker).expect("remove test blocker");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generation_legacy_boot_timestamp_does_not_discard_records() {
        assert_eq!(
            read_synthetic_header(0, 0, Some("1700000000:42"))
                .records
                .len(),
            1
        );
    }

    fn recorded_child() -> Record {
        let identity = Identity::read(std::process::id() as Pid).expect("own process identity");
        Record {
            identity,
            pgid: 0,
            agent_id: Some(AgentId::generate()),
        }
    }

    fn read_synthetic_header(pid: Pid, started: u64, recorded_boot: Option<&str>) -> Previous {
        let dir = tempfile::tempdir().expect("generation directory");
        let header = json!({
            "generation": "synthetic", "pid": pid, "started": started,
            "cgroup": null, "clean": false, "boot_id": recorded_boot,
        });
        let mut file = open_at(
            &open_owned_dir(dir.path()).expect("directory"),
            FILE,
            libc::O_WRONLY | libc::O_EXCL | libc::O_CREAT,
        )
        .expect("generation file");
        write_line(&mut file, &header).expect("write header");
        write_line(
            &mut file,
            &Entry::Add {
                add: recorded_child(),
            },
        )
        .expect("write record");
        Previous::read(
            &open_owned_dir(dir.path()).expect("directory"),
            boot_id().as_deref(),
        )
        .expect("read generation")
    }

    #[test]
    fn generation_ignores_live_owner_records() {
        let owner = recorded_child().identity;
        assert!(
            read_synthetic_header(owner.pid, owner.started, None)
                .records
                .is_empty()
        );
        assert_eq!(
            read_synthetic_header(owner.pid, owner.started + 1, None)
                .records
                .len(),
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generation_ignores_previous_boot_records() {
        assert!(
            read_synthetic_header(0, 0, Some("00000000-0000-0000-0000-000000000000"))
                .records
                .is_empty()
        );
    }

    #[test]
    fn generation_timeout_preserves_live_records() {
        let record = recorded_child();
        let mut previous = Previous::default();
        previous.records.insert(record.identity, record.clone());
        let survivors = previous.stop(Instant::now());
        assert_eq!(survivors.len(), 1);
        assert_eq!(survivors[0].identity, record.identity);
    }

    #[test]
    fn generation_cleanup_failure_does_not_write_clean() {
        let dir = tempfile::tempdir().expect("state directory");
        let mut generation = Generation::begin(dir.path()).expect("generation");
        generation
            .finish(false)
            .expect("finish after injected cleanup error");
        let contents =
            std::fs::read_to_string(dir.path().join("run/generation.jsonl")).expect("journal");
        assert_eq!(
            contents
                .lines()
                .last()
                .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .and_then(|line| line["clean"].as_bool()),
            Some(false)
        );
    }

    #[test]
    fn generation_compacts_stale_group_records() {
        let dir = tempfile::tempdir().expect("state directory");
        let mut generation = Generation::begin(dir.path()).expect("generation");
        let live = recorded_child();
        generation
            .register(live.clone())
            .expect("register live record");
        let stale = Record {
            identity: Identity {
                pid: i32::MAX,
                started: 0,
            },
            pgid: i32::MAX,
            agent_id: Some(AgentId::generate()),
        };
        for _ in 0..4100 {
            generation
                .register(stale.clone())
                .expect("register synthetic record");
        }
        let file =
            std::fs::read_to_string(dir.path().join("run/generation.jsonl")).expect("journal");
        assert!(file.lines().count() < 100, "journal was not compacted");
        assert!(file.contains(&live.agent_id.expect("live agent").to_string()));
    }

    #[test]
    fn generation_prunes_only_retired_records_that_are_gone() {
        let dir = tempfile::tempdir().expect("state directory");
        let mut generation = Generation::begin(dir.path()).expect("generation");
        let live = recorded_child();
        let gone = Record {
            identity: Identity {
                pid: i32::MAX,
                started: 0,
            },
            pgid: i32::MAX,
            agent_id: None,
        };
        for record in [live.clone(), gone.clone()] {
            generation
                .register(record.clone())
                .expect("register test record");
            generation.retired.insert(record.identity);
        }
        generation.maintain().expect("prune retired groups");
        assert!(generation.records.contains_key(&live.identity));
        assert!(!generation.records.contains_key(&gone.identity));
    }
}
