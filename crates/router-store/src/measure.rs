//! Aggregated measurements. Reported and estimated money are never added
//! together, and steps without a price are counted instead of guessed.

use crate::{Result, Store};
use router_core::{Role, budget::Spent, routing::History};
use serde::Serialize;
use sqlx::{AssertSqlSafe, Row};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CostRow {
    pub name: String,
    pub steps: u32,
    pub reported_usd: f64,
    pub estimated_usd: f64,
    /// Steps covered by a subscription or whose price is not known.
    pub unpriced_steps: u32,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentStats {
    pub agent: String,
    pub steps: u32,
    pub success_rate: f64,
    pub average_duration_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Stats {
    pub runs: u32,
    pub completed_runs: u32,
    pub by_agent: Vec<CostRow>,
    pub by_provider: Vec<CostRow>,
    pub by_role: Vec<CostRow>,
    pub by_run: Vec<CostRow>,
    pub agents: Vec<AgentStats>,
    /// Share of runs whose first pass through the checks failed.
    pub first_attempt_failure_rate: Option<f64>,
    /// Share of reviews that did not approve.
    pub review_defect_rate: Option<f64>,
    /// Share of final decisions that accepted the change.
    pub acceptance_rate: Option<f64>,
}

const FINISHED: &str = "status IN ('succeeded', 'failed')";

impl Store {
    pub async fn stats(&self) -> Result<Stats> {
        let row = sqlx::query("SELECT count(*), coalesce(sum(state = 'completed'), 0) FROM runs")
            .fetch_one(&self.pool)
            .await?;
        let agents = sqlx::query(
            "SELECT agent, count(*) AS steps, avg(status = 'succeeded') AS rate, avg(duration_ms) AS ms
             FROM steps WHERE status IN ('succeeded', 'failed') GROUP BY agent ORDER BY agent",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(AgentStats {
                agent: row.try_get("agent")?,
                steps: row.try_get("steps")?,
                success_rate: row.try_get("rate")?,
                average_duration_ms: row.try_get("ms")?,
            })
        })
        .collect::<Result<_>>()?;
        Ok(Stats {
            runs: row.try_get(0)?,
            completed_runs: row.try_get(1)?,
            by_agent: self.costs("agent").await?,
            by_provider: self.costs("coalesce(provider, agent)").await?,
            by_role: self.costs("role").await?,
            by_run: self.costs("run_id").await?,
            agents,
            first_attempt_failure_rate: self
                .rate("SELECT avg(failed) FROM (SELECT max(NOT passed) AS failed FROM test_results WHERE attempt = 1 AND stage = 'change' GROUP BY run_id)")
                .await?,
            review_defect_rate: self.rate("SELECT avg(verdict = 'request_changes') FROM reviews").await?,
            acceptance_rate: self.rate("SELECT avg(approved) FROM decisions WHERE gate = 'final'").await?,
        })
    }

    async fn rate(&self, sql: &'static str) -> Result<Option<f64>> {
        Ok(sqlx::query(sql).fetch_one(&self.pool).await?.try_get(0)?)
    }

    /// `group` is always one of the literals above, never user input.
    async fn costs(&self, group: &'static str) -> Result<Vec<CostRow>> {
        let sql = format!(
            "SELECT {group} AS name, count(*) AS steps,
                total(CASE WHEN cost_kind = 'reported' THEN cost_usd END) AS reported,
                total(CASE WHEN cost_kind = 'estimated' THEN cost_usd END) AS estimated,
                coalesce(sum(cost_usd IS NULL), 0) AS unpriced,
                coalesce(sum(input_tokens), 0) AS input, coalesce(sum(output_tokens), 0) AS output
             FROM steps WHERE status != 'running' GROUP BY 1
             ORDER BY reported + estimated DESC, steps DESC, name LIMIT 100"
        );
        sqlx::query(AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                Ok(CostRow {
                    name: row.try_get("name")?,
                    steps: row.try_get("steps")?,
                    reported_usd: row.try_get("reported")?,
                    estimated_usd: row.try_get("estimated")?,
                    unpriced_steps: row.try_get("unpriced")?,
                    input_tokens: row.try_get("input")?,
                    output_tokens: row.try_get("output")?,
                })
            })
            .collect()
    }

    /// What a run has consumed so far, for budget enforcement.
    pub async fn spent(&self, run_id: uuid::Uuid) -> Result<Spent> {
        let row = sqlx::query(
            "SELECT total(CASE WHEN cost_kind = 'reported' THEN cost_usd END) AS reported,
                total(CASE WHEN cost_kind = 'estimated' THEN cost_usd END) AS estimated,
                coalesce(sum(input_tokens), 0) AS input, coalesce(sum(output_tokens), 0) AS output,
                count(*) AS sessions, coalesce(sum(duration_ms), 0) AS ms
             FROM steps WHERE run_id = ?",
        )
        .bind(run_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        let count = |name: &str| -> Result<u64> {
            Ok(u64::try_from(row.try_get::<i64, _>(name)?).unwrap_or(0))
        };
        Ok(Spent {
            reported_usd: row.try_get("reported")?,
            estimated_usd: row.try_get("estimated")?,
            input_tokens: count("input")?,
            output_tokens: count("output")?,
            sessions: row.try_get("sessions")?,
            agent_ms: count("ms")?,
        })
    }

    /// Sessions of each agent in the last 24 hours.
    pub async fn sessions_today(&self) -> Result<BTreeMap<String, u32>> {
        let since = chrono::Utc::now().timestamp_millis() - 24 * 60 * 60 * 1000;
        sqlx::query("SELECT agent, count(*) FROM steps WHERE started_at >= ? GROUP BY agent")
            .bind(since)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }

    /// Recent success per agent in a role, as input to routing.
    pub async fn history(&self, role: Role) -> Result<BTreeMap<String, History>> {
        let sql = format!(
            "SELECT agent, count(*) AS samples, coalesce(sum(status = 'succeeded'), 0) AS successes
             FROM (SELECT agent, status FROM steps WHERE role = ? AND {FINISHED}
                   ORDER BY started_at DESC LIMIT 200) GROUP BY agent"
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(role.as_str())
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                let history = History {
                    samples: row.try_get("samples")?,
                    successes: row.try_get("successes")?,
                };
                Ok((row.try_get("agent")?, history))
            })
            .collect()
    }
}
