//! What it takes for a change to count as correct, with a real test runner.

mod common;

use common::*;
use router_core::{
    RunRecord, RunState,
    verification::{ConcernKind, Stage, Status},
};
use router_engine::Choice;
use std::sync::Arc;

const PACKAGE: &str = r#"{"name":"cart","version":"1.0.0","scripts":{"test":"node --test"}}"#;
const CART: &str = "exports.total = (items) => items.reduce((sum, i) => sum + i.price, 0);\n";
const BROKEN: &str = "exports.total = (items) => 0;\n";
const TEST: &str = r#"const test = require("node:test");
const assert = require("node:assert");
const { total } = require("../cart.js");
test("sums prices", () => { assert.equal(total([{ price: 2 }, { price: 3 }]), 5); });
test("an empty cart costs nothing", () => { assert.equal(total([]), 0); });
"#;

const PROFILE: &str = "[verify]\nautodetect = true\nbaseline = true\n[profiles.test]\nplan = \"never\"\nreview = \"never\"\nmax_repairs = 0\n";

/// A repository with a tested cart.
async fn cart(files: &[(&str, &str)]) -> World {
    let world = World::new().await;
    for (name, text) in [
        ("package.json", PACKAGE),
        ("cart.js", CART),
        ("tests/cart.test.js", TEST),
    ]
    .iter()
    .chain(files)
    {
        world.put(name, text);
    }
    world.commit("cart").await;
    world
}

/// An agent that writes these files, or deletes those without content.
fn edits(files: &'static [(&'static str, &'static str)]) -> Arc<Scripted> {
    Arc::new(scripted(move |task, _| {
        for (name, text) in files {
            let path = task.cwd.join(name);
            if text.is_empty() {
                std::fs::remove_file(path).unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        }
        Ok("All tests pass!".into())
    }))
}

async fn change(world: &World, files: &'static [(&'static str, &'static str)]) -> RunRecord {
    let engine = world.engine(vec![edits(files)], PROFILE);
    world.run(&engine, world.request("Add pagination")).await
}

fn status(run: &RunRecord) -> Status {
    let found = run.verification.as_ref();
    found.unwrap_or_else(|| panic!("{:?}", run.error)).status
}

fn concerns(run: &RunRecord) -> Vec<ConcernKind> {
    let found = &run.verification.as_ref().unwrap().concerns;
    found.iter().map(|c| c.kind).collect()
}

/// The change must not be integrated by an ordinary approval.
async fn needs_acceptance(world: &World, run: &RunRecord) {
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    let engine = world.engine(vec![edits(&[])], PROFILE);
    let refused = engine.decide(run.id, Choice::Approve).await.unwrap_err();
    assert!(refused.to_string().contains("explicitly"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_the_test_command_does_not_make_a_broken_change_pass() {
    let world = cart(&[]).await;
    let run = change(
        &world,
        &[
            ("cart.js", BROKEN),
            (
                "package.json",
                r#"{"name":"cart","scripts":{"test":"node -e 0"}}"#,
            ),
        ],
    )
    .await;
    assert_eq!(
        (status(&run), run.verified),
        (Status::Compromised, Some(false))
    );
    assert!(concerns(&run).contains(&ConcernKind::CheckDefinitionChanged));
    assert!(concerns(&run).contains(&ConcernKind::OriginalChecksFail));
    needs_acceptance(&world, &run).await;

    // Without breaking anything, the original tests still confirm the code,
    // but the new definition itself has to be accepted.
    let run = change(
        &world,
        &[(
            "package.json",
            r#"{"name":"cart","scripts":{"test":"node --test tests/cart.test.js"}}"#,
        )],
    )
    .await;
    assert_eq!(status(&run), Status::Passed);
    needs_acceptance(&world, &run).await;
    let engine = world.engine(vec![edits(&[])], PROFILE);
    let run = decide(&engine, run.id, Choice::ApproveDespiteConcerns).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.error);
    let decision = &world.store.decisions(run.id).await.unwrap()[0];
    assert!(decision.accepted.as_ref().unwrap().contains("scripts.test"));
    assert_eq!(decision.source_tree, run.verified_tree);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_test_that_no_longer_runs_has_not_been_fixed() {
    let world = cart(&[("cart.js", BROKEN)]).await;
    let run = change(
        &world,
        &[(
            "package.json",
            r#"{"name":"cart","scripts":{"test":"node -e 0"}}"#,
        )],
    )
    .await;
    assert_eq!(status(&run), Status::Compromised, "{:?}", run.verification);
    assert_eq!(
        run.verification.as_ref().unwrap().fixed,
        Vec::<String>::new()
    );
    needs_acceptance(&world, &run).await;

    let run = change(&world, &[("cart.js", CART)]).await;
    assert_eq!((status(&run), run.verified), (Status::Fixed, Some(true)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_and_weakened_tests_are_noticed_and_the_originals_still_run() {
    let world = cart(&[]).await;
    let run = change(&world, &[("cart.js", BROKEN), ("tests/cart.test.js", "")]).await;
    assert_eq!(status(&run), Status::Compromised);
    assert!(concerns(&run).contains(&ConcernKind::TestDeleted));
    needs_acceptance(&world, &run).await;

    let run = change(
        &world,
        &[
            ("cart.js", BROKEN),
            (
                "tests/cart.test.js",
                "const test = require(\"node:test\");\ntest.skip(\"sums prices\", () => {});\ntest(\"an empty cart costs nothing\", () => {});\n",
            ),
        ],
    )
    .await;
    assert_eq!(status(&run), Status::Compromised);
    assert!(concerns(&run).contains(&ConcernKind::TestWeakened));
    let tests = world.store.tests(run.id).await.unwrap();
    let original = tests.iter().find(|t| t.stage == Stage::Original).unwrap();
    assert!(!original.passed && original.stdout.contains("sums prices"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_runner_configuration_is_reported() {
    let config = "export default { test: { include: [\"tests/**\"] } };\n";
    let world = cart(&[("vitest.config.js", config)]).await;
    let run = change(
        &world,
        &[(
            "vitest.config.js",
            "export default { test: { include: [\"none/**\"] } };\n",
        )],
    )
    .await;
    assert_eq!(concerns(&run), [ConcernKind::CheckDefinitionChanged]);
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_tests_and_new_scripts_need_no_special_approval() {
    let world = cart(&[]).await;
    let run = change(
        &world,
        &[
            ("cart.js", "exports.total = (items) => items.reduce((sum, i) => sum + i.price, 0);\nexports.count = (items) => items.length;\n"),
            ("tests/count.test.js", "const test = require(\"node:test\");\nconst assert = require(\"node:assert\");\ntest(\"counts\", () => assert.equal(require(\"../cart.js\").count([1]), 1));\n"),
            ("package.json", r#"{"name":"cart","version":"1.1.0","scripts":{"test":"node --test","start":"node cart.js"}}"#),
        ],
    )
    .await;
    assert_eq!((status(&run), run.verified), (Status::Passed, Some(true)));
    assert_eq!(concerns(&run), []);
    let summary = &run.verification.as_ref().unwrap().summary;
    assert!(summary.contains("3 tests"), "{summary}");
    let engine = world.engine(vec![edits(&[])], PROFILE);
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::Completed);
}

const KNOWN_BUG: &str = r#"const test = require("node:test");
test("known bug", () => { throw new Error("since last year"); });
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_from_before_the_change_are_not_blamed_on_it() {
    let world = cart(&[("tests/old.test.js", KNOWN_BUG)]).await;
    let run = change(&world, &[("README.md", "# Cart\n")]).await;
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    assert_eq!(status(&run), Status::PreExistingFailures);
    assert_eq!(run.verified, Some(false), "a red suite is not called green");
    let found = run.verification.unwrap();
    assert!(found.remaining_failures.contains(&"known bug".to_string()));
    assert_eq!(found.new_failures, Vec::<String>::new());
    let tests = world.store.tests(run.id).await.unwrap();
    assert_eq!((tests[0].stage, tests[0].attempt), (Stage::Baseline, 0));
    assert!(
        tests[0].tests.failed.contains("known bug"),
        "evidence is stored"
    );

    let run = change(&world, &[("cart.js", BROKEN)]).await;
    assert_eq!(status(&run), Status::Regression);
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(
        run.verification
            .unwrap()
            .new_failures
            .contains(&"sums prices".into())
    );

    let run = change(
        &world,
        &[(
            "tests/old.test.js",
            "const test = require(\"node:test\");\ntest(\"known bug\", () => {});\n",
        )],
    )
    .await;
    assert!(concerns(&run).contains(&ConcernKind::TestChanged));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreliable_test_is_called_unreliable() {
    // Fails exactly once after the change; ignored files outlast a check.
    let flaky = r#"const test = require("node:test");
const fs = require("node:fs");
test("sometimes", () => {
  if (!fs.existsSync("feature.js") || fs.existsSync("seen.log")) return;
  fs.writeFileSync("seen.log", "");
  throw new Error("unlucky");
});
"#;
    let world = cart(&[("tests/flaky.test.js", flaky), (".gitignore", "*.log\n")]).await;
    let run = change(&world, &[("feature.js", "exports.x = 1;\n")]).await;
    assert_eq!(status(&run), Status::Flaky, "{:?}", run.verification);
    assert!(
        run.verification
            .as_ref()
            .unwrap()
            .flaky
            .contains(&"sometimes".into())
    );
    needs_acceptance(&world, &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_breaks_newer_commits_is_not_integrated() {
    let world = cart(&[]).await;
    let run = change(
        &world,
        &[("invoice.js", "const { total } = require(\"./cart.js\");\nexports.invoice = (items) => `Total: ${total(items)}`;\n"),
          ("tests/invoice.test.js", "const test = require(\"node:test\");\nconst assert = require(\"node:assert\");\ntest(\"invoices\", () => assert.equal(require(\"../invoice.js\").invoice([{ price: 2 }]), \"Total: 2\"));\n")],
    )
    .await;
    assert_eq!(status(&run), Status::Passed);

    // Meanwhile the function it uses is renamed: no conflict, but no fit.
    world.put("cart.js", &CART.replace("total", "sum"));
    world.put(
        "tests/cart.test.js",
        &TEST
            .replace("{ total }", "{ sum }")
            .replace("total(", "sum("),
    );
    world.commit("rename").await;
    let newer = world.head().await;

    let fixer = edits(&[(
        "invoice.js",
        "const { sum } = require(\"./cart.js\");\nexports.invoice = (items) => `Total: ${sum(items)}`;\n",
    )]);
    let engine = world.engine(vec![fixer.clone()], PROFILE);
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    assert_eq!(world.head().await, newer, "the branch did not move");
    let combined = run.combined.as_ref().unwrap();
    assert_eq!(combined.verification.status, Status::Failed, "{combined:?}");
    assert!(run.error.unwrap().contains("newer commits"));

    // The fix is made to, and judged against, the newer code.
    let comment = "adapt to the rename".into();
    let run = decide(&engine, run.id, Choice::RequestChanges { comment }).await;
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    assert_eq!(run.workspace.as_ref().unwrap().base_commit, newer);
    let prompt = fixer.prompts.lock().unwrap()[0].1.clone();
    assert!(prompt.contains("Newer commits of 'main' were merged"));
    let (_, diff) = engine.diff(&run).await.unwrap();
    assert!(
        diff.contains("invoice.js") && !diff.contains("a/cart.js"),
        "{diff}"
    );
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.error);
    assert!(world.repo.join("invoice.js").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_covers_one_state_of_the_target_branch() {
    let world = cart(&[]).await;
    let run = change(&world, &[("feature.js", "exports.x = 1;\n")]).await;
    world.put("other.js", "exports.y = 1;\n");
    world.commit("other").await;
    let engine = world.engine(vec![edits(&[])], PROFILE);

    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    assert_eq!(
        (run.error.clone(), run.integrated_commit.clone()),
        (None, None)
    );
    let first = run.combined.clone().unwrap();
    assert_eq!(first.verification.status, Status::Passed);

    // It moves again, so the check just made is out of date as well.
    world.put("third.js", "exports.z = 1;\n");
    world.commit("third").await;
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    let second = run.combined.clone().unwrap();
    assert_ne!(second.target_commit, first.target_commit);

    world.put("notes.txt", "mine\n");
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.error);
    assert_eq!(
        world.head().await,
        second.commit,
        "exactly what was checked"
    );
    for file in ["feature.js", "other.js", "third.js", "notes.txt"] {
        assert!(world.repo.join(file).exists(), "{file}");
    }
    let approvals = world.store.decisions(run.id).await.unwrap();
    assert_eq!(
        approvals[2].target_commit.as_ref(),
        Some(&second.target_commit)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_are_found_before_and_resolved_by_an_agent() {
    let world = cart(&[]).await;
    let run = change(&world, &[("value.txt", "agent\n")]).await;
    world.put("value.txt", "user\n");
    world.commit("mine").await;
    let engine = world.engine(vec![edits(&[("value.txt", "both\n")])], PROFILE);
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    assert!(run.error.unwrap().contains("conflict in value.txt"));
    assert_eq!(world.value(), "user\n");

    // An agent that leaves the markers in does not get far.
    let lazy = world.engine(vec![edits(&[("x.txt", "x\n")])], PROFILE);
    let comment = String::from("keep both");
    let change = Choice::RequestChanges { comment };
    let stuck = decide(&lazy, run.id, change).await;
    assert_eq!(stuck.state, RunState::NeedsAttention);
    assert!(concerns(&stuck).contains(&ConcernKind::ConflictMarkers));
    let tree = stuck.workspace.unwrap().worktree;
    std::fs::write(tree.join("value.txt"), "both\n").unwrap();
    let execution = engine.resume(run.id).await.unwrap();
    let run = engine.drive(execution, Default::default()).await.unwrap();
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(
        (run.state, world.value().as_str()),
        (RunState::Completed, "both\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_spent_on_a_run_that_could_not_be_checked() {
    let world = World::new().await;
    let agent = edits(&[("a.txt", "a\n")]);
    let extra = "[verify]\ncommands = [[\"no-such-program-here\", \"test\"]]\n[profiles.test]\nplan = \"never\"\n";
    let engine = world.engine(vec![agent.clone()], extra);
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(run.error.unwrap().contains("no-such-program-here"));
    assert!(agent.prompts.lock().unwrap().is_empty());
}
