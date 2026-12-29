//! Checks and converts settings the way the original's schemas do, by walking
//! the same schemas exported as numbered nodes. The words a client reads when
//! something does not fit are the original's.

use std::collections::HashMap;
use std::sync::LazyLock;

use icu_normalizer::ComposingNormalizerBorrowed;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::contract_data::js_trim;
use crate::js_value::{normalized, ordered};

#[derive(Deserialize)]
struct Codecs {
    roots: Roots,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Roots {
    file: usize,
    decode: usize,
    encode: usize,
    provider_instance_id: usize,
    secret_reference: usize,
    keybinding_rule: usize,
    keybinding_entries: usize,
    legacy: usize,
    project_scripts: usize,
    model_selection: usize,
    payloads: HashMap<String, usize>,
    secret_provider_configs: HashMap<String, usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    tag: Tag,
    #[serde(default)]
    message: String,
    #[serde(default)]
    checks: Vec<Check>,
    #[serde(default)]
    encoding_checks: Vec<Check>,
    #[serde(default)]
    links: Vec<Link>,
    #[serde(default)]
    fields: Vec<Field>,
    #[serde(default)]
    rest: Vec<Rest>,
    item: Option<usize>,
    #[serde(default)]
    members: Vec<Member>,
    literal: Option<Value>,
    #[serde(default)]
    parts: Vec<Part>,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
enum Tag {
    Objects,
    Arrays,
    Union,
    Literal,
    TemplateLiteral,
    String,
    Number,
    Boolean,
    Null,
    Undefined,
    Unknown,
}

#[derive(Deserialize)]
struct Link {
    to: usize,
    convert: Convert,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Convert {
    Pass,
    Trim,
    TrimAscii,
    Undefined,
    ModelSelection,
    OptionsArray,
    /// The other direction of a form that is only ever read.
    Unused,
    OmitNull,
    ValidOrAbsent,
    VariableIn,
    VariableOut,
    Strings,
    WritingStyle,
    Default(Value),
    ValidOr(Value),
    Replace(Value, Value),
    #[serde(untagged)]
    ValidOrBoth {
        #[serde(rename = "validOr")]
        valid_or: Value,
        absent: Value,
    },
}

#[derive(Deserialize)]
struct Field {
    name: String,
    #[serde(rename = "type")]
    node: usize,
    #[serde(default)]
    optional: bool,
    /// Has no conversion, so an absent value needs no visit.
    #[serde(default)]
    plain: bool,
}

#[derive(Deserialize)]
struct Rest {
    key: usize,
    #[serde(rename = "type")]
    node: usize,
}

/// One form of a union, and what the value must look like to be tried as it.
#[derive(Deserialize)]
struct Member {
    #[serde(rename = "type")]
    node: usize,
    literal: Option<Value>,
    #[serde(default)]
    tags: Vec<(String, Value)>,
    #[serde(default)]
    types: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Part {
    Text(String),
    Slot {
        #[serde(rename = "type")]
        node: usize,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Check {
    rule: Rule,
    message: String,
    source: Option<String>,
    max_length: Option<usize>,
    min_length: Option<usize>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    exclusive_minimum: Option<f64>,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Rule {
    IsMaxLength,
    IsMinLength,
    IsBetween,
    IsInt,
    IsFinite,
    IsGreaterThan,
    IsGreaterThanOrEqualTo,
    IsLessThanOrEqualTo,
    TurnRange,
    Pattern,
    NonBlank,
    NonBlankAscii,
    UniqueHosts,
    CustomWords,
    IdleWithinSession,
    ReservedName,
    NotLocalHost,
    PlainUrl,
    AccountName,
}

static CODECS: LazyLock<Codecs> =
    LazyLock::new(|| serde_json::from_str(contract::SETTINGS_CODECS_JSON).expect("contract data"));
static PATTERNS: LazyLock<HashMap<&'static str, Regex>> = LazyLock::new(|| {
    let checks = CODECS.nodes.iter().flat_map(|node| {
        let both = node.checks.iter().chain(&node.encoding_checks);
        both.filter_map(|check| check.source.as_deref())
    });
    checks
        .map(|source| {
            // JavaScript's `\d` is ASCII, and its `$` matches only at the end.
            let pattern = source.replace(r"\d", "[0-9]");
            (source, Regex::new(&pattern).expect("a pattern"))
        })
        .collect()
});
static RESERVED_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    serde_json::from_value(super::RULES["reservedMcpServers"].clone()).expect("contract data")
});
static ACCOUNT_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^[A-Za-z0-9][A-Za-z0-9._-]*$").expect("a pattern"));

/// What is wrong, and where. A value no form of a union fits has one per form.
type Problems = Vec<(String, String)>;
/// `None` is a value that is absent, or `undefined`.
type Parsed = Result<Option<Value>, Problems>;

fn is_ascii_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ')
}

fn told(problems: Problems) -> String {
    let lines = problems.into_iter().map(|(message, at)| match at.as_str() {
        "" => message,
        at => format!("{message}\n  at {at}"),
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn required(root: usize, input: Value) -> Result<Value, String> {
    let parsed = parse(root, Some(input)).map_err(told)?;
    parsed.ok_or_else(|| "Missing key".to_owned())
}

/// `settings.json` as read, which takes a few forms an update may not use.
pub fn from_file(input: Value) -> Result<Value, String> {
    required(CODECS.roots.file, input)
}

/// Settings as a client or the file holds them, in the form the server uses:
/// every key present, and each reference to a secret where its value would be.
pub fn decode(input: Value) -> Result<Value, String> {
    required(CODECS.roots.decode, input)
}

/// The settings (or some of them) as a client and the file hold them.
pub fn encode(settings: Value) -> Result<Value, String> {
    required(CODECS.roots.encode, settings)
}

/// The payload of a call that writes, as the contract decodes it.
pub fn payload(tag: &str, input: &Value) -> Result<Value, String> {
    required(CODECS.roots.payloads[tag], normalized(input.clone()))
}

pub fn is_provider_instance_id(text: &str) -> bool {
    parse(CODECS.roots.provider_instance_id, Some(text.into())).is_ok()
}

/// `{provider, reference}`, both well-formed: the name of a secret, not a secret.
pub fn is_secret_reference(value: &Value) -> bool {
    value.is_object() && parse(CODECS.roots.secret_reference, Some(value.clone())).is_ok()
}

pub fn keybinding_rule(entry: &Value) -> Result<Value, String> {
    required(CODECS.roots.keybinding_rule, entry.clone())
}

pub fn keybinding_entries(value: Value) -> Result<Value, String> {
    required(CODECS.roots.keybinding_entries, value)
}

/// Keys of `settings.json` that older versions used.
pub fn legacy(file: Value) -> Result<Value, String> {
    required(CODECS.roots.legacy, file)
}

/// A project's scripts as its database row holds them.
pub fn project_scripts(value: Value) -> Option<Value> {
    parse(CODECS.roots.project_scripts, Some(value)).ok()?
}

pub fn model_selection(value: Value) -> Option<Value> {
    parse(CODECS.roots.model_selection, Some(value)).ok()?
}

/// Whether `config` suits a kind of secret provider; `None` for an unknown kind.
pub fn is_secret_provider_config(kind: &str, config: Option<&Value>) -> Option<bool> {
    let root = CODECS.roots.secret_provider_configs.get(kind)?;
    Some(config.is_some_and(|config| parse(*root, Some(config.clone())).is_ok()))
}

pub fn known_secret_provider(kind: &str) -> bool {
    CODECS.roots.secret_provider_configs.contains_key(kind)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

fn wrong(message: &str) -> Parsed {
    Err(vec![(message.to_owned(), String::new())])
}

fn under(problems: Problems, key: &str) -> Problems {
    let moved = problems
        .into_iter()
        .map(|(message, at)| (message, format!("{key}{at}")));
    moved.collect()
}

fn parse(index: usize, input: Option<Value>) -> Parsed {
    let node = &CODECS.nodes[index];
    let mut value = input;
    for (position, link) in node.links.iter().enumerate() {
        value = parse(link.to, value)?;
        // A conversion that asks whether the value fits asks the next step.
        let fits = |value: Value| match node.links.get(position + 1) {
            Some(next) => parse(next.to, Some(value)),
            None => own(node, Some(value)),
        };
        value = convert(&link.convert, value, fits)?;
    }
    own(node, value)
}

fn convert(how: &Convert, value: Option<Value>, fits: impl Fn(Value) -> Parsed) -> Parsed {
    let valid = |value: Value, otherwise: Option<Value>| {
        if fits(value.clone()).is_ok_and(|parsed| parsed.is_some()) {
            Some(value)
        } else {
            otherwise
        }
    };
    let Some(value) = value else {
        return Ok(match how {
            Convert::Default(default) => Some(default.clone()),
            Convert::ValidOrBoth { absent, .. } => Some(absent.clone()),
            _ => None,
        });
    };
    Ok(match how {
        Convert::Pass | Convert::Default(_) => Some(value),
        Convert::Trim => Some(match value {
            Value::String(text) => Value::from(js_trim(&text)),
            other => other,
        }),
        Convert::TrimAscii => Some(match value {
            Value::String(text) => Value::from(text.trim_matches(is_ascii_space)),
            other => other,
        }),
        Convert::Undefined => None,
        Convert::OmitNull => Some(value).filter(|value| !value.is_null()),
        Convert::ValidOrAbsent => valid(value, None),
        Convert::ValidOr(otherwise)
        | Convert::ValidOrBoth {
            valid_or: otherwise,
            ..
        } => valid(value, Some(otherwise.clone())),
        Convert::Replace(from, to) => Some(if value == *from { to.clone() } else { value }),
        Convert::Strings => Some(match value {
            Value::Array(items) => items.into_iter().filter(Value::is_string).collect(),
            other => other,
        }),
        Convert::WritingStyle => {
            let text = value.as_str().unwrap_or_default();
            Some(json!({
                "mode": if text.is_empty() { "repo_conventions" } else { "custom" },
                "customInstructions": text,
                "followChangeRequestTemplates": true,
            }))
        }
        Convert::ModelSelection => {
            let mut raw = object(value);
            let mut present = |key: &str| raw.shift_remove(key).filter(|value| !value.is_null());
            let older = present("provider");
            // The original leaves `undefined` under the key, which is not a string.
            let Some(instance) = present("instanceId").or(older) else {
                let at = r#"["instanceId"]"#.to_owned();
                return Err(vec![("Expected string".to_owned(), at)]);
            };
            let mut selection = Map::from_iter([("instanceId".to_owned(), instance)]);
            for key in ["model", "options"] {
                if let Some(value) = present(key) {
                    selection.insert(key.to_owned(), value);
                }
            }
            Some(selection.into())
        }
        Convert::OptionsArray => {
            let options = object(value).into_iter().filter_map(|(key, value)| {
                let value = match &value {
                    Value::String(text) => Value::from(js_trim(text)),
                    Value::Bool(_) => value,
                    _ => return None,
                };
                let id = js_trim(&key);
                (!id.is_empty() && value != "").then(|| json!({ "id": id, "value": value }))
            });
            Some(options.collect())
        }
        Convert::VariableIn => {
            let mut variable = object(value);
            if let Some(reference) = variable.shift_remove("secret") {
                variable.insert("value".into(), reference);
                variable.insert("sensitive".into(), true.into());
            }
            Some(variable.into())
        }
        Convert::VariableOut => {
            let mut variable = object(value);
            if variable.get("value").is_some_and(Value::is_object) {
                let reference = variable.insert("value".into(), "".into());
                variable.insert("secret".into(), reference.expect("just looked at"));
            }
            Some(variable.into())
        }
        Convert::Unused => return wrong("Expected a form that can be written"),
    })
}

fn own(node: &Node, input: Option<Value>) -> Parsed {
    let Some(input) = input else {
        return Ok(None);
    };
    checked(&node.encoding_checks, &input)?;
    let value = shape(node, input)?;
    if let Some(value) = &value {
        checked(&node.checks, value)?;
    }
    Ok(value)
}

fn shape(node: &Node, input: Value) -> Parsed {
    let fits = match node.tag {
        Tag::Unknown => true,
        Tag::String => input.is_string(),
        Tag::Number => input.is_number(),
        Tag::Boolean => input.is_boolean(),
        Tag::Null => input.is_null(),
        Tag::Undefined => false,
        Tag::Literal => node.literal.as_ref() == Some(&input),
        Tag::TemplateLiteral => input.as_str().is_some_and(|text| fills(&node.parts, text)),
        Tag::Objects => return fields(node, input),
        Tag::Arrays => return items(node, input),
        Tag::Union => return union(node, input),
    };
    if fits {
        Ok(Some(input))
    } else {
        wrong(&node.message)
    }
}

/// `script.<id>.run`: fixed text around one checked part.
fn fills(parts: &[Part], text: &str) -> bool {
    let [Part::Text(start), Part::Slot { node }, Part::Text(end)] = parts else {
        return false;
    };
    text.strip_prefix(start.as_str())
        .and_then(|rest| rest.strip_suffix(end.as_str()))
        .is_some_and(|slot| parse(*node, Some(slot.into())).is_ok())
}

fn fields(node: &Node, input: Value) -> Parsed {
    let Value::Object(mut input) = input else {
        return wrong(&node.message);
    };
    let mut out = Map::new();
    for field in &node.fields {
        let value = input.get_mut(&field.name).map(Value::take);
        if value.is_none() && field.optional && field.plain {
            continue;
        }
        let at = || format!("[{}]", Value::from(field.name.as_str()));
        match parse(field.node, value).map_err(|problems| under(problems, &at()))? {
            Some(value) => {
                out.insert(field.name.clone(), value);
            }
            None if field.optional => {}
            None => return Err(vec![("Missing key".to_owned(), at())]),
        }
    }
    let known = |key: &str| node.fields.iter().any(|field| field.name == key);
    for rest in &node.rest {
        for (key, value) in &input {
            let at = |problems| under(problems, &format!("[{}]", Value::from(key.as_str())));
            let name = parse(rest.key, Some(key.as_str().into())).map_err(at)?;
            let name = name.and_then(|name| name.as_str().map(str::to_owned));
            let value = parse(rest.node, Some(value.clone())).map_err(at)?;
            if let (Some(name), Some(value)) = (name, value)
                && !known(key)
                && !known(&name)
            {
                out.insert(name, value);
            }
        }
    }
    if !node.rest.is_empty() {
        out = ordered(out);
    }
    Ok(Some(out.into()))
}

fn items(node: &Node, input: Value) -> Parsed {
    let Value::Array(input) = input else {
        return wrong(&node.message);
    };
    let item = node.item.expect("contract data");
    let mut out = Vec::with_capacity(input.len());
    for (index, value) in input.into_iter().enumerate() {
        let parsed = parse(item, Some(value));
        // An entry a newer version wrote reads as absent and is left out.
        out.extend(parsed.map_err(|problems| under(problems, &format!("[{index}]")))?);
    }
    Ok(Some(out.into()))
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn union(node: &Node, input: Value) -> Parsed {
    let kind = type_name(&input);
    let worth_trying = |member: &&Member| {
        if let Some(literal) = &member.literal {
            return *literal == input;
        }
        if member.tags.is_empty() {
            return member.types.iter().any(|name| name == kind);
        }
        let mut seen = false;
        input.is_object()
            && member.tags.iter().all(|(key, literal)| {
                let found = input.get(key);
                seen |= found.is_some();
                found.is_none_or(|found| found == literal)
            })
            && seen
    };
    let mut problems = Vec::new();
    for member in node.members.iter().filter(worth_trying) {
        match parse(member.node, Some(input.clone())) {
            Ok(value) => return Ok(value),
            Err(found) => problems.extend(found),
        }
    }
    if problems.is_empty() {
        return wrong(&node.message);
    }
    Err(problems)
}

fn checked(checks: &[Check], value: &Value) -> Result<(), Problems> {
    for check in checks {
        if !holds(check, value) {
            let name = value.as_str().unwrap_or_default();
            return Err(vec![(check.message.replace("{name}", name), String::new())]);
        }
    }
    Ok(())
}

fn holds(check: &Check, value: &Value) -> bool {
    let text = value.as_str().unwrap_or_default();
    let number = value.as_f64().unwrap_or(f64::NAN);
    let length = || match value {
        Value::Array(items) => items.len(),
        _ => text.encode_utf16().count(),
    };
    match check.rule {
        Rule::IsMaxLength => check.max_length.is_none_or(|most| length() <= most),
        Rule::IsMinLength => check.min_length.is_none_or(|least| length() >= least),
        Rule::IsBetween => {
            check.minimum.is_none_or(|least| number >= least)
                && check.maximum.is_none_or(|most| number <= most)
        }
        Rule::IsInt => number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0,
        Rule::IsFinite => number.is_finite(),
        Rule::IsGreaterThan => check.exclusive_minimum.is_none_or(|least| number > least),
        Rule::IsGreaterThanOrEqualTo => check.minimum.is_none_or(|least| number >= least),
        Rule::IsLessThanOrEqualTo => check.maximum.is_none_or(|most| number <= most),
        Rule::TurnRange => value["fromTurnCount"].as_f64() <= value["toTurnCount"].as_f64(),
        Rule::Pattern => PATTERNS[check.source.as_deref().expect("contract data")].is_match(text),
        Rule::NonBlank => !js_trim(text).is_empty(),
        Rule::NonBlankAscii => !text.trim_matches(is_ascii_space).is_empty(),
        Rule::ReservedName => !RESERVED_NAMES.iter().any(|name| name == text),
        Rule::NotLocalHost => text != "local",
        Rule::AccountName => ACCOUNT_NAME.is_match(text),
        Rule::UniqueHosts => unique(list(value).iter().map(|host| host["id"].to_string())),
        Rule::IdleWithinSession => {
            value["idleMinutes"].as_f64() < value["maxSessionMinutes"].as_f64()
        }
        Rule::CustomWords => {
            let spellings = list(value)
                .iter()
                .flat_map(|entry| std::iter::once(&entry["term"]).chain(list(&entry["aliases"])));
            let words: Vec<String> = spellings
                .map(|word| {
                    let word = js_trim(word.as_str().unwrap_or_default());
                    ComposingNormalizerBorrowed::new_nfc()
                        .normalize(word)
                        .to_lowercase()
                })
                .collect();
            words.iter().all(|word| !word.is_empty()) && unique(words.into_iter())
        }
        Rule::PlainUrl => url::Url::parse(text).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none_or(str::is_empty)
                && url.query().is_none_or(str::is_empty)
                && url.fragment().is_none_or(str::is_empty)
        }),
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn unique(names: impl Iterator<Item = String>) -> bool {
    let mut seen = std::collections::HashSet::new();
    names.into_iter().all(|name| seen.insert(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js_value::parse_lenient;

    static CASES: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(contract::SETTINGS_CASES_JSON).expect("contract data")
    });

    fn agrees(answer: Result<Value, String>, case: &Value, input: &Value) {
        match answer {
            Ok(value) => assert_eq!(value.to_string(), case["value"].to_string(), "{input}"),
            Err(problem) => assert_eq!(problem, case["error"], "{input}"),
        }
    }

    #[test]
    fn payloads_and_files_decode_as_the_original_decodes_them() {
        for case in list(&CASES["payloads"]) {
            let answer = payload(case["tag"].as_str().unwrap(), &case["input"]);
            agrees(answer, case, &case["input"]);
        }
        for case in list(&CASES["files"]) {
            agrees(from_file(case["input"].clone()), case, &case["input"]);
        }
        for case in list(&CASES["patches"]) {
            let answer = payload("server.updateSettings", &json!({ "patch": case["patch"] }));
            assert_eq!(answer.err().map(Value::from), case.get("error").cloned());
        }
    }

    #[test]
    fn text_is_read_as_forgivingly_as_the_original_reads_it() {
        for case in list(&CASES["texts"]) {
            let text = case["text"].as_str().unwrap();
            let parsed = parse_lenient(text).map(|value| Value::from(value.to_string()));
            assert_eq!(parsed.as_ref(), case.get("json"), "{text:?}");
        }
    }
}
