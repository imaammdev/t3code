//! Reads a stored thread record the way the original's codecs do, and writes it
//! with the fields and in the order a client is sent them.
//!
//! The codecs are exported to `contract/schema/thread-codecs.json` as numbered
//! nodes. One walk decodes and encodes: every codec here writes what it reads,
//! apart from the older forms the nodes spell out.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::auth::{from_iso, to_iso};
use crate::contract_data::js_trim;
use crate::shell::model_selection;

type Object = Map<String, Value>;

/// The most a message's stored context may hold, in characters of JSON.
const MAX_CONTEXT_CHARS: usize = 16_000_000;

#[derive(Deserialize)]
struct Codecs {
    roots: HashMap<String, usize>,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Node {
    Pick {
        pick: usize,
        #[serde(default, rename = "unlessKind")]
        unless_kind: Vec<String>,
        keep: Vec<String>,
        set: Object,
        to: usize,
    },
    Records {
        records: usize,
        distinct: String,
        #[serde(rename = "maxLength")]
        max_length: usize,
    },
    OrElse {
        #[serde(rename = "orElse")]
        or_else: usize,
        value: Value,
    },
    Model {
        model: usize,
    },
    File {
        file: usize,
        cap: u64,
    },
    Fields {
        fields: Vec<(String, usize, u8)>,
        values: Option<usize>,
        #[serde(default, deserialize_with = "present")]
        default: Option<Value>,
    },
    Any {
        any: Vec<usize>,
        #[serde(default, deserialize_with = "present")]
        default: Option<Value>,
    },
    Items {
        items: usize,
        #[serde(default, rename = "minLength")]
        min_length: usize,
        #[serde(rename = "maxLength")]
        max_length: Option<usize>,
        #[serde(default, deserialize_with = "present")]
        default: Option<Value>,
    },
    Is {
        is: Value,
    },
    Leaf(Leaf),
}

#[derive(Deserialize)]
struct Leaf {
    t: Kind,
    trim: Option<Trim>,
    #[serde(default, rename = "nonBlank")]
    non_blank: bool,
    #[serde(default, rename = "minLength")]
    min_length: usize,
    #[serde(rename = "maxLength")]
    max_length: Option<usize>,
    #[serde(default, deserialize_with = "patterns")]
    patterns: Vec<Regex>,
    #[serde(default)]
    not: Vec<String>,
    #[serde(default)]
    int: bool,
    min: Option<f64>,
    max: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    String,
    Number,
    Boolean,
    Date,
    Any,
    Never,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Trim {
    Js,
    Ascii,
}

/// Tells a default of null from no default.
fn present<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(from).map(Some)
}

fn patterns<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<Regex>, D::Error> {
    Vec::<(String, String)>::deserialize(from)?
        .into_iter()
        .map(|(source, flags)| {
            RegexBuilder::new(&source)
                .case_insensitive(flags.contains('i'))
                .build()
                .map_err(serde::de::Error::custom)
        })
        .collect()
}

static CODECS: LazyLock<Codecs> =
    LazyLock::new(|| serde_json::from_str(contract::THREAD_CODECS_JSON).expect("contract data"));

/// Whether there is a record of the kind `root` names.
pub fn is_record(root: &str) -> bool {
    CODECS.roots.contains_key(root)
}

/// Reads `value` as one record of the kind `root` names.
pub fn read(root: &str, value: &Value) -> Result<Value, String> {
    CODECS.read(CODECS.roots[root], value, Use::Reading)
}

/// Orders a record's fields for the wire. An optional field may hold null: the
/// original's codecs write one that is set to `undefined` so.
pub fn write(root: &str, value: &Value) -> Result<Value, String> {
    CODECS.read(CODECS.roots[root], value, Use::Writing)
}

#[derive(Clone, Copy, PartialEq)]
enum Use {
    Reading,
    Writing,
}

fn length(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    }
}

impl Codecs {
    fn default(&self, at: usize) -> Option<&Value> {
        match &self.nodes[at] {
            Node::Fields { default, .. }
            | Node::Any { default, .. }
            | Node::Items { default, .. } => default.as_ref(),
            _ => None,
        }
    }

    fn read(&self, at: usize, value: &Value, to: Use) -> Result<Value, String> {
        match &self.nodes[at] {
            Node::Is { is } => match value == is {
                true => Ok(value.clone()),
                false => Err(format!("expected {is}")),
            },
            Node::Leaf(leaf) => leaf.read(value),
            Node::Fields { fields, values, .. } => self.fields(fields, *values, value, to),
            Node::Any { any, .. } => {
                let mut last = String::from("nothing fits");
                for member in any {
                    match self.read(*member, value, to) {
                        Ok(read) => return Ok(read),
                        // What a member that shares the value's tag says is wrong tells most.
                        Err(reason) if reason.starts_with("expected") => {}
                        Err(reason) => last = reason,
                    }
                }
                Err(last)
            }
            Node::Items {
                items,
                min_length,
                max_length,
                ..
            } => {
                let list = value.as_array().ok_or("expected a list")?;
                if list.len() < *min_length || max_length.is_some_and(|most| list.len() > most) {
                    return Err(format!("a list of {} items", list.len()));
                }
                list.iter()
                    .map(|item| self.read(*items, item, to))
                    .collect()
            }
            Node::Model { model } => self.read(*model, &model_selection(value), to),
            // `sizeBytes` stops at the cap older clients know; a larger file has
            // its real size beside it.
            Node::File { file, cap } => {
                let mut read = self.read(*file, value, to)?;
                let sizes = read.as_object_mut().ok_or("expected an object")?;
                if let Some(size) = sizes.shift_remove("fullSizeBytes") {
                    sizes.insert("sizeBytes".into(), size);
                }
                let size = sizes["sizeBytes"].clone();
                if size.as_f64().is_some_and(|bytes| bytes > *cap as f64) {
                    sizes.insert("sizeBytes".into(), (*cap).into());
                    sizes.insert("fullSizeBytes".into(), size);
                }
                Ok(read)
            }
            Node::OrElse {
                or_else,
                value: other,
            } => Ok(self
                .read(*or_else, value, to)
                .unwrap_or_else(|_| other.clone())),
            Node::Pick {
                pick,
                unless_kind,
                keep,
                set,
                to: into,
            } => {
                if let Some(kind) = value["kind"].as_str()
                    && unless_kind.iter().any(|known| known == kind)
                {
                    return Err(format!("expected a kind other than {kind}"));
                }
                let read = self.read(*pick, value, to)?;
                let mut picked = set.clone();
                for key in keep {
                    if let Some(kept) = read.get(key) {
                        picked.insert(key.clone(), kept.clone());
                    }
                }
                self.read(*into, &Value::Object(picked), to)
            }
            Node::Records {
                records,
                distinct,
                max_length,
            } => {
                let list = value.as_array().ok_or("expected a list")?;
                if list.len() > *max_length {
                    return Err(format!("a list of {} items", list.len()));
                }
                let read: Vec<Value> = list
                    .iter()
                    .filter_map(|item| self.read(*records, item, to).ok())
                    .collect();
                let mut ids = HashSet::new();
                if !read.iter().all(|item| ids.insert(item[distinct].as_str())) {
                    return Err(format!("a repeated {distinct}"));
                }
                let read = Value::Array(read);
                if length(&read.to_string()) > MAX_CONTEXT_CHARS {
                    return Err("too much context".into());
                }
                Ok(read)
            }
        }
    }

    fn fields(
        &self,
        fields: &[(String, usize, u8)],
        values: Option<usize>,
        value: &Value,
        to: Use,
    ) -> Result<Value, String> {
        let object = value.as_object().ok_or("expected an object")?;
        // A union's members differ in a literal field; trying those first makes
        // the ones that do not fit cheap to pass over.
        for (name, node, _) in fields {
            if let Node::Is { is } = &self.nodes[*node]
                && object.get(name).is_some_and(|found| found != is)
            {
                return Err(format!("expected {name} to be {is}"));
            }
        }
        let mut read = Object::new();
        for (name, node, optional) in fields {
            match object.get(name) {
                Some(Value::Null) if to == Use::Writing && *optional == 1 => {
                    read.insert(name.clone(), Value::Null);
                }
                Some(found) => {
                    let found = match self.read(*node, found, to) {
                        // How JSON says `undefined`, which means left out.
                        Err(_) if found.is_null() && *optional == 1 => Value::Null,
                        read => read.map_err(|reason| format!("in {name}: {reason}"))?,
                    };
                    read.insert(name.clone(), found);
                }
                None => match self.default(*node) {
                    Some(default) => {
                        read.insert(name.clone(), default.clone());
                    }
                    None if *optional == 1 => {}
                    None => return Err(format!("{name} is missing")),
                },
            }
        }
        if let Some(values) = values {
            for (name, found) in object {
                if fields.iter().any(|(field, ..)| field == name) {
                    continue;
                }
                let found = self
                    .read(values, found, to)
                    .map_err(|reason| format!("in {name}: {reason}"))?;
                read.insert(name.clone(), found);
            }
        }
        Ok(Value::Object(read))
    }
}

impl Leaf {
    fn read(&self, value: &Value) -> Result<Value, String> {
        match self.t {
            Kind::Any => Ok(value.clone()),
            Kind::Never => Err("expected nothing".into()),
            Kind::Boolean => match value.is_boolean() {
                true => Ok(value.clone()),
                false => Err("not a boolean".into()),
            },
            Kind::Date => value
                .as_str()
                .and_then(from_iso)
                .map(|at| to_iso(at).into())
                .ok_or_else(|| "not a time".into()),
            Kind::Number => {
                let number = value.as_f64().ok_or("not a number")?;
                let fits = (!self.int || number.fract() == 0.0)
                    && self.min.is_none_or(|min| number >= min)
                    && self.max.is_none_or(|max| number <= max);
                match fits {
                    true => Ok(value.clone()),
                    false => Err(format!("{number} is out of range")),
                }
            }
            Kind::String => {
                let text = value.as_str().ok_or("not a string")?;
                let ascii = |c: char| matches!(c, '\t'..='\r' | ' ');
                let trimmed = match self.trim {
                    None => text,
                    Some(Trim::Js) => js_trim(text),
                    Some(Trim::Ascii) => text.trim_matches(ascii),
                };
                let blank = match self.trim {
                    Some(Trim::Ascii) => trimmed.is_empty(),
                    _ => js_trim(trimmed).is_empty(),
                };
                if self.non_blank && blank {
                    return Err("a blank string".into());
                }
                let length = || length(trimmed);
                if self.max_length.is_some_and(|most| length() > most)
                    || (self.min_length > 0 && length() < self.min_length)
                {
                    return Err("a string of the wrong length".into());
                }
                if self.not.iter().any(|word| word == trimmed) {
                    return Err(format!("expected a word other than {trimmed}"));
                }
                if !self
                    .patterns
                    .iter()
                    .all(|pattern| pattern.is_match(trimmed))
                {
                    return Err("a string of the wrong form".into());
                }
                Ok(trimmed.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::thread::CASES;

    #[test]
    fn stored_records_read_as_the_original_reads_them() {
        let cases = CASES["codecs"].as_array().unwrap();
        assert!(cases.len() >= 60);
        for case in cases {
            let root = case["root"].as_str().unwrap();
            let read = read(root, &case["stored"]);
            match &case["read"] {
                Value::Null => assert!(read.is_err(), "{root}: {}", case["stored"]),
                wanted => assert_eq!(
                    read.map(|read| read.to_string()),
                    Ok(wanted.to_string()),
                    "{root}: {}",
                    case["stored"]
                ),
            }
        }
    }

    #[test]
    fn a_missing_required_field_is_named() {
        let reason = read("plans", &json!({ "id": "p" })).unwrap_err();
        assert!(reason.ends_with("is missing"), "{reason}");
    }
}
