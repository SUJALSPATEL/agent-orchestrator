//! Complete runs with scripted agents, a real repository, a real database and
//! real check processes.

use async_trait::async_trait;
use router_agents::*;
use router_core::{
    Capabilities, Config, Cost, EventKind, Role, RunState, config::Adapter, handoff::Verdict,
    redact::Redactor, run::RunRequest,
};
use router_engine::{Choice, Engine, EngineError};
use router_store::Store;
use router_workspace::ProcessSpec;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

type Act = dyn Fn(&AgentTask, usize) -> Result<String, AgentError> + Send + Sync;

/// Acts through a closure that receives the task and how often it was called.
struct Scripted {
    act: Box<Act>,
    calls: AtomicUsize,
    prompts: Mutex<Vec<(Role, String)>>,
    hang: bool,
    cost: Cost,
}

#[async_trait]
impl CodingAgent for Scripted {
    fn capabilities(&self) -> Capabilities {
        Adapter::ClaudeSdk.capabilities()
    }
    async fn probe(&self) -> Probe {
        Probe::ready(None, Auth::Ready, "scripted")
    }
    async fn run(&self, task: &AgentTask, context: &AgentContext) -> AgentReport {
        self.prompts
            .lock()
            .unwrap()
            .push((task.role, task.prompt.clone()));
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            context.cancel.cancelled().await;
            return AgentReport::new(Err(AgentError::Cancelled));
        }
        let _ = context.events.send(AgentEvent::Text("working".into()));
        let mut report = AgentReport::new((self.act)(task, call));
        report.cost = self.cost;
        report
    }
}

fn scripted(
    act: impl Fn(&AgentTask, usize) -> Result<String, AgentError> + Send + Sync + 'static,
) -> Scripted {
    Scripted {
        act: Box::new(act),
        calls: AtomicUsize::new(0),
        prompts: Mutex::default(),
        hang: false,
        cost: Cost::Unknown,
    }
}

const APPROVE: &str = r#"{"verdict":"approve","summary":"fine"}"#;
const PLAN: &str = r#"{"summary":"do it","steps":["one"],"acceptance_criteria":["value is good"]}"#;

fn write(task: &AgentTask, content: &str) {
    std::fs::write(task.cwd.join("value.txt"), content).unwrap();
}

/// Plans, writes `good` and approves.
fn capable() -> Scripted {
    scripted(|task, _| {
        Ok(match task.role {
            Role::Planner => PLAN.into(),
            Role::Reviewer => APPROVE.into(),
            role => {
                if role.writes() {
                    write(task, "good\n");
                }
                "done".into()
            }
        })
    })
}

struct World {
    dir: tempfile::TempDir,
    repo: PathBuf,
    store: Store,
}

async fn git(dir: &Path, args: &[&str]) -> String {
    let done = ProcessSpec::new("git", dir)
        .args(args.iter().copied())
        .run(None, Duration::from_secs(30), &CancellationToken::new())
        .await
        .unwrap();
    assert!(done.success(), "git {args:?}: {}", done.stderr);
    done.stdout
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("a repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]).await;
        for (key, value) in [
            ("user.name", "T"),
            ("user.email", "t@example.com"),
            ("core.autocrlf", "false"),
        ] {
            git(&repo, &["config", key, value]).await;
        }
        std::fs::write(repo.join("value.txt"), "original\n").unwrap();
        git(&repo, &["add", "."]).await;
        git(&repo, &["commit", "-qm", "init"]).await;
        let store = Store::open(&dir.path().join("db"), Redactor::default())
            .await
            .unwrap();
        Self { dir, repo, store }
    }

    /// Agents are named `a`, `b`, ... and preferred in that order. The check
    /// is a real process that passes only if value.txt contains "good".
    fn engine(&self, agents: Vec<Arc<Scripted>>, extra: &str) -> Engine {
        let names: Vec<_> = (b'a'..)
            .take(agents.len())
            .map(|c| char::from(c).to_string())
            .collect();
        let mut toml = String::from("default_profile = \"test\"\n");
        if !extra.contains("[verify]") {
            toml.push_str("[verify]\ncommands = [[\"git\", \"grep\", \"--no-index\", \"-q\", \"good\", \"--\", \"value.txt\"]]\n");
        }
        for name in &names {
            toml.push_str(&format!(
                "[agents.{name}]\nadapter = \"claude-sdk\"\nenabled = true\n"
            ));
        }
        toml.push_str(extra);
        toml.push_str("[profiles.test.roles]\n");
        for role in ["planner", "implementer", "debugger", "reviewer", "general"] {
            toml.push_str(&format!("{role} = {names:?}\n"));
        }
        let config = Config::load(&[("test".into(), toml)]).unwrap();
        let mut registry = Registry::default();
        for (name, agent) in names.iter().zip(agents) {
            registry.insert(name, agent);
        }
        Engine::new(
            self.store.clone(),
            Arc::new(config),
            registry,
            self.dir.path().join("trees"),
        )
    }

    fn request(&self, task: &str) -> RunRequest {
        RunRequest {
            task: task.into(),
            repo: self.repo.clone(),
            profile: "test".into(),
            role: None,
            agent: None,
            role_agents: Default::default(),
            model: None,
            max_cost_usd: None,
        }
    }

    async fn run(&self, engine: &Engine, request: RunRequest) -> router_core::RunRecord {
        let execution = engine.submit(request).await.unwrap();
        engine
            .drive(execution, CancellationToken::new())
            .await
            .unwrap()
    }

    fn value(&self) -> String {
        std::fs::read_to_string(self.repo.join("value.txt")).unwrap()
    }
}

async fn decide(engine: &Engine, id: uuid::Uuid, choice: Choice) -> router_core::RunRecord {
    let execution = engine.decide(id, choice).await.unwrap();
    engine
        .drive(execution, CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_change_is_planned_checked_reviewed_and_integrated_only_after_approval() {
    let world = World::new().await;
    let (a, b) = (Arc::new(capable()), Arc::new(capable()));
    let engine = world.engine(vec![a.clone(), b.clone()], "");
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

#[tokio::test]
async fn failing_checks_are_repaired_a_bounded_number_of_times_and_then_escalated_once() {
    let world = World::new().await;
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
    assert_eq!(world.store.tests(run.id).await.unwrap().len(), 4);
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

#[tokio::test]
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
    let engine = world.engine(vec![a.clone(), b], "[profiles.test]\nplan = \"never\"\n");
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
async fn the_cost_limit_stops_further_agents() {
    let world = World::new().await;
    let pricey = Arc::new(Scripted {
        cost: Cost::Reported { usd: 2.0 },
        ..capable()
    });
    let engine = world.engine(
        vec![pricey.clone()],
        "[profiles.test]\nmax_cost_usd = 1.0\n",
    );
    let run = world.run(&engine, world.request("Add pagination")).await;
    assert_eq!(run.state, RunState::NeedsAttention);
    assert!(run.error.unwrap().contains("cost limit"));
    assert_eq!(pricey.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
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

#[tokio::test]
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
