use async_trait::async_trait;
use router_agents::*;
use router_core::{
    Capability, Config, Cost, Role, Usage,
    permission::{PermissionPolicy, ShellMode},
    usage::Pricing,
};
use router_providers::{
    ChatRequest, ChatResponse, Message, ModelProvider, OnText, ProviderCapabilities, ProviderError,
    ToolCall, ToolSpec,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_util::sync::CancellationToken;

fn context() -> (AgentContext, UnboundedReceiver<AgentEvent>) {
    let (events, receiver) = unbounded_channel();
    let policy = Arc::new(PermissionPolicy::default());
    (
        AgentContext {
            events,
            cancel: CancellationToken::new(),
            policy,
        },
        receiver,
    )
}

fn task(cwd: &Path, prompt: &str, may_write: bool) -> AgentTask {
    AgentTask {
        role: Role::Implementer,
        prompt: prompt.into(),
        continued_prompt: None,
        cwd: cwd.into(),
        may_write,
        model: None,
        resume_session: None,
        max_cost_usd: None,
    }
}

/// `cargo test` puts examples in `target/debug/examples`. How deep below that
/// directory the test itself lies depends on the version of Cargo.
fn fake_acp() -> AcpAgent {
    let name = format!("fake-acp-agent{}", std::env::consts::EXE_SUFFIX);
    let program: PathBuf = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|dir| dir.join("examples").join(&name))
        .find(|path| path.is_file())
        .expect("the example is built together with the tests");
    let toml = format!(
        "[agents.fake]\nadapter = \"acp\"\ncommand = '{}'",
        program.display()
    );
    AcpAgent::new(&Config::load(&[("t".into(), toml)]).unwrap().agents["fake"])
}

#[tokio::test]
async fn acp_agent_writes_inside_the_workspace_only() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work é");
    std::fs::create_dir(&work).unwrap();
    let agent = fake_acp();
    let (context, mut events) = context();

    let report = agent
        .run(&task(&work, "WRITE ../outside.txt", true), &context)
        .await;
    assert_eq!(report.result.unwrap(), "no refused");
    assert!(!dir.path().join("outside.txt").exists());

    let report = agent
        .run(&task(&work, "WRITE sub/new.txt", true), &context)
        .await;
    assert_eq!(report.result.unwrap(), "yes written");
    assert_eq!(
        std::fs::read_to_string(work.join("sub/new.txt")).unwrap(),
        "agent"
    );
    assert_eq!(report.cost, Cost::Estimated { usd: 0.5 });
    assert_eq!(report.session_id.as_deref(), Some("s1"));

    let report = agent
        .run(&task(&work, "WRITE other.txt", false), &context)
        .await;
    assert_eq!(report.result.unwrap(), "no refused");
    assert!(!work.join("other.txt").exists());

    drop(context);
    let mut denied = 0;
    while let Some(event) = events.recv().await {
        denied += usize::from(
            matches!(event, AgentEvent::Permission { decision, .. } if !decision.allowed()),
        );
    }
    assert_eq!(
        denied, 4,
        "both the question and the attempt are refused, twice"
    );
}

#[tokio::test]
async fn acp_failures_are_explained_and_cancellation_is_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let agent = fake_acp();
    let probe = agent.probe().await;
    assert!(
        probe.available && probe.version.as_deref() == Some("9.9"),
        "{probe:?}"
    );

    let (ctx, _events) = context();
    let error = agent
        .run(&task(dir.path(), "CRASH", true), &ctx)
        .await
        .result
        .unwrap_err();
    assert!(error.to_string().contains("out of cheese"), "{error}");
    let error = agent
        .run(&task(dir.path(), "something else", true), &ctx)
        .await
        .result
        .unwrap_err();
    assert!(error.to_string().contains("refused"), "{error}");

    let started = Instant::now();
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let report = agent.run(&task(dir.path(), "HANG", true), &ctx).await;
    assert_eq!(report.result, Err(AgentError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn acp_agent_uses_the_configured_model_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let agent = fake_acp();
    let (ctx, _events) = context();
    let ask = async |model: Option<&str>| {
        let task = AgentTask {
            model: model.map(String::from),
            ..task(dir.path(), "MODEL", false)
        };
        let report = agent.run(&task, &ctx).await;
        (report.result, report.model)
    };
    let used = |m: &str| (Ok(m.to_string()), Some(m.to_string()));
    assert_eq!(ask(None).await, used("small"));
    assert_eq!(ask(Some("large")).await, used("large"));
    let error = ask(Some("huge")).await.0.unwrap_err().to_string();
    assert!(error.contains("only small, large"), "{error}");
}

#[tokio::test]
async fn a_continued_acp_session_is_not_charged_twice() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _events) = context();
    for (session, cost) in [("s1", Cost::Estimated { usd: 0.5 }), ("s2", Cost::Unknown)] {
        let task = AgentTask {
            resume_session: Some(session.into()),
            continued_prompt: Some("WRITE a.txt".into()),
            ..task(dir.path(), "not used", true)
        };
        let report = fake_acp().run(&task, &ctx).await;
        assert_eq!(report.result.unwrap(), "yes written");
        assert_eq!(report.cost, cost, "{session}");
    }
}

#[tokio::test]
async fn a_missing_program_is_unavailable() {
    let toml = "[agents.x]\nadapter = \"acp\"\ncommand = \"no-such-program-here\"";
    let agent = AcpAgent::new(&Config::load(&[("t".into(), toml.into())]).unwrap().agents["x"]);
    let probe = agent.probe().await;
    assert!(!probe.available && probe.detail.contains("no-such-program-here"));
}

/// Replays prepared replies and records what the model would have seen.
struct Script {
    replies: Mutex<VecDeque<ChatResponse>>,
    seen: Mutex<Vec<Message>>,
    tools: Mutex<Vec<ToolSpec>>,
}

#[async_trait]
impl ModelProvider for Script {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: false,
            tools: true,
        }
    }
    async fn complete(
        &self,
        request: &ChatRequest<'_>,
        _: &OnText<'_>,
        _: &CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        *self.seen.lock().unwrap() = request.messages.to_vec();
        *self.tools.lock().unwrap() = request.tools.to_vec();
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .filter(|r| r.text != "INTERRUPTED")
            .ok_or(ProviderError::Interrupted("cut".into()))
    }
    async fn models(&self) -> Result<Vec<String>, ProviderError> {
        Ok(vec![])
    }
}

fn call(name: &str, arguments: Value) -> ChatResponse {
    ChatResponse {
        tool_calls: vec![ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: arguments.to_string(),
        }],
        usage: Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(0),
            cached_tokens: None,
        },
        ..Default::default()
    }
}

fn say(text: &str) -> ChatResponse {
    ChatResponse {
        text: text.into(),
        ..Default::default()
    }
}

fn model_agent(replies: Vec<ChatResponse>) -> (ModelAgent, Arc<Script>) {
    let script = Arc::new(Script {
        replies: Mutex::new(replies.into()),
        seen: Mutex::default(),
        tools: Mutex::default(),
    });
    let pricing = Pricing {
        input_per_mtok: 1.0,
        output_per_mtok: 1.0,
        cached_input_per_mtok: None,
    };
    let agent = ModelAgent {
        provider: Ok(script.clone()),
        model: "m".into(),
        pricing: [("m".to_string(), pricing)].into(),
        max_turns: 20,
        has_tools: true,
        context_tokens: 100_000,
    };
    (agent, script)
}

fn results(script: &Script) -> Vec<String> {
    let seen = script.seen.lock().unwrap();
    seen.iter()
        .filter_map(|m| match m {
            Message::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn model_agent_edits_files_through_checked_tools() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\r\ntwo\r\n").unwrap();
    let (agent, script) = model_agent(vec![
        call(
            "read_file",
            json!({"path": "a.txt", "offset": 2, "limit": 1}),
        ),
        call(
            "edit_file",
            json!({"path": "a.txt", "old_text": "one\ntwo", "new_text": "1\n2"}),
        ),
        call(
            "write_file",
            json!({"path": "../escape.txt", "content": "x"}),
        ),
        call("run_command", json!({"command": ["git", "push"]})),
        call("write_file", json!({"path": 5})),
        call("launch_missiles", json!({})),
        say("done"),
    ]);
    let (context, _events) = context();
    let report = agent.run(&task(dir.path(), "go", true), &context).await;
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "1\r\n2\r\n"
    );
    assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
    let results = results(&script);
    assert_eq!(
        (results[0].as_str(), results[1].as_str()),
        ("two\r\n", "Edited.")
    );
    for (i, part) in [
        (2, "outside"),
        (3, "never allowed"),
        (4, "invalid call"),
        (5, "invalid call"),
    ] {
        assert!(
            results[i].starts_with("Error") && results[i].contains(part),
            "{}",
            results[i]
        );
    }
    assert!(matches!(report.cost, Cost::Estimated { usd } if (usd - 6.0).abs() < 1e-9));
}

#[tokio::test]
async fn searching_does_not_reveal_files_that_may_not_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let init = router_workspace::ProcessSpec::new("git", dir.path()).args(["init", "-q"]);
    let never = CancellationToken::new();
    init.run(None, Duration::from_secs(30), &never)
        .await
        .unwrap();
    std::fs::create_dir(dir.path().join("a")).unwrap();
    for name in [".env", "a/.env.local", "a/code.js"] {
        std::fs::write(dir.path().join(name), "needle\n").unwrap();
    }
    let (agent, script) = model_agent(vec![
        call("search", json!({"pattern": "needle"})),
        call("search", json!({"pattern": "needle", "path": ".env"})),
        call("search", json!({"pattern": "needle", "path": "../"})),
        say("done"),
    ]);
    let (context, _events) = context();
    agent
        .run(&task(dir.path(), "look", false), &context)
        .await
        .result
        .unwrap();
    let found = results(&script);
    assert!(found[0].contains("a/code.js") && !found[0].contains(".env"));
    assert!(found[1].contains("not permitted") && found[2].contains("not permitted"));
}

#[tokio::test]
async fn read_only_tasks_cannot_write_even_if_the_model_tries() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, script) = model_agent(vec![
        call("write_file", json!({"path": "a", "content": "x"})),
        say("ok"),
    ]);
    let (context, _events) = context();
    agent
        .run(&task(dir.path(), "go", false), &context)
        .await
        .result
        .unwrap();
    assert!(results(&script)[0].contains("read-only") && !dir.path().join("a").exists());
}

#[tokio::test]
async fn model_agent_survives_interruptions_but_not_endless_ones() {
    let dir = tempfile::tempdir().unwrap();
    let cut = || say("INTERRUPTED");
    let (agent, _script) = model_agent(vec![
        cut(),
        cut(),
        call("list_files", json!({})),
        cut(),
        say("done"),
    ]);
    let (context, _events) = context();
    let report = agent.run(&task(dir.path(), "go", false), &context).await;
    assert_eq!(report.result.unwrap(), "done");
    let (agent, _script) = model_agent(vec![cut(), cut(), cut(), say("never reached")]);
    let report = agent.run(&task(dir.path(), "go", false), &context).await;
    assert!(matches!(report.result, Err(AgentError::Unavailable(_))));
}

#[tokio::test]
async fn model_agent_knows_which_commands_it_may_run() {
    let dir = tempfile::tempdir().unwrap();
    let offered = async |policy: PermissionPolicy| {
        let (agent, script) = model_agent(vec![say("done")]);
        let (mut context, _events) = context();
        context.policy = Arc::new(policy);
        let report = agent.run(&task(dir.path(), "go", false), &context).await;
        report.result.unwrap();
        let tools = script.tools.lock().unwrap();
        let tool = tools.iter().find(|t| t.name == "run_command");
        tool.map(|t| t.description.to_string())
    };
    let list = PermissionPolicy {
        allow_commands: vec!["make check".into()],
        ..Default::default()
    };
    assert!(
        offered(list)
            .await
            .unwrap()
            .contains("permitted, with any further arguments: make check")
    );
    let none = PermissionPolicy {
        shell: ShellMode::Deny,
        ..Default::default()
    };
    assert_eq!(offered(none).await, None);
}

#[tokio::test]
async fn model_agent_does_not_pay_for_a_loop() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), "text").unwrap();
    let again = || call("read_file", json!({"path": "a"}));
    let (agent, script) = model_agent((0..20).map(|_| again()).collect());
    let (context, _events) = context();
    let report = agent.run(&task(dir.path(), "go", false), &context).await;
    let error = report.result.unwrap_err().to_string();
    assert!(error.contains("repeating"), "{error}");
    assert_eq!(script.replies.lock().unwrap().len(), 14);
    let results = results(&script);
    assert_eq!(results[0], "text");
    assert!(results[2].contains("Do something else"));
}

#[tokio::test]
async fn model_agent_stops_at_the_cost_limit() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, _script) = model_agent(vec![call("list_files", json!({})), say("never reached")]);
    let (context, _events) = context();
    let limited = AgentTask {
        max_cost_usd: Some(0.5),
        ..task(dir.path(), "go", false)
    };
    let report = agent.run(&limited, &context).await;
    assert_eq!(report.result, Err(AgentError::Budget));
    assert_eq!(
        report.cost.usd(),
        Some(1.0),
        "what was spent is still reported"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_do_not_lead_out_of_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::os::unix::fs::symlink(dir.path(), work.join("link")).unwrap();
    let (agent, script) = model_agent(vec![
        call("write_file", json!({"path": "link/x", "content": "x"})),
        say("ok"),
    ]);
    let (context, _events) = context();
    agent
        .run(&task(&work, "go", true), &context)
        .await
        .result
        .unwrap();
    assert!(results(&script)[0].contains("outside") && !dir.path().join("x").exists());
}

#[tokio::test]
async fn manual_agent_exports_a_brief_outside_the_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("run1");
    std::fs::create_dir(&work).unwrap();
    let agent = ManualAgent {
        name: "freebuff".into(),
        directory: dir.path().join("handoffs"),
    };
    let (context, _events) = context();
    let path = agent
        .run(&task(&work, "THE BRIEF", true), &context)
        .await
        .handoff
        .unwrap();
    assert!(std::fs::read_to_string(path).unwrap().contains("THE BRIEF"));
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
}

#[test]
fn registry_builds_every_configured_agent() {
    let toml = "[agents.mine]\nadapter = \"worker\"\ncommand = \"x\"\n[agents.mine.options]\ncapabilities = [\"file_editing\"]";
    let config = Config::load(&[("t".into(), toml.into())]).unwrap();
    let setup = Setup {
        handoffs: "h".into(),
        node_worker: None,
    };
    let registry = Registry::from_config(&config, &setup);
    assert!(config.agents.keys().all(|id| registry.get(id).is_some()));
    assert!(
        registry
            .get("mine")
            .unwrap()
            .capabilities()
            .contains(&Capability::FileEditing)
    );
}
