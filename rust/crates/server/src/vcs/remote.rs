//! Which repository a remote's address names, however it is spelled.

use regex::Regex;
use url::Url;

/// A pattern that is built once.
macro_rules! pattern {
    ($pattern:expr) => {{
        static PATTERN: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).expect("a valid pattern"));
        &*PATTERN
    }};
}
pub(crate) use pattern;

struct Repository {
    host: String,
    path: String,
}

fn drop_git_suffix(path: &str) -> &str {
    let at = path.len().wrapping_sub(4);
    match path.get(at..) {
        Some(end) if end.eq_ignore_ascii_case(".git") => &path[..at],
        _ => path,
    }
}

/// Percent escapes undone, or nothing when they do not spell text. A `%` that
/// starts no escape stays as typed.
fn decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escape = bytes
            .get(at + 1..at + 3)
            .filter(|_| bytes[at] == b'%')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        out.push(escape.unwrap_or(bytes[at]));
        at += if escape.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).ok()
}

/// `encodeURIComponent`, in lower case.
fn encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte.to_ascii_lowercase() as char);
        } else {
            out.push_str(&format!("%{byte:02x}"));
        }
    }
    out
}

/// A repository path in one lower-case spelling.
fn canonical_path(path: &str) -> String {
    let segment = |segment: &str| match decoded(segment) {
        Some(text) => encoded(&text.to_lowercase()),
        None => segment.to_lowercase(),
    };
    path.split('/').map(segment).collect::<Vec<_>>().join("/")
}

/// git sends the path of `host:path` as written, except that Azure's names are
/// escaped in it.
fn canonical_scp_path(host: &str, path: &str) -> String {
    let azure = matches!(host, "ssh.dev.azure.com" | "vs-ssh.visualstudio.com");
    if azure && path.starts_with("v3/") {
        canonical_path(path)
    } else {
        canonical_path(&path.replace('%', "%25"))
    }
}

/// The helper and the address of git's `<helper>::<address>`.
fn helper(url: &str) -> Option<(&str, &str)> {
    let found = pattern!(r"(?is)^\s*([a-z][a-z0-9+.-]*)::(.*)$").captures(url)?;
    Some((found.get(1)?.as_str(), found.get(2)?.as_str()))
}

fn for_parsing(url: &str) -> String {
    let remote = url.trim().trim_end_matches('/').to_lowercase();
    if remote.starts_with("ssh://") {
        remote.replace('#', "%23")
    } else {
        remote
    }
}

fn ascii_host(host: &str) -> String {
    decoded(host)
        .filter(|text| !text.is_ascii())
        .and_then(|text| Url::parse(&format!("https://{text}")).ok())
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| host.to_owned())
}

fn repository(url: &str, keep_git_suffix: bool) -> Option<Repository> {
    if helper(url).is_some() {
        return None;
    }
    let shorten = |path: &str| {
        let path = if keep_git_suffix {
            path
        } else {
            drop_git_suffix(path)
        };
        path.trim_end_matches('/').to_owned()
    };
    let remote = for_parsing(url);
    if pattern!(r"^(?:ssh|https?|git)://").is_match(&remote) {
        let url = Url::parse(&remote).ok()?;
        let path = canonical_path(url.path().trim_end_matches('/'));
        let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let host = url.host_str().unwrap_or_default();
        if !host.is_empty() && segments.len() > 1 {
            return Some(Repository {
                host: ascii_host(host),
                path: shorten(&segments.join("/")),
            });
        }
    }
    // A single letter before the `:` is a Windows drive.
    if pattern!(r"^[a-z]:").is_match(&remote) {
        return None;
    }
    let found = pattern!(
        r"(?i)^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/+(?:[^/\s]| )+)+)$"
    )
    .captures(&remote)?;
    let (host, path) = (found.get(1)?.as_str(), found.get(2)?.as_str());
    let single = pattern!("/+").replace_all(path, "/");
    let path = shorten(&canonical_scp_path(host, &single));
    let host = if host.starts_with('[') {
        let url = Url::parse(&format!("ssh://{host}")).ok()?;
        url.host_str()?.to_owned()
    } else {
        ascii_host(host)
    };
    Some(Repository { host, path })
}

/// `host/path` for a remote that names a host, otherwise the remote itself.
pub fn normalized(url: &str) -> String {
    if let Some((helper, address)) = helper(url) {
        return format!("{}::{}", helper.to_lowercase(), normalized(address));
    }
    if let Some(Repository { host, path }) = repository(url, false) {
        return format!("{host}/{path}");
    }
    let remote = for_parsing(url);
    // Clients see the key, so it keeps no password, query or fragment.
    let Some(parts) = pattern!(r"^([a-z][a-z0-9+.-]*)://(?:([^/?#]*)@)?([^?#]*)").captures(&remote)
    else {
        return drop_git_suffix(&remote).to_owned();
    };
    let part = |index| parts.get(index).map_or("", |part| part.as_str());
    let user = part(2).split(':').next().unwrap_or_default();
    let login = if part(1) == "ssh" && !user.is_empty() {
        format!("{user}@")
    } else {
        String::new()
    };
    let plain = for_parsing(&format!("{}://{login}{}", part(1), part(3)));
    drop_git_suffix(&plain).trim_end_matches('/').to_owned()
}

/// The spelling a remote's host uses for the repository on the web.
fn spelled_by_host(key: &str) -> Option<String> {
    let suffix = |path: &str| path.strip_suffix(".git").unwrap_or(path).to_owned();
    if let Some(path) = key
        .strip_prefix("altssh.gitlab.com/")
        .filter(|path| !path.is_empty())
    {
        return Some(format!("gitlab.com/{}", suffix(path)));
    }
    if let Some(found) = pattern!(r"^source\.tanstack\.com/(?:@|%40)([^/@%]+/[^/]+)$").captures(key)
    {
        return Some(format!("source.tanstack.com/{}", suffix(&found[1])));
    }
    if let Some(found) = pattern!(r"^(?:alt)?ssh\.bitbucket\.org/([^/]+/[^/]+)$").captures(key) {
        return Some(format!("bitbucket.org/{}", suffix(&found[1])));
    }
    if let Some(found) =
        pattern!(r"^(ssh\.dev\.azure\.com|vs-ssh\.visualstudio\.com)/v3/([^/]+)/([^/]+)/([^/]+)$")
            .captures(key)
    {
        let (host, organization, project, name) = (&found[1], &found[2], &found[3], &found[4]);
        return Some(if host == "ssh.dev.azure.com" {
            format!("dev.azure.com/{organization}/{project}/_git/{name}")
        } else {
            format!("{organization}.visualstudio.com/{project}/_git/{name}")
        });
    }
    let host = key.split('/').next()?;
    super::source_control::is_azure(host).then(|| key.to_owned())
}

/// The key two spellings of one repository's address share.
pub fn key(url: &str) -> String {
    repository(url, true)
        .and_then(|written| spelled_by_host(&format!("{}/{}", written.host, written.path)))
        .unwrap_or_else(|| normalized(url))
}

/// The address without anything that signs in. SSH keeps its user, which is part
/// of the address.
pub fn without_credentials(url: &str) -> String {
    let url = url.trim_start();
    if let Some(found) = pattern!(r"(?is)^([a-z][a-z0-9+.-]*::)(.*)$").captures(url) {
        return format!("{}{}", &found[1], without_credentials(&found[2]));
    }
    let Some(found) = pattern!(r"(?is)^([a-z][a-z0-9+.-]*://)([^/]*)(.*)$").captures(url) else {
        return url.to_owned();
    };
    let (scheme, authority, path) = (&found[1], &found[2], &found[3]);
    let (login, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    let address = format!("{host}{path}");
    if !matches!(scheme, "ssh://" | "git+ssh://" | "ssh+git://") {
        return format!("{scheme}{}", pattern!(r"\?[^#]*").replace(&address, ""));
    }
    let user = login.split(':').next().unwrap_or_default();
    let at = if user.is_empty() { "" } else { "@" };
    format!("{scheme}{user}{at}{address}")
}

/// The owner and name as the address writes them.
pub fn written_path(url: &str) -> Option<String> {
    let remote = url.trim();
    let scheme = |pattern: &Regex| pattern.is_match(remote);
    let remote = if scheme(pattern!("(?i)^ssh://")) {
        remote.split('?').next()?
    } else if scheme(pattern!("(?i)^(?:https?|git)://")) {
        remote.split(['?', '#']).next()?
    } else {
        remote
    };
    // The original's pattern, without the look-ahead: `::` is no address.
    let address = pattern!(
        r"(?i)^(?:[^@/:\s]+@[^:/\s]+:/?|([^@:/\\\s]{2,}:)/?|(?:ssh|https?|git)://[^/\s]+/)((?:[^/\s]+(?: +[^/\s]+)*/)+[^/\s]+?(?: +[^/\s]+?)*)(?:\.git)?/?$"
    );
    let found = address.captures(remote)?;
    if let Some(prefix) = found.get(1)
        && remote[prefix.end()..].starts_with(':')
    {
        return None;
    }
    let path = found.get(2)?.as_str().trim();
    (!path.is_empty()).then(|| path.to_owned())
}

/// `user@host:path`, which git reads as SSH.
pub fn is_scp(url: &str) -> bool {
    let url = url.trim();
    let drive = pattern!(r"^[a-zA-Z]:(?:[/\\]|$)").is_match(url);
    let address = pattern!(r"^(?:[^@/\s]+@)?(\[[^\]@/\s]+\]|[^:/\s\[\]]+):(.+)$");
    !drive
        && address
            .captures(url)
            .is_some_and(|found| !found[2].starts_with("//"))
}

pub fn is_ssh(url: &str) -> bool {
    let url = url.trim();
    let without_user =
        pattern!(r"^[^@:/\\\s-][^@:/\\\s]+:(/?(?:[^/\s]| )+(?:/+(?:[^/\s]| )+)*/*)$");
    pattern!(r"^[^-@/\\:\s][^/\\:\s]*@[^@:/]+:").is_match(url)
        || url.to_lowercase().starts_with("ssh://")
        || without_user
            .captures(url)
            .is_some_and(|found| !found[1].starts_with(':'))
}

/// The owner and name to show for a repository, in the address's own letters
/// where they name the same one.
pub fn display_path(key: &str, url: &str) -> String {
    let (host, path) = key.split_once('/').unwrap_or((key, ""));
    let Some(written) = written_path(url) else {
        return path.to_owned();
    };
    let expected = canonical_path(path);
    let scp = is_scp(url);
    [written.clone(), format!("{written}.git")]
        .into_iter()
        .find(|written| {
            let found = if scp {
                canonical_scp_path(host, written)
            } else {
                canonical_path(written)
            };
            found == expected
        })
        .unwrap_or_else(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn remotes_name_the_repository_the_original_says_they_do() {
        let cases: Value = serde_json::from_str(contract::GIT_CASES_JSON).unwrap();
        let cases = cases["remotes"].as_object().unwrap();
        assert!(cases.len() > 1000);
        let mut wrong = Vec::new();
        for (url, expected) in cases {
            let found = json!({
                "key": key(url),
                "plain": without_credentials(url),
                "path": written_path(url),
                "scp": is_scp(url),
                "ssh": is_ssh(url),
            });
            if found != *expected {
                wrong.push(format!("{url}\n  expected {expected}\n  found    {found}"));
            }
        }
        let list = wrong[..wrong.len().min(20)].join("\n");
        assert!(wrong.is_empty(), "{} wrong:\n{list}", wrong.len());
    }
}
