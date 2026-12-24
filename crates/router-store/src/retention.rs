//! Forgetting. Only finished runs are ever touched; whatever could still be
//! continued stays.

use crate::{Result, Store, millis};
use chrono::Utc;
use sqlx::Row;
use uuid::Uuid;

const FINISHED: &str = "state IN ('completed', 'rejected') AND owner IS NULL";

fn days_ago(days: u32) -> i64 {
    millis(Utc::now() - chrono::Duration::days(days.into()))
}

impl Store {
    /// Finished runs beyond the newest `keep_runs`, or last changed more than
    /// `keep_days` ago. Oldest first.
    pub async fn expired(
        &self,
        keep_runs: Option<u32>,
        keep_days: Option<u32>,
    ) -> Result<Vec<Uuid>> {
        let sql = format!(
            "SELECT id FROM (SELECT id, updated_at, row_number() OVER (ORDER BY updated_at DESC, id) AS place
                             FROM runs WHERE {FINISHED})
             WHERE place > ? OR updated_at < ? ORDER BY updated_at"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(keep_runs.map_or(i64::MAX, i64::from))
            .bind(keep_days.map_or(i64::MIN, days_ago))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| crate::parse_uuid(&row.try_get::<String, _>(0)?))
            .collect()
    }

    /// Deletes a finished run with everything recorded about it.
    pub async fn forget_run(&self, id: Uuid) -> Result<bool> {
        let sql = format!("DELETE FROM runs WHERE id = ? AND {FINISHED}");
        let done = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Deletes what agents and checks printed in runs that finished more than
    /// `days` ago. Results, times and costs are kept. Returns how many runs
    /// this changed.
    pub async fn forget_output(&self, days: u32) -> Result<u32> {
        let old = format!("run_id IN (SELECT id FROM runs WHERE {FINISHED} AND updated_at < ?)");
        let text = "json_extract(data, '$.type') IN ('agent_text', 'agent_thought', 'agent_tool')";
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let sql = format!(
            "SELECT count(DISTINCT run_id) FROM (
                SELECT run_id FROM steps WHERE output IS NOT NULL AND {old}
                UNION SELECT run_id FROM test_results WHERE stdout || stderr != '' AND {old})"
        );
        let before = days_ago(days);
        let changed = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(before)
            .bind(before)
            .fetch_one(&mut *tx)
            .await?
            .try_get(0)?;
        for statement in [
            format!("DELETE FROM events WHERE {text} AND {old}"),
            format!("UPDATE steps SET output = NULL WHERE {old}"),
            format!("UPDATE test_results SET stdout = '', stderr = '' WHERE {old}"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .bind(before)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Bytes in use, without space that is free for new data.
    pub async fn size(&self) -> Result<u64> {
        let row = sqlx::query(
            "SELECT (page_count - freelist_count) * page_size
             FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(u64::try_from(row.try_get::<i64, _>(0)?).unwrap_or(0))
    }

    /// Gives freed space back to the system. Also removes deleted text from
    /// the file, where it would otherwise remain readable for a while.
    pub async fn compact(&self) -> Result<()> {
        for statement in ["VACUUM", "PRAGMA wal_checkpoint(TRUNCATE)"] {
            sqlx::query(statement).execute(&self.pool).await?;
        }
        Ok(())
    }
}
