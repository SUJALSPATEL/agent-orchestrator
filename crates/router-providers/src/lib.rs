//! Model providers supply inference and nothing else: no tools are executed
//! and no files are read here. Agents are built on top, in `router-agents`.

mod openai;

pub use openai::OpenAiCompatible;

use async_trait::async_trait;
use router_core::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProviderCapabilities {
    pub streaming: bool,
    pub tools: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    System(String),
    User(String),
    Assistant {
        text: String,
        /// Reasoning some models require to be sent back with tool results.
        reasoning: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    ToolResult {
        call_id: String,
        content: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON produced by the model; it may be malformed.
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: Cow<'static, str>,
    /// JSON Schema of the arguments.
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatResponse {
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// The reply was cut off by a length limit.
    pub truncated: bool,
    /// The provider's content filter stopped the reply.
    pub filtered: bool,
    pub usage: Usage,
    /// Charge stated by the provider for this request, if it states one.
    pub reported_cost_usd: Option<f64>,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("environment variable {0} is not set")]
    MissingKey(String),
    #[error("the provider rejected the credentials (HTTP {0})")]
    Unauthorized(u16),
    #[error("the provider returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("the account's credit or quota is used up: {0}")]
    Quota(String),
    #[error("the provider asks to wait {0} seconds before the next request")]
    RateLimited(u64),
    /// Part of a reply arrived, or nothing in time. It may have been charged.
    #[error("the reply was interrupted: {0}")]
    Interrupted(String),
    #[error("could not reach the provider: {0}")]
    Network(String),
    #[error("the provider's reply could not be understood: {0}")]
    Protocol(String),
    #[error("this provider is configured without tool support")]
    ToolsUnsupported,
    #[error("cancelled")]
    Cancelled,
}

/// Receives text while a reply is being generated.
pub type OnText<'a> = dyn Fn(&str) + Send + Sync + 'a;

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn capabilities(&self) -> ProviderCapabilities;

    /// Performs one completion. `on_text` receives text as it arrives, or all
    /// at once when the provider does not stream.
    async fn complete(
        &self,
        request: &ChatRequest<'_>,
        on_text: &OnText<'_>,
        cancel: &CancellationToken,
    ) -> Result<ChatResponse, ProviderError>;

    /// Lists model identifiers. Also serves as a connectivity check.
    async fn models(&self) -> Result<Vec<String>, ProviderError>;
}
