//! AgentManager state machine driven through an in-test scripted provider.
//!
//! The test plays the provider: every started session is handed to the test,
//! which decides when the "provider" emits events and observes which session
//! methods the manager called.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::future::{Future, poll_fn};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::pin::{Pin, pin};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use dgc_daemon::agent::{AgentError, AgentManager, CreateOptions, ProviderTimeouts};
use dgc_daemon::config::{DaemonConfig, ProfileConfig};
use dgc_daemon::events_log::EventLog;
use dgc_daemon::paths::DaemonPaths;
use dgc_daemon::process::{ChildIo, ChildProcess, ChildSpec, LineEvent};
use dgc_daemon::provider::{
    AgentSpec, BoxFut, PermissionResponse, ProviderAdapter, ProviderError, ProviderEvent,
    ProviderSession,
};
use dgc_daemon::script::ScriptManager;
use dgc_daemon::store::Store;
use dgc_daemon::workspace::WorkspaceManager;
use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::{AgentId, PermissionId, ProjectId, WorkspaceId};
use dgc_protocol::methods::{
    AgentCreateParams, AgentEventsParams, AgentSendParams, MAX_EVENTS_PAGE_BYTES,
    PermissionRespondParams,
};
use dgc_protocol::model::{
    Agent, AgentState, Decision, Isolation, PendingPermission, PermissionKind, ProviderKind,
    Resolution, SendBehavior, SendOutcome, Workspace, WorkspaceState,
};
use tempfile::{TempDir, tempdir};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
/// Provider call bounds used by every test manager.
const TEST_PROVIDER_TIMEOUT: Duration = Duration::from_millis(300);

/// What the manager asked a scripted session to do.
#[derive(Debug, Clone, PartialEq)]
enum Call {
    SendUser(String),
    Steer(String),
    Interrupt,
    Respond(String, Decision),
    Shutdown,
}

/// The test's end of one started session.
struct SessionHandle {
    next_send_error: Arc<Mutex<Option<oneshot::Receiver<ProviderError>>>>,
    turn: Arc<Mutex<Option<dgc_protocol::ids::TurnId>>>,
    spec: AgentSpec,
    events: mpsc::Sender<ProviderEvent>,
    calls: mpsc::UnboundedReceiver<Call>,
    /// Events the session emits from inside `interrupt`, before it returns
    /// (a provider finishing the turn just as the interrupt arrives).
    interrupt_emits: Arc<Mutex<Vec<ProviderEvent>>>,
    fake_child: Option<(u32, ChildIo)>,
}

impl SessionHandle {
    /// Hold the next send in flight until the test chooses its failure.
    fn delay_next_send(&self) -> oneshot::Sender<ProviderError> {
        let (tx, rx) = oneshot::channel();
        *self.next_send_error.lock().unwrap() = Some(rx);
        tx
    }

    async fn emit(&self, mut event: ProviderEvent) {
        if let ProviderEvent::TurnCompleted { turn_id, .. } = &mut event
            && turn_id.is_none()
        {
            *turn_id = self.turn.lock().unwrap().clone();
        }
        self.events.send(event).await.expect("session alive");
    }

    async fn next_call(&mut self) -> Call {
        timeout(WAIT, self.calls.recv())
            .await
            .expect("timed out waiting for a session call")
            .expect("session dropped")
    }

    fn assert_no_call(&mut self) {
        match self.calls.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) => {}
            other => panic!("unexpected call {other:?}"),
        }
    }
}

struct ScriptedAdapter {
    fault_dir: Option<std::path::PathBuf>,
    steer_supported: bool,
    fail_start: bool,
    start_hangs: bool,
    interrupt_hangs: bool,
    shutdown_fails: bool,
    fake_child: bool,
    sessions: mpsc::UnboundedSender<SessionHandle>,
}

impl ProviderAdapter for ScriptedAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    fn validate_mode(&self, mode: Option<&str>) -> Result<bool, String> {
        match mode {
            None | Some("workspace-write") => Ok(false),
            Some("full-access") => Ok(true),
            Some(other) => Err(format!("unknown mode {other}")),
        }
    }

    fn start(
        &self,
        spec: AgentSpec,
    ) -> BoxFut<'_, Result<Box<dyn ProviderSession>, ProviderError>> {
        Box::pin(async move {
            if self.fail_start {
                return Err(ProviderError::Spawn("scripted start failure".to_owned()));
            }
            if self.start_hangs {
                std::future::pending::<()>().await;
            }
            let (events_tx, events_rx) = mpsc::channel(4096);
            let (calls_tx, calls_rx) = mpsc::unbounded_channel();
            let interrupt_emits = Arc::new(Mutex::new(Vec::new()));
            let (process, fake_child) = if self.fake_child {
                let scenario = spec.cwd.join("actor-panic.jsonl");
                std::fs::write(
                    &scenario,
                    "// synthetic: announce readiness, then wait with stdin open\n{\"send\":\"ready\"}\n",
                )
                .expect("write fake provider scenario");
                let (process, io) = ChildProcess::spawn(ChildSpec {
                    program: env!("CARGO_BIN_EXE_dgc-fake-provider").into(),
                    args: vec![scenario.display().to_string()],
                    cwd: spec.cwd.clone(),
                })
                .expect("spawn fake provider");
                let pid = process.pid().expect("fake provider pid");
                (Some(process), Some((pid, io)))
            } else {
                (None, None)
            };
            let turn = Arc::new(Mutex::new(None));
            let next_send_error = Arc::new(Mutex::new(None));
            self.sessions
                .send(SessionHandle {
                    next_send_error: next_send_error.clone(),
                    turn: turn.clone(),
                    spec,
                    events: events_tx.clone(),
                    calls: calls_rx,
                    interrupt_emits: Arc::clone(&interrupt_emits),
                    fake_child,
                })
                .map_err(|_| ProviderError::Spawn("test gone".to_owned()))?;
            Ok(Box::new(ScriptedSession {
                next_send_error,
                fault_dir: self.fault_dir.clone(),
                turn,
                steer_supported: self.steer_supported,
                interrupt_hangs: self.interrupt_hangs,
                shutdown_fails: self.shutdown_fails,
                events: events_rx,
                events_tx,
                interrupt_emits,
                calls: calls_tx,
                _process: process,
            }) as Box<dyn ProviderSession>)
        })
    }
}

struct ScriptedSession {
    next_send_error: Arc<Mutex<Option<oneshot::Receiver<ProviderError>>>>,
    fault_dir: Option<std::path::PathBuf>,
    turn: Arc<Mutex<Option<dgc_protocol::ids::TurnId>>>,
    steer_supported: bool,
    interrupt_hangs: bool,
    shutdown_fails: bool,
    events: mpsc::Receiver<ProviderEvent>,
    events_tx: mpsc::Sender<ProviderEvent>,
    interrupt_emits: Arc<Mutex<Vec<ProviderEvent>>>,
    calls: mpsc::UnboundedSender<Call>,
    _process: Option<ChildProcess>,
}

impl ScriptedSession {
    fn record(&self, call: Call) -> Result<(), ProviderError> {
        self.calls
            .send(call)
            .map_err(|_| ProviderError::Io("test gone".to_owned()))
    }
}

impl ProviderSession for ScriptedSession {
    fn send_turn<'a>(
        &'a mut self,
        turn_id: Option<dgc_protocol::ids::TurnId>,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), ProviderError>> {
        *self.turn.lock().unwrap() = turn_id;
        Box::pin(async move {
            self.record(Call::SendUser(text.to_owned()))?;
            let reply = self.next_send_error.lock().unwrap().take();
            if let Some(reply) = reply {
                return Err(reply.await.expect("send error"));
            }
            if let Some(dir) = self.fault_dir.take() {
                std::fs::rename(&dir, dir.with_file_name("offline")).unwrap();
            }
            Ok(())
        })
    }

    fn steer<'a>(&'a mut self, text: &'a str) -> BoxFut<'a, Result<bool, ProviderError>> {
        Box::pin(async move {
            self.record(Call::Steer(text.to_owned()))?;
            Ok(self.steer_supported)
        })
    }

    fn interrupt(&mut self) -> BoxFut<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.record(Call::Interrupt)?;
            if self.interrupt_hangs {
                std::future::pending::<()>().await;
            }
            let emits = std::mem::take(&mut *self.interrupt_emits.lock().expect("emits lock"));
            for event in emits {
                self.events_tx
                    .send(event)
                    .await
                    .map_err(|_| ProviderError::Io("events closed".to_owned()))?;
            }
            Ok(())
        })
    }

    fn respond_permission<'a>(
        &'a mut self,
        provider_request_id: &'a str,
        response: PermissionResponse,
    ) -> BoxFut<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            assert_ne!(
                provider_request_id, "panic-on-response",
                "synthetic panic payload"
            );
            self.record(Call::Respond(
                provider_request_id.to_owned(),
                response.decision,
            ))
        })
    }

    fn events(&mut self) -> &mut mpsc::Receiver<ProviderEvent> {
        &mut self.events
    }

    fn shutdown(&mut self) -> BoxFut<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.record(Call::Shutdown)?;
            if self.shutdown_fails {
                return Err(ProviderError::Io("scripted shutdown failure".to_owned()));
            }
            Ok(())
        })
    }
}

struct Harness {
    _dir: TempDir,
    paths: DaemonPaths,
    store: Arc<Store>,
    workspace: Workspace,
    manager: AgentManager,
    sessions: mpsc::UnboundedReceiver<SessionHandle>,
}

struct Options {
    fail_after_send: bool,
    steer_supported: bool,
    fail_start: bool,
    start_hangs: bool,
    interrupt_hangs: bool,
    shutdown_fails: bool,
    fake_child: bool,
}

const DEFAULT: Options = Options {
    fail_after_send: false,
    steer_supported: true,
    fail_start: false,
    start_hangs: false,
    interrupt_hangs: false,
    shutdown_fails: false,
    fake_child: false,
};

impl Harness {
    fn new(options: Options) -> Self {
        Self::with_config(options, DaemonConfig::default())
    }

    fn with_config(options: Options, config: DaemonConfig) -> Self {
        let dir = tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        Self::with_paths(dir, paths, options, config)
    }

    fn with_paths(
        dir: TempDir,
        paths: DaemonPaths,
        options: Options,
        config: DaemonConfig,
    ) -> Self {
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let ws_path = dir.path().join("ws");
        std::fs::create_dir_all(&ws_path).expect("ws dir");
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            isolation: Isolation::Local,
            path: ws_path,
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: "2026-11-25T00:00:00.000Z".to_owned(),
        };
        store.put_workspace(&workspace).expect("put workspace");
        let (sessions_tx, sessions) = mpsc::unbounded_channel();
        let manager = new_manager(&store, &paths, options, sessions_tx, config);
        Self {
            _dir: dir,
            paths,
            store,
            workspace,
            manager,
            sessions,
        }
    }

    async fn next_session(&mut self) -> SessionHandle {
        timeout(WAIT, self.sessions.recv())
            .await
            .expect("timed out waiting for a session start")
            .expect("adapter dropped")
    }

    fn create_params(&self, prompt: &str) -> AgentCreateParams {
        AgentCreateParams {
            workspace_id: self.workspace.id.clone(),
            title: "t".to_owned(),
            provider: Some(ProviderKind::Codex),
            profile: None,
            model: Some("m1".to_owned()),
            mode: None,
            initial_prompt: prompt.to_owned(),
            labels: BTreeMap::new(),
            parent_id: None,
            mcp: false,
        }
    }

    async fn create(&self, prompt: &str) -> Agent {
        self.manager
            .create(self.create_params(prompt))
            .await
            .expect("create")
    }

    /// Create an agent and bring it to `Running` with the initial prompt sent.
    async fn running(&mut self, prompt: &str) -> (Agent, SessionHandle) {
        let agent = self.create(prompt).await;
        let mut session = self.next_session().await;
        assert_eq!(session.next_call().await, Call::SendUser(prompt.to_owned()));
        self.wait_state(&agent.id, AgentState::Running).await;
        (agent, session)
    }

    async fn send(&self, id: &AgentId, text: &str, behavior: SendBehavior) -> SendOutcome {
        self.manager
            .send(AgentSendParams {
                agent_id: id.clone(),
                text: text.to_owned(),
                behavior,
            })
            .await
            .expect("send")
    }

    /// Poll the stored record until it reaches `state`.
    async fn wait_state(&self, id: &AgentId, state: AgentState) -> Agent {
        let poll = async {
            loop {
                let agent = self.manager.get(id).expect("get");
                if agent.state == state {
                    return agent;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(WAIT, poll)
            .await
            .unwrap_or_else(|_| panic!("agent never reached {state:?}"))
    }

    fn events(&self, id: &AgentId) -> Vec<EventKind> {
        self.manager
            .events_page(&AgentEventsParams {
                agent_id: id.clone(),
                since_seq: 0,
                limit: 1000,
                tail: None,
            })
            .expect("events page")
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    fn queue_path(&self, id: &AgentId) -> std::path::PathBuf {
        self.paths
            .state_dir
            .join("agents")
            .join(id.as_str())
            .join("queue.json")
    }

    fn queue_texts(&self, id: &AgentId) -> Vec<String> {
        let bytes = std::fs::read(self.queue_path(id)).expect("queue.json exists");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("queue json");
        assert_eq!(v["version"], 1);
        v["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|i| i["text"].as_str().expect("text").to_owned())
            .collect()
    }
}

fn new_manager(
    store: &Arc<Store>,
    paths: &DaemonPaths,
    options: Options,
    sessions: mpsc::UnboundedSender<SessionHandle>,
    config: DaemonConfig,
) -> AgentManager {
    let adapter: Arc<dyn ProviderAdapter> = Arc::new(ScriptedAdapter {
        fault_dir: options
            .fail_after_send
            .then(|| paths.state_dir.join("runs")),
        steer_supported: options.steer_supported,
        fail_start: options.fail_start,
        start_hangs: options.start_hangs,
        interrupt_hangs: options.interrupt_hangs,
        shutdown_fails: options.shutdown_fails,
        fake_child: options.fake_child,
        sessions,
    });
    let mut adapters = HashMap::new();
    adapters.insert(ProviderKind::Codex, adapter);
    AgentManager::new(Arc::clone(store), paths.clone(), config, adapters).with_timeouts(
        ProviderTimeouts {
            start: TEST_PROVIDER_TIMEOUT,
            call: TEST_PROVIDER_TIMEOUT,
        },
    )
}

fn state_changes(events: &[EventKind]) -> Vec<AgentState> {
    events
        .iter()
        .filter_map(|k| match k {
            EventKind::StateChanged { state } => Some(*state),
            _ => None,
        })
        .collect()
}

fn permission_request(id: &str) -> ProviderEvent {
    ProviderEvent::PermissionRequested {
        provider_request_id: id.to_owned(),
        kind: PermissionKind::Command,
        summary: format!("run {id}"),
        raw: serde_json::json!({"cmd": "ls"}),
        details: Default::default(),
    }
}

fn turn_completed() -> ProviderEvent {
    ProviderEvent::TurnCompleted {
        turn_id: None,
        usage: None,
        outcome: dgc_protocol::event::TurnOutcome::Succeeded,
    }
}

async fn wait_for_state_event(
    events: &mut broadcast::Receiver<AgentEvent>,
    id: &AgentId,
    state: AgentState,
) {
    loop {
        let event = events.recv().await.expect("receive event");
        if event.agent_id == *id && event.kind == (EventKind::StateChanged { state }) {
            return;
        }
    }
}

fn resolutions(events: &[EventKind]) -> Vec<(PermissionId, Resolution)> {
    events
        .iter()
        .filter_map(|event| match event {
            EventKind::PermissionResolved { id, resolution } => Some((id.clone(), *resolution)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn create_runs_initial_prompt_then_idle() {
    let mut h = Harness::new(DEFAULT);
    let agent = h.create("hello").await;
    assert_eq!(agent.state, AgentState::Starting);
    assert_eq!(agent.model.as_deref(), Some("m1"));
    assert!(!agent.auto_approve);

    let mut session = h.next_session().await;
    assert_eq!(session.spec.agent_id, agent.id);
    assert_eq!(session.spec.cwd, h.workspace.path);
    assert_eq!(session.spec.model.as_deref(), Some("m1"));
    assert_eq!(session.spec.resume_session_id, None);
    assert_eq!(
        session.next_call().await,
        Call::SendUser("hello".to_owned())
    );
    h.wait_state(&agent.id, AgentState::Running).await;

    session
        .emit(ProviderEvent::SessionStarted {
            session_id: "sess-1".to_owned(),
        })
        .await;
    session
        .emit(ProviderEvent::Event(EventKind::AssistantText {
            text: "hi".to_owned(),
            final_: true,
        }))
        .await;
    session.emit(turn_completed()).await;
    let idle = h.wait_state(&agent.id, AgentState::Idle).await;
    assert_eq!(idle.provider_session_id.as_deref(), Some("sess-1"));

    let events = h.events(&agent.id);
    assert_eq!(
        events,
        vec![
            EventKind::StateChanged {
                state: AgentState::Starting
            },
            EventKind::UserMessage {
                text: "hello".to_owned(),
                behavior: SendBehavior::Queue
            },
            EventKind::TurnStarted,
            EventKind::StateChanged {
                state: AgentState::Running
            },
            EventKind::AssistantText {
                text: "hi".to_owned(),
                final_: true
            },
            EventKind::TurnCompleted {
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded
            },
            EventKind::StateChanged {
                state: AgentState::Idle
            },
        ]
    );
    assert_eq!(h.manager.list().expect("list").len(), 1);
}

#[tokio::test]
async fn child_cannot_be_more_permissive_than_parent() {
    let config = DaemonConfig {
        profiles: BTreeMap::from([(
            "auto".to_owned(),
            ProfileConfig {
                provider: ProviderKind::Codex,
                model: None,
                mode: Some("full-access".to_owned()),
                notes: None,
                mcp: None,
            },
        )]),
        ..DaemonConfig::default()
    };
    let h = Harness::with_config(DEFAULT, config);
    let parent = h.create("safe parent").await;
    let mut child = AgentCreateParams {
        parent_id: Some(parent.id),
        mode: Some("full-access".to_owned()),
        ..h.create_params("child")
    };
    for use_profile in [false, true] {
        if use_profile {
            child.mode = None;
            child.profile = Some("auto".to_owned());
        }
        let err = h
            .manager
            .create(child.clone())
            .await
            .expect_err("unsafe child");
        assert_eq!(err.code(), dgc_protocol::rpc::INVALID_PARAMS);
    }

    let parent = h
        .manager
        .create(AgentCreateParams {
            mode: Some("full-access".to_owned()),
            ..h.create_params("auto-approve parent")
        })
        .await
        .expect("auto-approve parent");
    child.parent_id = Some(parent.id.clone());
    let child = h.manager.create(child).await.expect("allowed child");
    assert!(child.auto_approve);
    assert_eq!(child.parent_id, Some(parent.id));
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn create_without_mode_pins_child_modes_after_profile_resolution() {
    let config = toml::from_str(
        "[profiles.inherit]\nprovider = 'codex'\n\
         [profiles.explicit]\nprovider = 'codex'\nmode = 'full-access'\n",
    )
    .expect("config");
    let mut h = Harness::with_config(DEFAULT, config);
    let root = h.create("root").await;
    let root_session = h.next_session().await;
    let mut modes = vec![(root.mode, root_session.spec.mode, None, root.auto_approve)];
    for (profile, expected) in [("inherit", "workspace-write"), ("explicit", "full-access")] {
        let parent = h
            .manager
            .create(AgentCreateParams {
                mode: Some("full-access".to_owned()),
                ..h.create_params("auto-approve parent")
            })
            .await
            .expect("parent");
        h.next_session().await;
        let child = h
            .manager
            .create(AgentCreateParams {
                provider: None,
                profile: Some(profile.to_owned()),
                parent_id: Some(parent.id),
                ..h.create_params("child")
            })
            .await
            .expect("child");
        let session = h.next_session().await;
        let stored = h
            .store
            .get_agent(&child.id)
            .expect("store")
            .expect("child record");
        modes.push((
            stored.mode,
            session.spec.mode,
            Some(expected),
            stored.auto_approve,
        ));
    }
    h.manager.shutdown_all(WAIT).await;
    for (recorded, launched, expected, auto_approve) in modes {
        assert_eq!(recorded.as_deref(), expected);
        assert_eq!(launched.as_deref(), expected);
        assert_eq!(auto_approve, expected == Some("full-access"));
    }
}

#[tokio::test]
async fn create_rejects_invalid_model_after_profile_resolution() {
    let config =
        toml::from_str("[profiles.model]\nprovider = 'codex'\nmodel = '-private-profile-model'\n")
            .expect("config");
    let h = Harness::with_config(DEFAULT, config);
    let root = h.create("parent").await;
    let too_long = "é".repeat(129);
    let mut results = Vec::new();
    for (model, profile, parent_id, rejected) in [
        (Some("-private-model"), None, None, "-private-model"),
        (
            Some(too_long.as_str()),
            None,
            Some(root.id),
            too_long.as_str(),
        ),
        (None, Some("model"), None, "-private-profile-model"),
    ] {
        let result = h
            .manager
            .create(AgentCreateParams {
                model: model.map(str::to_owned),
                profile: profile.map(str::to_owned),
                parent_id,
                ..h.create_params("invalid model")
            })
            .await;
        results.push((result, rejected));
    }
    let max = "é".repeat(128);
    let accepted = h
        .manager
        .create(AgentCreateParams {
            model: Some(max.clone()),
            profile: Some("model".to_owned()),
            ..h.create_params("valid override")
        })
        .await;
    let count = h.manager.list().expect("agent records").len();
    h.manager.shutdown_all(WAIT).await;

    for (result, rejected) in results {
        let error = result.expect_err("invalid model must be refused");
        assert_eq!(error.code(), dgc_protocol::rpc::INVALID_PARAMS);
        assert!(!error.to_string().contains(rejected));
    }
    assert_eq!(
        accepted.expect("valid override").model.as_deref(),
        Some(max.as_str())
    );
    assert_eq!(count, 2);
}

#[tokio::test]
async fn child_requires_live_parent_in_same_workspace() {
    let h = Harness::new(DEFAULT);
    let parent = h.create("parent").await;
    let other_workspace = Workspace {
        id: WorkspaceId::generate(),
        ..h.workspace.clone()
    };
    h.store
        .put_workspace(&other_workspace)
        .expect("other workspace");
    let child = AgentCreateParams {
        parent_id: Some(parent.id.clone()),
        ..h.create_params("child")
    };
    for params in [
        AgentCreateParams {
            parent_id: Some(AgentId::generate()),
            ..child.clone()
        },
        AgentCreateParams {
            workspace_id: other_workspace.id,
            ..child.clone()
        },
    ] {
        let err = h.manager.create(params).await.expect_err("invalid parent");
        assert_eq!(err.code(), dgc_protocol::rpc::INVALID_PARAMS);
    }

    let survivor = h.manager.create(child.clone()).await.expect("valid child");
    h.manager.archive(&parent.id).await.expect("archive parent");
    let err = h.manager.create(child).await.expect_err("archived parent");
    assert_eq!(err.code(), dgc_protocol::rpc::INVALID_PARAMS);
    assert_ne!(
        h.manager.get(&survivor.id).expect("child retained").state,
        AgentState::Archived
    );
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn depth_limit_and_mcp_at_limit_are_refused() {
    let h = Harness::new(DEFAULT);
    assert_eq!(DaemonConfig::default().max_agent_depth, 3);
    let mut parent = h.create("root").await;
    assert_eq!(parent.depth, 0);
    for depth in 1..=3 {
        let mut child = AgentCreateParams {
            parent_id: Some(parent.id),
            mcp: true,
            ..h.create_params("child")
        };
        if depth == 3 {
            let err = h
                .manager
                .create(child.clone())
                .await
                .expect_err("MCP at limit");
            assert_eq!(err.code(), dgc_protocol::rpc::INVALID_PARAMS);
            child.mcp = false;
        }
        parent = h.manager.create(child).await.expect("child within limit");
        assert_eq!(parent.depth, depth);
        assert_eq!(parent.mcp, depth < 3);
    }
    let err = h
        .manager
        .create(AgentCreateParams {
            parent_id: Some(parent.id),
            ..h.create_params("too deep")
        })
        .await
        .expect_err("depth four");
    assert_eq!(err.code(), dgc_protocol::rpc::INVALID_PARAMS);
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn profile_mcp_applies_and_explicit_flag_wins() {
    let config = toml::from_str(
        "[profiles.enabled]\nprovider = 'codex'\nmcp = true\n\
         [profiles.disabled]\nprovider = 'codex'\nmcp = false\n",
    )
    .expect("profiles");
    let mut h = Harness::with_config(DEFAULT, config);
    for (profile, mcp, expected) in [
        ("enabled", false, true),
        ("disabled", false, false),
        ("disabled", true, true),
    ] {
        let agent = h
            .manager
            .create(AgentCreateParams {
                provider: None,
                profile: Some(profile.to_owned()),
                mcp,
                ..h.create_params("profile")
            })
            .await
            .expect("profile launch");
        assert_eq!(agent.mcp, expected);
        assert_eq!(h.next_session().await.spec.mcp.is_some(), expected);
    }
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn create_validates_workspace_provider_and_mode() {
    let h = Harness::new(DEFAULT);
    let params = |workspace_id: WorkspaceId, provider, mode: Option<&str>| AgentCreateParams {
        workspace_id,
        title: "t".to_owned(),
        provider: Some(provider),
        profile: None,
        model: None,
        mode: mode.map(str::to_owned),
        initial_prompt: "p".to_owned(),
        labels: BTreeMap::new(),
        parent_id: None,
        mcp: false,
    };
    let ws = h.workspace.id.clone();

    let err = h
        .manager
        .create(params(WorkspaceId::generate(), ProviderKind::Codex, None))
        .await
        .expect_err("unknown workspace");
    assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");

    let err = h
        .manager
        .create(params(ws.clone(), ProviderKind::Claude, None))
        .await
        .expect_err("no claude adapter");
    assert!(matches!(err, AgentError::InvalidParams(_)), "{err:?}");

    let err = h
        .manager
        .create(params(ws.clone(), ProviderKind::Codex, Some("bogus")))
        .await
        .expect_err("bad mode");
    assert!(matches!(err, AgentError::InvalidParams(_)), "{err:?}");

    let agent = h
        .manager
        .create(params(ws.clone(), ProviderKind::Codex, Some("full-access")))
        .await
        .expect("auto-approve mode");
    assert!(agent.auto_approve);

    let mut archived = h.workspace.clone();
    archived.state = WorkspaceState::Archived;
    h.store.put_workspace(&archived).expect("archive ws");
    let err = h
        .manager
        .create(params(ws, ProviderKind::Codex, None))
        .await
        .expect_err("archived workspace");
    assert!(matches!(err, AgentError::InvalidState { .. }), "{err:?}");
}

#[tokio::test]
async fn queue_is_drained_after_turn() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;

    assert_eq!(
        h.send(&agent.id, "second", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    assert_eq!(
        h.send(&agent.id, "third", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    session.assert_no_call();
    assert_eq!(h.queue_texts(&agent.id), vec!["second", "third"]);

    session.emit(turn_completed()).await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("second".to_owned())
    );
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Running
    );
    session.emit(turn_completed()).await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("third".to_owned())
    );
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    assert!(h.queue_texts(&agent.id).is_empty());

    // Idle: a message is sent right away.
    assert_eq!(
        h.send(&agent.id, "fourth", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(
        session.next_call().await,
        Call::SendUser("fourth".to_owned())
    );
    h.wait_state(&agent.id, AgentState::Running).await;

    let events = h.events(&agent.id);
    let sent: Vec<&str> = events
        .iter()
        .filter_map(|k| match k {
            EventKind::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sent, vec!["first", "second", "third", "fourth"]);
    // Running is never left while the queue drains.
    assert_eq!(
        state_changes(&events),
        vec![
            AgentState::Starting,
            AgentState::Running,
            AgentState::Idle,
            AgentState::Running
        ]
    );
}

#[tokio::test]
async fn steer_unsupported_falls_back_to_interrupt() {
    let mut h = Harness::new(Options {
        steer_supported: false,
        ..DEFAULT
    });
    let (agent, mut session) = h.running("first").await;

    assert_eq!(
        h.send(&agent.id, "change", SendBehavior::Steer).await,
        SendOutcome::InterruptedAndSent
    );
    assert_eq!(session.next_call().await, Call::Steer("change".to_owned()));
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(
        session.next_call().await,
        Call::SendUser("change".to_owned())
    );
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Running
    );

    assert_eq!(
        h.send(&agent.id, "stop", SendBehavior::Interrupt).await,
        SendOutcome::InterruptedAndSent
    );
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(session.next_call().await, Call::SendUser("stop".to_owned()));

    assert!(h.events(&agent.id).contains(&EventKind::UserMessage {
        text: "change".to_owned(),
        behavior: SendBehavior::Steer
    }));
}

#[tokio::test]
async fn steer_supported_returns_steered() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    assert_eq!(
        h.send(&agent.id, "nudge", SendBehavior::Steer).await,
        SendOutcome::Steered
    );
    assert_eq!(session.next_call().await, Call::Steer("nudge".to_owned()));
    session.assert_no_call();
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Running
    );
}

#[tokio::test]
async fn permission_roundtrip_returns_to_running() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;

    session.emit(permission_request("req-1")).await;
    h.wait_state(&agent.id, AgentState::WaitingPermission).await;
    let pending = h.manager.pending_permissions(Some(agent.id.clone()));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].agent_id, agent.id);
    assert_eq!(pending[0].kind, PermissionKind::Command);
    assert_eq!(pending[0].summary, "run req-1");
    assert_eq!(h.manager.pending_permissions(None).len(), 1);
    assert!(
        h.manager
            .pending_permissions(Some(AgentId::generate()))
            .is_empty()
    );
    let perm_id = pending[0].id.clone();

    h.manager
        .respond_permission(PermissionRespondParams {
            id: perm_id.clone(),
            decision: Decision::Allow,
            answers: None,
            message: None,
        })
        .await
        .expect("respond");
    assert_eq!(
        session.next_call().await,
        Call::Respond("req-1".to_owned(), Decision::Allow)
    );
    h.wait_state(&agent.id, AgentState::Running).await;
    assert!(h.manager.pending_permissions(None).is_empty());

    let err = h
        .manager
        .respond_permission(PermissionRespondParams {
            id: perm_id.clone(),
            decision: Decision::Deny,
            answers: None,
            message: None,
        })
        .await
        .expect_err("already resolved");
    assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");

    let events = h.events(&agent.id);
    assert!(events.iter().any(|k| matches!(
        k,
        EventKind::PermissionRequested { permission } if permission.id == perm_id
    )));
    assert!(events.contains(&EventKind::PermissionResolved {
        id: perm_id,
        resolution: Resolution::Decided(Decision::Allow)
    }));
}

#[tokio::test]
async fn interrupt_cancels_pending_permissions() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    session.emit(permission_request("req-1")).await;
    session.emit(permission_request("req-2")).await;
    let poll = async {
        while h.manager.pending_permissions(None).len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(WAIT, poll).await.expect("two pending permissions");
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::WaitingPermission
    );

    h.manager.interrupt(&agent.id).await.expect("interrupt");
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Idle
    );
    assert!(h.manager.pending_permissions(None).is_empty());
    let cancelled = h
        .events(&agent.id)
        .into_iter()
        .filter(|k| {
            matches!(
                k,
                EventKind::PermissionResolved {
                    resolution: Resolution::Cancelled,
                    ..
                }
            )
        })
        .count();
    assert_eq!(cancelled, 2);

    // Idle cannot be interrupted.
    let err = h.manager.interrupt(&agent.id).await.expect_err("idle");
    assert!(matches!(err, AgentError::InvalidState { .. }), "{err:?}");
}

#[tokio::test]
async fn crash_marks_failed_and_keeps_queue() {
    let mut h = Harness::new(DEFAULT);
    let (agent, session) = h.running("first").await;
    assert_eq!(
        h.send(&agent.id, "later", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    session.emit(permission_request("req-1")).await;
    h.wait_state(&agent.id, AgentState::WaitingPermission).await;

    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: "boom tail".to_owned(),
        })
        .await;
    let failed = h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("boom tail")),
        "{failed:?}"
    );
    assert!(h.manager.pending_permissions(None).is_empty());
    assert_eq!(h.queue_texts(&agent.id), vec!["later"]);
    let events = h.events(&agent.id);
    assert!(events.iter().any(|k| matches!(
        k,
        EventKind::PermissionResolved {
            resolution: Resolution::Cancelled,
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|k| matches!(k, EventKind::Error { message } if message.contains("boom tail")))
    );
}

#[tokio::test]
async fn actor_panic_cleans_up_live_entry_and_pending_permissions() {
    let mut h = Harness::new(Options {
        fake_child: true,
        ..DEFAULT
    });
    let mut events = h.manager.subscribe(None);
    let agent = h.create("first").await;
    for state in [AgentState::Running, AgentState::Idle] {
        let mut session = h.next_session().await;
        if state == AgentState::Idle {
            assert_eq!(
                session.spec.resume_session_id.as_deref(),
                Some("session-before-panic")
            );
        }
        let (pid, mut io) = session.fake_child.take().expect("fake provider");
        assert_eq!(
            timeout(WAIT, io.lines.recv())
                .await
                .expect("fake readiness"),
            Some(LineEvent::Line("\"ready\"".to_owned()))
        );
        timeout(WAIT, wait_for_state_event(&mut events, &agent.id, state))
            .await
            .expect("actor ready");
        session
            .emit(ProviderEvent::SessionStarted {
                session_id: "session-before-panic".to_owned(),
            })
            .await;
        session.emit(permission_request("other")).await;
        session.emit(permission_request("panic-on-response")).await;
        timeout(
            WAIT,
            wait_for_state_event(&mut events, &agent.id, AgentState::WaitingPermission),
        )
        .await
        .expect("permission pending");
        let trigger = timeout(WAIT, async {
            loop {
                let event = events.recv().await.expect("receive event");
                if let EventKind::PermissionRequested { permission } = event.kind
                    && permission.summary == "run panic-on-response"
                {
                    break permission.id;
                }
            }
        })
        .await
        .expect("second permission logged");
        let requests = h.manager.pending_permissions(Some(agent.id.clone()));
        assert_eq!(requests.len(), 2);
        h.manager
            .respond_permission(PermissionRespondParams {
                id: trigger,
                decision: Decision::Deny,
                answers: None,
                message: None,
            })
            .await
            .expect_err("the actor panics while responding");

        // Keep the fake's stdin open. EOF on stdout confirms session drop
        // killed the child even though no shutdown call could be made.
        assert_eq!(
            timeout(WAIT, io.lines.recv())
                .await
                .expect("fake provider exit"),
            Some(LineEvent::Eof),
            "fake provider {pid}"
        );
        timeout(WAIT, async {
            let pgid = libc::pid_t::try_from(pid).expect("process group ID");
            loop {
                // SAFETY: Signal 0 only probes the fake provider's process group.
                if unsafe { libc::killpg(pgid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fake provider process group gone");
        timeout(
            WAIT,
            wait_for_state_event(&mut events, &agent.id, AgentState::Failed),
        )
        .await
        .expect("actor panic emits Failed");
        let failed = h.manager.get(&agent.id).expect("failed record");
        assert_eq!(failed.state, AgentState::Failed);
        assert_eq!(
            failed.last_error.as_deref(),
            Some("actor stopped unexpectedly")
        );
        assert!(h.manager.pending_permissions(None).is_empty());
        let logged = h.events(&agent.id);
        for request in requests {
            let entries: Vec<_> = resolutions(&logged)
                .into_iter()
                .filter(|(id, _)| *id == request.id)
                .collect();
            assert_eq!(entries, vec![(request.id, Resolution::Cancelled)]);
        }
        assert!(
            !serde_json::to_string(&logged)
                .expect("log JSON")
                .contains("synthetic panic payload")
        );
        let err = h
            .manager
            .send(AgentSendParams {
                agent_id: agent.id.clone(),
                text: "after panic".to_owned(),
                behavior: SendBehavior::Queue,
            })
            .await
            .expect_err("failed actor is no longer live");
        assert!(matches!(err, AgentError::InvalidState { state } if state == "failed"));
        if state == AgentState::Running {
            h.manager
                .resume(&agent.id)
                .await
                .expect("resume after actor panic");
        }
    }
    assert_eq!(
        h.manager
            .archive(&agent.id)
            .await
            .expect("archive after actor panic")
            .state,
        AgentState::Archived
    );
}

#[tokio::test]
async fn exited_while_idle_marks_stopped_and_frees_live_entry() {
    let mut h = Harness::new(DEFAULT);
    let mut events = h.manager.subscribe(None);
    let agent = h.create("first").await;
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("first".to_owned())
    );
    session.emit(turn_completed()).await;
    timeout(
        WAIT,
        wait_for_state_event(&mut events, &agent.id, AgentState::Idle),
    )
    .await
    .expect("idle");
    session
        .emit(ProviderEvent::Exited {
            success: true,
            stderr_tail: String::new(),
        })
        .await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    // An unsolicited provider exit is a failure, even from Idle.
    timeout(
        WAIT,
        wait_for_state_event(&mut events, &agent.id, AgentState::Failed),
    )
    .await
    .expect("stopped running");
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Failed
    );
    h.manager
        .resume(&agent.id)
        .await
        .expect("idle exit freed live entry");
    let mut resumed = h.next_session().await;
    h.manager.archive(&agent.id).await.expect("archive");
    assert_eq!(resumed.next_call().await, Call::Shutdown);
}

#[tokio::test]
async fn turn_recovery_resume_log_failure_keeps_the_previous_record_retryable() {
    let mut h = Harness::with_config(
        DEFAULT,
        DaemonConfig {
            events_max_bytes: 1,
            ..Default::default()
        },
    );
    let (agent, session) = h.running("first").await;
    h.send(&agent.id, "later", SendBehavior::Queue).await;
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: "first error".into(),
        })
        .await;
    let previous = h.wait_state(&agent.id, AgentState::Failed).await;
    let rotated = h.queue_path(&agent.id).with_file_name("events.1.jsonl");
    std::fs::rename(&rotated, rotated.with_extension("backup")).unwrap();
    std::fs::create_dir(&rotated).unwrap();
    let result = h.manager.resume(&agent.id).await;
    assert!(matches!(result, Err(AgentError::Storage(_))), "{result:?}");
    assert_eq!(h.manager.get(&agent.id).unwrap(), previous);
    assert_eq!(h.queue_texts(&agent.id), ["later"]);
    std::fs::remove_dir(&rotated).unwrap();
    std::fs::rename(rotated.with_extension("backup"), &rotated).unwrap();
    h.manager.resume(&agent.id).await.unwrap();
    let mut resumed = h.next_session().await;
    assert_eq!(resumed.next_call().await, Call::SendUser("later".into()));
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn turn_recovery_codex_unknown_preserves_queue_until_manual_resume() {
    use dgc_protocol::event::TurnOutcome;
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    h.send(&agent.id, "later", SendBehavior::Queue).await;
    session
        .emit(ProviderEvent::TurnCompleted {
            turn_id: None,
            usage: None,
            outcome: TurnOutcome::Unknown,
        })
        .await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(h.events(&agent.id).contains(&EventKind::TurnCompleted {
        outcome: TurnOutcome::Unknown,
        usage: None,
    }));
    assert_eq!(h.queue_texts(&agent.id), ["later"]);
    h.manager.resume(&agent.id).await.unwrap();
    let mut resumed = h.next_session().await;
    assert_eq!(resumed.next_call().await, Call::SendUser("later".into()));
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn turn_recovery_unrecorded_completion_blocks_queue() {
    check_unrecorded_completion(true).await;
}

#[tokio::test]
async fn turn_recovery_unrecorded_completion_blocks_auto_archive() {
    check_unrecorded_completion(false).await;
}

fn small_log_harness() -> Harness {
    Harness::with_config(
        DEFAULT,
        DaemonConfig {
            events_max_bytes: 4096,
            ..Default::default()
        },
    )
}

fn block_large_completion(h: &Harness, id: &AgentId) -> ProviderEvent {
    // Only the large completion needs a rotation. Shorter writes still fit.
    std::fs::create_dir(h.queue_path(id).with_file_name("events.1.jsonl")).unwrap();
    ProviderEvent::TurnCompleted {
        turn_id: None,
        usage: Some(serde_json::json!({"detail": "x".repeat(5000)})),
        outcome: dgc_protocol::event::TurnOutcome::Succeeded,
    }
}

#[tokio::test]
async fn turn_recovery_unrecorded_interrupt_discards_queue_but_blocks_replacement() {
    let mut h = small_log_harness();
    let (agent, mut session) = h.running("first").await;
    h.send(&agent.id, "discard", SendBehavior::Queue).await;
    let mut completion = block_large_completion(&h, &agent.id);
    if let ProviderEvent::TurnCompleted { turn_id, .. } = &mut completion {
        *turn_id = session.turn.lock().unwrap().clone();
    }
    session.interrupt_emits.lock().unwrap().push(completion);
    let result = h
        .manager
        .send(AgentSendParams {
            agent_id: agent.id.clone(),
            text: "replacement".into(),
            behavior: SendBehavior::Interrupt,
        })
        .await;
    assert!(matches!(result, Err(AgentError::Storage(_))), "{result:?}");
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(h.queue_texts(&agent.id).is_empty());
}

async fn check_unrecorded_completion(queued: bool) {
    let mut h = small_log_harness();
    let agent = h
        .manager
        .create_with(
            h.create_params("first"),
            CreateOptions {
                stop_when_idle: true,
                archive_when_done: true,
            },
        )
        .await
        .unwrap();
    let mut session = h.next_session().await;
    assert_eq!(session.next_call().await, Call::SendUser("first".into()));
    if queued {
        h.send(&agent.id, "later", SendBehavior::Queue).await;
    }
    session.emit(block_large_completion(&h, &agent.id)).await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.manager.shutdown_all(WAIT).await;
    let stored = h.manager.get(&agent.id).unwrap();
    assert_eq!(stored.state, AgentState::Failed);
    assert!(stored.archived_at.is_none());
    assert!(stored.last_error.unwrap().contains("record turn outcome"));
    if queued {
        assert_eq!(h.queue_texts(&agent.id), ["later"]);
    }
}

#[tokio::test]
async fn resume_uses_provider_session_id() {
    let mut h = Harness::new(DEFAULT);
    let (agent, session) = h.running("first").await;
    session
        .emit(ProviderEvent::SessionStarted {
            session_id: "sess-9".to_owned(),
        })
        .await;
    assert_eq!(
        h.send(&agent.id, "next", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: String::new(),
        })
        .await;
    h.wait_state(&agent.id, AgentState::Failed).await;

    // Queue present: the head is sent and the agent runs.
    let resumed = h.manager.resume(&agent.id).await.expect("resume");
    assert_eq!(resumed.state, AgentState::Starting);
    let mut session = h.next_session().await;
    assert_eq!(session.spec.resume_session_id.as_deref(), Some("sess-9"));
    assert_eq!(session.spec.cwd, h.workspace.path);
    assert_eq!(session.next_call().await, Call::SendUser("next".to_owned()));
    let running = h.wait_state(&agent.id, AgentState::Running).await;
    assert_eq!(running.last_error, None);
    assert!(h.queue_texts(&agent.id).is_empty());

    // Resuming a running agent is not allowed.
    let err = h.manager.resume(&agent.id).await.expect_err("running");
    assert!(matches!(err, AgentError::InvalidState { .. }), "{err:?}");

    // Empty queue: resume ends Idle without sending anything.
    session
        .emit(ProviderEvent::Exited {
            success: true,
            stderr_tail: String::new(),
        })
        .await;
    h.wait_state(&agent.id, AgentState::Failed).await;
    h.manager.resume(&agent.id).await.expect("resume again");
    let mut session = h.next_session().await;
    assert_eq!(session.spec.resume_session_id.as_deref(), Some("sess-9"));
    h.wait_state(&agent.id, AgentState::Idle).await;
    session.assert_no_call();
}

#[tokio::test]
async fn resume_keeps_mcp() {
    let mut h = Harness::new(DEFAULT);
    let agent = h
        .manager
        .create(AgentCreateParams {
            mcp: true,
            ..h.create_params("MCP")
        })
        .await
        .expect("create MCP agent");
    let mut session = h.next_session().await;
    assert_eq!(session.next_call().await, Call::SendUser("MCP".to_owned()));
    let launch = session.spec.mcp.as_ref().expect("initial MCP launch");
    assert_eq!(
        launch.command,
        std::env::current_exe().expect("test executable")
    );
    assert_eq!(launch.args, ["mcp", "--agent", agent.id.as_str()]);
    let expected_env: BTreeMap<_, _> = [
        "DGC_STATE_ROOT",
        "HOME",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
    ]
    .into_iter()
    .filter_map(|key| {
        let value = std::env::var(key).ok()?;
        match key {
            "DGC_STATE_ROOT" if !value.is_empty() => Some((
                key.to_owned(),
                std::path::absolute(value)
                    .expect("absolute root")
                    .into_os_string()
                    .into_string()
                    .expect("UTF-8 root"),
            )),
            "DGC_STATE_ROOT" => None,
            _ if Path::new(&value).is_absolute() => Some((key.to_owned(), value)),
            _ => None,
        }
    })
    .collect();
    assert_eq!(
        launch.env.iter().cloned().collect::<BTreeMap<_, _>>(),
        expected_env
    );
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: String::new(),
        })
        .await;
    assert!(h.wait_state(&agent.id, AgentState::Failed).await.mcp);

    let (tx, rx) = mpsc::unbounded_channel();
    h.manager = new_manager(&h.store, &h.paths, DEFAULT, tx, DaemonConfig::default());
    h.sessions = rx;
    let resumed = h.manager.resume(&agent.id).await.expect("resume MCP agent");
    assert!(resumed.mcp);
    let resumed = h.next_session().await;
    let resumed_launch = resumed.spec.mcp.expect("resumed MCP launch");
    assert_eq!(resumed_launch.command, launch.command);
    assert_eq!(resumed_launch.args, launch.args);
    assert_eq!(resumed_launch.env, launch.env);
    h.manager.shutdown_all(WAIT).await;
}

const MCP_ENV_TEST_CHILD: &str = "DGC_AGENT_MANAGER_MCP_TEST_CHILD";

/// Run a single test with its own cwd and environment. The rest of the suite
/// can continue to use the process environment concurrently.
fn run_mcp_env_test(test: &str, configure: impl FnOnce(&mut Command)) {
    let dir = tempdir().expect("daemon cwd");
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command
        .args(["--exact", test, "--nocapture"])
        .current_dir(dir.path())
        .env_clear()
        .env(MCP_ENV_TEST_CHILD, "1");
    configure(&mut command);
    let output = command.output().expect("run MCP environment test");
    assert!(
        output.status.success(),
        "{test} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn mcp_relative_state_root_uses_daemon_cwd() {
    if std::env::var_os(MCP_ENV_TEST_CHILD).is_none() {
        run_mcp_env_test("mcp_relative_state_root_uses_daemon_cwd", |command| {
            command
                .env("DGC_STATE_ROOT", "relative root")
                .env("HOME", "relative-home")
                .env("XDG_STATE_HOME", "relative-state")
                .env("XDG_CONFIG_HOME", "")
                .env("XDG_DATA_HOME", "/test-data")
                .env("XDG_RUNTIME_DIR", "relative-runtime")
                .env("UNRELATED", "ignored");
        });
        return;
    }

    let daemon_cwd = std::env::current_dir().expect("daemon cwd");
    let relative_root = std::env::var_os("DGC_STATE_ROOT").expect("relative root");
    let paths = DaemonPaths::under(Path::new(&relative_root));
    let mut h = Harness::with_paths(
        tempdir().expect("workspace dir"),
        paths,
        DEFAULT,
        DaemonConfig::default(),
    );
    h.manager
        .create(AgentCreateParams {
            mcp: true,
            ..h.create_params("MCP")
        })
        .await
        .expect("create MCP agent");
    let mut session = h.next_session().await;
    assert_eq!(session.next_call().await, Call::SendUser("MCP".to_owned()));
    assert_ne!(session.spec.cwd, daemon_cwd);
    let launch = session.spec.mcp.expect("MCP launch");
    let env: BTreeMap<_, _> = launch.env.into_iter().collect();
    let root = Path::new(&env["DGC_STATE_ROOT"]);
    assert_eq!(root, daemon_cwd.join(relative_root));
    assert_eq!(
        DaemonPaths::under(root).socket,
        daemon_cwd.join(&h.paths.socket)
    );
    assert_eq!(env.len(), 2, "only the state root and an absolute XDG path");
    assert_eq!(env["XDG_DATA_HOME"], "/test-data");
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn mcp_non_utf8_environment_reports_invalid_state() {
    if std::env::var_os(MCP_ENV_TEST_CHILD).is_none() {
        run_mcp_env_test(
            "mcp_non_utf8_environment_reports_invalid_state",
            |command| {
                command.env(
                    "DGC_STATE_ROOT",
                    OsString::from_vec(b"private-value-\xff".to_vec()),
                );
            },
        );
        return;
    }

    let h = Harness::new(DEFAULT);
    let err = h
        .manager
        .create(AgentCreateParams {
            mcp: true,
            ..h.create_params("MCP")
        })
        .await
        .expect_err("non-UTF-8 environment");
    assert_eq!(err.code(), dgc_protocol::rpc::INVALID_STATE);
    assert_eq!(
        err.to_string(),
        "cannot attach the dgc MCP server: a daemon path environment variable is not UTF-8"
    );
    assert!(h.manager.list().expect("agents").is_empty());
}

#[tokio::test]
async fn send_to_failed_agent_is_invalid_state() {
    let h = Harness::new(Options {
        fail_start: true,
        ..DEFAULT
    });
    let agent = h.create("first").await;
    let failed = h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("scripted start failure")),
        "{failed:?}"
    );

    for behavior in [
        SendBehavior::Queue,
        SendBehavior::Steer,
        SendBehavior::Interrupt,
    ] {
        let err = h
            .manager
            .send(AgentSendParams {
                agent_id: agent.id.clone(),
                text: "x".to_owned(),
                behavior,
            })
            .await
            .expect_err("failed agent");
        assert!(
            matches!(&err, AgentError::InvalidState { state } if state == "failed"),
            "{err:?}"
        );
    }
    let err = h.manager.interrupt(&agent.id).await.expect_err("failed");
    assert!(matches!(err, AgentError::InvalidState { .. }), "{err:?}");

    let err = h
        .manager
        .send(AgentSendParams {
            agent_id: AgentId::generate(),
            text: "x".to_owned(),
            behavior: SendBehavior::Queue,
        })
        .await
        .expect_err("unknown agent");
    assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");
}

#[tokio::test]
async fn live_registry_resume_rejects_a_different_record_id() {
    let mut h = Harness::new(DEFAULT);
    let (active, _session) = h.running("first").await;
    let id = stored_handoff_source(&h, ProviderKind::Codex, vec![]);
    let path = h.paths.state_dir.join("agents").join(format!("{id}.json"));
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["data"]["id"] = active.id.to_string().into();
    std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    let result = h.manager.resume(&id).await;
    assert!(matches!(result, Err(AgentError::Storage(_))), "{result:?}");
    assert_eq!(h.manager.list().unwrap().len(), 1);
    // Purge needs a complete snapshot and must not conflate two identities.
    assert!(matches!(
        h.manager.purge(dgc_protocol::methods::AgentPurgeParams {
            ids: vec![id],
            archived_before: None,
            dry_run: true,
        }),
        Err(AgentError::Storage(_))
    ));
    assert_eq!(
        h.manager.get(&active.id).unwrap().state,
        AgentState::Running
    );
    h.manager.shutdown_all(WAIT).await;
}

fn change_recorded_workspace(h: &Harness, id: &AgentId) {
    let other = Workspace {
        id: WorkspaceId::generate(),
        path: h._dir.path().join("other"),
        ..h.workspace.clone()
    };
    std::fs::create_dir(&other.path).unwrap();
    h.store.put_workspace(&other).unwrap();
    let mut agent = h.manager.get(id).unwrap();
    agent.workspace_id = other.id;
    h.store.put_agent(&agent).unwrap();
}

#[tokio::test]
async fn live_registry_handoff_rechecks_workspace_after_preparation() {
    let h = Harness::new(DEFAULT);
    let id = stored_handoff_source(&h, ProviderKind::Codex, vec![instruction("first")]);
    let mut handoff = pin!(handoff_rpc(
        &h,
        serde_json::json!({
            "agent_id": id, "provider": "codex", "dry_run": false,
        })
    ));
    assert!(poll_once(handoff.as_mut()).await.is_pending());
    change_recorded_workspace(&h, &id);
    assert!(handoff.await.is_err());
    assert_eq!(h.manager.list().unwrap().len(), 1);
}

#[tokio::test]
async fn live_registry_archive_rechecks_each_target_before_stopping_it() {
    let mut h = Harness::new(DEFAULT);
    let (active, mut session) = h.running("first").await;
    let id = stored_handoff_source(&h, ProviderKind::Codex, vec![]);
    assert!(active.id < id);
    let (workspaces, scripts) = workspace_archive_managers(&h);
    let mut archive = pin!(dgc_daemon::handlers::workspace_archive(
        &workspaces,
        &h.manager,
        &scripts,
        serde_json::json!({"id": h.workspace.id}),
    ));
    assert!(poll_once(archive.as_mut()).await.is_pending());
    assert_eq!(session.next_call().await, Call::Shutdown);
    // The handler already listed the second record but has not acted on it.
    change_recorded_workspace(&h, &id);
    assert!(archive.await.is_err());
    assert_eq!(h.manager.get(&id).unwrap().state, AgentState::Stopped);
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn live_registry_resume_checks_workspace_after_waiting_for_archive() {
    let mut h = Harness::new(DEFAULT);
    let (_active, _session) = h.running("first").await;
    let id = stored_handoff_source(&h, ProviderKind::Codex, vec![]);
    let (workspaces, scripts) = workspace_archive_managers(&h);
    let mut resume = pin!(h.manager.resume(&id));
    {
        let mut archive = pin!(dgc_daemon::handlers::workspace_archive(
            &workspaces,
            &h.manager,
            &scripts,
            serde_json::json!({"id": h.workspace.id}),
        ));
        assert!(poll_once(archive.as_mut()).await.is_pending());
        assert!(poll_once(resume.as_mut()).await.is_pending());
        change_recorded_workspace(&h, &id);
        // Cancel the archive to release the gate without archiving the target.
    }
    assert!(resume.await.is_err());
    assert_eq!(h.manager.get(&id).unwrap().state, AgentState::Stopped);
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn workspace_archive_allows_create_and_resume_in_another_workspace() {
    let mut h = Harness::new(DEFAULT);
    let agent = h.create("synthetic archive target").await;
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("synthetic archive target".into())
    );

    let other_path = h._dir.path().join("other-workspace");
    std::fs::create_dir(&other_path).expect("other workspace directory");
    let other_workspace = Workspace {
        id: WorkspaceId::generate(),
        path: other_path,
        ..h.workspace.clone()
    };
    h.store
        .put_workspace(&other_workspace)
        .expect("other workspace");
    let stopped = Agent {
        id: AgentId::generate(),
        workspace_id: other_workspace.id.clone(),
        state: AgentState::Stopped,
        ..agent
    };
    h.store
        .put_agent(&stopped)
        .expect("stopped agent in other workspace");

    let (workspaces, scripts) = workspace_archive_managers(&h);
    let mut archive = pin!(dgc_daemon::handlers::workspace_archive(
        &workspaces,
        &h.manager,
        &scripts,
        serde_json::json!({"id": h.workspace.id}),
    ));
    assert!(poll_once(archive.as_mut()).await.is_pending());
    assert_eq!(session.next_call().await, Call::Shutdown);

    let params = AgentCreateParams {
        workspace_id: other_workspace.id.clone(),
        ..h.create_params("synthetic independent start")
    };
    let mut create = pin!(h.manager.create(params));
    let mut resume = pin!(h.manager.resume(&stopped.id));
    let created = poll_once(create.as_mut()).await;
    let resumed = poll_once(resume.as_mut()).await;
    // Until this poll the archive cannot consume its actor reply and commit.
    timeout(WAIT, archive)
        .await
        .expect("archive completes")
        .expect("archive workspace");
    h.manager.shutdown_all(WAIT).await;

    let created =
        matches!(created, Poll::Ready(Ok(agent)) if agent.workspace_id == other_workspace.id);
    let resumed = matches!(resumed, Poll::Ready(Ok(agent)) if agent.id == stopped.id);
    assert_eq!(
        (created, resumed),
        (true, true),
        "create and resume must finish before archive"
    );
}

#[tokio::test]
async fn workspace_archive_allows_handoff_dry_run_in_the_same_workspace() {
    let mut h = Harness::new(DEFAULT);
    let agent = h.create("synthetic handoff source").await;
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("synthetic handoff source".into())
    );
    let (workspaces, scripts) = workspace_archive_managers(&h);
    let mut events = h.manager.subscribe(Some(agent.id.clone()));
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: String::new(),
        })
        .await;
    let mut archive = pin!(dgc_daemon::handlers::workspace_archive(
        &workspaces,
        &h.manager,
        &scripts,
        serde_json::json!({"id": h.workspace.id}),
    ));
    assert!(poll_once(archive.as_mut()).await.is_pending());
    timeout(
        WAIT,
        wait_for_state_event(&mut events, &agent.id, AgentState::Failed),
    )
    .await
    .expect("source exits while archive is suspended");

    // The source stays failed and the workspace stays active until the
    // archive future is polled again. Preview must work during this window.
    let preview = timeout(
        WAIT,
        handoff_rpc(
            &h,
            serde_json::json!({
                "agent_id": agent.id, "provider": "codex", "dry_run": true,
            }),
        ),
    )
    .await;
    timeout(WAIT, archive)
        .await
        .expect("archive completes")
        .expect("archive workspace");
    h.manager.shutdown_all(WAIT).await;

    let preview = preview
        .expect("dry-run waited for the archive")
        .expect("preview available during archive");
    assert!(preview["agent"].is_null());
    assert!(
        preview["prompt"]
            .as_str()
            .expect("handoff prompt")
            .contains("synthetic handoff source")
    );
}

fn workspace_archive_managers(h: &Harness) -> (Arc<WorkspaceManager>, ScriptManager) {
    let workspaces = Arc::new(WorkspaceManager::new(
        Arc::clone(&h.store),
        h.paths.worktrees_dir.clone(),
    ));
    let scripts =
        ScriptManager::new(&h.paths.state_dir, Arc::clone(&workspaces)).expect("script manager");
    (workspaces, scripts)
}

#[tokio::test]
async fn resume_racing_workspace_archive_never_runs_in_archived_workspace() {
    let mut h = Harness::new(DEFAULT);
    let agent = h.create("synthetic initial turn").await;
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("synthetic initial turn".into())
    );
    h.send(&agent.id, "synthetic queued turn", SendBehavior::Queue)
        .await;
    let (workspaces, scripts) = workspace_archive_managers(&h);
    let mut events = h.manager.subscribe(Some(agent.id.clone()));
    // Synthetic provider exit takes precedence over the queued archive command.
    // Poll archive only up to its actor reply, after it has listed the agents.
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: String::new(),
        })
        .await;
    let mut archive = pin!(dgc_daemon::handlers::workspace_archive(
        &workspaces,
        &h.manager,
        &scripts,
        serde_json::json!({"id": h.workspace.id}),
    ));
    assert!(poll_once(archive.as_mut()).await.is_pending());
    timeout(
        WAIT,
        wait_for_state_event(&mut events, &agent.id, AgentState::Failed),
    )
    .await
    .expect("original actor exits while archive is suspended");

    let handoff_params = serde_json::json!({
        "agent_id": agent.id, "provider": "codex", "dry_run": false,
    });
    let mut handoff = pin!(handoff_rpc(&h, handoff_params.clone()));
    let mut resume = pin!(h.manager.resume(&agent.id));
    let create_params = h.create_params("synthetic concurrent start");
    let mut create = pin!(h.manager.create(create_params.clone()));
    // The dispatcher excludes scheduled launches with its schedule gate.
    // This handler-level test starts agents through the direct paths.
    assert!(poll_once(handoff.as_mut()).await.is_pending());
    assert!(poll_once(resume.as_mut()).await.is_pending());
    assert!(poll_once(create.as_mut()).await.is_pending());

    let archived = timeout(WAIT, archive)
        .await
        .expect("archive completes")
        .expect("archive workspace");
    assert_eq!(archived["state"], "archived");
    let (handoff, resume, create) = timeout(WAIT, async { tokio::join!(handoff, resume, create) })
        .await
        .expect("archive released the pending starts");
    let states: Vec<_> = h
        .manager
        .list()
        .expect("list workspace agents")
        .into_iter()
        .map(|agent| agent.state)
        .collect();
    h.manager.shutdown_all(WAIT).await;
    assert_eq!(
        states,
        [AgentState::Archived],
        "admitted during archive (resume, create, handoff): {:?}",
        (resume.is_ok(), create.is_ok(), handoff.is_ok())
    );

    let workspace_archived = |err: AgentError| matches!(err, AgentError::InvalidState { state } if state == "workspace_archived");
    assert!(workspace_archived(
        resume.expect_err("resume must wait for archive")
    ));
    assert!(workspace_archived(
        create.expect_err("create must wait for archive")
    ));
    let handoff = handoff.expect_err("handoff must wait for archive");
    assert_eq!(handoff.code, dgc_protocol::rpc::INVALID_STATE);
    assert!(handoff.message.contains("workspace_archived"));

    assert!(workspace_archived(
        h.manager
            .resume(&agent.id)
            .await
            .expect_err("archived workspace")
    ));
    assert!(workspace_archived(
        h.manager
            .create(create_params)
            .await
            .expect_err("archived workspace")
    ));
    assert_eq!(
        handoff_rpc(&h, handoff_params)
            .await
            .expect_err("archived workspace"),
        handoff
    );
}

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn dispatch_guard_live_archive_reports_record_write_failure() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    let record = h
        .paths
        .state_dir
        .join("agents")
        .join(format!("{}.json", agent.id));
    let backup = record.with_extension("backup");
    std::fs::rename(&record, &backup).unwrap();
    std::fs::create_dir(&record).unwrap();

    let result = h.manager.archive(&agent.id).await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    assert!(matches!(result, Err(AgentError::Storage(_))), "{result:?}");
    std::fs::remove_dir(&record).unwrap();
    std::fs::rename(backup, &record).unwrap();
    assert!(!state_changes(&h.events(&agent.id)).contains(&AgentState::Archived));
    h.manager.archive(&agent.id).await.expect("retry archive");
    assert_eq!(
        h.manager.get(&agent.id).unwrap().state,
        AgentState::Archived
    );
}

#[tokio::test]
async fn dispatch_guard_live_archive_reports_event_failure_after_record_commit() {
    let mut h = Harness::with_config(
        DEFAULT,
        DaemonConfig {
            events_max_bytes: 1,
            ..Default::default()
        },
    );
    let (agent, mut session) = h.running("first").await;
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    let rotated = h.queue_path(&agent.id).with_file_name("events.1.jsonl");
    std::fs::rename(&rotated, rotated.with_extension("backup")).unwrap();
    std::fs::create_dir(&rotated).unwrap();
    let result = h.manager.archive(&agent.id).await;
    assert!(matches!(result, Err(AgentError::Storage(_))), "{result:?}");
    let stored = h.manager.get(&agent.id).unwrap();
    assert_eq!(stored.state, AgentState::Archived);
    assert!(stored.archived_at.is_some());
    assert_eq!(session.next_call().await, Call::Shutdown);
}

#[tokio::test]
async fn archive_shuts_down_live_and_stopped_agents() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    let archived = h.manager.archive(&agent.id).await.expect("archive live");
    assert_eq!(archived.state, AgentState::Archived);
    assert_eq!(session.next_call().await, Call::Shutdown);
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Archived
    );
    let err = h.manager.archive(&agent.id).await.expect_err("twice");
    assert!(matches!(err, AgentError::InvalidState { .. }), "{err:?}");
    let err = h.manager.resume(&agent.id).await.expect_err("archived");
    assert!(matches!(err, AgentError::InvalidState { .. }), "{err:?}");

    // A failed (not live) agent is archived without a session.
    let (other, session) = h.running("second").await;
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: String::new(),
        })
        .await;
    h.wait_state(&other.id, AgentState::Failed).await;
    h.manager.archive(&other.id).await.expect("archive failed");
    assert_eq!(
        state_changes(&h.events(&other.id)).last(),
        Some(&AgentState::Archived)
    );
}

#[tokio::test]
async fn archive_during_waiting_permission_cancels_and_frees() {
    let mut h = Harness::new(DEFAULT);
    let mut events = h.manager.subscribe(None);
    let agent = h.create("first").await;
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("first".to_owned())
    );
    session.emit(permission_request("archive")).await;
    timeout(
        WAIT,
        wait_for_state_event(&mut events, &agent.id, AgentState::WaitingPermission),
    )
    .await
    .expect("permission pending");
    let pending = h.manager.pending_permissions(Some(agent.id.clone()));
    assert_eq!(pending.len(), 1);
    let archived = h.manager.archive(&agent.id).await.expect("archive");
    assert_eq!(archived.state, AgentState::Archived);
    assert_eq!(session.next_call().await, Call::Shutdown);
    assert!(h.manager.pending_permissions(None).is_empty());
    assert_eq!(
        resolutions(&h.events(&agent.id)),
        vec![(pending[0].id.clone(), Resolution::Cancelled)]
    );
    let err = h
        .manager
        .send(AgentSendParams {
            agent_id: agent.id,
            text: "after archive".to_owned(),
            behavior: SendBehavior::Queue,
        })
        .await
        .expect_err("archived agent is no longer live");
    assert!(matches!(err, AgentError::InvalidState { state } if state == "archived"));
}

#[test]
fn restart_resolves_unanswered_permissions_as_cancelled() {
    let mut h = Harness::new(DEFAULT);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let (agent, decided, unanswered) = runtime.block_on(async {
        let mut events = h.manager.subscribe(None);
        let agent = h.create("first").await;
        let session = h.next_session().await;
        session.emit(permission_request("answered")).await;
        timeout(
            WAIT,
            wait_for_state_event(&mut events, &agent.id, AgentState::WaitingPermission),
        )
        .await
        .expect("first request pending");
        let decided = h.manager.pending_permissions(None)[0].id.clone();
        h.manager
            .respond_permission(PermissionRespondParams {
                id: decided.clone(),
                decision: Decision::Deny,
                answers: None,
                message: None,
            })
            .await
            .expect("deny the first request");
        session.emit(permission_request("unanswered-1")).await;
        session.emit(permission_request("unanswered-2")).await;
        // This receiver still has the earlier Running and WaitingPermission
        // events. Wait for both unanswered request IDs to be on disk.
        let unanswered = timeout(WAIT, async {
            let mut ids = Vec::new();
            while ids.len() < 2 {
                let event = events.recv().await.expect("receive event");
                if let EventKind::PermissionRequested { permission } = event.kind
                    && permission.id != decided
                {
                    ids.push(permission.id);
                }
            }
            ids
        })
        .await
        .expect("two unanswered requests");
        (agent, decided, unanswered)
    });
    // Drop the runtime without asking the actor to shut down. This models an
    // abrupt daemon stop with only the stored state and event log surviving.
    drop(runtime);
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::WaitingPermission
    );
    assert_eq!(
        resolutions(&h.events(&agent.id)),
        vec![(decided.clone(), Resolution::Decided(Decision::Deny))]
    );
    let Harness {
        _dir,
        paths,
        manager,
        ..
    } = h;
    drop(manager);

    let store = Arc::new(Store::open(&paths.state_dir).expect("reopen store"));
    let (sessions_tx, _sessions) = mpsc::unbounded_channel();
    let recovered = new_manager(
        &store,
        &paths,
        DEFAULT,
        sessions_tx,
        DaemonConfig::default(),
    );
    recovered.recover_on_startup().expect("recover");
    recovered.recover_on_startup().expect("recover again");
    assert_eq!(
        recovered.get(&agent.id).expect("recovered").state,
        AgentState::Stopped
    );
    assert!(recovered.pending_permissions(None).is_empty());

    let page = recovered
        .events_page(&AgentEventsParams {
            agent_id: agent.id,
            since_seq: 0,
            limit: 100,
            tail: None,
        })
        .expect("recovered events");
    let kinds: Vec<_> = page.into_iter().map(|event| event.kind).collect();
    let mut expected = vec![(decided, Resolution::Decided(Decision::Deny))];
    expected.extend(unanswered.into_iter().map(|id| (id, Resolution::Cancelled)));
    assert_eq!(resolutions(&kinds), expected);
    assert_eq!(
        kinds.last(),
        Some(&EventKind::StateChanged {
            state: AgentState::Stopped
        })
    );
}

#[tokio::test]
async fn restart_permission_scan_stops_at_latest_turn_or_byte_budget() {
    let mut h = Harness::new(DEFAULT);
    let mut events = h.manager.subscribe(None);
    let base = h.create("fixture source").await;
    let _session = h.next_session().await;
    timeout(
        WAIT,
        wait_for_state_event(&mut events, &base.id, AgentState::Running),
    )
    .await
    .expect("started");
    h.manager.archive(&base.id).await.expect("archive source");

    for byte_budget in [false, true] {
        let mut agent = base.clone();
        agent.id = AgentId::generate();
        agent.state = AgentState::WaitingPermission;
        h.store
            .put_agent(&agent)
            .expect("synthetic interrupted agent");
        let dir = h.paths.state_dir.join("agents").join(agent.id.as_str());
        let mut log =
            EventLog::open(&dir, agent.id.clone(), MAX_EVENTS_PAGE_BYTES as u64).expect("open log");
        let request = |id: &PermissionId| EventKind::PermissionRequested {
            permission: PendingPermission::new(
                id.clone(),
                agent.id.clone(),
                PermissionKind::Command,
                "synthetic request".to_owned(),
                serde_json::Value::Null,
                String::new(),
            ),
        };
        let stale = PermissionId::generate();
        let pending = PermissionId::generate();
        log.append(EventKind::TurnStarted).expect("first turn");
        log.append(request(&stale)).expect("stale request");
        if byte_budget {
            for _ in 0..3 {
                log.append(answer("x".repeat(MAX_EVENTS_PAGE_BYTES / 4), false))
                    .expect("fill more than the tail budget");
            }
        } else {
            log.append(EventKind::TurnStarted).expect("latest turn");
        }
        log.append(request(&pending)).expect("latest request");
        if byte_budget {
            log.append(answer("x".repeat(MAX_EVENTS_PAGE_BYTES / 4), false))
                .expect("rotate log");
            let rotated = std::fs::read_to_string(dir.join("events.1.jsonl")).expect("rotated log");
            assert!(rotated.contains(stale.as_str()));
            assert!(rotated.contains(pending.as_str()));
        }
        log.append(EventKind::StateChanged {
            state: AgentState::WaitingPermission,
        })
        .expect("state change");
        drop(log);

        h.manager
            .recover_on_startup()
            .expect("recover synthetic agent");
        let page = h
            .manager
            .events_page(&AgentEventsParams {
                agent_id: agent.id,
                since_seq: 0,
                limit: 100,
                tail: Some(100),
            })
            .expect("tail");
        let kinds: Vec<_> = page.into_iter().map(|event| event.kind).collect();
        assert_eq!(
            resolutions(&kinds),
            vec![(pending, Resolution::Cancelled)],
            "byte budget: {byte_budget}"
        );
    }
}

fn recovery_agent(state: AgentState) -> Agent {
    Agent {
        id: AgentId::generate(),
        workspace_id: WorkspaceId::generate(),
        title: "t".to_owned(),
        provider: ProviderKind::Codex,
        model: None,
        mode: None,
        auto_approve: false,
        stop_when_idle: false,
        provider_session_id: Some("sess".to_owned()),
        state,
        parent_id: None,
        mcp: false,
        depth: 0,
        labels: BTreeMap::new(),
        created_at: "2026-11-25T00:00:00.000Z".to_owned(),
        archived_at: None,
        last_error: None,
    }
}

fn recovery_permission_log(h: &Harness, state: AgentState) -> (AgentId, PermissionId, EventLog) {
    let agent = recovery_agent(state);
    h.store.put_agent(&agent).expect("put synthetic agent");
    let mut log = EventLog::open(
        &h.paths.state_dir.join("agents").join(agent.id.as_str()),
        agent.id.clone(),
        MAX_EVENTS_PAGE_BYTES as u64,
    )
    .expect("open log");
    log.append(EventKind::TurnStarted)
        .expect("record turn start");
    let id = PermissionId::generate();
    log.append(EventKind::PermissionRequested {
        permission: PendingPermission::new(
            id.clone(),
            agent.id.clone(),
            PermissionKind::Command,
            "synthetic unanswered request".to_owned(),
            serde_json::Value::Null,
            String::new(),
        ),
    })
    .expect("record request");
    (agent.id, id, log)
}

#[test]
fn event_identity_restart_uses_only_the_agents_turn_and_requests() {
    let h = Harness::new(DEFAULT);
    let (id, request, log) = recovery_permission_log(&h, AgentState::WaitingPermission);
    let mut events = log.read_tail(2).unwrap();
    drop(log);
    let turn = dgc_protocol::ids::TurnId::generate();
    for event in &mut events {
        event.turn_id = Some(turn.clone());
    }
    let dir = h.paths.state_dir.join("agents").join(id.as_str());
    let mut rotated = std::fs::File::create(dir.join("events.1.jsonl")).unwrap();
    for event in &events {
        writeln!(rotated, "{}", serde_json::to_string(event).unwrap()).unwrap();
    }
    // A different agent's turn marker must not end the permission scan.
    let mut foreign = events[0].clone();
    foreign.agent_id = AgentId::generate();
    foreign.turn_id = Some(dgc_protocol::ids::TurnId::generate());
    foreign.seq = 41;
    std::fs::write(
        dir.join("events.jsonl"),
        serde_json::to_vec(&foreign).unwrap(),
    )
    .unwrap();
    h.manager.recover_on_startup().unwrap();
    let page = h
        .manager
        .events_page(&AgentEventsParams {
            agent_id: id,
            since_seq: 2,
            limit: 10,
            tail: None,
        })
        .unwrap();
    assert_eq!(page[0].turn_id.as_ref(), Some(&turn));
    assert_eq!(page[0].seq, 3);
    assert!(matches!(
        page[0].kind,
        EventKind::TurnCompleted {
            outcome: dgc_protocol::event::TurnOutcome::Unknown,
            ..
        }
    ));
    assert!(matches!(&page[1].kind, EventKind::PermissionResolved {
        id, resolution: Resolution::Cancelled
    } if *id == request));
}

#[test]
fn event_identity_append_rejects_another_agents_permission_before_rotation() {
    let h = Harness::new(DEFAULT);
    let (_id, _, source) = recovery_permission_log(&h, AgentState::WaitingPermission);
    let request = source.read_tail(1).unwrap().pop().unwrap();
    let dir = tempdir().unwrap();
    let mut log = EventLog::open(dir.path(), AgentId::generate(), 1).unwrap();
    let first = log.append(EventKind::TurnStarted).unwrap();
    assert!(log.append(request.kind).is_err());
    assert_eq!(log.last_seq(), first.seq);
    assert!(!dir.path().join("events.1.jsonl").exists());
    assert_eq!(log.read_page(0, 10).unwrap(), [first]);
}

#[test]
fn event_identity_rejects_misfiled_permission_payload() {
    let h = Harness::new(DEFAULT);
    let (id, request, log) = recovery_permission_log(&h, AgentState::WaitingPermission);
    let mut event = log.read_tail(1).unwrap().pop().unwrap();
    drop(log);
    let EventKind::PermissionRequested { permission } = &mut event.kind else {
        unreachable!()
    };
    permission.agent_id = AgentId::generate();
    let path = h
        .paths
        .state_dir
        .join("agents")
        .join(id.as_str())
        .join("events.jsonl");
    std::fs::write(path, serde_json::to_vec(&event).unwrap()).unwrap();
    h.manager.recover_on_startup().unwrap();
    let events = h.events(&id);
    assert!(
        resolutions(&events)
            .iter()
            .all(|(resolved, _)| resolved != &request)
    );
    assert!(
        !events
            .iter()
            .any(|kind| matches!(kind, EventKind::PermissionRequested { .. }))
    );
}

#[test]
fn restart_history_cancels_before_the_request_rotates_out() {
    check_restart_history(true);
}

#[test]
fn restart_history_keeps_the_original_permission_scan_budget() {
    check_restart_history(false);
}

fn check_restart_history(rotate: bool) {
    let h = Harness::with_config(
        DEFAULT,
        DaemonConfig {
            events_max_bytes: if rotate {
                4096
            } else {
                2 * MAX_EVENTS_PAGE_BYTES as u64
            },
            ..DaemonConfig::default()
        },
    );
    let (id, request, log) = recovery_permission_log(&h, AgentState::WaitingPermission);
    let dir = h.paths.state_dir.join("agents").join(id.as_str());
    let turn = dgc_protocol::ids::TurnId::generate();
    let mut events = log.read_tail(2).unwrap();
    drop(log);
    // Synthetic interrupted turn with a request just inside the retained tail.
    for event in &mut events {
        event.turn_id = Some(turn.clone());
    }
    let line = |event: &AgentEvent| format!("{}\n", serde_json::to_string(event).unwrap());
    let request_line = line(&events[1]);
    let prefix = line(&events[0]) + &request_line;
    let mut output = String::new();
    let target = if rotate {
        4096
    } else {
        MAX_EVENTS_PAGE_BYTES - request_line.len() - 32
    };
    let chunks = if rotate { 1 } else { 3 };
    for i in 0..chunks {
        let mut event = AgentEvent {
            seq: 3 + i as u64,
            kind: answer("", false),
            ..events[1].clone()
        };
        let len = (target - output.len()) / (chunks - i) - line(&event).len();
        event.kind = answer("x".repeat(len), false);
        output.push_str(&line(&event));
    }
    assert_eq!(output.len(), target);
    let current = dir.join("events.jsonl");
    if rotate {
        std::fs::write(dir.join("events.1.jsonl"), prefix).unwrap();
        std::fs::write(&current, output).unwrap();
    } else {
        std::fs::write(&current, prefix + &output).unwrap();
    }
    let interrupted = h.manager.get(&id).unwrap();
    h.manager.recover_on_startup().unwrap();
    // Retry with the same agent record and the already committed events.
    // This models another restart before the stopped record was saved.
    h.store.put_agent(&interrupted).unwrap();
    h.manager.recover_on_startup().unwrap();
    let tail = h
        .manager
        .events_page(&AgentEventsParams {
            agent_id: id,
            since_seq: 0,
            limit: 10,
            tail: Some(10),
        })
        .unwrap();
    let kinds: Vec<_> = tail.iter().map(|event| event.kind.clone()).collect();
    assert_eq!(resolutions(&kinds), [(request, Resolution::Cancelled)]);
    let recovered = &tail[tail.len() - 4..];
    assert_eq!(recovered[0].turn_id.as_ref(), Some(&turn));
    assert!(matches!(
        recovered[0].kind,
        EventKind::TurnCompleted {
            outcome: dgc_protocol::event::TurnOutcome::Unknown,
            ..
        }
    ));
    assert!(matches!(
        recovered[2].kind,
        EventKind::StateChanged {
            state: AgentState::Stopped
        }
    ));
}

#[test]
fn restart_history_reclaims_only_the_abandoned_private_copy() {
    use std::os::unix::fs::{OpenOptionsExt, symlink};

    let h = Harness::new(DEFAULT);
    let (id, request, log) = recovery_permission_log(&h, AgentState::WaitingPermission);
    drop(log);
    let dir = h.paths.state_dir.join("agents").join(id.as_str());
    let staging = dir.join(".events.jsonl.recovering");
    let other = dir.join(".events.jsonl.recovering.backup");
    std::fs::write(&other, "keep").unwrap();
    symlink(&other, &staging).unwrap();
    assert!(h.manager.recover_on_startup().is_err());
    assert!(staging.is_symlink());
    assert_eq!(
        h.manager.get(&id).unwrap().state,
        AgentState::WaitingPermission
    );
    std::fs::remove_file(&staging).unwrap();
    // A killed process cannot remove the unfinished copy on its error path.
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&staging)
        .unwrap()
        .write_all(b"unfinished copy")
        .unwrap();
    h.manager.recover_on_startup().unwrap();
    assert!(!staging.exists());
    assert_eq!(std::fs::read_to_string(other).unwrap(), "keep");
    assert_eq!(
        resolutions(&h.events(&id)),
        [(request, Resolution::Cancelled)]
    );
}

#[test]
fn restart_history_exhausted_sequence_leaves_the_request_for_retry() {
    for remaining in 0..=2 {
        let h = Harness::new(DEFAULT);
        let other = recovery_agent(AgentState::Running);
        h.store.put_agent(&other).unwrap();
        let (id, _, log) = recovery_permission_log(&h, AgentState::WaitingPermission);
        let mut event = log.read_tail(1).unwrap().pop().unwrap();
        drop(log);
        event.turn_id = Some(dgc_protocol::ids::TurnId::generate());
        event.seq = u64::MAX - remaining;
        let file = h
            .paths
            .state_dir
            .join("agents")
            .join(id.as_str())
            .join("events.jsonl");
        let bytes = format!("{}\n", serde_json::to_string(&event).unwrap());
        std::fs::write(&file, &bytes).unwrap();
        assert!(h.manager.recover_on_startup().is_err());
        assert_eq!(
            h.manager.get(&id).unwrap().state,
            AgentState::WaitingPermission
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), bytes);
        assert_eq!(h.manager.get(&other.id).unwrap().state, AgentState::Stopped);
    }
}

#[test]
fn restart_permission_scan_skips_starting_and_recovers_running_and_idle() {
    let h = Harness::new(DEFAULT);
    let fixtures = [
        (AgentState::Running, true),
        // The actor can append a late request while the last stored state
        // is Idle, then crash before it saves WaitingPermission.
        (AgentState::Idle, true),
        (AgentState::Starting, false),
    ]
    .map(|(state, scan)| {
        let (agent, request, _) = recovery_permission_log(&h, state);
        (state, scan, agent, request)
    });
    h.manager.recover_on_startup().expect("recover");
    for (state, scan, agent, request) in fixtures {
        assert_eq!(
            h.manager.get(&agent).expect("get agent").state,
            AgentState::Stopped
        );
        let expected = scan.then_some((request, Resolution::Cancelled));
        assert_eq!(
            resolutions(&h.events(&agent)),
            expected.into_iter().collect::<Vec<_>>(),
            "state before restart: {state:?}"
        );
    }
}

#[test]
fn restart_permission_scan_skips_corrupt_lines() {
    let h = Harness::new(DEFAULT);
    let fixtures = [true, false].map(|already_cancelled| {
        let (agent, request, mut log) = recovery_permission_log(&h, AgentState::WaitingPermission);
        if already_cancelled {
            log.append(EventKind::PermissionResolved {
                id: request.clone(),
                resolution: Resolution::Cancelled,
            })
            .expect("record cancellation");
        }
        drop(log);
        let path = h
            .paths
            .state_dir
            .join("agents")
            .join(agent.as_str())
            .join("events.jsonl");
        let mut file = OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open synthetic log");
        file.write_all(b"{broken json}\n")
            .expect("append corrupt line");
        if !already_cancelled {
            file.write_all(b"{\"type\":")
                .expect("append partial final line");
        }
        (already_cancelled, agent, request)
    });
    h.manager.recover_on_startup().expect("recover");
    for (already_cancelled, agent, request) in fixtures {
        let events = h.events(&agent);
        assert_eq!(resolutions(&events), vec![(request, Resolution::Cancelled)]);
        assert_eq!(events.len(), 4, "already cancelled: {already_cancelled}");
        assert_eq!(
            events.last(),
            Some(&EventKind::StateChanged {
                state: AgentState::Stopped
            })
        );
        assert_eq!(
            h.manager.get(&agent).expect("get agent").state,
            AgentState::Stopped
        );
    }
}

#[tokio::test]
async fn restart_recovery_marks_running_as_stopped() {
    let dir = tempdir().expect("tempdir");
    let paths = DaemonPaths::under(dir.path());
    let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
    let mut ids = Vec::new();
    for state in [
        AgentState::Starting,
        AgentState::Running,
        AgentState::WaitingPermission,
        AgentState::Idle,
        AgentState::Stopped,
        AgentState::Failed,
        AgentState::Archived,
    ] {
        let agent = recovery_agent(state);
        store.put_agent(&agent).expect("put agent");
        ids.push((agent.id, state));
    }

    let (sessions_tx, _sessions) = mpsc::unbounded_channel();
    let manager = new_manager(
        &store,
        &paths,
        DEFAULT,
        sessions_tx,
        DaemonConfig::default(),
    );
    manager.recover_on_startup().expect("recover");

    for (id, before) in ids {
        let after = manager.get(&id).expect("get").state;
        let expected = match before {
            AgentState::Starting
            | AgentState::Running
            | AgentState::WaitingPermission
            | AgentState::Idle => AgentState::Stopped,
            other => other,
        };
        assert_eq!(after, expected, "from {before:?}");
        let events: Vec<AgentEvent> = manager
            .events_page(&AgentEventsParams {
                agent_id: id.clone(),
                since_seq: 0,
                limit: 10,
                tail: None,
            })
            .expect("events");
        let stopped_event = events.iter().any(|e| {
            e.kind
                == EventKind::StateChanged {
                    state: AgentState::Stopped,
                }
        });
        assert_eq!(stopped_event, expected != before, "event for {before:?}");
    }
}

#[tokio::test]
async fn slow_subscriber_does_not_block_other_agents() {
    let mut h = Harness::new(DEFAULT);
    // Never read from this receiver.
    let _stalled = h.manager.subscribe(None);

    let (noisy, noisy_session) = h.running("noisy").await;
    let (quiet, quiet_session) = h.running("quiet").await;
    for i in 0..3000 {
        noisy_session
            .emit(ProviderEvent::Event(EventKind::AssistantText {
                text: format!("chunk {i}"),
                final_: false,
            }))
            .await;
    }
    quiet_session.emit(turn_completed()).await;
    h.wait_state(&quiet.id, AgentState::Idle).await;

    noisy_session.emit(turn_completed()).await;
    h.wait_state(&noisy.id, AgentState::Idle).await;
    let noisy_events = h.events(&noisy.id).len();
    // Starting, prompt, Running, 3000 chunks, TurnCompleted, Idle; the page
    // limit caps the read at 1000.
    assert_eq!(noisy_events, 1000);

    // A fresh subscriber sees live events.
    let mut live = h.manager.subscribe(Some(quiet.id.clone()));
    assert_eq!(
        h.send(&quiet.id, "again", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    let event = timeout(WAIT, async {
        loop {
            let event = live.recv().await.expect("live event");
            if event.agent_id == quiet.id {
                return event;
            }
        }
    })
    .await
    .expect("live event in time");
    assert_eq!(
        event.kind,
        EventKind::UserMessage {
            text: "again".to_owned(),
            behavior: SendBehavior::Queue
        }
    );
}

#[tokio::test]
async fn shutdown_all_stops_live_sessions() {
    let mut h = Harness::new(DEFAULT);
    let (a, mut sa) = h.running("a").await;
    let (b, mut sb) = h.running("b").await;
    h.manager.shutdown_all(Duration::from_secs(2)).await;
    assert_eq!(sa.next_call().await, Call::Shutdown);
    assert_eq!(sb.next_call().await, Call::Shutdown);
    for id in [&a.id, &b.id] {
        assert_eq!(h.manager.get(id).expect("get").state, AgentState::Stopped);
    }
}

/// Task 13 drives the manager from per-connection tasks: its futures must be `Send`.
#[test]
fn manager_futures_are_send() {
    fn assert_send<T: Send>(_: &T) {}
    fn check(manager: &AgentManager, params: AgentCreateParams, send: AgentSendParams) {
        assert_send(&manager.create(params));
        assert_send(&manager.send(send));
        assert_send(&manager.resume(&AgentId::generate()));
        assert_send(&manager.archive(&AgentId::generate()));
        assert_send(&manager.shutdown_all(Duration::from_secs(1)));
    }
    let _ = check;
}

/// Give the actor time to apply anything still buffered.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn stale_turn_completed_after_interrupt_is_ignored() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    assert_eq!(
        h.send(&agent.id, "queued", SendBehavior::Queue).await,
        SendOutcome::Queued
    );

    // The old turn ends just as the interrupt arrives: its TurnCompleted is
    // buffered before `interrupt` returns.
    session
        .interrupt_emits
        .lock()
        .expect("emits lock")
        .push(turn_completed());
    assert_eq!(
        h.send(&agent.id, "now", SendBehavior::Interrupt).await,
        SendOutcome::InterruptedAndSent
    );
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(session.next_call().await, Call::SendUser("now".to_owned()));
    settle().await;
    // The new turn is still running; the interrupt discarded the queue.
    session.assert_no_call();
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Running
    );
    assert!(h.queue_texts(&agent.id).is_empty());
    assert!(h.events(&agent.id).contains(&EventKind::TurnCompleted {
        usage: None,
        outcome: dgc_protocol::event::TurnOutcome::Interrupted
    }));

    // The new turn's own completion idles the agent (nothing queued).
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    session.assert_no_call();
    assert_eq!(
        h.send(&agent.id, "again", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(
        session.next_call().await,
        Call::SendUser("again".to_owned())
    );

    // Plain interrupt: the stale completion does not idle the next turn.
    session
        .interrupt_emits
        .lock()
        .expect("emits lock")
        .push(turn_completed());
    h.manager.interrupt(&agent.id).await.expect("interrupt");
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(
        h.send(&agent.id, "after", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(
        session.next_call().await,
        Call::SendUser("after".to_owned())
    );
    settle().await;
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Running
    );
}

#[tokio::test]
async fn stale_permission_request_after_interrupt_is_dropped() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    session
        .interrupt_emits
        .lock()
        .expect("emits lock")
        .push(permission_request("old"));
    h.manager.interrupt(&agent.id).await.expect("interrupt");
    assert_eq!(session.next_call().await, Call::Interrupt);
    settle().await;
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Idle
    );
    assert!(h.manager.pending_permissions(None).is_empty());

    // Same when the interrupt is part of a send.
    assert_eq!(
        h.send(&agent.id, "go", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(session.next_call().await, Call::SendUser("go".to_owned()));
    session
        .interrupt_emits
        .lock()
        .expect("emits lock")
        .push(permission_request("old-2"));
    assert_eq!(
        h.send(&agent.id, "redo", SendBehavior::Interrupt).await,
        SendOutcome::InterruptedAndSent
    );
    settle().await;
    assert_eq!(
        h.manager.get(&agent.id).expect("get").state,
        AgentState::Running
    );
    assert!(h.manager.pending_permissions(None).is_empty());
    assert!(
        !h.events(&agent.id)
            .iter()
            .any(|k| matches!(k, EventKind::PermissionRequested { .. }))
    );
}

#[tokio::test]
async fn interrupt_defers_buffered_exit_and_does_not_send_replacement() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    session
        .interrupt_emits
        .lock()
        .expect("emits lock")
        .push(ProviderEvent::Exited {
            success: false,
            stderr_tail: "synthetic exit".to_owned(),
        });

    let error = h
        .manager
        .send(AgentSendParams {
            agent_id: agent.id.clone(),
            text: "replacement".to_owned(),
            behavior: SendBehavior::Interrupt,
        })
        .await
        .expect_err("provider exited");
    assert!(error.to_string().contains("provider session has exited"));
    assert_eq!(session.next_call().await, Call::Interrupt);
    h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(!h.events(&agent.id).iter().any(|event| matches!(
        event, EventKind::UserMessage { text, .. } if text == "replacement"
    )));
}

#[tokio::test]
async fn wedged_interrupt_fails_agent_and_archive_succeeds() {
    let mut h = Harness::new(Options {
        interrupt_hangs: true,
        ..DEFAULT
    });
    let (agent, mut session) = h.running("first").await;
    let err = timeout(WAIT, h.manager.interrupt(&agent.id))
        .await
        .expect("interrupt is bounded")
        .expect_err("timed out");
    assert!(matches!(err, AgentError::Provider(_)), "{err:?}");
    assert_eq!(session.next_call().await, Call::Interrupt);
    let failed = h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("interrupt timed out")),
        "{failed:?}"
    );
    assert_eq!(session.next_call().await, Call::Shutdown);
    let archived = timeout(WAIT, h.manager.archive(&agent.id))
        .await
        .expect("archive in time")
        .expect("archive");
    assert_eq!(archived.state, AgentState::Archived);
}

#[tokio::test]
async fn hung_start_fails_agent() {
    let h = Harness::new(Options {
        start_hangs: true,
        ..DEFAULT
    });
    let agent = h.create("first").await;
    let failed = h.wait_state(&agent.id, AgentState::Failed).await;
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("start timed out")),
        "{failed:?}"
    );
}

#[tokio::test]
async fn failed_start_keeps_initial_prompt_for_resume() {
    for options in [
        Options {
            fail_start: true,
            ..DEFAULT
        },
        Options {
            start_hangs: true,
            ..DEFAULT
        },
    ] {
        let mut h = Harness::new(options);
        let agent = h.create("recover this prompt").await;
        h.wait_state(&agent.id, AgentState::Failed).await;
        assert_eq!(h.queue_texts(&agent.id), ["recover this prompt"]);
        // A failed resume must leave exactly the original pending item.
        h.manager.resume(&agent.id).await.expect("resume");
        h.wait_state(&agent.id, AgentState::Failed).await;
        assert_eq!(h.queue_texts(&agent.id), ["recover this prompt"]);

        let (tx, rx) = mpsc::unbounded_channel();
        h.manager = new_manager(&h.store, &h.paths, DEFAULT, tx, DaemonConfig::default());
        h.sessions = rx;
        h.manager.resume(&agent.id).await.expect("resume");
        let mut session = h.next_session().await;
        assert_eq!(session.spec.resume_session_id, None);
        assert_eq!(
            session.next_call().await,
            Call::SendUser("recover this prompt".to_owned())
        );
        h.wait_state(&agent.id, AgentState::Running).await;
        assert!(h.queue_texts(&agent.id).is_empty());
        session.emit(turn_completed()).await;
        h.wait_state(&agent.id, AgentState::Idle).await;
        session.assert_no_call();
    }
}

#[tokio::test]
async fn events_tail_param_returns_last_n() {
    let mut h = Harness::new(DEFAULT);
    let (agent, session) = h.running("first").await;
    for _ in 0..1100 {
        session
            .emit(ProviderEvent::Event(EventKind::AssistantText {
                text: "sample".to_owned(),
                final_: false,
            }))
            .await;
    }
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    let end = dgc_daemon::handlers::agent_events(
        &h.manager,
        serde_json::json!({"agent_id": agent.id, "since_seq": 1100}),
    )
    .expect("agent.events");
    let last = end["events"]
        .as_array()
        .expect("events")
        .last()
        .expect("last event")["seq"]
        .as_u64()
        .expect("seq");
    let request = |tail| {
        let response = dgc_daemon::handlers::agent_events(
            &h.manager,
            serde_json::json!({"agent_id": agent.id, "since_seq": last + 1, "limit": 1, "tail": tail}),
        ).expect("agent.events");
        serde_json::from_value::<Vec<AgentEvent>>(response["events"].clone()).expect("events")
    };
    assert_eq!(
        request(3).iter().map(|event| event.seq).collect::<Vec<_>>(),
        (last - 2..=last).collect::<Vec<_>>()
    );
    assert_eq!(request(2000).len(), 1000);
    assert!(request(0).is_empty());
}

#[tokio::test]
async fn events_reverse_cursor_excludes_upper_bound() {
    let mut h = Harness::new(DEFAULT);
    let (agent, session) = h.running("first").await;
    for _ in 0..6 {
        session
            .emit(ProviderEvent::Event(EventKind::AssistantText {
                text: "x".repeat(160 * 1024),
                final_: true,
            }))
            .await;
    }
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    let request = |params| {
        let response =
            dgc_daemon::handlers::agent_events(&h.manager, params).expect("agent.events");
        serde_json::from_value::<Vec<AgentEvent>>(response["events"].clone()).expect("events")
    };
    let tail = request(serde_json::json!({"agent_id":agent.id,"tail":1000}));
    let before = tail.first().expect("tail events").seq;
    let page = request(serde_json::json!({
        "agent_id":agent.id,"since_seq":before,"limit":1000,"reverse":true
    }));
    assert_eq!(page.last().expect("previous page").seq + 1, before);
    let budget = dgc_protocol::methods::MAX_EVENTS_PAGE_BYTES;
    assert!(serde_json::to_vec(&page).expect("page JSON").len() <= budget);
}

#[tokio::test]
async fn buffered_turn_completed_is_applied_before_a_later_command() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    // The provider finished the turn before the user's message arrived, so
    // the message starts a new turn instead of being queued. Repeated because
    // an unordered choice would pass by chance half of the time.
    for i in 0..20 {
        session.emit(turn_completed()).await;
        let text = format!("next {i}");
        assert_eq!(
            h.send(&agent.id, &text, SendBehavior::Queue).await,
            SendOutcome::Sent,
            "iteration {i}"
        );
        assert_eq!(session.next_call().await, Call::SendUser(text));
    }
}

#[tokio::test]
async fn scheduled_agent_handles_a_waiting_send_before_stopping() {
    let mut h = Harness::new(DEFAULT);
    let agent = h
        .manager
        .create_with(
            AgentCreateParams {
                workspace_id: h.workspace.id.clone(),
                title: "scheduled agent".into(),
                provider: Some(ProviderKind::Codex),
                profile: None,
                model: None,
                mode: None,
                initial_prompt: "scheduled turn".into(),
                labels: BTreeMap::new(),
                parent_id: None,
                mcp: false,
            },
            CreateOptions {
                stop_when_idle: true,
                archive_when_done: false,
            },
        )
        .await
        .expect("create");
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("scheduled turn".into())
    );
    h.wait_state(&agent.id, AgentState::Running).await;

    // In this current-thread runtime both messages are buffered before
    // the actor next runs. It handles TurnCompleted first.
    session.emit(turn_completed()).await;
    assert_eq!(
        h.send(&agent.id, "follow-up", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(
        session.next_call().await,
        Call::SendUser("follow-up".into())
    );

    session.emit(turn_completed()).await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.wait_state(&agent.id, AgentState::Stopped).await;
}

#[tokio::test]
async fn a_huge_prompt_is_stored_in_bounded_chunks() {
    let mut h = Harness::new(DEFAULT);
    let prompt = "p".repeat(2 * 1024 * 1024);
    let (agent, mut session) = h.running(&prompt).await;
    let followup = "q".repeat(2 * 1024 * 1024);
    session
        .emit(ProviderEvent::TurnCompleted {
            turn_id: None,
            usage: None,
            outcome: dgc_protocol::event::TurnOutcome::Succeeded,
        })
        .await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    assert_eq!(
        h.send(&agent.id, &followup, SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(session.next_call().await, Call::SendUser(followup.clone()));

    let mut events = Vec::new();
    loop {
        let since = events.last().map_or(0, |e: &AgentEvent| e.seq);
        let page = h
            .manager
            .events_page(&AgentEventsParams {
                agent_id: agent.id.clone(),
                since_seq: since,
                limit: 1000,
                tail: None,
            })
            .expect("events page");
        if page.is_empty() {
            break;
        }
        events.extend(page);
    }
    let mut texts: Vec<String> = Vec::new();
    for event in &events {
        let size = serde_json::to_vec(event).expect("serialize").len();
        assert!(size < dgc_protocol::MAX_MESSAGE_BYTES / 2, "{size} bytes");
        if let EventKind::UserMessage { text, .. } = &event.kind {
            texts.push(text.clone());
        }
    }
    assert!(texts.len() >= 16, "{} user chunks", texts.len());
    assert_eq!(texts.concat(), format!("{prompt}{followup}"));
}

#[tokio::test]
async fn recovery_guard_queue_write_error_prevents_dispatch() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    h.send(&agent.id, "later", SendBehavior::Queue).await;
    let path = h.queue_path(&agent.id);
    let backup = path.with_extension("backup");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();
    session.emit(turn_completed()).await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.wait_state(&agent.id, AgentState::Failed).await;
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();
    h.manager.resume(&agent.id).await.unwrap();
    let mut resumed = h.next_session().await;
    assert_eq!(resumed.next_call().await, Call::SendUser("later".into()));
    resumed.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    assert!(h.queue_texts(&agent.id).is_empty());
}

#[tokio::test]
async fn recovery_guard_resume_retries_only_unaccepted_queue_heads() {
    use dgc_protocol::event::TurnOutcome;

    for (error, retry) in [
        (ProviderError::Protocol("request rejected".into()), true),
        (ProviderError::AmbiguousTurn, true),
        (ProviderError::ExitedBeforeSend, true),
        (ProviderError::TimedOut("send_user"), false),
        (ProviderError::Io("lost response".into()), false),
        (ProviderError::Exited, false),
    ] {
        let mut h = Harness::new(DEFAULT);
        let (agent, mut session) = h.running("first").await;
        for text in ["second", "third"] {
            h.send(&agent.id, text, SendBehavior::Queue).await;
        }
        session.delay_next_send().send(error).unwrap();
        session.emit(turn_completed()).await;
        assert_eq!(session.next_call().await, Call::SendUser("second".into()));
        h.wait_state(&agent.id, AgentState::Failed).await;
        let (remaining, outcome) = if retry {
            (vec!["second", "third"], TurnOutcome::Failed)
        } else {
            (vec!["third"], TurnOutcome::Unknown)
        };
        assert_eq!(h.queue_texts(&agent.id), remaining);
        let events = h.events(&agent.id);
        assert!(events.contains(&EventKind::TurnCompleted {
            outcome,
            usage: None
        }));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, EventKind::UserMessage { text, .. } if text == "second"))
        );
        h.manager.resume(&agent.id).await.unwrap();
        let mut resumed = h.next_session().await;
        for text in remaining {
            assert_eq!(resumed.next_call().await, Call::SendUser(text.into()));
            resumed.emit(turn_completed()).await;
        }
        h.wait_state(&agent.id, AgentState::Idle).await;
        assert!(h.queue_texts(&agent.id).is_empty());
    }
}

#[tokio::test]
async fn recovery_guard_rejection_survives_queue_restore_failure() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    h.send(&agent.id, "second", SendBehavior::Queue).await;
    let reply = session.delay_next_send();
    session.emit(turn_completed()).await;
    assert_eq!(session.next_call().await, Call::SendUser("second".into()));
    let path = h.queue_path(&agent.id);
    std::fs::rename(&path, path.with_extension("backup")).unwrap();
    std::fs::create_dir(&path).unwrap();
    reply
        .send(ProviderError::Protocol("request rejected".into()))
        .unwrap();
    let failed = h.wait_state(&agent.id, AgentState::Failed).await;
    let message = failed.last_error.unwrap();
    assert!(
        message.contains("request rejected") && message.contains("queue.json"),
        "{message}"
    );
    assert!(h.events(&agent.id).contains(&EventKind::TurnCompleted {
        outcome: dgc_protocol::event::TurnOutcome::Failed,
        usage: None,
    }));
}

#[test]
fn dispatch_guard_crash_during_idle_send_recovers_new_turn_as_unknown() {
    let mut h = Harness::new(DEFAULT);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (id, turn, reply) = runtime.block_on(async {
        let (agent, mut session) = h.running("first").await;
        session.emit(turn_completed()).await;
        h.wait_state(&agent.id, AgentState::Idle).await;
        let reply = session.delay_next_send();
        tokio::select! {
            call = session.next_call() => assert_eq!(call, Call::SendUser("second".into())),
            _ = h.send(&agent.id, "second", SendBehavior::Queue) => panic!("send should be pending"),
        }
        assert_eq!(h.manager.get(&agent.id).unwrap().state, AgentState::Running);
        let turn = session.turn.lock().unwrap().clone().unwrap();
        (agent.id, turn, reply)
    });
    drop(runtime);
    assert!(reply.is_closed());
    let (tx, _rx) = mpsc::unbounded_channel();
    h.manager = new_manager(&h.store, &h.paths, DEFAULT, tx, DaemonConfig::default());
    h.manager.recover_on_startup().unwrap();
    let events = h
        .manager
        .events_page(&AgentEventsParams {
            agent_id: id,
            since_seq: 0,
            limit: 100,
            tail: None,
        })
        .unwrap();
    let kinds: Vec<_> = events
        .into_iter()
        .filter(|e| e.turn_id.as_ref() == Some(&turn))
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            EventKind::UserMessage {
                text: "second".into(),
                behavior: SendBehavior::Queue
            },
            EventKind::TurnStarted,
            EventKind::StateChanged {
                state: AgentState::Running
            },
            EventKind::TurnCompleted {
                outcome: dgc_protocol::event::TurnOutcome::Unknown,
                usage: None
            },
        ]
    );
}

#[tokio::test]
async fn dispatch_guard_failed_log_rotation_prevents_idle_send() {
    let mut h = Harness::with_config(
        DEFAULT,
        DaemonConfig {
            events_max_bytes: 4096,
            ..Default::default()
        },
    );
    let (agent, mut session) = h.running("first").await;
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    std::fs::create_dir(h.queue_path(&agent.id).with_file_name("events.1.jsonl")).unwrap();
    let result = h
        .manager
        .send(AgentSendParams {
            agent_id: agent.id.clone(),
            text: "x".repeat(5000),
            behavior: SendBehavior::Queue,
        })
        .await;
    assert!(matches!(result, Err(AgentError::Storage(_))), "{result:?}");
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.wait_state(&agent.id, AgentState::Failed).await;
}

#[tokio::test]
async fn dispatch_guard_replacement_io_loss_ends_the_new_turn_and_session() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    session
        .delay_next_send()
        .send(ProviderError::Io("lost reply".into()))
        .unwrap();
    let result = h
        .manager
        .send(AgentSendParams {
            agent_id: agent.id.clone(),
            text: "second".into(),
            behavior: SendBehavior::Interrupt,
        })
        .await;
    assert!(matches!(result, Err(AgentError::Provider(_))));
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(session.next_call().await, Call::SendUser("second".into()));
    let outcomes: Vec<_> = h
        .events(&agent.id)
        .into_iter()
        .filter_map(|e| match e {
            EventKind::TurnCompleted { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    use dgc_protocol::event::TurnOutcome;
    assert_eq!(outcomes, [TurnOutcome::Interrupted, TurnOutcome::Unknown]);
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.wait_state(&agent.id, AgentState::Failed).await;
}

#[test]
fn recovery_guard_crash_during_queued_send_never_replays_the_head() {
    let mut h = Harness::new(DEFAULT);
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let rt = runtime();
    let (id, reply) = rt.block_on(async {
        let (agent, mut session) = h.running("first").await;
        for text in ["second", "third"] {
            h.send(&agent.id, text, SendBehavior::Queue).await;
        }
        let reply = session.delay_next_send();
        session.emit(turn_completed()).await;
        assert_eq!(session.next_call().await, Call::SendUser("second".into()));
        (agent.id, reply)
    });
    // Lose the actor between the provider receiving the input and replying.
    drop(rt);
    assert!(reply.is_closed());
    let (tx, rx) = mpsc::unbounded_channel();
    h.manager = new_manager(&h.store, &h.paths, DEFAULT, tx, DaemonConfig::default());
    h.sessions = rx;
    h.manager.recover_on_startup().unwrap();
    assert!(h.events(&id).contains(&EventKind::TurnCompleted {
        outcome: dgc_protocol::event::TurnOutcome::Unknown,
        usage: None,
    }));
    assert_eq!(h.queue_texts(&id), ["third"]);
    runtime().block_on(async {
        h.manager.resume(&id).await.unwrap();
        let mut resumed = h.next_session().await;
        assert_eq!(resumed.next_call().await, Call::SendUser("third".into()));
        resumed.emit(turn_completed()).await;
        h.wait_state(&id, AgentState::Idle).await;
    });
}

#[tokio::test]
async fn recovery_guard_failed_queue_discard_rejects_interrupt_and_replacement() {
    for behavior in [
        None,
        Some(SendBehavior::Interrupt),
        Some(SendBehavior::Steer),
    ] {
        let mut h = Harness::new(Options {
            steer_supported: false,
            ..DEFAULT
        });
        let (agent, mut session) = h.running("first").await;
        h.send(&agent.id, "later", SendBehavior::Queue).await;
        let path = h.queue_path(&agent.id);
        std::fs::rename(&path, path.with_extension("backup")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let result = match behavior {
            None => h.manager.interrupt(&agent.id).await,
            Some(behavior) => h
                .manager
                .send(AgentSendParams {
                    agent_id: agent.id.clone(),
                    text: "replacement".into(),
                    behavior,
                })
                .await
                .map(drop),
        };
        assert!(
            matches!(result, Err(AgentError::Storage(_))),
            "{behavior:?}: {result:?}"
        );
        if behavior == Some(SendBehavior::Steer) {
            assert_eq!(session.next_call().await, Call::Steer("replacement".into()));
        }
        assert_eq!(session.next_call().await, Call::Interrupt);
        assert_eq!(session.next_call().await, Call::Shutdown);
        h.wait_state(&agent.id, AgentState::Failed).await;
        assert!(
            !h.events(&agent.id)
                .iter()
                .any(|e| matches!(e, EventKind::QueueDiscarded { .. }))
        );
    }
}

#[tokio::test]
async fn interrupt_discards_the_queue_and_records_it() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    assert_eq!(
        h.send(&agent.id, "X", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    assert_eq!(h.queue_texts(&agent.id), vec!["X"]);

    h.manager.interrupt(&agent.id).await.expect("interrupt");
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert!(h.queue_texts(&agent.id).is_empty(), "queue.json is cleared");
    assert!(h.events(&agent.id).contains(&EventKind::QueueDiscarded {
        text: "X".to_owned(),
        behavior: SendBehavior::Queue
    }));

    // A later turn does not pick X up.
    assert_eq!(
        h.send(&agent.id, "Y", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(session.next_call().await, Call::SendUser("Y".to_owned()));
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    settle().await;
    session.assert_no_call();
}

#[tokio::test]
async fn interrupting_send_discards_the_queue_before_sending() {
    let mut h = Harness::new(DEFAULT);
    let (agent, mut session) = h.running("first").await;
    assert_eq!(
        h.send(&agent.id, "X", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    assert_eq!(
        h.send(&agent.id, "Y", SendBehavior::Interrupt).await,
        SendOutcome::InterruptedAndSent
    );
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(session.next_call().await, Call::SendUser("Y".to_owned()));
    assert!(h.queue_texts(&agent.id).is_empty());
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    settle().await;
    session.assert_no_call();

    let events = h.events(&agent.id);
    let discarded = events
        .iter()
        .position(|e| {
            *e == EventKind::QueueDiscarded {
                text: "X".to_owned(),
                behavior: SendBehavior::Queue,
            }
        })
        .expect("discard recorded");
    let sent = events
        .iter()
        .position(|e| {
            *e == EventKind::UserMessage {
                text: "Y".to_owned(),
                behavior: SendBehavior::Interrupt,
            }
        })
        .expect("Y recorded");
    assert!(discarded < sent, "the queue is cleared before Y is sent");
}

/// Kinds of the user-message and turn-start events, in log order, with the
/// message text for user messages.
fn turn_markers(events: &[EventKind]) -> Vec<String> {
    events
        .iter()
        .filter_map(|k| match k {
            EventKind::UserMessage { text, .. } => Some(format!("user:{text}")),
            EventKind::TurnStarted => Some("turn_started".to_owned()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn turn_started_follows_each_user_message() {
    let mut h = Harness::new(DEFAULT);
    // Initial prompt.
    let (agent, mut session) = h.running("first").await;
    assert_eq!(
        turn_markers(&h.events(&agent.id)),
        vec!["user:first", "turn_started"]
    );

    // A steer joins the running turn: no new turn.
    assert_eq!(
        h.send(&agent.id, "nudge", SendBehavior::Steer).await,
        SendOutcome::Steered
    );
    assert_eq!(session.next_call().await, Call::Steer("nudge".to_owned()));

    // A queued message starts a turn when the previous one completes.
    assert_eq!(
        h.send(&agent.id, "second", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    session.emit(turn_completed()).await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("second".to_owned())
    );
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;

    // Idle send.
    assert_eq!(
        h.send(&agent.id, "third", SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    assert_eq!(
        session.next_call().await,
        Call::SendUser("third".to_owned())
    );

    // Interrupting send.
    assert_eq!(
        h.send(&agent.id, "fourth", SendBehavior::Interrupt).await,
        SendOutcome::InterruptedAndSent
    );
    assert_eq!(session.next_call().await, Call::Interrupt);
    assert_eq!(
        session.next_call().await,
        Call::SendUser("fourth".to_owned())
    );

    assert_eq!(
        turn_markers(&h.events(&agent.id)),
        vec![
            "user:first",
            "turn_started",
            "user:nudge",
            "user:second",
            "turn_started",
            "user:third",
            "turn_started",
            "user:fourth",
            "turn_started",
        ]
    );
}

#[tokio::test]
async fn turn_started_follows_the_queue_head_sent_after_resume() {
    let mut h = Harness::new(DEFAULT);
    let (agent, session) = h.running("first").await;
    assert_eq!(
        h.send(&agent.id, "later", SendBehavior::Queue).await,
        SendOutcome::Queued
    );
    // The provider dies; the queue stays persisted.
    session
        .emit(ProviderEvent::Exited {
            success: false,
            stderr_tail: "boom".to_owned(),
        })
        .await;
    h.wait_state(&agent.id, AgentState::Failed).await;

    h.manager.resume(&agent.id).await.expect("resume");
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("later".to_owned())
    );
    h.wait_state(&agent.id, AgentState::Running).await;
    assert_eq!(
        turn_markers(&h.events(&agent.id)),
        vec!["user:first", "turn_started", "user:later", "turn_started"]
    );
}

#[tokio::test]
async fn a_chunked_prompt_records_one_turn_start_after_the_last_chunk() {
    let mut h = Harness::new(DEFAULT);
    let prompt = "p".repeat(2 * 1024 * 1024);
    let (agent, _session) = h.running(&prompt).await;
    let mut events: Vec<AgentEvent> = Vec::new();
    loop {
        let since = events.last().map_or(0, |e| e.seq);
        let page = h
            .manager
            .events_page(&AgentEventsParams {
                agent_id: agent.id.clone(),
                since_seq: since,
                limit: 1000,
                tail: None,
            })
            .expect("events page");
        if page.is_empty() {
            break;
        }
        events.extend(page);
    }
    let kinds: Vec<EventKind> = events.into_iter().map(|e| e.kind).collect();
    let markers = turn_markers(&kinds);
    assert!(markers.len() >= 9, "{} markers", markers.len());
    assert_eq!(markers.last().map(String::as_str), Some("turn_started"));
    assert_eq!(markers.iter().filter(|m| *m == "turn_started").count(), 1);
}

#[tokio::test]
async fn event_log_handles_are_bounded() {
    let mut h = Harness::new(DEFAULT);
    // Three agents stay live and keep their handles.
    let mut live = Vec::new();
    for i in 0..3 {
        live.push(h.running(&format!("live {i}")).await);
    }
    let mut archived = Vec::new();
    let mut sessions = Vec::new();
    for i in 0..100 {
        let agent = h.create(&format!("a{i}")).await;
        sessions.push(h.next_session().await);
        h.manager.archive(&agent.id).await.expect("archive");
        archived.push(agent);
    }
    // Archiving drops the handle.
    assert!(
        h.manager.open_log_handles() <= 3 + 64,
        "{} handles",
        h.manager.open_log_handles()
    );
    // Reading non-live agents re-opens logs but stays bounded.
    for agent in &archived {
        assert!(!h.events(&agent.id).is_empty(), "archived log is readable");
        assert!(
            h.manager.open_log_handles() <= 3 + 64,
            "{} handles",
            h.manager.open_log_handles()
        );
    }
    assert!(h.manager.open_log_handles() >= 3, "live handles are kept");

    // Live agents still append through their cached handle.
    let (agent, session) = &live[0];
    session.emit(turn_completed()).await;
    h.wait_state(&agent.id, AgentState::Idle).await;
    assert!(h.events(&agent.id).contains(&EventKind::TurnCompleted {
        usage: None,
        outcome: dgc_protocol::event::TurnOutcome::Succeeded
    }));
    drop(sessions);
}

async fn handoff_rpc(
    h: &Harness,
    params: serde_json::Value,
) -> Result<serde_json::Value, dgc_protocol::rpc::RpcError> {
    dgc_daemon::handlers::agent_handoff(&h.manager, params).await
}

fn stored_handoff_source(h: &Harness, provider: ProviderKind, events: Vec<EventKind>) -> AgentId {
    let id = AgentId::generate();
    h.store
        .put_agent(&Agent {
            id: id.clone(),
            workspace_id: h.workspace.id.clone(),
            title: "Source title".to_owned(),
            provider,
            model: Some("source-only-model".to_owned()),
            mode: Some("source-only-mode".to_owned()),
            auto_approve: false,
            stop_when_idle: false,
            provider_session_id: Some("source-only-session".to_owned()),
            state: AgentState::Stopped,
            parent_id: None,
            mcp: false,
            depth: 0,
            labels: BTreeMap::new(),
            created_at: String::new(),
            archived_at: None,
            last_error: None,
        })
        .expect("store source");
    let dir = h.paths.state_dir.join("agents").join(id.as_str());
    std::fs::create_dir(&dir).expect("agent dir");
    let mut log = dgc_daemon::events_log::EventLog::open(&dir, id.clone(), 8 * 1024 * 1024)
        .expect("open log");
    log.append(EventKind::StateChanged {
        state: AgentState::Starting,
    })
    .expect("state event");
    for event in events {
        log.append(event).expect("append event");
    }
    id
}

fn instruction(text: impl Into<String>) -> EventKind {
    EventKind::UserMessage {
        text: text.into(),
        behavior: SendBehavior::Queue,
    }
}

fn answer(text: impl Into<String>, final_: bool) -> EventKind {
    EventKind::AssistantText {
        text: text.into(),
        final_,
    }
}

async fn handoff_preview(h: &Harness, id: &AgentId) -> String {
    let result = handoff_rpc(h, serde_json::json!({"agent_id": id, "dry_run": true}))
        .await
        .expect("handoff preview");
    result["prompt"].as_str().expect("prompt").to_owned()
}

fn git_in_workspace(h: &Harness, args: &[&str]) {
    let result = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .current_dir(&h.workspace.path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git");
    assert!(result.status.success(), "{:?}", result);
}

#[tokio::test]
async fn handoff_prompt_contains_instructions_answer_git_and_log_path() {
    let h = Harness::new(DEFAULT);
    git_in_workspace(&h, &["init", "-q"]);
    let file = h.workspace.path.join("edited.txt");
    std::fs::write(&file, "before\n").expect("tracked file");
    git_in_workspace(&h, &["add", "edited.txt"]);
    std::fs::write(&file, "after\n").expect("edit tracked file");
    std::fs::write(h.workspace.path.join("untracked.txt"), "data").expect("untracked file");

    let mut events = vec![
        instruction("first instruction"),
        EventKind::TurnStarted,
        instruction("first instruction"),
        EventKind::TurnStarted,
        answer("old answer", true),
    ];
    for text in ["old instruction", "one", "two", "three", "three"] {
        events.extend([instruction(text), EventKind::TurnStarted]);
    }
    events.extend([answer("last answer ", false), answer("continued", true)]);
    let id = stored_handoff_source(&h, ProviderKind::Claude, events);
    let prompt = handoff_preview(&h, &id).await;
    let log = h
        .paths
        .state_dir
        .join("agents")
        .join(id.as_str())
        .join("events.jsonl");
    let mut after = 0;
    for expected in [
        "You are continuing work started by another coding agent (claude)",
        "Source title",
        "first instruction",
        "one",
        "two",
        "three",
        "last answer continued",
        "?? untracked.txt",
        "edited.txt |",
        &format!(
            "The full log of the previous agent is at {}.",
            log.display()
        ),
    ] {
        after += prompt[after..]
            .find(expected)
            .unwrap_or_else(|| panic!("expected {expected:?} after byte {after} in {prompt}"))
            + expected.len();
    }
    assert_eq!(prompt.matches("three").count(), 1);
    assert!(!prompt.contains("old answer"));
    assert!(!prompt.contains("old instruction"));
}

#[tokio::test]
async fn handoff_prompt_is_bounded_and_strips_control_chars() {
    let h = Harness::new(DEFAULT);
    // The JSON-escaped initial prompt crosses both chunk and normal
    // forward-page boundaries, yet fits after controls are removed.
    let initial = format!(
        "FIRST\u{7}\t\n{}{}END_FIRST",
        "\u{1}".repeat(140_000),
        "初".repeat(4800)
    );
    let mut events: Vec<_> = dgc_protocol::chunk_text(&initial)
        .into_iter()
        .map(instruction)
        .collect();
    events.extend([
        EventKind::TurnStarted,
        instruction("新".repeat(3000)),
        EventKind::TurnStarted,
        answer(format!("OLD_ANSWER{}", "文".repeat(4000)), false),
        answer("END_ANSWER\u{1b}", true),
    ]);
    let id = stored_handoff_source(&h, ProviderKind::Claude, events);
    let prompt = handoff_preview(&h, &id).await;
    assert!(prompt.len() <= 32 * 1024, "{}", prompt.len());
    assert!(prompt.contains("FIRST\t\n"));
    assert!(prompt.contains(&format!("FIRST\t\n{}END_FIRST", "初".repeat(4800))));
    assert_eq!(prompt.matches("END_FIRST").count(), 1);
    assert!(prompt.contains("…(earlier text omitted)"));
    assert!(prompt.contains("END_ANSWER"));
    assert!(!prompt.contains("OLD_ANSWER"));
    assert!(
        !prompt
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    );
    assert!(prompt.ends_with("events.jsonl.\n"));
}

#[tokio::test]
async fn event_identity_handoff_excludes_other_agents_instructions_and_answers() {
    let h = Harness::new(DEFAULT);
    let id = stored_handoff_source(
        &h,
        ProviderKind::Claude,
        vec![instruction("own instruction"), answer("own answer", true)],
    );
    let other = stored_handoff_source(
        &h,
        ProviderKind::Claude,
        vec![
            instruction("foreign instruction"),
            answer("foreign answer", true),
        ],
    );
    let agents = h.paths.state_dir.join("agents");
    let dir = agents.join(id.as_str());
    std::fs::copy(
        agents.join(other.as_str()).join("events.jsonl"),
        dir.join("events.1.jsonl"),
    )
    .unwrap();
    let prompt = handoff_preview(&h, &id).await;
    assert!(!prompt.contains("foreign"));
    assert!(prompt.contains("own instruction"));
    assert!(prompt.contains("own answer"));
    assert_eq!(h.events(&id).len(), 3);
}

#[tokio::test]
async fn handoff_prompt_excludes_env_and_account_data() {
    let h = Harness::new(DEFAULT);
    git_in_workspace(&h, &["init", "-q"]);
    std::fs::write(h.workspace.path.join(".env"), "TOKEN=credential-sentinel")
        .expect("untracked credentials file");
    let id = stored_handoff_source(
        &h,
        ProviderKind::Claude,
        vec![
            instruction("first"),
            EventKind::TurnStarted,
            EventKind::RateLimited {
                detail: serde_json::json!({"reason": "limit-sentinel", "account": "account-sentinel"}),
            },
            EventKind::Error {
                message: "error-sentinel".to_owned(),
            },
            EventKind::ToolResult {
                summary: "tool-sentinel".to_owned(),
                is_error: false,
            },
        ],
    );
    let prompt = handoff_preview(&h, &id).await;
    for excluded in ["sentinel", "source-only", "TOKEN="] {
        assert!(!prompt.contains(excluded), "{prompt}");
    }
}

#[tokio::test]
async fn handoff_defaults_to_the_other_provider() {
    let mut h = Harness::new(DEFAULT);
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("first")]);
    let result = handoff_rpc(&h, serde_json::json!({"agent_id": id, "dry_run": false}))
        .await
        .expect("handoff");
    let mut target = h.next_session().await;
    assert_eq!(result["agent"]["provider"], "codex");
    assert!(result["agent"]["model"].is_null());
    assert!(result["agent"]["mode"].is_null());
    assert_eq!(
        target.next_call().await,
        Call::SendUser(result["prompt"].as_str().expect("prompt").to_owned())
    );
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn handoff_dry_run_creates_nothing() {
    let mut h = Harness::new(DEFAULT);
    let (source, mut session) = h.running("first").await;
    let result = handoff_rpc(
        &h,
        serde_json::json!({"agent_id": source.id, "provider": "codex", "dry_run": true}),
    )
    .await
    .expect("handoff");
    assert!(result["agent"].is_null());
    assert!(result["prompt"].as_str().expect("prompt").contains("first"));
    assert_eq!(h.manager.list().expect("list").len(), 1);
    assert!(h.sessions.try_recv().is_err());
    session.assert_no_call();
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn handoff_dry_run_rejects_invalid_model_from_profile() {
    let config = toml::from_str("[profiles.target]\nprovider = 'codex'\nmodel = '-invalid'\n")
        .expect("profile config");
    let h = Harness::with_config(DEFAULT, config);
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("first")]);
    let err = handoff_rpc(
        &h,
        serde_json::json!({
            "agent_id": id, "profile": "target", "dry_run": true
        }),
    )
    .await
    .expect_err("invalid model in preview");
    assert_eq!(err.code, dgc_protocol::rpc::INVALID_PARAMS);
    assert_eq!(
        err.message,
        "model must be at most 256 bytes and must not start with '-'"
    );
}

#[tokio::test]
async fn handoff_dry_run_checks_target_availability_before_reading_logs() {
    let h = Harness::new(DEFAULT);
    let id = stored_handoff_source(&h, ProviderKind::Codex, vec![instruction("first")]);
    let path = h
        .paths
        .state_dir
        .join("agents")
        .join(id.as_str())
        .join("events.jsonl");
    std::fs::remove_file(&path).expect("remove source log");
    std::fs::create_dir(&path).expect("make source log unreadable as a file");

    let expected = dgc_daemon::handlers::agent_create(
        &h.manager,
        serde_json::json!({
            "workspace_id": h.workspace.id, "provider": "claude",
            "title": "test", "initial_prompt": "test"
        }),
    )
    .await
    .expect_err("target adapter is unavailable");
    assert_eq!(expected.code, dgc_protocol::rpc::INVALID_PARAMS);

    let error = handoff_rpc(&h, serde_json::json!({"agent_id": id, "dry_run": true}))
        .await
        .expect_err("preview must fail for the same unavailable adapter");
    assert_eq!(error, expected);
}

#[tokio::test]
async fn handoff_creates_agent_in_same_workspace_with_label() {
    let config = toml::from_str(
        "[profiles.handoff]\nprovider = 'codex'\nmode = 'full-access'\nmcp = true\n",
    )
    .expect("handoff profile");
    let mut h = Harness::with_config(DEFAULT, config);
    let (source, mut source_session) = h.running("first").await;
    for params in [
        serde_json::json!({
            "agent_id": source.id, "profile": "handoff", "dry_run": false
        }),
        serde_json::json!({
            "agent_id": source.id, "provider": "codex", "mode": "full-access", "dry_run": false
        }),
    ] {
        let result = handoff_rpc(&h, params).await.expect("handoff");
        let mut target = h.next_session().await;
        let agent: Agent = serde_json::from_value(result["agent"].clone()).expect("agent");
        assert_ne!(agent.id, source.id);
        assert_eq!(agent.title, "handoff: t");
        assert_eq!(agent.workspace_id, source.workspace_id);
        assert_eq!(
            agent.labels.get("handoff_from").map(String::as_str),
            Some(source.id.as_str())
        );
        assert!(agent.parent_id.is_none());
        assert_eq!(agent.depth, 0);
        assert!(!agent.mcp);
        assert_eq!(agent.provider, ProviderKind::Codex);
        assert_eq!(agent.mode.as_deref(), Some("full-access"));
        assert!(agent.auto_approve);
        assert_eq!(target.spec.cwd, h.workspace.path);
        assert!(target.spec.mcp.is_none());
        assert_eq!(
            target.next_call().await,
            Call::SendUser(result["prompt"].as_str().expect("prompt").to_owned())
        );
    }
    assert_eq!(
        h.manager.get(&source.id).expect("source").state,
        AgentState::Running
    );
    source_session.assert_no_call();
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn handoff_requires_active_source_and_workspace() {
    let mut h = Harness::new(DEFAULT);
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![]);
    let path = h
        .paths
        .state_dir
        .join("agents")
        .join(id.as_str())
        .join("events.jsonl");
    std::fs::remove_file(&path).expect("remove incomplete source log");
    let params = serde_json::json!({"agent_id": id, "dry_run": true});
    let result = handoff_rpc(&h, params.clone())
        .await
        .expect("preview without log");
    assert!(
        result["prompt"]
            .as_str()
            .expect("prompt")
            .contains("unavailable in the retained event log")
    );
    assert!(!path.exists(), "preview created the missing source log");

    let missing = serde_json::json!({"agent_id": AgentId::generate(), "dry_run": true});
    assert_eq!(
        handoff_rpc(&h, missing)
            .await
            .expect_err("unknown agent")
            .code,
        dgc_protocol::rpc::NOT_FOUND
    );

    h.workspace.state = WorkspaceState::Archived;
    h.store
        .put_workspace(&h.workspace)
        .expect("archive workspace");
    assert_eq!(
        handoff_rpc(&h, params.clone())
            .await
            .expect_err("archived workspace")
            .code,
        dgc_protocol::rpc::INVALID_STATE
    );

    h.workspace.state = WorkspaceState::Active;
    h.store
        .put_workspace(&h.workspace)
        .expect("activate workspace");
    h.manager.archive(&id).await.expect("archive agent");
    assert_eq!(
        handoff_rpc(&h, params)
            .await
            .expect_err("archived source")
            .code,
        dgc_protocol::rpc::INVALID_STATE
    );
}

#[tokio::test]
async fn handoff_refuses_changed_preview_without_creating_an_agent() {
    let h = Harness::new(DEFAULT);
    git_in_workspace(&h, &["init", "-q"]);
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("first")]);
    let preview = handoff_preview(&h, &id).await;
    std::fs::write(h.workspace.path.join("new.txt"), "").expect("change workspace");
    let result = handoff_rpc(
        &h,
        serde_json::json!({
            "agent_id": id, "dry_run": false, "expected_prompt": preview
        }),
    )
    .await
    .expect_err("changed preview");
    assert_eq!(result.code, dgc_protocol::rpc::INVALID_STATE);
    assert_eq!(result.message, "handoff_changed");
    assert_eq!(h.manager.list().expect("agents").len(), 1);
}

#[tokio::test]
async fn handoff_creates_with_the_exact_matching_preview() {
    let mut h = Harness::new(DEFAULT);
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("first")]);
    let preview = handoff_preview(&h, &id).await;
    let result = handoff_rpc(
        &h,
        serde_json::json!({
            "agent_id": id, "dry_run": false, "expected_prompt": preview
        }),
    )
    .await
    .expect("matching preview");
    let mut session = h.next_session().await;
    assert_eq!(result["prompt"], preview);
    assert_eq!(session.next_call().await, Call::SendUser(preview));
    h.manager.shutdown_all(WAIT).await;
}

#[tokio::test]
async fn answer_outcome_handoff_omits_an_in_progress_turn() {
    let mut h = Harness::new(DEFAULT);
    let (agent, session) = h.running("initial").await;
    let mut events = h.manager.subscribe(Some(agent.id.clone()));
    session
        .emit(ProviderEvent::Event(answer("in progress draft", true)))
        .await;
    timeout(WAIT, async {
        while !matches!(
            events.recv().await.unwrap().kind,
            EventKind::AssistantText { .. }
        ) {}
    })
    .await
    .unwrap();
    let result = handoff_rpc(
        &h,
        serde_json::json!({
            "agent_id": agent.id, "provider": "codex", "dry_run": true
        }),
    )
    .await;
    h.manager.shutdown_all(WAIT).await;
    let preview = result.expect("preview");
    let prompt = preview["prompt"].as_str().unwrap();
    assert!(!prompt.contains("in progress draft"));
}

#[tokio::test]
async fn answer_outcome_handoff_skips_unsuccessful_turns_without_error_events() {
    use dgc_protocol::event::TurnOutcome;

    let h = Harness::new(DEFAULT);
    for outcome in [
        TurnOutcome::Failed,
        TurnOutcome::Interrupted,
        TurnOutcome::Unknown,
    ] {
        let id = stored_handoff_source(
            &h,
            ProviderKind::Claude,
            vec![
                instruction("initial"),
                EventKind::TurnStarted,
                answer("previous clean answer", true),
                EventKind::TurnCompleted {
                    outcome: TurnOutcome::Succeeded,
                    usage: None,
                },
                instruction("retry"),
                EventKind::TurnStarted,
                answer("unfinished draft", true),
                EventKind::TurnCompleted {
                    outcome,
                    usage: None,
                },
            ],
        );
        let prompt = handoff_preview(&h, &id).await;
        assert!(!prompt.contains("unfinished draft"), "{outcome:?}");
        assert!(prompt.contains("Last assistant answer\nprevious clean answer"));
    }
}

#[tokio::test]
async fn handoff_keeps_last_answer_before_a_failed_or_limited_turn() {
    let h = Harness::new(DEFAULT);
    let id = stored_handoff_source(
        &h,
        ProviderKind::Claude,
        vec![
            instruction("initial"),
            EventKind::TurnStarted,
            answer("previous ", false),
            answer("real answer", true),
            EventKind::TurnCompleted {
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded,
            },
            instruction("next"),
            EventKind::TurnStarted,
            answer("old adapter 429 plan text", true),
            EventKind::RateLimited {
                detail: serde_json::json!({"reason": "http_429"}),
            },
            EventKind::TurnCompleted {
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded,
            },
            instruction("retry"),
            EventKind::TurnStarted,
            answer("partial failed answer", true),
            EventKind::Error {
                message: "synthetic plan error text".to_owned(),
            },
            EventKind::TurnCompleted {
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded,
            },
            instruction("retry again"),
            EventKind::TurnStarted,
            EventKind::RateLimited {
                detail: serde_json::json!({"reason": "http_429"}),
            },
        ],
    );
    let prompt = handoff_preview(&h, &id).await;
    assert!(
        prompt.contains("Last assistant answer\nprevious real answer"),
        "{prompt}"
    );
    for excluded in [
        "old adapter 429 plan text",
        "partial failed answer",
        "synthetic plan error text",
    ] {
        assert!(!prompt.contains(excluded), "{prompt}");
    }
}

#[tokio::test]
async fn handoff_keeps_a_completed_answer_after_a_late_failure() {
    let h = Harness::new(DEFAULT);
    for late_failure in [
        EventKind::RateLimited {
            detail: serde_json::json!({"reason": "rejected"}),
        },
        EventKind::Error {
            message: "late error".to_owned(),
        },
    ] {
        let id = stored_handoff_source(
            &h,
            ProviderKind::Claude,
            vec![
                instruction("initial"),
                EventKind::TurnStarted,
                answer("completed answer", true),
                EventKind::TurnCompleted {
                    usage: None,
                    outcome: dgc_protocol::event::TurnOutcome::Succeeded,
                },
                late_failure,
                instruction("next"),
                EventKind::TurnStarted,
            ],
        );
        let prompt = handoff_preview(&h, &id).await;
        assert!(
            prompt.contains("Last assistant answer\ncompleted answer"),
            "{prompt}"
        );
    }
}

#[tokio::test]
async fn handoff_truncates_a_100_kib_first_instruction() {
    let h = Harness::new(DEFAULT);
    // Two ASCII characters before the multibyte text make the 16 KiB cutoff
    // fall inside a character.
    let initial = format!("ss{} unrepeated suffix", "界".repeat(100 * 1024 / 3));
    let id = stored_handoff_source(
        &h,
        ProviderKind::Claude,
        vec![
            instruction(initial),
            EventKind::TurnStarted,
            answer("answer", true),
        ],
    );
    let prompt = handoff_preview(&h, &id).await;
    let prefix = format!(
        "ss{}…(truncated; the full instruction is in the log below)",
        "界".repeat((16 * 1024 - 2) / 3)
    );
    assert!(
        prompt.contains(&prefix),
        "first instruction was not clipped at 16 KiB"
    );
    assert!(!prompt.contains("unrepeated suffix"));
    assert!(prompt.contains("Last assistant answer\nanswer"));
    assert!(prompt.len() <= 32 * 1024);
}

#[tokio::test]
async fn handoff_git_output_ignores_forced_color() {
    let h = Harness::new(DEFAULT);
    git_in_workspace(&h, &["init", "-q"]);
    for key in ["color.ui", "color.status", "color.diff"] {
        git_in_workspace(&h, &["config", key, "always"]);
    }
    std::fs::write(h.workspace.path.join("a.txt"), "before\n").expect("tracked file");
    git_in_workspace(&h, &["add", "a.txt"]);
    std::fs::write(h.workspace.path.join("a.txt"), "after\n").expect("changed file");
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("initial")]);
    let prompt = handoff_preview(&h, &id).await;
    assert!(prompt.contains("AM a.txt"), "{prompt}");
    assert!(prompt.contains("a.txt | 2 +-"), "{prompt}");
    assert!(
        !prompt.contains("[31m") && !prompt.contains("[32m") && !prompt.contains("[m"),
        "{prompt}"
    );
}

#[tokio::test]
async fn handoff_git_failures_name_the_command() {
    let h = Harness::new(DEFAULT);
    let id = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("initial")]);
    std::fs::remove_dir(&h.workspace.path).expect("remove workspace directory");
    let prompt = handoff_preview(&h, &id).await;
    assert!(
        prompt.contains("git status --short\n(git status unavailable:"),
        "{prompt}"
    );
    assert!(
        prompt.contains("git diff --stat\n(git diff unavailable:"),
        "{prompt}"
    );
}

#[tokio::test]
async fn handoff_reading_a_cold_log_does_not_block_unrelated_appends() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    let h = Harness::new(DEFAULT);
    let workspace_id = h.workspace.id.clone();
    let source = stored_handoff_source(&h, ProviderKind::Claude, vec![instruction("initial")]);
    let fifo = h
        .paths
        .state_dir
        .join("agents")
        .join(source.as_str())
        .join("events.1.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo")
            .success()
    );

    let manager = Arc::new(h.manager);
    let handoff_manager = Arc::clone(&manager);
    let (opened_signal, opened) = tokio::sync::oneshot::channel();
    let (ready, reader_is_waiting) = channel();
    let (release, released) = channel();
    let (heartbeat, tick) = channel();
    let writer = std::thread::spawn(move || {
        let deadline = Instant::now() + WAIT;
        let _writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
            {
                Ok(writer) => break writer,
                Err(err)
                    if err.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("open FIFO for handoff: {err}"),
            }
        };
        std::fs::remove_file(&fifo).expect("unlink FIFO after reader opened it");
        opened_signal.send(()).expect("notify handoff runtime");
        ready.send(()).expect("notify test");
        released
            .recv_timeout(WAIT)
            .expect("release the cold reader");
    });
    let preview = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                tokio::spawn(async move {
                    opened.await.expect("reader is blocked in file I/O");
                    heartbeat.send(()).expect("notify test");
                });
                dgc_daemon::handlers::agent_handoff(
                    &handoff_manager,
                    serde_json::json!({
                        "agent_id": source, "dry_run": true
                    }),
                )
                .await
            })
    });
    reader_is_waiting
        .recv_timeout(WAIT)
        .expect("cold reader opened the FIFO");
    let other_manager = Arc::clone(&manager);
    let (appended, mut append_result) = tokio::sync::oneshot::channel();
    let other_writer = tokio::task::spawn_blocking(move || {
        let result =
            tokio::runtime::Handle::current().block_on(other_manager.create(AgentCreateParams {
                workspace_id,
                title: "other agent".to_owned(),
                provider: Some(ProviderKind::Codex),
                profile: None,
                mode: None,
                model: None,
                initial_prompt: "unrelated append".to_owned(),
                labels: BTreeMap::new(),
                parent_id: None,
                mcp: false,
            }));
        appended.send(result).expect("report creation");
    });
    let did_append = timeout(Duration::from_millis(500), &mut append_result).await;
    let runtime_responsive = tick.recv_timeout(Duration::from_millis(500)).is_ok();
    release.send(()).expect("release writer");
    writer.join().expect("writer thread");
    preview.join().expect("preview thread").expect("preview");
    other_writer.await.expect("other writer");
    manager.shutdown_all(WAIT).await;
    let appended = matches!(did_append, Ok(Ok(Ok(_))));
    assert!(
        runtime_responsive && appended,
        "cold read blocked runtime: {}, blocked another append: {}",
        !runtime_responsive,
        !appended
    );
}

#[tokio::test]
async fn long_titles_are_cut_at_a_char_boundary() {
    let h = Harness::new(DEFAULT);
    let mut params = h.create_params("prompt");
    let title = "あ".repeat(333) + "x";
    params.title.clone_from(&title);
    let created = h.manager.create(params).await.expect("create agent");
    h.manager.shutdown_all(WAIT).await;
    let stored = h.manager.get(&created.id).expect("stored agent");
    assert_eq!(stored.title, title[..255]);
}

#[tokio::test]
async fn oversized_labels_are_rejected() {
    let h = Harness::new(DEFAULT);
    let mut accepted = Vec::new();
    for labels in [
        (0..33).map(|i| (i.to_string(), String::new())).collect(),
        BTreeMap::from([("x".repeat(65), String::new())]),
        BTreeMap::from([("x".to_owned(), "é".repeat(128) + "x")]),
    ] {
        let mut params = h.create_params("prompt");
        params.labels = labels;
        match h.manager.create(params).await {
            Ok(agent) => accepted.push(agent.id),
            Err(err) => assert_eq!(err.code(), dgc_protocol::rpc::INVALID_PARAMS),
        }
    }
    h.manager.shutdown_all(WAIT).await;
    assert!(
        accepted.is_empty(),
        "accepted {} oversized label sets",
        accepted.len()
    );
    assert!(h.manager.list().expect("list agents").is_empty());
}

#[test]
fn legacy_titles_are_only_cut_in_rpc_responses() {
    let h = Harness::new(DEFAULT);
    let agent: Agent = serde_json::from_value(serde_json::json!({
        "id": AgentId::generate(), "workspace_id": h.workspace.id,
        "title": "é".repeat(200), "provider": "codex", "state": "stopped",
        "created_at": "2026-11-25T00:00:00Z", "labels": {}, "auto_approve": false
    }))
    .expect("legacy agent");
    h.store.put_agent(&agent).expect("store legacy agent");
    let get = dgc_daemon::handlers::agent_get(&h.manager, serde_json::json!({"id": agent.id}))
        .expect("get");
    let list = dgc_daemon::handlers::agent_list(&h.manager, serde_json::json!({})).expect("list");
    assert_eq!(get["title"].as_str().expect("get title").len(), 256);
    assert_eq!(list["agents"][0]["title"], get["title"]);
    assert_eq!(
        h.store
            .get_agent(&agent.id)
            .expect("load")
            .expect("stored agent")
            .title,
        agent.title
    );
}

#[tokio::test]
async fn scheduled_agent_preserved_when_provider_shutdown_fails() {
    let mut h = Harness::new(Options {
        shutdown_fails: true,
        ..DEFAULT
    });
    let agent = h
        .manager
        .create_with(
            h.create_params("scheduled turn"),
            CreateOptions {
                stop_when_idle: true,
                archive_when_done: true,
            },
        )
        .await
        .expect("scheduled launch");
    let mut session = h.next_session().await;
    assert_eq!(
        session.next_call().await,
        Call::SendUser("scheduled turn".to_owned())
    );
    session.emit(turn_completed()).await;
    assert_eq!(session.next_call().await, Call::Shutdown);
    h.manager.shutdown_all(WAIT).await;
    let stored = h.manager.get(&agent.id).expect("stored agent");
    assert_eq!(stored.state, AgentState::Stopped);
    assert!(stored.archived_at.is_none());
    assert!(!state_changes(&h.events(&agent.id)).contains(&AgentState::Archived));
}

mod ledger {
    use super::*;
    use dgc_protocol::event::TurnOutcome;
    use dgc_protocol::ids::RunId;
    use dgc_protocol::run::{Attempt, AttemptState};

    fn current(h: &Harness, run: &RunId) -> Attempt {
        h.manager.run_record(run).unwrap().tasks[0]
            .attempts
            .last()
            .unwrap()
            .clone()
    }
    fn reserve(h: &Harness) -> RunId {
        h.manager
            .reserve_run("idempotency-key", vec![h.create_params("first")])
            .unwrap()
    }

    #[test]
    fn ledger_unreadable_reservation_blocks_duplicate() {
        let h = Harness::new(DEFAULT);
        let run = reserve(&h);
        let dir = h.paths.state_dir.join("runs");
        let path = dir.join(format!("{run}.json"));
        std::fs::write(path, b"{").unwrap();
        assert!(
            h.manager
                .reserve_run("idempotency-key", vec![h.create_params("first")])
                .is_err()
        );
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn ledger_replay_and_conflict_do_not_spawn_again() {
        use std::os::unix::fs::PermissionsExt;
        let mut h = Harness::new(DEFAULT);
        let run = reserve(&h);
        let a = current(&h, &run);
        assert_eq!(a.state, AttemptState::Reserved);
        let path = h.paths.state_dir.join("runs").join(format!("{run}.json"));
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let task = h.create_params("first");
        let mut value = serde_json::to_value(&task).unwrap();
        value.as_object_mut().unwrap().remove("labels");
        let normalized = serde_json::from_value(value).unwrap();
        assert_eq!(
            h.manager
                .reserve_run("idempotency-key", vec![normalized])
                .unwrap(),
            run
        );
        assert!(
            h.manager
                .reserve_run("idempotency-key", vec![h.create_params("first ")])
                .is_err()
        );
        h.manager.launch_attempt(&run, &a.id).await.unwrap();
        let mut session = h.next_session().await;
        assert_eq!(session.next_call().await, Call::SendUser("first".into()));
        h.wait_state(&a.agent_id, AgentState::Running).await;
        assert_eq!(reserve(&h), run);
        assert_eq!(
            h.manager.launch_attempt(&run, &a.id).await.unwrap(),
            a.agent_id
        );
        assert!(h.sessions.try_recv().is_err());
        assert_eq!(current(&h, &run).state, AttemptState::Running);
        session
            .emit(ProviderEvent::Exited {
                success: true,
                stderr_tail: String::new(),
            })
            .await;
        h.wait_state(&a.agent_id, AgentState::Failed).await;
        assert_eq!(current(&h, &run).state, AttemptState::NeedsReview);
        assert!(h.manager.launch_attempt(&run, &a.id).await.is_err());
        assert!(h.manager.reserve_retry(&run, &a.id).is_err());
    }

    #[tokio::test]
    async fn turn_recovery_confirmed_stop_dominates_late_unknown() {
        let mut h = Harness::new(DEFAULT);
        let run = reserve(&h);
        let a = current(&h, &run);
        h.manager.launch_attempt(&run, &a.id).await.unwrap();
        let mut session = h.next_session().await;
        h.wait_state(&a.agent_id, AgentState::Running).await;
        assert_eq!(session.next_call().await, Call::SendUser("first".into()));
        // The stop is durable, but buffered events win the actor's select.
        h.manager.request_attempt_stop(&run, &a.id).await.unwrap();
        session
            .emit(ProviderEvent::TurnCompleted {
                turn_id: None,
                usage: None,
                outcome: TurnOutcome::Unknown,
            })
            .await;
        assert_eq!(session.next_call().await, Call::Shutdown);
        h.manager.shutdown_all(WAIT).await;
        let stopped = current(&h, &run);
        assert!(stopped.stop_confirmed);
        assert_eq!(
            stopped.state,
            AttemptState::Finished {
                outcome: TurnOutcome::Interrupted
            }
        );
        let stored = h.manager.get(&a.agent_id).unwrap();
        assert_eq!(stored.state, AgentState::Stopped);
        assert!(stored.last_error.is_none());
    }

    #[tokio::test]
    async fn ledger_stop_dominates_late_success_without_claiming_process_exit() {
        let mut h = Harness::new(Options {
            shutdown_fails: true,
            ..DEFAULT
        });
        let run = reserve(&h);
        let a = current(&h, &run);
        h.manager.launch_attempt(&run, &a.id).await.unwrap();
        let session = h.next_session().await;
        h.wait_state(&a.agent_id, AgentState::Running).await;
        // Queue both before yielding. The actor prioritizes buffered provider events.
        h.manager.request_attempt_stop(&run, &a.id).await.unwrap();
        assert!(current(&h, &run).stop_requested);
        assert!(!current(&h, &run).stop_confirmed);
        session.emit(turn_completed()).await;
        h.wait_state(&a.agent_id, AgentState::Stopped).await;
        let stopped = current(&h, &run);
        assert!(!stopped.stop_confirmed);
        assert_eq!(
            stopped.state,
            AttemptState::Finished {
                outcome: TurnOutcome::Interrupted
            }
        );
        assert!(h.manager.reserve_retry(&run, &a.id).is_err());
    }

    #[tokio::test]
    async fn ledger_old_attempt_cannot_finish_or_stop_retry() {
        let mut h = Harness::new(DEFAULT);
        let run = reserve(&h);
        let old = current(&h, &run);
        h.manager.launch_attempt(&run, &old.id).await.unwrap();
        let first = h.next_session().await;
        h.wait_state(&old.agent_id, AgentState::Running).await;
        first
            .emit(ProviderEvent::TurnCompleted {
                turn_id: Some(old.turn_id.clone()),
                usage: None,
                outcome: TurnOutcome::Failed,
            })
            .await;
        h.wait_state(&old.agent_id, AgentState::Stopped).await;
        let retry = h.manager.reserve_retry(&run, &old.id).unwrap();
        assert!(h.manager.reserve_retry(&run, &old.id).is_err());
        let id = h.manager.launch_attempt(&run, &retry).await.unwrap();
        let second = h.next_session().await;
        h.wait_state(&id, AgentState::Running).await;
        assert_ne!(id, old.agent_id);
        assert!(h.manager.request_attempt_stop(&run, &old.id).await.is_err());
        second
            .emit(ProviderEvent::TurnCompleted {
                turn_id: Some(old.turn_id),
                usage: None,
                outcome: TurnOutcome::Succeeded,
            })
            .await;
        second.emit(permission_request("barrier")).await;
        h.wait_state(&id, AgentState::WaitingPermission).await;
        assert_eq!(current(&h, &run).state, AttemptState::Running);
        h.manager.request_attempt_stop(&run, &retry).await.unwrap();
        h.wait_state(&id, AgentState::Stopped).await;
        assert!(current(&h, &run).stop_confirmed);
    }

    #[tokio::test]
    async fn ledger_stop_before_dispatch_never_sends_prompt() {
        let mut h = Harness::new(DEFAULT);
        let run = reserve(&h);
        let a = current(&h, &run);
        h.manager.launch_attempt(&run, &a.id).await.unwrap();
        h.manager.request_attempt_stop(&run, &a.id).await.unwrap();
        let mut session = h.next_session().await;
        assert_eq!(session.next_call().await, Call::Shutdown);
        h.wait_state(&a.agent_id, AgentState::Stopped).await;
        assert!(current(&h, &run).stop_confirmed);
        assert_eq!(
            current(&h, &run).state,
            AttemptState::Finished {
                outcome: TurnOutcome::Interrupted
            }
        );
    }

    #[tokio::test]
    async fn ledger_write_failure_after_launch_does_not_replay() {
        let mut h = Harness::new(Options {
            fail_after_send: true,
            ..DEFAULT
        });
        let run = reserve(&h);
        let a = current(&h, &run);
        h.manager.launch_attempt(&run, &a.id).await.unwrap();
        let dir = h.paths.state_dir.join("runs");
        let hidden = h.paths.state_dir.join("offline");
        let mut session = h.next_session().await;
        assert_eq!(session.next_call().await, Call::SendUser("first".into()));
        assert_eq!(session.next_call().await, Call::Shutdown);
        h.wait_state(&a.agent_id, AgentState::Failed).await;
        std::fs::rename(hidden, dir).unwrap();
        assert_eq!(current(&h, &run).state, AttemptState::Starting);
        h.manager.recover_on_startup().unwrap();
        assert_eq!(current(&h, &run).state, AttemptState::NeedsReview);
        assert_eq!(reserve(&h), run);
        assert!(h.manager.launch_attempt(&run, &a.id).await.is_err());
        assert!(h.sessions.try_recv().is_err());
    }

    #[test]
    fn ledger_daemon_crash_keeps_unsettled_attempt_for_review() {
        // Drop the entire runtime without shutdown or a completion event.
        let mut h = Harness::new(DEFAULT);
        let run = reserve(&h);
        let a = current(&h, &run);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session = rt.block_on(async {
            h.manager.launch_attempt(&run, &a.id).await.unwrap();
            let session = h.next_session().await;
            h.wait_state(&a.agent_id, AgentState::Running).await;
            session
        });
        drop(rt);
        drop(session);
        let (tx, rx) = mpsc::unbounded_channel();
        h.manager = new_manager(&h.store, &h.paths, DEFAULT, tx, DaemonConfig::default());
        h.sessions = rx;
        h.manager.recover_on_startup().unwrap();
        assert_eq!(reserve(&h), run);
        assert_eq!(current(&h, &run).state, AttemptState::NeedsReview);
        assert!(!current(&h, &run).stop_confirmed);
        h.manager.recover_on_startup().unwrap();
        assert_eq!(
            h.events(&a.agent_id)
                .iter()
                .filter(|kind| matches!(
                    kind,
                    EventKind::TurnCompleted {
                        outcome: TurnOutcome::Unknown,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert!(h.sessions.try_recv().is_err());
    }
}
