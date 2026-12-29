//! JSON as JavaScript reads and writes it, where that differs from serde: key
//! order, number spelling, and the forgiving parser both config files use.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Number, Value};

/// What `JSON.parse` would hold: whole numbers are whole however they were
/// spelled, and an object lists integer keys first, in ascending order.
pub fn normalized(value: Value) -> Value {
    match value {
        Value::Number(number) => Value::Number(whole(number)),
        Value::Array(items) => items.into_iter().map(normalized).collect(),
        Value::Object(fields) => {
            let fields = fields
                .into_iter()
                .map(|(key, field)| (key, normalized(field)));
            ordered(fields.collect()).into()
        }
        other => other,
    }
}

const LARGEST_SAFE: f64 = 9_007_199_254_740_991.0;

fn whole(number: Number) -> Number {
    match number.as_f64() {
        Some(float) if float.fract() == 0.0 && float.abs() <= LARGEST_SAFE => {
            Number::from(float as i64)
        }
        Some(float) => Number::from_f64(float).unwrap_or(number),
        None => number,
    }
}

fn index_key(key: &str) -> Option<u32> {
    let index: u32 = key.parse().ok()?;
    (index != u32::MAX && index.to_string() == key).then_some(index)
}

/// The fields in the order a JavaScript object would list them.
pub fn ordered(fields: Map<String, Value>) -> Map<String, Value> {
    if !fields.keys().any(|key| index_key(key).is_some()) {
        return fields;
    }
    let (mut indexes, names): (Vec<_>, Vec<_>) = fields
        .into_iter()
        .partition(|(key, _)| index_key(key).is_some());
    indexes.sort_by_key(|(key, _)| index_key(key));
    indexes.into_iter().chain(names).collect()
}

static COMMENTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"("(?:[^"\\]|\\[^\n\r\x{2028}\x{2029}])*")|//[^\r\n]*|/\*[\s\S]*?\*/"#)
        .expect("a pattern")
});
static TRAILING_COMMAS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"("(?:[^"\\]|\\[^\n\r\x{2028}\x{2029}])*")|([\[{][\s\x{feff}]*,)|,([\s\x{feff}]*[}\]])"#,
    )
    .expect("a pattern")
});

/// JSON that may carry comments, trailing commas and a byte-order mark.
pub fn parse_lenient(text: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = COMMENTS.replace_all(text, |found: &Captures| match found.get(1) {
        Some(string) => string.as_str().to_owned(),
        None => " ".to_owned(),
    });
    let text = TRAILING_COMMAS.replace_all(&text, |found: &Captures| match found.get(3) {
        Some(bracket) => bracket.as_str().to_owned(),
        None => found[0].to_owned(),
    });
    serde_json::from_str(&text).ok().map(normalized)
}

/// `JSON.stringify(value, null, 2)`.
pub fn pretty(value: &Value) -> String {
    let mut out = String::new();
    write_pretty(value, 0, &mut out);
    out
}

fn write_pretty(value: &Value, depth: usize, out: &mut String) {
    let line = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                line(out, depth + 1);
                write_pretty(item, depth + 1, out);
            }
            line(out, depth);
            out.push(']');
        }
        Value::Object(fields) if !fields.is_empty() => {
            out.push('{');
            for (index, (key, field)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                line(out, depth + 1);
                out.push_str(&Value::from(key.as_str()).to_string());
                out.push_str(": ");
                write_pretty(field, depth + 1, out);
            }
            line(out, depth);
            out.push('}');
        }
        Value::Number(number) if !number.is_i64() => {
            out.push_str(&number_text(number.as_f64().unwrap_or_default()));
        }
        other => out.push_str(&other.to_string()),
    }
}

/// How JavaScript spells a number: digits in full between 1e-6 and 1e21.
fn number_text(number: f64) -> String {
    if number == 0.0 {
        return "0".into();
    }
    let scientific = format!("{:e}", number.abs());
    let (mantissa, exponent) = scientific.split_once('e').expect("an exponent");
    let digits = mantissa.replace('.', "");
    let point = exponent.parse::<i32>().expect("a number") + 1;
    let count = digits.len() as i32;
    let text = if (count..=21).contains(&point) {
        format!("{digits}{}", "0".repeat((point - count) as usize))
    } else if (1..=21).contains(&point) {
        format!(
            "{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    } else if (-5..=0).contains(&point) {
        format!("0.{}{digits}", "0".repeat(-point as usize))
    } else {
        let sign = if point > 0 { "+" } else { "-" };
        let fraction = if count > 1 { "." } else { "" };
        format!(
            "{}{fraction}{}e{sign}{}",
            &digits[..1],
            &digits[1..],
            (point - 1).abs()
        )
    };
    if number < 0.0 {
        format!("-{text}")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_spelled_as_javascript_spells_them() {
        for (number, text) in [
            (1.5, "1.5"),
            (0.00001, "0.00001"),
            (1e-7, "1e-7"),
            (1.25e-9, "1.25e-9"),
            (12345678901234567890.0, "12345678901234567000"),
            (1e21, "1e+21"),
            (-123.456, "-123.456"),
        ] {
            assert_eq!(number_text(number), text);
        }
    }

    #[test]
    fn integer_keys_come_first() {
        let value = parse_lenient(r#"{"b":1.0,"10":2,"9":3,"01":4}"#).unwrap();
        assert_eq!(value.to_string(), r#"{"9":3,"10":2,"b":1,"01":4}"#);
    }
}
