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
            Action::Read { path } | Action::Write { path } if is_secret_file(path) => {
                Decision::Deny(format!("'{}' may contain secrets", path.display()))
            }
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
            Action::Shell { command } => self.decide_shell(command, workspace, may_write),
            Action::Network { .. } if self.network => Decision::Allow("network is enabled".into()),
            Action::Network { .. } => {
                Decision::Deny("network access is disabled (permissions.network)".into())
            }
            Action::Other { name } => Decision::Deny(format!("unrecognised action '{name}'")),
        }
    }

    /// Lets agents run the project's own checks. A bare program name is left
    /// out, because allowing `make` would also allow `make deploy`.
    pub fn allow_checks(&mut self, checks: &[Vec<String>]) {
        let specific = checks.iter().filter(|command| command.len() > 1);
        self.allow_commands.extend(specific.map(|c| c.join(" ")));
    }

    fn decide_shell(&self, command: &str, workspace: &Path, may_write: bool) -> Decision {
        if self.shell == ShellMode::Deny {
            return Decision::Deny("shell access is disabled (permissions.shell)".into());
        }
        let command = &without_harmless_redirections(command);
        // Substitution hides the real command from the checks below. Ignoring
        // quoting only ever makes this stricter.
        let plain = outside_quotes(command);
        if ["$(", "`", "<(", ">("].iter().any(|s| command.contains(s))
            || ["$'", "$\""].iter().any(|s| plain.contains(s))
        {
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
            if segments
                .iter()
                .any(|words| denied_by(&unwrapped(words), rule))
            {
                return Decision::Deny(format!("'{rule}' is never allowed"));
            }
        }
        if !may_write && command.contains('>') {
            return Decision::Deny("this role may not redirect output to files".into());
        }
        if self.shell == ShellMode::Allow && may_write {
            return Decision::Allow("permitted by permissions.shell = \"allow\"".into());
        }
        if command.contains('>') || plain.contains('<') {
            return Decision::Deny("redirection is not on the allowlist".into());
        }
        if expands(&plain) {
            return Decision::Deny("braces and groups cannot be checked".into());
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
            if let Some(problem) = unsafe_argument(words, workspace) {
                return Decision::Deny(problem);
            }
        }
        Decision::Allow("on the command allowlist".into())
    }
}

/// Removes merging stderr into stdout and discarding output, which are common
/// and write no files.
fn without_harmless_redirections(command: &str) -> String {
    let mut out = String::new();
    let mut rest = command;
    while let Some(at) = rest.find('>') {
        let (before, after) = rest.split_at(at);
        let target = after[1..].trim_start_matches(' ');
        let harmless = ["&1", "/dev/null"].iter().find_map(|name| {
            let left = target.strip_prefix(name)?;
            let ends = |c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | ')');
            left.chars().next().is_none_or(ends).then_some(left)
        });
        match harmless {
            Some(left) => {
                // The stream's number belongs to the redirection.
                let number = before.ends_with([' ', '1', '2'])
                    && before.trim_end_matches(['1', '2']).ends_with(' ');
                out.push_str(if number {
                    before.trim_end_matches(['1', '2'])
                } else {
                    before
                });
                out.push(' ');
                rest = left;
            }
            None => {
                out.push_str(before);
                out.push('>');
                rest = &after[1..];
            }
        }
    }
    out + rest
}

/// What a POSIX shell sees outside of quotes. Opening quotes are kept.
fn outside_quotes(command: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' => _ = chars.next(),
            Some(_) => {}
            None => {
                out.push(c);
                if matches!(c, '"' | '\'') {
                    quote = Some(c);
                }
            }
        }
    }
    out
}

/// `{a,b}` and `{1..3}` become several words; parentheses start a subshell.
fn expands(plain: &str) -> bool {
    let mut groups = plain.split('{').skip(1);
    plain.contains(['(', ')'])
        || groups.any(|g| {
            let inside = g.split('}').next().unwrap_or(g);
            inside.contains(',') || inside.contains("..")
        })
}

/// Programs that start the one named after them.
const WRAPPERS: &[&str] = &[
    "env",
    "command",
    "exec",
    "nohup",
    "nice",
    "time",
    "timeout",
    "xargs",
    "sh",
    "bash",
    "zsh",
    "cmd",
    "powershell",
    "pwsh",
    "start",
];

/// The command without what can be put in front of it, and git without the
/// options that can be put before the name of its command.
fn unwrapped<'a>(words: &[&'a str]) -> Vec<&'a str> {
    let mut words: Vec<&str> = words
        .iter()
        .map(|w| w.trim_matches(['(', ')', '{', '}', '"', '\'']))
        .filter(|w| !w.is_empty())
        .collect();
    loop {
        let Some(first) = words.first() else {
            return words;
        };
        let assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let wrapper = WRAPPERS.iter().any(|w| starts_with_rule(&words, w));
        if !assignment && !wrapper {
            break;
        }
        words.remove(0);
        let option = |w: &&str| w.starts_with(['-', '/']) || w.parse::<f64>().is_ok();
        while wrapper && words.first().is_some_and(option) {
            words.remove(0);
        }
    }
    if starts_with_rule(&words, "git") {
        const WITH_VALUE: &[&str] = &["-C", "-c", "--git-dir", "--work-tree", "--namespace"];
        while words.get(1).is_some_and(|w| w.starts_with('-')) {
            let value = WITH_VALUE.contains(&words[1]) && words.len() > 2;
            words.drain(1..if value { 3 } else { 2 });
        }
    }
    words
}

/// Like [`starts_with_rule`], but an option counts wherever it is.
fn denied_by(words: &[&str], rule: &str) -> bool {
    let (options, names): (Vec<_>, Vec<_>) =
        rule.split_whitespace().partition(|w| w.starts_with('-'));
    starts_with_rule(words, &names.join(" "))
        && options.iter().all(|o| words[names.len()..].contains(o))
}

/// Options that make otherwise harmless programs run others or write files.
/// Git accepts abbreviated options, so these are prefixes.
const UNSAFE_OPTIONS: &[(&str, &[&str])] = &[
    ("git", &["--ext", "--ou", "--op", "-O"]),
    ("rg", &["--pre", "--hostname-bin"]),
    (
        "go",
        &[
            "-exec",
            "--exec",
            "-toolexec",
            "--toolexec",
            "-vettool",
            "--vettool",
        ],
    ),
    ("cargo", &["--config"]),
    ("npm", NPM_OPTIONS),
    ("pnpm", NPM_OPTIONS),
    ("mypy", &["--python-executable", "--install-types"]),
];
const NPM_OPTIONS: &[&str] = &[
    "--script-shell",
    "--node-options",
    "--userconfig",
    "--globalconfig",
];

/// Finds an argument with which an allowed command would leave the workspace.
fn unsafe_argument(words: &[&str], workspace: &Path) -> Option<String> {
    for (program, options) in UNSAFE_OPTIONS {
        if starts_with_rule(words, program)
            && let Some(word) = words[1..].iter().find(|word| {
                let word: String = word
                    .chars()
                    .filter(|c| !matches!(c, '"' | '\'' | '\\' | '^'))
                    .collect();
                // `-lOsh` is `-l -Osh`.
                let joined = starts_with_rule(words, "git grep")
                    && word.starts_with('-')
                    && !word.starts_with("--")
                    && word.contains('O');
                joined || options.iter().any(|option| word.starts_with(option))
            })
        {
            return Some(format!("{program} may not be used with '{word}'"));
        }
    }
    // `dir /b` is an option, not a path.
    let switches = starts_with_rule(words, "dir");
    for word in &words[1..] {
        let word: String = word.chars().filter(|c| !matches!(c, '"' | '\'')).collect();
        if has_variable(&word) {
            return Some(format!(
                "'{word}' contains a variable, which cannot be checked"
            ));
        }
        // Paths can also be attached to options: `--file=/x` and `-f/x`.
        let value = word.split_once('=').map(|(_, value)| value);
        let attached = word.strip_prefix('-').and_then(|w| w.get(1..));
        for path in [Some(word.as_str()), value, attached].into_iter().flatten() {
            let as_path = Path::new(path);
            // `HEAD~1` is a commit, but only as long as git looks for one.
            let commit = starts_with_rule(words, "git")
                && !words.contains(&"--no-index")
                && as_path
                    .file_name()
                    .is_some_and(|n| is_short_name(&n.to_string_lossy()));
            if is_secret_file(as_path) && !commit {
                return Some(format!("'{path}' may contain secrets"));
            }
            // A POSIX shell drops the backslashes, Windows takes them as `/`.
            let unescaped = path.replace('\\', "");
            if unescaped != path
                && (is_secret_file(Path::new(&unescaped))
                    || unescaped.starts_with(['~', '/'])
                    || unescaped.split('/').any(|part| part == ".."))
            {
                return Some(format!("'{word}' is outside the workspace"));
            }
            let last = path.rsplit(['/', '\\']).next().unwrap_or(path);
            if last.starts_with('.') && last.contains(['*', '?', '[']) {
                return Some(format!("'{path}' may match files with secrets"));
            }
            let leaves = path.starts_with('~')
                || as_path.has_root()
                || path.split(['/', '\\']).any(|part| part == "..")
                || path.as_bytes().get(1) == Some(&b':');
            let switch = switches && path.starts_with('/') && path.len() <= 3;
            if leaves
                && !switch
                && (path.starts_with('~') || resolve_inside(workspace, as_path).is_err())
            {
                return Some(format!("'{word}' is outside the workspace"));
            }
        }
    }
    None
}

/// `$HOME`, `${HOME}`, `$env:HOME` or `%USERPROFILE%`.
fn has_variable(word: &str) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '{');
    let shell = word
        .match_indices('$')
        .any(|(i, _)| word[i + 1..].starts_with(name));
    let parts: Vec<&str> = word.split('%').collect();
    // `%h%s` is a git format; names of variables are longer.
    let cmd = parts.len() > 2
        && parts[1..parts.len() - 1]
            .iter()
            .any(|p| p.len() > 3 && p.chars().all(name));
    shell || cmd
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

/// The file that Windows opens for a name: `.ENV::$DATA`, `.env.` and `.env `
/// are all `.env`.
fn canonical(name: &str) -> String {
    let name = name.split(':').next().unwrap_or(name);
    name.trim_end_matches(['.', ' ']).to_ascii_lowercase()
}

/// `GIT~1` and `ENV~1.PRO` are other names of files that are not named here.
fn is_short_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    stem.len() <= 8
        && stem.rsplit_once('~').is_some_and(|(start, number)| {
            !start.is_empty() && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
        })
}

/// Files that commonly hold credentials, judged by name alone.
pub fn is_secret_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = canonical(name);
    let example = ["example", "sample", "template"]
        .iter()
        .any(|word| name.ends_with(word));
    let env = name == ".env" || name.starts_with(".env.");
    let known = matches!(
        name.as_str(),
        ".netrc" | "_netrc" | ".pgpass" | ".git-credentials" | "id_rsa" | "id_ed25519" | "id_ecdsa"
    );
    let extension = [".pem", ".pfx", ".p12", ".keystore", ".jks"]
        .iter()
        .any(|end| name.ends_with(end));
    (env && !example) || known || extension || is_short_name(&name)
}

fn touches_git(relative: &Path) -> bool {
    relative.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| canonical(s) == ".git" || is_short_name(s))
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
    fn the_projects_checks_may_be_run() {
        let mut policy = crate::Config::load(&[]).unwrap().permissions;
        let command = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        policy.allow_checks(&[command(&["make"]), command(&["python", "-m", "unittest"])]);
        let run = |command: &str| {
            let action = Action::Shell {
                command: command.into(),
            };
            policy.decide(&action, Path::new("."), false).allowed()
        };
        assert!(run("python -m unittest test_a 2>&1"));
        assert!(!run("make deploy") && !run("python -c x"));
    }

    #[test]
    fn secret_files_are_refused_by_name() {
        for name in [".env", "a/.ENV.production", "server.pem", "keys/id_rsa"] {
            assert!(is_secret_file(Path::new(name)), "{name}");
        }
        for name in [
            ".env::$DATA",
            ".env.",
            ".ENV ",
            "ENV~1",
            "a/ENV~1.PRO",
            "GIT-CR~1",
        ] {
            assert!(is_secret_file(Path::new(name)), "{name}");
        }
        for name in [".env.example", "environment.ts", "keyboard.rs", ".envrc.md"] {
            assert!(!is_secret_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn allowed_commands_cannot_leave_the_workspace() {
        let root = if cfg!(windows) {
            r"C:\work\repo"
        } else {
            "/work/repo"
        };
        let run = |command: &str| {
            let action = Action::Shell {
                command: command.into(),
            };
            matches!(
                crate::Config::load(&[]).unwrap().permissions.decide(
                    &action,
                    Path::new(root),
                    true
                ),
                Decision::Allow(_)
            )
        };
        for command in [
            "cat src/main.rs",
            "cat ./a/../b",
            "git log --format=%h%s -5 main..HEAD",
            "git diff HEAD~1 -- src",
            "rg -n 'end$' src",
            "git ls-files --exclude-standard",
            "npm test 2>&1 | tail -20",
            "cat a b 2>/dev/null; git status 2> /dev/null",
            r"rg 'x\.unwrap\(' src",
            r"cat src\main.rs",
            "git show HEAD@{1}",
            "go test ./... -run TestExec",
        ] {
            assert!(run(command), "{command}");
        }
        for command in [
            "cat ~/.ssh/id_rsa",
            "cat ../other/file",
            "cat '../'other",
            "cat /etc/passwd",
            "cat $HOME/.npmrc",
            "cat ${HOME}/x",
            "type %USERPROFILE%\\.npmrc",
            "grep -f/etc/passwd x",
            "rg --file=/etc/passwd x",
            "rg --pre=sh x",
            "git grep -Osh x",
            "git grep '--open-files-in-pager=sh' x",
            "git diff --output=x",
            "cat a >/dev/nullx",
            "cat a >/dev/null/../x",
            "cat a >>b",
            "cat a >&b",
            "git log --ext-diff",
            "cat .env",
            "cat < ../x",
            "cat {/etc/passwd,a}",
            "(cat a)",
            r"cat .\./.\./x",
            r"cat \/etc/passwd",
            r"cat .e\nv",
            "cat .en*",
            "cat $'/etc/passwd'",
            "git grep -lOsh x",
            r"rg --p\re=sh x",
            "go test -exec sh ./...",
            "go vet --vettool=x",
            "go build -toolexec=x",
            "cargo test --config x.toml",
            "npm test --script-shell=x",
            "cat ENV~1",
            "git diff --no-index ENV~1 a",
            "cat config/.env.local",
        ] {
            assert!(!run(command), "{command}");
        }
        if cfg!(windows) {
            assert!(run("dir /b src") && run(r"cat C:\work\repo\a") && !run(r"cat C:\Users\x"));
        }
    }

    #[test]
    fn writes_are_confined_to_the_workspace_and_away_from_git() {
        let p = PermissionPolicy::default();
        let write = |path: PathBuf| p.decide(&Action::Write { path }, &root(), true).allowed();
        assert!(write("src/main.rs".into()) && write(root().join("a/../b.txt")));
        assert!(!write("../escape".into()) && !write(root().join("../../x")));
        assert!(!write(".git/hooks/pre-commit".into()) && !write("a/../.git".into()));
        for name in [
            ".git::$INDEX_ALLOCATION/config",
            ".git./config",
            ".GIT /config",
            "GIT~1/config",
        ] {
            assert!(!write(name.into()), "{name}");
        }
        assert!(write("src/file~1x.rs".into()) && write(".gitignore".into()));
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
            "git -C . push",
            "git -c a=b --no-pager push",
            "env X=1 git push",
            "(git push)",
            "bash -c 'git push'",
            "git reset HEAD~1 --hard",
        ] {
            assert!(!shell(&p, bad, true), "{bad}");
        }
        assert!(
            !shell(&p, "make all", false),
            "read-only roles stay on the allowlist"
        );
    }
}
