//! `router init`: writes a first configuration.

use crate::{commands::Failure, render};
use router_core::{Config, config::Adapter};
use router_engine::{App, Paths};
use router_workspace::{Repo, verify};
use std::{
    io::{IsTerminal, Write},
    path::Path,
};

const EXAMPLES: &str = r#"
# Any OpenAI-compatible API can power the built-in agent. Keys stay in
# environment variables; only their names belong here.
#
# [providers.agentrouter]
# base_url = "https://your-endpoint.example/v1"
# api_key_env = "AGENTROUTER_API_KEY"
#
# [agents.deepseek]
# adapter = "model"
# provider = "agentrouter"
# model = "the-model-id-your-endpoint-uses"
# enabled = true
# cost_tier = "low"
# strength = 3
#
# [pricing."the-model-id-your-endpoint-uses"]
# input_per_mtok = 0.0
# output_per_mtok = 0.0
#
# [limits]
# max_cost_usd = 5.0
"#;

pub async fn global(app: &App, enable: Option<Vec<String>>) -> Result<(), Failure> {
    let file = &app.paths.config_file;
    if file.exists() {
        return Err(format!(
            "{} already exists; edit it, or use `router serve`",
            file.display()
        )
        .into());
    }
    let defaults = Config::load(&[])?;
    let chosen = match enable {
        Some(names) => {
            if let Some(unknown) = names.iter().find(|n| !defaults.agents.contains_key(*n)) {
                let known: Vec<_> = defaults.agents.keys().map(String::as_str).collect();
                return Err(format!(
                    "unknown agent '{unknown}' (available: {})",
                    known.join(", ")
                )
                .into());
            }
            names
        }
        None => choose(app, &defaults).await?,
    };
    let mut text = String::from(
        "# Agent Router configuration. See docs/configuration.md.\ndefault_profile = \"balanced\"\n",
    );
    for name in &chosen {
        text.push_str(&format!("\n[agents.{name}]\nenabled = true\n"));
    }
    text.push_str(EXAMPLES);
    Config::load(&[(file.display().to_string(), text.clone())])?;
    write_new(file, &text)?;
    println!("Created {}", file.display());
    match chosen.as_slice() {
        [] => println!("No agents are enabled yet. Edit the file to enable one."),
        names => println!(
            "Enabled: {}. Run `router doctor` to check them.",
            names.join(", ")
        ),
    }
    Ok(())
}

async fn choose(app: &App, defaults: &Config) -> Result<Vec<String>, Failure> {
    if !std::io::stdin().is_terminal() {
        return Err(
            "choose agents with --enable, for example `router init --enable claude,codex`".into(),
        );
    }
    println!("Looking for installed agents...");
    let probes = app
        .registry(defaults)
        .probe(defaults.agents.keys().cloned())
        .await;
    println!("Enabling an agent allows tasks and repository contents to be sent to it.\n");
    let mut chosen = Vec::new();
    for (name, probe) in &probes {
        if !probe.available {
            println!("  {name}: not usable ({})", render::clean(&probe.detail));
            continue;
        }
        // Manual handoff sends nothing anywhere by itself.
        let note = if defaults.agents[name].adapter == Adapter::Manual {
            "manual handoff"
        } else {
            &probe.detail
        };
        if ask(&format!(
            "  Enable {name}? ({}) [y/N] ",
            render::clean(note)
        ))?
        .eq_ignore_ascii_case("y")
        {
            chosen.push(name.clone());
        }
    }
    Ok(chosen)
}

pub async fn project(app: &App, directory: &Path) -> Result<(), Failure> {
    let repo = Repo::discover(directory).await?;
    let file = Paths::project_config(repo.root());
    if file.exists() {
        return Err(format!(
            "{} already exists; run `router config trust` to accept it",
            file.display()
        )
        .into());
    }
    let checks = verify::checks(repo.root(), &Config::load(&[])?.verify);
    let list = |commands: &[Vec<String>]| serde_json::to_string(commands);
    let text = format!(
        "# Agent Router settings for this repository. Everyone who clones it must accept\n\
         # them with `router config trust` before they take effect.\n\n\
         [verify]\n# Commands that must succeed before a change is presented for approval.\n\
         commands = {}\n# Run first, for example to install dependencies in the new worktree.\nsetup = {}\n",
        list(&checks.commands)?,
        list(&checks.setup)?
    );
    Config::load(&[(file.display().to_string(), text.clone())])?;
    write_new(&file, &text)?;
    app.trust_project_config(repo.root()).await?;
    println!("Created and trusted {}", file.display());
    if checks.commands.is_empty() {
        println!("No checks were detected; add your test command to verify.commands.");
    }
    Ok(())
}

fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Fails if the file has appeared in the meantime.
    std::fs::File::create_new(path)?.write_all(text.as_bytes())
}

pub fn ask(question: &str) -> std::io::Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}
