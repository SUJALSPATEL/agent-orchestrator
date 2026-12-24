//! Builds the configured agents. This is the only place that knows which
//! adapter belongs to which configuration entry.

use crate::{
    AcpAgent, CodingAgent, ManualAgent, ModelAgent, Probe, WorkerAgent, worker::WorkerCommand,
};
use router_core::{
    Capabilities, Capability, Config,
    config::{Adapter, AgentConfig},
};
use router_providers::{ModelProvider, OpenAiCompatible};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task::JoinSet;

/// Locations the agents need, resolved by the application.
#[derive(Debug, Clone)]
pub struct Setup {
    pub handoffs: PathBuf,
    pub node_worker: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub struct Registry {
    agents: BTreeMap<String, Arc<dyn CodingAgent>>,
}

impl Registry {
    pub fn from_config(config: &Config, setup: &Setup) -> Self {
        let mut registry = Self::default();
        for (id, agent) in &config.agents {
            registry.insert(id, build(id, agent, config, setup));
        }
        registry
    }

    pub fn insert(&mut self, id: &str, agent: Arc<dyn CodingAgent>) {
        self.agents.insert(id.into(), agent);
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn CodingAgent>> {
        self.agents.get(id)
    }

    /// Probes several agents at once.
    pub async fn probe(&self, ids: impl IntoIterator<Item = String>) -> BTreeMap<String, Probe> {
        let mut checks = JoinSet::new();
        for id in ids {
            if let Some(agent) = self.agents.get(&id).cloned() {
                checks.spawn(async move { (id, agent.probe().await) });
            }
        }
        let mut found = BTreeMap::new();
        while let Some(done) = checks.join_next().await {
            if let Ok((id, probe)) = done {
                found.insert(id, probe);
            }
        }
        found
    }
}

fn build(id: &str, agent: &AgentConfig, config: &Config, setup: &Setup) -> Arc<dyn CodingAgent> {
    let node_agent = |name: &str| -> Arc<dyn CodingAgent> {
        let command = match &setup.node_worker {
            Some(script) => Ok(WorkerCommand {
                program: config.runtime.node.clone(),
                args: vec![script.to_string_lossy().into_owned()],
                pass_env: agent.pass_env.clone(),
            }),
            None => Err(
                "the Node worker was not found; set runtime.node_worker to workers/node/src/main.ts"
                    .into(),
            ),
        };
        Arc::new(WorkerAgent {
            command,
            agent: name.into(),
            capabilities: agent.adapter.capabilities(),
            options: agent.options.clone(),
        })
    };
    match agent.adapter {
        Adapter::ClaudeSdk => node_agent("claude"),
        Adapter::CodexSdk => node_agent("codex"),
        Adapter::Acp => Arc::new(AcpAgent::new(agent)),
        Adapter::Manual => Arc::new(ManualAgent {
            name: id.into(),
            directory: setup.handoffs.clone(),
        }),
        Adapter::Worker => Arc::new(WorkerAgent {
            command: Ok(WorkerCommand {
                program: agent.command.clone().unwrap_or_default(),
                args: agent.args.clone(),
                pass_env: agent.pass_env.clone(),
            }),
            agent: id.into(),
            capabilities: declared_capabilities(agent),
            options: agent.options.clone(),
        }),
        Adapter::Model => {
            // Validation guarantees that both references exist.
            let settings = agent
                .provider
                .as_ref()
                .and_then(|p| config.providers.get(p));
            let model = agent.model.clone().unwrap_or_default();
            let provider = match settings {
                Some(settings) => OpenAiCompatible::new(settings.clone())
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
                    .map_err(|e| e.to_string()),
                None => Err("no provider is configured".into()),
            };
            let number = |name: &str| agent.options.get(name).and_then(Value::as_u64);
            let max_turns = number("max_turns");
            Arc::new(ModelAgent {
                provider,
                pricing: config.pricing.get(&model).copied(),
                model,
                max_turns: max_turns.and_then(|n| u32::try_from(n).ok()).unwrap_or(80),
                has_tools: settings.is_some_and(|s| s.tools),
                context_tokens: number("context_tokens").unwrap_or(100_000),
            })
        }
    }
}

/// A custom worker states its capabilities in `options.capabilities`.
fn declared_capabilities(agent: &AgentConfig) -> Capabilities {
    let mut capabilities = agent.adapter.capabilities();
    let declared = agent.options.get("capabilities").and_then(Value::as_array);
    capabilities.extend(
        declared
            .into_iter()
            .flatten()
            .filter_map(|c| c.as_str()?.parse::<Capability>().ok()),
    );
    capabilities
}

/// Finds the Node worker: as configured, or in the `workers` directory of
/// the installation this program runs from.
pub fn find_node_worker(config: &Config) -> Option<PathBuf> {
    if let Some(path) = &config.runtime.node_worker {
        return Some(PathBuf::from(path)).filter(|p| p.is_file());
    }
    let relative = Path::new("workers")
        .join("node")
        .join("src")
        .join("main.ts");
    let program = std::env::current_exe().ok()?;
    program
        .ancestors()
        .skip(1)
        .map(|dir| dir.join(&relative))
        .find(|p| p.is_file())
}
