//! Runs one agent step: choose an agent, supervise it, account for it, and
//! fall back to another agent if it fails.

use crate::{
    driver::{Driver, Halt, Phase, millis},
    engine::open,
};
use router_agents::{AgentContext, AgentError, AgentEvent, AgentReport, AgentTask, QuotaWindow};
use router_core::{
    Capability, Cost, CostTier, EventKind, Role, Usage,
    budget::{Budget, Spent},
    config::{Adapter, Profile},
    handoff::Plan,
    quota::{self, Observation},
    routing::{self, Candidate, History, Query, RoutingError},
};
use router_store::{Fate, StepRecord, StepStatus};
use router_workspace::verify;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::unbounded_channel;
use uuid::Uuid;

/// Streamed text is stored in pieces of about this size, or this often.
const FLUSH_BYTES: usize = 2048;
const FLUSH_EVERY: Duration = Duration::from_millis(400);
/// How old what is known about a subscription's limits may be before asking.
const QUOTA_AGE: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

pub(crate) struct Done {
    pub text: String,
    pub agent: String,
    pub step: Uuid,
    pub handoff: Option<PathBuf>,
}

pub(crate) struct Prompt {
    pub full: String,
    /// For the author of the latest change, if its session can be continued.
    pub continued: Option<String>,
}

impl From<String> for Prompt {
    fn from(full: String) -> Self {
        Self {
            full,
            continued: None,
        }
    }
}

const PARTIAL_WORK: &str = "\n\n## State of the directory\n\nAnother agent started on this and did not \
finish. What it changed is still there and may be incomplete: look at it first, then keep, correct or \
replace it.";

struct Supervised {
    agent: AgentReport,
    /// Whether it used any tool before it ended.
    tried: bool,
}

impl Driver<'_> {
    pub async fn agent(
        &mut self,
        role: Role,
        prompt: impl Into<Prompt>,
        escalating: bool,
    ) -> Phase<Done> {
        let mut prompt = prompt.into();
        let profile = self.profile()?;
        let mut failed: Vec<String> = Vec::new();
        let mut last_error = String::new();
        for _ in 0..self.engine.config.limits.max_agents_per_step {
            let (budget, spent) = self.budget(&profile).await?;
            let route = match self.route(role, &profile, escalating, &failed).await? {
                Ok(route) => route,
                Err(_) if !failed.is_empty() => break,
                Err(e) => return Err(Halt::Attention(e.to_string())),
            };
            let agent = route.agent.clone();
            let model = self
                .run
                .request
                .model
                .clone()
                .or_else(|| self.engine.config.agents[&agent].model.clone());
            self.event(EventKind::Routed {
                role,
                agent: agent.clone(),
                model: model.clone(),
                reasons: route.reasons,
                rejected: route.rejected,
            })
            .await?;
            let new_author = role.writes() && !self.run.authors.contains(&agent);
            if new_author {
                // Recorded before it starts: even an interrupted agent may
                // have written something.
                self.run.authors.push(agent.clone());
                self.save().await?;
            }
            let (step, report) = {
                let places = self.places(&agent);
                let tickets = self.occupy(&places).await?;
                let limits = (budget.usd_left(&spent), budget.seconds_left(&spent));
                let report = Box::pin(self.supervise(role, &agent, model, &prompt, limits)).await?;
                self.vacate(tickets).await?;
                report
            };
            match report.agent.result {
                Ok(text) => {
                    return Ok(Done {
                        text,
                        agent,
                        step,
                        handoff: report.agent.handoff,
                    });
                }
                Err(AgentError::Cancelled) => return Err(Halt::Cancelled),
                Err(AgentError::Budget) => {
                    return Err(Halt::Attention("the cost limit was reached".into()));
                }
                Err(e) => {
                    if role.writes() && report.tried {
                        prompt.continued = None;
                        if !prompt.full.ends_with(PARTIAL_WORK) {
                            prompt.full.push_str(PARTIAL_WORK);
                        }
                    } else if new_author {
                        // It never got to do anything.
                        self.run.authors.retain(|a| *a != agent);
                        self.save().await?;
                    }
                    last_error = format!("{agent}: {e}");
                    self.warn(format!("{agent} could not complete the {role} step: {e}"))
                        .await?;
                    failed.push(agent);
                }
            }
            // The user asked for this agent; do not quietly use another.
            if self.run.request.agent_for(role).is_some() {
                break;
            }
        }
        Err(Halt::Attention(format!(
            "no agent could complete the {role} step ({last_error})"
        )))
    }

    async fn route(
        &mut self,
        role: Role,
        profile: &Profile,
        escalating: bool,
        failed: &[String],
    ) -> Phase<Result<routing::Route, RoutingError>> {
        if self.probes.is_empty() {
            let enabled = self
                .engine
                .config
                .enabled_agents()
                .map(|(id, _)| id.clone());
            self.probes = tokio::select! {
                probes = self.engine.registry.probe(enabled) => probes,
                () = self.cancel.cancelled() => return Err(Halt::Cancelled),
            };
            tokio::select! {
                done = self.engine.refresh_quota(QUOTA_AGE) => { done?; }
                () = self.cancel.cancelled() => return Err(Halt::Cancelled),
            }
        }
        let quota = self.engine.store.quota().await?;
        let models = self.engine.config.agents.iter();
        let models = models.filter_map(|(id, a)| {
            let asked = self.run.request.model.clone().or_else(|| a.model.clone());
            Some((id.clone(), asked?))
        });
        let repo = &self.run.request.repo;
        let models = models.collect();
        let history = self.engine.store.history(role, repo, &models).await?;
        let assessment = self.assessment();
        // Someone else than whoever could not solve it.
        let mut excluded = failed.to_vec();
        if escalating {
            let last = self.engine.store.last_writing_step(self.run.id).await?;
            excluded.extend(last.map(|step| step.agent));
        }
        let today = self.engine.store.sessions_today().await?;
        let used_up = |id: &String| {
            let limit = self.engine.config.agents[id].max_sessions_per_day?;
            (today.get(id).copied().unwrap_or(0) >= limit)
                .then(|| format!("your limit of {limit} sessions per day is used up"))
        };
        let candidates =
            self.probes
                .iter()
                .filter_map(|(id, probe)| {
                    let candidate = Candidate {
                        capabilities: self.engine.registry.get(id)?.capabilities(),
                        unavailable: (!probe.available)
                            .then(|| probe.detail.clone())
                            .or_else(|| used_up(id)),
                        history: history.get(id).map_or_else(Default::default, |samples| {
                            History::similar(samples, assessment.kind, assessment.complexity)
                        }),
                        quota: self.engine.config.agents[id].adapter.account().and_then(
                            |account| {
                                let model = self.engine.config.agents[id].model.as_deref();
                                quota::pressure(&quota, account, model, chrono::Utc::now())
                            },
                        ),
                    };
                    Some((id.clone(), candidate))
                })
                .collect();
        Ok(routing::route(&Query {
            config: &self.engine.config,
            profile,
            role,
            assessment: &assessment,
            candidates: &candidates,
            explicit: self.run.request.agent_for(role),
            escalating,
            exclude: &excluded,
            authors: &self.run.authors,
        }))
    }

    /// Whether an escalation agent could take over right now.
    pub async fn can_escalate(&mut self, profile: &Profile) -> Phase<bool> {
        if profile.escalation.is_empty() || self.run.request.agent_for(Role::Debugger).is_some() {
            return Ok(false);
        }
        let (budget, spent) = self.budget(profile).await?;
        if let Some(near) = budget.nearly(&spent).first() {
            self.warn(format!("Not escalating to another agent: near the {near}"))
                .await?;
            return Ok(false);
        }
        Ok(self
            .route(Role::Debugger, profile, true, &[])
            .await?
            .is_ok())
    }

    /// The limits of this run, unless one of them is used up.
    async fn budget(&mut self, profile: &Profile) -> Phase<(Budget, Spent)> {
        let limits = &self.engine.config.limits;
        let budget = Budget::new(limits, profile, self.run.request.max_cost_usd);
        let spent = self.engine.store.spent(self.run.id).await?;
        if let Some(limit) = budget.exhausted(&spent) {
            return Err(Halt::Attention(format!("the {limit} was reached")));
        }
        for near in budget.nearly(&spent) {
            // The numbers change; the name of the limit does not.
            let name = near.split(" (").next().unwrap_or_default().to_string();
            if self.warned.insert(name) {
                self.warn(format!("This run is near its {near}")).await?;
            }
        }
        Ok((budget, spent))
    }

    /// What a session of this agent takes a place of. Always in this order, so
    /// that two runs cannot wait for each other.
    fn places(&self, agent: &str) -> Vec<(String, u32)> {
        let config = &self.engine.config;
        let settings = &config.agents[agent];
        let provider = settings.provider.as_ref().and_then(|id| {
            let limit = config.providers.get(id)?.max_concurrent?;
            Some((format!("provider {id}"), limit))
        });
        let own = settings
            .max_concurrent
            .map(|limit| (format!("agent {agent}"), limit));
        // A person working on a brief occupies nothing here.
        let any = (settings.adapter != Adapter::Manual)
            .then(|| ("agents".into(), config.limits.max_concurrent_agents));
        own.into_iter().chain(provider).chain(any).collect()
    }

    async fn supervise(
        &mut self,
        role: Role,
        id: &str,
        model: Option<String>,
        prompt: &Prompt,
        (usd_left, seconds_left): (Option<f64>, Option<u64>),
    ) -> Phase<(Uuid, Supervised)> {
        let engine = self.engine;
        let settings = &engine.config.agents[id];
        let Some(agent) = engine.registry.get(id) else {
            return Err(Halt::Attention(format!("agent '{id}' is not registered")));
        };
        let tree = open(&self.run).await?;
        let mut step = StepRecord {
            id: Uuid::new_v4(),
            run_id: self.run.id,
            role,
            agent: id.into(),
            provider: settings.provider.clone(),
            model: model.clone(),
            status: StepStatus::Running,
            started_at: chrono::Utc::now(),
            duration_ms: None,
            usage: Default::default(),
            cost: Cost::Unknown,
            tool_calls: 0,
            session_id: None,
            output: None,
            error: None,
            kind: Some(self.assessment().kind),
            good: None,
            good_reason: None,
            prompt_bytes: None,
            agent_version: self.probes.get(id).and_then(|p| p.version.clone()),
            ended_at: None,
            error_kind: None,
            retries: None,
            fate: Fate::default(),
        };
        engine.store.save_step(&step).await?;
        self.event(EventKind::AgentStarted {
            step_id: step.id,
            role,
            agent: id.into(),
            model: model.clone(),
        })
        .await?;

        let before = if role.writes() {
            None
        } else {
            Some(tree.before().await?)
        };
        // An agent that already worked on this code can continue its session.
        let (resume_session, latest_author) =
            if role.writes() && agent.capabilities().contains(&Capability::SessionResume) {
                let steps = engine.store.steps(self.run.id).await?;
                let mut wrote = steps
                    .into_iter()
                    .rev()
                    .filter(|s| s.role.writes() && s.id != step.id)
                    .peekable();
                let latest = wrote.peek().is_some_and(|s| s.agent == id);
                let own = wrote.find(|s| s.agent == id);
                (own.and_then(|s| s.session_id), latest)
            } else {
                (None, false)
            };
        // Whoever has not seen the latest changes needs to be told all.
        let continued_prompt = prompt
            .continued
            .clone()
            .filter(|_| latest_author && resume_session.is_some());
        let sent = continued_prompt.as_ref().unwrap_or(&prompt.full);
        step.prompt_bytes = u32::try_from(sent.len()).ok();
        let resumed = resume_session.clone();
        let task = AgentTask {
            role,
            prompt: if settings.adapter == Adapter::Manual {
                // It becomes a file, and is probably pasted somewhere.
                engine.store.redactor().redact(&prompt.full)
            } else {
                prompt.full.clone()
            },
            continued_prompt,
            cwd: tree.root().to_path_buf(),
            may_write: role.writes(),
            model,
            resume_session,
            max_cost_usd: usd_left,
        };
        let (sender, mut events) = unbounded_channel();
        let cancel = self.cancel.child_token();
        let mut policy = engine.config.permissions.clone();
        match &self.run.test_plan {
            Some(plan) if !plan.commands.is_empty() => policy.allow_checks(&plan.commands),
            _ => policy.allow_checks(&verify::checks(tree.root(), &engine.config.verify).commands),
        }
        let context = AgentContext {
            events: sender,
            cancel: cancel.clone(),
            policy: Arc::new(policy),
        };
        let started = Instant::now();
        let allowed = engine.config.limits.agent_timeout_secs;
        let limit = Duration::from_secs(allowed.min(seconds_left.unwrap_or(allowed)));

        let mut log = StepLog {
            driver: self,
            step: step.id,
            account: settings.adapter.account(),
            pending: None,
            tool_calls: 0,
        };
        let mut timed_out = false;
        let mut flush = tokio::time::interval(FLUSH_EVERY);
        let deadline = tokio::time::sleep(limit);
        tokio::pin!(deadline);
        let work = agent.run(&task, &context);
        tokio::pin!(work);
        let mut report = loop {
            tokio::select! {
                report = &mut work => break report,
                Some(event) = events.recv() => log.record(event).await?,
                _ = flush.tick() => log.flush_words().await?,
                () = &mut deadline, if !timed_out => {
                    timed_out = true;
                    cancel.cancel();
                }
            }
        };
        while let Ok(event) = events.try_recv() {
            log.record(event).await?;
        }
        log.flush().await?;
        step.tool_calls = log.tool_calls;

        if timed_out && report.result == Err(AgentError::Cancelled) {
            report.result = Err(AgentError::Failed(format!(
                "timed out after {}s",
                limit.as_secs()
            )));
        }
        if let Some(before) = before
            && tree.undo(&before).await?
        {
            // Reported by git, not by the agent.
            report.result = Err(AgentError::Failed(
                "it modified files although its role is read-only; they were restored".into(),
            ));
        }
        if tree.metadata_was_changed()
            && let Some(info) = self.run.workspace.clone()
        {
            tree.reset_metadata(&info.branch, &info.base_commit).await?;
            self.run.metadata_changed = true;
            self.warn("An agent changed settings or hooks in the `.git` of its directory. They have no effect and were replaced")
                .await?;
        }
        // Some agents only know the total of a session that was continued.
        if report.cumulative && report.session_id == resumed {
            let steps = engine.store.steps(self.run.id).await?;
            let (mut usage, mut usd) = (Usage::default(), 0.0);
            for earlier in steps.iter().filter(|s| s.session_id == resumed) {
                usage += &earlier.usage;
                usd += earlier.cost.usd().unwrap_or(0.0);
            }
            report.usage = report.usage.since(&usage);
            if let Cost::Estimated { usd: total } = report.cost
                && total >= usd
            {
                report.cost = Cost::Estimated { usd: total - usd };
            }
        }
        if report.cost == Cost::Unknown {
            let used = report.model.as_ref().or(step.model.as_ref());
            let pricing = used.and_then(|m| engine.config.pricing.get(m));
            report.cost = match pricing.and_then(|p| p.estimate(&report.usage)) {
                Some(usd) => Cost::Estimated { usd },
                None if settings.cost_tier == CostTier::Subscription && !report.pays_per_use => {
                    Cost::Subscription
                }
                // Not a guess: the user says that it is free.
                None if settings.cost_tier == CostTier::Free => Cost::Estimated { usd: 0.0 },
                None => Cost::Unknown,
            };
        }

        step.status = match &report.result {
            Ok(_) if report.handoff.is_some() => StepStatus::HandedOff,
            Ok(_) => StepStatus::Succeeded,
            Err(AgentError::Cancelled) => StepStatus::Cancelled,
            Err(_) => StepStatus::Failed,
        };
        step.error_kind = match &report.result {
            Err(_) if timed_out => Some("timeout".into()),
            Err(e) => Some(e.kind().into()),
            Ok(_) => None,
        };
        if let (Err(AgentError::RateLimited(_)), Some(account)) =
            (&report.result, settings.adapter.account())
        {
            // The refusal itself says neither how long nor which window.
            let known = engine.store.quota().await?;
            let now = chrono::Utc::now();
            if !quota::pressure(&known, account, None, now).is_some_and(|p| p.limited) {
                let refusal = QuotaWindow {
                    window: "session".into(),
                    used_percent: None,
                    limited: true,
                    resets_at: None,
                };
                engine.save_quota(account, vec![refusal], "refusal").await?;
            }
        }
        step.ended_at = Some(chrono::Utc::now());
        step.retries = report.retries;
        step.agent_version = report.version.clone().or(step.agent_version);
        step.duration_ms = Some(millis(started.elapsed()));
        step.model = report.model.clone().or(step.model);
        step.provider = step.provider.or(report.provider.clone());
        step.usage = report.usage.clone();
        step.cost = report.cost;
        step.session_id = report.session_id.clone();
        step.output = report.result.as_ref().ok().cloned();
        step.error = report.result.as_ref().err().map(ToString::to_string);
        if role == Role::Planner {
            // A plan without steps is of little use to whoever follows it.
            step.good = step
                .output
                .as_ref()
                .map(|o| !Plan::parse(o).steps.is_empty());
        } else if !role.writes() && role != Role::Reviewer {
            step.good = step.output.as_ref().map(|o| !o.trim().is_empty());
        }
        engine.store.save_step(&step).await?;
        self.event(EventKind::AgentFinished {
            step_id: step.id,
            role,
            agent: id.into(),
            ok: report.result.is_ok(),
            duration_ms: step.duration_ms.unwrap_or(0),
            usage: step.usage,
            cost: step.cost,
            error: step.error,
        })
        .await?;
        let tried = step.tool_calls > 0;
        Ok((
            step.id,
            Supervised {
                agent: report,
                tried,
            },
        ))
    }
}

impl crate::Engine {
    /// Asks agents for the limits of their subscriptions, if what is known
    /// is older than `age`. That it cannot be found out is not a problem.
    pub async fn refresh_quota(
        &self,
        age: chrono::TimeDelta,
    ) -> Result<Vec<(String, String)>, crate::EngineError> {
        let known = self.store.quota().await?;
        let mut asked = std::collections::BTreeSet::new();
        let mut questions = tokio::task::JoinSet::new();
        for (id, agent) in self.config.enabled_agents() {
            let Some(account) = agent.adapter.account() else {
                continue;
            };
            let recent = known
                .iter()
                .any(|o| o.account == account && chrono::Utc::now() - o.observed_at < age);
            if recent || !asked.insert(account) {
                continue;
            }
            if let Some(agent) = self.registry.get(id).cloned() {
                questions.spawn(async move { (account, agent.quota().await) });
            }
        }
        let mut details = Vec::new();
        while let Some(answer) = questions.join_next().await {
            if let Ok((account, Some(report))) = answer {
                details.push((account.to_string(), report.detail));
                self.save_quota(account, report.windows, "asked").await?;
            }
        }
        Ok(details)
    }

    pub(crate) async fn save_quota(
        &self,
        account: &str,
        windows: Vec<QuotaWindow>,
        source: &str,
    ) -> Result<(), crate::EngineError> {
        for seen in windows {
            let observation = Observation {
                account: account.into(),
                window: seen.window,
                used_percent: seen.used_percent,
                limited: seen.limited,
                resets_at: seen
                    .resets_at
                    .and_then(|s| chrono::DateTime::from_timestamp(s, 0)),
                observed_at: chrono::Utc::now(),
                source: source.into(),
            };
            self.store.save_quota(&observation).await?;
        }
        Ok(())
    }
}

/// Turns agent events into stored ones, joining streamed fragments.
struct StepLog<'a, 'b> {
    driver: &'a Driver<'b>,
    step: Uuid,
    account: Option<&'static str>,
    /// Text not yet stored, and whether it is reasoning.
    pending: Option<(bool, String)>,
    tool_calls: u32,
}

impl StepLog<'_, '_> {
    async fn record(&mut self, event: AgentEvent) -> Phase {
        match event {
            AgentEvent::Text(text) => self.append(false, text).await,
            AgentEvent::Thought(text) => self.append(true, text).await,
            AgentEvent::Tool { name, detail } => {
                self.flush().await?;
                self.tool_calls += 1;
                Ok(self
                    .driver
                    .event(EventKind::AgentTool {
                        step_id: self.step,
                        name,
                        detail,
                    })
                    .await?)
            }
            AgentEvent::Quota(windows) => {
                if let Some(account) = self.account {
                    let engine = self.driver.engine;
                    engine.save_quota(account, windows, "session").await?;
                }
                Ok(())
            }
            AgentEvent::Permission { action, decision } => {
                self.flush().await?;
                let event = EventKind::Permission {
                    step_id: self.step,
                    action: action.to_string(),
                    allowed: decision.allowed(),
                    reason: decision.reason().into(),
                };
                Ok(self.driver.event(event).await?)
            }
        }
    }

    async fn append(&mut self, thought: bool, text: String) -> Phase {
        if self
            .pending
            .as_ref()
            .is_some_and(|(kind, _)| *kind != thought)
        {
            self.flush().await?;
        }
        let (_, pending) = self.pending.get_or_insert_with(|| (thought, String::new()));
        pending.push_str(&text);
        if pending.len() >= FLUSH_BYTES {
            self.flush_words().await
        } else {
            Ok(())
        }
    }

    /// Stores everything but the last word, which may be the first half of a
    /// secret that would not be recognised.
    async fn flush_words(&mut self) -> Phase {
        let Some((thought, text)) = &mut self.pending else {
            return Ok(());
        };
        let end = text
            .rfind(char::is_whitespace)
            .filter(|_| text.len() < 4 * FLUSH_BYTES);
        let Some(end) = end else {
            return if text.len() < 4 * FLUSH_BYTES {
                Ok(())
            } else {
                self.flush().await
            };
        };
        let kind = *thought;
        let rest = text.split_off(end);
        self.flush().await?;
        self.pending = Some((kind, rest));
        Ok(())
    }

    async fn flush(&mut self) -> Phase {
        let Some((thought, text)) = self.pending.take() else {
            return Ok(());
        };
        let step_id = self.step;
        let event = if thought {
            EventKind::AgentThought { step_id, text }
        } else {
            EventKind::AgentText { step_id, text }
        };
        Ok(self.driver.event(event).await?)
    }
}
