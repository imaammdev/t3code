//! What Claude Code says went wrong, as a thread tells it.

use serde_json::{Value, json};

use super::tools::{cut, text_of};
use crate::commands::thread;
use crate::contract_data::js_trim;

const LIMIT: &str = "Claude usage limit reached. Send the message again once the limit resets.";

fn failure(class: &str, message: String, code: Value, retryable: Value) -> Value {
    json!({ "class": class, "message": message, "code": code, "retryable": retryable })
}

/// A program's own words, marked as such.
fn quoted(text: &str) -> String {
    let text = js_trim(text);
    let names_itself = text
        .get(..6)
        .is_some_and(|start| start.eq_ignore_ascii_case("claude"))
        && !text[6..].starts_with(|sign: char| sign.is_alphanumeric() || sign == '_');
    match names_itself {
        true => text.to_owned(),
        false => format!("Claude Code: {text}"),
    }
}

fn is_out_of_usage(result: &Value) -> bool {
    let text = text_of(&result["result"]).to_lowercase();
    result["api_error_status"] == 429
        && (text.contains("usage limit") || text.contains("hit your limit"))
}

fn hint(result: &Value) -> Option<String> {
    if is_out_of_usage(result) {
        return Some(LIMIT.to_owned());
    }
    let text = text_of(&result["result"]);
    let text = cut(js_trim(&text), 500);
    (!text.is_empty()).then(|| quoted(text))
}

fn of_reason(result: &Value) -> Option<String> {
    let fixed = match thread::text(&result["terminal_reason"]) {
        "api_error" => {
            return Some(
                hint(result).unwrap_or("Claude gave up after repeated API errors.".into()),
            );
        }
        "blocking_limit" | "prompt_too_long" => {
            return Some(hint(result).unwrap_or("Claude stopped: the prompt exceeds the model's context window. Run /compact or start a new thread.".into()));
        }
        "malformed_tool_use_exhausted" => "Claude gave up after repeated malformed tool calls.",
        "budget_exhausted" => "Claude stopped: the turn's token budget was exhausted.",
        "structured_output_retry_exhausted" => {
            "Claude could not produce the requested structured output."
        }
        "tool_deferred_unavailable" => {
            "Claude could not resume a deferred tool call: the tool is no longer available."
        }
        "turn_setup_failed" => "Claude could not start the turn.",
        "rapid_refill_breaker" => {
            "Claude stopped: the context refilled too quickly after compaction."
        }
        "image_error" => "Claude stopped: an image in the conversation could not be processed.",
        "model_error" => "Claude stopped: the model returned an error.",
        _ => return None,
    };
    Some(fixed.to_owned())
}

fn errors(result: &Value) -> Vec<&str> {
    let errors = result["errors"].as_array().into_iter().flatten();
    errors.filter_map(Value::as_str).collect()
}

const ROOT_REFUSAL: &str =
    "--dangerously-skip-permissions cannot be used with root/sudo privileges for security reasons";

const NOT_FOUND: &str = "No conversation found with session ID:";
const LOST: &str = "Claude Code could not find this conversation to resume. Send the message again to continue in a new Claude session with this thread's history.";

fn lost() -> Value {
    failure("provider_error", LOST.to_owned(), Value::Null, Value::Null)
}

/// Whether the program did not have the conversation it was to go on with.
pub fn is_lost(failure: &Value) -> bool {
    failure["message"] == LOST
}

/// How a turn ended by its result.
pub fn status(result: &Value) -> &'static str {
    let reason = thread::text(&result["terminal_reason"]);
    if matches!(reason, "aborted_tools" | "aborted_streaming") {
        return "interrupted";
    }
    if result["subtype"] == "success" {
        let status = result["api_error_status"].as_i64();
        let has_failed = matches!(status, Some(429 | 529))
            || of_reason(result).is_some()
            || result["is_error"] == true;
        return if has_failed { "failed" } else { "completed" };
    }
    let errors = errors(result).join("\n").to_lowercase();
    match errors {
        errors if errors.contains("interrupt") => "interrupted",
        errors if errors.contains("cancel") => "cancelled",
        _ => "failed",
    }
}

pub fn of_result(result: &Value) -> Value {
    let is_success = result["subtype"] == "success";
    let is_gone = |error: &&str| error.starts_with(NOT_FOUND);
    if !is_success && self::errors(result).iter().any(is_gone) {
        return lost();
    }
    let (errors, is_error) = (errors(result), result["is_error"] == true);
    let listed = (errors.iter())
        .find(|error| !error.starts_with("[ede_diagnostic]"))
        .filter(|_| !is_success || is_error)
        .map(|error| quoted(error));
    let api = result["api_error_status"].as_i64();
    let structured = match api {
        Some(529) => Some("Claude API is overloaded (529). Try again shortly.".to_owned()),
        Some(429) if is_out_of_usage(result) => Some(LIMIT.to_owned()),
        Some(429) => Some("Claude API rate limit reached. Try again later.".to_owned()),
        _ => of_reason(result),
    };
    let class = match api {
        Some(429) => "usage_limit",
        _ => "provider_error",
    };
    let text = listed.or(structured).or_else(|| match is_success {
        true => hint(result),
        false => Some(errors.join("\n"))
            .filter(|all| !all.is_empty())
            .map(|all| quoted(&all)),
    });
    let code = match (is_success, api) {
        (false, _) => thread::text(&result["subtype"]).to_owned(),
        (true, Some(status)) => format!("api_error_{status}"),
        (true, None) => result["terminal_reason"]
            .as_str()
            .filter(|reason| *reason != "completed")
            .unwrap_or("sdk_result_error")
            .to_owned(),
    };
    let retryable = match api {
        Some(429 | 529) => true.into(),
        _ => Value::Null,
    };
    let text = text.unwrap_or_else(|| "The provider reported an error.".to_owned());
    failure(class, text, code.into(), retryable)
}

/// A request that failed and is tried again.
pub fn of_retry(message: &Value) -> Value {
    let (error, status) = (
        thread::text(&message["error"]),
        message["error_status"].as_i64(),
    );
    let detail = match (error, status) {
        ("unknown" | "server_error" | "", None) => "connection error".to_owned(),
        ("unknown" | "server_error" | "", Some(status)) => format!("server error ({status})"),
        (error, _) => error.replace('_', " "),
    };
    let class = match status {
        Some(429) => "usage_limit",
        None => "transport_error",
        Some(_) => "provider_error",
    };
    let code = status.map_or_else(|| error.to_owned(), |status| format!("api_error_{status}"));
    failure(
        class,
        format!("Claude API {detail}."),
        code.into(),
        true.into(),
    )
}

/// How the program ended. What it complained of can be private, so only the
/// one complaint that says what to do is passed on.
pub fn of_exit(code: Option<i32>, complaint: &str) -> Value {
    if complaint.contains(NOT_FOUND) {
        return lost();
    }
    let (said, code) = match code {
        Some(0) => (
            "Claude Code ended before its turn did.".to_owned(),
            "process_exited",
        ),
        Some(code) => (
            format!("Claude Code process exited with code {code}."),
            "process_exited_nonzero",
        ),
        None => (
            "Claude Code process terminated by a signal.".to_owned(),
            "process_killed_by_signal",
        ),
    };
    let said = match complaint.contains(ROOT_REFUSAL) {
        true => format!("Claude Code exited before it started: {ROOT_REFUSAL}"),
        false => said,
    };
    failure("transport_error", said, code.into(), Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_told_in_its_words() {
        let result = json!({
            "subtype": "error_during_execution", "is_error": true,
            "errors": ["[ede_diagnostic] x", "Something broke."],
        });
        assert_eq!(status(&result), "failed");
        assert_eq!(
            of_result(&result)["message"],
            "Claude Code: Something broke."
        );
        let result = json!({
            "subtype": "success", "is_error": true, "api_error_status": 529, "result": "x",
        });
        assert_eq!(of_result(&result)["code"], "api_error_529");
        let result = json!({ "subtype": "success", "terminal_reason": "aborted_streaming" });
        assert_eq!(status(&result), "interrupted");
        assert_eq!(quoted("Claude is out"), "Claude is out");
        assert_eq!(quoted("claudette"), "Claude Code: claudette");
    }
}
