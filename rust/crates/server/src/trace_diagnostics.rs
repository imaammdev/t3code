//! `server.getTraceDiagnostics`: a summary of the local trace files.
//!
//! This server writes no trace yet. It reads what is there: files the original
//! left in the same state directory, or none, which is what the answer says.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::auth::{EpochMillis, now_millis, to_iso};
use crate::contract_data::{is_js_space, js_trim};
use crate::rpc::method;

const SLOW_SPAN_THRESHOLD_MS: u64 = 1_000;
const TOP_LIMIT: usize = 10;
const RECENT_LIMIT: usize = 20;
const DEFAULT_MAX_FILES: usize = 10;
const MAX_DATE_MILLIS: i128 = 8_640_000_000_000_000;

#[derive(Default)]
struct SpanTotals {
    count: u64,
    failures: u64,
    total_ms: f64,
    max_ms: f64,
}

struct Failures {
    count: u64,
    last_seen: EpochMillis,
    trace_id: String,
    span_id: String,
}

/// Entries by name, remembering the order each first appeared in.
struct Tally<T> {
    entries: Vec<(String, T)>,
    index: HashMap<String, usize>,
}

impl<T> Tally<T> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn entry(&mut self, name: &str, first: impl FnOnce() -> T) -> &mut T {
        let index = match self.index.get(name) {
            Some(index) => *index,
            None => {
                self.entries.push((name.to_owned(), first()));
                self.index.insert(name.to_owned(), self.entries.len() - 1);
                self.entries.len() - 1
            }
        };
        &mut self.entries[index].1
    }
}

/// The highest ranked entries; of equals, the earlier one stays ahead.
struct Ranked {
    limit: usize,
    entries: Vec<(f64, Value)>,
}

impl Ranked {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            entries: Vec::new(),
        }
    }

    fn insert(&mut self, rank: f64, entry: impl FnOnce() -> Value) {
        let place = self.entries.partition_point(|(other, _)| *other >= rank);
        if place < self.limit {
            self.entries.insert(place, (rank, entry()));
            self.entries.truncate(self.limit);
        }
    }

    fn into_values(self) -> Vec<Value> {
        self.entries.into_iter().map(|(_, entry)| entry).collect()
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !js_trim(text).is_empty())
}

fn message(value: &Value, otherwise: &str) -> String {
    text(value).map_or(otherwise, js_trim).to_owned()
}

fn millis(value: &Value) -> Option<EpochMillis> {
    let nanos: i128 = js_trim(text(value)?).parse().ok()?;
    let millis = nanos / 1_000_000;
    (millis.abs() <= MAX_DATE_MILLIS).then_some(millis as EpochMillis)
}

/// A JavaScript number as `JSON.stringify` writes it: whole ones without a fraction.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

fn option(value: Option<Value>) -> Value {
    match value {
        Some(value) => json!({ "_tag": "Some", "value": value }),
        None => json!({ "_tag": "None" }),
    }
}

struct Summary {
    records: u64,
    unreadable: u64,
    failures: u64,
    interruptions: u64,
    slow: u64,
    first: Option<EpochMillis>,
    last: Option<EpochMillis>,
    spans: Tally<SpanTotals>,
    causes: Tally<Failures>,
    slowest: Ranked,
    latest_failures: Ranked,
    latest_logs: Ranked,
    levels: Map<String, Value>,
}

impl Summary {
    fn new() -> Self {
        Self {
            records: 0,
            unreadable: 0,
            failures: 0,
            interruptions: 0,
            slow: 0,
            first: None,
            last: None,
            spans: Tally::new(),
            causes: Tally::new(),
            slowest: Ranked::new(TOP_LIMIT),
            latest_failures: Ranked::new(RECENT_LIMIT),
            latest_logs: Ranked::new(RECENT_LIMIT),
            levels: Map::new(),
        }
    }

    fn add(&mut self, line: &str) {
        if line.trim_matches(is_js_space).is_empty() {
            return;
        }
        let span = serde_json::from_str(line).unwrap_or(Value::Null);
        if self.add_span(&span).is_none() {
            self.unreadable += 1;
        }
    }

    fn add_span(&mut self, span: &Value) -> Option<()> {
        let name = text(&span["name"])?;
        let trace_id = text(&span["traceId"])?;
        let span_id = text(&span["spanId"])?;
        let duration = span["durationMs"].as_f64()?;
        let ended = millis(&span["endTimeUnixNano"])?;

        self.records += 1;
        if let Some(started) = millis(&span["startTimeUnixNano"]) {
            self.first = Some(self.first.map_or(started, |first| first.min(started)));
        }
        self.last = Some(self.last.map_or(ended, |last| last.max(ended)));

        let exit = span["exit"]["_tag"].as_str();
        let status = &span["status"];
        let attributes = &span["attributes"];
        let failed = exit == Some("Failure") || status["code"] == "2";
        let interrupted = exit == Some("Interrupted")
            || attributes["effect.fiber.interrupted"] == true
            || (status["code"] == "1" && status["message"] == "Interrupted");
        self.failures += u64::from(failed);
        self.interruptions += u64::from(interrupted);

        let totals = self.spans.entry(name, SpanTotals::default);
        totals.count += 1;
        totals.failures += u64::from(failed);
        totals.total_ms += duration;
        totals.max_ms = totals.max_ms.max(duration);

        // A subscription's span lasts until the client leaves, which is not slowness.
        let subscription = attributes["rpc.method"]
            .as_str()
            .and_then(method)
            .is_some_and(|method| method.stream);
        if !(interrupted && subscription) {
            self.slow += u64::from(duration >= SLOW_SPAN_THRESHOLD_MS as f64);
            self.slowest.insert(duration, || {
                json!({
                    "name": name,
                    "durationMs": span["durationMs"],
                    "endedAt": to_iso(ended),
                    "traceId": trace_id,
                    "spanId": span_id,
                })
            });
        }

        if failed {
            let cause = if exit == Some("Failure") {
                &span["exit"]["cause"]
            } else {
                &status["message"]
            };
            let cause = message(cause, "Failure");
            self.latest_failures.insert(ended as f64, || {
                json!({
                    "name": name,
                    "cause": cause,
                    "durationMs": span["durationMs"],
                    "endedAt": to_iso(ended),
                    "traceId": trace_id,
                    "spanId": span_id,
                })
            });
            let seen = self.causes.entry(&format!("{name}\0{cause}"), || Failures {
                count: 0,
                last_seen: EpochMillis::MIN,
                trace_id: String::new(),
                span_id: String::new(),
            });
            seen.count += 1;
            if ended > seen.last_seen {
                seen.last_seen = ended;
                seen.trace_id = trace_id.to_owned();
                seen.span_id = span_id.to_owned();
            }
        }

        for event in span["events"].as_array().into_iter().flatten() {
            let Some(level) = text(&event["attributes"]["effect.logLevel"]) else {
                continue;
            };
            let count = self.levels.get(level).and_then(Value::as_u64).unwrap_or(0);
            self.levels.insert(level.to_owned(), (count + 1).into());
            if !matches!(
                level.to_lowercase().as_str(),
                "warning" | "warn" | "error" | "fatal"
            ) {
                continue;
            }
            let seen = millis(&event["timeUnixNano"]).unwrap_or(ended);
            self.latest_logs.insert(seen as f64, || {
                json!({
                    "spanName": name,
                    "level": level,
                    "message": message(&event["name"], "Log event"),
                    "seenAt": to_iso(seen),
                    "traceId": trace_id,
                    "spanId": span_id,
                })
            });
        }
        Some(())
    }

    fn finish(self, file: &str, scanned: &[String], partial: bool, error: Option<Value>) -> Value {
        let mut spans = self.spans.entries;
        spans.sort_by(|(_, a), (_, b)| {
            (b.count.cmp(&a.count)).then_with(|| b.max_ms.total_cmp(&a.max_ms))
        });
        let spans: Vec<Value> = spans
            .iter()
            .take(TOP_LIMIT)
            .map(|(name, totals)| {
                json!({
                    "name": name,
                    "count": totals.count,
                    "failureCount": totals.failures,
                    "totalDurationMs": number(totals.total_ms),
                    "averageDurationMs": number(totals.total_ms / totals.count as f64),
                    "maxDurationMs": number(totals.max_ms),
                })
            })
            .collect();
        let mut causes = self.causes.entries;
        causes.sort_by(|(_, a), (_, b)| {
            (b.count.cmp(&a.count)).then_with(|| b.last_seen.cmp(&a.last_seen))
        });
        let causes: Vec<Value> = causes
            .iter()
            .take(TOP_LIMIT)
            .map(|(key, seen)| {
                let (name, cause) = key.split_once('\0').unwrap_or((key, ""));
                json!({
                    "name": name,
                    "cause": cause,
                    "count": seen.count,
                    "lastSeenAt": to_iso(seen.last_seen),
                    "traceId": seen.trace_id,
                    "spanId": seen.span_id,
                })
            })
            .collect();
        json!({
            "traceFilePath": file,
            "scannedFilePaths": scanned,
            "readAt": to_iso(now_millis()),
            "recordCount": self.records,
            "parseErrorCount": self.unreadable,
            "firstSpanAt": option(self.first.map(|at| to_iso(at).into())),
            "lastSpanAt": option(self.last.map(|at| to_iso(at).into())),
            "failureCount": self.failures,
            "interruptionCount": self.interruptions,
            "slowSpanThresholdMs": SLOW_SPAN_THRESHOLD_MS,
            "slowSpanCount": self.slow,
            "logLevelCounts": self.levels,
            "topSpansByCount": spans,
            "slowestSpans": self.slowest.into_values(),
            "commonFailures": causes,
            "latestFailures": self.latest_failures.into_values(),
            "latestWarningAndErrorLogs": self.latest_logs.into_values(),
            "partialFailure": option(partial.then_some(true.into())),
            "error": option(error),
        })
    }
}

/// Reads the rotated files, oldest first, then the current one.
pub fn read(state_dir: &Path) -> Value {
    let max_files = std::env::var("T3CODE_TRACE_MAX_FILES")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(DEFAULT_MAX_FILES);
    let file = state_dir.join("logs/server.trace.ndjson");
    let file = file.to_string_lossy();
    let scanned: Vec<String> = (1..=max_files)
        .rev()
        .map(|index| format!("{file}.{index}"))
        .chain([file.to_string()])
        .collect();

    let mut summary = Summary::new();
    let mut found = false;
    let mut failed = None;
    for path in &scanned {
        match add_file(&mut summary, path) {
            Ok(()) => found = true,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => failed = Some(path),
        }
    }
    let error = match failed {
        Some(path) => Some(json!({
            "kind": "trace-file-read-failed",
            "message": format!("Failed to read local trace file '{path}'."),
        })),
        None if !found => Some(json!({
            "kind": "trace-file-not-found",
            "message": "No local trace files were found.",
        })),
        None => None,
    };
    summary.finish(&file, &scanned, failed.is_some() && found, error)
}

fn add_file(summary: &mut Summary, path: &str) -> std::io::Result<()> {
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        for part in String::from_utf8_lossy(&line).split(['\n', '\r']) {
            summary.add(part);
        }
        line.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(name: &str, duration: f64, end_ms: i64, more: Value) -> String {
        let mut span = json!({
            "name": name,
            "traceId": "t",
            "spanId": format!("{name}{end_ms}"),
            "durationMs": duration,
            "startTimeUnixNano": format!("{}000000", end_ms - 1),
            "endTimeUnixNano": format!("{end_ms}999999"),
        });
        span.as_object_mut()
            .unwrap()
            .extend(more.as_object().cloned().unwrap_or_default());
        span.to_string()
    }

    fn summarize(lines: &[String]) -> Value {
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir(state.path().join("logs")).unwrap();
        std::fs::write(
            state.path().join("logs/server.trace.ndjson"),
            lines.join("\n"),
        )
        .unwrap();
        read(state.path())
    }

    #[test]
    fn with_no_trace_files_the_answer_says_so() {
        let state = tempfile::tempdir().unwrap();
        let answer = read(state.path());
        assert_eq!(answer["error"]["value"]["kind"], "trace-file-not-found");
        assert_eq!(answer["recordCount"], 0);
        assert_eq!(answer["firstSpanAt"], json!({ "_tag": "None" }));
        assert_eq!(answer["partialFailure"], json!({ "_tag": "None" }));
        assert_eq!(answer["scannedFilePaths"].as_array().unwrap().len(), 11);
    }

    #[test]
    fn spans_are_counted_ranked_and_explained() {
        let failure = json!({ "exit": { "_tag": "Failure", "cause": " boom " } });
        let answer = summarize(&[
            span("a", 2.0, 1000, Value::Null),
            span("a", 1500.5, 3000, failure.clone()),
            span("a", 1.0, 2000, failure),
            span("b", 5.0, 500, json!({ "status": { "code": "2" } })),
            // A closed subscription is not slow.
            span(
                "c",
                9000.0,
                4000,
                json!({
                    "exit": { "_tag": "Interrupted" },
                    "attributes": { "rpc.method": "subscribeVcsStatus" },
                }),
            ),
            "not json".into(),
            "{}".into(),
            String::new(),
        ]);
        assert_eq!(answer["recordCount"], 5);
        assert_eq!(answer["parseErrorCount"], 2);
        assert_eq!(answer["failureCount"], 3);
        assert_eq!(answer["interruptionCount"], 1);
        assert_eq!(answer["slowSpanCount"], 1);
        assert_eq!(answer["firstSpanAt"]["value"], "1970-01-01T00:00:00.499Z");
        assert_eq!(answer["lastSpanAt"]["value"], "1970-01-01T00:00:04.000Z");
        assert_eq!(
            answer["topSpansByCount"][0],
            json!({
                "name": "a",
                "count": 3,
                "failureCount": 2,
                "totalDurationMs": 1503.5,
                "averageDurationMs": 1503.5 / 3.0,
                "maxDurationMs": 1500.5,
            })
        );
        let slowest: Vec<&Value> = answer["slowestSpans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|span| &span["name"])
            .collect();
        assert_eq!(slowest, ["a", "b", "a", "a"]);
        let common = &answer["commonFailures"][0];
        assert_eq!(
            (&common["cause"], &common["count"]),
            (&json!("boom"), &json!(2))
        );
        assert_eq!(common["spanId"], "a3000");
        assert_eq!(answer["latestFailures"][2]["cause"], "Failure");
    }

    #[test]
    fn warnings_are_listed_newest_first() {
        let event = |level: &str, name: &str, at: &str| json!({ "name": name, "timeUnixNano": at, "attributes": { "effect.logLevel": level } });
        let answer = summarize(&[span(
            "a",
            1.0,
            9000,
            json!({ "events": [
                event("INFO", "x", "1"),
                event("WARN", "old", "1000000000"),
                event("Error", " ", "2000000000"),
            ]}),
        )]);
        assert_eq!(
            answer["logLevelCounts"],
            json!({ "INFO": 1, "WARN": 1, "Error": 1 })
        );
        let logs = answer["latestWarningAndErrorLogs"].as_array().unwrap();
        assert_eq!(logs[0]["message"], "Log event");
        assert_eq!(logs[1]["message"], "old");
        assert_eq!(logs[1]["seenAt"], "1970-01-01T00:00:01.000Z");
    }
}
