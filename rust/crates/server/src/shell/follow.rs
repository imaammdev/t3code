//! What a shell's stream sends after its opening: the rows that changed, in the
//! forms its client asked for.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::changes::{Change, Changed, owed};
use super::store::Current;
use super::{Object, ReadError, ShellStore, Subscription, trim, wire};
use crate::auth::{EpochMillis, now_millis};
use crate::events::limits;
use crate::identities::Found;

/// Where a client's walk from a row goes next: its parent, or nowhere once the
/// row is one that lists show.
fn next_in_walk(thread: &Object) -> Option<String> {
    (!is_listed(thread))
        .then(|| {
            thread["lineage"]["parentThreadId"]
                .as_str()
                .map(str::to_owned)
        })
        .flatten()
}

fn is_listed(thread: &Object) -> bool {
    let lineage = &thread["lineage"];
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && lineage["workflowStep"] != true
}

fn id_of(thread: &Object) -> &str {
    thread["id"].as_str().unwrap_or_default()
}

/// A snapshot without idle rows leaves out ancestors that a child needs once it
/// wakes. This knows which rows a client holds, and when it needs a new one.
#[derive(Default)]
struct Chains {
    held: HashMap<String, Option<String>>,
    /// Whether `held` is every row the client holds, as after a snapshot.
    complete: bool,
    /// Ancestors the last snapshot did not hold either: archived or deleted.
    absent: HashSet<String>,
}

impl Chains {
    /// The first row the walk up from a live child does not find.
    fn missing(&self, thread: &Object) -> Option<String> {
        if is_listed(thread) || !trim::is_live(thread) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut at = next_in_walk(thread)?;
        while seen.insert(at.clone()) {
            match self.held.get(&at) {
                None => return Some(at),
                Some(None) => return None,
                Some(Some(next)) => at = next.clone(),
            }
        }
        None
    }

    fn hold(&mut self, snapshot: &Object) {
        let threads = || {
            let threads = snapshot["threads"].as_array().into_iter().flatten();
            threads.filter_map(Value::as_object)
        };
        self.held = threads()
            .map(|thread| (id_of(thread).to_owned(), next_in_walk(thread)))
            .collect();
        self.complete = true;
        self.absent = threads()
            .filter_map(|thread| self.missing(thread))
            .collect();
    }

    /// Whether a changed row needs a snapshot before it.
    fn needs_snapshot(&self, thread: &Object) -> bool {
        self.missing(thread).is_some_and(|missing| {
            !self.absent.contains(&missing)
                && (self.complete || thread["lineage"]["rootThreadId"] != *missing)
        })
    }
}

struct Sent {
    thread: Object,
    at: EpochMillis,
    /// Grows with each row sent, so the least is the oldest.
    turn: u64,
}

/// The rows a client was last sent, to tell what changed in them.
#[derive(Default)]
struct SentRows {
    rows: HashMap<String, Sent>,
    turn: u64,
    most: usize,
}

impl SentRows {
    fn keep(&mut self, thread: Object, at: EpochMillis) {
        self.turn += 1;
        let turn = self.turn;
        self.rows
            .insert(id_of(&thread).to_owned(), Sent { thread, at, turn });
        if self.rows.len() > self.most
            && let Some(oldest) = self
                .rows
                .iter()
                .min_by_key(|(_, sent)| sent.turn)
                .map(|(id, _)| id.clone())
        {
            self.rows.remove(&oldest);
        }
    }
}

/// The fields that differ, or None when only the whole row can say how: a field
/// is gone, or too many changed.
fn patch(previous: &Object, next: &Object) -> Option<Object> {
    if previous.keys().any(|key| !next.contains_key(key)) {
        return None;
    }
    let changed: Object = next
        .iter()
        .filter(|(key, value)| key.as_str() != "id" && previous.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (changed.len() <= limits().patch_fields).then_some(changed)
}

fn is_only_newer(previous: &Object, next: &Object) -> bool {
    previous.len() == next.len()
        && previous
            .iter()
            .all(|(key, value)| key == "updatedAt" || next.get(key) == Some(value))
}

/// The folders among these that a project without a repository is in, or none.
fn without_identity(snapshot: &Object, roots: Vec<String>) -> Vec<String> {
    let projects = snapshot["projects"].as_array();
    let is_named = |root: &String| {
        let mut here = projects
            .into_iter()
            .flatten()
            .filter(|project| project["workspaceRoot"] == **root)
            .peekable();
        here.peek().is_some() && here.all(|project| !project["repositoryIdentity"].is_null())
    };
    roots.into_iter().filter(|root| !is_named(root)).collect()
}

pub(super) struct Follower {
    store: Arc<ShellStore>,
    pub subscription: Subscription,
    pub subagents: HashSet<String>,
    /// Changes up to here are in what the client was sent first.
    pub through: i64,
    /// Changes up to here are in the last snapshot.
    covered: i64,
    chains: Option<Chains>,
    sent: SentRows,
    /// The projects of each folder as the client was last told of its repository.
    told: HashMap<String, Vec<Value>>,
}

impl Follower {
    pub fn new(store: Arc<ShellStore>, subscription: Subscription) -> Self {
        let trims = subscription.trims;
        Self {
            chains: (trims.idle_subagents || trims.older_settled).then(Chains::default),
            sent: SentRows {
                most: match subscription.deltas {
                    true => limits().tracked_threads,
                    false => usize::MAX,
                },
                ..SentRows::default()
            },
            store,
            subscription,
            subagents: HashSet::new(),
            through: -1,
            covered: -1,
            told: HashMap::new(),
        }
    }

    /// Reads the shell again and sends all of it.
    pub fn snapshot(&mut self) -> Result<Value, ReadError> {
        let (snapshot, _) = self.store.snapshot_and_resolved(self.subscription.trims)?;
        self.whole(snapshot)
    }

    /// The first snapshot, and one that names the folders without a repository,
    /// where a client may still show one it kept.
    pub fn first_snapshot(&mut self) -> Result<Vec<Value>, ReadError> {
        let (snapshot, resolved) = self.store.snapshot_and_resolved(self.subscription.trims)?;
        let mut projects = snapshot.clone();
        for list in ["threads", "archivedThreads"] {
            projects.insert(list.into(), json!([]));
        }
        let mut items = vec![self.whole(snapshot)?];
        let unnamed = without_identity(&projects, resolved);
        items.extend(self.repositories(projects, unnamed));
        Ok(items)
    }

    /// The repositories a client that returns may not know of.
    pub fn known_repositories(&mut self, sequence: i64) -> Result<Option<Value>, ReadError> {
        let (projects, mut resolved) = self.store.only_projects(sequence)?;
        let known = &self.subscription.known_identities;
        if known.as_ref() == Some(&super::project_identities_digest(&projects)) {
            resolved = without_identity(&projects, resolved);
        }
        Ok(self.repositories(projects, resolved))
    }

    /// The repositories git has just told.
    pub fn found(&mut self, found: Vec<Found>) -> Result<Option<Value>, ReadError> {
        let mut roots: Vec<String> = Vec::new();
        let mut identities = HashMap::new();
        for Found { root, identity } in found {
            if !roots.contains(&root) {
                roots.push(root.clone());
            }
            identities.insert(root, identity);
        }
        let projects = self.store.projects_of(&identities)?;
        Ok(self.repositories(projects, roots))
    }

    /// A snapshot of only the projects in these folders, unless the client was
    /// last sent the same.
    fn repositories(&mut self, mut snapshot: Object, roots: Vec<String>) -> Option<Value> {
        let mut unique: Vec<String> = Vec::new();
        for root in roots {
            if !unique.contains(&root) {
                unique.push(root);
            }
        }
        if unique.is_empty() {
            return None;
        }
        let Some(Value::Array(mut projects)) = snapshot.shift_remove("projects") else {
            return None;
        };
        projects.retain(|project| unique.iter().any(|root| project["workspaceRoot"] == **root));
        let mut changed = false;
        for root in &unique {
            let of_root = projects.iter().filter(|one| one["workspaceRoot"] == **root);
            let of_root: Vec<Value> = of_root.cloned().collect();
            if self.told.get(root) != Some(&of_root) {
                changed = true;
                self.told.insert(root.clone(), of_root);
            }
        }
        if !changed {
            return None;
        }
        snapshot.insert("projects".into(), projects.into());
        let options = self.subscription.options;
        let (snapshot, ids) = wire::shorten(snapshot, options);
        let mut item = Object::new();
        item.insert("kind".into(), "snapshot".into());
        item.insert("snapshot".into(), snapshot.into());
        item.insert("resolvedRepositoryIdentityRoots".into(), unique.into());
        wire::mark(&mut item, ids, options);
        Some(item.into())
    }

    fn whole(&mut self, snapshot: Object) -> Result<Value, ReadError> {
        self.told.clear();
        self.subagents = self.store.active_subagents()?;
        self.covered = snapshot["snapshotSequence"].as_i64().unwrap_or(0);
        if let Some(chains) = &mut self.chains {
            chains.hold(&snapshot);
        }
        self.sent.rows.clear();
        if self.subscription.deltas {
            let now = now_millis();
            for thread in snapshot["threads"].as_array().into_iter().flatten() {
                if let Value::Object(thread) = thread {
                    self.sent.keep(thread.clone(), now);
                }
            }
        }
        let (snapshot, ids) = wire::shorten(snapshot, self.subscription.options);
        let mut item = Object::new();
        item.insert("kind".into(), "snapshot".into());
        item.insert("snapshot".into(), snapshot.into());
        wire::mark(&mut item, ids, self.subscription.options);
        Ok(item.into())
    }

    pub fn covered(&self) -> i64 {
        self.covered
    }

    /// The items to send for changes the client has not been told of.
    pub fn items(&mut self, changes: &[Change]) -> Result<Vec<Value>, ReadError> {
        let owed = owed(changes, self.through, &mut self.subagents);
        self.rows(owed)
    }

    pub fn rows(&mut self, owed: Vec<Changed>) -> Result<Vec<Value>, ReadError> {
        if owed.is_empty() {
            return Ok(Vec::new());
        }
        let mut current = self.store.current(&owed)?;
        let now = now_millis();
        let mut items = Vec::new();
        for change in owed {
            if self.chains.is_some() && change.sequence <= self.covered {
                continue;
            }
            match change.project {
                true => items.push(self.project(&change, &mut current)),
                false => self.thread(&change, &mut current, now, &mut items)?,
            }
        }
        Ok(items)
    }

    fn project(&mut self, change: &Changed, current: &mut Current) -> Value {
        self.told.clear();
        let project = match change.deleted {
            true => None,
            false => current.projects.remove(&change.id),
        };
        let Some(Value::Object(project)) = project else {
            return json!({
                "kind": "project.removed",
                "sequence": change.sequence,
                "projectId": change.id,
            });
        };
        let options = self.subscription.options;
        let mut item = Object::new();
        item.insert("kind".into(), "project.updated".into());
        item.insert("sequence".into(), change.sequence.into());
        let project = match options.compact {
            true => wire::compact_project(project),
            false => project,
        };
        item.insert("project".into(), project.into());
        wire::mark(&mut item, Vec::new(), options);
        item.into()
    }

    fn thread(
        &mut self,
        change: &Changed,
        current: &mut Current,
        now: EpochMillis,
        items: &mut Vec<Value>,
    ) -> Result<(), ReadError> {
        let Some(thread) = current.threads.remove(&change.id) else {
            if let Some(chains) = &mut self.chains {
                chains.held.remove(&change.id);
            }
            self.sent.rows.remove(&change.id);
            let mut item = json!({
                "kind": "thread.removed",
                "sequence": change.sequence,
                "location": "active",
                "threadId": change.id,
            });
            if !current.archived.contains(&change.id) {
                item["deleted"] = true.into();
            }
            items.push(item);
            return Ok(());
        };
        if self
            .chains
            .as_ref()
            .is_some_and(|chains| chains.needs_snapshot(&thread))
        {
            items.push(self.snapshot()?);
            if change.sequence <= self.covered {
                return Ok(());
            }
        }
        if let Some(chains) = &mut self.chains {
            chains.held.insert(change.id.clone(), next_in_walk(&thread));
        }
        items.extend(self.row(change, thread, now));
        Ok(())
    }

    fn row(&mut self, change: &Changed, thread: Object, now: EpochMillis) -> Option<Value> {
        let deltas = self.subscription.deltas;
        if let Some(previous) = self.sent.rows.get(&change.id) {
            let is_recent = !change.acknowledges && now - previous.at < limits().resend_ms;
            // Sent again after a while even so, or a client's cursor falls behind.
            if is_recent && is_only_newer(&previous.thread, &thread) {
                return None;
            }
            if deltas && let Some(patch) = patch(&previous.thread, &thread) {
                self.sent.keep(thread, now);
                return Some(match patch.is_empty() {
                    true => json!({ "kind": "cursor", "sequence": change.sequence }),
                    false => json!({
                        "kind": "thread.patched",
                        "sequence": change.sequence,
                        "location": "active",
                        "threadId": change.id,
                        "patch": patch,
                    }),
                });
            }
        }
        let options = self.subscription.options;
        let mut item = Object::new();
        item.insert("kind".into(), "thread.updated".into());
        item.insert("sequence".into(), change.sequence.into());
        item.insert("location".into(), "active".into());
        self.sent.keep(thread.clone(), now);
        let row = match options.compact {
            true => wire::compact_thread(thread),
            false => thread,
        };
        item.insert("thread".into(), row.into());
        wire::mark(&mut item, Vec::new(), options);
        Some(item.into())
    }
}
