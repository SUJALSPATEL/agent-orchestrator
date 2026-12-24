//! Applies the user's `[history]` settings.

use crate::{app::App, engine::EngineError};
use router_core::config::History;
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Pruned {
    /// Runs deleted, or to be deleted.
    pub runs: Vec<Uuid>,
    /// Runs whose output was deleted while the rest was kept.
    pub trimmed: u32,
    pub kept_because: Vec<String>,
    /// Size of the database afterwards.
    pub bytes: u64,
}

impl App {
    /// Deletes what `[history]` in the global configuration no longer keeps.
    /// Without settings, that is nothing.
    pub async fn prune(&self, dry_run: bool) -> Result<Pruned, EngineError> {
        // A repository's own configuration has no say in this.
        let history = self.config(None).await?.config.history;
        self.prune_with(&history, dry_run).await
    }

    pub async fn prune_with(&self, h: &History, dry_run: bool) -> Result<Pruned, EngineError> {
        let store = &self.store;
        let mut out = Pruned::default();
        for id in store.expired(h.keep_runs, h.keep_days).await? {
            self.forget(id, dry_run, &mut out).await?;
        }
        if !dry_run {
            if let Some(days) = h.keep_output_days {
                out.trimmed = store.forget_output(days).await?;
            }
            if let Some(limit) = h.max_mb {
                let limit = u64::from(limit) * 1024 * 1024;
                for id in store.expired(Some(0), None).await? {
                    if store.size().await? <= limit {
                        break;
                    }
                    self.forget(id, false, &mut out).await?;
                }
            }
            if (!out.runs.is_empty() || out.trimmed > 0)
                && let Err(error) = store.compact().await
            {
                // Needs free disk space and that nobody else is writing. The
                // next time does as well.
                tracing::warn!(%error, "the database could not be compacted");
            }
        }
        out.bytes = store.size().await?;
        Ok(out)
    }

    async fn forget(&self, id: Uuid, dry_run: bool, out: &mut Pruned) -> Result<(), EngineError> {
        if dry_run {
            out.runs.push(id);
            return Ok(());
        }
        let run = self.store.get_run(id).await?.run;
        // The record is what says where the worktree is, so that goes first.
        let cleaned = async { self.engine_for(&run).await?.clean(id, false).await };
        let has_worktree = run.workspace.as_ref().is_some_and(|w| w.worktree.exists());
        if let Err(e) = cleaned.await
            && has_worktree
        {
            let why = format!("{}: its worktree could not be removed: {e}", run.short_id());
            out.kept_because.push(why);
            return Ok(());
        }
        let prefix = format!("{}-", run.short_id());
        if let Ok(briefs) = std::fs::read_dir(self.paths.handoffs()) {
            for brief in briefs.flatten() {
                if brief.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = std::fs::remove_file(brief.path());
                }
            }
        }
        if self.store.forget_run(id).await? {
            out.runs.push(id);
        }
        Ok(())
    }
}
