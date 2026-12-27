//! File access inside a workspace, and the tools offered to plain models.

use crate::{AgentContext, AgentEvent, AgentTask};
use router_core::{
    handoff::{clip, clip_start},
    permission::{Action, Decision, PermissionPolicy, ShellMode, resolve_inside},
};
use router_providers::{ToolCall, ToolSpec};
use router_workspace::ProcessSpec;
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_RESULT: usize = 30_000;
const MAX_FILE: u64 = 4 * 1024 * 1024;

/// Turns a requested path into one that is safe to open: inside the workspace
/// both as written and after following symlinks.
pub(crate) fn safe_path(workspace: &Path, path: &Path) -> Result<PathBuf, String> {
    let full = workspace.join(resolve_inside(workspace, path)?);
    let root = workspace
        .canonicalize()
        .map_err(|e| format!("workspace: {e}"))?;
    // The file may not exist yet, so check its closest existing ancestor.
    // `symlink_metadata` also sees dangling links, which `exists` would skip.
    let existing = full
        .ancestors()
        .find(|p| p.symlink_metadata().is_ok())
        .unwrap_or(workspace);
    let real = existing
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if real.starts_with(&root) {
        Ok(full)
    } else {
        Err(format!("'{}' leads outside the workspace", path.display()))
    }
}

pub(crate) async fn read_file(workspace: &Path, path: &Path) -> Result<String, String> {
    let full = safe_path(workspace, path)?;
    let describe = |e: std::io::Error| format!("{}: {e}", path.display());
    let size = tokio::fs::metadata(&full).await.map_err(describe)?.len();
    if size > MAX_FILE {
        return Err(format!(
            "{} is too large to read ({size} bytes)",
            path.display()
        ));
    }
    let bytes = tokio::fs::read(&full).await.map_err(describe)?;
    String::from_utf8(bytes).map_err(|_| format!("{} is not a text file", path.display()))
}

pub(crate) async fn write_file(workspace: &Path, path: &Path, content: &str) -> Result<(), String> {
    let full = safe_path(workspace, path)?;
    let describe = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(parent) = full.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(describe)?;
    }
    tokio::fs::write(&full, content).await.map_err(describe)
}

/// Selects `limit` lines starting at line `offset` (from 1).
pub(crate) fn lines(text: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    if offset.is_none() && limit.is_none() {
        return text.to_string();
    }
    let skip = offset.unwrap_or(1).saturating_sub(1);
    text.split_inclusive('\n')
        .skip(skip)
        .take(limit.unwrap_or(usize::MAX))
        .collect()
}

#[derive(Deserialize)]
#[serde(tag = "name", content = "arguments", rename_all = "snake_case")]
enum Tool {
    ListFiles {
        #[serde(default)]
        path: Option<String>,
    },
    ReadFile {
        path: PathBuf,
        #[serde(default)]
        offset: Option<usize>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Search {
        pattern: String,
        #[serde(default)]
        path: Option<String>,
    },
    WriteFile {
        path: PathBuf,
        content: String,
    },
    EditFile {
        path: PathBuf,
        old_text: String,
        new_text: String,
    },
    DeleteFile {
        path: PathBuf,
    },
    RunCommand {
        command: Vec<String>,
    },
}

/// The commands are named, since each guess would cost a turn.
fn command_description(policy: &PermissionPolicy) -> Option<String> {
    let what = "Run a program without a shell, for example [\"cargo\", \"test\"].";
    match policy.shell {
        ShellMode::Deny => None,
        ShellMode::Allow => Some(what.into()),
        ShellMode::Allowlist if policy.allow_commands.is_empty() => None,
        ShellMode::Allowlist => Some(format!(
            "{what} Only these are permitted, with any further arguments: {}",
            policy.allow_commands.join("; ")
        )),
    }
}

pub(crate) fn specs(may_write: bool, policy: &PermissionPolicy) -> Vec<ToolSpec> {
    let object = |properties: serde_json::Value, required: &[&str]| json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false});
    let path = json!({"type": "string", "description": "Path relative to the repository root"});
    let mut specs = vec![
        ToolSpec {
            name: "list_files",
            description: "List repository files, optionally below a directory.".into(),
            parameters: object(json!({"path": path}), &[]),
        },
        ToolSpec {
            name: "read_file",
            description: "Read a text file, optionally only some lines.".into(),
            parameters: object(
                json!({"path": path, "offset": {"type": "integer", "description": "First line, from 1"},
                       "limit": {"type": "integer", "description": "Number of lines"}}),
                &["path"],
            ),
        },
        ToolSpec {
            name: "search",
            description:
                "Search file contents with an extended regular expression. Returns path:line:text."
                    .into(),
            parameters: object(
                json!({"pattern": {"type": "string"}, "path": path}),
                &["pattern"],
            ),
        },
    ];
    if let Some(description) = command_description(policy) {
        specs.push(ToolSpec {
            name: "run_command",
            description: description.into(),
            parameters: object(
                json!({"command": {"type": "array", "items": {"type": "string"}}}),
                &["command"],
            ),
        });
    }
    if may_write {
        specs.extend([
            ToolSpec {
                name: "edit_file",
                description: "Replace text that occurs exactly once in a file. Prefer this for existing files.".into(),
                parameters: object(
                    json!({"path": path, "old_text": {"type": "string"}, "new_text": {"type": "string"}}),
                    &["path", "old_text", "new_text"],
                ),
            },
            ToolSpec {
                name: "write_file",
                description: "Create a file or replace all of its contents.".into(),
                parameters: object(json!({"path": path, "content": {"type": "string"}}), &["path", "content"]),
            },
            ToolSpec {
                name: "delete_file",
                description: "Delete a file.".into(),
                parameters: object(json!({"path": path}), &["path"]),
            },
        ]);
    }
    specs
}

/// Executes a model's tool call. Problems are returned as text for the model.
pub(crate) async fn execute(call: &ToolCall, task: &AgentTask, context: &AgentContext) -> String {
    let arguments = if call.arguments.trim().is_empty() {
        "{}"
    } else {
        &call.arguments
    };
    let tool = serde_json::from_str::<serde_json::Value>(arguments).and_then(|arguments| {
        serde_json::from_value(json!({"name": call.name, "arguments": arguments}))
    });
    let result = match tool {
        Ok(tool) => perform(tool, task, context).await,
        Err(e) => Err(format!("invalid call to {}: {e}", call.name)),
    };
    match result {
        Ok(text) => clip(&text, MAX_RESULT),
        Err(problem) => format!("Error: {problem}"),
    }
}

async fn perform(tool: Tool, task: &AgentTask, context: &AgentContext) -> Result<String, String> {
    let root = &task.cwd;
    let allow = |action: Action| match context.authorize(task, action) {
        Decision::Allow(_) => Ok(()),
        Decision::Deny(why) => Err(format!("not permitted: {why}")),
    };
    let show = |name: &str, detail: String| {
        context.emit(AgentEvent::Tool {
            name: name.into(),
            detail,
        });
    };
    let inside = |path: &Option<String>| {
        let path = PathBuf::from(path.as_deref().unwrap_or("."));
        allow(Action::Read { path })
    };
    match tool {
        Tool::ListFiles { path } => {
            show("list_files", path.clone().unwrap_or_default());
            inside(&path)?;
            let args = [
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "--deduplicate",
            ];
            git(task, context, &args, path.as_deref()).await
        }
        Tool::Search { pattern, path } => {
            show("search", pattern.clone());
            inside(&path)?;
            let args = ["grep", "-n", "-I", "--untracked", "-E", "-e", &pattern];
            git(task, context, &args, path.as_deref()).await
        }
        Tool::ReadFile {
            path,
            offset,
            limit,
        } => {
            show("read_file", path.display().to_string());
            allow(Action::Read { path: path.clone() })?;
            Ok(lines(&read_file(root, &path).await?, offset, limit))
        }
        Tool::WriteFile { path, content } => {
            show("write_file", path.display().to_string());
            allow(Action::Write { path: path.clone() })?;
            write_file(root, &path, &content).await?;
            Ok("Written.".into())
        }
        Tool::EditFile {
            path,
            old_text,
            new_text,
        } => {
            show("edit_file", path.display().to_string());
            allow(Action::Write { path: path.clone() })?;
            let text = read_file(root, &path).await?;
            // Models write "\n"; match files that use CRLF anyway.
            let crlf = text.contains("\r\n") && !old_text.contains('\r');
            let fix = |s: &str| {
                if crlf {
                    s.replace('\n', "\r\n")
                } else {
                    s.to_string()
                }
            };
            let (old, new) = (fix(&old_text), fix(&new_text));
            match if old.is_empty() {
                0
            } else {
                text.matches(&old).count()
            } {
                1 => write_file(root, &path, &text.replacen(&old, &new, 1)).await?,
                0 => return Err("old_text does not occur in the file".into()),
                n => {
                    return Err(format!(
                        "old_text occurs {n} times; include more surrounding text"
                    ));
                }
            }
            Ok("Edited.".into())
        }
        Tool::DeleteFile { path } => {
            show("delete_file", path.display().to_string());
            allow(Action::Write { path: path.clone() })?;
            let full = safe_path(root, &path)?;
            tokio::fs::remove_file(full)
                .await
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok("Deleted.".into())
        }
        Tool::RunCommand { command } => {
            let line = router_workspace::verify::display(&command);
            show("run_command", line.clone());
            allow(Action::Shell { command: line })?;
            let done = router_workspace::verify::run(
                root,
                &command,
                Duration::from_secs(600),
                &context.cancel,
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok(format!(
                "Exit code: {}\n--- stdout\n{}\n--- stderr\n{}",
                done.exit_code
                    .map_or("none (killed)".into(), |c| c.to_string()),
                clip_start(&done.stdout, MAX_RESULT / 2 - 500),
                clip_start(&done.stderr, MAX_RESULT / 2 - 500),
            ))
        }
    }
}

/// Runs a read-only git query limited to the workspace.
async fn git(
    task: &AgentTask,
    context: &AgentContext,
    args: &[&str],
    path: Option<&str>,
) -> Result<String, String> {
    let mut spec = ProcessSpec::new("git", &task.cwd)
        .args(["-c", "core.quotepath=off", "-c", "core.fsmonitor=false"])
        .args(args.iter().copied());
    if let Some(path) = path.filter(|p| !p.is_empty()) {
        spec = spec.args(["--", path]);
    } else {
        spec = spec.args(["--", "."]);
    }
    if args.first() == Some(&"grep") {
        // Their names are refused elsewhere; here it is the content.
        let secret = [
            ".env",
            ".env.*",
            "*.pem",
            "*.pfx",
            "*.p12",
            "id_rsa",
            "id_ed25519",
        ];
        spec = spec.args(secret.map(|name| format!(":(exclude,icase,glob)**/{name}")));
    }
    let done = spec
        .run(None, Duration::from_secs(60), &context.cancel)
        .await
        .map_err(|e| e.to_string())?;
    match done.exit_code {
        Some(0) if done.stdout.is_empty() => Ok("Nothing found.".into()),
        Some(0) => Ok(done.stdout),
        Some(1) if done.stderr.trim().is_empty() => Ok("Nothing found.".into()),
        _ => Err(done.stderr.trim().to_string()),
    }
}
