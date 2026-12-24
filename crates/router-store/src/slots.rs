//! Limits on concurrency, across all processes that share the database.
//!
//! First come, first served: a place in line is a row, and whoever has fewer
//! than `limit` live rows before its own may proceed. Nothing has to be handed
//! over, so a process that dies cannot block the others for longer than it
//! takes its lease to expire.

use crate::{Lease, Result, Store, lease_cutoff};
use sqlx::Row;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    id: i64,
    pub resource: String,
}

const LIVE: &str = "FROM slots s JOIN runs r ON r.id = s.run_id AND r.owner = s.owner
    WHERE s.resource = ? AND r.heartbeat_at >= ?";

impl Store {
    pub async fn queue(&self, lease: &Lease, resource: &str) -> Result<Ticket> {
        let row = sqlx::query(
            "INSERT INTO slots (run_id, owner, resource) VALUES (?, ?, ?) RETURNING id",
        )
        .bind(lease.run_id.to_string())
        .bind(&lease.owner)
        .bind(resource)
        .fetch_one(&self.pool)
        .await?;
        Ok(Ticket {
            id: row.try_get(0)?,
            resource: resource.into(),
        })
    }

    /// How many live places in line are before this one.
    pub async fn ahead(&self, ticket: &Ticket) -> Result<u32> {
        let sql = format!("SELECT count(*) {LIVE} AND s.id < ?");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&ticket.resource)
            .bind(lease_cutoff())
            .bind(ticket.id)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.try_get(0)?)
    }

    /// Everyone using or waiting for a resource.
    pub async fn in_line(&self, resource: &str) -> Result<u32> {
        let sql = format!("SELECT count(*) {LIVE}");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(resource)
            .bind(lease_cutoff())
            .fetch_one(&self.pool)
            .await?;
        Ok(row.try_get(0)?)
    }

    pub async fn leave(&self, ticket: &Ticket) -> Result<()> {
        sqlx::query("DELETE FROM slots WHERE id = ?")
            .bind(ticket.id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
