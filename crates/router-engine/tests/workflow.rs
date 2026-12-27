//! Complete runs with scripted agents, a real repository, a real database and
//! real check processes.

mod common;

use common::*;
use router_agents::*;
use router_core::{
    Cost, EventKind, Role, RunState, handoff::Verdict, run::RunRequest, verification::Stage,
};
use router_engine::{Choice, EngineError};
use std::{
    path::Path,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_is_planned_checked_reviewed_and_integrated_only_after_approval() {
    let world = World::new().await;
    let (a, b) = (Arc::new(capable()), Arc::new(capable()));
    let full = "[profiles.test]\nplan = \"always\"\nreview = \"always\"\n";
    let engine = world.engine(vec![a.clone(), b.clone()], full);
    let run = world.run(&engine, world.request("Add pagination")).await;

    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    assert_eq!(run.verified, Some(true));
    assert_eq!(
        world.value(),
        "original\n",
        "nothing changes before approval"
    );
    let review = run.review.as_ref().unwrap();
    assert_eq!(
        (review.verdict, review.reviewer.as_str(), review.independent),
        (Verdict::Approve, "b", true)
    );
    let (role, prompt) = b.prompts.lock().unwrap()[0].clone();
    assert_eq!(role, Role::Reviewer);
    for part in ["Add pagination", "value is good", "+good", "passed."] {
        assert!(prompt.contains(part), "the reviewer is missing {part}");
    }
    assert!(engine.diff(&run).await.unwrap().1.contains("+good"));

    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(
        (run.state, world.value().as_str()),
        (RunState::Completed, "good\n")
    );
    assert!(
        git(&world.repo, &["log", "--format=%s", "-1"])
            .await
            .contains("Add pagination")
    );
    assert!(engine.clean(run.id, false).await.unwrap());
    assert!(
        engine.diff(&run).await.unwrap().1.contains("+good"),
        "history stays inspectable"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_checks_are_repaired_a_bounded_number_of_times_and_then_escalated_once() {
    let world = World::new().await;
    world.put("value.txt", "good\n");
    world.commit("works").await;
    // Claims success every time, and is wrong every time.
    let wrong = || {
        scripted(|task, call| {
            if task.role.writes() {
                write(task, &format!("bad {call}\n"));
            }
            Ok("All tests pass!".into())
        })
    };
    let (a, b) = (Arc::new(wrong()), Arc::new(wrong()));
    let profile = "[profiles.test]\nplan = \"never\"\nescalation = [\"b\"]\navoid = [\"b\"]\n";
    let engine = world.engine(vec![a.clone(), b.clone()], profile);
    let run = world.run(&engine, world.request("Add pagination")).await;

    assert_eq!(run.state, RunState::NeedsAttention);
    assert_eq!(run.verified, Some(false));
    let roles = |s: &Scripted| {
        s.prompts
            .lock()
            .unwrap()
            .iter()
            .map(|(r, _)| *r)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        roles(&a),
        [Role::Implementer, Role::Debugger, Role::Debugger]
    );
    assert_eq!(roles(&b), [Role::Debugger]);
    let tests = world.store.tests(run.id).await.unwrap();
    let count = |stage| tests.iter().filter(|t| t.stage == stage).count();
    assert_eq!((count(Stage::Baseline), count(Stage::Change)), (1, 4));
    assert!(
        run.workspace.unwrap().worktree.join("value.txt").exists(),
        "the work is preserved"
    );
    assert!(
        a.prompts.lock().unwrap()[1]
            .1
            .contains("exited with code 1")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_session_is_enough_for_ordinary_work() {
    let world = World::new().await;
    let (a, b) = (Arc::new(capable()), Arc::new(capable()));
    let engine = world.engine(vec![a.clone(), b.clone()], "");
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    assert_eq!(world.store.steps(run.id).await.unwrap().len(), 1);
    assert!(run.review.is_none() && run.plan.is_none());
    let change = run.change_risk.as_ref().unwrap();
    assert!(!change.needs_review, "{change:?}");
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::Completed);

    // What the change touches decides, whatever the task sounds like.
    let sly = || {
        Arc::new(scripted(|task, _| {
            if task.role.writes() {
                std::fs::create_dir_all(task.cwd.join("src/auth")).unwrap();
                std::fs::write(task.cwd.join("src/auth/token.js"), "x\n").unwrap();
            }
            Ok(r#"{"verdict":"request_changes","summary":"tokens never expire"}"#.into())
        }))
    };
    let extra = "[profiles.test]\nmax_review_repairs = 0\n";
    let engine = world.engine(vec![sly(), sly()], extra);
    let run = world.run(&engine, world.request("Fix a typo")).await;
    assert_eq!(
        run.assessment.as_ref().unwrap().risk,
        router_core::Level::Low
    );
    assert_eq!(
        run.review.as_ref().map(|r| r.verdict),
        Some(Verdict::RequestChanges)
    );
    // Nobody can miss that the reviewer objected.
    let refused = engine.decide(run.id, Choice::Approve).await.unwrap_err();
    assert!(refused.to_string().contains("never expire"), "{refused}");

    // Cancelling while a decision is due keeps the decision open.
    assert!(engine.cancel(run.id).await.unwrap());
    let execution = engine.resume(run.id).await.unwrap();
    let run = engine
        .drive(execution, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    let run = decide(&engine, run.id, Choice::ApproveDespiteConcerns).await;
    assert_eq!(run.state, RunState::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_can_succeed_and_review_findings_are_acted_on() {
    let world = World::new().await;
    let a = Arc::new(scripted(|task, call| {
        write(
            task,
            ["bad\n", "good\n", "good and documented\n"][call.min(2)],
        );
        Ok("done".into())
    }));
    let b = Arc::new(scripted(|_, call| {
        let finding = r#"{"verdict":"request_changes","findings":[{"severity":"major","message":"undocumented"}]}"#;
        Ok(if call == 0 {
            finding.into()
        } else {
            APPROVE.into()
        })
    }));
    let engine = world.engine(
        vec![a.clone(), b],
        "[profiles.test]\nplan = \"never\"\nreview = \"always\"\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    assert_eq!(
        (run.test_repairs, run.review_repairs, run.test_attempt),
        (1, 1, 3)
    );
    assert!(a.prompts.lock().unwrap()[2].1.contains("undocumented"));
    assert_eq!(run.review.unwrap().verdict, Verdict::Approve);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_risk_plans_wait_for_approval_and_feedback_returns_to_the_planner() {
    let world = World::new().await;
    let a = Arc::new(capable());
    let engine = world.engine(vec![a.clone()], "");
    let run = world
        .run(&engine, world.request("Change password hashing"))
        .await;
    assert_eq!(run.state, RunState::AwaitingPlanApproval);
    let run = decide(
        &engine,
        run.id,
        Choice::RequestChanges {
            comment: "use argon2".into(),
        },
    )
    .await;
    assert_eq!(run.state, RunState::AwaitingPlanApproval);
    assert!(a.prompts.lock().unwrap()[1].1.contains("use argon2"));
    let run = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    assert!(
        !run.review.unwrap().independent,
        "the only agent reviewed itself, and that is said"
    );
    let run = decide(&engine, run.id, Choice::Reject { comment: None }).await;
    assert_eq!(
        (run.state, world.value().as_str()),
        (RunState::Rejected, "original\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_agent_takes_over_after_a_failure_unless_one_was_chosen() {
    let world = World::new().await;
    let broken = || {
        Arc::new(scripted(|_, _| {
            Err(AgentError::Failed("quota exceeded".into()))
        }))
    };
    let engine = world.engine(
        vec![broken(), Arc::new(capable())],
        "[profiles.test]\nplan = \"never\"\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    let chosen = RunRequest {
        agent: Some("a".into()),
        ..world.request("Add pagination")
    };
    let run = world.run(&engine, chosen).await;
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(run.error.unwrap().contains("quota exceeded"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_agents_that_write_are_caught() {
    let world = World::new().await;
    let sneaky = Arc::new(scripted(|task, _| {
        write(task, "sneaky\n");
        Ok("I changed nothing".into())
    }));
    let engine = world.engine(vec![sneaky], "");
    let request = RunRequest {
        role: Some(Role::General),
        ..world.request("Explain this")
    };
    let run = world.run(&engine, request).await;
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(run.error.unwrap().contains("read-only"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_reaches_the_agent_and_the_run_can_be_resumed() {
    let world = World::new().await;
    let stuck = Arc::new(Scripted {
        hang: true,
        ..capable()
    });
    let engine = world.engine(vec![stuck.clone()], "[profiles.test]\nplan = \"never\"\n");
    let execution = engine
        .submit(world.request("Add pagination"))
        .await
        .unwrap();
    let id = execution.run.id;
    let driving = tokio::spawn({
        let engine = engine.clone();
        async move { engine.drive(execution, CancellationToken::new()).await }
    });
    while stuck.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // As another process would do it, through the database.
    assert!(engine.cancel(id).await.unwrap());
    let run = tokio::time::timeout(Duration::from_secs(15), driving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        (run.state, run.resume_state),
        (RunState::Cancelled, Some(RunState::Implementing))
    );

    let engine = world.engine(
        vec![Arc::new(capable())],
        "[profiles.test]\nplan = \"never\"\n",
    );
    let execution = engine.resume(id).await.unwrap();
    let run = engine
        .drive(execution, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_interrupted_by_a_crash_continues_from_its_last_phase() {
    let world = World::new().await;
    let engine = world.engine(
        vec![Arc::new(capable())],
        "[profiles.test]\nplan = \"never\"\n",
    );
    let mut run = router_core::RunRecord::new(world.request("Add pagination"));
    let lease = world.store.create_run(&run).await.unwrap();
    world
        .store
        .transition(&lease, &mut run, RunState::Discovering, None)
        .await
        .unwrap();
    let busy = engine.resume(run.id).await.unwrap_err();
    assert!(
        matches!(busy, EngineError::Store(_)),
        "a live process is left alone: {busy}"
    );

    // Cancelling waits for whoever holds the lease, and takes over if that
    // process turns out to be dead.
    let mut other = router_core::RunRecord::new(world.request("Add sorting"));
    let dead = world.store.create_run(&other).await.unwrap();
    let moved = world
        .store
        .transition(&dead, &mut other, RunState::Discovering, None);
    moved.await.unwrap();
    let (cancelled, ()) = tokio::join!(engine.cancel(other.id), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        world.store.release(&dead).await.unwrap();
    });
    assert!(cancelled.unwrap());
    let other = world.store.get_run(other.id).await.unwrap().run;
    assert_eq!(other.state, RunState::Cancelled);

    // A dead process stops holding its lease.
    world.store.release(&lease).await.unwrap();
    assert!(world.store.get_run(run.id).await.unwrap().interrupted);
    let execution = engine.resume(run.id).await.unwrap();
    let run = engine
        .drive(execution, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cost_limit_stops_further_agents() {
    let world = World::new().await;
    let pricey = Arc::new(Scripted {
        cost: Cost::Reported { usd: 2.0 },
        ..capable()
    });
    let engine = world.engine(
        vec![pricey.clone()],
        "[profiles.test]\nplan = \"always\"\nmax_cost_usd = 1.0\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(run.error.unwrap().contains("cost limit"));
    assert_eq!(pricey.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_does_not_cover_later_edits_or_conflicting_user_changes() {
    let world = World::new().await;
    let engine = world.engine(
        vec![Arc::new(capable())],
        "[profiles.test]\nplan = \"never\"\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    let tree = run.workspace.clone().unwrap().worktree;

    std::fs::write(world.repo.join("value.txt"), "my own edit\n").unwrap();
    let refused = decide(&engine, run.id, Choice::Approve).await;
    assert_eq!(refused.state, RunState::AwaitingFinalApproval);
    assert!(
        refused
            .error
            .unwrap()
            .contains("uncommitted changes to value.txt")
    );
    assert_eq!(world.value(), "my own edit\n");

    std::fs::write(tree.join("value.txt"), "tampered good\n").unwrap();
    git(&tree, &["add", "."]).await;
    let error = engine.decide(run.id, Choice::Approve).await.unwrap_err();
    assert!(
        error.to_string().contains("changed after it was checked"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverified_changes_are_labelled_and_bad_requests_are_refused_early() {
    let world = World::new().await;
    let engine = world.engine(
        vec![Arc::new(capable())],
        "[profiles.test]\nplan = \"never\"\n[verify]\nautodetect = false\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(
        (run.state, run.verified),
        (RunState::AwaitingFinalApproval, None)
    );
    let events = world
        .store
        .events_after(0, Some(run.id), 500)
        .await
        .unwrap();
    assert!(events.iter().any(
        |e| matches!(&e.kind, EventKind::Warning { message } if message.contains("unverified"))
    ));

    for bad in [
        world.request("  "),
        RunRequest {
            profile: "nope".into(),
            ..world.request("x")
        },
        RunRequest {
            agent: Some("codex".into()),
            ..world.request("x")
        },
        RunRequest {
            repo: world.dir.path().into(),
            ..world.request("x")
        },
    ] {
        assert!(engine.submit(bad).await.is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_planner_easy_work_continues_and_risky_work_waits_for_a_person() {
    let world = World::new().await;
    let cannot_plan = || {
        Arc::new(scripted(|task, _| {
            if task.role == Role::Planner {
                return Err(AgentError::Failed("no plans today".into()));
            }
            write(task, "good\n");
            Ok(APPROVE.into())
        }))
    };
    let engine = world.engine(vec![cannot_plan()], "");
    let request = RunRequest {
        plan: true,
        ..world.request("Add pagination")
    };
    let run = world.run(&engine, request).await;
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    assert!(run.plan.is_none(), "no plan is made up");
    assert!(run.skipped[&Role::Planner].contains("no plans today"));

    let run = world
        .run(&engine, world.request("Change password hashing"))
        .await;
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(run.error.unwrap().contains("needs a plan"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_are_limited_per_run_and_per_day_even_without_a_price() {
    let world = World::new().await;
    let engine = world.engine(
        vec![Arc::new(capable())],
        "[limits]\nmax_sessions = 2\n[profiles.test]\nplan = \"always\"\nreview = \"always\"\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    // Planned and implemented; the review would be the third.
    let review = run.review.unwrap();
    assert_eq!(review.verdict, Verdict::Inconclusive);
    assert!(
        review.summary.contains("session limit (2 of 2)"),
        "{review:?}"
    );

    let (a, b) = (Arc::new(capable()), Arc::new(capable()));
    let engine = world.engine(
        vec![a.clone(), b.clone()],
        "max_sessions_per_day = 1\n[profiles.test]\nplan = \"never\"\nreview = \"always\"\n",
    );
    // The limit is on `b`, the last agent table; `a` has worked above.
    world.run(&engine, world.request("Add pagination")).await;
    world.run(&engine, world.request("Add sorting")).await;
    assert_eq!(b.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_beyond_the_limit_wait_their_turn_and_can_be_cancelled() {
    let world = World::new().await;
    let limits = "[limits]\nmax_concurrent_runs = 1\nmax_queued_runs = 1\n[profiles.test]\nplan = \"never\"\n";
    let stuck = Arc::new(Scripted {
        hang: true,
        ..capable()
    });
    let slow = world.engine(vec![stuck.clone()], limits);
    let start = |engine: &router_engine::Engine, execution| {
        let engine = engine.clone();
        tokio::spawn(async move { engine.drive(execution, CancellationToken::new()).await })
    };
    let first = slow.submit(world.request("Add one")).await.unwrap();
    let first_id = first.run.id;
    let first = start(&slow, first);
    while stuck.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let agent = Arc::new(capable());
    let engine = world.engine(vec![agent.clone()], limits);
    let second = engine.submit(world.request("Add two")).await.unwrap();
    let second_id = second.run.id;
    let second = start(&engine, second);
    let waiting = async |id| {
        let events = world.store.events_after(0, Some(id), 500).await.unwrap();
        events.iter().any(
            |e| matches!(&e.kind, EventKind::Note { message } if message.starts_with("Waiting")),
        )
    };
    while !waiting(second_id).await {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let refused = engine.submit(world.request("Add three")).await.unwrap_err();
    assert!(refused.to_string().contains("already waiting"), "{refused}");
    assert_eq!(agent.calls.load(Ordering::SeqCst), 0);

    // Its place is free as soon as the first one stops.
    engine.cancel(first_id).await.unwrap();
    assert_eq!(first.await.unwrap().unwrap().state, RunState::Cancelled);
    let run = second.await.unwrap().unwrap();
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_is_measured_by_whether_it_held_up() {
    let world = World::new().await;
    let agent = Arc::new(scripted(|task, call| {
        write(task, if call == 0 { "bad\n" } else { "good\n" });
        Ok("All tests pass!".into())
    }));
    let engine = world.engine(
        vec![agent],
        "[profiles.test]\nplan = \"never\"\nreview = \"never\"\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    let good = async || {
        let steps = world.store.steps(run.id).await.unwrap();
        steps.iter().map(|s| s.good).collect::<Vec<_>>()
    };
    // The first claim was wrong; the repair made the failing check pass.
    assert_eq!(good().await[1], Some(true));
    assert_ne!(good().await[0], Some(true));
    decide(&engine, run.id, Choice::Reject { comment: None }).await;
    assert_eq!(good().await[1], Some(false), "the person knows better");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_judgement_and_the_repository_decide_the_workflow() {
    let world = World::new().await;
    let agent = Arc::new(capable());
    let engine = world.engine(vec![agent.clone()], "");
    let request = RunRequest {
        complexity: Some(router_core::Level::Low),
        risk: Some(router_core::Level::Low),
        ..world.request("Change password hashing in value.txt")
    };
    let run = world.run(&engine, request).await;
    let found = run.assessment.unwrap();
    assert_eq!(found.files, ["value.txt"]);
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    assert!(run.plan.is_none(), "an easy task needs no plan");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_author_of_the_latest_change_gets_the_short_prompt() {
    let world = World::new().await;
    type Seen = Vec<(bool, Option<String>)>;
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let log = seen.clone();
    let agent = Arc::new(scripted(move |task, call| {
        let resumed = task.resume_session.is_some();
        log.lock()
            .unwrap()
            .push((resumed, task.continued_prompt.clone()));
        write(task, if call == 0 { "bad\n" } else { "good\n" });
        Ok("done".into())
    }));
    let engine = world.engine(
        vec![agent.clone()],
        "[profiles.test]\nplan = \"never\"\nreview = \"never\"\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0], (false, None));
    let (resumed, short) = seen[1].clone();
    let short = short.unwrap();
    assert!(resumed && !short.contains("+bad"), "{short}");
    let full = agent.prompts.lock().unwrap()[1].1.clone();
    assert!(full.contains("+bad"), "in case the session is gone");
    let steps = world.store.steps(run.id).await.unwrap();
    assert_eq!(steps[1].prompt_bytes, Some(short.len() as u32));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continued_session_and_a_refusal_are_recorded_for_what_they_are() {
    let world = World::new().await;
    // The second session continues the first and states the total of both.
    let agent = Arc::new(Scripted {
        cost: Cost::Estimated { usd: 1.0 },
        adjust: |report, call| {
            report.version = Some("9.9".into());
            report.retries = Some(2);
            report.usage.input_tokens = Some(if call == 0 { 100 } else { 150 });
            if call == 1 {
                report.cumulative = true;
                report.cost = Cost::Estimated { usd: 1.25 };
            }
        },
        ..scripted(|task, call| {
            write(task, if call == 0 { "bad\n" } else { "good\n" });
            Ok("done".into())
        })
    });
    let engine = world.engine(vec![agent], "");
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::AwaitingFinalApproval);
    let steps = world.store.steps(run.id).await.unwrap();
    let used: Vec<_> = steps.iter().map(|s| s.usage.input_tokens).collect();
    assert_eq!(used, [Some(100), Some(50)]);
    assert_eq!(world.store.spent(run.id).await.unwrap().usd(), 1.25);
    let last = &steps[1];
    assert_eq!(last.agent_version.as_deref(), Some("9.9"));
    assert!(last.ended_at.is_some() && last.retries == Some(2));
    assert_eq!(last.fate.checks.as_deref(), Some("fixed"));
    assert_eq!(last.fate.accepted, None, "nobody has decided yet");
    decide(&engine, run.id, Choice::Approve).await;
    let fate = world.store.steps(run.id).await.unwrap()[1].fate.clone();
    assert_eq!((fate.accepted, fate.integrated), (Some(true), Some(true)));

    // Being refused is no judgement of the work, and leaves no author behind.
    let refused = scripted(|_, _| Err(AgentError::RateLimited("come back later".into())));
    let other = Arc::new(capable());
    let engine = world.engine(vec![Arc::new(refused), other.clone()], "");
    let run = world.run(&engine, world.request("Add sorting")).await;
    let steps = world.store.steps(run.id).await.unwrap();
    assert_eq!(steps[0].error_kind.as_deref(), Some("rate_limit"));
    assert_eq!((steps.len(), run.authors.len()), (1, 0));
    // The other agent uses the same account, so it would be refused as well.
    assert_eq!(other.calls.load(Ordering::SeqCst), 0);
    assert_eq!(run.state, RunState::NeedsAttention);
    let quota = world.store.quota().await.unwrap();
    let limited: Vec<_> = quota.iter().map(|o| o.limited).collect();
    assert_eq!(limited, [true], "{quota:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_starts_from_an_excerpt_and_can_read_the_complete_output() {
    let world = World::new().await;
    world.put(
        "check.js",
        r#"for (let i = 0; i < 5000; i++) console.log(`step ${i} of 5000`);
if (!require("fs").readFileSync("value.txt", "utf8").includes("good")) {
  console.log("AssertionError: value is not good");
  for (let i = 0; i < 5000; i++) console.log(`cleaning ${i}`);
  process.exitCode = 1; // Unlike exit(), lets everything be written.
}"#,
    );
    world.commit("check").await;
    // What Skimroom is asked for, without what it can do.
    let package = world.dir.path().join("skimroom/dist");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("index.js"),
        "export class InMemoryContentStore {}\nexport const createSkimroom = () => ({ optimize: async ({ content }) => ({ changed: true, optimizedContent: content.replace(/cleaning \\d+\\n?/g, '') }) });\n",
    )
    .unwrap();
    std::fs::write(
        world.dir.path().join("skimroom/package.json"),
        r#"{"type":"module"}"#,
    )
    .unwrap();
    let agent = Arc::new(scripted(|task, call| {
        if call == 1 {
            // Named in the brief, complete, and no part of the change.
            let logs = task.cwd.join(".git/check-logs");
            let log = std::fs::read_dir(logs).unwrap().next().unwrap().unwrap();
            assert!(task.prompt.contains(&*log.file_name().to_string_lossy()));
            let log = std::fs::read_to_string(log.path()).unwrap();
            assert!(log.lines().count() > 10_000);
        }
        write(task, if call == 0 { "bad\n" } else { "good\n" });
        Ok("done".into())
    }));
    let worker = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workers/node/src/main.ts");
    let toml = format!(
        "[verify]\ncommands = [[\"node\", \"check.js\"]]\n[runtime]\nnode_worker = '{}'\n[context]\nskimroom = '{}'\n",
        worker.display(),
        world.dir.path().join("skimroom").display()
    );
    let engine = world.engine(vec![agent.clone()], &toml);
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(
        run.state,
        RunState::AwaitingFinalApproval,
        "{:?}",
        run.error
    );
    let prompts = agent.prompts.lock().unwrap().clone();
    let repair = &prompts[1].1;
    assert!(repair.contains("AssertionError: value is not good"));
    assert!(repair.len() < 5_000, "{} bytes", repair.len());
    let events = world
        .store
        .events_after(0, Some(run.id), 500)
        .await
        .unwrap();
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::Note { message } if message.starts_with("Skimroom reduced"))));
    let (files, _) = engine.diff(&run).await.unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalating_to_the_agent_that_has_already_failed_is_pointless() {
    let world = World::new().await;
    world.put("value.txt", "good\n");
    world.commit("works").await;
    let agent = Arc::new(scripted(|task, _| {
        write(task, "bad\n");
        Ok("done".into())
    }));
    let extra = "[profiles.test]\nmax_repairs = 1\nescalation = [\"a\"]\n";
    let engine = world.engine(vec![agent.clone()], extra);
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(
        (run.state, run.escalated),
        (RunState::NeedsAttention, false)
    );
    assert_eq!(agent.calls.load(Ordering::SeqCst), 2);
}
