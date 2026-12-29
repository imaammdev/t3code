//! Which replies a folded turn keeps in sight, ported from the original's
//! `turnFoldReplies.ts`.

use std::cell::RefCell;
use std::collections::HashSet;

use super::rules::{RULES, limit, pattern};
use super::text::units;
use crate::contract_data::js_trim;

pub struct Assistant {
    pub id: String,
    pub text: String,
    pub phase: Option<String>,
    pub asynchronous: bool,
}

/// One item of a settled turn, reduced to what decides which replies stay.
pub enum Entry {
    Assistant(Assistant),
    Steer,
    QuestionAnswer,
    Pause,
    Reasoning,
    Work {
        tool: Option<String>,
        /// The tool's name has not been read yet.
        unread: bool,
    },
}

/// Collects the unread entries a result depended on, by their place in the turn.
pub type Unread = RefCell<HashSet<usize>>;

pub const INTERACTIVE_REQUESTS: [&str; 6] = [
    "user_input_request",
    "approval_request",
    "secret_request",
    "link_request",
    "feedback_request",
    "handoff_request",
];

fn is_interim_narration(text: &str) -> bool {
    units(text) < 320
        && !text.contains("\n\n")
        && !pattern("RICH_STRUCTURE_RE").is_match(text)
        && !pattern("LIST_ITEM_RE").is_match(text)
        && pattern("INTERIM_NARRATION_START_RE").is_match(js_trim(text))
        && !pattern("ANSWER_OPENER_RE").is_match(js_trim(text))
}

/// A short sign-off with no headings, code, tables, or real list.
fn is_thin(text: &str) -> bool {
    units(text) <= 260
        && !pattern("RICH_STRUCTURE_RE").is_match(text)
        && pattern("LIST_ITEM_RE").find_iter(text).count() < 2
}

/// Long enough to be an answer rather than narration between tool calls.
fn is_substantive(reply: &Assistant) -> bool {
    let text = js_trim(&reply.text);
    units(text) >= 120 && !is_interim_narration(text)
}

fn is_commentary(reply: &Assistant) -> bool {
    reply.phase.as_deref() == Some("commentary")
}

pub fn last_reply(entries: &[Entry]) -> Option<usize> {
    entries
        .iter()
        .rposition(|entry| matches!(entry, Entry::Assistant(reply) if !reply.asynchronous))
}

/// Replies that answered a message sent mid-turn and were followed by another
/// reply, and that following reply.
pub fn steer_answers(entries: &[Entry], unread: &Unread) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut awaiting = false;
    let mut candidate: Option<&str> = None;
    for (index, entry) in entries.iter().enumerate() {
        let reply = match entry {
            Entry::Reasoning => continue,
            Entry::Assistant(reply) if reply.asynchronous => continue,
            Entry::Assistant(reply) => Some(reply),
            _ => None,
        };
        if let Some(id) = candidate {
            if matches!(entry, Entry::Work { unread: true, .. }) {
                unread.borrow_mut().insert(index);
            }
            if let Some(reply) = reply {
                ids.insert(id.to_owned());
                ids.insert(reply.id.clone());
            }
        }
        candidate = None;
        if matches!(entry, Entry::Steer) {
            awaiting = true;
        } else if let Some(reply) = reply
            && awaiting
        {
            candidate = Some(&reply.id);
            awaiting = false;
        }
    }
    ids
}

fn tool_matches(entries: &[Entry], at: usize, name: &str, unread: &Unread) -> bool {
    match &entries[at] {
        Entry::Work { unread: true, .. } => {
            unread.borrow_mut().insert(at);
            false
        }
        Entry::Work { tool, .. } => tool
            .as_deref()
            .is_some_and(|tool| pattern(name).is_match(tool)),
        _ => false,
    }
}

/// The reply reached by walking back from `index` past reasoning and whatever
/// `skip` accepts.
fn reply_before(
    entries: &[Entry],
    index: usize,
    mut skip: impl FnMut(usize) -> bool,
) -> Option<&Assistant> {
    for at in (0..index).rev() {
        if matches!(entries[at], Entry::Reasoning) || skip(at) {
            continue;
        }
        return match &entries[at] {
            Entry::Assistant(reply) => Some(reply),
            _ => None,
        };
    }
    None
}

fn is_async(entry: &Entry) -> bool {
    matches!(entry, Entry::Assistant(reply) if reply.asynchronous)
}

/// The replies a folded turn keeps besides its last one.
pub fn retained(entries: &[Entry], unread: &Unread) -> HashSet<String> {
    let mut kept = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            Entry::Assistant(reply) if reply.asynchronous => {
                kept.insert(reply.id.clone());
            }
            Entry::QuestionAnswer => {
                let reply = reply_before(entries, index, |at| {
                    is_async(&entries[at]) || tool_matches(entries, at, "QUESTION_TOOL_RE", unread)
                });
                if let Some(reply) = reply.filter(|reply| !is_commentary(reply)) {
                    kept.insert(reply.id.clone());
                }
            }
            Entry::Steer => {
                let mut paused = false;
                let reply = reply_before(entries, index, |at| {
                    if is_async(&entries[at]) {
                        return true;
                    }
                    let pause = matches!(entries[at], Entry::Pause | Entry::QuestionAnswer)
                        || tool_matches(entries, at, "INTERACTIVE_PAUSE_TOOL_RE", unread);
                    paused |= pause;
                    pause
                });
                if let Some(reply) = reply
                    && !is_commentary(reply)
                    && (paused || is_substantive(reply))
                {
                    kept.insert(reply.id.clone());
                }
            }
            _ => {}
        }
    }
    if let Some(answer) =
        last_reply(entries).and_then(|last| answer_before_sign_off(entries, last, unread))
    {
        kept.insert(answer.id.clone());
    }
    kept
}

/// The longer answer that the short reply at `last` only signed off.
fn answer_before_sign_off<'a>(
    entries: &'a [Entry],
    last: usize,
    unread: &Unread,
) -> Option<&'a Assistant> {
    let Entry::Assistant(sign_off) = &entries[last] else {
        return None;
    };
    let sign_off = js_trim(&sign_off.text);
    if !is_thin(sign_off) {
        return None;
    }
    let (mut housekeeping, mut work) = (0, 0);
    let reply = reply_before(entries, last, |at| {
        if let Entry::Assistant(reply) = &entries[at] {
            return reply.asynchronous || units(js_trim(&reply.text)) < limit("MIN_ANSWER_LENGTH");
        }
        if tool_matches(entries, at, "HOUSEKEEPING_TOOL_RE", unread) {
            housekeeping += 1;
            return housekeeping <= limit("MAX_HOUSEKEEPING_TOOLS");
        }
        if !matches!(entries[at], Entry::Work { .. }) {
            return false;
        }
        work += 1;
        work <= limit("MAX_WORK_AFTER_LONG_ANSWER")
    })?;
    if reply.phase.is_some() {
        return None;
    }
    let text = js_trim(&reply.text);
    if work > 0 && units(text) < RULES.limits["TURN_FOLD_CLASSIFICATION_TEXT_MAX_CHARS"] {
        return None;
    }
    (units(text) as f64 >= units(sign_off) as f64 * 1.5 && !is_interim_narration(text))
        .then_some(reply)
}
