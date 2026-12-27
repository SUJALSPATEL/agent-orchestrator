//! Observations of subscription limits.

use crate::{Result, Store, from_millis, millis};
use chrono::{TimeDelta, Utc};
use router_core::quota::Observation;
use sqlx::Row;

/// How long observations are kept.
const KEEP: TimeDelta = TimeDelta::days(90);

impl Store {
    /// Adds an observation, unless it repeats the last one of its window.
    pub async fn save_quota(&self, seen: &Observation) -> Result<()> {
        let resets_at = seen.resets_at.map(millis);
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let last = sqlx::query(
            "SELECT id, used_percent, limited, resets_at FROM quota_observations
             WHERE account = ? AND window = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(&seen.account)
        .bind(&seen.window)
        .fetch_optional(&mut *tx)
        .await?;
        let repeated = match &last {
            Some(row) => {
                row.try_get::<Option<f64>, _>("used_percent")? == seen.used_percent
                    && row.try_get::<bool, _>("limited")? == seen.limited
                    && row.try_get::<Option<i64>, _>("resets_at")? == resets_at
            }
            None => false,
        };
        if let (true, Some(row)) = (repeated, &last) {
            sqlx::query("UPDATE quota_observations SET observed_at = ?, source = ? WHERE id = ?")
                .bind(millis(seen.observed_at))
                .bind(&seen.source)
                .bind(row.try_get::<i64, _>("id")?)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "INSERT INTO quota_observations
                    (account, window, used_percent, limited, resets_at, observed_at, source)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&seen.account)
            .bind(&seen.window)
            .bind(seen.used_percent)
            .bind(seen.limited)
            .bind(resets_at)
            .bind(millis(seen.observed_at))
            .bind(&seen.source)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM quota_observations WHERE observed_at < ?")
                .bind(millis(Utc::now() - KEEP))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The latest observation of every window.
    pub async fn quota(&self) -> Result<Vec<Observation>> {
        sqlx::query(
            "SELECT * FROM quota_observations
             WHERE id IN (SELECT max(id) FROM quota_observations GROUP BY account, window)
             ORDER BY account, window",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(Observation {
                account: row.try_get("account")?,
                window: row.try_get("window")?,
                used_percent: row.try_get("used_percent")?,
                limited: row.try_get("limited")?,
                resets_at: row.try_get::<Option<i64>, _>("resets_at")?.map(from_millis),
                observed_at: from_millis(row.try_get("observed_at")?),
                source: row.try_get("source")?,
            })
        })
        .collect()
    }
}
