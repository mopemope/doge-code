//! Durable run records. Task order and prompt bytes are significant.
use crate::event::TurnOutcome;
use crate::ids::{AgentId, AttemptId, ProjectId, RunId, TaskId, TurnId, WorkspaceId};
use crate::methods::AgentCreateParams;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RunOrigin>,
    pub id: RunId,
    pub request_id: String,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    /// Typed input normalizes omitted defaults and label key order.
    pub input: AgentCreateParams,
    pub attempts: Vec<Attempt>,
    /// Outstanding provider startup for a follow-up on the current attempt.
    /// Kept out of Attempt so the original result and exit evidence stay intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<crate::ids::ResumeId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// Only set when dispatch failed before the provider launch claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<FailureStage>,
    pub id: AttemptId,
    pub agent_id: AgentId,
    pub turn_id: TurnId,
    pub state: AttemptState,
    /// Never infer process exit from a turn outcome or an interrupt reply.
    pub stop_requested: bool,
    pub stop_confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum AttemptState {
    Reserved,
    Starting,
    Running,
    Finished { outcome: TurnOutcome },
    NeedsReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOrigin {
    /// Binds a never-dispatched reservation to a durable daemon workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_ticket: Option<String>,
    /// Present only when this run consumed a verified conflict resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<RunId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub development: Option<Development>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_digest: Option<String>,
    pub project_id: ProjectId,
    pub base: String,
    pub base_commit: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRun {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub development: Option<Development>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_digest: Option<String>,
    pub request_id: String,
    pub project_id: ProjectId,
    pub base: String,
    pub provider: crate::model::ProviderKind,
    pub tasks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunAction {
    pub id: RunId,
    pub attempt: AttemptId,
}

/// One run by default, plus more rows for a batch request. Do not send the stored prompts or other launch inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPage {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub more: Vec<RunView>,
    #[serde(default)]
    pub slots_used: usize,
    #[serde(default)]
    pub slot_limit: usize,
    pub run: Option<RunView>,
    pub older: Option<RunId>,
    pub newer: Option<RunId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default)]
    pub slots_used: usize,
    #[serde(default)]
    pub slot_limit: usize,
    pub id: RunId,
    #[serde(flatten)]
    pub origin: RunOrigin,
    pub tasks: Vec<TaskView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskView {
    #[serde(default)]
    pub slot: Option<Slot>,
    pub id: TaskId,
    pub title: String,
    pub workspace_id: WorkspaceId,
    pub attempts: Vec<AttemptView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptView {
    #[serde(flatten)]
    pub attempt: Attempt,
    pub status: AttemptStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Queued,
    Starting,
    Running,
    WaitingPermission,
    Stopping,
    Succeeded,
    Failed,
    Interrupted,
    NeedsReview,
}

impl AttemptStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::WaitingPermission => "waiting for approval",
            Self::Stopping => "waiting for stop",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::NeedsReview => "outcome unknown (review)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    WorktreeCreation,
    Checkout,
}

impl FailureStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::WorktreeCreation => "worktree creation failed before launch",
            Self::Checkout => "checkout validation failed before launch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    Active,
    Resumed,
    StopUnconfirmed,
}

impl Slot {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Resumed => "resumed session",
            Self::StopUnconfirmed => "stop unconfirmed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Development {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoints: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub checks: Vec<String>,
    pub plan: bool,
    pub model: Option<String>,
    pub from_agent: Option<AgentId>,
}
