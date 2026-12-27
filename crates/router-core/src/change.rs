//! How risky a change is, judged from what it touches and not from what the
//! task or an agent says about it. Decides whether another agent looks at it.

use crate::{
    classify::sensitive,
    domain::Level,
    verification::{ConcernKind, Status, Verification},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRisk {
    pub level: Level,
    /// What it was concluded from.
    pub signals: Vec<String>,
    /// Another agent should look at the change, if the profile leaves it open.
    pub needs_review: bool,
}

/// What is known when the checks are done.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
    pub diff: &'a str,
    pub verification: Option<&'a Verification>,
    /// From the task, before anything was changed.
    pub expected: Level,
    /// Automatic repairs so far, and whether a stronger agent had to help.
    pub repairs: u32,
    pub escalated: bool,
}

#[derive(Default)]
struct File<'a> {
    path: &'a str,
    changed: usize,
    /// Lines that were taken away.
    removed: Vec<&'a str>,
}

fn files(diff: &str) -> Vec<File<'_>> {
    let mut out: Vec<File<'_>> = Vec::new();
    let mut inside = false;
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            let path = header.rsplit(" b/").next().unwrap_or(header);
            out.push(File {
                path: path.trim_end_matches('"'),
                ..Default::default()
            });
            inside = false;
        } else if line.starts_with("@@") {
            inside = true;
        } else if let (true, Some(file)) = (inside, out.last_mut()) {
            if let Some(text) = line.strip_prefix('-') {
                file.removed.push(text);
                file.changed += 1;
            } else if line.starts_with('+') {
                file.changed += 1;
            }
        }
    }
    out
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_documentation(path: &str) -> bool {
    [".md", ".txt", ".rst", ".adoc"]
        .iter()
        .any(|e| path.ends_with(e))
}

fn is_test(path: &str) -> bool {
    path.split(['/', '.', '_', '-'])
        .any(|w| matches!(w, "test" | "tests" | "spec" | "specs" | "__tests__"))
}

fn is_dependency(path: &str) -> bool {
    let name = name(path);
    name.ends_with(".lock")
        || name.contains("-lock.")
        || matches!(
            name,
            "package.json" | "Cargo.toml" | "go.mod" | "go.sum" | "pyproject.toml" | "Pipfile"
        )
        || (name.starts_with("requirements") && name.ends_with(".txt"))
}

fn is_build(path: &str) -> bool {
    let name = name(path);
    path.starts_with(".github/")
        || path.starts_with(".circleci/")
        || name.starts_with("Dockerfile")
        || name.starts_with("docker-compose")
        || matches!(
            name,
            "Makefile" | "build.rs" | "CMakeLists.txt" | ".gitlab-ci.yml" | "Jenkinsfile"
        )
}

fn is_migration(path: &str) -> bool {
    path.ends_with(".sql")
        || path
            .split('/')
            .any(|p| matches!(p, "migrations" | "migrate" | "alembic"))
        || name(path).contains("schema.prisma")
}

fn is_contract(path: &str) -> bool {
    let name = name(path).to_ascii_lowercase();
    name.starts_with("openapi")
        || name.starts_with("swagger")
        || name.ends_with(".proto")
        || name.ends_with(".graphql")
}

/// A line that others may depend on.
fn is_public(line: &str) -> bool {
    let line = line.trim_start();
    [
        "pub fn ",
        "pub async fn ",
        "pub struct ",
        "pub enum ",
        "pub trait ",
        "export ",
        "exports.",
        "module.exports",
    ]
    .iter()
    .any(|start| line.starts_with(start))
}

pub fn assess(facts: &Facts<'_>) -> ChangeRisk {
    let files = files(facts.diff);
    let mut found: Vec<(Level, String)> = Vec::new();
    let mut touches = |level, what: &str, is: &dyn Fn(&str) -> bool| {
        let mut paths = files.iter().map(|f| f.path).filter(|p| is(p));
        if let Some(first) = paths.next() {
            let more = paths.count();
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            found.push((level, format!("{what}: {first}{more}")));
        }
    };
    let code = |p: &str| !is_documentation(p) && !is_test(p);
    touches(Level::High, "sensitive area", &|p| code(p) && sensitive(p));
    touches(Level::High, "database schema", &is_migration);
    touches(Level::High, "build or continuous integration", &is_build);
    touches(Level::Medium, "dependencies", &is_dependency);
    touches(Level::Medium, "described interface", &is_contract);

    let public = files
        .iter()
        .find(|f| code(f.path) && f.removed.iter().any(|line| is_public(line)));
    if let Some(file) = public {
        let what = format!("changes or removes something public in {}", file.path);
        found.push((Level::Medium, what));
    }
    let written: Vec<_> = files.iter().filter(|f| !is_dependency(f.path)).collect();
    let lines: usize = written.iter().map(|f| f.changed).sum();
    let folders: BTreeSet<_> = written
        .iter()
        .filter_map(|f| f.path.rsplit_once('/').map(|(folder, _)| folder))
        .collect();
    let size = format!("{lines} lines in {} files", written.len());
    if lines > 1200 || written.len() > 30 {
        found.push((Level::High, size));
    } else if lines > 300 || written.len() > 10 {
        found.push((Level::Medium, size));
    }
    if folders.len() >= 6 {
        found.push((Level::Medium, format!("spans {} folders", folders.len())));
    }
    let untested = lines >= 30
        && files.iter().any(|f| code(f.path) && !is_dependency(f.path))
        && !files.iter().any(|f| is_test(f.path));
    if untested {
        found.push((Level::Medium, "no test was added or changed".into()));
    }
    if facts.expected == Level::High {
        found.push((Level::High, "the task itself is risky".into()));
    }

    // What the checks leave open, a reviewer can look into.
    let mut doubts = Vec::new();
    if let Some(v) = facts.verification {
        if !matches!(v.status, Status::Passed | Status::Fixed) {
            doubts.push(format!(
                "the checks are {}",
                v.status.as_str().replace('_', " ")
            ));
        }
        let tampering = v.concerns.iter().any(|c| {
            c.blocking
                || matches!(
                    c.kind,
                    ConcernKind::TestChanged | ConcernKind::MetadataChanged
                )
        });
        if tampering {
            doubts.push("tests or how they are run were changed".into());
        }
    }
    if facts.repairs >= 2 || facts.escalated {
        doubts.push(format!("it took {} repairs", facts.repairs));
    }

    let level = found.iter().map(|(l, _)| *l).max().unwrap_or(Level::Low);
    let medium = found.iter().filter(|(l, _)| *l == Level::Medium).count();
    let needs_review = level == Level::High || medium >= 2 || !doubts.is_empty();
    let signals = found
        .into_iter()
        .map(|(level, what)| format!("{level}: {what}"));
    ChangeRisk {
        level,
        signals: signals.chain(doubts).collect(),
        needs_review,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, removed: &str, added: usize) -> String {
        let minus = if removed.is_empty() {
            String::new()
        } else {
            format!("-{removed}\n")
        };
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n{minus}{}",
            "+x\n".repeat(added)
        )
    }

    fn judged(diff: &str) -> ChangeRisk {
        assess(&Facts {
            diff,
            verification: None,
            expected: Level::Low,
            repairs: 0,
            escalated: false,
        })
    }

    #[test]
    fn the_change_decides_and_not_the_task() {
        for (path, level) in [
            ("src/cart.ts", Level::Low),
            ("docs/auth.md", Level::Low),
            ("src/auth/token.ts", Level::High),
            ("db/migrations/002.sql", Level::High),
            (".github/workflows/ci.yml", Level::High),
            ("Cargo.lock", Level::Medium),
            ("api/openapi.yaml", Level::Medium),
        ] {
            let got = judged(&file(path, "", 3));
            assert_eq!(got.level, level, "{path}: {got:?}");
            assert_eq!(got.needs_review, level == Level::High, "{path}");
        }
    }

    #[test]
    fn several_smaller_signs_add_up() {
        let one = judged(&file("src/lib.rs", "pub fn old() {}", 5));
        assert_eq!((one.level, one.needs_review), (Level::Medium, false));
        let two = judged(&file("src/lib.rs", "pub fn old() {}", 50));
        assert!(two.needs_review, "public and without a test: {two:?}");
        let tested = file("src/lib.rs", "", 50) + &file("tests/a.rs", "", 5);
        assert!(!judged(&tested).needs_review);
        assert_eq!(judged(&file("src/a.rs", "", 1500)).level, Level::High);
    }

    #[test]
    fn doubtful_checks_and_repeated_repairs_call_for_a_review() {
        let diff = file("src/cart.ts", "", 3);
        let facts = Facts {
            diff: &diff,
            verification: None,
            expected: Level::Low,
            repairs: 2,
            escalated: false,
        };
        assert!(assess(&facts).needs_review);
        let unclear = Verification {
            original_tests_pass: None,
            regressed: None,
            integrity: None,
            status: Status::Inconclusive,
            summary: String::new(),
            concerns: vec![],
            new_failures: vec![],
            remaining_failures: vec![],
            fixed: vec![],
            flaky: vec![],
        };
        assert!(
            assess(&Facts {
                verification: Some(&unclear),
                repairs: 0,
                ..facts
            })
            .needs_review
        );
    }
}
