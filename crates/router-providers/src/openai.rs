//! Client for APIs that follow OpenAI's `/chat/completions` contract.

use crate::{
    ChatRequest, ChatResponse, Message, ModelProvider, OnText, ProviderCapabilities, ProviderError,
    ToolCall,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{RequestBuilder, Response, StatusCode, header::RETRY_AFTER, redirect::Policy};
use router_core::{Usage, config::ProviderConfig, handoff::clip};
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const ATTEMPTS: u32 = 4;
/// Longer waits are for the caller to decide about; another agent may be free.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Upper bound on one buffered reply, against a misbehaving server.
const MAX_REPLY: usize = 32 * 1024 * 1024;

pub struct OpenAiCompatible {
    http: reqwest::Client,
    base_url: String,
    key: Option<String>,
    config: ProviderConfig,
    backoff: Duration,
}

impl OpenAiCompatible {
    /// Reads the key from the configured environment variable.
    pub fn new(config: ProviderConfig) -> Result<Self, ProviderError> {
        let key = match &config.api_key_env {
            Some(name) => {
                let key = std::env::var(name).ok().filter(|k| !k.trim().is_empty());
                Some(key.ok_or_else(|| ProviderError::MissingKey(name.clone()))?)
            }
            None => None,
        };
        Self::with_key(config, key)
    }

    pub fn with_key(config: ProviderConfig, key: Option<String>) -> Result<Self, ProviderError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            // Limits silence rather than total time, so long streams are fine.
            .read_timeout(Duration::from_secs(config.timeout_secs))
            // A redirect could carry repository contents to another host.
            .redirect(Policy::none())
            .user_agent(concat!("agent-router/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ProviderError::Network(describe(&e)))?;
        let base_url = config.base_url.trim_end_matches('/').to_string();
        Ok(Self {
            http,
            base_url,
            key,
            config,
            backoff: Duration::from_millis(500),
        })
    }

    /// Shortens the delay between retries, for tests.
    pub fn with_backoff(mut self, backoff: Duration) -> Self {
        self.backoff = backoff;
        self
    }

    fn authorize(&self, mut request: RequestBuilder) -> RequestBuilder {
        for (name, value) in &self.config.headers {
            request = request.header(name, value);
        }
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        request
    }

    /// Sends a request, retrying only failures that happen before any part of
    /// the reply has been used.
    async fn send(&self, build: impl Fn() -> RequestBuilder) -> Result<Response, ProviderError> {
        let mut attempt = 1;
        loop {
            let (error, wait) = match self.authorize(build()).send().await {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) => {
                    let status = response.status();
                    let wait = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| retry_after(v.to_str().ok()?));
                    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                        return Err(ProviderError::Unauthorized(status.as_u16()));
                    }
                    let body = response.text().await.unwrap_or_default();
                    let message = error_message(&body);
                    if status == StatusCode::PAYMENT_REQUIRED || body.contains("insufficient_quota")
                    {
                        return Err(ProviderError::Quota(message));
                    }
                    let error = ProviderError::Http {
                        status: status.as_u16(),
                        message,
                    };
                    let temporary = matches!(
                        status,
                        StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                    );
                    if !temporary && !status.is_server_error() {
                        return Err(error);
                    }
                    // Asking earlier than told would only prolong the wait.
                    if let Some(wait) = wait.filter(|w| *w > MAX_WAIT) {
                        return Err(ProviderError::RateLimited(wait.as_secs()));
                    }
                    (error, wait)
                }
                Err(e) if e.is_connect() => (ProviderError::Network(describe(&e)), None),
                // The request arrived and may be charged, and each further
                // attempt can take as long again.
                Err(e) if e.is_timeout() => {
                    return Err(ProviderError::Interrupted(describe(&e)));
                }
                Err(e) => return Err(ProviderError::Network(describe(&e))),
            };
            if attempt >= ATTEMPTS {
                return Err(error);
            }
            tracing::debug!(attempt, %error, "retrying provider request");
            tokio::time::sleep(wait.unwrap_or(self.backoff * 2u32.pow(attempt - 1))).await;
            attempt += 1;
        }
    }

    fn body(&self, request: &ChatRequest<'_>) -> Value {
        let mut body: Map<String, Value> = self.config.extra_body.clone().into_iter().collect();
        body.insert("model".into(), request.model.into());
        body.insert(
            "messages".into(),
            request.messages.iter().map(encode_message).collect(),
        );
        if !request.tools.is_empty() {
            let tools = request.tools.iter().map(|t| {
                json!({"type": "function", "function": {
                    "name": t.name, "description": t.description, "parameters": t.parameters,
                }})
            });
            body.insert("tools".into(), tools.collect());
        }
        if self.config.streaming {
            body.insert("stream".into(), true.into());
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        body.into()
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatible {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: self.config.streaming,
            tools: self.config.tools,
        }
    }

    async fn complete(
        &self,
        request: &ChatRequest<'_>,
        on_text: &OnText<'_>,
        cancel: &CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        if !request.tools.is_empty() && !self.config.tools {
            return Err(ProviderError::ToolsUnsupported);
        }
        let body = self.body(request);
        let url = format!("{}/chat/completions", self.base_url);
        let work = async {
            let response = self.send(|| self.http.post(&url).json(&body)).await?;
            let is_stream = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/event-stream"));
            // Some servers ignore `stream` and send an ordinary reply.
            if is_stream {
                read_stream(response, on_text).await
            } else {
                read_whole(response, on_text).await
            }
        };
        tokio::select! {
            result = work => result,
            () = cancel.cancelled() => Err(ProviderError::Cancelled),
        }
    }

    async fn models(&self) -> Result<Vec<String>, ProviderError> {
        let url = format!("{}/models", self.base_url);
        let response = self
            .send(|| self.http.get(&url).timeout(Duration::from_secs(15)))
            .await?;
        let value: Value = response
            .json()
            .await
            .map_err(|e| ProviderError::Protocol(describe(&e)))?;
        let data = value["data"]
            .as_array()
            .ok_or_else(|| ProviderError::Protocol("no model list".into()))?;
        Ok(data
            .iter()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect())
    }
}

fn encode_message(message: &Message) -> Value {
    match message {
        Message::System(text) => json!({"role": "system", "content": text}),
        Message::User(text) => json!({"role": "user", "content": text}),
        Message::ToolResult { call_id, content } => {
            json!({"role": "tool", "tool_call_id": call_id, "content": content})
        }
        Message::Assistant {
            text,
            reasoning,
            tool_calls,
        } => {
            let mut out = json!({"role": "assistant", "content": text});
            if let Some(reasoning) = reasoning {
                out["reasoning_content"] = reasoning.as_str().into();
            }
            if !tool_calls.is_empty() {
                out["tool_calls"] = tool_calls
                    .iter()
                    .map(|c| {
                        json!({"id": c.id, "type": "function",
                               "function": {"name": c.name, "arguments": c.arguments}})
                    })
                    .collect();
            }
            out
        }
    }
}

/// Seconds, or a date.
fn retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse() {
        return Some(Duration::from_secs(secs));
    }
    let until = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let wait = until.signed_duration_since(chrono::Utc::now());
    Some(wait.to_std().unwrap_or_default())
}

async fn read_whole(
    response: Response,
    on_text: &OnText<'_>,
) -> Result<ChatResponse, ProviderError> {
    let body = response
        .bytes()
        .await
        .map_err(|e| ProviderError::Interrupted(describe(&e)))?;
    let value: Value =
        serde_json::from_slice(&body).map_err(|e| ProviderError::Protocol(e.to_string()))?;
    if value.get("error").is_some_and(|e| !e.is_null()) {
        let text = String::from_utf8_lossy(&body);
        return Err(ProviderError::Protocol(error_message(&text)));
    }
    let mut reply = Partial::default();
    reply.usage(&value);
    let choice = value
        .pointer("/choices/0")
        .ok_or_else(|| ProviderError::Protocol("no choices".into()))?;
    reply.merge(&choice["message"], on_text);
    reply.finish(choice);
    reply.complete()
}

async fn read_stream(
    response: Response,
    on_text: &OnText<'_>,
) -> Result<ChatResponse, ProviderError> {
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut reply = Partial::default();
    let mut received = 0;
    'read: while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ProviderError::Interrupted(describe(&e)))?;
        received += chunk.len();
        if received > MAX_REPLY {
            return Err(ProviderError::Protocol("reply is too large".into()));
        }
        buffer.extend_from_slice(&chunk);
        // Splitting on bytes keeps characters that span two chunks intact.
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim_end().strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data == "[DONE]" {
                reply.done = true;
                break 'read;
            }
            let value: Value =
                serde_json::from_str(data).map_err(|e| ProviderError::Protocol(e.to_string()))?;
            if value.get("error").is_some_and(|e| !e.is_null()) {
                return Err(ProviderError::Interrupted(error_message(data)));
            }
            reply.usage(&value);
            if let Some(choice) = value.pointer("/choices/0") {
                reply.merge(&choice["delta"], on_text);
                reply.finish(choice);
            }
        }
    }
    reply.complete()
}

/// A reply being assembled from one or many pieces.
#[derive(Default)]
struct Partial {
    reply: ChatResponse,
    calls: Vec<(u64, ToolCall)>,
    done: bool,
}

impl Partial {
    fn merge(&mut self, piece: &Value, on_text: &OnText<'_>) {
        if let Some(text) = piece["content"].as_str().filter(|t| !t.is_empty()) {
            self.reply.text.push_str(text);
            on_text(text);
        }
        let reasoning = piece["reasoning_content"]
            .as_str()
            .or_else(|| piece["reasoning"].as_str());
        if let Some(text) = reasoning.filter(|t| !t.is_empty()) {
            self.reply.reasoning.get_or_insert_default().push_str(text);
        }
        for (position, call) in piece["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let index = call["index"].as_u64().unwrap_or(position as u64);
            let slot = match self.calls.iter().position(|(i, _)| *i == index) {
                Some(slot) => slot,
                None => {
                    self.calls.push((
                        index,
                        ToolCall {
                            id: String::new(),
                            name: String::new(),
                            arguments: String::new(),
                        },
                    ));
                    self.calls.len() - 1
                }
            };
            let target = &mut self.calls[slot].1;
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                target.id = id.into();
            }
            if let Some(name) = call["function"]["name"].as_str() {
                target.name.push_str(name);
            }
            match &call["function"]["arguments"] {
                Value::String(text) => target.arguments.push_str(text),
                Value::Null => {}
                object => target.arguments = object.to_string(),
            }
        }
    }

    fn finish(&mut self, choice: &Value) {
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.done = true;
            self.reply.truncated = reason == "length";
            self.reply.filtered = reason == "content_filter";
        }
    }

    fn usage(&mut self, value: &Value) {
        let usage = &value["usage"];
        if usage.is_object() {
            let cached = usage.pointer("/prompt_tokens_details/cached_tokens");
            self.reply.usage = Usage {
                input_tokens: usage["prompt_tokens"].as_u64(),
                output_tokens: usage["completion_tokens"].as_u64(),
                cached_tokens: cached
                    .or_else(|| usage.get("prompt_cache_hit_tokens"))
                    .and_then(Value::as_u64),
            };
            self.reply.reported_cost_usd = usage["cost"].as_f64();
        }
    }

    fn complete(mut self) -> Result<ChatResponse, ProviderError> {
        if !self.done {
            // Acting on half a tool call could write half a file.
            return Err(ProviderError::Interrupted("it ended too early".into()));
        }
        self.calls.sort_by_key(|(index, _)| *index);
        for (index, mut call) in self.calls {
            if call.id.is_empty() {
                call.id = format!("call_{index}");
            }
            self.reply.tool_calls.push(call);
        }
        Ok(self.reply)
    }
}

fn error_message(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let message = parsed.as_ref().and_then(|v| {
        [
            v.pointer("/error/message"),
            v.get("message"),
            v.get("error"),
        ]
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
    });
    let text = message.unwrap_or(body).trim();
    if text.is_empty() {
        "no details given".into()
    } else {
        clip(text, 500)
    }
}

/// Error text without the URL, whose query string may be sensitive.
fn describe(error: &reqwest::Error) -> String {
    let mut out = String::new();
    let mut source = std::error::Error::source(error);
    while let Some(e) = source {
        out = e.to_string();
        source = e.source();
    }
    match (error.is_timeout(), out.is_empty()) {
        (true, _) => "timed out".into(),
        (false, true) => "request failed".into(),
        (false, false) => out,
    }
}
