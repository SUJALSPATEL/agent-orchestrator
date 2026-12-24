//! Decides which actions an agent may take. Adapters ask; this answers.
//!
//! This is a guard against accidents and prompt injection, not a sandbox: a
//! permitted build tool can itself run arbitrary code from the workspace.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellMode {
    /// Agents may not run commands at all.
    Deny,
    /// Only commands matching `allow_commands`.
    #[default]
    Allowlist,
    /// Anything that is not explicitly denied.
    Allow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionPolicy {
    pub shell: ShellMode,
    /// Command prefixes, matched word by word: `cargo test` permits
    /// `cargo test --all` but not `cargo publish`.
    pub allow_commands: Vec<String>,
    /// Added to the built-in denials, which cannot be removed.
    pub deny_commands: Vec<String>,
    pub network: bool,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        let allow = [
            "cargo build",
            "cargo check",
            "cargo test",
            "cargo clippy",
            "cargo fmt",
            "cargo metadata",
            "npm test",
            "npm run test",
            "npm run build",
            "npm run lint",
            "npm run typecheck",
            "pnpm test",
            "pnpm run test",
            "pnpm run build",
            "pnpm run lint",
            "npx tsc",
            "npx vitest",
            "npx eslint",
            "tsc",
            "pytest",
            "python -m pytest",
            "uv run pytest",
            "ruff",
            "mypy",
            "go build",
            "go test",
            "go vet",
            "git status",
            "git diff",
            "git log",
            "git show",
            "git ls-files",
            "git grep",
            "git blame",
            "ls",
            "dir",
            "pwd",
            "cat",
            "head",
            "tail",
            "wc",
            "grep",
            "rg",
            "echo",
            "type",
        ];
        Self {
            shell: ShellMode::default(),
            allow_commands: allow.map(String::from).to_vec(),
            deny_commands: Vec::new(),
            network: false,
        }
    }
}

/// Never permitted, whatever the configuration says.
const ALWAYS_DENIED: &[&str] = &[
    "git push",
    "git reset --hard",
    "git clean",
    "git stash",
    "git worktree",
    "git config",
    "git remote",
    "git checkout --",
    "git restore",
    "git update-ref",
    "git rebase",
    "git filter-branch",
    "git branch -D",
    "sudo",
    "su",
    "doas",
    "runas",
    "shutdown",
    "reboot",
    "mkfs",
    "diskpart",
    "format",
    "dd",
    "npm publish",
    "cargo publish",
    "pnpm publish",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow(String),
    Deny(String),
}

impl Decision {
    pub fn allowed(&self) -> bool {
        matches!(self, Self::Allow(_))
    }
    pub fn reason(&self) -> &str {
        match self {
            Self::Allow(r) | Self::Deny(r) => r,
        }
    }
}

/// An action an agent wants to take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Read {
        path: PathBuf,
    },
    Write {
        path: PathBuf,
    },
    Shell {
        command: String,
    },
    Network {
        target: String,
    },
    /// A tool the adapter could not map to one of the above.
    Other {
        name: String,
    },
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read { path } => write!(f, "read {}", path.display()),
            Self::Write { path } => write!(f, "write {}", path.display()),
            Self::Shell { command } => write!(f, "run `{command}`"),
            Self::Network { target } => write!(f, "network {target}"),
            Self::Other { name } => write!(f, "use {name}"),
        }
    }
}

impl PermissionPolicy {
    pub fn decide(&self, action: &Action, workspace: &Path, may_write: bool) -> Decision {
        match action {
            Action::Read { path } => match resolve_inside(workspace, path) {
                Ok(_) => Decision::Allow("inside the workspace".into()),
                Err(e) => Decision::Deny(e),
            },
            Action::Write { .. } if !may_write => {
                Decision::Deny("this role has read-only access".into())
            }
            Action::Write { path } => match resolve_inside(workspace, path) {
                Ok(relative) if touches_git(&relative) => {
                    Decision::Deny("git metadata may not be modified".into())
                }
                Ok(_) => Decision::Allow("inside the workspace".into()),
                Err(e) => Decision::Deny(e),
            },
            Action::Shell { command } => self.decide_shell(command, may_write),
            Action::Network { .. } if self.network => Decision::Allow("network is enabled".into()),
            Action::Network { .. } => {
                Decision::Deny("network access is disabled (permissions.network)".into())
            }
            Action::Other { name } => Decision::Deny(format!("unrecognised action '{name}'")),
        }
    }

    fn decide_shell(&self, command: &str, may_write: bool) -> Decision {
        if self.shell == ShellMode::Deny {
            return Decision::Deny("shell access is disabled (permissions.shell)".into());
        }
        // Merging stderr into stdout is harmless and very common.
        let command = &command.replace("2>&1", " ");
        // Substitution hides the real command from the checks below. Ignoring
        // quoting only ever makes this stricter.
        if ["$(", "`", "<(", ">("].iter().any(|s| command.contains(s)) {
            return Decision::Deny("command substitution cannot be checked".into());
        }
        let segments: Vec<Vec<&str>> = command
            .split(['\n', '\r', ';', '|', '&'])
            .map(|s| s.split_whitespace().collect::<Vec<_>>())
            .filter(|words| !words.is_empty())
            .collect();
        if segments.is_empty() {
            return Decision::Deny("empty command".into());
        }
        let denied = ALWAYS_DENIED
            .iter()
            .copied()
            .chain(self.deny_commands.iter().map(String::as_str));
        for rule in denied {
            if segments.iter().any(|words| starts_with_rule(words, rule)) {
                return Decision::Deny(format!("'{rule}' is never allowed"));
            }
        }
        if !may_write && command.contains('>') {
            return Decision::Deny("this role may not redirect output to files".into());
        }
        if self.shell == ShellMode::Allow && may_write {
            return Decision::Allow("permitted by permissions.shell = \"allow\"".into());
        }
        if command.contains('>') {
            return Decision::Deny("redirection is not on the allowlist".into());
        }
        for words in &segments {
            if !self
                .allow_commands
                .iter()
                .any(|rule| starts_with_rule(words, rule))
            {
                return Decision::Deny(format!(
                    "'{}' is not in permissions.allow_commands",
                    words.iter().take(3).copied().collect::<Vec<_>>().join(" ")
                ));
            }
        }
        Decision::Allow("on the command allowlist".into())
    }
}

fn starts_with_rule(words: &[&str], rule: &str) -> bool {
    let mut words = words.iter().copied();
    rule.split_whitespace().enumerate().all(|(i, expected)| {
        words.next().is_some_and(|word| {
            let word = word.trim_matches(['"', '\'']);
            if i > 0 {
                return word == expected;
            }
            // `C:\tools\git.exe` and `/usr/bin/git` are both `git`.
            let name = word
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(word)
                .to_ascii_lowercase();
            let name = [".exe", ".cmd", ".bat"]
                .iter()
                .find_map(|e| name.strip_suffix(e))
                .unwrap_or(&name);
            name == expected
        })
    })
}

fn touches_git(relative: &Path) -> bool {
    relative.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(".git"))
    })
}

/// Resolves `path` against `workspace` lexically and returns it relative to the
/// workspace, or an error if it escapes. Callers that open the file must also
/// check for symlinks, which needs filesystem access.
pub fn resolve_inside(workspace: &Path, path: &Path) -> Result<PathBuf, String> {
    let outside = || format!("'{}' is outside the workspace", path.display());
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    let mut normal = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                if !normal.pop() {
                    return Err(outside());
                }
            }
            Component::CurDir => {}
            other => normal.push(other),
        }
    }
    strip_prefix_loose(&normal, workspace).ok_or_else(outside)
}

/// `Path::strip_prefix`, ignoring case and the `\\?\` prefix on Windows.
fn strip_prefix_loose(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix(base) {
        return Some(relative.to_path_buf());
    }
    if !cfg!(windows) {
        return None;
    }
    let clean = |p: &Path| {
        let text = p.to_string_lossy().replace('/', "\\");
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_string())
    };
    let (path, base) = (clean(path), clean(base));
    let mut parts = path.components();
    for expected in base.components() {
        let actual = parts.next()?;
        if actual.as_os_str().to_string_lossy().to_lowercase()
            != expected.as_os_str().to_string_lossy().to_lowercase()
        {
            return None;
        }
    }
    Some(parts.as_path().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) {
            r"C:\work tree\ü"
        } else {
            "/work tree/ü"
        })
    }
    fn shell(policy: &PermissionPolicy, command: &str, may_write: bool) -> bool {
        policy
            .decide(
                &Action::Shell {
                    command: command.into(),
                },
                &root(),
                may_write,
            )
            .allowed()
    }

    #[test]
    fn writes_are_confined_to_the_workspace_and_away_from_git() {
        let p = PermissionPolicy::default();
        let write = |path: PathBuf| p.decide(&Action::Write { path }, &root(), true).allowed();
        assert!(write("src/main.rs".into()) && write(root().join("a/../b.txt")));
        assert!(!write("../escape".into()) && !write(root().join("../../x")));
        assert!(!write(".git/hooks/pre-commit".into()) && !write("a/../.git".into()));
        assert!(
            !p.decide(&Action::Write { path: "a".into() }, &root(), false)
                .allowed()
        );
    }

    #[test]
    fn sibling_directory_with_same_prefix_is_outside() {
        let sibling = PathBuf::from(format!("{}-other/file", root().display()));
        assert!(resolve_inside(&root(), &sibling).is_err());
    }

    #[test]
    fn every_part_of_a_compound_command_must_be_allowed() {
        let p = PermissionPolicy::default();
        assert!(shell(&p, "cargo test --all", true));
        assert!(shell(&p, "cargo fmt && cargo test 2>&1 | tail -5", true));
        for bad in [
            "cargo publish",
            "cargo test && curl http://x",
            "cargo test; rm -rf /",
            "echo $(whoami)",
            "echo `id`",
            "cat a > b",
            "cargo test & del x",
            "cargotest",
            "",
        ] {
            assert!(!shell(&p, bad, true), "{bad}");
        }
    }

    #[test]
    fn built_in_denials_survive_permissive_configuration() {
        let p = PermissionPolicy {
            shell: ShellMode::Allow,
            ..Default::default()
        };
        assert!(shell(&p, "make all", true));
        for bad in [
            "git push origin main",
            r"C:\Git\git.exe push",
            "ls && git reset --hard",
            "sudo ls",
        ] {
            assert!(!shell(&p, bad, true), "{bad}");
        }
        assert!(
            !shell(&p, "make all", false),
            "read-only roles stay on the allowlist"
        );
    }
}
