//! Isolated worktrees and guarded integration.
//!
//! The user's own working tree is only ever changed by [`Repo::fast_forward`],
//! which moves the branch to a commit that has already been checked, or refuses.

use crate::process::{Finished, ProcessError, ProcessSpec, resolve};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Error)]
pub enum GitError {
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error("git {command} failed: {message}")]
    Failed { command: String, message: String },
    #[error("'{0}' is not inside a git repository")]
    NotARepository(PathBuf),
    #[error("the repository has no commits yet; create an initial commit first")]
    NoCommits,
    /// The user's repository is not in a state where changes can be applied.
    /// Nothing was modified.
    #[error("cannot integrate: {0}")]
    Refused(String),
}

type Result<T> = std::result::Result<T, GitError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Git's status letter: A, M, D, T...
    pub status: char,
    pub path: String,
}

/// A file as git stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub mode: String,
    pub id: String,
}

/// A checkout: either the user's repository or one of our worktrees.
#[derive(Debug, Clone)]
pub struct Repo {
    root: PathBuf,
}

impl Repo {
    /// Finds the repository containing `path`.
    pub async fn discover(path: &Path) -> Result<Self> {
        let here = Self {
            root: path.to_path_buf(),
        };
        let found = here.try_git(&["rev-parse", "--show-toplevel"]).await?;
        if !found.success() {
            return Err(GitError::NotARepository(path.to_path_buf()));
        }
        Ok(Self {
            root: PathBuf::from(found.stdout.trim_end_matches(['\r', '\n'])),
        })
    }

    /// Uses `root` as is, for worktrees this program created.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    async fn try_git(&self, args: &[&str]) -> Result<Finished> {
        self.try_git_with(args, None, None).await
    }

    /// `index` replaces the index file, for building trees without touching
    /// any checkout.
    async fn try_git_with(
        &self,
        args: &[&str],
        input: Option<&str>,
        index: Option<&Path>,
    ) -> Result<Finished> {
        let mut spec = ProcessSpec::new("git", &self.root)
            .args(["-c", "core.quotepath=off", "-c", "core.fsmonitor=false"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("LC_ALL", "C");
        // Lists and diffs are parsed, so losing their beginning is not an option.
        spec.keep_output = 256 * 1024 * 1024;
        if cfg!(windows) {
            spec = spec.args(["-c", "core.longpaths=true"]);
        }
        if let Some(index) = index {
            spec = spec.env("GIT_INDEX_FILE", &index.to_string_lossy());
        }
        Ok(spec
            .args(args.iter().copied())
            .run(input, TIMEOUT, &CancellationToken::new())
            .await?)
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        self.git_with(args, None, None).await
    }

    async fn git_with(
        &self,
        args: &[&str],
        input: Option<&str>,
        index: Option<&Path>,
    ) -> Result<String> {
        let done = self.try_git_with(args, input, index).await?;
        if done.success() {
            return Ok(done.stdout);
        }
        let message = if done.stderr.trim().is_empty() {
            &done.stdout
        } else {
            &done.stderr
        };
        Err(GitError::Failed {
            command: args.first().copied().unwrap_or_default().into(),
            message: message.trim().into(),
        })
    }

    async fn line(&self, args: &[&str]) -> Result<String> {
        Ok(self.git(args).await?.trim().to_string())
    }

    pub async fn head(&self) -> Result<String> {
        self.line(&["rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .map_err(|_| GitError::NoCommits)
    }

    /// The checked-out branch, or `None` when HEAD is detached.
    pub async fn branch(&self) -> Result<Option<String>> {
        let done = self
            .try_git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await?;
        Ok(done.success().then(|| done.stdout.trim().to_string()))
    }

    /// Paths with staged, unstaged or untracked changes.
    pub async fn dirty_files(&self) -> Result<Vec<String>> {
        let out = self
            .git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])
            .await?;
        let mut fields = out.split('\0').filter(|f| !f.is_empty());
        let mut files = Vec::new();
        while let Some(entry) = fields.next() {
            let (status, path) = entry.split_at_checked(3).unwrap_or(("", entry));
            files.push(path.to_string());
            if status.starts_with(['R', 'C']) {
                // Renames are followed by the original path.
                files.extend(fields.next().map(String::from));
            }
        }
        Ok(files)
    }

    /// The user's uncommitted changes to tracked files.
    pub async fn uncommitted_diff(&self) -> Result<String> {
        self.git(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "HEAD",
        ])
        .await
    }

    pub async fn last_commit_diff(&self) -> Result<String> {
        self.git(&[
            "show",
            "--format=",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "HEAD",
        ])
        .await
    }

    pub async fn diff_commits(&self, from: &str, to: &str) -> Result<String> {
        self.git(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            from,
            to,
        ])
        .await
    }

    /// Creates `branch` at `base` and checks it out in a new worktree.
    pub async fn add_worktree(&self, path: &Path, branch: &str, base: &str) -> Result<Repo> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|source| ProcessError::Io {
                    program: parent.display().to_string(),
                    source,
                })?;
        }
        self.git(&[
            "worktree",
            "add",
            "-b",
            branch,
            &path.to_string_lossy(),
            base,
        ])
        .await?;
        Ok(Repo::at(path))
    }

    /// Stages everything in this worktree and returns the resulting tree id,
    /// which identifies the exact content that was tested and reviewed.
    pub async fn snapshot(&self) -> Result<String> {
        self.git(&["add", "--all"]).await?;
        self.line(&["write-tree"]).await
    }

    /// The tree of the last snapshot, without taking a new one.
    pub async fn staged_tree(&self) -> Result<String> {
        self.line(&["write-tree"]).await
    }

    /// Changes whenever a file in the worktree does, for detecting
    /// modifications by agents that are supposed to only read.
    pub async fn fingerprint(&self) -> Result<u64> {
        let mut hasher = DefaultHasher::new();
        self.head().await?.hash(&mut hasher);
        self.git(&["diff", "--no-ext-diff", "--no-textconv", "--binary", "HEAD"])
            .await?
            .hash(&mut hasher);
        let untracked = self
            .git(&["ls-files", "--others", "--exclude-standard", "-z"])
            .await?;
        for path in untracked.split('\0').filter(|p| !p.is_empty()) {
            path.hash(&mut hasher);
            if let Ok(meta) = std::fs::symlink_metadata(self.root.join(path)) {
                (meta.len(), meta.modified().ok()).hash(&mut hasher);
            }
        }
        Ok(hasher.finish())
    }

    /// Changes between `base` and the last [`snapshot`](Self::snapshot).
    pub async fn diff(&self, base: &str) -> Result<String> {
        self.git(&[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            base,
        ])
        .await
    }

    pub async fn changed_files(&self, base: &str) -> Result<Vec<ChangedFile>> {
        let out = self
            .git(&[
                "diff",
                "--cached",
                "--name-status",
                "--no-renames",
                "-z",
                base,
            ])
            .await?;
        let fields: Vec<_> = out.split('\0').filter(|f| !f.is_empty()).collect();
        Ok(fields
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| ChangedFile {
                status: pair[0].chars().next().unwrap_or('?'),
                path: pair[1].to_string(),
            })
            .collect())
    }

    /// Commits exactly `tree`, which must be the current snapshot. Hooks run,
    /// but may not alter what was approved.
    pub async fn commit_tree(&self, tree: &str, message: &str) -> Result<String> {
        if self.line(&["rev-parse", "HEAD^{tree}"]).await? != tree {
            self.git(&["commit", "--quiet", "-m", message]).await?;
        }
        if self.line(&["rev-parse", "HEAD^{tree}"]).await? != tree {
            return Err(GitError::Refused(
                "a commit hook changed the approved content; inspect the worktree".into(),
            ));
        }
        self.head().await
    }

    pub async fn config_value(&self, name: &str) -> Result<Option<String>> {
        let done = self.try_git(&["config", "--get", name]).await?;
        let value = done.stdout.trim();
        Ok(Some(value.to_string()).filter(|v| done.success() && !v.is_empty()))
    }

    /// Publishes one commit as a branch of its own. Never replaces commits
    /// that are there already, and moves no other branch.
    pub async fn publish(&self, remote: &str, commit: &str, branch: &str) -> Result<()> {
        if !branch.starts_with("router/") || remote.starts_with('-') {
            return Err(GitError::Refused(format!(
                "'{branch}' is not a branch of this program"
            )));
        }
        let target = format!("{commit}:refs/heads/{branch}");
        self.git(&["push", "--quiet", "--no-follow-tags", remote, &target])
            .await?;
        Ok(())
    }

    /// Whether every commit of `ancestor` is contained in `commit`.
    pub async fn contains(&self, commit: &str, ancestor: &str) -> Result<bool> {
        let done = self
            .try_git(&["merge-base", "--is-ancestor", ancestor, commit])
            .await?;
        Ok(done.success())
    }

    /// The commit a local branch points to.
    pub async fn branch_head(&self, branch: &str) -> Result<Option<String>> {
        let name = format!("refs/heads/{branch}^{{commit}}");
        let done = self
            .try_git(&["rev-parse", "--quiet", "--verify", &name])
            .await?;
        Ok(done.success().then(|| done.stdout.trim().to_string()))
    }

    pub async fn tree_of(&self, commit: &str) -> Result<String> {
        self.line(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")])
            .await
    }

    /// Files in which merging two commits conflicts.
    pub async fn conflicts(&self, ours: &str, theirs: &str) -> Result<Vec<String>> {
        let merge = self
            .try_git(&[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                ours,
                theirs,
            ])
            .await?;
        match merge.exit_code {
            Some(0) => Ok(vec![]),
            Some(1) => Ok(merge
                .stdout
                .lines()
                .skip(1)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()),
            _ => Err(GitError::Failed {
                command: "merge-tree".into(),
                message: merge.stderr.trim().into(),
            }),
        }
    }

    /// Checks that the checked-out branch is `target` and can be moved to
    /// include `incoming` without touching the user's own changes.
    pub async fn ready_for(&self, target: &str, incoming: &str) -> Result<()> {
        let refuse = |why: String| Err(GitError::Refused(why));
        match self.branch().await? {
            Some(current) if current == target => {}
            Some(current) => {
                return refuse(format!(
                    "'{current}' is checked out, but this run was started from '{target}'"
                ));
            }
            None => return refuse(format!("HEAD is detached; check out '{target}' first")),
        }
        for operation in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "REBASE_HEAD",
        ] {
            if self
                .try_git(&["rev-parse", "--quiet", "--verify", operation])
                .await?
                .success()
            {
                return refuse("another git operation is in progress".into());
            }
        }
        if !self
            .try_git(&["diff", "--cached", "--quiet"])
            .await?
            .success()
        {
            return refuse("there are staged changes; commit or unstage them first".into());
        }
        let range = format!("HEAD...{incoming}");
        let files = self
            .git(&["diff", "--name-only", "--no-renames", "-z", &range])
            .await?;
        let dirty = self.dirty_files().await?;
        let overlap: Vec<_> = files
            .split('\0')
            .filter(|f| !f.is_empty() && dirty.iter().any(|d| d == f))
            .collect();
        if overlap.is_empty() {
            Ok(())
        } else {
            refuse(format!(
                "you have uncommitted changes to {}",
                overlap.join(", ")
            ))
        }
    }

    /// Moves the checked-out branch `target` from `from` to `commit`, which
    /// must contain it. Refuses if the branch has moved in the meantime, so
    /// exactly the commit that was checked arrives, or nothing does.
    pub async fn fast_forward(&self, target: &str, from: &str, commit: &str) -> Result<()> {
        self.ready_for(target, commit).await?;
        if self.head().await? != from {
            return Err(GitError::Refused(format!("'{target}' has just changed")));
        }
        self.git(&["merge", "--ff-only", "--quiet", commit]).await?;
        Ok(())
    }

    // ---- checkouts for checking ------------------------------------------

    /// Creates a worktree without a branch, for running checks.
    pub async fn add_checkout(&self, path: &Path, commit: &str) -> Result<Repo> {
        self.git(&[
            "worktree",
            "add",
            "--detach",
            &path.to_string_lossy(),
            commit,
        ])
        .await?;
        Ok(Repo::at(path))
    }

    /// Makes the files of a checking worktree equal to `tree`. Ignored files,
    /// such as installed dependencies and build caches, are kept.
    ///
    /// Only for worktrees made by [`add_checkout`](Self::add_checkout): files
    /// left behind by earlier checks are deleted.
    pub async fn show_tree(&self, tree: &str) -> Result<()> {
        // Files are deleted below, so be certain of where this is.
        if self.root.join(".git").is_dir() || !self.root.join(".git").exists() {
            return Err(GitError::Refused(format!(
                "{} is not a separate worktree",
                self.root.display()
            )));
        }
        self.git(&["read-tree", "--reset", "-u", tree]).await?;
        let left = self
            .git(&["ls-files", "--others", "--exclude-standard", "-z"])
            .await?;
        // Installed packages, in projects that forgot to ignore them.
        let installed = |p: &str| p.split('/').any(|part| part == "node_modules");
        for path in left.split('\0').filter(|p| !p.is_empty() && !installed(p)) {
            let path = self.root.join(path);
            // A repository created by a test is listed as one directory.
            let removed = if path.is_dir() && !path.is_symlink() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            removed.map_err(|source| ProcessError::Io {
                program: path.display().to_string(),
                source,
            })?;
        }
        Ok(())
    }

    /// Merges `branch` onto `target` in a checking worktree and returns the
    /// resulting commit. The caller makes sure that it does not conflict.
    pub async fn merge_here(&self, target: &str, branch: &str, message: &str) -> Result<String> {
        self.show_tree(target).await?;
        self.git(&["checkout", "--quiet", "--detach", target])
            .await?;
        self.git(&["merge", "--quiet", "--no-edit", "-m", message, branch])
            .await?;
        self.head().await
    }

    /// The commit being merged into this worktree, if a merge is unfinished.
    pub async fn merging(&self) -> Result<Option<String>> {
        let done = self
            .try_git(&["rev-parse", "--quiet", "--verify", "MERGE_HEAD^{commit}"])
            .await?;
        Ok(done.success().then(|| done.stdout.trim().to_string()))
    }

    /// Brings newer commits into a run's worktree, leaving conflict markers
    /// for the next agent where they do not fit. Returns the files concerned.
    pub async fn merge_into_worktree(&self, commit: &str) -> Result<Vec<String>> {
        let conflicts = self.conflicts("HEAD", commit).await?;
        let merged = self
            .try_git(&["merge", "--quiet", "--no-commit", "--no-ff", commit])
            .await?;
        if !merged.success() && conflicts.is_empty() {
            return Err(GitError::Failed {
                command: "merge".into(),
                message: merged.stderr.trim().into(),
            });
        }
        Ok(conflicts)
    }

    /// Every file of a commit or tree, with its mode and object id.
    pub async fn entries(&self, tree: &str) -> Result<BTreeMap<String, Entry>> {
        let out = self.git(&["ls-tree", "-r", "-z", tree]).await?;
        Ok(out
            .split('\0')
            .filter_map(|line| {
                let (meta, path) = line.split_once('\t')?;
                let mut fields = meta.split(' ');
                let entry = Entry {
                    mode: fields.next()?.into(),
                    id: fields.nth(1)?.into(),
                };
                Some((path.to_string(), entry))
            })
            .collect())
    }

    /// How many commits of the last 90 days touched these files.
    pub async fn recent_commits(&self, commit: &str, paths: &[String]) -> Result<u32> {
        let mut args = vec!["rev-list", "--count", "--since=90.days", commit, "--"];
        args.extend(paths.iter().map(String::as_str));
        Ok(self.line(&args).await?.parse().unwrap_or(0))
    }

    /// Files in which a change left conflict markers behind.
    pub async fn conflict_markers(&self, from: &str, to: &str) -> Result<Vec<String>> {
        // Exits with an error code when it finds something. The staged content
        // is compared if `to` is empty.
        let versions = if to.is_empty() {
            ["--cached", from]
        } else {
            [from, to]
        };
        let done = self
            .try_git(&["diff", "--check", versions[0], versions[1]])
            .await?;
        let mut files: Vec<_> = done
            .stdout
            .lines()
            .filter_map(|l| l.strip_suffix(": leftover conflict marker"))
            .filter_map(|l| Some(l.rsplit_once(':')?.0.to_string()))
            .collect();
        files.dedup();
        Ok(files)
    }

    /// Text of a stored file; bytes that are not UTF-8 are replaced.
    pub async fn blob(&self, id: &str) -> Result<String> {
        self.git(&["cat-file", "blob", id]).await
    }

    pub async fn write_blob(&self, text: &str) -> Result<String> {
        let id = self
            .git_with(&["hash-object", "-w", "--stdin"], Some(text), None)
            .await?;
        Ok(id.trim().to_string())
    }

    /// A tree equal to `tree` except for `edits`; `None` removes a file.
    pub async fn edit_tree(
        &self,
        tree: &str,
        edits: &BTreeMap<String, Option<Entry>>,
    ) -> Result<String> {
        let git_dir = PathBuf::from(self.line(&["rev-parse", "--absolute-git-dir"]).await?);
        let index = git_dir.join("router-index");
        self.git_with(&["read-tree", tree], None, Some(&index))
            .await?;
        // A removal is an entry with mode 0; the id only has to look like one.
        let zero = "0".repeat(tree.len());
        let mut lines = String::new();
        for (path, entry) in edits {
            match entry {
                Some(e) => lines.push_str(&format!("{} {}\t{path}\0", e.mode, e.id)),
                None => lines.push_str(&format!("0 {zero}\t{path}\0")),
            }
        }
        self.git_with(
            &["update-index", "-z", "--index-info"],
            Some(&lines),
            Some(&index),
        )
        .await?;
        let new = self.git_with(&["write-tree"], None, Some(&index)).await?;
        let _ = std::fs::remove_file(&index);
        Ok(new.trim().to_string())
    }

    /// Deletes a worktree made by [`add_checkout`](Self::add_checkout).
    pub async fn remove_checkout(&self, path: &Path) -> Result<()> {
        if path.exists() {
            self.git(&["worktree", "remove", "--force", &path.to_string_lossy()])
                .await?;
        }
        Ok(())
    }

    /// Deletes a worktree created by [`add_worktree`](Self::add_worktree) and
    /// its branch, including any work in it.
    pub async fn remove_worktree(&self, path: &Path, branch: &str) -> Result<()> {
        if path.exists() {
            self.git(&["worktree", "remove", "--force", &path.to_string_lossy()])
                .await?;
        } else {
            self.git(&["worktree", "prune"]).await?;
        }
        let reference = format!("refs/heads/{branch}");
        if self
            .try_git(&["show-ref", "--verify", "--quiet", &reference])
            .await?
            .success()
        {
            self.git(&["branch", "-D", "--", branch]).await?;
        }
        Ok(())
    }
}

/// The installed git version, if git can be run.
pub async fn version() -> Option<String> {
    resolve("git")?;
    let done = ProcessSpec::new("git", std::env::temp_dir())
        .args(["--version"])
        .run(None, Duration::from_secs(10), &CancellationToken::new())
        .await
        .ok()?;
    done.success().then(|| {
        done.stdout
            .trim()
            .trim_start_matches("git version ")
            .to_string()
    })
}
