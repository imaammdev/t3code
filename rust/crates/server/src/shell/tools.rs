//! What a tool call's name and output say, as far as a shell row needs it.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::CONTRACT;
use crate::keybindings::trim;

const SERVER_ALIASES: [&str; 5] = [
    "t3-code",
    "t3_code",
    "t3code",
    "t3-code-direct",
    "t3_code_direct",
];

fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static DONE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\s+(?:complete|completed)\s*$"));
static MCP_NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^mcp__(.+?)__(.+)$"));
static NAMESPACED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)^(?:t3[-_]code[-_]direct|t3-code|t3_code|t3code)(?:[.:/]|\s*·\s*)(.+)$")
});
static PREFIXED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^(?:mcp[-_]{1,2})?t3[-_ ]?code(?:__|[-_.:/ ])(.+)$"));

/// The T3 tool a provider's tool name stands for, if it is one.
pub fn t3_tool(name: &str) -> Option<&'static str> {
    let label = DONE_SUFFIX.replace(name, "");
    let label = trim(&label);
    let known = |name: &str| {
        CONTRACT
            .t3_tools
            .iter()
            .find(|tool| *tool == name)
            .map(String::as_str)
    };
    if let Some(parts) = MCP_NAME.captures(label) {
        let server = parts[1].to_lowercase();
        return SERVER_ALIASES
            .contains(&server.as_str())
            .then(|| known(&parts[2]))?;
    }
    if let Some(parts) = NAMESPACED.captures(label) {
        return known(&parts[1]);
    }
    let candidate = PREFIXED
        .captures(label)
        .map_or(label, |parts| parts.get(1).expect("the tool").as_str());
    if let Some(tool) = known(candidate) {
        return Some(tool);
    }
    // Some prefixes hold underscores of their own; the longest known name wins.
    if !label
        .get(..8)
        .is_some_and(|start| start.eq_ignore_ascii_case("t3-code-"))
    {
        return None;
    }
    CONTRACT
        .t3_tools
        .iter()
        .filter(|tool| {
            label
                .strip_suffix(tool.as_str())
                .is_some_and(|rest| rest.ends_with('_'))
        })
        .max_by_key(|tool| tool.len())
        .map(String::as_str)
}

pub(crate) const MAX_PARSED_BYTES: usize = 16_384;
const MAX_BLOCKS: usize = 32;
const MAX_DEPTH: usize = 4;
const MAX_NODES: usize = 128;
const MAX_SENT_MESSAGE: usize = 4_000;
/// A terminal tool's result follows this line in its output.
const TERMINAL_MARKER: &str = "\nCommand output:\n";

struct Budget {
    bytes: usize,
    nodes: usize,
    exceeded: bool,
}

#[derive(Default)]
pub(crate) struct Envelope {
    pub data: Option<Value>,
    pub failed: bool,
}

/// What a tool answered, read from at most `bytes` of text. There is no data
/// when that was not enough.
pub(crate) fn unwrap_result(output: &Value, bytes: usize) -> Envelope {
    let mut budget = Budget {
        bytes,
        nodes: MAX_NODES,
        exceeded: false,
    };
    let mut result = read_result(output, &mut budget, 0);
    if budget.exceeded {
        result.data = None;
    }
    result
}

/// Unwraps a tool result from the text, content blocks and objects providers
/// wrap it in, giving up past a fixed amount of work.
fn read_result(value: &Value, budget: &mut Budget, depth: usize) -> Envelope {
    if depth > MAX_DEPTH || budget.nodes == 0 {
        budget.exceeded = true;
        return Envelope::default();
    }
    budget.nodes -= 1;
    match value {
        Value::String(text) => {
            if text.len() > budget.bytes {
                budget.exceeded = true;
                return Envelope::default();
            }
            budget.bytes -= text.len();
            if !text
                .trim_start_matches(['\t', '\n', '\r', ' '])
                .starts_with(['{', '[', '"'])
            {
                return Envelope::default();
            }
            match serde_json::from_str::<Value>(text) {
                Ok(parsed) => read_result(&parsed, budget, depth + 1),
                Err(_) => Envelope::default(),
            }
        }
        Value::Array(blocks) => {
            let mut found = Envelope::default();
            if blocks.len() > MAX_BLOCKS {
                budget.exceeded = true;
                return found;
            }
            for block in blocks {
                let text = &block["text"];
                let text = match &text["text"] {
                    Value::Null => text,
                    nested => nested,
                };
                let result = read_result(text, budget, depth + 1);
                found.data = found.data.or(result.data);
                found.failed |= result.failed;
                if budget.exceeded {
                    break;
                }
            }
            found
        }
        Value::Object(object) => {
            let failed = value["isError"] == true
                || value["is_error"] == true
                || value["_tag"] == "OrchestratorMcpFailure"
                || !value["error"].is_null();
            let given = ["structuredContent", "content"]
                .iter()
                .find_map(|key| object.get(*key).filter(|content| !content.is_null()));
            let printed = value["output"]
                .as_str()
                .and_then(|output| output.split_once(TERMINAL_MARKER))
                .map(|(_, printed)| Value::from(printed));
            match given.or(printed.as_ref()) {
                Some(content) => {
                    let nested = read_result(content, budget, depth + 1);
                    Envelope {
                        data: nested.data,
                        failed: failed || nested.failed,
                    }
                }
                None => Envelope {
                    data: Some(value.clone()),
                    failed,
                },
            }
        }
        _ => Envelope::default(),
    }
}

fn shows_message(data: &Value) -> bool {
    data["sentMessage"].as_str().is_some_and(|message| {
        !trim(message).is_empty() && message.encode_utf16().count() <= MAX_SENT_MESSAGE
    })
}

fn shows_page(data: &Value) -> bool {
    let page = &data["htmlRender"];
    page["attachmentId"]
        .as_str()
        .is_some_and(|id| (1..=256).contains(&id.encode_utf16().count()))
        && page["title"].is_string()
        && page["height"].is_number()
}

/// Whether a tool call showed the user a message or a page, which counts as
/// the run's reply.
pub fn is_reply(tool_name: Option<&str>, output: &Value) -> bool {
    let Some(name) = tool_name else { return false };
    // OpenCode reports a script's nested tool calls as one item named `execute`.
    let script = name == "execute";
    let tool = t3_tool(name);
    let message = script || tool == Some("send_to_user");
    let page = script || tool == Some("html_render");
    if !message && !page {
        return false;
    }
    let result = unwrap_result(output, MAX_PARSED_BYTES);
    if result.failed {
        return false;
    }
    result
        .data
        .is_some_and(|data| (message && shows_message(&data)) || (page && shows_page(&data)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tool_names_resolve_through_every_provider_prefix() {
        for name in [
            "t3_thread_wait",
            "mcp__t3-code__t3_thread_wait",
            "mcp__T3_Code_Direct__t3_thread_wait",
            "t3-code.t3_thread_wait",
            "t3code · t3_thread_wait",
            "mcp_t3-code_t3_thread_wait",
            "t3_code/t3_thread_wait completed",
            "t3-code-some_prefix_t3_thread_wait",
        ] {
            assert_eq!(t3_tool(name), Some("t3_thread_wait"), "{name}");
        }
        for name in ["Bash", "mcp__other__t3_thread_wait", "t3-code.unknown", ""] {
            assert_eq!(t3_tool(name), None, "{name}");
        }
    }

    #[test]
    fn a_sent_message_is_a_reply_however_it_is_wrapped() {
        let sent = json!({ "sentMessage": "hi" });
        let text = sent.to_string();
        for output in [
            sent.clone(),
            json!(text),
            json!({ "structuredContent": sent }),
            json!({ "content": [{ "type": "text", "text": text }] }),
            json!([{ "text": { "text": text } }]),
            json!({ "output": format!("12:00\nCommand output:\n{text}") }),
        ] {
            assert!(is_reply(Some("send_to_user"), &output), "{output}");
        }
        assert!(is_reply(Some("execute"), &sent));
        assert!(!is_reply(Some("html_render"), &sent));
        assert!(!is_reply(Some("Bash"), &sent));
        assert!(!is_reply(None, &sent));
        for output in [
            json!({ "sentMessage": " " }),
            json!({ "sentMessage": "x".repeat(4_001) }),
            json!({ "isError": true, "structuredContent": sent }),
            json!("not json"),
            json!(vec![json!({ "text": text }); 33]),
        ] {
            assert!(!is_reply(Some("send_to_user"), &output));
        }
    }

    #[test]
    fn a_rendered_page_is_a_reply_only_when_it_can_be_shown() {
        let page = json!({ "htmlRender": { "attachmentId": "a", "title": "T", "height": 100 } });
        assert!(is_reply(Some("html_render"), &page));
        let broken = json!({ "htmlRender": { "attachmentId": "", "title": "T", "height": 100 } });
        assert!(!is_reply(Some("html_render"), &broken));
    }
}
