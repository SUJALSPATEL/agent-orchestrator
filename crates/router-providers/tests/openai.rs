//! Runs the client against a real HTTP server on this machine.

use axum::{
    Router,
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_TYPE, RETRY_AFTER},
    },
    response::{IntoResponse, Response},
    routing::{get, post},
};
use router_core::config::{Config, ProviderConfig};
use router_providers::*;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

type Reply = (u16, &'static str, String);
/// A content type starting with this sets `Retry-After` instead.
const WAIT: &str = "wait ";

#[derive(Clone, Default)]
struct Server {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn chat(State(server): State<Server>, headers: HeaderMap, body: String) -> Response {
    server
        .seen
        .lock()
        .unwrap()
        .push((headers, serde_json::from_str(&body).unwrap()));
    let (status, kind, text) = server
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .expect("unexpected request");
    let header = match kind.strip_prefix(WAIT) {
        Some(value) => (RETRY_AFTER, value),
        None => (CONTENT_TYPE, kind),
    };
    (StatusCode::from_u16(status).unwrap(), [header], text).into_response()
}

async fn start(
    replies: Vec<Reply>,
    change: impl FnOnce(&mut ProviderConfig),
) -> (Server, OpenAiCompatible) {
    let server = Server {
        replies: Arc::new(Mutex::new(replies.into())),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route(
            "/v1/models",
            get(|| async { axum::Json(json!({"data": [{"id": "m1"}, {"id": "m2"}]})) }),
        )
        .with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let toml = format!("[providers.p]\nbase_url = \"{url}\"");
    let mut config = Config::load(&[("t".into(), toml)])
        .unwrap()
        .providers
        .remove("p")
        .unwrap();
    change(&mut config);
    let client = OpenAiCompatible::with_key(config, Some("test-key".into())).unwrap();
    (server, client.with_backoff(Duration::from_millis(1)))
}

fn sse(chunks: &[Value]) -> Reply {
    let mut text: String = chunks
        .iter()
        .map(|c| format!("data: {c}\r\n\r\n"))
        .collect();
    text.push_str(": comment\n\ndata: [DONE]\n\n");
    (200, "text/event-stream; charset=utf-8", text)
}

fn tools() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "read",
        description: "d".into(),
        parameters: json!({"type": "object"}),
    }]
}

async fn ask(
    client: &OpenAiCompatible,
    tools: &[ToolSpec],
) -> (Result<ChatResponse, ProviderError>, String) {
    let streamed = Mutex::new(String::new());
    let messages = [Message::User("hi".into())];
    let request = ChatRequest {
        model: "m1",
        messages: &messages,
        tools,
    };
    let on_text = |t: &str| streamed.lock().unwrap().push_str(t);
    let result = client
        .complete(&request, &on_text, &CancellationToken::new())
        .await;
    (result, streamed.into_inner().unwrap())
}

#[tokio::test]
async fn assembles_streamed_text_tool_calls_and_usage() {
    let (server, client) = start(
        vec![sse(&[
            json!({"choices": [{"delta": {"content": "Hé"}}]}),
            json!({"choices": [{"delta": {"content": "llo", "tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read", "arguments": "{\"pa"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "th\":1}"}}]}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 4, "prompt_tokens_details": {"cached_tokens": 3}, "cost": 0.25}}),
        ])],
        |c| { c.extra_body.insert("temperature".into(), json!(0)); },
    )
    .await;
    let (reply, streamed) = ask(&client, &tools()).await;
    let reply = reply.unwrap();
    assert_eq!((reply.text.as_str(), streamed.as_str()), ("Héllo", "Héllo"));
    assert_eq!(
        reply.tool_calls,
        [ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: "{\"path\":1}".into()
        }]
    );
    assert_eq!(
        (reply.usage.input_tokens, reply.usage.cached_tokens),
        (Some(9), Some(3))
    );
    assert_eq!(reply.reported_cost_usd, Some(0.25));
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen[0].0["authorization"], "Bearer test-key");
    assert_eq!(
        (&seen[0].1["temperature"], &seen[0].1["stream"]),
        (&json!(0), &json!(true))
    );
}

#[tokio::test]
async fn works_without_streaming_and_retries_temporary_failures() {
    let whole = json!({"choices": [{"message": {"content": "ok"}, "finish_reason": "length"}]});
    let (server, client) = start(
        vec![
            (
                429,
                "application/json",
                r#"{"error":{"message":"slow down"}}"#.into(),
            ),
            (503, "text/plain", String::new()),
            (200, "application/json", whole.to_string()),
        ],
        |c| c.streaming = false,
    )
    .await;
    let reply = ask(&client, &[]).await.0.unwrap();
    assert!(reply.text == "ok" && reply.truncated && reply.reported_cost_usd.is_none());
    assert_eq!(server.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn permanent_failures_are_reported_once_and_clearly() {
    let (server, client) = start(
        vec![
            (
                400,
                "application/json",
                r#"{"error":{"message":"bad model"}}"#.into(),
            ),
            (401, "application/json", "{}".into()),
        ],
        |_| {},
    )
    .await;
    assert!(
        ask(&client, &[])
            .await
            .0
            .unwrap_err()
            .to_string()
            .contains("bad model")
    );
    assert!(matches!(
        ask(&client, &[]).await.0,
        Err(ProviderError::Unauthorized(401))
    ));
    assert_eq!(server.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn an_interrupted_stream_is_an_error_not_a_short_answer() {
    let cut = format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {"content": "half"}}]})
    );
    let (_server, client) = start(vec![(200, "text/event-stream", cut)], |_| {}).await;
    assert!(matches!(
        ask(&client, &[]).await.0,
        Err(ProviderError::Interrupted(_))
    ));
}

#[tokio::test]
async fn waits_as_told_and_does_not_retry_what_cannot_succeed() {
    let ok = json!({"choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]});
    let (server, client) = start(
        vec![
            (429, "wait 3600", String::new()),
            (429, "wait Fri, 31 Dec 2100 23:59:59 GMT", String::new()),
            (402, "text/plain", "Insufficient Balance".into()),
            (
                429,
                "application/json",
                r#"{"error":{"message":"pay first","code":"insufficient_quota"}}"#.into(),
            ),
            // A date in the past means now.
            (429, "wait Wed, 21 Oct 2015 07:28:00 GMT", String::new()),
            (200, "application/json", ok.to_string()),
        ],
        |c| c.streaming = false,
    )
    .await;
    let next = async || ask(&client, &[]).await.0;
    assert!(matches!(
        next().await,
        Err(ProviderError::RateLimited(3600))
    ));
    assert!(matches!(next().await, Err(ProviderError::RateLimited(_))));
    assert!(matches!(next().await, Err(ProviderError::Quota(_))));
    assert!(matches!(next().await, Err(ProviderError::Quota(m)) if m == "pay first"));
    assert_eq!(server.seen.lock().unwrap().len(), 4);
    assert_eq!(next().await.unwrap().text, "ok");
}

#[tokio::test]
async fn unsupported_tools_fail_before_sending_and_models_are_listed() {
    let (server, client) = start(vec![], |c| c.tools = false).await;
    assert!(matches!(
        ask(&client, &tools()).await.0,
        Err(ProviderError::ToolsUnsupported)
    ));
    assert!(server.seen.lock().unwrap().is_empty());
    assert_eq!(client.models().await.unwrap(), ["m1", "m2"]);
}
