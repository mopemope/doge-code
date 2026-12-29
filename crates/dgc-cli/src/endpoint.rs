// CLI-only, installed once before dispatch. Never inherited by another process.
pub(crate) static FORWARDED: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub fn remote() -> bool {
    FORWARDED.get().is_some()
}

pub fn use_forward(path: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    dgc_client::check_daemon_start_allowed()?;
    if !path.is_absolute() {
        return Err("forwarded socket path must be absolute".into());
    }
    let socket = std::fs::symlink_metadata(&path)?;
    let dir = std::fs::symlink_metadata(path.parent().ok_or("missing parent directory")?)?;
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    if !socket.file_type().is_socket()
        || !dir.is_dir()
        || socket.uid() != uid
        || dir.uid() != uid
        || socket.mode() & 0o077 != 0
        || dir.mode() & 0o077 != 0
    {
        return Err("expected an owned, private Unix socket in an owned, private directory".into());
    }
    FORWARDED
        .set(std::fs::canonicalize(path)?)
        .map_err(|_| "already connected")?;
    Ok(())
}
