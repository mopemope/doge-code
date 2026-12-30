//! Local-only workspace reads. File content never reaches the daemon until
//! the user explicitly submits a draft.
use super::{
    AppState, Effect,
    desk::{Action, Desk},
    state::{Dialog, Focus},
};
use crate::output::escape_line;
use dgc_protocol::ids::{AgentId, RunId, WorkspaceId};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawFd, FromRawFd},
    },
    path::{Component, Path, PathBuf},
    process::Stdio,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadRequest {
    Tmux(Option<String>),
    List,
    File(String, usize),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    Opened,
    Paths(Vec<String>),
    Code {
        path: String,
        lines: Vec<String>,
        line: usize,
    },
    Image(String, String),
}
#[derive(Debug, Clone)]
pub(super) struct Target {
    pub workspace: WorkspaceId,
    pub root: PathBuf,
    pub agent: Option<AgentId>,
}

impl Target {
    pub(super) fn current(&self, state: &AppState) -> bool {
        super::update::cursor_workspace(state).as_ref() == Some(&self.workspace)
            && state.selected_agent_id() == self.agent
            && state.tree.workspace(&self.workspace).is_some_and(|w| {
                w.state == dgc_protocol::model::WorkspaceState::Active && w.path == self.root
            })
    }
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 4096
        && escape_line(s) == s
        && Path::new(s)
            .components()
            .all(|c| matches!(c,Component::Normal(v) if !v.eq_ignore_ascii_case(".git")))
}

pub(crate) fn regular(root: &Path, path: &str) -> io::Result<File> {
    open_regular(root, path, false)
}

/// Create a fresh local definition. Neither parent components nor the final
/// component can be followed through a symlink.
pub(super) fn new_workflow(path: &Path) -> io::Result<File> {
    let (root, relative) = if let Ok(rest) = path.strip_prefix("/") {
        (Path::new("/"), rest)
    } else {
        (Path::new("."), path.strip_prefix(".").unwrap_or(path))
    };
    let name = relative.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    if !name.ends_with(".toml") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    open_regular(root, name, true)
}

fn open_regular(root: &Path, path: &str, create: bool) -> io::Result<File> {
    if !valid(path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_DIRECTORY)
        .open(root)?;
    let mut parts = Path::new(path).iter().peekable();
    while let Some(part) = parts.next() {
        let name = CString::new(part.as_bytes())?;
        let access = if parts.peek().is_some() {
            libc::O_RDONLY | libc::O_DIRECTORY
        } else if create {
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL
        } else {
            libc::O_RDONLY
        };
        // SAFETY: each single component is terminated and the parent stays open.
        let fd = unsafe {
            libc::openat(
                file.as_raw_fd(),
                name.as_ptr(),
                flags | access,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful openat returned a new descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn preview(root: &Path, path: String, line: usize) -> Result<Page, &'static str> {
    let file = regular(root, &path).map_err(|_| "Need a regular workspace file, no symlinks")?;
    let size = file.metadata().map_err(|_| "Cannot stat file")?.len();
    let mut bytes = vec![];
    file.take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Read failed")?;
    let image = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("PNG")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("JPEG")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("WebP")
    } else {
        None
    };
    if let Some(kind) = image {
        return Ok(Page::Image(path, format!("{kind} · {size} bytes")));
    }
    if bytes.len() > 256 * 1024 || bytes.contains(&0) {
        return Err("Need UTF-8 up to 256 KiB or a PNG/JPEG/WebP");
    }
    let text = String::from_utf8(bytes).map_err(|_| "Need UTF-8 text")?;
    let lines: Vec<_> = text.lines().take(8193).map(str::to_owned).collect();
    if lines.len() > 8192 || line == 0 || line > lines.len() {
        return Err("Missing line or over 8192 lines");
    }
    Ok(Page::Code { path, lines, line })
}

async fn list(root: &Path) -> Result<Page, &'static str> {
    use tokio::io::AsyncReadExt;
    let mut cmd = tokio::process::Command::new("git");
    for (k, _) in std::env::vars_os() {
        if dgc_protocol::is_git_repository_env(k.as_encoded_bytes()) {
            cmd.env_remove(k);
        }
    }
    if root.is_symlink() || !root.join(".git").exists() {
        return Err("Select a Git workspace root");
    }
    let mut child = cmd
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Cannot run git")?;
    let mut data = vec![];
    child
        .stdout
        .take()
        .ok_or("Missing output")?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|_| "Cannot read paths")?;
    if data.len() > 1024 * 1024 {
        return Err("File list exceeds 1 MiB");
    }
    if !child.wait().await.is_ok_and(|s| s.success()) {
        return Err("Cannot list files");
    }
    let mut paths: Vec<_> = data
        .split(|b| *b == 0)
        .filter_map(|s| std::str::from_utf8(s).ok())
        .filter(|p| valid(p))
        .take(20001)
        .map(str::to_owned)
        .collect();
    if paths.len() > 20000 {
        return Err("Over 20000 paths");
    }
    paths.sort_unstable();
    paths.dedup();
    Ok(Page::Paths(paths))
}

pub(super) async fn load(root: PathBuf, read: ReadRequest) -> Result<Page, &'static str> {
    if crate::endpoint::remote() {
        return Err("Local only");
    }
    match read {
        ReadRequest::Tmux(path) => tmux(&root, path.as_deref()).await.map(|()| Page::Opened),
        ReadRequest::List => list(&root).await,
        ReadRequest::File(path, line) => {
            tokio::task::spawn_blocking(move || preview(&root, path, line))
                .await
                .map_err(|_| "Read failed")?
        }
    }
}

pub(super) fn request(form: &mut Desk, read: ReadRequest, fx: &mut Vec<Effect>) {
    let Some(target) = &form.target else {
        form.notice = Some("Local workspace required".into());
        return;
    };
    let token = RunId::generate();
    form.pending = Some(token.clone());
    form.notice = None;
    fx.push(Effect::ReadFiles(token, target.root.clone(), read));
}
pub(super) fn done(state: &mut AppState, token: RunId, result: Result<Page, String>) {
    let Some(Dialog::Desk(form)) = &mut state.dialog else {
        return;
    };
    if form.pending.as_ref() != Some(&token) {
        return;
    }
    form.pending = None;
    match result {
        Err(msg) => form.notice = Some(escape_line(&msg)),
        Ok(Page::Opened) => {
            state.close_dialog();
            state.set_notice("Opened tmux window");
        }
        Ok(page) => {
            form.input.take();
            form.offset = 0;
            form.anchor = None;
            form.selected = if let Page::Code { line, .. } = &page {
                line.saturating_sub(1)
            } else {
                0
            };
            form.action = Action::Files(page);
        }
    }
}

fn location(s: &str) -> Option<(String, usize)> {
    s.split_whitespace()
        .filter_map(|word| {
            let mut fields = word.trim_end_matches(':').split(':');
            let p = fields.next()?.trim_start_matches("./");
            let n = fields.next()?.parse::<usize>().ok()?;
            if let Some(column) = fields.next() {
                column.parse::<usize>().ok()?;
            }
            if fields.next().is_some()
                || n == 0
                || !valid(p)
                || p.trim_start_matches('[')
                    .bytes()
                    .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b'T'))
            {
                return None;
            }
            Some((p, n))
        })
        .max_by_key(|(p, _)| p.contains(['.', '/']))
        .map(|(p, n)| (p.to_owned(), n))
}

pub(super) fn enter(state: &mut AppState, index: usize, fx: &mut Vec<Effect>) {
    let Some(Dialog::Desk(form)) = &mut state.dialog else {
        return;
    };
    let quote = match &form.action {
        Action::Results(lines) => {
            if let Some((p, n)) = location(&lines[index]) {
                request(form, ReadRequest::File(p, n), fx)
            } else {
                form.notice = Some("Expected relative path:line[:column]".into())
            }
            return;
        }
        Action::Files(Page::Paths(paths)) => {
            if form.input.is_empty()
                && let Some((dir, _)) = paths[index]
                    .strip_prefix(&form.folder)
                    .and_then(|s| s.split_once('/'))
            {
                form.folder.push_str(dir);
                form.folder.push('/');
                form.selected = 0;
                form.offset = 0;
                return;
            }
            request(form, ReadRequest::File(paths[index].clone(), 1), fx);
            return;
        }
        Action::Files(Page::Code { path, lines, .. }) => {
            let mark = form.anchor.unwrap_or(index);
            let (lo, hi) = (mark.min(index), mark.max(index));
            let text = lines[lo..=hi].join("\n");
            if text.len() > 16384 {
                form.notice = Some("Select up to 16 KiB".into());
                return;
            }
            format!(
                "Excerpt from {path}:{}-{}\n{}",
                lo + 1,
                hi + 1,
                lines[lo..=hi]
                    .iter()
                    .map(|s| format!("> {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }
        Action::Files(Page::Image(path, details)) => format!(
            "Please inspect this workspace image ({details}): {}",
            serde_json::json!(path)
        ),
        _ => return,
    };
    let Some(target) = form.target.clone() else {
        return;
    };
    let Some(id) = target.agent else {
        form.notice = Some("Open from an agent to quote".into());
        return;
    };
    if state
        .selected_agent()
        .is_none_or(|a| a.id != id || a.workspace_id != target.workspace)
        || state
            .tree
            .workspace(&target.workspace)
            .is_none_or(|w| w.path != target.root)
    {
        state.set_error("Selection changed. Reopen files.".into());
        return;
    }
    state.close_dialog();
    state.bind_draft(&id);
    let mut draft = state.input.take();
    if !draft.is_empty() {
        draft.push('\n')
    }
    draft.push_str(&quote);
    state.input.set_text(&draft);
    state.focus = Focus::Input;
    state.set_notice("Added to draft. Review before sending.");
}

// Resolve executables before changing directories. Never evaluate $EDITOR
// as a shell fragment or search the selected repository via relative PATH.
pub(crate) fn executable(value: &std::ffi::OsStr) -> Result<PathBuf, &'static str> {
    use std::os::unix::fs::PermissionsExt;
    let p = Path::new(value);
    if p.is_absolute() {
        return Ok(p.to_owned());
    }
    if p.components().count() != 1 {
        return Err("Need a program name or absolute executable");
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|d| d.is_absolute())
        .map(|d| d.join(p))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or("Cannot resolve program. Use an absolute executable without arguments")
}

pub(crate) fn editor() -> Result<PathBuf, &'static str> {
    executable(
        &std::env::var_os("VISUAL")
            .or_else(|| std::env::var_os("EDITOR"))
            .unwrap_or_else(|| "vi".into()),
    )
}

pub(crate) async fn tmux(root: &Path, file: Option<&str>) -> Result<(), &'static str> {
    let safe = |p: &Path| {
        p.to_str()
            .is_some_and(|s| !s.contains(['#', ';']) && escape_line(s) == s)
    };
    if std::env::var_os("TMUX").is_none()
        || !safe(root)
        || !root.is_absolute()
        || root.is_symlink()
        || !root.is_dir()
    {
        return Err("Need an active tmux session and simple workspace path");
    }
    let mut cmd = tokio::process::Command::new(executable("tmux".as_ref())?);
    cmd.args(["new-window", "-c"]).arg(root);
    if let Some(path) = file {
        regular(root, path).map_err(|_| "Select a regular file")?;
        let editor = editor()?;
        let file = root.join(path);
        if !safe(&editor) || !safe(&file) {
            return Err("Unsupported tmux argument");
        }
        cmd.arg(editor).arg(file);
    }
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    if !status.is_ok_and(|s| s.success()) {
        return Err("Cannot start tmux window");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn m26_safe_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/foo"), "ok\nhello\n").unwrap();
        std::os::unix::fs::symlink("src", root.join("linked")).unwrap();
        std::os::unix::fs::symlink("src/foo", root.join("ref")).unwrap();
        for path in [
            "linked/foo",
            "ref",
            "../bad",
            "/dir",
            ".git/config",
            "src",
            "./foo",
            "src/\u{202e}foo",
        ] {
            assert!(regular(root, path).is_err(), "{path}");
        }
        assert!(location("--> ../outside:12:1").is_none());
        for stamp in [
            "12:34:56",
            "[12:34:56]",
            "2026-12-30T12:34:56Z",
            "2026-12-30T12:34:56",
        ] {
            assert_eq!(
                location(&format!("{stamp} --> src/lib.rs:91:4:")),
                Some(("src/lib.rs".into(), 91))
            );
            assert_eq!(location(stamp), None);
        }
        assert!(preview(root, "src/foo".into(), 3).is_err());
        assert!(matches!(
            preview(root, "src/foo".into(), 2).unwrap(),
            Page::Code { line: 2, .. }
        ));
        fs::write(root.join("pic"), b"\x89PNG\r\n\x1a\n...").unwrap();
        assert!(matches!(
            preview(root, "pic".into(), 1).unwrap(),
            Page::Image(..)
        ));
        fs::write(root.join("big"), vec![b'a'; 256 * 1024 + 1]).unwrap();
        assert!(preview(root, "big".into(), 1).is_err());
    }
}
