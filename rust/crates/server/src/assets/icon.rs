//! Which file is a project's icon.

use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Value, json};

use super::icon_source::icon_hrefs;
use crate::contract_data::{CALLS, check, js_trim, strings};
use crate::paths::within_root;

/// How much of a page is read for its icon links.
const SOURCE_SCAN_BYTES: u64 = 128 * 1024;

/// A lookup the disk refused, which is not the same as finding nothing.
pub struct LookupError {
    operation: &'static str,
    root: String,
}

impl LookupError {
    pub fn cause(&self) -> Value {
        json!({
            "name": "ProjectFaviconResolutionError",
            "message": format!(
                "Failed to resolve project favicon during {} for workspace {}.",
                self.operation, self.root
            ),
        })
    }
}

/// A path through a file, or a loop of links, names no file either.
fn if_present<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

struct Lookup<'a> {
    root: &'a str,
}

impl Lookup<'_> {
    fn failed(&self, operation: &'static str) -> LookupError {
        LookupError {
            operation,
            root: self.root.to_owned(),
        }
    }

    fn file(&self, path: &str) -> Result<Option<Metadata>, LookupError> {
        let found = if_present(std::fs::metadata(path));
        let found = found.map_err(|_| self.failed("stat-candidate"))?;
        Ok(found.filter(Metadata::is_file))
    }

    /// The first of some paths in the project that names a file.
    fn first<T: AsRef<str>>(&self, candidates: &[T]) -> Result<Option<String>, LookupError> {
        for candidate in candidates {
            let Some(path) = within_root(self.root, candidate.as_ref()) else {
                continue;
            };
            if self.file(&path.absolute)?.is_some() {
                return Ok(Some(path.absolute));
            }
        }
        Ok(None)
    }

    fn declared_in(&self, source_file: &str) -> Result<Option<String>, LookupError> {
        let Some(path) = within_root(self.root, source_file) else {
            return Ok(None);
        };
        if self.file(&path.absolute)?.is_none() {
            return Ok(None);
        }
        let read = std::fs::File::open(&path.absolute).and_then(|file| {
            let mut bytes = Vec::new();
            file.take(SOURCE_SCAN_BYTES).read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        let Some(bytes) = if_present(read).map_err(|_| self.failed("read-source"))? else {
            return Ok(None);
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let candidates: Vec<String> = icon_hrefs(text, source_file.ends_with(".html"))
            .iter()
            .flat_map(|href| href_candidates(href, source_file))
            .collect();
        self.first(&candidates)
    }
}

/// Finds a project's icon: the one chosen for it, the one its `t3.json` names,
/// one at a usual place, one its pages declare, or a framework's default.
pub fn find(root: &str, chosen: Option<&str>) -> Result<Option<String>, LookupError> {
    let favicon = &CALLS["favicon"];
    let lookup = Lookup { root };
    if let Some(chosen) = chosen {
        let found = if chosen.starts_with('/') {
            lookup.file(chosen)?.map(|_| chosen.to_owned())
        } else {
            lookup.first(&[chosen])?
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    if let Some(path) = path_in_project_file(root)
        && let Some(found) = lookup.first(&[path])?
    {
        return Ok(Some(found));
    }
    if let Some(found) = lookup.first(&strings(&favicon["candidates"]))? {
        return Ok(Some(found));
    }
    for source_file in strings(&favicon["sourceFiles"]) {
        if let Some(found) = lookup.declared_in(source_file)? {
            return Ok(Some(found));
        }
    }
    lookup.first(&strings(&favicon["fallbacks"]))
}

/// The `iconPath` of the project's `t3.json`, if the whole file is valid.
fn path_in_project_file(root: &str) -> Option<String> {
    let file = &CALLS["projectFile"];
    let path = Path::new(root).join(file["name"].as_str()?);
    let text = std::fs::metadata(&path)
        .ok()?
        .is_file()
        .then(|| std::fs::read(&path).ok())??;
    let document = lenient_json(&String::from_utf8_lossy(&text))?;
    let schema = &file["schema"];
    let valid =
        check(schema, &document, &mut Vec::new()).is_ok() && has_no_blanks(schema, &document);
    valid
        .then(|| {
            document["iconPath"]
                .as_str()
                .map(js_trim)
                .map(str::to_owned)
        })
        .flatten()
}

/// Text that must not be empty must not be only whitespace either.
fn has_no_blanks(schema: &Value, value: &Value) -> bool {
    match value {
        Value::String(text) => schema["minLength"].is_null() || !js_trim(text).is_empty(),
        Value::Array(items) => items
            .iter()
            .all(|item| has_no_blanks(&schema["items"], item)),
        Value::Object(fields) => fields
            .iter()
            .all(|(name, field)| has_no_blanks(&schema["properties"][name], field)),
        _ => true,
    }
}

/// JSON that may hold comments and trailing commas.
fn lenient_json(text: &str) -> Option<Value> {
    static COMMENTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"("(?:[^"\\]|\\.)*")|//[^\r\n]*|/\*(?s:.*?)\*/"#).expect("a valid pattern")
    });
    static COMMAS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"("(?:[^"\\]|\\.)*")|([\[{]\s*,)|,(\s*[}\]])"#).expect("a valid pattern")
    });
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = COMMENTS.replace_all(text, |found: &Captures<'_>| {
        found.get(1).map_or(" ", |kept| kept.as_str()).to_owned()
    });
    let text = COMMAS.replace_all(&text, |found: &Captures<'_>| {
        let kept = found.get(1).or(found.get(2)).or(found.get(3));
        kept.map_or("", |kept| kept.as_str()).to_owned()
    });
    serde_json::from_str(&text).ok()
}

/// Percent-escapes as `decodeURIComponent` reads them, or the text unchanged
/// where that would throw.
fn percent_decoded(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        if *byte != b'%' {
            bytes.push(*byte);
            continue;
        }
        let digit = |index: usize| {
            after
                .get(index)
                .and_then(|digit| (*digit as char).to_digit(16))
        };
        let (Some(high), Some(low)) = (digit(0), digit(1)) else {
            return text.to_owned();
        };
        bytes.push((high * 16 + low) as u8);
        rest = &after[2..];
    }
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_owned())
}

/// The files a declared icon could be, best guess first.
fn href_candidates(href: &str, source_file: &str) -> Vec<String> {
    static ELSEWHERE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z][a-z0-9+.-]*:|//)").expect("a valid pattern"));
    let href = js_trim(href);
    if ELSEWHERE.is_match(href) {
        return Vec::new();
    }
    let clean = percent_decoded(href.strip_prefix('/').unwrap_or(href));
    if clean.contains('\0') {
        return Vec::new();
    }
    let mut candidates = vec![format!("public/{clean}")];
    // A page in a subfolder is served from there, and its folder has its own `public`.
    if let Some((folder, _)) = source_file
        .rsplit_once('/')
        .filter(|_| source_file.ends_with(".html"))
    {
        let public = if href.starts_with('/') { "public/" } else { "" };
        candidates.push(clean.clone());
        candidates.push(format!("{folder}/{public}{clean}"));
    } else {
        candidates.push(clean);
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_icon_is_looked_for_where_a_page_would_load_it() {
        assert_eq!(
            href_candidates(" /a%20b.svg ", "index.html"),
            ["public/a b.svg", "a b.svg"]
        );
        assert_eq!(
            href_candidates("/a.svg", "web/index.html"),
            ["public/a.svg", "a.svg", "web/public/a.svg"]
        );
        assert_eq!(
            href_candidates("a%zz.svg", "web/index.html"),
            ["public/a%zz.svg", "a%zz.svg", "web/a%zz.svg"]
        );
        for elsewhere in [
            "https://x/a.svg",
            "data:image/svg+xml,x",
            "//x/a.svg",
            "%00",
        ] {
            assert!(href_candidates(elsewhere, "index.html").is_empty());
        }
    }

    #[test]
    fn a_project_file_may_hold_comments_but_must_be_valid() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_str().unwrap();
        let read = |text: &str| {
            std::fs::write(temp.path().join("t3.json"), text).unwrap();
            path_in_project_file(root)
        };
        assert_eq!(path_in_project_file(root), None);
        assert_eq!(
            read("\u{feff}{ // here\n \"iconPath\": \" a//b.svg \", /* } */ }").as_deref(),
            Some("a//b.svg")
        );
        for invalid in [
            "{ , \"iconPath\": \"a.svg\" }",
            "{ \"iconPath\": \" \" }",
            "{ \"iconPath\": \"a.svg\", \"scripts\": [{ \"name\": \"x\" }] }",
            "{ \"iconPath\": \"a.svg\", \"scripts\": [{ \"name\": \"x\", \"command\": \" \" }] }",
            "{ \"iconPath\": \"a.svg\", \"defaultThreadEnvMode\": \"cloud\" }",
            "[]",
        ] {
            assert_eq!(read(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn an_icon_path_cannot_leave_the_project() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(temp.path().join("secret.svg"), "").unwrap();
        std::fs::write(
            project.join("index.html"),
            "<link rel=icon href='../secret.svg'><link rel=icon href='%2e%2e/%2e%2e/secret.svg'>",
        )
        .unwrap();
        let root = project.to_str().unwrap();
        assert!(matches!(find(root, None), Ok(None)));
        assert!(matches!(find(root, Some("../secret.svg")), Ok(None)));
        // Only a person's own choice may name a file elsewhere, by its full path.
        let elsewhere = temp.path().join("secret.svg");
        let chosen = elsewhere.to_str().unwrap();
        assert!(matches!(find(root, Some(chosen)), Ok(Some(found)) if found == chosen));
    }
}
