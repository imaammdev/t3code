//! The exported data the startup calls share, and the payload checks made with it.

use std::sync::LazyLock;

use serde_json::Value;
use wire_rpc::Failure;

pub static CALLS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::STARTUP_CALLS_JSON).expect("contract data"));

/// The strings of an exported list.
pub fn strings(list: &'static Value) -> Vec<&'static str> {
    list.as_array()
        .expect("contract data")
        .iter()
        .map(|item| item.as_str().expect("contract data"))
        .collect()
}

/// Checks a call's payload as the contract declares it. A client that sends
/// something else gets a defect, not one of the method's errors.
pub fn check_payload(tag: &str, payload: &Value) -> Result<(), Failure> {
    check(&CALLS["payloads"][tag], payload, &mut Vec::new())
        .map_err(|reason| Failure::Die(reason.into()))
}

/// A required string that must hold more than whitespace, without what surrounds it.
pub fn trimmed<'a>(payload: &'a Value, at: &[&str]) -> Result<&'a str, Failure> {
    let value = at.iter().fold(payload, |value, key| &value[*key]);
    let text = js_trim(value.as_str().unwrap_or_default());
    if text.is_empty() {
        let at = at.iter().map(|key| format!("[{key:?}]")).collect();
        return Err(Failure::Die(
            describe("Expected a non-blank string", &[at]).into(),
        ));
    }
    Ok(text)
}

/// JavaScript's idea of whitespace, which differs from Rust's by two characters.
pub fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn describe(problem: &str, at: &[String]) -> String {
    if at.is_empty() {
        return problem.to_owned();
    }
    format!("{problem}\n  at {}", at.concat())
}

/// The part of JSON Schema the exported payloads use.
pub fn check(schema: &Value, value: &Value, at: &mut Vec<String>) -> Result<(), String> {
    if let Some(members) = schema["anyOf"].as_array() {
        // An optional field: what is wrong is wrong with the one form it can have.
        if let [member, other] = members.as_slice()
            && other["type"] == "null"
            && !value.is_null()
        {
            return check(member, value, at);
        }
        // The member that shares the value's tag explains best what is wrong with it.
        let tag = value.get("_tag").or_else(|| value.get("type"));
        let named = members.iter().find(|member| {
            let names = &member["properties"];
            let name = names.get("_tag").or_else(|| names.get("type"));
            tag.is_some() && name.is_some_and(|name| name["enum"][0] == *tag.expect("a tag"))
        });
        if let Some(member) = named {
            return check(member, value, at);
        }
        if members
            .iter()
            .any(|member| check(member, value, at).is_ok())
        {
            return Ok(());
        }
        return Err(describe(&format!("Expected a known form, got {value}"), at));
    }
    let expected = schema["type"].as_str().unwrap_or("any");
    let fits = match expected {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    };
    if !fits {
        return Err(describe(&format!("Expected {expected}, got {value}"), at));
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        let names: Vec<String> = allowed.iter().map(Value::to_string).collect();
        let expected = format!("Expected {}", names.join(" | "));
        return Err(match names.len() {
            1 => describe(&format!("{expected}, got {value}"), at),
            _ => describe(&expected, at),
        });
    }
    if let Some(text) = value.as_str() {
        let length = text.encode_utf16().count() as u64;
        if let Some(least) = schema["minLength"].as_u64()
            && length < least
        {
            let problem = format!("Expected a value with a length of at least {least}");
            return Err(describe(&problem, at));
        }
        if let Some(most) = schema["maxLength"].as_u64()
            && length > most
        {
            let problem = format!("Expected a value with a length of at most {most}");
            return Err(describe(&problem, at));
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(most) = schema["maxItems"].as_u64()
            && items.len() as u64 > most
        {
            let problem = format!("Expected a value with a length of at most {most}");
            return Err(describe(&problem, at));
        }
        for (index, item) in items.iter().enumerate() {
            at.push(format!("[{index}]"));
            check(&schema["items"], item, at)?;
            at.pop();
        }
    }
    if let (Some(fields), Some(object)) = (schema["properties"].as_object(), value.as_object()) {
        for (name, field) in fields {
            at.push(format!("[{name:?}]"));
            match object.get(name) {
                Some(value) => check(field, value, at)?,
                None if schema["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|field| field == name)) =>
                {
                    return Err(describe("Missing key", at));
                }
                None => {}
            }
            at.pop();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defect(tag: &str, payload: Value) -> String {
        match check_payload(tag, &payload) {
            Err(Failure::Die(reason)) => reason.as_str().unwrap().to_owned(),
            other => panic!("expected a defect, got {other:?}"),
        }
    }

    #[test]
    fn payloads_are_refused_with_the_references_words() {
        assert_eq!(
            defect("server.reportClientActivity", json!({})),
            "Missing key\n  at [\"clientId\"]"
        );
        assert_eq!(
            defect(
                "projects.readFile",
                json!({ "cwd": "/", "relativePath": "" })
            ),
            "Expected a value with a length of at least 1\n  at [\"relativePath\"]"
        );
        assert_eq!(
            defect(
                "assets.createUrl",
                json!({ "resource": { "_tag": "project-favicon" } })
            ),
            "Missing key\n  at [\"resource\"][\"cwd\"]"
        );
        let blank = json!({ "cwd": " \u{feff}" });
        let Err(Failure::Die(reason)) = trimmed(&blank, &["cwd"]) else {
            panic!("a blank folder is refused");
        };
        assert_eq!(reason, "Expected a non-blank string\n  at [\"cwd\"]");
    }

    #[test]
    fn optional_fields_may_be_absent_or_null() {
        for payload in [
            json!({ "cwd": "/", "relativePath": "a" }),
            json!({ "cwd": "/", "relativePath": "a", "allowMissing": null, "encoding": null }),
            json!({ "cwd": "/", "relativePath": "a", "allowMissing": true, "encoding": "base64" }),
        ] {
            assert_eq!(check_payload("projects.readFile", &payload), Ok(()));
        }
        assert!(
            check_payload(
                "projects.readFile",
                &json!({ "cwd": "/", "relativePath": "a", "encoding": "hex" })
            )
            .is_err()
        );
    }
}
