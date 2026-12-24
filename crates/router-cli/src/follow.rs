//! Prints a run's events as they are stored.

use crate::render;
use router_core::{Event, EventKind};
use router_store::Store;
use std::{io::Write, time::Duration};
use uuid::Uuid;

pub struct Follower<'a> {
    store: &'a Store,
    run: Uuid,
    pub cursor: i64,
    json: bool,
    /// The cursor is in the middle of a line of streamed text.
    mid_line: bool,
}

impl<'a> Follower<'a> {
    pub fn new(store: &'a Store, run: Uuid, cursor: i64, json: bool) -> Self {
        Self {
            store,
            run,
            cursor,
            json,
            mid_line: false,
        }
    }

    /// Prints everything stored since the last call.
    pub async fn catch_up(&mut self) -> Result<(), router_store::StoreError> {
        loop {
            let events = self
                .store
                .events_after(self.cursor, Some(self.run), 500)
                .await?;
            if events.is_empty() {
                return Ok(());
            }
            for event in events {
                self.cursor = event.id;
                self.print(&event);
            }
            let _ = std::io::stdout().flush();
        }
    }

    /// Follows until `done` completes and all of its events are printed.
    pub async fn until<T>(
        &mut self,
        done: impl Future<Output = T>,
    ) -> Result<T, router_store::StoreError> {
        tokio::pin!(done);
        loop {
            tokio::select! {
                result = &mut done => {
                    self.catch_up().await?;
                    self.end_line();
                    return Ok(result);
                }
                () = tokio::time::sleep(Duration::from_millis(200)) => self.catch_up().await?,
            }
        }
    }

    fn print(&mut self, event: &Event) {
        if self.json {
            if let Ok(line) = serde_json::to_string(event) {
                println!("{line}");
            }
        } else if let EventKind::AgentText { text, .. } = &event.kind {
            let text = render::clean(text);
            print!("{text}");
            self.mid_line = !text.ends_with('\n');
        } else if let Some(line) = render::event(&event.kind) {
            self.end_line();
            println!("{line}");
        }
    }

    fn end_line(&mut self) {
        if std::mem::take(&mut self.mid_line) {
            println!();
        }
    }
}
