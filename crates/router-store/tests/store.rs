use router_core::{
    Cost, EventKind, Role, RunRecord, RunState, Usage, quota::Observation, redact::Redactor,
    run::RunRequest,
};
use router_store::{Heartbeat, StepRecord, StepStatus, Store, StoreError};
use uuid::Uuid;

const SECRET: &str = "correct-horse-battery";

/// A store that is closed before its directory is deleted.
struct Opened(Store);

impl std::ops::Deref for Opened {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.0
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        // Windows does not delete open files, and the directory goes next.
        let store = self.0.clone();
        let close = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            runtime.unwrap().block_on(async {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), store.close()).await;
            });
        };
        let _ = std::thread::spawn(close).join();
    }
}

async fn open(dir: &tempfile::TempDir) -> Opened {
    let path = dir.path().join("router.db");
    let store = Store::open(&path, Redactor::new([SECRET.to_string()])).await;
    Opened(store.unwrap())
}

fn run(task: &str) -> RunRecord {
    RunRecord::new(RunRequest {
        task: task.into(),
        repo: "/repo".into(),
        profile: "balanced".into(),
        role: None,
        agent: None,
        role_agents: Default::default(),
        model: None,
        max_cost_usd: None,
        complexity: None,
        risk: None,
        issue: None,
        plan: false,
        review: false,
    })
}

fn step(run_id: Uuid, status: StepStatus, cost: Cost) -> StepRecord {
    StepRecord {
        id: Uuid::new_v4(),
        run_id,
        role: Role::Implementer,
        agent: "a".into(),
        provider: None,
        model: None,
        status,
        started_at: chrono::Utc::now(),
        duration_ms: Some(10),
        usage: Usage {
            input_tokens: Some(5),
            ..Default::default()
        },
        cost,
        tool_calls: 1,
        session_id: None,
        output: Some(format!("used {SECRET}")),
        error: None,
        kind: None,
        good: None,
        good_reason: None,
        prompt_bytes: Some(400),
        agent_version: Some("1.2".into()),
        ended_at: None,
        error_kind: None,
        retries: None,
        fate: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_and_events_survive_reopening_and_never_contain_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let mut r = run(&format!("use {SECRET}"));
    let lease = store.create_run(&r).await.unwrap();
    store
        .transition(&lease, &mut r, RunState::Discovering, None)
        .await
        .unwrap();
    store
        .append_event(
            r.id,
            &EventKind::Note {
                message: format!("\"{SECRET}\""),
            },
        )
        .await
        .unwrap();
    store
        .save_step(&step(r.id, StepStatus::Succeeded, Cost::Unknown))
        .await
        .unwrap();
    drop(store);

    let store = open(&dir).await;
    let found = store.find_run(&r.short_id()).await.unwrap();
    assert_eq!(found.run.state, RunState::Discovering);
    let events = store.events_after(0, Some(r.id), 10).await.unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        store
            .events_after(events[1].id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let everything = format!("{found:?}{events:?}{:?}", store.steps(r.id).await.unwrap());
    assert!(!everything.contains(SECRET));
    store.check().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_lease_holder_can_change_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let mut r = run("x");
    let first = store.create_run(&r).await.unwrap();
    assert!(matches!(
        store.acquire(r.id).await,
        Err(StoreError::LeaseLost)
    ));

    assert!(store.request_cancel(r.id).await.unwrap());
    let beat = store.heartbeat(&first).await.unwrap();
    assert_eq!(
        beat,
        Heartbeat::Alive {
            cancel_requested: true
        }
    );

    store.release(&first).await.unwrap();
    assert!(
        !store.request_cancel(r.id).await.unwrap(),
        "nobody is listening"
    );
    let second = store.acquire(r.id).await.unwrap();
    assert_eq!(store.heartbeat(&first).await.unwrap(), Heartbeat::Lost);
    let stale = store
        .transition(&first, &mut r, RunState::Discovering, None)
        .await;
    assert!(matches!(stale, Err(StoreError::LeaseLost)));
    assert_eq!(
        r.state,
        RunState::Created,
        "memory still matches the database"
    );
    store
        .transition(&second, &mut r, RunState::Discovering, None)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_transitions_are_refused_and_stopping_remembers_the_phase() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let mut r = run("x");
    let lease = store.create_run(&r).await.unwrap();
    let skipped = store
        .transition(&lease, &mut r, RunState::Integrating, None)
        .await;
    assert!(matches!(skipped, Err(StoreError::InvalidTransition { .. })));
    store
        .transition(&lease, &mut r, RunState::Discovering, None)
        .await
        .unwrap();
    store
        .transition(&lease, &mut r, RunState::Failed, Some("boom".into()))
        .await
        .unwrap();
    assert_eq!(
        store.get_run(r.id).await.unwrap().run.resume_state,
        Some(RunState::Discovering)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_active_run_without_a_live_owner_is_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let r = run("x");
    let lease = store.create_run(&r).await.unwrap();
    assert!(!store.get_run(r.id).await.unwrap().interrupted);
    store.release(&lease).await.unwrap();
    assert!(store.get_run(r.id).await.unwrap().interrupted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statistics_keep_reported_estimated_and_unknown_costs_apart() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let r = run("x");
    store.create_run(&r).await.unwrap();
    let mut steps = Vec::new();
    for (status, cost) in [
        (StepStatus::Succeeded, Cost::Reported { usd: 1.0 }),
        (StepStatus::Failed, Cost::Estimated { usd: 0.5 }),
        (StepStatus::Succeeded, Cost::Subscription),
    ] {
        steps.push(step(r.id, status, cost));
        store.save_step(steps.last().unwrap()).await.unwrap();
    }
    let stats = store.stats().await.unwrap();
    let row = &stats.by_agent[0];
    assert_eq!(
        (row.reported_usd, row.estimated_usd, row.unpriced_steps),
        (1.0, 0.5, 1)
    );
    assert_eq!(row.input_tokens, 15);
    assert_eq!(stats.acceptance_rate, None);
    assert_eq!(store.spent(r.id).await.unwrap().usd(), 1.5);

    // Having finished says nothing about the result; only the failure counts.
    let history = async || {
        let none = Default::default();
        let found = store.history(Role::Implementer, "/repo".as_ref(), &none);
        let all = found.await.unwrap()["a"].clone();
        assert!(all.iter().all(|s| s.same_repository));
        (all.len(), all.iter().filter(|s| s.good).count())
    };
    assert_eq!(history().await, (1, 0));
    store.grade_step(steps[0].id, true, "checks").await.unwrap();
    store.grade_step(steps[2].id, true, "checks").await.unwrap();
    assert_eq!(history().await, (3, 2));
    store
        .grade_step(steps[2].id, false, "rejected")
        .await
        .unwrap();
    assert_eq!(history().await, (3, 1), "later evidence replaces earlier");
    let row = &store.stats().await.unwrap().outcomes[0];
    assert_eq!((row.steps, row.judged, row.good), (3, 3, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_latest_observation_of_each_limit_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let see = async |window: &str, used, minutes| {
        let observation = Observation {
            account: "codex".into(),
            window: window.into(),
            used_percent: Some(used),
            limited: false,
            resets_at: None,
            observed_at: chrono::Utc::now() - chrono::TimeDelta::minutes(minutes),
            source: "test".into(),
        };
        store.save_quota(&observation).await.unwrap();
    };
    see("five_hour", 10.0, 9).await;
    see("five_hour", 20.0, 8).await;
    see("five_hour", 20.0, 1).await;
    see("seven_day", 5.0, 1).await;
    let known = store.quota().await.unwrap();
    assert_eq!(known.len(), 2);
    assert_eq!(known[0].used_percent, Some(20.0));
    let age = chrono::Utc::now() - known[0].observed_at;
    assert!(age.num_minutes() < 5, "seen again: {age}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_database_is_upgraded_without_losing_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let id = {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let old = sqlx::SqlitePool::connect_with(options).await.unwrap();
        sqlx::raw_sql(include_str!("../src/schema.sql"))
            .execute(&old)
            .await
            .unwrap();
        let run = run("before the upgrade");
        sqlx::query("INSERT INTO runs (id, state, created_at, updated_at, data) VALUES (?, 'testing', 0, 0, ?)")
            .bind(run.id.to_string())
            .bind(serde_json::to_string(&run).unwrap())
            .execute(&old)
            .await
            .unwrap();
        sqlx::query("INSERT INTO test_results (run_id, attempt, command, passed, timed_out, duration_ms, stdout, stderr, at) VALUES (?, 1, 'x', 1, 0, 5, '', '', 0)")
            .bind(run.id.to_string())
            .execute(&old)
            .await
            .unwrap();
        sqlx::raw_sql("PRAGMA user_version = 1")
            .execute(&old)
            .await
            .unwrap();
        old.close().await;
        run.id
    };
    for _ in 0..2 {
        let store = Store::open(&path, Redactor::default()).await.unwrap();
        let tests = store.tests(id).await.unwrap();
        assert_eq!((tests.len(), tests[0].stage), (1, Default::default()));
        store.close().await;
    }
    // The state before the upgrade, once, and usable by the older version.
    let files = std::fs::read_dir(dir.path()).unwrap();
    let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
    let backups: Vec<_> = names.filter(|n| n.contains(".bak")).collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert!(backups[0].ends_with(".schema-1.bak"));
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join(&backups[0]));
    let backup = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let count = |sql: &'static str| sqlx::query_scalar::<_, i64>(sql).fetch_one(&backup);
    assert_eq!(count("PRAGMA user_version").await.unwrap(), 1);
    assert_eq!(count("SELECT count(*) FROM runs").await.unwrap(), 1);
    backup.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_finished_runs_are_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let mut ids = Vec::new();
    for finish in [true, false, true, true] {
        let mut r = run("x");
        let lease = store.create_run(&r).await.unwrap();
        for (state, needed) in [
            (RunState::Discovering, true),
            (RunState::NeedsAttention, true),
            (RunState::Rejected, finish),
        ] {
            if needed {
                store.transition(&lease, &mut r, state, None).await.unwrap();
            }
        }
        store
            .save_step(&step(r.id, StepStatus::Succeeded, Cost::Subscription))
            .await
            .unwrap();
        let text = EventKind::AgentText {
            step_id: Uuid::new_v4(),
            text: "chatter".into(),
        };
        store.append_event(r.id, &text).await.unwrap();
        store.release(&lease).await.unwrap();
        ids.push(r.id);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(store.expired(None, None).await.unwrap().is_empty());
    assert!(store.expired(None, Some(1)).await.unwrap().is_empty());
    assert_eq!(
        store.expired(Some(1), None).await.unwrap(),
        [ids[0], ids[2]]
    );
    assert!(
        !store.forget_run(ids[1]).await.unwrap(),
        "it can be resumed"
    );
    assert!(store.forget_run(ids[0]).await.unwrap());
    assert!(store.steps(ids[0]).await.unwrap().is_empty());

    assert_eq!(store.forget_output(1).await.unwrap(), 0);
    assert_eq!(store.forget_output(0).await.unwrap(), 2);
    let texts = async |id| {
        let events = store.events_after(0, Some(id), 100).await.unwrap();
        let said = |k: &EventKind| matches!(k, EventKind::AgentText { .. });
        events.iter().filter(|e| said(&e.kind)).count()
    };
    assert_eq!((texts(ids[1]).await, texts(ids[2]).await), (1, 0));
    let kept = store.steps(ids[2]).await.unwrap();
    assert_eq!((kept.len(), &kept[0].output), (1, &None));
    store.compact().await.unwrap();
    assert!(store.size().await.unwrap() > 0);
}
