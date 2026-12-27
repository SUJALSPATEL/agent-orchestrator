//! GitHub, through the user's own `gh` program. It holds the credentials;
//! this program neither asks for them nor sees them.

use crate::{
    git::{GitError, Repo},
    process::{Finished, ProcessSpec},
};
use router_core::run::Issue;
use serde::Deserialize;
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(120);

/// The program to use, normally `gh`.
#[derive(Debug, Clone)]
pub struct GitHub {
    pub program: String,
}

pub struct NewPullRequest<'a> {
    /// Branch that was pushed.
    pub branch: &'a str,
    pub base: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub draft: bool,
}

#[derive(Deserialize)]
struct Author {
    login: String,
}

#[derive(Deserialize)]
struct RawIssue {
    number: u64,
    title: String,
    #[serde(default)]
    body: String,
    url: String,
    author: Option<Author>,
}

#[derive(Deserialize)]
struct Url {
    url: String,
}

impl GitHub {
    async fn run(
        &self,
        cwd: &Path,
        args: &[&str],
        input: Option<&str>,
    ) -> Result<String, GitError> {
        let mut spec = ProcessSpec::new(&self.program, cwd)
            .args(args.iter().copied())
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1");
        spec.pass_env = ["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"]
            .map(String::from)
            .to_vec();
        let done: Finished = spec.run(input, TIMEOUT, &CancellationToken::new()).await?;
        if done.success() {
            return Ok(done.stdout);
        }
        Err(GitError::Failed {
            command: format!("hub ({} {})", self.program, args[..2].join(" ")),
            message: done.stderr.trim().into(),
        })
    }

    pub async fn issue(&self, repo: &Path, number: u64) -> Result<Issue, GitError> {
        let args = [
            "issue",
            "view",
            &number.to_string(),
            "--json",
            "number,title,body,url,author",
        ];
        let raw: RawIssue = parse(&self.run(repo, &args, None).await?)?;
        Ok(Issue {
            number: raw.number,
            title: raw.title,
            body: raw.body,
            url: raw.url,
            author: raw.author.map(|a| a.login),
        })
    }

    /// The open pull request of a branch, if there is one. Also tells whether
    /// `gh` can be used here at all.
    pub async fn find_pull_request(
        &self,
        repo: &Path,
        branch: &str,
    ) -> Result<Option<String>, GitError> {
        let list = [
            "pr", "list", "--head", branch, "--state", "open", "--json", "url",
        ];
        let open: Vec<Url> = parse(&self.run(repo, &list, None).await?)?;
        Ok(open.into_iter().next().map(|found| found.url))
    }

    /// Opens a pull request, or finds the one that an interrupted attempt
    /// opened. Returns its address.
    pub async fn open_pull_request(
        &self,
        repo: &Path,
        new: &NewPullRequest<'_>,
    ) -> Result<String, GitError> {
        let mut args = vec![
            "pr",
            "create",
            "--head",
            new.branch,
            "--base",
            new.base,
            "--title",
            new.title,
            "--body-file",
            "-",
        ];
        if new.draft {
            args.push("--draft");
        }
        let out = self.run(repo, &args, Some(new.body)).await?;
        let url = out.split_whitespace().rev().find(|w| w.starts_with("http"));
        url.map(String::from).ok_or_else(|| GitError::Failed {
            command: "hub (pr create)".into(),
            message: "it did not return the address of the pull request".into(),
        })
    }
}

fn parse<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, GitError> {
    serde_json::from_str(text).map_err(|e| GitError::Failed {
        command: "hub".into(),
        message: format!("its answer could not be understood: {e}"),
    })
}

impl Repo {
    /// Where a local branch is published: the remote, and the name there.
    pub async fn upstream(&self, branch: &str) -> Result<(String, String), GitError> {
        let get = async |key: &str| {
            let name = format!("branch.{branch}.{key}");
            self.config_value(&name).await
        };
        let remote = get("remote").await?.filter(|r| r != ".");
        let name = get("merge").await?;
        let name = name.and_then(|n| n.strip_prefix("refs/heads/").map(String::from));
        Ok((
            remote.unwrap_or_else(|| "origin".into()),
            name.unwrap_or_else(|| branch.into()),
        ))
    }
}
