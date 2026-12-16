//! Durable run records. Task order and prompt bytes are significant.
use crate::event::TurnOutcome;
use crate::ids::{AgentId, AttemptId, RunId, TaskId, TurnId};
use crate::methods::AgentCreateParams;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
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
