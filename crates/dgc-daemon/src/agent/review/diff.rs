//! Hash the reviewed bytes, including the contents of untracked files.
//! Short previews are useful for reading, never for dispatch or verification.
use super::invalid;
use crate::{
    handoff::capture_git,
    workspace::{GIT_TIMEOUT, resolve_commit},
};
use dgc_protocol::{model::Workspace, review::Diff, rpc::RpcError};
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

const PAGE: usize = 24 * 1024;
const SECTION: usize = 8 * 1024 * 1024;

/// Slice only after computing the complete identity. Keep ordinary lines
/// together and split oversized ones on character boundaries.
pub(super) fn paginate(diff: &mut Diff, page: usize) -> Result<(), RpcError> {
    if page == 0 {
        return Err(invalid("pages start at one"));
    }
    for (index, field) in [&mut diff.committed, &mut diff.staged, &mut diff.unstaged]
        .into_iter()
        .enumerate()
    {
        let mut remaining = field.as_str();
        let mut row = diff.first_rows[index];
        let mut selected = String::new();
        let mut count = 0;
        while !remaining.is_empty() {
            let end = remaining.floor_char_boundary(PAGE.min(remaining.len()));
            let mut chunk = &remaining[..end];
            if end < remaining.len()
                && let Some(newline) = chunk.rfind('\n')
                && remaining[newline + 1..]
                    .find('\n')
                    .is_some_and(|n| n < PAGE)
            {
                chunk = &chunk[..=newline];
            }
            count += 1;
            if count == page {
                diff.first_rows[index] = row;
                selected.push_str(chunk);
            }
            row += chunk.bytes().filter(|&b| b == b'\n').count();
            remaining = &remaining[chunk.len()..];
        }
        diff.pages = diff.pages.max(count);
        *field = selected;
    }
    // Paths are atomic rows. The complete list was hashed before paging.
    let mut bytes = 0;
    let mut current = 1;
    let mut row = diff.first_rows[3] - 1;
    diff.untracked.retain(|path| {
        row += 1;
        if bytes + path.len() + 1 > PAGE && bytes != 0 {
            current += 1;
            bytes = 0;
        }
        if current == page && bytes == 0 {
            diff.first_rows[3] = row;
        }
        bytes += path.len() + 1;
        current == page
    });
    diff.pages = diff.pages.max(current);
    if page > diff.pages {
        return Err(invalid("diff page out of range"));
    }
    diff.page = page;
    Ok(())
}

async fn read(root: &Path, command: &str, args: &[&str]) -> Result<Vec<u8>, RpcError> {
    capture_git(root, command, args, SECTION + 1)
        .await
        .map_err(|_| invalid("Git review failed"))
}

fn hash_bytes(hash: &mut Sha256, data: &[u8]) {
    hash.update((data.len() as u64).to_le_bytes());
    hash.update(data);
}

// Pin the parent inside the checkout and reject symlink leaves and pipes.
fn hash_files(
    root: &Path,
    names: &[String],
    mut hash: Sha256,
    selected: Option<&str>,
) -> io::Result<(String, Option<String>)> {
    let mut preview = None;
    let mut remaining = 32 * 1024 * 1024u64;
    for name in names {
        let show = selected == Some(name.as_str());
        let path = Path::new(name);
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let dir = crate::script::file::open_cwd(root, parent).map_err(io::Error::other)?;
        let name = CString::new(
            path.file_name()
                .ok_or(io::ErrorKind::InvalidInput)?
                .as_bytes(),
        )?;
        // SAFETY: dir pins the verified parent and name is a single NUL-terminated component.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Successful openat handed us a fresh owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > remaining {
            return Err(io::ErrorKind::InvalidData.into());
        }
        use std::os::unix::fs::PermissionsExt;
        hash.update(meta.permissions().mode().to_le_bytes());
        hash.update(meta.len().to_le_bytes());
        let mut reader = file.take(meta.len() + 1);
        if show && meta.len() <= 24 * 1024 {
            let mut bytes = Vec::new();
            if reader.read_to_end(&mut bytes)? as u64 != meta.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            hash.update(&bytes);
            if !bytes.contains(&0) {
                preview = String::from_utf8(bytes).ok();
            }
        } else if io::copy(&mut reader, &mut hash)? != meta.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        remaining -= meta.len();
    }
    Ok((format!("{:x}", hash.finalize()), preview))
}

pub(in crate::agent) async fn capture(
    ws: &Workspace,
    base: &str,
    stat: bool,
) -> Result<Diff, RpcError> {
    capture_preview(ws, base, stat, None).await
}

pub(super) async fn capture_preview(
    ws: &Workspace,
    base: &str,
    stat: bool,
    selected: Option<&str>,
) -> Result<Diff, RpcError> {
    tokio::time::timeout(GIT_TIMEOUT, collect(ws, base, stat, selected))
        .await
        .map_err(|_| invalid("git review timed out"))?
}

async fn collect(
    ws: &Workspace,
    base: &str,
    stat: bool,
    selected: Option<&str>,
) -> Result<Diff, RpcError> {
    let root = &ws.path;
    if root.is_symlink() || read(root, "rev-parse", &["--show-prefix"]).await? != b"\n" {
        return Err(invalid("expected the workspace Git root"));
    }
    let base = resolve_commit(root, base).await?;
    let head = resolve_commit(root, "HEAD").await?;
    let git_dir = read(root, "rev-parse", &["--absolute-git-dir"]).await?;
    let branch = read(root, "rev-parse", &["--symbolic-full-name", "HEAD"]).await?;
    let mut complete = !ws.owned
        || ws
            .branch
            .as_ref()
            .is_some_and(|name| branch == format!("refs/heads/{name}\n").as_bytes());
    let mut hash = Sha256::new();
    for data in [
        ws.id.as_str().as_bytes(),
        base.as_bytes(),
        head.as_bytes(),
        &git_dir,
        &branch,
    ] {
        hash_bytes(&mut hash, data);
    }
    let mut truncated = false;
    let mut parts = Vec::new();
    for revisions in [
        vec![base.as_str(), head.as_str()],
        vec!["--cached", head.as_str()],
        vec![],
    ] {
        let mut args = vec![
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--full-index",
            "--ignore-submodules=none",
            "--submodule=short",
            if stat { "--stat" } else { "--binary" },
        ];
        args.extend(revisions);
        args.push("--");
        let mut raw = read(root, "diff", &args).await?;
        truncated |= raw.len() > SECTION;
        raw.truncate(SECTION);
        // Git only reports a dirty marker for edits inside a submodule.
        // Two different submodule edits can have identical parent patches.
        complete &= !raw
            .split(|b| *b == b'\n')
            .any(|line| line.starts_with(b"+Subproject commit ") && line.ends_with(b"-dirty"));
        hash_bytes(&mut hash, &raw);
        parts.push(String::from_utf8_lossy(&raw).into_owned());
    }
    let mut names = read(
        root,
        "ls-files",
        &["--others", "--exclude-standard", "-z", "--"],
    )
    .await?;
    // Bound the path vector even for a repository with millions of files.
    if let Some((end, _)) = names.iter().enumerate().filter(|(_, b)| **b == 0).nth(4095)
        && end + 1 < names.len()
    {
        truncated = true;
        names.truncate(end + 1);
    }
    if names.len() > SECTION {
        truncated = true;
        names.truncate(
            names[..SECTION]
                .iter()
                .rposition(|b| *b == 0)
                .map_or(0, |i| i + 1),
        );
    }
    hash_bytes(&mut hash, &names);
    let untracked: Vec<_> = names
        .split(|b| *b == 0)
        .filter(|b| !b.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let mut preview = None;
    let snapshot = if !complete
        || truncated
        || stat
        || untracked.len() > 1024
        || std::str::from_utf8(&names).is_err()
    {
        None
    } else {
        let root = root.clone();
        let files = untracked.clone();
        let selected = selected.map(str::to_owned);
        tokio::task::spawn_blocking(move || hash_files(&root, &files, hash, selected.as_deref()))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|(digest, body)| {
                preview = body;
                digest
            })
    };
    let [committed, staged, unstaged] = parts
        .try_into()
        .map_err(|_| invalid("missing diff section"))?;
    Ok(Diff {
        preview,
        page: 1,
        pages: 1,
        first_rows: [1; 4],
        workspace_id: ws.id.clone(),
        base,
        head,
        committed,
        staged,
        unstaged,
        untracked,
        truncated,
        snapshot,
    })
}

/// Match each Git patch to its literal path using Git's NUL-delimited order.
/// Never pass user paths back as Git options or pathspecs.
pub(super) async fn select_files(
    ws: &Workspace,
    diff: &mut Diff,
    file: Option<&str>,
) -> Result<(), RpcError> {
    if diff.truncated {
        return Err(invalid("cannot select files in an incomplete patch"));
    }
    let mut found = false;
    for (i, (field, revisions)) in [
        (
            &mut diff.committed,
            vec![diff.base.as_str(), diff.head.as_str()],
        ),
        (&mut diff.staged, vec!["--cached", diff.head.as_str()]),
        (&mut diff.unstaged, vec![]),
    ]
    .into_iter()
    .enumerate()
    {
        if field.is_empty() {
            continue;
        }
        let mut args = vec![
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=none",
            "--name-only",
            "-z",
        ];
        args.extend(revisions);
        args.push("--");
        let names = read(&ws.path, "diff", &args).await?;
        let names = std::str::from_utf8(&names).map_err(|_| invalid("non-UTF8 path"))?;
        if names.len() > SECTION || !names.ends_with('\0') {
            return Err(invalid("file list unavailable"));
        }
        let mut names = names.split_terminator('\0');
        let mut selected = String::new();
        let mut include = false;
        for (line_no, line) in field.split_inclusive('\n').enumerate() {
            if line.starts_with("diff --git ") {
                let name = names
                    .next()
                    .ok_or_else(|| invalid("file list changed or ambiguous"))?;
                include = file == Some(name);
                if include {
                    found = true;
                    diff.first_rows[i] = line_no + 1;
                }
                if file.is_none() {
                    if name.contains(['\r', '\n']) {
                        return Err(invalid("multiline path requires the full patch"));
                    }
                    selected.push_str(name);
                    selected.push('\n');
                }
            }
            if include {
                selected.push_str(line);
            }
        }
        if names.next().is_some() {
            return Err(invalid("file list changed or ambiguous"));
        }
        *field = selected;
    }
    if let Some(name) = file {
        if let Some(idx) = diff.untracked.iter().position(|p| p == name) {
            diff.first_rows[3] = idx + 1;
            found = true;
        }
        diff.untracked.retain(|p| p == name);
        if !found {
            return Err(invalid("path is not in the diff"));
        }
    }
    Ok(())
}
