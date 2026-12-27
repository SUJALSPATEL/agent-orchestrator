//! `router`: the command line client of the orchestrator.
//!
//! This crate parses arguments and presents results. Everything it does goes
//! through the same engine operations as the HTTP API.

mod commands;
mod follow;
mod render;
mod setup;

use clap::{Args, Parser, Subcommand};
use router_core::{Level, Role};
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(
    name = "router",
    version,
    about = "Coordinate coding agents on your own machine",
    arg_required_else_help = true
)]
struct Cli {
    /// Repository to work on (default: the current directory)
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    repo: Option<PathBuf>,
    /// Print machine-readable JSON instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Give a task to the agents
    Run(RunArgs),
    /// List previous and current runs
    Runs {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Show one run in detail
    Inspect { run: String },
    /// Show the events of a run
    Logs {
        run: String,
        /// Keep printing until the run pauses or ends
        #[arg(short, long)]
        follow: bool,
    },
    /// Show the changes made by a run
    Diff { run: String },
    /// Continue a stopped, interrupted or manually completed run
    Resume {
        run: String,
        /// New limit in US dollars for the whole run, including what it has cost already
        #[arg(long)]
        max_cost: Option<f64>,
    },
    /// Stop a run; its workspace is kept
    Cancel { run: String },
    /// Approve a plan, or integrate a finished change
    Approve {
        run: String,
        /// Approve although checks or review leave open whether the change is right
        #[arg(long)]
        accept_concerns: bool,
        /// Push the change as a branch and open a pull request instead of
        /// merging it here; needs GitHub's `gh` program
        #[arg(long)]
        pr: bool,
    },
    /// End a run without integrating it
    Reject {
        run: String,
        #[arg(short = 'm', long)]
        comment: Option<String>,
    },
    /// Send a plan or change back with instructions
    Revise {
        run: String,
        #[arg(short = 'm', long)]
        comment: String,
    },
    /// Delete the worktrees and branches of finished runs
    Clean {
        /// Run to clean; without it, every finished run
        run: Option<String>,
        /// Also delete unfinished work (needs a run)
        #[arg(long, requires = "run")]
        force: bool,
    },
    /// Delete finished runs that [history] in the configuration does not keep
    Prune {
        /// Only list the runs that would be deleted
        #[arg(long)]
        dry_run: bool,
        /// Delete finished runs older than this, whatever is configured
        #[arg(long, value_name = "DAYS")]
        older_than: Option<u32>,
    },
    /// List configured agents and whether they can be used
    Agents,
    /// List configured model providers
    Providers,
    /// Summarise cost, reliability and acceptance
    Stats,
    /// Show how much of your subscriptions' limits is used up
    Quota {
        #[command(subcommand)]
        action: Option<QuotaAction>,
    },
    /// Create a configuration
    Init {
        /// Agents to enable without asking, separated by commas
        #[arg(long, value_delimiter = ',')]
        enable: Option<Vec<String>>,
        /// Create this repository's configuration instead of the global one
        #[arg(long, conflicts_with = "enable")]
        project: bool,
    },
    /// Show or manage configuration
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Check the installation and suggest fixes
    Doctor,
    /// Start the local API and dashboard
    Serve {
        /// Port on 127.0.0.1 (default: server.port from the configuration)
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Subcommand)]
enum QuotaAction {
    /// Store the limits that Claude Code gives to its status line, from
    /// standard input, and print a short status line
    Record,
}

#[derive(Args)]
struct RunArgs {
    /// What should be done; `-` reads it from standard input
    #[arg(required_unless_present = "issue")]
    task: Option<String>,
    /// Resolve this GitHub issue; needs GitHub's `gh` program
    #[arg(long, value_name = "NUMBER")]
    issue: Option<u64>,
    #[arg(short, long)]
    profile: Option<String>,
    /// Run one role instead of the whole workflow
    #[arg(long)]
    role: Option<Role>,
    /// Use this agent for every role
    #[arg(long)]
    agent: Option<String>,
    /// Use an agent for one role, such as `reviewer=codex`; repeatable
    #[arg(long = "assign", value_name = "ROLE=AGENT", value_parser = parse_assignment)]
    assignments: Vec<(Role, String)>,
    /// Override the agents' configured model
    #[arg(long)]
    model: Option<String>,
    /// Stop starting agents once known costs reach this many US dollars
    #[arg(long, value_name = "USD")]
    max_cost: Option<f64>,
    /// Your own judgement of the task: low, medium or high
    #[arg(long, value_name = "LEVEL")]
    complexity: Option<Level>,
    #[arg(long, value_name = "LEVEL")]
    risk: Option<Level>,
    /// Have an agent write a plan first, whatever the profile says
    #[arg(long)]
    plan: bool,
    /// Have another agent review the change, whatever the profile says
    #[arg(long)]
    review: bool,
    /// Do not ask for approvals; leave the run waiting instead
    #[arg(long)]
    no_input: bool,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the effective configuration (default)
    Show,
    /// Print where configuration and data are stored
    Path,
    /// Accept this repository's .router/config.toml as it is now
    Trust,
}

fn parse_assignment(text: &str) -> Result<(Role, String), String> {
    let (role, agent) = text.split_once('=').ok_or("expected ROLE=AGENT")?;
    Ok((role.parse()?, agent.trim().to_string()))
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ROUTER_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .without_time()
        .with_target(false)
        .init();
    match start(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {}", render::clean(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// Runs the command on a worker thread: the main thread's stack is only 1 MB
/// on Windows, too small for the engine's nested futures in debug builds.
fn start(cli: Cli) -> Result<ExitCode, commands::Failure> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(8 << 20)
        .enable_all()
        .build()?;
    runtime.block_on(async { tokio::spawn(commands::execute(cli)).await? })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn arguments_are_consistent() {
        Cli::command().debug_assert();
        assert_eq!(
            parse_assignment("reviewer=codex"),
            Ok((Role::Reviewer, "codex".into()))
        );
        assert!(parse_assignment("wizard=codex").is_err() && parse_assignment("codex").is_err());
    }
}
