//! Scripted agents and a real repository to run them in.
// Each test program uses a different part of this.
#![allow(dead_code)]

use async_trait::async_trait;
use router_agents::*;
use router_core::{
    Capabilities, Config, Cost, Role, config::Adapter, redact::Redactor, run::RunRequest,
};
use router_engine::{Choice, Engine};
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

pub type Act = dyn Fn(&AgentTask, usize) -> Result<String, AgentError> + Send + Sync;

/// Acts through a closure that receives the task and how often it was called.
pub struct Scripted {
    pub act: Box<Act>,
    pub calls: AtomicUsize,
    pub prompts: Mutex<Vec<(Role, String)>>,
    pub hang: bool,
    pub cost: Cost,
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
        report.session_id = Some("session".into());
        report
    }
}

pub fn scripted(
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

pub const APPROVE: &str = r#"{"verdict":"approve","summary":"fine"}"#;
pub const PLAN: &str =
    r#"{"summary":"do it","steps":["one"],"acceptance_criteria":["value is good"]}"#;

pub fn write(task: &AgentTask, content: &str) {
    std::fs::write(task.cwd.join("value.txt"), content).unwrap();
}

/// Plans, writes `good` and approves.
pub fn capable() -> Scripted {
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

pub struct World {
    pub dir: tempfile::TempDir,
    pub repo: PathBuf,
    pub store: Store,
}

pub async fn git(dir: &Path, args: &[&str]) -> String {
    let done = ProcessSpec::new("git", dir)
        .args(args.iter().copied())
        .run(None, Duration::from_secs(30), &CancellationToken::new())
        .await
        .unwrap();
    assert!(done.success(), "git {args:?}: {}", done.stderr);
    done.stdout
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
    pub async fn new() -> Self {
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
    pub fn engine(&self, agents: Vec<Arc<Scripted>>, extra: &str) -> Engine {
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

    pub fn request(&self, task: &str) -> RunRequest {
        RunRequest {
            task: task.into(),
            repo: self.repo.clone(),
            profile: "test".into(),
            role: None,
            agent: None,
            role_agents: Default::default(),
            model: None,
            max_cost_usd: None,
            complexity: None,
            risk: None,
            issue: None,
        }
    }

    pub async fn run(&self, engine: &Engine, request: RunRequest) -> router_core::RunRecord {
        let execution = engine.submit(request).await.unwrap();
        engine
            .drive(execution, CancellationToken::new())
            .await
            .unwrap()
    }

    pub fn put(&self, name: &str, text: &str) {
        let path = self.repo.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub async fn commit(&self, message: &str) {
        git(&self.repo, &["add", "."]).await;
        git(&self.repo, &["commit", "-qm", message]).await;
    }

    pub async fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"]).await.trim().into()
    }

    pub fn value(&self) -> String {
        std::fs::read_to_string(self.repo.join("value.txt")).unwrap()
    }
}

pub async fn decide(engine: &Engine, id: uuid::Uuid, choice: Choice) -> router_core::RunRecord {
    let execution = engine.decide(id, choice).await.unwrap();
    engine
        .drive(execution, CancellationToken::new())
        .await
        .unwrap()
}
