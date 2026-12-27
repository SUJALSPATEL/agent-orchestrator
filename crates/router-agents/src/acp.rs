//! Client for any agent that speaks the Agent Client Protocol (version 1)
//! over stdio: <https://agentclientprotocol.com>.

use crate::{
    AgentContext, AgentError, AgentEvent, AgentReport, AgentTask, Auth, CodingAgent, Probe,
    rpc::{CallError, Handler, Peer, RpcError},
    tools,
};
use async_trait::async_trait;
use router_core::{Capabilities, Capability, Cost, config::AgentConfig, permission::Action};
use router_workspace::ProcessSpec;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

const PROTOCOL_VERSION: u64 = 1;
const HANDSHAKE: Duration = Duration::from_secs(30);

pub struct AcpAgent {
    command: String,
    args: Vec<String>,
    /// Extra arguments that make the agent itself refuse to modify files.
    read_only_args: Option<Vec<String>>,
    pass_env: Vec<String>,
}

impl AcpAgent {
    pub fn new(config: &AgentConfig) -> Self {
        let read_only_args = config
            .options
            .get("read_only_args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            });
        Self {
            command: config.command.clone().unwrap_or_default(),
            args: config.args.clone(),
            read_only_args,
            pass_env: config.pass_env.clone(),
        }
    }

    fn start(&self, cwd: &Path, may_write: bool) -> Result<Peer, AgentError> {
        let mut spec = ProcessSpec::new(&self.command, cwd).args(self.args.clone());
        if !may_write {
            spec = spec.args(self.read_only_args.clone().unwrap_or_default());
        }
        spec.pass_env = self.pass_env.clone();
        Peer::start(&spec)
    }

    async fn initialize(&self, peer: &mut Peer, may_write: bool) -> Result<Value, AgentError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": {"readTextFile": true, "writeTextFile": may_write},
                "terminal": false,
            },
            "clientInfo": {"name": "agent-router", "title": "Agent Router", "version": env!("CARGO_PKG_VERSION")},
        });
        let reply = peer.call_within(HANDSHAKE, "initialize", params).await?;
        match reply["protocolVersion"].as_u64() {
            Some(PROTOCOL_VERSION) => Ok(reply),
            other => Err(AgentError::Protocol(format!(
                "it speaks ACP version {}, but this client needs {PROTOCOL_VERSION}",
                other.map_or("unknown".into(), |v| v.to_string())
            ))),
        }
    }

    async fn converse(
        &self,
        peer: &mut Peer,
        task: &AgentTask,
        context: &AgentContext,
        report: &mut AgentReport,
    ) -> Result<String, AgentError> {
        let agent = self.initialize(peer, task.may_write).await?;
        let cwd = plain_path(&task.cwd);
        let can_load = agent.pointer("/agentCapabilities/loadSession") == Some(&Value::Bool(true));
        let mut session = None;
        let mut settings = Value::Null;
        // The agent states the cost of a session as a whole. What a continued
        // one cost before is not to be counted again.
        let mut before = Some(0.0);
        if let Some(id) = task.resume_session.as_ref().filter(|_| can_load) {
            // Loading replays the old conversation, which is not news.
            let params = json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
            let mut replay = Replay(None);
            let load = peer.call_within_and(HANDSHAKE, "session/load", params, &mut replay);
            if let Ok(mut reply) = load.await {
                before = replay.0;
                session = Some(id.clone());
                settings = reply["configOptions"].take();
            }
        }
        let continued = session.is_some();
        let session = match session {
            Some(session) => session,
            None => {
                let params = json!({"cwd": cwd, "mcpServers": []});
                let mut reply = peer.call_within(HANDSHAKE, "session/new", params).await?;
                settings = reply["configOptions"].take();
                let id = reply["sessionId"].as_str();
                id.ok_or_else(|| AgentError::Protocol("no session id".into()))?
                    .to_string()
            }
        };
        report.session_id = Some(session.clone());
        report.model = choose_model(peer, &session, &settings, task.model.as_deref()).await?;

        let mut turn = Turn {
            task,
            context,
            text: String::new(),
            message: None,
            tools: HashMap::new(),
            cost: None,
        };
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": task.prompt(continued)}]});
        let on_cancel = Some(("session/cancel", json!({"sessionId": session})));
        let reply = peer
            .call(
                "session/prompt",
                params,
                &mut turn,
                &context.cancel,
                on_cancel,
            )
            .await;
        if let Some((total, before)) = turn.cost.zip(before) {
            let usd = (total - before).max(0.0);
            report.cost = Cost::Estimated { usd };
        }
        match reply?["stopReason"].as_str() {
            _ if context.cancel.is_cancelled() => Err(AgentError::Cancelled),
            Some("end_turn") => Ok(turn.text),
            Some("cancelled") => Err(AgentError::Cancelled),
            Some("refusal") => Err(AgentError::Failed("the agent refused the task".into())),
            Some(reason) => Err(AgentError::Failed(format!(
                "the agent stopped early: {reason}"
            ))),
            None => Err(AgentError::Protocol("no stop reason".into())),
        }
    }
}

#[async_trait]
impl CodingAgent for AcpAgent {
    fn capabilities(&self) -> Capabilities {
        let mut capabilities = router_core::config::Adapter::Acp.capabilities();
        if self.read_only_args.is_some() {
            capabilities.insert(Capability::ReadOnlyMode);
        }
        capabilities
    }

    async fn probe(&self) -> Probe {
        let check = async {
            let mut peer = self.start(&std::env::temp_dir(), false)?;
            let reply = self.initialize(&mut peer, false).await;
            peer.stop().await;
            reply
        };
        match check.await {
            Ok(agent) => {
                let info = &agent["agentInfo"];
                let version = info["version"].as_str().map(String::from);
                let name = info["name"].as_str().unwrap_or(&self.command);
                Probe::ready(
                    version,
                    Auth::Unknown,
                    format!("{name} answers over ACP; sign-in is checked on first use"),
                )
            }
            Err(e) => Probe::unavailable(e.to_string()),
        }
    }

    async fn run(&self, task: &AgentTask, context: &AgentContext) -> AgentReport {
        let mut report = AgentReport::new(Err(AgentError::Cancelled));
        report.result = match self.start(&task.cwd, task.may_write) {
            Ok(mut peer) => {
                let result = tokio::select! {
                    result = self.converse(&mut peer, task, context, &mut report) => result,
                    // Covers the handshake; during the prompt itself the peer
                    // cancels politely and returns before this fires.
                    () = after(context, Duration::from_secs(12)) => Err(AgentError::Cancelled),
                };
                peer.stop().await;
                result
            }
            Err(e) => Err(e),
        };
        report
    }
}

/// Switches the session to the wanted model and returns the one in use, if the
/// agent says. Working with another model than asked for would falsify both
/// the expected quality and the cost, so that is an error.
async fn choose_model(
    peer: &mut Peer,
    session: &str,
    settings: &Value,
    wanted: Option<&str>,
) -> Result<Option<String>, AgentError> {
    let setting = settings
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["type"] == "select" && (s["category"] == "model" || s["id"] == "model"));
    let current = setting.and_then(|s| s["currentValue"].as_str());
    let Some(wanted) = wanted.filter(|w| current != Some(*w)) else {
        return Ok(current.map(String::from));
    };
    let Some(setting) = setting else {
        return Err(AgentError::Failed(format!(
            "it does not let {wanted} be chosen over ACP; remove `model`, or select it in `args`"
        )));
    };
    let mut offered = Vec::new();
    for entry in setting["options"].as_array().into_iter().flatten() {
        // Options may come in groups.
        match entry["options"].as_array() {
            Some(group) => offered.extend(group.iter().filter_map(|o| o["value"].as_str())),
            None => offered.extend(entry["value"].as_str()),
        }
    }
    if !offered.contains(&wanted) {
        return Err(AgentError::Failed(format!(
            "it does not offer the model {wanted}, only {}",
            offered.join(", ")
        )));
    }
    let params = json!({"sessionId": session, "configId": setting["id"], "value": wanted});
    peer.call_within(HANDSHAKE, "session/set_config_option", params)
        .await?;
    Ok(Some(wanted.into()))
}

/// Completes some time after cancellation was requested.
pub(crate) async fn after(context: &AgentContext, grace: Duration) {
    context.cancel.cancelled().await;
    tokio::time::sleep(grace).await;
}

/// Without the `\\?\` prefix, which many programs do not understand.
pub(crate) fn plain_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

/// What a session has cost so far, from a `usage_update`.
fn session_cost(update: &Value) -> Option<f64> {
    let cost = &update["cost"];
    (update["sessionUpdate"] == "usage_update" && cost["currency"] == "USD")
        .then_some(cost["amount"].as_f64())
        .flatten()
}

/// Listens to the replay of an old conversation, only for its cost.
struct Replay(Option<f64>);

#[async_trait]
impl Handler for Replay {
    fn notification(&mut self, _: &str, params: Value) {
        self.0 = session_cost(&params["update"]).or(self.0);
    }
    async fn request(&mut self, method: &str, _: Value) -> Result<Value, RpcError> {
        Err(RpcError::unknown_method(method))
    }
}

struct Turn<'a> {
    task: &'a AgentTask,
    context: &'a AgentContext,
    /// The final message; earlier ones are superseded.
    text: String,
    message: Option<String>,
    /// Everything known about each tool call, merged from its updates.
    tools: HashMap<String, Map<String, Value>>,
    cost: Option<f64>,
}

impl Turn<'_> {
    fn merge_tool(&mut self, update: &Value) -> Option<(bool, &Map<String, Value>)> {
        let id = update["toolCallId"].as_str()?.to_string();
        let new = !self.tools.contains_key(&id);
        let known = self.tools.entry(id).or_default();
        for (key, value) in update.as_object()? {
            if !value.is_null() {
                known.insert(key.clone(), value.clone());
            }
        }
        Some((new, known))
    }

    fn update(&mut self, update: &Value) {
        let text = update.pointer("/content/text").and_then(Value::as_str);
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                let Some(text) = text else { return };
                let id = update["messageId"].as_str().map(String::from);
                if id != self.message && !self.text.is_empty() {
                    self.text.clear();
                }
                self.message = id;
                self.text.push_str(text);
                self.context.emit(AgentEvent::Text(text.into()));
            }
            Some("agent_thought_chunk") => {
                if let Some(text) = text {
                    self.context.emit(AgentEvent::Thought(text.into()));
                }
            }
            Some("tool_call" | "tool_call_update") => {
                if let Some((true, tool)) = self.merge_tool(update) {
                    let word = |key: &str| {
                        tool.get(key)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    };
                    let event = AgentEvent::Tool {
                        name: word("kind"),
                        detail: word("title"),
                    };
                    // Without message ids, a tool call is what separates the
                    // running commentary from the final answer.
                    if self.message.is_none() {
                        self.text.clear();
                    }
                    self.context.emit(event);
                }
            }
            _ => self.cost = session_cost(update).or(self.cost),
        }
    }

    fn permission(&mut self, params: &Value) -> Value {
        let actions = self
            .merge_tool(&params["toolCall"])
            .map(|(_, tool)| actions(tool))
            .unwrap_or_default();
        // Every action must be permitted; an unidentifiable request is not.
        let allowed = !self.context.cancel.is_cancelled()
            && !actions.is_empty()
            && actions
                .into_iter()
                .all(|action| self.context.authorize(self.task, action).allowed());
        // Prefer one-time answers, so that the agent keeps asking.
        let kinds: &[&str] = if allowed {
            &["allow_once"]
        } else {
            &["reject_once", "reject_always"]
        };
        let options = params["options"].as_array();
        let choice = kinds
            .iter()
            .find_map(|kind| options?.iter().find(|o| o["kind"] == *kind)?["optionId"].as_str());
        match choice {
            Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
            None => json!({"outcome": {"outcome": "cancelled"}}),
        }
    }
}

/// What a tool call would do, in terms the permission policy understands.
fn actions(tool: &Map<String, Value>) -> Vec<Action> {
    let input = tool.get("rawInput").cloned().unwrap_or_default();
    let field = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| input[*n].as_str())
            .map(String::from)
    };
    let mut paths: Vec<PathBuf> = tool
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l["path"].as_str().map(PathBuf::from))
        .collect();
    paths.extend(field(&["path", "file_path", "filePath", "fileName"]).map(PathBuf::from));
    let title = tool
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("unknown tool");
    match tool.get("kind").and_then(Value::as_str) {
        Some("read" | "search") if paths.is_empty() => vec![Action::Read { path: ".".into() }],
        Some("read" | "search") => paths
            .into_iter()
            .map(|path| Action::Read { path })
            .collect(),
        Some("edit" | "delete" | "move") => paths
            .into_iter()
            .map(|path| Action::Write { path })
            .collect(),
        Some("execute") => {
            let command = input["command"].as_array().map(|words| {
                let words: Vec<_> = words.iter().filter_map(Value::as_str).collect();
                words.join(" ")
            });
            command
                .or_else(|| field(&["command", "cmd"]))
                .map(|command| Action::Shell { command })
                .into_iter()
                .collect()
        }
        Some("fetch") => vec![Action::Network {
            target: field(&["url"]).unwrap_or_else(|| title.into()),
        }],
        _ => vec![Action::Other { name: title.into() }],
    }
}

#[async_trait]
impl Handler for Turn<'_> {
    fn notification(&mut self, method: &str, params: Value) {
        if method == "session/update" {
            self.update(&params["update"]);
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let path = || {
            params["path"]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| RpcError::invalid("no path"))
        };
        let authorize = |action: Action| {
            let decision = self.context.authorize(self.task, action);
            if decision.allowed() {
                Ok(())
            } else {
                Err(RpcError::invalid(decision.reason()))
            }
        };
        match method {
            "session/request_permission" => Ok(self.permission(&params)),
            "fs/read_text_file" => {
                let path = path()?;
                authorize(Action::Read { path: path.clone() })?;
                let text = tools::read_file(&self.task.cwd, &path)
                    .await
                    .map_err(RpcError::invalid)?;
                let number = |key: &str| params[key].as_u64().and_then(|n| usize::try_from(n).ok());
                Ok(json!({"content": tools::lines(&text, number("line"), number("limit"))}))
            }
            "fs/write_text_file" => {
                let path = path()?;
                let content = params["content"]
                    .as_str()
                    .ok_or_else(|| RpcError::invalid("no content"))?;
                authorize(Action::Write { path: path.clone() })?;
                tools::write_file(&self.task.cwd, &path, content)
                    .await
                    .map_err(RpcError::invalid)?;
                Ok(json!({}))
            }
            _ => Err(RpcError::unknown_method(method)),
        }
    }
}

impl From<RpcError> for CallError {
    fn from(error: RpcError) -> Self {
        Self::Remote(error)
    }
}
