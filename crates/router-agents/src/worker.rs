//! Host side of the worker protocol (see `protocol/worker-v1.md`), used for
//! agents whose official SDK is not available in Rust.

use crate::{
    AgentContext, AgentError, AgentEvent, AgentReport, AgentTask, Auth, CodingAgent, Probe,
    QuotaReport, QuotaWindow,
    acp::{after, plain_path},
    rpc::{Handler, Peer, RpcError},
};
use async_trait::async_trait;
use router_core::{Capabilities, Cost, Usage, permission::Action};
use router_workspace::ProcessSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

const PROTOCOL_VERSION: u64 = 1;
const HANDSHAKE: Duration = Duration::from_secs(30);

/// How to start the worker process.
#[derive(Debug, Clone)]
pub struct WorkerCommand {
    pub program: String,
    pub args: Vec<String>,
    pub pass_env: Vec<String>,
}

pub struct WorkerAgent {
    /// `Err` explains why there is no worker to start.
    pub command: Result<WorkerCommand, String>,
    /// Name of the agent within the worker, which may offer several.
    pub agent: String,
    pub capabilities: Capabilities,
    pub options: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hello {
    protocol_version: u64,
    agents: Vec<Offer>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Offer {
    id: String,
    available: bool,
    #[serde(default)]
    version: Option<String>,
    /// `null` when it cannot be determined cheaply.
    #[serde(default)]
    authenticated: Option<bool>,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    billing: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RunReply {
    text: String,
    /// Absent on success.
    error: Option<RunError>,
    session_id: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    usage: WireUsage,
    /// The agent's own estimate, never a billing statement.
    estimated_cost_usd: Option<f64>,
    cumulative: bool,
    retries: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RunError {
    kind: String,
    message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct WireUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_tokens: Option<u64>,
}

impl WorkerAgent {
    async fn connect(&self, cwd: PathBuf) -> Result<(Peer, Offer), AgentError> {
        let command = self
            .command
            .as_ref()
            .map_err(|e| AgentError::Unavailable(e.clone()))?;
        let mut spec = ProcessSpec::new(&command.program, cwd).args(command.args.clone());
        spec.pass_env = command.pass_env.clone();
        let mut peer = Peer::start(&spec)?;
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agent": self.agent,
            "options": self.options,
            "host": {"name": "agent-router", "version": env!("CARGO_PKG_VERSION")},
        });
        let greeting = peer.call_within(HANDSHAKE, "initialize", params).await;
        let offer = greeting.map_err(AgentError::from).and_then(|reply| {
            let hello: Hello =
                serde_json::from_value(reply).map_err(|e| AgentError::Protocol(e.to_string()))?;
            if hello.protocol_version != PROTOCOL_VERSION {
                return Err(AgentError::Protocol(format!(
                    "the worker speaks version {}, but this host needs {PROTOCOL_VERSION}",
                    hello.protocol_version
                )));
            }
            let offer = hello.agents.into_iter().find(|a| a.id == self.agent);
            offer.ok_or_else(|| {
                AgentError::Unavailable(format!("the worker does not offer '{}'", self.agent))
            })
        });
        match offer {
            Ok(offer) => Ok((peer, offer)),
            Err(e) => {
                peer.stop().await;
                Err(e)
            }
        }
    }

    async fn converse(
        &self,
        peer: &mut Peer,
        task: &AgentTask,
        context: &AgentContext,
        report: &mut AgentReport,
    ) -> Result<String, AgentError> {
        let params = json!({
            "agent": self.agent,
            "prompt": task.prompt(task.resume_session.is_some()),
            "cwd": plain_path(&task.cwd),
            "access": if task.may_write { "write" } else { "read_only" },
            "model": task.model,
            "resumeSession": task.resume_session,
            "maxCostUsd": task.max_cost_usd,
            "network": context.policy.network,
            "options": self.options,
        });
        let mut turn = Turn {
            task,
            context,
            session: None,
        };
        let on_cancel = Some(("agent/cancel", json!({})));
        let reply = peer
            .call("agent/run", params, &mut turn, &context.cancel, on_cancel)
            .await;
        report.session_id = turn.session;
        let reply: RunReply =
            serde_json::from_value(reply?).map_err(|e| AgentError::Protocol(e.to_string()))?;
        report.session_id = reply.session_id.or(report.session_id.take());
        report.model = reply.model;
        report.provider = reply.provider;
        report.usage = Usage {
            input_tokens: reply.usage.input_tokens,
            output_tokens: reply.usage.output_tokens,
            cached_tokens: reply.usage.cached_tokens,
        };
        report.cumulative = reply.cumulative;
        report.retries = reply.retries;
        if let Some(usd) = reply.estimated_cost_usd {
            report.cost = Cost::Estimated { usd };
        }
        match reply.error {
            None if context.cancel.is_cancelled() => Err(AgentError::Cancelled),
            None => Ok(reply.text),
            Some(e) => Err(match e.kind.as_str() {
                "auth" => AgentError::Auth(e.message),
                "budget" => AgentError::Budget,
                "cancelled" => AgentError::Cancelled,
                "rate_limit" => AgentError::RateLimited(e.message),
                "unavailable" => AgentError::Unavailable(e.message),
                _ => AgentError::Failed(e.message),
            }),
        }
    }
}

#[async_trait]
impl CodingAgent for WorkerAgent {
    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    async fn probe(&self) -> Probe {
        match self.connect(std::env::temp_dir()).await {
            Ok((peer, offer)) => {
                peer.stop().await;
                Probe {
                    available: offer.available && offer.authenticated != Some(false),
                    version: offer.version,
                    auth: match offer.authenticated {
                        Some(true) => Auth::Ready,
                        Some(false) => Auth::Missing,
                        None => Auth::Unknown,
                    },
                    detail: offer.detail,
                }
            }
            Err(e) => Probe::unavailable(e.to_string()),
        }
    }

    async fn run(&self, task: &AgentTask, context: &AgentContext) -> AgentReport {
        let mut report = AgentReport::new(Err(AgentError::Cancelled));
        let connected = tokio::select! {
            connected = self.connect(task.cwd.clone()) => connected,
            () = context.cancel.cancelled() => return report,
        };
        report.result = match connected {
            Ok((mut peer, offer)) => {
                report.version = offer.version;
                report.pays_per_use = offer.billing.as_deref() == Some("api");
                let result = tokio::select! {
                    result = self.converse(&mut peer, task, context, &mut report) => result,
                    () = after(context, Duration::from_secs(12)) => Err(AgentError::Cancelled),
                };
                peer.stop().await;
                result
            }
            Err(e) => Err(e),
        };
        report
    }

    async fn quota(&self) -> Option<QuotaReport> {
        let (mut peer, _) = self.connect(std::env::temp_dir()).await.ok()?;
        let params = json!({"agent": self.agent, "options": self.options});
        // A worker that does not know the question has no answer either.
        let reply = peer.call_within(HANDSHAKE, "agent/quota", params).await;
        peer.stop().await;
        serde_json::from_value(reply.ok()?).ok()
    }
}

struct Turn<'a> {
    task: &'a AgentTask,
    context: &'a AgentContext,
    session: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireEvent {
    Session {
        id: String,
    },
    Text {
        text: String,
    },
    Thought {
        text: String,
    },
    Tool {
        name: String,
        #[serde(default)]
        detail: String,
    },
    Quota {
        windows: Vec<QuotaWindow>,
    },
}

#[async_trait]
impl Handler for Turn<'_> {
    fn notification(&mut self, method: &str, params: Value) {
        if method != "agent/event" {
            return;
        }
        match serde_json::from_value(params) {
            Ok(WireEvent::Session { id }) => self.session = Some(id),
            Ok(WireEvent::Text { text }) => self.context.emit(AgentEvent::Text(text)),
            Ok(WireEvent::Thought { text }) => self.context.emit(AgentEvent::Thought(text)),
            Ok(WireEvent::Tool { name, detail }) => {
                self.context.emit(AgentEvent::Tool { name, detail })
            }
            Ok(WireEvent::Quota { windows }) => self.context.emit(AgentEvent::Quota(windows)),
            Err(error) => tracing::debug!(%error, "ignoring an unknown worker event"),
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        if method != "permission/request" {
            return Err(RpcError::unknown_method(method));
        }
        let action: Action =
            serde_json::from_value(params).map_err(|e| RpcError::invalid(e.to_string()))?;
        let decision = self.context.authorize(self.task, action);
        Ok(json!({"allowed": decision.allowed(), "reason": decision.reason()}))
    }
}
