//! JSON-RPC 2.0 over the standard streams of a supervised child process, one
//! message per line. Shared by the ACP and worker adapters.

use crate::AgentError;
use async_trait::async_trait;
use futures_util::StreamExt;
use process_wrap::tokio::ChildWrapper;
use router_core::handoff::clip_start;
use router_workspace::ProcessSpec;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStderr, ChildStdin},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    sync::CancellationToken,
};

const MAX_LINE: usize = 64 * 1024 * 1024;
/// How long an agent may take to wind down after being asked to stop.
const CANCEL_GRACE: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }
    pub fn unknown_method(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("method '{method}' is not supported"),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum CallError {
    /// The other side answered with an error.
    Remote(RpcError),
    /// The process ended or stopped speaking the protocol.
    Broken(String),
    Cancelled,
}

impl From<CallError> for AgentError {
    fn from(error: CallError) -> Self {
        match error {
            // Reserved by ACP for "authentication required"; the worker
            // protocol uses the same code.
            CallError::Remote(e) if e.code == -32000 => Self::Auth(e.message),
            CallError::Remote(e) => Self::Failed(e.message),
            CallError::Broken(e) => Self::Protocol(e),
            CallError::Cancelled => Self::Cancelled,
        }
    }
}

/// Reacts to what the child sends while a call is in progress.
#[async_trait]
pub(crate) trait Handler: Send {
    fn notification(&mut self, method: &str, params: Value);
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, RpcError>;
}

/// Ignores notifications and refuses requests, for handshakes.
pub(crate) struct NoHandler;

#[async_trait]
impl Handler for NoHandler {
    fn notification(&mut self, _: &str, _: Value) {}
    async fn request(&mut self, method: &str, _: Value) -> Result<Value, RpcError> {
        Err(RpcError::unknown_method(method))
    }
}

pub(crate) struct Peer {
    child: Box<dyn ChildWrapper>,
    stdin: ChildStdin,
    incoming: mpsc::Receiver<Result<Value, String>>,
    reader: JoinHandle<()>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
}

impl Peer {
    pub fn start(spec: &ProcessSpec) -> Result<Self, AgentError> {
        let mut child = spec
            .spawn()
            .map_err(|e| AgentError::Unavailable(e.to_string()))?;
        let missing = || AgentError::Unavailable("the process has no standard streams".into());
        let stdin = child.stdin().take().ok_or_else(missing)?;
        let stdout = child.stdout().take().ok_or_else(missing)?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(stream) = child.stderr().take() {
            tokio::spawn(collect(stream, stderr.clone()));
        }
        // Bounded, so that a flooding child is slowed down instead of
        // filling memory.
        let (sender, incoming) = mpsc::channel(256);
        let reader = tokio::spawn(async move {
            let mut lines = FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_LINE));
            while let Some(line) = lines.next().await {
                let message = match line {
                    Ok(line) => match serde_json::from_str::<Value>(&line) {
                        Ok(message) if message.is_object() => Ok(message),
                        // Stray log output; some agents print banners.
                        _ => continue,
                    },
                    Err(e) => Err(e.to_string()),
                };
                let broken = message.is_err();
                if sender.send(message).await.is_err() || broken {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            incoming,
            reader,
            stderr,
            next_id: 1,
        })
    }

    async fn send(&mut self, message: Value) -> Result<(), CallError> {
        let mut line = message.to_string();
        line.push('\n');
        let sent = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await
        };
        if sent.await.is_err() {
            Err(self.broken("the process closed its input").await)
        } else {
            Ok(())
        }
    }

    pub async fn notify(&mut self, method: &str, params: Value) -> Result<(), CallError> {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    /// Calls a method within a time limit, for handshakes.
    pub async fn call_within(
        &mut self,
        limit: Duration,
        method: &str,
        params: Value,
    ) -> Result<Value, CallError> {
        self.call_within_and(limit, method, params, &mut NoHandler)
            .await
    }

    /// The same, for calls during which the child has something to say.
    pub async fn call_within_and(
        &mut self,
        limit: Duration,
        method: &str,
        params: Value,
        handler: &mut dyn Handler,
    ) -> Result<Value, CallError> {
        let cancel = CancellationToken::new();
        let call = self.call(method, params, handler, &cancel, None);
        match tokio::time::timeout(limit, call).await {
            Ok(result) => result,
            Err(_) => Err(self
                .broken(&format!(
                    "no reply to '{method}' within {}s",
                    limit.as_secs()
                ))
                .await),
        }
    }

    /// Calls a method and serves the child's own messages until it answers.
    ///
    /// On cancellation the `on_cancel` notification is sent and the child gets
    /// a moment to finish; its answer, if any, is discarded.
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        handler: &mut dyn Handler,
        cancel: &CancellationToken,
        on_cancel: Option<(&str, Value)>,
    ) -> Result<Value, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;

        let mut on_cancel = on_cancel;
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let message = tokio::select! {
                message = self.incoming.recv() => message,
                () = cancel.cancelled(), if deadline.is_none() => {
                    let Some((method, params)) = on_cancel.take() else { return Err(CallError::Cancelled) };
                    self.notify(method, params).await.map_err(|_| CallError::Cancelled)?;
                    deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                    continue;
                }
                () = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    return Err(CallError::Cancelled);
                }
            };
            let mut message = match message {
                Some(Ok(message)) => message,
                _ if deadline.is_some() => return Err(CallError::Cancelled),
                Some(Err(problem)) => return Err(self.broken(&problem).await),
                None => return Err(self.broken("the process exited unexpectedly").await),
            };
            let params = message
                .get_mut("params")
                .map(Value::take)
                .unwrap_or(Value::Null);
            match (message["method"].as_str(), message.get("id")) {
                (Some(method), Some(request_id)) => {
                    let mut reply = json!({"jsonrpc": "2.0", "id": request_id});
                    match handler.request(method, params).await {
                        Ok(result) => reply["result"] = result,
                        Err(e) => reply["error"] = json!({"code": e.code, "message": e.message}),
                    }
                    self.send(reply).await?;
                }
                (Some(method), None) => handler.notification(method, params),
                (None, Some(reply_id)) if reply_id.as_u64() == Some(id) => {
                    if deadline.is_some() {
                        return Err(CallError::Cancelled);
                    }
                    return match message.get_mut("error").filter(|e| !e.is_null()) {
                        Some(error) => Err(CallError::Remote(RpcError {
                            code: error["code"].as_i64().unwrap_or(0),
                            message: remote_message(error),
                        })),
                        None => Ok(message["result"].take()),
                    };
                }
                // An answer to a call that was given up on.
                _ => {}
            }
        }
    }

    async fn broken(&mut self, problem: &str) -> CallError {
        // Give the last words on stderr a moment to arrive.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stderr = self
            .stderr
            .lock()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        CallError::Broken(if stderr.is_empty() {
            problem.to_string()
        } else {
            format!("{problem}: {}", clip_start(&stderr, 1000))
        })
    }

    /// Closes the child's input and ends it, forcibly if it lingers.
    pub async fn stop(mut self) {
        drop(self.stdin);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        // Also when it has ended: what it started may not have.
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
        self.reader.abort();
    }
}

fn remote_message(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("unspecified error");
    match error
        .pointer("/data/message")
        .or_else(|| error.pointer("/data/details"))
        .and_then(Value::as_str)
    {
        Some(detail) => format!("{message}: {detail}"),
        None => message.to_string(),
    }
}

async fn collect(mut stream: ChildStderr, into: Arc<Mutex<String>>) {
    let mut buffer = [0u8; 4096];
    while let Ok(n @ 1..) = stream.read(&mut buffer).await {
        if let Ok(mut text) = into.lock() {
            text.push_str(&String::from_utf8_lossy(&buffer[..n]));
            if text.len() > 32 * 1024 {
                *text = clip_start(&text, 16 * 1024);
            }
        }
    }
}
