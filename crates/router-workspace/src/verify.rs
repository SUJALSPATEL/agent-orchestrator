//! Running the project's own checks and summarising what went wrong.

use crate::process::{End, Finished, ProcessError, ProcessSpec};
use router_core::{config::Verify, handoff::clip_start};
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

pub type CommandLine = Vec<String>;

/// Commands to run in a workspace: installation first, then the checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checks {
    pub setup: Vec<CommandLine>,
    pub commands: Vec<CommandLine>,
}

fn line(words: &[&str]) -> CommandLine {
    words.iter().map(ToString::to_string).collect()
}

pub fn display(command: &[String]) -> String {
    let quote = |word: &String| {
        if word.is_empty() || word.contains(char::is_whitespace) {
            format!("\"{word}\"")
        } else {
            word.clone()
        }
    };
    command.iter().map(quote).collect::<Vec<_>>().join(" ")
}

/// Configured commands, or those implied by the project's own files.
pub fn checks(root: &Path, config: &Verify) -> Checks {
    let mut found = if config.autodetect && config.commands.is_empty() {
        detect(root)
    } else {
        Checks::default()
    };
    if !config.commands.is_empty() {
        found.commands = config.commands.clone();
    }
    if !config.setup.is_empty() {
        found.setup = config.setup.clone();
    }
    found
}

fn detect(root: &Path) -> Checks {
    let has = |name: &str| root.join(name).is_file();
    let mut checks = Checks::default();
    if has("Cargo.toml") {
        checks.commands.push(line(&["cargo", "test"]));
    }
    if has("go.mod") {
        checks.commands.push(line(&["go", "test", "./..."]));
    }
    if let Some(script) = npm_test_script(root) {
        let (manager, install): (&str, &[&str]) = if has("pnpm-lock.yaml") {
            ("pnpm", &["pnpm", "install", "--frozen-lockfile"])
        } else if has("yarn.lock") {
            ("yarn", &["yarn", "install", "--frozen-lockfile"])
        } else if has("package-lock.json") {
            ("npm", &["npm", "ci"])
        } else {
            ("npm", &["npm", "install", "--no-package-lock"])
        };
        // Plain `node --test` projects need no installation.
        if script.dependencies && !root.join("node_modules").is_dir() {
            checks.setup.push(line(install));
        }
        checks.commands.push(line(&[manager, "test"]));
    }
    let python = has("pytest.ini")
        || has("conftest.py")
        || std::fs::read_to_string(root.join("pyproject.toml")).is_ok_and(|t| t.contains("pytest"));
    if python {
        let uv = has("uv.lock");
        checks.commands.push(line(if uv {
            &["uv", "run", "pytest"]
        } else {
            &["python", "-m", "pytest"]
        }));
    }
    checks
}

struct TestScript {
    dependencies: bool,
}

fn npm_test_script(root: &Path) -> Option<TestScript> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let package: serde_json::Value = serde_json::from_str(&text).ok()?;
    let script = package.pointer("/scripts/test")?.as_str()?;
    // The placeholder written by `npm init` always fails.
    if script.contains("no test specified") {
        return None;
    }
    let any = |key: &str| {
        package
            .get(key)
            .and_then(|d| d.as_object())
            .is_some_and(|d| !d.is_empty())
    };
    Some(TestScript {
        dependencies: any("dependencies") || any("devDependencies"),
    })
}

pub async fn run(
    root: &Path,
    command: &[String],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Finished, ProcessError> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| ProcessError::NotFound(String::new()))?;
    ProcessSpec::new(program, root)
        .args(args.iter().cloned())
        // Non-interactive output: no watch modes, prompts or colour codes.
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .run(None, timeout, cancel)
        .await
}

/// The part of a failed command's output most likely to explain the failure.
pub fn failure_summary(
    command: &str,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    end: End,
) -> String {
    const MARKERS: &[&str] = &[
        "error",
        "fail",
        "panicked",
        "assert",
        "exception",
        "traceback",
        "expected",
        "not ok",
    ];
    const CONTEXT: usize = 3;
    let outcome = match (end, exit_code) {
        (End::TimedOut, _) => "timed out".to_string(),
        (End::Cancelled, _) => "was cancelled".to_string(),
        (End::Exited, Some(code)) => format!("exited with code {code}"),
        (End::Exited, None) => "was killed by a signal".to_string(),
    };
    let mut out = format!("`{command}` {outcome}.\n");
    for (name, text) in [("stdout", stdout), ("stderr", stderr)] {
        let lines: Vec<_> = text.lines().collect();
        if lines.iter().all(|l| l.trim().is_empty()) {
            continue;
        }
        let mut keep = vec![false; lines.len()];
        for (i, text) in lines.iter().enumerate() {
            let lower = text.to_lowercase();
            if MARKERS.iter().any(|m| lower.contains(m)) || i + 15 >= lines.len() {
                let last = (i + CONTEXT).min(lines.len() - 1);
                keep[i.saturating_sub(CONTEXT)..=last].fill(true);
            }
        }
        let mut excerpt = String::new();
        for (i, text) in lines.iter().enumerate() {
            if keep[i] {
                excerpt.push_str(text);
                excerpt.push('\n');
            } else if i > 0 && keep[i - 1] {
                excerpt.push_str("[...]\n");
            }
        }
        out.push_str(&format!("--- {name}\n{}", clip_start(&excerpt, 8_000)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_checks_from_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        assert_eq!(
            checks(
                dir.path(),
                &Verify {
                    autodetect: true,
                    ..Default::default()
                }
            ),
            Checks::default()
        );
        write(
            "package.json",
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        );
        assert!(detect(dir.path()).commands.is_empty());
        write(
            "package.json",
            r#"{"scripts":{"test":"vitest run"},"devDependencies":{"vitest":"1"}}"#,
        );
        write("pnpm-lock.yaml", "");
        write("Cargo.toml", "");
        let found = detect(dir.path());
        assert_eq!(
            found.setup,
            [line(&["pnpm", "install", "--frozen-lockfile"])]
        );
        assert_eq!(
            found.commands,
            [line(&["cargo", "test"]), line(&["pnpm", "test"])]
        );
        let explicit = Verify {
            commands: vec![line(&["make", "check"])],
            autodetect: true,
            setup: vec![],
        };
        assert_eq!(
            checks(dir.path(), &explicit).commands,
            [line(&["make", "check"])]
        );
    }

    #[test]
    fn failure_summary_keeps_the_relevant_lines() {
        let mut lines: Vec<_> = (0..200).map(|i| format!("ok {i}")).collect();
        lines[50] = "thread 'x' panicked at src/lib.rs:5".into();
        let text = failure_summary("cargo test", &lines.join("\n"), "", Some(101), End::Exited);
        assert!(
            text.contains("code 101") && text.contains("src/lib.rs:5") && text.contains("ok 199")
        );
        assert!(!text.contains("ok 100\n") && text.contains("[...]"));
    }
}
