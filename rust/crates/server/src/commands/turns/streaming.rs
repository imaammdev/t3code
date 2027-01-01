//! Which of the texts an agent is still writing are worth telling clients.
//!
//! A text is told up to its last finished block of Markdown, and not more than
//! a few times a second. One that stops growing is told as it is.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::*;

const BETWEEN: i64 = 400;
const IDLE: i64 = 800;

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a valid pattern")
}

static BACKTICKS: LazyLock<Regex> = LazyLock::new(|| pattern(r"^([ \t]*)(`{3,})"));
static TILDES: LazyLock<Regex> = LazyLock::new(|| pattern(r"^([ \t]*)(~{3,})"));
static MARKER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:[-*+]|[0-9]{1,9}[.)])"));
static ITEM: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[ \t]*(?:[-*+]|[0-9]{1,9}[.)])[ \t]"));
static STARTED_ITEM: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[ \t]*(?:[-*+]|[0-9]{1,9}[.)])[ \t][ \t\r]*[^ \t\r]"));
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^ {0,3}(?:#{1,6}(?:[ \t]|$)|\*\*(?:[^*]|\*[^*])+\*\*:?$)"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| pattern(r"^#{1,6}(?:[ \t]|$)"));
static COMPLETE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"^::browser-complete\{title="(?:[^"\\\n]|\\.)*"\}$"#));
static PARTLY_COMPLETE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"^::browser-complete\{title="(?:[^"\\\n]|\\.)*(?:"\}?|\\)?$"#));
const COMPLETE_START: &str = "::browser-complete{title=\"";

/// A fence's indentation and marks.
fn fence(line: &str) -> Option<(&str, &str)> {
    if let Some(found) = BACKTICKS.captures(line) {
        let marks = found.get(2)?;
        // With a backtick after it, it is code within a line.
        let opens = !line[marks.end()..].contains('`');
        return opens.then(|| {
            (
                found.get(1).map_or("", |indent| indent.as_str()),
                marks.as_str(),
            )
        });
    }
    let found = TILDES.captures(line)?;
    Some((found.get(1)?.as_str(), found.get(2)?.as_str()))
}

/// Where the blanks from `at` end, and in which column.
fn skip_blanks(line: &str, mut at: usize, mut column: usize) -> (usize, usize) {
    for byte in line.as_bytes()[at..].iter() {
        match byte {
            b' ' => column += 1,
            b'\t' => column += 4 - column % 4,
            _ => break,
        }
        at += 1;
    }
    (at, column)
}

fn indent(line: &str) -> usize {
    skip_blanks(line, 0, 0).1
}

/// A fence that begins within a list item, and the column it stands in.
fn item_fence(line: &str) -> Option<(&str, usize)> {
    let (mut at, mut column) = skip_blanks(line, 0, 0);
    let mut in_item = false;
    while let Some(marker) = MARKER.find(&line[at..]) {
        let after = column + marker.len();
        (at, column) = skip_blanks(line, at + marker.len(), after);
        if column == after || column - after > 4 {
            return None;
        }
        in_item = true;
    }
    let (_, marks) = fence(&line[at..]).filter(|_| in_item)?;
    Some((marks, column))
}

struct Open<'a> {
    marks: &'a str,
    indent: usize,
    /// A line indented less ends the list item it is in, and the fence.
    least: usize,
}

/// How much of a text that is still being written is finished.
fn finished(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut open: Option<Open> = None;
    let (mut boundary, mut start, mut awaits) = (0, 0, false);
    while let Some(found) = text[start..].find(['\n', '\r']) {
        let mut end = start + found;
        let line = text[start..end].trim_end_matches([' ', '\t', '\r']);
        if bytes[end] == b'\r' && bytes.get(end + 1) == Some(&b'\n') {
            end += 1;
        }
        if open
            .as_ref()
            .is_some_and(|open| open.least > 0 && !line.is_empty() && indent(line) < open.least)
        {
            open = None;
        }
        if open.is_none() && start > 0 && !awaits && ITEM.is_match(line) {
            boundary = start;
        }
        let in_item = || open.is_none().then(|| item_fence(line)).flatten();
        if let Some((before, marks)) = fence(line) {
            match &open {
                None => {
                    open = Some(Open {
                        marks,
                        indent: indent(before),
                        least: 0,
                    });
                    awaits = false;
                }
                Some(opened) => {
                    if marks.as_bytes()[0] == opened.marks.as_bytes()[0]
                        && marks.len() >= opened.marks.len()
                        && indent(before) <= opened.indent + 3
                        && line.len() == before.len() + marks.len()
                    {
                        open = None;
                        boundary = end + 1;
                    }
                }
            }
        } else if let Some((marks, column)) = in_item() {
            open = Some(Open {
                marks,
                indent: column,
                least: column,
            });
            awaits = false;
        } else if open.is_none() && line.is_empty() && start > 0 {
            if !awaits {
                boundary = end + 1;
            }
        } else if open.is_none() {
            if start > 0 && !awaits && HEADING.is_match(line) {
                boundary = start;
            }
            awaits = TITLE.is_match(line);
        }
        start = end + 1;
    }
    let item = open.is_none() && start > 0 && !awaits && STARTED_ITEM.is_match(&text[start..]);
    if item { start } else { boundary }
}

/// What is known of a text that clients follow.
struct Track {
    told: String,
    at: i64,
    held: Option<Fact>,
    due: i64,
}

pub struct Filter {
    /// Whether a text is told before it is finished at all.
    streams: bool,
    tracks: HashMap<String, Track>,
}

fn is_marker(text: &str, streaming: bool) -> bool {
    let line = js_trim(text);
    match streaming {
        _ if text.len() > 1_000 || line.is_empty() => false,
        false => COMPLETE.is_match(line),
        true => COMPLETE_START.starts_with(line) || PARTLY_COMPLETE.is_match(line),
    }
}

impl Filter {
    pub fn new(mode: &Value) -> Self {
        Self {
            streams: mode != "turn",
            tracks: HashMap::new(),
        }
    }

    /// What to tell now of something that happened.
    pub fn pass(&mut self, fact: Fact, now: i64) -> Option<Fact> {
        let payload = &fact.payload;
        let is = |name: &str, value: &str| payload[name] == value;
        if fact.kind == "node.updated" && is("kind", "assistant_message") && is("status", "running")
        {
            return None;
        }
        let is_text = match fact.kind {
            "message.updated" => is("role", "assistant"),
            "turn-item.updated" => is("type", "assistant_message") || is("type", "reasoning"),
            _ => false,
        };
        if !is_text {
            return Some(fact);
        }
        let key = format!("{}:{}", fact.kind, thread::text(&payload["id"]));
        let (text, streaming) = (thread::text(&payload["text"]), payload["streaming"] == true);
        if is_marker(text, streaming) {
            self.tracks.remove(&key);
            return None;
        }
        if !streaming {
            self.tracks.remove(&key);
            return Some(fact);
        }
        if !self.streams {
            return None;
        }
        let track = self.tracks.entry(key).or_insert(Track {
            told: String::new(),
            at: i64::MIN / 2,
            held: None,
            due: 0,
        });
        // Thoughts may never pause, so the first of them sets the time.
        let keeps_time = is("type", "reasoning") && track.held.is_some();
        let ready = match now - track.at < BETWEEN {
            true => "",
            false => &text[..finished(text)],
        };
        if track.told.starts_with(ready) {
            let is_new = text != track.told;
            if !keeps_time {
                track.due = now + IDLE;
            }
            track.held = is_new.then_some(fact);
            return None;
        }
        let mut told = fact.clone();
        told.payload["text"] = ready.into();
        let is_whole = ready == text;
        *track = Track {
            told: ready.to_owned(),
            at: now,
            held: (!is_whole).then_some(fact),
            due: now + IDLE,
        };
        Some(told)
    }

    /// When a text that stopped growing is to be told.
    pub fn next_due(&self) -> Option<i64> {
        let held = self.tracks.values().filter(|track| track.held.is_some());
        held.map(|track| track.due).min()
    }

    pub fn take_due(&mut self, now: i64) -> Vec<Fact> {
        let mut due: Vec<Fact> = Vec::new();
        for track in self.tracks.values_mut() {
            if track.due <= now
                && let Some(fact) = track.held.take()
            {
                track.told = thread::text(&fact.payload["text"]).to_owned();
                track.at = now;
                due.push(fact);
            }
        }
        // A message before the item that shows it.
        due.sort_by_key(|fact| fact.kind != "message.updated");
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Texts as they grow, and what the original told of each at which time.
    #[test]
    fn tells_what_the_original_tells() {
        let cases: Value = serde_json::from_str(contract::TURN_CASES_JSON).expect("json");
        let cases = cases["streaming"].as_array().expect("cases");
        assert!(cases.len() > 10);
        for case in cases {
            let mut filter = Filter::new(&"paragraph".into());
            for step in case.as_array().expect("steps") {
                let now = step["at"].as_i64().expect("a time");
                let told: Vec<String> = match &step["text"] {
                    Value::Null => filter
                        .take_due(now)
                        .iter()
                        .map(|fact| thread::text(&fact.payload["text"]).to_owned())
                        .collect(),
                    text => {
                        let payload = json!({
                            "id": "item",
                            "type": step["type"],
                            "text": text,
                            "streaming": step["streaming"],
                        });
                        let fact = fact("turn-item.updated", "", Value::Null, payload, "");
                        let told = filter.pass(fact, now);
                        told.iter()
                            .map(|fact| thread::text(&fact.payload["text"]).to_owned())
                            .collect()
                    }
                };
                assert_eq!(json!(told), step["told"], "{step}");
            }
        }
    }
}
