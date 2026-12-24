//! Handoff to a tool that has no programmatic interface. The brief is written
//! to a file and a person carries it out in the prepared worktree.

use crate::{AgentContext, AgentError, AgentReport, AgentTask, Auth, CodingAgent, Probe};
use async_trait::async_trait;
use router_core::{Capabilities, config::Adapter};
use std::path::PathBuf;

pub struct ManualAgent {
    pub name: String,
    /// Where briefs are written; outside the worktree, so they are never
    /// mistaken for part of the change.
    pub directory: PathBuf,
}

#[async_trait]
impl CodingAgent for ManualAgent {
    fn capabilities(&self) -> Capabilities {
        Adapter::Manual.capabilities()
    }

    async fn probe(&self) -> Probe {
        Probe::ready(
            None,
            Auth::Unknown,
            "manual handoff: a brief is exported for you to carry out",
        )
    }

    async fn run(&self, task: &AgentTask, _: &AgentContext) -> AgentReport {
        let stamp = task
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = self.directory.join(format!("{stamp}-{}.md", task.role));
        let text = format!(
            "<!-- Exported by agent-router for {}. -->\n\n\
             Work in this directory, which is an isolated copy of the repository:\n\n    {}\n\n{}",
            self.name,
            task.cwd.display(),
            task.prompt
        );
        let written = async {
            tokio::fs::create_dir_all(&self.directory).await?;
            tokio::fs::write(&path, text).await
        };
        match written.await {
            Ok(()) => {
                let mut report =
                    AgentReport::new(Ok(format!("Brief exported to {}", path.display())));
                report.handoff = Some(path);
                report
            }
            Err(e) => AgentReport::new(Err(AgentError::Failed(format!("{}: {e}", path.display())))),
        }
    }
}
