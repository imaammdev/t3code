//! Keybindings, read side: the rules in `keybindings.json` compiled to the
//! shape clients use, merged with the defaults from the contract.

use std::collections::HashMap;
use std::hash::Hash;
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

const MAX_KEY_LENGTH: usize = 64;
const MAX_WHEN_LENGTH: usize = 256;
const MAX_WHEN_DEPTH: usize = 64;
const MAX_SCRIPT_ID_LENGTH: usize = 24;
const MAX_KEYBINDINGS: usize = 256;

struct Contract {
    commands: Vec<String>,
    defaults: Vec<Value>,
}

static CONTRACT: LazyLock<Contract> = LazyLock::new(|| {
    let data: Value = serde_json::from_str(contract::KEYBINDINGS_JSON).expect("contract data");
    let strings = |value: &Value| -> Vec<String> {
        let items = value.as_array().expect("an array");
        items
            .iter()
            .map(|item| item.as_str().expect("a string").to_owned())
            .collect()
    };
    Contract {
        commands: strings(&data["commands"]),
        defaults: data["defaults"].as_array().expect("an array").clone(),
    }
});

/// What a client is told about the keybindings in force.
#[derive(Debug, PartialEq)]
pub struct Keybindings {
    pub rules: Vec<Value>,
    /// Problems found in the file, in the contract's `ServerConfigIssue` shape.
    pub issues: Vec<Value>,
}

pub fn config_path(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("keybindings.json")
}

/// Reads `keybindings.json`. A missing file means the defaults.
pub fn load(state_dir: &Path) -> Keybindings {
    match std::fs::read_to_string(config_path(state_dir)) {
        Ok(text) => from_file_text(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => from_rules(vec![], vec![]),
        Err(error) => from_rules(
            vec![],
            vec![malformed(&format!("could not be read ({error})"))],
        ),
    }
}

pub fn from_file_text(text: &str) -> Keybindings {
    let entries = match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(entries)) => entries,
        Ok(_) => return from_rules(vec![], vec![malformed("expected JSON array")]),
        Err(error) => {
            return from_rules(
                vec![],
                vec![malformed(&format!("expected JSON array ({error})"))],
            );
        }
    };
    let mut rules = Vec::new();
    let mut issues = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match compile_entry(entry) {
            Ok(rule) => rules.push(rule),
            Err(detail) => issues.push(json!({
                "kind": "keybindings.invalid-entry",
                "index": index,
                "message": detail,
            })),
        }
    }
    from_rules(rules, issues)
}

fn malformed(detail: &str) -> Value {
    json!({ "kind": "keybindings.malformed-config", "message": detail })
}

/// A command the user bound replaces every default rule for that command.
fn from_rules(custom: Vec<Value>, issues: Vec<Value>) -> Keybindings {
    let custom = last(custom, MAX_KEYBINDINGS);
    if custom.is_empty() {
        return Keybindings {
            rules: CONTRACT.defaults.clone(),
            issues,
        };
    }
    let overridden = |rule: &Value| {
        custom
            .iter()
            .any(|bound| bound["command"] == rule["command"])
    };
    let mut rules: Vec<Value> = CONTRACT
        .defaults
        .iter()
        .filter(|rule| !overridden(rule))
        .cloned()
        .collect();
    rules.extend(custom);
    Keybindings {
        rules: last(rules, MAX_KEYBINDINGS),
        issues,
    }
}

fn last(mut rules: Vec<Value>, count: usize) -> Vec<Value> {
    let excess = rules.len().saturating_sub(count);
    rules.drain(..excess);
    rules
}

/// What tells two rules' shortcuts apart when a key press could match either:
/// the modifiers alone, since one press can match several key names. With
/// `composer`, Enter alone writes a line, so a plain Mod+Enter gains Shift.
fn modifiers(rule: &Value, mac: bool, composer: bool) -> [bool; 4] {
    let shortcut = &rule["shortcut"];
    let on = |key: &str| shortcut[key] == true;
    let sends = matches!(
        rule["command"].as_str(),
        Some("composer.sendAlternate" | "composer.sendBackground" | "composer.sendAndNextThread")
    );
    let plain_mod_enter = shortcut["key"] == "enter"
        && on("modKey")
        && !["metaKey", "ctrlKey", "altKey", "shiftKey"]
            .into_iter()
            .any(on);
    [
        on("metaKey") || (mac && on("modKey")),
        on("ctrlKey") || (!mac && on("modKey")),
        on("shiftKey") || (composer && sends && plain_mod_enter),
        on("altKey"),
    ]
}

/// Whether both lists hold the same rules in the same order within each group.
fn same_groups<K: Eq + Hash>(left: &[Value], right: &[Value], key: impl Fn(&Value) -> K) -> bool {
    let grouped = |rules| {
        let mut groups: HashMap<K, Vec<&Value>> = HashMap::new();
        for rule in rules {
            groups.entry(key(rule)).or_default().push(rule);
        }
        groups
    };
    grouped(left) == grouped(right)
}

/// The rules a client that knows the defaults cannot work out itself, or
/// `None` when leaving the rest out would change which rule wins.
pub fn overrides_only(rules: &[Value]) -> Option<Vec<Value>> {
    let command = |rule: &Value| rule["command"].as_str().map(str::to_owned);
    let of = |rules: &[Value], command: &Value| -> Vec<Value> {
        let same = rules.iter().filter(|rule| rule["command"] == *command);
        same.cloned().collect()
    };
    if rules == CONTRACT.defaults {
        return Some(Vec::new());
    }
    let overrides: Vec<Value> = rules
        .iter()
        .filter(|rule| of(rules, &rule["command"]) != of(&CONTRACT.defaults, &rule["command"]))
        .cloned()
        .collect();
    if overrides.len() >= rules.len() {
        return None;
    }
    let merged = from_rules(overrides.clone(), vec![]).rules;
    let same = merged.len() == rules.len()
        && same_groups(&merged, rules, command)
        && [(true, false), (true, true), (false, false), (false, true)]
            .into_iter()
            .all(|(mac, composer)| {
                same_groups(&merged, rules, |rule| modifiers(rule, mac, composer))
            });
    same.then_some(overrides)
}

fn compile_entry(entry: &Value) -> Result<Value, String> {
    let Value::Object(entry) = entry else {
        return Err("Expected an object with a key and a command.".into());
    };
    let text = |name: &str, max: usize| -> Result<Option<String>, String> {
        match entry.get(name) {
            None => Ok(None),
            Some(Value::String(text)) => {
                let text = trim(text);
                let length = text.encode_utf16().count();
                if (1..=max).contains(&length) {
                    Ok(Some(text.to_owned()))
                } else {
                    Err(format!("\"{name}\" must be 1 to {max} characters long."))
                }
            }
            Some(_) => Err(format!("\"{name}\" must be a string.")),
        }
    };
    let key = text("key", MAX_KEY_LENGTH)?.ok_or("\"key\" is missing.")?;
    let when = text("when", MAX_WHEN_LENGTH)?;
    let command = match entry.get("command") {
        Some(Value::String(command)) if is_command(command) => command,
        Some(Value::String(command)) => return Err(format!("Unknown command \"{command}\".")),
        _ => return Err("\"command\" is missing.".into()),
    };
    let invalid = || "Invalid keybinding rule".to_owned();
    let mut rule = Map::new();
    rule.insert("command".into(), Value::from(command.as_str()));
    rule.insert("shortcut".into(), parse_shortcut(&key).ok_or_else(invalid)?);
    if let Some(when) = when {
        rule.insert("whenAst".into(), parse_when(&when).ok_or_else(invalid)?);
    }
    Ok(Value::Object(rule))
}

/// What JavaScript's `trim` removes.
pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn is_command(command: &str) -> bool {
    if CONTRACT.commands.iter().any(|known| known == command) {
        return true;
    }
    // `script.<id>.run`, for a project's own scripts.
    let Some(id) = command
        .strip_prefix("script.")
        .and_then(|rest| rest.strip_suffix(".run"))
    else {
        return false;
    };
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=MAX_SCRIPT_ID_LENGTH).contains(&id.len())
        && id.starts_with(plain)
        && id.chars().all(|c| plain(c) || c == '-')
}

/// `mod+shift+k` as the modifiers and key it names. `++` at the end binds the
/// plus key itself.
pub fn parse_shortcut(value: &str) -> Option<Value> {
    let lowered = value.to_lowercase();
    let mut tokens: Vec<&str> = lowered.split('+').map(trim).collect();
    let mut trailing_empty = 0;
    while tokens.last() == Some(&"") {
        trailing_empty += 1;
        tokens.pop();
    }
    match trailing_empty {
        0 => {}
        2 => tokens.push("+"),
        _ => return None,
    }
    if tokens.is_empty() || tokens.iter().any(|token| token.is_empty()) {
        return None;
    }
    let (mut meta, mut ctrl, mut shift, mut alt, mut modifier) =
        (false, false, false, false, false);
    let mut key: Option<&str> = None;
    for token in tokens {
        match token {
            "cmd" | "meta" => meta = true,
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" | "option" => alt = true,
            "mod" => modifier = true,
            _ if key.is_some()
                || token.contains(|c: char| c.is_whitespace() || c == '\u{feff}') =>
            {
                return None;
            }
            "space" => key = Some(" "),
            "esc" => key = Some("escape"),
            _ => key = Some(token),
        }
    }
    Some(json!({
        "key": key?,
        "metaKey": meta,
        "ctrlKey": ctrl,
        "shiftKey": shift,
        "altKey": alt,
        "modKey": modifier,
    }))
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Identifier(String),
    Not,
    And,
    Or,
    Open,
    Close,
}

fn tokenize_when(expression: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = expression;
    while let Some(current) = rest.chars().next() {
        if current.is_whitespace() || current == '\u{feff}' {
            rest = &rest[current.len_utf8()..];
        } else if let Some(after) = rest.strip_prefix("&&") {
            tokens.push(Token::And);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("||") {
            tokens.push(Token::Or);
            rest = after;
        } else if let Some(token) = match current {
            '!' => Some(Token::Not),
            '(' => Some(Token::Open),
            ')' => Some(Token::Close),
            _ => None,
        } {
            tokens.push(token);
            rest = &rest[1..];
        } else if current.is_ascii_alphabetic() || current == '_' {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || "_.-".contains(c)))
                .unwrap_or(rest.len());
            tokens.push(Token::Identifier(rest[..end].to_owned()));
            rest = &rest[end..];
        } else {
            return None;
        }
    }
    Some(tokens)
}

/// `a && !(b || c)` as a tree. `||` binds loosest, then `&&`, then `!`.
pub fn parse_when(expression: &str) -> Option<Value> {
    let tokens = tokenize_when(expression)?;
    if tokens.is_empty() {
        return None;
    }
    let mut parser = WhenParser { tokens, index: 0 };
    let tree = parser.or(0)?;
    (parser.index == parser.tokens.len()).then_some(tree)
}

struct WhenParser {
    tokens: Vec<Token>,
    index: usize,
}

impl WhenParser {
    fn take(&mut self, token: &Token) -> bool {
        let found = self.tokens.get(self.index) == Some(token);
        self.index += usize::from(found);
        found
    }

    fn or(&mut self, depth: usize) -> Option<Value> {
        let mut left = self.and(depth)?;
        while self.take(&Token::Or) {
            left = json!({ "type": "or", "left": left, "right": self.and(depth)? });
        }
        Some(left)
    }

    fn and(&mut self, depth: usize) -> Option<Value> {
        let mut left = self.unary(depth)?;
        while self.take(&Token::And) {
            left = json!({ "type": "and", "left": left, "right": self.unary(depth)? });
        }
        Some(left)
    }

    fn unary(&mut self, depth: usize) -> Option<Value> {
        let mut nots = 0;
        while self.take(&Token::Not) {
            nots += 1;
            if nots > MAX_WHEN_DEPTH {
                return None;
            }
        }
        let mut node = self.primary(depth)?;
        for _ in 0..nots {
            node = json!({ "type": "not", "node": node });
        }
        Some(node)
    }

    fn primary(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_WHEN_DEPTH {
            return None;
        }
        match self.tokens.get(self.index)?.clone() {
            Token::Identifier(name) => {
                self.index += 1;
                Some(json!({ "type": "identifier", "name": name }))
            }
            Token::Open => {
                self.index += 1;
                let inner = self.or(depth + 1)?;
                self.take(&Token::Close).then_some(inner)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_file_or_an_empty_one_gives_the_defaults() {
        let defaults = from_file_text("[]");
        assert_eq!(defaults.rules, CONTRACT.defaults);
        assert!(defaults.issues.is_empty());
        assert!(defaults.rules.len() > 50);
    }

    #[test]
    fn shortcuts_parse_like_the_reference() {
        let shortcut = |value| parse_shortcut(value).map(|shortcut| shortcut.to_string());
        assert_eq!(
            shortcut("Mod+Shift+K").unwrap(),
            r#"{"key":"k","metaKey":false,"ctrlKey":false,"shiftKey":true,"altKey":false,"modKey":true}"#
        );
        assert_eq!(parse_shortcut("ctrl++").unwrap()["key"], "+");
        assert_eq!(parse_shortcut("cmd + space").unwrap()["key"], " ");
        assert_eq!(parse_shortcut("esc").unwrap()["key"], "escape");
        for invalid in ["", "mod+", "mod+a+b", "+a", "mod+++", "shift"] {
            assert_eq!(shortcut(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn when_expressions_parse_with_the_usual_precedence() {
        assert_eq!(
            parse_when("a || !b && (c||d)").unwrap(),
            json!({
                "type": "or",
                "left": { "type": "identifier", "name": "a" },
                "right": {
                    "type": "and",
                    "left": { "type": "not", "node": { "type": "identifier", "name": "b" } },
                    "right": {
                        "type": "or",
                        "left": { "type": "identifier", "name": "c" },
                        "right": { "type": "identifier", "name": "d" },
                    },
                },
            })
        );
        for invalid in ["", "a &&", "(a", "a b", "a & b", "9a", "!"] {
            assert_eq!(parse_when(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn a_bound_command_replaces_its_defaults_and_bad_entries_are_reported() {
        let loaded = from_file_text(
            r#"[
                { "key": "mod+9", "command": "sidebar.toggle" },
                { "key": "mod+r", "command": "script.build-all.run", "when": "!terminalFocus" },
                { "key": "mod+a+b", "command": "sidebar.toggle" },
                { "key": "mod+x", "command": "not.a.command" },
                "nonsense"
            ]"#,
        );
        let toggles: Vec<&Value> = loaded
            .rules
            .iter()
            .filter(|rule| rule["command"] == "sidebar.toggle")
            .collect();
        assert_eq!(toggles.len(), 1);
        assert_eq!(toggles[0]["shortcut"]["key"], "9");
        assert_eq!(
            loaded.rules.last().unwrap()["command"],
            "script.build-all.run"
        );
        let indexes: Vec<&Value> = loaded.issues.iter().map(|issue| &issue["index"]).collect();
        assert_eq!(indexes, [2, 3, 4]);
        assert_eq!(loaded.issues[0]["kind"], "keybindings.invalid-entry");
    }

    #[test]
    fn a_file_that_is_not_a_list_is_reported_and_the_defaults_stay() {
        let loaded = from_file_text("{}");
        assert_eq!(loaded.rules, CONTRACT.defaults);
        assert_eq!(loaded.issues[0]["kind"], "keybindings.malformed-config");
    }

    #[test]
    fn only_overrides_are_sent_when_the_rest_can_be_worked_out() {
        assert_eq!(overrides_only(&CONTRACT.defaults), Some(vec![]));
        let bound = from_file_text(r#"[{ "key": "mod+9", "command": "sidebar.toggle" }]"#).rules;
        let overrides = overrides_only(&bound).unwrap();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0]["command"], "sidebar.toggle");

        // A list the defaults do not lead to again is sent whole.
        let mut missing = CONTRACT.defaults.clone();
        missing.remove(0);
        assert_eq!(overrides_only(&missing), None);
        let mut reordered = bound;
        reordered.reverse();
        assert_eq!(overrides_only(&reordered), None);
        assert_eq!(overrides_only(&[]), None);
    }
}
