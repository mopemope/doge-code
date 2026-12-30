use std::path::Path;

use dgc_protocol::ids::{AgentId, PermissionId, ProjectId, WorkspaceId};
use dgc_protocol::methods::*;
use dgc_protocol::model::{Agent, AgentState, Isolation, Workspace, WorkspaceState};
use dgc_protocol::rpc::{FORBIDDEN, INVALID_PARAMS, NOT_FOUND};
use tokio::io::AsyncWriteExt;

use super::*;

fn fixture(root: &Path) -> (DaemonDispatcher, Arc<Store>) {
    let paths = DaemonPaths::under(root);
    let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
    let config = DaemonConfig::default();
    let workspaces = Arc::new(WorkspaceManager::new(
        store.clone(),
        paths.worktrees_dir.clone(),
    ));
    let adapters: HashMap<ProviderKind, Arc<dyn ProviderAdapter>> = HashMap::from([(
        ProviderKind::Codex,
        Arc::new(CodexAdapter::new(root.join("unused-provider"))) as _,
    )]);
    let agents = Arc::new(AgentManager::new(
        store.clone(),
        paths.clone(),
        config.clone(),
        adapters,
    ));
    let schedules = Arc::new(
        ScheduleManager::new(
            store.clone(),
            agents.clone(),
            workspaces.clone(),
            Arc::new(SystemClock),
        )
        .expect("schedules"),
    );
    let scripts =
        Arc::new(ScriptManager::new(&paths.state_dir, workspaces.clone()).expect("scripts"));
    (
        DaemonDispatcher {
            launches: Default::default(),
            runs: crate::agent::runs::Runs::start(
                agents.clone(),
                workspaces.clone(),
                scripts.clone(),
                2,
                watch::channel(false).1,
                Default::default(),
            )
            .0,
            config,
            started_at: now_rfc3339(),
            shutdown: watch::channel(false).0,
            workspaces,
            agents,
            schedules,
            scripts,
            providers: Vec::new(),
        },
        store,
    )
}

#[test]
fn socket_auth_classifies_every_rpc_method_for_each_context() {
    let read = [
        HELLO,
        DAEMON_STATUS,
        PROJECT_LIST,
        WORKSPACE_LIST,
        PROFILE_LIST,
        AGENT_LIST,
        AGENT_GET,
        AGENT_EVENTS,
        SCHEDULE_LIST,
        SCHEDULE_GET,
        SCHEDULE_NEXT,
        SCRIPT_LOGS,
        PERMISSION_LIST,
        PERMISSION_GET,
        SUBSCRIBE,
        UNSUBSCRIBE,
    ];
    let scoped = [AGENT_CREATE, AGENT_SEND, AGENT_INTERRUPT, AGENT_ARCHIVE];
    let denied = [
        DAEMON_SHUTDOWN,
        DAEMON_DRAIN,
        WORKSPACE_ARCHIVE_PREVIEW,
        PROJECT_ADD,
        PROJECT_REMOVE,
        WORKSPACE_CREATE,
        WORKSPACE_ARCHIVE,
        AGENT_HANDOFF,
        AGENT_PURGE,
        AGENT_QUEUE,
        AGENT_RESUME,
        REVIEW_STATUS,
        REVIEW_NOTE,
        TURN_LIST,
        RUN_COMPARE,
        SCHEDULE_UPDATE,
        AGENT_CHILD,
        RUN_CAPACITY,
        RECEIPT,
        RECEIPT_SHOW,
        INTEGRATIONS,
        INTEGRATION_CHECK,
        WORKFLOW,
        DELIVERY,
        RUN_INTEGRATE,
        REVIEW_DIFF,
        REVIEW_REQUEST,
        REVIEW_SHOW,
        REVIEW_VERIFY,
        REVIEW_SEND,
        RUN_START,
        RUN_LIST,
        RUN_RETENTION,
        RUN_RETRY,
        RUN_STOP,
        SCHEDULE_CREATE,
        SCHEDULE_PAUSE,
        SCHEDULE_RESUME,
        SCHEDULE_RUN,
        SCHEDULE_REMOVE,
        SCRIPT_LIST,
        SCRIPT_TRUST,
        SCRIPT_START,
        SCRIPT_STOP,
        PERMISSION_RESPOND,
    ];
    assert_eq!(
        RpcMethod::ALL.len(),
        read.len() + scoped.len() + denied.len()
    );
    let agent = ConnectionContext::Agent(AgentId::generate());
    for method in RpcMethod::ALL {
        let name = method.name();
        assert_eq!(
            [
                read.contains(&name),
                scoped.contains(&name),
                denied.contains(&name)
            ]
            .into_iter()
            .filter(|b| *b)
            .count(),
            1,
            "{name}"
        );
        assert!(ConnectionContext::User.permits(*method), "{name}");
        assert_eq!(agent.permits(*method), !denied.contains(&name), "{name}");
        assert_eq!(
            ConnectionContext::Restricted.permits(*method),
            read.contains(&name),
            "{name}"
        );
    }
}

#[tokio::test]
async fn socket_auth_rejects_restricted_requests_before_dispatch_and_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dispatcher, _) = fixture(dir.path());
    let params = json!({"id": PermissionId::generate(), "decision":"deny"});
    for context in [
        ConnectionContext::Restricted,
        ConnectionContext::Agent(AgentId::generate()),
        ConnectionContext::User,
    ] {
        // Synthetic connection context on an anonymous socket pair.
        let user = context == ConnectionContext::User;
        let (ctx, queue) = ConnCtx::new(1, 8, context);
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (read, write) = server.into_split();
        let writer = tokio::spawn(write_loop(write, queue));
        let mut shutdown = dispatcher.shutdown.subscribe();
        let drive = async {
            session(read, &ctx, &dispatcher, &mut shutdown).await;
            ctx.out.send(Queued::Close).await.expect("writer alive");
        };
        let client = async {
            let (read, mut write) = client.into_split();
            let mut read = BufReader::new(read);
            let mut call = async |id, method, params| {
                let req = Request::new(id, method, params);
                let line = serde_json::to_string(&req).expect("encode") + "\n";
                write.write_all(line.as_bytes()).await.expect("request");
                let mut line = String::new();
                read.read_line(&mut line).await.expect("response line");
                serde_json::from_str::<Response>(&line).expect("response")
            };
            assert!(
                call(
                    1,
                    HELLO,
                    json!({"protocol_version": PROTOCOL_VERSION, "client":"synthetic"})
                )
                .await
                .error
                .is_none()
            );
            let response = call(2, PERMISSION_RESPOND, params.clone()).await;
            let error = response.error.expect("permission response error");
            if user {
                assert_eq!(error.code, NOT_FOUND);
            } else {
                let forbidden =
                    RpcError::new(FORBIDDEN, "not allowed from a supervised agent's process");
                assert_eq!(error, forbidden);
                let response = call(3, DAEMON_SHUTDOWN, json!({})).await;
                assert_eq!(response.error.expect("shutdown denial"), forbidden);
                assert!(!*dispatcher.shutdown.borrow());
            }
            assert!(call(4, DAEMON_STATUS, json!({})).await.error.is_none());
            if user {
                assert!(call(5, DAEMON_SHUTDOWN, json!({})).await.error.is_none());
            }
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(drive, client);
        })
        .await
        .expect("socket pair completes");
        writer.await.expect("writer");
        assert_eq!(*dispatcher.shutdown.borrow(), user);
    }
}

#[tokio::test]
async fn socket_auth_agent_mutations_follow_the_stored_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dispatcher, store) = fixture(dir.path());
    let workspace = Workspace {
        id: WorkspaceId::generate(),
        project_id: ProjectId::generate(),
        path: dir.path().to_owned(),
        isolation: Isolation::Local,
        branch: None,
        base_ref: None,
        state: WorkspaceState::Active,
        owned: false,
        created_at: String::new(),
    };
    store.put_workspace(&workspace).expect("workspace");
    let put = |parent: Option<&Agent>, state| {
        let agent = Agent {
            id: AgentId::generate(),
            workspace_id: workspace.id.clone(),
            title: "test".into(),
            provider: ProviderKind::Codex,
            model: None,
            mode: None,
            auto_approve: false,
            stop_when_idle: false,
            provider_session_id: None,
            state,
            parent_id: parent.map(|a| a.id.clone()),
            mcp: true,
            depth: parent.map_or(0, |a| a.depth + 1),
            labels: Default::default(),
            created_at: String::new(),
            archived_at: None,
            last_error: None,
        };
        store.put_agent(&agent).expect("archive fixture");
        agent
    };
    let root = put(None, AgentState::Archived);
    let caller = put(Some(&root), AgentState::Idle);
    let sibling = put(Some(&root), AgentState::Stopped);
    let other = put(None, AgentState::Stopped);
    let events = DaemonPaths::under(dir.path())
        .state_dir
        .join("agents")
        .join(caller.id.as_str())
        .join("events.jsonl");
    let child = put(Some(&caller), AgentState::Stopped);
    let grandchild = put(Some(&child), AgentState::Stopped);
    let limit = put(Some(&grandchild), AgentState::Idle);
    let beyond_configured_depth = put(Some(&limit), AgentState::Stopped);
    let mut at_maximum = beyond_configured_depth.clone();
    for _ in 4..dgc_protocol::MAX_AGENT_DEPTH {
        at_maximum = put(Some(&at_maximum), AgentState::Stopped);
    }
    let over_limit = put(Some(&at_maximum), AgentState::Stopped);
    let (ctx, _) = ConnCtx::new(1, 2, ConnectionContext::Agent(caller.id.clone()));
    let base = json!({
        "workspace_id": workspace.id, "title":"synthetic", "provider":"codex",
        "initial_prompt":"synthetic", "parent_id":caller.id,
    });
    for (mcp, state) in [
        (false, AgentState::Idle),
        (true, AgentState::Stopped),
        (true, AgentState::Failed),
        (true, AgentState::Archived),
    ] {
        store
            .put_agent(&Agent {
                mcp,
                state,
                ..caller.clone()
            })
            .expect("update caller");
        for (method, params) in [
            (AGENT_SEND, json!({"agent_id":child.id, "text":"synthetic"})),
            (AGENT_INTERRUPT, json!({"id":child.id})),
            (AGENT_ARCHIVE, json!({"id":child.id})),
            (AGENT_CREATE, base.clone()),
        ] {
            let error = dispatcher
                .call(&ctx, method, params)
                .await
                .expect_err(method);
            assert_eq!(error.code, FORBIDDEN, "{method} {mcp} {state:?}");
        }
    }
    store.put_agent(&caller).expect("restore test caller");
    for method in [AGENT_CREATE, AGENT_SEND, AGENT_INTERRUPT, AGENT_ARCHIVE] {
        let error = dispatcher
            .call(&ctx, method, json!({}))
            .await
            .expect_err(method);
        assert_eq!(error, RpcError::new(INVALID_PARAMS, "invalid agent params"));
    }
    let result = dispatcher
        .call(&ctx, AGENT_EVENTS, json!({"agent_id":caller.id}))
        .await;
    assert_eq!(
        result.expect("missing history is empty")["events"],
        json!([])
    );
    assert!(!events.exists(), "fetching history must not create a file");
    std::fs::create_dir(events.parent().expect("agent log dir")).expect("create log dir");
    std::fs::write(&events, b"{truncated").expect("synthetic incomplete event");
    dispatcher
        .call(&ctx, AGENT_EVENTS, json!({"agent_id":caller.id, "tail":1}))
        .await
        .expect("read through incomplete history");
    assert_eq!(
        std::fs::read(&events).expect("unchanged history"),
        b"{truncated"
    );
    for target in [
        &caller,
        &root,
        &sibling,
        &other,
        &child,
        &grandchild,
        &beyond_configured_depth,
        &at_maximum,
        &over_limit,
    ] {
        let descendant =
            [&child, &grandchild, &beyond_configured_depth, &at_maximum].contains(&target);
        for (method, params) in [
            (
                AGENT_SEND,
                json!({"agent_id":target.id, "text":"synthetic"}),
            ),
            (AGENT_INTERRUPT, json!({"id":target.id})),
            (AGENT_ARCHIVE, json!({"id":target.id})),
        ] {
            let result = dispatcher.call(&ctx, method, params).await;
            if descendant && method == AGENT_ARCHIVE {
                assert_eq!(result.expect("archive descendant")["state"], "archived");
            } else {
                let err = result.expect_err("no live actor or forbidden target");
                assert_eq!(
                    err.code,
                    if descendant { INVALID_STATE } else { FORBIDDEN },
                    "{method} {err:?}"
                );
            }
        }
    }
    for (field, value) in [
        ("parent_id", Value::Null),
        ("parent_id", json!(sibling.id)),
        ("profile", json!("never-resolve")),
        ("workspace_id", json!(WorkspaceId::generate())),
    ] {
        let mut params = base.clone();
        params[field] = value;
        assert_eq!(
            dispatcher
                .call(&ctx, AGENT_CREATE, params)
                .await
                .expect_err(field)
                .code,
            FORBIDDEN
        );
    }
    let (deep_ctx, _) = ConnCtx::new(2, 2, ConnectionContext::Agent(limit.id.clone()));
    let mut params = base.clone();
    params["parent_id"] = json!(limit.id);
    let err = dispatcher
        .call(&deep_ctx, AGENT_CREATE, params)
        .await
        .expect_err("above max depth");
    assert_eq!(err.code, INVALID_PARAMS);
    assert!(err.message.contains("child exceeds max_agent_depth"));

    let near_limit = put(Some(&caller), AgentState::Idle);
    let (near_ctx, _) = ConnCtx::new(3, 2, ConnectionContext::Agent(near_limit.id.clone()));
    let mut params = base.clone();
    params["parent_id"] = json!(near_limit.id);
    params["mcp"] = json!(true);
    let err = dispatcher
        .call(&near_ctx, AGENT_CREATE, params)
        .await
        .expect_err("MCP at max depth");
    assert_eq!(err.code, INVALID_PARAMS);
    assert!(
        err.message
            .contains("MCP is unavailable at max_agent_depth")
    );

    let mut params = base.clone();
    params["mode"] = json!("full-access");
    let err = dispatcher
        .call(&ctx, AGENT_CREATE, params)
        .await
        .expect_err("non-auto parent");
    assert_eq!(err.code, INVALID_PARAMS);
    assert!(
        err.message
            .contains("parent agent does not use auto-approval"),
        "{err:?}"
    );

    let created = dispatcher
        .call(&ctx, AGENT_CREATE, base.clone())
        .await
        .expect("child created");
    assert_eq!(created["parent_id"], base["parent_id"]);
    dispatcher.agents.shutdown_all(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn supervised_connections_cannot_purge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dispatcher, _) = fixture(dir.path());
    let params = json!({"ids":[AgentId::generate()]});
    let (user, _queue) = ConnCtx::new(1, 8, ConnectionContext::User);
    assert_eq!(
        dispatcher
            .call(&user, "agent.purge", params.clone())
            .await
            .expect("registered purge")["skipped"][0]["reason"],
        "not_found"
    );
    for context in [
        ConnectionContext::Agent(AgentId::generate()),
        ConnectionContext::Restricted,
    ] {
        let (conn, _queue) = ConnCtx::new(2, 8, context);
        assert_eq!(
            dispatcher
                .call(&conn, "agent.purge", params.clone())
                .await
                .expect_err("forbidden")
                .code,
            FORBIDDEN
        );
    }
}
