//! Running the project's own checks and summarising what went wrong.

use crate::process::{End, Finished, ProcessError, ProcessSpec, environment, resolve};
use router_core::{
    config::Verify,
    handoff::{clip, clip_start},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};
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
    if let Ok(manifest) = std::fs::read_to_string(root.join("Cargo.toml")) {
        // All results, also those after the first failing test program.
        let mut command = line(&["cargo", "test", "--no-fail-fast"]);
        if manifest.lines().any(|l| l.trim() == "[workspace]") {
            command.push("--workspace".into());
        }
        checks.commands.push(command);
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
        if script.dependencies {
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
    let mut spec = ProcessSpec::new(program, root);
    let naming = naming(root, command);
    // Test names are read from the output; the caller stores less of it.
    spec.keep_output = 4 * 1024 * 1024;
    let paths = python_paths(root);
    if !paths.is_empty() {
        spec = spec.env("PYTHONPATH", &paths);
    }
    spec.args(args.iter().cloned().chain(naming))
        // Would let one check influence the next through cached bytecode.
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // Scripts on Windows would otherwise prefer a `node.cmd` that the
        // change adds to the real one.
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        // Non-interactive output: no watch modes, prompts or colour codes.
        .env("CI", "1")
        .env("NO_COLOR", "1")
        // Name every test, so that results can be compared one by one.
        .env("PYTEST_ADDOPTS", &pytest_options())
        .run(None, timeout, cancel)
        .await
}

/// What to append to `command` so that its test runner names every test. Those
/// that have no environment variable for this otherwise give numbers, or name
/// only slow tests, and then it cannot be told whether the same tests ran.
fn naming(root: &Path, command: &[String]) -> Vec<String> {
    let words: Vec<&str> = command.iter().map(String::as_str).collect();
    let own = |flag: Option<&str>| flag.map(String::from).into_iter().collect();
    let (manager, script) = match words[..] {
        [m @ ("npm" | "pnpm" | "yarn"), "test" | "t", ..] => (m, "test"),
        [m @ ("npm" | "pnpm" | "yarn"), "run" | "run-script", s, ..] => (m, s),
        _ => return own(verbose(&words)),
    };
    let text = std::fs::read_to_string(root.join("package.json")).unwrap_or_default();
    let package: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let body = package["scripts"][script].as_str().unwrap_or_default();
    // Only the last of several commands would get the option.
    if body.contains(['&', '|', ';', '<', '>', '\n', '$', '`']) {
        return vec![];
    }
    let all: Vec<_> = body
        .split_whitespace()
        .chain(words.iter().copied())
        .collect();
    let mut found: Vec<String> = own(verbose(&all));
    if !found.is_empty() && manager == "npm" && !words.contains(&"--") {
        found.insert(0, "--".into());
    }
    found
}

fn verbose(words: &[&str]) -> Option<&'static str> {
    let has = |flags: &[&str]| words.iter().any(|w| flags.iter().any(|f| w.starts_with(f)));
    let runs = |name: &str| {
        // "vitest", "npx vitest", "node node_modules/vitest/vitest.mjs".
        words.iter().take(3).any(|word| {
            let file = word.rsplit(['/', '\\']).next().unwrap_or(word);
            file.split('.').next() == Some(name)
        })
    };
    if runs("vitest") {
        let other = words.contains(&"bench") || words.contains(&"list");
        return (!other && !has(&["--reporter"])).then_some("--reporter=verbose");
    }
    if runs("jest") {
        return (!has(&["--verbose", "--reporters", "--json"])).then_some("--verbose");
    }
    let unittest = words.windows(2).any(|w| w == ["-m", "unittest"]);
    if (unittest && !has(&["-q", "--quiet"])) || words.starts_with(&["go", "test"]) {
        return (!has(&["-v", "--verbose", "-json", "-args"])).then_some("-v");
    }
    None
}

/// Puts the code being checked before any other copy of it. A package that is
/// installed in editable mode would otherwise be imported from the directory
/// it was installed from, which is the user's own.
fn python_paths(root: &Path) -> String {
    let project = ["pyproject.toml", "setup.py", "setup.cfg"];
    if !project.iter().any(|f| root.join(f).is_file()) {
        return String::new();
    }
    let own = [root.join("src"), root.to_path_buf()];
    let given = std::env::var_os("PYTHONPATH").unwrap_or_default();
    let all = own
        .into_iter()
        .filter(|p| p.is_dir())
        .chain(std::env::split_paths(&given));
    std::env::join_paths(all)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Which of these packages Python would import from outside of `root`.
/// Finds them only; nothing in them is executed.
pub async fn outside_packages(root: &Path, command: &[String], packages: &[String]) -> Vec<String> {
    const FIND: &str = "import sys, os, importlib.util as u\nroot = os.path.realpath(sys.argv[1])\nfor name in sys.argv[2:]:\n  try: spec = u.find_spec(name)\n  except Exception: continue\n  places = [spec.origin] if spec and spec.origin else list(getattr(spec, 'submodule_search_locations', None) or [])\n  for p in places[:1]:\n    p = os.path.realpath(p)\n    if os.path.normcase(p).find(os.path.normcase(root)) != 0: print(name + ' (' + p + ')')\n";
    let python: &[&str] = match command.first().map(String::as_str) {
        Some(p @ ("python" | "python3" | "py")) => &[p],
        Some("pytest") => &["python"],
        Some("uv") => &["uv", "run", "python"],
        _ => return vec![],
    };
    if packages.is_empty() {
        return vec![];
    }
    let mut line: Vec<String> = python.iter().map(ToString::to_string).collect();
    line.extend([
        "-c".into(),
        FIND.into(),
        root.to_string_lossy().into_owned(),
    ]);
    line.extend(packages.iter().cloned());
    let found = Box::pin(run(
        root,
        &line,
        Duration::from_secs(60),
        &CancellationToken::new(),
    ))
    .await;
    match found {
        Ok(done) if done.success() => done.stdout.lines().map(|l| l.trim().to_string()).collect(),
        _ => vec![],
    }
}

fn pytest_options() -> String {
    let own = std::env::var("PYTEST_ADDOPTS").unwrap_or_default();
    format!("{own} -rap").trim().to_string()
}

/// Error messages without paths and times, to recognise the same failure in
/// another directory or at another time. Other numbers stay: "1 of 10 failed"
/// is not the same as "7 of 10 failed".
pub fn signature(root: &Path, stdout: &str, stderr: &str) -> String {
    let native = root.to_string_lossy().to_string();
    let slashes = native.replace('\\', "/");
    let telling = ["error", "fail", "exception", "cannot", "not found"];
    let lines: Vec<_> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| {
            let line = line.to_ascii_lowercase();
            telling.iter().any(|word| line.contains(word))
        })
        .take(50)
        .map(|line| {
            let line = line.replace(&native, "").replace(&slashes, "");
            without_times(&line)
        })
        .collect::<Vec<String>>();
    clip(&lines.join("\n"), 4000)
}

/// Blanks durations, clock times, dates and addresses in memory.
fn without_times(line: &str) -> String {
    let changes = |word: &str| {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        let number = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == '.');
        let duration = ["ms", "s", "m", "ns", "us", "\u{b5}s"]
            .iter()
            .any(|unit| word.strip_suffix(unit).is_some_and(number));
        let digits = word.chars().filter(char::is_ascii_digit).count();
        let clock = digits >= 4
            && word.matches([':', '-']).count() >= 2
            && word
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ':' | '-' | '.' | 'T' | 'Z' | '+'));
        duration || clock || word.starts_with("0x")
    };
    let words = line.split(' ');
    let kept: Vec<_> = words.map(|w| if changes(w) { "~" } else { w }).collect();
    kept.join(" ")
}

/// Programs that are certain to do nothing else when asked for a version.
const KNOWN_PROGRAMS: &[&str] = &[
    "cargo", "npm", "pnpm", "yarn", "npx", "node", "bun", "deno", "go", "python", "python3", "py",
    "uv", "pytest", "tox", "make", "just", "dotnet", "mvn", "gradle", "ruby", "bundle", "php",
    "git",
];

/// What each well-known program used by the checks calls its version. Programs
/// that cannot be started are left out.
pub async fn versions(root: &Path, commands: &[CommandLine]) -> BTreeMap<String, String> {
    let programs: BTreeSet<_> = commands
        .iter()
        .filter_map(|c| c.first())
        .filter(|program| KNOWN_PROGRAMS.contains(&program.as_str()))
        .collect();
    let asked = programs.into_iter().map(|program| async move {
        let flag = if program == "go" {
            "version"
        } else {
            "--version"
        };
        let done = ProcessSpec::new(program, root)
            .args([flag])
            .run(None, Duration::from_secs(20), &CancellationToken::new())
            .await
            .ok()?;
        let line = done.stdout.lines().chain(done.stderr.lines()).next()?;
        Some((program.clone(), line.trim().chars().take(100).collect()))
    });
    futures_util::future::join_all(asked)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Everything outside of the repository that is known to influence `commands`:
/// programs, installed Python packages, the system and the environment. `None`
/// if something about it cannot be determined.
pub async fn surroundings(root: &Path, checks: &Checks) -> Option<String> {
    let mut out = format!("{} {}\n", std::env::consts::OS, std::env::consts::ARCH);
    let mut python: Option<CommandLine> = None;
    for command in checks.setup.iter().chain(&checks.commands) {
        let program = command.first()?;
        let path = resolve(program)?;
        let about = path.metadata().ok()?;
        out.push_str(&format!(
            "{} {} {:?}\n",
            path.display(),
            about.len(),
            about.modified().ok()?
        ));
        python = match program.as_str() {
            "python" | "python3" | "py" => Some(line(&[program])),
            "pytest" => Some(line(&["python"])),
            _ => python,
        };
    }
    let all: Vec<_> = checks
        .setup
        .iter()
        .chain(&checks.commands)
        .cloned()
        .collect();
    out.push_str(&format!("{:?}\n", versions(root, &all).await));
    if let Some(mut command) = python {
        // Not described by any file of the project.
        const PACKAGES: &str = "import importlib.metadata as m\nprint(sorted((d.metadata['Name'] or '', d.version) for d in m.distributions()))";
        command.extend(["-c".into(), PACKAGES.into()]);
        let limit = Duration::from_secs(30);
        let done = Box::pin(run(root, &command, limit, &CancellationToken::new())).await;
        out.push_str(&done.ok().filter(Finished::success)?.stdout);
    }
    for (name, value) in environment() {
        out.push_str(&format!("{name}={value}\n"));
    }
    Some(out)
}

/// Words of lines that may explain a failure.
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

fn is_telling(line: &str) -> bool {
    let line = line.to_lowercase();
    MARKERS.iter().any(|m| line.contains(m))
}

/// Replaces the middle of long runs of lines that differ in numbers only, such
/// as progress. Lines that may explain a failure have to be the same.
pub fn without_repetition(text: &str) -> String {
    const LEAST: usize = 5;
    let shape = |line: &str| -> String {
        if is_telling(line) {
            return line.trim_end().to_string();
        }
        let line = line.trim_end();
        let mut shape = String::with_capacity(line.len());
        for c in line.chars() {
            match c.is_ascii_digit() {
                true if shape.ends_with('#') => {}
                true => shape.push('#'),
                false => shape.push(c),
            }
        }
        shape
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    while start < lines.len() {
        let like = shape(lines[start]);
        let run = lines[start..].iter().take_while(|l| shape(l) == like);
        let end = start + run.count();
        let run = &lines[start..end];
        if run.len() >= LEAST {
            let left_out = run.len() - 2;
            let (first, last) = (run[0], run[run.len() - 1]);
            out.push_str(&format!(
                "{first}\n[{left_out} similar lines omitted]\n{last}\n"
            ));
        } else {
            run.iter().for_each(|line| {
                out.push_str(line);
                out.push('\n');
            });
        }
        start = end;
    }
    out
}

/// The part of a failed command's output most likely to explain the failure.
pub fn failure_summary(
    command: &str,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    end: End,
) -> String {
    const CONTEXT: usize = 3;
    let outcome = match (end, exit_code) {
        (End::TimedOut, _) => "timed out".to_string(),
        (End::Cancelled, _) => "was cancelled".to_string(),
        (End::Exited, Some(code)) => format!("exited with code {code}"),
        (End::Exited, None) => "was killed by a signal".to_string(),
    };
    let mut out = format!("`{command}` {outcome}.\n");
    for (name, text) in [("stdout", stdout), ("stderr", stderr)] {
        let text = without_repetition(text);
        let lines: Vec<_> = text.lines().collect();
        if lines.iter().all(|l| l.trim().is_empty()) {
            continue;
        }
        let mut keep = vec![false; lines.len()];
        for (i, text) in lines.iter().enumerate() {
            if is_telling(text) || i + 15 >= lines.len() {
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
    fn runners_are_asked_to_name_every_test() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = r#"{"scripts":{"test":"vitest run","unit":"jest --coverage","both":"tsc && vitest run","own":"vitest --reporter=dot","node":"node --test"}}"#;
        std::fs::write(dir.path().join("package.json"), scripts).unwrap();
        for (command, expected) in [
            (
                "node node_modules/vitest/vitest.mjs run",
                "--reporter=verbose",
            ),
            ("npx vitest run src/list.test.ts", "--reporter=verbose"),
            ("vitest run --reporter=json", ""),
            ("npm test", "-- --reporter=verbose"),
            ("npm test -- src", "--reporter=verbose"),
            ("pnpm test", "--reporter=verbose"),
            ("yarn run unit", "--verbose"),
            ("npm run both", ""),
            ("npm run own", ""),
            ("npm run node", ""),
            ("npm run absent", ""),
            ("npm install", ""),
            ("go test ./...", "-v"),
            ("go vet ./...", ""),
            ("python -m unittest discover -s tests", "-v"),
            ("python -m unittest -q", ""),
            ("python -m pytest", ""),
            ("cargo test --workspace", ""),
        ] {
            let words: Vec<_> = command.split(' ').map(String::from).collect();
            assert_eq!(naming(dir.path(), &words).join(" "), expected, "{command}");
        }
    }

    #[test]
    fn repetition_goes_and_evidence_stays() {
        let progress: Vec<_> = (0..200).map(|i| format!("compiling {i} of 200")).collect();
        let failures: Vec<_> = (0..6).map(|i| format!("FAILED case {i}")).collect();
        let text = [progress, failures.clone(), vec!["waiting".into(); 9]]
            .concat()
            .join("\n");
        let short = without_repetition(&text);
        assert!(short.starts_with("compiling 0 of 200\n[198 similar lines omitted]\n"));
        assert!(failures.iter().all(|f| short.contains(f)), "{short}");
        assert_eq!(short.matches("waiting").count(), 2);
        assert_eq!(without_repetition("a\nb\na\n"), "a\nb\na\n");
    }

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
            [
                line(&["cargo", "test", "--no-fail-fast"]),
                line(&["pnpm", "test"])
            ]
        );
        let explicit = Verify {
            commands: vec![line(&["make", "check"])],
            autodetect: true,
            ..Default::default()
        };
        assert_eq!(
            checks(dir.path(), &explicit).commands,
            [line(&["make", "check"])]
        );
    }

    #[test]
    fn a_signature_ignores_time_and_place_but_not_counts() {
        let sign = |root: &str, text: &str| signature(Path::new(root), text, "");
        let one = sign(
            "/a",
            "error in /a/x.c at 12:30:01\n1 of 10 checks failed in 1.25s",
        );
        assert_eq!(
            one,
            sign(
                "/b",
                "error in /b/x.c at 13:31:02\n1 of 10 checks failed in 0.9s"
            )
        );
        assert_ne!(
            one,
            sign(
                "/a",
                "error in /a/x.c at 12:30:01\n7 of 10 checks failed in 1.25s"
            )
        );
    }

    #[test]
    fn failure_summary_keeps_the_relevant_lines() {
        // Not only different numbers, which would count as repetition.
        let word = |i: usize| "x".repeat(i);
        let mut lines: Vec<_> = (0..200).map(|i| format!("ok {}", word(i))).collect();
        lines[50] = "thread 'x' panicked at src/lib.rs:5".into();
        let text = failure_summary("cargo test", &lines.join("\n"), "", Some(101), End::Exited);
        assert!(
            text.contains("code 101") && text.contains("src/lib.rs:5") && text.contains(&word(199))
        );
        assert!(!text.contains(&format!("ok {}\n", word(100))) && text.contains("[...]"));
    }
}
