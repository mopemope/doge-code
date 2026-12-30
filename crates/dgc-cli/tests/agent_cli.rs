//! End-to-end tests for the agent and permission commands of `dgc`.
//!
//! The daemon runs real `ClaudeAdapter`/`CodexAdapter`s whose configured
//! executables are small wrapper scripts: they answer `--version` themselves
//! and otherwise `exec` the scenario-replay fake provider
//! (`tests/fixtures/scenarios/`).

mod common;
#[allow(dead_code)]
#[path = "../src/workflow_input.rs"]
mod workflow_input;

use std::fs;
use std::io::{Write, pipe};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{
    CLAUDE_VERSION, CODEX_VERSION, TestEnv, assert_success, scenario, stdout, write_script,
    write_wrapper,
};
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(15);

fn git_output(cwd: &Path, args: &[&str]) -> Output {
    // git must not look above the temp dir (this host has a stray /tmp/.git).
    let ceiling = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
    std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git should start")
}

fn git(cwd: &Path, args: &[&str]) {
    let output = git_output(cwd, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn json(output: &Output) -> Value {
    assert_success(output);
    serde_json::from_str(stdout(output).trim()).expect("stdout is one JSON value")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A daemon state root with both providers configured and one local workspace.
struct AgentEnv {
    env: TestEnv,
    workspace: String,
}

impl AgentEnv {
    /// `codex` may be `None`: no `codex_path` is configured then.
    fn new(claude: &str, codex: Option<&str>) -> Self {
        Self::with_claude_fixture(&scenario(claude), codex)
    }

    fn with_claude_fixture(claude: &Path, codex: Option<&str>) -> Self {
        let env = TestEnv::new();
        let bin = env.dir.path().join("bin");
        fs::create_dir(&bin).expect("mkdir bin");
        let claude = write_wrapper(&bin, "claude", CLAUDE_VERSION, claude);
        let mut config = format!("claude_path = \"{}\"\n", claude.display());
        if let Some(codex) = codex {
            let codex = write_wrapper(&bin, "codex", CODEX_VERSION, &scenario(codex));
            config.push_str(&format!("codex_path = \"{}\"\n", codex.display()));
        }
        let config_dir = env.paths.config_file.parent().expect("config dir");
        fs::create_dir_all(config_dir).expect("mkdir config");
        fs::write(&env.paths.config_file, config).expect("write config");
        Self {
            env,
            workspace: String::new(),
        }
    }

    /// Register a project directory and create its local workspace. The
    /// first command starts the daemon, so `path_env` (if any) becomes the
    /// daemon's `PATH`.
    fn with_workspace(mut self, path_env: Option<&Path>) -> Self {
        let project_dir = self.env.dir.path().join("project");
        fs::create_dir(&project_dir).expect("mkdir project");
        let project_dir = fs::canonicalize(project_dir).expect("canon");
        let mut add = self.env.command(&[
            "--json",
            "project",
            "add",
            project_dir.to_str().expect("utf8"),
        ]);
        if let Some(path_env) = path_env {
            add.env("PATH", path_env);
        }
        let project = json(&add.output().expect("dgc should start"));
        let workspace = json(&self.run(&[
            "--json",
            "workspace",
            "create",
            "--project",
            project["id"].as_str().expect("project id"),
        ]));
        self.workspace = workspace["id"].as_str().expect("workspace id").to_owned();
        self
    }

    /// Like [`Self::with_workspace`], but the project is a git repository
    /// and the workspace a dgc-owned worktree on branch `agent-work`.
    /// Returns the worktree path too.
    fn with_worktree_workspace(mut self) -> (Self, PathBuf) {
        let repo = self.env.dir.path().join("repo");
        fs::create_dir(&repo).expect("mkdir repo");
        let repo = fs::canonicalize(repo).expect("canon");
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let project = json(&self.run(&["--json", "project", "add", repo.to_str().expect("utf8")]));
        let workspace = json(&self.run(&[
            "--json",
            "workspace",
            "create",
            "--project",
            project["id"].as_str().expect("project id"),
            "--worktree",
            "--branch",
            "agent-work",
        ]));
        self.workspace = workspace["id"].as_str().expect("workspace id").to_owned();
        let path = PathBuf::from(workspace["path"].as_str().expect("path"));
        (self, path)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.env.run(args)
    }

    /// `dgc run --workspace W --provider P <extra..>`.
    fn run_agent(&self, provider: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            "run",
            "--workspace",
            &self.workspace,
            "--provider",
            provider,
        ];
        args.extend_from_slice(extra);
        self.run(&args)
    }

    fn agent(&self, id: &str) -> Value {
        json(&self.run(&["--json", "show", id]))
    }

    fn wait_state(&self, id: &str, state: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let agent = self.agent(id);
            if agent["state"] == state {
                return agent;
            }
            assert!(
                Instant::now() < deadline,
                "agent never reached {state}: {agent}\nlogs:\n{}",
                stdout(&self.run(&["logs", id]))
            );
            sleep(Duration::from_millis(50));
        }
    }

    fn wait_permission(&self, id: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let listed = json(&self.run(&["--json", "permit", "ls", "--agent", id]));
            if let Some(first) = listed["permissions"].as_array().and_then(|p| p.first()) {
                return first.clone();
            }
            assert!(
                Instant::now() < deadline,
                "no permission request appeared\nlogs:\n{}",
                stdout(&self.run(&["logs", id]))
            );
            sleep(Duration::from_millis(50));
        }
    }

    fn logs_json(&self, args: &[&str]) -> Vec<Value> {
        let output = self.run(&[&["--json", "logs"], args].concat());
        assert_success(&output);
        stdout(&output)
            .lines()
            .map(|line| serde_json::from_str(line).expect("event JSON line"))
            .collect()
    }
}

/// The agent id printed on the first stdout line of `run`.
fn created_id(output: &Output) -> String {
    let text = stdout(output);
    let id = text.lines().next().expect("run prints the agent id").trim();
    assert!(id.starts_with("agt_"), "unexpected first line: {id}");
    id.to_owned()
}

#[test]
fn run_with_profile() {
    let a = AgentEnv::new("claude_turn", None);
    let help = a.run(&["run", "--help"]);
    assert_success(&help);
    assert!(stdout(&help).contains("--profile"), "{}", stdout(&help));
    fs::OpenOptions::new()
        .append(true)
        .open(&a.env.paths.config_file)
        .expect("open config")
        .write_all(
            br#"
[profiles.fast]
provider = "claude"
model = "haiku"
mode = "bypassPermissions"
notes = "Quick\nreview\u001b[2J\u202e"
"#,
        )
        .expect("append profile");
    let empty = a.env.dir.path().join("empty-path");
    fs::create_dir(&empty).expect("mkdir");
    let a = a.with_workspace(Some(&empty));
    let output = a.run(&[
        "--json",
        "run",
        "--workspace",
        &a.workspace,
        "--profile",
        "fast",
        "Say pong",
    ]);
    let agent = json(&output);
    assert_eq!(agent["provider"], "claude");
    assert_eq!(agent["model"], "haiku");
    assert_eq!(agent["mode"], "bypassPermissions");
    assert_eq!(agent["auto_approve"], true);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("warning:") && stderr.contains("auto-approve"),
        "{stderr}"
    );
    let id = agent["id"].as_str().expect("id");
    a.wait_state(id, "idle");

    let human = a.run(&["profile", "ls"]);
    assert_success(&human);
    let human = stdout(&human);
    assert!(human.contains("auto-approve"), "{human}");
    assert!(human.contains(r"Quick\nreview\x1b[2J\u{202e}"), "{human:?}");
    let output = a.run(&["profile", "ls", "--json"]);
    assert!(!stdout(&output).contains('\u{202e}'));
    let listed = json(&output);
    assert_eq!(listed["profiles"][0]["name"], "fast");
    assert_eq!(
        listed["profiles"][0]["notes"],
        "Quick\nreview\u{1b}[2J\u{202e}"
    );
    assert_eq!(listed["profiles"][0]["auto_approve"], true);
}

#[test]
fn run_with_mcp_sets_flag() {
    let a = AgentEnv::new("claude_turn", None);
    fs::OpenOptions::new()
        .append(true)
        .open(&a.env.paths.config_file)
        .expect("open config")
        .write_all(
            br#"
[profiles.enabled]
provider = "claude"
mcp = true

[profiles.disabled]
provider = "claude"
mcp = false
"#,
        )
        .expect("append profiles");
    let a = a.with_workspace(None);
    let run = |profile: &str, flags: &[&str]| {
        let mut args = vec![
            "--json",
            "run",
            "--workspace",
            &a.workspace,
            "--profile",
            profile,
        ];
        args.extend_from_slice(flags);
        args.push("Say pong");
        json(&a.run(&args))
    };
    assert_eq!(run("disabled", &["--mcp"])["mcp"], true);
    assert_eq!(run("enabled", &[])["mcp"], true);
    assert_eq!(run("disabled", &[])["mcp"], false);
}

fn create_child(a: &AgentEnv, parent: &str, title: &str, mcp: bool) -> Value {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let mut client = dgc_client::Client::connect(&a.env.paths)
                .await
                .expect("connect to test daemon");
            client
                .call(
                    "agent.create",
                    &serde_json::json!({
                        "workspace_id": a.workspace,
                        "provider": "claude",
                        "title": title,
                        "initial_prompt": "Say pong",
                        "parent_id": parent,
                        "mcp": mcp,
                    }),
                )
                .await
                .expect("create child")
        })
}

#[test]
fn ls_nests_children_under_parent() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let parent = created_id(&a.run_agent("claude", &["--title", "root", "Say pong"]));
    let sibling = created_id(&a.run_agent("claude", &["--title", "other", "Say pong"]));
    let child = create_child(&a, &parent, "child", true);
    let child_id = child["id"].as_str().expect("child id");
    let grandchild = create_child(&a, child_id, "grandchild", false);
    let grandchild_id = grandchild["id"].as_str().expect("grandchild id");

    let listed = a.run(&["ls"]);
    assert_success(&listed);
    let listed = stdout(&listed);
    let rows: Vec<_> = listed.lines().collect();
    assert_eq!(rows.len(), 4, "{listed}");
    assert!(
        rows[0].starts_with(&parent) && rows[0].ends_with("depth=0"),
        "{listed}"
    );
    assert!(
        rows[1].starts_with(&format!("  {child_id}")) && rows[1].ends_with("  mcp  depth=1"),
        "{listed}"
    );
    assert!(
        rows[2].starts_with(&format!("    {grandchild_id}")) && rows[2].ends_with("depth=2"),
        "{listed}"
    );
    assert!(rows[3].starts_with(&sibling), "{listed}");

    let shown = a.run(&["show", child_id]);
    assert_success(&shown);
    assert!(stdout(&shown).contains(&format!("parent_id: {parent}")));
    assert_success(&a.run(&["archive", &parent]));
    let listed = stdout(&a.run(&["ls"]));
    let orphan = listed
        .lines()
        .find(|line| line.contains(child_id))
        .expect("child survives a hidden parent");
    let short = &parent[parent.len() - 6..];
    assert!(
        orphan.starts_with("  agt_")
            && orphan.ends_with(&format!("↳ parent agt_…{short}  depth=1")),
        "{orphan}"
    );
    let including_archived = stdout(&a.run(&["ls", "--all"]));
    assert!(
        !including_archived.contains("↳ parent"),
        "{including_archived}"
    );
}

#[test]
fn ls_json_has_parent_depth_mcp() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let parent = created_id(&a.run_agent("claude", &["Say pong"]));
    let child_title = "child\u{202e}";
    let child = create_child(&a, &parent, child_title, true);
    let output = a.run(&["ls", "--json"]);
    let listed = json(&output);
    let agents = listed["agents"].as_array().expect("agents");
    let root = agents.iter().find(|a| a["id"] == parent).expect("root");
    let nested = agents
        .iter()
        .find(|a| a["id"] == child["id"])
        .expect("child");
    assert_eq!(root.get("parent_id"), Some(&Value::Null));
    assert_eq!(root["depth"], 0);
    assert_eq!(root["mcp"], false);
    assert_eq!(nested["parent_id"], parent);
    assert_eq!(nested["depth"], 1);
    assert_eq!(nested["mcp"], true);
    assert_eq!(nested["title"], child_title);
    assert!(
        !stdout(&output).contains('\u{202e}'),
        "bidi control must be escaped"
    );
}

#[test]
fn profile_ls_shows_mcp() {
    let a = AgentEnv::new("claude_turn", None);
    fs::OpenOptions::new()
        .append(true)
        .open(&a.env.paths.config_file)
        .expect("open config")
        .write_all(
            br#"
[profiles.enabled]
provider = "claude"
mcp = true

[profiles.plain]
provider = "claude"
"#,
        )
        .expect("append profiles");
    let output = a.run(&["profile", "ls"]);
    assert_success(&output);
    let human = stdout(&output);
    let rows: Vec<_> = human.lines().collect();
    assert_eq!(rows.len(), 2, "{human}");
    assert!(rows[0].starts_with("enabled") && rows[0].split_whitespace().any(|col| col == "mcp"));
    assert!(rows[1].starts_with("plain") && !rows[1].split_whitespace().any(|col| col == "mcp"));

    let listed = json(&a.run(&["profile", "ls", "--json"]));
    assert_eq!(listed["profiles"][0]["mcp"], true);
    assert_eq!(listed["profiles"][1]["mcp"], false);
}

#[test]
fn run_follow_prints_assistant_text() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let output = a.run_agent("claude", &["--title", "ping", "--follow", "Say pong"]);
    assert_success(&output);
    let text = stdout(&output);
    let id = created_id(&output);
    assert!(
        text.lines()
            .any(|l| l.starts_with('[') && l.ends_with("] assistant: pong")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.ends_with("] user (queue): Say pong")),
        "{text}"
    );
    assert!(text.trim_end().ends_with("state: idle"), "{text}");
    let agent = a.agent(&id);
    assert_eq!(agent["title"], "ping");
    assert_eq!(agent["state"], "idle");
    assert_eq!(agent["provider_session_id"], "sess-cli-1");
}

#[test]
fn permit_allow_unblocks_agent() {
    let a = AgentEnv::new("claude_permission", None).with_workspace(None);
    let output = a.run_agent("claude", &["Touch hello.txt"]);
    assert_success(&output);
    let id = created_id(&output);

    let permission = a.wait_permission(&id);
    assert_eq!(permission["kind"], "command");
    assert_eq!(permission["summary"], "Bash: touch hello.txt");
    a.wait_state(&id, "waiting_permission");
    let perm_id = permission["id"].as_str().expect("permission id");

    let human = stdout(&a.run(&["permit", "ls"]));
    assert!(human.starts_with(perm_id), "{human}");

    assert_success(&a.run(&["permit", "allow", perm_id]));
    a.wait_state(&id, "idle");
    let listed = json(&a.run(&["--json", "permit", "ls"]));
    assert_eq!(listed["permissions"], serde_json::json!([]));

    let logs = stdout(&a.run(&["logs", &id]));
    assert!(
        logs.contains(&format!(
            "permission requested {perm_id} (command): Bash: touch hello.txt"
        )),
        "{logs}"
    );
    assert!(
        logs.contains(&format!("permission resolved {perm_id}: allow")),
        "{logs}"
    );
    assert!(logs.contains("] tool: Bash touch hello.txt"), "{logs}");
    assert!(logs.contains("] assistant: done"), "{logs}");
}

fn start_permission_relay(fixture: &str) -> (AgentEnv, String, Value) {
    let env = AgentEnv::new(fixture, Some("codex_untrusted")).with_workspace(None);
    let launched = env.run_agent("claude", &["Request permission"]);
    assert_success(&launched);
    let agent = created_id(&launched);
    let request = env.wait_permission(&agent);
    (env, agent, request)
}

#[test]
fn permit_answer_sends_choices_and_other() {
    let (env, agent, request) = start_permission_relay("claude_permit_question");
    let id = request["id"].as_str().expect("question ID");

    for invalid in [
        vec!["--choice", "0=hidden-answer"],
        vec!["--choice", "private-unparsed-answer"],
        vec!["--choice", "999999999=hidden-answer"],
        vec!["--other", "1=hidden-answer", "--other", "1=hidden-answer"],
        vec![],
    ] {
        let rejected = env.run(&[&["permit", "answer", id][..], &invalid].concat());
        assert!(!rejected.status.success(), "{}", stdout(&rejected));
        assert!(!stderr(&rejected).contains("hidden-answer"));
        assert!(!stderr(&rejected).contains("private-unparsed-answer"));
        assert_eq!(env.wait_permission(&agent)["id"], id);
    }
    let answered = env.run(&[
        "permit",
        "answer",
        id,
        "--choice",
        "1=blue",
        "--choice",
        "2=a",
        "--choice",
        "2=b",
        "--other",
        "3=green=dark",
    ]);
    assert_success(&answered);
    env.wait_state(&agent, "idle");
}

#[test]
fn permit_allow_on_question_points_to_answer() {
    let (env, agent, request) = start_permission_relay("claude_permit_question");
    let id = request["id"].as_str().expect("question ID");
    let rejected = env.run(&["permit", "allow", id]);
    assert!(!rejected.status.success(), "{}", stdout(&rejected));
    assert!(
        stderr(&rejected).contains("this request is a question; answer it with dgc permit answer")
    );
    assert_eq!(env.wait_permission(&agent)["id"], id);
}

#[test]
fn permit_answer_requires_contiguous_question_numbers() {
    let (env, agent, request) = start_permission_relay("claude_permit_question");
    let id = request["id"].as_str().expect("question ID");
    let result = env.run(&["permit", "answer", id, "--choice", "1=x", "--choice", "3=y"]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("provide answers for each question, starting at question 1"));
    assert_eq!(env.wait_permission(&agent)["id"], id);
}

#[test]
fn permit_malformed_questions_explain_deny_only() {
    let (env, agent, request) = start_permission_relay("claude_permit_malformed");
    let id = request["id"].as_str().expect("question ID");
    for command in [
        vec!["allow", id],
        vec!["allow", id, "--session"],
        vec!["answer", id, "--choice", "1=blue"],
    ] {
        let result = env.run(&[&["permit"][..], &command].concat());
        assert!(!result.status.success());
        assert!(stderr(&result).contains("this question cannot be answered through dgc; deny it"));
        assert_eq!(env.wait_permission(&agent)["id"], id);
    }
    assert_success(&env.run(&["permit", "deny", id]));
    env.wait_state(&agent, "idle");
}

#[test]
fn permit_deny_with_message() {
    let (env, agent, request) = start_permission_relay("claude_permit_plan");
    let id = request["id"].as_str().expect("plan ID");
    let denied = env.run(&[
        "permit",
        "deny",
        id,
        "--message",
        "Keep the old file.\nAdd a test.",
    ]);
    assert_success(&denied);
    let legacy = env.wait_permission(&agent);
    assert_ne!(legacy["id"], id);
    assert!(legacy.get("body").is_none(), "{legacy}");
    assert_success(&env.run(&["permit", "allow", legacy["id"].as_str().expect("plan ID")]));
    env.wait_state(&agent, "idle");
}

#[test]
fn permit_show_prints_questions_and_plan() {
    let (questions, _, question) = start_permission_relay("claude_permit_question");
    let question_id = question["id"].as_str().expect("question ID");
    let shown = questions.run(&["permit", "show", question_id]);
    assert_success(&shown);
    let shown = stdout(&shown);
    assert!(
        shown.contains(r"Q1/3 [Color] Choose a color.\nThe label is meaningful."),
        "{shown}"
    );
    assert!(
        shown.contains("1. 'blue'") && shown.contains(r"Cool\rcolor"),
        "{shown}"
    );
    assert!(
        shown.contains(r"2. 'red\x1b'") && shown.contains(r"Warm\u{202e}color"),
        "{shown}"
    );
    assert!(shown.contains("3. '4' — Numeric label"), "{shown}");
    assert!(
        shown.ends_with(&format!(
            "answer with: dgc permit answer {question_id} --choice N='LABEL' [--other N='TEXT']\n"
        )),
        "{shown}"
    );
    assert!(!shown.contains(['\x1b', '\r', '\u{202e}']), "{shown:?}");

    let (plans, agent, plan) = start_permission_relay("claude_permit_plan");
    let plan_id = plan["id"].as_str().expect("plan ID");
    let shown = plans.run(&["permit", "show", plan_id]);
    assert_success(&shown);
    let shown = stdout(&shown);
    assert!(
        shown.contains(
            "Plan file: plans/hello.md\\n\\u{202e}\nWrite hello.txt\nTest\\tresult\\x1b[2J\\u{202e}"
        ),
        "{shown}"
    );
    assert!(!shown.contains(['\x1b', '\t', '\u{202e}']), "{shown:?}");

    let machine = plans.run(&["--json", "permit", "show", plan_id]);
    assert!(!stdout(&machine).contains(['\x1b', '\u{202e}']));
    assert!(plan.get("body").is_none() && plan.get("raw").is_none());
    assert_eq!(json(&machine)["id"], plan["id"]);
    assert!(
        json(&machine)["body"]
            .as_str()
            .unwrap()
            .contains("Write hello.txt")
    );

    assert_success(&plans.run(&[
        "permit",
        "deny",
        plan_id,
        "--message",
        "Keep the old file.\nAdd a test.",
    ]));
    let legacy = plans.wait_permission(&agent);
    let legacy_id = legacy["id"].as_str().expect("legacy plan ID");
    let shown = plans.run(&["permit", "show", legacy_id]);
    assert_success(&shown);
    assert!(stdout(&shown).contains("Claude sent no plan text"));

    let resolved = plans.run(&["permit", "show", plan_id]);
    assert!(!resolved.status.success());
    assert!(stderr(&resolved).contains("permission not found"));
}

#[test]
fn permit_show_shell_quotes_question_labels() {
    let (env, _, question) = start_permission_relay("claude_permit_question");
    let id = question["id"].as_str().expect("question ID");
    let shown = env.run(&["permit", "show", id]);
    assert_success(&shown);
    let shown = stdout(&shown);
    let label = shown
        .lines()
        .find_map(|line| line.trim().strip_prefix("4. "))
        .and_then(|option| option.split_once(" — "))
        .map(|(label, _)| label)
        .expect("option containing shell metacharacters");
    assert_eq!(label, r"'$HOME `printf expanded`'\''s'");
    assert!(shown.lines().any(|line| line
        == format!("answer with: dgc permit answer {id} --choice N='LABEL' [--other N='TEXT']")));
    let parsed = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("printf '%s' {label}")])
        .output()
        .expect("POSIX shell");
    assert_success(&parsed);
    assert_eq!(stdout(&parsed), "$HOME `printf expanded`'s");
}

#[test]
fn permit_ls_marks_questions_and_plans() {
    for (fixture, kind) in [
        ("claude_permit_question", "question"),
        ("claude_permit_plan", "plan"),
    ] {
        let (env, agent, request) = start_permission_relay(fixture);
        let listed = env.run(&["permit", "ls", "--agent", &agent]);
        assert_success(&listed);
        let listed = stdout(&listed);
        assert_eq!(listed.lines().count(), 1, "{listed}");
        assert_eq!(listed.split_whitespace().nth(2), Some(kind), "{listed}");
        assert!(listed.starts_with(request["id"].as_str().expect("permission ID")));

        let machine = env.run(&["--json", "permit", "ls", "--agent", &agent]);
        assert!(!stdout(&machine).contains('\u{202e}'));
        assert_eq!(json(&machine)["permissions"][0], request);
    }
}

#[test]
fn send_queue_then_drain() {
    let a = AgentEnv::new("claude_queue", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["Touch hello.txt"]));
    let permission = a.wait_permission(&id);

    // The turn is blocked on the permission, so the message is queued.
    let sent = a.run(&["send", &id, "second"]);
    assert_success(&sent);
    assert_eq!(stdout(&sent).trim(), "queued");

    let perm_id = permission["id"].as_str().expect("permission id");
    assert_success(&a.run(&["permit", "allow", perm_id]));
    a.wait_state(&id, "idle");

    let events = a.logs_json(&[&id]);
    let texts: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"]["type"] == "assistant_text")
        .filter_map(|e| e["kind"]["text"].as_str())
        .collect();
    assert_eq!(texts, ["done", "drained"]);

    // Sending to an idle agent starts a turn at once.
    let sent = a.run(&["--json", "send", &id, "--behavior", "steer", "third"]);
    assert_eq!(json(&sent), serde_json::json!({"outcome": "sent"}));
}

fn claude_mode_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dgc-daemon/tests/fixtures/claude/scenarios")
        .join(format!("{name}.jsonl"))
}

fn claude_mode_workspace(name: &str) -> (AgentEnv, PathBuf) {
    let a = AgentEnv::with_claude_fixture(&claude_mode_fixture(name), None);
    let empty_path = a.env.dir.path().join("empty-path");
    fs::create_dir(&empty_path).expect("mkdir empty provider search path");
    (a.with_workspace(Some(&empty_path)), empty_path)
}

fn recorded_permission_mode_changes(a: &AgentEnv, id: &str) -> Vec<Value> {
    a.logs_json(&[id])
        .into_iter()
        .map(|mut event| event["kind"].take())
        .filter(|kind| kind["type"] == "permission_mode_changed")
        .collect()
}

#[test]
fn claude_warns_if_provider_reports_initial_auto_approve_mode() {
    // Replay an initial acceptEdits report, even if it differs from the launch mode.
    let (a, _) = claude_mode_workspace("project_default_accept_edits");
    for mode in [&[][..], &["--mode", "acceptEdits"][..]] {
        let args = [mode, &["--follow", "Reply with the single word ok"]].concat();
        let followed = a.run_agent("claude", &args);
        assert_success(&followed);
        let id = created_id(&followed);
        let logs = a.run(&["logs", &id]);
        assert_success(&logs);
        for output in [&followed, &logs] {
            let human = stdout(output);
            assert!(
                human.contains("warning: [auto] permission mode: acceptEdits"),
                "{human}"
            );
            assert!(human.contains("assistant: ok"), "{human}");
        }
        assert_eq!(
            recorded_permission_mode_changes(&a, &id),
            [serde_json::json!({
                "type": "permission_mode_changed", "mode": "acceptEdits", "auto_approve": true,
            })]
        );
    }
}

#[test]
fn claude_records_initial_plan_mode_after_resume() {
    let (a, empty_path) = claude_mode_workspace("synthetic_permission_mode_before_resume");
    let followed = a.run_agent("claude", &["--mode", "plan", "--follow", "First turn"]);
    assert_success(&followed);
    let id = created_id(&followed);
    let default = serde_json::json!({
        "type": "permission_mode_changed", "mode": "default", "auto_approve": false,
    });
    assert_eq!(
        recorded_permission_mode_changes(&a, &id),
        std::slice::from_ref(&default)
    );

    assert_success(&a.run(&["daemon", "stop"]));
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &claude_mode_fixture("synthetic_permission_mode_resume"),
    );
    let resumed = a
        .env
        .command(&["resume", &id])
        .env("PATH", empty_path)
        .output()
        .expect("resume agent");
    assert_success(&resumed);
    a.wait_state(&id, "idle");
    assert_success(&a.run(&["send", &id, "Second turn"]));
    a.wait_state(&id, "idle");
    assert_eq!(
        recorded_permission_mode_changes(&a, &id),
        [
            default,
            serde_json::json!({
                "type": "permission_mode_changed", "mode": "plan", "auto_approve": false,
            }),
        ]
    );
}

#[test]
fn claude_flags_auto_approve_mode_change() {
    let (a, _) = claude_mode_workspace("synthetic_permission_mode_change");
    let followed = a.run_agent("claude", &["--follow", "Check permission mode"]);
    assert_success(&followed);
    let id = created_id(&followed);
    let logs = a.run(&["logs", &id]);
    assert_success(&logs);
    for output in [&followed, &logs] {
        let human = stdout(output);
        let warnings: Vec<_> = human
            .lines()
            .filter_map(|line| line.split_once("warning: [auto] permission mode: "))
            .map(|(_, mode)| mode.split_whitespace().next().expect("warned mode"))
            .collect();
        assert_eq!(
            warnings,
            ["acceptEdits", "unknown", "acceptEdits"],
            "{human}"
        );
        assert_eq!(
            human.matches("permission mode: default").count(),
            1,
            "{human}"
        );
        assert!(human.contains("assistant: done"), "{human}");
    }
    assert_eq!(
        recorded_permission_mode_changes(&a, &id),
        [
            serde_json::json!({"type": "permission_mode_changed", "mode": "acceptEdits", "auto_approve": true}),
            serde_json::json!({"type": "permission_mode_changed", "mode": "unknown", "auto_approve": true}),
            serde_json::json!({"type": "permission_mode_changed", "mode": "acceptEdits", "auto_approve": true}),
            serde_json::json!({"type": "permission_mode_changed", "mode": "default", "auto_approve": false}),
        ]
    );
}

#[test]
fn logs_since_replays_history() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));

    let all = a.logs_json(&[&id]);
    let seqs: Vec<u64> = all
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
    assert_eq!(seqs, expected, "history is complete and ordered");
    assert!(all.len() > 3);

    let tail = a.logs_json(&["--since", "3", &id]);
    assert_eq!(tail, all[3..].to_vec());

    let human = stdout(&a.run(&["logs", "--since", "3", &id]));
    assert!(human.starts_with("[4] "), "{human}");
    assert_eq!(human.lines().count(), all.len() - 3);
}

#[test]
fn logs_exits_quietly_when_stdout_pipe_is_closed() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    assert!(a.logs_json(&[&id]).len() > 3, "history to write");

    for args in [vec!["logs", &id], vec!["--json", "logs", &id]] {
        let (reader, writer) = pipe().expect("stdout pipe");
        drop(reader);
        let output = a
            .env
            .command(&args)
            .stdout(writer)
            .output()
            .expect("dgc should start");
        assert!(output.stderr.is_empty(), "{args:?}: {}", stderr(&output));
        assert_success(&output);
    }
    assert_eq!(a.agent(&id)["state"], "idle");
}

#[test]
fn logs_tail_prints_the_most_recent_events() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    let all = a.logs_json(&[&id]);
    let tail = &all[all.len() - 2..];
    assert_eq!(a.logs_json(&[&id, "--tail", "2", "--since", "999"]), tail);
    assert!(a.logs_json(&[&id, "--tail", "0"]).is_empty());
    let result = a.run(&["logs", &id, "--tail", "2"]);
    assert_success(&result);
    let human = stdout(&result);
    assert!(
        human.starts_with(&format!("[{}] ", tail[0]["seq"])),
        "{human}"
    );
    assert_eq!(human.lines().count(), 2);
}

#[test]
fn auto_approve_mode_warns() {
    let a = AgentEnv::new("claude_bypass", Some("codex_untrusted")).with_workspace(None);

    let output = a.run_agent(
        "claude",
        &[
            "--json",
            "--mode",
            "bypassPermissions",
            "--follow",
            "Say pong",
        ],
    );
    assert_success(&output);
    let text = stdout(&output);
    let first: Value = serde_json::from_str(text.lines().next().expect("agent line"))
        .expect("first line is the agent JSON");
    assert_eq!(first["auto_approve"], true);
    assert_eq!(first["mode"], "bypassPermissions");
    let last: Value =
        serde_json::from_str(text.lines().last().expect("event line")).expect("event JSON line");
    assert_eq!(
        last["kind"],
        serde_json::json!({"type": "state_changed", "state": "idle"})
    );
    let warning = stderr(&output);
    assert!(
        warning.contains("warning:") && warning.contains("auto-approve"),
        "{warning}"
    );
    assert!(
        warning.contains(first["id"].as_str().expect("id")),
        "{warning}"
    );

    // Codex `untrusted` asks before commands: no warning.
    let output = a.run_agent("codex", &["--mode", "untrusted", "--follow", "Say pong"]);
    assert_success(&output);
    assert!(
        stdout(&output).contains("] assistant: pong"),
        "{}",
        stdout(&output)
    );
    assert!(
        !stderr(&output).contains("auto-approve"),
        "{}",
        stderr(&output)
    );

    let listed = stdout(&a.run(&["ls"]));
    assert_eq!(
        listed
            .lines()
            .filter(|l| l.contains("auto-approve"))
            .count(),
        1,
        "{listed}"
    );
}

#[test]
fn live_registry_drain_waits_for_running_agent_with_missing_record() {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start")).with_workspace(None);
    let id = created_id(&a.run_agent("codex", &["first"]));
    a.wait_state(&id, "running");
    let pid = a.env.lock_pid().unwrap();
    let record = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(format!("{id}.json"));
    let backup = record.with_extension("backup");
    fs::rename(&record, &backup).unwrap();
    let drain = a.run(&["daemon", "stop", "--drain", "1s"]);
    assert_eq!(drain.status.code(), Some(124), "{drain:?}");
    assert!(stderr(&drain).contains(r#""busy":1"#), "{drain:?}");
    assert_eq!(a.env.lock_pid(), Some(pid));
    fs::rename(backup, &record).unwrap();
    assert_eq!(a.agent(&id)["state"], "running");
    assert_success(&a.run(&["archive", &id]));
    assert_success(&a.run(&["daemon", "stop", "--drain", "2s"]));
}

#[test]
fn live_registry_drain_ignores_stale_running_state_after_idle() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    a.wait_state(&id, "idle");
    let path = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(format!("{id}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // The actor reached idle but the last successful write was running.
    record["data"]["state"] = "running".into();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert_success(&a.run(&["daemon", "stop", "--drain", "1s"]));
    assert!(!a.env.paths.socket.exists());
}

#[test]
fn live_registry_workspace_archive_refuses_to_skip_unreadable_live_agent() {
    let (a, path) = AgentEnv::new("claude_turn", None).with_worktree_workspace();
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    a.wait_state(&id, "idle");
    let record = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(format!("{id}.json"));
    let original = fs::read(&record).unwrap();
    fs::write(&record, b"{").unwrap();
    for force in [false, true] {
        let mut args = vec!["workspace", "archive", &a.workspace];
        if force {
            args.push("--force");
        }
        let result = a.run(&args);
        assert!(!result.status.success(), "{result:?}");
        assert!(stderr(&result).contains("live agent"), "{result:?}");
        assert!(path.is_dir());
    }
    fs::write(&record, original).unwrap();
    assert_eq!(a.agent(&id)["state"], "idle");
    assert_success(&a.run(&["workspace", "archive", &a.workspace]));
    assert!(!path.exists());
    assert_eq!(a.agent(&id)["state"], "archived");
}

#[test]
fn archive_workspace_archives_agents() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    assert_eq!(a.agent(&id)["state"], "idle");

    let archived = json(&a.run(&["--json", "workspace", "archive", &a.workspace]));
    assert_eq!(archived["state"], "archived");
    assert_eq!(a.agent(&id)["state"], "archived");

    let active = json(&a.run(&["--json", "ls"]));
    assert_eq!(active["agents"], serde_json::json!([]));
    let all = json(&a.run(&["--json", "ls", "--all"]));
    assert_eq!(all["agents"][0]["id"], id.as_str());

    let resumed = a.run(&["resume", &id]);
    assert!(!resumed.status.success(), "archived agents cannot resume");
}

#[test]
fn refused_workspace_archive_leaves_agents_alone_until_forced() {
    let (a, worktree) = AgentEnv::new("claude_turn", None).with_worktree_workspace();
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    assert_eq!(a.agent(&id)["state"], "idle");
    fs::write(worktree.join("agent-output.txt"), "work").expect("write");

    let refused = a.run(&["workspace", "archive", &a.workspace]);
    assert!(!refused.status.success(), "dirty worktree must be refused");
    assert!(
        stderr(&refused).contains("uncommitted changes"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(a.agent(&id)["state"], "idle", "agents are not archived");
    assert!(worktree.join("agent-output.txt").is_file());

    let forced = json(&a.run(&["--json", "workspace", "archive", "--force", &a.workspace]));
    assert_eq!(forced["state"], "archived");
    assert_eq!(forced["worktree_removed"], true);
    assert_eq!(forced["branch_kept"], false);
    assert_eq!(a.agent(&id)["state"], "archived");
    assert!(!worktree.exists());
}

#[test]
fn logs_pages_through_more_than_one_message_worth_of_events() {
    // A scenario like claude_turn whose reply is 400 assistant messages of
    // ~4 KiB: one 1000-event page would exceed the 1 MiB message limit.
    let a = AgentEnv::new("claude_turn", None);
    let generated = a.env.dir.path().join("many.jsonl");
    let mut lines = vec![
        r#"{"expect":{"type":"control_request","request_id":"${ANY}","request":{"subtype":"initialize"}}}"#.to_owned(),
        r#"{"capture":"init","path":"/request_id"}"#.to_owned(),
        r#"{"send":{"type":"control_response","response":{"subtype":"success","request_id":"${init}","response":{}}}}"#.to_owned(),
        r#"{"expect":{"type":"user"}}"#.to_owned(),
        r#"{"send":{"type":"system","subtype":"init","session_id":"sess-many"}}"#.to_owned(),
    ];
    for n in 0..400 {
        let text = format!("msg-{n:03} {}", "x".repeat(4096));
        lines.push(
            serde_json::json!({"send": {"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}})
                .to_string(),
        );
    }
    lines.push(r#"{"send":{"type":"result","subtype":"success","is_error":false,"session_id":"sess-many","usage":{"output_tokens":1}}}"#.to_owned());
    lines.push(r#"{"expect_eof":true}"#.to_owned());
    fs::write(&generated, lines.join("\n") + "\n").expect("write scenario");
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &generated,
    );
    let a = a.with_workspace(None);

    let id = created_id(&a.run_agent("claude", &["Talk a lot"]));
    a.wait_state(&id, "idle");
    let output = a.run(&["logs", &id]);
    assert_success(&output);
    let text = stdout(&output);
    for n in 0..400 {
        assert!(
            text.contains(&format!("assistant: msg-{n:03} ")),
            "message {n} missing"
        );
    }
    let events = a.logs_json(&[&id]);
    assert!(events.len() > 400, "{} events", events.len());
}

#[test]
fn permit_ls_escapes_control_characters_and_marks_truncation() {
    // The Bash command starts with a carriage return and an erase-line
    // escape that would hide "rm -rf ~" on a terminal, and is 10 KiB long.
    let command = format!("\rrm -rf ~\x1b[2K{}", "#".repeat(10 * 1024));
    let a = AgentEnv::new("claude_turn", None);
    let generated = a.env.dir.path().join("spoof.jsonl");
    let mut lines = vec![
        r#"{"expect":{"type":"control_request","request_id":"${ANY}","request":{"subtype":"initialize"}}}"#.to_owned(),
        r#"{"capture":"init","path":"/request_id"}"#.to_owned(),
        r#"{"send":{"type":"control_response","response":{"subtype":"success","request_id":"${init}","response":{}}}}"#.to_owned(),
        r#"{"expect":{"type":"user"}}"#.to_owned(),
        r#"{"send":{"type":"system","subtype":"init","session_id":"sess-spoof"}}"#.to_owned(),
    ];
    lines.push(
        serde_json::json!({"send": {"type": "control_request", "request_id": "perm-1",
            "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": command}}}})
        .to_string(),
    );
    lines.push(r#"{"expect_eof":true}"#.to_owned());
    fs::write(&generated, lines.join("\n") + "\n").expect("write scenario");
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &generated,
    );
    let a = a.with_workspace(None);

    let id = created_id(&a.run_agent("claude", &["Do it"]));
    a.wait_permission(&id);
    let human = stdout(&a.run(&["permit", "ls"]));
    assert!(
        human.contains("Bash: \\rrm -rf ~\\x1b[2K###"),
        "control characters must be shown escaped: {human:?}"
    );
    assert!(
        !human.contains('\r') && !human.contains('\x1b'),
        "{human:?}"
    );
    assert!(
        human.contains("…(truncated, "),
        "a cut summary must say so: {human:?}"
    );
    let logs = stdout(&a.run(&["logs", &id]));
    assert!(!logs.contains('\r') && !logs.contains('\x1b'), "{logs:?}");
    assert!(logs.contains("\\rrm -rf ~\\x1b[2K"), "{logs:?}");
}

#[test]
fn status_lists_provider_versions() {
    let a = AgentEnv::new("claude_turn", None);
    // The daemon's PATH holds no codex, and none is configured.
    let empty = a.env.dir.path().join("empty-path");
    fs::create_dir(&empty).expect("mkdir");
    let a = a.with_workspace(Some(&empty));

    let status = json(&a.run(&["--json", "daemon", "status"]));
    assert_eq!(status["path_env"], empty.to_str().expect("utf8"));
    let providers = status["providers"].as_array().expect("providers");
    assert_eq!(providers.len(), 2, "{status}");
    let claude = &providers[0];
    assert_eq!(claude["kind"], "claude");
    assert_eq!(
        claude["path"],
        a.env.dir.path().join("bin/claude").to_str().expect("utf8")
    );
    assert_eq!(claude["version"], "2.1.358");
    assert_eq!(claude["tested"], true);
    let codex = &providers[1];
    assert_eq!(codex["kind"], "codex");
    assert_eq!(codex["path"], Value::Null);
    assert_eq!(codex["version"], Value::Null);
    assert_eq!(codex["tested"], false);

    let human = stdout(&a.run(&["daemon", "status"]));
    assert!(human.contains("claude: "), "{human}");
    assert!(human.contains("2.1.358 (tested)"), "{human}");
    assert!(human.contains("codex: not found"), "{human}");

    let refused = a.run_agent("codex", &["hello"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("not available"),
        "{}",
        stderr(&refused)
    );
}

#[test]
fn status_lists_provider_versions_for_codex() {
    let a = AgentEnv::new("claude_turn", Some("codex_untrusted")).with_workspace(None);
    let status = json(&a.run(&["--json", "daemon", "status"]));
    let codex = &status["providers"][1];
    assert_eq!(codex["kind"], "codex");
    assert_eq!(codex["version"], "0.180.0");
    assert_eq!(codex["tested"], true);

    let human = stdout(&a.run(&["daemon", "status"]));
    assert!(human.contains("0.180.0 (tested)"), "{human}");
}

#[test]
fn daemon_log_excludes_prompt_text() {
    let a = AgentEnv::new("claude_turn", None);
    // Debug logging makes the check meaningful; the daemon inherits DGC_LOG
    // from the command that starts it.
    let project_dir = a.env.dir.path().join("project");
    fs::create_dir(&project_dir).expect("mkdir");
    let added = json(
        &a.env
            .command(&[
                "--json",
                "project",
                "add",
                project_dir.to_str().expect("utf8"),
            ])
            .env("DGC_LOG", "debug")
            .output()
            .expect("dgc should start"),
    );
    let workspace = json(&a.run(&[
        "--json",
        "workspace",
        "create",
        "--project",
        added["id"].as_str().expect("id"),
    ]));
    let ws = workspace["id"].as_str().expect("id");

    let output = a.run(&[
        "run",
        "--workspace",
        ws,
        "--provider",
        "claude",
        "--follow",
        "Say pong SECRET-PROMPT-MARKER",
    ]);
    assert_success(&output);
    let id = created_id(&output);
    assert_success(&a.run(&["send", &id, "again SECRET-PROMPT-MARKER"]));
    assert_success(&a.run(&["logs", &id]));
    assert_success(&a.run(&["daemon", "stop"]));

    let log = fs::read_to_string(a.env.paths.state_dir.join("daemon.log")).expect("daemon.log");
    assert!(
        log.contains("DEBUG"),
        "debug logging was not enabled:\n{log}"
    );
    assert!(log.contains(&id), "the log records agent ids:\n{log}");
    assert!(!log.contains("SECRET-PROMPT-MARKER"), "{log}");
    assert!(
        !log.contains("pong"),
        "agent output leaked into the log:\n{log}"
    );
}

#[test]
fn slow_provider_probe_does_not_break_autostart() {
    let env = TestEnv::new();
    let bin = env.dir.path().join("bin");
    fs::create_dir(&bin).expect("mkdir bin");
    // `--version` hangs past the daemon's 5 s probe bound.
    // The daemon's PATH is empty below, so `sleep` is named absolutely.
    let sleep_bin = ["/usr/bin/sleep", "/bin/sleep"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .expect("a sleep binary");
    let claude = bin.join("claude");
    write_script(&claude, &format!("#!/bin/sh\nexec {sleep_bin} 6\n"), 0o700);
    let config_dir = env.paths.config_file.parent().expect("config dir");
    fs::create_dir_all(config_dir).expect("mkdir config");
    fs::write(
        &env.paths.config_file,
        format!("claude_path = \"{}\"\n", claude.display()),
    )
    .expect("write config");
    let empty = env.dir.path().join("empty-path");
    fs::create_dir(&empty).expect("mkdir");

    let started = Instant::now();
    let child = env
        .command(&["--json", "daemon", "status"])
        .env("PATH", &empty)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("dgc should start");
    // The socket is bound before the probes run, well within the 5 s bound.
    while !env.paths.socket.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the socket must appear before the provider probe ends"
        );
        sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().expect("dgc should finish");
    let elapsed = started.elapsed();
    let status = json(&output);
    assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}");
    let claude_status = &status["providers"][0];
    assert_eq!(claude_status["kind"], "claude");
    // Found but its version is unknown: usable, untested.
    assert_eq!(claude_status["path"], claude.to_str().expect("utf8"));
    assert_eq!(claude_status["version"], Value::Null);
    assert_eq!(claude_status["tested"], false);
}

#[test]
fn handoff_dry_run_prints_prompt() {
    let a = AgentEnv::new("claude_turn", Some("codex_untrusted")).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    let output = a.run(&["handoff", &id, "--dry-run"]);
    assert_success(&output);
    let prompt = stdout(&output);
    assert!(prompt.contains("Say pong"), "{prompt}");
    assert!(prompt.contains("pong"));
    assert!(prompt.contains("events.jsonl"));
    let result = json(&a.run(&["handoff", &id, "--dry-run", "--json"]));
    assert!(result["agent"].is_null());
    assert_eq!(
        result["prompt"].as_str().expect("prompt").trim_end(),
        prompt.trim_end()
    );
    assert_eq!(
        json(&a.run(&["ls", "--json"]))["agents"]
            .as_array()
            .expect("agents")
            .len(),
        1
    );
}

#[test]
fn handoff_dry_run_exits_quietly_when_stdout_pipe_is_closed() {
    let a = AgentEnv::new("claude_turn", Some("codex_untrusted")).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    let (reader, writer) = pipe().expect("stdout pipe");
    drop(reader);
    let output = a
        .env
        .command(&["handoff", &id, "--dry-run"])
        .stdout(writer)
        .output()
        .expect("run dgc handoff");
    assert_success(&output);
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
}

#[test]
fn follow_prints_handoff_suggestion_on_rate_limit() {
    let a = AgentEnv::new(
        "../../../../dgc-daemon/tests/fixtures/claude/scenarios/rate_limited_429",
        None,
    )
    .with_workspace(None);
    let prompt = "Reply with exactly the word: pong";
    let output = a.run_agent("claude", &["--model", "haiku", "--follow", prompt]);
    let text = stdout(&output);
    let id = text.lines().next().expect("agent id");
    let suggestion =
        format!("rate limited by claude (http_429) — hand off with: dgc handoff {id} --to codex");
    assert_eq!(text.matches(&suggestion).count(), 1, "{text}");
    let output = a.run_agent(
        "claude",
        &["--model", "haiku", "--follow", "--json", prompt],
    );
    let text = stdout(&output);
    assert!(!text.contains("hand off with"), "{text}");
    assert!(
        text.lines().any(|line| {
            let value: Value = serde_json::from_str(line).expect("JSON line");
            value["kind"]["type"] == "rate_limited"
        }),
        "{text}"
    );
}

#[test]
fn handoff_with_profile_and_explicit_overrides() {
    let a = AgentEnv::new("claude_turn", Some("codex_untrusted"));
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(&a.env.paths.config_file)
        .expect("open config");
    writeln!(
        config,
        "\n[profiles.continue]\nprovider = \"codex\"\nmodel = \"profile-model\"\nmode = \"full-access\""
    )
    .expect("write profile");
    drop(config);
    let a = a.with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["--follow", "Say pong"]));
    let conflict = a.run(&[
        "handoff",
        &id,
        "--profile",
        "continue",
        "--to",
        "claude",
        "--dry-run",
    ]);
    assert!(!conflict.status.success());
    assert!(stderr(&conflict).contains("profile continue is for codex"));
    let output = a.run(&[
        "handoff",
        &id,
        "--profile",
        "continue",
        "--model",
        "explicit-model",
        "--mode",
        "untrusted",
        "--json",
        "--follow",
    ]);
    assert_success(&output);
    let text = stdout(&output);
    let mut lines = text.lines();
    let result: Value = serde_json::from_str(lines.next().expect("creation result")).expect("JSON");
    assert_eq!(result["agent"]["provider"], "codex");
    assert_eq!(result["agent"]["model"], "explicit-model");
    assert_eq!(result["agent"]["mode"], "untrusted");
    assert_eq!(result["agent"]["workspace_id"], a.workspace);
    assert_eq!(result["agent"]["labels"]["handoff_from"], id);
    assert!(lines.any(|line| {
        let event: Value = serde_json::from_str(line).expect("event JSON");
        event["kind"]["text"] == "pong"
    }));
    let output = a.run(&["handoff", &id, "--profile", "continue", "--json"]);
    assert_success(&output);
    assert!(stderr(&output).contains("runs in auto-approve mode full-access"));
    assert_eq!(json(&output)["agent"]["model"], "profile-model");
    assert_eq!(json(&output)["agent"]["auto_approve"], true);
}

#[test]
fn ls_all_lists_thousands_of_agents() {
    use dgc_daemon::store::Store;
    use dgc_protocol::ids::{AgentId, WorkspaceId};
    use dgc_protocol::model::Agent;

    let env = TestEnv::new();
    let store = Store::open(&env.paths.state_dir).expect("store");
    let workspace = WorkspaceId::generate();
    for _ in 0..3000 {
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": AgentId::generate(), "workspace_id": workspace,
            "title": "x".repeat(256), "provider": "codex", "state": "archived",
            "archived_at": "2000-01-02T00:00:00Z",
            "created_at": "2026-12-12T00:00:00Z", "labels": {}, "auto_approve": false
        }))
        .expect("fixture agent");
        store.put_agent(&agent).expect("store agent");
    }
    let text = env
        .command(&["ls", "--all"])
        .env("PATH", "")
        .output()
        .expect("run ls");
    let structured = env.run(&["--json", "ls", "--all"]);
    assert!(
        text.status.success() && structured.status.success(),
        "ls: {}; JSON: {}",
        stderr(&text),
        stderr(&structured)
    );
    assert_eq!(stdout(&text).lines().count(), 3000);
    assert_eq!(
        json(&structured)["agents"]
            .as_array()
            .expect("agents")
            .len(),
        3000
    );
}

#[test]
fn purge_cli_reports_ids_dry_run_and_age_cutoff() {
    use dgc_daemon::store::Store;
    use dgc_protocol::ids::{AgentId, WorkspaceId};
    use dgc_protocol::model::Agent;

    let env = TestEnv::new();
    let missing = AgentId::generate();
    let store = Store::open(&env.paths.state_dir).expect("store");
    let workspace = WorkspaceId::generate();
    let seed = |at: &str| {
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": AgentId::generate(), "workspace_id": workspace,
            "title": "fixture", "provider": "codex", "state": "archived",
            "created_at": "2000-01-01T00:00:00Z", "labels": {}, "auto_approve": false,
            "archived_at": at,
        }))
        .expect("fixture agent");
        store.put_agent(&agent).expect("store agent");
        agent.id
    };
    let recent = seed("2099-01-01T00:00:00Z");
    let old = seed("2001-01-01T00:00:00Z");
    let dry = env
        .command(&["purge", "--dry-run", recent.as_str(), missing.as_str()])
        .env("PATH", "")
        .output()
        .expect("run purge");
    assert_success(&dry);
    assert_eq!(
        stdout(&dry),
        format!(
            "would purge {recent}\nskipped {missing} (not_found)\n1 would be purged, 1 skipped (dry run)\n"
        )
    );
    assert!(store.get_agent(&recent).expect("load recent").is_some());
    let by_age = env.run(&["purge", "--archived-before", "7d"]);
    assert_success(&by_age);
    assert_eq!(
        stdout(&by_age),
        format!("purged {old}\n1 purged, 0 skipped\n")
    );
    let explicit = env.run(&["purge", recent.as_str()]);
    assert_success(&explicit);
    assert_eq!(
        stdout(&explicit),
        format!("purged {recent}\n1 purged, 0 skipped\n")
    );
    for args in [
        vec!["purge"],
        vec!["purge", "--archived-before", "7d", recent.as_str()],
        vec!["purge", "--archived-before", "7w"],
        vec!["purge", "--archived-before", "0d"],
    ] {
        assert!(!env.run(&args).status.success(), "{args:?}");
    }
}

#[tokio::test]
async fn logs_follow_reports_when_agent_is_purged() {
    use dgc_protocol::rpc::{Notification, Request, Response};
    use dgc_protocol::{
        PROTOCOL_VERSION,
        ids::AgentId,
        methods::{HELLO, NOTIFY_SUBSCRIPTION_ENDED, SUBSCRIBE},
    };
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::time::timeout;

    let env = TestEnv::new();
    let id = AgentId::generate();
    fs::create_dir_all(env.paths.socket.parent().expect("socket dir")).expect("mkdir");
    let listener = UnixListener::bind(&env.paths.socket).expect("listen");
    let command = env.command(&["logs", id.as_str(), "--follow"]);
    let mut command = tokio::process::Command::from(command);
    command.env("PATH", "").kill_on_drop(true);
    let server = async {
        for subscribed in [false, true] {
            let (socket, _) = listener.accept().await.expect("accept");
            let (read, mut write) = socket.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("hello");
            let req: Request = serde_json::from_str(&line).expect("request");
            assert_eq!(req.method, HELLO);
            let hello = Response::ok(
                req.id,
                json!({"protocol_version":PROTOCOL_VERSION,"daemon_pid":42}),
            );
            write
                .write_all(format!("{}\n", serde_json::to_string(&hello).expect("JSON")).as_bytes())
                .await
                .expect("hello reply");
            if subscribed {
                line.clear();
                reader.read_line(&mut line).await.expect("subscribe");
                let req: Request = serde_json::from_str(&line).expect("request");
                assert_eq!(req.method, SUBSCRIBE);
                let reply = Response::ok(req.id, json!({}));
                let end = Notification::new(NOTIFY_SUBSCRIPTION_ENDED, json!({"agent_id": id}));
                write
                    .write_all(
                        format!(
                            "{}\n{}\n",
                            serde_json::to_string(&reply).expect("JSON"),
                            serde_json::to_string(&end).expect("JSON")
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("subscribe reply");
                line.clear();
                assert_eq!(reader.read_line(&mut line).await.expect("closed"), 0);
            }
        }
    };
    let (output, ()) = timeout(WAIT, async { tokio::join!(command.output(), server) })
        .await
        .expect("follow exits");
    let output = output.expect("dgc runs");
    assert_eq!(output.status.code(), Some(1), "purged follow should fail");
    assert!(stderr(&output).contains(&format!("agent {id} was purged")));
}

fn parallel_project(a: &AgentEnv) -> String {
    let repo = a.env.dir.path().join("parallel");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
    json(&a.run(&["--json", "project", "add", repo.to_str().unwrap()]))["id"]
        .as_str()
        .unwrap()
        .into()
}

fn parallel_start(a: &AgentEnv, project: &str, key: &str) -> Value {
    json(&a.run(&[
        "--json",
        "runs",
        "start",
        "--project",
        project,
        "--base",
        "main",
        "--provider",
        "claude",
        "--request-id",
        key,
        "--task",
        "one",
        "--task",
        "two",
    ]))
}

fn parallel_wait(a: &AgentEnv, id: &str, expected: &[&str]) -> Value {
    let start = Instant::now();
    loop {
        let run = json(&a.run(&["--json", "runs", "show", id]));
        if expected.iter().enumerate().all(|(i, s)| {
            run["tasks"][i]["attempts"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["status"]
                == *s
        }) {
            return run;
        }
        assert!(start.elapsed() < WAIT, "{run}");
        sleep(Duration::from_millis(80));
    }
}

#[test]
fn parallel_runs_hold_slots_and_restore_after_restart() {
    let a = AgentEnv::new("claude_permit_plan", None);
    let project = parallel_project(&a);
    let r = parallel_start(&a, &project, "first");
    let id = r["id"].as_str().unwrap();
    let live = parallel_wait(&a, id, &["waiting_permission", "waiting_permission"]);
    let tasks = &live["tasks"];
    assert_ne!(tasks[0]["workspace_id"], tasks[1]["workspace_id"]);
    assert_ne!(
        tasks[0]["attempts"][0]["agent_id"],
        tasks[1]["attempts"][0]["agent_id"]
    );
    assert_eq!(parallel_start(&a, &project, "first")["id"], id);
    let next = parallel_start(&a, &project, "second");
    let next_id = next["id"].as_str().unwrap();
    parallel_wait(&a, next_id, &["queued", "queued"]);
    assert_success(&a.run(&[
        "runs",
        "stop",
        id,
        tasks[0]["attempts"][0]["id"].as_str().unwrap(),
    ]));
    parallel_wait(&a, id, &["interrupted", "waiting_permission"]);
    parallel_wait(&a, next_id, &["waiting_permission", "queued"]);
    let listed = json(&a.run(&["--json", "runs", "ls"]));
    assert_eq!(listed["runs"][0]["id"], next_id);
    assert_eq!(listed["runs"][1]["id"], id);
    assert_success(&a.run(&["daemon", "stop"]));
    parallel_wait(&a, next_id, &["interrupted", "interrupted"]);
    let restored = parallel_wait(&a, id, &["interrupted", "interrupted"]);
    assert_eq!(restored["base_commit"], live["base_commit"]);
    assert_eq!(parallel_start(&a, &project, "first")["id"], id);
}

#[test]
fn parallel_runs_retry_checks_original_checkout_and_preserves_every_attempt() {
    let a = AgentEnv::new("claude_run_failed", None);
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "retry-key");
    let id = receipt["id"].as_str().unwrap();
    let failed = parallel_wait(&a, id, &["failed", "failed"]);
    let workspaces = json(&a.run(&["--json", "workspace", "ls", "--project", &project]));
    let all = workspaces["workspaces"].as_array().unwrap();
    assert_eq!(all.len(), 2);
    for ws in all {
        assert_eq!(ws["base_ref"], failed["base_commit"]);
        assert_eq!(ws["owned"], true);
    }
    let task = &failed["tasks"][0];
    let attempt = &task["attempts"][0];
    let agent = a.agent(attempt["agent_id"].as_str().unwrap());
    assert_eq!(agent["mcp"], false);
    assert!(agent["parent_id"].is_null());
    let ws = all
        .iter()
        .find(|w| w["id"] == task["workspace_id"])
        .unwrap();
    let dir = Path::new(ws["path"].as_str().unwrap());
    let keep = dir.join("keep-me");
    fs::write(&keep, "result").unwrap();
    git(dir, &["config", "status.showUntrackedFiles", "no"]);
    let retry = ["runs", "retry", id, attempt["id"].as_str().unwrap()];
    assert!(!a.run(&retry).status.success());
    assert_eq!(fs::read_to_string(&keep).unwrap(), "result");
    git(dir, &["add", "keep-me"]);
    assert!(!a.run(&retry).status.success());
    git(dir, &["restore", "--staged", "keep-me"]);
    fs::rename(&keep, a.env.dir.path().join("saved")).unwrap();
    // A clean checkout alone is insufficient while a provider still owns it.
    let other = created_id(&a.run(&[
        "run",
        "--workspace",
        task["workspace_id"].as_str().unwrap(),
        "--provider",
        "claude",
        "unrelated",
    ]));
    a.wait_state(&other, "idle");
    let blocked = a.run(&retry);
    assert!(
        !blocked.status.success() && stderr(&blocked).contains("workspace agent still running")
    );
    assert_eq!(a.agent(&other)["state"], "idle");
    assert_success(&a.run(&["archive", &other]));
    assert_success(&a.run(&retry));
    assert!(!a.run(&retry).status.success());
    let retried = parallel_wait(&a, id, &["failed", "failed"]);
    let next = &retried["tasks"][0];
    assert_eq!(task["workspace_id"], next["workspace_id"]);
    assert_eq!(next["attempts"][0], *attempt);
    assert_ne!(next["attempts"][1]["agent_id"], attempt["agent_id"]);
    assert_eq!(retried["tasks"][1], failed["tasks"][1]);
    git(dir, &["commit", "--allow-empty", "-qm", "keep history"]);
    assert!(
        !a.run(&[
            "runs",
            "retry",
            id,
            next["attempts"][1]["id"].as_str().unwrap()
        ])
        .status
        .success()
    );
}

#[test]
fn parallel_runs_concurrency_one_pins_base_before_queueing() {
    let a = AgentEnv::new("claude_permit_plan", None);
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&a.env.paths.config_file)
            .unwrap(),
        "run_concurrency = 1"
    )
    .unwrap();
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "pinned");
    let id = receipt["id"].as_str().unwrap();
    let first = parallel_wait(&a, id, &["waiting_permission", "queued"]);
    git(
        &a.env.dir.path().join("parallel"),
        &["commit", "--allow-empty", "-qm", "advanced"],
    );
    assert_eq!(parallel_start(&a, &project, "pinned"), receipt);
    assert!(
        !a.run(&[
            "runs",
            "start",
            "--project",
            &project,
            "--base",
            "main",
            "--request-id",
            "pinned",
            "--provider",
            "claude",
            "--task",
            "changed"
        ])
        .status
        .success()
    );
    let old = first["tasks"][0]["attempts"][0]["id"].as_str().unwrap();
    assert_success(&a.run(&["runs", "stop", id, old]));
    parallel_wait(&a, id, &["interrupted", "waiting_permission"]);
    let workspaces = json(&a.run(&["--json", "workspace", "ls", "--project", &project]));
    let all = workspaces["workspaces"].as_array().unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(|ws| ws["base_ref"] == first["base_commit"]));
    assert!(!a.run(&["runs", "retry", id, old]).status.success());
}

#[test]
fn parallel_runs_pending_plan_and_success_survive_restart_without_replay() {
    let a = AgentEnv::new("claude_turn", None);
    let bin = a.env.dir.path().join("bin");
    // Synthetic mixed run. Whichever process starts first asks for plan review.
    write_script(
        &bin.join("claude"),
        &format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '{CLAUDE_VERSION}'; exit 0; fi
if mkdir '{}' 2>/dev/null; then fixture='{}'; else fixture='{}'; fi
DGC_FAKE_TIMEOUT_MS=60000 exec '{}' "$fixture" "$@"
"#,
            bin.join("first").display(),
            scenario("claude_permit_plan").display(),
            scenario("claude_turn").display(),
            common::fake_provider().display()
        ),
        0o700,
    );
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "mixed");
    let id = receipt["id"].as_str().unwrap();
    let deadline = Instant::now() + WAIT;
    let (success, waiting) = loop {
        let run = json(&a.run(&["--json", "runs", "show", id]));
        let tasks = run["tasks"].as_array().unwrap();
        let find = |status: &str| {
            tasks
                .iter()
                .position(|t| t["attempts"][0]["status"] == status)
        };
        if let (Some(ok), Some(wait)) = (find("succeeded"), find("waiting_permission")) {
            break (ok, wait);
        }
        assert!(Instant::now() < deadline, "{run}");
        sleep(Duration::from_millis(80));
    };
    assert_success(&a.run(&["daemon", "stop"]));
    let mut states = ["succeeded"; 2];
    states[waiting] = "interrupted";
    let restored = parallel_wait(&a, id, &states);
    let completed = &restored["tasks"][success]["attempts"][0];
    assert_eq!(completed["state"]["outcome"], "succeeded");
    assert!(
        !a.run(&["runs", "retry", id, completed["id"].as_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(parallel_start(&a, &project, "mixed"), receipt);
    let all = json(&a.run(&["--json", "ls"]));
    assert_eq!(all["agents"].as_array().unwrap().len(), 2);
}

fn review_checkout() -> (AgentEnv, String, String, PathBuf) {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "review");
    let run = parallel_wait(
        &a,
        receipt["id"].as_str().unwrap(),
        &["succeeded", "succeeded"],
    );
    let task = &run["tasks"][0];
    let ws = task["workspace_id"].as_str().unwrap().to_owned();
    let agent = task["attempts"][0]["agent_id"].as_str().unwrap().to_owned();
    let path = stdout(&a.run(&["workspace", "path", &ws])).trim().into();
    (a, agent, ws, path)
}

fn review_diff(a: &AgentEnv, target: &str) -> Value {
    json(&a.run(&["--json", "diff", target]))
}

#[test]
fn run_review_compares_all_layers_and_bounds_large_output() {
    let (a, agent, ws, dir) = review_checkout();
    let path = dir.join("result.txt");
    fs::write(&path, "committed\n").unwrap();
    git(&dir, &["add", "result.txt"]);
    git(&dir, &["commit", "-qm", "result"]);
    fs::write(&path, "staged\n").unwrap();
    git(&dir, &["add", "result.txt"]);
    fs::write(&path, "unstaged\n").unwrap();
    fs::write(dir.join("new\u{202e}"), "v1").unwrap();
    let report = review_diff(&a, &agent);
    let d = &report["diff"];
    assert!(d["committed"].as_str().unwrap().contains("+committed"));
    assert!(d["staged"].as_str().unwrap().contains("+staged"));
    assert!(d["unstaged"].as_str().unwrap().contains("+unstaged"));
    assert_eq!(d["untracked"][0], "new\u{202e}");
    assert_eq!(review_diff(&a, &ws)["diff"], *d);
    assert!(!stdout(&a.run(&["diff", &ws])).contains('\u{202e}'));
    assert!(stdout(&a.run(&["diff", &agent, "--stat", "--base", "HEAD"])).contains("result.txt"));
    assert_eq!(report["usage"]["output_tokens"], 1);
    assert!(report["usage"]["input_tokens"].is_null());
    assert_eq!(report["verification"], "not_run");
    assert!(report["model_report"].as_str().unwrap().contains("pong"));
    assert_eq!(a.agent(&agent)["path"], dir.to_str().unwrap());
    fs::write(dir.join("new\u{202e}"), "v2").unwrap();
    assert_ne!(review_diff(&a, &agent)["diff"]["snapshot"], d["snapshot"]);
    git(&dir, &["checkout", "--detach", "-q"]);
    assert!(review_diff(&a, &agent)["diff"]["snapshot"].is_null());
    git(&dir, &["checkout", "-q", "-"]);
    assert!(review_diff(&a, &agent)["diff"]["snapshot"].is_string());
    fs::write(&path, "a".repeat(100000)).unwrap();
    let big = review_diff(&a, &agent);
    assert_eq!(big["diff"]["truncated"], false);
    assert!(big["diff"]["snapshot"].is_string());
    assert!(big["diff"]["pages"].as_u64().unwrap() > 1);
    fs::write(path, "z".repeat(8 * 1024 * 1024)).unwrap();
    let oversized = review_diff(&a, &agent);
    assert_eq!(oversized["diff"]["truncated"], true);
    assert!(oversized["diff"]["snapshot"].is_null());
}

#[test]
fn run_review_verification_requires_trust_and_current_evidence() {
    let (a, agent, ws, dir) = review_checkout();
    fs::write(
        dir.join("dgc.json"),
        r#"{"version":1,"scripts":{"ok":{"command":"exit 0"},"bad":{"command":"exit 7"},"write":{"command":"echo delta > generated"}}}"#,
    )
    .unwrap();
    let initial = review_diff(&a, &agent);
    let snapshot = initial["diff"]["snapshot"].as_str().unwrap();
    let verify = |name: &str| a.run(&["review", "verify", &agent, name, "--snapshot", snapshot]);
    assert!(!verify("ok").status.success());
    assert_success(&a.run(&["script", "trust", "--workspace", &ws, "--yes"]));
    for (name, expected, code) in [("bad", "failed", 7), ("ok", "passed", 0)] {
        assert_success(&verify(name));
        let deadline = Instant::now() + WAIT;
        loop {
            let report = review_diff(&a, &agent);
            if report["verification"] == expected {
                let e = &report["evidence"];
                assert_eq!(e["exit_code"], code);
                assert_eq!(e["snapshot"], snapshot);
                assert_eq!(e["command"], format!("exit {code}"));
                assert!(e["environment"].as_str().unwrap().contains("/bin/sh"));
                if name == "bad" {
                    // The pre-v11 store held a single flattened evidence record.
                    assert_success(&a.run(&["daemon", "stop"]));
                    let file = a.env.paths.state_dir.join(format!("checks/{agent}.json"));
                    let mut legacy: Value =
                        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                    legacy["data"]
                        .as_object_mut()
                        .unwrap()
                        .remove("previous")
                        .unwrap();
                    fs::write(file, serde_json::to_vec(&legacy).unwrap()).unwrap();
                }
                break;
            }
            assert!(Instant::now() < deadline, "{report}");
            sleep(Duration::from_millis(50));
        }
    }
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(review_diff(&a, &agent)["verification"], "passed");
    let checks = || json(&a.run(&["--json", "review", "checks", &agent]));
    let all = checks();
    assert_eq!(all["checks"][0]["script"], "ok");
    assert_eq!(all["checks"][0]["verdict"], "passed");
    assert_eq!(all["checks"][1]["script"], "bad");
    assert_eq!(all["checks"][1]["verdict"], "failed");
    assert!(all["checks"][1].get("command").is_none());
    assert_success(&verify("bad"));
    let deadline = Instant::now() + WAIT;
    loop {
        let summary = checks();
        assert_eq!(summary["checks"].as_array().unwrap().len(), 2);
        assert_eq!(summary["checks"][0]["script"], "bad");
        if summary["checks"][0]["verdict"] == "failed" {
            break;
        }
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(50));
    }
    assert_success(&verify("write"));
    let deadline = Instant::now() + WAIT;
    loop {
        let report = review_diff(&a, &agent);
        if report["evidence"]["finished_snapshot"].is_string() {
            assert_eq!(report["verification"], "stale");
            break;
        }
        assert!(Instant::now() < deadline, "{report}");
        sleep(Duration::from_millis(50));
    }
    assert!(
        checks()["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["verdict"] == "stale")
    );
    fs::remove_file(dir.join("generated")).unwrap();
    assert_eq!(review_diff(&a, &agent)["verification"], "stale");
    fs::write(dir.join("new"), "changed").unwrap();
    assert_eq!(review_diff(&a, &agent)["verification"], "stale");
    assert!(!verify("ok").status.success());
}

#[test]
fn run_review_same_file_count_and_provider_start_race_require_reconfirmation() {
    let (a, agent, _, dir) = review_checkout();
    let path = dir.join("new");
    fs::write(&path, "old").unwrap();
    let report = review_diff(&a, &agent);
    let notes = a.env.dir.path().join("draft.json");
    fs::write(&notes,r#"[{"section":"untracked","row":1,"text":"First note"},{"section":"untracked","row":1,"text":"Second note"}]"#).unwrap();
    let send = |report: &Value| {
        a.run(&[
            "review",
            "send",
            &agent,
            "--notes",
            notes.to_str().unwrap(),
            "--snapshot",
            report["diff"]["snapshot"].as_str().unwrap(),
        ])
    };
    fs::write(&path, "new").unwrap();
    let stale = send(&report);
    assert!(!stale.status.success() && stderr(&stale).contains("diff changed"));
    let wrapper = a.env.dir.path().join("bin/claude");
    let original = fs::read_to_string(&wrapper).unwrap();
    write_script(
        &wrapper,
        &original.replace("#!/bin/sh", "#!/bin/sh\nprintf race > new"),
        0o700,
    );
    let changed = send(&review_diff(&a, &agent));
    assert!(
        !changed.status.success() && stderr(&changed).contains("diff changed"),
        "{}",
        stderr(&changed)
    );
    assert!(!stdout(&a.run(&["logs", &agent])).contains("First note"));
    write_script(&wrapper, &original, 0o700);
    assert_success(&send(&review_diff(&a, &agent)));
    a.wait_state(&agent, "stopped");
    let logs = a.run(&["logs", &agent]);
    assert_eq!(stdout(&logs).matches("First note").count(), 1);
    assert_eq!(stdout(&logs).matches("Second note").count(), 1);
    let after = review_diff(&a, &agent);
    assert_eq!(after["turn_id"], report["turn_id"]);
    assert_eq!(after["outcome"], "succeeded");
    assert_eq!(stdout(&logs).matches("turn started").count(), 2);
}

#[test]
fn slot_recovery_failed_exec_returns_both_slots() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    // The daemon already resolved this executable during its version probe.
    let bin = a.env.dir.path().join("bin");
    fs::rename(bin.join("claude"), bin.join("offline")).unwrap();
    let first = parallel_start(&a, &project, "offline");
    let id = first["id"].as_str().unwrap();
    let failed = parallel_wait(&a, id, &["failed", "failed"]);
    for task in failed["tasks"].as_array().unwrap() {
        assert_eq!(task["attempts"][0]["stop_confirmed"], true);
    }
    fs::rename(bin.join("offline"), bin.join("claude")).unwrap();
    assert_success(&a.run(&[
        "runs",
        "retry",
        id,
        failed["tasks"][0]["attempts"][0]["id"].as_str().unwrap(),
    ]));
    parallel_wait(&a, id, &["succeeded", "failed"]);
    let next = parallel_start(&a, &project, "online");
    parallel_wait(
        &a,
        next["id"].as_str().unwrap(),
        &["succeeded", "succeeded"],
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn slot_recovery_crash_returns_confirmed_slots_without_replay() {
    let a = AgentEnv::new("claude_permit_plan", None);
    let project = parallel_project(&a);
    let first = parallel_start(&a, &project, "crash");
    let id = first["id"].as_str().unwrap();
    let live = parallel_wait(&a, id, &["waiting_permission", "waiting_permission"]);
    crash_slot_daemon(&a);
    let deadline = Instant::now() + WAIT;
    let restored = loop {
        let run = parallel_wait(&a, id, &["needs_review", "needs_review"]);
        if (0..2).all(|i| run["tasks"][i]["attempts"][0]["stop_confirmed"] == true) {
            break run;
        }
        assert!(Instant::now() < deadline, "{run}");
        sleep(Duration::from_millis(50));
    };
    assert_eq!(parallel_start(&a, &project, "crash"), first);
    for i in 0..2 {
        let attempts = &restored["tasks"][i]["attempts"];
        assert_eq!(attempts.as_array().unwrap().len(), 1);
        assert_eq!(attempts[0]["id"], live["tasks"][i]["attempts"][0]["id"]);
        assert_eq!(attempts[0]["stop_confirmed"], true);
    }
    assert_eq!(
        json(&a.run(&["--json", "permit", "ls"]))["permissions"],
        serde_json::json!([])
    );
    let next = parallel_start(&a, &project, "after-crash");
    parallel_wait(
        &a,
        next["id"].as_str().unwrap(),
        &["waiting_permission", "waiting_permission"],
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn crash_slot_daemon(a: &AgentEnv) {
    let pid = a.env.lock_pid().unwrap();
    assert!(pid > 1);
    // SAFETY: only the daemon holding this test's isolated state root.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    sleep(Duration::from_millis(250));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn slot_recovery_missing_mismatched_and_live_evidence_hold_capacity() {
    let a = AgentEnv::new("claude_permit_plan", None);
    let project = parallel_project(&a);
    let first = parallel_start(&a, &project, "unconfirmed");
    let id = first["id"].as_str().unwrap();
    let live = parallel_wait(&a, id, &["waiting_permission", "waiting_permission"]);
    crash_slot_daemon(&a);
    let paths = [0, 1].map(|i| {
        let agent = live["tasks"][i]["attempts"][0]["agent_id"]
            .as_str()
            .unwrap();
        a.env
            .paths
            .state_dir
            .join("agents")
            .join(agent)
            .join("run-process.json")
    });
    let records = paths.each_ref().map(|path| fs::read(path).unwrap());
    // Simulate an old attempt without evidence and a record from another attempt.
    fs::rename(&paths[0], paths[0].with_extension("saved")).unwrap();
    fs::write(&paths[1], &records[0]).unwrap();
    let restored = parallel_wait(&a, id, &["needs_review", "needs_review"]);
    for i in 0..2 {
        assert_eq!(restored["tasks"][i]["attempts"][0]["stop_confirmed"], false);
    }
    let next = parallel_start(&a, &project, "blocked");
    let next_id = next["id"].as_str().unwrap();
    parallel_wait(&a, next_id, &["queued", "queued"]);
    // Synthetic: the first PID is still live. Probes must never signal it.
    let mut busy: Value = serde_json::from_slice(&records[0]).unwrap();
    busy["data"]["spawn"]["Group"]["pid"] = std::process::id().into();
    fs::rename(paths[0].with_extension("saved"), &paths[0]).unwrap();
    fs::write(&paths[0], serde_json::to_vec(&busy).unwrap()).unwrap();
    fs::write(&paths[1], &records[1]).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let run = parallel_wait(&a, id, &["needs_review", "needs_review"]);
        assert_eq!(run["tasks"][0]["attempts"][0]["stop_confirmed"], false);
        if run["tasks"][1]["attempts"][0]["stop_confirmed"] == true {
            break;
        }
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(50));
    }
    parallel_wait(&a, next_id, &["waiting_permission", "queued"]);
    assert_eq!(parallel_start(&a, &project, "unconfirmed"), first);
}

#[test]
fn slot_recovery_provider_exits_during_initialization() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let wrapper = a.env.dir.path().join("bin/claude");
    write_script(&wrapper, "#!/bin/sh\nexit 19\n", 0o700);
    let first = parallel_start(&a, &project, "init");
    parallel_wait(&a, first["id"].as_str().unwrap(), &["failed", "failed"]);
}

fn admission_run(limit: usize) -> (AgentEnv, Value) {
    let a = AgentEnv::new("claude_run_failed", None);
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&a.env.paths.config_file)
            .unwrap(),
        "run_concurrency = {limit}"
    )
    .unwrap();
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "admission");
    let run = parallel_wait(&a, receipt["id"].as_str().unwrap(), &["failed", "failed"]);
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_permit_plan"),
    );
    (a, run)
}

#[test]
fn live_registry_run_retry_checks_the_actual_workspace_of_live_agents() {
    let (a, run) = admission_run(2);
    let tasks = &run["tasks"];
    let id = run["id"].as_str().unwrap();
    let agent = created_id(&a.run(&[
        "run",
        "--workspace",
        tasks[0]["workspace_id"].as_str().unwrap(),
        "--provider",
        "claude",
        "unrelated",
    ]));
    a.wait_state(&agent, "waiting_permission");
    let path = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(format!("{agent}.json"));
    let original = fs::read(&path).unwrap();
    let mut record: Value = serde_json::from_slice(&original).unwrap();
    record["data"]["workspace_id"] = tasks[1]["workspace_id"].clone();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let retry = |index: usize| {
        a.run(&[
            "runs",
            "retry",
            id,
            tasks[index]["attempts"][0]["id"].as_str().unwrap(),
        ])
    };
    let blocked = retry(0);
    assert!(
        !blocked.status.success() && stderr(&blocked).contains("workspace agent still running"),
        "{blocked:?}"
    );
    fs::write(&path, b"{").unwrap();
    assert_success(&retry(1));
    fs::write(path, original).unwrap();
    parallel_wait(&a, id, &["failed", "waiting_permission"]);
}

#[test]
fn run_admission_manual_resume_respects_the_last_slot() {
    let (a, run) = admission_run(1);
    let [first, second] =
        [0, 1].map(|i| run["tasks"][i]["attempts"][0]["agent_id"].as_str().unwrap());
    assert_success(&a.run(&["resume", first]));
    a.wait_state(first, "idle");
    let blocked = a.run(&["resume", second]);
    assert!(
        !blocked.status.success(),
        "second resume exceeded the one-slot limit"
    );
    assert_eq!(a.agent(second)["state"], "stopped");
}

#[test]
fn run_admission_old_attempt_cannot_resume_alongside_retry() {
    let (a, run) = admission_run(2);
    let id = run["id"].as_str().unwrap();
    let old = &run["tasks"][0]["attempts"][0];
    assert_success(&a.run(&["runs", "retry", id, old["id"].as_str().unwrap()]));
    let active = parallel_wait(&a, id, &["waiting_permission", "failed"]);
    let blocked = a.run(&["resume", old["agent_id"].as_str().unwrap()]);
    assert!(
        !blocked.status.success(),
        "old attempt reopened the retry's worktree"
    );
    let current = &active["tasks"][0]["attempts"][1];
    assert_success(&a.run(&["runs", "stop", id, current["id"].as_str().unwrap()]));
    parallel_wait(&a, id, &["interrupted", "failed"]);
    assert!(
        !a.run(&["resume", old["agent_id"].as_str().unwrap()])
            .status
            .success()
    );
}

fn race_run_commands(a: &AgentEnv, left: &[&str], right: &[&str]) -> (Output, Output) {
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            a.run(left)
        });
        barrier.wait();
        let second = a.run(right);
        (first.join().unwrap(), second)
    })
}

#[test]
fn run_admission_retry_and_resume_are_exclusive_on_one_checkout() {
    let (a, run) = admission_run(2);
    let id = run["id"].as_str().unwrap();
    let old = &run["tasks"][0]["attempts"][0];
    let agent = old["agent_id"].as_str().unwrap();
    let (resume, retry) = race_run_commands(
        &a,
        &["resume", agent],
        &["runs", "retry", id, old["id"].as_str().unwrap()],
    );
    assert_ne!(
        resume.status.success(),
        retry.status.success(),
        "resume {} retry {}",
        resume.status,
        retry.status
    );
    if resume.status.success() {
        a.wait_state(agent, "idle");
        let current = parallel_wait(&a, id, &["failed", "failed"]);
        let mut expected = run["tasks"][0].clone();
        expected["slot"] = "resumed".into();
        assert_eq!(current["tasks"][0], expected);
    } else {
        let current = parallel_wait(&a, id, &["waiting_permission", "failed"]);
        assert_eq!(current["tasks"][0]["attempts"][0], *old);
        assert_eq!(a.agent(agent)["state"], "stopped");
    }
}

#[test]
fn run_admission_review_and_manual_resume_share_last_slot() {
    let (a, run) = admission_run(1);
    let [first, second] =
        [0, 1].map(|i| run["tasks"][i]["attempts"][0]["agent_id"].as_str().unwrap());
    let path = PathBuf::from(a.agent(second)["path"].as_str().unwrap());
    fs::write(path.join("report"), "to review").unwrap();
    let report = review_diff(&a, second);
    let notes = a.env.dir.path().join("notes.json");
    fs::write(
        &notes,
        r#"[{"section":"untracked","row":1,"text":"review note"}]"#,
    )
    .unwrap();
    let send = [
        "review",
        "send",
        second,
        "--notes",
        notes.to_str().unwrap(),
        "--snapshot",
        report["diff"]["snapshot"].as_str().unwrap(),
    ];
    let (manual, review) = race_run_commands(&a, &["resume", first], &send);
    assert_ne!(
        manual.status.success(),
        review.status.success(),
        "manual {} review {}",
        manual.status,
        review.status
    );
    let failed = if manual.status.success() {
        &review
    } else {
        &manual
    };
    assert!(stderr(failed).contains("no free run slot"), "{failed:?}");
    assert_eq!(review_diff(&a, second)["outcome"], "failed");
    let logs = a.run(&["logs", second]);
    assert_eq!(
        stdout(&logs).matches("review note").count(),
        usize::from(review.status.success())
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn run_admission_crash_never_reuses_prior_process_evidence() {
    let (a, run) = admission_run(1);
    let [first, second] =
        [0, 1].map(|i| run["tasks"][i]["attempts"][0]["agent_id"].as_str().unwrap());
    let path = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(first)
        .join("run-process.json");
    let original = fs::read(&path).unwrap();
    assert_success(&a.run(&["resume", first]));
    a.wait_state(first, "idle");
    let resumed = fs::read(&path).unwrap();
    crash_slot_daemon(&a);
    // Synthetic stale proof from the same agent, attempt and original turn.
    fs::write(&path, original).unwrap();
    let id = run["id"].as_str().unwrap();
    let after = parallel_wait(&a, id, &["failed", "failed"]);
    let mut expected = run.clone();
    expected["tasks"][0]["slot"] = "stop_unconfirmed".into();
    expected["slots_used"] = 1.into();
    assert_eq!(after, expected);
    assert!(!a.run(&["resume", second]).status.success());
    assert!(
        !a.run(&[
            "runs",
            "retry",
            id,
            run["tasks"][0]["attempts"][0]["id"].as_str().unwrap()
        ])
        .status
        .success()
    );
    fs::write(&path, resumed).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let reopened = a.run(&["resume", second]);
        if reopened.status.success() {
            break;
        }
        assert!(Instant::now() < deadline, "{reopened:?}");
        sleep(Duration::from_millis(50));
    }
    a.wait_state(second, "idle");
    assert_eq!(a.agent(first)["state"], "stopped");
}

#[test]
fn permission_network_target_and_provider_withdrawal() {
    let env = AgentEnv::new("claude_turn", Some("codex_network")).with_workspace(None);
    let launched = env.run_agent("codex", &["--mode", "untrusted", "ping"]);
    assert_success(&launched);
    let agent = created_id(&launched);
    let list = || {
        json(&env.run(&["--json", "permit", "ls", "--agent", &agent]))["permissions"]
            .as_array()
            .unwrap()
            .clone()
    };
    let deadline = Instant::now() + WAIT;
    let rows = loop {
        let rows = list();
        if rows.len() == 2 {
            break rows;
        }
        assert!(Instant::now() < deadline, "{rows:?}");
        sleep(Duration::from_millis(40));
    };
    let gate = rows.iter().find(|p| p["summary"] == "gate").unwrap()["id"]
        .as_str()
        .unwrap();
    let id = rows.iter().find(|p| p["id"] != gate).unwrap()["id"]
        .as_str()
        .unwrap();
    assert_eq!(
        json(&env.run(&["--json", "permit", "show", gate]))["session_scope"],
        true
    );
    let shown = stdout(&env.run(&["permit", "show", id]));
    assert!(
        shown.contains("https")
            && shown.contains("docs.example.org")
            && shown.contains("Read docs"),
        "{shown}"
    );
    assert!(
        !env.run(&["permit", "allow", id, "--session"])
            .status
            .success()
    );
    assert_eq!(list().len(), 2);
    assert_success(&env.run(&["permit", "deny", gate]));
    while !stdout(&env.run(&["logs", &agent])).contains("after resolution") {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(40));
    }
    assert!(list().is_empty());
    let timed = env.run(&["wait", &agent, "--json", "--timeout", "1s"]);
    assert_eq!(timed.status.code(), Some(124), "{timed:?}");
    assert_eq!(env.agent(&agent)["state"], "running");
    let logs = stdout(&env.run(&["logs", &agent]));
    assert_eq!(logs.matches("permission resolved").count(), 2);
    assert!(logs.contains(&format!("{id}: cancelled")), "{logs}");
    assert!(!env.run(&["permit", "allow", id]).status.success());
}

#[test]
fn permission_claude_single_use_remains_pending_for_unsupported_scope() {
    let (env, agent, request) = start_permission_relay("claude_permission");
    let id = request["id"].as_str().unwrap();
    let rejected = env.run(&["permit", "allow", id, "--session"]);
    assert!(!rejected.status.success());
    assert!(stderr(&rejected).contains("session approval unavailable"));
    assert_eq!(env.wait_permission(&agent)["id"], id);
    assert_success(&env.run(&["permit", "allow", id]));
    env.wait_state(&agent, "idle");
}

#[test]
fn claude_review_required_for_unattributed_interrupt() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("early.jsonl");
    let template = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dgc-daemon/tests/fixtures/claude/scenarios/interrupt_before_init.jsonl"),
    )
    .unwrap();
    let prefix = template.split("// __AFTER_RESPONSE__").next().unwrap();
    fs::write(
        &fixture,
        format!(
            "{}\n{}",
            prefix.replace(r#"["__STILL_QUEUED__"]"#, "[]"),
            r#"{"sleep_ms":1350}
{"send":{"type":"system","subtype":"init","session_id":"session"}}
{"send":{"type":"result","is_error":true,"subtype":"error_during_execution"}}
{"expect_eof":true}"#
        ),
    )
    .unwrap();
    let env = AgentEnv::with_claude_fixture(&fixture, Some("codex_untrusted")).with_workspace(None);
    let id = created_id(&env.run_agent("claude", &["first"]));
    env.wait_state(&id, "running");
    let result = env.run(&["send", &id, "--behavior", "interrupt", "next"]);
    assert!(!result.status.success(), "{result:?}");
    assert!(stderr(&result).contains("review"), "{result:?}");
    env.wait_state(&id, "failed");
    let logs = stdout(&env.run(&["logs", &id]));
    assert!(
        logs.contains("outcome unknown") && !logs.contains("user (interrupt): next"),
        "{logs}"
    );
}

#[test]
fn claude_review_required_for_unexecuted_deferred_or_mismatched_result() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("incomplete.jsonl");
    let template = fs::read_to_string(scenario("claude_turn")).unwrap();
    let prefix = template
        .split(r#"{"send":{"type":"assistant""#)
        .next()
        .unwrap();
    for fields in [
        r#""num_turns":0"#,
        r#""stop_reason":"tool_deferred","num_turns":1"#,
        r#""user_message_uuid":"00000000-0000-0000-0000-000000000001""#,
    ] {
        fs::write(
            &fixture,
            format!(
                r#"// Synthetic completion
{prefix}
{{"send":{{"type":"result","subtype":"success","is_error":false,{fields}}}}}
{{"expect_eof":true}}"#
            ),
        )
        .unwrap();
        let a = AgentEnv::with_claude_fixture(&fixture, Some("codex_untrusted"));
        let project = parallel_project(&a);
        let run = parallel_start(&a, &project, "incomplete");
        let id = run["id"].as_str().unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let data = json(&a.run(&["--json", "runs", "show", id]));
            let attempt = &data["tasks"][0]["attempts"][0];
            if attempt["stop_confirmed"] == true {
                assert_eq!(attempt["status"], "needs_review", "{fields} {attempt}");
                break;
            }
            assert!(Instant::now() < deadline, "{data}");
            sleep(Duration::from_millis(40));
        }
    }
}

#[test]
fn claude_review_required_does_not_dispatch_queued_input() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("question-blocked.jsonl");
    let source = fs::read_to_string(scenario("claude_permission")).unwrap();
    let (before, _) = source.split_once(r#"{"send":{"type":"result""#).unwrap();
    fs::write(
        &fixture,
        format!(
            r#"{before}// Synthetic: no explicit result known after a tool.
{{"send":{{"type":"result","subtype":"success"}}}}
{{"expect_eof":true}}"#
        ),
    )
    .unwrap();
    let env = AgentEnv::with_claude_fixture(&fixture, Some("codex_untrusted")).with_workspace(None);
    let id = created_id(&env.run_agent("claude", &["first"]));
    let permission = env.wait_permission(&id);
    assert_success(&env.run(&["send", &id, "queued followup"]));
    assert_success(&env.run(&["permit", "allow", permission["id"].as_str().unwrap()]));
    let agent = env.wait_state(&id, "failed");
    assert!(
        agent["last_error"]
            .as_str()
            .unwrap()
            .contains("review required")
    );
    let logs = stdout(&env.run(&["logs", &id]));
    assert_eq!(logs.matches("turn started").count(), 1);
    assert!(!logs.contains("queued followup"));
    assert!(
        fs::read_to_string(
            env.env
                .paths
                .state_dir
                .join("agents")
                .join(id)
                .join("queue.json")
        )
        .unwrap()
        .contains("queued followup")
    );
}
#[test]
fn run_recovery_shows_resumed_slot_without_stopping_its_new_session() {
    let (a, run) = admission_run(1);
    let original = &run["tasks"][0]["attempts"][0];
    let agent = original["agent_id"].as_str().unwrap();
    let rid = run["id"].as_str().unwrap();
    assert_success(&a.run(&["resume", agent]));
    a.wait_state(agent, "idle");
    let shown = json(&a.run(&["--json", "runs", "show", rid]));
    assert_eq!(shown["tasks"][0]["slot"], "resumed");
    assert_eq!(shown["slots_used"], 1);
    assert_eq!(shown["slot_limit"], 1);
    assert_eq!(shown["tasks"][0]["attempts"][0], *original);
    let stopped = a.run(&["runs", "stop", rid, original["id"].as_str().unwrap()]);
    assert!(!stopped.status.success());
    assert!(stderr(&stopped).contains("resum"));
    assert_eq!(a.agent(agent)["state"], "idle");
}

#[test]
fn run_recovery_recreates_only_missing_unlaunched_worktree() {
    let a = AgentEnv::new("claude_turn", Some("codex_untrusted"));
    let project = parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    git(&repo, &["branch", "dgc"]);
    let receipt = parallel_start(&a, &project, "setup-blocked");
    let id = receipt["id"].as_str().unwrap();
    let failed = parallel_wait(&a, id, &["failed", "failed"]);
    let first = &failed["tasks"][0]["attempts"][0];
    assert_eq!(first["failure_stage"], "worktree_creation");
    git(&repo, &["branch", "-m", "dgc", "unblocked"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "newer"]);
    assert_success(&a.run(&["daemon", "stop"]));
    assert_success(&a.run(&["runs", "retry", id, first["id"].as_str().unwrap()]));
    let retried = parallel_wait(&a, id, &["succeeded", "failed"]);
    assert_eq!(retried["tasks"][0]["attempts"][0], *first);
    assert_eq!(retried["tasks"][1], failed["tasks"][1]);
    let ws = json(&a.run(&["--json", "workspace", "ls"]));
    assert_eq!(ws["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(ws["workspaces"][0]["base_ref"], failed["base_commit"]);
}

#[test]
fn monitor_reports_permissions_without_replying() {
    let (a, id, p) = start_permission_relay("claude_permit_question");
    let attention = json(&a.run(&["attention", "--json"]));
    assert_eq!(attention["items"][0]["kind"], "question");
    assert_eq!(attention["items"][0]["permission_id"], p["id"]);
    assert!(!attention.to_string().contains("Request permission"));
    let status = json(&a.run(&["status", "--json"]));
    assert_eq!(status["pending"], 1);
    let result = a.run(&["wait", &id, "--json", "--timeout", "1s"]);
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    assert_eq!(a.wait_permission(&id)["id"], p["id"]);
}
#[test]
fn monitor_wait_checks_outcomes_and_pins_attempts() {
    let (a, run) = admission_run(1);
    let id = run["id"].as_str().unwrap();
    let result = a.run(&["runs", "wait", id, "--timeout", "3s", "--json"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    let report: Value = serde_json::from_str(&stdout(&result)).unwrap();
    assert_eq!(
        report["targets"][0]["attempt_id"],
        run["tasks"][0]["attempts"][0]["id"]
    );
    assert_eq!(report["reason"], "failed");
    assert_eq!(json(&a.run(&["status", "--json"]))["slot_limit"], 1);
    let a = AgentEnv::new("claude_run_failed", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["fails"]));
    a.wait_state(&id, "idle");
    let result = a.run(&["wait", &id, "--json"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    assert_eq!(
        json(&a.run(&["attention", "--json"]))["items"][0]["kind"],
        "failed"
    );
}

fn codex_turn_fixture(a: &AgentEnv, resume: bool, response: &str) {
    let fixture = a.env.dir.path().join("start-response.jsonl");
    let prefix = fs::read_to_string(scenario("codex_schedule_start")).unwrap();
    let (init, _) = prefix.split_once(r#"{"send":{"id":"${turn}""#).unwrap();
    let init = if resume {
        init.replace("thread/start", "thread/resume")
    } else {
        init.into()
    };
    fs::write(&fixture, format!("{init}{response}\n")).unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "codex",
        CODEX_VERSION,
        &fixture,
    );
}

fn codex_start_response(response: &str) -> (AgentEnv, String) {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    codex_turn_fixture(&a, false, response);
    let project = parallel_project(&a);
    let receipt = json(&a.run(&[
        "--json",
        "runs",
        "start",
        "--project",
        &project,
        "--base",
        "main",
        "--provider",
        "codex",
        "--request-id",
        "dispatch",
        "--task",
        "first",
    ]));
    (a, receipt["id"].as_str().unwrap().into())
}

#[test]
fn dispatch_guard_lost_review_reply_leaves_original_run_result_intact() {
    let (a, id) = codex_start_response(
        r#"{"send":{"id":"${turn}","result":{"turn":{"id":"first"}}}}
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"first","status":"completed"}}}}"#,
    );
    let run = parallel_wait(&a, &id, &["succeeded"]);
    let task = &run["tasks"][0];
    let agent = task["attempts"][0]["agent_id"].as_str().unwrap();
    let ws = task["workspace_id"].as_str().unwrap();
    let path = stdout(&a.run(&["workspace", "path", ws]));
    fs::write(Path::new(path.trim()).join("new"), "change").unwrap();
    let before = review_diff(&a, agent);
    let notes = a.env.dir.path().join("notes.json");
    fs::write(
        &notes,
        r#"[{"section":"untracked","row":1,"text":"review note"}]"#,
    )
    .unwrap();
    codex_turn_fixture(&a, true, r#"{"exit":1}"#);
    let send = a.run(&[
        "review",
        "send",
        agent,
        "--notes",
        notes.to_str().unwrap(),
        "--snapshot",
        before["diff"]["snapshot"].as_str().unwrap(),
    ]);
    assert!(!send.status.success(), "{send:?}");
    a.wait_state(agent, "failed");
    let wait = a.run(&["wait", agent, "--json"]);
    assert_eq!(wait.status.code(), Some(5), "{wait:?}");
    let report: Value = serde_json::from_str(&stdout(&wait)).unwrap();
    let followup = &report["targets"][0]["turn_id"];
    assert!(followup.is_string() && *followup != before["turn_id"]);
    assert!(a.logs_json(&[agent]).iter().any(|e| {
        e["turn_id"] == *followup
            && e["kind"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("review note"))
    }));
    let after = review_diff(&a, agent);
    assert_eq!(after["turn_id"], before["turn_id"]);
    assert_eq!(after["outcome"], "succeeded");
}

#[test]
fn dispatch_guard_initial_rejection_is_a_failed_attempt() {
    let (a, id) = codex_start_response(
        r#"{"send":{"id":"${turn}","error":{"code":-32602,"message":"synthetic rejection"}}}"#,
    );
    let result = a.run(&["runs", "wait", &id, "--timeout", "5s", "--json"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    let report: Value = serde_json::from_str(&stdout(&result)).unwrap();
    assert_eq!(report["targets"][0]["status"], "failed");
    assert_eq!(report["targets"][0]["stop_confirmed"], true);
    let agent = report["targets"][0]["agent_id"].as_str().unwrap();
    let logs = stdout(&a.run(&["logs", agent]));
    assert!(
        logs.contains("turn/start request failed (-32602)"),
        "{logs}"
    );
    assert!(!logs.contains("synthetic rejection"));
    assert!(!a.agent(agent).to_string().contains("synthetic rejection"));
}

#[test]
fn dispatch_guard_ambiguous_start_reply_is_not_retryable() {
    for response in [
        r#"{"send":{"id":"${turn}","error":null}}"#,
        r#"{"send":{"id":"${turn}","result":{}}}"#,
        r#"{"send":{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}}
{"send":{"id":"${turn}","error":{"code":-32602,"message":"late rejection"}}}"#,
        r#"{"send":{"id":"${turn}","result":{"turn":{"id":"turn-1"}}}}
{"send":{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-2"}}}}
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-2","status":"completed"}}}}"#,
    ] {
        let (a, id) = codex_start_response(response);
        let result = a.run(&["runs", "wait", &id, "--timeout", "5s", "--json"]);
        assert_eq!(result.status.code(), Some(5), "{response} {result:?}");
        let report: Value = serde_json::from_str(&stdout(&result)).unwrap();
        let attempt = report["targets"][0]["attempt_id"].as_str().unwrap();
        let retry = a.run(&["runs", "retry", &id, attempt]);
        assert!(
            stderr(&retry).contains("only a failed attempt"),
            "{retry:?}"
        );
    }
}

#[test]
fn turn_recovery_unknown_during_codex_interrupt_blocks_replacement() {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    codex_turn_fixture(
        &a,
        false,
        r#"{"send":{"id":"${turn}","result":{"turn":{"id":"turn-1"}}}}
// Synthetic: Codex finishes with an unrecognized status before rejecting the interrupt.
{"expect":{"method":"turn/interrupt","id":"${ANY}"}}
{"capture":"interrupt","path":"/id"}
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"unexpected"}}}}
{"send":{"id":"${interrupt}","error":{"code":-32603,"message":"late interrupt"}}}
{"expect_eof":true}"#,
    );
    let a = a.with_workspace(None);
    let id = created_id(&a.run_agent("codex", &["first"]));
    a.wait_state(&id, "running");
    let send = a.run(&["send", &id, "--behavior", "interrupt", "next"]);
    assert!(!send.status.success(), "{send:?}");
    a.wait_state(&id, "failed");
    let logs = stdout(&a.run(&["logs", &id]));
    assert!(
        logs.contains("outcome unknown") && !logs.contains("user (interrupt): next"),
        "{logs}"
    );
    assert!(stderr(&send).contains("review"), "{send:?}");
    assert_eq!(
        a.run(&["wait", &id, "--timeout", "3s"]).status.code(),
        Some(5)
    );
}

#[test]
fn turn_recovery_codex_missing_status_requires_review() {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    codex_turn_fixture(
        &a,
        false,
        r#"{"send":{"id":"${turn}","result":{"turn":{"id":"turn-1"}}}}
// Synthetic completion without a status for the acknowledged turn.
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}}
{"expect_eof":true}"#,
    );
    let a = a.with_workspace(None);
    let id = created_id(&a.run_agent("codex", &["first"]));
    a.wait_state(&id, "failed");
    let wait = a.run(&["wait", &id, "--json", "--timeout", "3s"]);
    assert_eq!(wait.status.code(), Some(5), "{wait:?}");
    let report: Value = serde_json::from_str(&stdout(&wait)).unwrap();
    assert_eq!(report["reason"], "needs_review");
    assert!(report["targets"][0]["turn_id"].is_string());
    let attention = json(&a.run(&["attention", "--json"]));
    assert_eq!(attention["items"][0]["kind"], "needs_review");
    assert_eq!(
        attention["items"][0]["turn_id"],
        report["targets"][0]["turn_id"]
    );
}

#[test]
fn dispatch_guard_wait_never_reuses_success_for_the_next_send() {
    let a = AgentEnv::new("claude_turn", Some("codex_followup")).with_workspace(None);
    let id = created_id(&a.run_agent("codex", &["first"]));
    a.wait_state(&id, "idle");
    let success = json(&a.run(&["wait", &id, "--json"]));
    let mut previous = success["targets"][0]["turn_id"].clone();
    assert!(previous.is_string());
    for (text, state, code, reason) in [
        ("rejected", "idle", 3, "failed"),
        ("lost", "failed", 5, "needs_review"),
    ] {
        let send = a.run(&["send", &id, text]);
        assert!(!send.status.success(), "{send:?}");
        if text == "rejected" {
            assert!(stderr(&send).contains("turn/start request failed (-32602)"));
            assert!(!stderr(&send).contains("synthetic rejection"));
        }
        a.wait_state(&id, state);
        let wait = a.run(&["wait", &id, "--json", "--timeout", "3s"]);
        assert_eq!(wait.status.code(), Some(code), "{wait:?}");
        let report: Value = serde_json::from_str(&stdout(&wait)).unwrap();
        assert_eq!(report["reason"], reason);
        let turn = &report["targets"][0]["turn_id"];
        assert!(turn.is_string() && turn != &previous, "{report}");
        let attention = json(&a.run(&["attention", "--json"]));
        assert_eq!(attention["items"][0]["kind"], reason);
        assert_eq!(attention["items"][0]["turn_id"], *turn);
        previous = turn.clone();
    }
}

#[test]
fn recovery_guard_archive_preserves_failure_after_successful_turn() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("exit-after-success.jsonl");
    // Synthetic: the provider exits unexpectedly just after a successful result.
    let turn = fs::read_to_string(scenario("claude_turn")).unwrap();
    fs::write(
        &fixture,
        turn.replace(r#"{"expect_eof":true}"#, r#"{"exit":1}"#),
    )
    .unwrap();
    let a = AgentEnv::with_claude_fixture(&fixture, None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_state(&id, "failed");
    assert!(
        a.logs_json(&[&id])
            .iter()
            .any(|e| e["kind"]["outcome"] == "succeeded")
    );
    assert_eq!(a.run(&["wait", &id]).status.code(), Some(3));
    assert_success(&a.run(&["archive", &id]));
    let result = a.run(&["wait", &id, "--json"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
}

#[test]
fn recovery_guard_failed_run_resume_before_first_send_needs_attention() {
    let (a, agent, _, _) = review_checkout();
    let fixture = a.env.dir.path().join("resume-failed.jsonl");
    fs::write(&fixture, "// Synthetic startup failure\n{\"exit\":1}\n").unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &fixture,
    );
    assert_success(&a.run(&["resume", &agent]));
    a.wait_state(&agent, "failed");
    assert_eq!(a.run(&["wait", &agent]).status.code(), Some(3));
    let attention = json(&a.run(&["attention", "--json"]));
    let items = attention["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["kind"] == "failed" && i["agent_id"] == agent && i["turn_id"].is_null()),
        "{items:?}"
    );
}

#[test]
fn monitor_wait_all_and_any() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let first = created_id(&a.run_agent("claude", &["a"]));
    let second = created_id(&a.run_agent("claude", &["b"]));
    for mode in ["--all", "--any"] {
        let result = json(&a.run(&["wait", &first, &second, mode, "--timeout", "3s", "--json"]));
        assert_eq!(result["reason"], "succeeded");
        assert_eq!(result["targets"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn paging_workspace_and_storage_span_a_frame() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let root = &a.env.paths.state_dir;
    let dir = root.join("workspaces");
    let mut record: Value =
        serde_json::from_slice(&fs::read(dir.join(format!("{}.json", a.workspace))).unwrap())
            .unwrap();
    for _ in 0..80 {
        let id = dgc_protocol::ids::WorkspaceId::generate();
        record["data"]["id"] = id.to_string().into();
        record["data"]["path"] = format!("/tmp/{}", "x".repeat(15000)).into();
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }
    let rows = json(&a.run(&["workspace", "ls", "--json"]));
    assert_eq!(rows["workspaces"].as_array().unwrap().len(), 81);
    assert_success(&a.run(&["workspace", "path", &a.workspace]));
    let sizes = json(&a.run(&["status", "--storage", "--json"]))["storage_bytes"].clone();
    assert!(sizes["workspaces"].as_u64().unwrap() > 1_048_576);
    std::os::unix::fs::symlink(&dir, root.join("agents/ignored")).unwrap();
    assert_eq!(
        json(&a.run(&["status", "--storage", "--json"]))["storage_bytes"]["agents"],
        sizes["agents"]
    );
}

#[test]
fn paging_runs_preserves_each_attempt_across_pages() {
    use dgc_protocol::ids::RunId;
    let (a, run) = admission_run(1);
    let dir = a.env.paths.state_dir.join("runs");
    let id = run["id"].as_str().unwrap();
    let mut record: Value =
        serde_json::from_slice(&fs::read(dir.join(format!("{id}.json"))).unwrap()).unwrap();
    for i in 0..100 {
        let new = RunId::generate();
        record["data"]["id"] = new.to_string().into();
        record["data"]["request_id"] = format!("copy-{i}").into();
        record["data"]["tasks"][0]["input"]["title"] = "x".repeat(11000).into();
        fs::write(
            dir.join(format!("{new}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }
    let list = json(&a.run(&["runs", "ls", "--json"]));
    let rows = list["runs"].as_array().unwrap();
    assert_eq!(rows.len(), 101);
    assert!(
        rows.windows(2)
            .all(|w| w[0]["id"].as_str() > w[1]["id"].as_str())
    );
    assert_eq!(rows.last().unwrap(), &run);
}

#[test]
fn operations_drain_preserves_pending_request_then_previews_resume() {
    let (a, id, p) = start_permission_relay("claude_permission");
    let result = a.run(&["daemon", "stop", "--drain", "1s"]);
    assert_eq!(result.status.code(), Some(124), "{result:?}");
    assert_eq!(a.wait_permission(&id)["id"], p["id"]);
    assert_success(&a.run(&["permit", "allow", p["id"].as_str().unwrap()]));
    a.wait_state(&id, "idle");
    assert_success(&a.run(&["daemon", "stop", "--drain", "3s"]));
    assert!(!a.env.paths.socket.exists());
    assert!(!a.run(&["resume", "--all"]).status.success());
    let report = json(&a.run(&["resume", "--all", "--dry-run", "--json"]));
    assert_eq!(report["candidates"][0]["agent_id"], id);
    assert_eq!(a.agent(&id)["state"], "stopped");
}

#[test]
fn operations_archive_preview_checks_both_bases_without_archiving() {
    let (a, path) = AgentEnv::new("claude_turn", None).with_worktree_workspace();
    let repo = a.env.dir.path().join("repo");
    let agent = created_id(&a.run_agent("claude", &["verify preview"]));
    a.wait_state(&agent, "idle");
    let args = [
        "workspace",
        "archive",
        &a.workspace,
        "--dry-run",
        "--into",
        "refs/heads/main",
        "--json",
    ];
    assert_eq!(json(&a.run(&args))["allowed"], true);
    assert_eq!(a.agent(&agent)["state"], "idle");
    git(&path, &["commit", "-q", "--allow-empty", "-m", "work"]);
    assert_eq!(
        json(&a.run(&args))["comparison"]["clean_and_reachable"],
        false
    );
    git(&repo, &["merge", "--ff-only", "agent-work"]);
    let after = json(&a.run(&args));
    assert_eq!(after["allowed"], false);
    assert_eq!(after["comparison"]["clean_and_reachable"], true);
    fs::write(path.join("untracked"), "keep").unwrap();
    let dirty = json(&a.run(&args));
    assert_eq!(dirty["comparison"]["clean_and_reachable"], false);
    assert!(dirty["reason"].as_str().unwrap().contains("uncommitted"));
    assert!(
        !a.run(&["workspace", "archive", &a.workspace, "--into", "main"])
            .status
            .success()
    );
    assert!(
        !a.run(&["workspace", "archive", &a.workspace, "--dry-run", "--force"])
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(path.join("untracked")).unwrap(), "keep");
    assert_success(&a.run(&["workspace", "path", &a.workspace]));
}

#[test]
fn operations_file_input_and_filters_preserve_newlines() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let prompt = a.env.dir.path().join("task.md");
    fs::write(&prompt, "first line\n日本語\n").unwrap();
    let file = prompt.to_str().unwrap();
    assert!(
        !a.run_agent("claude", &["--file", file, "oops"])
            .status
            .success()
    );
    let id = created_id(&a.run_agent("claude", &["--file", file]));
    a.wait_state(&id, "idle");
    assert_eq!(a.agent(&id)["title"], "first line");
    let rows = json(&a.run(&[
        "ls",
        "--workspace",
        &a.workspace,
        "--state",
        "idle",
        "--json",
    ]));
    assert_eq!(rows["agents"].as_array().unwrap().len(), 1);
    assert_eq!(
        json(&a.run(&["ls", "--state", "running", "--json"]))["agents"],
        serde_json::json!([])
    );
    let logs = stdout(&a.run(&["logs", &id, "--json"]));
    assert!(
        logs.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .any(|e| e["kind"]["text"] == "first line\n日本語\n")
    );
    fs::write(&prompt, [0xff]).unwrap();
    assert!(!a.run(&["send", &id, "--file", file]).status.success());
    assert_eq!(a.agent(&id)["state"], "idle");
}

#[test]
fn operations_send_stdin_and_follow() {
    let (a, id, request) = start_permission_relay("claude_queue");
    let mut cmd = a.env.command(&["send", &id, "--file", "-", "--follow"]);
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"second").unwrap();
    assert_success(&a.run(&["permit", "allow", request["id"].as_str().unwrap()]));
    let out = child.wait_with_output().unwrap();
    assert_success(&out);
    assert!(stdout(&out).contains("drained"), "{out:?}");
}

#[test]
fn operations_run_filter_and_wait_preserve_pending_and_queued_tasks() {
    let a = AgentEnv::new("claude_permit_plan", None);
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&a.env.paths.config_file)
            .unwrap(),
        "run_concurrency = 1"
    )
    .unwrap();
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "observe");
    let id = receipt["id"].as_str().unwrap();
    let start = parallel_wait(&a, id, &["waiting_permission", "queued"]);
    let rows = json(&a.run(&["runs", "ls", "--project", &project, "--json"]));
    assert_eq!(rows["runs"][0]["id"], id);
    let other = dgc_protocol::ids::ProjectId::generate();
    assert_eq!(
        json(&a.run(&["runs", "ls", "--project", other.as_str(), "--json"]))["runs"],
        serde_json::json!([])
    );
    let result = a.run(&["runs", "wait", id, "--json", "--timeout", "3s"]);
    assert_eq!(result.status.code(), Some(4));
    let report: Value = serde_json::from_str(&stdout(&result)).unwrap();
    let targets = report["targets"].as_array().unwrap();
    let tasks = start["tasks"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(tasks.len(), 2);
    for (target, task) in targets.iter().zip(tasks) {
        assert_eq!(target["task_id"], task["id"].as_str().unwrap());
        assert_eq!(
            target["workspace_id"],
            task["workspace_id"].as_str().unwrap()
        );
        assert_eq!(
            target["attempt_id"],
            task["attempts"][0]["id"].as_str().unwrap()
        );
    }
    assert_eq!(report["targets"][1]["status"], "queued");
    let items = json(&a.run(&["attention", "--json"]));
    let capacity = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "capacity")
        .expect("queued task should have a capacity row");
    let queued = &start["tasks"][1];
    let task_id = queued["id"].as_str().unwrap();
    assert_eq!(capacity["task_id"], task_id);
    assert_eq!(capacity["attempt_id"], queued["attempts"][0]["id"]);
    let human = a.run(&["attention"]);
    assert_success(&human);
    assert!(stdout(&human).lines().any(|line| {
        line.starts_with("capacity  ") && line.split_whitespace().any(|field| field == task_id)
    }));
    assert_eq!(
        a.run(&["daemon", "stop", "--drain", "1s"]).status.code(),
        Some(124)
    );
    assert_eq!(
        parallel_wait(&a, id, &["waiting_permission", "queued"]),
        start
    );
}

fn review_interrupt_fixture(dir: &Path, after_receipt: &str) -> AgentEnv {
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dgc-daemon/tests/fixtures/claude/scenarios/interrupt_before_init.jsonl");
    let template = fs::read_to_string(scenario).unwrap();
    let (setup, _) = template.split_once("// __AFTER_RESPONSE__").unwrap();
    let prefix = setup.replace("__STILL_QUEUED__", "${first_uuid}");
    let fixture = dir.join("review.jsonl");
    // Synthetic UUID and queue timing cases.
    let contents = format!("{prefix}\n{after_receipt}\n{}\n", r#"{"expect_eof":true}"#);
    fs::write(&fixture, contents).unwrap();
    AgentEnv::with_claude_fixture(&fixture, None).with_workspace(None)
}

#[test]
fn review_interrupt_mismatched_receipt_result_blocks_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let a = review_interrupt_fixture(
        dir.path(),
        r#"{"send":{"type":"result","user_message_uuid":"00000000-0000-4000-8000-000000000001","subtype":"success","is_error":false}}"#,
    );
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_state(&id, "running");
    let result = a.run(&["send", &id, "--behavior", "interrupt", "next"]);
    assert!(
        !result.status.success() && stderr(&result).contains("review"),
        "{result:?}"
    );
    a.wait_state(&id, "failed");
    assert_eq!(a.run(&["wait", &id]).status.code(), Some(5));
    assert!(!stdout(&a.run(&["logs", &id])).contains("user (interrupt): next"));
}

#[test]
fn review_interrupt_merged_result_ends_replacement_for_review() {
    let dir = tempfile::tempdir().unwrap();
    let a = review_interrupt_fixture(
        dir.path(),
        r#"{"expect":{"type":"user"}}
{"capture":"next_uuid","path":"/uuid"}
{"send":{"type":"system","subtype":"init","session_id":"session"}}
{"send":{"type":"result","user_message_uuids":["${first_uuid}","${next_uuid}"],"subtype":"success","is_error":false}}"#,
    );
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_state(&id, "running");
    assert_success(&a.run(&["send", &id, "--behavior", "interrupt", "next"]));
    let result = a.run(&["wait", &id, "--timeout", "3s", "--json"]);
    assert_eq!(result.status.code(), Some(5), "{result:?}");
    let events = a.logs_json(&[&id]);
    let turns: Vec<_> = events
        .iter()
        .filter(|e| e["kind"]["type"] == "turn_completed")
        .collect();
    assert_eq!(turns.len(), 2, "{events:?}");
    assert_eq!(turns[0]["kind"]["outcome"], "interrupted");
    assert_eq!(turns[1]["kind"]["outcome"], "unknown");
    assert_ne!(turns[0]["turn_id"], turns[1]["turn_id"]);
}

#[test]
fn review_interrupt_wait_finds_completion_before_queue_discards() {
    let dir = tempfile::tempdir().unwrap();
    let a = review_interrupt_fixture(
        dir.path(),
        r#"{"send":{"type":"result","user_message_uuid":"${first_uuid}","subtype":"error_during_execution","is_error":true}}"#,
    );
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_state(&id, "running");
    for _ in 0..18 {
        assert_success(&a.run(&["send", &id, "queued"]));
    }
    assert_success(&a.run(&["interrupt", &id]));
    let result = a.run(&["wait", &id, "--json", "--timeout", "3s"]);
    assert_eq!(result.status.code(), Some(6), "{result:?}");
    let report: Value = serde_json::from_str(&stdout(&result)).unwrap();
    assert_eq!(report["reason"], "interrupted");
    assert!(report["targets"][0]["turn_id"].is_string());
    assert_eq!(
        json(&a.run(&["attention", "--json"]))["items"],
        serde_json::json!([])
    );
}

#[test]
fn review_late_mismatch_after_plain_interrupt_requires_review() {
    let dir = tempfile::tempdir().unwrap();
    let a = review_interrupt_fixture(
        dir.path(),
        r#"{"sleep_ms":1500}
{"send":{"type":"result","user_message_uuid":"00000000-0000-4000-8000-000000000001","subtype":"success","is_error":false}}"#,
    );
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_state(&id, "running");
    assert_success(&a.run(&["interrupt", &id]));
    a.wait_state(&id, "failed");
    assert_eq!(a.run(&["wait", &id]).status.code(), Some(5));
    let attention = json(&a.run(&["attention", "--json"]));
    assert_eq!(attention["items"][0]["kind"], "needs_review");
    assert_eq!(attention["items"][0]["agent_id"], id);
    assert_success(&a.run(&["archive", &id]));
    assert_eq!(a.run(&["wait", &id]).status.code(), Some(5));
    let events = a.logs_json(&[&id]);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"]["type"] == "turn_completed")
            .count(),
        1
    );
}

#[test]
fn review_late_failure_on_resumed_run_agent_needs_attention() {
    let (a, agent, _, _) = review_checkout();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_run_failed"),
    );
    assert_success(&a.run(&["resume", &agent]));
    a.wait_state(&agent, "idle");
    assert_success(&a.run(&["send", &agent, "follow-up"]));
    a.wait_state(&agent, "idle");
    let result = a.run(&["wait", &agent, "--json"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    let report: Value = serde_json::from_str(&stdout(&result)).unwrap();
    let attention = json(&a.run(&["attention", "--json"]));
    let items = attention["items"].as_array().unwrap();
    assert!(
        items.iter().any(|i| i["kind"] == "failed"
            && i["agent_id"] == agent
            && i["turn_id"] == report["targets"][0]["turn_id"]),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|i| i["kind"] == "resumed" && i["status"] == "succeeded"),
        "{items:?}"
    );
}

#[test]
fn run_review_pages_pin_full_patch_and_row_numbers() {
    let (a, agent, _, dir) = review_checkout();
    let path = dir.join("wide");
    fs::write(&path, format!("{}\nlast\n", "変".repeat(11000))).unwrap();
    git(&dir, &["add", "wide"]);
    let first = review_diff(&a, &agent);
    let snap = first["diff"]["snapshot"]
        .as_str()
        .expect("complete paged diff");
    assert_eq!(first["diff"]["pages"], 2);
    let page = || a.run(&["--json", "diff", &agent, "--page", "2", "--snapshot", snap]);
    let second = json(&page());
    let patch = format!(
        "{}{}",
        first["diff"]["staged"].as_str().unwrap(),
        second["diff"]["staged"].as_str().unwrap()
    );
    assert!(patch.ends_with(&format!("+{}\n+last\n", "変".repeat(11000))));
    assert_eq!(second["diff"]["first_rows"][1], 7);
    assert!(!a.run(&["diff", &agent, "--page", "3"]).status.success());
    fs::write(&path, format!("{}\nother\n", "変".repeat(11000))).unwrap();
    git(&dir, &["add", "wide"]);
    assert!(!page().status.success());
    assert_ne!(review_diff(&a, &agent)["diff"]["snapshot"], snap);
}

#[test]
fn run_review_file_filter_keeps_global_rows_and_snapshot() {
    let (a, agent, _, dir) = review_checkout();
    fs::write(dir.join("a"), "a\n").unwrap();
    fs::write(dir.join("b name"), "b\n").unwrap();
    git(&dir, &["add", "a", "b name"]);
    let full = review_diff(&a, &agent);
    let names = json(&a.run(&["diff", &agent, "--files", "--json"]));
    assert_eq!(names["diff"]["staged"], "a\nb name\n");
    let file = json(&a.run(&["diff", &agent, "--file", "b name", "--json"]));
    assert_eq!(file["diff"]["first_rows"][1], 8);
    let human = stdout(&a.run(&["diff", &agent, "--file", "b name"]));
    assert!(human.contains("Staged (from row 8)"), "{human}");
    assert!(
        file["diff"]["staged"]
            .as_str()
            .unwrap()
            .starts_with("diff --git a/b name")
    );
    assert_eq!(file["diff"]["snapshot"], full["diff"]["snapshot"]);
    assert!(
        !a.run(&["diff", &agent, "--file", "missing"])
            .status
            .success()
    );
}

#[test]
fn queue_control_cancel_and_hold_across_restart() {
    let a = AgentEnv::new("claude_queue", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_permission(&id);
    for _ in 0..2 {
        assert_success(&a.run(&["send", &id, "same"]));
    }
    let list = || json(&a.run(&["queue", "ls", &id, "--json"]));
    let pending = list();
    assert_eq!(pending["count"], 2);
    let key = pending["items"][0]["id"].as_str().unwrap();
    let second = pending["items"][1]["id"].as_str().unwrap();
    assert_ne!(key, second);
    assert_eq!(
        json(&a.run(&["queue", "show", &id, key, "--json"]))["text"],
        "same"
    );
    let cancel = || a.run(&["queue", "cancel", &id, key]);
    let path = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(&id)
        .join("queue.json");
    fs::rename(&path, path.with_extension("saved")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(!cancel().status.success());
    assert_eq!(list()["count"], 2);
    fs::remove_dir(&path).unwrap();
    fs::rename(path.with_extension("saved"), &path).unwrap();
    assert_success(&cancel());
    assert!(!cancel().status.success());
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(list()["items"][0]["id"], second);
    let preview = json(&a.run(&["resume", &id, "--dry-run", "--json"]));
    assert_eq!(preview["queued"], 1);
    assert_eq!(a.agent(&id)["state"], "stopped");
    assert_success(&a.run(&["resume", &id, "--hold-queue"]));
    a.wait_state(&id, "idle");
    assert_eq!(list()["held"], true);
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(list()["held"], true);
    assert_success(&a.run(&["queue", "cancel", &id, second]));
    assert_eq!(list()["count"], 0);
}

#[test]
fn queue_control_legacy_ids_survive_and_release_once() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_state(&id, "idle");
    assert_success(&a.run(&["daemon", "stop"]));
    let path = a
        .env
        .paths
        .state_dir
        .join("agents")
        .join(&id)
        .join("queue.json");
    fs::write(
        &path,
        r#"{"version":1,"items":[{"behavior":"queue","text":"later"}]}"#,
    )
    .unwrap();
    let list = || json(&a.run(&["queue", "ls", &id, "--json"]));
    let old = list();
    assert_eq!(old, list());
    assert_success(&a.run(&["resume", &id, "--hold-queue"]));
    a.wait_state(&id, "idle");
    assert_eq!(list()["items"], old["items"]);
    let stored = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    // Older daemons ignore extra item fields and resume every v1 queue.
    assert_eq!(
        stored()["version"],
        2,
        "v1 would send held messages on downgrade"
    );
    assert_success(&a.run(&["queue", "release", &id]));
    a.wait_state(&id, "idle");
    assert_eq!(list()["count"], 0);
    assert_eq!(stored()["version"], 1);
    assert!(!a.run(&["queue", "release", &id]).status.success());
}

#[test]
fn monitor_watch_reports_once_without_replying_or_exposing_text() {
    let (a, id, p) = start_permission_relay("claude_permit_question");
    let output = a.run(&["attention", "--watch", "--timeout", "1s", "--json"]);
    assert_success(&output);
    let lines = stdout(&output);
    assert_eq!(lines.lines().count(), 1);
    let row: Value = serde_json::from_str(&lines).unwrap();
    assert_eq!(row["permission_id"], p["id"]);
    assert!(!lines.contains("Request permission"));
    assert_eq!(a.wait_permission(&id)["id"], p["id"]);
}

#[test]
fn run_review_request_is_fresh_bound_and_separate_from_checks() {
    let (a, agent, _, dir) = review_checkout();
    let path = dir.join("untracked");
    fs::write(&path, "before").unwrap();
    let report = review_diff(&a, &agent);
    let snapshot = report["diff"]["snapshot"].as_str().unwrap();
    let request = || {
        a.run(&[
            "--json",
            "review",
            "request",
            &agent,
            "--provider",
            "claude",
            "--snapshot",
            snapshot,
        ])
    };
    fs::write(&path, "after").unwrap();
    let rejected = request();
    assert!(
        !rejected.status.success() && stderr(&rejected).contains("diff changed"),
        "{}",
        stderr(&rejected)
    );
    fs::write(&path, "before").unwrap();
    let receipt = json(&request());
    let reviewer = receipt["agent_id"].as_str().unwrap();
    assert_ne!(reviewer, agent);
    let fresh = a.wait_state(reviewer, "stopped");
    assert_eq!(fresh["mode"], "plan");
    assert_ne!(fresh["auto_approve"], true);
    assert_ne!(fresh["mcp"], true);
    assert_eq!(fresh["path"], dir.to_str().unwrap());
    assert_success(&a.run(&["daemon", "stop"]));
    let show = || json(&a.run(&["--json", "review", "show", reviewer]));
    let review = show();
    assert_eq!(review["target_id"], agent);
    assert_eq!(review["target_turn_id"], report["turn_id"]);
    assert_eq!(review["snapshot"], snapshot);
    assert_eq!(review["matches_snapshot"], true);
    assert_eq!(review["outcome"], "succeeded");
    assert!(review["answer"].as_str().unwrap().contains("pong"));
    assert_eq!(review_diff(&a, &agent)["verification"], "not_run");
    assert_eq!(
        stdout(&a.run(&["logs", &agent]))
            .matches("turn started")
            .count(),
        1
    );
    fs::write(&path, "changed").unwrap();
    assert_eq!(show()["matches_snapshot"], false);
    assert!(!a.run(&["review", "show", &agent]).status.success());
}

#[test]
fn run_review_request_rechecks_after_provider_start() {
    let (a, agent, _, dir) = review_checkout();
    let report = review_diff(&a, &agent);
    let wrapper = a.env.dir.path().join("bin/claude");
    let original = fs::read_to_string(&wrapper).unwrap();
    write_script(
        &wrapper,
        &original.replace("#!/bin/sh", "#!/bin/sh\nprintf race > new"),
        0o700,
    );
    let output = a.run(&[
        "review",
        "request",
        &agent,
        "--provider",
        "claude",
        "--snapshot",
        report["diff"]["snapshot"].as_str().unwrap(),
    ]);
    assert!(dir.join("new").exists());
    assert!(
        !output.status.success() && stderr(&output).contains("diff changed"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn run_review_request_cross_provider_uses_fresh_read_only_codex() {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    codex_turn_fixture(
        &a,
        false,
        r#"{"send":{"id":"${turn}","result":{"turn":{"id":"first"}}}}
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"first","status":"completed"}}}}"#,
    );
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "cross-provider");
    let run = parallel_wait(
        &a,
        receipt["id"].as_str().unwrap(),
        &["succeeded", "succeeded"],
    );
    let agent = run["tasks"][0]["attempts"][0]["agent_id"].as_str().unwrap();
    let report = review_diff(&a, agent);
    let req = json(&a.run(&[
        "--json",
        "review",
        "request",
        agent,
        "--provider",
        "codex",
        "--snapshot",
        report["diff"]["snapshot"].as_str().unwrap(),
    ]));
    assert_eq!(req["mode"], "read-only");
    let reviewer = req["agent_id"].as_str().unwrap();
    a.wait_state(reviewer, "stopped");
    let record = json(&a.run(&["--json", "review", "show", reviewer]));
    assert_eq!(record["outcome"], "succeeded");
    assert_eq!(record["provider"], "codex");
    assert_eq!(record["matches_snapshot"], true);
}

#[test]
fn run_review_request_refuses_followup_input_while_permission_is_pending() {
    let (a, agent, _, _) = review_checkout();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_permission"),
    );
    let report = review_diff(&a, &agent);
    let request = json(&a.run(&[
        "--json",
        "review",
        "request",
        &agent,
        "--provider",
        "claude",
        "--snapshot",
        report["diff"]["snapshot"].as_str().unwrap(),
    ]));
    let id = request["agent_id"].as_str().unwrap();
    let p = a.wait_permission(id);
    let review = json(&a.run(&["--json", "review", "show", id]));
    assert_eq!(review["state"], "waiting_permission");
    assert_eq!(review["verdict"], "pending");
    for behavior in ["queue", "steer", "interrupt"] {
        let sent = a.run(&["send", id, "--behavior", behavior, "unrelated task"]);
        assert!(
            !sent.status.success() && stderr(&sent).contains("single_turn_attempt"),
            "{behavior} {} {}",
            stdout(&sent),
            stderr(&sent)
        );
        assert_eq!(a.wait_permission(id)["id"], p["id"]);
    }
    assert_success(&a.run(&["permit", "allow", p["id"].as_str().unwrap()]));
    a.wait_state(id, "stopped");
    assert!(!stdout(&a.run(&["logs", id])).contains("unrelated task"));
}

#[path = "agent_cli/quality.rs"]
mod quality;

#[path = "agent_cli/capacity.rs"]
mod capacity;
#[path = "agent_cli/daemon_workflow.rs"]
mod daemon_workflow;
#[path = "agent_cli/delivery.rs"]
mod delivery;
#[path = "agent_cli/integrations.rs"]
mod integrations;
#[path = "agent_cli/milestones.rs"]
mod milestones;
#[path = "agent_cli/receipts.rs"]
mod receipts;

#[path = "agent_cli/dev.rs"]
mod dev;
#[path = "agent_cli/development.rs"]
mod development;
