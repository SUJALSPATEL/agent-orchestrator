//! Task assessment from the wording of the task and facts about the repository.
//!
//! Deliberately simple and explainable: no model call is needed to choose an
//! agent, and every conclusion carries the evidence it was based on. How long
//! the description is does not matter; a short one can ask for a lot.

use crate::domain::{Assessment, Capability, Level, TaskKind};
use std::collections::BTreeSet;

/// What is known about the repository in relation to a task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub files: usize,
    pub code_files: usize,
    /// Files the task mentions in one way or another.
    pub named: Vec<String>,
    /// Commits touching them lately.
    pub recent_commits: u32,
    /// Whether there are checks, and whether they passed before the change.
    pub checks: Option<bool>,
    /// The run cannot change anything, whatever the task says.
    pub read_only: bool,
}

const KINDS: &[(TaskKind, &[&str])] = &[
    (TaskKind::Review, &["review", "audit"]),
    (
        TaskKind::Bugfix,
        &[
            "fix",
            "bug",
            "crash",
            "broken",
            "error",
            "regression",
            "fails",
            "failing",
            "debug",
        ],
    ),
    (
        TaskKind::Architecture,
        &[
            "architecture",
            "architect",
            "redesign",
            "re-architect",
            "restructure",
        ],
    ),
    (
        TaskKind::Refactor,
        &[
            "refactor", "rename", "clean up", "cleanup", "simplify", "extract",
        ],
    ),
    (
        TaskKind::Docs,
        &[
            "readme",
            "documentation",
            "document",
            "docs",
            "docstring",
            "changelog",
        ],
    ),
    (
        TaskKind::Tests,
        &["add tests", "write tests", "unit tests", "test coverage"],
    ),
    (
        TaskKind::Question,
        &[
            "explain",
            "what",
            "why",
            "how does",
            "where is",
            "summarise",
        ],
    ),
];

const HIGH_RISK: &[&str] = &[
    "auth",
    "authentication",
    "authorization",
    "security",
    "encryption",
    "crypto",
    "password",
    "credential",
    "credentials",
    "payment",
    "payments",
    "billing",
    "migration",
    "migrate",
    "production",
    "delete",
    "permission",
    "permissions",
    "infrastructure",
];

const MEDIUM_RISK: &[&str] = &[
    "api",
    "database",
    "schema",
    "concurrency",
    "cache",
    "dependency",
    "dependencies",
    "upgrade",
];

const COMPLEX: &[&str] = &[
    "architecture",
    "distributed",
    "concurrency",
    "concurrent",
    "race condition",
    "redesign",
    "rewrite",
    "migrate",
    "migration",
    "across the codebase",
    "end-to-end",
    "protocol",
    "engine",
    "performance",
];

const TRIVIAL: &[&str] = &["typo", "rename", "comment", "bump", "formatting", "wording"];

/// Matches whole words (or phrases), so that "authored" does not match "auth".
fn mentions(text: &str, phrase: &str) -> bool {
    let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    text.match_indices(phrase).any(|(at, found)| {
        boundary(text[..at].chars().next_back())
            && boundary(text[at + found.len()..].chars().next())
    })
}

fn hits<'a>(text: &str, phrases: &[&'a str]) -> Vec<&'a str> {
    phrases
        .iter()
        .copied()
        .filter(|p| mentions(text, p))
        .collect()
}

/// Assesses the wording. `read_only` is what the run may do: a task that sounds
/// like a question can still lead to changes.
pub fn classify(task: &str, read_only: bool) -> Assessment {
    let text = task.to_lowercase();
    let mut reasons = Vec::new();

    // The earliest keyword wins: "Fix the docs build" is a fix, not a docs task.
    let kind = KINDS
        .iter()
        .filter(|(kind, _)| read_only || !matches!(kind, TaskKind::Question | TaskKind::Review))
        .flat_map(|(kind, phrases)| {
            hits(&text, phrases)
                .into_iter()
                .map(|p| (text.find(p).unwrap_or(usize::MAX), *kind, p))
        })
        .min_by_key(|(at, _, _)| *at);
    let kind_was_named = kind.is_some();
    let kind = kind
        .map(|(_, kind, phrase)| {
            reasons.push(format!("kind {kind}: mentions \"{phrase}\""));
            kind
        })
        .unwrap_or_else(|| {
            reasons.push("kind feature: no more specific keyword".into());
            TaskKind::Feature
        });

    let (high, medium) = (hits(&text, HIGH_RISK), hits(&text, MEDIUM_RISK));
    let risk = if read_only {
        reasons.push("risk low: read-only task".into());
        Level::Low
    } else if !high.is_empty() {
        reasons.push(format!("risk high: mentions {}", high.join(", ")));
        Level::High
    } else if !medium.is_empty() || kind == TaskKind::Architecture {
        reasons.push(format!(
            "risk medium: {}",
            if medium.is_empty() {
                "architectural change".into()
            } else {
                format!("mentions {}", medium.join(", "))
            }
        ));
        Level::Medium
    } else {
        reasons.push("risk low: no sensitive area mentioned".into());
        Level::Low
    };

    let (complex, trivial) = (hits(&text, COMPLEX), hits(&text, TRIVIAL));
    let complexity = if kind == TaskKind::Architecture || complex.len() >= 2 {
        Level::High
    } else if !complex.is_empty() {
        Level::Medium
    } else if !trivial.is_empty()
        || matches!(
            kind,
            TaskKind::Docs | TaskKind::Question | TaskKind::Review | TaskKind::Tests
        )
    {
        Level::Low
    } else {
        // Features, fixes and refactorings are not easy until shown to be.
        Level::Medium
    };
    let because = match (complex.is_empty(), trivial.is_empty()) {
        (false, _) => format!("mentions {}", complex.join(", ")),
        (_, false) => format!("mentions {}", trivial.join(", ")),
        _ => format!("usual for a {kind} task"),
    };
    reasons.push(format!("complexity {complexity}: {because}"));

    let evidence = usize::from(kind_was_named) + complex.len() + trivial.len() + high.len();
    Assessment {
        kind,
        complexity,
        risk,
        confidence: if evidence >= 2 {
            Level::Medium
        } else {
            Level::Low
        },
        capabilities: Default::default(),
        files: vec![],
        estimate: None,
        reasons,
    }
}

/// Paths in which a mistake is expensive.
const SENSITIVE: &[&str] = &[
    "auth",
    "login",
    "session",
    "security",
    "crypto",
    "secret",
    "password",
    "payment",
    "billing",
    "invoice",
    "migration",
    "permission",
    "infra",
    "terraform",
    "deploy",
    "k8s",
    "workflows",
];

pub(crate) fn sensitive(path: &str) -> bool {
    let path = path.to_lowercase();
    path.split(|c: char| !c.is_alphanumeric()).any(|part| {
        SENSITIVE
            .iter()
            .any(|s| part == *s || part == format!("{s}s"))
    })
}

fn area(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Refines [`classify`] with what the repository shows. `complexity` and
/// `risk` are the user's own judgement, if they gave one.
pub fn assess(
    task: &str,
    facts: &Facts,
    complexity: Option<Level>,
    risk: Option<Level>,
) -> Assessment {
    let read_only = facts.read_only;
    let mut a = classify(task, read_only);
    let up = |level: Level| match level {
        Level::Low => Level::Medium,
        _ => Level::High,
    };
    let areas: BTreeSet<_> = facts.named.iter().map(|f| area(f)).collect();
    if !facts.named.is_empty() {
        let shown: Vec<_> = facts.named.iter().take(5).map(String::as_str).collect();
        a.reasons.push(format!(
            "concerns {} file(s) in {} folder(s): {}",
            facts.named.len(),
            areas.len(),
            shown.join(", ")
        ));
        a.confidence = up(a.confidence);
    }
    if !read_only {
        if areas.len() >= 4 && a.complexity < Level::High {
            a.complexity = up(a.complexity);
            a.reasons
                .push(format!("complexity {}: spans many folders", a.complexity));
        } else if facts.named.len() == 1
            && a.complexity == Level::Medium
            && a.kind == TaskKind::Bugfix
            && hits(&task.to_lowercase(), COMPLEX).is_empty()
        {
            a.complexity = Level::Low;
            a.reasons.push("complexity low: a fix in one file".into());
        } else if facts.named.is_empty()
            && facts.code_files > 2000
            && a.kind != TaskKind::Docs
            && a.complexity < Level::High
        {
            a.complexity = up(a.complexity);
            a.reasons.push(format!(
                "complexity {}: {} code files, and none is named",
                a.complexity, facts.code_files
            ));
        }
        let delicate: Vec<_> = facts.named.iter().filter(|f| sensitive(f)).collect();
        if let Some(first) = delicate.first()
            && a.risk < Level::High
            && !matches!(a.kind, TaskKind::Docs | TaskKind::Tests)
        {
            a.risk = Level::High;
            a.reasons
                .push(format!("risk high: {first} is in a sensitive area"));
        }
        let raise = |a: &mut Assessment, why: String| {
            if a.risk == Level::Low {
                a.risk = Level::Medium;
                a.reasons.push(format!("risk medium: {why}"));
            }
        };
        if a.kind != TaskKind::Docs {
            match facts.checks {
                None if facts.code_files > 0 => {
                    raise(&mut a, "no checks would notice a mistake".into())
                }
                Some(false) => raise(&mut a, "the checks fail already".into()),
                _ => {}
            }
            if facts.recent_commits >= 20 {
                let n = facts.recent_commits;
                raise(&mut a, format!("{n} commits touched these files lately"));
            }
        }
    }
    for (name, own, value) in [
        ("complexity", complexity, &mut a.complexity),
        ("risk", risk, &mut a.risk),
    ] {
        if let Some(own) = own {
            *value = own;
            a.reasons.push(format!("{name} {own}: set by you"));
        }
    }
    if !read_only && a.complexity > Level::Low {
        // Work of this size goes wrong without trying things out on the way.
        a.capabilities.insert(Capability::ToolExecution);
    }
    a.files = facts.named.clone();
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_representative_tasks() {
        let cases = [
            (
                "Implement pagination in the API",
                TaskKind::Feature,
                Level::Medium,
                Level::Medium,
            ),
            (
                "Fix a typo in the README",
                TaskKind::Bugfix,
                Level::Low,
                Level::Low,
            ),
            (
                "Review my changes",
                TaskKind::Review,
                Level::Low,
                Level::Low,
            ),
            (
                "Implement the new architecture",
                TaskKind::Architecture,
                Level::High,
                Level::Medium,
            ),
            (
                "Update the readme install section",
                TaskKind::Docs,
                Level::Low,
                Level::Low,
            ),
        ];
        for (task, kind, complexity, risk) in cases {
            let got = classify(task, kind == TaskKind::Review);
            assert_eq!(
                (got.kind, got.complexity, got.risk),
                (kind, complexity, risk),
                "{task}: {got:?}"
            );
            assert!(got.reasons.len() >= 3);
        }
    }

    #[test]
    fn sensitive_changes_are_high_risk_but_lookalike_words_are_not() {
        assert_eq!(
            classify("Add password reset to authentication", false).risk,
            Level::High
        );
        assert_eq!(
            classify("Show who authored each post", false).risk,
            Level::Low
        );
        for polite in [
            "What we need: rotate the password hashing",
            "Why not review the payment code and fix it?",
        ] {
            let got = classify(polite, false);
            assert_eq!(got.risk, Level::High, "{got:?}");
            assert!(got.kind != TaskKind::Question && got.kind != TaskKind::Review);
        }
        assert_eq!(classify("What does auth do?", true).risk, Level::Low);
    }

    #[test]
    fn length_does_not_matter_but_the_repository_does() {
        let task = "Fix the rounding in the cart";
        let long = format!("{task}. {}", "This is how it shows. ".repeat(80));
        assert_eq!(
            classify(task, false).complexity,
            classify(&long, false).complexity
        );

        let one = Facts {
            files: 50,
            code_files: 40,
            named: vec!["src/cart.ts".into()],
            checks: Some(true),
            ..Default::default()
        };
        let a = assess(task, &one, None, None);
        assert_eq!((a.complexity, a.risk), (Level::Low, Level::Low), "{a:?}");
        assert!(a.confidence > classify(task, false).confidence);

        let sensitive = Facts {
            named: vec!["src/auth/session.ts".into()],
            ..one.clone()
        };
        assert_eq!(assess(task, &sensitive, None, None).risk, Level::High);
        let everywhere = Facts {
            named: ["a/x.ts", "b/x.ts", "c/x.ts", "d/x.ts"]
                .map(String::from)
                .to_vec(),
            ..one.clone()
        };
        assert_eq!(
            assess(task, &everywhere, None, None).complexity,
            Level::High
        );
        let untested = Facts {
            checks: None,
            ..one
        };
        assert_eq!(assess(task, &untested, None, None).risk, Level::Medium);
    }

    #[test]
    fn the_users_own_judgement_wins() {
        let a = assess(
            "Redesign authentication",
            &Facts::default(),
            Some(Level::Low),
            Some(Level::Low),
        );
        assert_eq!((a.complexity, a.risk), (Level::Low, Level::Low));
        assert!(a.reasons.iter().any(|r| r == "risk low: set by you"));
    }
}
