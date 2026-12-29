//! Path arithmetic with Node's POSIX rules, on text as clients send it.

use std::path::Path;

/// Joins, then removes `.`, `..` and doubled slashes without asking the disk.
pub fn resolve(base: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else if base.starts_with('/') {
        format!("{base}/{path}")
    } else {
        let here = std::env::current_dir().unwrap_or_default();
        format!("{}/{base}/{path}", here.display())
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// How to get from one resolved path to another; empty when they are the same.
pub fn relative(from: &str, to: &str) -> String {
    let split = |path: &str| -> Vec<String> {
        path.split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (from, to) = (split(from), split(to));
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts = vec!["..".to_owned(); from.len() - shared];
    parts.extend_from_slice(&to[shared..]);
    parts.join("/")
}

/// Whether a resolved path is the root or below it.
pub fn is_within(path: &str, root: &str) -> bool {
    let relative = relative(root, path);
    relative != ".." && !relative.starts_with("../")
}

/// A path that names a host on some systems, so it is never followed.
pub fn is_network(path: &str) -> bool {
    path.len() >= 2
        && path
            .bytes()
            .take(2)
            .all(|byte| matches!(byte, b'/' | b'\\'))
}

pub fn expand_home(path: &str) -> String {
    let rest = match path {
        "~" => "",
        _ => match path.strip_prefix("~/").or(path.strip_prefix("~\\")) {
            Some(rest) => rest,
            None => return path.to_owned(),
        },
    };
    let home = std::env::home_dir().unwrap_or_default();
    resolve(&home.to_string_lossy(), rest)
}

pub struct WithinRoot {
    pub absolute: String,
    pub relative: String,
}

/// Where a relative path leads, unless it leaves the root or names the root itself.
pub fn within_root(root: &str, path: &str) -> Option<WithinRoot> {
    if path.starts_with('/') {
        return None;
    }
    let absolute = resolve(root, path);
    let relative = relative(&resolve(root, ""), &absolute);
    let leaves = relative.is_empty() || relative == ".." || relative.starts_with("../");
    (!leaves).then_some(WithinRoot { absolute, relative })
}

pub fn real(path: &str) -> std::io::Result<String> {
    Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
}

/// The server's own state files, which no client request may read: its keys,
/// its databases, and whatever it has open.
pub fn is_server_internal(state_dir: &Path, file: &str) -> bool {
    let real_or_resolved = |path: &str| real(path).unwrap_or_else(|_| resolve(path, ""));
    let file = real_or_resolved(file);
    let state = real_or_resolved(&state_dir.to_string_lossy());
    let secrets = real_or_resolved(&state_dir.join("secrets").to_string_lossy());
    let (folder, name) = file.rsplit_once('/').unwrap_or(("", &file));
    is_within(&file, &secrets)
        || (folder == state && name.contains(".sqlite"))
        // macOS does not resolve `/dev/fd/N` to the open file's path.
        || is_within(&file, "/dev/fd")
}

/// What Node says when a file operation fails.
pub fn node_error(error: &std::io::Error, call: &str, file: Option<&str>) -> String {
    let reason = match error.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT: no such file or directory",
        Some(libc::ENOTDIR) => "ENOTDIR: not a directory",
        Some(libc::EACCES) => "EACCES: permission denied",
        Some(libc::EPERM) => "EPERM: operation not permitted",
        Some(libc::ELOOP) => "ELOOP: too many symbolic links encountered",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG: name too long",
        Some(libc::EISDIR) => "EISDIR: illegal operation on a directory",
        Some(libc::EMFILE) => "EMFILE: too many open files",
        Some(libc::EIO) => "EIO: i/o error",
        Some(libc::EEXIST) => "EEXIST: file already exists",
        Some(libc::ENOTEMPTY) => "ENOTEMPTY: directory not empty",
        Some(libc::ENOSPC) => "ENOSPC: no space left on device",
        Some(libc::EROFS) => "EROFS: read-only file system",
        _ => "UNKNOWN: unknown error",
    };
    match file {
        Some(file) => format!("{reason}, {call} '{file}'"),
        None => format!("{reason}, {call}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_resolve_like_nodes() {
        assert_eq!(resolve("/a/b", "../c//./d/"), "/a/c/d");
        assert_eq!(resolve("/a", "/x/../../y"), "/y");
        assert_eq!(resolve("/a/", ""), "/a");
        assert_eq!(relative("/a/b", "/a/c/d"), "../c/d");
        assert_eq!(relative("/", "/a"), "a");
        assert_eq!(relative("/a", "/a"), "");
    }

    #[test]
    fn only_paths_below_the_root_count_as_within() {
        assert!(is_within("/a/b", "/a"));
        assert!(is_within("/a", "/a"));
        assert!(is_within("/a/..b", "/a"));
        assert!(!is_within("/ab", "/a"));
        assert!(!is_within("/", "/a"));
        for refused in [
            ".",
            "",
            "..",
            "a/..",
            "../a",
            "../../etc/passwd",
            "a/../../b",
            "/w/a",
            "/",
        ] {
            assert!(within_root("/w", refused).is_none(), "{refused:?}");
        }
        assert_eq!(within_root("/w", "x/../..b").unwrap().relative, "..b");
        assert_eq!(within_root("/w", "../w/a").unwrap().absolute, "/w/a");
    }

    #[test]
    fn network_paths_are_recognized_with_either_slash() {
        assert!(is_network("//host/share") && is_network("\\\\host") && is_network("/\\host"));
        assert!(!is_network("/host") && !is_network("") && !is_network("/"));
    }
}
