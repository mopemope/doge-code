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

const SECTION: usize = 24 * 1024;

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
fn hash_files(root: &Path, names: &[String], mut hash: Sha256) -> io::Result<String> {
    let mut remaining = 32 * 1024 * 1024u64;
    for name in names {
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
        if io::copy(&mut file.take(meta.len() + 1), &mut hash)? != meta.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        remaining -= meta.len();
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(super) async fn capture(ws: &Workspace, base: &str, stat: bool) -> Result<Diff, RpcError> {
    tokio::time::timeout(GIT_TIMEOUT, collect(ws, base, stat))
        .await
        .map_err(|_| invalid("git review timed out"))?
}

async fn collect(ws: &Workspace, base: &str, stat: bool) -> Result<Diff, RpcError> {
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
        tokio::task::spawn_blocking(move || hash_files(&root, &files, hash))
            .await
            .ok()
            .and_then(Result::ok)
    };
    let [committed, staged, unstaged] = parts
        .try_into()
        .map_err(|_| invalid("missing diff section"))?;
    Ok(Diff {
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
