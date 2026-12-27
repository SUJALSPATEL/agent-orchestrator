//! Moves one run through the workflow.
//!
//! Each phase does its work, stores the results and then changes state in the
//! same write, so that after a crash the interrupted phase simply runs again.

use crate::engine::{
    Engine, EngineError, Execution, agents_workspace, answer_role, open, remove_check_workspace,
};
use crate::step::Prompt;
use router_agents::Probe;
use router_core::{
    Assessment, EventKind, Role, RunRecord, RunState, TaskKind, change,
    classify::{assess, classify},
    config::Profile,
    handoff::{Brief, Plan, Review, Verdict},
    run::{RepairCause, WorkspaceInfo},
    verification::{ConcernKind, Stage, Status},
};
use router_store::{Fate, Heartbeat, LEASE_EXPIRY, Lease, StoreError, Ticket};
use router_workspace::{
    GitError, Repo, Workspace,
    github::{GitHub, NewPullRequest},
    survey::survey,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Every run that is working has a place here.
pub(crate) const RUNS: &str = "runs";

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
    /// Dependencies installed in the checking worktree by this session.
    pub installed: Option<String>,
    /// Limits already warned about in this session.
    pub warned: BTreeSet<String>,
    /// Whether this run has its place among those that may work.
    admitted: bool,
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
            installed: None,
            warned: BTreeSet::new(),
            admitted: false,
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
        if self.run.state.is_terminal()
            && let Some(info) = &self.run.workspace
        {
            remove_check_workspace(info);
        }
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

    /// Phases are boxed: together their futures would overflow small stacks.
    async fn phase(&mut self) -> Phase {
        // Integrating is short, and a person is waiting for it.
        if !self.admitted && self.run.state != RunState::Integrating {
            Box::pin(self.admit()).await?;
        }
        match self.run.state {
            RunState::Created => Ok(self.go(RunState::Discovering, None).await?),
            RunState::Discovering => Box::pin(self.discover()).await,
            RunState::Exploring => Box::pin(self.explore()).await,
            RunState::Planning => Box::pin(self.plan()).await,
            RunState::Implementing => Box::pin(self.implement()).await,
            RunState::Testing => Box::pin(self.test()).await,
            RunState::Repairing => Box::pin(self.repair()).await,
            RunState::Reviewing => Box::pin(self.review()).await,
            RunState::Answering => Box::pin(self.answer()).await,
            RunState::Integrating => Box::pin(self.integrate()).await,
            // Not active, so the loop has already ended.
            _ => Ok(()),
        }
    }

    /// Waits until this run may start working.
    async fn admit(&mut self) -> Phase {
        let limits = &self.engine.config.limits;
        let mut places = Vec::new();
        if let Some(limit) = limits.max_runs_per_repo {
            places.push((format!("repo {}", self.run.request.repo.display()), limit));
        }
        places.push((RUNS.to_string(), limits.max_concurrent_runs));
        // Kept until the run pauses, when its lease is released.
        self.occupy(&places).await?;
        self.admitted = true;
        Ok(())
    }

    /// Takes a place for each resource, waiting for those before to finish.
    pub async fn occupy(&mut self, places: &[(String, u32)]) -> Phase<Vec<Ticket>> {
        let store = &self.engine.store;
        let mut tickets = Vec::new();
        for (resource, limit) in places {
            let ticket = store.queue(&self.lease, resource).await?;
            let mut told = false;
            loop {
                let ahead = store.ahead(&ticket).await?;
                if ahead < *limit {
                    break;
                }
                if !told {
                    told = true;
                    self.event(EventKind::Note {
                        message: format!(
                            "Waiting: at most {limit} may use '{resource}' at once, and {ahead} came first"
                        ),
                    })
                    .await?;
                }
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    () = self.cancel.cancelled() => return Err(Halt::Cancelled),
                }
            }
            tickets.push(ticket);
        }
        Ok(tickets)
    }

    pub async fn vacate(&self, tickets: Vec<Ticket>) -> Result<(), StoreError> {
        for ticket in tickets {
            self.engine.store.leave(&ticket).await?;
        }
        Ok(())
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

    pub fn assessment(&self) -> router_core::Assessment {
        self.run.assessment.clone().unwrap_or_else(|| {
            let request = &self.run.request;
            classify(&request.text(), request.is_answer_only())
        })
    }

    pub fn base(&self) -> String {
        self.run
            .workspace
            .as_ref()
            .map(|w| w.base_commit.clone())
            .unwrap_or_default()
    }

    fn brief(&self) -> Brief<'_> {
        Brief {
            task: &self.run.request.task,
            issue: self.run.request.issue.as_ref(),
            exploration: self.run.exploration.as_deref(),
            plan: self.run.plan.as_ref(),
            files: self
                .run
                .assessment
                .as_ref()
                .map_or(&[][..], |a| a.files.as_slice()),
            ..Default::default()
        }
    }

    /// The latest check results, in the form given to agents.
    async fn test_report(&self) -> Phase<String> {
        let tests = self.engine.store.tests(self.run.id).await?;
        let latest: Vec<_> = tests
            .iter()
            .filter(|t| t.attempt == self.run.test_attempt)
            .filter(|t| match t.stage {
                Stage::Change => true,
                Stage::Original => !t.passed,
                Stage::Combined => !t.passed && self.run.combined.is_some(),
                _ => false,
            })
            .collect();
        if latest.is_empty() {
            return Ok(
                "No checks were run: none are configured or detected for this project.".into(),
            );
        }
        let versions = [
            self.run.verification.as_ref(),
            self.run.combined.as_ref().map(|c| &c.verification),
        ];
        let mut report: Vec<_> = versions
            .into_iter()
            .flatten()
            .map(|v| {
                format!(
                    "Compared with the code before the change - {}",
                    v.describe()
                )
            })
            .collect();
        for t in latest {
            let summary = if t.passed {
                format!("`{}` passed.", t.command)
            } else {
                self.diagnosis(t).await?
            };
            report.push(match t.stage {
                Stage::Original => {
                    format!("With the original tests and test configuration: {summary}")
                }
                Stage::Combined => format!("Merged with newer commits: {summary}"),
                _ => summary,
            });
        }
        Ok(report.join("\n\n"))
    }

    // ---- phases --------------------------------------------------------

    async fn discover(&mut self) -> Phase {
        let repo = Repo::at(&self.run.request.repo);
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
        if let Some(info) = self.run.workspace.clone() {
            // No agent has started yet, so one that is incomplete holds nothing.
            let tree = agents_workspace(&self.run, &info).await?;
            if !tree.is_complete() {
                Box::pin(tree.create(&info.branch, &info.base_commit)).await?;
            }
        }

        if !self.run.request.is_answer_only() {
            // Before any agent, which also means before spending anything on a
            // run whose result could not be checked.
            Box::pin(self.ensure_plan()).await?;
        }
        if self.run.assessment.is_none() {
            let assessment = self.assess(&repo).await?;
            self.event(EventKind::Classified {
                assessment: assessment.clone(),
            })
            .await?;
            self.run.assessment = Some(assessment);
        }
        let (profile, assessment) = (self.profile()?, self.assessment());
        let next = match self.run.request.role {
            Some(role) if !role.writes() => RunState::Answering,
            Some(_) => RunState::Implementing,
            None if self.run.request.plan => RunState::Planning,
            None if profile.wants_exploration(&assessment) => RunState::Exploring,
            None if profile.wants_plan(&assessment) => RunState::Planning,
            None => RunState::Implementing,
        };
        Ok(self.go(next, None).await?)
    }

    async fn assess(&self, repo: &Repo) -> Phase<Assessment> {
        let (request, base) = (&self.run.request, self.base());
        let mut facts = survey(repo, &base, &request.text()).await?;
        if let Some(plan) = &self.run.test_plan
            && !plan.commands.is_empty()
        {
            let tree = repo.tree_of(&base).await?;
            let before = self.stored(Stage::Baseline, &tree).await?;
            facts.checks = Some(before.iter().all(|o| o.passed));
        }
        facts.read_only = request.is_answer_only();
        let mut found = assess(&request.text(), &facts, request.complexity, request.risk);
        let similar = self.engine.store.similar(found.kind, found.complexity);
        found.estimate = similar.await?;
        Ok(found)
    }

    async fn explore(&mut self) -> Phase {
        let prompt = self.brief().explorer();
        match self.agent(Role::Explorer, prompt, false).await {
            Ok(done) => self.run.exploration = Some(done.text),
            // Useful, but the planner can also read the repository itself.
            Err(Halt::Attention(why)) => {
                self.warn(format!("Continuing without exploration: {why}"))
                    .await?;
                self.run.skipped.insert(Role::Explorer, why);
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
        let wants_approval = self.profile()?.wants_plan_approval(&self.assessment());
        match self.agent(Role::Planner, prompt, false).await {
            Ok(done) => {
                self.run.plan = Some(Plan::parse(&done.text));
                self.run.plan_feedback = None;
                self.run.skipped.remove(&Role::Planner);
            }
            // Nobody to ask about a plan that does not exist, and nobody
            // should start on something risky without one.
            Err(Halt::Attention(why)) if wants_approval || feedback.is_some() => {
                return Err(Halt::Attention(format!(
                    "this task needs a plan that you approve, but there is none: {why}\nEnable an agent that can plan, or submit the task with a profile that does not require one"
                )));
            }
            // The implementer can read the repository itself. That there was
            // no plan is recorded, so that nobody assumes otherwise.
            Err(Halt::Attention(why)) => {
                self.warn(format!("Continuing without a plan: {why}"))
                    .await?;
                self.run.skipped.insert(Role::Planner, why);
                return Ok(self.go(RunState::Implementing, None).await?);
            }
            Err(other) => return Err(other),
        }
        let next = if wants_approval {
            RunState::AwaitingPlanApproval
        } else {
            RunState::Implementing
        };
        Ok(self.go(next, None).await?)
    }

    async fn implement(&mut self) -> Phase {
        let tree = open(&self.run).await?;
        let mut prompt = self.brief().implementer();
        if !tree.touched().await?.is_empty() {
            prompt.push_str("\nAn earlier attempt was interrupted. Its unfinished work is in the directory; check it before relying on it.\n");
        }
        let done = self.agent(Role::Implementer, prompt, false).await?;
        self.after_writing(done.handoff).await
    }

    async fn repair(&mut self) -> Phase {
        let cause = self.run.repair.clone().unwrap_or(RepairCause::Tests);
        let tree = open(&self.run).await?;
        let news = if matches!(cause, RepairCause::Human { .. }) {
            Box::pin(self.catch_up(&tree)).await?
        } else {
            None
        };
        tree.snapshot().await?;
        let files = file_list(tree.files(), &self.base()).await?;
        let diff = tree.files().diff(&self.base()).await?;
        let report = self.test_report().await?;
        let review = self
            .run
            .review
            .clone()
            .filter(|_| cause != RepairCause::Tests);
        let brief = Brief {
            // Was for finding the place, which the diff now shows.
            exploration: None,
            files: &[],
            changed_files: &files,
            diff: Some(&diff),
            test_report: Some(&report),
            review: review.as_ref(),
            repair: Some(&cause),
            ..self.brief()
        };
        let news = news.map_or(String::new(), |news| format!("\n{news}\n"));
        let prompt = Prompt {
            full: brief.debugger() + &news,
            continued: Some(brief.continued() + &news),
        };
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
        let tree = open(&self.run).await?;
        let snapshot = tree.snapshot().await?;
        let unchanged = tree.files().changed_files(&self.base()).await?.is_empty();
        if unchanged && snapshot.left_out.is_empty() {
            return Err(Halt::Attention(
                "the agent finished without changing any files".into(),
            ));
        }
        self.run.test_attempt += 1;
        // Those of the last attempt would only mislead.
        tree.forget_logs()?;
        self.run.verified = None;
        self.run.verification = None;
        self.run.combined = None;
        self.run.verified_tree = Some(snapshot.tree.clone());
        self.run.review = self
            .run
            .review
            .take()
            .filter(|_| self.run.repair == Some(RepairCause::Review));
        self.save().await?;

        let (verification, outcomes) = Box::pin(self.verify_change(&snapshot)).await?;
        let broken = outcomes.iter().any(|o| !o.passed);
        let status = verification.status;
        self.run.verified = match status.verdict() {
            _ if status == Status::Unverified => None,
            Some(true) => Some(true),
            None if !broken => None,
            _ => Some(false),
        };
        if status == Status::Unverified {
            self.warn("No checks are configured or detected, so this change is unverified. Set verify.commands.").await?;
        }
        // Failures that nothing is known about are nobody's fault.
        let worked = match status {
            Status::Passed | Status::Fixed => Some(true),
            Status::Failed | Status::Regression | Status::Compromised => Some(false),
            _ => None,
        };
        if let Some(step) = self.engine.store.last_writing_step(self.run.id).await? {
            if let Some(good) = worked {
                let reason = format!("checks: {}", status.as_str().replace('_', " "));
                self.engine.store.grade_step(step.id, good, &reason).await?;
            }
            let fate = Fate {
                checks: Some(status.as_str().into()),
                ..Default::default()
            };
            self.engine.store.save_fate(step.id, &fate).await?;
        }
        let marked = verification
            .concerns
            .iter()
            .any(|c| c.kind == ConcernKind::ConflictMarkers);
        let nothing_fixed = verification.fixed.is_empty();
        let same_messages = !verification.remaining_failures.is_empty();
        self.run.verification = Some(verification);

        let profile = self.profile()?;
        let failed = marked || matches!(status, Status::Failed | Status::Regression);
        let bugfix = self.assessment().kind == TaskKind::Bugfix;
        // One attempt to do better; whether the result is acceptable is then
        // for the reviewer and the person to say.
        let doubtful = status == Status::Compromised
            || (status == Status::PreExistingFailures && nothing_fixed && bugfix)
            // A check that failed before and still fails without naming tests
            // may well be what the task is about.
            || (status == Status::Inconclusive && broken && (bugfix || !same_messages));
        if failed || (doubtful && self.run.test_repairs == 0) {
            if self.run.test_repairs < profile.max_repairs {
                self.run.test_repairs += 1;
                let what = match status {
                    Status::Compromised => "the change altered how it is checked",
                    Status::PreExistingFailures => "the failing tests still fail",
                    _ => "checks failed",
                };
                let reason = format!(
                    "{what}; repair {} of {}",
                    self.run.test_repairs, profile.max_repairs
                );
                self.run.repair = Some(RepairCause::Tests);
                return Ok(self.go(RunState::Repairing, Some(reason)).await?);
            }
            if failed && !self.run.escalated && self.can_escalate(&profile).await? {
                self.run.escalated = true;
                self.run.repair = Some(RepairCause::Tests);
                let reason = Some("checks still fail; escalating once to a stronger agent".into());
                return Ok(self.go(RunState::Repairing, reason).await?);
            }
            if failed {
                return Err(Halt::Attention(format!(
                    "checks still fail after {} automatic repair(s); the workspace is preserved",
                    self.run.test_repairs
                )));
            }
        }
        let diff = tree.files().diff(&self.base()).await?;
        let change = change::assess(&change::Facts {
            diff: &diff,
            verification: self.run.verification.as_ref(),
            expected: self.assessment().risk,
            repairs: self.run.test_repairs,
            escalated: self.run.escalated,
        });
        let wants_review = self.run.request.review || profile.wants_review(&change);
        let why = change.signals.join("; ");
        let level = change.level;
        self.run.change_risk = Some(change);
        let (next, reason) = if wants_review {
            let why = if why.is_empty() { "always".into() } else { why };
            (RunState::Reviewing, format!("{level} risk; {why}"))
        } else {
            let why = if why.is_empty() {
                String::new()
            } else {
                format!(" ({why})")
            };
            let text = format!("{level} risk, so no review by another agent{why}");
            (RunState::AwaitingFinalApproval, text)
        };
        Ok(self.go(next, Some(reason)).await?)
    }

    async fn review(&mut self) -> Phase {
        let tree = open(&self.run).await?;
        let tree = tree.files();
        let files = file_list(tree, &self.base()).await?;
        let diff = tree.diff(&self.base()).await?;
        let report = self.test_report().await?;
        let prompt = Brief {
            // The notes would lead the reviewer to the author's assumptions.
            exploration: None,
            files: &[],
            changed_files: &files,
            diff: Some(&diff),
            test_report: Some(&report),
            ..self.brief()
        }
        .reviewer();
        let review = match self.agent(Role::Reviewer, prompt, false).await {
            Ok(done) => {
                let review = Review {
                    independent: !self.run.authors.contains(&done.agent),
                    reviewer: done.agent,
                    ..Review::parse(&done.text)
                };
                let usable = review.verdict != Verdict::Inconclusive;
                let reason = if usable {
                    "a usable review"
                } else {
                    "no usable review"
                };
                self.engine
                    .store
                    .grade_step(done.step, usable, reason)
                    .await?;
                review
            }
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
        if let Some(step) = self.engine.store.last_writing_step(self.run.id).await? {
            let fate = Fate {
                review: Some(review.verdict.as_str().into()),
                findings: u32::try_from(review.findings.len()).ok(),
                ..Default::default()
            };
            self.engine.store.save_fate(step.id, &fate).await?;
        }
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
        let outcome = if self.run.as_pull_request {
            Box::pin(self.open_pull_request()).await
        } else {
            Box::pin(self.try_integrate()).await
        };
        match outcome {
            Ok(None) if self.run.pull_request.is_some() => {
                self.run.error = None;
                Ok(self.go(RunState::Completed, None).await?)
            }
            Ok(Some(commit)) => {
                self.run.integrated_commit = Some(commit);
                if let Some(step) = self.engine.store.last_writing_step(self.run.id).await? {
                    let fate = Fate {
                        integrated: Some(true),
                        ..Default::default()
                    };
                    self.engine.store.save_fate(step.id, &fate).await?;
                }
                self.run.error = None;
                Ok(self.go(RunState::Completed, None).await?)
            }
            Ok(None) => Ok(()),
            // The work is still approved in substance; let the user fix the
            // obstacle and approve again.
            Err(Halt::Error(EngineError::Git(e))) => {
                self.run.error = Some(e.to_string());
                Ok(self
                    .go(RunState::AwaitingFinalApproval, Some(e.to_string()))
                    .await?)
            }
            Err(e) => Err(e),
        }
    }

    /// Publishes the approved content and asks for it to be merged.
    async fn open_pull_request(&mut self) -> Phase<Option<String>> {
        let (Some(info), Some(tree)) = (self.run.workspace.clone(), self.run.verified_tree.clone())
        else {
            return Err(Halt::Attention("there is nothing to publish".into()));
        };
        let Some(target) = &info.target_branch else {
            return Err(GitError::Refused("the run started from a detached HEAD".into()).into());
        };
        let title = self.run.request.title();
        let repo = Repo::at(&self.run.request.repo);
        let commit = repo
            .commit_on_branch(&info.branch, &info.base_commit, &tree, &title)
            .await?;
        let (remote, base) = repo.upstream(target).await?;
        let known = format!("refs/remotes/{remote}/{base}");
        if repo.resolves(&known).await? && !repo.contains(&known, &info.base_commit).await? {
            return Err(GitError::Refused(format!(
                "'{target}' has commits that are not on {remote} as far as is known here, and the pull request would contain them; push or fetch them first"
            ))
            .into());
        }
        // Asked first: a branch that is published without a pull request
        // would be a surprise.
        let github = GitHub {
            program: self.engine.config.runtime.gh.clone(),
        };
        let open = github.find_pull_request(repo.root(), &info.branch).await?;
        repo.publish(&remote, &commit, &info.branch).await?;
        let redactor = self.engine.store.redactor();
        let body = redactor.redact(&pull_request_body(&self.run));
        let new = NewPullRequest {
            branch: &info.branch,
            base: &base,
            title: &redactor.redact(&title),
            body: &body,
            // Something is left to be settled before anybody merges this.
            draft: self.run.open_concerns().is_some(),
        };
        let url = match open {
            Some(url) => url,
            None => github.open_pull_request(repo.root(), &new).await?,
        };
        let message = format!("Opened {url}");
        self.event(EventKind::Note { message }).await?;
        self.run.pull_request = Some(url);
        Ok(None)
    }

    /// Integrates the approved content and returns the commit, or `None` after
    /// sending the run back for a new decision.
    async fn try_integrate(&mut self) -> Phase<Option<String>> {
        let refuse = |why: String| Err(GitError::Refused(why).into());
        let (Some(info), Some(tree)) = (self.run.workspace.clone(), self.run.verified_tree.clone())
        else {
            return Err(Halt::Attention("there is nothing to integrate".into()));
        };
        let title = self.run.request.title();
        let repo = Repo::at(&self.run.request.repo);
        let source = repo
            .commit_on_branch(&info.branch, &info.base_commit, &tree, &title)
            .await?;
        let Some(target) = &info.target_branch else {
            return refuse(format!(
                "the run started from a detached HEAD; merge the branch '{}' yourself",
                info.branch
            ));
        };
        repo.ready_for(target, &source).await?;
        let head = repo.head().await?;
        if repo.contains(&head, &source).await? {
            // An earlier attempt got this far before it was interrupted.
            return Ok(Some(source));
        }
        if head == info.base_commit {
            repo.fast_forward(target, &head, &source).await?;
            return Ok(Some(source));
        }
        if !repo.contains(&head, &info.base_commit).await? {
            return refuse(format!(
                "'{target}' no longer contains the commit this run started from; merge the branch '{}' yourself",
                info.branch
            ));
        }

        // The approval was for another state of the target branch.
        if let Some(combined) = self.run.combined_with(&head)
            && !matches!(
                combined.verification.status,
                Status::Failed | Status::Regression
            )
            && repo.tree_of(&combined.commit).await.is_ok()
        {
            let commit = combined.commit.clone();
            repo.fast_forward(target, &head, &commit).await?;
            return Ok(Some(commit));
        }
        let (_, conflicts) = repo.merge(&head, &source).await?;
        if !conflicts.is_empty() {
            return refuse(format!(
                "'{target}' has newer commits that conflict in {}; request changes to have an agent resolve this",
                conflicts.join(", ")
            ));
        }
        self.event(EventKind::Note {
            message: format!(
                "'{target}' has newer commits; checking the change together with them"
            ),
        })
        .await?;
        let combined = Box::pin(self.combine(&head, &source, &title)).await?;
        let result = &combined.verification;
        let reason = if matches!(result.status, Status::Failed | Status::Regression) {
            let why = format!(
                "'{target}' has newer commits, and together with them the checks fail; request changes to have this fixed\n{}",
                result.describe()
            );
            self.run.error = Some(why.clone());
            why
        } else {
            self.run.error = None;
            format!(
                "'{target}' has newer commits. The combined result was checked ({}); approve it to integrate",
                result.status.as_str().replace('_', " ")
            )
        };
        self.run.combined = Some(combined);
        self.go(RunState::AwaitingFinalApproval, Some(reason))
            .await?;
        Ok(None)
    }

    /// Brings newer commits of the target branch into the worktree, so that
    /// requested changes are made to the code they will be merged into.
    /// Returns what the agent has to know about it.
    async fn catch_up(&mut self, tree: &Workspace) -> Phase<Option<String>> {
        let Some(info) = self.run.workspace.clone() else {
            return Ok(None);
        };
        let Some(target) = &info.target_branch else {
            return Ok(None);
        };
        let repo = Repo::at(&self.run.request.repo);
        let Some(head) = repo.branch_head(target).await? else {
            return Ok(None);
        };
        if repo.contains(&info.base_commit, &head).await?
            || !repo.contains(&head, &info.base_commit).await?
        {
            return Ok(None);
        }
        let own = tree.snapshot().await?.tree;
        let title = self.run.request.title();
        let own = repo.commit(&own, &[&info.base_commit], &title).await?;
        let (merged, conflicts) = repo.merge(&head, &own).await?;
        // The files first: merging twice does no harm, but files without the
        // newer commits would look as if those had been undone.
        tree.replace(&merged).await?;
        tree.reset_metadata(&info.branch, &head).await?;
        if let Some(workspace) = &mut self.run.workspace {
            workspace.base_commit = head;
        }
        self.run.combined = None;
        self.run.error = None;
        self.save().await?;
        let mut message = format!("Newer commits of '{target}' were merged into the directory.");
        if !conflicts.is_empty() {
            message.push_str(&format!(
                " Resolve the conflict markers in: {}.",
                conflicts.join(", ")
            ));
        }
        self.event(EventKind::Note {
            message: message.clone(),
        })
        .await?;
        // What worked before has to be established anew.
        Box::pin(self.ensure_plan()).await?;
        Ok(Some(message))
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

/// For whoever reviews the pull request. Contains what this program knows and
/// nothing that an agent wrote.
fn pull_request_body(run: &RunRecord) -> String {
    let mut out = match &run.request.issue {
        Some(issue) => format!("Closes #{}.\n", issue.number),
        None => format!("{}\n", run.request.task.trim()),
    };
    out.push_str("\n## Checks\n\n");
    match &run.verification {
        Some(v) => {
            let base = run.workspace.as_ref().map_or("", |w| &w.base_commit);
            let at = &base[..base.len().min(12)];
            out.push_str(&format!("{}\n\nCompared with {at}.\n", v.describe()));
        }
        None => out.push_str("None were run.\n"),
    }
    if let Some(combined) = &run.combined {
        let at = &combined.target_commit[..combined.target_commit.len().min(12)];
        out.push_str(&format!(
            "\nTogether with {at}: {}\n",
            combined.verification.describe()
        ));
    }
    if let Some(change) = &run.change_risk {
        let why = change.signals.join("; ");
        out.push_str(&format!("\nRisk of the change: {}. {why}\n", change.level));
    }
    if let Some(review) = &run.review {
        let whose = if review.independent {
            "a different agent than the author"
        } else {
            "the author itself, so not independent"
        };
        let verdict = review.verdict.as_str().replace('_', " ");
        let findings = review.findings.len();
        out.push_str(&format!(
            "\n## Automated review\n\n{verdict}, {findings} finding(s), by {whose}.\n"
        ));
    }
    for role in run.skipped.keys() {
        out.push_str(&format!("\nNo {role} took part.\n"));
    }
    out.push_str("\nWritten by coding agents and approved for publication by a person.\n");
    out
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
