//! Drive the real daemon with isolated worktrees and fixture providers.
use super::*;
use std::os::unix::fs::PermissionsExt;
const ID: &str = "build.x";
const GRAPH: &str = r#"
[[workflows.build.steps]]
name="a"
profile="dev"
prompt="first task"
[[workflows.build.steps]]
name="b"
profile="dev"
prompt="second task"
[[workflows.build.steps]]
name="join"
profile="dev"
prompt="private dependent prompt"
depends_on=["a","b"]
"#;

fn start(a: &AgentEnv, project: &str) -> Value {
    submit(a, project, GRAPH)
}
fn submit(a: &AgentEnv, project: &str, plan: &str) -> Value {
    let file = a.env.dir.path().join("plan.toml");
    fs::write(&file, plan).unwrap();
    json(&a.run(&[
        "--json",
        "workflow",
        "run",
        "build",
        "--background",
        "--project",
        project,
        "--file",
        file.to_str().unwrap(),
        "--request-id",
        "x",
        "--base",
        "main",
    ]))
}

fn control(a: &AgentEnv, action: &str) -> Value {
    json(&a.run(&["--json", "workflow", action, ID]))
}

fn record(a: &AgentEnv) -> PathBuf {
    a.env.paths.state_dir.join("workflows/build.x.json")
}

fn wait_for(a: &AgentEnv, predicate: impl Fn(&Value) -> bool) -> Value {
    let since = Instant::now();
    loop {
        let state = control(a, "show");
        if predicate(&state) {
            return state;
        }
        assert!(since.elapsed() < WAIT, "{state}");
        sleep(Duration::from_millis(100));
    }
}

#[test]
fn daemon_workflow_runs_without_client_and_clears_private_plan() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let initial = start(&a, &project);
    assert_eq!(initial["auto_advance"], true);
    assert_eq!(
        start(&a, &project)["steps"][0]["run_id"],
        initial["steps"][0]["run_id"]
    );
    assert!(!initial.to_string().contains("private dependent"));
    assert_eq!(
        fs::metadata(record(&a)).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::remove_file(a.env.dir.path().join("plan.toml")).unwrap();
    let result = json(&a.run(&["--json", "workflow", "wait", ID, "--timeout", "15s"]));
    assert_eq!(result["complete"], true);
    wait_for(&a, |v| v["auto_advance"] == false);
    assert!(
        !fs::read_to_string(record(&a))
            .unwrap()
            .contains("private dependent")
    );
    assert!(
        !fs::read_to_string(a.env.paths.state_dir.join("daemon.log"))
            .unwrap()
            .contains("private dependent")
    );
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(control(&a, "show")["steps"], result["steps"]);
    assert_eq!(
        json(&a.run(&["--json", "runs", "ls"]))["runs"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn daemon_workflow_restores_only_authorized_queue_across_pause_and_restart() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let other = parallel_start(&a, &project, "other");
    let other = other["id"].as_str().unwrap();
    parallel_wait(&a, other, &["waiting_permission", "waiting_permission"]);
    let submitted = start(&a, &project);
    let rows = &submitted["steps"];
    assert_eq!(rows[0]["status"], "queued");
    assert_eq!(rows[1]["status"], "queued");
    assert_eq!(control(&a, "pause")["phase"], "paused");
    assert_success(&a.run(&["daemon", "stop"]));
    // Simulate a crash between Run reservation and persisting its receipt.
    let mut envelope: Value = serde_json::from_slice(&fs::read(record(&a)).unwrap()).unwrap();
    envelope["data"]["driver"]["receipts"][1] = Value::Null;
    fs::write(record(&a), serde_json::to_vec(&envelope).unwrap()).unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_turn"),
    );
    parallel_wait(&a, other, &["interrupted", "interrupted"]);
    for i in [0, 1] {
        let r = parallel_wait(&a, rows[i]["run_id"].as_str().unwrap(), &["succeeded"]);
        assert_eq!(r["tasks"][0]["attempts"][0]["id"], rows[i]["attempt_id"]);
    }
    let paused = control(&a, "show");
    assert_eq!(paused["phase"], "paused");
    assert!(paused["steps"][2]["run_id"].is_null());
    assert_eq!(control(&a, "resume")["auto_advance"], true);
    wait_for(&a, |v| v["complete"] == true);
}

#[test]
fn daemon_workflow_stop_auto_blocks_successors_and_cancel_survives_restart() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let submitted = start(&a, &project);
    let waiting = wait_for(&a, |v| v["reason"] == "waiting_permission");
    assert_eq!(waiting["auto_advance"], true);
    assert_eq!(control(&a, "stop-auto")["auto_advance"], false);
    assert!(
        !fs::read_to_string(record(&a))
            .unwrap()
            .contains("private dependent")
    );
    assert_eq!(control(&a, "cancel")["phase"], "cancelled");
    assert_success(&a.run(&["daemon", "stop"]));
    let state = control(&a, "show");
    assert_eq!(state["phase"], "cancelled");
    assert_eq!(
        state["steps"][0]["attempt_id"],
        submitted["steps"][0]["attempt_id"]
    );
    assert!(state["steps"][2]["run_id"].is_null());
}

#[test]
fn daemon_workflow_changed_profile_does_not_launch_queued_work() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let other = parallel_start(&a, &project, "other");
    parallel_wait(
        &a,
        other["id"].as_str().unwrap(),
        &["waiting_permission", "waiting_permission"],
    );
    start(&a, &project);
    assert_success(&a.run(&["daemon", "stop"]));
    let path = &a.env.paths.config_file;
    fs::write(
        path,
        fs::read_to_string(path).unwrap().replace("haiku", "sonnet"),
    )
    .unwrap();
    let state = wait_for(&a, |v| v["auto_advance"] == false);
    assert_eq!(state["auto_stop"], "configuration_changed");
    assert_eq!(state["steps"][0]["status"], "interrupted");
    assert!(state["steps"][2]["run_id"].is_null());
}

#[test]
fn daemon_workflow_lost_state_requires_explicit_rearm() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let submitted = start(&a, &project);
    wait_for(&a, |v| {
        (0..2).all(|i| v["steps"][i]["status"] == "waiting_permission")
    });
    let saved = a.env.dir.path().join("saved.json");
    fs::rename(record(&a), &saved).unwrap();
    sleep(Duration::from_secs(3));
    fs::rename(saved, record(&a)).unwrap();
    let state = control(&a, "show");
    assert_eq!(state["auto_stop"], "driver_unavailable");
    assert_eq!(state["auto_advance"], false);
    let resumed = start(&a, &project);
    assert_eq!(resumed["auto_advance"], true);
    assert_eq!(
        resumed["steps"][0]["attempt_id"],
        submitted["steps"][0]["attempt_id"]
    );
    assert_success(&a.run(&["daemon", "stop"]));
    let interrupted = wait_for(&a, |v| v["auto_advance"] == false);
    assert_eq!(interrupted["reason"], "interrupted");
    assert!(interrupted["steps"][2]["run_id"].is_null());
    assert_eq!(
        json(&a.run(&["--json", "runs", "ls"]))["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn daemon_workflow_rejects_manual_authority_and_unsafe_modes() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("gates.toml");
    for plan in [
        format!(
            "{GRAPH}\n[[workflows.build.steps]]\nname='gate'\nrequire_user=true\ndepends_on=['join']\n"
        ),
        GRAPH.replace("profile=\"dev\"", "profile=\"auto\""),
    ] {
        fs::write(&file, plan).unwrap();
        assert!(
            !a.run(&[
                "workflow",
                "run",
                "build",
                "--background",
                "--project",
                &project,
                "--file",
                file.to_str().unwrap(),
                "--request-id",
                "x",
                "--base",
                "main"
            ])
            .status
            .success()
        );
        assert!(!record(&a).exists());
    }
}

const ONE: &str = "[[workflows.build.steps]]\nname='a'\nprofile='dev'\nprompt='develop'";
fn cycle_fixture(command: &str, trust: bool, steps: &str) -> AgentEnv {
    cycle_with_review(
        command,
        trust,
        steps,
        serde_json::json!({"verdict":"approved","findings":[]}),
    )
}
fn cycle_with_review(command: &str, trust: bool, steps: &str, verdict: Value) -> AgentEnv {
    let (a, project) = cycle_setup(command, trust, verdict);
    submit(
        &a,
        &project,
        &format!("[workflows.build]\ncycle_check='check'\n{steps}"),
    );
    a
}
fn cycle_setup(command: &str, trust: bool, verdict: Value) -> (AgentEnv, String) {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    milestones::config(&a, "[limits]\nmax_running_agents=1");
    // Synthetic independent Codex final answer.
    let path = a.env.dir.path().join("approval.jsonl");
    let input = fs::read_to_string(scenario("codex_schedule_start")).unwrap()
        + r#"{"send":{"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"m","type":"agentMessage","phase":"final_answer","text":REPLY}}}}
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}}
{"expect_eof":true}
"#;
    fs::write(
        &path,
        input.replace(
            "REPLY",
            &serde_json::to_string(&verdict.to_string()).unwrap(),
        ),
    )
    .unwrap();
    write_wrapper(&a.env.dir.path().join("bin"), "codex", CODEX_VERSION, &path);
    let project = parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(
        repo.join("dgc.json"),
        serde_json::json!({"version":1,"scripts":{"check":{"command":command}}}).to_string(),
    )
    .unwrap();
    git(&repo, &["add", "dgc.json"]);
    git(&repo, &["commit", "-qm", "cycle check"]);
    if trust {
        let ws = json(&a.run(&["--json", "workspace", "create", "--project", &project]));
        assert_success(&a.run(&[
            "script",
            "trust",
            "--workspace",
            ws["id"].as_str().unwrap(),
            "--yes",
        ]));
    }
    (a, project)
}
#[test]
fn daemon_workflow_cycle_requires_explicit_trust() {
    let a = cycle_fixture("exit 0", false, ONE);
    let s = wait_for(&a, |s| s["auto_advance"] == false);
    assert_eq!(s["steps"][0]["status"], "review_script_trust", "{s}");
    assert_eq!(s["complete"], false);
}
#[test]
fn daemon_workflow_cycle_repairs_retests_and_merges() {
    let a = cycle_fixture(
        "marker=$(git rev-parse --git-common-dir)/tested; test -f \"$marker\" || { touch \"$marker\"; exit 1; }",
        true,
        ONE,
    );
    let out = a.run(&["--json", "workflow", "wait", ID, "--timeout", "45s"]);
    let s = json(&out);
    assert_eq!(s["complete"], true, "{s}");
    assert_eq!(s["integration"]["status"], "passed");
    assert_eq!(s["steps"][0]["fixes"], 1);
    assert!(s["steps"][0]["reviewer"].is_string());
    wait_for(&a, |s| s["auto_advance"] == false);
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(control(&a, "show")["integration"], s["integration"]);
    let ws = s["integration"]["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    fs::write(path.join("after-review"), "later edit").unwrap();
    let stale = control(&a, "show");
    assert_eq!(stale["complete"], false, "{stale}");
    assert_eq!(stale["integration"]["status"], "stale");
}

#[test]
fn daemon_workflow_cycle_stops_on_repeated_failure() {
    let a = cycle_fixture("exit 7", true, ONE);
    let out = a.run(&["--json", "workflow", "wait", ID, "--timeout", "45s"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let s = control(&a, "show");
    assert_eq!(s["steps"][0]["status"], "no_progress", "{s}");
    assert_eq!(s["steps"][0]["fixes"], 1);
    assert!(s["integration"]["workspace_id"].is_null());
}

#[test]
fn daemon_workflow_cycle_checks_dependencies_and_final_tree() {
    let a = cycle_fixture(
        "case $(git branch --show-current) in dgc/integration-*) exit 7;; esac",
        true,
        GRAPH,
    );
    let out = a.run(&["--json", "workflow", "wait", ID, "--timeout", "70s"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let s = control(&a, "show");
    assert_eq!(s["complete"], false);
    assert_eq!(s["integration"]["status"], "failed", "{s}");
    for row in s["steps"].as_array().unwrap() {
        assert_eq!(row["status"], "succeeded");
        assert!(row["reviewer"].is_string());
    }
    assert_eq!(
        stdout(&git_output(
            &a.env.dir.path().join("parallel"),
            &["branch", "--show-current"]
        ))
        .trim(),
        "main"
    );
}

#[test]
fn daemon_workflow_cycle_crash_before_receipt_never_replays() {
    let a = cycle_fixture("exit 0", false, ONE);
    wait_for(&a, |s| s["auto_advance"] == false);
    assert_success(&a.run(&["daemon", "stop"]));
    // Model a crash between the write-ahead marker and a launch receipt.
    let mut saved: Value = serde_json::from_slice(&fs::read(record(&a)).unwrap()).unwrap();
    let project = saved["data"]["project"].as_str().unwrap().to_owned();
    saved["data"]["cycle"]["pending"] = serde_json::json!(true);
    fs::write(record(&a), serde_json::to_vec(&saved).unwrap()).unwrap();
    let s = submit(
        &a,
        &project,
        &format!("[workflows.build]\ncycle_check='check'\n{ONE}"),
    );
    assert_eq!(s["auto_advance"], false, "{s}");
    assert_eq!(s["steps"][0]["status"], "delivery_unknown");
    assert_eq!(s["integration"]["status"], "delivery_unknown");
}

#[test]
fn daemon_workflow_cycle_returns_findings_and_demands_fresh_review() {
    let a = cycle_with_review(
        "exit 0",
        true,
        ONE,
        serde_json::json!({"verdict":"changes_requested","findings":[{"severity":"medium","file":"lib.rs","line":2,"description":"wrong limit","reproduction":"try nine"}]}),
    );
    let out = a.run(&["--json", "workflow", "wait", ID, "--timeout", "60s"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let s = control(&a, "show");
    assert_eq!(s["steps"][0]["status"], "no_progress", "{s}");
    assert_eq!(s["steps"][0]["fixes"], 1);
    assert!(s["steps"][0]["reviewer"].is_string());
    assert!(s["integration"]["workspace_id"].is_null());
    assert!(
        !fs::read_to_string(record(&a))
            .unwrap()
            .contains("wrong limit")
    );
}

#[test]
fn daemon_workflow_cycle_rejects_changes_during_check() {
    let a = cycle_fixture("touch generated", true, ONE);
    let s = wait_for(&a, |s| s["auto_advance"] == false);
    assert_eq!(s["steps"][0]["status"], "needs_review", "{s}");
    assert!(s["steps"][0]["reviewer"].is_null());
}

#[test]
fn workflow_ship_retests_failed_ci_and_restores_watch() {
    let (a, project) = cycle_setup(
        "exit 0",
        true,
        serde_json::json!({"verdict":"approved","findings":[]}),
    );
    assert_success(&a.run(&["daemon", "stop"]));
    let root = a.env.dir.path();
    let bin = root.join("bin");
    let repo = root.join("parallel");
    git(
        &repo,
        &[
            "clone",
            "--bare",
            "-q",
            ".",
            bin.join("origin.git").to_str().unwrap(),
        ],
    );
    // Synthetic API and a transport shim. Even a failing test must never
    // send a push or PR to a real remote.
    write_script(
        &bin.join("gh"),
        include_str!("../fixtures/ship-gh.py"),
        0o700,
    );
    write_script(
        &bin.join("git"),
        r#"#!/bin/sh
if [ "$*" = 'remote get-url --push --all origin' ]; then
    echo git@github.com:fixture/doge-code.git
    exit 0
fi
case " $* " in
  *" push "*)
    case "$6" in --force-with-lease=refs/heads/dgc/integration-run_*:*) ;; *) exit 4 ;; esac
    [ "$7" = git@github.com:fixture/doge-code.git ] || exit 2
    case "$8" in *:refs/heads/dgc/integration-run_*) ;; *) exit 3 ;; esac
    # Hooks run here, so this must be the tested worktree.
    [ "$(/usr/bin/git rev-parse HEAD)" = "${8%%:*}" ] || exit 5
    exec /usr/bin/git push "$6" "$(dirname "$0")/origin.git" "$8" ;;
esac
exec /usr/bin/git "$@"
"#,
        0o700,
    );
    write_script(
        &bin.join("claude"),
        &format!(
            r#"#!/bin/sh
set -e
if [ "$1" = "--version" ]; then echo '{CLAUDE_VERSION}'; exit 0; fi
if test -e ci-proof.txt; then echo fixed >ci-proof.txt; else echo initial >ci-proof.txt; fi
git add ci-proof.txt
git -c user.name=test -c user.email=test@example.invalid commit -qm exercise
exec '{}' '{}' "$@"
"#,
            common::fake_provider().display(),
            scenario("claude_turn").display()
        ),
        0o700,
    );
    let start_daemon = || {
        assert_success(
            &a.env
                .command(&["daemon", "start"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap(),
        )
    };
    start_daemon();
    let file = root.join("ship.toml");
    fs::write(
        &file,
        format!("[workflows.build]\ncycle_check='check'\n{ONE}"),
    )
    .unwrap();
    let args = [
        "--json",
        "workflow",
        "run",
        "build",
        "--project",
        &project,
        "--file",
        file.to_str().unwrap(),
        "--request-id",
        "x",
        "--base",
        "main",
        "--background",
        "--publish",
        "fixture/doge-code",
        "--pr-title",
        "Fixture",
        "--ci-workflow",
        "CI",
        "--require-job",
        "Test",
        "--merge",
    ];
    assert!(!a.run(&args[..args.len() - 1]).status.success());
    let response = json(&a.run(&args));
    assert_eq!(response["delivery"]["status"], "local");
    let started = Instant::now();
    let green = loop {
        let state = control(&a, "show");
        if state["delivery"]["status"] == "passing" {
            break state;
        }
        assert!(
            state["auto_advance"] == true && started.elapsed() < Duration::from_secs(90),
            "{state}"
        );
        sleep(Duration::from_millis(500));
    };
    assert_eq!(green["complete"], false);
    assert_eq!(green["delivery"]["repairs"], 1);
    assert_eq!(green["steps"][1]["status"], "succeeded");
    assert!(green["steps"][1]["reviewer"].is_string());
    assert_success(&a.run(&["daemon", "stop"]));
    // A permanent delivery error releases the driver instead of looping.
    let saved = fs::read(record(&a)).unwrap();
    let mut changed: Value = serde_json::from_slice(&saved).unwrap();
    changed["data"]["delivery"]["head"] = serde_json::json!("0".repeat(40));
    changed["data"]["delivery"]["next"] = serde_json::json!(0);
    fs::write(record(&a), serde_json::to_vec(&changed).unwrap()).unwrap();
    start_daemon();
    let stopped = wait_for(&a, |s| s["auto_advance"] == false);
    assert_eq!(stopped["auto_stop"], "driver_unavailable", "{stopped}");
    assert_eq!(stopped["reason"], "action_required");
    assert_success(&a.run(&["daemon", "stop"]));
    let disabled: Value = serde_json::from_slice(&fs::read(record(&a)).unwrap()).unwrap();
    assert!(disabled["data"]["driver"].is_null());
    assert_eq!(disabled["data"]["auto_stop"], "driver_unavailable");
    fs::write(record(&a), saved).unwrap();
    // The second green read is normal. Only the last read before the merge
    // reports another base. That must stop, even if it is back a moment later.
    let retarget = bin.join("retarget");
    fs::write(&retarget, "1").unwrap();
    start_daemon();
    assert_eq!(json(&a.run(&args))["delivery"]["pr"], 7);
    assert!(
        !a.run(&["workflow", "wait", ID, "--timeout", "90s"])
            .status
            .success()
    );
    let blocked = control(&a, "show");
    assert_eq!(blocked["delivery"]["status"], "blocked", "{blocked}");
    assert_eq!(blocked["delivery"]["detail"], "remote_changed");
    assert_eq!(blocked["auto_advance"], false);
    assert!(!bin.join("merged").exists());
    assert!(!retarget.exists());
    // Repeating the request right after the observed stop re-arms it. A
    // finding added while the last read is in flight must stop the merge.
    fs::write(bin.join("delay"), "2").unwrap();
    let resumed = json(&a.run(&args));
    assert_eq!(resumed["auto_advance"], true, "{resumed}");
    assert_eq!(resumed["delivery"]["status"], "watching");
    let started = Instant::now();
    while !bin.join("delayed").exists() {
        assert!(started.elapsed() < Duration::from_secs(60));
        sleep(Duration::from_millis(100));
    }
    let agent = resumed["steps"][0]["agent_id"].as_str().unwrap();
    let review = json(&a.run(&["--json", "review", "status", agent]));
    let snapshot = review["snapshot"].as_str().unwrap();
    assert_success(&a.run(&[
        "review",
        "note",
        agent,
        "--snapshot",
        snapshot,
        "--text",
        "late finding",
    ]));
    fs::write(bin.join("release"), "").unwrap();
    let objected = wait_for(&a, |s| s["auto_advance"] == false);
    assert_eq!(objected["reason"], "needs_review", "{objected}");
    assert!(!bin.join("merged").exists());
    assert_success(&a.run(&["review", "resolve", agent, "1"]));
    assert_eq!(json(&a.run(&args))["auto_advance"], true);
    let s = json(&a.run(&["--json", "workflow", "wait", ID, "--timeout", "60s"]));
    assert_eq!(s["complete"], true);
    assert_eq!(s["delivery"]["status"], "merged");
    assert_eq!(
        s["delivery"]["head"],
        fs::read_to_string(bin.join("merged")).unwrap()
    );
    assert_eq!(s["delivery"]["head"], s["integration"]["head"]);
}
