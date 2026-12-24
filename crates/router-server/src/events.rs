//! Live events. They are read from the database, so that runs driven by other
//! processes, such as a terminal, appear too.

use crate::{AppState, api::ApiError};
use axum::{
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use serde::Deserialize;
use std::time::Duration;
use uuid::Uuid;

const POLL: Duration = Duration::from_millis(250);
const BATCH: u32 = 200;

#[derive(Deserialize)]
pub(crate) struct Subscription {
    /// Send events after this one. Without it, only new events are sent.
    after: Option<i64>,
    run: Option<Uuid>,
}

pub(crate) async fn stream(
    State(state): State<AppState>,
    Query(subscription): Query<Subscription>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let cursor = match subscription.after {
        Some(after) => after,
        None => state.app.store.last_event_id().await?,
    };
    // The client offers this name along with the one carrying its token.
    Ok(upgrade
        .protocols(["router.v1"])
        .on_upgrade(move |socket| send(socket, state, subscription.run, cursor)))
}

async fn send(mut socket: WebSocket, state: AppState, run: Option<Uuid>, mut cursor: i64) {
    let mut poll = tokio::time::interval(POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = poll.tick() => {}
            message = socket.recv() => match message {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => continue,
            },
            () = state.shutdown.cancelled() => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
        loop {
            let events = match state.app.store.events_after(cursor, run, BATCH).await {
                Ok(events) => events,
                Err(error) => {
                    tracing::warn!(%error, "could not read events");
                    break;
                }
            };
            let complete = events.len() < BATCH as usize;
            for event in events {
                cursor = event.id;
                let Ok(text) = serde_json::to_string(&event) else {
                    continue;
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
            if complete {
                break;
            }
        }
    }
}
