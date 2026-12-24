//! Isolated worktrees and guarded integration.
//!
//! The user's own working tree is only ever changed by [`Repo::integrate`],
//! which refuses unless the result is known in advance to be clean.

use crate::process::{Finished, ProcessError, ProcessSpec, resolve};
use serde::{Deserialize, Serialize};
use std::{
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
        Ok(spec
            .args(args.iter().copied())
            .run(None, TIMEOUT, &CancellationToken::new())
            .await?)
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        let done = self.try_git(args).await?;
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

    /// Merges `branch` into the checked-out branch, which must be `target`.
    ///
    /// Everything that could go wrong is checked first, so a refusal leaves the
    /// repository exactly as it was.
    pub async fn integrate(&self, branch: &str, target: &str, message: &str) -> Result<String> {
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
        let merge = self
            .try_git(&[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                "HEAD",
                branch,
            ])
            .await?;
        match merge.exit_code {
            Some(0) => {}
            Some(1) => {
                let files: Vec<_> = merge
                    .stdout
                    .lines()
                    .skip(1)
                    .filter(|l| !l.is_empty())
                    .collect();
                return refuse(format!(
                    "it conflicts with newer commits on '{target}' in {}",
                    files.join(", ")
                ));
            }
            _ => {
                return Err(GitError::Failed {
                    command: "merge-tree".into(),
                    message: merge.stderr.trim().into(),
                });
            }
        }
        let range = format!("HEAD...{branch}");
        let incoming = self
            .git(&["diff", "--name-only", "--no-renames", "-z", &range])
            .await?;
        let dirty = self.dirty_files().await?;
        let overlap: Vec<_> = incoming
            .split('\0')
            .filter(|f| !f.is_empty() && dirty.iter().any(|d| d == f))
            .collect();
        if !overlap.is_empty() {
            return refuse(format!(
                "you have uncommitted changes to {}",
                overlap.join(", ")
            ));
        }

        let merged = self
            .git(&["merge", "--no-edit", "-m", message, branch])
            .await;
        if let Err(error) = merged {
            // A hook may have stopped the merge half way. No merge was in
            // progress before, so aborting only undoes our own.
            if self
                .try_git(&["rev-parse", "--quiet", "--verify", "MERGE_HEAD"])
                .await?
                .success()
            {
                self.git(&["merge", "--abort"]).await?;
            }
            return Err(error);
        }
        self.head().await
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
