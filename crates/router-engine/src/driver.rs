//! Moves one run through the workflow.
//!
//! Each phase does its work, stores the results and then changes state in the
//! same write, so that after a crash the interrupted phase simply runs again.

use crate::engine::{Engine, EngineError, Execution, answer_role, worktree};
use router_agents::Probe;
use router_core::{
    EventKind, Role, RunRecord, RunState,
    classify::classify,
    config::Profile,
    handoff::{Brief, Plan, Review, Verdict},
    run::{RepairCause, WorkspaceInfo},
};
use router_store::{Heartbeat, LEASE_EXPIRY, Lease, StoreError, TestRecord};
use router_workspace::{GitError, Repo, process::End, verify};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Why a phase could not be completed.
#[derive(Debug)]
pub(crate) enum Halt {
    Cancelled,
    /// A person has to look at it.
    Attention(String),
    Error(EngineError),
}

impl<E: Into<EngineError>> From<E> for Halt {
    fn from(error: E) -> Self {
        Self::Error(error.into())
    }
}

pub(crate) type Phase<T = ()> = Result<T, Halt>;

pub(crate) struct Driver<'a> {
    pub engine: &'a Engine,
    pub run: RunRecord,
    pub lease: Lease,
    pub cancel: CancellationToken,
    /// Agent availability, checked once per session.
    pub probes: BTreeMap<String, Probe>,
}

impl<'a> Driver<'a> {
    pub fn new(engine: &'a Engine, execution: Execution, cancel: CancellationToken) -> Self {
        let Execution { run, lease } = execution;
        Self {
            engine,
            run,
            lease,
            cancel,
            probes: BTreeMap::new(),
        }
    }

    pub async fn run_to_pause(mut self) -> Result<RunRecord, EngineError> {
        // A child token, so that a cancellation requested through the database
        // does not also cancel the caller's other work.
        self.cancel = self.cancel.child_token();
        let lost = Arc::new(AtomicBool::new(false));
        let heartbeat = tokio::spawn(keep_alive(
            self.engine.clone(),
            self.lease.clone(),
            self.cancel.clone(),
            lost.clone(),
        ));
        let result = self.advance(&lost).await;
        heartbeat.abort();
        self.engine.store.release(&self.lease).await?;
        result.map(|()| self.run)
    }

    async fn advance(&mut self, lost: &AtomicBool) -> Result<(), EngineError> {
        while self.run.state.is_active() {
            let outcome = if self.cancel.is_cancelled() {
                Err(Halt::Cancelled)
            } else {
                self.phase().await
            };
            if lost.load(Ordering::SeqCst) {
                return Err(StoreError::LeaseLost.into());
            }
            let (state, reason) = match outcome {
                Ok(()) => continue,
                Err(Halt::Cancelled) => (RunState::Cancelled, "cancelled".to_string()),
                Err(Halt::Attention(why)) => (RunState::NeedsAttention, why),
                // Without the database there is nowhere to record a failure.
                Err(Halt::Error(e @ EngineError::Store(_))) => return Err(e),
                Err(Halt::Error(e)) => (RunState::Failed, e.to_string()),
            };
            if state != RunState::Cancelled {
                self.run.error = Some(reason.clone());
            }
            self.go(state, Some(reason)).await?;
        }
        Ok(())
    }

    async fn phase(&mut self) -> Phase {
        match self.run.state {
            RunState::Created => Ok(self.go(RunState::Discovering, None).await?),
            RunState::Discovering => self.discover().await,
            RunState::Exploring => self.explore().await,
            RunState::Planning => self.plan().await,
            RunState::Implementing => self.implement().await,
            RunState::Testing => self.test().await,
            RunState::Repairing => self.repair().await,
            RunState::Reviewing => self.review().await,
            RunState::Answering => self.answer().await,
            RunState::Integrating => self.integrate().await,
            // Not active, so the loop has already ended.
            _ => Ok(()),
        }
    }

    // ---- helpers -------------------------------------------------------

    pub async fn go(&mut self, to: RunState, reason: Option<String>) -> Result<(), StoreError> {
        self.engine
            .store
            .transition(&self.lease, &mut self.run, to, reason)
            .await
    }

    pub async fn save(&mut self) -> Result<(), StoreError> {
        self.engine.store.save_run(&self.lease, &mut self.run).await
    }

    pub async fn event(&self, kind: EventKind) -> Result<(), StoreError> {
        self.engine.store.append_event(self.run.id, &kind).await
    }

    pub async fn warn(&self, message: impl Into<String>) -> Result<(), StoreError> {
        self.event(EventKind::Warning {
            message: message.into(),
        })
        .await
    }

    pub fn profile(&self) -> Phase<Profile> {
        // The configuration may have changed since the run was submitted.
        let name = &self.run.request.profile;
        let profile = self.engine.config.profiles.get(name).cloned();
        profile.ok_or_else(|| Halt::Attention(format!("profile '{name}' is no longer configured")))
    }

    fn assessment(&self) -> router_core::Assessment {
        self.run
            .assessment
            .clone()
            .unwrap_or_else(|| classify(&self.run.request.task))
    }

    fn base(&self) -> String {
        self.run
            .workspace
            .as_ref()
            .map(|w| w.base_commit.clone())
            .unwrap_or_default()
    }

    fn brief(&self) -> Brief<'_> {
        Brief {
            task: &self.run.request.task,
            exploration: self.run.exploration.as_deref(),
            plan: self.run.plan.as_ref(),
            ..Default::default()
        }
    }

    /// The latest check results, in the form given to agents.
    async fn test_report(&self) -> Phase<String> {
        let tests = self.engine.store.tests(self.run.id).await?;
        let latest: Vec<_> = tests
            .iter()
            .filter(|t| t.attempt == self.run.test_attempt)
            .collect();
        if latest.is_empty() {
            return Ok(
                "No checks were run: none are configured or detected for this project.".into(),
            );
        }
        let report = latest.iter().map(|t| {
            if t.passed {
                format!("`{}` passed.", t.command)
            } else {
                let end = if t.timed_out {
                    End::TimedOut
                } else {
                    End::Exited
                };
                verify::failure_summary(&t.command, &t.stdout, &t.stderr, t.exit_code, end)
            }
        });
        Ok(report.collect::<Vec<_>>().join("\n\n"))
    }

    // ---- phases --------------------------------------------------------

    async fn discover(&mut self) -> Phase {
        let repo = Repo::at(&self.run.request.repo);
        if self.run.assessment.is_none() {
            let assessment = classify(&self.run.request.task);
            self.event(EventKind::Classified {
                assessment: assessment.clone(),
            })
            .await?;
            self.run.assessment = Some(assessment);
        }
        if self.run.workspace.is_none() {
            let id = self.run.short_id();
            self.run.workspace = Some(WorkspaceInfo {
                worktree: self.engine.worktrees.join(&id),
                branch: format!("router/{id}"),
                base_commit: repo.head().await?,
                target_branch: repo.branch().await?,
            });
            // Recorded first, so that a worktree never exists without a run
            // that knows about it.
            self.save().await?;
            let dirty = repo.dirty_files().await?;
            if !dirty.is_empty() && !self.run.request.is_answer_only() {
                self.warn(format!(
                    "{} uncommitted file(s) in your working tree are not visible to this run; it starts from the last commit",
                    dirty.len()
                ))
                .await?;
            }
        }
        if let Some(info) = self.run.workspace.clone().filter(|w| !w.worktree.exists()) {
            repo.add_worktree(&info.worktree, &info.branch, &info.base_commit)
                .await?;
        }

        let (profile, assessment) = (self.profile()?, self.assessment());
        let next = match self.run.request.role {
            Some(role) if !role.writes() => RunState::Answering,
            Some(_) => RunState::Implementing,
            None if profile.wants_exploration(&assessment) => RunState::Exploring,
            None if profile.wants_plan(&assessment) => RunState::Planning,
            None => RunState::Implementing,
        };
        Ok(self.go(next, None).await?)
    }

    async fn explore(&mut self) -> Phase {
        let prompt = self.brief().explorer();
        match self.agent(Role::Explorer, prompt, false).await {
            Ok(done) => self.run.exploration = Some(done.text),
            // Useful, but the planner can also read the repository itself.
            Err(Halt::Attention(why)) => {
                self.warn(format!("Continuing without exploration: {why}"))
                    .await?
            }
            Err(other) => return Err(other),
        }
        let wants_plan = self.profile()?.wants_plan(&self.assessment());
        let next = if wants_plan {
            RunState::Planning
        } else {
            RunState::Implementing
        };
        Ok(self.go(next, None).await?)
    }

    async fn plan(&mut self) -> Phase {
        let feedback = self.run.plan_feedback.clone();
        let prompt = Brief {
            plan_feedback: feedback.as_deref(),
            ..self.brief()
        }
        .planner();
        let done = self.agent(Role::Planner, prompt, false).await?;
        self.run.plan = Some(Plan::parse(&done.text));
        self.run.plan_feedback = None;
        let wants_approval = self.profile()?.wants_plan_approval(&self.assessment());
        let next = if wants_approval {
            RunState::AwaitingPlanApproval
        } else {
            RunState::Implementing
        };
        Ok(self.go(next, None).await?)
    }

    async fn implement(&mut self) -> Phase {
        let tree = worktree(&self.run)?;
        let mut prompt = self.brief().implementer();
        if !tree.dirty_files().await?.is_empty() {
            prompt.push_str("\nAn earlier attempt was interrupted. Its unfinished work is in the directory; check it before relying on it.\n");
        }
        let done = self.agent(Role::Implementer, prompt, false).await?;
        self.after_writing(done.handoff).await
    }

    async fn repair(&mut self) -> Phase {
        let cause = self.run.repair.clone().unwrap_or(RepairCause::Tests);
        let tree = worktree(&self.run)?;
        tree.snapshot().await?;
        let files = file_list(&tree, &self.base()).await?;
        let diff = tree.diff(&self.base()).await?;
        let report = self.test_report().await?;
        let review = self
            .run
            .review
            .clone()
            .filter(|_| cause != RepairCause::Tests);
        let prompt = Brief {
            changed_files: &files,
            diff: Some(&diff),
            test_report: Some(&report),
            review: review.as_ref(),
            repair: Some(&cause),
            ..self.brief()
        }
        .debugger();
        let escalating = self.run.escalated && cause == RepairCause::Tests;
        let done = self.agent(Role::Debugger, prompt, escalating).await?;
        self.after_writing(done.handoff).await
    }

    async fn after_writing(&mut self, handoff: Option<std::path::PathBuf>) -> Phase {
        self.run.handoff_file = handoff;
        let next = if self.run.handoff_file.is_some() {
            RunState::AwaitingHandoff
        } else {
            RunState::Testing
        };
        Ok(self.go(next, None).await?)
    }

    async fn test(&mut self) -> Phase {
        let tree = worktree(&self.run)?;
        // Taken before the checks, so files they generate are not included.
        let snapshot = tree.snapshot().await?;
        if tree.changed_files(&self.base()).await?.is_empty() {
            return Err(Halt::Attention(
                "the agent finished without changing any files".into(),
            ));
        }
        self.run.test_attempt += 1;
        self.run.verified = None;
        self.run.verified_tree = Some(snapshot);
        self.run.review = self
            .run
            .review
            .take()
            .filter(|_| self.run.repair == Some(RepairCause::Review));
        self.save().await?;

        let checks = verify::checks(tree.root(), &self.engine.config.verify);
        let mut passed = true;
        for command in &checks.setup {
            // Later results would be meaningless without a working setup.
            if !self.check(&tree, command).await? {
                passed = false;
                break;
            }
        }
        if passed {
            for command in &checks.commands {
                passed &= self.check(&tree, command).await?;
            }
        }
        if checks.commands.is_empty() && passed {
            self.warn("No checks are configured or detected, so this change is unverified. Set verify.commands.").await?;
        } else {
            self.run.verified = Some(passed);
        }

        let profile = self.profile()?;
        if !passed {
            if self.run.test_repairs < profile.max_repairs {
                self.run.test_repairs += 1;
                let reason = format!(
                    "checks failed; repair {} of {}",
                    self.run.test_repairs, profile.max_repairs
                );
                self.run.repair = Some(RepairCause::Tests);
                return Ok(self.go(RunState::Repairing, Some(reason)).await?);
            }
            if !self.run.escalated && self.can_escalate(&profile).await? {
                self.run.escalated = true;
                self.run.repair = Some(RepairCause::Tests);
                let reason = Some("checks still fail; escalating once to a stronger agent".into());
                return Ok(self.go(RunState::Repairing, reason).await?);
            }
            return Err(Halt::Attention(format!(
                "checks still fail after {} automatic repair(s); the workspace is preserved",
                self.run.test_repairs
            )));
        }
        let next = if profile.wants_review(&self.assessment()) {
            RunState::Reviewing
        } else {
            RunState::AwaitingFinalApproval
        };
        Ok(self.go(next, None).await?)
    }

    /// Runs one command and records its real outcome.
    async fn check(&mut self, tree: &Repo, command: &[String]) -> Phase<bool> {
        let line = verify::display(command);
        self.event(EventKind::TestStarted {
            command: line.clone(),
        })
        .await?;
        let limit = Duration::from_secs(self.engine.config.limits.test_timeout_secs);
        let started = Instant::now();
        let record = match verify::run(tree.root(), command, limit, &self.cancel).await {
            Ok(done) if done.end == End::Cancelled => return Err(Halt::Cancelled),
            Ok(done) => TestRecord {
                attempt: self.run.test_attempt,
                command: line,
                passed: done.success(),
                exit_code: done.exit_code,
                timed_out: done.end == End::TimedOut,
                duration_ms: millis(done.duration),
                stdout: done.stdout,
                stderr: done.stderr,
            },
            // An agent cannot fix a missing program by editing code.
            Err(e) => {
                return Err(Halt::Attention(format!(
                    "the check `{line}` could not be started: {e}"
                )));
            }
        };
        self.engine.store.save_test(self.run.id, &record).await?;
        self.event(EventKind::TestFinished {
            command: record.command,
            passed: record.passed,
            exit_code: record.exit_code,
            timed_out: record.timed_out,
            duration_ms: millis(started.elapsed()),
        })
        .await?;
        Ok(record.passed)
    }

    async fn review(&mut self) -> Phase {
        let tree = worktree(&self.run)?;
        let files = file_list(&tree, &self.base()).await?;
        let diff = tree.diff(&self.base()).await?;
        let report = self.test_report().await?;
        let prompt = Brief {
            changed_files: &files,
            diff: Some(&diff),
            test_report: Some(&report),
            ..self.brief()
        }
        .reviewer();
        let review = match self.agent(Role::Reviewer, prompt, false).await {
            Ok(done) => Review {
                independent: !self.run.authors.contains(&done.agent),
                reviewer: done.agent,
                ..Review::parse(&done.text)
            },
            Err(Halt::Attention(why)) => {
                Review::inconclusive(format!("No review took place: {why}"))
            }
            Err(other) => return Err(other),
        };
        self.engine.store.save_review(self.run.id, &review).await?;
        self.event(EventKind::Reviewed {
            verdict: review.verdict,
            findings: review.findings.len(),
            independent: review.independent,
        })
        .await?;
        let wants_changes = review.verdict == Verdict::RequestChanges;
        self.run.review = Some(review);
        let limit = self.profile()?.max_review_repairs;
        if wants_changes && self.run.review_repairs < limit {
            self.run.review_repairs += 1;
            self.run.repair = Some(RepairCause::Review);
            let reason = format!(
                "reviewer requested changes; round {} of {limit}",
                self.run.review_repairs
            );
            return Ok(self.go(RunState::Repairing, Some(reason)).await?);
        }
        Ok(self.go(RunState::AwaitingFinalApproval, None).await?)
    }

    async fn answer(&mut self) -> Phase {
        let role = answer_role(&self.run);
        let repo = Repo::at(&self.run.request.repo);
        let mut diff = None;
        if role == Role::Reviewer {
            // "My changes" are the uncommitted ones, or else the last commit.
            let mut changes = repo.uncommitted_diff().await?;
            if changes.trim().is_empty() {
                self.event(EventKind::Note {
                    message: "No uncommitted changes; reviewing the last commit".into(),
                })
                .await?;
                changes = repo.last_commit_diff().await?;
            }
            diff = Some(changes);
        }
        let brief = Brief {
            diff: diff.as_deref(),
            ..self.brief()
        };
        let prompt = match role {
            Role::Reviewer => brief.reviewer(),
            Role::Planner => brief.planner(),
            Role::Explorer => brief.explorer(),
            _ => brief.general(),
        };
        let done = self.agent(role, prompt, false).await?;
        match role {
            Role::Reviewer => {
                let review = Review {
                    reviewer: done.agent,
                    independent: true,
                    ..Review::parse(&done.text)
                };
                self.engine.store.save_review(self.run.id, &review).await?;
                self.run.review = Some(review);
            }
            Role::Planner => self.run.plan = Some(Plan::parse(&done.text)),
            _ => {}
        }
        self.run.answer = Some(done.text);
        Ok(self.go(RunState::Completed, None).await?)
    }

    async fn integrate(&mut self) -> Phase {
        let (Some(info), Some(tree)) = (self.run.workspace.clone(), self.run.verified_tree.clone())
        else {
            return Err(Halt::Attention("there is nothing to integrate".into()));
        };
        let title = title(&self.run.request.task);
        let result = async {
            worktree(&self.run)?.commit_tree(&tree, &title).await?;
            let Some(target) = &info.target_branch else {
                return Err(GitError::Refused(format!(
                    "the run started from a detached HEAD; merge the branch '{}' yourself",
                    info.branch
                ))
                .into());
            };
            let repo = Repo::at(&self.run.request.repo);
            Ok(repo.integrate(&info.branch, target, &title).await?)
        };
        match result.await {
            Ok(commit) => {
                self.run.integrated_commit = Some(commit);
                self.run.error = None;
                Ok(self.go(RunState::Completed, None).await?)
            }
            // The work is still approved in substance; let the user fix the
            // obstacle and approve again.
            Err(EngineError::Git(e)) => {
                self.run.error = Some(e.to_string());
                Ok(self
                    .go(RunState::AwaitingFinalApproval, Some(e.to_string()))
                    .await?)
            }
            Err(e) => Err(e.into()),
        }
    }
}

async fn file_list(tree: &Repo, base: &str) -> Phase<Vec<String>> {
    Ok(tree
        .changed_files(base)
        .await?
        .into_iter()
        .map(|f| format!("{} {}", f.status, f.path))
        .collect())
}

/// First line of the task, short enough for a commit subject.
fn title(task: &str) -> String {
    let line = task.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= 72 {
        return line.to_string();
    }
    format!(
        "{}...",
        line.chars().take(69).collect::<String>().trim_end()
    )
}

pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Renews the lease and listens for cancellation while a run is driven.
async fn keep_alive(
    engine: Engine,
    lease: Lease,
    cancel: CancellationToken,
    lost: Arc<AtomicBool>,
) {
    let mut last_success = Instant::now();
    loop {
        match engine.store.heartbeat(&lease).await {
            Ok(Heartbeat::Alive { cancel_requested }) => {
                last_success = Instant::now();
                if cancel_requested {
                    cancel.cancel();
                }
            }
            Ok(Heartbeat::Lost) => {
                lost.store(true, Ordering::SeqCst);
                cancel.cancel();
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "could not renew the lease");
                if last_success.elapsed() > LEASE_EXPIRY {
                    lost.store(true, Ordering::SeqCst);
                    cancel.cancel();
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
