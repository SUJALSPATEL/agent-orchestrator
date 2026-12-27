//! Child processes that cannot outlive the router.
//!
//! Each child runs in its own job object (Windows) or process group (Unix), so
//! that cancelling or crashing also ends anything it started. Programs are
//! always started from an argument list, never through a shell.

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use router_core::redact::is_secret_name;
use std::{
    collections::VecDeque,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// How much of each output stream is kept by default. The end matters most:
/// that is where failures are reported.
const KEEP: usize = 512 * 1024;
/// How long processes may outlive the one that started them.
const LEFT_OVER: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("'{0}' was not found on PATH")]
    NotFound(String),
    #[error("could not run '{program}': {source}")]
    Io {
        program: String,
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct ProcessSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Variables to pass although their names look like secrets.
    pub pass_env: Vec<String>,
    pub set_env: Vec<(String, String)>,
    /// Bytes of each output stream to keep, counted from the end.
    pub keep_output: usize,
}

impl ProcessSpec {
    pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: vec![],
            cwd: cwd.into(),
            pass_env: vec![],
            set_env: vec![],
            keep_output: KEEP,
        }
    }

    pub fn args<S: Into<String>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.set_env.push((key.into(), value.into()));
        self
    }

    /// Starts the process with all three streams piped.
    pub fn spawn(&self) -> Result<Box<dyn ChildWrapper>, ProcessError> {
        let path =
            resolve(&self.program).ok_or_else(|| ProcessError::NotFound(self.program.clone()))?;
        let mut command = CommandWrap::with_new(path, |command| {
            command
                .args(&self.args)
                .current_dir(&self.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env_clear()
                .envs(child_env(&self.pass_env))
                .envs(self.set_env.iter().map(|(k, v)| (k, v)));
        });
        command.wrap(KillOnDrop);
        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        command.spawn().map_err(|source| ProcessError::Io {
            program: self.program.clone(),
            source,
        })
    }

    /// Runs to completion, bounded by `timeout` and `cancel`.
    pub async fn run(
        &self,
        input: Option<&str>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Finished, ProcessError> {
        let started = Instant::now();
        let mut child = self.spawn()?;
        let stdin = child.stdin().take();
        let (stdout, stderr) = (child.stdout().take(), child.stderr().take());

        let feed = async {
            if let (Some(mut stdin), Some(input)) = (stdin, input) {
                // The child may exit without reading everything; that is its choice.
                let _ = stdin.write_all(input.as_bytes()).await;
            }
        };
        let mut end = End::Exited;
        // Set when both streams have ended, and to stop reading them.
        let (ended, enough) = (CancellationToken::new(), CancellationToken::new());
        let read = async {
            let both = tokio::join!(
                tail(stdout, self.keep_output, &enough),
                tail(stderr, self.keep_output, &enough)
            );
            ended.cancel();
            both
        };
        let supervise = async {
            let status = tokio::select! {
                // The program itself. What it leaves running, such as a build
                // server, would otherwise make it seem to take forever.
                status = child.inner_mut().wait() => Some(status),
                () = tokio::time::sleep(timeout) => { end = End::TimedOut; None }
                () = cancel.cancelled() => { end = End::Cancelled; None }
            };
            if status.is_some() {
                let quiet = async {
                    let _ = child.wait().await;
                    ended.cancelled().await;
                };
                let _ = tokio::time::timeout(LEFT_OVER, quiet).await;
            }
            // Always, since on Unix nothing tells whether processes are left
            // whose parent is gone. It fails if there are none.
            let _ = child.start_kill();
            let status = match status {
                Some(status) => {
                    let _ = tokio::time::timeout(LEFT_OVER, child.wait()).await;
                    status
                }
                None => child.inner_mut().wait().await,
            };
            // One that left the group on Unix may hold the streams open.
            let _ = tokio::time::timeout(LEFT_OVER, ended.cancelled()).await;
            enough.cancel();
            status
        };
        let ((), (stdout, stderr), status) =
            tokio::join!(feed_until(feed, &enough), read, supervise);
        let status = status.map_err(|source| ProcessError::Io {
            program: self.program.clone(),
            source,
        })?;
        Ok(Finished {
            end,
            exit_code: status.code(),
            stdout,
            stderr,
            duration: started.elapsed(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Exited,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct Finished {
    pub end: End,
    /// Absent when the process was killed by a signal.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration: Duration,
}

impl Finished {
    pub fn success(&self) -> bool {
        self.end == End::Exited && self.exit_code == Some(0)
    }
}

async fn feed_until(feed: impl Future<Output = ()>, enough: &CancellationToken) {
    tokio::select! {
        () = feed => {}
        () = enough.cancelled() => {}
    }
}

/// Reads until the stream ends or `enough` is set, and keeps the end.
async fn tail(
    stream: Option<impl AsyncRead + Unpin>,
    keep: usize,
    enough: &CancellationToken,
) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let (mut kept, mut dropped) = (VecDeque::<u8>::new(), 0usize);
    // On the heap: it would be part of every future that runs a process.
    let mut buffer = vec![0u8; 8192];
    loop {
        let read = tokio::select! {
            read = stream.read(&mut buffer) => read,
            () = enough.cancelled() => break,
        };
        let Ok(n @ 1..) = read else { break };
        kept.extend(&buffer[..n]);
        let excess = kept.len().saturating_sub(keep);
        kept.drain(..excess);
        dropped += excess;
    }
    let text = String::from_utf8_lossy(kept.make_contiguous()).into_owned();
    if dropped > 0 {
        format!("[... {dropped} bytes omitted ...]\n{text}")
    } else {
        text
    }
}

/// The parent environment without credentials, and without git variables that
/// would point the child at a different repository.
fn child_env(pass: &[String]) -> Vec<(OsString, OsString)> {
    const GIT: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
    ];
    std::env::vars_os()
        .filter(|(key, _)| {
            let key = key.to_string_lossy();
            pass.iter().any(|p| p.eq_ignore_ascii_case(&key))
                || !(is_secret_name(&key) || GIT.iter().any(|g| g.eq_ignore_ascii_case(&key)))
        })
        .collect()
}

/// The environment that processes get, for comparing it with another time.
/// Without variables that only describe a terminal or a session.
pub fn environment() -> Vec<(String, String)> {
    const SESSION: &[&str] = &[
        "_",
        "PWD",
        "OLDPWD",
        "SHLVL",
        "PROMPT",
        "PS1",
        "SESSIONNAME",
        "COLUMNS",
        "LINES",
        "COLORTERM",
        "WINDOWID",
        "TMUX",
        "TMUX_PANE",
        "STY",
    ];
    const FAMILIES: &[&str] = &[
        "TERM", "WT_", "VSCODE_", "CLAUDE", "SSH_", "ROUTER_", "KITTY_", "ITERM_",
    ];
    let mut all: Vec<_> = child_env(&[])
        .into_iter()
        .map(|(k, v)| {
            let (k, v) = (k.to_string_lossy(), v.to_string_lossy());
            (k.to_ascii_uppercase(), v.into_owned())
        })
        .filter(|(k, _)| {
            !SESSION.contains(&k.as_str()) && !FAMILIES.iter().any(|f| k.starts_with(f))
        })
        .collect();
    all.sort();
    all
}

/// Finds a program the way a shell would, except that the current directory is
/// never searched: a repository must not be able to supply its own `git.exe`.
pub fn resolve(program: &str) -> Option<PathBuf> {
    let extensions: Vec<String> = if cfg!(windows) {
        let known = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        known
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    } else {
        vec![]
    };
    let find = |base: PathBuf| -> Option<PathBuf> {
        let name = base.file_name()?.to_string_lossy().to_ascii_lowercase();
        if extensions.is_empty() || extensions.iter().any(|e| name.ends_with(e)) {
            return is_program(&base).then_some(base);
        }
        extensions.iter().find_map(|extension| {
            let mut candidate = base.clone().into_os_string();
            candidate.push(extension);
            let candidate = PathBuf::from(candidate);
            is_program(&candidate).then_some(candidate)
        })
    };
    let path = Path::new(program);
    if path.is_absolute() {
        return find(path.to_path_buf());
    }
    if path.components().count() != 1 {
        return None;
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| find(dir.join(program)))
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
#[cfg(not(unix))]
fn is_program(path: &Path) -> bool {
    path.is_file()
}
