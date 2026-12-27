//! Aggregated measurements. Reported and estimated money are never added
//! together, and steps without a price are counted instead of guessed.

use crate::{Result, Store};
use router_core::{Estimate, Level, Role, TaskKind, budget::Spent, routing::Sample};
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

/// Whether work held up, by who did it and what it was.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OutcomeRow {
    pub agent: String,
    pub role: String,
    pub kind: String,
    pub steps: u32,
    /// Steps of which the result is known.
    pub judged: u32,
    pub good: u32,
}

/// Average input per step of a role, where both numbers are known.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContextRow {
    pub role: String,
    pub steps: u32,
    /// Estimated at four bytes per token.
    pub prompt_tokens: f64,
    /// As reported by the agents: the prompt, sent again on every turn, their
    /// own instructions, and what they read.
    pub input_tokens: f64,
    pub cached_tokens: f64,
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
    pub outcomes: Vec<OutcomeRow>,
    pub context: Vec<ContextRow>,
    /// Known cost of all runs, failed ones included, per completed run.
    pub usd_per_completed_run: Option<f64>,
    /// Agent sessions of all runs per completed run.
    pub sessions_per_completed_run: Option<f64>,
    /// Share of runs whose first pass through the checks failed.
    pub first_attempt_failure_rate: Option<f64>,
    /// Share of reviews that did not approve.
    pub review_defect_rate: Option<f64>,
    /// Share of changes that were accepted in the end, of those decided on.
    pub acceptance_rate: Option<f64>,
}

/// 1 if a step's work held up, 0 if it did not, NULL if that is not known. That
/// a service could not be used says nothing about the quality of its work.
const GOOD: &str = "(CASE WHEN outcome = 'bad' THEN 0 WHEN outcome = 'good' THEN 1
    WHEN coalesce(error_kind, '') IN ('unavailable', 'auth', 'rate_limit', 'protocol', 'budget', 'interrupted') THEN NULL
    WHEN status = 'failed' THEN 0 END)";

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
            outcomes: self.outcomes().await?,
            context: self.context().await?,
            usd_per_completed_run: self
                .rate("SELECT sum(cost_usd) / (SELECT nullif(count(*), 0) FROM runs WHERE state = 'completed') FROM steps")
                .await?,
            sessions_per_completed_run: self
                .rate("SELECT count(*) * 1.0 / (SELECT nullif(count(*), 0) FROM runs WHERE state = 'completed') FROM steps")
                .await?,
            first_attempt_failure_rate: self
                .rate("SELECT avg(failed) FROM (SELECT max(NOT passed) AS failed FROM test_results WHERE attempt = 1 AND stage = 'change' GROUP BY run_id)")
                .await?,
            review_defect_rate: self.rate("SELECT avg(verdict = 'request_changes') FROM reviews").await?,
            acceptance_rate: self
                .rate("SELECT avg(approved) FROM decisions WHERE id IN (SELECT max(id) FROM decisions WHERE gate = 'final' GROUP BY run_id)")
                .await?,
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

    /// Recent results per agent in a role, as input to routing.
    ///
    /// Finishing is not enough to count as a success. Work that nothing is
    /// known about does not count at all, and neither does that of another
    /// model than the one an agent is set to in `models`.
    pub async fn history(
        &self,
        role: Role,
        repo: &std::path::Path,
        models: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, Vec<Sample>>> {
        let sql = format!(
            "SELECT s.agent, s.model, s.kind, {GOOD} AS good,
                json_extract(r.data, '$.assessment.complexity') AS complexity,
                json_extract(r.data, '$.request.repo') AS repo
             FROM (SELECT * FROM steps WHERE role = ? AND {GOOD} IS NOT NULL
                   ORDER BY started_at DESC LIMIT 500) s JOIN runs r ON r.id = s.run_id"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(role.as_str())
            .fetch_all(&self.pool)
            .await?;
        let repo = repo.to_string_lossy();
        let mut found: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
        for row in &rows {
            let agent: String = row.try_get("agent")?;
            let model: Option<String> = row.try_get("model")?;
            // Providers add dates and the like to the name that was asked for.
            let other = models
                .get(&agent)
                .zip(model)
                .is_some_and(|(now, then)| !then.contains(now.as_str()));
            if other {
                continue;
            }
            let word = |name: &str| row.try_get::<Option<String>, _>(name);
            found.entry(agent).or_default().push(Sample {
                good: row.try_get("good")?,
                kind: word("kind")?.and_then(|k| k.parse().ok()),
                complexity: word("complexity")?.and_then(|c| c.parse().ok()),
                same_repository: word("repo")?.is_some_and(|r| r == repo),
            });
        }
        Ok(found)
    }

    /// What completed runs like this one needed.
    pub async fn similar(&self, kind: TaskKind, complexity: Level) -> Result<Option<Estimate>> {
        let row = sqlx::query(
            "SELECT count(*) AS runs, avg(sessions) AS sessions, avg(ms) AS ms, avg(usd) AS usd
             FROM (SELECT count(*) AS sessions, total(s.duration_ms) AS ms, sum(s.cost_usd) AS usd
                   FROM runs r JOIN steps s ON s.run_id = r.id
                   WHERE r.state = 'completed' AND json_extract(r.data, '$.assessment.kind') = ?
                     AND json_extract(r.data, '$.assessment.complexity') = ?
                   GROUP BY r.id ORDER BY r.created_at DESC LIMIT 50)",
        )
        .bind(kind.as_str())
        .bind(complexity.as_str())
        .fetch_one(&self.pool)
        .await?;
        let runs: u32 = row.try_get("runs")?;
        if runs < 3 {
            return Ok(None);
        }
        Ok(Some(Estimate {
            runs,
            sessions: row.try_get("sessions")?,
            agent_minutes: row.try_get::<f64, _>("ms")? / 60_000.0,
            usd: row.try_get("usd")?,
        }))
    }

    async fn context(&self) -> Result<Vec<ContextRow>> {
        sqlx::query(
            "SELECT role, count(*) AS steps, avg(prompt_bytes) / 4 AS prompt,
                avg(input_tokens) AS input, avg(coalesce(cached_tokens, 0)) AS cached
             FROM steps WHERE prompt_bytes IS NOT NULL AND input_tokens IS NOT NULL
             GROUP BY role ORDER BY role",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(ContextRow {
                role: row.try_get("role")?,
                steps: row.try_get("steps")?,
                prompt_tokens: row.try_get("prompt")?,
                input_tokens: row.try_get("input")?,
                cached_tokens: row.try_get("cached")?,
            })
        })
        .collect()
    }

    async fn outcomes(&self) -> Result<Vec<OutcomeRow>> {
        let sql = format!(
            "SELECT agent, role, coalesce(kind, 'unknown') AS kind, count(*) AS steps,
                count({GOOD}) AS judged, coalesce(sum({GOOD}), 0) AS good
             FROM steps WHERE status != 'running' GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
        );
        sqlx::query(AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                Ok(OutcomeRow {
                    agent: row.try_get("agent")?,
                    role: row.try_get("role")?,
                    kind: row.try_get("kind")?,
                    steps: row.try_get("steps")?,
                    judged: row.try_get("judged")?,
                    good: row.try_get("good")?,
                })
            })
            .collect()
    }
}
