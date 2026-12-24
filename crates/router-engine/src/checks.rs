//! Runs the project's checks and establishes what they prove.
//!
//! All of them run in a worktree of their own, next to the one that agents
//! work in. Agents cannot prepare it, and whatever the checks write there
//! does not end up in the change.

use crate::{
    driver::{Driver, Halt, Phase, millis},
    engine::{check_worktree, worktree},
};
use router_core::{
    EventKind,
    run::Combined,
    verification::{
        Concern, ConcernKind, Evidence, Outcome, Stage, Status, TestPlan, Verification, compare,
        judge,
    },
};
use router_core::{handoff::clip_start, testing::TestOutput};
use router_store::TestRecord;
use router_workspace::{
    Repo, integrity,
    process::End,
    verify::{self, CommandLine},
};
use std::time::Duration;

/// Bytes of each output stream to store.
const STORED_OUTPUT: usize = 64 * 1024;

/// The results of running all checks on one tree.
pub(crate) struct Staged {
    outcomes: Vec<Outcome>,
    /// The only outcome is that of an installation command that failed.
    setup_failed: bool,
}

fn find<'a>(list: &'a [Outcome], command: &str) -> Option<&'a Outcome> {
    list.iter().find(|o| o.command == command)
}

impl Driver<'_> {
    async fn checkout(&self) -> Phase<Repo> {
        let Some(info) = &self.run.workspace else {
            return Err(Halt::Attention("the run has no worktree yet".into()));
        };
        let path = check_worktree(&info.worktree);
        let (repo, tree) = (Repo::at(&self.run.request.repo), Repo::at(&path));
        if path.exists() {
            if tree.head().await.is_ok() {
                return Ok(tree);
            }
            repo.remove_checkout(&path).await?;
        }
        Ok(repo.add_checkout(&path, &info.base_commit).await?)
    }

    /// Settings that decide which checks are run.
    fn check_settings(&self) -> String {
        serde_json::to_string(&self.engine.config.verify).unwrap_or_default()
    }

    /// Reads from `commit` how the project is tested.
    async fn plan_from(&self, check: &Repo, commit: &str) -> Phase<TestPlan> {
        check.show_tree(commit).await?;
        let config = &self.engine.config.verify;
        let found = verify::checks(check.root(), config);
        let mut plan = TestPlan {
            commit: commit.into(),
            runners: verify::versions(check.root(), &found.commands).await,
            setup: found.setup,
            commands: found.commands,
            configured: !config.commands.is_empty(),
            settings: self.check_settings(),
            ..Default::default()
        };
        let files = integrity::definition(check, &plan, commit).await?;
        plan.definition = files.into_iter().map(|(path, e)| (path, e.id)).collect();
        Ok(plan)
    }

    /// Fixes the checks and records how they end before any change is made.
    pub async fn ensure_plan(&mut self) -> Phase {
        let (base, settings) = (self.base(), self.check_settings());
        if self
            .run
            .test_plan
            .as_ref()
            .is_some_and(|p| p.commit == base && p.settings == settings)
        {
            return Ok(());
        }
        let check = self.checkout().await?;
        let plan = self.plan_from(&check, &base).await?;
        if plan.commands.is_empty() {
            self.run.test_plan = Some(plan);
            return Ok(self.save().await?);
        }
        if self.engine.config.verify.baseline {
            let tree = check.tree_of(&base).await?;
            self.event(EventKind::Note {
                message: "Running the checks before any change is made".into(),
            })
            .await?;
            let done = self
                .stage(&check, &tree, Stage::Baseline, &plan.commands)
                .await?;
            if done.setup_failed {
                self.warn("The project's setup command fails even without a change, so there is nothing to compare results with")
                    .await?;
            } else {
                let failing = done.outcomes.iter().filter(|o| !o.passed);
                let failing: Vec<_> = failing.map(|o| format!("`{}`", o.command)).collect();
                if !failing.is_empty() {
                    self.warn(format!(
                        "{} already fail(s) before any change",
                        failing.join(", ")
                    ))
                    .await?;
                }
                self.prepare_for_agents(&check, &plan.setup).await?;
            }
        }
        self.run.test_plan = Some(plan);
        Ok(self.save().await?)
    }

    /// Installs dependencies where agents work, so that they can run the
    /// checks themselves. Skipped if the result would become part of the change.
    async fn prepare_for_agents(&mut self, check: &Repo, setup: &[CommandLine]) -> Phase {
        if setup.is_empty() || !check.dirty_files().await?.is_empty() {
            return Ok(());
        }
        let tree = worktree(&self.run)?;
        let limit = Duration::from_secs(self.engine.config.limits.test_timeout_secs);
        for command in setup {
            match Box::pin(verify::run(tree.root(), command, limit, &self.cancel)).await {
                Ok(done) if done.end == End::Cancelled => return Err(Halt::Cancelled),
                Ok(done) if done.success() => {}
                _ => {
                    let line = verify::display(command);
                    return Ok(self
                        .warn(format!("`{line}` failed in the agents' worktree"))
                        .await?);
                }
            }
        }
        Ok(())
    }

    /// Runs the checks on exactly the content of `tree`.
    async fn stage(
        &mut self,
        check: &Repo,
        tree: &str,
        stage: Stage,
        commands: &[CommandLine],
    ) -> Phase<Staged> {
        check.show_tree(tree).await?;
        let config = &self.engine.config.verify;
        // Installation follows the content: a change may add a dependency.
        let setup = verify::checks(check.root(), config).setup;
        if !setup.is_empty() {
            let needs = if config.setup.is_empty() {
                integrity::dependencies(check, tree).await?
            } else {
                tree.to_string()
            };
            if self.installed.as_ref() != Some(&needs) {
                self.installed = None;
                for command in &setup {
                    let outcome = self.check(check, tree, stage, command).await?;
                    // Later results would be meaningless without a working setup.
                    if !outcome.passed {
                        return Ok(Staged {
                            outcomes: vec![outcome],
                            setup_failed: true,
                        });
                    }
                }
                self.installed = Some(needs);
            }
        }
        let limit = self.engine.config.limits.max_concurrent_checks;
        let tickets = self.occupy(&[("checks".into(), limit)]).await?;
        let mut outcomes = Vec::new();
        for command in commands {
            outcomes.push(self.check(check, tree, stage, command).await?);
        }
        self.vacate(tickets).await?;
        Ok(Staged {
            outcomes,
            setup_failed: false,
        })
    }

    /// Runs one command and records its real outcome.
    async fn check(
        &mut self,
        check: &Repo,
        tree: &str,
        stage: Stage,
        command: &[String],
    ) -> Phase<Outcome> {
        let line = verify::display(command);
        self.event(EventKind::TestStarted {
            stage,
            command: line.clone(),
        })
        .await?;
        let limit = Duration::from_secs(self.engine.config.limits.test_timeout_secs);
        let done = match Box::pin(verify::run(check.root(), command, limit, &self.cancel)).await {
            Ok(done) if done.end == End::Cancelled => return Err(Halt::Cancelled),
            Ok(done) => done,
            // An agent cannot fix a missing program by editing code.
            Err(e) => {
                return Err(Halt::Attention(format!(
                    "the check `{line}` could not be started: {e}. Install what it needs or correct verify.commands, then resume"
                )));
            }
        };
        let passed = done.success();
        let record = TestRecord {
            attempt: if stage == Stage::Baseline {
                0
            } else {
                self.run.test_attempt
            },
            stage,
            tree: tree.into(),
            command: line,
            passed,
            exit_code: done.exit_code,
            timed_out: done.end == End::TimedOut,
            duration_ms: millis(done.duration),
            tests: TestOutput::parse(&done.stdout, &done.stderr),
            signature: if passed {
                String::new()
            } else {
                verify::signature(check.root(), &done.stdout, &done.stderr)
            },
            stdout: clip_start(&done.stdout, STORED_OUTPUT),
            stderr: clip_start(&done.stderr, STORED_OUTPUT),
        };
        self.engine.store.save_test(self.run.id, &record).await?;
        self.event(EventKind::TestFinished {
            stage,
            command: record.command.clone(),
            passed: record.passed,
            exit_code: record.exit_code,
            timed_out: record.timed_out,
            duration_ms: record.duration_ms,
        })
        .await?;
        Ok(record.outcome())
    }

    /// Stored outcomes of a stage for one tree, the latest of each command.
    pub async fn stored(&self, stage: Stage, tree: &str) -> Phase<Vec<Outcome>> {
        let mut latest: Vec<Outcome> = Vec::new();
        for test in self.engine.store.tests(self.run.id).await? {
            if test.stage == stage && test.tree == tree {
                latest.retain(|o| o.command != test.command);
                latest.push(test.outcome());
            }
        }
        Ok(latest)
    }

    /// Runs commands a second time if they fail where they worked before.
    async fn again(
        &mut self,
        check: &Repo,
        tree: &str,
        before: Option<&[Outcome]>,
        after: &[Outcome],
        commands: &[CommandLine],
    ) -> Phase<Vec<Outcome>> {
        let mut again = Vec::new();
        for command in commands {
            let line = verify::display(command);
            let old = before.and_then(|b| find(b, &line));
            let regressed = find(after, &line)
                .is_some_and(|new| !new.timed_out && !compare(old, new).regressions.is_empty());
            if regressed {
                again.push(self.check(check, tree, Stage::Rerun, command).await?);
            }
        }
        Ok(again)
    }

    /// Checks the change in `snapshot` and compares with the state before it.
    pub async fn verify_change(&mut self, snapshot: &str) -> Phase<(Verification, Vec<Outcome>)> {
        Box::pin(self.ensure_plan()).await?;
        let plan = self.run.test_plan.clone().unwrap_or_default();
        let check = self.checkout().await?;
        let base = check.tree_of(&self.base()).await?;
        let found = integrity::inspect(&check, &plan, &base, snapshot).await?;
        let (mut concerns, mut original) = (found.concerns, found.original);
        let mut commands = plan.commands.clone();
        if commands.is_empty() {
            // A project without checks may gain some; there is nothing that
            // they could have replaced.
            check.show_tree(snapshot).await?;
            commands = verify::checks(check.root(), &self.engine.config.verify).commands;
            concerns.retain(|c| c.kind == ConcernKind::ConflictMarkers);
            original = None;
            if !commands.is_empty() {
                concerns.push(no_baseline(
                    "the project had no checks before; those used here come with the change",
                ));
            }
        }

        let first = self
            .stage(&check, snapshot, Stage::Change, &commands)
            .await?;
        let stored = self.stored(Stage::Baseline, &base).await?;
        if first.setup_failed
            && let Some(setup) = first.outcomes.first()
            && find(&stored, &setup.command).is_some_and(|o| !o.passed)
        {
            return Err(Halt::Attention(format!(
                "`{}` fails with and without the change, so the checks cannot run",
                setup.command
            )));
        }
        let ran = |o: &Outcome| {
            plan.commands
                .iter()
                .any(|c| verify::display(c) == o.command)
        };
        let baseline = stored.iter().any(ran).then_some(stored);
        if baseline.is_none() && !plan.commands.is_empty() {
            concerns.push(no_baseline(
                "there are no results from before the change to compare with",
            ));
        }
        let before = baseline.as_deref();
        let reruns = self
            .again(&check, snapshot, before, &first.outcomes, &commands)
            .await?;
        // If the change fails anyway, its edits to the tests did not help it.
        let fails = first.outcomes.iter().any(|o| {
            let old = before.and_then(|b| find(b, &o.command));
            let new = compare(old, o).new_failures;
            !new.is_empty() && find(&reruns, &o.command).is_none_or(|second| !second.passed)
        });
        let originals = match original {
            Some(tree) if !fails => {
                self.event(EventKind::Note {
                    message: "Tests or their configuration were edited; checking the change against the original ones too".into(),
                })
                .await?;
                Some(
                    self.stage(&check, &tree, Stage::Original, &commands)
                        .await?
                        .outcomes,
                )
            }
            _ => None,
        };
        let verification = judge(Evidence {
            baseline: before,
            change: &first.outcomes,
            reruns: &reruns,
            original: originals.as_deref(),
            concerns,
        });
        self.announce(&verification).await?;
        Ok((verification, first.outcomes))
    }

    async fn announce(&self, v: &Verification) -> Phase {
        Ok(self
            .event(EventKind::Verified {
                status: v.status,
                summary: v.summary.clone(),
                concerns: v.concerns.iter().map(ToString::to_string).collect(),
            })
            .await?)
    }

    /// Merges `source` onto `target` away from any branch and checks the
    /// result. The caller has made sure that they do not conflict.
    pub async fn combine(&mut self, target: &str, source: &str, title: &str) -> Phase<Combined> {
        let source_tree = self.run.verified_tree.clone().unwrap_or_default();
        let check = self.checkout().await?;
        // The newer commits are the user's own and may change the checks.
        let plan = self.plan_from(&check, target).await?;
        let commit = check.merge_here(target, source, title).await?;
        let tree = check.tree_of(&commit).await?;
        let mut commands = plan.commands;
        if commands.is_empty() {
            commands = verify::checks(check.root(), &self.engine.config.verify).commands;
        }
        let merged = self
            .stage(&check, &tree, Stage::Combined, &commands)
            .await?
            .outcomes;
        // Usually nothing is worse than in the change alone. Only otherwise
        // is it worth finding out what the target branch does by itself.
        let alone = self.stored(Stage::Change, &source_tree).await?;
        let quick = judge(Evidence {
            baseline: Some(&alone),
            change: &merged,
            ..Default::default()
        });
        let verification =
            if quick.status.verdict() == Some(true) || quick.status == Status::Unverified {
                quick
            } else {
                let target_tree = check.tree_of(target).await?;
                let by_itself = self
                    .stage(&check, &target_tree, Stage::Target, &commands)
                    .await?;
                let before = (!by_itself.setup_failed).then_some(by_itself.outcomes);
                check.show_tree(&tree).await?;
                let reruns = self
                    .again(&check, &tree, before.as_deref(), &merged, &commands)
                    .await?;
                judge(Evidence {
                    baseline: before.as_deref(),
                    change: &merged,
                    reruns: &reruns,
                    ..Default::default()
                })
            };
        self.announce(&verification).await?;
        Ok(Combined {
            source_tree,
            target_commit: target.into(),
            commit,
            verification,
        })
    }
}

fn no_baseline(message: &str) -> Concern {
    Concern {
        kind: ConcernKind::NoBaseline,
        path: None,
        message: message.into(),
        blocking: false,
    }
}
