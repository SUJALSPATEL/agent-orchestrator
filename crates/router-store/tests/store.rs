use router_core::{
    Cost, EventKind, Role, RunRecord, RunState, TaskKind, Usage, redact::Redactor, run::RunRequest,
};
use router_store::{Heartbeat, StepRecord, StepStatus, Store, StoreError};
use uuid::Uuid;

const SECRET: &str = "correct-horse-battery";

async fn open(dir: &tempfile::TempDir) -> Store {
    Store::open(
        &dir.path().join("router.db"),
        Redactor::new([SECRET.to_string()]),
    )
    .await
    .unwrap()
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
    }
}

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
async fn an_active_run_without_a_live_owner_is_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir).await;
    let r = run("x");
    let lease = store.create_run(&r).await.unwrap();
    assert!(!store.get_run(r.id).await.unwrap().interrupted);
    store.release(&lease).await.unwrap();
    assert!(store.get_run(r.id).await.unwrap().interrupted);
}

#[tokio::test]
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
        let found = store.history(Role::Implementer, TaskKind::Bugfix).await;
        let h = found.unwrap()["a"];
        (h.samples, h.successes)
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

#[tokio::test]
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
    }
}
