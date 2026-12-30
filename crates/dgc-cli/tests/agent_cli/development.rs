use super::*;

fn reply(a: &AgentEnv, text: &str) {
    let file = a.env.dir.path().join("reply.jsonl");
    fs::write(
        &file,
        fs::read_to_string(scenario("claude_turn"))
            .unwrap()
            .replace("\"pong\"", &serde_json::to_string(text).unwrap()),
    )
    .unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &file,
    );
}

#[test]
fn m19_approved_plan() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    reply(
        &a,
        r#"{"tasks":[{"name":"a","role":"dev","files":["src"],"prompt":"code","depends_on":[]},{"name":"b","role":"dev","files":["tests"],"prompt":"tests","depends_on":[]}]}"#,
    );
    let out = a
        .env
        .command(&["--json", "plan", "propose", "--provider", "claude", "build"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert_success(&out);
    let receipt = json(&out);
    let id = receipt["run_id"].as_str().unwrap();
    parallel_wait(&a, id, &["succeeded"]);
    let out = a.run(&["--json", "plan", "show", id]);
    assert_success(&out);
    let preview = json(&out);
    assert!(
        preview["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| !p.as_str().unwrap().contains("Commit your changes"))
    );
    let hash = preview["digest"].as_str().unwrap();
    let apply = |h: &str| {
        a.run(&[
            "--json",
            "plan",
            "apply",
            id,
            "--approve",
            h,
            "--until-blocked",
            "15s",
        ])
    };
    assert!(!apply("other").status.success());
    assert!(!a.run(&["plan", "status", id]).status.success());
    reply(&a, "done");
    let out = apply(hash);
    assert_success(&out);
    let steps = json(&out);
    for row in steps["steps"].as_array().unwrap() {
        parallel_wait(&a, row["run_id"].as_str().unwrap(), &["succeeded"]);
    }
    assert_eq!(
        json(&apply(hash))["steps"][0]["run_id"],
        steps["steps"][0]["run_id"]
    );
    let status = || json(&a.run(&["--json", "plan", "status", id]));
    let s = status();
    assert_eq!(s["digest"], hash);
    assert_eq!(s["execution_complete"], true);
    assert_eq!(s["complete"], false);
    let child = s["steps"][0]["task_id"].as_str().unwrap();
    let state = json(&a.run(&["--json", "task", "status", child]));
    assert_eq!(drive(&a, &state, "100")["reason"], "check_dgc_json");
    assert_eq!(s["steps"][1]["report"], "done");
    let ws = s["steps"][0]["workspace_id"].as_str().unwrap();
    assert_ne!(s["steps"][1]["workspace_id"], ws);
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    fs::write(path.join("other"), "extra").unwrap();
    assert_eq!(status()["steps"][0]["outside_scope"][0], "other");
    assert_success(&a.run(&["daemon", "stop"]));
    let path = &a.env.paths.config_file;
    fs::write(
        path,
        fs::read_to_string(path).unwrap().replace("haiku", "sonnet"),
    )
    .unwrap();
    assert!(!a.run(&["plan", "show", id]).status.success());
    let changed = a.run(&["plan", "status", id]);
    assert!(!changed.status.success());
    assert!(String::from_utf8_lossy(&changed.stderr).contains("workflow or roles changed"));
}

fn drive_setup(command: &str) -> (AgentEnv, Value, PathBuf) {
    let a = AgentEnv::new("claude_turn", None);
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(
        repo.join("dgc.json"),
        serde_json::json!({"version":1,"scripts":{"check":{"command":command}}}).to_string(),
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "check"]);
    let out = a
        .env
        .command(&["--json", "dev", "--provider", "claude", "develop"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert_success(&out);
    let receipt = json(&out);
    parallel_wait(&a, receipt["run_id"].as_str().unwrap(), &["succeeded"]);
    let ws = receipt["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    assert_success(&a.run(&["script", "trust", "--workspace", ws, "--yes"]));
    let status = json(&a.run(&[
        "--json",
        "task",
        "status",
        receipt["task_id"].as_str().unwrap(),
    ]));
    (a, status, path)
}
fn drive(a: &AgentEnv, s: &Value, budget: &str) -> Value {
    let out = a.run(&[
        "--json",
        "task",
        "drive",
        s["task_id"].as_str().unwrap(),
        "--provider",
        "claude",
        "--turn",
        s["latest_turn"].as_str().unwrap(),
        "--max-output-tokens",
        budget,
        "--timeout",
        "20s",
    ]);
    assert!(!out.stdout.is_empty(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}
#[test]
fn m20_no_progress_and_stale_resume() {
    let (a, s, _) = drive_setup("exit 1");
    assert_eq!(drive(&a, &s, "1")["reason"], "token_limit");
    let outcome = drive(&a, &s, "100");
    assert_eq!(outcome["reason"], "no_progress", "{outcome}");
    assert_eq!(outcome["fixes"], 1);
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(drive(&a, &s, "100")["reason"], "task_changed");
}
#[test]
fn m20_reverify_and_review() {
    let (a, s, _) = drive_setup(
        "test -f \"$(git rev-parse --git-path check-once)\" || { touch \"$(git rev-parse --git-path check-once)\"; exit 1; }",
    );
    reply(&a, r#"{"verdict":"approved","findings":[]}"#);
    let outcome = drive(&a, &s, "100");
    assert_eq!(outcome["reason"], "complete", "{outcome}");
    assert_eq!(outcome["fixes"], 1);
}

#[test]
fn m20_review_feedback_is_rechecked() {
    let (a, s, _) = drive_setup("exit 0");
    reply(
        &a,
        r#"{"verdict":"changes_requested","findings":[{"severity":"high","file":"lib.rs","line":1,"description":"wrong value","reproduction":"run test"}]}"#,
    );
    let outcome = drive(&a, &s, "100");
    assert_eq!(outcome["reason"], "no_progress", "{outcome}");
    assert_eq!(outcome["fixes"], 1);
    let status = json(&a.run(&["--json", "task", "status", s["task_id"].as_str().unwrap()]));
    assert_ne!(status["latest_turn"], s["latest_turn"]);
    assert_eq!(status["verdict"], "changes_requested");
}

#[test]
fn m20_continuous_restart_does_not_admit_ready_sibling_after_failure() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    parallel_project(&a);
    reply(
        &a,
        r#"{"tasks":[{"name":"a","role":"dev","files":["a"],"prompt":"a","depends_on":[]},{"name":"b","role":"dev","files":["b"],"prompt":"b","depends_on":[]},{"name":"c","role":"dev","files":["c"],"prompt":"c","depends_on":["b"]}]}"#,
    );
    let receipt = json(
        &a.env
            .command(&["--json", "plan", "propose", "--provider", "claude", "build"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    let id = receipt["run_id"].as_str().unwrap();
    parallel_wait(&a, id, &["succeeded"]);
    let plan = json(&a.run(&["--json", "plan", "show", id]));
    let digest = plan["digest"].as_str().unwrap();
    reply(&a, "ok");
    let first = json(&a.run(&["--json", "plan", "apply", id, "--approve", digest]));
    let run = |n: usize| first["steps"][n]["run_id"].as_str().unwrap();
    let task = parallel_wait(&a, run(0), &["succeeded"]);
    parallel_wait(&a, run(1), &["succeeded"]);
    assert!(first["steps"][2]["run_id"].is_null());
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_run_failed"),
    );
    let target = task["tasks"][0]["id"].as_str().unwrap();
    assert_success(&a.run(&["task", "send", target, "follow up"]));
    assert_eq!(
        a.run(&["task", "wait", target, "--timeout", "10s"])
            .status
            .code(),
        Some(3)
    );
    let out = a.run(&[
        "--json",
        "plan",
        "apply",
        id,
        "--approve",
        digest,
        "--until-blocked",
        "10s",
    ]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let state: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(state["reason"], "failed");
    assert_eq!(state["steps"][2]["status"], "ready");
    assert!(state["steps"][2]["run_id"].is_null());
}

#[test]
fn m21_publish_literal_files_and_pinned_pr() {
    let (a, s, path) = drive_setup("exit 0");
    let task = s["task_id"].as_str().unwrap();
    git(&path, &["config", "user.name", "Test"]);
    git(&path, &["config", "user.email", "test@example.invalid"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    git(
        &path,
        &["remote", "add", "origin", "git@github.com:owner/repo.git"],
    );
    let status = || json(&a.run(&["--json", "publish", "status", task]));
    let snap = |v: Value| v["snapshot"].as_str().unwrap().to_owned();
    let before = snap(status());
    fs::write(path.join("one"), "1").unwrap();
    fs::write(path.join("two"), "2").unwrap();
    let stage = |v: &str, p: &str| a.run(&["publish", "stage", task, "--snapshot", v, p]);
    assert!(!stage(&before, "one").status.success());
    assert!(!stage(&snap(status()), ".").status.success());
    assert_success(&stage(&snap(status()), "one"));
    let staged = status();
    assert_eq!(staged["staged"], "one\n");
    assert_eq!(staged["untracked"][0], "two");
    assert_success(&a.run(&[
        "publish",
        "commit",
        task,
        "--snapshot",
        &snap(staged),
        "-m",
        "first",
    ]));
    assert_eq!(status()["untracked"][0], "two");
    assert_success(&stage(&snap(status()), "two"));
    assert_success(&a.run(&[
        "publish",
        "commit",
        task,
        "--snapshot",
        &snap(status()),
        "-m",
        "second",
    ]));
    let done = status();
    let bin = a.env.dir.path().join("mock-gh");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("gh"),r#"#!/usr/bin/python3
import json,sys,os
b=os.environ["BRANCH"]
head=os.environ["HEAD_SHA"]
repo=dict(full_name="owner/repo")
assert sys.argv[1:4]==["api","--hostname","github.com"]
if "/git/ref/" in sys.argv[4]:
 print(json.dumps(dict(ref="refs/heads/"+b,object=dict(sha=head))))
else:
 assert sys.argv[4:7]==["repos/owner/repo/pulls","-X","POST"]
 assert "head="+b in sys.argv and "base=develop" in sys.argv
 print(json.dumps(dict(number=12,head=dict(ref=b,sha=head,repo=repo),base=dict(ref="develop",repo=repo))))
"#).unwrap();
    fs::set_permissions(
        bin.join("gh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();

    let bare = a.env.dir.path().join("target.git");
    git(a.env.dir.path(), &["init", "--bare", "-q", "target.git"]);
    fs::write(
        bin.join("git"),
        r#"#!/usr/bin/python3
import os,sys
args=sys.argv[1:]
if 'push' in args:
 assert 'origin' in args and args[-1]==os.environ["HEAD_SHA"]+":refs/heads/"+os.environ["BRANCH"]
 args[args.index("origin")]=os.environ["BARE"]
os.execv("/usr/bin/git",["git"]+args)
"#,
    )
    .unwrap();
    fs::set_permissions(
        bin.join("git"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let push = |repo: &str| {
        a.env
            .command(&[
                "--json",
                "publish",
                "push",
                task,
                "--repo",
                repo,
                "--snapshot",
                &snap(done.clone()),
            ])
            .env("BARE", &bare)
            .env("HEAD_SHA", done["head"].as_str().unwrap())
            .env("BRANCH", done["branch"].as_str().unwrap())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap()
    };
    assert!(!push("wrong/target").status.success());
    assert_success(&push("owner/repo"));
    git(
        &bare,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{}", done["branch"].as_str().unwrap()),
        ],
    );
    let pr = |extra: &[&str], sha: &str| {
        a.env
            .command(&[
                "--json",
                "publish",
                "pr",
                task,
                "--repo",
                "owner/repo",
                "--base",
                "develop",
                "--title",
                "work",
            ])
            .args(extra)
            .env("HEAD_SHA", sha)
            .env("BRANCH", done["branch"].as_str().unwrap())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap()
    };
    let data = json(&pr(&[], ""));
    let approve = ["--approve", data["digest"].as_str().unwrap()];
    assert!(!pr(&approve, "old").status.success());
    let receipt = json(&pr(&approve, done["head"].as_str().unwrap()));
    assert_eq!(receipt["pr"], 12);
    assert!(
        !pr(&approve, done["head"].as_str().unwrap())
            .status
            .success()
    );
    fs::write(bin.join("head"), done["head"].as_str().unwrap()).unwrap();
    fs::write(bin.join("branch"), done["branch"].as_str().unwrap()).unwrap();

    let _watch = delivery::watch(
        &a,
        "review",
        &["--run", s["run_id"].as_str().unwrap(), "--draft"],
    );
    let fix = |scenario: &str, extra: &[&str]| {
        json(
            &a.env
                .command(&[
                    "--json",
                    "publish",
                    "fix",
                    task,
                    "--repo",
                    "owner/repo",
                    "--pr",
                    "12",
                    "--base",
                    "develop",
                    "--provider",
                    "claude",
                ])
                .args(extra)
                .env("SCENARIO", scenario)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap(),
        )
    };
    assert!(
        fix("red", &[])["draft"]
            .as_str()
            .unwrap()
            .contains("external")
    );
    let pending = fix("review_pending", &[]);
    assert!(pending["draft"].as_str().unwrap().contains("fix this"));
    let preview = fix("review", &[]);
    assert!(preview["draft"].as_str().unwrap().contains("fix this"));
    let run = fix(
        "review",
        &["--approve", preview["digest"].as_str().unwrap()],
    );
    parallel_wait(&a, run["id"].as_str().unwrap(), &["succeeded"]);
    let sha = done["head"].as_str().unwrap();
    fs::write(bin.join("commit"), sha).unwrap();
    let cleanup = |scenario: &str, extra: &[&str]| {
        a.env
            .command(&[
                "--json",
                "publish",
                "cleanup",
                task,
                "--repo",
                "owner/repo",
                "--pr",
                "12",
                "--base",
                "develop",
                "--workflow",
                "CI",
            ])
            .args(extra)
            .env("SCENARIO", scenario)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap()
    };
    assert!(!cleanup("red", &["--archive", sha]).status.success());
    assert_eq!(
        json(&cleanup("merged", &[]))["candidates"][0]["archive_allowed"],
        false
    );
    assert!(!cleanup("merged", &["--archive", sha]).status.success());
    assert!(path.join("one").exists());
    fs::rename(path.join("one"), path.join("old")).unwrap();
    fs::create_dir(path.join("one")).unwrap();
    fs::write(path.join("one/unrequested"), "extra").unwrap();
    assert!(!stage(&snap(status()), "one").status.success());
    assert!(!stage(&snap(status()), "one/unrequested").status.success());
    assert_eq!(status()["staged"], "");
}

#[test]
fn m22_project_goals_template_usage_and_retention() {
    let (a, s, path) = drive_setup("exit 0");
    let task = s["task_id"].as_str().unwrap();
    let run = s["run_id"].as_str().unwrap();
    let page = json(&a.run(&["--json", "runs", "show", run]));
    let project = page["project_id"].as_str().unwrap();
    let base = page["base_commit"].as_str().unwrap();
    let file = a.env.dir.path().join("ops.toml");
    let cfg = file.to_str().unwrap();
    let config = |days: u32, goal: bool| {
        let g = if goal {
            format!("[goals]\nrelease=['{task}']\n")
        } else {
            String::new()
        };
        fs::write(&file,format!("project='{project}'\noutput_budget=1\nretention_days={days}\n{g}[templates.docs]\nprovider='claude'\nprompt='Document feature'\nchecks=['check']\n")).unwrap();
    };
    config(30, true);
    let board = json(&a.run(&["--json", "ops", "board", cfg]));
    assert_eq!(board["goals"][0]["succeeded"], 1);
    assert_eq!(board["budget"], "exhausted");
    assert_eq!(a.run(&["ops", "notify", cfg]).status.code(), Some(5));
    let search = || json(&a.run(&["--json", "ops", "search", cfg, "DEVEL"]));
    assert_eq!(search()["tasks"][0]["task"], task);
    let template = |extra: &[&str]| {
        a.env
            .command(&[
                "--json",
                "ops",
                "start",
                cfg,
                "docs",
                "--base",
                base,
                "--request-id",
                "template",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    let preview = json(&template(&[]));
    assert!(!template(&["--approve", "wrong"]).status.success());
    let id = json(&template(&[
        "--approve",
        preview["digest"].as_str().unwrap(),
    ]));
    parallel_wait(&a, id["id"].as_str().unwrap(), &["succeeded"]);
    assert_success(&a.run(&["task", "verify", task, "check"]));
    let start = Instant::now();
    while json(&a.run(&["--json", "task", "status", task]))["state"] != "needs_review" {
        assert!(start.elapsed() < WAIT);
        sleep(Duration::from_millis(80));
    }
    let retain = |extra: &[&str]| {
        a.env
            .command(&["--json", "ops", "retain", cfg])
            .args(extra)
            .output()
            .unwrap()
    };
    let empty = || {
        assert_eq!(
            json(&retain(&[]))["run_check_counts"],
            serde_json::json!({})
        )
    };
    config(0, false);
    empty();
    assert_success(&a.run(&["workspace", "archive", s["workspace_id"].as_str().unwrap()]));
    assert!(!path.exists());
    config(30, false);
    empty();
    config(0, true);
    empty();
    config(0, false);
    let preview = json(&retain(&[]));
    assert_eq!(preview["run_check_counts"][run], 1);
    assert!(!retain(&["--approve", "other"]).status.success());
    let approved = ["--approve", preview["digest"].as_str().unwrap()];
    assert_success(&retain(&approved));
    assert!(!retain(&approved).status.success());
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(search()["tasks"], serde_json::json!([]));
    let history = json(&a.run(&["--json", "ops", "search", cfg, "devel", "--history"]));
    assert_eq!(history["tasks"][0]["archived_checks"], 1);
    assert_eq!(json(&a.run(&["--json", "runs", "show", run]))["id"], run);
    let other = a.env.dir.path().join("other");
    fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    let p = json(&a.run(&["--json", "project", "add", other.to_str().unwrap()]));
    fs::write(&file, format!("project='{}'\n", p["id"].as_str().unwrap())).unwrap();
    assert_eq!(
        json(&a.run(&["--json", "ops", "search", cfg, "", "--history"]))["tasks"],
        serde_json::json!([])
    );
}

#[test]
fn m22_large_repository() {
    let a = AgentEnv::new("claude_turn", None);
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    for i in 0..3000 {
        fs::write(repo.join(format!("source_{i}.rs")), "// fixture\n").unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "large"]);
    let started = Instant::now();
    let receipt = json(
        &a.env
            .command(&["--json", "dev", "--provider", "claude", "scale"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    parallel_wait(&a, receipt["run_id"].as_str().unwrap(), &["succeeded"]);
    let materialize = started.elapsed();
    let cfg = a.env.dir.path().join("scale.toml");
    fs::write(
        &cfg,
        format!("project='{}'", receipt["project_id"].as_str().unwrap()),
    )
    .unwrap();
    let began = Instant::now();
    let page = json(&a.run(&["--json", "ops", "search", cfg.to_str().unwrap(), "scale"]));
    let search = began.elapsed();
    assert_eq!(page["tasks"][0]["task"], receipt["task_id"]);
    let began = Instant::now();
    let board = json(&a.run(&["--json", "ops", "board", cfg.to_str().unwrap()]));
    assert_eq!(board["runs"], 1);
    eprintln!(
        "3000 files, checkout and fake turn {materialize:?}, search {search:?}, board {:?}",
        began.elapsed()
    );
}

#[test]
fn m22_archive_index_larger_than_socket_frame() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let cfg = a.env.dir.path().join("policy.toml");
    fs::write(&cfg, format!("project='{project}'")).unwrap();
    let entries: std::collections::BTreeMap<_, _> = (0..30000)
        .map(|i| (format!("run_{i:032x}"), 1usize))
        .collect();
    let index = a
        .env
        .paths
        .state_dir
        .join("retention")
        .join(format!("{project}.json"));
    let synthetic = serde_json::to_vec(
        &serde_json::json!({"version":dgc_daemon::store::STORE_VERSION,"data":entries}),
    )
    .unwrap();
    assert!(synthetic.len() > dgc_protocol::MAX_MESSAGE_BYTES);
    dgc_daemon::store::write_atomic(&index, &synthetic).unwrap();
    let began = Instant::now();
    let board = json(&a.run(&["--json", "ops", "board", cfg.to_str().unwrap()]));
    assert_eq!(board["archived"], 30000);
    eprintln!(
        "30000 synthetic archive entries over RPC {:?}",
        began.elapsed()
    );
}

#[test]
fn m23_finalize_rechecks_a_changed_snapshot() {
    let (a, s, path) = drive_setup("exit 0");
    reply(&a, r#"{"verdict":"approved","findings":[]}"#);
    assert_eq!(drive(&a, &s, "100")["reason"], "complete");
    let task = s["task_id"].as_str().unwrap();
    git(&path, &["config", "user.name", "Test"]);
    git(&path, &["config", "user.email", "test@example.invalid"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    fs::write(path.join("file"), "new").unwrap();
    git(&path, &["add", "file"]);
    let finalize = |v: &Value| {
        a.run(&[
            "--json",
            "task",
            "finalize",
            task,
            "--turn",
            s["latest_turn"].as_str().unwrap(),
            "--snapshot",
            v["snapshot"].as_str().unwrap(),
            "--provider",
            "claude",
            "-m",
            "test",
        ])
    };
    assert!(!finalize(&s).status.success());
    let now = json(&a.run(&["--json", "task", "status", task]));
    let result = json(&finalize(&now));
    assert_eq!(result["reason"], "complete");
    // Author plus both consecutive one-token reviews, including the last one.
    assert_eq!(result["observed_output_tokens"], 3);
    let repeat = drive(&a, &s, "1");
    assert_eq!(repeat["reason"], "complete");
    assert_eq!(repeat["observed_output_tokens"], 3);
    assert_success(&a.run(&["task", "wait", task, "--timeout", "5s"]));
}

#[test]
fn m23_wait_tracks_review_shutdown() {
    let (a, s, _) = drive_setup("true");
    let task = s["task_id"].as_str().unwrap();
    assert_success(&a.run(&["task", "verify", task, "check"]));
    assert_eq!(
        a.run(&["task", "wait", task, "--timeout", "5s"])
            .status
            .code(),
        Some(5)
    );
    reply(&a, r#"{"verdict":"approved","findings":[]}"#);
    // Synthetic: the provider sends a result but takes time to exit on EOF.
    let file = a.env.dir.path().join("reply.jsonl");
    let slow = fs::read_to_string(&file).unwrap().replace(
        r#"{"expect_eof":true}"#,
        "{\"sleep_ms\":1300}\n{\"expect_eof\":true}",
    );
    fs::write(file, slow).unwrap();
    let r = json(&a.run(&["--json", "task", "review", task, "--provider", "claude"]));
    let reviewer = r["agent_id"].as_str().unwrap();
    a.wait_state(reviewer, "idle");
    let result = json(&a.run(&["--json", "task", "status", task]));
    assert_eq!(result["state"], "running");
    assert_success(&a.run(&["task", "wait", task, "--timeout", "8s"]));
    assert_eq!(a.agent(reviewer)["state"], "stopped");
}

#[test]
fn m23_failed_checks_need_attention() {
    let (a, s, _) = drive_setup("exit 1");
    let task = s["task_id"].as_str().unwrap();
    assert_success(&a.run(&["task", "verify", task, "check"]));
    assert_eq!(
        a.run(&["task", "wait", task, "--timeout", "5s"])
            .status
            .code(),
        Some(3)
    );
    assert_eq!(
        json(&a.run(&["--json", "attention"]))["items"][0]["kind"],
        "check_failed"
    );
    let page = json(&a.run(&["--json", "runs", "show", s["run_id"].as_str().unwrap()]));
    let file = a.env.dir.path().join("ops.toml");
    fs::write(
        &file,
        format!("project={}\n[goals]\nship=['{task}']", page["project_id"]),
    )
    .unwrap();
    let board = json(&a.run(&["--json", "ops", "board", file.to_str().unwrap()]));
    assert_eq!(board["goals"][0]["verified"], 0);
    assert_eq!(board["attention"][0]["reason"], "check_failed");
}

#[test]
fn m23_codex_resume_can_finish_after_repair() {
    // Synthetic counters from successive turns on the same Codex thread.
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    let fixture = |resume, n: u64| {
        let mut input = r#"{"send":{"id":"${turn}","result":{"turn":{"id":"t"}}}}
"#
        .to_owned();
        for msg in [
            serde_json::json!({"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"t","status":"inProgress"}}}),
            serde_json::json!({"method":"thread/tokenUsage/updated","params":{"threadId":"thread-1","turnId":"t","tokenUsage":{"total":{"inputTokens":n,"outputTokens":n,"totalTokens":2*n}}}}),
            serde_json::json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"t","status":"completed"}}}),
        ] {
            input.push_str(&format!("{}\n", serde_json::json!({"send":msg})));
        }
        input.push_str(r#"{"expect_eof":true}"#);
        codex_turn_fixture(&a, resume, &input);
    };
    fixture(false, 5);
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    let command = r#"test -f "$(git rev-parse --git-path once)" || { touch "$(git rev-parse --git-path once)"; exit 1; }"#;
    fs::write(
        repo.join("dgc.json"),
        serde_json::json!({"version":1,"scripts":{"check":{"command":command}}}).to_string(),
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "check"]);
    let receipt = json(
        &a.env
            .command(&["--json", "dev", "fix"])
            .current_dir(repo)
            .output()
            .unwrap(),
    );
    parallel_wait(&a, receipt["run_id"].as_str().unwrap(), &["succeeded"]);
    assert_success(&a.run(&[
        "script",
        "trust",
        "--workspace",
        receipt["workspace_id"].as_str().unwrap(),
        "--yes",
    ]));
    fixture(true, 12);
    reply(&a, r#"{"verdict":"approved","findings":[]}"#);
    let s = json(&a.run(&[
        "--json",
        "task",
        "status",
        receipt["task_id"].as_str().unwrap(),
    ]));
    let result = drive(&a, &s, "100");
    assert_eq!(result["reason"], "complete", "{result}");
    // Codex cumulative 12, plus the independent Claude review's one token.
    let usage = json(&a.run(&[
        "--json",
        "usage",
        "--agent",
        receipt["agent_id"].as_str().unwrap(),
    ]));
    assert_eq!(usage["codex"]["output_tokens"]["observed"], 12);
    assert_eq!(result["observed_output_tokens"], 13);
}

#[test]
fn m25_restore_and_fork_preserve_source() {
    let a = AgentEnv::new("claude_turn", None);
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(repo.join(".gitignore"), "ignored\n").unwrap();
    fs::write(repo.join("base"), "initial\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "initial"]);
    let wrap = a.env.dir.path().join("bin/claude");
    let original = fs::read_to_string(&wrap).unwrap();
    fs::write(
        &wrap,
        original.replace(
            "DGC_FAKE_TIMEOUT_MS",
            r#"{ IFS= read -r init && printf '%s\n' "$init"
IFS= read -r msg || exit 1
echo staged >base
git add base
echo work >base
echo fresh >new
echo private >ignored
printf '%s\n' "$msg"
cat
} | DGC_FAKE_TIMEOUT_MS"#,
        ),
    )
    .unwrap();
    let s = json(
        &a.env
            .command(&[
                "--json",
                "dev",
                "--checkpoints",
                "--provider",
                "claude",
                "first input",
            ])
            .current_dir(repo)
            .output()
            .unwrap(),
    );
    let task = s["task_id"].as_str().unwrap();
    parallel_wait(&a, s["run_id"].as_str().unwrap(), &["succeeded"]);
    fs::write(&wrap, original).unwrap();
    let path = PathBuf::from(
        stdout(&a.run(&["workspace", "path", s["workspace_id"].as_str().unwrap()])).trim(),
    );
    let history = || json(&a.run(&["--json", "task", "checkpoints", task]));
    let h = history();
    let turn = h["turns"][0]["turn_id"].as_str().unwrap();
    let before = json(&a.run(&[
        "--json",
        "task",
        "restore",
        task,
        "--turn",
        turn,
        "--before",
        "--dry-run",
    ]));
    assert_eq!(before["base"], s["base"]);
    let source = path.join("new");
    fs::write(&source, "later").unwrap();
    assert_success(&a.run(&["task", "send", task, "later prompt"]));
    a.run(&["task", "wait", task, "--timeout", "10s"]);
    let h = history();
    assert_eq!(h["turns"][1]["turn_id"], turn);
    assert!(h["turns"][0]["after"]["checkpoint"].is_string(), "{h}");
    let patch = json(&a.run(&["--json", "task", "diff", task, "--turn", turn]))["patch"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        patch.contains("+fresh")
            && patch.contains("+work")
            && !patch.contains("private")
            && !patch.contains("later")
            && !patch.contains("staged"),
        "{patch}"
    );
    let preview = json(&a.run(&[
        "--json",
        "task",
        "restore",
        task,
        "--turn",
        turn,
        "--dry-run",
    ]));
    assert!(preview["path"].is_null());
    let ws = json(&a.run(&["--json", "task", "restore", task, "--turn", turn]));
    let dest = PathBuf::from(ws["path"].as_str().unwrap());
    assert_ne!(dest, path);
    assert_eq!(fs::read_to_string(dest.join("new")).unwrap(), "fresh\n");
    assert_eq!(fs::read_to_string(dest.join("base")).unwrap(), "work\n");
    assert!(!dest.join("ignored").exists());
    assert_eq!(fs::read_to_string(source).unwrap(), "later");
    git(&path, &["diff", "--cached", "--exit-code", "--", "new"]);
    let fork = [
        "--json",
        "task",
        "fork",
        task,
        "--turn",
        turn,
        "--provider",
        "claude",
        "continue",
    ];
    let mut preview = fork.to_vec();
    preview.push("--dry-run");
    let prompt = json(&a.run(&preview))["prompt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        prompt.contains("first input")
            && prompt.contains("pong")
            && !prompt.contains("later prompt")
    );
    let f = json(&a.run(&fork));
    assert_ne!(s["workspace_id"], f["workspace_id"]);
    assert_eq!(f["base"], ws["base_ref"]);
    parallel_wait(&a, f["run_id"].as_str().unwrap(), &["succeeded"]);
    git(&path, &["rm", "-q", "--cached", "-f", "base"]);
    fs::write(path.join(".gitignore"), "ignored\nbase\n").unwrap();
    fs::write(path.join("base"), "private local copy").unwrap();
    assert_success(&a.run(&["task", "send", task, "remove"]));
    a.run(&["task", "wait", task, "--timeout", "10s"]);
    let latest = history();
    let id = latest["turns"][0]["turn_id"].as_str().unwrap();
    assert_ne!(id, turn);
    assert_ne!(id, h["turns"][0]["turn_id"]);
    let clean = json(&a.run(&["--json", "task", "restore", task, "--turn", id]));
    assert!(
        !Path::new(clean["path"].as_str().unwrap())
            .join("base")
            .exists()
    );
    git(
        &path,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},module", s["base"].as_str().unwrap()),
        ],
    );
    fs::create_dir(path.join("module")).unwrap();
    assert_success(&a.run(&["task", "send", task, "with submodule"]));
    a.run(&["task", "wait", task, "--timeout", "10s"]);
    let last = history();
    assert_eq!(last["turns"][1]["turn_id"], id);
    assert!(last["turns"][0]["after"]["snapshot"].is_string());
    assert!(last["turns"][0]["after"]["checkpoint"].is_null());
}

#[test]
fn m25_dirty_without_opt_in_is_not_recoverable() {
    let (a, s, path) = drive_setup("true");
    fs::write(path.join("new"), "untouched").unwrap();
    let task = s["task_id"].as_str().unwrap();
    assert_success(&a.run(&["task", "send", task, "next"]));
    a.run(&["task", "wait", task, "--timeout", "10s"]);
    let history = json(&a.run(&["--json", "task", "history", task]));
    let turn = history["turns"][0]["turn_id"].as_str().unwrap();
    assert_eq!(history["turns"][1]["turn_id"], s["latest_turn"]);
    assert!(history["turns"][0]["after"]["checkpoint"].is_null());
    let out = a.run(&["task", "restore", task, "--turn", turn]);
    assert!(!out.status.success() && stderr(&out).contains("checkpoint missing"));
}
