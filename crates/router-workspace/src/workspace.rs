//! Directories that agents and checks work in.
//!
//! What an agent can write to proves nothing. Each directory therefore gets a
//! throwaway `.git` of its own, so that git commands work there, and this
//! program never reads it again: it uses the user's repository, which is
//! elsewhere, together with an index kept in a directory agents are not told
//! about. Replacing `.git`, its configuration, hooks or index has no effect on
//! what is compared, checked or integrated.

use crate::{
    git::{GitError, Repo},
    process::ProcessError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, GitError>;

/// Settings that decide how files look when checked out.
const CHECKOUT_SETTINGS: &str =
    r"^(core\.(autocrlf|eol|safecrlf|symlinks|ignorecase|filemode|precomposeunicode)|filter\..*)$";
/// Folders that are expensive to fill and hold nothing that defines a check.
const CACHES: &[&str] = &["node_modules", "target", ".venv", "venv", ".gradle"];

/// The content of a workspace at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub tree: String,
    /// New files that git would not record as such, or that are not really in
    /// the workspace. They are not part of `tree`.
    pub left_out: Vec<String>,
}

/// State before an agent that is supposed to only read.
#[derive(Debug, Clone)]
pub struct Before {
    tree: String,
    hash: u64,
    untracked: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct Workspace {
    files: Repo,
    repo: Repo,
    /// Kept outside of the directory that agents work in.
    state: PathBuf,
    name: String,
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> GitError {
    let program = path.display().to_string();
    move |source| ProcessError::Io { program, source }.into()
}

fn write(path: &Path, content: impl AsRef<[u8]>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io(parent))?;
    }
    std::fs::write(path, content).map_err(io(path))
}

const LOGS: &str = ".git/check-logs";

/// Deletes a file, a link or a directory, without following links.
fn delete(path: &Path) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let done = if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        // A junction is a link, but only removable as a directory.
        std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
    };
    done.map_err(io(path))
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn paths(output: &str) -> impl Iterator<Item = &str> {
    output.split('\0').filter(|p| !p.is_empty())
}

impl Workspace {
    /// Refers to a workspace of `repo` at `root`, which may not exist yet.
    /// `state` must not be inside of `root`.
    pub async fn new(repo: &Repo, root: &Path, state: &Path, name: &str) -> Result<Self> {
        let index = state.join(format!("{name}-index"));
        Ok(Self {
            files: Repo::overlay(root, repo.git_dir().await?, index),
            repo: repo.clone(),
            state: state.to_path_buf(),
            name: name.into(),
        })
    }

    pub fn root(&self) -> &Path {
        self.files.root()
    }

    /// Git on the files of this workspace.
    pub fn files(&self) -> &Repo {
        &self.files
    }

    fn own(&self, what: &str) -> PathBuf {
        self.state.join(format!("{}-{what}", self.name))
    }

    /// Whether [`create`](Self::create) finished. Without this, files missing
    /// from an unfinished checkout would look as if an agent had deleted them.
    pub fn is_complete(&self) -> bool {
        self.root().is_dir() && self.own("ready").is_file()
    }

    /// Checks out `base`, replacing anything that is there.
    pub async fn create(&self, branch: &str, base: &str) -> Result<()> {
        let ready = self.own("ready");
        delete(&ready)?;
        delete(self.root())?;
        std::fs::create_dir_all(self.root()).map_err(io(self.root()))?;
        std::fs::create_dir_all(&self.state).map_err(io(&self.state))?;
        delete(&self.own("index"))?;
        delete(&self.own("installed"))?;
        self.files
            .git(&["read-tree", "--reset", "-u", base])
            .await?;
        self.reset_metadata(branch, base).await?;
        write(&ready, base)
    }

    /// Takes over a directory made by an earlier version of this program, which
    /// was a worktree of the user's repository.
    pub async fn adopt(&self, branch: &str, base: &str) -> Result<()> {
        std::fs::create_dir_all(&self.state).map_err(io(&self.state))?;
        self.files.git(&["read-tree", base]).await?;
        self.reset_metadata(branch, base).await?;
        self.repo.unregister(self.root()).await?;
        write(&self.own("ready"), base)
    }

    /// Gives the workspace a fresh `.git`, in which `branch` is at `base` and
    /// all differences to it are uncommitted.
    pub async fn reset_metadata(&self, branch: &str, base: &str) -> Result<()> {
        let dir = self.root().join(".git");
        delete(&dir)?;
        let facts = ["--show-object-format", "--git-path", "objects"];
        let facts = [&["rev-parse"], &facts[..], &["--git-path", "shallow"]].concat();
        let facts = self.repo.line(&facts).await?;
        let mut facts = facts.lines();
        let mut fact = || facts.next().unwrap_or_default();
        let (format, objects, shallow) = (fact(), fact(), fact());
        // Without the user's template, which may bring hooks along.
        self.repo
            .git(&[
                "init",
                "--quiet",
                "--template=",
                &format!("--object-format={format}"),
                &format!("--initial-branch={branch}"),
                &self.root().to_string_lossy(),
            ])
            .await?;
        let objects = self.repo.root().join(objects);
        let objects = objects.to_string_lossy().replace('\\', "/");
        write(
            &dir.join("objects/info/alternates"),
            format!("{}\n", objects.trim_start_matches("//?/")),
        )?;
        if let Ok(text) = std::fs::read(self.repo.root().join(shallow)) {
            write(&dir.join("shallow"), text)?;
        }
        // Versions are often derived from tags.
        let tags = self
            .repo
            .git(&[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/tags",
            ])
            .await?;
        write(
            &dir.join("packed-refs"),
            format!("{tags}{base} refs/heads/{branch}\n"),
        )?;
        let mut config = std::fs::read_to_string(dir.join("config")).map_err(io(&dir))?;
        let settings = self
            .repo
            .try_git(&["config", "--local", "-z", "--get-regexp", CHECKOUT_SETTINGS])
            .await?;
        for (key, value) in paths(&settings.stdout).filter_map(|s| s.split_once('\n')) {
            config.push_str(&config_entry(key, value));
        }
        if cfg!(windows) {
            config.push_str(&config_entry("core.longpaths", "true"));
        }
        write(&dir.join("config"), &config)?;
        write(&self.own("config"), &config)?;
        let own = Repo::overlay(self.root(), dir.clone(), dir.join("index"));
        own.git(&["read-tree", base]).await?;
        Ok(())
    }

    /// Whether something other than ordinary use happened to `.git`. This has
    /// no effect here, but would on whoever runs git there next.
    pub fn metadata_was_changed(&self) -> bool {
        let dir = self.root().join(".git");
        let Ok(expected) = std::fs::read(self.own("config")) else {
            return false; // Made by an earlier version.
        };
        let is_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
        let same = std::fs::read(dir.join("config")).is_ok_and(|now| now == expected);
        let hooks = std::fs::read_dir(dir.join("hooks")).is_ok_and(|mut d| d.next().is_some());
        let extra = ["info/attributes", "commondir", "config.worktree"];
        !is_dir || !same || hooks || extra.iter().any(|f| dir.join(f).exists())
    }

    /// Keeps the complete output of a check where agents can read it, and
    /// returns its path in the workspace. Inside of `.git` it is no part of the
    /// change, and it is never read as evidence.
    pub fn keep_log(&self, name: &str, text: &str) -> Result<String> {
        let path = format!("{LOGS}/{name}");
        write(&self.root().join(&path), text)?;
        Ok(path)
    }

    /// A log that was kept, unless an agent put something else in its place.
    pub fn read_log(&self, name: &str) -> Option<(String, String)> {
        let path = format!("{LOGS}/{name}");
        let full = self.root().join(&path);
        let folder = full.parent()?;
        if is_link(folder) || !std::fs::symlink_metadata(&full).ok()?.is_file() {
            return None;
        }
        Some((path, std::fs::read_to_string(full).ok()?))
    }

    pub fn forget_logs(&self) -> Result<()> {
        delete(&self.root().join(LOGS))
    }

    /// Records everything in the workspace, except for ignored files.
    pub async fn snapshot(&self) -> Result<Snapshot> {
        let left_out = self.not_really_here().await?;
        let mut args: Vec<String> = ["add", "--all", "--", "."].map(String::from).to_vec();
        args.extend(
            left_out
                .iter()
                .map(|p| format!(":(exclude,literal){}", p.trim_end_matches('/'))),
        );
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        self.files.git(&args).await?;
        Ok(Snapshot {
            tree: self.staged_tree().await?,
            left_out,
        })
    }

    /// Repositories inside of the workspace, whose files git would leave out,
    /// and links to directories, which git follows on Windows to files that
    /// are somewhere else.
    async fn not_really_here(&self) -> Result<Vec<String>> {
        let new = self
            .files
            .git(&["ls-files", "--others", "--exclude-standard", "-z"])
            .await?;
        let mut found: BTreeSet<String> = paths(&new)
            .filter(|p| p.ends_with('/'))
            .map(String::from)
            .collect();
        if cfg!(windows) {
            let known = self.files.git(&["ls-files", "-z"]).await?;
            let mut folders = BTreeSet::new();
            for path in paths(&new).chain(paths(&known)) {
                let mut rest = path;
                while let Some((folder, _)) = rest.rsplit_once('/') {
                    if !folders.insert(folder) {
                        break;
                    }
                    rest = folder;
                }
            }
            found.extend(
                folders
                    .into_iter()
                    .filter(|f| is_link(&self.root().join(f)))
                    .map(|f| format!("{f}/")),
            );
        }
        // What is inside of another one is covered by that.
        let mut out: Vec<String> = Vec::new();
        for path in found {
            if !out.iter().any(|p| path.starts_with(p)) {
                out.push(path);
            }
        }
        Ok(out)
    }

    /// The tree of the last snapshot, without taking a new one.
    pub async fn staged_tree(&self) -> Result<String> {
        self.files.line(&["write-tree"]).await
    }

    /// Files that differ from the last snapshot, new ones included.
    pub async fn touched(&self) -> Result<Vec<String>> {
        let out = self
            .files
            .git(&[
                "ls-files",
                "--modified",
                "--deleted",
                "--others",
                "--exclude-standard",
                "-z",
            ])
            .await?;
        Ok(paths(&out).map(String::from).collect())
    }

    pub async fn before(&self) -> Result<Before> {
        let untracked = self
            .files
            .git(&["ls-files", "--others", "--exclude-standard", "-z"])
            .await?;
        let mut hasher = DefaultHasher::new();
        self.files
            .git(&["diff", "--no-ext-diff", "--no-textconv", "--binary"])
            .await?
            .hash(&mut hasher);
        for path in paths(&untracked) {
            path.hash(&mut hasher);
            if let Ok(meta) = std::fs::symlink_metadata(self.root().join(path)) {
                (meta.len(), meta.modified().ok()).hash(&mut hasher);
            }
        }
        Ok(Before {
            tree: self.staged_tree().await?,
            hash: hasher.finish(),
            untracked: paths(&untracked).map(String::from).collect(),
        })
    }

    /// Undoes what was written since `before`. Returns whether there was
    /// anything to undo.
    pub async fn undo(&self, before: &Before) -> Result<bool> {
        let now = self.before().await?;
        if now.hash == before.hash {
            return Ok(false);
        }
        self.files
            .git(&["read-tree", "--reset", "-u", &before.tree])
            .await?;
        for path in now.untracked.difference(&before.untracked) {
            delete(&self.root().join(path))?;
        }
        Ok(true)
    }

    /// Makes the files equal to `tree`. Files that git ignores stay.
    pub async fn replace(&self, tree: &str) -> Result<()> {
        self.files
            .git(&["read-tree", "--reset", "-u", tree])
            .await?;
        Ok(())
    }

    /// Makes the files of a checking workspace equal to `tree`, and removes
    /// what is left from earlier checks: everything that was not there when
    /// [`remember_installed`](Self::remember_installed) was called, even if
    /// the content being checked says to ignore it.
    pub async fn show(&self, tree: &str) -> Result<()> {
        self.replace(tree).await?;
        let installed = std::fs::read_to_string(self.own("installed")).ok();
        let mut args = vec!["ls-files", "--others", "-z", "--directory"];
        if installed.is_none() {
            args.push("--exclude-standard");
        }
        let left = self.files.git(&args).await?;
        let kept: BTreeSet<&str> = installed
            .as_deref()
            .map(paths)
            .into_iter()
            .flatten()
            .collect();
        for path in paths(&left).filter(|p| *p != ".git/") {
            let cache = path.split('/').any(|part| CACHES.contains(&part));
            let was_there = kept.contains(path)
                || kept
                    .iter()
                    .any(|k| k.starts_with(path) || (k.ends_with('/') && path.starts_with(k)));
            if !cache && !was_there {
                delete(&self.root().join(path.trim_end_matches('/')))?;
            }
        }
        Ok(())
    }

    /// Notes which ignored files exist after installation and a run of the
    /// checks on the original content.
    pub async fn remember_installed(&self) -> Result<()> {
        let list = self
            .files
            .git(&[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ])
            .await?;
        write(&self.own("installed"), list)
    }

    /// Deletes the directory. The state is left for [`forget`].
    pub fn remove(&self) -> Result<()> {
        delete(&self.own("ready"))?;
        delete(self.root())
    }
}

/// Deletes a directory made by this program.
pub fn forget(path: &Path) -> Result<()> {
    delete(path)
}

/// Links in `added` that point out of the repository.
pub fn escapes(path: &str, target: &str) -> bool {
    let target = target.trim().replace('\\', "/");
    if target.starts_with('/') || target.as_bytes().get(1) == Some(&b':') {
        return true;
    }
    let mut depth = path.matches('/').count() as i64;
    for part in target.split('/') {
        match part {
            ".." => depth -= 1,
            "" | "." => {}
            _ => depth += 1,
        }
        if depth < 0 {
            return true;
        }
    }
    false
}

/// One setting in the syntax of git's configuration files.
fn config_entry(key: &str, value: &str) -> String {
    let (section, name) = key.rsplit_once('.').unwrap_or(("core", key));
    let quote = |text: &str| {
        text.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
    };
    let header = match section.split_once('.') {
        Some((section, sub)) => format!("{section} \"{}\"", quote(sub)),
        None => section.to_string(),
    };
    format!("[{header}]\n\t{name} = \"{}\"\n", quote(value))
}

/// The paths of all links in a set of entries.
pub fn links(entries: &BTreeMap<String, crate::git::Entry>) -> impl Iterator<Item = &String> {
    entries
        .iter()
        .filter(|(_, e)| e.mode == "120000")
        .map(|(path, _)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_may_point_elsewhere_in_the_repository_only() {
        for (path, target) in [
            ("a/link", "../b"),
            ("link", "a/b"),
            ("a/b/link", "../../c/./d"),
        ] {
            assert!(!escapes(path, target), "{path} -> {target}");
        }
        for (path, target) in [
            ("link", ".."),
            ("a/link", "../../x"),
            ("link", "/etc/passwd"),
            ("link", r"C:\Users"),
            ("a/link", "b/../../../x"),
        ] {
            assert!(escapes(path, target), "{path} -> {target}");
        }
    }

    #[test]
    fn settings_are_written_in_git_syntax() {
        assert_eq!(
            config_entry("filter.my.tool.clean", r#"C:\x\t.exe "%f""#),
            "[filter \"my.tool\"]\n\tclean = \"C:\\\\x\\\\t.exe \\\"%f\\\"\"\n"
        );
        assert_eq!(config_entry("core.eol", "lf"), "[core]\n\teol = \"lf\"\n");
    }
}
