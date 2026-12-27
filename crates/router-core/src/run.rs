//! The persisted description of one execution.

use crate::{
    change::ChangeRisk,
    domain::{Assessment, Level, Role},
    handoff::{Plan, Review, Verdict},
    state::RunState,
    verification::{TestPlan, Verification},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
use uuid::Uuid;

/// An issue that a run is to resolve. Somebody else may have written it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub author: Option<String>,
}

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
    /// The user's own judgement, which replaces the assessment's.
    #[serde(default)]
    pub complexity: Option<Level>,
    #[serde(default)]
    pub risk: Option<Level>,
    #[serde(default)]
    pub issue: Option<Issue>,
    /// Have a planner or a reviewer take part whatever the profile says.
    #[serde(default)]
    pub plan: bool,
    #[serde(default)]
    pub review: bool,
}

impl RunRequest {
    /// Everything that says what is wanted, for assessing it.
    pub fn text(&self) -> String {
        match &self.issue {
            Some(i) => format!("{}\n{}\n{}", i.title, self.task, i.body),
            None => self.task.clone(),
        }
    }

    /// One line, for commits and pull requests.
    pub fn title(&self) -> String {
        let text = match &self.issue {
            Some(issue) => &issue.title,
            None => &self.task,
        };
        let line = text.lines().next().unwrap_or_default().trim();
        if line.chars().count() <= 72 {
            return line.to_string();
        }
        let start: String = line.chars().take(69).collect();
        format!("{}...", start.trim_end())
    }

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

/// Where the isolated work happens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub worktree: PathBuf,
    pub branch: String,
    /// Start of the change. Moves only when newer commits of the target branch
    /// are brought into the worktree.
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

/// The change merged with commits that reached the target branch after the run
/// began. Covers exactly these two versions and no others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Combined {
    /// Tree of the change by itself.
    pub source_tree: String,
    pub target_commit: String,
    /// The merge, which is not on any branch yet.
    pub commit: String,
    pub verification: Verification,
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
    /// Stages that should have taken place but could not, and why.
    #[serde(default)]
    pub skipped: BTreeMap<Role, String>,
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
    /// The checks as they were before any agent started.
    #[serde(default)]
    pub test_plan: Option<TestPlan>,
    /// What the checks prove about `verified_tree`.
    #[serde(default)]
    pub verification: Option<Verification>,
    #[serde(default)]
    pub combined: Option<Combined>,
    /// What the change itself says about its risk.
    #[serde(default)]
    pub change_risk: Option<ChangeRisk>,
    /// An agent changed the settings or hooks of the `.git` it was given.
    #[serde(default)]
    pub metadata_changed: bool,
    /// Key of the results from before the change, if they were taken from an
    /// earlier run and have not been repeated here.
    #[serde(default)]
    pub reused_baseline: Option<String>,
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
    /// The approval was for a pull request instead of a local merge.
    #[serde(default)]
    pub as_pull_request: bool,
    /// Its address, once it exists.
    #[serde(default)]
    pub pull_request: Option<String>,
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
            skipped: BTreeMap::new(),
            repair: None,
            test_repairs: 0,
            review_repairs: 0,
            escalated: false,
            test_attempt: 0,
            verified: None,
            verified_tree: None,
            test_plan: None,
            verification: None,
            combined: None,
            change_risk: None,
            metadata_changed: false,
            reused_baseline: None,
            review: None,
            authors: Vec::new(),
            handoff_file: None,
            answer: None,
            integrated_commit: None,
            as_pull_request: false,
            pull_request: None,
            error: None,
        }
    }

    /// The checked merge with `target`, if it still applies.
    pub fn combined_with(&self, target: &str) -> Option<&Combined> {
        self.combined.as_ref().filter(|c| {
            c.target_commit == target && self.verified_tree.as_ref() == Some(&c.source_tree)
        })
    }

    /// Why an approval has to say that it accepts the open concerns.
    pub fn open_concerns(&self) -> Option<String> {
        let combined = self.combined.as_ref().map(|c| &c.verification);
        let mut found: Vec<_> = [self.verification.as_ref(), combined]
            .into_iter()
            .flatten()
            .filter(|v| v.needs_acknowledgement())
            .map(Verification::describe)
            .collect();
        found.extend(self.review_concern());
        (!found.is_empty()).then(|| found.join("\n"))
    }

    fn review_concern(&self) -> Option<String> {
        let review = self.review.as_ref()?;
        let risky = self
            .change_risk
            .as_ref()
            .is_some_and(|c| c.level == Level::High);
        match review.verdict {
            Verdict::RequestChanges => Some(format!(
                "review: {} requested changes ({} finding(s)): {}",
                review.reviewer,
                review.findings.len(),
                review.summary.trim()
            )),
            Verdict::Inconclusive => Some(format!(
                "review: it was called for, but there is no result: {}",
                review.summary.trim()
            )),
            Verdict::Approve if risky && !review.independent => {
                Some("review: the change is risky, and only its own author has looked at it".into())
            }
            Verdict::Approve => None,
        }
    }

    pub fn short_id(&self) -> String {
        self.id.simple().to_string()[..8].to_string()
    }
}
