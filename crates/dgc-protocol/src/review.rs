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
    pub agent_id: AgentId,
    pub snapshot: String,
    pub notes: Vec<Note>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Verify {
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
    pub agent_id: AgentId,
    pub provider: crate::model::ProviderKind,
    pub snapshot: String,
}
