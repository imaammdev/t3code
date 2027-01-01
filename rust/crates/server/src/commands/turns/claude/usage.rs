//! How much a turn of Claude's used, and of what.

use serde_json::{Map, Value, json};

use crate::commands::thread;

const IN: &str = "input_tokens";
const CACHED: &str = "cache_read_input_tokens";
const CREATED: &str = "cache_creation_input_tokens";
const OUT: &str = "output_tokens";

/// What each model used since the program began, in and out.
pub type Ledger = Map<String, Value>;

/// A count as the original takes it: not below zero, and whole.
pub fn count(value: &Value) -> Option<u64> {
    let number = value.as_f64()?;
    (number.is_finite() && number >= 0.0).then(|| number.round() as u64)
}

pub fn input_of(usage: &Value) -> u64 {
    let parts = [IN, CREATED, CACHED];
    parts.iter().filter_map(|part| count(&usage[*part])).sum()
}

/// How full the conversation is after a message.
pub fn of_message(usage: &Value, window: Option<u64>, compact_at: Option<u64>, at: &str) -> Value {
    let steps = usage["iterations"].as_array().into_iter().flatten();
    // After an advisor was asked, the totals can count the same context twice.
    let sample = steps
        .rev()
        .find(|step| step["type"] == "message")
        .unwrap_or(usage);
    let (input, output) = (input_of(sample), count(&sample[OUT]).unwrap_or_default());
    let mut told = json!({
        "usedTokens": input + output,
        "maxTokens": window,
        "inputTokens": input,
        "cachedInputTokens": count(&sample[CACHED]).unwrap_or_default(),
        "outputTokens": output,
        "reasoningOutputTokens": 0,
    });
    let cache = &usage["cache_creation"];
    let lasts = [
        ("ephemeral_1h_input_tokens", 3_600_000),
        ("ephemeral_5m_input_tokens", 300_000),
    ];
    let lasts = lasts
        .iter()
        .find(|(kind, _)| count(&cache[*kind]).is_some_and(|some| some > 0));
    if let Some((_, lasts)) = lasts {
        told["promptCacheTtlMs"] = (*lasts).into();
    }
    compacts(&mut told, window, compact_at);
    told["updatedAt"] = at.into();
    told
}

/// How full it is when only that is known.
pub fn of_count(used: u64, window: Option<u64>, compact_at: Option<u64>, at: &str) -> Value {
    let mut told = json!({ "usedTokens": used, "maxTokens": window });
    compacts(&mut told, window, compact_at);
    told["updatedAt"] = at.into();
    told
}

fn compacts(told: &mut Value, window: Option<u64>, at: Option<u64>) {
    const SPARE: u64 = 33_000;
    if let Some(at) = at.filter(|at| *at > SPARE && window.is_none_or(|window| *at < window)) {
        told["autoCompactThreshold"] = (at - SPARE).into();
    }
}

/// What a message's usage becomes with a later word on it.
pub fn merged(known: &Value, later: &Value) -> Value {
    let mut merged = known.clone();
    for part in [IN, CREATED, CACHED, OUT] {
        if let Some(count) = count(&later[part]) {
            merged[part] = count.into();
        }
    }
    if later["iterations"].is_array() {
        merged["iterations"] = later["iterations"].clone();
    }
    merged
}

pub fn ledger(result: &Value) -> Option<Ledger> {
    let models = result["modelUsage"]
        .as_object()
        .filter(|models| !models.is_empty())?;
    let mut ledger = Ledger::new();
    for (model, used) in models {
        let input = [
            "inputTokens",
            "cacheReadInputTokens",
            "cacheCreationInputTokens",
        ];
        let input: Option<u64> = input.iter().map(|part| count(&used[*part])).sum();
        ledger.insert(
            model.clone(),
            json!([input?, count(&used["outputTokens"])?]),
        );
    }
    Some(ledger)
}

/// What was used since `before`, unless the counts do not follow on it.
pub fn growth(before: Option<&Ledger>, now: Option<&Ledger>) -> Option<(u64, u64)> {
    let (before, now) = (before?, now?);
    let of = |entry: &Value, at: usize| entry[at].as_u64().unwrap_or_default();
    if before.keys().any(|model| !now.contains_key(model)) {
        return None;
    }
    let mut total = (0, 0);
    for (model, used) in now {
        let known = before.get(model).unwrap_or(&Value::Null);
        total.0 += of(used, 0).checked_sub(of(known, 0))?;
        total.1 += of(used, 1).checked_sub(of(known, 1))?;
    }
    Some(total)
}

/// What is known of a turn when it ends.
#[derive(Default)]
pub struct Turn<'a> {
    pub result: Option<&'a Value>,
    pub status: &'a str,
    pub has_subagents: bool,
    /// The usage of the parts before messages that came into the turn.
    pub earlier: &'a [Value],
    pub models: &'a [String],
    /// What all models used in the turn, its subagents' included.
    pub spent: Option<(u64, u64)>,
}

impl Turn<'_> {
    pub fn usage(&self) -> Value {
        let result = self.result.unwrap_or(&Value::Null);
        let last = &result["usage"];
        let thought = |usage: &Value| count(&usage["output_tokens_details"]["thinking_tokens"]);
        let sum = |last: &Value, of: &dyn Fn(&Value) -> Option<u64>| -> Value {
            let all = self.earlier.iter().chain([&result["usage"]]).filter_map(of);
            match self.earlier.is_empty() {
                true => last.clone(),
                false => all
                    .reduce(|sum, part| sum + part)
                    .map_or_else(|| last.clone(), Value::from),
            }
        };
        let of = |part: &'static str| sum(&last[part], &|usage| count(&usage[part]));
        let (input, cached, created, output) = (of(IN), of(CACHED), of(CREATED), of(OUT));
        let thinking = sum(&last["output_tokens_details"]["thinking_tokens"], &thought);
        let mut seen = json!({});
        if !self.models.is_empty() {
            seen["models"] = json!(self.models);
        }
        if result["local_command"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
        {
            seen["localCommand"] = true.into();
        }
        let parts = [&input, &cached, &created, &output];
        let counts = parts.map(count);
        let is_known = counts.iter().any(Option::is_some);
        let is_used = counts.iter().flatten().any(|count| *count > 0);
        let is_success = result["subtype"] == "success";
        if !is_known || (!is_success && !is_used) {
            return super::with(
                &json!({
                    "usageStatus": "unavailable",
                    "usageScope": "main_agent",
                    "hasSubagents": self.has_subagents,
                }),
                seen,
            );
        }
        let or_none = |value: &Value| {
            if value.is_null() {
                Some(0)
            } else {
                count(value)
            }
        };
        let total: Option<u64> = [count(&input), or_none(&cached), or_none(&created)]
            .into_iter()
            .sum();
        let output = count(&output);
        let mut usage = seen;
        if let (Some(spent), Some(total), Some(output)) = (self.spent, total, output)
            && let (Some(input), Some(output)) =
                (spent.0.checked_sub(total), spent.1.checked_sub(output))
        {
            usage["otherUsage"] = json!({ "inputTokens": input, "outputTokens": output });
        }
        usage["usageScope"] = "main_agent".into();
        for (name, part) in [
            ("cachedInputTokens", &cached),
            ("cacheCreationTokens", &created),
        ] {
            if let Some(count) = count(part) {
                usage[name] = count.into();
            }
        }
        if let (Some(thinking), Some(output)) = (count(&thinking), output) {
            usage["reasoningTokens"] = thinking.min(output).into();
        }
        usage["hasSubagents"] = self.has_subagents.into();
        let is_valid = parts
            .iter()
            .all(|part| part.is_null() || count(part).is_some());
        let is_complete = self.status == "completed"
            && is_success
            && count(&last[IN]).is_some()
            && count(&last[OUT]).is_some()
            && is_valid;
        usage["usageStatus"] = if is_complete { "complete" } else { "partial" }.into();
        for (name, count) in [("inputTokens", total), ("outputTokens", output)] {
            if let Some(count) = count {
                usage[name] = count.into();
            }
        }
        usage
    }
}

/// How many tokens a model holds, as the program reports it.
pub fn window_of(result: &Value, model: &str) -> Option<u64> {
    let plain = |name: &str| {
        thread::text(&name.into())
            .trim_end_matches("[1m]")
            .to_owned()
    };
    let models = result["modelUsage"].as_object()?;
    let mut found = models.iter().filter(|(name, _)| *name == model);
    let found = found
        .next()
        .or_else(|| models.iter().find(|(name, _)| plain(name) == plain(model)));
    found
        .and_then(|(_, used)| count(&used["contextWindow"]))
        .filter(|window| *window > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_are_counted_as_the_original_counts_them() {
        let cases: Value = serde_json::from_str(contract::CLAUDE_CASES_JSON).expect("json");
        for case in cases["usage"].as_array().expect("cases") {
            let input = &case["input"];
            let models = input["seen"]["models"].as_array().into_iter().flatten();
            let models: Vec<String> = models.map(|model| thread::text(model).to_owned()).collect();
            let spent = input["seen"]["ledger"].as_array().map(|pair| {
                (
                    pair[0].as_u64().expect("a count"),
                    pair[1].as_u64().expect("a count"),
                )
            });
            let turn = Turn {
                result: input.get("result"),
                status: thread::text(&input["status"]),
                has_subagents: input["hasSubagents"] == true,
                earlier: input["earlier"].as_array().expect("usages"),
                models: &models,
                spent,
            };
            assert_eq!(turn.usage(), case["usage"], "{input}");
        }
    }

    #[test]
    fn a_ledger_that_starts_again_says_nothing() {
        let result = |tokens: u64| {
            let used = json!({
                "inputTokens": tokens, "cacheReadInputTokens": 1, "cacheCreationInputTokens": 0,
                "outputTokens": tokens,
            });
            ledger(&json!({ "modelUsage": { "a": used } }))
        };
        assert_eq!(
            growth(Some(&Ledger::new()), result(4).as_ref()),
            Some((5, 4))
        );
        assert_eq!(growth(result(4).as_ref(), result(6).as_ref()), Some((2, 2)));
        assert_eq!(growth(result(6).as_ref(), result(4).as_ref()), None);
        assert_eq!(growth(None, result(4).as_ref()), None);
    }
}
