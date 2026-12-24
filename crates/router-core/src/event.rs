//! Execution events. The persisted event log is the single feed used by the
//! CLI, the dashboard and any other client.

use crate::{
    domain::{Assessment, Role},
    handoff::Verdict,
    state::RunState,
    usage::{Cost, Usage},
    verification::{Stage, Status},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// Monotonic across all runs; clients use it as a cursor.
    pub id: i64,
    pub run_id: Uuid,
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    StateChanged {
        from: RunState,
        to: RunState,
        #[serde(default)]
        reason: Option<String>,
    },
    Classified {
        assessment: Assessment,
    },
    /// The policy's choice, including why other agents were passed over.
    Routed {
        role: Role,
        agent: String,
        model: Option<String>,
        reasons: Vec<String>,
        rejected: Vec<String>,
    },
    AgentStarted {
        step_id: Uuid,
        role: Role,
        agent: String,
        model: Option<String>,
    },
    AgentText {
        step_id: Uuid,
        text: String,
    },
    AgentThought {
        step_id: Uuid,
        text: String,
    },
    AgentTool {
        step_id: Uuid,
        name: String,
        detail: String,
    },
    Permission {
        step_id: Uuid,
        action: String,
        allowed: bool,
        reason: String,
    },
    AgentFinished {
        step_id: Uuid,
        role: Role,
        agent: String,
        ok: bool,
        duration_ms: u64,
        usage: Usage,
        cost: Cost,
        error: Option<String>,
    },
    TestStarted {
        #[serde(default)]
        stage: Stage,
        command: String,
    },
    TestFinished {
        #[serde(default)]
        stage: Stage,
        command: String,
        passed: bool,
        exit_code: Option<i32>,
        timed_out: bool,
        duration_ms: u64,
    },
    /// What the checks prove, compared with the state before the change.
    Verified {
        status: Status,
        summary: String,
        concerns: Vec<String>,
    },
    Reviewed {
        verdict: Verdict,
        findings: usize,
        independent: bool,
    },
    Decision {
        gate: String,
        approved: bool,
        comment: Option<String>,
    },
    Note {
        message: String,
    },
    Warning {
        message: String,
    },
}
