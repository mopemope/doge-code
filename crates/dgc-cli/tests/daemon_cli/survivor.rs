use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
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

fn foreground(env: &TestEnv) -> ChildGuard {
    ChildGuard(
        command(env, &["daemon", "run"])
            .stdout(Stdio::null())
            .stderr(fs::File::create(env.dir.path().join("foreground.log")).expect("daemon log"))
            .spawn()
            .expect("start foreground daemon"),
    )
}

fn wait_for_daemon(env: &TestEnv, daemon: &mut ChildGuard) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("create client runtime");
    until("foreground daemon did not answer", || {
        assert!(
            daemon.0.try_wait().expect("poll daemon").is_none(),
            "daemon exited"
        );
        runtime
            .block_on(dgc_client::Client::connect(&env.paths))
            .is_ok_and(|client| client.daemon_pid() == daemon.0.id())
    });
}

fn stop_daemon(env: &TestEnv, daemon: &mut ChildGuard) {
    assert_success(&run(env, &["daemon", "stop"]));
    until("foreground daemon did not exit", || {
        daemon
            .0
            .try_wait()
            .expect("poll daemon")
            .is_some_and(|status| status.success())
    });
}

fn generation_path(env: &TestEnv) -> std::path::PathBuf {
    env.paths.state_dir.join("run/generation.jsonl")
}

fn generation(env: &TestEnv) -> String {
    fs::read_to_string(generation_path(env)).expect("generation file")
}

#[cfg(target_os = "linux")]
fn write_generation(env: &TestEnv, entry: Value, clean: bool) {
    let path = generation_path(env);
    fs::create_dir_all(path.parent().expect("generation directory")).expect("mkdir generation dir");
    let header = json!({
        "generation": "48239fc89d8447a49ffef03830213205",
        "pid": std::process::id(),
        "started": 1,
        "cgroup": null,
        "clean": false
    });
    let clean = if clean { "{\"clean\":true}\n" } else { "" };
    let data = format!("{header}\n{entry}\n{clean}");
    fs::write(&path, data).expect("write synthetic generation");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .expect("private generation record");
}

#[cfg(target_os = "linux")]
fn linux_process(pid: i32) -> Option<(u64, bool)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_ascii_whitespace();
    let alive = !matches!(fields.next()?, "Z" | "X" | "x");
    let started = fields.nth(18)?.parse().ok()?;
    Some((started, alive))
}

#[cfg(target_os = "linux")]
struct ObservedProcess {
    pid: i32,
    started: u64,
}

#[cfg(target_os = "linux")]
impl ObservedProcess {
    fn from_file(path: &Path) -> Self {
        let mut pid = None;
        until("child did not publish a PID", || {
            pid = fs::read_to_string(path)
                .ok()
                .and_then(|text| text.strip_suffix('\n')?.parse().ok());
            pid.is_some()
        });
        let pid = pid.expect("child PID");
        let (started, alive) = linux_process(pid).expect("live child identity");
        assert!(alive, "child already exited");
        Self { pid, started }
    }

    fn alive(&self) -> bool {
        linux_process(self.pid) == Some((self.started, true))
    }
}

#[cfg(target_os = "linux")]
impl Drop for ObservedProcess {
    fn drop(&mut self) {
        if self.alive() {
            // SAFETY: this identifies the observed test child by PID and start time.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            until("test child survived cleanup", || !self.alive());
        }
    }
}

#[cfg(target_os = "linux")]
fn sleeping_child(own_group: bool) -> (ChildGuard, i32, u64) {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("/bin/sleep");
    command.arg("60");
    if own_group {
        command.process_group(0);
    }
    let child = ChildGuard(command.spawn().expect("spawn unrelated sleep"));
    let pid = i32::try_from(child.0.id()).expect("sleep PID");
    let (started, alive) = linux_process(pid).expect("read sleep identity");
    assert!(alive);
    (child, pid, started)
}

#[cfg(target_os = "linux")]
#[test]
fn startup_stops_previous_generation_process_groups() {
    let env = TestEnv::new();
    let project = env.dir.path().join("project");
    fs::create_dir(&project).expect("project directory");
    let fixture = env.dir.path().join("suspended.jsonl");
    fs::write(
        &fixture,
        concat!(
            "// Synthetic Claude turn that stays active even after daemon SIGKILL.\n",
            "{\"expect\":{\"type\":\"control_request\",\"request_id\":\"${ANY}\"}}\n",
            "{\"capture\":\"init\",\"path\":\"/request_id\"}\n",
            "{\"send\":{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"${init}\",\"response\":{}}}}\n",
            "{\"expect\":{\"type\":\"user\"}}\n",
            "{\"send\":{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"synthetic-suspended\"}}\n",
            "{\"sleep_ms\":60000}\n"
        ),
    )
    .expect("write suspended provider fixture");
    write_provider(
        &env,
        &format!(
            "if [ \"$1\" != --version ]; then printf '%s\\n' \"$$\" > '{}/provider.pid'; fi",
            project.display()
        ),
        &fixture,
    );
    let mut daemon = foreground(&env);
    wait_for_daemon(&env, &mut daemon);
    let workspace = workspace(&env, &project);
    start_script(
        &env,
        &project,
        &workspace,
        "printf '%s\\n' \"$$\" > script.pid; exec /bin/sleep 60",
    );
    let script = ObservedProcess::from_file(&project.join("script.pid"));
    assert_success(&run(
        &env,
        &[
            "run",
            "--workspace",
            &workspace,
            "--provider",
            "claude",
            "test",
        ],
    ));
    let provider = ObservedProcess::from_file(&project.join("provider.pid"));
    until("fake provider did not enter the turn", || {
        let listed = json_output(&run(&env, &["--json", "ls"]));
        listed["agents"]
            .as_array()
            .expect("agent list")
            .iter()
            .any(|agent| agent["provider_session_id"] == "synthetic-suspended")
    });
    daemon.0.kill().expect("SIGKILL daemon");
    daemon.0.wait().expect("reap crashed daemon");
    assert!(
        script.alive() && provider.alive(),
        "test requires surviving children"
    );

    let mut restarted = foreground(&env);
    wait_for_daemon(&env, &mut restarted);
    assert!(!script.alive(), "script survived daemon restart");
    assert!(!provider.alive(), "provider survived daemon restart");
    stop_daemon(&env, &mut restarted);
}

#[cfg(target_os = "linux")]
#[test]
fn startup_ignores_reused_pids() {
    let env = TestEnv::new();
    let (mut sleep, pid, started) = sleeping_child(true);
    write_generation(
        &env,
        json!({"add": {"pid": pid, "started": started + 1, "pgid": pid, "agent_id": null}}),
        false,
    );
    let mut daemon = foreground(&env);
    wait_for_daemon(&env, &mut daemon);
    assert!(sleep.0.try_wait().expect("poll unrelated sleep").is_none());
    assert!(
        !generation(&env).contains(&format!("\"pid\":{pid},")),
        "old record was not replaced"
    );
    stop_daemon(&env, &mut daemon);
}

#[test]
fn clean_shutdown_leaves_nothing_to_stop() {
    let env = TestEnv::new();
    let mut daemon = foreground(&env);
    wait_for_daemon(&env, &mut daemon);
    stop_daemon(&env, &mut daemon);
    let old = generation(&env);
    assert_eq!(old.lines().last(), Some("{\"clean\":true}"));

    #[cfg(target_os = "linux")]
    let (mut sleep, pid, started) = sleeping_child(true);
    #[cfg(target_os = "linux")]
    write_generation(
        &env,
        json!({"add": {"pid": pid, "started": started, "pgid": pid, "agent_id": null}}),
        true,
    );
    let mut restarted = foreground(&env);
    wait_for_daemon(&env, &mut restarted);
    #[cfg(target_os = "linux")]
    assert!(
        sleep.0.try_wait().expect("poll unrelated sleep").is_none(),
        "clean record was acted on"
    );
    assert_ne!(generation(&env).lines().next(), old.lines().next());
    stop_daemon(&env, &mut restarted);
}

#[cfg(target_os = "linux")]
#[test]
fn resume_refuses_while_previous_provider_survives() {
    let env = TestEnv::new();
    let project = env.dir.path().join("project");
    fs::create_dir(&project).expect("project directory");
    write_provider(&env, "", &common::scenario("claude_turn"));
    let mut daemon = foreground(&env);
    wait_for_daemon(&env, &mut daemon);
    let workspace = workspace(&env, &project);
    let output = run(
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
    assert_success(&output);
    let out = stdout(&output);
    let id = out.lines().next().expect("agent id").trim();
    until("agent did not become idle", || {
        json_output(&run(&env, &["--json", "show", id]))["state"] == "idle"
    });
    stop_daemon(&env, &mut daemon);

    // Inject a live provider identity whose old group no longer matches.
    // The successor must leave the process alone but guard this agent.
    let (mut provider, pid, started) = sleeping_child(false);
    write_generation(
        &env,
        json!({"add": {"pid": pid, "started": started, "pgid": pid, "agent_id": id}}),
        false,
    );
    let mut restarted = foreground(&env);
    wait_for_daemon(&env, &mut restarted);
    let output = run(&env, &["resume", id]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "resumed while the old provider lived"
    );
    assert!(
        stderr.contains(&format!(
            "a provider process from the previous daemon is still running (pid {pid})"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("{}", dgc_protocol::rpc::INVALID_STATE)),
        "{stderr}"
    );
    provider.0.kill().expect("stop synthetic survivor");
    provider.0.wait().expect("reap synthetic survivor");
    assert_success(&run(&env, &["resume", id]));
    stop_daemon(&env, &mut restarted);
}

#[test]
fn generation_file_is_private_and_never_follows_symlinks() {
    let env = TestEnv::new();
    let path = generation_path(&env);
    fs::create_dir_all(path.parent().expect("generation parent")).expect("mkdir run");
    let target = env.dir.path().join("unrelated");
    fs::write(&target, b"untouched").expect("unrelated file");
    symlink(&target, &path).expect("symlink generation path");
    let mut daemon = foreground(&env);
    until("daemon did not reject a symlink generation file", || {
        assert!(
            !env.paths.socket.exists(),
            "daemon bound a socket with a symlink generation file"
        );
        daemon
            .0
            .try_wait()
            .expect("poll daemon")
            .is_some_and(|status| !status.success())
    });
    assert_eq!(fs::read(&target).expect("unrelated file"), b"untouched");
    assert_eq!(fs::read_link(&path).expect("generation symlink"), target);
    fs::remove_file(&path).expect("remove symlink");
    let mut daemon = foreground(&env);
    wait_for_daemon(&env, &mut daemon);
    assert_eq!(
        fs::metadata(&path)
            .expect("generation file")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    stop_daemon(&env, &mut daemon);
}

#[test]
fn daemon_status_reports_containment() {
    let env = TestEnv::new();
    let mut daemon = foreground(&env);
    wait_for_daemon(&env, &mut daemon);
    let status = json_output(&run(&env, &["--json", "daemon", "status"]));
    let human = run(&env, &["daemon", "status"]);
    assert_success(&human);
    let human = stdout(&human);
    match status["containment"]["mode"].as_str() {
        Some("cgroup") => {
            assert!(status["containment"]["reason"].is_null());
            assert!(human.contains("containment: cgroup\n"));
        }
        Some("process_groups") => {
            let reason = status["containment"]["reason"]
                .as_str()
                .expect("fallback reason");
            assert!(human.contains(&format!("containment: process groups ({reason})")));
        }
        other => panic!("missing containment mode: {other:?}"),
    }
    stop_daemon(&env, &mut daemon);
}
