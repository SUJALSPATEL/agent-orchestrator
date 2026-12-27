//! Git operations and guarded integration.
//!
//! The user's own working tree is only ever changed by [`Repo::fast_forward`],
//! which moves the branch to a commit that has already been checked, or refuses.

use crate::process::{Finished, ProcessError, ProcessSpec, resolve};
use router_core::permission::is_secret_file;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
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

/// The user's repository, or files elsewhere looked at through it.
#[derive(Debug, Clone)]
pub struct Repo {
    root: PathBuf,
    /// Git directory and index to use instead of what is found in `root`.
    trusted: Option<(PathBuf, PathBuf)>,
}

impl Repo {
    /// Finds the repository containing `path`.
    pub async fn discover(path: &Path) -> Result<Self> {
        let here = Self::at(path);
        let found = here.try_git(&["rev-parse", "--show-toplevel"]).await?;
        if !found.success() {
            return Err(GitError::NotARepository(path.to_path_buf()));
        }
        Ok(Self::at(found.stdout.trim_end_matches(['\r', '\n'])))
    }

    /// Uses `root` as is.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            trusted: None,
        }
    }

    /// The files in `root`, seen with another repository's objects and
    /// settings. Whatever `root/.git` says is not read.
    pub(crate) fn overlay(root: &Path, git_dir: PathBuf, index: PathBuf) -> Self {
        Self {
            root: root.to_path_buf(),
            trusted: Some((git_dir, index)),
        }
    }

    pub(crate) async fn git_dir(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(
            self.line(&["rev-parse", "--absolute-git-dir"]).await?,
        ))
    }

    /// Where git keeps `name`, which may be shared between worktrees.
    pub(crate) async fn git_path(&self, name: &str) -> Result<PathBuf> {
        let path = self.line(&["rev-parse", "--git-path", name]).await?;
        Ok(self.root.join(path))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) async fn try_git(&self, args: &[&str]) -> Result<Finished> {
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
        if let Some((git_dir, own)) = &self.trusted {
            // Hooks and settings for partial checkouts are for the user's own
            // working tree.
            spec = spec
                .args([
                    format!("--git-dir={}", git_dir.display()),
                    format!("--work-tree={}", self.root.display()),
                ])
                .args(["-c", "core.bare=false", "-c", "core.sparseCheckout=false"])
                .args([
                    "-c",
                    "core.splitIndex=false",
                    "-c",
                    "core.untrackedCache=false",
                ])
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "advice.addEmbeddedRepo=false",
                ])
                .env("GIT_INDEX_FILE", &own.to_string_lossy());
        }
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

    pub(crate) async fn git(&self, args: &[&str]) -> Result<String> {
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

    pub(crate) async fn line(&self, args: &[&str]) -> Result<String> {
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
    /// What differs from the last commit, new files included. Those that look
    /// like they hold secrets are left out, because nobody chose to share them.
    pub async fn uncommitted_diff(&self) -> Result<String> {
        let new = self
            .git(&["ls-files", "--others", "--exclude-standard", "-z"])
            .await?;
        let new: String = new
            .split_terminator('\0')
            .filter(|p| !p.ends_with('/') && !is_secret_file(Path::new(p)))
            .map(|p| format!("{p}\0"))
            .collect();
        // The user's own index stays as it is.
        let index = self.git_dir().await?.join("router-review-index");
        let own = self.git_path("index").await?;
        if std::fs::copy(own, &index).is_err() {
            self.git_with(&["read-tree", "HEAD"], None, Some(&index))
                .await?;
        }
        let diff = async {
            if !new.is_empty() {
                let add = ["--literal-pathspecs", "add", "--intent-to-add"];
                let from = ["--pathspec-from-file=-", "--pathspec-file-nul"];
                let add = [&add[..], &from].concat();
                self.git_with(&add, Some(&new), Some(&index)).await?;
            }
            let shown = ["--no-ext-diff", "--no-textconv", "--no-color", "HEAD"];
            self.git_with(&[&["diff"], &shown[..]].concat(), None, Some(&index))
                .await
        };
        let diff = diff.await;
        let _ = std::fs::remove_file(&index);
        diff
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

    /// Changes between `base` and the index.
    pub async fn diff(&self, base: &str) -> Result<String> {
        let changed = self.changed_files(base).await?;
        let own = format!("--attr-source={base}");
        let mut args = Vec::new();
        // The change could otherwise declare its own code to be binary, which
        // hides it from whoever reviews it.
        if changed.iter().any(|f| f.path.ends_with(".gitattributes")) {
            args.push(own.as_str());
        }
        args.extend([
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            base,
        ]);
        self.git(&args).await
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

    /// Makes a commit of exactly `tree`. Hooks do not run: agents can edit
    /// those that are part of the repository, and they could alter what was
    /// approved.
    pub async fn commit(&self, tree: &str, parents: &[&str], message: &str) -> Result<String> {
        let mut args = vec!["commit-tree", tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let sign = self.config_value("commit.gpgsign").await?;
        if sign
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1"))
        {
            args.push("-S");
        }
        args.extend(["-F", "-"]);
        let id = self.git_with(&args, Some(message), None).await?;
        Ok(id.trim().to_string())
    }

    /// Commits `tree` on top of `base` as the branch of a run. Doing so again
    /// changes nothing.
    pub async fn commit_on_branch(
        &self,
        branch: &str,
        base: &str,
        tree: &str,
        message: &str,
    ) -> Result<String> {
        own_branch(branch)?;
        let old = self.branch_head(branch).await?;
        if let Some(old) = &old
            && self
                .line(&["rev-parse", &format!("{old}^{{tree}}")])
                .await?
                == tree
            && self.line(&["log", "-1", "--format=%P", old]).await? == base
        {
            return Ok(old.clone());
        }
        let commit = self.commit(tree, &[base], message).await?;
        let name = format!("refs/heads/{branch}");
        let old = old.unwrap_or_else(|| "0".repeat(commit.len()));
        self.git(&["update-ref", &name, &commit, &old]).await?;
        Ok(commit)
    }

    pub async fn config_value(&self, name: &str) -> Result<Option<String>> {
        let done = self.try_git(&["config", "--get", name]).await?;
        let value = done.stdout.trim();
        Ok(Some(value.to_string()).filter(|v| done.success() && !v.is_empty()))
    }

    /// Publishes one commit as a branch of its own. Never replaces commits
    /// that are there already, and moves no other branch.
    pub async fn publish(&self, remote: &str, commit: &str, branch: &str) -> Result<()> {
        own_branch(branch)?;
        if remote.starts_with('-') {
            return Err(GitError::Refused(format!("'{remote}' is not a remote")));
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

    pub async fn resolves(&self, reference: &str) -> Result<bool> {
        let done = self
            .try_git(&["rev-parse", "--quiet", "--verify", reference])
            .await?;
        Ok(done.success())
    }

    pub async fn tree_of(&self, commit: &str) -> Result<String> {
        self.line(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")])
            .await
    }

    /// Merges two commits without touching any files. Returns the resulting
    /// tree and the files in which it contains conflict markers.
    pub async fn merge(&self, ours: &str, theirs: &str) -> Result<(String, Vec<String>)> {
        let merge = self
            .try_git(&[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                "-z",
                ours,
                theirs,
            ])
            .await?;
        if !matches!(merge.exit_code, Some(0 | 1)) {
            return Err(GitError::Failed {
                command: "merge-tree".into(),
                message: merge.stderr.trim().into(),
            });
        }
        let mut fields = merge.stdout.split('\0').filter(|f| !f.is_empty());
        let tree = fields.next().unwrap_or_default().trim().to_string();
        Ok((tree, fields.map(String::from).collect()))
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
        let files: Vec<_> = files.split('\0').filter(|f| !f.is_empty()).collect();
        let overlap: Vec<_> = files
            .iter()
            .copied()
            .filter(|f| dirty.iter().any(|d| d == f))
            .collect();
        if !overlap.is_empty() {
            return refuse(format!(
                "you have uncommitted changes to {}",
                overlap.join(", ")
            ));
        }
        // Git overwrites ignored files without a word.
        let known = self.git(&["ls-files", "-z"]).await?;
        let known: BTreeSet<_> = known.split('\0').collect();
        let hidden: Vec<_> = files
            .into_iter()
            .filter(|f| !known.contains(f) && self.root.join(f).symlink_metadata().is_ok())
            .collect();
        if hidden.is_empty() {
            Ok(())
        } else {
            refuse(format!(
                "the change adds files that you already have and that git ignores: {}; move them away first",
                hidden.join(", ")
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
        self.git(&[
            "-c",
            "merge.ff=true",
            "merge",
            "--ff-only",
            "--no-overwrite-ignore",
            "--no-edit",
            "--quiet",
            commit,
        ])
        .await?;
        Ok(())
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
        // Not shared with other runs, which may be doing the same.
        let index = match &self.trusted {
            Some((_, own)) => own.with_extension("edit"),
            None => self.git_dir().await?.join("router-index"),
        };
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

    /// Makes the repository forget a worktree that an earlier version of this
    /// program registered. `git worktree prune` would also forget those of the
    /// user that are just not reachable at the moment.
    pub async fn unregister(&self, worktree: &Path) -> Result<()> {
        // Resolved while it exists, because one path can be written in two ways.
        let plain = |p: &Path| {
            let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            let text = p.to_string_lossy().replace('\\', "/").to_lowercase();
            text.trim_start_matches("//?/").to_string()
        };
        let own = plain(worktree);
        let list = self.git_path("worktrees").await?;
        let entries = std::fs::read_dir(&list).into_iter().flatten().flatten();
        for entry in entries.map(|e| e.path()) {
            let place = std::fs::read_to_string(entry.join("gitdir")).unwrap_or_default();
            if Path::new(place.trim()).parent().map(plain) == Some(own.clone()) {
                crate::workspace::forget(&entry)?;
            }
        }
        Ok(())
    }

    /// Deletes the branch of a run.
    pub async fn remove_branch(&self, branch: &str) -> Result<()> {
        own_branch(branch)?;
        if self.branch_head(branch).await?.is_some() {
            self.git(&["branch", "-D", "--", branch]).await?;
        }
        Ok(())
    }
}

fn own_branch(branch: &str) -> Result<()> {
    if branch.starts_with("router/") {
        return Ok(());
    }
    Err(GitError::Refused(format!(
        "'{branch}' is not a branch of this program"
    )))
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
