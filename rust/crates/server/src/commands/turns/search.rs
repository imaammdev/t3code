//! A message's text as a search reads it: without the marks of Markdown, and
//! with the pairs of letters that stand for words in Chinese, Japanese and
//! Korean.

use std::collections::{HashMap, HashSet};

use regex::Regex;
use std::sync::LazyLock;

static DRIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]\S*").expect("a valid pattern"));

/// Where each line that is code begins and ends. Only fences and indented
/// lines are told apart, not those nested in lists and quotes.
fn code_lines(text: &str) -> HashMap<usize, usize> {
    let mut code = HashMap::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut after_text = false;
    let mut start = 0;
    for line in text.split('\n') {
        let end = start + line.len();
        let bare = line.trim_start_matches(' ');
        let indent = line.len() - bare.len();
        let mark = bare.bytes().next().unwrap_or(b' ');
        let ticks = bare.bytes().take_while(|byte| *byte == mark).count();
        let is_fence = indent <= 3 && matches!(mark, b'`' | b'~') && ticks >= 3;
        match fence {
            Some((open, least)) => {
                code.insert(start, end);
                let closes = mark == open && ticks >= least;
                if is_fence && closes && bare[ticks..].trim().is_empty() {
                    fence = None;
                }
                after_text = false;
            }
            None if is_fence && !(mark == b'`' && bare[ticks..].contains('`')) => {
                code.insert(start, end);
                fence = Some((mark, ticks));
                after_text = false;
            }
            None => {
                let is_indented = indent >= 4 || line.starts_with('\t');
                let blank = bare.trim().is_empty();
                if is_indented && !blank && !after_text {
                    code.insert(start, end);
                } else {
                    after_text = !blank;
                }
            }
        }
        start = end + 1;
    }
    code
}

/// Where a link's address in parentheses ends, if one begins at `open`.
fn destination_end(text: &str, open: usize, line_end: usize) -> Option<usize> {
    let bytes = &text.as_bytes()[..line_end];
    let skip = |mut at: usize| {
        while bytes
            .get(at)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        {
            at += 1;
        }
        at
    };
    let tail = |at: usize| -> Option<usize> {
        let spaced = skip(at);
        if bytes.get(spaced) == Some(&b')') {
            return Some(spaced + 1);
        }
        let close = match bytes.get(spaced)? {
            quote @ (b'"' | b'\'') if spaced > at => *quote,
            b'(' if spaced > at => b')',
            _ => return None,
        };
        let mut at = spaced + 1;
        while *bytes.get(at)? != close {
            at += if bytes[at] == b'\\' { 2 } else { 1 };
        }
        let end = skip(at + 1);
        (bytes.get(end) == Some(&b')')).then_some(end + 1)
    };
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let href = skip(open + 1);
    if bytes.get(href) == Some(&b'<') {
        let mut at = href + 1;
        while bytes
            .get(at)
            .is_some_and(|byte| !matches!(byte, b'<' | b'>'))
        {
            at += if bytes[at] == b'\\' { 2 } else { 1 };
        }
        if bytes.get(at) == Some(&b'>')
            && let Some(end) = tail(at + 1)
        {
            return Some(end);
        }
    }
    let (mut at, mut depth) = (href, 0);
    loop {
        match bytes.get(at)? {
            b'\\' if bytes.get(at + 1).is_some_and(u8::is_ascii_punctuation) => at += 1,
            b'(' => depth += 1,
            b')' if depth == 0 => break,
            b')' => depth -= 1,
            b' ' | b'\t' => break,
            _ => {}
        }
        at += 1;
    }
    (depth == 0).then(|| tail(at)).flatten()
}

struct Frame {
    token: usize,
    is_image: bool,
    active: bool,
}

/// The text as it reads, when that is not what is stored.
pub fn readable(text: &str) -> Option<String> {
    let has_link = text.contains('[') && text.contains("](");
    if !text.contains('\\') && !text.contains("&#9") && !has_link {
        return None;
    }
    let bytes = text.as_bytes();
    let code = code_lines(text);
    let mut tokens: Vec<String> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let (mut changed, mut drive_end, mut code_end, mut kept) = (false, 0, 0, 0);
    let mut at = 0;
    let line_end = |from: usize| {
        let next = text[from..].find(['\n', '\r']);
        next.map_or(text.len(), |next| from + next)
    };
    while at < bytes.len() {
        if let Some(end) = code.get(&at).filter(|end| **end > at) {
            at = *end;
            continue;
        }
        let byte = bytes[at];
        if byte == b'\n' || byte == b'\r' {
            stack.clear();
            at += 1;
            continue;
        }
        if at < code_end || !byte.is_ascii() {
            at += 1;
            continue;
        }
        let starts_word = |at: usize| {
            let before = text[..at].chars().next_back();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        if byte == b':'
            && at > 0
            && at >= drive_end
            && text.is_char_boundary(at - 1)
            && starts_word(at - 1)
            && let Some(path) = DRIVE.find(&text[at - 1..])
        {
            drive_end = at - 1 + path.end();
        }
        let escape = match byte {
            b'\\' if at >= drive_end => (bytes.get(at + 1))
                .filter(|next| next.is_ascii_punctuation())
                .map(|next| (char::from(*next), 2)),
            b'&' if text[at..].starts_with("&#91;") => Some(('[', 5)),
            b'&' if text[at..].starts_with("&#93;") => Some((']', 5)),
            _ => None,
        };
        if let Some((letter, width)) = escape {
            tokens.push(text[kept..at].to_owned());
            tokens.push(letter.to_string());
            changed = true;
            at += width;
            kept = at;
            continue;
        }
        if byte == b'`' {
            let ticks = bytes[at..].iter().take_while(|byte| **byte == b'`').count();
            let open_end = at + ticks;
            code_end = closing(&bytes[..line_end(open_end)], open_end, ticks).unwrap_or(0);
            at = open_end;
            continue;
        }
        let is_image = byte == b'!' && bytes.get(at + 1) == Some(&b'[');
        if byte == b'[' || is_image {
            tokens.push(text[kept..at].to_owned());
            let open = if is_image { "![" } else { "[" };
            stack.push(Frame {
                token: tokens.len(),
                is_image,
                active: true,
            });
            tokens.push(open.to_owned());
            at += open.len();
            kept = at;
            continue;
        }
        if byte == b']'
            && let Some(frame) = stack.pop()
        {
            tokens.push(text[kept..at].to_owned());
            let end = frame
                .active
                .then(|| destination_end(text, at + 1, line_end(at + 1)))
                .flatten();
            if let Some(end) = end {
                tokens[frame.token].clear();
                if !frame.is_image {
                    for outer in stack.iter_mut().filter(|outer| !outer.is_image) {
                        outer.active = false;
                    }
                }
                at = end;
            } else {
                tokens.push("]".to_owned());
                at += 1;
            }
            kept = at;
            continue;
        }
        at += 1;
    }
    tokens.push(text[kept..].to_owned());
    changed.then(|| tokens.concat())
}

/// Where the next run of as many backticks ends.
fn closing(line: &[u8], from: usize, ticks: usize) -> Option<usize> {
    let mut at = from;
    while at < line.len() {
        if line[at] != b'`' {
            at += 1;
            continue;
        }
        let run = line[at..].iter().take_while(|byte| **byte == b'`').count();
        at += run;
        if run == ticks {
            return Some(at);
        }
    }
    None
}

fn is_cjk(letter: char) -> bool {
    matches!(letter,
        '\u{3041}'..='\u{3096}' | '\u{309d}'..='\u{309f}' | '\u{30a1}'..='\u{30fa}'
        | '\u{30fc}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7af}' | '\u{f900}'..='\u{faff}')
}

/// The kana or Hangul syllable that two characters are one of, as Unicode's
/// composed form writes it.
fn composed(first: char, second: char) -> Option<char> {
    let (a, b) = (u32::from(first), u32::from(second));
    let made = match b {
        0x1161..=0x1175 if (0x1100..=0x1112).contains(&a) => {
            0xac00 + ((a - 0x1100) * 21 + (b - 0x1161)) * 28
        }
        0x11a8..=0x11c2 if (0xac00..=0xd7a3).contains(&a) && (a - 0xac00) % 28 == 0 => {
            a + b - 0x11a7
        }
        0x3099 | 0x309a => {
            // Katakana are where hiragana are, 0x60 further on.
            let (row, shift) = if a >= 0x30a0 {
                (a - 0x60, 0x60)
            } else {
                (a, 0)
            };
            let voiced = b == 0x3099;
            shift
                + match row {
                    0x304b..=0x3062 if voiced && row % 2 == 1 => row + 1,
                    0x3064 | 0x3066 | 0x3068 if voiced => row + 1,
                    0x306f | 0x3072 | 0x3075 | 0x3078 | 0x307b => row + if voiced { 1 } else { 2 },
                    0x3046 if voiced => 0x3094,
                    0x309d if voiced => 0x309e,
                    0x308f..=0x3092 if voiced && shift > 0 => row + 8,
                    _ => return None,
                }
        }
        _ => return None,
    };
    char::from_u32(made)
}

/// Each two neighbouring letters of these scripts, once.
pub fn cjk_pairs(text: &str) -> Option<String> {
    if !text.chars().any(|letter| letter >= '\u{1100}') {
        return None;
    }
    let mut letters: Vec<char> = Vec::with_capacity(text.len());
    for letter in text.chars() {
        match letters.last().and_then(|last| composed(*last, letter)) {
            Some(whole) => *letters.last_mut().expect("the one it joins") = whole,
            None => letters.push(letter),
        }
    }
    let mut seen = HashSet::new();
    let pairs: Vec<String> = letters
        .windows(2)
        .filter(|pair| is_cjk(pair[0]) && is_cjk(pair[1]) && seen.insert((pair[0], pair[1])))
        .map(|pair| pair.iter().collect())
        .collect();
    (!pairs.is_empty()).then(|| pairs.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn texts_read_as_the_original_reads_them() {
        let cases: Value = serde_json::from_str(contract::TURN_CASES_JSON).unwrap();
        for case in cases["search"].as_array().unwrap() {
            let text = case["text"].as_str().unwrap();
            let read = readable(text);
            assert_eq!(read.as_deref(), case["readable"].as_str(), "{text}");
            let pairs = cjk_pairs(read.as_deref().unwrap_or(text));
            assert_eq!(pairs.as_deref(), case["pairs"].as_str(), "{text}");
        }
    }
}
