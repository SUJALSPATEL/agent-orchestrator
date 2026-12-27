//! Coding agents: execution environments that act on a workspace.
//!
//! Every adapter implements [`CodingAgent`]. Adapters report what happens and
//! ask before acting; they never decide what happens next in a workflow.

mod acp;
mod manual;
mod model_agent;
mod registry;
mod rpc;
mod tools;
mod worker;

pub use acp::AcpAgent;
pub use manual::ManualAgent;
pub use model_agent::ModelAgent;
pub use registry::{Registry, Setup, find_node_worker};
pub use worker::WorkerAgent;

use async_trait::async_trait;
use router_core::{
    Capabilities, Cost, Role, Usage,
    permission::{Action, Decision, PermissionPolicy},
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

#[async_trait]
pub trait CodingAgent: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// Checks whether the agent could be used now, without doing any work.
    async fn probe(&self) -> Probe;

    /// Carries out one task. Implementations must stop promptly once
    /// `context.cancel` fires, and must report usage even when they fail.
    async fn run(&self, task: &AgentTask, context: &AgentContext) -> AgentReport;

    /// Asks for the limits of the account, without starting a session. `None`
    /// if the agent has no way to tell.
    async fn quota(&self) -> Option<QuotaReport> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    Ready,
    Missing,
    /// The agent offers no way to find out without starting a session.
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Probe {
    pub available: bool,
    pub version: Option<String>,
    pub auth: Auth,
    /// What was found, or what to do about it.
    pub detail: String,
}

impl Probe {
    pub fn ready(version: Option<String>, auth: Auth, detail: impl Into<String>) -> Self {
        Self {
            available: true,
            version,
            auth,
            detail: detail.into(),
        }
    }
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            available: false,
            version: None,
            auth: Auth::Unknown,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentTask {
    pub role: Role,
    pub prompt: String,
    /// Shorter prompt for when `resume_session` really is continued.
    pub continued_prompt: Option<String>,
    pub cwd: PathBuf,
    /// Whether the agent may modify files.
    pub may_write: bool,
    pub model: Option<String>,
    /// Session to continue, for agents that support it.
    pub resume_session: Option<String>,
    pub max_cost_usd: Option<f64>,
}

impl AgentTask {
    pub(crate) fn prompt(&self, continued: bool) -> &str {
        match &self.continued_prompt {
            Some(short) if continued => short,
            _ => &self.prompt,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    Text(String),
    Thought(String),
    Tool {
        name: String,
        detail: String,
    },
    Permission {
        action: Action,
        decision: Decision,
    },
    /// How much of the account's limits is used up.
    Quota(Vec<QuotaWindow>),
}

/// One limit of a whole account, as its provider states it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub window: String,
    #[serde(default)]
    pub used_percent: Option<f64>,
    #[serde(default)]
    pub limited: bool,
    /// Seconds since 1970.
    #[serde(default)]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QuotaReport {
    pub windows: Vec<QuotaWindow>,
    /// Where it is from, or why there is nothing.
    pub detail: String,
}

#[derive(Clone)]
pub struct AgentContext {
    pub events: UnboundedSender<AgentEvent>,
    pub cancel: CancellationToken,
    pub policy: Arc<PermissionPolicy>,
}

impl AgentContext {
    pub(crate) fn emit(&self, event: AgentEvent) {
        // Nobody listening is not a reason to stop working.
        let _ = self.events.send(event);
    }

    /// Decides on an action and records the decision.
    pub(crate) fn authorize(&self, task: &AgentTask, action: Action) -> Decision {
        let mut decision = self.policy.decide(&action, &task.cwd, task.may_write);
        if let Action::Read { path } | Action::Write { path } = &action
            && decision.allowed()
            && let Err(why) = tools::safe_path(&task.cwd, path)
        {
            // Through a link, which cannot be told from the path.
            decision = Decision::Deny(why);
        }
        self.emit(AgentEvent::Permission {
            action,
            decision: decision.clone(),
        });
        decision
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AgentError {
    #[error("{0}")]
    Unavailable(String),
    #[error("not authenticated: {0}")]
    Auth(String),
    /// The account may not be used further for now.
    #[error("the usage limit was reached: {0}")]
    RateLimited(String),
    #[error("{0}")]
    Failed(String),
    #[error("communication with the agent failed: {0}")]
    Protocol(String),
    #[error("the cost limit was reached")]
    Budget,
    #[error("cancelled")]
    Cancelled,
}

impl AgentError {
    /// One word for statistics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "unavailable",
            Self::Auth(_) => "auth",
            Self::RateLimited(_) => "rate_limit",
            Self::Failed(_) => "failed",
            Self::Protocol(_) => "protocol",
            Self::Budget => "budget",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The result of a task together with what it consumed.
#[derive(Debug, Clone)]
pub struct AgentReport {
    pub result: Result<String, AgentError>,
    pub session_id: Option<String>,
    /// Model that actually did the work, if known.
    pub model: Option<String>,
    /// Who answered, as far as the agent says.
    pub provider: Option<String>,
    pub usage: Usage,
    pub cost: Cost,
    /// Usage and cost include earlier runs of the session that was resumed.
    pub cumulative: bool,
    /// Use is charged and not covered by a subscription.
    pub pays_per_use: bool,
    /// Version of the agent's program.
    pub version: Option<String>,
    /// Requests that had to be repeated, if known.
    pub retries: Option<u32>,
    /// Set when the work was handed to a person instead.
    pub handoff: Option<PathBuf>,
}

impl AgentReport {
    pub fn new(result: Result<String, AgentError>) -> Self {
        Self {
            result,
            session_id: None,
            model: None,
            provider: None,
            usage: Usage::default(),
            cost: Cost::Unknown,
            cumulative: false,
            pays_per_use: false,
            version: None,
            retries: None,
            handoff: None,
        }
    }
}
