//! Keyword-based task assessment.
//!
//! Deliberately simple and explainable: no model call is needed to choose an
//! agent, and every conclusion carries the evidence it was based on.

use crate::domain::{Assessment, Level, TaskKind};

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

pub fn classify(task: &str) -> Assessment {
    let text = task.to_lowercase();
    let words = text.split_whitespace().count();
    let mut reasons = Vec::new();

    // The earliest keyword wins: "Fix the docs build" is a fix, not a docs task.
    let kind = KINDS
        .iter()
        .flat_map(|(kind, phrases)| {
            hits(&text, phrases)
                .into_iter()
                .map(|p| (text.find(p).unwrap_or(usize::MAX), *kind, p))
        })
        .min_by_key(|(at, _, _)| *at)
        .map(|(_, kind, phrase)| {
            reasons.push(format!("kind {kind}: mentions \"{phrase}\""));
            kind
        })
        .unwrap_or_else(|| {
            reasons.push("kind feature: no more specific keyword".into());
            TaskKind::Feature
        });

    let (high, medium) = (hits(&text, HIGH_RISK), hits(&text, MEDIUM_RISK));
    let read_only = matches!(kind, TaskKind::Question | TaskKind::Review);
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
    let complexity = if kind == TaskKind::Architecture || complex.len() >= 2 || words > 150 {
        Level::High
    } else if !complex.is_empty() || words > 40 {
        Level::Medium
    } else if !trivial.is_empty() || matches!(kind, TaskKind::Docs | TaskKind::Question) {
        Level::Low
    } else if words <= 6 && kind == TaskKind::Bugfix {
        // Too little detail to call it easy.
        Level::Medium
    } else if matches!(kind, TaskKind::Feature | TaskKind::Refactor) {
        Level::Medium
    } else {
        Level::Low
    };
    reasons.push(format!(
        "complexity {complexity}: {words} words{}{}",
        if complex.is_empty() {
            String::new()
        } else {
            format!(", mentions {}", complex.join(", "))
        },
        if trivial.is_empty() {
            String::new()
        } else {
            format!(", mentions {}", trivial.join(", "))
        },
    ));

    Assessment {
        kind,
        complexity,
        risk,
        reasons,
    }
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
            let got = classify(task);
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
            classify("Add password reset to authentication").risk,
            Level::High
        );
        assert_eq!(classify("Show who authored each post").risk, Level::Low);
    }
}
