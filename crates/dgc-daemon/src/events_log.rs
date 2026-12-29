//! Per-agent append-only event log: `events.jsonl` plus one rotated generation
//! `events.1.jsonl`, one JSON `AgentEvent` per line.
//!
//! Files are created 0600 and never opened through symlinks. Corrupt lines are
//! skipped on read, including events for a different agent. Warnings carry
//! only the file name and line position.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::{AgentId, PermissionId, TurnId};
use dgc_protocol::methods::MAX_EVENTS_PAGE_BYTES;

use crate::paths::{ensure_private_dir, open_owned_dir};
use crate::time::now_rfc3339;

pub(crate) const CURRENT_FILE: &str = "events.jsonl";
const ROTATED_FILE: &str = "events.1.jsonl";
const TAIL_BLOCK_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum EventLogError {
    #[error("permission belongs to a different agent")]
    PermissionAgentMismatch,
    #[error("event sequence exhausted")]
    SequenceExhausted,
    #[error("event log I/O error at {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("refusing to open event log through symlink {}", path.display())]
    Symlink { path: PathBuf },
    #[error("cannot serialize event: {0}")]
    Serialize(#[from] serde_json::Error),
}

fn io_error(path: &Path, source: io::Error) -> EventLogError {
    if source.raw_os_error() == Some(libc::ELOOP) {
        EventLogError::Symlink {
            path: path.to_owned(),
        }
    } else {
        EventLogError::Io {
            path: path.to_owned(),
            source,
        }
    }
}

#[derive(Debug)]
pub struct EventLog {
    active_turn: Option<TurnId>,
    history: EventHistory,
    max_bytes: u64,
    last_seq: u64,
    /// Append handle to the current file.
    file: File,
    /// Size of the current file in bytes.
    size: u64,
    /// The current file was renamed away by a rotation whose reopen failed;
    /// `file` is stale until the next rotation attempt succeeds.
    reopen_pending: bool,
    /// A failed write may have left a partial line that could not be
    /// truncated away; the next write starts with a newline to isolate it.
    needs_newline: bool,
}

/// Paths for reading retained history, independent of the append handle.
#[derive(Debug)]
pub(crate) struct EventHistory {
    agent_id: AgentId,
    current: PathBuf,
    rotated: PathBuf,
}

impl EventHistory {
    fn in_dir(dir: &Path, agent_id: AgentId) -> Self {
        Self {
            agent_id,
            current: dir.join(CURRENT_FILE),
            rotated: dir.join(ROTATED_FILE),
        }
    }

    pub(crate) fn open(dir: &Path, agent_id: AgentId) -> Result<Self, EventLogError> {
        match open_owned_dir(dir) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(dir, error)),
        }
        Ok(Self::in_dir(dir, agent_id))
    }

    pub(crate) fn page(&self, since: u64, limit: u32) -> Result<Vec<AgentEvent>, EventLogError> {
        read_page_from(self, since, limit, MAX_EVENTS_PAGE_BYTES)
    }

    /// Reserve room for one complete RPC-sized prompt and its chunk headers.
    pub(crate) fn handoff(
        &self,
        limit: u32,
    ) -> Result<(Vec<AgentEvent>, Vec<AgentEvent>), EventLogError> {
        let initial_budget = dgc_protocol::MAX_MESSAGE_BYTES + MAX_EVENTS_PAGE_BYTES;
        let first_page = read_page_from(self, 0, limit, initial_budget)?;
        Ok((first_page, self.tail(limit, None)?))
    }

    /// Internal review needs the complete latest turn even if the start
    /// falls outside an RPC page. Scan both retained generations once,
    /// keeping the normal page for the original attempt's report.
    pub(crate) fn review_tail(&self) -> Result<Vec<AgentEvent>, EventLogError> {
        let mut events = Vec::new();
        let mut bytes = 0;
        let mut started = false;
        let mut done = false;
        for path in [&self.current, &self.rotated] {
            for_each_event_reverse(path, &self.agent_id, u64::MAX, |event, len| {
                started |= matches!(event.kind, EventKind::TurnStarted);
                bytes += len + 1;
                events.push(event);
                done = started
                    && (events.len() >= dgc_protocol::methods::MAX_EVENTS_LIMIT as usize
                        || bytes >= MAX_EVENTS_PAGE_BYTES);
                !done
            })?;
            if done {
                break;
            }
        }
        events.reverse();
        Ok(events)
    }

    pub(crate) fn tail(
        &self,
        limit: u32,
        before: Option<u64>,
    ) -> Result<Vec<AgentEvent>, EventLogError> {
        read_tail_from(self, limit, before).map(|(events, _)| events)
    }
}

impl EventLog {
    /// Open (creating if needed) the log in `agent_dir` for `agent_id`,
    /// restoring the last sequence number from existing files.
    pub fn open(
        agent_dir: &Path,
        agent_id: AgentId,
        max_bytes: u64,
    ) -> Result<Self, EventLogError> {
        ensure_private_dir(agent_dir).map_err(|e| io_error(agent_dir, e))?;
        let history = EventHistory::in_dir(agent_dir, agent_id);
        let current_path = &history.current;

        let mut file = open_append(current_path)?;
        let mut size = file
            .metadata()
            .map_err(|e| io_error(current_path, e))?
            .len();
        if size > 0 && !ends_with_newline(&mut file, size, current_path)? {
            // A crash mid-write left a partial line; terminate it so the next
            // event starts on its own line.
            file.write_all(b"\n")
                .map_err(|e| io_error(current_path, e))?;
            size += 1;
        }

        let last_seq = match last_seq_in(current_path, &history.agent_id)? {
            Some(seq) => seq,
            None => last_seq_in(&history.rotated, &history.agent_id)?.unwrap_or(0),
        };
        Ok(Self {
            active_turn: None,
            history,
            max_bytes,
            last_seq,
            file,
            size,
            reopen_pending: false,
            needs_newline: false,
        })
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub(crate) fn sequence_after(&self, count: u64) -> Result<u64, EventLogError> {
        self.last_seq
            .checked_add(count)
            .ok_or(EventLogError::SequenceExhausted)
    }

    /// Stamp `kind` with the next sequence number and the current time, append
    /// it as one line, and return the stored event.
    pub fn append(&mut self, kind: EventKind) -> Result<AgentEvent, EventLogError> {
        self.append_for(kind, None)
    }

    pub(crate) fn append_for(
        &mut self,
        kind: EventKind,
        turn_id: Option<TurnId>,
    ) -> Result<AgentEvent, EventLogError> {
        if !permission_matches(&kind, &self.history.agent_id) {
            return Err(EventLogError::PermissionAgentMismatch);
        }
        let seq = self.sequence_after(1)?;
        let turn_id = turn_id.or_else(|| self.active_turn.clone());
        match kind {
            EventKind::TurnStarted => self.active_turn = turn_id.clone(),
            EventKind::TurnCompleted { .. } => self.active_turn = None,
            _ => {}
        }
        let event = AgentEvent {
            turn_id,
            agent_id: self.history.agent_id.clone(),
            seq,
            at: now_rfc3339(),
            kind,
        };
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        let len = line.len() as u64;

        if self.reopen_pending || (self.size > 0 && self.size + len > self.max_bytes) {
            self.rotate_with(open_append)?;
        }
        match write_line(&mut self.file, self.size, self.needs_newline, &line) {
            Ok(written) => {
                self.needs_newline = false;
                self.size += written;
            }
            Err(failure) => {
                self.needs_newline = failure.dirty;
                return Err(io_error(&self.history.current, failure.source));
            }
        }
        self.last_seq = event.seq;
        Ok(event)
    }

    /// Publish recovery events together. If recovery itself is interrupted,
    /// either the original two generations or all the cancellations survive.
    /// Consume the old handle because rename may succeed even on a sync error.
    pub(crate) fn commit_recovery(
        mut self,
        events: &[AgentEvent],
    ) -> Result<(), crate::store::StoreError> {
        crate::store::write_recovery_atomic(&self.history.current, |file| {
            self.file.rewind()?;
            if io::copy(&mut self.file, file)? != self.size {
                return Err(io::Error::other("event log changed during recovery"));
            }
            let mut writer = BufWriter::new(file);
            for event in events {
                serde_json::to_writer(&mut writer, event)?;
                writer.write_all(b"\n")?;
            }
            writer.flush()
        })
    }

    /// Events with `seq > since_seq`, ascending, at most `limit`, reading the
    /// rotated generation before the current file. The page stops before its
    /// serialized JSON array would exceed [`MAX_EVENTS_PAGE_BYTES`] but always
    /// holds at least one event when any is left, so a short page does not
    /// mean the end: callers page on until an empty page.
    pub fn read_page(&self, since_seq: u64, limit: u32) -> Result<Vec<AgentEvent>, EventLogError> {
        self.history.page(since_seq, limit)
    }

    /// The newest events in ascending sequence order, up to `n` and the
    /// same byte budget as a forward page. Always keep the newest event if
    /// it alone exceeds the budget.
    pub fn read_tail(&self, n: u32) -> Result<Vec<AgentEvent>, EventLogError> {
        self.read_tail_with_bytes(n).map(|(events, _)| events)
    }

    /// Return the number of file bytes read as well, for tests.
    #[doc(hidden)]
    pub fn read_tail_with_bytes(&self, n: u32) -> Result<(Vec<AgentEvent>, u64), EventLogError> {
        read_tail_from(&self.history, n, None)
    }

    /// Find unanswered requests since the latest turn marker. Read at most
    /// `MAX_EVENTS_PAGE_BYTES` of file data across both retained generations,
    /// including malformed lines, and return requests in log order.
    pub(crate) fn unresolved_permissions(&self) -> Result<Vec<PermissionId>, EventLogError> {
        let mut remaining = MAX_EVENTS_PAGE_BYTES as u64;
        let mut reached_turn = false;
        let mut resolved = HashSet::new();
        let mut unanswered = Vec::new();
        for path in [&self.history.current, &self.history.rotated] {
            remaining -=
                for_each_event_reverse(path, &self.history.agent_id, remaining, |event, _| {
                    match event.kind {
                        EventKind::TurnStarted => reached_turn = true,
                        EventKind::PermissionResolved { id, .. } => {
                            resolved.insert(id);
                        }
                        EventKind::PermissionRequested { permission }
                            if !resolved.contains(&permission.id) =>
                        {
                            unanswered.push(permission.id);
                        }
                        _ => {}
                    }
                    !reached_turn
                })?;
            if reached_turn || remaining == 0 {
                break;
            }
        }
        unanswered.reverse();
        Ok(unanswered)
    }

    /// Rotate the current file away and reopen a fresh one with `open`. State
    /// changes only after each step succeeds, so a failed reopen is retried by
    /// the next call without renaming again.
    fn rotate_with(
        &mut self,
        open: impl FnOnce(&Path) -> Result<File, EventLogError>,
    ) -> Result<(), EventLogError> {
        if !self.reopen_pending {
            // rename(2) replaces an existing events.1.jsonl without following it.
            fs::rename(&self.history.current, &self.history.rotated)
                .map_err(|e| io_error(&self.history.current, e))?;
            self.reopen_pending = true;
        }
        self.file = open(&self.history.current)?;
        self.size = 0;
        self.reopen_pending = false;
        self.needs_newline = false;
        Ok(())
    }
}

/// A log file that can be cut back to a known length.
trait LogFile: Write {
    fn truncate_to(&mut self, len: u64) -> io::Result<()>;
}

impl LogFile for File {
    fn truncate_to(&mut self, len: u64) -> io::Result<()> {
        // Works under O_APPEND: later writes land at the new end.
        self.set_len(len)
    }
}

#[derive(Debug)]
struct WriteFailure {
    source: io::Error,
    /// A partial line may remain on disk (truncation failed too).
    dirty: bool,
}

/// Write `line` (preceded by a newline when `needs_newline`) in one `write_all`
/// plus flush and return the bytes written. On failure, cut the file back to
/// `good_size` so no partial line stays; if even that fails, the caller must
/// isolate the leftovers with a newline on the next write.
fn write_line<F: LogFile>(
    file: &mut F,
    good_size: u64,
    needs_newline: bool,
    line: &[u8],
) -> Result<u64, WriteFailure> {
    let mut buf;
    let data = if needs_newline {
        buf = Vec::with_capacity(line.len() + 1);
        buf.push(b'\n');
        buf.extend_from_slice(line);
        &buf[..]
    } else {
        line
    };
    match file.write_all(data).and_then(|()| file.flush()) {
        Ok(()) => Ok(data.len() as u64),
        Err(source) => {
            let dirty = match file.truncate_to(good_size) {
                Ok(()) => false,
                Err(e) => {
                    tracing::warn!(kind = ?e.kind(), "cannot truncate event log after failed write");
                    true
                }
            };
            Err(WriteFailure { source, dirty })
        }
    }
}

fn read_page_from(
    history: &EventHistory,
    since_seq: u64,
    limit: u32,
    byte_budget: usize,
) -> Result<Vec<AgentEvent>, EventLogError> {
    let limit = limit as usize;
    let mut page = Vec::new();
    if limit == 0 {
        return Ok(page);
    }
    // `[` + `]`, then each event's line plus a separating comma.
    let mut bytes = 2usize;
    let mut full = false;
    for path in [&history.rotated, &history.current] {
        for_each_event(path, &history.agent_id, since_seq, |event, line_len| {
            if event.seq <= since_seq {
                return true;
            }
            let cost = line_len + usize::from(!page.is_empty());
            if !page.is_empty() && bytes + cost > byte_budget {
                full = true;
                return false;
            }
            bytes += cost;
            page.push(event);
            full = page.len() >= limit;
            !full
        })?;
        if full {
            break;
        }
    }
    Ok(page)
}

fn read_tail_from(
    history: &EventHistory,
    n: u32,
    before: Option<u64>,
) -> Result<(Vec<AgentEvent>, u64), EventLogError> {
    let mut page = Vec::new();
    if n == 0 {
        return Ok((page, 0));
    }
    let mut bytes_read = 0;
    let mut page_bytes = 2;
    let mut full = false;
    for path in [&history.current, &history.rotated] {
        bytes_read +=
            for_each_event_reverse(path, &history.agent_id, u64::MAX, |event, line_len| {
                if before.is_some_and(|seq| event.seq >= seq) {
                    return true;
                }
                let cost = line_len + usize::from(!page.is_empty());
                if !page.is_empty() && page_bytes + cost > MAX_EVENTS_PAGE_BYTES {
                    full = true;
                    return false;
                }
                page_bytes += cost;
                page.push(event);
                full = page.len() == n as usize || page_bytes >= MAX_EVENTS_PAGE_BYTES;
                !full
            })?;
        if full {
            break;
        }
    }
    page.reverse();
    Ok((page, bytes_read))
}

fn open_append(path: &Path) -> Result<File, EventLogError> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| io_error(path, e))
}

fn ends_with_newline(file: &mut File, size: u64, path: &Path) -> Result<bool, EventLogError> {
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(size - 1))
        .and_then(|_| file.read_exact(&mut last))
        .map_err(|e| io_error(path, e))?;
    // O_APPEND writes always go to the end regardless of the read position.
    Ok(last[0] == b'\n')
}

/// Sequence number of the last valid line in `path`, if the file exists and has one.
fn last_seq_in(path: &Path, agent_id: &AgentId) -> Result<Option<u64>, EventLogError> {
    let mut last = None;
    for_each_event_reverse(path, agent_id, u64::MAX, |event, _| {
        last = Some(event.seq);
        false
    })?;
    Ok(last)
}

fn open_read(path: &Path) -> Result<Option<File>, EventLogError> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path, e)),
    }
}

fn permission_matches(kind: &EventKind, agent_id: &AgentId) -> bool {
    !matches!(kind, EventKind::PermissionRequested { permission }
        if permission.agent_id != *agent_id)
}

/// A copied line may parse correctly while describing a different agent.
/// Apply the same check to cursor probes, replay and restart recovery.
fn decode_event(line: &[u8], agent_id: &AgentId) -> Option<AgentEvent> {
    let event: AgentEvent = serde_json::from_slice(line).ok()?;
    if event.agent_id != *agent_id || !permission_matches(&event.kind, agent_id) {
        return None;
    }
    Some(event)
}

/// Visit valid events from the end of one file, returning the bytes read.
/// Ignore a line cut off when the byte limit is reached.
fn for_each_event_reverse(
    path: &Path,
    agent_id: &AgentId,
    byte_limit: u64,
    mut f: impl FnMut(AgentEvent, usize) -> bool,
) -> Result<u64, EventLogError> {
    let Some(mut file) = open_read(path)? else {
        return Ok(0);
    };
    let mut offset = file.seek(SeekFrom::End(0)).map_err(|e| io_error(path, e))?;
    let end = offset;
    let lower = end.saturating_sub(byte_limit);
    let mut block = vec![0; TAIL_BLOCK_BYTES];
    // Keep a line spanning blocks in reverse byte order until its start is
    // found. Each fragment is appended once, even for very long lines.
    let mut suffix = Vec::new();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    while offset > lower {
        let block_start = offset.saturating_sub(TAIL_BLOCK_BYTES as u64).max(lower);
        let bytes = &mut block[..(offset - block_start) as usize];
        file.seek(SeekFrom::Start(block_start))
            .and_then(|_| file.read_exact(bytes))
            .map_err(|e| io_error(path, e))?;
        let mut line_end = offset;
        offset = block_start;
        for part in bytes.rsplit(|&byte| byte == b'\n') {
            let start = line_end - part.len() as u64;
            if start == offset && offset > 0 {
                suffix.extend(part.iter().rev());
                break;
            }
            let line = if suffix.is_empty() {
                part
            } else {
                suffix.extend(part.iter().rev());
                suffix.reverse();
                &suffix
            }
            .trim_ascii();
            if !line.is_empty() {
                match decode_event(line, agent_id) {
                    Some(event) => {
                        if !f(event, line.len()) {
                            return Ok(end - offset);
                        }
                    }
                    None => {
                        tracing::warn!(file = %name, offset = start, "skipping corrupt event log line")
                    }
                }
            }
            suffix.clear();
            line_end = start.saturating_sub(1);
        }
    }
    Ok(end - offset)
}

/// Skip a prefix only when a decoded event establishes a lower bound.
/// Leave at most a short sequential scan in the common case. A malformed
/// probe falls back to the last safe boundary, preserving corrupt-line handling.
fn seek_page(reader: &mut BufReader<File>, agent_id: &AgentId, since: u64) -> io::Result<()> {
    let mut lower = 0;
    let mut upper = reader.get_ref().metadata()?.len();
    let mut line = Vec::new();
    while upper.saturating_sub(lower) > 16 * 1024 {
        let middle = lower + (upper - lower) / 2;
        reader.seek(SeekFrom::Start(middle))?;
        reader.skip_until(b'\n')?;
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            upper = middle;
            continue;
        }
        let Some(event) = decode_event(&line, agent_id) else {
            break;
        };
        if event.seq <= since {
            lower = reader.stream_position()?;
            if event.seq == since {
                break;
            }
        } else {
            upper = middle;
        }
    }
    reader.seek(SeekFrom::Start(lower))?;
    Ok(())
}

/// Call `f` for each valid event in `path` (with the byte length of its
/// trimmed line, which is its serialized size), in file order, until it
/// returns false. A missing file is empty; a symlink is an error.
fn for_each_event(
    path: &Path,
    agent_id: &AgentId,
    since: u64,
    mut f: impl FnMut(AgentEvent, usize) -> bool,
) -> Result<(), EventLogError> {
    let Some(file) = open_read(path)? else {
        return Ok(());
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut reader = BufReader::new(file);
    // Probe complete lines on this handle only. Appends have increasing seq
    // and a rotation never invalidates offsets within an open file.
    if since > 0 {
        seek_page(&mut reader, agent_id, since).map_err(|e| io_error(path, e))?;
    }
    let mut buf = Vec::new();
    let mut line_no = 0usize;
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| io_error(path, e))?;
        if n == 0 {
            return Ok(());
        }
        line_no += 1;
        let line = buf.trim_ascii();
        if line.is_empty() {
            continue;
        }
        match decode_event(line, agent_id) {
            Some(event) => {
                if !f(event, line.len()) {
                    return Ok(());
                }
            }
            None => {
                tracing::warn!(file = %name, line = line_no, "skipping corrupt event log line")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_history_interrupted_replacement_leaves_both_generations_intact() {
        let dir = tempfile::tempdir().unwrap();
        let id = AgentId::generate();
        let mut log = EventLog::open(dir.path(), id.clone(), 1).unwrap();
        let start = log.append(EventKind::TurnStarted).unwrap();
        let last = log
            .append(EventKind::StateChanged {
                state: dgc_protocol::model::AgentState::WaitingPermission,
            })
            .unwrap();
        let result = crate::store::write_recovery_atomic(&log.history.current, |file| {
            log.file.rewind()?;
            io::copy(&mut log.file, file)?;
            file.write_all(b"{\"partial\":")?;
            Err(io::Error::other("injected recovery write failure"))
        });
        assert!(result.is_err());
        drop(log);
        let log = EventLog::open(dir.path(), id, 1).unwrap();
        assert_eq!(log.read_tail(10).unwrap(), [start, last]);
        assert_eq!(log.last_seq(), 2);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn paging_seek_matches_full_scan_with_gaps_rotation_and_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let agent_id = AgentId::generate();
        let history = EventHistory::open(dir.path(), agent_id.clone()).unwrap();
        let mut expected = Vec::new();
        for (path, range) in [(&history.rotated, 1..431), (&history.current, 431..934)] {
            let mut f = File::create(path).unwrap();
            for i in range {
                if i % 37 == 0 {
                    writeln!(f, "broken").unwrap();
                    continue;
                }
                let e = AgentEvent {
                    agent_id: agent_id.clone(),
                    turn_id: None,
                    seq: i * 2,
                    at: "now".into(),
                    kind: EventKind::AssistantText {
                        text: "x".repeat((i % 13 * 75) as usize),
                        final_: false,
                    },
                };
                writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
                expected.push(e);
            }
        }
        for since in [
            0, 1, 2, 344, 359, 855, 860, 861, 862, 1311, 1852, 1866, 9999,
        ] {
            let want: Vec<_> = expected
                .iter()
                .filter(|e| e.seq > since)
                .take(19)
                .cloned()
                .collect();
            assert_eq!(history.page(since, 19).unwrap(), want, "since {since}");
        }
    }

    /// In-memory log file whose writes can fail after a short write.
    struct FakeFile {
        data: Vec<u8>,
        /// Accept at most this many more bytes, then fail with ENOSPC.
        budget: usize,
        truncate_fails: bool,
    }

    impl FakeFile {
        fn new(data: &[u8], budget: usize, truncate_fails: bool) -> Self {
            Self {
                data: data.to_vec(),
                budget,
                truncate_fails,
            }
        }
    }

    impl Write for FakeFile {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.budget == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let n = buf.len().min(self.budget);
            self.data.extend_from_slice(&buf[..n]);
            self.budget -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl LogFile for FakeFile {
        fn truncate_to(&mut self, len: u64) -> io::Result<()> {
            if self.truncate_fails {
                return Err(io::Error::other("truncate refused"));
            }
            self.data.truncate(len as usize);
            Ok(())
        }
    }

    #[test]
    fn short_write_is_truncated_away() {
        let good = b"{\"a\":1}\n";
        let mut file = FakeFile::new(good, 5, false);
        let failure = write_line(&mut file, good.len() as u64, false, b"{\"b\":2}\n")
            .expect_err("write must fail");
        assert!(!failure.dirty);
        assert_eq!(file.data, good, "partial bytes must be removed");

        // Space returns: the next write lands cleanly after the good line.
        file.budget = usize::MAX;
        let n = write_line(&mut file, good.len() as u64, false, b"{\"c\":3}\n").expect("write");
        assert_eq!(n, 8);
        assert_eq!(file.data, b"{\"a\":1}\n{\"c\":3}\n");
    }

    #[test]
    fn failed_truncate_marks_dirty_and_next_write_isolates_leftovers() {
        let good = b"{\"a\":1}\n";
        let mut file = FakeFile::new(good, 5, true);
        let failure = write_line(&mut file, good.len() as u64, false, b"{\"b\":2}\n")
            .expect_err("write must fail");
        assert!(failure.dirty);
        assert_eq!(file.data.len(), good.len() + 5, "partial bytes remain");

        file.budget = usize::MAX;
        let n = write_line(&mut file, good.len() as u64, true, b"{\"c\":3}\n").expect("write");
        assert_eq!(n, 9, "newline prefix is counted");
        let text = String::from_utf8(file.data).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "{\"a\":1}");
        assert_eq!(lines[2], "{\"c\":3}", "new event is on its own line");
    }

    #[test]
    fn failed_reopen_is_retried_without_renaming_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut log = EventLog::open(dir.path(), AgentId::generate(), 1 << 20).expect("open");
        log.append(EventKind::TurnStarted).expect("append");

        let err = log
            .rotate_with(|_| {
                Err(EventLogError::Serialize(serde::de::Error::custom(
                    "injected",
                )))
            })
            .expect_err("reopen must fail");
        assert!(matches!(err, EventLogError::Serialize(_)));
        assert!(log.reopen_pending);
        assert!(dir.path().join(ROTATED_FILE).exists());

        // The next append retries only the reopen and then succeeds.
        let ev = log.append(EventKind::TurnStarted).expect("append");
        assert_eq!(ev.seq, 2);
        assert!(!log.reopen_pending);
        let seqs: Vec<u64> = log
            .read_page(0, 10)
            .expect("read")
            .iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(seqs, vec![1, 2]);
        let rotated = fs::read_to_string(dir.path().join(ROTATED_FILE)).expect("rotated");
        let current = fs::read_to_string(dir.path().join(CURRENT_FILE)).expect("current");
        assert_eq!(rotated.lines().count(), 1);
        assert_eq!(current.lines().count(), 1);
    }

    #[test]
    fn truncate_works_on_real_append_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(CURRENT_FILE);
        let mut file = open_append(&path).expect("open");
        file.write_all(b"good\npartial").expect("write");
        file.truncate_to(5).expect("truncate");
        file.write_all(b"next\n").expect("write");
        assert_eq!(fs::read(&path).expect("read"), b"good\nnext\n");
    }
}
