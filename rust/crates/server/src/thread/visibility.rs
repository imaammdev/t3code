//! Which of a thread's items its timeline shows, ported from the original's
//! `orchestrationV2Timeline.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::store::{Projection, Shown, text};

pub struct Visibility<'a> {
    rolled_back: HashSet<&'a str>,
    /// Runs that never received their queued input.
    held: HashSet<&'a str>,
    superseded: HashMap<&'a str, HashSet<&'a str>>,
    interrupted: HashSet<&'a str>,
}

impl<'a> Visibility<'a> {
    pub fn new(
        runs: impl Iterator<Item = &'a Value>,
        attempts: &'a [Value],
        items: impl Iterator<Item = &'a Value>,
    ) -> Self {
        let (mut rolled_back, mut held) = (HashSet::new(), HashSet::new());
        for run in runs {
            let id = text(&run["id"]);
            if run["status"] == "rolled_back" {
                rolled_back.insert(id);
            } else if run["status"] == "queued"
                || (run["status"] == "cancelled" && run["startedAt"].is_null())
            {
                held.insert(id);
            }
        }
        let mut superseded: HashMap<&str, HashSet<&str>> = HashMap::new();
        for attempt in attempts.iter().filter(|one| one["status"] == "superseded") {
            superseded
                .entry(text(&attempt["runId"]))
                .or_default()
                .insert(text(&attempt["rootNodeId"]));
        }
        Self {
            rolled_back,
            held,
            superseded,
            interrupted: items
                .filter(|item| {
                    item["type"] == "run_interrupt_request" && item["status"] != "cancelled"
                })
                .map(|item| text(&item["runId"]))
                .collect(),
        }
    }

    pub fn shows(&self, item: &Value) -> bool {
        let Some(run) = item["runId"].as_str() else {
            return true;
        };
        let undelivered = self.held.contains(run)
            && item["type"] == "user_message"
            && item["inputIntent"] == "queued_turn";
        // A stop that only made way for a message is not shown as a stop.
        let replaced = item["type"] == "run_interrupt_result"
            && item["nodeId"].as_str().is_some_and(|node| {
                self.superseded
                    .get(run)
                    .is_some_and(|roots| roots.contains(node))
            })
            && !self.interrupted.contains(run);
        !self.rolled_back.contains(run) && !undelivered && !replaced
    }
}

/// The rows a fork shows of its source: what the source itself inherited, then
/// its own up to the run the fork left at.
pub fn inherited(source: &Projection, run: &str, members: &[String]) -> Vec<Shown> {
    let runs = source.list("runs");
    let Some(last) = runs.iter().find(|one| one["id"] == run) else {
        return Vec::new();
    };
    let last = last["ordinal"].as_i64();
    let ordinals: HashMap<&str, Option<i64>> = runs
        .iter()
        .map(|run| (text(&run["id"]), run["ordinal"].as_i64()))
        .filter(|(id, _)| members.iter().any(|member| member == id))
        .collect();
    let cancelled: HashSet<&str> = source
        .list("attempts")
        .iter()
        .filter(|attempt| attempt["status"] == "cancelled")
        .map(|attempt| text(&attempt["runId"]))
        .collect();
    // Undoing a run after the fork was made takes nothing from the fork. What it
    // says of a prompt that never arrived still holds.
    let as_forked: Vec<Value> = runs
        .iter()
        .filter_map(|run| {
            let mut run = run.clone();
            if run["status"] == "rolled_back" {
                if !cancelled.contains(text(&run["id"])) {
                    return None;
                }
                run["status"] = "cancelled".into();
            }
            Some(run)
        })
        .collect();
    let visible = Visibility::new(
        as_forked.iter(),
        source.list("attempts"),
        source.own_items(),
    );
    let imported = source.thread["historyOrigin"] == "v1_import";
    let earlier = source.visible.iter().filter(|row| {
        let item = &source.items[row.item];
        item["threadId"] != source.thread["id"] || item["type"] == "fork"
    });
    let own = source.turn_items.iter().filter(|at| {
        let item = &source.items[**at];
        visible.shows(item)
            && match item["runId"].as_str() {
                None => imported,
                Some(run) => ordinals.get(run).is_some_and(|ordinal| *ordinal <= last),
            }
    });
    earlier
        .cloned()
        .chain(own.map(|at| {
            let item = &source.items[*at];
            Shown {
                visibility: "inherited",
                source_thread: text(&item["threadId"]).to_owned(),
                source_item: text(&item["id"]).to_owned(),
                item: *at,
                position: 0,
            }
        }))
        .collect()
}
