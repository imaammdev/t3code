//! Hands each commit's events to the streams that follow it.
//!
//! A stream registers before it reads what it opens with, so nothing committed
//! meanwhile is missed; what the opening already shows is dropped by sequence.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::events::{Event, Events, limits};
use crate::shell::changes::{Change, ChangeLog, Pending};
use crate::thread::coalesce::Coalescer;

/// A reader fell so far behind that holding more for it would cost too much.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Overflow;

impl fmt::Display for Overflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The live event buffer is full. Resume from the last received sequence.")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn window() -> Duration {
    Duration::from_millis(limits().window_ms)
}

#[derive(Default)]
struct ShellState {
    pending: Pending,
    /// Events since the last batch, counted before they were folded.
    events: usize,
    overflowed: bool,
}

/// What a shell stream has yet to send.
#[derive(Default)]
pub(crate) struct ShellInbox {
    state: Mutex<ShellState>,
    arrived: Notify,
}

impl ShellInbox {
    fn offer(&self, event: &Event) {
        let mut state = lock(&self.state);
        if state.overflowed {
            return;
        }
        state.pending.add(event);
        state.events += 1;
        state.overflowed = state.pending.len() > limits().buffered_items;
        drop(state);
        self.arrived.notify_one();
    }

    /// The next changes, gathered for a moment so that a burst is one read.
    pub async fn next(&self) -> Result<Vec<Change>, Overflow> {
        loop {
            {
                let state = lock(&self.state);
                if state.overflowed {
                    return Err(Overflow);
                }
                if state.events > 0 {
                    break;
                }
            }
            self.arrived.notified().await;
        }
        let ends = Instant::now() + window();
        while lock(&self.state).events < limits().batch
            && timeout_at(ends, self.arrived.notified()).await.is_ok()
        {}
        let mut state = lock(&self.state);
        if state.overflowed {
            return Err(Overflow);
        }
        state.events = 0;
        Ok(state.pending.take())
    }
}

#[derive(Default)]
struct ThreadState {
    coalescer: Coalescer,
    ready: Events,
    /// When what is held back goes out.
    flushes_at: Option<Instant>,
    /// What the reader took and has not yet come back from.
    taken: (usize, usize),
    waiting: (usize, usize),
    /// Events up to here are in what the stream opened with.
    through: i64,
    overflowed: bool,
}

/// What a thread's stream has yet to send.
#[derive(Default)]
pub(crate) struct ThreadInbox {
    state: Mutex<ThreadState>,
    arrived: Notify,
}

fn cost(events: &Events) -> (usize, usize) {
    (
        events.len(),
        events.iter().map(|event| event.bytes()).sum::<usize>(),
    )
}

impl ThreadInbox {
    fn offer(&self, event: &Arc<Event>) {
        let mut state = lock(&self.state);
        if state.overflowed || event.sequence <= state.through {
            return;
        }
        let replaced = state.coalescer.add(event.clone());
        state.waiting.0 += 1;
        state.waiting.1 += event.bytes();
        if let Some(replaced) = replaced.superseded {
            state.waiting.0 -= 1;
            state.waiting.1 -= replaced.bytes();
        }
        let limits = limits();
        state.overflowed = state.waiting.0 + state.taken.0 > limits.buffered_items
            || state.waiting.1 + state.taken.1 > limits.buffered_bytes;
        if replaced.is_held {
            state
                .flushes_at
                .get_or_insert_with(|| Instant::now() + window());
        } else {
            state.flush();
        }
        drop(state);
        self.arrived.notify_one();
    }

    /// Drops what the stream's opening items already show.
    pub fn follow_from(&self, sequence: i64) {
        let mut state = lock(&self.state);
        state.through = sequence;
        state.flush();
        state.ready.retain(|event| event.sequence > sequence);
        state.waiting = cost(&state.ready);
    }

    pub async fn next(&self) -> Result<Events, Overflow> {
        loop {
            let flushes_at = {
                let mut state = lock(&self.state);
                state.taken = (0, 0);
                if state.overflowed {
                    return Err(Overflow);
                }
                if state.flushes_at.is_some_and(|at| at <= Instant::now()) {
                    state.flush();
                }
                if !state.ready.is_empty() {
                    let ready = std::mem::take(&mut state.ready);
                    state.taken = cost(&ready);
                    state.waiting.0 -= state.taken.0;
                    state.waiting.1 -= state.taken.1;
                    return Ok(ready);
                }
                state.flushes_at
            };
            match flushes_at {
                None => self.arrived.notified().await,
                Some(at) => tokio::select! {
                    () = self.arrived.notified() => {}
                    () = sleep_until(at) => {}
                },
            }
        }
    }
}

impl ThreadState {
    fn flush(&mut self) {
        self.flushes_at = None;
        self.ready.extend(self.coalescer.take());
    }
}

#[derive(Default)]
struct Followers {
    changes: ChangeLog,
    shells: Vec<Weak<ShellInbox>>,
    threads: HashMap<String, Vec<Weak<ThreadInbox>>>,
}

#[derive(Default)]
pub struct Hub {
    followers: Mutex<Followers>,
}

/// Hands `event` to those still listening, and forgets the rest.
fn tell<T>(listeners: &mut Vec<Weak<T>>, offer: impl Fn(&T)) {
    listeners.retain(|listener| match listener.upgrade() {
        Some(listener) => {
            offer(&listener);
            true
        }
        None => false,
    });
}

impl Hub {
    /// Called with every commit, in the order they were made.
    pub(crate) fn publish(&self, events: &Events) {
        let mut followers = lock(&self.followers);
        for event in events {
            // First, so that no cursor a stream hands out is past the log's head.
            followers.changes.record(event);
        }
        for event in events {
            tell(&mut followers.shells, |inbox| inbox.offer(event));
            if event.item.is_null() {
                continue;
            }
            if let Some(listeners) = followers.threads.get_mut(&event.id) {
                tell(listeners, |inbox| inbox.offer(event));
                if listeners.is_empty() {
                    followers.threads.remove(&event.id);
                }
            }
        }
    }

    pub(crate) fn changes_after(&self, cursor: i64) -> Option<(i64, Vec<Change>)> {
        lock(&self.followers).changes.after(cursor)
    }

    pub(crate) fn follow_shell(&self) -> Arc<ShellInbox> {
        let inbox = Arc::default();
        let mut followers = lock(&self.followers);
        followers
            .shells
            .retain(|listener| listener.strong_count() > 0);
        followers.shells.push(Arc::downgrade(&inbox));
        inbox
    }

    pub(crate) fn follow_thread(&self, thread: &str) -> Arc<ThreadInbox> {
        let inbox = Arc::default();
        let mut followers = lock(&self.followers);
        followers.threads.retain(|_, listeners| {
            listeners.retain(|listener| listener.strong_count() > 0);
            !listeners.is_empty()
        });
        followers
            .threads
            .entry(thread.to_owned())
            .or_default()
            .push(Arc::downgrade(&inbox));
        inbox
    }
}

#[cfg(test)]
mod tests;
