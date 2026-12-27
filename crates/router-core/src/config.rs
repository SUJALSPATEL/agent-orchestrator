//! Configuration model, layering and validation.
//!
//! Layers are merged as TOML tables, later ones winning key by key:
//! built-in defaults, the global file, the (trusted) project file.

use crate::{
    domain::{Capability, CostTier, Level, Role},
    permission::PermissionPolicy,
    usage::Pricing,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
use thiserror::Error;

pub const DEFAULTS: &str = include_str!("defaults.toml");

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{origin}: {message}")]
    Parse { origin: String, message: String },
    #[error("invalid configuration:\n  - {}", .0.join("\n  - "))]
    Invalid(Vec<String>),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub default_profile: String,
    pub runtime: Runtime,
    pub context: Context,
    pub limits: Limits,
    pub permissions: PermissionPolicy,
    pub verify: Verify,
    pub server: Server,
    pub history: History,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub agents: BTreeMap<String, AgentConfig>,
    pub profiles: BTreeMap<String, Profile>,
    /// Keyed by model identifier.
    pub pricing: BTreeMap<String, Pricing>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Runtime {
    pub node: String,
    /// Entry point of the Node worker; found automatically when unset.
    pub node_worker: Option<String>,
    pub python: String,
    /// GitHub's command-line program, for issues and pull requests.
    pub gh: String,
}

/// What agents are given to read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Context {
    /// Directory of a built copy of Skimroom, which then condenses the output
    /// of failed checks before the relevant parts are chosen.
    pub skimroom: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub agent_timeout_secs: u64,
    pub test_timeout_secs: u64,
    /// How many different agents may be tried for one step.
    pub max_agents_per_step: u32,
    /// Stop starting new agent steps once known cost reaches this amount.
    pub max_cost_usd: Option<f64>,
    /// Tokens per run, counted as far as agents report them.
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    /// Agent sessions per run. Also works for subscriptions.
    pub max_sessions: Option<u32>,
    /// Working time of all agents of a run together.
    pub max_agent_minutes: Option<u64>,
    /// Share of a limit from which to warn, and not to escalate any more.
    pub warn_at: f64,
    /// Runs working at the same time, in all programs together. Others wait
    /// in the order they were started.
    pub max_concurrent_runs: u32,
    pub max_runs_per_repo: Option<u32>,
    /// Runs that may wait; more are refused.
    pub max_queued_runs: u32,
    pub max_concurrent_agents: u32,
    /// Test suites often use every processor by themselves.
    pub max_concurrent_checks: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Verify {
    /// Each command is a program and its arguments. Empty means autodetect.
    pub commands: Vec<Vec<String>>,
    /// Run before the checks, for example `["npm", "ci"]`: a new worktree has
    /// no installed dependencies.
    pub setup: Vec<Vec<String>>,
    pub autodetect: bool,
    /// Also run the checks before the first agent starts, to tell failures the
    /// project already had from those a change causes.
    pub baseline: bool,
    /// Use passing results of an earlier run if code, commands, programs and
    /// environment are the same. If the change then fails, they are repeated.
    pub reuse_baseline: bool,
}

/// How much to remember. Applies to finished runs only. Unset means forever.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct History {
    pub keep_days: Option<u32>,
    pub keep_runs: Option<u32>,
    /// Oldest runs are deleted until the database is no larger than this.
    pub max_mb: Option<u32>,
    /// What agents and checks printed is deleted earlier than the results.
    pub keep_output_days: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Base of an OpenAI-compatible API, normally ending in `/v1`.
    pub base_url: String,
    /// Name of the environment variable holding the key; never the key itself.
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default = "default_provider_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "yes")]
    pub streaming: bool,
    #[serde(default = "yes")]
    pub tools: bool,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Merged into every request body, for provider-specific options.
    #[serde(default)]
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// Sessions of all agents using this provider at the same time.
    #[serde(default)]
    pub max_concurrent: Option<u32>,
}

fn default_provider_timeout() -> u64 {
    300
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Adapter {
    /// Claude Agent SDK, through the Node worker.
    ClaudeSdk,
    /// Codex SDK, through the Node worker.
    CodexSdk,
    /// Any agent speaking the Agent Client Protocol over stdio.
    Acp,
    /// The built-in tool loop on top of a configured model provider.
    Model,
    /// Any program speaking the worker protocol over stdio.
    Worker,
    /// A brief exported for a person to carry out.
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub adapter: Adapter,
    /// Agents are opt-in: enabling one permits sending it repository contents.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub model: Option<String>,
    /// Required by, and only valid for, `adapter = "model"`.
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables this agent may see even though their names look
    /// like secrets.
    #[serde(default)]
    pub pass_env: Vec<String>,
    #[serde(default = "medium_tier")]
    pub cost_tier: CostTier,
    /// 1 (basic) to 5 (strongest reasoning).
    #[serde(default = "default_strength")]
    pub strength: u8,
    /// Restricts the roles this agent may be given. Empty means any.
    #[serde(default)]
    pub roles: Vec<Role>,
    /// Adapter-specific settings, passed through unchanged.
    #[serde(default)]
    pub options: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub max_concurrent: Option<u32>,
    /// A limit of your own, to keep some of a subscription's allowance. The
    /// provider's real allowance cannot be seen from here.
    #[serde(default)]
    pub max_sessions_per_day: Option<u32>,
}

fn medium_tier() -> CostTier {
    CostTier::Medium
}
fn default_strength() -> u8 {
    3
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    Never,
    /// Decided from the task's assessed complexity and risk.
    #[default]
    Auto,
    Always,
}

impl When {
    pub fn applies(self, auto: bool) -> bool {
        match self {
            Self::Never => false,
            Self::Auto => auto,
            Self::Always => true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub description: String,
    pub explore: When,
    pub plan: When,
    pub plan_approval: When,
    pub review: When,
    pub max_repairs: u32,
    pub max_review_repairs: u32,
    /// Agents given one final attempt after `max_repairs` is exhausted.
    pub escalation: Vec<String>,
    /// Agents used only when selected explicitly or through `escalation`.
    pub avoid: Vec<String>,
    /// Weight of price against preference and strength when ranking.
    pub cost_weight: f64,
    pub max_cost_usd: Option<f64>,
    pub max_sessions: Option<u32>,
    /// Preferred agents per role, best first.
    pub roles: BTreeMap<Role, Vec<String>>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            description: String::new(),
            // Whoever does the work can look around as well.
            explore: When::Never,
            plan: When::Auto,
            plan_approval: When::Auto,
            review: When::Auto,
            max_repairs: 2,
            max_review_repairs: 1,
            escalation: vec![],
            avoid: vec![],
            cost_weight: 1.0,
            max_cost_usd: None,
            max_sessions: None,
            roles: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Merges the layers (`(origin, toml)`) over the defaults and validates.
    pub fn load(layers: &[(String, String)]) -> Result<Self, ConfigError> {
        let mut merged = parse_table("built-in defaults", DEFAULTS)?;
        for (origin, text) in layers {
            let layer = parse_table(origin, text)?;
            // Check each layer on its own so that errors name the right file.
            merge(&mut merged, layer);
            merged
                .clone()
                .try_into::<Config>()
                .map_err(|e| ConfigError::Parse {
                    origin: origin.clone(),
                    message: match place_of(&e, text) {
                        Some(place) => format!("{place}: {}", e.message()),
                        None => e.message().to_string(),
                    },
                })?;
        }
        let config: Config = merged.try_into().map_err(|e| ConfigError::Parse {
            origin: "configuration".into(),
            message: e.message().to_string(),
        })?;
        let problems = config.problems();
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError::Invalid(problems))
        }
    }

    pub fn enabled_agents(&self) -> impl Iterator<Item = (&String, &AgentConfig)> {
        self.agents.iter().filter(|(_, a)| a.enabled)
    }

    /// Environment variables that configuration declares to hold secrets.
    pub fn secret_env_names(&self) -> Vec<String> {
        let keys = self
            .providers
            .values()
            .filter_map(|p| p.api_key_env.clone());
        keys.chain(self.agents.values().flat_map(|a| a.pass_env.clone()))
            .collect()
    }

    fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.profiles.contains_key(&self.default_profile) {
            out.push(format!(
                "default_profile '{}' is not a defined profile",
                self.default_profile
            ));
        }
        if self.limits.agent_timeout_secs == 0 || self.limits.test_timeout_secs == 0 {
            out.push("limits: timeouts must be greater than zero".into());
        }
        if self.limits.max_agents_per_step == 0 {
            out.push("limits.max_agents_per_step must be at least 1".into());
        }
        if !(0.0..=1.0).contains(&self.limits.warn_at) {
            out.push("limits.warn_at must be between 0 and 1".into());
        }
        let l = &self.limits;
        for (name, value) in [
            ("max_concurrent_runs", Some(l.max_concurrent_runs)),
            ("max_concurrent_agents", Some(l.max_concurrent_agents)),
            ("max_concurrent_checks", Some(l.max_concurrent_checks)),
            ("max_runs_per_repo", l.max_runs_per_repo),
        ] {
            if value == Some(0) {
                out.push(format!("limits.{name} must be at least 1"));
            }
        }
        let bad_cost = |c: Option<f64>| c.is_some_and(|c| !c.is_finite() || c < 0.0);
        if bad_cost(self.limits.max_cost_usd) {
            out.push("limits.max_cost_usd must not be negative".into());
        }
        let mut commands = self.verify.commands.iter().chain(&self.verify.setup);
        if commands.any(|c| c.first().is_none_or(|p| p.trim().is_empty())) {
            out.push("verify: every command needs a program name".into());
        }
        for (id, p) in &self.providers {
            if !(p.base_url.starts_with("http://") || p.base_url.starts_with("https://")) {
                out.push(format!("providers.{id}.base_url must be an http(s) URL"));
            } else if p.base_url.starts_with("http://")
                && p.api_key_env.is_some()
                && !is_loopback(&p.base_url)
            {
                out.push(format!(
                    "providers.{id}: refusing to send an API key over plain http"
                ));
            }
            if p.max_concurrent == Some(0) {
                out.push(format!("providers.{id}.max_concurrent must be at least 1"));
            }
            if p.timeout_secs == 0 {
                out.push(format!(
                    "providers.{id}.timeout_secs must be greater than zero"
                ));
            }
            for name in p
                .headers
                .keys()
                .filter(|h| h.eq_ignore_ascii_case("authorization"))
            {
                out.push(format!(
                    "providers.{id}.headers.{name}: use api_key_env instead"
                ));
            }
        }
        for (id, a) in &self.agents {
            if !(1..=5).contains(&a.strength) {
                out.push(format!("agents.{id}.strength must be between 1 and 5"));
            }
            if a.max_concurrent == Some(0) {
                out.push(format!("agents.{id}.max_concurrent must be at least 1"));
            }
            match (a.adapter, &a.provider) {
                (Adapter::Model, None) => {
                    out.push(format!("agents.{id}: adapter \"model\" needs a provider"))
                }
                (Adapter::Model, Some(p)) if !self.providers.contains_key(p) => {
                    out.push(format!("agents.{id}.provider '{p}' is not defined"));
                }
                (Adapter::Model, Some(_)) if a.model.is_none() => {
                    out.push(format!("agents.{id}: adapter \"model\" needs a model"));
                }
                (Adapter::Model, _) | (_, None) => {}
                (_, Some(_)) => out.push(format!(
                    "agents.{id}.provider is only valid for adapter \"model\""
                )),
            }
            if matches!(a.adapter, Adapter::Acp | Adapter::Worker) && a.command.is_none() {
                out.push(format!("agents.{id}: this adapter needs a command"));
            }
        }
        for (id, p) in &self.profiles {
            if bad_cost(p.max_cost_usd) || !p.cost_weight.is_finite() || p.cost_weight < 0.0 {
                out.push(format!(
                    "profiles.{id}: costs and weights must not be negative"
                ));
            }
            let named = p
                .roles
                .values()
                .flatten()
                .chain(&p.escalation)
                .chain(&p.avoid);
            for agent in named.filter(|a| !self.agents.contains_key(*a)) {
                out.push(format!("profiles.{id} refers to unknown agent '{agent}'"));
            }
        }
        out.sort();
        out.dedup();
        out
    }
}

/// Decisions derived from a profile and an assessment.
impl Profile {
    pub fn wants_exploration(&self, a: &crate::Assessment) -> bool {
        self.explore.applies(a.complexity == Level::High)
    }
    pub fn wants_plan(&self, a: &crate::Assessment) -> bool {
        // One agent that plans and implements needs fewer sessions and loses
        // nothing on the way. A plan of its own is for what should be agreed
        // on before anything is written.
        let risky = a.risk == Level::High && a.complexity > Level::Low;
        let design = a.kind == crate::TaskKind::Architecture && a.complexity == Level::High;
        self.plan.applies(risky || design)
    }
    pub fn wants_plan_approval(&self, a: &crate::Assessment) -> bool {
        self.plan_approval.applies(a.risk == Level::High)
    }
    pub fn wants_review(&self, change: &crate::change::ChangeRisk) -> bool {
        self.review.applies(change.needs_review)
    }
}

impl Adapter {
    /// The subscription whose allowance its sessions use up.
    pub fn account(self) -> Option<&'static str> {
        match self {
            Self::ClaudeSdk => Some("claude"),
            Self::CodexSdk => Some("codex"),
            _ => None,
        }
    }

    /// What the adapter supports before asking the agent itself.
    pub fn capabilities(self) -> crate::Capabilities {
        use Capability::*;
        let list: &[Capability] = match self {
            Self::ClaudeSdk => &[
                Streaming,
                ToolExecution,
                FileEditing,
                ReadOnlyMode,
                SessionResume,
                Cancellation,
                StructuredOutput,
                Mcp,
            ],
            Self::CodexSdk => &[
                Streaming,
                ToolExecution,
                FileEditing,
                ReadOnlyMode,
                SessionResume,
                Cancellation,
                StructuredOutput,
                Mcp,
            ],
            // Whether an ACP agent asks before acting is up to that agent, so
            // read-only enforcement cannot be promised here.
            Self::Acp => &[Streaming, ToolExecution, FileEditing, Cancellation, Acp],
            Self::Model => &[
                Streaming,
                ToolExecution,
                FileEditing,
                ReadOnlyMode,
                Cancellation,
            ],
            Self::Worker => &[Cancellation],
            Self::Manual => &[FileEditing, ManualHandoff],
        };
        list.iter().copied().collect()
    }
}

fn is_loopback(url: &str) -> bool {
    let host = url
        .trim_start_matches("http://")
        .split(['/', '?'])
        .next()
        .unwrap_or_default();
    if host.contains('@') {
        return false;
    }
    host == "[::1]"
        || host.starts_with("[::1]:")
        || matches!(host.split(':').next(), Some("localhost" | "127.0.0.1"))
}

/// Line and key of a mistake. Merged layers do not know them any more, but the
/// layer on its own usually fails in the same way. The value is not repeated,
/// because it may be a secret.
fn place_of(error: &toml::de::Error, text: &str) -> Option<String> {
    let own = toml::from_str::<Config>(text).err()?;
    let start = own.span()?.start;
    let line = text.get(..start)?.matches('\n').count();
    let key = text.lines().nth(line)?.split('=').next()?.trim();
    (own.message() == error.message()).then(|| format!("line {}, `{key}`", line + 1))
}

fn parse_table(origin: &str, text: &str) -> Result<toml::Table, ConfigError> {
    text.parse::<toml::Table>().map_err(|e| ConfigError::Parse {
        origin: origin.into(),
        message: e.to_string().trim().into(),
    })
}

fn merge(base: &mut toml::Table, layer: toml::Table) {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(old)), toml::Value::Table(new)) => merge(old, new),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mistakes_are_located_without_repeating_values() {
        let text = "default_profile = \"economy\"\n\n[server]\nport = \"hunter2\"\n";
        let error = load(text).unwrap_err().to_string();
        assert!(error.starts_with("test.toml: line 4, `port`: "), "{error}");
        let error = load("[limits]\nmax_cots = 3\n").unwrap_err().to_string();
        assert!(
            error.contains("line 2, `max_cots`: unknown field"),
            "{error}"
        );
    }

    fn load(text: &str) -> Result<Config, ConfigError> {
        Config::load(&[("test.toml".into(), text.into())])
    }

    #[test]
    fn defaults_are_valid_and_send_nothing_anywhere() {
        let config = Config::load(&[]).unwrap();
        assert_eq!(config.enabled_agents().count(), 0);
        for name in ["economy", "balanced", "claude-led", "critical"] {
            assert!(config.profiles.contains_key(name), "{name}");
        }
        assert_eq!(config.profiles["balanced"].max_repairs, 2);
    }

    #[test]
    fn layers_override_individual_keys() {
        let config =
            load("[agents.claude]\nenabled = true\n[profiles.economy]\nmax_repairs = 5").unwrap();
        assert!(config.agents["claude"].enabled);
        assert_eq!(config.agents["claude"].adapter, Adapter::ClaudeSdk);
        assert_eq!(config.profiles["economy"].max_repairs, 5);
        assert_eq!(config.profiles["economy"].avoid, ["claude"]);
    }

    #[test]
    fn mistakes_are_reported_together_and_name_the_file() {
        let ConfigError::Invalid(problems) = load(
            "default_profile = \"nope\"\n[agents.x]\nadapter = \"model\"\n[providers.p]\nbase_url = \"http://example.com/v1\"\napi_key_env = \"K\"",
        )
        .unwrap_err() else { panic!() };
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(
            load("typo_key = 1")
                .unwrap_err()
                .to_string()
                .starts_with("test.toml")
        );
    }

    #[test]
    fn plain_http_with_a_key_is_only_allowed_on_this_machine() {
        for (url, ok) in [
            ("http://localhost:11434/v1", true),
            ("http://127.0.0.1/v1", true),
            ("http://localhost.evil.com/v1", false),
            ("http://localhost@evil.com/v1", false),
            ("https://example.com/v1", true),
        ] {
            let text = format!("[providers.p]\nbase_url = \"{url}\"\napi_key_env = \"K\"");
            assert_eq!(load(&text).is_ok(), ok, "{url}");
        }
    }

    #[test]
    fn documented_examples_are_valid() {
        let guides = [
            include_str!("../../../docs/configuration.md"),
            include_str!("../../../docs/agents.md"),
            include_str!("../../../workers/python/README.md"),
        ];
        for guide in guides {
            let blocks = guide.replace('\r', "");
            let examples: Vec<_> = blocks.split("```toml\n").skip(1).collect();
            assert!(!examples.is_empty());
            // Together, because examples of one page build on each other.
            let mut merged = toml::Table::new();
            for example in examples {
                let text = example.split("```").next().unwrap_or_default();
                if text.contains("[[tasks]]") {
                    continue; // A suite of the benchmark.
                }
                merge(&mut merged, parse_table("example", text).unwrap());
            }
            Config::load(&[("guide".into(), merged.to_string())]).unwrap();
        }
    }
}
