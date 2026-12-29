//! What changed since a client last looked: the last event of each project and
//! thread, which is all a shell needs to know to read their rows again.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::events::{Event, ShellEffect, Subject, limits};

/// The last events of one project or thread, by what they mean to the shell.
/// 0 stands for none.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Change {
    pub id: String,
    pub sequence: i64,
    pub project: bool,
    /// Set when the project's last event deleted it.
    pub deleted: bool,
    row: i64,
    subagent_row: i64,
    acknowledged: i64,
    created_subagent: i64,
}

type Key = (bool, String);

impl Change {
    fn after(event: &Event, previous: Option<Self>) -> Self {
        let sequence = event.sequence;
        let mut change = previous.unwrap_or_else(|| Self {
            id: event.id.clone(),
            sequence,
            project: false,
            deleted: false,
            row: 0,
            subagent_row: 0,
            acknowledged: 0,
            created_subagent: 0,
        });
        change.sequence = sequence;
        let effect = match event.subject {
            Subject::Project { deleted } => {
                change.project = true;
                change.deleted = deleted;
                ShellEffect {
                    changes_row: true,
                    changes_subagent_row: true,
                    ..ShellEffect::default()
                }
            }
            Subject::Thread(effect) => effect,
        };
        for (at, applies) in [
            (&mut change.row, effect.changes_row),
            (&mut change.subagent_row, effect.changes_subagent_row),
            (&mut change.acknowledged, effect.acknowledges),
            (&mut change.created_subagent, effect.creates_subagent),
        ] {
            if applies {
                *at = sequence;
            }
        }
        change
    }

    fn key(&self) -> Key {
        (self.project, self.id.clone())
    }
}

fn key_of(event: &Event) -> Key {
    let is_project = matches!(event.subject, Subject::Project { .. });
    (is_project, event.id.clone())
}

/// The changes not yet told to one client.
#[derive(Debug, Default)]
pub(crate) struct Pending(HashMap<Key, Change>);

impl Pending {
    pub fn add(&mut self, event: &Event) {
        let key = key_of(event);
        let previous = self.0.remove(&key);
        self.0.insert(key, Change::after(event, previous));
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn take(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.0).into_values().collect()
    }
}

/// The last change of the projects and threads that changed most recently. It
/// answers a cursor only when it holds every change after it.
#[derive(Debug, Default)]
pub(crate) struct ChangeLog {
    changes: HashMap<Key, Change>,
    /// The same, by when each last changed.
    order: BTreeMap<i64, Key>,
    head: Option<i64>,
    /// Cursors before this may have missed a change it does not hold.
    covered_after: i64,
}

impl ChangeLog {
    pub fn record(&mut self, event: &Event) {
        let sequence = event.sequence;
        match self.head {
            None => self.covered_after = sequence - 1,
            Some(head) if sequence != head + 1 => {
                self.covered_after = self.covered_after.max(sequence - 1).max(head);
                if sequence <= head {
                    return;
                }
            }
            Some(_) => {}
        }
        self.head = Some(sequence);
        let previous = self.changes.remove(&key_of(event));
        if let Some(previous) = &previous {
            self.order.remove(&previous.sequence);
        }
        let change = Change::after(event, previous);
        self.order.insert(sequence, change.key());
        self.changes.insert(change.key(), change);
        if self.changes.len() > limits().retained_aggregates
            && let Some((evicted, key)) = self.order.pop_first()
        {
            self.changes.remove(&key);
            self.covered_after = self.covered_after.max(evicted);
        }
    }

    /// Every change after a cursor and the sequence they reach, or None when
    /// this log cannot vouch for that.
    pub fn after(&self, cursor: i64) -> Option<(i64, Vec<Change>)> {
        let head = self.head?;
        if cursor < self.covered_after || cursor > head {
            return None;
        }
        let after = self
            .order
            .range(cursor + 1..)
            .map(|(_, key)| self.changes[key].clone())
            .collect();
        Some((head, after))
    }
}

/// A row to read again and send.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Changed {
    pub id: String,
    pub sequence: i64,
    pub project: bool,
    pub deleted: bool,
    pub acknowledges: bool,
}

/// Which rows a client at `cursor` is owed. Subagents made since join
/// `subagents`, whose transcripts change nothing the shell shows.
pub(crate) fn owed(
    changes: &[Change],
    cursor: i64,
    subagents: &mut HashSet<String>,
) -> Vec<Changed> {
    let mut owed: Vec<Changed> = changes
        .iter()
        .filter_map(|change| {
            if change.created_subagent > cursor {
                subagents.insert(change.id.clone());
            }
            let sequence = match !change.project && subagents.contains(&change.id) {
                true => change.subagent_row,
                false => change.row,
            };
            (sequence > cursor).then(|| Changed {
                id: change.id.clone(),
                sequence,
                project: change.project,
                deleted: change.deleted,
                acknowledges: change.acknowledged > cursor,
            })
        })
        .collect();
    owed.sort_by_key(|changed| changed.sequence);
    owed
}

/// Whether so few rows are owed that sending them beats a new snapshot.
pub(crate) fn is_sendable(
    changes: &[Change],
    cursor: i64,
    subagents: impl FnOnce() -> Result<HashSet<String>, crate::shell::ReadError>,
) -> Result<bool, crate::shell::ReadError> {
    let most = limits().resume_rows;
    if changes.len() <= most {
        return Ok(true);
    }
    let transcripts: Vec<&Change> = changes
        .iter()
        .filter(|change| !change.project && change.subagent_row <= cursor)
        .collect();
    let sent = changes.len() - transcripts.len();
    if sent > most {
        return Ok(false);
    }
    let subagents = subagents()?;
    let others = transcripts
        .iter()
        .filter(|change| !subagents.contains(&change.id))
        .count();
    Ok(sent + others <= most)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sequence: i64, id: &str, effect: ShellEffect) -> Event {
        let mut event = Event::project(sequence, id, "");
        event.subject = Subject::Thread(effect);
        event
    }

    const ROW: ShellEffect = ShellEffect {
        changes_row: true,
        changes_subagent_row: true,
        acknowledges: false,
        creates_subagent: false,
    };
    const TRANSCRIPT: ShellEffect = ShellEffect {
        changes_subagent_row: false,
        ..ROW
    };

    #[test]
    fn a_cursor_is_answered_only_when_nothing_after_it_is_missing() {
        let mut log = ChangeLog::default();
        assert_eq!(log.after(0), None);
        for sequence in [5, 6, 7] {
            log.record(&event(sequence, "a", ROW));
        }
        assert_eq!(log.after(3), None);
        assert_eq!(log.after(8), None);
        assert_eq!(log.after(7), Some((7, vec![])));
        let (head, changes) = log.after(4).unwrap();
        assert_eq!((head, changes.len(), changes[0].sequence), (7, 1, 7));
        // One another process wrote in between is not here, so neither is the answer.
        log.record(&event(9, "b", ROW));
        assert_eq!(log.after(7), None);
        assert_eq!(log.after(8).unwrap().1.len(), 1);
    }

    #[test]
    fn the_oldest_change_makes_room() {
        let mut log = ChangeLog::default();
        let most = limits().retained_aggregates as i64;
        for sequence in 1..=most + 1 {
            log.record(&event(sequence, &format!("t{sequence}"), ROW));
        }
        assert_eq!(log.after(0), None);
        assert_eq!(log.after(1).unwrap().1.len() as i64, most);
    }

    #[test]
    fn a_subagents_transcript_owes_no_row() {
        let mut pending = Pending::default();
        let mut subagents = HashSet::from(["child".to_owned()]);
        pending.add(&event(1, "child", TRANSCRIPT));
        pending.add(&event(2, "parent", TRANSCRIPT));
        let made = ShellEffect {
            creates_subagent: true,
            ..ROW
        };
        pending.add(&event(3, "new", made));
        pending.add(&event(4, "new", TRANSCRIPT));
        pending.add(&event(
            5,
            "parent",
            ShellEffect {
                acknowledges: true,
                ..ROW
            },
        ));
        pending.add(&event(6, "parent", TRANSCRIPT));
        let owed = owed(&pending.take(), 0, &mut subagents);
        let told: Vec<_> = owed
            .iter()
            .map(|row| (row.id.as_str(), row.sequence, row.acknowledges))
            .collect();
        assert_eq!(told, [("new", 3, false), ("parent", 6, true)]);
        assert!(subagents.contains("new"));
        assert_eq!(pending.len(), 0);
    }
}
