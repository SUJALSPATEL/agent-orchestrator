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
use serde::Serialize;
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
    Tool { name: String, detail: String },
    Permission { action: Action, decision: Decision },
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
    #[error("{0}")]
    Failed(String),
    #[error("communication with the agent failed: {0}")]
    Protocol(String),
    #[error("the cost limit was reached")]
    Budget,
    #[error("cancelled")]
    Cancelled,
}

/// The result of a task together with what it consumed.
#[derive(Debug, Clone)]
pub struct AgentReport {
    pub result: Result<String, AgentError>,
    pub session_id: Option<String>,
    /// Model that actually did the work, if known.
    pub model: Option<String>,
    pub usage: Usage,
    pub cost: Cost,
    /// Set when the work was handed to a person instead.
    pub handoff: Option<PathBuf>,
}

impl AgentReport {
    pub fn new(result: Result<String, AgentError>) -> Self {
        Self {
            result,
            session_id: None,
            model: None,
            usage: Usage::default(),
            cost: Cost::Unknown,
            handoff: None,
        }
    }
}
