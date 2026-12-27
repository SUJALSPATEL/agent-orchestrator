//! Per-step, per-test and per-decision records.

use crate::{Result, Store, StoreError, from_millis, millis, parse_uuid};
use chrono::{DateTime, Utc};
use router_core::{
    Cost, Role, TaskKind, Usage,
    handoff::Review,
    testing::TestOutput,
    verification::{Outcome, Stage},
};
use serde::{Deserialize, Serialize};
use sqlx::{Row, sqlite::SqliteRow};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    /// Handed to a person.
    HandedOff,
}

impl StepStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::HandedOff => "handed_off",
        }
    }
    fn parse(text: &str) -> Result<Self> {
        [
            Self::Running,
            Self::Succeeded,
            Self::Failed,
            Self::Cancelled,
            Self::HandedOff,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
        .ok_or_else(|| StoreError::Invalid(format!("step status '{text}'")))
    }
}

/// One agent working in one role.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRecord {
    pub id: Uuid,
    pub run_id: Uuid,
    pub role: Role,
    pub agent: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub status: StepStatus,
    pub started_at: DateTime<Utc>,
    pub duration_ms: Option<u64>,
    pub usage: Usage,
    pub cost: Cost,
    pub tool_calls: u32,
    pub session_id: Option<String>,
    pub output: Option<String>,
    pub error: Option<String>,
    /// Kind of task it was part of.
    pub kind: Option<TaskKind>,
    /// Whether the work held up when checked, reviewed or decided on.
    pub good: Option<bool>,
    pub good_reason: Option<String>,
    /// Size of the prompt. What the agent reads by itself comes on top.
    pub prompt_bytes: Option<u32>,
    pub agent_version: Option<String>,
    pub ended_at: Option<DateTime<Utc>>,
    /// What went wrong, as one word.
    pub error_kind: Option<String>,
    /// Requests that the agent had to repeat.
    pub retries: Option<u32>,
    #[serde(flatten)]
    pub fate: Fate,
}

/// What became of the work of a step. Each is known separately: a change can
/// pass its checks and still be rejected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fate {
    /// Status of the checks, such as `passed` or `regression`.
    pub checks: Option<String>,
    /// Verdict of the last review, and how much it found.
    pub review: Option<String>,
    pub findings: Option<u32>,
    pub accepted: Option<bool>,
    pub integrated: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestRecord {
    /// Which pass through the test phase this belongs to, from 1. Checks made
    /// before the change have 0.
    pub attempt: u32,
    pub stage: Stage,
    /// Git tree the check ran on.
    pub tree: String,
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    /// The tests recognised in the output. Too long for most readers, who are
    /// served better by the comparison made from it.
    #[serde(skip)]
    pub tests: TestOutput,
    #[serde(skip)]
    pub signature: String,
}

impl TestRecord {
    pub fn outcome(&self) -> Outcome {
        Outcome {
            command: self.command.clone(),
            passed: self.passed,
            exit_code: self.exit_code,
            timed_out: self.timed_out,
            tests: self.tests.clone(),
            signature: self.signature.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub gate: String,
    pub approved: bool,
    pub comment: Option<String>,
    pub at: DateTime<Utc>,
    /// The content that was approved, and the commit it was approved to follow.
    pub source_tree: Option<String>,
    pub target_commit: Option<String>,
    /// Open concerns that the person knowingly accepted.
    pub accepted: Option<String>,
}

fn signed(n: Option<u64>) -> Option<i64> {
    n.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
}
fn unsigned(n: Option<i64>) -> Option<u64> {
    n.and_then(|n| u64::try_from(n).ok())
}

impl Store {
    /// Inserts the step, or replaces it once it has finished.
    pub async fn save_step(&self, step: &StepRecord) -> Result<()> {
        let redact = |text: &Option<String>| text.as_ref().map(|t| self.redactor.redact(t));
        sqlx::query(
            "INSERT OR REPLACE INTO steps (id, run_id, role, agent, provider, model, status, started_at,
                duration_ms, input_tokens, output_tokens, cached_tokens, cost_kind, cost_usd, tool_calls,
                session_id, output, error, kind, outcome, outcome_reason,
                prompt_bytes, agent_version, ended_at, error_kind, retries, checks, review, findings,
                accepted, integrated)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                ?, ?, ?)",
        )
        .bind(step.id.to_string())
        .bind(step.run_id.to_string())
        .bind(step.role.as_str())
        .bind(&step.agent)
        .bind(&step.provider)
        .bind(&step.model)
        .bind(step.status.as_str())
        .bind(millis(step.started_at))
        .bind(signed(step.duration_ms))
        .bind(signed(step.usage.input_tokens))
        .bind(signed(step.usage.output_tokens))
        .bind(signed(step.usage.cached_tokens))
        .bind(step.cost.label())
        .bind(step.cost.usd())
        .bind(step.tool_calls)
        .bind(&step.session_id)
        .bind(redact(&step.output))
        .bind(redact(&step.error))
        .bind(step.kind.map(TaskKind::as_str))
        .bind(step.good.map(outcome))
        .bind(redact(&step.good_reason))
        .bind(step.prompt_bytes)
        .bind(&step.agent_version)
        .bind(step.ended_at.map(millis))
        .bind(&step.error_kind)
        .bind(step.retries)
        .bind(&step.fate.checks)
        .bind(&step.fate.review)
        .bind(step.fate.findings)
        .bind(step.fate.accepted)
        .bind(step.fate.integrated)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Adds what has become known about the work of a step.
    pub async fn save_fate(&self, id: Uuid, known: &Fate) -> Result<()> {
        sqlx::query(
            "UPDATE steps SET checks = coalesce(?, checks), review = coalesce(?, review),
                findings = coalesce(?, findings), accepted = coalesce(?, accepted),
                integrated = coalesce(?, integrated) WHERE id = ?",
        )
        .bind(&known.checks)
        .bind(&known.review)
        .bind(known.findings)
        .bind(known.accepted)
        .bind(known.integrated)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Records whether the work of a step held up. Later evidence counts more.
    pub async fn grade_step(&self, id: Uuid, good: bool, reason: &str) -> Result<()> {
        sqlx::query("UPDATE steps SET outcome = ?, outcome_reason = ? WHERE id = ?")
            .bind(outcome(good))
            .bind(self.redactor.redact(reason))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The step that produced the current content of a run's worktree.
    pub async fn last_writing_step(&self, run_id: Uuid) -> Result<Option<StepRecord>> {
        let steps = self.steps(run_id).await?.into_iter().rev();
        let done = [StepStatus::Succeeded, StepStatus::HandedOff];
        Ok(steps
            .into_iter()
            .find(|s| s.role.writes() && done.contains(&s.status)))
    }

    pub async fn steps(&self, run_id: Uuid) -> Result<Vec<StepRecord>> {
        sqlx::query("SELECT * FROM steps WHERE run_id = ? ORDER BY started_at, rowid")
            .bind(run_id.to_string())
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(read_step)
            .collect()
    }

    /// Marks steps left running by a process that died.
    pub async fn fail_orphaned_steps(&self, run_id: Uuid) -> Result<()> {
        sqlx::query(
            "UPDATE steps SET status = 'failed', error = 'interrupted: the router process stopped',
                error_kind = 'interrupted'
             WHERE run_id = ? AND status = 'running'",
        )
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn save_test(&self, run_id: Uuid, test: &TestRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO test_results (run_id, attempt, command, passed, exit_code, timed_out,
                duration_ms, stdout, stderr, at, stage, tree, tests, signature)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(test.attempt)
        .bind(self.redactor.redact(&test.command))
        .bind(test.passed)
        .bind(test.exit_code)
        .bind(test.timed_out)
        .bind(signed(Some(test.duration_ms)))
        .bind(self.redactor.redact(&test.stdout))
        .bind(self.redactor.redact(&test.stderr))
        .bind(millis(Utc::now()))
        .bind(test.stage.as_str())
        .bind(&test.tree)
        .bind(self.encode(&test.tests)?)
        .bind(self.redactor.redact(&test.signature))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn tests(&self, run_id: Uuid) -> Result<Vec<TestRecord>> {
        sqlx::query("SELECT * FROM test_results WHERE run_id = ? ORDER BY id")
            .bind(run_id.to_string())
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                Ok(TestRecord {
                    attempt: row.try_get("attempt")?,
                    command: row.try_get("command")?,
                    passed: row.try_get("passed")?,
                    exit_code: row.try_get("exit_code")?,
                    timed_out: row.try_get("timed_out")?,
                    duration_ms: unsigned(row.try_get("duration_ms")?).unwrap_or(0),
                    stdout: row.try_get("stdout")?,
                    stderr: row.try_get("stderr")?,
                    stage: row
                        .try_get::<String, _>("stage")?
                        .parse()
                        .map_err(StoreError::Invalid)?,
                    tree: row.try_get("tree")?,
                    tests: serde_json::from_str(&row.try_get::<String, _>("tests")?)?,
                    signature: row.try_get("signature")?,
                })
            })
            .collect()
    }

    /// Remembers that this run's results from before the change hold for
    /// everything with the same `key`.
    pub async fn share_baseline(&self, key: &str, run_id: Uuid, tree: &str) -> Result<()> {
        sqlx::query("INSERT OR REPLACE INTO baselines (key, run_id, tree, at) VALUES (?, ?, ?, ?)")
            .bind(key)
            .bind(run_id.to_string())
            .bind(tree)
            .bind(millis(Utc::now()))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Shared results that are not older than `age`, and when they are from.
    pub async fn shared_baseline(
        &self,
        key: &str,
        age: chrono::TimeDelta,
    ) -> Result<Option<(DateTime<Utc>, Vec<TestRecord>)>> {
        let found = sqlx::query("SELECT run_id, tree, at FROM baselines WHERE key = ? AND at >= ?")
            .bind(key)
            .bind(millis(Utc::now() - age))
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = found else { return Ok(None) };
        let tree: String = row.try_get("tree")?;
        let tests = self.tests(parse_uuid(&row.try_get::<String, _>("run_id")?)?);
        let mut tests = tests.await?;
        tests.retain(|t| t.stage == Stage::Baseline && t.tree == tree);
        Ok(Some((from_millis(row.try_get("at")?), tests)))
    }

    pub async fn forget_baseline(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM baselines WHERE key = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_review(&self, run_id: Uuid, review: &Review) -> Result<()> {
        sqlx::query(
            "INSERT INTO reviews (run_id, verdict, findings, data, at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(review.verdict.as_str())
        .bind(i64::try_from(review.findings.len()).unwrap_or(i64::MAX))
        .bind(self.encode(review)?)
        .bind(millis(Utc::now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn save_decision(&self, run_id: Uuid, decision: &DecisionRecord) -> Result<()> {
        let redact = |text: &Option<String>| text.as_ref().map(|t| self.redactor.redact(t));
        sqlx::query(
            "INSERT INTO decisions (run_id, gate, approved, comment, at, source_tree, target_commit, accepted)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(&decision.gate)
        .bind(decision.approved)
        .bind(redact(&decision.comment))
        .bind(millis(decision.at))
        .bind(&decision.source_tree)
        .bind(&decision.target_commit)
        .bind(redact(&decision.accepted))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn decisions(&self, run_id: Uuid) -> Result<Vec<DecisionRecord>> {
        sqlx::query("SELECT * FROM decisions WHERE run_id = ? ORDER BY id")
            .bind(run_id.to_string())
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                Ok(DecisionRecord {
                    gate: row.try_get("gate")?,
                    approved: row.try_get("approved")?,
                    comment: row.try_get("comment")?,
                    at: from_millis(row.try_get("at")?),
                    source_tree: row.try_get("source_tree")?,
                    target_commit: row.try_get("target_commit")?,
                    accepted: row.try_get("accepted")?,
                })
            })
            .collect()
    }
}

fn outcome(good: bool) -> &'static str {
    if good { "good" } else { "bad" }
}

fn read_step(row: &SqliteRow) -> Result<StepRecord> {
    let usd: Option<f64> = row.try_get("cost_usd")?;
    let cost = match (row.try_get::<String, _>("cost_kind")?.as_str(), usd) {
        ("reported", Some(usd)) => Cost::Reported { usd },
        ("estimated", Some(usd)) => Cost::Estimated { usd },
        ("subscription", _) => Cost::Subscription,
        _ => Cost::Unknown,
    };
    Ok(StepRecord {
        id: parse_uuid(&row.try_get::<String, _>("id")?)?,
        run_id: parse_uuid(&row.try_get::<String, _>("run_id")?)?,
        role: row
            .try_get::<String, _>("role")?
            .parse()
            .map_err(StoreError::Invalid)?,
        agent: row.try_get("agent")?,
        provider: row.try_get("provider")?,
        model: row.try_get("model")?,
        status: StepStatus::parse(&row.try_get::<String, _>("status")?)?,
        started_at: from_millis(row.try_get("started_at")?),
        duration_ms: unsigned(row.try_get("duration_ms")?),
        usage: Usage {
            input_tokens: unsigned(row.try_get("input_tokens")?),
            output_tokens: unsigned(row.try_get("output_tokens")?),
            cached_tokens: unsigned(row.try_get("cached_tokens")?),
        },
        cost,
        tool_calls: row.try_get("tool_calls")?,
        session_id: row.try_get("session_id")?,
        output: row.try_get("output")?,
        error: row.try_get("error")?,
        kind: row
            .try_get::<Option<String>, _>("kind")?
            .map(|k| k.parse().map_err(StoreError::Invalid))
            .transpose()?,
        good: row
            .try_get::<Option<String>, _>("outcome")?
            .map(|o| o == "good"),
        good_reason: row.try_get("outcome_reason")?,
        prompt_bytes: row.try_get("prompt_bytes")?,
        agent_version: row.try_get("agent_version")?,
        ended_at: row.try_get::<Option<i64>, _>("ended_at")?.map(from_millis),
        error_kind: row.try_get("error_kind")?,
        retries: row.try_get("retries")?,
        fate: Fate {
            checks: row.try_get("checks")?,
            review: row.try_get("review")?,
            findings: row.try_get("findings")?,
            accepted: row.try_get("accepted")?,
            integrated: row.try_get("integrated")?,
        },
    })
}
