//! Shortens text at the places the original does. It counts in UTF-16 units and
//! never cuts inside a letter a reader sees as one.

use std::sync::LazyLock;

use regex::Regex;

use super::rules::pattern;
use crate::contract_data::is_js_space;

pub fn units(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    }
}

/// The byte at which `text` holds `limit` UTF-16 units, or its end. A limit
/// inside a pair of surrogates falls before it.
fn at_unit(text: &str, limit: usize) -> usize {
    let mut count = 0;
    for (index, c) in text.char_indices() {
        count += c.len_utf16();
        if count > limit {
            return index;
        }
    }
    text.len()
}

/// The first `limit` UTF-16 units of `text`.
pub fn first_units(text: &str, limit: usize) -> &str {
    &text[..at_unit(text, limit)]
}

/// The last `limit` UTF-16 units of `text`.
pub fn last_units(text: &str, limit: usize) -> &str {
    let start = units(text).saturating_sub(limit);
    let mut count = 0;
    for (index, c) in text.char_indices() {
        if count >= start {
            return &text[index..];
        }
        count += c.len_utf16();
    }
    ""
}

/// One letter as a reader sees it, by the Unicode rules for text segmentation.
static CLUSTER: LazyLock<Regex> = LazyLock::new(|| {
    let consonant = pattern("CONJUNCT_CONSONANT");
    let linker = pattern("CONJUNCT_LINKER");
    let joined = r"[\p{gcb=Extend}\p{gcb=ZWJ}]";
    Regex::new(&format!(
        r"(?xs)^(?:\r\n | [\p{{gcb=Control}}\r\n]
        | \p{{gcb=Prepend}}*
          (?: \p{{gcb=L}}*(?:\p{{gcb=V}}+|\p{{gcb=LV}}\p{{gcb=V}}*|\p{{gcb=LVT}})\p{{gcb=T}}*
            | \p{{gcb=L}}+ | \p{{gcb=T}}+
            | \p{{gcb=Regional_Indicator}}{{2}}
            | {consonant}(?:{joined}*{linker}{joined}*{consonant})+
            | \p{{Extended_Pictographic}}
              (?:\p{{gcb=Extend}}*\p{{gcb=ZWJ}}\p{{Extended_Pictographic}})*
            | [^\p{{gcb=Control}}\r\n] )
          [\p{{gcb=Extend}}\p{{gcb=ZWJ}}\p{{gcb=SpacingMark}}]*
        | .)",
    ))
    .expect("a valid pattern")
});

static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{M}").expect("a valid pattern"));

/// Joins the original makes that the Unicode rules leave out.
fn continues(text: &str, end: usize) -> bool {
    if MARK.is_match(&text[end..]) {
        return true;
    }
    let mut before = text[..end].chars().rev();
    let (last, second, third) = (before.next(), before.next(), before.next());
    let next = text[end..].chars().next();
    if matches!(
        (last, next),
        (Some('\u{e4d}'), Some('\u{e32}')) | (Some('\u{ecd}'), Some('\u{eb2}'))
    ) {
        return true;
    }
    let consonant = |c: Option<char>| c.is_some_and(|c| ('\u{d9a}'..='\u{dc6}').contains(&c));
    consonant(next)
        && matches!(
            (last, second),
            (Some('\u{200d}'), Some('\u{dca}')) | (Some('\u{dca}'), Some('\u{200d}'))
        )
        && consonant(third)
}

/// Up to `limit` UTF-16 units of `text` without splitting a flag, a joined
/// emoji or an accented letter.
pub fn letters(text: &str, limit: usize) -> &str {
    let cut = at_unit(text, limit);
    if cut == text.len() || limit == 0 {
        return &text[..cut];
    }
    let bytes = text.as_bytes();
    let plain = cut > 0 && bytes[cut - 1].is_ascii() && bytes[cut].is_ascii();
    if plain && !(bytes[cut - 1] == b'\r' && bytes[cut] == b'\n') {
        return &text[..cut];
    }
    // The original looks no further than the character at the cut.
    let seen = &text[..at_unit(text, limit + 2)];
    let (mut whole, mut at) = (0, 0);
    while at < seen.len() {
        if at > cut {
            break;
        }
        if at == 0 || !continues(seen, at) {
            whole = at;
        }
        at += CLUSTER.find(&seen[at..]).map_or(1, |cluster| cluster.end());
    }
    if whole > 0 {
        &text[..whole]
    } else {
        &text[..cut]
    }
}

/// `value` on one line, with runs of whitespace as one space.
pub fn one_line(value: &str, limit: usize) -> String {
    let mut out = String::new();
    let (mut length, mut space) = (0, false);
    for c in value.chars() {
        if is_js_space(c) {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            length += 1;
            space = false;
        }
        out.push(c);
        length += c.len_utf16();
        if length > limit {
            break;
        }
    }
    if length <= limit {
        out
    } else {
        ended(&out, limit)
    }
}

/// `text` cut to `limit` units, the last of which says it was cut.
pub fn ended(text: &str, limit: usize) -> String {
    format!(
        "{}…",
        letters(text, limit - 1).trim_end_matches(is_js_space)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::CASES;

    #[test]
    fn text_is_cut_where_the_original_cuts_it() {
        let cases = CASES["letters"].as_array().unwrap();
        assert!(cases.len() >= 100);
        for case in cases {
            let (text, limit) = (case[0].as_str().unwrap(), case[1].as_u64().unwrap());
            assert_eq!(
                letters(text, limit as usize),
                case[2],
                "{text:?} at {limit}"
            );
        }
    }

    #[test]
    fn units_are_counted_from_either_end() {
        assert_eq!(first_units("a😀b", 2), "a");
        assert_eq!(first_units("a😀b", 3), "a😀");
        assert_eq!(last_units("a😀b", 1), "b");
        assert_eq!(last_units("a😀b", 3), "😀b");
        assert_eq!(units("a😀b"), 4);
    }
}
