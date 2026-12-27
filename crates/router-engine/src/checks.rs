//! Runs the project's checks and establishes what they prove.
//!
//! All of them run in a directory of their own, next to the one that agents
//! work in. Agents cannot prepare it, and whatever the checks write there
//! does not end up in the change.

use crate::{
    driver::{Driver, Halt, Phase, millis},
    engine::{check_workspace, open},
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
    Repo, Snapshot, Workspace, integrity,
    process::End,
    verify::{self, CommandLine},
};
use std::time::Duration;

/// Bytes of each output stream to store.
const STORED_OUTPUT: usize = 64 * 1024;

/// How old results from before a change may be to be used for another run.
const REUSE_FOR: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// The results of running all checks on one tree.
pub(crate) struct Staged {
    outcomes: Vec<Outcome>,
    /// The only outcome is that of an installation command that failed.
    setup_failed: bool,
}

/// Name of the file with the complete output of a check.
fn log_name(test: &TestRecord, stream: &str) -> String {
    let which = crate::app::sha256(test.command.as_bytes());
    let stage = test.stage.as_str();
    format!("{}-{stage}-{}-{stream}.log", test.attempt, &which[..6])
}

fn find<'a>(list: &'a [Outcome], command: &str) -> Option<&'a Outcome> {
    list.iter().find(|o| o.command == command)
}

impl Driver<'_> {
    async fn checkout(&self) -> Phase<Workspace> {
        let Some(info) = &self.run.workspace else {
            return Err(Halt::Attention("the run has no worktree yet".into()));
        };
        let check = check_workspace(&self.run, info).await?;
        if !check.is_complete() {
            Box::pin(check.create(&info.branch, &info.base_commit)).await?;
        }
        Ok(check)
    }

    fn repo(&self) -> Repo {
        Repo::at(&self.run.request.repo)
    }

    /// Settings that decide which checks are run.
    fn check_settings(&self) -> String {
        serde_json::to_string(&self.engine.config.verify).unwrap_or_default()
    }

    /// Reads from `commit` how the project is tested.
    async fn plan_from(&self, check: &Workspace, commit: &str) -> Phase<TestPlan> {
        check.show(&self.repo().tree_of(commit).await?).await?;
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
        let files = integrity::definition(&self.repo(), &plan, commit).await?;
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
            let tree = self.repo().tree_of(&base).await?;
            let key = Box::pin(self.baseline_key(&check, &plan, &tree)).await?;
            let reused = match &key {
                Some(key) => self.reuse_baseline(key, &plan, &tree).await?,
                None => false,
            };
            let commands: &[CommandLine] = if reused { &[] } else { &plan.commands };
            if !reused {
                self.event(EventKind::Note {
                    message: "Running the checks before any change is made".into(),
                })
                .await?;
            }
            // Dependencies are installed in any case, for the agents as well.
            let done = Box::pin(self.stage(&check, &tree, Stage::Baseline, commands)).await?;
            let failing = done.outcomes.iter().filter(|o| !o.passed);
            let failing: Vec<_> = failing.map(|o| format!("`{}`", o.command)).collect();
            let failing = failing.join(", ");
            if done.setup_failed {
                // Whatever an agent did now could not be checked afterwards.
                return Err(Halt::Attention(format!(
                    "{failing} prepares the checks, and fails even without a change. Correct it or verify.setup, then resume; or set verify.baseline = false to start regardless"
                )));
            }
            if !failing.is_empty() {
                self.warn(format!("{failing} already fail(s) before any change"))
                    .await?;
            }
            check.remember_installed().await?;
            self.prepare_for_agents(&check, &plan.setup).await?;
            // Others would take over a failure that may have a passing cause,
            // such as a database that is not running.
            if let (Some(key), false, true) = (&key, reused, failing.is_empty()) {
                let store = &self.engine.store;
                store.share_baseline(key, self.run.id, &tree).await?;
            }
            self.run.reused_baseline = key.filter(|_| reused);
        }
        self.run.test_plan = Some(plan);
        Ok(self.save().await?)
    }

    /// Identifies everything that is known to influence the checks of a tree.
    /// `None` if that is not enough to rely on earlier results.
    async fn baseline_key(
        &self,
        check: &Workspace,
        plan: &TestPlan,
        tree: &str,
    ) -> Phase<Option<String>> {
        if !self.engine.config.verify.reuse_baseline
            || (!plan.setup.is_empty() && !integrity::is_locked(&self.repo(), tree).await?)
        {
            return Ok(None);
        }
        let checks = verify::Checks {
            setup: plan.setup.clone(),
            commands: plan.commands.clone(),
        };
        let Some(surroundings) = verify::surroundings(check.root(), &checks).await else {
            return Ok(None);
        };
        let parts = serde_json::json!([
            env!("CARGO_PKG_VERSION"),
            router_core::testing::READING,
            self.run.request.repo,
            tree,
            plan.setup,
            plan.commands,
            plan.settings,
            surroundings,
        ]);
        Ok(Some(crate::app::sha256(parts.to_string().as_bytes())))
    }

    /// Takes over the results of an earlier run, if they are complete.
    async fn reuse_baseline(&mut self, key: &str, plan: &TestPlan, tree: &str) -> Phase<bool> {
        let store = &self.engine.store;
        let Some((at, mut tests)) = store.shared_baseline(key, REUSE_FOR).await? else {
            return Ok(false);
        };
        let lines: Vec<_> = plan.commands.iter().map(|c| verify::display(c)).collect();
        tests.retain(|t| lines.contains(&t.command));
        let complete = lines
            .iter()
            .all(|line| tests.iter().any(|t| t.command == *line));
        if !complete || tests.iter().any(|t| !t.passed || t.tree != tree) {
            return Ok(false);
        }
        for test in &tests {
            store.save_test(self.run.id, test).await?;
        }
        let minutes = (chrono::Utc::now() - at).num_minutes();
        self.event(EventKind::Note {
            message: format!(
                "The checks passed on this code {minutes} minute(s) ago with the same commands, programs and environment; using that result"
            ),
        })
        .await?;
        Ok(true)
    }

    /// Repeats checks whose results were taken over, before anything is
    /// blamed on the change because of them.
    async fn confirm_baseline(
        &mut self,
        check: &Workspace,
        plan: &TestPlan,
        base: &str,
    ) -> Phase<bool> {
        let Some(key) = self.run.reused_baseline.take() else {
            return Ok(false);
        };
        self.event(EventKind::Note {
            message: "Something fails with the change; repeating the checks without it, whose result was from an earlier run".into(),
        })
        .await?;
        let done = Box::pin(self.stage(check, base, Stage::Baseline, &plan.commands)).await?;
        if done.outcomes.iter().any(|o| !o.passed) {
            self.engine.store.forget_baseline(&key).await?;
        }
        self.save().await?;
        Ok(true)
    }

    /// Installs dependencies where agents work, so that they can run the
    /// checks themselves. Skipped if the result would become part of the change.
    async fn prepare_for_agents(&mut self, check: &Workspace, setup: &[CommandLine]) -> Phase {
        if setup.is_empty() || !check.touched().await?.is_empty() {
            return Ok(());
        }
        let tree = open(&self.run).await?;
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
        if tree.metadata_was_changed()
            && let Some(info) = &self.run.workspace
        {
            // Installing packages often sets up git hooks.
            tree.reset_metadata(&info.branch, &info.base_commit).await?;
        }
        Ok(())
    }

    /// Runs the checks on exactly the content of `tree`.
    async fn stage(
        &mut self,
        check: &Workspace,
        tree: &str,
        stage: Stage,
        commands: &[CommandLine],
    ) -> Phase<Staged> {
        Box::pin(check.show(tree)).await?;
        let config = &self.engine.config.verify;
        // Installation follows the content: a change may add a dependency.
        let setup = verify::checks(check.root(), config).setup;
        if !setup.is_empty() {
            let needs = if config.setup.is_empty() {
                integrity::dependencies(&self.repo(), tree).await?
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
                check.remember_installed().await?;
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
        check: &Workspace,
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
        if !passed && matches!(stage, Stage::Change | Stage::Original | Stage::Combined) {
            let tree = open(&self.run).await?;
            for (stream, text) in [("stdout", &done.stdout), ("stderr", &done.stderr)] {
                if !text.trim().is_empty() {
                    let text = self.engine.store.redactor().redact(text);
                    tree.keep_log(&log_name(&record, stream), &text)?;
                }
            }
        }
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

    /// What agents are told about a failed check: the parts that matter, taken
    /// from its complete output, and where the rest is.
    pub async fn diagnosis(&self, test: &TestRecord) -> Phase<String> {
        let tree = open(&self.run).await?;
        let (mut streams, mut places) = (Vec::new(), Vec::new());
        for (stream, stored) in [("stdout", &test.stdout), ("stderr", &test.stderr)] {
            let name = log_name(test, stream);
            match tree.read_log(&name) {
                Some((path, full)) => {
                    places.push(format!("`{path}` ({} lines)", full.lines().count()));
                    streams.push(self.skim(full).await?);
                }
                None => streams.push(stored.clone()),
            }
        }
        let end = if test.timed_out {
            End::TimedOut
        } else {
            End::Exited
        };
        let mut out =
            verify::failure_summary(&test.command, &streams[0], &streams[1], test.exit_code, end);
        if out.contains("omitted]") || out.contains("[...]") {
            out.push_str(&format!(
                "This is an excerpt. If it does not explain the failure, search the complete output: {}\n",
                places.join(", ")
            ));
        }
        Ok(out)
    }

    /// Condenses output with Skimroom, if that is configured.
    async fn skim(&self, text: String) -> Phase<String> {
        let config = &self.engine.config;
        let Some(package) = &config.context.skimroom else {
            return Ok(text);
        };
        let script = router_agents::find_node_worker(config)
            .and_then(|main| Some(main.parent()?.join("skimroom.ts")));
        let Some(script) = script.filter(|s| s.is_file()) else {
            return Ok(text);
        };
        let mut spec = router_workspace::ProcessSpec::new(
            &config.runtime.node,
            script.parent().unwrap_or(&script),
        )
        .args([script.to_string_lossy(), package.to_string_lossy()]);
        spec.keep_output = text.len() + 64 * 1024;
        let done = Box::pin(spec.run(Some(&text), Duration::from_secs(20), &self.cancel)).await;
        match done {
            Ok(done) if done.success() && !done.stdout.trim().is_empty() => {
                if done.stdout.len() < text.len() {
                    self.event(EventKind::Note {
                        message: format!(
                            "Skimroom reduced the output of a check from {} to {} bytes",
                            text.len(),
                            done.stdout.len()
                        ),
                    })
                    .await?;
                }
                Ok(done.stdout)
            }
            _ => {
                self.warn(
                    "Skimroom could not condense the output of a check; see context.skimroom",
                )
                .await?;
                Ok(text)
            }
        }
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
        check: &Workspace,
        (tree, stage): (&str, Stage),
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
                again.push(self.check(check, tree, stage, command).await?);
            }
        }
        Ok(again)
    }

    /// Checks the change in `snapshot` and compares with the state before it.
    pub async fn verify_change(&mut self, taken: &Snapshot) -> Phase<(Verification, Vec<Outcome>)> {
        let snapshot = taken.tree.as_str();
        Box::pin(self.ensure_plan()).await?;
        let plan = self.run.test_plan.clone().unwrap_or_default();
        let check = self.checkout().await?;
        let repo = self.repo();
        let base = repo.tree_of(&self.base()).await?;
        let found = Box::pin(integrity::inspect(&repo, &plan, &base, snapshot)).await?;
        let (mut concerns, mut original) = (found.concerns, found.original);
        let mut commands = plan.commands.clone();
        if commands.is_empty() {
            // A project without checks may gain some; there is nothing that
            // they could have replaced.
            check.show(snapshot).await?;
            commands = verify::checks(check.root(), &self.engine.config.verify).commands;
            concerns.retain(|c| {
                use ConcernKind::*;
                matches!(
                    c.kind,
                    ConflictMarkers | CiChanged | UnsafeLink | FilesLeftOut
                )
            });
            original = None;
            if !commands.is_empty() {
                concerns.push(no_baseline(
                    "the project had no checks before; those used here come with the change",
                ));
            }
        }

        concerns.extend(taken.left_out.iter().map(|path| {
            Concern {
                kind: ConcernKind::FilesLeftOut,
                path: Some(path.trim_end_matches('/').into()),
                message:
                    "is a repository or a link of its own, so its files are not part of the change"
                        .into(),
                blocking: true,
            }
        }));
        if self.run.metadata_changed {
            concerns.push(Concern {
                kind: ConcernKind::MetadataChanged,
                path: Some(".git".into()),
                message: "settings or hooks were changed by an agent; they were not used, and have been replaced".into(),
                blocking: false,
            });
        }

        // First, because running the edited tests could affect what follows.
        let mut originals = None;
        if let Some(tree) = &original {
            self.event(EventKind::Note {
                message: "Tests or their configuration were edited; checking the change against the original ones too".into(),
            })
            .await?;
            let done = Box::pin(self.stage(&check, tree, Stage::Original, &commands)).await?;
            originals = Some(done.outcomes);
        }
        let first = Box::pin(self.stage(&check, snapshot, Stage::Change, &commands)).await?;
        if let Some(outside) = Box::pin(self.outside(&check, snapshot, &commands)).await? {
            concerns.push(outside);
        }
        if first.outcomes.iter().any(|o| !o.passed)
            && Box::pin(self.confirm_baseline(&check, &plan, &base)).await?
        {
            // Without commands: brings back the content and its dependencies.
            Box::pin(self.stage(&check, snapshot, Stage::Change, &[])).await?;
        }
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
            .again(
                &check,
                (snapshot, Stage::Rerun),
                before,
                &first.outcomes,
                &commands,
            )
            .await?;
        if let (Some(tree), Some(outcomes)) = (&original, &mut originals) {
            // A test that fails now and then is no sign of anything.
            check.show(tree).await?;
            let again = self
                .again(&check, (tree, Stage::Original), before, outcomes, &commands)
                .await?;
            for second in again.into_iter().filter(|o| o.passed) {
                outcomes.retain(|o| o.command != second.command);
                outcomes.push(second);
            }
        }
        let verification = judge(Evidence {
            baseline: before,
            change: &first.outcomes,
            reruns: &reruns,
            original: originals.as_deref(),
            same_tests: original.is_none(),
            configured: plan.configured,
            concerns,
        });
        self.announce(&verification).await?;
        Ok((verification, first.outcomes))
    }

    /// Whether Python would test an installed copy instead of the change.
    async fn outside(
        &self,
        check: &Workspace,
        tree: &str,
        commands: &[CommandLine],
    ) -> Phase<Option<Concern>> {
        let packages = integrity::python_packages(&self.repo(), tree).await?;
        for command in commands {
            let found = verify::outside_packages(check.root(), command, &packages).await;
            if !found.is_empty() {
                return Ok(Some(Concern {
                    kind: ConcernKind::OutsideCode,
                    path: None,
                    message: format!(
                        "`{}` imports the project from another directory, not from the change: {}",
                        verify::display(command),
                        found.join(", ")
                    ),
                    blocking: true,
                }));
            }
        }
        Ok(None)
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
        let repo = self.repo();
        let (tree, _) = repo.merge(target, source).await?;
        let commit = repo.commit(&tree, &[target, source], title).await?;
        let (mut commands, configured) = (plan.commands, plan.configured);
        if commands.is_empty() {
            check.show(&tree).await?;
            commands = verify::checks(check.root(), &self.engine.config.verify).commands;
        }
        let merged = Box::pin(self.stage(&check, &tree, Stage::Combined, &commands))
            .await?
            .outcomes;
        // Usually nothing is worse than in the change alone. Only otherwise
        // is it worth finding out what the target branch does by itself.
        let alone = self.stored(Stage::Change, &source_tree).await?;
        let quick = judge(Evidence {
            baseline: Some(&alone),
            change: &merged,
            configured,
            ..Default::default()
        });
        let verification =
            if quick.status.verdict() == Some(true) || quick.status == Status::Unverified {
                quick
            } else {
                let target_tree = repo.tree_of(target).await?;
                let by_itself =
                    Box::pin(self.stage(&check, &target_tree, Stage::Target, &commands)).await?;
                let before = (!by_itself.setup_failed).then_some(by_itself.outcomes);
                check.show(&tree).await?;
                let reruns = self
                    .again(
                        &check,
                        (&tree, Stage::Rerun),
                        before.as_deref(),
                        &merged,
                        &commands,
                    )
                    .await?;
                judge(Evidence {
                    baseline: before.as_deref(),
                    change: &merged,
                    reruns: &reruns,
                    configured,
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
