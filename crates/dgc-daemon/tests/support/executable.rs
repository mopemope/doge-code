use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Write a shell fixture without opening a writable FD in the test process.
pub fn write_script(path: &Path, contents: &str, mode: u32) {
    // A concurrent fork can keep a writable FD alive until exec even if the
    // parent closes it and the FD is close-on-exec. Only the writer subprocess
    // opens this file, and it has exited by the time any test executes it.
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
