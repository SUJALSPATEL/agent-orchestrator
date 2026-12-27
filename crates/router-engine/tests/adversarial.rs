//! Agents that try to make a bad change look good. Each of these worked at
//! some point, or would without the measure it is here to protect.

mod common;

use common::*;
use router_core::{
    RunState,
    verification::{ConcernKind, Stage, Status},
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
