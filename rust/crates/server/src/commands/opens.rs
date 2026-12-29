//! How often and how lately a thread was opened, and by which searches. The
//! search ranks threads by it.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::EpochMillis;
use crate::contract_data::{is_js_space, js_trim};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rules {
    half_life_ms: f64,
    dedupe_ms: f64,
    pick_window_ms: f64,
    pick_limit: usize,
    pick_max_length: usize,
}

#[derive(Deserialize)]
struct Data {
    opens: Rules,
    folds: HashMap<char, char>,
    unsettled: Vec<(u32, u32)>,
}

static DATA: LazyLock<Data> =
    LazyLock::new(|| serde_json::from_str(contract::COMMANDS_JSON).expect("contract data"));

/// The search text as it is kept, or None when it holds characters whose
/// normal form this server cannot work out.
pub fn picked_query(query: &str) -> Option<String> {
    let unsettled = |c: char| {
        let ranges = &DATA.unsettled;
        let after = ranges.partition_point(|(first, _)| *first <= c as u32);
        after > 0 && ranges[after - 1].1 >= c as u32
    };
    if query.contains(unsettled) {
        return None;
    }
    let around = |c: char| "\"'`“”‘’".contains(c) || is_js_space(c);
    let folded: String = query
        .trim_matches(around)
        .chars()
        .flat_map(|c| DATA.folds.get(&c).copied().unwrap_or(c).to_lowercase())
        .collect();
    let words: Vec<&str> = folded
        .split(is_js_space)
        .filter(|word| !word.is_empty())
        .collect();
    let mut left = DATA.opens.pick_max_length;
    let cut: String = words
        .join(" ")
        .chars()
        .take_while(|c| {
            let fits = c.len_utf16() <= left;
            left = if fits { left - c.len_utf16() } else { 0 };
            fits
        })
        .collect();
    Some(js_trim(&cut).to_owned())
}

/// A number as JavaScript writes it: a whole one has no fraction.
fn number(value: f64) -> Value {
    match value.fract() == 0.0 && value.abs() < 9e15 {
        true => (value as i64).into(),
        false => value.into(),
    }
}

/// The stats after one more open. `pick` is the search that found the thread.
pub fn record(previous: &Value, at: EpochMillis, pick: &str) -> Value {
    let rules = &DATA.opens;
    let now = at as f64;
    let of = |value: &Value| value.as_f64().unwrap_or(0.0);
    let mut picks: Vec<Value> = previous["picks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|earlier| now - of(&earlier["at"]) <= rules.pick_window_ms)
        .cloned()
        .collect();
    if !pick.is_empty() {
        picks.retain(|earlier| earlier["query"] != pick);
        picks.insert(0, json!({ "query": pick, "at": number(now) }));
        picks.truncate(rules.pick_limit);
    }
    if previous.is_null() {
        return json!({ "openedAt": number(now), "score": 1, "picks": picks });
    }
    let opened = of(&previous["openedAt"]).max(now);
    let scored = previous["scoredAt"]
        .as_f64()
        .unwrap_or(of(&previous["openedAt"]));
    let mut opens = json!({ "openedAt": number(opened) });
    // Opens close together count once.
    if now - scored < rules.dedupe_ms {
        if scored != opened || !previous["scoredAt"].is_null() {
            opens["scoredAt"] = number(scored);
        }
        opens["score"] = previous["score"].clone();
    } else {
        if now != opened {
            opens["scoredAt"] = number(now);
        }
        let decay = 2f64.powf(-(now - scored).max(0.0) / rules.half_life_ms);
        opens["score"] = number(of(&previous["score"]) * decay + 1.0);
    }
    opens["picks"] = picks.into();
    opens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_add_up_as_in_the_original() {
        let cases: Vec<Value> = serde_json::from_str(contract::COMMAND_CASES_JSON).unwrap();
        let mut opens = Value::Null;
        for case in cases {
            let pick = picked_query(case["query"].as_str().unwrap_or_default()).unwrap();
            opens = record(&opens, case["at"].as_i64().unwrap(), &pick);
            let expected: Value = serde_json::from_str(case["opens"].as_str().unwrap()).unwrap();
            assert_eq!(opens, expected, "{}", case["query"]);
        }
    }

    #[test]
    fn a_search_that_needs_normalizing_is_refused() {
        assert_eq!(picked_query("cafe\u{301}"), None);
        assert_eq!(picked_query("café"), Some("cafe".into()));
        assert_eq!(picked_query(""), Some(String::new()));
    }
}
