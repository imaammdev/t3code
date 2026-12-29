//! Whether a client that held the shell before can go on from where it was, and
//! what it missed.

use std::collections::HashSet;

use super::changes::{Change, Changed, Pending, is_sendable, owed};
use super::{Cursor, Object, ReadError, ShellStore};
use crate::events::{Event, Subject, limits};
use crate::live::Hub;

pub(super) enum Plan {
    Snapshot,
    /// Read the events after the cursor from the database.
    Events {
        through: i64,
    },
    /// Read only the rows that changed, which the server remembers.
    Changes {
        through: i64,
        changes: Vec<Change>,
    },
}

impl Plan {
    pub fn is_snapshot(&self) -> bool {
        matches!(self, Self::Snapshot)
    }
}

/// The HTTP route and the socket ask the same question, so that a client the
/// one tells to resume is not refused by the other.
pub(super) fn plan(store: &ShellStore, hub: &Hub, cursor: &Cursor) -> Result<Plan, ReadError> {
    let limits = limits();
    let facts = store.resume_facts(cursor)?;
    let (after, head) = (cursor.sequence, facts.head);
    if !facts.holds_cursor || after > head {
        return Ok(Plan::Snapshot);
    }
    if after == head {
        return Ok(Plan::Events { through: head });
    }
    let remembered = || -> Result<Option<(i64, Vec<Change>)>, ReadError> {
        let Some((through, changes)) = hub.changes_after(after) else {
            return Ok(None);
        };
        let sendable = is_sendable(&changes, after, || store.active_subagents())?;
        Ok(sendable.then_some((through, changes)))
    };
    let gap = head - after;
    if gap <= limits.batch as i64
        && let Some((through, changes)) = remembered()?
        && through == head
    {
        return Ok(Plan::Changes { through, changes });
    }
    if gap <= limits.resume_gap
        && after >= facts.pruned_through
        && store.replay_bytes(after, head)? <= limits.resume_bytes
    {
        return Ok(Plan::Events { through: head });
    }
    Ok(match remembered()? {
        Some((through, changes)) if through >= head => Plan::Changes { through, changes },
        _ => Plan::Snapshot,
    })
}

fn is_shown(event: &Event, subagents: &mut HashSet<String>) -> bool {
    let Subject::Thread(effect) = event.subject else {
        return true;
    };
    if effect.creates_subagent {
        subagents.insert(event.id.clone());
    }
    match subagents.contains(&event.id) {
        true => effect.changes_subagent_row,
        false => effect.changes_row,
    }
}

/// The rows events read back from the log say to send, a batch at a time.
pub(super) fn batches(
    rows: &[Object],
    after: i64,
    subagents: &mut HashSet<String>,
) -> Result<Vec<Vec<Changed>>, ReadError> {
    let mut batches = Vec::new();
    let mut pending = Pending::default();
    let mut events = 0;
    for row in rows {
        let Some(event) = Event::stored(row)? else {
            continue;
        };
        if !is_shown(&event, subagents) {
            continue;
        }
        pending.add(&event);
        events += 1;
        if events == limits().batch {
            batches.push(owed(&pending.take(), after, subagents));
            events = 0;
        }
    }
    if events > 0 {
        batches.push(owed(&pending.take(), after, subagents));
    }
    Ok(batches)
}
