//! Where the program keeps what was said.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;

use serde_json::Value;

use super::Setup;

fn is_said(line: &[u8]) -> bool {
    serde_json::from_slice::<Value>(line)
        .is_ok_and(|entry| entry["type"] == "user" || entry["type"] == "assistant")
}

/// Whether a file tells of a message. Files reach hundreds of megabytes, so it
/// is read no further than the first.
fn holds_talk(file: File) -> std::io::Result<bool> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        if is_said(&line) {
            return Ok(true);
        }
        line.clear();
    }
    Ok(false)
}

/// Whether the program has nothing of a conversation to go on with. Where that
/// cannot be told, it is left to the program.
pub fn is_missing(setup: &Setup, cwd: &str, conversation: &str) -> bool {
    let projects = Path::new(&setup.config_dir()).join("projects");
    let folders = match std::fs::read_dir(projects) {
        Ok(folders) => folders,
        Err(error) => return error.kind() == ErrorKind::NotFound,
    };
    let named = |sign: char| {
        if sign.is_ascii_alphanumeric() {
            sign
        } else {
            '-'
        }
    };
    let own: String = cwd.chars().map(named).collect();
    let mut folders: Vec<_> = folders.flatten().map(|folder| folder.path()).collect();
    folders.sort_by_key(|folder| !folder.ends_with(&own));
    let mut is_missing = true;
    for folder in folders {
        let file = match File::open(folder.join(format!("{conversation}.jsonl"))) {
            Ok(file) => file,
            Err(error) => {
                let is_none =
                    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
                is_missing &= is_none;
                continue;
            }
        };
        match holds_talk(file) {
            Ok(true) => return false,
            Ok(false) => {}
            Err(_) => is_missing = false,
        }
    }
    is_missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_conversation_is_found_wherever_it_was_held() {
        let home = tempfile::tempdir().unwrap();
        let setup = Setup::of(&json!({ "config": { "homePath": home.path() } }));
        let is_missing = |id: &str| is_missing(&setup, "/work/a.b", id);
        assert!(is_missing("one"));
        let projects = Path::new(&setup.config_dir()).join("projects");
        let (own, other) = (projects.join("-work-a-b"), projects.join("-other"));
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let said = "{\"type\":\"summary\"}\nnot json\n{\"type\":\"user\"}\n";
        std::fs::write(own.join("one.jsonl"), said).unwrap();
        std::fs::write(other.join("two.jsonl"), said).unwrap();
        std::fs::write(own.join("empty.jsonl"), "{\"type\":\"summary\"}\n").unwrap();
        // Something is there that cannot be read, so it is not called missing.
        std::fs::create_dir(own.join("odd.jsonl")).unwrap();
        let found = ["one", "two", "empty", "none", "odd"].map(is_missing);
        assert_eq!(found, [false, false, true, true, false]);
    }
}
