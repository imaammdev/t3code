//! Rows a client asked to leave out: subagents with nothing going on, and
//! settled threads past the newest 25, which it is sent as counts instead.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::{Object, Trims};
use crate::auth::{from_iso, to_iso};

const NEWEST_SETTLED_KEPT: usize = 25;

/// One active thread as the original's light index query lists it.
struct Entry<'a> {
    id: &'a str,
    project_id: &'a str,
    parent: Option<&'a str>,
    root: &'a str,
    is_subagent: bool,
    is_side_chat: bool,
    is_workflow_step: bool,
    is_delegated: bool,
    settled_at: Option<i64>,
    is_pinned: bool,
    is_snoozed: bool,
    may_be_live: bool,
    has_remote_tasks: bool,
}

impl<'a> Entry<'a> {
    fn read(row: &'a Object) -> Self {
        let text = |key: &str| row[key].as_str();
        Self {
            id: text("thread_id").unwrap_or_default(),
            project_id: text("project_id").unwrap_or_default(),
            parent: text("parent_thread_id"),
            root: text("root_thread_id").unwrap_or_default(),
            is_subagent: text("relationship_to_parent") == Some("subagent"),
            is_side_chat: row["side_chat"] == 1,
            is_workflow_step: row["workflow_step"] == 1,
            is_delegated: text("delegated_from_environment_id").is_some()
                && text("delegated_from_thread_id").is_some(),
            settled_at: text("settled_at")
                .filter(|_| text("settled_override") == Some("settled"))
                .and_then(from_iso),
            is_pinned: text("pinned_at").is_some(),
            is_snoozed: text("snoozed_until").is_some(),
            may_be_live: row["may_be_live"] == 1,
            has_remote_tasks: row["has_remote_tasks"] == 1,
        }
    }

    /// Whether thread lists show it, counting workflow steps or not.
    fn is_listed(&self, with_steps: bool) -> bool {
        !self.is_subagent && !self.is_side_chat && (with_steps || !self.is_workflow_step)
    }

    fn is_older_settled(&self, cut: Option<i64>, with_steps: bool) -> bool {
        self.is_listed(with_steps)
            && !self.is_delegated
            && self
                .settled_at
                .is_some_and(|at| cut.is_some_and(|cut| at < cut))
    }
}

/// When the 25th newest settled thread settled. With fewer, the oldest one is
/// the cut, so nothing is older.
fn newest_settled_cut(index: &[Entry], with_steps: bool) -> Option<i64> {
    let mut times: Vec<i64> = index
        .iter()
        .filter(|entry| entry.is_listed(with_steps))
        .filter_map(|entry| entry.settled_at)
        .collect();
    times.sort_unstable_by(|a, b| b.cmp(a));
    times.get(NEWEST_SETTLED_KEPT - 1).or(times.last()).copied()
}

/// The subagents `keep` picks and every subagent above them, so a walk from a
/// kept child to the row that shows it never meets a gap.
fn subagent_chain<'a>(
    rows: &[(&'a str, Option<&'a str>, bool)],
    keep: impl Fn(usize) -> bool,
) -> HashSet<&'a str> {
    let by_id: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.0, index))
        .collect();
    let mut kept = HashSet::new();
    for start in 0..rows.len() {
        if !rows[start].2 || !keep(start) {
            continue;
        }
        let mut current = Some(start);
        while let Some((id, parent, true)) = current.map(|index| rows[index]) {
            if !kept.insert(id) {
                break;
            }
            current = parent.and_then(|parent| by_id.get(parent).copied());
        }
    }
    kept
}

/// Which threads to read, and what the final trim needs to know about the
/// ones that are not.
pub struct Selection {
    /// A superset of the rows that will be sent.
    pub ids: Vec<String>,
    remote_task_parents: HashSet<String>,
    nested_subagent_ancestors: HashSet<String>,
    older_settled_before: Option<i64>,
    older_settled_counts: Vec<(String, u64)>,
}

fn is_moved(id: &str) -> bool {
    id.starts_with("thread:import:")
}

pub fn select(index: &[Object], trims: Trims) -> Selection {
    let index: Vec<Entry> = index.iter().map(Entry::read).collect();
    let cut = newest_settled_cut(&index, false);
    let subagent_parents: HashSet<&str> = index
        .iter()
        .filter(|entry| entry.is_subagent)
        .filter_map(|entry| entry.parent)
        .collect();
    let mut counts: Vec<(String, u64)> = Vec::new();
    let mut nested = HashSet::new();
    for entry in &index {
        if entry.is_older_settled(cut, false) {
            match counts.iter_mut().find(|(id, _)| id == entry.project_id) {
                Some((_, count)) => *count += 1,
                None => counts.push((entry.project_id.to_owned(), 1)),
            }
        }
        if entry.is_subagent && subagent_parents.contains(entry.id) {
            nested.extend(entry.parent.map(str::to_owned));
            nested.insert(entry.root.to_owned());
        }
    }

    let rows: Vec<_> = index
        .iter()
        .map(|entry| (entry.id, entry.parent, entry.is_subagent))
        .collect();
    let kept_subagents = subagent_chain(&rows, |at| {
        !trims.idle_subagents || index[at].may_be_live || index[at].has_remote_tasks
    });
    let mut ancestors: HashSet<&str> = HashSet::new();
    for entry in &index {
        if (kept_subagents.contains(entry.id) || entry.is_side_chat) && !entry.is_listed(false) {
            ancestors.extend(entry.parent);
            ancestors.insert(entry.root);
        }
    }
    // Settled workflow steps are trimmed too, by a cut that counts them.
    let step_cut = newest_settled_cut(&index, true);
    let ids = index
        .iter()
        .filter(|entry| {
            if entry.is_subagent {
                return kept_subagents.contains(entry.id);
            }
            let cut = if entry.is_workflow_step {
                step_cut
            } else {
                cut
            };
            !trims.older_settled
                || !entry.is_older_settled(cut, true)
                || entry.is_pinned
                || is_moved(entry.id)
                || entry.is_snoozed
                || entry.may_be_live
                || entry.has_remote_tasks
                || ancestors.contains(entry.id)
                || nested.contains(entry.id)
        })
        .map(|entry| entry.id.to_owned())
        .collect();
    Selection {
        ids,
        remote_task_parents: index
            .iter()
            .filter(|entry| entry.has_remote_tasks)
            .map(|entry| entry.id.to_owned())
            .collect(),
        nested_subagent_ancestors: nested,
        older_settled_before: cut,
        older_settled_counts: counts,
    }
}

fn id_of(shell: &Object) -> &str {
    shell["id"].as_str().unwrap_or_default()
}

/// Whether anything is going on in a thread.
pub(super) fn is_live(shell: &Object) -> bool {
    !shell["activityRunStatus"].is_null()
        || matches!(
            shell["status"].as_str(),
            Some("queued" | "preparing" | "starting" | "running" | "waiting")
        )
        || !shell["pendingRuntimeRequest"].is_null()
        || shell["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
}

impl Selection {
    /// Drops the rows the client asked to leave out, returning the settled
    /// threads it is told about as counts.
    pub fn trim(
        &self,
        threads: &mut Vec<Object>,
        trims: Trims,
        sequence: i64,
        now: i64,
    ) -> Option<Value> {
        let is_subagent = |shell: &Object| shell["lineage"]["relationshipToParent"] == "subagent";
        if trims.idle_subagents {
            let rows: Vec<_> = threads
                .iter()
                .map(|shell| {
                    let parent = shell["lineage"]["parentThreadId"].as_str();
                    (id_of(shell), parent, is_subagent(shell))
                })
                .collect();
            let kept: HashSet<String> = subagent_chain(&rows, |at| {
                is_live(&threads[at]) || self.remote_task_parents.contains(id_of(&threads[at]))
            })
            .into_iter()
            .map(str::to_owned)
            .collect();
            threads.retain(|shell| !is_subagent(shell) || kept.contains(id_of(shell)));
        }
        if !trims.older_settled {
            return None;
        }
        let before = self.older_settled_before.unwrap_or(now);
        let is_listed = |shell: &Object| {
            let lineage = &shell["lineage"];
            !is_subagent(shell) && lineage["sideChat"] != true && lineage["workflowStep"] != true
        };
        let mut ancestors: HashSet<String> = HashSet::new();
        for shell in threads.iter().filter(|shell| !is_listed(shell)) {
            for key in ["parentThreadId", "rootThreadId"] {
                ancestors.extend(shell["lineage"][key].as_str().map(str::to_owned));
            }
        }
        let time = |shell: &Object, key: &str| {
            let text = shell.get(key).and_then(Value::as_str);
            text.and_then(from_iso)
        };
        threads.retain(|shell| {
            let id = id_of(shell);
            let older = is_listed(shell)
                && shell.get("delegatedFrom").is_none_or(Value::is_null)
                && shell["settledOverride"] == "settled"
                && time(shell, "settledAt").is_some_and(|at| at < before);
            !older
                || shell.get("pinnedAt").is_some_and(|at| !at.is_null())
                || is_moved(id)
                || time(shell, "snoozedUntil").is_some_and(|until| until > now)
                || is_live(shell)
                || ancestors.contains(id)
                || self.nested_subagent_ancestors.contains(id)
                || self.remote_task_parents.contains(id)
        });
        let counts: Vec<Value> = self
            .older_settled_counts
            .iter()
            .map(|(project, count)| json!({ "projectId": project, "count": count }))
            .collect();
        Some(json!({ "before": to_iso(before), "asOfSequence": sequence, "counts": counts }))
    }
}
