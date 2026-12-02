use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Write a shell fixture without opening a writable FD in the test process.
pub fn write_script(path: &Path, contents: &str, mode: u32) {
    // Keep this copy in sync with crates/dgc-daemon/tests/support/executable.rs.
    // A concurrent fork can keep a writable FD alive until exec even if the
    // parent closes it and the FD is close-on-exec. Executing the file while
    // that FD is open can fail with ETXTBSY. Only the writer subprocess opens
    // this file for writing, and it exits before any test executes it.
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            "umask 077; printf '%s' \"$1\" > \"$2\"",
            "sh",
            contents,
        ])
        .arg(path)
        .status()
        .expect("start shell fixture writer");
    assert!(status.success(), "write shell fixture: {status}");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod shell fixture");
}
