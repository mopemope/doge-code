//! Method names, notification names, and request parameter types.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, PermissionId, ProjectId, ScheduleId, WorkspaceId};
use crate::model::{
    Agent, Decision, Isolation, ProviderKind, ScheduleState, ScheduleTarget, SendBehavior,
    Workspace,
};

// One list defines the wire constants and the closed set used by the daemon.
macro_rules! rpc_methods {
    ($($variant:ident => $constant:ident = $wire:literal),+ $(,)?) => {
        $(pub const $constant: &str = $wire;)+

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum RpcMethod {
            $($variant),+
        }

        impl RpcMethod {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($constant => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $constant,)+
                }
            }
        }
    };
}

rpc_methods! {
    Hello => HELLO = "hello",
    DaemonStatus => DAEMON_STATUS = "daemon.status",
    DaemonDrain => DAEMON_DRAIN = "daemon.drain",
    WorkspaceArchivePreview => WORKSPACE_ARCHIVE_PREVIEW = "workspace.archivePreview",
    DaemonShutdown => DAEMON_SHUTDOWN = "daemon.shutdown",
    ProjectAdd => PROJECT_ADD = "project.add",
    ProjectList => PROJECT_LIST = "project.list",
    ProjectRemove => PROJECT_REMOVE = "project.remove",
    WorkspaceCreate => WORKSPACE_CREATE = "workspace.create",
    WorkspaceList => WORKSPACE_LIST = "workspace.list",
    WorkspaceArchive => WORKSPACE_ARCHIVE = "workspace.archive",
    ProfileList => PROFILE_LIST = "profile.list",
    AgentHandoff => AGENT_HANDOFF = "agent.handoff",
    AgentCreate => AGENT_CREATE = "agent.create",
    AgentList => AGENT_LIST = "agent.list",
    AgentGet => AGENT_GET = "agent.get",
    AgentSend => AGENT_SEND = "agent.send",
    AgentInterrupt => AGENT_INTERRUPT = "agent.interrupt",
    AgentArchive => AGENT_ARCHIVE = "agent.archive",
    AgentPurge => AGENT_PURGE = "agent.purge",
    AgentQueue => AGENT_QUEUE = "agent.queue",
    AgentResume => AGENT_RESUME = "agent.resume",
    AgentEvents => AGENT_EVENTS = "agent.events",
    ReviewStatus => REVIEW_STATUS = "review.status",
    ReviewNote => REVIEW_NOTE = "review.note",
    TurnList => TURN_LIST = "turn.list",
    RunCompare => RUN_COMPARE = "run.compare",
    ScheduleUpdate => SCHEDULE_UPDATE = "schedule.update",
    ScheduleNext => SCHEDULE_NEXT = "schedule.next",
    AgentChild => AGENT_CHILD = "agent.child",
    RunCapacity => RUN_CAPACITY = "run.capacity",
    Receipt => RECEIPT = "receipt.submit",
    ReceiptShow => RECEIPT_SHOW = "receipt.show",
    Integrations => INTEGRATIONS = "run.integrations",
    IntegrationCheck => INTEGRATION_CHECK = "run.integrationCheck",
    Workflow => WORKFLOW = "workflow.control",
    Delivery => DELIVERY = "delivery.track",
    RunIntegrate => RUN_INTEGRATE = "run.integrate",
    ReviewDiff => REVIEW_DIFF = "review.diff",
    ReviewRequest => REVIEW_REQUEST = "review.request",
    ReviewShow => REVIEW_SHOW = "review.show",
    ReviewVerify => REVIEW_VERIFY = "review.verify",
    ReviewSend => REVIEW_SEND = "review.send",
    RunStart => RUN_START = "run.start",
    RunList => RUN_LIST = "run.list",
    RunRetention => RUN_RETENTION = "run.retention",
    RunStop => RUN_STOP = "run.stop",
    RunRetry => RUN_RETRY = "run.retry",
    ScheduleCreate => SCHEDULE_CREATE = "schedule.create",
    ScheduleList => SCHEDULE_LIST = "schedule.list",
    ScheduleGet => SCHEDULE_GET = "schedule.get",
    SchedulePause => SCHEDULE_PAUSE = "schedule.pause",
    ScheduleResume => SCHEDULE_RESUME = "schedule.resume",
    ScheduleRun => SCHEDULE_RUN = "schedule.run",
    ScheduleRemove => SCHEDULE_REMOVE = "schedule.remove",
    ScriptList => SCRIPT_LIST = "script.list",
    ScriptTrust => SCRIPT_TRUST = "script.trust",
    ScriptStart => SCRIPT_START = "script.start",
    ScriptStop => SCRIPT_STOP = "script.stop",
    ScriptLogs => SCRIPT_LOGS = "script.logs",
    PermissionGet => PERMISSION_GET = "permission.get",
    PermissionList => PERMISSION_LIST = "permission.list",
    PermissionRespond => PERMISSION_RESPOND = "permission.respond",
    Subscribe => SUBSCRIBE = "subscribe",
    Unsubscribe => UNSUBSCRIBE = "unsubscribe",
}

/// INVALID_STATE message when the current handoff differs from the preview.
pub const HANDOFF_CHANGED: &str = "handoff_changed";

/// Notification carrying one `AgentEvent` as its params.
pub const NOTIFY_EVENT: &str = "event";
/// Notification (`LaggedParams`) sent when a subscriber fell behind.
pub const NOTIFY_LAGGED: &str = "lagged";
/// Notification (`SubscriptionEndedParams`) when a subscribed agent is purged.
pub const NOTIFY_SUBSCRIPTION_ENDED: &str = "subscription_ended";

/// Largest page `agent.events` returns.
pub const MAX_EVENTS_LIMIT: u32 = 1000;

/// Serialized size an `agent.events` page stays within (a single event
/// larger than this is still returned alone). A page can therefore hold fewer
/// than `limit` events while more exist: page on until an empty page.
pub const MAX_EVENTS_PAGE_BYTES: usize = 768 * 1024;

fn default_events_limit() -> u32 {
    MAX_EVENTS_LIMIT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol_version: u32,
    pub client: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAddParams {
    /// Directory to register; the daemon canonicalizes it.
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRemoveParams {
    pub id: ProjectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkspaceListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<WorkspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<WorkspaceId>,
    /// Only workspaces of this project; all projects when absent.
    #[serde(default)]
    pub project_id: Option<ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceListResult {
    pub workspaces: Vec<Workspace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<WorkspaceId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivePreviewParams {
    pub id: WorkspaceId,
    pub into: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceArchiveParams {
    pub id: WorkspaceId,
    /// Remove an owned worktree even when it has uncommitted changes or
    /// commits not in its base, and force-delete its branch. Without it such
    /// a workspace is refused (`INVALID_STATE`). Its scripts are stopped
    /// before this check.
    #[serde(default)]
    pub force: bool,
}

/// `workspace.archive` result: the archived workspace (its fields at the top
/// level) plus what this call did on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceArchiveResult {
    #[serde(flatten)]
    pub workspace: Workspace,
    /// True when this call removed the owned worktree directory.
    pub worktree_removed: bool,
    /// True when the workspace records a branch that still exists after this
    /// call (git refused the safe delete, or the branch is not provably
    /// dgc's). False when no branch is recorded or it was deleted. Both flags
    /// are false when the workspace was already archived.
    pub branch_kept: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCreateParams {
    pub project_id: ProjectId,
    pub isolation: Isolation,
    /// New branch name; required when `isolation` is `worktree`.
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleCreateParams {
    pub name: Option<String>,
    pub target: ScheduleTargetParams,
    pub prompt: String,
    pub cron: String,
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub archive_when_done: bool,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTargetParams {
    NewAgent {
        workspace_id: WorkspaceId,
        provider: Option<ProviderKind>,
        profile: Option<String>,
        model: Option<String>,
        mode: Option<String>,
    },
    Agent {
        agent_id: AgentId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    NewAgent,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScheduleListParams {
    pub kind: Option<ScheduleKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleListResult {
    pub schedules: Vec<ScheduleListEntry>,
}

/// Listing omits prompt bodies and history, which can be fetched with `schedule.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleListEntry {
    /// Most recent consecutive skipped, missed or failed firings.
    #[serde(default)]
    pub consecutive_issues: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_issue_at: Option<i64>,
    pub id: ScheduleId,
    pub name: Option<String>,
    pub target: ScheduleTarget,
    pub cron: String,
    pub state: ScheduleState,
    pub next_run_at: Option<i64>,
    pub max_runs: Option<u32>,
    pub runs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleIdParams {
    pub id: ScheduleId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCreateParams {
    pub workspace_id: WorkspaceId,
    pub title: String,
    /// Required unless a launch profile supplies the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    pub initial_prompt: String,
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub parent_id: Option<AgentId>,
    #[serde(default)]
    pub mcp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub notes: Option<String>,
    pub auto_approve: bool,
    #[serde(default)]
    pub mcp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileListResult {
    pub profiles: Vec<ProfileInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHandoffParams {
    pub agent_id: AgentId,
    pub provider: Option<ProviderKind>,
    pub profile: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub dry_run: bool,
    /// Compare the rebuilt prompt with this preview before launching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentHandoffResult {
    pub prompt: String,
    pub agent: Option<crate::model::Agent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSendParams {
    pub agent_id: AgentId,
    pub text: String,
    #[serde(default)]
    pub behavior: SendBehavior,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEventsParams {
    pub agent_id: AgentId,
    #[serde(default)]
    pub since_seq: u64,
    #[serde(default = "default_events_limit")]
    pub limit: u32,
    /// When set, return the newest events, ignoring `since_seq` and `limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<u32>,
}

impl AgentEventsParams {
    /// `limit` capped at [`MAX_EVENTS_LIMIT`].
    pub fn clamped_limit(&self) -> u32 {
        self.limit.min(MAX_EVENTS_LIMIT)
    }
}

/// Wire parameters for `agent.events`, including optional backward paging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEventsQuery {
    #[serde(flatten)]
    pub page: AgentEventsParams,
    /// When true, return the newest events strictly before `since_seq`, in
    /// ascending order. Uses `limit` and cannot be combined with `tail`.
    #[serde(default)]
    pub reverse: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRespondParams {
    pub id: PermissionId,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<crate::model::QuestionAnswer>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SubscribeParams {
    #[serde(default)]
    pub agent_id: Option<AgentId>,
    #[serde(default)]
    pub since_seq: Option<u64>,
}

/// `agent.get` / `agent.interrupt` / `agent.archive` / `agent.resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIdParams {
    pub id: AgentId,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentListParams {
    /// Also list archived agents (default: only the others).
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default)]
    pub descendants_of: Option<AgentId>,
    #[serde(default)]
    pub after: Option<AgentId>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentListResult {
    pub agents: Vec<Agent>,
    pub next: Option<AgentId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentPurgeParams {
    #[serde(default)]
    pub ids: Vec<AgentId>,
    #[serde(default)]
    pub archived_before: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentPurgeResult {
    pub purged: Vec<AgentId>,
    pub skipped: Vec<PurgeSkipped>,
    pub purged_total: u64,
    pub skipped_total: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeSkipped {
    pub id: AgentId,
    pub reason: PurgeSkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PurgeSkipReason {
    NotFound,
    NotArchived,
    HasLiveDescendant,
    Error,
}

impl std::fmt::Display for PurgeSkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "not_found",
            Self::NotArchived => "not_archived",
            Self::HasLiveDescendant => "has_live_descendant",
            Self::Error => "error",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionEndedParams {
    pub agent_id: AgentId,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PermissionListParams {
    pub after: Option<PermissionId>,
    pub limit: Option<u32>,
    /// Only requests of this agent; all agents when absent.
    #[serde(default)]
    pub agent_id: Option<AgentId>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PermissionListResult {
    pub permissions: Vec<crate::model::PermissionSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<PermissionId>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PermissionGetParams {
    pub id: PermissionId,
}

/// `unsubscribe`: stop this connection's subscription to `agent_id`, or every
/// subscription of the connection when absent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UnsubscribeParams {
    #[serde(default)]
    pub agent_id: Option<AgentId>,
}

/// A subscription fell behind and was ended. For a one-agent subscription,
/// `agent_id` is that agent and `next_seq` the first event it did not
/// receive: fetch from there with `agent.events` (or subscribe again with
/// `since_seq = next_seq - 1`). For an all-agents subscription `agent_id` is
/// null and `next_seq` 0: every tracked agent must be caught up from its own
/// last seen seq.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaggedParams {
    #[serde(default)]
    pub agent_id: Option<AgentId>,
    pub next_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub kind: ProviderKind,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// True when the detected version is one dgc has been tested against.
    pub tested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub protocol_version: u32,
    pub started_at: String,
    pub providers: Vec<ProviderStatus>,
    pub path_env: String,
    /// Absent when talking to an older daemon with the same protocol version.
    pub containment: Option<ContainmentStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainmentStatus {
    pub mode: ContainmentMode,
    pub reason: Option<ContainmentReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentMode {
    Cgroup,
    ProcessGroups,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentReason {
    Unsupported,
    PermissionDenied,
    KillUnavailable,
    CreateFailed,
    MoveFailed,
    Nested,
}

impl ContainmentReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::PermissionDenied => "permission_denied",
            Self::KillUnavailable => "kill_unavailable",
            Self::CreateFailed => "create_failed",
            Self::MoveFailed => "move_failed",
            Self::Nested => "nested",
        }
    }
}

impl ContainmentStatus {
    pub const fn process_groups(reason: ContainmentReason) -> Self {
        Self {
            mode: ContainmentMode::ProcessGroups,
            reason: Some(reason),
        }
    }
}

/// Default and maximum number of raw log bytes per response.
pub const MAX_SCRIPT_LOG_BYTES: u32 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptListParams {
    pub workspace_id: WorkspaceId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptTrustParams {
    pub workspace_id: WorkspaceId,
    pub expected_content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptNameParams {
    pub workspace_id: WorkspaceId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptLogsParams {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub offset: Option<u64>,
    pub max_bytes: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptFileState {
    Ok,
    Missing,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptTrustState {
    Trusted,
    Untrusted,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptState {
    NotRunning,
    Running,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStatus {
    pub name: String,
    /// True when the current valid script file defines this name. For a run
    /// absent from that file, `command` is empty and `cwd` is absent.
    pub in_file: bool,
    pub command: String,
    pub cwd: Option<PathBuf>,
    pub state: ScriptState,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// Unix seconds.
    pub started_at: Option<i64>,
    /// Unix seconds.
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptListResult {
    pub project_name: String,
    pub file: ScriptFileState,
    pub error: Option<String>,
    pub trust: ScriptTrustState,
    pub content: Option<String>,
    pub scripts: Vec<ScriptStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptLogsResult {
    pub data: String,
    /// Raw byte offset where the returned data starts. A higher offset than
    /// requested indicates skipped bytes, such as output lost to rotation.
    pub start_offset: u64,
    /// Raw byte offset to request next. A page can hold back a partial UTF-8
    /// character. A caller using a small byte limit can retry with a larger one.
    pub next_offset: u64,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleUpdateParams {
    pub id: ScheduleId,
    pub kind: ScheduleKind,
    pub cron: Option<String>,
    pub prompt: Option<String>,
    pub name: Option<String>,
    pub max_runs: Option<u32>,
    pub expires_at: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleNextParams {
    pub id: ScheduleId,
    pub count: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleNextResult {
    pub times: Vec<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{AgentId, ProjectId};
    use crate::model::{Isolation, SendBehavior};

    #[test]
    fn method_names_are_wire_stable() {
        assert_eq!(HELLO, "hello");
        assert_eq!(DAEMON_STATUS, "daemon.status");
        assert_eq!(AGENT_EVENTS, "agent.events");
        assert_eq!(PERMISSION_RESPOND, "permission.respond");
        assert_eq!(NOTIFY_EVENT, "event");
        assert_eq!(NOTIFY_LAGGED, "lagged");
    }

    #[test]
    fn agent_send_behavior_defaults_to_queue() {
        let id = AgentId::generate();
        let p: AgentSendParams =
            serde_json::from_value(serde_json::json!({"agent_id": id, "text": "hi"})).unwrap();
        assert_eq!(p.behavior, SendBehavior::Queue);
    }

    #[test]
    fn agent_events_limit_defaults_and_clamps() {
        let id = AgentId::generate();
        let p: AgentEventsParams =
            serde_json::from_value(serde_json::json!({"agent_id": id})).unwrap();
        assert_eq!(p.since_seq, 0);
        assert_eq!(p.limit, MAX_EVENTS_LIMIT);
        assert_eq!(p.tail, None);
        let big = AgentEventsParams {
            limit: 5000,
            ..p.clone()
        };
        assert_eq!(big.clamped_limit(), 1000);
        let small = AgentEventsParams { limit: 10, ..p };
        assert_eq!(small.clamped_limit(), 10);
    }

    #[test]
    fn workspace_create_params_optional_fields_default_to_none() {
        let p: WorkspaceCreateParams = serde_json::from_value(
            serde_json::json!({"project_id": ProjectId::generate(), "isolation": "local"}),
        )
        .unwrap();
        assert_eq!(p.isolation, Isolation::Local);
        assert!(p.branch.is_none() && p.base_ref.is_none() && p.slug.is_none());
    }

    #[test]
    fn project_and_workspace_params_roundtrip() {
        let add: ProjectAddParams =
            serde_json::from_value(serde_json::json!({"path": "/work/repo"})).unwrap();
        assert_eq!(add.path, PathBuf::from("/work/repo"));
        let list: WorkspaceListParams = serde_json::from_str("{}").unwrap();
        assert!(list.project_id.is_none());
        let id = WorkspaceId::generate();
        let archive: WorkspaceArchiveParams =
            serde_json::from_value(serde_json::json!({"id": id})).unwrap();
        assert_eq!(archive.id, id);
        assert!(!archive.force, "force defaults to false");
        let pid = ProjectId::generate();
        let remove: ProjectRemoveParams =
            serde_json::from_value(serde_json::json!({"id": pid})).unwrap();
        assert_eq!(remove.id, pid);
    }

    #[test]
    fn agent_param_types_default_optional_fields() {
        let list: AgentListParams = serde_json::from_str("{}").unwrap();
        assert!(!list.include_archived);
        let perms: PermissionListParams = serde_json::from_str("{}").unwrap();
        assert!(perms.agent_id.is_none());
        let unsub: UnsubscribeParams = serde_json::from_str("{}").unwrap();
        assert!(unsub.agent_id.is_none());
        let id = AgentId::generate();
        let get: AgentIdParams = serde_json::from_value(serde_json::json!({"id": id})).unwrap();
        assert_eq!(get.id, id);
        let lagged = serde_json::to_value(LaggedParams {
            agent_id: None,
            next_seq: 0,
        })
        .unwrap();
        assert_eq!(lagged, serde_json::json!({"agent_id": null, "next_seq": 0}));
    }

    #[test]
    fn archive_result_flattens_the_workspace() {
        use crate::model::WorkspaceState;
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            isolation: Isolation::Worktree,
            path: PathBuf::from("/w/a"),
            branch: Some("b".into()),
            base_ref: None,
            state: WorkspaceState::Archived,
            owned: true,
            created_at: String::new(),
        };
        let result = WorkspaceArchiveResult {
            workspace,
            worktree_removed: true,
            branch_kept: true,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["state"], "archived");
        assert_eq!(value["branch"], "b");
        assert_eq!(value["worktree_removed"], true);
        assert_eq!(value["branch_kept"], true);
        let back: WorkspaceArchiveResult = serde_json::from_value(value).unwrap();
        assert_eq!(back, result);
    }

    #[test]
    fn subscribe_params_accept_empty_object() {
        let p: SubscribeParams = serde_json::from_str("{}").unwrap();
        assert!(p.agent_id.is_none() && p.since_seq.is_none());
    }
}
