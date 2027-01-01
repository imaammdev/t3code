//! What a user wants a program started with, read as a shell would.

/// The flags whose next word is always their value.
const TAKES_NEXT: [&str; 1] = ["append-system-prompt"];

/// The flags in order, the last of a name counting, each with its value.
pub type Flags = Vec<(String, Option<String>)>;

pub fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let (mut word, mut quote, mut quoted) = (String::new(), None, false);
    let mut letters = text.chars().peekable();
    while let Some(letter) = letters.next() {
        let next = letters.peek().copied();
        if let Some(open) = quote {
            match letter {
                _ if letter == open => (quote, quoted) = (None, true),
                '\\' if open == '"' && next.is_some_and(|next| "\"\\$`".contains(next)) => {
                    word.extend(letters.next());
                }
                _ => word.push(letter),
            }
            continue;
        }
        match letter {
            '\'' | '"' => (quote, quoted) = (Some(letter), true),
            ' ' | '\t' | '\n' | '\r' | '\u{c}' | '\u{b}' => {
                if quoted || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                    quoted = false;
                }
            }
            '\\' if next.is_some_and(|next| next.is_whitespace() || "'\"".contains(next)) => {
                word.extend(letters.next());
            }
            _ => word.push(letter),
        }
    }
    if quoted || !word.is_empty() {
        words.push(word);
    }
    words
}

pub fn flags(text: &str) -> Flags {
    let mut flags = Flags::new();
    let mut words = words(text).into_iter().peekable();
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        let Some(name) = word.strip_prefix("--") else {
            continue;
        };
        let (name, value) = match name.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => {
                let takes = TAKES_NEXT.contains(&name);
                (name, words.next_if(|next| takes || !next.starts_with("--")))
            }
        };
        match flags.iter_mut().find(|(known, _)| known == name) {
            Some((_, known)) => *known = value,
            None => flags.push((name.to_owned(), value)),
        }
    }
    flags
}

/// Takes a flag out, with its value.
pub fn take(flags: &mut Flags, name: &str) -> Option<Option<String>> {
    let at = flags.iter().position(|(known, _)| known == name)?;
    Some(flags.remove(at).1)
}

/// The values of a flag that may be given more than once; `many` is whether
/// it also takes every word up to the next flag.
pub fn values(text: &str, flag: &str, many: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut collects = false;
    for word in words(text) {
        if word == "--" {
            break;
        }
        if word == flag {
            collects = true;
        } else if let Some(value) = word
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            found.push(value.to_owned());
            collects = false;
        } else if word.starts_with('-') {
            collects = false;
        } else if collects {
            found.push(word);
            collects = many;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_are_read_as_written() {
        let text = r#"--add-dir /a "/b c" --settings '{"x":1}' --chrome --append-system-prompt --odd --model=x --chrome no -- --late"#;
        let flag = |name: &str, value: Option<&str>| (name.to_owned(), value.map(str::to_owned));
        assert_eq!(
            flags(text),
            [
                flag("add-dir", Some("/a")),
                flag("settings", Some(r#"{"x":1}"#)),
                flag("chrome", Some("no")),
                flag("append-system-prompt", Some("--odd")),
                flag("model", Some("x")),
            ]
        );
        assert_eq!(values(text, "--add-dir", true), ["/a", "/b c"]);
        assert_eq!(words(r#"a\ b "c\"d" ''"#), ["a b", "c\"d", ""]);
    }
}
