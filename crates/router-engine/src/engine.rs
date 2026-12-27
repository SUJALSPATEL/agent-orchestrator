//! Operations on runs. Clients call these; none of them contain policy.

use crate::driver::{Driver, RUNS};
use router_agents::Registry;
use router_core::{
    Config, EventKind, Role, RunRecord, RunState,
    config::ConfigError,
    run::{RepairCause, RunRequest, WorkspaceInfo},
};
use router_store::{DecisionRecord, Fate, Lease, Store, StoreError};
use router_workspace::{GitError, Repo, Workspace, git::ChangedFile, workspace};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("{0}")]
    Setup(String),
    /// The request does not make sense for the run or configuration.
    #[error("{0}")]
    Invalid(String),
}

/// A person's answer at an approval gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Approve,
    /// Approves although the checks leave open whether the change is right.
    ApproveDespiteConcerns,
    /// Approves publishing the change as a pull request instead of merging it
    /// into the local branch.
    PullRequest {
        accept_concerns: bool,
    },
    /// Ends the run without integrating anything.
    Reject {
        comment: Option<String>,
    },
    /// Sends the work back with instructions.
    RequestChanges {
        comment: String,
    },
}

/// A run that this process has the right to drive.
#[derive(Debug)]
pub struct Execution {
    pub run: RunRecord,
    pub(crate) lease: Lease,
}

#[derive(Clone)]
pub struct Engine {
    pub(crate) store: Store,
    pub(crate) config: Arc<Config>,
    pub(crate) registry: Registry,
    pub(crate) worktrees: PathBuf,
}

impl Engine {
    pub fn new(store: Store, config: Arc<Config>, registry: Registry, worktrees: PathBuf) -> Self {
        Self {
            store,
            config,
            registry,
            worktrees,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Validates and records a request. Call [`drive`](Self::drive) next.
    pub async fn submit(&self, mut request: RunRequest) -> Result<Execution, EngineError> {
        let invalid = |message: String| Err(EngineError::Invalid(message));
        request.task = request.task.trim().to_string();
        if request.task.is_empty() {
            return invalid("the task is empty".into());
        }
        if !self.config.profiles.contains_key(&request.profile) {
            let known: Vec<_> = self.config.profiles.keys().map(String::as_str).collect();
            return invalid(format!(
                "unknown profile '{}' (available: {})",
                request.profile,
                known.join(", ")
            ));
        }
        for agent in request.role_agents.values().chain(&request.agent) {
            match self.config.agents.get(agent) {
                None => return invalid(format!("unknown agent '{agent}'")),
                Some(a) if !a.enabled => {
                    return invalid(format!(
                        "agent '{agent}' is not enabled in the configuration"
                    ));
                }
                Some(_) => {}
            }
        }
        if request
            .max_cost_usd
            .is_some_and(|c| !c.is_finite() || c <= 0.0)
        {
            return invalid("the cost limit must be greater than zero".into());
        }
        if self.config.enabled_agents().next().is_none() {
            return invalid("no agents are enabled; run `router init` first".into());
        }
        let limits = &self.config.limits;
        let room = limits
            .max_concurrent_runs
            .saturating_add(limits.max_queued_runs);
        if self.store.in_line(RUNS).await? >= room {
            return invalid(format!(
                "{} runs are already waiting (limits.max_queued_runs)",
                limits.max_queued_runs
            ));
        }
        let repo = Repo::discover(&request.repo).await?;
        repo.head().await?;
        request.repo = repo.root().to_path_buf();
        let run = RunRecord::new(request);
        let lease = self.store.create_run(&run).await?;
        Ok(Execution { run, lease })
    }

    /// Advances a run until it finishes, stops or needs a person. Cancelling
    /// `cancel` stops it at the next safe point and preserves its state.
    pub async fn drive(
        &self,
        execution: Execution,
        cancel: CancellationToken,
    ) -> Result<RunRecord, EngineError> {
        Driver::new(self, execution, cancel).run_to_pause().await
    }

    /// Prepares to continue a stopped or interrupted run, or one whose manual
    /// work is finished.
    pub async fn resume(&self, id: Uuid) -> Result<Execution, EngineError> {
        self.resume_with(id, None).await
    }

    /// Like [`resume`](Self::resume), with another limit for the cost of the
    /// whole run, what it has cost so far included.
    pub async fn resume_with(
        &self,
        id: Uuid,
        max_cost_usd: Option<f64>,
    ) -> Result<Execution, EngineError> {
        if max_cost_usd.is_some_and(|c| !c.is_finite() || c < 0.0) {
            return Err(EngineError::Invalid(
                "the limit must not be negative".into(),
            ));
        }
        let lease = self.take(id).await?;
        let mut run = self.store.get_run(id).await?.run;
        run.request.max_cost_usd = max_cost_usd.or(run.request.max_cost_usd);
        let prepared = async {
            match run.state {
                state if state.is_active() => {
                    self.store.fail_orphaned_steps(id).await?;
                    let message = format!("Resuming after an interruption during {state}");
                    self.store
                        .append_event(id, &EventKind::Note { message })
                        .await?;
                }
                RunState::AwaitingHandoff => {
                    let reason = Some("manual work reported as finished".into());
                    self.store
                        .transition(&lease, &mut run, RunState::Testing, reason)
                        .await?;
                }
                state if state.is_stopped() => {
                    // Waiting states are left through a decision instead.
                    let target = run.resume_state.unwrap_or(RunState::Discovering);
                    let target = if target == RunState::Created {
                        RunState::Discovering
                    } else {
                        target
                    };
                    // A person asked for more, so automatic limits start over.
                    reset_limits(&mut run);
                    run.error = None;
                    let reason = Some("resumed".into());
                    self.store
                        .transition(&lease, &mut run, target, reason)
                        .await?;
                }
                state => return Err(EngineError::Invalid(cannot("resumed", state))),
            }
            Ok(())
        };
        self.or_release(prepared.await, &lease).await?;
        Ok(Execution { run, lease })
    }

    /// Records a decision. The result must be driven unless the run ended.
    pub async fn decide(&self, id: Uuid, choice: Choice) -> Result<Execution, EngineError> {
        let lease = self.take(id).await?;
        let mut run = self.store.get_run(id).await?.run;
        let outcome = self.apply(&lease, &mut run, choice).await;
        self.or_release(outcome, &lease).await?;
        Ok(Execution { run, lease })
    }

    async fn apply(
        &self,
        lease: &Lease,
        run: &mut RunRecord,
        choice: Choice,
    ) -> Result<(), EngineError> {
        use RunState::*;
        let gate = match run.state {
            AwaitingPlanApproval => "plan",
            AwaitingFinalApproval => "final",
            _ if run.state.is_stopped() || run.state == AwaitingHandoff => "stopped",
            state => return Err(EngineError::Invalid(cannot("decided on", state))),
        };
        let accepting = matches!(
            choice,
            Choice::ApproveDespiteConcerns
                | Choice::PullRequest {
                    accept_concerns: true
                }
        );
        let as_pull_request = matches!(choice, Choice::PullRequest { .. });
        let (next, comment) = match (gate, choice) {
            (_, Choice::Reject { comment }) => (Rejected, comment),
            ("plan", Choice::Approve | Choice::ApproveDespiteConcerns) => (Implementing, None),
            ("plan", Choice::RequestChanges { comment }) => {
                run.plan_feedback = Some(comment.clone());
                (Planning, Some(comment))
            }
            (
                "final",
                Choice::Approve | Choice::ApproveDespiteConcerns | Choice::PullRequest { .. },
            ) => {
                run.as_pull_request = as_pull_request;
                self.check_unchanged(run).await?;
                if !accepting && let Some(concerns) = run.open_concerns() {
                    return Err(EngineError::Invalid(format!(
                        "it is open whether this change is right, so approving it has to accept that explicitly\n{concerns}"
                    )));
                }
                (Integrating, None)
            }
            ("final", Choice::RequestChanges { comment }) => {
                reset_limits(run);
                run.repair = Some(RepairCause::Human {
                    comment: comment.clone(),
                });
                (Repairing, Some(comment))
            }
            _ => {
                return Err(EngineError::Invalid(format!(
                    "the run is {}; it can be resumed or rejected",
                    run.state
                )));
            }
        };
        // Whatever stopped it before has been decided on.
        run.error = None;
        let approved = matches!(next, Implementing | Integrating);
        self.store.transition(lease, run, next, None).await?;
        let covers = next == Integrating;
        let base = run.workspace.as_ref().map(|w| w.base_commit.clone());
        let target = run.combined.as_ref().map(|c| c.target_commit.clone());
        let decision = DecisionRecord {
            gate: gate.into(),
            approved,
            comment: comment.clone(),
            at: chrono::Utc::now(),
            source_tree: run.verified_tree.clone().filter(|_| covers),
            target_commit: target.or(base).filter(|_| covers),
            accepted: run.open_concerns().filter(|_| covers),
        };
        self.store.save_decision(run.id, &decision).await?;
        if gate == "final"
            && let Some(step) = self.store.last_writing_step(run.id).await?
        {
            let (good, reason) = match next {
                Integrating => (true, "accepted by a person"),
                Rejected => (false, "rejected by a person"),
                _ => (false, "a person asked for changes"),
            };
            self.store.grade_step(step.id, good, reason).await?;
            let fate = Fate {
                accepted: Some(good),
                ..Default::default()
            };
            self.store.save_fate(step.id, &fate).await?;
        }
        let event = EventKind::Decision {
            gate: gate.into(),
            approved,
            comment,
        };
        self.store.append_event(run.id, &event).await?;
        Ok(())
    }

    /// Approval covers exactly the content that was tested and reviewed.
    async fn check_unchanged(&self, run: &RunRecord) -> Result<(), EngineError> {
        let tree = open(run).await?.snapshot().await?.tree;
        if run.verified_tree.as_deref() == Some(tree.as_str()) {
            return Ok(());
        }
        Err(EngineError::Invalid(
            "the worktree changed after it was checked; request changes to check it again".into(),
        ))
    }

    /// Stops a run. Returns false if it was already finished.
    pub async fn cancel(&self, id: Uuid) -> Result<bool, EngineError> {
        // Whoever is driving the run cancels it, so that agents are ended too.
        // If that process has died, nobody will: then its lease runs out.
        let mut asked = false;
        while self.store.request_cancel(id).await? {
            asked = true;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let state = self.store.get_run(id).await?.run.state;
            if !state.is_active() {
                return Ok(state == RunState::Cancelled);
            }
        }
        let lease = self.take(id).await?;
        let mut run = self.store.get_run(id).await?.run;
        let can = run.state.can_transition_to(RunState::Cancelled);
        let outcome = if can {
            self.store.fail_orphaned_steps(id).await?;
            self.store
                .transition(&lease, &mut run, RunState::Cancelled, None)
                .await
        } else {
            Ok(())
        };
        self.store.release(&lease).await?;
        outcome?;
        // It may have followed the request just before the lease was taken.
        Ok(can || (asked && run.state == RunState::Cancelled))
    }

    pub async fn diff(&self, run: &RunRecord) -> Result<(Vec<ChangedFile>, String), EngineError> {
        let Some(info) = &run.workspace else {
            return Ok((vec![], String::new()));
        };
        if let Some(commit) = &run.integrated_commit {
            // The worktree may be gone; the repository has the result.
            let repo = Repo::at(&run.request.repo);
            if !info.worktree.exists() {
                return Ok((vec![], repo.diff_commits(&info.base_commit, commit).await?));
            }
        }
        let tree = open(run).await?;
        let tree = tree.files();
        Ok((
            tree.changed_files(&info.base_commit).await?,
            tree.diff(&info.base_commit).await?,
        ))
    }

    /// Deletes the worktree and branch of a run that needs them no longer.
    pub async fn clean(&self, id: Uuid, force: bool) -> Result<bool, EngineError> {
        let lease = self.take(id).await?;
        let run = self.store.get_run(id).await?.run;
        let outcome = async {
            if !run.state.is_terminal() && !force {
                return Err(EngineError::Invalid(format!(
                    "the run is {}, so its workspace may still be needed; reject it first or use --force",
                    run.state
                )));
            }
            let Some(info) = run.workspace.as_ref() else { return Ok(false) };
            // Stored data decides which directory is deleted; make sure it is
            // one of ours.
            if info.worktree.parent() != Some(self.worktrees.as_path()) || !info.branch.starts_with("router/") {
                return Err(EngineError::Invalid(format!("{} is not managed by router", info.worktree.display())));
            }
            let existed = info.worktree.exists();
            // The repository may have been moved or deleted since.
            let repo = Repo::at(&run.request.repo);
            let reachable = repo.head().await.is_ok();
            if reachable {
                repo.unregister(&info.worktree).await?;
                repo.unregister(&check_path(&info.worktree)).await?;
            }
            for path in [&info.worktree, &check_path(&info.worktree), &state_path(&info.worktree)] {
                workspace::forget(path)?;
            }
            if reachable {
                repo.remove_branch(&info.branch).await?;
            }
            Ok(existed)
        }
        .await;
        self.store.release(&lease).await?;
        outcome
    }

    async fn take(&self, id: Uuid) -> Result<Lease, EngineError> {
        self.store.get_run(id).await?;
        Ok(self.store.acquire(id).await?)
    }

    async fn or_release(
        &self,
        result: Result<(), EngineError>,
        lease: &Lease,
    ) -> Result<(), EngineError> {
        if result.is_err() {
            self.store.release(lease).await?;
        }
        result
    }
}

fn reset_limits(run: &mut RunRecord) {
    run.test_repairs = 0;
    run.review_repairs = 0;
    run.escalated = false;
}

fn cannot(action: &str, state: RunState) -> String {
    format!("the run is {state} and cannot be {action}")
}

/// The directory that the agents of a run work in.
pub(crate) async fn open(run: &RunRecord) -> Result<Workspace, EngineError> {
    let Some(info) = &run.workspace else {
        return Err(EngineError::Invalid("the run has no worktree yet".into()));
    };
    if !info.worktree.is_dir() {
        return Err(EngineError::Invalid(format!(
            "the worktree {} no longer exists",
            info.worktree.display()
        )));
    }
    let tree = agents_workspace(run, info).await?;
    if !tree.is_complete() {
        tree.adopt(&info.branch, &info.base_commit).await?;
    }
    Ok(tree)
}

pub(crate) async fn agents_workspace(
    run: &RunRecord,
    info: &WorkspaceInfo,
) -> Result<Workspace, GitError> {
    let repo = Repo::at(&run.request.repo);
    Workspace::new(&repo, &info.worktree, &state_path(&info.worktree), "agent").await
}

/// Where the checks of a run take place. Agents cannot prepare it.
pub(crate) async fn check_workspace(
    run: &RunRecord,
    info: &WorkspaceInfo,
) -> Result<Workspace, GitError> {
    let repo = Repo::at(&run.request.repo);
    let path = check_path(&info.worktree);
    Workspace::new(&repo, &path, &state_path(&info.worktree), "check").await
}

fn beside(worktree: &Path, what: &str) -> PathBuf {
    let name = worktree.file_name().unwrap_or_default().to_string_lossy();
    worktree.with_file_name(format!("{name}-{what}"))
}

fn check_path(worktree: &Path) -> PathBuf {
    beside(worktree, "check")
}

/// What this program notes about the directories, out of the agents' way.
fn state_path(worktree: &Path) -> PathBuf {
    beside(worktree, "state")
}

/// Failing to clean up is no reason to fail the run; cleaning tries again.
pub(crate) fn remove_check_workspace(info: &WorkspaceInfo) {
    let path = check_path(&info.worktree);
    if let Err(error) = workspace::forget(&path) {
        tracing::warn!(path = %path.display(), %error, "could not remove a checking worktree");
    }
}

/// The role an answer-only run was asked for.
pub(crate) fn answer_role(run: &RunRecord) -> Role {
    run.request.role.unwrap_or(Role::General)
}
