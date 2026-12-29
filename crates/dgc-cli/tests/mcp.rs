//! Drive MCP over the executable's stdio with an isolated daemon and fake Claude.
mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener as StdListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::{
    CLAUDE_VERSION, TestEnv, assert_success, scenario, stdout, write_script, write_wrapper,
};
use dgc_client::Client;
use dgc_daemon::paths::{DaemonPaths, SOCKET_PATH_MAX_BYTES};
use dgc_protocol::ids::AgentId;
use dgc_protocol::rpc::{INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(15);
const LATEST: &str = "2025-11-25";
const EARLIER: &str = "2025-06-18";
const PRIVATE: &str = "private-mcp-test-text";

struct Daemon {
    env: TestEnv,
    workspace: Value,
}

impl Daemon {
    fn new(scenario: impl FnOnce(&TestEnv) -> PathBuf) -> Self {
        Self::with_claude(|env| {
            write_wrapper(env.dir.path(), "claude", CLAUDE_VERSION, &scenario(env))
        })
    }

    fn with_claude(wrapper: impl FnOnce(&TestEnv) -> PathBuf) -> Self {
        let env = TestEnv::new();
        assert!(env.dir.path().is_absolute());
        let claude = wrapper(&env);
        fs::create_dir_all(env.paths.config_file.parent().expect("config dir"))
            .expect("config dir");
        fs::write(
            &env.paths.config_file,
            format!("claude_path = {:?}\n", claude.to_str().expect("path")),
        )
        .expect("write config");
        // 'daemon start' returns after the hello handshake and provider probe.
        assert_success(&env.run(&["daemon", "start"]));
        let project = env.dir.path().join("project");
        fs::create_dir(&project).expect("create project");
        let added = env.run(&["--json", "project", "add", project.to_str().expect("path")]);
        assert_success(&added);
        let added: Value = serde_json::from_str(&stdout(&added)).expect("project JSON");
        let mut daemon = Self {
            env,
            workspace: Value::Null,
        };
        let workspace = daemon.rpc(
            "workspace.create",
            json!({"project_id":added["id"], "isolation":"local"}),
        );
        daemon.workspace = workspace["id"].clone();
        daemon
    }

    fn idle() -> Self {
        Self::new(|_| scenario("claude_turn"))
    }

    fn running() -> Self {
        Self::new(|env| {
            fake_scenario(
                env,
                vec![
                    json!({"expect":{"type":"user"}}),
                    json!({"send":{"type":"system","subtype":"init","session_id":"mcp-test-running"}}),
                    json!({"expect_eof":true}),
                ],
            )
        })
    }

    fn rpc(&self, method: &str, params: Value) -> Value {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                tokio::time::timeout(WAIT, async {
                    let mut client = Client::connect(&self.env.paths)
                        .await
                        .expect("daemon ready");
                    client.call(method, &params).await.expect("daemon RPC")
                })
                .await
                .expect("daemon RPC deadline")
            })
    }

    fn agent(&self, parent: Option<&Value>, mcp: bool) -> Value {
        self.rpc(
            "agent.create",
            json!({
                "workspace_id": self.workspace, "title":"test agent",
                "provider":"claude", "initial_prompt":"start", "parent_id":parent, "mcp":mcp
            }),
        )["id"]
            .clone()
    }

    fn get(&self, id: &Value) -> Value {
        self.rpc("agent.get", json!({"id":id}))
    }

    fn wait_for_event(&self, id: &Value, kind: Value) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                tokio::time::timeout(WAIT, async {
                    let client = Client::connect(&self.env.paths)
                        .await
                        .expect("daemon ready");
                    let mut events = client
                        .subscribe(dgc_protocol::methods::SubscribeParams {
                            agent_id: Some(serde_json::from_value(id.clone()).expect("agent id")),
                            since_seq: Some(0),
                        })
                        .await
                        .expect("subscribe");
                    while let Some(event) = events.recv().await {
                        if event.params["kind"] == kind {
                            return;
                        }
                    }
                    panic!("subscription closed before expected event");
                })
                .await
                .expect("event deadline");
            });
    }

    fn mcp(&self, id: &Value) -> Mcp {
        Mcp::initialized(&self.env, id.as_str().expect("agent id"))
    }
}

/// Generate a synthetic Claude scenario in the isolated state root.
fn fake_scenario(env: &TestEnv, steps: Vec<Value>) -> PathBuf {
    let path = env.dir.path().join("mcp-synthetic.jsonl");
    let mut file = fs::File::create(&path).expect("create scenario");
    for step in [
        json!({"expect":{"type":"control_request","request":{"subtype":"initialize"}}}),
        json!({"capture":"init","path":"/request_id"}),
        json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":"${init}","response":{}}}}),
    ]
    .into_iter()
    .chain(steps)
    {
        writeln!(file, "{step}").expect("write scenario");
    }
    path
}

fn assistant_text(text: &str) -> Value {
    json!({"send":{"type":"assistant","message":{"content":[{"type":"text","text":text}]}}})
}

struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<Vec<u8>>,
    reader: Option<std::thread::JoinHandle<()>>,
    next_id: u64,
}

impl Mcp {
    fn start(env: &TestEnv, agent: &str) -> Self {
        Self::start_command(env.command(&["mcp", "--agent", agent]))
    }

    fn start_command(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn stdio server");
        let input = child.stdin.take().expect("stdin");
        let mut output = BufReader::new(child.stdout.take().expect("stdout"));
        let (send, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            loop {
                let mut line = Vec::new();
                if output.read_until(b'\n', &mut line).expect("read stdout") == 0
                    || send.send(line).is_err()
                {
                    return;
                }
            }
        });
        Self {
            child,
            input: Some(input),
            lines,
            reader: Some(reader),
            next_id: 1,
        }
    }

    fn initialized(env: &TestEnv, agent: &str) -> Self {
        let mut mcp = Self::start(env, agent);
        mcp.initialize_latest();
        mcp
    }

    fn initialize_latest(&mut self) {
        self.initialize(LATEST);
        self.write(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    }

    fn write(&mut self, value: &Value) {
        self.raw(value.to_string().as_bytes());
    }

    fn raw(&mut self, bytes: &[u8]) {
        let input = self.input.as_mut().expect("MCP stdin");
        input.write_all(bytes).expect("write request");
        input.write_all(b"\n").expect("write delimiter");
    }

    fn read(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .expect("MCP response deadline");
        assert_eq!(line.last(), Some(&b'\n'));
        let message: Value = serde_json::from_slice(&line).expect("one JSON message per line");
        assert_eq!(message["jsonrpc"], "2.0");
        assert_ne!(
            message.get("result").is_some(),
            message.get("error").is_some()
        );
        message
    }

    fn begin(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        id
    }

    fn finish(&self, id: u64) -> Value {
        let response = self.read();
        assert_eq!(response["id"], id);
        response
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params);
        self.finish(id)
    }

    fn initialize(&mut self, version: &str) -> Value {
        self.request(
            "initialize",
            json!({"protocolVersion":version,"capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        )["result"].clone()
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":args}))["result"].clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn tool_text(result: &Value) -> &str {
    assert_eq!(
        result["content"].as_array().expect("content blocks").len(),
        1
    );
    assert_eq!(result["content"][0]["type"], "text");
    result["content"][0]["text"].as_str().expect("text")
}

fn tool_json(result: &Value) -> Value {
    assert_ne!(result["isError"], true, "{result}");
    serde_json::from_str(tool_text(result)).expect("tool JSON")
}

fn assert_tool_error(result: &Value) {
    assert_eq!(result["isError"], true, "{result}");
    assert!(!tool_text(result).contains(PRIVATE), "{result}");
}

#[test]
fn mcp_reports_the_long_state_root_limit() {
    let dir = tempfile::Builder::new()
        .prefix(&"x".repeat(SOCKET_PATH_MAX_BYTES))
        .tempdir()
        .expect("long state root");
    let env = TestEnv {
        paths: DaemonPaths::under(dir.path()),
        dir,
    };
    let mut mcp = Mcp::initialized(&env, AgentId::generate().as_str());
    let result = mcp.call("list_agents", json!({}));
    assert_tool_error(&result);
    let body: Value = serde_json::from_str(tool_text(&result)).expect("tool error JSON");
    assert_eq!(body["kind"], "daemon_paths");
    let message = body["message"].as_str().expect("path diagnostic");
    assert!(message.contains("DGC_STATE_ROOT"), "{message}");
    assert!(
        message.contains(&format!("{SOCKET_PATH_MAX_BYTES}-byte limit")),
        "{message}"
    );
    assert!(!env.paths.state_dir.exists());
}

#[test]
fn initialize_negotiates_version_and_lists_tools() {
    let daemon = Daemon::idle();
    let parent = daemon.agent(None, true);
    for (requested, expected) in [(EARLIER, EARLIER), (LATEST, LATEST), ("2026-07-28", LATEST)] {
        let mut mcp = Mcp::start(&daemon.env, parent.as_str().expect("agent id"));
        let init = mcp.initialize(requested);
        assert_eq!(init["protocolVersion"], expected);
        assert_eq!(init["capabilities"], json!({"tools":{}}));
        assert_eq!(init["serverInfo"]["name"], "dgc");
        mcp.write(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        let response = mcp.request("tools/list", json!({}));
        let tools = response["result"]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 8);
        for (name, required) in [
            ("create_agent", json!(["prompt"])),
            ("send_agent", json!(["agent_id", "text"])),
            ("get_agent", json!(["agent_id"])),
            ("wait_agent", json!(["agent_id"])),
            ("wait_agents", json!(["agent_ids"])),
            ("list_agents", json!([])),
            ("interrupt_agent", json!(["agent_id"])),
            ("archive_agent", json!(["agent_id"])),
        ] {
            let tool = tools.iter().find(|tool| tool["name"] == name).expect(name);
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(tool["inputSchema"]["required"], required);
        }
        let wait = tools
            .iter()
            .find(|tool| tool["name"] == "wait_agent")
            .expect("wait");
        assert_eq!(
            wait["inputSchema"]["properties"]["timeout_secs"]["default"],
            60
        );
        assert_eq!(
            wait["inputSchema"]["properties"]["timeout_secs"]["maximum"],
            300
        );
    }
}

#[test]
fn unknown_method_and_notifications() {
    let daemon = Daemon::idle();
    let parent = daemon.agent(None, true);
    let mut mcp = daemon.mcp(&parent);
    mcp.write(&json!({"jsonrpc":"2.0","method":"unknown"}));
    mcp.write(&json!({"jsonrpc":"2.0","method":"tools/call","params":{
        "name":"create_agent","arguments":{"prompt":"ignored notification"}
    }}));
    mcp.write(&json!({"jsonrpc":"2.0","id":"request-2","method":"unknown"}));
    let response = mcp.read();
    assert_eq!(response["id"], "request-2");
    assert_eq!(response["error"]["code"], METHOD_NOT_FOUND);
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    assert_eq!(
        mcp.request("server/discover", json!({}))["error"]["code"],
        METHOD_NOT_FOUND
    );
    assert_eq!(
        tool_json(&mcp.call("list_agents", json!({}))),
        json!({"agents":[]})
    );
}

#[test]
fn create_agent_makes_child_in_parent_workspace_with_parent_provider() {
    let daemon = Daemon::idle();
    let parent = daemon.agent(None, true);
    let mut mcp = daemon.mcp(&parent);
    let result = tool_json(&mcp.call("create_agent", json!({"prompt":"child\nnext line"})));
    assert_eq!(result["provider"], "claude");
    assert_eq!(result["mode"], "manual");
    assert_eq!(result["auto_approve"], false);
    let child = daemon.get(&result["agent_id"]);
    assert_eq!(child["workspace_id"], daemon.workspace);
    assert_eq!(child["parent_id"], parent);
    assert_eq!(child["title"], "child");
    assert_eq!(child["depth"], 1);
    assert_eq!(child["mcp"], false);

    let result = tool_json(&mcp.call("create_agent", json!({
        "prompt":"another","title":"explicit","provider":"claude","model":"test-model","mode":"manual","mcp":true
    })));
    assert_eq!(result["mode"], "manual");
    let child = daemon.get(&result["agent_id"]);
    assert_eq!(child["title"], "explicit");
    assert_eq!(child["model"], "test-model");
    assert_eq!(child["mcp"], true);
}

#[test]
fn create_without_mode_pins_child_modes_claude_argv() {
    let daemon = Daemon::with_claude(|env| {
        let dir = env.dir.path();
        let fake = write_wrapper(dir, "claude-fake", CLAUDE_VERSION, &scenario("claude_turn"));
        let wrapper = dir.join("claude");
        write_script(
            &wrapper,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" != '--version' ]; then printf '%s\\0' \"$@\" > '{}' || exit 1; fi\n\
                 exec '{}' \"$@\"\n",
                dir.join("claude.argv").display(),
                fake.display(),
            ),
            0o700,
        );
        wrapper
    });
    let permission_mode = |id: &Value| {
        // Each launch writes argv before the fake emits its first event. Wait
        // for idle before reading argv or launching the next agent.
        daemon.wait_for_event(id, json!({"type":"state_changed", "state":"idle"}));
        let argv = fs::read_to_string(daemon.env.dir.path().join("claude.argv")).expect("argv");
        let mut argv = argv.split_terminator('\0');
        argv.find(|arg| *arg == "--permission-mode")
            .and_then(|_| argv.next())
            .map(str::to_owned)
    };

    let launched = daemon.env.run(&[
        "--json",
        "run",
        "--workspace",
        daemon.workspace.as_str().expect("workspace id"),
        "--provider",
        "claude",
        "--mcp",
        "root",
    ]);
    assert_success(&launched);
    let root_record: Value = serde_json::from_str(&stdout(&launched)).expect("root record");
    let root = root_record["id"].clone();
    assert_eq!(permission_mode(&root).as_deref(), Some("manual"));
    assert_eq!(daemon.get(&root)["mode"], Value::Null);

    let child = daemon.agent(Some(&root), false);
    assert_eq!(permission_mode(&child).as_deref(), Some("manual"));
    assert_eq!(daemon.get(&child)["mode"], "manual");
    assert_eq!(daemon.get(&child)["auto_approve"], false);

    let mut mcp = daemon.mcp(&root);
    let result = tool_json(&mcp.call("create_agent", json!({"prompt":"child"})));
    let child = &result["agent_id"];
    assert_eq!(permission_mode(child).as_deref(), Some("manual"));
    assert_eq!(daemon.get(child)["mode"], "manual");
    assert_eq!(result["mode"], "manual");
    assert_eq!(result["auto_approve"], false);
}

#[test]
fn create_agent_refusals_are_tool_errors_without_prompt_text() {
    let daemon = Daemon::idle();
    let root = daemon.agent(None, true);
    let parent = daemon.agent(Some(&root), true);
    let deep = daemon.agent(Some(&parent), true);
    let mut mcp = daemon.mcp(&deep);
    for args in [
        json!({"prompt":PRIVATE,"mode":PRIVATE}),
        json!({"prompt":PRIVATE,"mode":"bypassPermissions"}),
        json!({"prompt":PRIVATE,"mcp":true}),
        json!({"prompt":PRIVATE,"model":format!("-{PRIVATE}")}),
    ] {
        let result = mcp.call("create_agent", args);
        assert_tool_error(&result);
        assert!(tool_text(&result).contains(&INVALID_PARAMS.to_string()));
    }
    for args in [
        json!({"prompt":PRIVATE,"provider":PRIVATE}),
        json!({"prompt":PRIVATE,"workspace_id":daemon.workspace}),
    ] {
        assert_tool_error(&mcp.call("create_agent", args));
    }
}

#[test]
fn tools_refuse_non_descendants() {
    let daemon = Daemon::idle();
    let parent = daemon.agent(None, true);
    let caller = daemon.agent(Some(&parent), true);
    let sibling = daemon.agent(Some(&parent), false);
    let unrelated = daemon.agent(None, false);
    let mut mcp = daemon.mcp(&caller);
    let missing = json!(dgc_protocol::ids::AgentId::generate());
    for id in [&caller, &parent, &sibling, &unrelated, &missing] {
        if id != &missing {
            daemon.wait_for_event(id, json!({"type":"state_changed","state":"idle"}));
        }
        for tool in [
            "send_agent",
            "get_agent",
            "wait_agent",
            "interrupt_agent",
            "archive_agent",
        ] {
            let args = match tool {
                "send_agent" => json!({"agent_id":id,"text":PRIVATE}),
                "wait_agent" => json!({"agent_id":id,"timeout_secs":0}),
                _ => json!({"agent_id":id}),
            };
            assert_tool_error(&mcp.call(tool, args));
        }
        if id != &missing {
            assert_eq!(daemon.get(id)["state"], "idle");
            let tail = daemon.rpc("agent.events", json!({"agent_id":id,"tail":50}));
            assert!(!tail.to_string().contains(PRIVATE));
        }
    }
}

#[test]
fn answer_outcome_mcp_keeps_a_complete_turn_before_a_page_gap() {
    let daemon = Daemon::idle();
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let first = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert_eq!(first["last_answer"], "pong");
    daemon.rpc("agent.archive", json!({"id":child}));
    // Synthetic history: a missing line between a clean turn and a full
    // page of later events must not hide the intact turn on the older page.
    let page = daemon.rpc("agent.events", json!({"agent_id":child,"tail":1}));
    let last = page["events"][0]["seq"].as_u64().unwrap();
    let path = daemon
        .env
        .paths
        .state_dir
        .join("agents")
        .join(child.as_str().unwrap())
        .join("events.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    for i in 0..dgc_protocol::methods::MAX_EVENTS_LIMIT {
        let event = json!({"agent_id":child,"seq":last + 2 + u64::from(i),"at":"",
            "kind":{"type":"error","message":"later event"}});
        writeln!(file, "{event}").unwrap();
    }
    drop(file);
    let result = tool_json(&mcp.call("get_agent", json!({"agent_id":child})));
    assert_eq!(result["last_answer"], first["last_answer"]);
}

#[test]
fn answer_outcome_mcp_skips_an_interrupted_turn() {
    // Synthetic: the second turn emits text before the user interrupts it.
    let daemon = Daemon::new(|env| {
        fake_scenario(
            env,
            vec![
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"mcp-interrupted-answer"}}),
                assistant_text("previous clean answer"),
                json!({"send":{"type":"result","subtype":"success","is_error":false,"session_id":"mcp-interrupted-answer"}}),
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"mcp-interrupted-answer"}}),
                assistant_text("interrupted draft"),
                json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                json!({"capture":"interrupt","path":"/request_id"}),
                json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":"${interrupt}","response":{}}}}),
                json!({"expect_eof":true}),
            ],
        )
    });
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let first = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert_eq!(first["last_answer"], "previous clean answer");
    tool_json(&mcp.call("send_agent", json!({"agent_id":child,"text":"next"})));
    daemon.wait_for_event(
        &child,
        json!({"type":"assistant_text","text":"interrupted draft","final":true}),
    );
    tool_json(&mcp.call("interrupt_agent", json!({"agent_id":child})));
    for tool in ["get_agent", "wait_agent"] {
        let result = tool_json(&mcp.call(tool, json!({"agent_id":child})));
        assert_eq!(result["state"], "idle");
        assert_eq!(result["last_answer"], first["last_answer"]);
        assert_eq!(result["latest_outcome"], "interrupted");
        assert!(result["latest_turn_id"].is_string());
        assert_eq!(result["last_answer_turn_id"], first["latest_turn_id"]);
        assert_ne!(result["latest_turn_id"], result["last_answer_turn_id"]);
    }
}

#[test]
fn answer_outcome_mcp_hides_text_when_the_only_result_is_unknown() {
    // Synthetic: a zero-turn success has an unknown outcome.
    let daemon = Daemon::new(|env| {
        fake_scenario(
            env,
            vec![
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"mcp-unknown-answer"}}),
                assistant_text("uncertain draft"),
                json!({"send":{"type":"result","subtype":"success","is_error":false,"num_turns":0,"session_id":"mcp-unknown-answer"}}),
                json!({"expect_eof":true}),
            ],
        )
    });
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let result = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert_eq!(result["state"], "failed");
    assert_eq!(result["last_answer"], "");
}

#[test]
fn wait_agent_returns_last_answer_bounded() {
    let answer = format!("{}é\n", "あ".repeat(5461));
    let daemon = Daemon::new(|env| {
        fake_scenario(
            env,
            vec![
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"mcp-test-answer"}}),
                assistant_text(&answer),
                json!({"send":{"type":"result","subtype":"success","is_error":false,"session_id":"mcp-test-answer"}}),
                json!({"expect":{"type":"user"}}),
                assistant_text("unfinished answer"),
                json!({"expect_eof":true}),
            ],
        )
    });
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let first = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert!(first["latest_turn_id"].is_string());
    assert_eq!(
        first,
        json!({
            "latest_turn_id":first["latest_turn_id"],"latest_outcome":"succeeded",
            "last_answer_turn_id":first["latest_turn_id"],
            "state":"idle","title":"test agent","provider":"claude","last_answer":"あ".repeat(5461),
            "pending_permission":false,"timed_out":false
        })
    );
    tool_json(&mcp.call("send_agent", json!({"agent_id":child,"text":"next"})));
    daemon.wait_for_event(
        &child,
        json!({"type":"assistant_text","text":"unfinished answer","final":true}),
    );
    let second = tool_json(&mcp.call("get_agent", json!({"agent_id":child})));
    assert_eq!(second["state"], "running");
    assert_eq!(second["last_answer"], first["last_answer"]);
    assert_eq!(second["last_answer_turn_id"], first["latest_turn_id"]);
    assert_ne!(second["latest_turn_id"], first["latest_turn_id"]);
    assert_eq!(second["latest_outcome"], Value::Null);
}

#[test]
fn wait_agent_times_out() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    daemon.wait_for_event(&child, json!({"type":"state_changed","state":"running"}));
    let mut mcp = daemon.mcp(&parent);
    let before = Instant::now();
    let result = tool_json(&mcp.call("wait_agent", json!({"agent_id":child,"timeout_secs":1})));
    assert!(before.elapsed() >= Duration::from_secs(1));
    assert_eq!(result["state"], "running");
    assert_eq!(result["timed_out"], true);
    assert_eq!(result["last_answer"], "");
    assert_tool_error(&mcp.call("wait_agent", json!({"agent_id":child,"timeout_secs":-1})));
}

// Forward this test's daemon traffic while observing when wait has read the
// running state. The archive and shutdown therefore require a live update.
struct WaitProbe {
    env: TestEnv,
    observations: Receiver<Observation>,
    connections: Arc<AtomicUsize>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WaitProbe {
    fn new(daemon_socket: &Path) -> Self {
        let env = TestEnv::new();
        assert!(env.dir.path().is_absolute());
        fs::create_dir_all(env.paths.socket.parent().expect("socket dir")).expect("socket dir");
        let listener = StdListener::bind(&env.paths.socket).expect("bind wait probe");
        listener
            .set_nonblocking(true)
            .expect("nonblocking wait probe");
        let daemon_socket = daemon_socket.to_owned();
        let (observed, observations) = mpsc::channel();
        let (stop, stopped) = oneshot::channel();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        let thread = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("probe runtime")
                .block_on(async {
                    let listener = UnixListener::from_std(listener).expect("async wait probe");
                    tokio::select! {
                        result = async {
                            loop {
                                let (client, _) = listener.accept().await?;
                                accepted.fetch_add(1, Ordering::Relaxed);
                                let _ = observed.send(Observation::Connected);
                                tokio::spawn(relay(client, daemon_socket.clone(), observed.clone()));
                            }
                        } => { let _: std::io::Result<()> = result; }
                        _ = stopped => {}
                    }
                });
        });
        Self {
            env,
            observations,
            connections,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    fn wait_for_running(&self, agent_id: &Value) {
        let deadline = Instant::now() + WAIT;
        let mut subscribed = false;
        loop {
            let seen = self
                .observations
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("running snapshot from wait");
            match seen {
                Observation::Request(request)
                    if request["method"] == "subscribe"
                        && request["params"]["agent_id"] == *agent_id =>
                {
                    subscribed = true
                }
                Observation::Running(id) if subscribed && id == *agent_id => return,
                _ => {}
            }
        }
    }

    fn wait_for_subscription_close(&self, agent_id: &Value) {
        let deadline = Instant::now() + WAIT;
        loop {
            let observed = self
                .observations
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("cancelled subscription closes");
            if matches!(observed, Observation::SubscriptionClosed(id) if id == *agent_id) {
                return;
            }
        }
    }
}

impl Drop for WaitProbe {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("join wait probe");
        }
    }
}

enum Observation {
    Connected,
    Request(Value),
    Running(Value),
    SubscriptionClosed(Value),
}

async fn relay(
    client: UnixStream,
    daemon_socket: PathBuf,
    observed: mpsc::Sender<Observation>,
) -> std::io::Result<()> {
    let daemon = UnixStream::connect(daemon_socket).await?;
    let (caller, mut output) = client.into_split();
    let (replies, mut input) = daemon.into_split();
    let mut replies = AsyncBufReader::new(replies);
    let mut requests = AsyncBufReader::new(caller);
    let mut subscribed_agent = None;
    let result = tokio::select! {
        result = async {
            let mut line = Vec::new();
            while requests.read_until(b'\n', &mut line).await? != 0 {
                if let Ok(request) = serde_json::from_slice::<Value>(&line) {
                    if request["method"] == "subscribe" {
                        subscribed_agent = Some(request["params"]["agent_id"].clone());
                    }
                    let _ = observed.send(Observation::Request(request));
                }
                input.write_all(&line).await?;
                line.clear();
            }
            Ok(())
        } => result,
        result = async {
            let mut line = Vec::new();
            while replies.read_until(b'\n', &mut line).await? != 0 {
                output.write_all(&line).await?;
                if let Ok(response) = serde_json::from_slice::<Value>(&line)
                    && response["result"]["state"] == "running"
                {
                    let _ = observed.send(Observation::Running(response["result"]["id"].clone()));
                }
                line.clear();
            }
            Ok(())
        } => result,
    };
    if let Some(agent) = subscribed_agent {
        let _ = observed.send(Observation::SubscriptionClosed(agent));
    }
    result
}

#[test]
fn wait_agent_ends_on_daemon_stop_and_archive() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let probe = WaitProbe::new(&daemon.env.paths.socket);
    let mut mcp = Mcp::initialized(&probe.env, parent.as_str().expect("agent id"));
    let child = daemon.agent(Some(&parent), false);
    daemon.wait_for_event(&child, json!({"type":"state_changed","state":"running"}));
    let id = mcp.begin(
        "tools/call",
        json!({"name":"wait_agent","arguments":{"agent_id":child}}),
    );
    probe.wait_for_running(&child);
    daemon.rpc("agent.archive", json!({"id":child}));
    let archived = tool_json(&mcp.finish(id)["result"]);
    assert_eq!(archived["state"], "archived");
    assert_eq!(archived["timed_out"], false);

    let child = daemon.agent(Some(&parent), false);
    daemon.wait_for_event(&child, json!({"type":"state_changed","state":"running"}));
    let id = mcp.begin(
        "tools/call",
        json!({"name":"wait_agent","arguments":{"agent_id":child}}),
    );
    probe.wait_for_running(&child);
    assert_success(&daemon.env.run(&["daemon", "stop"]));
    assert_tool_error(&mcp.finish(id)["result"]);
}

#[test]
fn send_interrupt_archive_descendant() {
    let daemon = Daemon::new(|env| {
        fake_scenario(
            env,
            vec![
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"mcp-test-interrupt"}}),
                json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                json!({"capture":"interrupt","path":"/request_id"}),
                json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":"${interrupt}","response":{}}}}),
                json!({"expect_eof":true}),
            ],
        )
    });
    let root = daemon.agent(None, true);
    let child = daemon.agent(Some(&root), false);
    let mut mcp = daemon.mcp(&root);
    assert_eq!(
        tool_json(&mcp.call(
            "send_agent",
            json!({"agent_id":child,"text":"queued","behavior":"queue"})
        )),
        json!({})
    );
    assert_eq!(
        tool_json(&mcp.call("interrupt_agent", json!({"agent_id":child}))),
        json!({})
    );
    assert_eq!(daemon.get(&child)["state"], "idle");
    let tail = daemon.rpc("agent.events", json!({"agent_id":child,"tail":50}));
    assert!(
        tail["events"]
            .as_array()
            .expect("events")
            .iter()
            .any(|event| {
                event["kind"]
                    == json!({"type":"queue_discarded","text":"queued","behavior":"queue"})
            })
    );
    assert_eq!(
        tool_json(&mcp.call("archive_agent", json!({"agent_id":child}))),
        json!({})
    );
    assert_eq!(daemon.get(&child)["state"], "archived");
}

#[test]
fn list_agents_returns_only_descendants() {
    let daemon = Daemon::idle();
    let root = daemon.agent(None, true);
    let caller = daemon.agent(Some(&root), true);
    let _sibling = daemon.agent(Some(&root), false);
    let _unrelated = daemon.agent(None, false);
    let child = daemon.agent(Some(&caller), false);
    let grandchild = daemon.agent(Some(&child), false);
    daemon.rpc("agent.archive", json!({"id":child}));
    let probe = WaitProbe::new(&daemon.env.paths.socket);
    let mut mcp = Mcp::initialized(&probe.env, caller.as_str().expect("agent id"));
    let result = tool_json(&mcp.call("list_agents", json!({})));
    let requests: Vec<_> = probe
        .observations
        .try_iter()
        .filter_map(|event| match event {
            Observation::Request(request) => Some(request),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["method"], "hello");
    assert_eq!(requests[1]["method"], "agent.list");
    assert_eq!(requests[1]["params"]["descendants_of"], caller);
    assert_eq!(requests[1]["params"]["include_archived"], true);
    let agents = result["agents"].as_array().expect("agents");
    let ids: Vec<&Value> = agents.iter().map(|agent| &agent["agent_id"]).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&&child));
    assert!(ids.contains(&&grandchild));
    assert!(agents.contains(&json!({
        "agent_id": child, "state": "archived", "title": "test agent", "provider": "claude"
    })));
    assert_eq!(
        tool_json(&mcp.call("get_agent", json!({"agent_id":grandchild})))["title"],
        "test agent"
    );
}

#[test]
fn mcp_does_not_autostart_daemon() {
    let env = TestEnv::new();
    assert!(env.dir.path().is_absolute());
    let agent = dgc_protocol::ids::AgentId::generate();
    let mut mcp = Mcp::initialized(&env, agent.as_str());
    assert_tool_error(&mcp.call("list_agents", json!({})));
    assert!(!env.paths.socket.exists());
    assert!(env.lock_pid().is_none());
}

#[test]
fn stdout_carries_only_json_rpc() {
    let daemon = Daemon::new(|_| scenario("claude_permission"));
    let root = daemon.agent(None, true);
    let child = daemon.agent(Some(&root), false);
    let mut mcp = daemon.mcp(&root);
    mcp.raw(b"{bad JSON");
    assert_eq!(mcp.read()["error"]["code"], PARSE_ERROR);
    mcp.write(&json!([{"jsonrpc":"2.0","id":20,"method":"ping"}]));
    assert_eq!(mcp.read()["error"]["code"], INVALID_REQUEST);
    mcp.write(&json!({"jsonrpc":"2.0","id":null,"method":"ping"}));
    assert_eq!(mcp.read()["error"]["code"], INVALID_REQUEST);
    mcp.raw(b"{\r\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"ping\"}");
    assert_eq!(mcp.read()["error"]["code"], PARSE_ERROR);
    let waiting = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert_eq!(waiting["state"], "waiting_permission");
    assert_eq!(waiting["pending_permission"], true);
    assert_eq!(waiting["last_answer"], "");
    assert_tool_error(&mcp.call("create_agent", json!({"prompt":PRIVATE,"mode":PRIVATE})));

    // Give the server EOF and check for stray output through process exit.
    drop(mcp.input.take());
    assert!(matches!(
        mcp.lines.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(mcp.child.wait().expect("MCP exits on EOF").success());
    let mut stderr = String::new();
    use std::io::Read;
    mcp.child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(!stderr.contains(PRIVATE), "{stderr}");
}

#[test]
fn mcp_wait_authorizes_before_subscribing_and_reads_after_it() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let probe = WaitProbe::new(&daemon.env.paths.socket);
    let mut mcp = Mcp::initialized(&probe.env, parent.as_str().expect("agent id"));
    let result = tool_json(&mcp.call("wait_agent", json!({"agent_id":child,"timeout_secs":0})));
    assert_eq!(result["timed_out"], true);
    let order: Vec<_> = probe
        .observations
        .try_iter()
        .filter_map(|event| match event {
            Observation::Request(request) if request["method"] == "subscribe" => Some("subscribe"),
            Observation::Request(request)
                if request["method"] == "agent.get" && request["params"]["id"] == child =>
            {
                Some("get")
            }
            _ => None,
        })
        .collect();
    assert!(order.starts_with(&["get", "subscribe", "get"]), "{order:?}");
}

#[test]
fn mcp_wait_is_concurrent_and_can_be_cancelled() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let probe = WaitProbe::new(&daemon.env.paths.socket);
    let mut mcp = Mcp::initialized(&probe.env, parent.as_str().expect("agent id"));
    let wait_id = mcp.begin(
        "tools/call",
        json!({
            "name":"wait_agent","arguments":{"agent_id":child,"timeout_secs":u64::MAX}
        }),
    );
    probe.wait_for_running(&child);
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    mcp.write(
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{
            "requestId":wait_id,"reason":PRIVATE
        }}),
    );
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    probe.wait_for_subscription_close(&child);
    let result = tool_json(&mcp.call("get_agent", json!({"agent_id":child})));
    assert_eq!(result["state"], "running");
    daemon.rpc("agent.archive", json!({"id":child}));
    assert_eq!(
        tool_json(&mcp.call("get_agent", json!({"agent_id":child})))["state"],
        "archived"
    );
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
}

#[test]
fn mcp_concurrent_calls_are_capped() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    daemon.wait_for_event(&child, json!({"type":"state_changed","state":"running"}));
    let probe = WaitProbe::new(&daemon.env.paths.socket);
    let mut mcp = Mcp::initialized(&probe.env, parent.as_str().expect("agent id"));
    let params = json!({
        "name": "wait_agent",
        "arguments": {"agent_id": child, "timeout_secs": 300}
    });
    let waits: Vec<_> = (0..16)
        .map(|_| mcp.begin("tools/call", params.clone()))
        .collect();
    let deadline = Instant::now() + WAIT;
    let mut subscriptions = 0;
    let mut connections = 0;
    while subscriptions < waits.len() {
        match probe
            .observations
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("all admitted waits subscribe")
        {
            Observation::Connected => connections += 1,
            Observation::Request(request) if request["method"] == "subscribe" => subscriptions += 1,
            _ => {}
        }
    }
    assert_eq!(connections, 32);

    let excess: Vec<_> = (0..8)
        .map(|_| mcp.begin("tools/call", params.clone()))
        .collect();
    let ping = mcp.begin("ping", json!({}));
    let first_response = mcp.read();
    if first_response["id"] == ping {
        let deadline = Instant::now() + WAIT;
        while let Ok(observation) = probe
            .observations
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if matches!(observation, Observation::Connected) {
                connections += 1;
                if connections == 2 * (waits.len() + excess.len()) {
                    break;
                }
            }
        }
    }
    for (index, id) in excess.into_iter().enumerate() {
        let response = if index == 0 {
            first_response.clone()
        } else {
            mcp.read()
        };
        assert_eq!(
            response,
            json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32000, "message": "too many concurrent tool calls"}
            }),
            "observed daemon connections: {connections}"
        );
    }
    assert_eq!(mcp.finish(ping)["result"], json!({}));
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    assert_eq!(probe.connections.load(Ordering::Relaxed), 32);

    mcp.write(
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{
            "requestId": waits[0]
        }}),
    );
    probe.wait_for_subscription_close(&child);
    let result = tool_json(&mcp.call("get_agent", json!({"agent_id": child})));
    assert_eq!(result["state"], "running");
    // This round-trip uses the daemon, and only its own connection is new.
    assert_eq!(probe.connections.load(Ordering::Relaxed), 33);
    for _ in 0..2 {
        let result =
            tool_json(&mcp.call("wait_agent", json!({"agent_id": child,"timeout_secs": 0})));
        assert_eq!(result["timed_out"], true);
    }
}

#[test]
fn mcp_eof_cancels_pending_wait() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let probe = WaitProbe::new(&daemon.env.paths.socket);
    let mut mcp = Mcp::initialized(&probe.env, parent.as_str().expect("agent id"));
    mcp.begin(
        "tools/call",
        json!({
            "name":"wait_agent","arguments":{"agent_id":child,"timeout_secs":300}
        }),
    );
    probe.wait_for_running(&child);
    drop(mcp.input.take());
    assert!(matches!(
        mcp.lines.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(mcp.child.wait().expect("MCP exits on EOF").success());
    assert_eq!(daemon.get(&child)["state"], "running");
}

#[test]
fn mcp_recovers_from_oversized_and_unterminated_frames() {
    let env = TestEnv::new();
    let agent = dgc_protocol::ids::AgentId::generate();
    let mut mcp = Mcp::initialized(&env, agent.as_str());
    let limit = dgc_protocol::MAX_MESSAGE_BYTES;
    let mut frame = vec![b' '; limit * 3];
    let embedded_request = br#"{"jsonrpc":"2.0","id":"embedded","method":"ping"}"#;
    frame.extend_from_slice(embedded_request);
    mcp.raw(&frame);
    let response = mcp.read();
    assert_eq!(response["error"]["code"], PARSE_ERROR);
    assert_eq!(response["id"], Value::Null);
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    mcp.input
        .as_mut()
        .expect("stdin")
        .write_all(embedded_request)
        .expect("write partial frame");
    drop(mcp.input.take());
    let response = mcp.read();
    assert_eq!(response["error"]["code"], PARSE_ERROR);
    assert_eq!(response["id"], Value::Null);
    assert!(matches!(
        mcp.lines.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(
        mcp.child
            .wait()
            .expect("MCP exits after parse error")
            .success()
    );
}

#[test]
fn malformed_tools_call_uses_json_rpc_error() {
    let env = TestEnv::new();
    let agent = dgc_protocol::ids::AgentId::generate();
    let mut mcp = Mcp::initialized(&env, agent.as_str());
    for params in [
        json!({"name":PRIVATE}),
        json!({}),
        json!({"name":42}),
        json!({"name":"list_agents","arguments":null}),
        json!({"name":"list_agents","arguments":[]}),
    ] {
        let response = mcp.request("tools/call", params);
        assert_eq!(response["error"]["code"], INVALID_PARAMS, "{response}");
        assert!(!response.to_string().contains(PRIVATE));
    }
}

#[test]
fn mcp_reads_last_answer_across_event_pages() {
    // Both turns exceed the daemon's page budget. The second stays in progress.
    let block = "x".repeat(160 * 1024);
    let daemon = Daemon::new(|env| {
        let mut steps = vec![
            json!({"expect":{"type":"user"}}),
            json!({"send":{"type":"system","subtype":"init","session_id":"mcp-test-long"}}),
            assistant_text("beginning of completed answer"),
        ];
        steps.extend((0..6).map(|_| assistant_text(&block)));
        steps.extend([
            json!({"send":{"type":"result","subtype":"success","is_error":false,"session_id":"mcp-test-long"}}),
            json!({"expect":{"type":"user"}}),
        ]);
        steps.extend((0..6).map(|_| assistant_text(&block)));
        steps.push(assistant_text("unfinished marker"));
        steps.push(json!({"expect_eof":true}));
        fake_scenario(env, steps)
    });
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let first = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    let expected = format!("beginning of completed answer\n{block}");
    assert_eq!(first["last_answer"], &expected[..16 * 1024]);
    tool_json(&mcp.call("send_agent", json!({"agent_id":child,"text":"next"})));
    daemon.wait_for_event(
        &child,
        json!({"type":"assistant_text","text":"unfinished marker","final":true}),
    );
    let second = tool_json(&mcp.call("get_agent", json!({"agent_id":child})));
    assert_eq!(second["state"], "running");
    assert_eq!(second["last_answer"], first["last_answer"]);
}

#[test]
fn mcp_skips_completed_turn_with_error_before_tail_page() {
    let chunk = "failed output".repeat(13 * 1024);
    let daemon = Daemon::new(|env| {
        let success = json!({
            "send":{"type":"result","subtype":"success","is_error":false,"session_id":"mcp-test-before-error"}
        });
        let mut steps = vec![
            json!({"expect":{"type":"user"}}),
            json!({"send":{"type":"system","subtype":"init","session_id":"mcp-test-before-error"}}),
            assistant_text("previous clean answer"),
            success.clone(),
            json!({"expect":{"type":"user"}}),
            json!({"send":{"type":"assistant","is_api_error_message":true,"error":"synthetic error before long output"}}),
        ];
        steps.extend((0..6).map(|_| assistant_text(&chunk)));
        steps.push(success);
        steps.push(json!({"expect_eof":true}));
        fake_scenario(env, steps)
    });
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let first = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert_eq!(first["last_answer"], "previous clean answer");
    tool_json(&mcp.call("send_agent", json!({"agent_id":child,"text":"next"})));
    let result = tool_json(&mcp.call("wait_agent", json!({"agent_id":child})));
    assert_eq!(result["state"], "idle");
    assert_eq!(result["last_answer"], "previous clean answer");
    let tail = daemon.rpc("agent.events", json!({"agent_id":child,"tail":1000}));
    assert!(
        !tail["events"]
            .as_array()
            .expect("tail")
            .iter()
            .any(|event| event["kind"]["type"] == "error")
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const UNREGISTERED_METHOD: &str = "test.unregistered";

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn with_socket_auth_runtime<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async { tokio::time::timeout(WAIT, future).await })
        .expect("socket authorization RPC deadline")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn assert_supervised_context(paths: &DaemonPaths, create_denial: &str) {
    use dgc_client::ClientError;
    use dgc_protocol::ids::{PermissionId, WorkspaceId};
    use dgc_protocol::methods::*;
    use dgc_protocol::rpc::FORBIDDEN;

    const DENIAL: &str = "not allowed from a supervised agent's process";
    let mut client = Client::connect(paths).await.expect("test daemon");
    let status: DaemonStatus = client
        .call(DAEMON_STATUS, &json!({}))
        .await
        .expect("status");
    assert_eq!(status.pid, client.daemon_pid());
    let workspace_id = WorkspaceId::generate();

    for (method, params) in [
        (UNREGISTERED_METHOD, json!({})),
        (
            PERMISSION_RESPOND,
            json!({"id":PermissionId::generate(), "decision":"allow"}),
        ),
        (
            SCRIPT_TRUST,
            json!({"workspace_id":workspace_id, "expected_content":"{}"}),
        ),
        (
            SCRIPT_START,
            json!({"workspace_id":workspace_id, "name":"dev"}),
        ),
        (
            AGENT_CREATE,
            json!({
                "workspace_id": workspace_id, "title":"test", "initial_prompt":"test",
                "provider":"claude", "mode":"bypassPermissions"
            }),
        ),
        (DAEMON_SHUTDOWN, json!({})),
    ] {
        let error = client
            .call::<_, Value>(method, &params)
            .await
            .expect_err(method);
        let ClientError::Rpc(error) = error else {
            panic!("{method} returned {error:?}");
        };
        assert_eq!(error.code, FORBIDDEN, "{method}: {error:?}");
        let expected = if method == AGENT_CREATE {
            create_denial
        } else {
            DENIAL
        };
        assert_eq!(error.message, expected, "{method}");
    }

    let after: DaemonStatus = client
        .call(DAEMON_STATUS, &json!({}))
        .await
        .expect("status after denials");
    assert_eq!(after.pid, status.pid);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fixture_enabled(marker: &str) -> bool {
    let enabled = std::env::var_os(marker).as_deref() == Some(std::ffi::OsStr::new("1"));
    if !enabled {
        eprintln!("skipping fixture: {marker} is set by its parent test");
    }
    enabled
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_managed_fixture(name: &str, test: impl FnOnce(&DaemonPaths) -> Value) {
    let root = PathBuf::from(std::env::var_os("DGC_STATE_ROOT").expect("test DGC_STATE_ROOT"));
    assert!(root.is_absolute());
    let paths = DaemonPaths::under(&root);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&paths)));
    let result = match &outcome {
        Ok(value) => json!({"result": value}),
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied());
            json!({"error":message.unwrap_or("fixture panicked")})
        }
    };
    let mut file =
        tempfile::NamedTempFile::new_in(&paths.state_dir).expect("fixture temporary file");
    serde_json::to_writer(&mut file, &result).expect("write fixture result");
    file.persist(paths.state_dir.join(name))
        .expect("publish fixture result");
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "launched by the managed fake Claude wrapper"]
fn managed_mcp_provider_fixture() {
    if !fixture_enabled("DGC_TEST_MANAGED_MCP") {
        return;
    }
    run_managed_fixture("managed-mcp.json", |paths| {
        let config: Value = serde_json::from_str(
            &std::env::var("DGC_TEST_MCP_CONFIG").expect("daemon's --mcp-config"),
        )
        .expect("MCP config JSON");
        let server = &config["mcpServers"]["dgc"];
        let mut command = Command::new(server["command"].as_str().expect("MCP executable"));
        for argument in server["args"].as_array().expect("MCP args") {
            command.arg(argument.as_str().expect("MCP argument"));
        }
        for (name, value) in server["env"].as_object().expect("MCP environment") {
            command.env(name, value.as_str().expect("MCP environment value"));
        }
        let mut mcp = Mcp::start_command(command);
        mcp.initialize_latest();
        let child = tool_json(&mcp.call("create_agent", json!({"prompt":"child"})));
        let id = &child["agent_id"];
        let waited = tool_json(&mcp.call("wait_agent", json!({"agent_id":id, "timeout_secs":10})));
        assert_eq!(waited["state"], "idle");
        assert_eq!(waited["timed_out"], false);
        let get = |mcp: &mut Mcp| tool_json(&mcp.call("get_agent", json!({"agent_id":id})));
        assert_eq!(get(&mut mcp)["last_answer"], "pong");
        let listed = tool_json(&mcp.call("list_agents", json!({})));
        assert_eq!(
            listed,
            json!({"agents":[{"agent_id":id, "state":"idle", "title":"child", "provider":"claude"}]})
        );
        assert_eq!(
            tool_json(&mcp.call("send_agent", json!({"agent_id":id,"text":"next"}))),
            json!({})
        );
        assert_eq!(get(&mut mcp)["state"], "running");
        assert_eq!(
            tool_json(&mcp.call("interrupt_agent", json!({"agent_id":id}))),
            json!({})
        );
        assert_eq!(get(&mut mcp)["state"], "idle");
        assert_eq!(
            tool_json(&mcp.call("archive_agent", json!({"agent_id":id}))),
            json!({})
        );
        assert_eq!(get(&mut mcp)["state"], "archived");
        with_socket_auth_runtime(assert_supervised_context(
            paths,
            "agent creation requires the calling agent as parent and no profile",
        ));
        id.clone()
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "launched by the daemon-adopted fake provider subprocess"]
fn managed_orphan_status_fixture() {
    if !fixture_enabled("DGC_TEST_MANAGED_ORPHAN") {
        return;
    }
    // SAFETY: both calls read the calling process's identity.
    assert_eq!(unsafe { libc::getsid(0) }, unsafe { libc::getpid() });
    run_managed_fixture("managed-orphan.json", |paths| {
        with_socket_auth_runtime(assert_supervised_context(
            paths,
            "not allowed from a supervised agent's process",
        ));
        Value::Null
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_fixture_file(path: &Path, wait: Duration) -> String {
    let deadline = Instant::now() + wait;
    loop {
        match fs::read_to_string(path) {
            Ok(value) => return value,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("fixture did not publish {}: {error}", path.display()),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn managed_fixture_result(daemon: &Daemon, name: &str, wait: Duration) -> Value {
    let result: Value = serde_json::from_str(&wait_for_fixture_file(
        &daemon.env.paths.state_dir.join(name),
        wait,
    ))
    .expect("fixture result JSON");
    assert!(result.get("error").is_none(), "{name}: {}", result["error"]);
    result["result"].clone()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn managed_claude(env: &TestEnv, child_scenario: Option<&Path>, hook: &str) -> PathBuf {
    fn quote(path: &Path) -> String {
        format!(
            "'{}'",
            path.to_str()
                .expect("fixture path")
                .replace('\'', "'\"'\"'")
        )
    }
    let wrapper = env.dir.path().join("claude");
    let executable = quote(&std::env::current_exe().expect("test executable"));
    let fake = quote(&common::fake_provider());
    let scenario = quote(&scenario("claude_turn"));
    let child_scenario = child_scenario.map_or_else(|| scenario.clone(), quote);
    write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nset -eu\n\
         if [ \"$1\" = --version ]; then echo '{CLAUDE_VERSION}'; exit 0; fi\n\
         fixture={executable}\n\
         state=\"$DGC_STATE_ROOT/state\"\n\
         replay={scenario}\n\
         child_replay={child_scenario}\n\
         {hook}\n\
         DGC_FAKE_TIMEOUT_MS=60000 exec {fake} \"$replay\" \"$@\"\n"
        ),
        0o700,
    );
    wrapper
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn socket_auth_managed_mcp_can_create_and_wait_for_its_child() {
    let daemon = Daemon::with_claude(|env| {
        // Synthetic: complete the first turn and hold the second for interrupt.
        let child_scenario = fake_scenario(
            env,
            vec![
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"managed-child"}}),
                assistant_text("pong"),
                json!({"send":{"type":"result","subtype":"success","is_error":false,"session_id":"managed-child"}}),
                json!({"expect":{"type":"user"}}),
                json!({"send":{"type":"system","subtype":"init","session_id":"managed-child"}}),
                json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                json!({"capture":"interrupt","path":"/request_id"}),
                json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":"${interrupt}","response":{}}}}),
                json!({"expect_eof":true}),
            ],
        );
        managed_claude(
            env,
            Some(&child_scenario),
            r#"
        regular_replay="$replay"
        replay="$child_replay"
        previous=
        for argument do
            if [ "$previous" = --mcp-config ]; then
                DGC_TEST_MANAGED_MCP=1 DGC_TEST_MCP_CONFIG="$argument" "$fixture" --ignored --exact managed_mcp_provider_fixture \
                    >"$state/managed-mcp.log" 2>&1
                replay="$regular_replay"
                break
            fi
            previous="$argument"
        done
    "#,
        )
    });
    let parent = daemon.agent(None, true);
    let child_id = managed_fixture_result(&daemon, "managed-mcp.json", Duration::from_secs(60));
    assert_eq!(daemon.get(&child_id)["parent_id"], parent);
}

#[cfg(target_os = "linux")]
#[test]
fn socket_auth_daemon_adopts_and_reaps_an_orphan() {
    use std::os::unix::ffi::OsStrExt;

    let daemon = Daemon::with_claude(|env| {
        managed_claude(
            env,
            None,
            r#"
        orphan=$(/bin/sh -c '
            (
                read -r release <"$1/release-orphan" || exit
                [ "$release" = release ] || exit
                DGC_TEST_MANAGED_ORPHAN=1 exec setsid "$2" --ignored --exact managed_orphan_status_fixture
            ) </dev/null >"$1/managed-orphan.log" 2>&1 &
            echo "$!"
        ' sh "$state" "$fixture")
        printf '%s %s\n' "$$" "$orphan" >"$state/orphan-pids.tmp"
        mv "$state/orphan-pids.tmp" "$state/orphan-pids"
    "#,
        )
    });
    let state = &daemon.env.paths.state_dir;
    let fifo = state.join("release-orphan");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("FIFO path");
    // SAFETY: path is a live, NUL-terminated pathname in the test state directory.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    // Opening both ends avoids blocking while the wrapper has yet to open
    // its end. Closing this handle on failure also releases a blocked read.
    let mut release = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fifo)
        .expect("open FIFO");
    let daemon_pid = daemon.rpc("daemon.status", json!({}))["pid"]
        .as_u64()
        .expect("daemon pid");
    daemon.agent(None, false);
    let pids = wait_for_fixture_file(&state.join("orphan-pids"), WAIT);
    let mut pids = pids
        .split_whitespace()
        .map(|pid| pid.parse::<u64>().expect("fixture pid"));
    let provider = pids.next().expect("provider PID");
    let orphan = pids.next().expect("orphan PID");
    let orphan_status = format!("/proc/{orphan}/status");
    let status = fs::read_to_string(&orphan_status).expect("orphan status");
    assert_eq!(
        status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .expect("orphan PPid")
            .trim()
            .parse::<u64>()
            .expect("numeric PPid"),
        daemon_pid
    );

    writeln!(release, "release").expect("release orphan");
    let deadline = Instant::now() + WAIT;
    loop {
        match fs::read_to_string(&orphan_status) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Ok(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            result => panic!("orphan was not reaped: {result:?}"),
        }
    }
    let children = linux_children(i32::try_from(daemon_pid).expect("daemon PID"));
    assert_eq!(
        children,
        [i32::try_from(provider).expect("provider PID")],
        "children: {children:?}"
    );
    managed_fixture_result(&daemon, "managed-orphan.json", WAIT);
    with_socket_auth_runtime(async {
        let mut client = Client::connect(&daemon.env.paths)
            .await
            .expect("user connection");
        let error = client
            .call::<_, Value>(UNREGISTERED_METHOD, &json!({}))
            .await
            .expect_err("unknown method");
        assert!(
            matches!(error, dgc_client::ClientError::Rpc(error) if error.code == METHOD_NOT_FOUND)
        );
    });
    assert_success(&daemon.env.run(&["daemon", "stop"]));
}

#[cfg(target_os = "linux")]
fn linux_children(parent: libc::pid_t) -> Vec<libc::pid_t> {
    let mut children = Vec::new();
    for task in fs::read_dir(format!("/proc/{parent}/task")).expect("process tasks") {
        let path = task.expect("process task").path().join("children");
        match fs::read_to_string(path) {
            Ok(pids) => children.extend(
                pids.split_whitespace()
                    .map(|pid| pid.parse::<libc::pid_t>().expect("child PID")),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("task children: {error}"),
        }
    }
    children
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct FixtureProcess {
    parent: libc::pid_t,
    session: libc::pid_t,
    start: u64,
    zombie: bool,
}

#[cfg(target_os = "linux")]
fn fixture_process(pid: libc::pid_t) -> Option<FixtureProcess> {
    let stat = match fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("process {pid}: {error}"),
    };
    let end = stat
        .iter()
        .rposition(|&byte| byte == b')')
        .expect("stat name");
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .expect("stat fields")
        .split_whitespace();
    let zombie = matches!(fields.next().expect("status"), "Z" | "X" | "x");
    let parent = fields.next().expect("PPid").parse().expect("numeric PPid");
    let session = fields
        .nth(1)
        .expect("session")
        .parse()
        .expect("numeric session");
    let start = fields
        .nth(15)
        .expect("start time")
        .parse()
        .expect("numeric start time");
    Some(FixtureProcess {
        parent,
        session,
        start,
        zombie,
    })
}

#[cfg(target_os = "linux")]
#[test]
fn socket_auth_daemon_shutdown_kills_a_live_orphan() {
    run_orphan_shutdown_fixture("live-orphan");
}

#[cfg(target_os = "linux")]
#[test]
fn socket_auth_daemon_shutdown_aborts_stuck_actor_before_reaping() {
    run_orphan_shutdown_fixture("stuck-actor");
}

#[cfg(target_os = "linux")]
#[test]
fn socket_auth_daemon_shutdown_preserves_inherited_child() {
    run_orphan_shutdown_fixture("inherited-child");
}

#[cfg(target_os = "linux")]
fn run_orphan_shutdown_fixture(case: &str) {
    let output = Command::new(std::env::current_exe().expect("test executable"))
        .env("DGC_TEST_ORPHAN_SHUTDOWN", "1")
        .env("DGC_TEST_ORPHAN_SHUTDOWN_CASE", case)
        .args(["--ignored", "--exact", "orphan_shutdown_test_fixture"])
        .output()
        .expect("run isolated shutdown test");
    assert_success(&output);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "isolates the cleanup subreaper from the rest of the test suite"]
fn orphan_shutdown_test_fixture() {
    if !fixture_enabled("DGC_TEST_ORPHAN_SHUTDOWN") {
        return;
    }
    // SAFETY: this is a dedicated test process with no other test workloads.
    assert_eq!(
        unsafe {
            libc::prctl(
                libc::PR_SET_CHILD_SUBREAPER,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        },
        0
    );
    let result = std::panic::catch_unwind(|| {
        match std::env::var("DGC_TEST_ORPHAN_SHUTDOWN_CASE").as_deref() {
            Ok("live-orphan") => assert_provider_descendant_stopped(false),
            Ok("stuck-actor") => assert_provider_descendant_stopped(true),
            Ok("inherited-child") => assert_inherited_child_survives(),
            _ => panic!("unknown orphan shutdown fixture"),
        }
    });

    // TestEnv has already stopped its daemon. On a regression, this fixture
    // adopts the survivor and can clean it up even while unwinding a failure.
    let this_pid = std::process::id() as libc::pid_t;
    let deadline = Instant::now() + WAIT;
    loop {
        let children = linux_children(this_pid);
        if children.is_empty() {
            break;
        }
        for pid in children {
            if pid > 0 && fixture_process(pid).is_some_and(|info| info.parent == this_pid) {
                // SAFETY: only our test's children, with no competing waiter.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
                }
            }
        }
        assert!(Instant::now() < deadline, "fixture cleanup deadline");
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(target_os = "linux")]
fn assert_provider_descendant_stopped(stuck_actor: bool) {
    let daemon = Daemon::with_claude(|env| {
        if stuck_actor {
            // Synthetic: consume the interrupt but leave it unacknowledged.
            let stalled = fake_scenario(
                env,
                vec![
                    json!({"expect":{"type":"user"}}),
                    json!({"send":{"type":"system","subtype":"init","session_id":"stalled"}}),
                    json!({"expect":{"type":"control_request","request":{"subtype":"interrupt"}}}),
                    json!({"stderr":"interrupt received"}),
                    json!({"expect_eof":true}),
                ],
            );
            managed_claude(
                env,
                Some(&stalled),
                r#"
                setsid /bin/sleep 60 </dev/null >/dev/null 2>&1 &
                printf '%s\n' "$!" >"$state/live-orphan.tmp"
                mv "$state/live-orphan.tmp" "$state/live-orphan"
                replay="$child_replay"
                exec 2>"$state/stalled-provider.log"
            "#,
            )
        } else {
            managed_claude(
                env,
                None,
                r#"
                orphan=$(/bin/sh -c 'setsid /bin/sleep 60 </dev/null >/dev/null 2>&1 & echo "$!"')
                printf '%s\n' "$orphan" >"$state/live-orphan.tmp"
                mv "$state/live-orphan.tmp" "$state/live-orphan"
            "#,
            )
        }
    });
    let daemon_pid = daemon.env.lock_pid().expect("daemon PID");
    let agent = daemon.agent(None, false);
    let orphan: libc::pid_t =
        wait_for_fixture_file(&daemon.env.paths.state_dir.join("live-orphan"), WAIT)
            .trim()
            .parse()
            .expect("orphan PID");
    let deadline = Instant::now() + WAIT;
    let before = loop {
        let info = fixture_process(orphan).expect("living descendant");
        let expected_parent = if stuck_actor {
            fixture_process(info.parent).is_some_and(|parent| parent.parent == daemon_pid)
        } else {
            info.parent == daemon_pid
        };
        if expected_parent && info.session == orphan && !info.zombie {
            break info;
        }
        assert!(
            Instant::now() < deadline,
            "fixture not in its own session with the expected parent: {info:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let stop = if stuck_actor {
        std::thread::scope(|scope| {
            let interrupt = scope.spawn(|| {
                daemon
                    .env
                    .run(&["interrupt", agent.as_str().expect("agent ID")])
            });
            let deadline = Instant::now() + WAIT;
            let marker = daemon.env.paths.state_dir.join("stalled-provider.log");
            loop {
                if fs::read_to_string(&marker).is_ok_and(|log| log.contains("interrupt received")) {
                    break;
                }
                assert!(
                    !interrupt.is_finished() && Instant::now() < deadline,
                    "provider did not receive interrupt"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let stop = daemon.env.run(&["daemon", "stop"]);
            let _ = interrupt.join().expect("interrupt client exits");
            stop
        })
    } else {
        daemon.env.run(&["daemon", "stop"])
    };
    // An old `daemon stop` could time out before a wedged daemon finished.
    // Observe its actual exit before testing whether the descendant survived.
    let deadline = Instant::now() + WAIT;
    while fixture_process(daemon_pid).is_some_and(|info| !info.zombie) {
        assert!(Instant::now() < deadline, "daemon did not exit after stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = fixture_process(orphan);
    assert!(
        !after
            .as_ref()
            .is_some_and(|info| info.start == before.start),
        "orphan {orphan} survived graceful shutdown: {after:?}"
    );
    if stuck_actor {
        assert!(
            fixture_process(before.parent).is_none(),
            "provider should have been reaped"
        );
    }
    assert_success(&stop);
}

#[cfg(target_os = "linux")]
fn assert_inherited_child_survives() {
    let env = TestEnv::new();
    let child_pid = env.dir.path().join("inherited-pid");
    let mut foreground = common::unsupervised_command("/bin/sh")
        .args([
            "-c",
            r#"
            /bin/sleep 60 </dev/null >/dev/null 2>&1 &
            printf '%s\n' "$!" >"$1.tmp"
            mv "$1.tmp" "$1"
            exec "$2" daemon run
        "#,
            "fixture",
        ])
        .arg(&child_pid)
        .arg(env!("CARGO_BIN_EXE_dgc"))
        .env("DGC_STATE_ROOT", env.dir.path())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn foreground daemon");
    let daemon = i32::try_from(foreground.id()).expect("daemon PID");
    let pid = wait_for_fixture_file(&child_pid, WAIT)
        .trim()
        .parse()
        .expect("inherited PID");
    let before = fixture_process(pid).expect("live inherited child");
    assert_eq!(before.parent, daemon);
    let deadline = Instant::now() + WAIT;
    while !env.paths.socket.exists() {
        assert!(
            foreground.try_wait().expect("poll daemon").is_none() && Instant::now() < deadline,
            "foreground daemon did not bind"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_success(&env.run(&["daemon", "stop"]));
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = foreground.try_wait().expect("poll foreground daemon") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = foreground.kill();
            let _ = foreground.wait();
            panic!("foreground daemon did not exit after stop");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    let after = fixture_process(pid);
    assert!(
        after
            .as_ref()
            .is_some_and(|info| info.start == before.start && !info.zombie),
        "inherited child {pid} was terminated: {after:?}"
    );
}

#[test]
fn wait_agents_enforces_scope_and_reports_turns_in_order() {
    let daemon = Daemon::idle();
    let parent = daemon.agent(None, true);
    let one = daemon.agent(Some(&parent), false);
    let two = daemon.agent(Some(&parent), false);
    let unrelated = daemon.agent(None, false);
    let mut mcp = daemon.mcp(&parent);
    let r = tool_json(&mcp.call("wait_agents", json!({"agent_ids":[two,one]})));
    assert_eq!(r["timed_out"], false);
    assert_eq!(r["agents"][0]["agent_id"], two);
    assert_eq!(r["agents"][1]["agent_id"], one);
    for child in r["agents"].as_array().unwrap() {
        assert_eq!(child["latest_outcome"], "succeeded");
        assert!(child["latest_turn_id"].is_string());
        assert_eq!(child["latest_turn_id"], child["last_answer_turn_id"]);
    }
    for args in [
        json!({"agent_ids":[one,unrelated],"mode":"any"}),
        json!({"agent_ids":[one,one]}),
        json!({"agent_ids":[]}),
        json!({"agent_ids":[one],"mode":"bad"}),
    ] {
        assert_tool_error(&mcp.call("wait_agents", args));
    }
}

#[test]
fn wait_agents_any_and_all_share_a_deadline() {
    let daemon = Daemon::running();
    let parent = daemon.agent(None, true);
    let one = daemon.agent(Some(&parent), false);
    let two = daemon.agent(Some(&parent), false);
    daemon.wait_for_event(&two, json!({"type":"state_changed","state":"running"}));
    let mut mcp = daemon.mcp(&parent);
    tool_json(&mcp.call("archive_agent", json!({"agent_id":one})));
    for (mode, timed_out) in [("all", true), ("any", false)] {
        let r = tool_json(&mcp.call(
            "wait_agents",
            json!({"agent_ids":[one,two],"mode":mode,"timeout_secs":0}),
        ));
        assert_eq!(r["timed_out"], timed_out);
        assert_eq!(r["agents"][1]["state"], "running");
        assert_eq!(r["agents"][1]["latest_outcome"], Value::Null);
    }
}

#[test]
fn wait_agents_returns_pending_permission_without_answering() {
    let daemon = Daemon::new(|_| scenario("claude_permission"));
    let parent = daemon.agent(None, true);
    let child = daemon.agent(Some(&parent), false);
    let mut mcp = daemon.mcp(&parent);
    let r = tool_json(&mcp.call("wait_agents", json!({"agent_ids":[child],"timeout_secs":3})));
    assert_eq!(r["agents"][0]["pending_permission"], true);
    assert_eq!(r["timed_out"], false);
    assert_eq!(daemon.get(&child)["state"], "waiting_permission");
}
