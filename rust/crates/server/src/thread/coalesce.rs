//! Folds a running record's updates into the newest one. Each update holds the
//! whole record, so a reader misses nothing by skipping to the last.

use std::collections::HashMap;
use std::sync::Arc;

use super::store::text;
use crate::events::{Event, Events, limits};

/// What an update that later ones replace is an update of. None for an event
/// that goes out as it is, with everything held before it.
fn held_key(event: &Event) -> Option<String> {
    let payload = &event.item["event"]["payload"];
    let of_kind = match event.kind() {
        "message.updated" => {
            if payload["role"] != "assistant" || payload["streaming"] != true {
                return None;
            }
            ""
        }
        "turn-item.updated" if payload["status"] == "running" => match text(&payload["type"]) {
            "assistant_message" | "reasoning" if payload["streaming"] != true => return None,
            kind @ ("assistant_message" | "reasoning" | "command_execution" | "file_change"
            | "file_search" | "web_search" | "dynamic_tool") => kind,
            _ => return None,
        },
        _ => return None,
    };
    let run = text(&event.item["event"]["runId"]);
    let id = text(&payload["id"]);
    Some(format!("{run}\0{}\0{of_kind}\0{id}", event.kind()))
}

#[derive(Default)]
pub(crate) struct Coalescer {
    pending: Events,
    /// Where in the log the newest update of each record is.
    latest: HashMap<String, i64>,
    /// The record each type of event last updated.
    current: HashMap<String, String>,
}

pub(crate) struct Added {
    pub superseded: Option<Arc<Event>>,
    /// Whether it may wait for a newer update.
    pub is_held: bool,
}

impl Coalescer {
    pub fn add(&mut self, event: Arc<Event>) -> Added {
        let Some(key) = held_key(&event) else {
            self.pending.push(event);
            self.latest.clear();
            self.current.clear();
            return Added {
                superseded: None,
                is_held: false,
            };
        };
        // A client that pages refuses items it has not seen below its newest
        // one, so an update never moves past another record's of its type.
        if self
            .current
            .get(event.kind())
            .is_some_and(|current| *current != key)
        {
            self.latest.clear();
        }
        self.current.insert(event.kind().to_owned(), key.clone());
        let superseded = self
            .latest
            .insert(key, event.sequence)
            .and_then(|previous| {
                let at = self
                    .pending
                    .iter()
                    .position(|held| held.sequence == previous)?;
                Some(self.pending.remove(at))
            });
        self.pending.push(event);
        Added {
            superseded,
            is_held: self.pending.len() < limits().pending_updates,
        }
    }

    pub fn take(&mut self) -> Events {
        self.latest.clear();
        self.current.clear();
        std::mem::take(&mut self.pending)
    }
}

/// The same for events read back from the log at once.
pub(crate) fn coalesce(events: Events) -> Events {
    let mut coalescer = Coalescer::default();
    for event in events {
        coalescer.add(event);
    }
    coalescer.take()
}
