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
        .env("GIT_CONFIG", "synthetic-config")
        .env("GIT_CONFIG_COUNT", "42")
        .env("GIT_CONFIG_KEY_42", "synthetic.key")
        .env("GIT_CONFIG_VALUE_42", "synthetic-value")
        .env("GIT_REPLACE_REF_BASE", "refs/synthetic/")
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
        b"GIT_CONFIG=",
        b"GIT_CONFIG_COUNT=",
        b"GIT_CONFIG_KEY_42=",
        b"GIT_CONFIG_VALUE_42=",
        b"GIT_REPLACE_REF_BASE=",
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

struct Foreground<'a>(
    Child,
    &'a TestEnv,
    #[cfg(target_os = "linux")] Option<cgroups::KnownCgroup>,
);

impl Drop for Foreground<'_> {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.2.is_none() {
            self.2 = cgroups::KnownCgroup::from_daemon(self.1, self.0.id());
        }
        if self.0.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        let _ = run(self.1, &["daemon", "stop"]);
        let _ = self.0.kill();
        let _ = self.0.wait();
        #[cfg(target_os = "linux")]
        if self.2.is_none() {
            self.2 = cgroups::KnownCgroup::from_daemon(self.1, self.0.id());
        }
    }
}

fn foreground(env: &TestEnv) -> Foreground<'_> {
    spawn_foreground(env, command(env, &["daemon", "run"]))
}

fn spawn_foreground(env: &TestEnv, mut command: Command) -> Foreground<'_> {
    Foreground(
        command
            .stdout(Stdio::null())
            .stderr(fs::File::create(env.dir.path().join("foreground.log")).expect("daemon log"))
            .spawn()
            .expect("start foreground daemon"),
        env,
        #[cfg(target_os = "linux")]
        None,
    )
}

fn wait_for_daemon(env: &TestEnv, daemon: &mut Foreground<'_>) {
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
    #[cfg(target_os = "linux")]
    {
        daemon.2 = cgroups::KnownCgroup::from_daemon(env, daemon.0.id());
    }
}

fn stop_daemon(env: &TestEnv, daemon: &mut Foreground<'_>) {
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
fn process_snapshot(pid: i32) -> Option<(u64, bool)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_ascii_whitespace();
    let alive = !matches!(fields.next()?, "Z" | "X" | "x");
    let started = fields.nth(18)?.parse().ok()?;
    Some((started, alive))
}

#[cfg(target_os = "macos")]
fn process_snapshot(pid: i32) -> Option<(u64, bool)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most size bytes to the live buffer.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: the full record was written.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid.cast_unsigned() {
        return None;
    }
    Some((
        info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        info.pbi_status != libc::SZOMB,
    ))
}

struct ObservedProcess {
    pid: i32,
    started: u64,
}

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
        let (started, alive) = process_snapshot(pid).expect("live child identity");
        assert!(alive, "child already exited");
        Self { pid, started }
    }

    fn alive(&self) -> bool {
        process_snapshot(self.pid) == Some((self.started, true))
    }
}

impl Drop for ObservedProcess {
    fn drop(&mut self) {
        if self.alive() {
            // SAFETY: this identifies the observed test child by PID and start time.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            until("test child survived cleanup", || !self.alive());
        }
    }
}

fn sleeping_child(own_group: bool) -> (ChildGuard, i32, u64) {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("/bin/sleep");
    command.arg("60");
    if own_group {
        command.process_group(0);
    }
    let child = ChildGuard(command.spawn().expect("spawn unrelated sleep"));
    let pid = i32::try_from(child.0.id()).expect("sleep PID");
    let (started, alive) = process_snapshot(pid).expect("read sleep identity");
    assert!(alive);
    (child, pid, started)
}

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
    // Force journal-based group recovery even if the original daemon used cgroups.
    #[cfg(target_os = "linux")]
    {
        let journal = generation(&env);
        let (header, records) = journal.split_once('\n').expect("generation header");
        let mut header: Value = serde_json::from_str(header).expect("header JSON");
        header["cgroup"] = Value::Null;
        fs::write(generation_path(&env), format!("{header}\n{records}"))
            .expect("inject process-group recovery");
    }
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

#[test]
fn startup_preserves_live_generation_owner() {
    let original = TestEnv::new();
    let project = original.dir.path().join("project");
    fs::create_dir(&project).expect("project directory");
    let mut owner = foreground(&original);
    wait_for_daemon(&original, &mut owner);
    let workspace = workspace(&original, &project);
    start_script(
        &original,
        &project,
        &workspace,
        "printf '%s\\n' \"$$\" > child.pid; exec /bin/sleep 60",
    );
    let script = ObservedProcess::from_file(&project.join("child.pid"));

    let second = TestEnv::new();
    let journal = generation_path(&second);
    fs::create_dir_all(journal.parent().expect("journal directory")).expect("create state dir");
    fs::copy(generation_path(&original), &journal).expect("copy generation metadata");
    let mut successor = foreground(&second);
    wait_for_daemon(&second, &mut successor);
    assert!(script.alive(), "live daemon's child was disturbed");
    assert!(
        fs::read_to_string(second.dir.path().join("foreground.log"))
            .expect("startup log")
            .contains("generation records belong to a live daemon")
    );
    stop_daemon(&second, &mut successor);
    stop_daemon(&original, &mut owner);
}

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
            "a process started by the previous daemon for this agent is still running (pid {pid})"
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
    let log = fs::read_to_string(env.dir.path().join("foreground.log")).expect("startup error");
    assert!(log.contains("generation.jsonl"), "{log}");
    assert!(!log.contains(&path.display().to_string()), "{log}");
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

#[cfg(target_os = "linux")]
mod cgroups {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;

    fn cgroup_of(pid: impl std::fmt::Display) -> Option<PathBuf> {
        let proc_path = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let path = proc_path
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))?;
        Some(Path::new("/sys/fs/cgroup").join(path))
    }

    fn try_cgroup(env: &TestEnv) -> Option<KnownCgroup> {
        let status = json_output(&run(env, &["--json", "daemon", "status"]));
        let containment = &status["containment"];
        if containment["mode"] != "cgroup" {
            let reason = containment["reason"].as_str().expect("fallback reason");
            if reason == "unsupported"
                && let Some(parent) = cgroup_of("self")
                && parent.join("cgroup.kill").exists()
            {
                let c_path = CString::new(parent.as_os_str().as_bytes()).expect("cgroup path");
                // SAFETY: c_path is a terminated string; access only checks permission.
                assert_ne!(
                    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) },
                    0,
                    "daemon reported unsupported although its own cgroup is writable"
                );
            }
            eprintln!("skipping cgroup operations: {reason}");
            return None;
        }
        let pid = u32::try_from(env.lock_pid().expect("daemon lock PID")).expect("positive PID");
        let group = KnownCgroup::from_daemon(env, pid).expect("recorded generation cgroup");
        assert_eq!(group.0.parent(), cgroup_of(pid).as_deref());
        Some(group)
    }

    pub(super) struct KnownCgroup(PathBuf);

    impl KnownCgroup {
        pub(super) fn from_daemon(env: &TestEnv, pid: u32) -> Option<Self> {
            let journal = fs::read_to_string(generation_path(env)).ok()?;
            let header: Value = serde_json::from_str(journal.lines().next()?).ok()?;
            if header["pid"].as_u64()? != u64::from(pid) {
                return None;
            }
            let path = PathBuf::from(header["cgroup"].as_str()?);
            let generation = header["generation"].as_str()?.as_bytes();
            let name = path.file_name()?.as_encoded_bytes().strip_prefix(b"dgc-")?;
            let relative = path.strip_prefix("/sys/fs/cgroup").ok()?;
            (name == generation
                && name.len() == 32
                && name
                    .iter()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
                && relative
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_))))
            .then_some(Self(path))
        }
    }

    impl Drop for KnownCgroup {
        fn drop(&mut self) {
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                match fs::remove_dir(&self.0) {
                    Ok(()) => return,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                    Err(error) if Instant::now() >= deadline => {
                        eprintln!("test cgroup cleanup: {}", error.kind());
                        return;
                    }
                    Err(_) => sleep(Duration::from_millis(20)),
                }
            }
        }
    }

    #[test]
    fn cgroup_contains_setsid_escapes() {
        assert_setsid_cleanup(false);
    }

    #[test]
    fn cgroup_successor_escapes_before_cleanup() {
        assert_setsid_cleanup(true);
    }

    fn place_daemon_in(command: &mut Command, group: &KnownCgroup) {
        let procs = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(group.0.join("cgroup.procs"))
            .expect("open the test's cgroup");
        // SAFETY: the child performs one async-signal-safe write using the owned descriptor.
        unsafe {
            command.pre_exec(move || {
                if libc::write(procs.as_raw_fd(), c"0".as_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[test]
    fn cgroup_foreign_parent_contains_daemon_and_children() {
        let Some(parent) = cgroup_of("self") else {
            eprintln!("skipping foreign cgroup test: cgroup v2 unavailable");
            return;
        };
        let id = fs::read_to_string("/proc/sys/kernel/random/uuid").expect("random UUID");
        let path = parent.join(format!("dgc-{}", id.trim().replace('-', "")));
        if let Err(error) = fs::create_dir(&path) {
            eprintln!("skipping foreign cgroup test: {error}");
            return;
        }
        let outer = KnownCgroup(path);
        let env = TestEnv::new();
        let project = env.dir.path().join("project");
        fs::create_dir(&project).expect("project directory");
        write_provider(&env, "", &common::scenario("claude_turn"));
        let mut launch = command(&env, &["daemon", "run"]);
        place_daemon_in(&mut launch, &outer);
        let mut daemon = spawn_foreground(&env, launch);
        wait_for_daemon(&env, &mut daemon);
        assert_eq!(
            cgroup_of(daemon.0.id()),
            Some(outer.0.clone()),
            "daemon left its foreign parent"
        );
        let Some(inner) = try_cgroup(&env) else {
            return;
        };
        assert_eq!(inner.0.parent(), Some(outer.0.as_path()));
        let workspace = workspace(&env, &project);
        start_script(
            &env,
            &project,
            &workspace,
            "printf '%s\\n' \"$$\" > child.pid; exec /bin/sleep 60",
        );
        let child = ObservedProcess::from_file(&project.join("child.pid"));
        assert_eq!(cgroup_of(child.pid), Some(inner.0.clone()));
        fs::write(outer.0.join("cgroup.kill"), b"1").expect("stop the owned fixture cgroup");
        until("foreign group did not stop its nested daemon", || {
            daemon.0.try_wait().expect("poll daemon").is_some() && !child.alive()
        });
    }

    fn assert_setsid_cleanup(nested_start: bool) {
        let env = TestEnv::new();
        let project = env.dir.path().join("project");
        fs::create_dir(&project).expect("project directory");
        // The startup probe exercises migration before deciding whether to skip.
        write_provider(&env, "", &common::scenario("claude_turn"));
        let mut daemon = foreground(&env);
        wait_for_daemon(&env, &mut daemon);
        let Some(cgroup) = try_cgroup(&env) else {
            return;
        };
        let workspace = workspace(&env, &project);
        start_script(
            &env,
            &project,
            &workspace,
            "/usr/bin/setsid /bin/sh -c 'printf \"%s\\n\" \"$$\" > escaped.pid; exec /bin/sleep 60' & wait",
        );
        let child = ObservedProcess::from_file(&project.join("escaped.pid"));
        assert_eq!(
            cgroup_of(child.pid),
            Some(cgroup.0.clone()),
            "setsid escaped cgroup"
        );
        // SAFETY: getsid only queries the observed test child.
        assert_eq!(unsafe { libc::getsid(child.pid) }, child.pid);
        daemon.0.kill().expect("SIGKILL daemon");
        daemon.0.wait().expect("reap daemon");
        assert!(child.alive(), "test requires a survivor");
        let mut launch = command(&env, &["daemon", "run"]);
        if nested_start {
            place_daemon_in(&mut launch, &cgroup);
        }
        let mut restarted = spawn_foreground(&env, launch);
        wait_for_daemon(&env, &mut restarted);
        assert_eq!(cgroup_of(restarted.0.id()), cgroup_of("self"));
        assert!(!child.alive(), "detached child survived daemon restart");
        assert!(!cgroup.0.exists(), "previous cgroup remained");
        stop_daemon(&env, &mut restarted);
    }

    #[test]
    fn cgroup_peer_is_supervised() {
        assert_cgroup_peer_stays_restricted(false);
    }

    #[test]
    fn cgroup_remains_classified_across_restarts() {
        assert_cgroup_peer_stays_restricted(true);
    }

    fn assert_cgroup_peer_stays_restricted(restart_twice: bool) {
        let env = TestEnv::new();
        let project = env.dir.path().join("project");
        fs::create_dir(&project).expect("project directory");
        write_provider(&env, "", &common::scenario("claude_turn"));
        let mut daemon = foreground(&env);
        wait_for_daemon(&env, &mut daemon);
        let Some(cgroup) = try_cgroup(&env) else {
            return;
        };
        let kill_file = cgroup.0.join("cgroup.kill");
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping cgroup.kill permission injection as root");
            return;
        }
        let Ok(original) = fs::metadata(&kill_file).map(|meta| meta.permissions()) else {
            eprintln!("skipping permission injection: cgroup.kill metadata unavailable");
            return;
        };
        if let Err(error) = fs::set_permissions(&kill_file, fs::Permissions::from_mode(0o400)) {
            eprintln!("skipping permission injection: {}", error.kind());
            return;
        }
        struct RestorePermissions(PathBuf, fs::Permissions);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, self.1.clone());
            }
        }
        let restore = RestorePermissions(kill_file, original);

        let workspace = workspace(&env, &project);
        let checker = project.join("check-peer");
        common::write_script(
            &checker,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > escaped.pid\n\
            while [ ! -f check ]; do /bin/sleep 0.05; done\n\
            '{}' script ls --workspace '{}' > result 2>&1\n",
                env!("CARGO_BIN_EXE_dgc"),
                workspace
            ),
            0o700,
        );
        start_script(
            &env,
            &project,
            &workspace,
            "/usr/bin/setsid ./check-peer & wait",
        );
        let child = ObservedProcess::from_file(&project.join("escaped.pid"));
        assert_eq!(cgroup_of(child.pid), Some(cgroup.0.clone()));
        daemon.0.kill().expect("SIGKILL daemon");
        daemon.0.wait().expect("reap daemon");
        let mut restarted = foreground(&env);
        wait_for_daemon(&env, &mut restarted);
        assert!(
            child.alive(),
            "cgroup.kill failure must leave the setsid child for classification"
        );
        let mut third = if restart_twice {
            let contains_old_group = serde_json::from_str::<Value>(
                generation(&env).lines().next().expect("journal header"),
            )
            .expect("header JSON")["previous_cgroups"]
                .as_array()
                .is_some_and(|groups| groups.contains(&json!(cgroup.0)));
            assert!(
                contains_old_group,
                "old cgroup was omitted from the next journal"
            );
            restarted.0.kill().expect("SIGKILL successor");
            restarted.0.wait().expect("reap successor");
            let mut daemon = foreground(&env);
            wait_for_daemon(&env, &mut daemon);
            assert!(child.alive(), "protected cgroup survivor exited");
            Some(daemon)
        } else {
            None
        };
        fs::write(project.join("check"), b"").expect("trigger the connection");
        until("surviving cgroup peer did not exit", || !child.alive());
        let reply = fs::read_to_string(project.join("result")).expect("peer reply");
        assert!(
            reply.contains(&dgc_protocol::rpc::FORBIDDEN.to_string()),
            "{reply}"
        );
        drop(restore);
        stop_daemon(&env, third.as_mut().unwrap_or(&mut restarted));
    }

    #[test]
    fn cgroup_path_validation_rejects_foreign_paths() {
        let env = TestEnv::new();
        let outside = env.dir.path().join("dgc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        fs::create_dir(&outside).expect("outside directory");
        let kill = outside.join("cgroup.kill");
        let procs = outside.join("cgroup.procs");
        fs::write(&kill, b"kill sentinel").expect("outside kill sentinel");
        fs::write(&procs, b"procs sentinel").expect("outside procs sentinel");
        write_generation(&env, json!({"remove":{"pid": 2, "started": 0}}), false);
        let path = generation_path(&env);
        let prior = generation(&env);
        let (header, records) = prior.split_once('\n').expect("header line");
        let mut header: Value = serde_json::from_str(header).expect("header JSON");
        header["cgroup"] = json!(outside);
        fs::write(&path, format!("{header}\n{records}")).expect("tamper with generation");
        let mut daemon = foreground(&env);
        wait_for_daemon(&env, &mut daemon);
        assert_eq!(
            fs::read(&kill).expect("outside kill file"),
            b"kill sentinel"
        );
        assert_eq!(
            fs::read(&procs).expect("outside procs file"),
            b"procs sentinel"
        );
        let log = fs::read_to_string(env.dir.path().join("foreground.log")).expect("daemon log");
        assert!(log.contains("rejected previous generation cgroup"), "{log}");
        stop_daemon(&env, &mut daemon);
    }

    #[test]
    fn cgroup_is_removed_on_clean_shutdown() {
        let env = TestEnv::new();
        write_provider(&env, "", &common::scenario("claude_turn"));
        let mut daemon = foreground(&env);
        wait_for_daemon(&env, &mut daemon);
        let Some(cgroup) = try_cgroup(&env) else {
            return;
        };
        assert!(cgroup.0.exists(), "generation cgroup was never created");
        stop_daemon(&env, &mut daemon);
        assert!(
            !cgroup.0.exists(),
            "generation cgroup remained after clean shutdown"
        );
        assert_eq!(generation(&env).lines().last(), Some("{\"clean\":true}"));
    }
}
