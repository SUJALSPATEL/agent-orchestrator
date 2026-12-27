//! The API over real HTTP and WebSocket connections.

use router_engine::{App, Paths};
use router_server::Server;
use router_store::Store;
use router_workspace::ProcessSpec;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

struct World {
    dir: tempfile::TempDir,
    store: Store,
    origin: String,
    token: String,
    http: reqwest::Client,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

async fn git(dir: &Path, args: &[&str]) {
    let done = ProcessSpec::new("git", dir)
        .args(args.iter().copied())
        .run(None, Duration::from_secs(30), &CancellationToken::new())
        .await
        .unwrap();
    assert!(done.success(), "{}", done.stderr);
}

impl Drop for World {
    fn drop(&mut self) {
        // Windows does not delete open files, and the directory goes next.
        let store = self.store.clone();
        let close = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            runtime.unwrap().block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(5), store.close()).await;
            });
        };
        let _ = std::thread::spawn(close).join();
    }
}

impl World {
    /// A server whose only agent is a person: no external program is needed.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]).await;
        git(&repo, &["config", "user.name", "T"]).await;
        git(&repo, &["config", "user.email", "t@example.com"]).await;
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]).await;
        git(&repo, &["commit", "-qm", "init"]).await;
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "[agents.freebuff]\nenabled = true\n[verify]\ncommands = [[\"git\", \"--version\"]]\n\
             [providers.p]\nbase_url = \"https://example.com/v1\"\nheaders = { x-extra = \"private-value\" }\n",
        )
        .unwrap();
        let app = App::open(Paths {
            config_file: config,
            data: dir.path().join("data"),
        })
        .await
        .unwrap();
        let store = app.store.clone();
        let server = Server::bind(app, repo, 0).await.unwrap();
        let (origin, token) = (server.origin(), server.token().to_string());
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(server.serve(async move {
            let _ = stopped.await;
        }));
        Self {
            dir,
            store,
            origin,
            token,
            http: reqwest::Client::new(),
            stop: Some(stop),
            task,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request = self
            .http
            .request(method, format!("{}/api{path}", self.origin))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    async fn wait_for(&self, id: &str, state: &str) -> Value {
        for _ in 0..100 {
            let run = self.call("GET", &format!("/runs/{id}"), None).await.1;
            // The state is stored just before the lease is given back.
            if run["run"]["state"] == state {
                tokio::time::sleep(Duration::from_millis(100)).await;
                return run;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "the run never became {state}: {}",
            self.call("GET", &format!("/runs/{id}"), None).await.1
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_can_be_started_followed_decided_and_integrated() {
    let mut world = World::new().await;
    let task = json!({"task": "Add tests for paging", "role_agents": {"implementer": "freebuff"}, "role": "implementer"});
    let (status, run) = world.call("POST", "/runs", Some(task)).await;
    assert_eq!(status, 201, "{run}");
    let id = run["id"].as_str().unwrap().to_string();

    let waiting = world.wait_for(&id, "awaiting_handoff").await;
    let worktree = waiting["run"]["workspace"]["worktree"].as_str().unwrap();
    std::fs::write(Path::new(worktree).join("a.txt"), "two\n").unwrap();
    assert_eq!(
        world
            .call("POST", &format!("/runs/{id}/resume"), None)
            .await
            .0,
        200
    );

    let ready = world.wait_for(&id, "awaiting_final_approval").await;
    assert_eq!(
        (&ready["run"]["verified"], &ready["tests"][0]["passed"]),
        (&json!(true), &json!(true))
    );
    let diff = world.call("GET", &format!("/runs/{id}/diff"), None).await.1;
    assert!(diff["diff"].as_str().unwrap().contains("+two") && diff["files"][0]["path"] == "a.txt");

    assert_eq!(ready["concerns"], json!(null));

    let empty = json!({"choice": "request_changes", "comment": " "});
    assert_eq!(
        world
            .call("POST", &format!("/runs/{id}/decision"), Some(empty))
            .await
            .0,
        400
    );
    let approve = json!({"choice": "approve"});
    assert_eq!(
        world
            .call(
                "POST",
                &format!("/runs/{id}/decision"),
                Some(approve.clone())
            )
            .await
            .0,
        200
    );
    world.wait_for(&id, "completed").await;
    let merged = std::fs::read_to_string(world.dir.path().join("repo/a.txt")).unwrap();
    assert_eq!(merged.trim_end(), "two");
    assert_eq!(
        world
            .call("POST", &format!("/runs/{id}/decision"), Some(approve))
            .await
            .0,
        422
    );

    let resume = format!("/runs/{id}/resume");
    let typo = world.call("POST", &resume, Some(json!({"max_cost": 1})));
    assert_eq!(typo.await.0, 400);
    let over = world.call("POST", &resume, None).await;
    assert_eq!(over.0, 422, "without a body: {}", over.1);

    let events = world
        .call("GET", &format!("/runs/{id}/events"), None)
        .await
        .1;
    let events = events.as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "decision" && e["approved"] == true)
    );
    assert!(
        events
            .windows(2)
            .all(|w| w[0]["id"].as_i64() < w[1]["id"].as_i64())
    );
    assert_eq!(
        world.call("GET", "/stats", None).await.1["completed_runs"],
        1
    );

    let _ = world.stop.take().unwrap().send(());
    tokio::time::timeout(Duration::from_secs(10), &mut world.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_origins_hosts_and_callers_without_the_token_are_refused() {
    let world = World::new().await;
    let url = format!("{}/api/runs", world.origin);
    let get = || world.http.get(&url);
    assert_eq!(get().send().await.unwrap().status(), 401);
    assert_eq!(
        get().bearer_auth("wrong").send().await.unwrap().status(),
        401
    );
    let good = || get().bearer_auth(&world.token);
    assert_eq!(good().send().await.unwrap().status(), 200);
    assert_eq!(
        good()
            .header("origin", "https://evil.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        good()
            .header("host", "evil.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        good()
            .header("origin", &world.origin)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let page = world.http.get(&world.origin).send().await.unwrap();
    assert!(
        page.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_is_validated_and_never_reveals_header_values() {
    let world = World::new().await;
    let (_, config) = world.call("GET", "/config", None).await;
    assert_eq!(config["providers"]["p"]["headers"], json!(["x-extra"]));
    let bad = json!({"text": "default_profile = \"missing\""});
    let (status, error) = world.call("PUT", "/config", Some(bad)).await;
    assert!(status == 422 && error["error"].as_str().unwrap().contains("missing"));
    let good = json!({"text": "default_profile = \"economy\"\n"});
    assert_eq!(
        world.call("PUT", "/config", Some(good)).await.1["default_profile"],
        "economy"
    );
    assert_eq!(world.call("GET", "/runs/abcdef12", None).await.0, 404);
    assert_eq!(world.call("GET", "/nonsense", None).await.0, 404);
}
