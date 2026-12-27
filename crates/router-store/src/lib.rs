//! Durable state for the orchestrator.
//!
//! * Every write is redacted before it reaches the disk.
//! * A run may only be changed by the process holding its lease, and only
//!   along a valid workflow transition. A process that loses its lease (for
//!   example after the machine slept) finds out on its next write.
//! * State changes and the events describing them commit together.

mod measure;
mod quota;
mod records;
mod retention;
mod slots;

pub use measure::{AgentStats, ContextRow, CostRow, OutcomeRow, Stats};
pub use records::{DecisionRecord, Fate, StepRecord, StepStatus, TestRecord};

pub use slots::Ticket;

use chrono::{DateTime, Utc};
use router_core::{Event, EventKind, RunRecord, RunState, redact::Redactor};
use sqlx::{
    Row, SqlitePool,
    sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
    },
};
use std::{path::Path, sync::Arc, time::Duration};
use thiserror::Error;
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 7;

/// A lease not renewed for this long belongs to a dead process.
pub const LEASE_EXPIRY: Duration = Duration::from_secs(20);

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("stored data is not readable: {0}")]
    Corrupt(#[from] serde_json::Error),
    #[error("stored data is not readable: {0}")]
    Invalid(String),
    #[error("the database was created by a newer version of router (schema {0})")]
    TooNew(i64),
    #[error("no run matches '{0}'")]
    NotFound(String),
    #[error("'{0}' matches more than one run; use more characters")]
    Ambiguous(String),
    #[error("a run cannot go from {from} to {to}")]
    InvalidTransition { from: RunState, to: RunState },
    #[error("another process is working on this run")]
    LeaseLost,
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Identifies one process (or server task) as the driver of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub run_id: Uuid,
    owner: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heartbeat {
    Alive { cancel_requested: bool },
    Lost,
}

/// A run together with facts about who is driving it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RunView {
    #[serde(flatten)]
    pub run: RunRecord,
    /// The run should be progressing but the process driving it is gone.
    pub interrupted: bool,
    pub cancel_requested: bool,
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    redactor: Arc<Redactor>,
}

pub(crate) fn millis(at: DateTime<Utc>) -> i64 {
    at.timestamp_millis()
}
pub(crate) fn from_millis(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}
pub(crate) fn lease_cutoff() -> i64 {
    millis(Utc::now()) - LEASE_EXPIRY.as_millis() as i64
}

impl Store {
    pub async fn open(path: &Path, redactor: Redactor) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Survive power loss, not only process crashes.
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        let store = Self {
            pool,
            redactor: Arc::new(redactor),
        };
        store.back_up(path).await?;
        store.migrate().await?;
        Ok(store)
    }

    /// Keeps a copy of a database that is about to be upgraded, since older
    /// versions of this program cannot open it afterwards.
    async fn back_up(&self, path: &Path) -> Result<()> {
        let version: i64 = sqlx::query("PRAGMA user_version")
            .fetch_one(&self.pool)
            .await?
            .try_get(0)?;
        if version == 0 || version >= SCHEMA_VERSION {
            return Ok(());
        }
        let name = format!("{}.schema-{version}.bak", path.display());
        if Path::new(&name).exists() {
            return Ok(());
        }
        // Complete under its final name, or not there at all.
        let unfinished = format!("{name}.{}", Uuid::new_v4().simple());
        sqlx::query("VACUUM INTO ?")
            .bind(&unfinished)
            .execute(&self.pool)
            .await?;
        std::fs::rename(&unfinished, &name).map_err(sqlx::Error::Io)?;
        Ok(())
    }

    async fn migrate(&self) -> Result<()> {
        // IMMEDIATE takes the write lock first, so two processes starting at
        // once cannot both decide to create the schema.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let version: i64 = sqlx::query("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?
            .try_get(0)?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::TooNew(version));
        }
        if version < 1 {
            sqlx::raw_sql(include_str!("schema.sql"))
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql("PRAGMA user_version = 1")
                .execute(&mut *tx)
                .await?;
        }
        if version < 2 {
            sqlx::raw_sql(include_str!("schema_v2.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 3 {
            sqlx::raw_sql(include_str!("schema_v3.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 4 {
            sqlx::raw_sql(include_str!("schema_v4.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 5 {
            sqlx::raw_sql(include_str!("schema_v5.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 6 {
            sqlx::raw_sql(include_str!("schema_v6.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 7 {
            sqlx::raw_sql(include_str!("schema_v7.sql"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Closes the files. Without this they close shortly after the last use,
    /// which is too late for whoever wants to delete them now.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// Runs SQLite's own consistency check.
    pub async fn check(&self) -> Result<()> {
        let row = sqlx::query("PRAGMA quick_check(1)")
            .fetch_one(&self.pool)
            .await?;
        match row.try_get::<String, _>(0)?.as_str() {
            "ok" => Ok(()),
            problem => Err(StoreError::Invalid(problem.to_string())),
        }
    }

    /// The same database, with other secrets to keep out of it.
    pub fn redacting_with(&self, redactor: Redactor) -> Self {
        Self {
            pool: self.pool.clone(),
            redactor: Arc::new(redactor),
        }
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub(crate) fn encode<T: serde::Serialize>(&self, value: &T) -> Result<String> {
        // Redact decoded strings rather than JSON text, where escaping could
        // disguise a secret.
        fn walk(value: &mut serde_json::Value, redactor: &Redactor) {
            match value {
                serde_json::Value::String(s) => *s = redactor.redact(s),
                serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, redactor)),
                serde_json::Value::Object(map) => map.values_mut().for_each(|v| walk(v, redactor)),
                _ => {}
            }
        }
        let mut value = serde_json::to_value(value)?;
        walk(&mut value, &self.redactor);
        Ok(value.to_string())
    }

    // ---- runs ----------------------------------------------------------

    /// Persists a new run and returns the lease on it.
    pub async fn create_run(&self, run: &RunRecord) -> Result<Lease> {
        let lease = Lease {
            run_id: run.id,
            owner: Uuid::new_v4().to_string(),
        };
        sqlx::query(
            "INSERT INTO runs (id, state, created_at, updated_at, data, owner, heartbeat_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run.id.to_string())
        .bind(run.state.as_str())
        .bind(millis(run.created_at))
        .bind(millis(run.updated_at))
        .bind(self.encode(run)?)
        .bind(&lease.owner)
        .bind(millis(Utc::now()))
        .execute(&self.pool)
        .await?;
        Ok(lease)
    }

    pub async fn get_run(&self, id: Uuid) -> Result<RunView> {
        sqlx::query("SELECT * FROM runs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .map(|row| read_run(&row))
            .unwrap_or_else(|| Err(StoreError::NotFound(id.to_string())))
    }

    /// Looks a run up by its id or any unambiguous prefix of it.
    pub async fn find_run(&self, prefix: &str) -> Result<RunView> {
        let wanted: String = prefix
            .chars()
            .filter(|c| *c != '-')
            .collect::<String>()
            .to_ascii_lowercase();
        if wanted.is_empty() || !wanted.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(StoreError::NotFound(prefix.into()));
        }
        let rows =
            sqlx::query("SELECT * FROM runs WHERE replace(id, '-', '') LIKE ? || '%' LIMIT 2")
                .bind(wanted)
                .fetch_all(&self.pool)
                .await?;
        match rows.as_slice() {
            [] => Err(StoreError::NotFound(prefix.into())),
            [row] => read_run(row),
            _ => Err(StoreError::Ambiguous(prefix.into())),
        }
    }

    pub async fn list_runs(&self, limit: u32) -> Result<Vec<RunView>> {
        sqlx::query("SELECT * FROM runs ORDER BY created_at DESC, id LIMIT ?")
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(read_run)
            .collect()
    }

    /// Saves changes that do not move the run to another state.
    pub async fn save_run(&self, lease: &Lease, run: &mut RunRecord) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        self.write_run(&mut tx, lease, run).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Moves the run to `to`, saving all other pending changes with it.
    pub async fn transition(
        &self,
        lease: &Lease,
        run: &mut RunRecord,
        to: RunState,
        reason: Option<String>,
    ) -> Result<()> {
        let from = run.state;
        if !from.can_transition_to(to) {
            return Err(StoreError::InvalidTransition { from, to });
        }
        let previous = run.resume_state;
        if to.is_stopped() && !from.is_stopped() {
            run.resume_state = Some(from);
        }
        run.state = to;
        let saved = async {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            self.write_run(&mut tx, lease, run).await?;
            self.write_event(
                &mut tx,
                run.id,
                &EventKind::StateChanged { from, to, reason },
            )
            .await?;
            tx.commit().await?;
            Ok(())
        }
        .await;
        if saved.is_err() {
            // Memory must keep matching what is on disk.
            run.state = from;
            run.resume_state = previous;
        }
        saved
    }

    async fn write_run(
        &self,
        tx: &mut sqlx::SqliteConnection,
        lease: &Lease,
        run: &mut RunRecord,
    ) -> Result<()> {
        run.updated_at = Utc::now();
        let changed = sqlx::query(
            "UPDATE runs SET state = ?, updated_at = ?, data = ? WHERE id = ? AND owner = ?",
        )
        .bind(run.state.as_str())
        .bind(millis(run.updated_at))
        .bind(self.encode(run)?)
        .bind(run.id.to_string())
        .bind(&lease.owner)
        .execute(tx)
        .await?
        .rows_affected();
        if changed == 1 {
            Ok(())
        } else {
            Err(StoreError::LeaseLost)
        }
    }

    // ---- leases --------------------------------------------------------

    /// Takes the lease if nobody live holds it, clearing any stale
    /// cancellation request.
    pub async fn acquire(&self, run_id: Uuid) -> Result<Lease> {
        let owner = Uuid::new_v4().to_string();
        let taken = sqlx::query(
            "UPDATE runs SET owner = ?, heartbeat_at = ?, cancel_requested = 0
             WHERE id = ? AND (owner IS NULL OR heartbeat_at < ?)",
        )
        .bind(&owner)
        .bind(millis(Utc::now()))
        .bind(run_id.to_string())
        .bind(lease_cutoff())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if taken == 1 {
            // Places in line of the previous driver.
            sqlx::query("DELETE FROM slots WHERE run_id = ?")
                .bind(run_id.to_string())
                .execute(&self.pool)
                .await?;
            Ok(Lease { run_id, owner })
        } else {
            Err(StoreError::LeaseLost)
        }
    }

    pub async fn heartbeat(&self, lease: &Lease) -> Result<Heartbeat> {
        let row = sqlx::query(
            "UPDATE runs SET heartbeat_at = ? WHERE id = ? AND owner = ? RETURNING cancel_requested",
        )
        .bind(millis(Utc::now()))
        .bind(lease.run_id.to_string())
        .bind(&lease.owner)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(row) => Heartbeat::Alive {
                cancel_requested: row.try_get(0)?,
            },
            None => Heartbeat::Lost,
        })
    }

    pub async fn release(&self, lease: &Lease) -> Result<()> {
        sqlx::query("DELETE FROM slots WHERE owner = ?")
            .bind(&lease.owner)
            .execute(&self.pool)
            .await?;
        sqlx::query("UPDATE runs SET owner = NULL, heartbeat_at = NULL WHERE id = ? AND owner = ?")
            .bind(lease.run_id.to_string())
            .bind(&lease.owner)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Asks the process driving the run to stop. Returns whether there is one.
    pub async fn request_cancel(&self, run_id: Uuid) -> Result<bool> {
        let changed = sqlx::query(
            "UPDATE runs SET cancel_requested = 1
             WHERE id = ? AND owner IS NOT NULL AND heartbeat_at >= ?",
        )
        .bind(run_id.to_string())
        .bind(lease_cutoff())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(changed == 1)
    }

    // ---- events --------------------------------------------------------

    pub async fn append_event(&self, run_id: Uuid, kind: &EventKind) -> Result<()> {
        let mut connection = self.pool.acquire().await?;
        self.write_event(&mut connection, run_id, kind).await
    }

    async fn write_event(
        &self,
        connection: &mut sqlx::SqliteConnection,
        run_id: Uuid,
        kind: &EventKind,
    ) -> Result<()> {
        sqlx::query("INSERT INTO events (run_id, at, data) VALUES (?, ?, ?)")
            .bind(run_id.to_string())
            .bind(millis(Utc::now()))
            .bind(self.encode(kind)?)
            .execute(connection)
            .await?;
        Ok(())
    }

    /// Events after `cursor` in order, optionally for a single run.
    pub async fn events_after(
        &self,
        cursor: i64,
        run_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<Event>> {
        let rows = match run_id {
            Some(run) => {
                sqlx::query("SELECT * FROM events WHERE run_id = ? AND id > ? ORDER BY id LIMIT ?")
                    .bind(run.to_string())
                    .bind(cursor)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("SELECT * FROM events WHERE id > ? ORDER BY id LIMIT ?")
                    .bind(cursor)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        rows.iter()
            .map(|row| {
                Ok(Event {
                    id: row.try_get("id")?,
                    run_id: parse_uuid(&row.try_get::<String, _>("run_id")?)?,
                    at: from_millis(row.try_get("at")?),
                    kind: serde_json::from_str(&row.try_get::<String, _>("data")?)?,
                })
            })
            .collect()
    }

    pub async fn last_event_id(&self) -> Result<i64> {
        let row = sqlx::query("SELECT coalesce(max(id), 0) FROM events")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.try_get(0)?)
    }

    // ---- trusted project configuration -----------------------------------

    pub async fn trust_config(&self, path: &str, sha256: &str) -> Result<()> {
        sqlx::query("INSERT INTO trusted_configs VALUES (?, ?) ON CONFLICT (path) DO UPDATE SET sha256 = excluded.sha256")
            .bind(path)
            .bind(sha256)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn is_config_trusted(&self, path: &str, sha256: &str) -> Result<bool> {
        Ok(
            sqlx::query("SELECT 1 FROM trusted_configs WHERE path = ? AND sha256 = ?")
                .bind(path)
                .bind(sha256)
                .fetch_optional(&self.pool)
                .await?
                .is_some(),
        )
    }
}

pub(crate) fn parse_uuid(text: &str) -> Result<Uuid> {
    Uuid::parse_str(text).map_err(|e| StoreError::Invalid(e.to_string()))
}

fn read_run(row: &SqliteRow) -> Result<RunView> {
    let run: RunRecord = serde_json::from_str(&row.try_get::<String, _>("data")?)?;
    let heartbeat: Option<i64> = row.try_get("heartbeat_at")?;
    let live = heartbeat.is_some_and(|at| at >= lease_cutoff());
    Ok(RunView {
        interrupted: run.state.is_active() && !live,
        cancel_requested: row.try_get("cancel_requested")?,
        run,
    })
}
