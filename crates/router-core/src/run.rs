//! The persisted description of one execution.

use crate::{
    domain::{Assessment, Role},
    handoff::{Plan, Review},
    state::RunState,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
use uuid::Uuid;

/// What the user asked for. Never changes after submission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRequest {
    pub task: String,
    pub repo: PathBuf,
    pub profile: String,
    /// Run a single role instead of the whole workflow.
    #[serde(default)]
    pub role: Option<Role>,
    /// Agent used for every role that has no entry in `role_agents`.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub role_agents: BTreeMap<Role, String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
}

impl RunRequest {
    pub fn agent_for(&self, role: Role) -> Option<&str> {
        self.role_agents
            .get(&role)
            .or(self.agent.as_ref())
            .map(String::as_str)
    }

    /// Read-only single-role runs produce an answer rather than a change.
    pub fn is_answer_only(&self) -> bool {
        self.role.is_some_and(|r| !r.writes())
    }
}

/// Where the isolated work happens. Fixed once created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub worktree: PathBuf,
    pub branch: String,
    pub base_commit: String,
    /// Branch checked out in the user's repository when the run began; the
    /// only place its changes may be integrated. `None` for a detached HEAD.
    pub target_branch: Option<String>,
}

/// Why the next repair is being made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum RepairCause {
    Tests,
    Review,
    Human { comment: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: Uuid,
    pub request: RunRequest,
    pub state: RunState,
    /// Phase to re-enter when a stopped run is resumed.
    pub resume_state: Option<RunState>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub assessment: Option<Assessment>,
    #[serde(default)]
    pub workspace: Option<WorkspaceInfo>,
    #[serde(default)]
    pub exploration: Option<String>,
    #[serde(default)]
    pub plan: Option<Plan>,
    #[serde(default)]
    pub plan_feedback: Option<String>,
    #[serde(default)]
    pub repair: Option<RepairCause>,
    /// Automatic repairs since the last human decision.
    #[serde(default)]
    pub test_repairs: u32,
    #[serde(default)]
    pub review_repairs: u32,
    #[serde(default)]
    pub escalated: bool,
    /// Counts passes through the test phase; groups stored test results.
    #[serde(default)]
    pub test_attempt: u32,
    /// `Some(true)` only if at least one real check ran and all of them passed.
    #[serde(default)]
    pub verified: Option<bool>,
    /// Tree hash that `verified` refers to; approval of anything else is refused.
    #[serde(default)]
    pub verified_tree: Option<String>,
    #[serde(default)]
    pub review: Option<Review>,
    /// Agents that have written code in this run, for reviewer independence.
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub handoff_file: Option<PathBuf>,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub integrated_commit: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl RunRecord {
    pub fn new(request: RunRequest) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            request,
            state: RunState::Created,
            resume_state: None,
            created_at: now,
            updated_at: now,
            assessment: None,
            workspace: None,
            exploration: None,
            plan: None,
            plan_feedback: None,
            repair: None,
            test_repairs: 0,
            review_repairs: 0,
            escalated: false,
            test_attempt: 0,
            verified: None,
            verified_tree: None,
            review: None,
            authors: Vec::new(),
            handoff_file: None,
            answer: None,
            integrated_commit: None,
            error: None,
        }
    }

    pub fn short_id(&self) -> String {
        self.id.simple().to_string()[..8].to_string()
    }
}
