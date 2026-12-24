//! Diagnostics that name a remedy. Secrets are never part of the output:
//! variables are reported as set or missing only.

use crate::app::{App, Paths};
use router_agents::{Auth, find_node_worker};
use router_core::{Config, config::Adapter};
use router_workspace::{ProcessSpec, Repo, git, process::resolve, verify};
use serde::Serialize;
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    /// Something optional is missing or needs a look.
    Warning,
    /// Runs will not work until this is fixed.
    Problem,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub area: &'static str,
    pub name: String,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

fn check(
    area: &'static str,
    name: impl Into<String>,
    status: Status,
    detail: impl Into<String>,
) -> Check {
    Check {
        area,
        name: name.into(),
        status,
        detail: detail.into(),
        fix: None,
    }
}

impl Check {
    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

impl App {
    pub async fn doctor(&self, directory: &Path) -> Vec<Check> {
        use Status::*;
        let mut out = vec![check(
            "application",
            "router",
            Ok,
            format!("version {}", env!("CARGO_PKG_VERSION")),
        )];
        out.push(match self.store.check().await {
            Result::Ok(()) => check(
                "application",
                "database",
                Ok,
                self.paths.database().display().to_string(),
            ),
            Err(e) => check("application", "database", Problem, e.to_string()).fix(format!(
                "move {} aside to start with an empty history",
                self.paths.database().display()
            )),
        });

        if let Result::Ok(bytes) = self.store.size().await {
            let text = format!(
                "{:.1} MB; not encrypted, protected only by the permissions of your account",
                bytes as f64 / (1024.0 * 1024.0)
            );
            out.push(check("application", "history", Ok, text));
        }

        out.push(match git::version().await {
            Some(version) if version_at_least(&version, 2, 38) => {
                check("tools", "git", Ok, version)
            }
            Some(version) => check("tools", "git", Problem, format!("{version} is too old"))
                .fix("install git 2.38 or newer"),
            None => check("tools", "git", Problem, "not found")
                .fix("install git and make sure it is on PATH"),
        });
        let repo = Repo::discover(directory).await;
        let gh = self.config(None).await.map(|c| c.config.runtime.gh);
        let gh = gh.unwrap_or_else(|_| "gh".into());
        out.push(match resolve(&gh) {
            Some(path) => check("tools", "GitHub CLI", Ok, path.display().to_string()),
            None => check(
                "tools",
                "GitHub CLI",
                Ok,
                "not found; only needed for issues and pull requests",
            ),
        });
        match &repo {
            Result::Ok(repo) => out.push(match (repo.head().await, repo.dirty_files().await) {
                (Result::Ok(_), Result::Ok(dirty)) if dirty.is_empty() => check(
                    "project",
                    "repository",
                    Ok,
                    format!("{} is clean", repo.root().display()),
                ),
                (Result::Ok(_), Result::Ok(dirty)) => check(
                    "project",
                    "repository",
                    Warning,
                    format!(
                        "{} uncommitted file(s); runs start from the last commit",
                        dirty.len()
                    ),
                ),
                (Err(e), _) | (_, Err(e)) => check("project", "repository", Problem, e.to_string()),
            }),
            Err(e) => out.push(
                check("project", "repository", Warning, e.to_string())
                    .fix("run router inside a git repository"),
            ),
        }

        let root = repo.as_ref().ok().map(Repo::root);
        let config = match self.config(root).await {
            Result::Ok(loaded) => {
                let sources: Vec<_> = loaded
                    .sources
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                out.push(if sources.is_empty() {
                    check(
                        "application",
                        "configuration",
                        Warning,
                        "only built-in defaults are in use",
                    )
                    .fix("run `router init`")
                } else {
                    check("application", "configuration", Ok, sources.join(", "))
                });
                if let Some(path) = loaded.untrusted {
                    out.push(
                        check(
                            "project",
                            "project configuration",
                            Warning,
                            format!("{} is ignored until you trust it", path.display()),
                        )
                        .fix("review the file, then run `router config trust`"),
                    );
                }
                loaded.config
            }
            Err(e) => {
                out.push(check(
                    "application",
                    "configuration",
                    Problem,
                    e.to_string(),
                ));
                return out;
            }
        };
        if let Some(root) = root {
            let found = verify::checks(root, &config.verify).commands;
            let listed: Vec<_> = found.iter().map(|c| verify::display(c)).collect();
            out.push(if listed.is_empty() {
                check(
                    "project",
                    "checks",
                    Warning,
                    "none configured or detected; changes will be unverified",
                )
                .fix(format!(
                    "set verify.commands in {}",
                    Paths::project_config(root).display()
                ))
            } else {
                check("project", "checks", Ok, listed.join("; "))
            });
        }

        self.runtimes(&config, &mut out).await;
        self.agents(&config, &mut out).await;
        // Stable, so related checks keep the order they were made in.
        let order = ["application", "tools", "project", "providers", "agents"];
        out.sort_by_key(|c| order.iter().position(|area| *area == c.area));
        out
    }

    async fn runtimes(&self, config: &Config, out: &mut Vec<Check>) {
        use Status::*;
        let needs = |adapters: &[Adapter]| {
            config
                .enabled_agents()
                .any(|(_, a)| adapters.contains(&a.adapter))
        };
        let severity = |needed: bool| if needed { Problem } else { Warning };

        let needed = needs(&[Adapter::ClaudeSdk, Adapter::CodexSdk]);
        out.push(match version(&config.runtime.node).await {
            Some(v) if version_at_least(v.trim_start_matches('v'), 22, 18) => {
                check("tools", "node", Ok, v)
            }
            Some(v) => check(
                "tools",
                "node",
                severity(needed),
                format!("{v} is too old for the Claude and Codex worker"),
            )
            .fix("install Node.js 22.18 or newer"),
            None => check(
                "tools",
                "node",
                severity(needed),
                "not found; the Claude and Codex agents need it",
            )
            .fix("install Node.js 22.18 or newer, or set runtime.node"),
        });
        out.push(match find_node_worker(config) {
            Some(path) => check("tools", "node worker", Ok, path.display().to_string()),
            None => check("tools", "node worker", severity(needed), "not found")
                .fix("set runtime.node_worker to the path of workers/node/src/main.ts"),
        });
        out.push(match version(&config.runtime.python).await {
            Some(v) => check("tools", "python", Ok, v),
            None => check(
                "tools",
                "python",
                Warning,
                "not found; only optional Python extensions need it",
            ),
        });
    }

    async fn agents(&self, config: &Config, out: &mut Vec<Check>) {
        use Status::*;
        for (id, provider) in &config.providers {
            let item = |status, detail: String| check("providers", id, status, detail);
            out.push(match &provider.api_key_env {
                Some(name) if std::env::var_os(name).is_none_or(|v| v.is_empty()) => {
                    item(Problem, format!("{}; {name} is not set", provider.base_url))
                        .fix(format!("set the environment variable {name}"))
                }
                Some(name) => item(Ok, format!("{}; {name} is set", provider.base_url)),
                None => item(Ok, format!("{}; no key configured", provider.base_url)),
            });
        }
        let probes = self
            .registry(config)
            .probe(config.agents.keys().cloned())
            .await;
        let mut usable = 0;
        for (id, agent) in &config.agents {
            let Some(probe) = probes.get(id) else {
                continue;
            };
            let version = probe
                .version
                .as_ref()
                .map(|v| format!("{v}; "))
                .unwrap_or_default();
            let detail = format!("{version}{}", probe.detail);
            let hint = format!("set enabled = true under [agents.{id}] to use it");
            out.push(match (agent.enabled, probe.available) {
                (true, true) => {
                    usable += 1;
                    let status = if probe.auth == Auth::Missing {
                        Warning
                    } else {
                        Ok
                    };
                    check("agents", id, status, detail)
                }
                (true, false) => check("agents", id, Problem, detail),
                (false, true) => check(
                    "agents",
                    id,
                    Warning,
                    format!("disabled, but usable: {detail}"),
                )
                .fix(hint),
                (false, false) => check(
                    "agents",
                    id,
                    Warning,
                    format!("disabled and not usable: {detail}"),
                ),
            });
        }
        if usable == 0 {
            out.push(
                check(
                    "agents",
                    "summary",
                    Problem,
                    "no agent is enabled and usable",
                )
                .fix("run `router init`"),
            );
        }
    }
}

async fn version(program: &str) -> Option<String> {
    resolve(program)?;
    let done = ProcessSpec::new(program, std::env::temp_dir())
        .args(["--version"])
        .run(None, Duration::from_secs(10), &CancellationToken::new())
        .await
        .ok()?;
    let text = if done.stdout.trim().is_empty() {
        done.stderr
    } else {
        done.stdout
    };
    done.exit_code.filter(|c| *c == 0)?;
    text.lines().next().map(|l| l.trim().to_string())
}

fn version_at_least(version: &str, major: u32, minor: u32) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (major, minor)
}

#[cfg(test)]
mod tests {
    use super::version_at_least;

    #[test]
    fn compares_versions_numerically() {
        assert!(version_at_least("2.53.0.windows.1", 2, 38) && version_at_least("24.1.0", 22, 18));
        assert!(!version_at_least("2.9.5", 2, 38) && !version_at_least("garbage", 1, 0));
    }
}
