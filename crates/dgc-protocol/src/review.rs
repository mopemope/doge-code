//! Workspace review snapshots and turn-scoped evidence.
use crate::{
    event::TurnOutcome,
    ids::{AgentId, TurnId, WorkspaceId},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffQuery {
    pub target: String,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub stat: bool,
    #[serde(default)]
    pub files: bool,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default = "first_page")]
    pub page: usize,
    #[serde(default)]
    pub snapshot: Option<String>,
}

fn first_page() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diff {
    pub page: usize,
    pub pages: usize,
    /// One-based section rows, including a partial line on the previous page.
    pub first_rows: [usize; 4],
    pub workspace_id: WorkspaceId,
    pub base: String,
    pub head: String,
    pub committed: String,
    pub staged: String,
    pub unstaged: String,
    pub untracked: Vec<String>,
    /// Small UTF-8 untracked file explicitly requested by literal name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub truncated: bool,
    /// Absent when Git output or untracked content cannot be fully checked.
    pub snapshot: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Committed,
    Staged,
    Unstaged,
    Untracked,
}

impl Section {
    pub const ALL: [Self; 4] = [
        Self::Committed,
        Self::Staged,
        Self::Unstaged,
        Self::Untracked,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Committed => "Committed",
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
        }
    }
}

impl Diff {
    pub fn lines(&self, section: Section) -> Box<dyn Iterator<Item = &str> + '_> {
        match section {
            Section::Committed => Box::new(self.committed.lines()),
            Section::Staged => Box::new(self.staged.lines()),
            Section::Unstaged => Box::new(self.unstaged.lines()),
            Section::Untracked => Box::new(self.untracked.iter().map(String::as_str)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
    pub turn_id: TurnId,
    pub snapshot: String,
    #[serde(default)]
    pub finished_snapshot: Option<String>,
    pub script: String,
    pub command: String,
    pub cwd: String,
    pub environment: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stopped: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    NotRun,
    Unknown,
    Stale,
    Passed,
    Failed,
}
impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotRun => "not run",
            Self::Unknown => "unconfirmed",
            Self::Stale => "outdated",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Review {
    pub diff: Diff,
    pub turn_id: Option<TurnId>,
    pub outcome: Option<TurnOutcome>,
    pub model_report: Option<String>,
    pub usage: Usage,
    /// The latest launch, retained for existing clients.
    pub verification: Verdict,
    #[serde(default)]
    pub checks: Vec<CheckSummary>,
    pub evidence: Option<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub section: Section,
    /// One-based row in the original unified diff section.
    pub row: usize,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Feedback {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_turn: Option<TurnId>,
    #[serde(default)]
    pub message: Option<String>,
    pub agent_id: AgentId,
    pub snapshot: String,
    pub notes: Vec<Note>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Verify {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_turn: Option<TurnId>,
    pub agent_id: AgentId,
    pub script: String,
    pub snapshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckSummary {
    pub script: String,
    pub verdict: Verdict,
    pub snapshot: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stopped: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_turn: Option<TurnId>,
    pub agent_id: AgentId,
    pub provider: crate::model::ProviderKind,
    pub snapshot: String,
}

/// A bounded, observational record. Paths describe the checkout at a boundary,
/// not authorship. Missing data must never be interpreted as a clean tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSnapshot {
    /// Git object in the originating project. May have expired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    pub base: String,
    pub head: String,
    pub snapshot: Option<String>,
    pub files: Vec<String>,
    pub incomplete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnChange {
    pub turn_id: TurnId,
    pub started_at: String,
    pub before: Option<TurnSnapshot>,
    pub after: Option<TurnSnapshot>,
    pub outcome: Option<TurnOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewNote {
    Add {
        agent_id: AgentId,
        snapshot: String,
        text: String,
    },
    Resolve {
        agent_id: AgentId,
        number: usize,
        resolved: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub number: usize,
    pub turn_id: TurnId,
    pub snapshot: String,
    pub text: String,
    pub resolved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndependentReview {
    pub verdict: String,
    pub issues: Vec<ReviewIssue>,
    pub agent_id: AgentId,
    pub target_id: AgentId,
    pub target_turn_id: TurnId,
    pub reviewer_turn_id: TurnId,
    pub provider: crate::model::ProviderKind,
    pub state: crate::model::AgentState,
    pub snapshot: String,
    pub matches_snapshot: bool,
    pub outcome: Option<TurnOutcome>,
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewStatus {
    pub latest_turn: Option<TurnId>,
    pub latest_outcome: Option<TurnOutcome>,
    pub agent_id: AgentId,
    pub turn_id: TurnId,
    pub snapshot: Option<String>,
    pub outcome: Option<TurnOutcome>,
    pub model_report: Option<String>,
    pub reviews: Vec<IndependentReview>,
    pub reviews_incomplete: bool,
    /// Older records were omitted after the newest reviews were read successfully.
    #[serde(default)]
    pub reviews_truncated: bool,
    pub findings: Option<Vec<Finding>>,
    pub open_findings: usize,
    pub checks: Vec<CheckSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonRow {
    pub task_id: crate::ids::TaskId,
    pub agent_id: AgentId,
    pub status: crate::run::AttemptStatus,
    pub report: Option<ReviewStatus>,
    pub files_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunComparison {
    pub id: crate::ids::RunId,
    pub tasks: Vec<ComparisonRow>,
    pub overlaps: std::collections::BTreeMap<String, Vec<crate::ids::TaskId>>,
    pub incomplete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewIssue {
    pub severity: String,
    pub file: String,
    pub line: u32,
    pub description: String,
    pub reproduction: String,
}
impl ReviewIssue {
    pub fn note(&self) -> String {
        format!(
            "[{}] {}:{} {} ({})",
            self.severity, self.file, self.line, self.description, self.reproduction
        )
    }
}
impl ReviewStatus {
    pub fn approved(&self) -> bool {
        self.latest_outcome == Some(TurnOutcome::Succeeded)
            && self.snapshot.is_some()
            && self.open_findings == 0
            && !self.reviews_incomplete
            && self.reviews.first().is_some_and(|r| {
                r.matches_snapshot
                    && r.verdict == "approved"
                    && r.outcome == Some(TurnOutcome::Succeeded)
                    && r.state == crate::model::AgentState::Stopped
            })
    }
}
