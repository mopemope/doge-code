//! Domain types exchanged over the socket.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{AgentId, PermissionId, ProjectId, ScheduleId, WorkspaceId};
use crate::{MAX_PERMISSION_RAW_BYTES, truncate_summary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Claude,
    Codex,
}

impl ProviderKind {
    pub const fn other(self) -> Self {
        match self {
            Self::Claude => Self::Codex,
            Self::Codex => Self::Claude,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    Local,
    Worktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceState {
    Active,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Starting,
    Idle,
    Running,
    WaitingPermission,
    Stopped,
    Failed,
    Archived,
}

/// How `agent.send` treats a message when the agent is busy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendBehavior {
    #[default]
    Queue,
    Steer,
    Interrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendOutcome {
    Sent,
    Queued,
    Steered,
    InterruptedAndSent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    Command,
    FileChange,
    Tool,
    Other,
    Question,
    Plan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    AllowForSession,
    Deny,
}

/// How a permission request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Decided(Decision),
    Cancelled,
}

/// Times are RFC3339 UTC strings produced by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub path: PathBuf,
    pub name: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub project_id: ProjectId,
    pub isolation: Isolation,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub state: WorkspaceState,
    /// True when dgc created the directory and may remove it on archive.
    pub owned: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub id: AgentId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub auto_approve: bool,
    #[serde(default)]
    pub stop_when_idle: bool,
    pub provider_session_id: Option<String>,
    pub state: AgentState,
    pub parent_id: Option<AgentId>,
    #[serde(default)]
    pub mcp: bool,
    /// Roots have depth zero.
    #[serde(default)]
    pub depth: u32,
    pub labels: BTreeMap<String, String>,
    pub created_at: String,
    /// RFC 3339 timestamp of the archive transition.
    #[serde(default)]
    pub archived_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: ScheduleId,
    pub name: Option<String>,
    pub target: ScheduleTarget,
    pub prompt: String,
    pub cron: String,
    pub state: ScheduleState,
    pub end_reason: Option<String>,
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub archive_when_done: bool,
    pub runs: u32,
    pub expires_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub last_agent_id: Option<AgentId>,
    /// Oldest first.
    pub recent_runs: Vec<ScheduleRun>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTarget {
    NewAgent {
        workspace_id: WorkspaceId,
        provider: ProviderKind,
        model: Option<String>,
        mode: Option<String>,
        auto_approve: bool,
    },
    Agent {
        agent_id: AgentId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleState {
    Active,
    Paused,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub scheduled_for: i64,
    pub at: i64,
    pub outcome: RunOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunOutcome {
    Started {
        agent_id: AgentId,
    },
    Sent {
        agent_id: AgentId,
        outcome: SendOutcome,
    },
    Skipped {
        reason: String,
    },
    Missed,
    Failed {
        error_kind: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionQuestion {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QuestionAnswer {
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPermission {
    /// True only if the provider supports this exact scope on this request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_scope: bool,
    pub id: PermissionId,
    pub agent_id: AgentId,
    pub kind: PermissionKind,
    pub summary: String,
    /// Provider payload; replaced by `{"truncated":true}` past 64 KiB serialized.
    pub raw: Value,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<PermissionQuestion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub body_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_file_path: Option<String>,
}

/// A list entry never carries a provider payload or actionable details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSummary {
    pub id: PermissionId,
    pub agent_id: AgentId,
    pub kind: PermissionKind,
    pub summary: String,
    pub created_at: String,
}

impl From<&PendingPermission> for PermissionSummary {
    fn from(p: &PendingPermission) -> Self {
        Self {
            id: p.id.clone(),
            agent_id: p.agent_id.clone(),
            kind: p.kind,
            summary: p.summary.clone(),
            created_at: p.created_at.clone(),
        }
    }
}

impl PendingPermission {
    /// Build a request, enforcing the summary (4 KiB) and `raw` (64 KiB) limits.
    pub fn new(
        id: PermissionId,
        agent_id: AgentId,
        kind: PermissionKind,
        summary: String,
        raw: Value,
        created_at: String,
    ) -> Self {
        Self {
            id,
            agent_id,
            kind,
            summary: truncate_summary(&summary),
            raw: limit_raw(raw),
            session_scope: false,
            created_at,
            questions: None,
            body: None,
            body_truncated: false,
            plan_file_path: None,
        }
    }
}

fn limit_raw(raw: Value) -> Value {
    // Serialization of a `Value` cannot fail; if it somehow did, drop the payload.
    match serde_json::to_vec(&raw) {
        Ok(bytes) if bytes.len() <= MAX_PERMISSION_RAW_BYTES => raw,
        _ => serde_json::json!({"truncated": true}),
    }
}

/// Values supported by dgc's Codex reasoning-effort control.
pub fn valid_effort(value: &str) -> bool {
    matches!(value, "minimal" | "low" | "medium" | "high" | "xhigh")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MAX_SUMMARY_BYTES;

    #[test]
    fn agent_state_roundtrip_snake_case() {
        let json = serde_json::to_string(&AgentState::WaitingPermission).expect("serialize");
        assert_eq!(json, "\"waiting_permission\"");
        let back: AgentState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, AgentState::WaitingPermission);
    }

    #[test]
    fn provider_and_isolation_serde_names() {
        assert_eq!(
            serde_json::to_string(&ProviderKind::Claude).unwrap(),
            "\"claude\""
        );
        assert_eq!(
            serde_json::to_string(&ProviderKind::Codex).unwrap(),
            "\"codex\""
        );
        assert_eq!(
            serde_json::to_string(&Isolation::Worktree).unwrap(),
            "\"worktree\""
        );
        assert_eq!(
            serde_json::to_string(&WorkspaceState::Archived).unwrap(),
            "\"archived\""
        );
    }

    #[test]
    fn send_behavior_defaults_to_queue() {
        assert_eq!(SendBehavior::default(), SendBehavior::Queue);
        assert_eq!(
            serde_json::to_string(&SendOutcome::InterruptedAndSent).unwrap(),
            "\"interrupted_and_sent\""
        );
    }

    #[test]
    fn resolution_serde_shape() {
        let decided = serde_json::to_value(Resolution::Decided(Decision::AllowForSession)).unwrap();
        assert_eq!(decided, serde_json::json!({"decided": "allow_for_session"}));
        let cancelled = serde_json::to_value(Resolution::Cancelled).unwrap();
        assert_eq!(cancelled, serde_json::json!("cancelled"));
        let back: Resolution = serde_json::from_value(decided).unwrap();
        assert_eq!(back, Resolution::Decided(Decision::AllowForSession));
    }

    #[test]
    fn permission_raw_is_truncated_over_64k() {
        let big = serde_json::json!({"blob": "x".repeat(MAX_PERMISSION_RAW_BYTES)});
        let p = PendingPermission::new(
            PermissionId::generate(),
            AgentId::generate(),
            PermissionKind::Command,
            "run".to_owned(),
            big,
            "2026-11-25T00:00:00Z".to_owned(),
        );
        assert_eq!(p.raw, serde_json::json!({"truncated": true}));
    }

    #[test]
    fn permission_raw_within_limit_is_kept_and_summary_is_cut() {
        let raw = serde_json::json!({"cmd": "ls"});
        let p = PendingPermission::new(
            PermissionId::generate(),
            AgentId::generate(),
            PermissionKind::Tool,
            "s".repeat(MAX_SUMMARY_BYTES + 10),
            raw.clone(),
            "2026-11-25T00:00:00Z".to_owned(),
        );
        assert_eq!(p.raw, raw);
        assert!(p.summary.len() <= MAX_SUMMARY_BYTES);
        assert!(p.summary.ends_with("bytes total)"), "{}", p.summary);
    }

    #[test]
    fn agent_roundtrip_with_optional_fields_absent() {
        let mut json = serde_json::json!({
            "id": AgentId::generate(),
            "workspace_id": WorkspaceId::generate(),
            "title": "t",
            "provider": "codex",
            "model": null,
            "mode": null,
            "auto_approve": false,
            "provider_session_id": null,
            "state": "starting",
            "parent_id": null,
            "labels": {"k": "v"},
            "created_at": "2026-11-25T00:00:00Z",
            "last_error": null
        });
        let agent: Agent = serde_json::from_value(json.clone()).expect("deserialize");
        assert_eq!(agent.labels.get("k").map(String::as_str), Some("v"));
        assert!(
            !agent.stop_when_idle,
            "older agent records default to false"
        );
        json["stop_when_idle"] = serde_json::json!(false);
        assert!(!agent.mcp);
        assert_eq!(agent.depth, 0);
        assert_eq!(agent.archived_at, None);
        json["mcp"] = serde_json::json!(false);
        json["depth"] = serde_json::json!(0);
        json["archived_at"] = serde_json::Value::Null;
        assert_eq!(serde_json::to_value(&agent).unwrap(), json);
    }
}
