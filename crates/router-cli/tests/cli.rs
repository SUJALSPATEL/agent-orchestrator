//! The compiled program, started as a user would start it.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct World {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

fn run(command: &mut Command) -> (Output, String) {
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&[output.stdout.clone(), output.stderr.clone()].concat())
        .into_owned();
    (output, text)
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("my répo");
        std::fs::create_dir(&repo).unwrap();
        let world = Self { dir, repo };
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "T"],
            &["config", "user.email", "t@example.com"],
            &["commit", "-q", "--allow-empty", "-m", "init"],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&world.repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        world
    }

    fn router(&self, args: &[&str]) -> (Option<i32>, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_router"));
        command
            .args(args)
            .current_dir(&self.repo)
            .env("ROUTER_CONFIG_DIR", self.dir.path().join("config"))
            .env("ROUTER_DATA_DIR", self.dir.path().join("data"));
        let (output, text) = run(&mut command);
        (output.status.code(), text)
    }
}

#[test]
fn a_task_goes_from_brief_to_integration() {
    let world = World::new();
    let (code, text) = world.router(&["run", "Add a file"]);
    assert!(code == Some(1) && text.contains("router init"), "{text}");

    let (code, text) = world.router(&["init", "--enable", "freebuff"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(
        world.router(&["init", "--enable", "freebuff"]).0,
        Some(1),
        "never overwrites"
    );
    std::fs::create_dir(world.repo.join(".router")).unwrap();
    std::fs::write(
        world.repo.join(".router/config.toml"),
        "[verify]\ncommands = [[\"git\", \"--version\"]]\n",
    )
    .unwrap();
    let untrusted = world.router(&["runs"]).1 + &world.router(&["doctor"]).1;
    assert!(untrusted.contains("until you trust it"), "{untrusted}");
    assert_eq!(world.router(&["config", "trust"]).0, Some(0));

    let (code, text) = world.router(&["run", "Add a file", "--role", "implementer"]);
    assert!(code == Some(0) && text.contains("router resume"), "{text}");
    let id = text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    let place = text
        .lines()
        .find_map(|l| l.strip_prefix("Work in:"))
        .unwrap()
        .trim()
        .to_string();
    std::fs::write(Path::new(&place).join("new.txt"), "hello\n").unwrap();

    let (code, text) = world.router(&["resume", &id]);
    assert!(
        code == Some(0) && text.contains("Checks passed") && text.contains("Waiting for you"),
        "{text}"
    );
    assert!(world.router(&["diff", &id]).1.contains("+hello"));
    assert!(!world.repo.join("new.txt").exists());
    let (code, text) = world.router(&["approve", &id]);
    assert!(code == Some(0) && text.contains("Integrated"), "{text}");
    assert!(world.repo.join("new.txt").exists());

    assert!(world.router(&["runs"]).1.contains("completed"));
    let (_, json) = world.router(&["--json", "inspect", &id]);
    assert!(
        json.trim_start().starts_with('{') && json.contains("\"verified\": true"),
        "{json}"
    );
    // It finished just now, so it is not older than one day.
    let kept = world.router(&["prune", "--older-than", "1"]).1;
    assert!(kept.contains("Deleted 0 run(s)"), "{kept}");
    assert!(world.router(&["clean"]).1.contains("Removed 1"));
    assert!(!Path::new(&place).exists());
    let gone = world.router(&["prune", "--older-than", "0"]).1;
    assert!(gone.contains("Deleted 1 run(s)"), "{gone}");
    assert!(world.router(&["runs"]).1.contains("No runs yet"));
}

#[test]
fn mistakes_are_explained() {
    let world = World::new();
    assert!(
        world
            .router(&["inspect", "zzz"])
            .1
            .contains("no run matches")
    );
    assert!(
        world
            .router(&["init", "--enable", "gpt"])
            .1
            .contains("available: antigravity, claude")
    );
    assert!(
        world
            .router(&["init", "--project"])
            .1
            .contains("Created and trusted")
    );
    let (code, text) = world.router(&["doctor"]);
    assert!(
        code == Some(1) && text.contains("router init") && text.contains("git"),
        "{text}"
    );

    // A mistake in the configuration does not keep one from looking for it.
    let (_, places) = world.router(&["config", "path"]);
    let file = places.lines().next().unwrap();
    let file = file.trim_start_matches("Configuration: ").trim();
    std::fs::create_dir_all(std::path::Path::new(file).parent().unwrap()).unwrap();
    std::fs::write(file, "[limits]\nmax_cots = 3\n").unwrap();
    assert!(world.router(&["runs"]).1.contains("line 2, `max_cots`"));
    let (code, text) = world.router(&["doctor"]);
    assert!(
        code == Some(1) && text.contains("line 2, `max_cots`") && text.contains("database"),
        "{text}"
    );
}
