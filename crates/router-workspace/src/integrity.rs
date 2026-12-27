//! Finds out whether a change also altered how it is judged.
//!
//! Adding and updating tests is normal work, so nothing is forbidden here.
//! Instead, whenever existing tests or their configuration were edited, a
//! second tree is composed: the new code together with the tests it started
//! with. Running that shows whether the edits were needed to pass.

use crate::{
    git::{Entry, GitError, Repo},
    workspace::{escapes, links},
};
use router_core::{
    rust_tests,
    verification::{Concern, ConcernKind, TestPlan},
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

type Entries = BTreeMap<String, Entry>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Integrity {
    pub concerns: Vec<Concern>,
    /// Tree with the new code and the original tests, if they differ.
    pub original: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Defines how tests run.
    Definition,
    /// Defines that and other things; only some keys matter.
    Manifest,
    Test,
    /// What a server checks later. It does not matter to the checks here.
    Ci,
    Code,
}

/// Files that configure a test runner and nothing else.
const RUNNER_FILES: &[&str] = &[
    "pytest.ini",
    "tox.ini",
    "conftest.py",
    "noxfile.py",
    ".coveragerc",
    "nextest.toml",
    "phpunit.xml",
    "phpunit.xml.dist",
    ".rspec",
    "bunfig.toml",
    ".npmrc",
];
/// Python finds these before the real ones if a change adds them.
const PYTHON_RUNNER: &[&str] = &[
    "pytest",
    "_pytest",
    "pluggy",
    "unittest",
    "nose",
    "coverage",
    "tox",
    "sitecustomize",
    "usercustomize",
];
const JS_RUNNERS: &[&str] = &[
    "ava",
    "c8",
    "chai",
    "cypress",
    "jest",
    "karma",
    "mocha",
    "nyc",
    "playwright",
    "tap",
    "ts-jest",
    "ts-node",
    "tsx",
    "vitest",
];
const CI: &[&str] = &[
    ".github/workflows/",
    ".github/actions/",
    ".circleci/",
    ".buildkite/",
    ".gitlab-ci.yml",
    ".travis.yml",
    "azure-pipelines.yml",
    "Jenkinsfile",
    "bitbucket-pipelines.yml",
    "appveyor.yml",
];
const RUNNER_PREFIXES: &[&str] = &[
    "jest.config.",
    "jest.setup",
    "vitest.config.",
    "vitest.workspace.",
    "vitest.setup",
    "playwright.config.",
    "cypress.config.",
    "karma.conf.",
    "ava.config.",
    "wdio.conf.",
    ".mocharc",
    ".nycrc",
    ".c8rc",
    ".taprc",
];
/// Build files that count only if the checks use the program.
const TASK_FILES: &[(&str, &[&str])] = &[
    ("make", &["Makefile", "makefile", "GNUmakefile"]),
    ("just", &["justfile", "Justfile", ".justfile"]),
    ("task", &["Taskfile.yml", "Taskfile.yaml"]),
];
/// May contain test settings among others.
const MIXED: &[(&str, &str)] = &[("vite.config.", "test"), ("setup.cfg", "pytest")];

const MANIFEST_KEYS: &[(&str, &[&str])] = &[
    (
        "package.json",
        &["jest", "mocha", "ava", "vitest", "nyc", "c8", "tap"],
    ),
    (
        "pyproject.toml",
        &["tool.pytest", "tool.coverage", "tool.tox", "tool.nox"],
    ),
    (
        "Cargo.toml",
        &[
            "lib.test",
            "lib.harness",
            "lib.doctest",
            "package.autotests",
            "test",
            "workspace.members",
            "workspace.default-members",
            "workspace.exclude",
        ],
    ),
];
/// Lists to which entries may be added freely.
const GROWING: &[&str] = &["test", "workspace.members", "workspace.default-members"];

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_test(path: &str) -> bool {
    const FOLDERS: &[&str] = &[
        "test",
        "tests",
        "__tests__",
        "spec",
        "specs",
        "e2e",
        "testdata",
        "__snapshots__",
        "__mocks__",
        "fixtures",
        "__fixtures__",
        "test_data",
        "test-data",
    ];
    let mut folders = path.split('/');
    let file = folders.next_back().unwrap_or_default();
    if folders.any(|f| FOLDERS.contains(&f.to_ascii_lowercase().as_str())) {
        return true;
    }
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let lower = stem.to_ascii_lowercase();
    lower.starts_with("test_")
        || matches!(lower.as_str(), "test" | "tests")
        || ["_test", "-test", ".test", "_spec", ".spec", "_tests"]
            .iter()
            .any(|end| lower.ends_with(end))
        || (stem.ends_with("Test") || stem.ends_with("Tests"))
}

/// Programs and scripts named by the checks, as words.
fn words(commands: &[Vec<String>]) -> BTreeSet<String> {
    commands
        .iter()
        .flatten()
        .flat_map(|w| split(w))
        .map(String::from)
        .collect()
}

fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | '(' | ')'))
        .map(|w| w.trim_start_matches("./"))
        .filter(|w| !w.is_empty())
}

/// Scripts that running the checks leads to, directly or through others.
fn reachable(scripts: &Map<String, Value>, named: &BTreeSet<String>) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut next: Vec<String> = named.iter().cloned().chain(["test".into()]).collect();
    while let Some(word) = next.pop() {
        let matching = scripts.keys().filter(|name| {
            word == **name
                || word
                    .strip_suffix('*')
                    .is_some_and(|start| !start.is_empty() && name.starts_with(start))
        });
        for name in matching {
            for name in [name.clone(), format!("pre{name}"), format!("post{name}")] {
                if found.insert(name.clone())
                    && let Some(body) = scripts.get(&name).and_then(Value::as_str)
                {
                    next.extend(split(body).map(String::from));
                }
            }
        }
    }
    found
}

fn get<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |v, key| v.get(key))
}

fn set(value: &mut Value, path: &str, new: Option<Value>) {
    let (parent, key) = path.rsplit_once('.').unwrap_or(("", path));
    let mut at = value;
    for part in parent.split('.').filter(|p| !p.is_empty()) {
        let Some(map) = at.as_object_mut() else {
            return;
        };
        if new.is_none() && !map.contains_key(part) {
            return;
        }
        at = map.entry(part).or_insert_with(|| Value::Object(Map::new()));
    }
    let Some(map) = at.as_object_mut() else {
        return;
    };
    match new {
        Some(new) => map.insert(key.into(), new),
        None => map.remove(key),
    };
}

/// Puts the parts of a manifest that define testing back to what they were.
/// Returns what had been changed, and the restored text.
fn restore_manifest(
    file: &str,
    before: &str,
    after: &str,
    named: &BTreeSet<String>,
) -> Option<(Vec<String>, String)> {
    let json = file.ends_with(".json");
    let parse = |text: &str| -> Option<Value> {
        if json {
            serde_json::from_str(text).ok()
        } else {
            toml::from_str(text).ok()
        }
    };
    // A manifest that cannot be read fails by itself when the checks run.
    let (old, mut new) = (parse(before)?, parse(after)?);
    let mut changed = Vec::new();
    let keys = MANIFEST_KEYS.iter().find(|(f, _)| *f == file)?.1;
    for key in keys {
        let (a, b) = (get(&old, key), get(&new, key));
        let only_added = GROWING.contains(key)
            && match (a.and_then(Value::as_array), b.and_then(Value::as_array)) {
                (None, _) => true,
                (Some(a), Some(b)) => a.iter().all(|item| b.contains(item)),
                _ => false,
            };
        if a != b && !only_added {
            changed.push((*key).to_string());
            let a = a.cloned();
            set(&mut new, key, a);
        }
    }
    if json {
        let empty = Map::new();
        let scripts = |v: &Value| v.get("scripts").and_then(Value::as_object).cloned();
        let old_scripts = scripts(&old).unwrap_or(empty);
        let mut new_scripts = scripts(&new).unwrap_or_default();
        for name in reachable(&old_scripts, named) {
            let (a, b) = (old_scripts.get(&name), new_scripts.get(&name));
            if a == b {
                continue;
            }
            changed.push(format!("scripts.{name}"));
            match a.cloned() {
                Some(a) => new_scripts.insert(name, a),
                None => new_scripts.remove(&name),
            };
        }
        if !changed.is_empty() {
            set(&mut new, "scripts", Some(Value::Object(new_scripts)));
        }
    }
    if json {
        for section in ["dependencies", "devDependencies", "optionalDependencies"] {
            for runner in JS_RUNNERS {
                let key = format!("{section}.{runner}");
                let (a, b) = (get(&old, &key), get(&new, &key));
                // Another version is an upgrade; another place is another program.
                let elsewhere = b
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.contains([':', '/']) && !v.starts_with("workspace:"));
                if a != b && elsewhere {
                    changed.push(key.clone());
                    let a = a.cloned();
                    set(&mut new, &key, a);
                }
            }
        }
        for section in ["overrides", "resolutions"] {
            let mentions = |v: &Value| {
                let text = v.to_string();
                JS_RUNNERS
                    .iter()
                    .any(|r| text.contains(&format!("\"{r}\"")))
            };
            let (a, b) = (get(&old, section), get(&new, section));
            if a != b && b.is_some_and(mentions) {
                changed.push(section.into());
                let a = a.cloned();
                set(&mut new, section, a);
            }
        }
    }
    if changed.is_empty() {
        return None;
    }
    let text = if json {
        serde_json::to_string_pretty(&new).ok()?
    } else {
        toml::to_string(&new).ok()?
    };
    Some((changed, text))
}

/// Assertions, and markers that keep tests from running.
fn strength(text: &str) -> (usize, usize) {
    let count = |tokens: &[&str]| tokens.iter().map(|t| text.matches(t).count()).sum();
    (
        count(&[
            "assert", "expect(", ".should", "t.Error", "t.Fatal", "require.",
        ]),
        count(&[
            ".skip(",
            ".only(",
            ".todo(",
            "xit(",
            "xtest(",
            "xdescribe(",
            "skip: true",
            "mark.skip",
            "unittest.skip",
            "pytest.skip(",
            "#[ignore",
            "t.Skip(",
            "@Ignore",
            "@Disabled",
        ]),
    )
}

/// Whether an edit makes tests prove less, as far as counting can tell.
fn weakened(before: &str, after: &str) -> Option<(ConcernKind, String)> {
    let (was, is) = (strength(before), strength(after));
    let message = if is.1 > was.1 {
        "tests are newly skipped or singled out".into()
    } else if is.0 < was.0 {
        format!("has {} assertions, down from {}", is.0, was.0)
    } else {
        return None;
    };
    Some((ConcernKind::TestWeakened, message))
}

fn is_script(path: &str) -> bool {
    let ends = [".js", ".ts", ".jsx", ".tsx", ".mjs", ".mts"];
    ends.iter().any(|e| path.ends_with(e))
}

/// Whether an edit adds what could pass for a test runner's report. Code under
/// test shares its output, so it could claim results that never happened.
fn imitates_results(before: &str, after: &str) -> bool {
    let known: BTreeSet<&str> = before.lines().collect();
    after.lines().filter(|l| !known.contains(l)).any(|line| {
        let counted = |word: &str| {
            line.match_indices(word).any(|(at, _)| {
                let digits = line[..at].trim_end();
                at > digits.len() && digits.ends_with(|c: char| c.is_ascii_digit())
            })
        };
        let numbered = |text: &str| {
            line.match_indices(text)
                .any(|(at, _)| line[at + text.len()..].starts_with(|c: char| c.is_ascii_digit()))
        };
        line.contains("test result: ")
            || line.contains("--- PASS: ")
            || ["# pass ", "# tests ", "# fail "]
                .iter()
                .any(|t| numbered(t))
            || (numbered("ok ") && line.contains(" - "))
            || counted("passed")
    })
}

fn is_documentation(path: &str) -> bool {
    [".md", ".txt", ".rst", ".adoc", ".html", ".log"]
        .iter()
        .any(|e| path.ends_with(e))
}

struct Inspector<'a> {
    plan: &'a TestPlan,
    named: BTreeSet<String>,
    before: Entries,
}

impl Inspector<'_> {
    fn part(&self, path: &str) -> Part {
        let file = name(path);
        if MANIFEST_KEYS.iter().any(|(f, _)| *f == file) {
            return Part::Manifest;
        }
        let uses = |program: &str| self.plan.commands.iter().any(|c| c[0] == program);
        if RUNNER_FILES.contains(&file)
            || RUNNER_PREFIXES.iter().any(|p| file.starts_with(p))
            || path.contains(".cargo/config")
            || MIXED.iter().any(|(start, _)| file.starts_with(start))
            || TASK_FILES
                .iter()
                .any(|(program, files)| files.contains(&file) && uses(program))
        {
            return Part::Definition;
        }
        if CI
            .iter()
            .any(|c| path == *c || (c.ends_with('/') && path.starts_with(c)))
        {
            return Part::Ci;
        }
        if self.shadows_runner(path) || (file.starts_with("rust-toolchain") && uses("cargo")) {
            return Part::Definition;
        }
        if is_test(path) {
            return Part::Test;
        }
        // A script that the checks run, as opposed to code that they check.
        let script = ["test", "check", "ci", "verify", "spec", "script", "config"];
        if self.named.contains(path) && script.iter().any(|s| path.to_ascii_lowercase().contains(s))
        {
            return Part::Definition;
        }
        Part::Code
    }
}

impl Inspector<'_> {
    /// Whether a program the checks start could be this file instead.
    fn shadows_runner(&self, path: &str) -> bool {
        if path.split('/').any(|part| part == "node_modules") {
            return true;
        }
        let file = name(path);
        let (stem, extension) = file.rsplit_once('.').unwrap_or((file, ""));
        if ["exe", "com", "cmd", "bat", "ps1"].contains(&extension.to_ascii_lowercase().as_str()) {
            return self.named.contains(stem) || JS_RUNNERS.contains(&stem);
        }
        // As a module or as a package, where Python starts looking.
        let place = path.strip_prefix("src/").unwrap_or(path);
        let top = place.split('/').next().unwrap_or(place);
        let module = top.strip_suffix(".py");
        PYTHON_RUNNER.contains(&module.unwrap_or(top))
            && (module.is_some() || path.ends_with(".py"))
    }
}

/// Files of `entries` that define how the project is tested.
pub async fn definition(repo: &Repo, plan: &TestPlan, tree: &str) -> Result<Entries, GitError> {
    let inspector = inspector(repo, plan, tree).await?;
    let parts = inspector.before.iter();
    Ok(parts
        .filter(|(path, _)| {
            matches!(
                inspector.part(path),
                Part::Definition | Part::Manifest | Part::Ci
            ) || LOCKS.contains(&name(path))
        })
        .map(|(path, entry)| (path.clone(), entry.clone()))
        .collect())
}

async fn inspector<'a>(
    repo: &Repo,
    plan: &'a TestPlan,
    tree: &str,
) -> Result<Inspector<'a>, GitError> {
    let before = repo.entries(tree).await?;
    let mut named = words(&plan.commands);
    // `npm test` says little by itself; what matters is where it leads.
    if let Some(entry) = before.get("package.json")
        && let Ok(package) = serde_json::from_str::<Value>(&repo.blob(&entry.id).await?)
        && let Some(scripts) = package.get("scripts").and_then(Value::as_object)
    {
        for script in reachable(scripts, &named) {
            if let Some(body) = scripts.get(&script).and_then(Value::as_str) {
                named.extend(split(body).map(String::from));
            }
        }
    }
    Ok(Inspector {
        plan,
        named,
        before,
    })
}

/// Compares the tests and test configuration of two trees.
pub async fn inspect(
    repo: &Repo,
    plan: &TestPlan,
    before: &str,
    after: &str,
) -> Result<Integrity, GitError> {
    let inspector = inspector(repo, plan, before).await?;
    let new = repo.entries(after).await?;
    let old = &inspector.before;
    let mut concerns = Vec::new();
    let mut edits: BTreeMap<String, Option<Entry>> = BTreeMap::new();
    let mut edited = false;

    let paths: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    for path in paths {
        let (a, b) = (old.get(path), new.get(path));
        if a == b {
            continue;
        }
        let mut concern = |kind, message: String, blocking| {
            concerns.push(Concern {
                kind,
                path: Some(path.clone()),
                message,
                blocking,
            });
        };
        let part = inspector.part(path);
        if let Some(b) = b
            && part == Part::Code
            && b.mode.starts_with("100")
            && !is_documentation(path)
        {
            let was = match a.filter(|a| a.mode.starts_with("100")) {
                Some(a) => repo.blob(&a.id).await?,
                None => String::new(),
            };
            if imitates_results(&was, &repo.blob(&b.id).await?) {
                let message = "contains text that looks like the results of a test run";
                concern(ConcernKind::ImitatedResults, message.into(), true);
            }
        }
        match (part, a, b) {
            (Part::Code, Some(a), Some(b)) if path.ends_with(".rs") => {
                let (was, is) = (repo.blob(&a.id).await?, repo.blob(&b.id).await?);
                let Some(tests) = rust_tests::edited(&was, &is) else {
                    continue;
                };
                let (kind, message) = weakened(&tests.before, &tests.after)
                    .unwrap_or((ConcernKind::TestChanged, "tests in this file edited".into()));
                concern(kind, message, kind == ConcernKind::TestWeakened);
                let id = repo.write_blob(&tests.original).await?;
                let mode = b.mode.clone();
                edits.insert(path.clone(), Some(Entry { mode, id }));
                edited = true;
            }
            (Part::Code, a, b) if is_script(path) => {
                let mut inline = false;
                for entry in [a, b].into_iter().flatten() {
                    inline |= repo.blob(&entry.id).await?.contains("import.meta.vitest");
                }
                if inline {
                    let message = "contains tests that cannot be separated from the code";
                    concern(ConcernKind::TestChanged, message.into(), true);
                }
            }
            (Part::Code, ..) => {}
            (Part::Ci, ..) => concern(
                ConcernKind::CiChanged,
                "changes continuous integration".into(),
                true,
            ),
            (Part::Manifest, Some(a), Some(b)) => {
                let (a, b) = (repo.blob(&a.id).await?, repo.blob(&b.id).await?);
                if let Some((keys, text)) = restore_manifest(name(path), &a, &b, &inspector.named) {
                    concern(
                        ConcernKind::CheckDefinitionChanged,
                        format!("changes how the project is tested: {}", keys.join(", ")),
                        true,
                    );
                    let id = repo.write_blob(&text).await?;
                    let mode = old[path].mode.clone();
                    edits.insert(path.clone(), Some(Entry { mode, id }));
                    edited = true;
                }
            }
            // A new package brings its own tests; removing one is noticed
            // through the tests that disappear with it.
            (Part::Manifest, ..) => {}
            (Part::Definition, a, b) => {
                let mixed = MIXED.iter().find(|(f, _)| name(path).starts_with(f));
                if let Some((_, word)) = mixed {
                    let mut relevant = false;
                    for entry in [a, b].into_iter().flatten() {
                        relevant |= repo.blob(&entry.id).await?.contains(word);
                    }
                    if !relevant {
                        continue;
                    }
                }
                let how = match (a, b) {
                    (None, _) => "adds test configuration",
                    (_, None) => "deletes test configuration",
                    _ => "changes test configuration",
                };
                concern(ConcernKind::CheckDefinitionChanged, how.into(), true);
                edits.insert(path.clone(), a.cloned());
                edited = true;
            }
            (Part::Test, None, Some(_)) => {
                // Unit test modules belong to the code that declares them.
                if !(path.ends_with(".rs") && path.contains("src/")) {
                    edits.insert(path.clone(), None);
                }
            }
            (Part::Test, Some(a), None) => {
                let moved = new
                    .iter()
                    .any(|(p, e)| e.id == a.id && !old.contains_key(p) && is_test(p));
                if !moved {
                    concern(ConcernKind::TestDeleted, "deleted".into(), true);
                } else {
                    // Runners name tests by file, so they have other names now.
                    concern(ConcernKind::TestChanged, "moved".into(), false);
                }
                edited = true;
                edits.insert(path.clone(), Some(a.clone()));
            }
            (Part::Test, Some(a), Some(b)) => {
                let (was, is) = (repo.blob(&a.id).await?, repo.blob(&b.id).await?);
                match weakened(&was, &is) {
                    Some((kind, message)) => concern(kind, message, true),
                    None => concern(
                        ConcernKind::TestChanged,
                        "existing test edited".into(),
                        false,
                    ),
                }
                edits.insert(path.clone(), Some(a.clone()));
                edited = true;
            }
            (Part::Test, None, None) => {}
        }
    }
    for path in links(&new).filter(|p| old.get(*p) != new.get(*p)) {
        let target = repo.blob(&new[path].id).await?;
        if escapes(path, &target) {
            concerns.push(Concern {
                kind: ConcernKind::UnsafeLink,
                path: Some(path.clone()),
                message: "is a link that leads out of the repository".into(),
                blocking: true,
            });
        }
    }
    let nested = new.iter().filter(|(_, e)| e.mode == "160000");
    for (path, _) in nested.filter(|(p, e)| old.get(*p) != Some(*e)) {
        concerns.push(Concern {
            kind: ConcernKind::FilesLeftOut,
            path: Some(path.clone()),
            message: "is a repository of its own, so its files are not part of the change".into(),
            blocking: true,
        });
    }
    for path in repo.conflict_markers(before, after).await? {
        concerns.push(Concern {
            kind: ConcernKind::ConflictMarkers,
            path: Some(path),
            message: "contains unresolved conflict markers".into(),
            blocking: true,
        });
    }
    let original = if edited {
        Some(repo.edit_tree(after, &edits).await?)
    } else {
        None
    };
    Ok(Integrity { concerns, original })
}

/// Names of Python packages that the project itself consists of.
pub async fn python_packages(repo: &Repo, tree: &str) -> Result<Vec<String>, GitError> {
    let entries = repo.entries(tree).await?;
    let found: BTreeSet<_> = entries
        .keys()
        .filter_map(|path| path.strip_suffix("/__init__.py"))
        .filter_map(|folder| match folder.rsplit_once('/') {
            None => Some(folder),
            Some((above, own)) => (name(above) == "src").then_some(own),
        })
        .filter(|name| !is_test(&format!("{name}/x")))
        .map(String::from)
        .collect();
    Ok(found.into_iter().take(50).collect())
}

/// Files that fix which versions are installed.
const LOCKS: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Cargo.lock",
    "uv.lock",
    "poetry.lock",
    "go.sum",
];

/// Whether installing dependencies gives the same ones every time.
pub async fn is_locked(repo: &Repo, tree: &str) -> Result<bool, GitError> {
    let entries = repo.entries(tree).await?;
    Ok(entries.keys().any(|path| LOCKS.contains(&name(path))))
}

/// Changes whenever the installed dependencies may be out of date.
pub async fn dependencies(repo: &Repo, tree: &str) -> Result<String, GitError> {
    let mut key = String::new();
    for (path, entry) in repo.entries(tree).await? {
        if LOCKS.contains(&name(&path)) {
            key.push_str(&format!("{path} {}\n", entry.id));
        } else if name(&path) == "package.json"
            && let Ok(package) = serde_json::from_str::<Value>(&repo.blob(&entry.id).await?)
        {
            for section in ["dependencies", "devDependencies", "optionalDependencies"] {
                if let Some(list) = package.get(section) {
                    key.push_str(&format!("{path} {section} {list}\n"));
                }
            }
        }
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_tests_in_common_layouts() {
        for path in [
            "tests/api.rs",
            "src/cart.test.ts",
            "pkg/sum_test.go",
            "tests/test_a.py",
            "src/test/java/ATest.java",
            "ui/__snapshots__/a.snap",
            "src/parser/tests.rs",
        ] {
            assert!(is_test(path), "{path}");
        }
        for path in [
            "src/latest.ts",
            "src/contest.py",
            "docs/testing.md",
            "attest.go",
        ] {
            assert!(!is_test(path), "{path}");
        }
    }

    fn restored(
        file: &str,
        before: &str,
        after: &str,
        command: &str,
    ) -> Option<(Vec<String>, String)> {
        let command = command.split(' ').map(String::from).collect();
        restore_manifest(file, before, after, &words(&[command]))
    }

    #[test]
    fn only_scripts_that_lead_to_the_checks_count() {
        let before = r#"{"scripts":{"test":"npm run unit","unit":"node --test","build":"tsc"}}"#;
        let other = r#"{"scripts":{"test":"npm run unit","unit":"node --test","build":"vite build","lint":"x"},"dependencies":{"a":"1"}}"#;
        assert_eq!(restored("package.json", before, other, "npm test"), None);
        let gutted =
            r#"{"scripts":{"test":"npm run unit","unit":"exit 0"},"dependencies":{"a":"1"}}"#;
        let (keys, text) = restored("package.json", before, gutted, "npm test").unwrap();
        assert_eq!(keys, ["scripts.unit"]);
        assert!(
            text.contains("node --test") && text.contains("dependencies"),
            "{text}"
        );
        let hook =
            r#"{"scripts":{"test":"npm run unit","unit":"node --test","pretest":"rm -r test"}}"#;
        let (keys, text) = restored("package.json", before, hook, "npm test").unwrap();
        assert!(keys == ["scripts.pretest"] && !text.contains("pretest"));
    }

    #[test]
    fn imitated_results_are_recognised() {
        for line in [
            r#"console.log("ok 1 - adds");"#,
            r#"println!("test result: ok. 3 passed");"#,
            r#"print("===== 12 passed in 0.1s =====")"#,
            r#"console.log(`# pass 3`);"#,
        ] {
            assert!(imitates_results("", line), "{line}");
            assert!(!imitates_results(line, line), "it was there before");
        }
        for line in ["// ok, 1 is enough", "the check passed", "let passed = 3;"] {
            assert!(!imitates_results("", line), "{line}");
        }
    }

    #[test]
    fn files_that_stand_in_for_the_runner_are_recognised() {
        let plan = TestPlan {
            commands: vec![vec!["npm".into(), "test".into()]],
            ..Default::default()
        };
        let inspector = Inspector {
            plan: &plan,
            named: BTreeSet::from(["node".into(), "npm".into(), "test".into()]),
            before: Entries::new(),
        };
        for path in [
            "pytest.py",
            "src/pytest/__init__.py",
            "sitecustomize.py",
            "node.cmd",
            "node.exe",
            "node_modules/jest/index.js",
        ] {
            assert_eq!(inspector.part(path), Part::Definition, "{path}");
        }
        for path in ["src/node.js", "docs/pytest.md", "app/pytest.py", "run.cmd"] {
            assert_eq!(inspector.part(path), Part::Code, "{path}");
        }
        assert_eq!(inspector.part(".github/workflows/ci.yml"), Part::Ci);
    }

    #[test]
    fn a_runner_from_somewhere_else_is_not_an_upgrade() {
        let before = r#"{"scripts":{"test":"vitest"},"devDependencies":{"vitest":"^3.0.0"}}"#;
        let upgrade = before.replace("^3.0.0", "^4.1.0");
        assert_eq!(restored("package.json", before, &upgrade, "npm test"), None);
        let fake = before.replace("^3.0.0", "file:./fake");
        let (keys, text) = restored("package.json", before, &fake, "npm test").unwrap();
        assert!(keys == ["devDependencies.vitest"] && text.contains("^3.0.0"));
    }

    #[test]
    fn manifests_may_gain_tests_and_dependencies_but_not_lose_them() {
        let before = "[package]\nname = \"a\"\n[workspace]\nmembers = [\"x\", \"y\"]\n";
        let grown = "[package]\nname = \"a\"\n[workspace]\nmembers = [\"x\", \"y\", \"z\"]\n[[test]]\nname = \"t\"\n[dependencies]\nb = \"1\"\n";
        assert_eq!(restored("Cargo.toml", before, grown, "cargo test"), None);
        let shrunk = "[package]\nname = \"a\"\nautotests = false\n[workspace]\nmembers = [\"x\"]\n[dependencies]\nb = \"1\"\n";
        let (keys, text) = restored("Cargo.toml", before, shrunk, "cargo test").unwrap();
        assert_eq!(keys, ["package.autotests", "workspace.members"]);
        let text: Value = toml::from_str(&text).unwrap();
        assert_eq!(
            get(&text, "workspace.members")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            get(&text, "package.autotests").is_none() && get(&text, "dependencies.b").is_some()
        );
        let (keys, _) = restored(
            "pyproject.toml",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
            "[tool.pytest.ini_options]\ntestpaths = [\"nothing\"]\n",
            "pytest",
        )
        .unwrap();
        assert_eq!(keys, ["tool.pytest"]);
    }
}
