//! Finds the icons a page or a route module declares: `<link rel="icon">`
//! tags, and objects with `rel` and `href` in the modules that build them.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::contract_data::{CALLS, is_js_space};

static FAVICON: LazyLock<&'static Value> = LazyLock::new(|| &CALLS["favicon"]);

/// JavaScript's `\s`, which differs from this crate's.
const SPACE: &str = r"\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"([^\t\n\f\r "'<>/=]+)(?:[\t\n\f\r ]*=[\t\n\f\r ]*(?:"([^"]*)"|'([^']*)'|([^\t\n\f\r >]+)))?"#,
    )
    .expect("a valid pattern")
});

static REL_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    let key = r#"(?:"rel"|'rel'|rel)"#;
    let value =
        r#"(?:"(?:[^"]*[\t\n\f\r ])?icon[\t\n\f\r "]|'(?:[^']*[\t\n\f\r ])?icon[\t\n\f\r '])"#;
    Regex::new(&format!(
        r"(?i)(?:^|[{SPACE},{{]|\*/){key}[{SPACE}]*:[{SPACE}]*{value}"
    ))
    .expect("a valid pattern")
});

static HREF_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    let key = r#"(?:"href"|'href'|href)"#;
    let value = r#"(?:"((?:\\[^?#]|[^"\\?#])+)|'((?:\\[^?#]|[^'\\?#])+))"#;
    Regex::new(&format!(
        r"(?i)(?:^|[{SPACE},{{]|\*/){key}[{SPACE}]*:[{SPACE}]*{value}"
    ))
    .expect("a valid pattern")
});

static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)&(?:([a-z][a-z0-9]*)([;=]?)|#(?:([0-9]+)|x([a-f0-9]+));?)")
        .expect("a valid pattern")
});

fn is_html_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' ')
}

/// Character references as an HTML attribute reads them, or as JSX does.
fn decode_attribute(value: &str, html: bool) -> String {
    REFERENCE
        .replace_all(value, |reference: &regex::Captures<'_>| {
            let whole = || reference[0].to_owned();
            if let Some(name) = reference.get(1).map(|name| name.as_str()) {
                let known = match &reference[2] {
                    ";" => true,
                    "" => {
                        html && FAVICON["legacyEntities"]
                            .as_array()
                            .is_some_and(|names| names.iter().any(|legacy| legacy == name))
                    }
                    _ => false,
                };
                return match FAVICON["entities"][name].as_str() {
                    Some(text) if known => text.to_owned(),
                    _ => whole(),
                };
            }
            let code = match (reference.get(3), reference.get(4)) {
                (Some(decimal), _) => decimal.as_str().parse(),
                (_, Some(hex)) => u32::from_str_radix(hex.as_str(), 16),
                _ => return whole(),
            }
            .unwrap_or(u32::MAX);
            let code = FAVICON["c1Replacements"][code.to_string()]
                .as_u64()
                .map_or(code, |replacement| replacement as u32);
            char::from_u32(code)
                .filter(|c| *c != '\0')
                .unwrap_or('\u{fffd}')
                .to_string()
        })
        .into_owned()
}

/// The text after each `<link` up to its `>`. A link inside a comment is not one.
fn link_tags(source: &str) -> Vec<&str> {
    let bytes = source.as_bytes();
    let mut tags = Vec::new();
    let mut index = 0;
    while let Some(open) = source[index..].find('<') {
        let start = index + open;
        let rest = &source[start..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            let length = if comment.starts_with('>') {
                1
            } else if comment.starts_with("->") {
                2
            } else {
                match (comment.find("-->"), comment.find("--!>")) {
                    (Some(a), Some(b)) => (a + 3).min(b + 4),
                    (Some(a), None) => a + 3,
                    (None, Some(b)) => b + 4,
                    (None, None) => comment.len(),
                }
            };
            index = start + 4 + length;
            continue;
        }
        index = start + 1;
        let is_link = rest
            .get(1..5)
            .is_some_and(|name| name.eq_ignore_ascii_case("link"))
            && !bytes
                .get(start + 5)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
        if !is_link {
            continue;
        }
        let mut end = start + 5;
        while let Some(byte) = bytes.get(end) {
            match byte {
                b'>' => {
                    tags.push(&source[start + 5..=end]);
                    index = end + 1;
                    break;
                }
                b'<' => break,
                b'=' => {
                    end += 1;
                    // A quote opens a value only right after `=`, and a `>` inside it ends nothing.
                    let value = source[end..].trim_start_matches(is_html_space);
                    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
                    if let Some(close) = quote.and_then(|quote| value[1..].find(quote)) {
                        end = source.len() - value.len() + close + 2;
                    }
                }
                _ => end += 1,
            }
        }
    }
    tags
}

fn link_href(tag: &str, html: bool) -> Option<String> {
    let mut rel = None;
    let mut href = None;
    for attribute in ATTRIBUTE.captures_iter(tag) {
        let field = match attribute[1].to_lowercase().as_str() {
            "rel" => &mut rel,
            "href" => &mut href,
            _ => continue,
        };
        let quoted = attribute.get(2).or(attribute.get(3));
        let value = quoted.or(attribute.get(4)).map_or("", |text| text.as_str());
        field.get_or_insert((value, quoted.is_some()));
    }
    let (rel, _) = rel?;
    let rel = if html {
        decode_attribute(rel, true)
    } else {
        rel.to_owned()
    };
    if !rel
        .to_lowercase()
        .split(is_html_space)
        .any(|token| token == "icon")
    {
        return None;
    }
    // An unquoted `{...}` is a JSX expression, not a path.
    let (href, _) = href.filter(|(value, quoted)| *quoted || !value.starts_with('{'))?;
    let href = decode_attribute(href, html);
    let end = href.find(['?', '#']).unwrap_or(href.len());
    (end > 0).then(|| href[..end].to_owned())
}

/// Every icon path a file declares, in the order they are tried.
pub fn icon_hrefs(text: &str, html: bool) -> Vec<String> {
    let masked;
    let source = if html {
        text
    } else {
        masked = mask_comments(text);
        &masked
    };
    let mut hrefs: Vec<String> = link_tags(source)
        .into_iter()
        .filter_map(|tag| link_href(tag, html))
        .collect();
    for run in source.split('}').filter(|run| REL_FIELD.is_match(run)) {
        let Some(field) = HREF_FIELD.captures(run) else {
            continue;
        };
        let (quote, href) = match (field.get(1), field.get(2)) {
            (Some(href), _) => ('"', href.as_str()),
            (None, Some(href)) => ('\'', href.as_str()),
            (None, None) => continue,
        };
        hrefs.push(unescape_quotes(href, quote));
    }
    hrefs
}

/// Drops the backslash before the quote that surrounds the text, and no other.
fn unescape_quotes(text: &str, quote: char) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => {
                let next = chars.next();
                if next != Some(quote) {
                    plain.push('\\');
                }
                plain.extend(next);
            }
            (c, false) => plain.push(c),
        }
    }
    plain
}

enum Frame {
    Code { closes_on_brace: bool, depth: u32 },
    Template,
    Tag { closing: bool },
    Children,
}

fn quoted_end(source: &[char], start: usize, javascript: bool) -> usize {
    let quote = source[start];
    let mut index = start + 1;
    while index < source.len() {
        match source[index] {
            c if c == quote => return index + 1,
            '\\' if javascript => index += 1,
            '\n' if javascript => return index,
            _ => {}
        }
        index += 1;
    }
    source.len()
}

fn regex_end(source: &[char], start: usize) -> Option<usize> {
    let mut in_class = false;
    let mut index = start + 1;
    while index < source.len() {
        match source[index] {
            '\n' => return None,
            '\\' => index += 1,
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$') || c as u32 >= 0x80
}

/// Whether `<` at `start` opens an element. `<T,>`, `<T = X>` and
/// `<T extends X>` open a generic arrow instead.
fn opens_element(source: &[char], start: usize) -> bool {
    let after = &source[start + 1..];
    match after.first() {
        Some('>') => return true,
        Some(c) if c.is_ascii_alphabetic() || matches!(c, '_' | '$') => {}
        _ => return false,
    }
    let is_name = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | ':' | '-');
    let name = after.iter().take_while(|c| is_name(c)).count();
    let rest: Vec<char> = after[name..]
        .iter()
        .copied()
        .skip_while(|c| is_js_space(*c))
        .take(8)
        .collect();
    let extends = rest.starts_with(&['e', 'x', 't', 'e', 'n', 'd', 's'])
        && rest.get(7).is_some_and(|c| is_js_space(*c));
    !(extends || matches!(rest.first(), Some(',' | '=')))
}

/// Replaces JavaScript and JSX comments with a space, so an icon that is
/// commented out is not read as declared. `//` and `/*` are ordinary text in
/// strings, templates, patterns and JSX text, so the scan tracks those.
fn mask_comments(text: &str) -> String {
    let words = |list: &'static str, word: &str| {
        FAVICON[list]
            .as_array()
            .is_some_and(|words| words.iter().any(|known| known == word))
    };
    let source: Vec<char> = text.chars().collect();
    let find = |from: usize, end: &[char]| {
        (from..source.len()).find(|index| source[*index..].starts_with(end))
    };
    let mut kept = String::with_capacity(text.len());
    let mut kept_until = 0;
    let mut index = 0;
    let mut expression_next = true;
    let mut last_word: Option<String> = None;
    // One per open `(`: whether it is a statement's head, such as `if (...)`,
    // after which a statement, and so a pattern, can start.
    let mut statement_heads: Vec<bool> = Vec::new();
    // A `/` that opened no pattern keeps later ones on its line from rescanning it.
    let mut no_regex_before = 0;
    let mut stack = vec![Frame::Code {
        closes_on_brace: false,
        depth: 0,
    }];
    let expression = || Frame::Code {
        closes_on_brace: true,
        depth: 0,
    };

    while index < source.len() {
        let char = source[index];
        let next = source.get(index + 1).copied();
        let frame = stack.last_mut().expect("the outer code never closes");
        if matches!(frame, Frame::Tag { .. } | Frame::Code { .. })
            && char == '/'
            && matches!(next, Some('/' | '*'))
        {
            let end = if next == Some('/') {
                find(index, &['\n'])
            } else {
                find(index + 2, &['*', '/']).map(|close| close + 2)
            };
            kept.extend(&source[kept_until..index]);
            kept.push(' ');
            index = end.unwrap_or(source.len());
            kept_until = index;
            continue;
        }
        match frame {
            Frame::Template => {
                if char == '`' {
                    stack.pop();
                    expression_next = false;
                } else if char == '$' && next == Some('{') {
                    stack.push(expression());
                    expression_next = true;
                    index += 1;
                } else if char == '\\' {
                    index += 1;
                }
                index += 1;
            }
            Frame::Children => {
                if char == '{' {
                    stack.push(expression());
                    expression_next = true;
                } else if char == '<' {
                    let closing = next == Some('/');
                    stack.push(Frame::Tag { closing });
                    index += usize::from(closing);
                }
                index += 1;
            }
            Frame::Tag { closing } => {
                let closing = *closing;
                if matches!(char, '"' | '\'') {
                    index = quoted_end(&source, index, false);
                    continue;
                }
                let self_closing = char == '/' && next == Some('>');
                if char == '{' {
                    stack.push(expression());
                    expression_next = true;
                } else if self_closing || (char == '>' && closing) {
                    stack.pop();
                    if !self_closing && matches!(stack.last(), Some(Frame::Children)) {
                        stack.pop();
                    }
                    expression_next = false;
                    index += usize::from(self_closing);
                } else if char == '>' {
                    *frame = Frame::Children;
                }
                index += 1;
            }
            Frame::Code {
                closes_on_brace,
                depth,
            } => {
                if matches!(char, '"' | '\'') {
                    index = quoted_end(&source, index, true);
                    expression_next = false;
                    continue;
                }
                if is_word(char) {
                    let length = source[index..].iter().take_while(|c| is_word(**c)).count();
                    let word: String = source[index..index + length].iter().collect();
                    let is_member = index > 0 && source[index - 1] == '.';
                    expression_next = !is_member && words("expressionKeywords", &word);
                    last_word = (!is_member).then_some(word);
                    index += length;
                    continue;
                }
                if char == '/' && expression_next && index >= no_regex_before {
                    if let Some(end) = regex_end(&source, index) {
                        index = end;
                        expression_next = false;
                        continue;
                    }
                    no_regex_before = find(index, &['\n']).unwrap_or(source.len());
                }
                if char == '`' {
                    stack.push(Frame::Template);
                } else if char == '<' && expression_next && opens_element(&source, index) {
                    stack.push(Frame::Tag { closing: false });
                } else if char == '}' && *closes_on_brace && *depth == 0 {
                    stack.pop();
                    expression_next = false;
                } else if !is_js_space(char) {
                    expression_next = match char {
                        ')' => statement_heads.pop().unwrap_or(false),
                        ']' => false,
                        _ => true,
                    };
                    match char {
                        '{' => *depth += 1,
                        '}' => *depth = depth.saturating_sub(1),
                        '(' => statement_heads.push(
                            last_word
                                .as_deref()
                                .is_some_and(|word| words("statementHeads", word)),
                        ),
                        _ => {}
                    }
                    last_word = None;
                }
                index += 1;
            }
        }
    }
    kept.extend(&source[kept_until.min(source.len())..]);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_are_found_as_the_original_finds_them() {
        let cases: Value = serde_json::from_str(contract::STARTUP_CASES_JSON).unwrap();
        let cases = cases["iconSources"].as_array().unwrap();
        assert!(cases.len() > 100);
        for case in cases {
            let source = case["source"].as_str().unwrap();
            let html = case["html"] == true;
            assert_eq!(
                Value::from(icon_hrefs(source, html)),
                case["hrefs"],
                "html: {html}\n{source}"
            );
        }
    }

    #[test]
    fn unfinished_text_ends_the_scan() {
        for source in [
            "<!--",
            "<link",
            "<link rel=\"",
            "`${",
            "/*",
            "//",
            "'\\",
            "/[",
            "<a href={",
        ] {
            assert!(icon_hrefs(source, true).is_empty(), "{source}");
            assert!(icon_hrefs(source, false).is_empty(), "{source}");
        }
    }
}
