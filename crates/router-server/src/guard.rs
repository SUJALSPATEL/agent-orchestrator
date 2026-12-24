//! Who may talk to the server.

use crate::{AppState, api::ApiError};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

/// Refuses requests meant for another host (DNS rebinding) or sent by a page
/// from another origin, and adds protective headers to every response.
pub(crate) async fn local_only(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = if is_local(request.headers(), state.port) {
        next.run(request).await
    } else {
        ApiError::Forbidden("requests must come from this machine's own dashboard".into())
            .into_response()
    };
    let headers = response.headers_mut();
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
             connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Requires the session token, as a bearer token or, because browsers cannot
/// set headers on WebSockets, as a subprotocol.
pub(crate) async fn authenticate(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if has_token(request.headers(), &state.token) {
        next.run(request).await
    } else {
        ApiError::Unauthorized.into_response()
    }
}

fn text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn is_local(headers: &HeaderMap, port: u16) -> bool {
    let known = |host: &str| {
        ["127.0.0.1", "localhost"]
            .iter()
            .any(|name| host == format!("{name}:{port}"))
    };
    let origin = text(headers, header::ORIGIN);
    // A header that cannot be read must not pass for a missing one.
    let origin_ok = match headers.contains_key(header::ORIGIN) {
        false => true,
        true => origin
            .and_then(|o| o.strip_prefix("http://"))
            .is_some_and(known),
    };
    text(headers, header::HOST).is_some_and(known) && origin_ok
}

fn has_token(headers: &HeaderMap, token: &str) -> bool {
    let bearer = text(headers, header::AUTHORIZATION).and_then(|v| v.strip_prefix("Bearer "));
    let protocols = text(headers, header::SEC_WEBSOCKET_PROTOCOL).unwrap_or_default();
    let protocol = protocols
        .split(',')
        .find_map(|p| p.trim().strip_prefix("token."));
    [bearer, protocol]
        .into_iter()
        .flatten()
        .any(|given| same(given, token))
}

/// Compares without revealing where the first difference is.
fn same(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}
