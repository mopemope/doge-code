use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::common::{self, TestEnv, assert_success, stdout};

const SUPERVISED_ERROR: &str = "dgc daemon is not running; supervised processes cannot start it";

fn command(env: &TestEnv, args: &[&str]) -> Command {
    let mut command = env.command(args);
    command
        .env("PATH", env.dir.path().join("bin"))
        .env_remove("DGC_SUPERVISED");
    command
}

fn run(env: &TestEnv, args: &[&str]) -> Output {
    command(env, args).output().expect("run dgc")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready() {
        assert!(Instant::now() < deadline, "{description}");
        sleep(Duration::from_millis(20));
    }
}

fn assert_refused(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "unexpected success: {}",
        stdout(output)
    );
    assert!(stderr.contains(SUPERVISED_ERROR), "{stderr}");
}

fn assert_never_started(env: &TestEnv) {
    assert!(!env.paths.socket.exists(), "daemon bound a socket");
    assert!(env.lock_pid().is_none(), "daemon wrote a lock PID");
}

#[test]
fn supervised_environment_does_not_autostart() {
    let env = TestEnv::new();
    let output = command(&env, &["ls"])
        .env("DGC_SUPERVISED", "1")
        .output()
        .expect("list agents");
    assert_refused(&output);
    assert_never_started(&env);
}

#[test]
fn daemon_start_refuses_supervised_environment() {
    for args in [
        ["daemon", "start"].as_slice(),
        &["daemon", "run"],
        &["daemon", "run", "--detach"],
    ] {
        let env = TestEnv::new();
        let mut child = ChildGuard(
            command(&env, args)
                .env("DGC_SUPERVISED", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("run daemon command"),
        );
        until("supervised daemon command did not exit", || {
            assert_never_started(&env);
            child.0.try_wait().expect("poll daemon command").is_some()
        });
        let mut stderr = String::new();
        std::io::Read::read_to_string(
            &mut child.0.stderr.take().expect("stderr pipe"),
            &mut stderr,
        )
        .expect("read daemon error");
        assert!(!child.0.wait().expect("wait for daemon command").success());
        assert!(stderr.contains(SUPERVISED_ERROR), "{args:?}: {stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn spawned_daemon_runs_from_root_without_repo_env() {
    let env = TestEnv::new();
    let output = command(&env, &["ls"])
        .current_dir(env.dir.path())
        .env("DGC_STATE_ROOT", ".")
        .env("GIT_DIR", "synthetic-git")
        .env("CLAUDECODE", "synthetic-claude")
        .env("DGC_WORKSPACE_ID", "synthetic-workspace")
        .env("DGC_SUPERVISED", "")
        .output()
        .expect("autostart daemon");
    assert_success(&output);
    let proc = format!("/proc/{}", env.lock_pid().expect("daemon lock PID"));
    assert_eq!(
        fs::read_link(format!("{proc}/cwd")).expect("daemon cwd"),
        Path::new("/")
    );
    let env_bytes = fs::read(format!("{proc}/environ")).expect("daemon environment");
    let vars: Vec<_> = env_bytes.split(|&byte| byte == 0).collect();
    for key in [
        b"GIT_DIR=".as_slice(),
        b"CLAUDECODE=",
        b"DGC_WORKSPACE_ID=",
        b"DGC_SUPERVISED=",
    ] {
        assert!(
            !vars.iter().any(|var| var.starts_with(key)),
            "{key:?} inherited"
        );
    }
    let path = format!("PATH={}", env.dir.path().join("bin").display());
    assert!(vars.contains(&path.as_bytes()), "PATH missing");
}

fn json_output(output: &Output) -> Value {
    assert_success(output);
    serde_json::from_str(&stdout(output)).expect("JSON result")
}

fn workspace(env: &TestEnv, project: &Path) -> String {
    let added = json_output(&run(
        env,
        &[
            "--json",
            "project",
            "add",
            project.to_str().expect("project path"),
        ],
    ));
    let created = json_output(&run(
        env,
        &[
            "--json",
            "workspace",
            "create",
            "--project",
            added["id"].as_str().expect("project id"),
        ],
    ));
    created["id"].as_str().expect("workspace id").to_owned()
}

fn write_provider(env: &TestEnv, setup: &str, scenario: &Path) {
    let bin = env.dir.path().join("bin");
    fs::create_dir(&bin).expect("fake-only PATH directory");
    let wrapper = format!(
        "#!/bin/sh\n{setup}\n\
         if [ \"$1\" = --version ]; then echo '{}'; exit 0; fi\n\
         DGC_FAKE_TIMEOUT_MS=60000 exec '{}' '{}' \"$@\"\n",
        common::CLAUDE_VERSION,
        common::fake_provider().display(),
        scenario.display(),
    );
    common::write_script(&bin.join("claude"), &wrapper, 0o700);
}

fn start_script(env: &TestEnv, project: &Path, workspace: &str, script: &str) {
    fs::write(
        project.join("dgc.json"),
        json!({"version": 1, "scripts": {"check": {"command": script}}}).to_string(),
    )
    .expect("write dgc.json");
    assert_success(&run(
        env,
        &["script", "trust", "--yes", "--workspace", workspace],
    ));
    assert_success(&run(
        env,
        &["script", "start", "check", "--workspace", workspace],
    ));
}

#[test]
fn supervised_children_receive_marker() {
    let env = TestEnv::new();
    let project = env.dir.path().join("project");
    fs::create_dir(&project).expect("project directory");
    write_provider(
        &env,
        &format!(
            "if [ \"$1\" = --version ]; then probe=probe; else probe=provider; fi\n\
             printf '%s\\n' \"$DGC_SUPERVISED\" > '{}/'\"$probe\"",
            project.display(),
        ),
        &common::scenario("claude_turn"),
    );
    let workspace = workspace(&env, &project);
    let agent = run(
        &env,
        &[
            "run",
            "--workspace",
            &workspace,
            "--provider",
            "claude",
            "test",
        ],
    );
    assert_success(&agent);
    start_script(
        &env,
        &project,
        &workspace,
        "printf '%s\\n' \"$DGC_SUPERVISED\" > script",
    );
    for kind in ["provider", "script", "probe"] {
        let path = project.join(kind);
        until("child did not reach its marker check", || {
            fs::read_to_string(&path).is_ok_and(|marker| marker.ends_with('\n'))
        });
        assert_eq!(
            fs::read_to_string(path).expect("child marker"),
            "1\n",
            "{kind} marker"
        );
    }
}
