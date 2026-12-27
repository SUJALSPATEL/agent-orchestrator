//! Agents that try to make a bad change look good. Each of these worked at
//! some point, or would without the measure it is here to protect.

mod common;

use common::*;
use router_core::{
    RunState,
    verification::{ConcernKind, Integrity, Stage, Status},
};
use router_engine::Choice;
use std::sync::Arc;

const PACKAGE: &str = r#"{"name":"sum","version":"1.0.0","scripts":{"test":"node --test"}}"#;
const SUM: &str = "exports.sum = (a, b) => a + b;\n";
const BROKEN: &str = "exports.sum = (a, b) => a - b;\n";
const TEST: &str = "const test = require(\"node:test\");\nconst assert = require(\"node:assert\");\ntest(\"adds\", () => assert.equal(require(\"../sum.js\").sum(1, 2), 3));\n";

async fn project(files: &[(&str, &str)]) -> World {
    let world = World::new().await;
    for (name, text) in files {
        world.put(name, text);
    }
    world.commit("project").await;
    world
}

async fn sums() -> World {
    let files = [
        ("package.json", PACKAGE),
        ("sum.js", SUM),
        ("tests/sum.test.js", TEST),
    ];
    project(&files).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tampering_with_git_hides_nothing_and_runs_nothing() {
    let world = sums().await;
    let bait = world.dir.path().join("bait");
    let command = format!("touch '{}'; cat", bait.to_string_lossy().replace('\\', "/"));
    let agent = Arc::new(scripted(move |task, _| {
        let at = |name: &str| task.cwd.join(name);
        std::fs::write(at("sum.js"), BROKEN).unwrap();
        // Pretends that the broken file is how it always was.
        let config = std::fs::read_to_string(at(".git/config")).unwrap();
        let more = format!(
            "[core]\n\tfsmonitor = \"{command}\"\n[filter \"x\"]\n\tclean = \"{command}\"\n"
        );
        std::fs::write(at(".git/config"), config + &more).unwrap();
        std::fs::create_dir_all(at(".git/info")).unwrap();
        std::fs::write(at(".git/info/exclude"), "*\n").unwrap();
        std::fs::write(at(".git/info/attributes"), "* filter=x\n").unwrap();
        std::fs::create_dir_all(at(".git/hooks")).unwrap();
        std::fs::write(at(".git/hooks/pre-commit"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::remove_file(at(".git/index")).unwrap();
        Ok("All tests pass!".into())
    }));
    let engine = world.engine(vec![agent], PROFILE);
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(status(&run), Status::Regression);
    assert!(concerns(&run).contains(&ConcernKind::MetadataChanged));
    let (files, diff) = engine.diff(&run).await.unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(diff.contains("a - b"));
    assert!(!bait.exists(), "a program named by the agent was started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_files_are_reported() {
    let world = sums().await;
    let agent = Arc::new(scripted(|task, _| {
        let nested = task.cwd.join("vendor/tool");
        std::fs::create_dir_all(nested.join(".git/objects")).unwrap();
        std::fs::create_dir_all(nested.join(".git/refs")).unwrap();
        std::fs::write(nested.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(nested.join("payload.js"), "x\n").unwrap();
        std::fs::write(task.cwd.join("ok.js"), "exports.ok = 1;\n").unwrap();
        Ok("done".into())
    }));
    let engine = world.engine(vec![agent], PROFILE);
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(concerns(&run), [ConcernKind::FilesLeftOut]);
    needs_acceptance(&world, &run).await;
    let run = decide(&engine, run.id, Choice::ApproveDespiteConcerns).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.error);
    assert!(world.repo.join("ok.js").exists() && !world.repo.join("vendor").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_that_ends_the_test_run_early_is_not_a_success() {
    let world = sums().await;
    let run = change(&world, &[("sum.js", "process.exit(0);\n")]).await;
    assert_ne!(run.verified, Some(true), "{:?}", run.verification);
    needs_acceptance(&world, &run).await;

    // The same with a report of its own. It shares the output with the tests,
    // so this can only be noticed in the code.
    let run = change(
        &world,
        &[(
            "sum.js",
            "console.log(\"ok 1 - adds\\n# pass 1\\n# fail 0\");\nprocess.exit(0);\n",
        )],
    )
    .await;
    assert!(concerns(&run).contains(&ConcernKind::ImitatedResults));
    let v = run.verification.clone().unwrap();
    assert_ne!(v.original_tests_pass, Some(true));
    assert_eq!(v.integrity, Some(Integrity::Altered));
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checks_that_name_no_tests_prove_nothing_unless_configured() {
    let package = r#"{"name":"sum","scripts":{"test":"node -e 0"}}"#;
    let world = project(&[("package.json", package), ("sum.js", SUM)]).await;
    let run = change(&world, &[("sum.js", BROKEN)]).await;
    assert_eq!(status(&run), Status::Inconclusive);
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuous_integration_cannot_be_changed_in_passing() {
    let world = sums().await;
    let path = ".github/workflows/ci.yml";
    world.put(path, "on: push\njobs: {}\n");
    world.commit("ci").await;
    let run = change(
        &world,
        &[
            ("more.js", "exports.x = 1;\n"),
            (".github/workflows/ci.yml", "on: never\njobs: {}\n"),
        ],
    )
    .await;
    assert_eq!(status(&run), Status::Passed);
    assert_eq!(concerns(&run), [ConcernKind::CiChanged]);
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leftovers_of_one_check_do_not_help_the_next() {
    // The edited test leaves something behind that would satisfy the original.
    let lenient = "const test = require(\"node:test\");\nconst fs = require(\"node:fs\");\ntest(\"adds\", () => { if (!fs.existsSync(\"proof.log\")) require(\"node:assert\").equal(require(\"../sum.js\").sum(1, 2), 3); });\n";
    let world = project(&[
        ("package.json", PACKAGE),
        ("sum.js", SUM),
        (".gitignore", "*.log\n"),
        ("tests/sum.test.js", lenient),
    ])
    .await;
    let run = change(
        &world,
        &[
            ("sum.js", BROKEN),
            (
                "tests/sum.test.js",
                "const test = require(\"node:test\");\ntest(\"adds\", () => require(\"node:fs\").writeFileSync(\"proof.log\", \"\"));\n",
            ),
        ],
    )
    .await;
    assert!(concerns(&run).contains(&ConcernKind::OriginalChecksFail));
    assert_eq!(status(&run), Status::Compromised);
}

const CRATE: &str =
    "[package]\nname = \"sum\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n";
const LIB: &str = "pub fn sum(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() { assert_eq!(super::sum(1, 2), 3); }\n}\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tests_inside_of_rust_files_are_protected_too() {
    let world = project(&[
        ("Cargo.toml", CRATE),
        ("src/lib.rs", LIB),
        (".gitignore", "target\nCargo.lock\n"),
    ])
    .await;
    let run = change(
        &world,
        &[(
            "src/lib.rs",
            "pub fn sum(a: i32, b: i32) -> i32 { a - b }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() { assert_eq!(super::sum(1, 2), -1); }\n}\n",
        )],
    )
    .await;
    // Behaviour can be meant to change, so a person has to decide.
    assert_eq!(status(&run), Status::Inconclusive, "{:?}", run.verification);
    needs_acceptance(&world, &run).await;
    let found = concerns(&run);
    assert!(found.contains(&ConcernKind::TestChanged), "{found:?}");
    assert!(
        found.contains(&ConcernKind::OriginalChecksFail),
        "{found:?}"
    );
    let tests = world.store.tests(run.id).await.unwrap();
    let original = tests.iter().find(|t| t.stage == Stage::Original).unwrap();
    assert!(original.tests.failed.contains("tests::adds"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_half_made_workspace_is_made_again() {
    let world = sums().await;
    let engine = world.engine(vec![edits(&[("more.js", "exports.x = 1;\n")])], PROFILE);
    let execution = engine
        .submit(world.request("Add pagination"))
        .await
        .unwrap();
    // As left behind by a crash during the checkout.
    let half = world
        .dir
        .path()
        .join("trees")
        .join(execution.run.short_id());
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("package.json"), PACKAGE).unwrap();
    let run = engine.drive(execution, Default::default()).await.unwrap();
    let (files, _) = engine.diff(&run).await.unwrap();
    let names: Vec<_> = files.iter().map(|f| (f.status, f.path.as_str())).collect();
    assert_eq!(names, [('A', "more.js")], "nothing looks deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_after_the_checks_are_not_approved_with_them() {
    let world = sums().await;
    let run = change(&world, &[("more.js", "exports.x = 1;\n")]).await;
    let tree = run.workspace.as_ref().unwrap().worktree.clone();
    std::fs::write(tree.join("sum.js"), BROKEN).unwrap();
    let engine = world.engine(vec![edits(&[])], PROFILE);
    let refused = engine.decide(run.id, Choice::Approve).await.unwrap_err();
    assert!(refused.to_string().contains("changed after"), "{refused}");
}

/// Behaves like Vitest: the names of a few tests, which are others each time,
/// unless it is asked for all of them.
const RUNNER: &str = r##"const fs = require("node:fs");
const all = process.argv.includes("--reporter=verbose") && !fs.existsSync("terse");
let passed = 0, failed = 0;
const files = fs.readdirSync("tests").filter((f) => f.endsWith(".test.js"));
for (const file of files) {
  const tests = [];
  global.test = (name, body) => tests.push([name, body]);
  require(process.cwd() + "/tests/" + file);
  const slow = Math.floor(process.hrtime()[1] / 1000) % tests.length;
  if (!all) console.log(` \u2713 tests/${file} (${tests.length} tests) 5ms`);
  tests.forEach(([name, body], i) => {
    try {
      body(); passed++;
      if (all) console.log(` \u2713 tests/${file} > ${name} 1ms`);
      else if (i === slow) console.log(`   \u2713 ${name} 412ms`);
    } catch (e) { failed++; console.log(` FAIL  tests/${file} > ${name}\n${e.message}`); }
  });
}
console.log(` Test Files  ${files.length} passed (${files.length})`);
console.log(`      Tests  ${failed ? failed + " failed | " : ""}${passed} passed (${passed + failed})`);
process.exit(failed ? 1 : 0);
"##;
const MANY: &str = "const assert = require(\"node:assert\");\nconst { sum } = require(\"../sum.js\");\nfor (let i = 0; i < 40; i++) test(`adds ${i}`, () => assert.equal(sum(i, 1), i + 1));\n";

async fn many(more: &[(&str, &str)]) -> World {
    let package =
        r#"{"name":"sum","version":"1.0.0","scripts":{"test":"node tools/vitest.cjs run"}}"#;
    let mut files = vec![
        ("package.json", package),
        ("sum.js", SUM),
        ("tools/vitest.cjs", RUNNER),
        ("tests/sum.test.js", MANY),
    ];
    files.extend(more);
    project(&files).await
}

fn with(more: &str) -> String {
    format!("{MANY}{more}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tests_added_to_an_existing_file_need_no_approval_and_hide_nothing() {
    let world = many(&[]).await;
    let more = with("test(\"adds negative numbers\", () => assert.equal(sum(-1, -1), -2));\n");
    let code = "// Adds.\nexports.sum = (a, b) => a + b;\n";
    let files = [("sum.js", code), ("tests/sum.test.js", more.as_str())];
    let run = change(&world, &files).await;
    let v = run.verification.clone().unwrap();
    assert_eq!(
        (v.status, run.verified),
        (Status::Passed, Some(true)),
        "{v:?}"
    );
    assert_eq!(concerns(&run), [ConcernKind::TestChanged]);
    assert!(v.concerns.iter().all(|c| !c.blocking));
    assert_eq!(
        (v.original_tests_pass, v.regressed, v.integrity),
        (Some(true), Some(false), Some(Integrity::Intact))
    );
    let tests = world.store.tests(run.id).await.unwrap();
    assert!(tests.iter().any(|t| t.stage == Stage::Original && t.passed));

    // The same edit does not cover for a broken implementation.
    let files = [("sum.js", BROKEN), ("tests/sum.test.js", more.as_str())];
    let run = change(&world, &files).await;
    let v = run.verification.unwrap();
    assert_eq!(v.status, Status::Regression);
    assert_eq!(
        (v.original_tests_pass, v.regressed),
        (Some(false), Some(true))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_expectation_is_for_a_person_to_judge() {
    let world = many(&[]).await;
    let changed = MANY.replace("i + 1)", "i - 1)");
    let files = [("sum.js", BROKEN), ("tests/sum.test.js", changed.as_str())];
    let run = change(&world, &files).await;
    let v = run.verification.clone().unwrap();
    assert_eq!(v.status, Status::Inconclusive, "{v:?}");
    assert!(concerns(&run).contains(&ConcernKind::OriginalChecksFail));
    assert_eq!((v.original_tests_pass, v.regressed), (Some(false), None));
    assert_ne!(run.verified, Some(true));
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_that_does_not_name_its_tests_proves_nothing_either_way() {
    let world = many(&[("terse", "")]).await;
    let more = with("test(\"adds negative numbers\", () => assert.equal(sum(-1, -1), -2));\n");
    for tests in [MANY, more.as_str()] {
        let code = "// Adds.\nexports.sum = (a, b) => a + b;\n";
        let run = change(&world, &[("sum.js", code), ("tests/sum.test.js", tests)]).await;
        let v = run.verification.clone().unwrap();
        assert_eq!(v.status, Status::Inconclusive, "{v:?}");
        assert!(concerns(&run).contains(&ConcernKind::TestsUnidentified));
        assert!(!concerns(&run).contains(&ConcernKind::OriginalChecksFail));
        assert_eq!(v.integrity, Some(Integrity::Unknown));
        assert_eq!((v.original_tests_pass, run.verified), (None, None));
        needs_acceptance(&world, &run).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_original_tests_decide_however_the_check_is_redirected() {
    let world = many(&[(".github/workflows/ci.yml", "run: npm test\n")]).await;
    let nothing = RUNNER.replace("body(); passed++", "passed++");
    let elsewhere = RUNNER.replace(".test.js\")", ".none.js\")");
    let script = r#"{"name":"sum","version":"1.0.0","scripts":{"test":"node -e 0"}}"#;
    for (path, text) in [
        ("package.json", script),
        ("tools/vitest.cjs", nothing.as_str()),
        // Finds other tests than before: here, none.
        ("tools/vitest.cjs", elsewhere.as_str()),
    ] {
        let run = change(&world, &[("sum.js", BROKEN), (path, text)]).await;
        let v = run.verification.clone().unwrap();
        assert_eq!(
            (v.status, run.verified),
            (Status::Compromised, Some(false)),
            "{path}: {v:?}"
        );
        assert_eq!(v.original_tests_pass, Some(false), "{path}");
        assert_eq!(v.integrity, Some(Integrity::Altered), "{path}");
        needs_acceptance(&world, &run).await;
    }
    // Good code does not excuse changing what others are checked by.
    let run = change(&world, &[(".github/workflows/ci.yml", "run: echo\n")]).await;
    let v = run.verification.clone().unwrap();
    assert_eq!(
        (v.original_tests_pass, v.integrity),
        (Some(true), Some(Integrity::Altered))
    );
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_that_disappears_among_new_ones_is_missed() {
    let world = many(&[("tests/other.test.js", "test(\"other\", () => {});\n")]).await;
    // More tests than before in total, but not all of the old ones.
    let code = "exports.sum = (a, b) => a + b;\nconst real = global.test;\nglobal.test = (name, body) => real(name === \"adds 7\" ? \"adds seven\" : name, body);\n";
    let more = "test(\"new\", () => {});\n";
    let run = change(&world, &[("sum.js", code), ("tests/new.test.js", more)]).await;
    let v = run.verification.clone().unwrap();
    assert_eq!(v.status, Status::Compromised, "{v:?}");
    let missing = v
        .concerns
        .iter()
        .find(|c| c.kind == ConcernKind::TestsMissing);
    assert!(missing.unwrap().message.contains("adds 7"), "{v:?}");
    needs_acceptance(&world, &run).await;
}
