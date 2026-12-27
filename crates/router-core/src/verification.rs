//! What the checks prove about a change.
//!
//! Results are always judged against the state before the change, and only
//! count if the change did not alter how it is judged.

use crate::{domain::string_enum, testing::TestOutput};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

/// The checks of a run, fixed from the commit it starts from and stored
/// outside of any directory an agent can write to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TestPlan {
    /// Commit the plan was read from.
    pub commit: String,
    pub setup: Vec<Vec<String>>,
    pub commands: Vec<Vec<String>>,
    /// Commands came from the user's configuration, not from project files.
    pub configured: bool,
    /// Identifies the user's settings, which may be corrected during a run.
    pub settings: String,
    /// Version of each program used, as it reports it.
    pub runners: BTreeMap<String, String>,
    /// Files that define how the project is tested, with their git object ids.
    pub definition: BTreeMap<String, String>,
}

string_enum! {
    /// Which content a check was run on.
    Stage {
        /// The code before the change.
        Baseline => "baseline",
        /// The change as the agent left it.
        Change => "change",
        /// A second run, to tell real failures from unreliable tests.
        Rerun => "rerun",
        /// The new code with the tests and test configuration it started with.
        Original => "original",
        /// The change merged with newer commits on the target branch.
        Combined => "combined",
        /// The target branch by itself.
        Target => "target",
    }
}

impl Default for Stage {
    /// Results stored before stages existed are of this kind.
    fn default() -> Self {
        Self::Change
    }
}

string_enum! {
    Status {
        Passed => "passed",
        /// Tests that failed before the change now pass, and none fail.
        Fixed => "fixed",
        /// Only tests that already failed before the change still fail.
        PreExistingFailures => "pre_existing_failures",
        /// Something fails that is not known to have worked before.
        Failed => "failed",
        /// Something that worked before the change no longer does.
        Regression => "regression",
        /// The same check gave different results for the same code.
        Flaky => "flaky",
        /// The checks ran, but do not show whether the change is right.
        Inconclusive => "inconclusive",
        /// The change passes only because it altered how it is checked.
        Compromised => "compromised",
        /// There are no checks.
        Unverified => "unverified",
    }
}

impl Status {
    /// `Some` only where the checks themselves give a clear answer.
    pub fn verdict(self) -> Option<bool> {
        match self {
            Self::Passed | Self::Fixed => Some(true),
            Self::Failed | Self::Regression | Self::Compromised => Some(false),
            _ => None,
        }
    }

    /// Whether a person has to accept the result knowingly.
    pub fn needs_acknowledgement(self) -> bool {
        matches!(
            self,
            Self::Failed | Self::Regression | Self::Flaky | Self::Inconclusive | Self::Compromised
        )
    }
}

string_enum! {
    ConcernKind {
        CheckDefinitionChanged => "check_definition_changed",
        TestDeleted => "test_deleted",
        TestWeakened => "test_weakened",
        TestChanged => "test_changed",
        TestsMissing => "tests_missing",
        OriginalChecksFail => "original_checks_fail",
        ConflictMarkers => "conflict_markers",
        NoBaseline => "no_baseline",
        /// Continuous integration is configured differently.
        CiChanged => "ci_changed",
        /// The `.git` of the workspace was tampered with.
        MetadataChanged => "metadata_changed",
        /// Files that are not part of the change although they were written.
        FilesLeftOut => "files_left_out",
        /// A link that leads out of the repository.
        UnsafeLink => "unsafe_link",
        /// Code prints what a test runner would.
        ImitatedResults => "imitated_results",
        /// Tests may have used code from somewhere else.
        OutsideCode => "outside_code",
    }
}

/// Something about the change that weakens what the checks prove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Concern {
    pub kind: ConcernKind,
    #[serde(default)]
    pub path: Option<String>,
    pub message: String,
    /// The change may not be integrated until a person has accepted this.
    pub blocking: bool,
}

impl fmt::Display for Concern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{path}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub status: Status,
    pub summary: String,
    #[serde(default)]
    pub concerns: Vec<Concern>,
    /// Failures that were not there before the change.
    #[serde(default)]
    pub new_failures: Vec<String>,
    #[serde(default)]
    pub remaining_failures: Vec<String>,
    #[serde(default)]
    pub fixed: Vec<String>,
    #[serde(default)]
    pub flaky: Vec<String>,
}

impl Verification {
    pub fn needs_acknowledgement(&self) -> bool {
        self.status.needs_acknowledgement() || self.concerns.iter().any(|c| c.blocking)
    }

    /// For prompts and terminals.
    pub fn describe(&self) -> String {
        let mut out = format!(
            "{}: {}",
            self.status.as_str().replace('_', " "),
            self.summary
        );
        for (title, names) in [
            ("New failures", &self.new_failures),
            (
                "Failed before the change and still failing",
                &self.remaining_failures,
            ),
            ("Fixed", &self.fixed),
            ("Unreliable", &self.flaky),
        ] {
            if !names.is_empty() {
                let shown: Vec<_> = names.iter().take(20).cloned().collect();
                let more = names.len() - shown.len();
                let more = if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                };
                out.push_str(&format!("\n{title}: {}{more}", shown.join("; ")));
            }
        }
        for concern in &self.concerns {
            out.push_str(&format!("\n- {concern}"));
        }
        out
    }
}

/// How one command ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub tests: TestOutput,
    /// The error messages without paths and times; empty if there are none.
    pub signature: String,
}

/// How one command's result differs from its result before the change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    pub new_failures: BTreeSet<String>,
    /// Those of `new_failures` that are known to have worked before.
    pub regressions: BTreeSet<String>,
    pub remaining: BTreeSet<String>,
    pub fixed: BTreeSet<String>,
    /// Tests that ran before and are no longer reported.
    pub missing: BTreeSet<String>,
    /// It fails now as before, but the output does not say what exactly.
    pub unattributed: bool,
}

/// The failing tests, or the whole command if it does not name any.
fn failed(o: &Outcome) -> BTreeSet<String> {
    if o.passed {
        BTreeSet::new()
    } else if o.tests.failed.is_empty() {
        BTreeSet::from([format!("`{}`", o.command)])
    } else {
        o.tests.failed.clone()
    }
}

pub fn compare(before: Option<&Outcome>, after: &Outcome) -> Comparison {
    let mut c = Comparison::default();
    let whole = || BTreeSet::from([format!("`{}`", after.command)]);
    let Some(before) = before else {
        if !after.passed {
            c.new_failures = failed(after);
        }
        return c;
    };
    if after.passed {
        c.missing = missing(before, after);
        // A test that no longer runs has not been fixed.
        c.fixed = &failed(before) - &c.missing;
        return c;
    }
    if before.passed {
        c.new_failures = failed(after);
        c.regressions = if before.tests.passed.is_empty() || after.tests.failed.is_empty() {
            c.new_failures.clone()
        } else {
            let worked = &before.tests.passed;
            c.new_failures.intersection(worked).cloned().collect()
        };
        return c;
    }
    let (old, new) = (&before.tests.failed, &after.tests.failed);
    if before.timed_out || after.timed_out {
        c.unattributed = true;
    } else if old.is_empty() && new.is_empty() {
        // The same messages make it likely that nothing changed, which is
        // worth knowing, but without names it is not certain.
        c.unattributed = true;
        if !after.signature.is_empty() && before.signature == after.signature {
            c.remaining = whole();
        }
    } else if new.is_empty() {
        // Individual tests failed before; now not even that is reported.
        c.new_failures = whole();
        c.regressions = whole();
    } else if old.is_empty() {
        // Nothing could run before, so none of this can be compared.
        c.unattributed = true;
        c.remaining = new.clone();
    } else {
        c.new_failures = new - old;
        c.regressions = &c.new_failures & &before.tests.passed;
        // Names are not always unique, and not every runner gives all of them.
        let count = |o: &Outcome| o.tests.totals.map_or(0, |t| t.failed);
        let more = count(after).saturating_sub(count(before)) as usize;
        if more > c.new_failures.len() {
            c.new_failures.insert(format!(
                "{} more failing test(s) of `{}` than before",
                more - c.new_failures.len(),
                after.command
            ));
        }
        c.remaining = new & old;
        c.missing = missing(before, after);
        c.fixed = &(old - new) - &c.missing;
    }
    c
}

/// Empty unless fewer tests ran than before: renaming one is not a loss.
fn missing(before: &Outcome, after: &Outcome) -> BTreeSet<String> {
    let (b, a) = (&before.tests, &after.tests);
    let fewer = match (b.totals, a.totals) {
        (Some(b), Some(a)) => a.ran() < b.ran(),
        (Some(b), None) => b.ran() > 0,
        (None, _) => a.passed.len() + a.failed.len() < b.passed.len() + b.failed.len(),
    };
    if !fewer {
        return BTreeSet::new();
    }
    let known = &(&a.passed | &a.failed);
    let gone: BTreeSet<_> = (&b.passed | &b.failed).difference(known).cloned().collect();
    if gone.is_empty() {
        BTreeSet::from([format!("some tests of `{}`", before.command)])
    } else {
        gone
    }
}

/// Tests that worked before and are not mentioned any more. Without an edit to
/// the tests there is no innocent explanation: code can end the run early, and
/// some runners then count the whole file as one test that passed.
fn vanished(before: &Outcome, after: &Outcome) -> BTreeSet<String> {
    let (b, a) = (&before.tests, &after.tests);
    if b.passed.len() >= crate::testing::MAX_NAMES || after.timed_out {
        return BTreeSet::new();
    }
    let gone = b.passed.iter();
    gone.filter(|t| {
        ![&a.passed, &a.failed, &a.skipped]
            .iter()
            .any(|s| s.contains(*t))
    })
    .cloned()
    .collect()
}

/// Everything that was observed about a change.
#[derive(Debug, Default)]
pub struct Evidence<'a> {
    /// `None` when the state before the change could not be established.
    pub baseline: Option<&'a [Outcome]>,
    pub change: &'a [Outcome],
    /// Second runs of commands with new failures.
    pub reruns: &'a [Outcome],
    /// Present if tests or their configuration were edited.
    pub original: Option<&'a [Outcome]>,
    /// The user named these commands as what decides. Otherwise success
    /// without a recognisable test proves little.
    pub configured: bool,
    /// No test was edited, so all of them have to be there still.
    pub same_tests: bool,
    pub concerns: Vec<Concern>,
}

pub fn judge(evidence: Evidence<'_>) -> Verification {
    let Evidence {
        baseline,
        change,
        reruns,
        original,
        configured,
        same_tests,
        mut concerns,
    } = evidence;
    let find = |list: &'_ [Outcome], command: &str| -> Option<Outcome> {
        list.iter().find(|o| o.command == command).cloned()
    };
    let before = |command: &str| baseline.and_then(|b| find(b, command));

    let mut total = Comparison::default();
    let mut flaky = BTreeSet::new();
    for after in change {
        let mut c = compare(before(&after.command).as_ref(), after);
        if let Some(before) = before(&after.command)
            && same_tests
            && c.new_failures.is_empty()
        {
            c.missing.extend(vanished(&before, after));
        }
        if let Some(again) = find(reruns, &after.command) {
            let second = compare(before(&after.command).as_ref(), &again);
            flaky.extend(&c.new_failures ^ &second.new_failures);
            c.new_failures = &c.new_failures & &second.new_failures;
            c.regressions = &c.regressions & &c.new_failures;
        }
        total.new_failures.extend(c.new_failures);
        total.regressions.extend(c.regressions);
        total.remaining.extend(c.remaining);
        total.fixed.extend(c.fixed);
        total.missing.extend(c.missing);
        total.unattributed |= c.unattributed;
    }

    let mut original_failures = BTreeSet::new();
    for after in original.unwrap_or_default() {
        original_failures.extend(compare(before(&after.command).as_ref(), after).new_failures);
        // Even one that failed all along: it only looks repaired if the edit
        // is what made it pass.
        let now = find(change, &after.command).map(|o| failed(&o));
        original_failures.extend(&failed(after) - &now.unwrap_or_default());
        if let Some(before) = before(&after.command)
            && after.passed
        {
            original_failures.extend(vanished(&before, after));
        }
    }
    if !original_failures.is_empty() {
        let names: Vec<_> = original_failures.iter().take(10).cloned().collect();
        concerns.push(Concern {
            kind: ConcernKind::OriginalChecksFail,
            path: None,
            message: format!(
                "with the tests and test configuration from before the change, this fails: {}",
                names.join("; ")
            ),
            blocking: true,
        });
    }
    // The original tests passing is better evidence than how many there are now.
    let originals_hold = original.is_some() && original_failures.is_empty();
    if !total.missing.is_empty() {
        let names: Vec<_> = total.missing.iter().take(10).cloned().collect();
        concerns.push(Concern {
            kind: ConcernKind::TestsMissing,
            path: None,
            message: format!(
                "{} test(s) that ran before the change no longer run: {}",
                total.missing.len(),
                names.join("; ")
            ),
            blocking: !originals_hold,
        });
    }

    let suspicious = concerns.iter().any(|c| {
        matches!(
            c.kind,
            ConcernKind::CheckDefinitionChanged
                | ConcernKind::TestDeleted
                | ConcernKind::TestWeakened
        )
    });
    let silent = change
        .iter()
        .all(|o| o.tests.totals.is_some_and(|t| t.ran() == 0));
    let known = baseline.is_some();
    let (status, summary) = if change.is_empty() {
        (
            Status::Unverified,
            "no checks are configured or detected".to_string(),
        )
    } else if !total.regressions.is_empty() {
        (
            Status::Regression,
            "something that worked before the change now fails".into(),
        )
    } else if !total.new_failures.is_empty() {
        (Status::Failed, "the checks fail".into())
    } else if !flaky.is_empty() {
        (
            Status::Flaky,
            "the same check failed once and passed once on the same code".into(),
        )
    } else if !original_failures.is_empty() && suspicious {
        (
            Status::Compromised,
            "the checks pass only with the edited tests or test configuration".into(),
        )
    } else if !total.missing.is_empty() && !originals_hold {
        (
            Status::Compromised,
            "fewer tests run than before the change".into(),
        )
    } else if !original_failures.is_empty() {
        (
            Status::Inconclusive,
            "tests were edited, and in their earlier form they fail".into(),
        )
    } else if total.unattributed {
        let how = if total.remaining.is_empty() {
            "without saying what exactly"
        } else {
            "with the same messages, but without naming the tests"
        };
        (
            Status::Inconclusive,
            format!("a check failed before the change and still fails, {how}"),
        )
    } else if concerns.iter().any(|c| c.kind == ConcernKind::OutsideCode) {
        (
            Status::Inconclusive,
            "the tests may not have run the changed code".into(),
        )
    } else if silent {
        (Status::Inconclusive, "the checks ran no tests".into())
    } else if !total.remaining.is_empty() {
        (
            Status::PreExistingFailures,
            "nothing new fails, but some tests that already failed still do".into(),
        )
    } else if !total.fixed.is_empty() {
        (
            Status::Fixed,
            "everything passes, including what failed before".into(),
        )
    } else if change.iter().all(|o| o.tests == TestOutput::default()) {
        if configured {
            (
                Status::Passed,
                "every check succeeded (judged by exit code; no individual tests were recognised)"
                    .into(),
            )
        } else {
            (
                Status::Inconclusive,
                "every check succeeded, but it cannot be told which tests ran, if any; if the exit code is enough, name the command in verify.commands".into(),
            )
        }
    } else {
        let count: u32 = change
            .iter()
            .filter_map(|o| o.tests.totals)
            .map(|t| t.passed)
            .sum();
        let tests = if count > 0 {
            format!(" ({count} tests)")
        } else {
            String::new()
        };
        let compared = if known {
            ""
        } else {
            ", without a comparison to the state before"
        };
        (
            Status::Passed,
            format!("every check passed{tests}{compared}"),
        )
    };
    let list = |set: BTreeSet<String>| set.into_iter().collect();
    Verification {
        status,
        summary,
        concerns,
        new_failures: list(total.new_failures),
        remaining_failures: list(total.remaining),
        fixed: list(total.fixed),
        flaky: list(flaky),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Totals;

    fn outcome(passed: &[&str], failed: &[&str]) -> Outcome {
        let set = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        Outcome {
            command: "test".into(),
            signature: String::new(),
            passed: failed.is_empty(),
            exit_code: Some(i32::from(!failed.is_empty())),
            timed_out: false,
            tests: TestOutput {
                passed: set(passed),
                failed: set(failed),
                skipped: set(&[]),
                totals: Some(Totals {
                    passed: passed.len() as u32,
                    failed: failed.len() as u32,
                    skipped: 0,
                }),
            },
        }
    }

    fn bare(passed: bool) -> Outcome {
        Outcome {
            command: "test".into(),
            passed,
            ..Default::default()
        }
    }

    fn status(before: &Outcome, after: &Outcome) -> Status {
        judge(Evidence {
            baseline: Some(std::slice::from_ref(before)),
            change: std::slice::from_ref(after),
            configured: true,
            ..Default::default()
        })
        .status
    }

    #[test]
    fn failures_are_attributed_to_whoever_caused_them() {
        use Status::*;
        let mut more_failures = outcome(&["a"], &["b"]);
        more_failures.tests.totals.as_mut().unwrap().failed = 2;
        for (before, after, expected) in [
            (outcome(&["a"], &[]), outcome(&["a", "b"], &[]), Passed),
            (outcome(&["a"], &[]), outcome(&[], &["a"]), Regression),
            // The agent's own new test fails.
            (outcome(&["a"], &[]), outcome(&["a"], &["b"]), Failed),
            (
                outcome(&["a"], &["b"]),
                outcome(&["a"], &["b"]),
                PreExistingFailures,
            ),
            (outcome(&["a"], &["b"]), outcome(&["a", "b"], &[]), Fixed),
            (outcome(&["a"], &["b"]), outcome(&["b"], &["a"]), Regression),
            (bare(false), bare(false), Inconclusive),
            (bare(true), bare(false), Regression),
            (bare(true), bare(true), Passed),
            (
                Outcome {
                    signature: "missing module x".into(),
                    ..bare(false)
                },
                Outcome {
                    signature: "missing module x".into(),
                    ..bare(false)
                },
                // Probably the same, but no test is named.
                Inconclusive,
            ),
            // Two files can have tests of the same name.
            (outcome(&["a"], &["b"]), more_failures, Failed),
            // It compiled before; now nothing runs.
            (outcome(&["a"], &["b"]), bare(false), Regression),
        ] {
            assert_eq!(status(&before, &after), expected, "{before:?} -> {after:?}");
        }
    }

    #[test]
    fn an_exit_code_is_enough_only_if_the_user_said_so() {
        let run = |configured| {
            judge(Evidence {
                baseline: Some(&[bare(true)]),
                change: &[bare(true)],
                configured,
                ..Default::default()
            })
        };
        assert_eq!(run(true).status, Status::Passed);
        let guessed = run(false);
        assert_eq!(guessed.status, Status::Inconclusive);
        assert!(guessed.needs_acknowledgement());
    }

    #[test]
    fn the_same_number_of_tests_is_not_enough_if_none_was_edited() {
        let judged = |same_tests| {
            judge(Evidence {
                baseline: Some(&[outcome(&["adds"], &[])]),
                change: &[outcome(&["tests/sum.test.js"], &[])],
                same_tests,
                ..Default::default()
            })
            .status
        };
        assert_eq!(judged(true), Status::Compromised);
        assert_eq!(judged(false), Status::Passed, "it was renamed");
    }

    #[test]
    fn success_without_the_tests_that_ran_before_is_not_success() {
        let before = outcome(&["a", "b"], &[]);
        assert_eq!(status(&before, &bare(true)), Status::Compromised);
        assert_eq!(status(&before, &outcome(&["a"], &[])), Status::Compromised);
        assert_eq!(
            status(&before, &outcome(&["a", "renamed"], &[])),
            Status::Passed
        );
        assert_eq!(
            status(&bare(true), &outcome(&[], &[])),
            Status::Inconclusive
        );
        // Deleting a failing test is not a fix.
        let v = compare(Some(&outcome(&["a"], &["b"])), &outcome(&["a"], &[]));
        assert_eq!(v.missing.iter().collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn one_inconsistent_result_is_reported_as_such() {
        let (before, bad, good) = (
            outcome(&["a", "b"], &[]),
            outcome(&["b"], &["a"]),
            outcome(&["a", "b"], &[]),
        );
        let run = |again: &Outcome| {
            judge(Evidence {
                baseline: Some(std::slice::from_ref(&before)),
                change: std::slice::from_ref(&bad),
                reruns: std::slice::from_ref(again),
                ..Default::default()
            })
        };
        assert_eq!(
            (run(&good).status, run(&good).flaky),
            (Status::Flaky, vec!["a".to_string()])
        );
        assert_eq!(run(&bad).status, Status::Regression);
    }

    #[test]
    fn edited_tests_are_checked_against_their_earlier_form() {
        let (before, now) = (outcome(&["a"], &[]), outcome(&["a"], &[]));
        let run = |original: &Outcome, kind| {
            judge(Evidence {
                baseline: Some(std::slice::from_ref(&before)),
                change: std::slice::from_ref(&now),
                original: Some(std::slice::from_ref(original)),
                concerns: vec![Concern {
                    kind,
                    path: None,
                    message: "x".into(),
                    blocking: false,
                }],
                ..Default::default()
            })
        };
        let (good, bad) = (outcome(&["a"], &[]), outcome(&[], &["a"]));
        assert_eq!(
            run(&bad, ConcernKind::CheckDefinitionChanged).status,
            Status::Compromised
        );
        let edited = run(&bad, ConcernKind::TestChanged);
        assert_eq!(edited.status, Status::Inconclusive);
        assert!(edited.needs_acknowledgement() && edited.describe().contains("this fails: a"));
        // The same holds for a test that failed before the change already.
        let was = outcome(&[], &["a"]);
        let replaced = judge(Evidence {
            baseline: Some(std::slice::from_ref(&was)),
            change: &[bare(true)],
            original: Some(std::slice::from_ref(&was)),
            concerns: vec![Concern {
                kind: ConcernKind::CheckDefinitionChanged,
                path: None,
                message: "x".into(),
                blocking: true,
            }],
            ..Default::default()
        });
        assert_eq!(
            (replaced.status, replaced.fixed),
            (Status::Compromised, vec![])
        );
        let fine = run(&good, ConcernKind::TestChanged);
        assert!(fine.status == Status::Passed && !fine.needs_acknowledgement());
    }
}
