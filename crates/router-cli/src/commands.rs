//! What each command does, in terms of engine operations.

use crate::{Cli, Command, ConfigAction, QuotaAction, RunArgs, follow::Follower, render, setup};
use router_core::{RunRecord, RunState, config::History, quota::Observation, run::RunRequest};
use router_engine::{App, Choice, Engine, Execution, Paths, doctor::Status};
use router_store::RunView;
use serde::Serialize;
use std::{
    io::{IsTerminal, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub type Failure = Box<dyn std::error::Error + Send + Sync>;
type Outcome = Result<ExitCode, Failure>;

/// The run stopped and needs a person.
const STOPPED: u8 = 2;
const CANCELLED: u8 = 130;

struct Session {
    app: App,
    directory: PathBuf,
    json: bool,
}

pub async fn execute(cli: Cli) -> Outcome {
    let directory = match cli.repo {
        Some(path) => std::path::absolute(path)?,
        None => std::env::current_dir()?,
    };
    let paths = Paths::from_env()?;
    let s = Session {
        app: match cli.command {
            Command::Doctor
            | Command::Config {
                action: Some(ConfigAction::Path),
            } => App::open_to_examine(paths).await?,
            _ => App::open(paths).await?,
        },
        directory,
        json: cli.json,
    };
    match cli.command {
        Command::Run(args) => Box::pin(s.run(args)).await,
        Command::Runs { limit } => s.runs(limit).await,
        Command::Inspect { run } => s.inspect(&run).await,
        Command::Logs { run, follow } => s.logs(&run, follow).await,
        Command::Diff { run } => s.diff(&run).await,
        Command::Resume { run, max_cost } => {
            let (run, engine) = s.find(&run).await?;
            let execution = engine.resume_with(run.id, max_cost).await?;
            Box::pin(s.drive(&engine, execution, s.interactive(false))).await
        }
        Command::Cancel { run } => {
            let (run, engine) = s.find(&run).await?;
            let done = engine.cancel(run.id).await?;
            println!(
                "{}",
                if done {
                    "Cancelled. Its workspace is kept; `router resume` continues it."
                } else {
                    "The run has already come to an end."
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Approve {
            run,
            accept_concerns,
            pr,
        } => {
            let choice = if pr {
                Choice::PullRequest { accept_concerns }
            } else if accept_concerns {
                Choice::ApproveDespiteConcerns
            } else {
                Choice::Approve
            };
            Box::pin(s.decide(&run, choice)).await
        }
        Command::Reject { run, comment } => {
            Box::pin(s.decide(&run, Choice::Reject { comment })).await
        }
        Command::Revise { run, comment } => {
            Box::pin(s.decide(&run, Choice::RequestChanges { comment })).await
        }
        Command::Clean { run, force } => s.clean(run, force).await,
        Command::Prune {
            dry_run,
            older_than,
        } => {
            let pruned = match older_than {
                Some(days) => {
                    let history = History {
                        keep_days: Some(days),
                        ..Default::default()
                    };
                    s.app.prune_with(&history, dry_run).await?
                }
                None => s.app.prune(dry_run).await?,
            };
            s.show(&pruned, || render::pruned(&pruned, dry_run))
        }
        Command::Agents => s.agents().await,
        Command::Providers => s.providers().await,
        Command::Stats => {
            let stats = s.app.store.stats().await?;
            s.show(&stats, || render::stats(&stats))
        }
        Command::Quota { action: None } => s.quota().await,
        Command::Quota {
            action: Some(QuotaAction::Record),
        } => s.record_quota().await,
        Command::Init { enable, project } => {
            if project {
                setup::project(&s.app, &s.directory).await?;
            } else {
                setup::global(&s.app, enable).await?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Config { action } => s.config(action.unwrap_or(ConfigAction::Show)).await,
        Command::Doctor => {
            let checks = s.app.doctor(&s.directory).await;
            let _ = s.show(&checks, || render::checks(&checks))?;
            let healthy = checks.iter().all(|c| c.status != Status::Problem);
            Ok(if healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Serve { port } => s.serve(port).await,
    }
}

impl Session {
    fn show<T: Serialize>(&self, value: &T, text: impl FnOnce() -> String) -> Outcome {
        if self.json {
            println!("{}", serde_json::to_string_pretty(value)?);
        } else {
            println!("{}", text().trim_end());
        }
        Ok(ExitCode::SUCCESS)
    }

    fn interactive(&self, no_input: bool) -> bool {
        !no_input && !self.json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }

    async fn find(&self, id: &str) -> Result<(RunRecord, Engine), Failure> {
        let run = self.app.store.find_run(id).await?.run;
        let engine = self.app.engine_for(&run).await?;
        Ok((run, engine))
    }

    async fn run(&self, args: RunArgs) -> Outcome {
        let mut task = args.task.unwrap_or_default();
        if task == "-" {
            task.clear();
            std::io::stdin().read_to_string(&mut task)?;
        }
        let issue = match args.issue {
            Some(number) => Some(self.app.issue(&self.directory, number).await?),
            None => None,
        };
        if let Some(issue) = &issue {
            task = format!("Resolve issue #{}. {task}", issue.number);
            if !self.json {
                let author = issue.author.as_deref().unwrap_or("somebody");
                let text = format!("#{} by {author}: {}", issue.number, issue.title);
                println!("{}", render::clean(&text));
            }
        }
        let engine = self.app.engine(&self.directory).await?;
        let request = RunRequest {
            task,
            repo: self.directory.clone(),
            profile: args
                .profile
                .unwrap_or_else(|| engine.config().default_profile.clone()),
            role: args.role,
            agent: args.agent,
            role_agents: args.assignments.into_iter().collect(),
            model: args.model,
            max_cost_usd: args.max_cost,
            complexity: args.complexity,
            risk: args.risk,
            issue,
            plan: args.plan,
            review: args.review,
        };
        if let Err(error) = self.app.prune(false).await {
            tracing::warn!(%error, "old runs could not be deleted");
        }
        let execution = engine.submit(request).await?;
        if !self.json {
            println!(
                "Run {} ({} profile)",
                execution.run.short_id(),
                execution.run.request.profile
            );
        }
        Box::pin(self.drive(&engine, execution, self.interactive(args.no_input))).await
    }

    /// Drives a run while showing its events, asking at approval gates.
    async fn drive(&self, engine: &Engine, execution: Execution, interactive: bool) -> Outcome {
        let id = execution.run.id;
        // Events that led to a resumed run were shown when they happened.
        let known = self.app.store.steps(id).await?.is_empty();
        let cursor = if known {
            0
        } else {
            self.app.store.last_event_id().await?
        };
        let mut follower = Follower::new(&self.app.store, id, cursor, self.json);
        let mut execution = execution;
        loop {
            let cancel = CancellationToken::new();
            let interrupt = tokio::spawn(stop_on_ctrl_c(cancel.clone()));
            let run = follower.until(engine.drive(execution, cancel)).await;
            interrupt.abort();
            let run = run??;
            if !interactive
                || !matches!(
                    run.state,
                    RunState::AwaitingPlanApproval | RunState::AwaitingFinalApproval
                )
            {
                return self.finish(&run);
            }
            match self.ask(engine, &run).await? {
                Some(choice) => execution = engine.decide(id, choice).await?,
                None => return self.finish(&run),
            }
        }
    }

    async fn ask(&self, engine: &Engine, run: &RunRecord) -> Result<Option<Choice>, Failure> {
        let planning = run.state == RunState::AwaitingPlanApproval;
        println!("\n{}", self.summary(run));
        loop {
            let question = if planning {
                "Start this plan? [a]pprove, [c]hange, [r]eject, [l]ater: "
            } else {
                "Integrate this change? [d]iff, [a]pprove, [c]hange, [r]eject, [l]ater: "
            };
            match setup::ask(question)?.to_ascii_lowercase().as_str() {
                "a" | "approve" if !planning && run.open_concerns().is_some() => {
                    let answer = setup::ask(
                        "The points above leave open whether this change is right. Type \"accept\" to integrate it anyway: ",
                    )?;
                    if answer.eq_ignore_ascii_case("accept") {
                        return Ok(Some(Choice::ApproveDespiteConcerns));
                    }
                }
                "a" | "approve" => return Ok(Some(Choice::Approve)),
                "r" | "reject" => return Ok(Some(Choice::Reject { comment: None })),
                "l" | "later" | "" => return Ok(None),
                "d" | "diff" if !planning => {
                    println!("{}", render::diff(&engine.diff(run).await?.1))
                }
                "c" | "change" => {
                    let comment = setup::ask("What should be different? ")?;
                    if !comment.is_empty() {
                        return Ok(Some(Choice::RequestChanges { comment }));
                    }
                }
                _ => {}
            }
        }
    }

    /// What a person needs to know to decide about a run.
    fn summary(&self, run: &RunRecord) -> String {
        let mut parts = Vec::new();
        if run.state == RunState::AwaitingPlanApproval
            && let Some(plan) = &run.plan
        {
            parts.push(render::clean(&plan.to_markdown()));
        } else {
            parts.extend(run.skipped.iter().map(|(role, why)| {
                let text = format!("No {role} took part: {}", render::clean(why));
                render::paint(render::Tone::Warn, &text)
            }));
            parts.push(match (&run.verification, run.verified) {
                (Some(v), _) => render::verification(v),
                (None, Some(true)) => render::paint(render::Tone::Good, "Checks passed."),
                (None, Some(false)) => render::paint(render::Tone::Bad, "Checks failed."),
                _ => render::paint(render::Tone::Warn, "Unverified: no checks were run."),
            });
            if let Some(combined) = &run.combined {
                parts.push(format!(
                    "Together with newer commits of the target branch:\n{}",
                    render::verification(&combined.verification)
                ));
            }
            parts.extend(run.review.as_ref().map(render::review));
        }
        parts.join("\n")
    }

    fn finish(&self, run: &RunRecord) -> Outcome {
        if self.json {
            println!("{}", serde_json::to_string(run)?);
        } else {
            let id = run.short_id();
            println!();
            match run.state {
                RunState::Completed => match &run.integrated_commit {
                    None if run.pull_request.is_some() => {
                        let url = run.pull_request.as_deref().unwrap_or_default();
                        println!("Pull request: {}", render::clean(url));
                    }
                    Some(commit) => println!("Integrated as {}.", &commit[..commit.len().min(10)]),
                    // The answer has already been streamed.
                    None => println!("Done."),
                },
                RunState::AwaitingPlanApproval | RunState::AwaitingFinalApproval => {
                    println!("{}\n", self.summary(run));
                    let accept = if run.state == RunState::AwaitingFinalApproval
                        && run.open_concerns().is_some()
                    {
                        " --accept-concerns"
                    } else {
                        ""
                    };
                    println!(
                        "Waiting for you: router diff {id}, router approve {id}{accept}, router revise {id} -m \"...\", router reject {id}"
                    );
                }
                RunState::AwaitingHandoff => {
                    let brief = run
                        .handoff_file
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    let place = run
                        .workspace
                        .as_ref()
                        .map(|w| w.worktree.display().to_string())
                        .unwrap_or_default();
                    println!(
                        "Your turn. Brief: {brief}\nWork in:  {place}\nThen run: router resume {id}"
                    );
                }
                _ => {}
            }
            if let Some(error) = &run.error {
                println!(
                    "{}",
                    render::paint(render::Tone::Bad, &render::clean(error))
                );
            }
            if run.state.is_stopped() {
                println!(
                    "Continue with `router resume {id}`, or look at it with `router inspect {id}`."
                );
            }
        }
        Ok(match run.state {
            RunState::Cancelled => ExitCode::from(CANCELLED),
            RunState::Failed | RunState::NeedsAttention => ExitCode::from(STOPPED),
            _ => ExitCode::SUCCESS,
        })
    }

    async fn decide(&self, id: &str, choice: Choice) -> Outcome {
        let (run, engine) = self.find(id).await?;
        let approving = !matches!(
            choice,
            Choice::Reject { .. } | Choice::RequestChanges { .. }
        );
        let execution = engine.decide(run.id, choice).await?;
        let code = Box::pin(self.drive(&engine, execution, self.interactive(false))).await?;
        // Approved, but not integrated: scripts have to be able to tell.
        let now = self.app.store.get_run(run.id).await?.run.state;
        Ok(if approving && now == RunState::AwaitingFinalApproval {
            ExitCode::from(STOPPED)
        } else {
            code
        })
    }

    async fn runs(&self, limit: u32) -> Outcome {
        let runs = self.app.store.list_runs(limit).await?;
        self.show(&runs, || match runs.as_slice() {
            [] => "No runs yet. Start one with `router run \"...\"`.".into(),
            runs => runs
                .iter()
                .map(render::run_line)
                .collect::<Vec<_>>()
                .join("\n"),
        })
    }

    async fn inspect(&self, id: &str) -> Outcome {
        let view = self.app.store.find_run(id).await?;
        let steps = self.app.store.steps(view.run.id).await?;
        let tests = self.app.store.tests(view.run.id).await?;
        if self.json {
            let decisions = self.app.store.decisions(view.run.id).await?;
            let all = serde_json::json!({"run": view, "steps": steps, "tests": tests, "decisions": decisions});
            return self.show(&all, String::new);
        }
        let run = &view.run;
        println!(
            "{}\n\n{}\n",
            render::run_line(&view),
            render::clean(&run.request.task)
        );
        println!("Repository: {}", run.request.repo.display());
        if let Some(w) = &run.workspace {
            println!("Workspace:  {} ({})", w.worktree.display(), w.branch);
        }
        if let Some(a) = &run.assessment {
            println!(
                "Assessment: {} task, {} complexity, {} risk",
                a.kind, a.complexity, a.risk
            );
        }
        if let Some(change) = &run.change_risk {
            let why = render::clean(&change.signals.join("; "));
            println!("Change:     {} risk  {why}", change.level);
        }
        let sessions = steps.iter().filter(|s| s.session_id.is_some()).count();
        println!("Sessions:   {} ({sessions} with a known id)", steps.len());
        if let Some(plan) = &run.plan {
            println!(
                "\n{}\n{}",
                render::paint(render::Tone::Strong, "Plan"),
                render::clean(&plan.to_markdown())
            );
        }
        println!("\n{}", render::paint(render::Tone::Strong, "Steps"));
        for step in &steps {
            let time = step.duration_ms.map(render::duration).unwrap_or_default();
            println!(
                "  {:<12} {:<10} {:<10} {time:>7}  {}{}",
                step.role,
                step.agent,
                format!("{:?}", step.status).to_lowercase(),
                render::cost(step.cost),
                render::usage(&step.usage)
            );
            if let Some(error) = &step.error {
                println!("    {}", render::clean(error));
            }
        }
        if !tests.is_empty() {
            println!("\n{}", render::paint(render::Tone::Strong, "Checks"));
            for t in &tests {
                let word = if t.passed { "passed" } else { "failed" };
                println!(
                    "  #{} {:<8} `{}` {word} in {}",
                    t.attempt,
                    t.stage,
                    render::clean(&t.command),
                    render::duration(t.duration_ms)
                );
            }
        }
        for v in [
            run.verification.as_ref(),
            run.combined.as_ref().map(|c| &c.verification),
        ]
        .into_iter()
        .flatten()
        {
            println!("\n{}", render::verification(v));
        }
        if let Some(review) = &run.review {
            println!("\n{}", render::review(review));
        } else if let Some(answer) = &run.answer {
            println!("\n{}", render::clean(answer));
        }
        if let Some(error) = &run.error {
            println!(
                "\n{}",
                render::paint(render::Tone::Bad, &render::clean(error))
            );
        }
        Ok(ExitCode::SUCCESS)
    }

    async fn logs(&self, id: &str, follow: bool) -> Outcome {
        let run = self.app.store.find_run(id).await?.run;
        let mut follower = Follower::new(&self.app.store, run.id, 0, self.json);
        let progressing = async {
            // Stops when the run pauses, ends, or loses its process.
            let running = |v: &RunView| v.run.state.is_active() && !v.interrupted;
            while follow
                && self
                    .app
                    .store
                    .get_run(run.id)
                    .await
                    .is_ok_and(|v| running(&v))
            {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        follower.until(progressing).await?;
        Ok(ExitCode::SUCCESS)
    }

    async fn diff(&self, id: &str) -> Outcome {
        let (run, engine) = self.find(id).await?;
        let (files, diff) = engine.diff(&run).await?;
        let diff = self.app.store.redactor().redact(&diff);
        self.show(&serde_json::json!({"files": files, "diff": diff}), || {
            if diff.is_empty() {
                "No changes.".into()
            } else {
                render::diff(&diff)
            }
        })
    }

    async fn clean(&self, id: Option<String>, force: bool) -> Outcome {
        let mut removed = 0;
        match id {
            Some(id) => {
                let (run, engine) = self.find(&id).await?;
                removed += u32::from(engine.clean(run.id, force).await?);
            }
            None => {
                let runs = self.app.store.list_runs(1000).await?;
                let finished = runs.into_iter().map(|v| v.run).filter(|r| {
                    r.state.is_terminal()
                        && r.workspace.as_ref().is_some_and(|w| w.worktree.exists())
                });
                for run in finished {
                    let engine = self.app.engine_for(&run).await?;
                    match engine.clean(run.id, false).await {
                        Ok(done) => removed += u32::from(done),
                        Err(e) => eprintln!("{}: {e}", run.short_id()),
                    }
                }
            }
        }
        println!("Removed {removed} workspace(s).");
        Ok(ExitCode::SUCCESS)
    }

    async fn quota(&self) -> Outcome {
        let engine = self.app.engine(&self.directory).await?;
        let details = engine.refresh_quota(chrono::TimeDelta::zero()).await?;
        let known = self.app.store.quota().await?;
        let value = serde_json::json!({"windows": known, "details": details});
        self.show(&value, || render::quota(&known, &details))
    }

    async fn record_quota(&self) -> Outcome {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        let seen = status_line_quota(&text, chrono::Utc::now())?;
        for observation in &seen {
            self.app.store.save_quota(observation).await?;
        }
        println!("{}", render::quota_line(&seen));
        Ok(ExitCode::SUCCESS)
    }

    async fn agents(&self) -> Outcome {
        let config = self.app.config(Some(&self.directory)).await?.config;
        let registry = self.app.registry(&config);
        let probes = registry.probe(config.agents.keys().cloned()).await;
        let rows: Vec<_> = config
            .agents
            .iter()
            .map(|(id, agent)| {
                let capabilities = registry.get(id).map(|a| a.capabilities()).unwrap_or_default();
                serde_json::json!({
                    "id": id, "enabled": agent.enabled, "adapter": agent.adapter, "model": agent.model,
                    "cost_tier": agent.cost_tier, "strength": agent.strength,
                    "capabilities": capabilities, "probe": probes.get(id),
                })
            })
            .collect();
        self.show(&rows, || {
            let mut out = String::new();
            for (id, agent) in &config.agents {
                let Some(probe) = probes.get(id) else {
                    continue;
                };
                let status = match (agent.enabled, probe.available) {
                    (true, true) => render::paint(render::Tone::Good, "ready"),
                    (true, false) => render::paint(render::Tone::Bad, "unavailable"),
                    (false, _) => render::paint(render::Tone::Dim, "disabled"),
                };
                let version = probe.version.as_deref().unwrap_or("");
                out.push_str(&format!(
                    "{id} {version}  {status}  {} cost, strength {}\n",
                    agent.cost_tier, agent.strength
                ));
                out.push_str(&format!("  {}\n", render::clean(&probe.detail)));
                let capabilities = registry
                    .get(id)
                    .map(|a| a.capabilities())
                    .unwrap_or_default();
                let list: Vec<_> = capabilities.iter().map(|c| c.as_str()).collect();
                out.push_str(&format!(
                    "  {}\n",
                    render::paint(render::Tone::Dim, &list.join(", "))
                ));
            }
            out
        })
    }

    async fn providers(&self) -> Outcome {
        let config = self.app.config(Some(&self.directory)).await?.config;
        let rows: Vec<_> = config
            .providers
            .iter()
            .map(|(id, p)| {
                let set = p.api_key_env.as_ref().map(|n| std::env::var_os(n).is_some_and(|v| !v.is_empty()));
                let agents: Vec<_> =
                    config.agents.iter().filter(|(_, a)| a.provider.as_ref() == Some(id)).map(|(id, _)| id).collect();
                serde_json::json!({"id": id, "base_url": p.base_url, "api_key_env": p.api_key_env,
                    "api_key_set": set, "streaming": p.streaming, "tools": p.tools, "agents": agents})
            })
            .collect();
        self.show(&rows, || {
            if rows.is_empty() {
                return "No model providers are configured. Add one under [providers] in the configuration.".into();
            }
            let line = |r: &serde_json::Value| {
                let key = match (r["api_key_env"].as_str(), r["api_key_set"].as_bool()) {
                    (Some(name), Some(true)) => format!("{name} is set"),
                    (Some(name), _) => format!("{name} is NOT set"),
                    _ => "no key".into(),
                };
                format!("{}  {}  {key}", r["id"].as_str().unwrap_or(""), r["base_url"].as_str().unwrap_or(""))
            };
            rows.iter().map(line).collect::<Vec<_>>().join("\n")
        })
    }

    async fn config(&self, action: ConfigAction) -> Outcome {
        match action {
            ConfigAction::Show => {
                let root = router_workspace::Repo::discover(&self.directory).await;
                let root = root.as_ref().map_or(self.directory.as_path(), |r| r.root());
                let mut config = self.app.config(Some(root)).await?.config;
                // Header values may contain credentials.
                for provider in config.providers.values_mut() {
                    provider
                        .headers
                        .values_mut()
                        .for_each(|v| *v = "[hidden]".into());
                }
                println!("{}", serde_json::to_string_pretty(&config)?);
            }
            ConfigAction::Path => {
                println!("Configuration: {}", self.app.paths.config_file.display());
                println!(
                    "Project:       {}",
                    Paths::project_config(Path::new("<repository>")).display()
                );
                println!("Data:          {}", self.app.paths.data.display());
            }
            ConfigAction::Trust => {
                let repo = router_workspace::Repo::discover(&self.directory).await?;
                let path = self.app.trust_project_config(repo.root()).await?;
                println!("Trusted {} as it is now.", path.display());
            }
        }
        Ok(ExitCode::SUCCESS)
    }

    async fn serve(&self, port: Option<u16>) -> Outcome {
        let config = self.app.config(Some(&self.directory)).await?.config;
        let port = port.unwrap_or(config.server.port);
        if let Err(error) = self.app.prune(false).await {
            tracing::warn!(%error, "old runs could not be deleted");
        }
        let server = router_server::Server::bind(self.app.clone(), self.directory.clone(), port)
            .await
            .map_err(|e| format!("could not listen on 127.0.0.1:{port}: {e}"))?;
        if self.json {
            println!(
                "{}",
                serde_json::json!({"origin": server.origin(), "token": server.token()})
            );
        } else {
            println!(
                "Dashboard: {}\nKeep this address private: it grants control of your runs. Ctrl+C stops the server.",
                server.url()
            );
        }
        server
            .serve(async {
                let _ = tokio::signal::ctrl_c().await;
                eprintln!("Stopping; active runs can be resumed later.");
            })
            .await?;
        Ok(ExitCode::SUCCESS)
    }
}

/// The first Ctrl+C stops the run cleanly, the second one ends the program.
async fn stop_on_ctrl_c(cancel: CancellationToken) {
    if tokio::signal::ctrl_c().await.is_err() {
        return;
    }
    eprintln!("\nStopping the run; press Ctrl+C again to quit immediately.");
    cancel.cancel();
    if tokio::signal::ctrl_c().await.is_ok() {
        std::process::exit(i32::from(CANCELLED));
    }
}

/// Reads the documented `rate_limits` of the JSON that Claude Code passes to a
/// status line. They are absent before the first reply and without a plan.
fn status_line_quota(
    text: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<Observation>, serde_json::Error> {
    let value: serde_json::Value = serde_json::from_str(text)?;
    let windows = ["five_hour", "seven_day"].into_iter().filter_map(|name| {
        let window = value.get("rate_limits")?.get(name)?;
        let used = window.get("used_percentage")?.as_f64()?;
        let resets_at = window.get("resets_at").and_then(|v| v.as_i64());
        Some(Observation {
            account: "claude".into(),
            window: name.into(),
            used_percent: Some(used),
            limited: used >= 100.0,
            resets_at: resets_at.and_then(|s| chrono::DateTime::from_timestamp(s, 0)),
            observed_at: now,
            source: "status line".into(),
        })
    });
    Ok(windows.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_line_tells_the_limits_if_there_are_any() {
        let text = r#"{"model": {"id": "m"}, "rate_limits": {"five_hour": {"used_percentage": 23.5, "resets_at": 1738425600}}}"#;
        let seen = status_line_quota(text, chrono::Utc::now()).unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].used_percent, Some(23.5));
        assert_eq!(seen[0].resets_at.unwrap().timestamp(), 1738425600);
        let none = status_line_quota("{}", chrono::Utc::now()).unwrap();
        assert!(none.is_empty());
        assert!(status_line_quota("no", chrono::Utc::now()).is_err());
    }
}
