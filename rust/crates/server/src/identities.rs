//! The repository of every project, found in the background: a project is shown
//! at once, and its repository once git has said which it is.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::broadcast;

use crate::vcs::identity::{Resolver, Unavailable};

const FRESH_FOR: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(5);
const RETRY_AT_MOST: Duration = Duration::from_secs(15 * 60);
const WORKERS: usize = 4;
const MOST: usize = 512;

/// What is known of a folder's repository now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Known {
    pub identity: Value,
    /// Whether git has answered, so that no identity means no repository.
    pub resolved: bool,
}

/// Git answered for a folder.
#[derive(Clone, Debug)]
pub struct Found {
    pub root: String,
    pub identity: Value,
}

struct Lookup {
    /// Nothing when git did not answer.
    identity: Option<Value>,
    until: Instant,
}

#[derive(Default)]
struct State {
    lookups: HashMap<String, Lookup>,
    /// Outlives a lookup, so that a folder keeps its last repository meanwhile.
    last: HashMap<String, Value>,
    failures: HashMap<String, u32>,
    /// Grows when a folder is forgotten, so a lookup from before does not count.
    turns: HashMap<String, u64>,
    queue: VecDeque<String>,
    pending: HashSet<String>,
    workers: usize,
}

impl State {
    fn is_fresh(&self, root: &str) -> bool {
        let now = Instant::now();
        self.lookups
            .get(root)
            .is_some_and(|lookup| now < lookup.until)
    }

    fn keep(&mut self, root: &str, found: Result<Value, Unavailable>, turn: u64) {
        if self.turns.get(root).copied().unwrap_or(0) != turn {
            return;
        }
        let time = match &found {
            Ok(_) => {
                self.failures.remove(root);
                FRESH_FOR
            }
            Err(_) => {
                let failures = self.failures.entry(root.to_owned()).or_insert(0);
                let wait = RETRY_AFTER * 2_u32.pow((*failures).min(10));
                *failures += 1;
                wait.min(RETRY_AT_MOST)
            }
        };
        if let Ok(identity) = &found {
            match identity.is_null() {
                true => self.last.remove(root),
                false => self.last.insert(root.to_owned(), identity.clone()),
            };
        }
        if self.lookups.len() >= MOST {
            let now = Instant::now();
            self.lookups.retain(|_, lookup| now < lookup.until);
        }
        let lookup = Lookup {
            identity: found.ok(),
            until: Instant::now() + time,
        };
        self.lookups.insert(root.to_owned(), lookup);
    }
}

pub struct Identities {
    resolver: Resolver,
    state: Mutex<State>,
    found: broadcast::Sender<Found>,
}

impl Default for Identities {
    fn default() -> Self {
        Self {
            resolver: Resolver::default(),
            state: Mutex::default(),
            found: broadcast::channel(256).0,
        }
    }
}

impl Identities {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no panics while held")
    }

    pub fn follow(&self) -> broadcast::Receiver<Found> {
        self.found.subscribe()
    }

    /// What is known already.
    pub fn peek(&self, root: &str) -> Known {
        let state = self.state();
        let fresh = state.lookups.get(root).filter(|_| state.is_fresh(root));
        match fresh.and_then(|lookup| lookup.identity.clone()) {
            Some(identity) => Known {
                identity,
                resolved: true,
            },
            None => Known {
                identity: state.last.get(root).cloned().unwrap_or_default(),
                resolved: false,
            },
        }
    }

    /// What is known already, and has it looked up again when that is old.
    pub fn available(self: &Arc<Self>, root: &str) -> Known {
        let known = self.peek(root);
        self.request(root);
        known
    }

    pub fn request(self: &Arc<Self>, root: &str) {
        let mut state = self.state();
        if state.is_fresh(root) || state.pending.len() >= MOST {
            return;
        }
        if !state.pending.insert(root.to_owned()) {
            return;
        }
        state.queue.push_back(root.to_owned());
        if state.workers < WORKERS {
            state.workers += 1;
            let identities = self.clone();
            std::thread::spawn(move || identities.work());
        }
    }

    /// Looks up what is queued, and ends when nothing is.
    fn work(&self) {
        loop {
            let root = {
                let mut state = self.state();
                match state.queue.pop_front() {
                    Some(root) => root,
                    None => {
                        state.workers -= 1;
                        return;
                    }
                }
            };
            self.look_up(&root);
            self.state().pending.remove(&root);
        }
    }

    fn look_up(&self, root: &str) {
        let turn = self.state().turns.get(root).copied().unwrap_or(0);
        let found = self.resolver.resolve(root, false);
        let found = found.map(Option::unwrap_or_default);
        let identity = found.as_ref().ok().cloned();
        self.state().keep(root, found, turn);
        if let Some(identity) = identity {
            // Nobody may be listening.
            let _ = self.found.send(Found {
                root: root.to_owned(),
                identity,
            });
        }
    }

    /// Forgets folders whose repository may have changed.
    pub fn forget(&self, roots: &[&str]) {
        let mut state = self.state();
        for root in roots {
            *state.turns.entry((*root).to_owned()).or_insert(0) += 1;
            state.lookups.remove(*root);
            state.last.remove(*root);
            state.failures.remove(*root);
        }
    }

    /// Asks git now, and tells clients unless there is still no repository.
    pub fn refresh(&self, root: &str) {
        if matches!(self.resolver.resolve(root, true), Ok(Some(_))) {
            self.look_up(root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_looked_up_once_and_told_of() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().to_str().unwrap();
        let identities = Arc::new(Identities::default());
        let mut found = identities.follow();
        assert_eq!(identities.available(root), Known::default());
        assert_eq!(found.blocking_recv().unwrap().root, root);
        assert!(identities.available(root).resolved);
        assert!(found.try_recv().is_err());

        identities.forget(&[root]);
        assert!(!identities.available(root).resolved);
        assert_eq!(found.blocking_recv().unwrap().identity, Value::Null);
    }
}
