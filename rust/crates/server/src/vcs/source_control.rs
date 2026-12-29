//! Which service hosts a repository, told from its remote's address alone.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

struct Remote<'a> {
    /// The host with its port, except where the port only carries SSH.
    host: String,
    hostname: String,
    /// The scheme and the path, for an address a browser could open.
    web: Option<(&'a str, &'a str)>,
}

fn parse(url: &str) -> Option<Remote<'_>> {
    static SCP_WITHOUT_USER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([^@:/\\\s-][^@:/\\\s]+):/?[^/:\s](?:[^/\s]| )*(?:/+(?:[^/\s]| )+)*/*$")
            .expect("a valid pattern")
    });
    if let Some((scheme, rest)) = url.split_once("://") {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, after) = rest.split_at(end);
        let host = authority.rsplit('@').next()?.to_lowercase();
        let port_at = host
            .rfind(':')
            .filter(|colon| !host[*colon..].contains(']'));
        let hostname = port_at.map_or(&host[..], |colon| &host[..colon]).to_owned();
        if hostname.is_empty() {
            return None;
        }
        let scheme_name = scheme.to_lowercase();
        let port = port_at.map_or("", |colon| &host[colon + 1..]);
        let default_port = match scheme_name.as_str() {
            "http" => "80",
            "https" => "443",
            _ => "",
        };
        let host = if scheme_name == "ssh" || port == default_port {
            hostname.clone()
        } else {
            host
        };
        let web = matches!(scheme_name.as_str(), "http" | "https").then(|| {
            let path = after.split(['?', '#']).next().unwrap_or_default();
            (
                if scheme_name == "http" {
                    "http"
                } else {
                    "https"
                },
                path,
            )
        });
        return Some(Remote {
            host,
            hostname,
            web,
        });
    }
    // `user@host:path`, which SSH reads as an address when no `/` comes before the `:`.
    let (target, _) = url.split_once(':')?;
    let host = if let Some((user, host)) = target.rsplit_once('@') {
        let is_address = !target.contains(['/', '\\', '[', ']']) && !url.starts_with('-');
        Some(host).filter(|host| is_address && !user.is_empty() && !host.is_empty())?
    } else {
        // Without a user, a single letter is a Windows drive.
        SCP_WITHOUT_USER.captures(url)?.get(1)?.as_str()
    };
    let hostname = host.to_lowercase();
    Some(Remote {
        host: hostname.clone(),
        hostname,
        web: None,
    })
}

pub fn is_azure(hostname: &str) -> bool {
    hostname == "dev.azure.com"
        || hostname.ends_with(".dev.azure.com")
        || hostname.ends_with(".visualstudio.com")
}

/// Whether the address belongs to a service this server knows.
pub fn is_recognized(url: &str) -> bool {
    recognize(url).is_some_and(|found| found["kind"] != "unknown")
}

/// The host a remote names, with its port and without.
pub fn host_of(url: &str) -> Option<(String, String)> {
    let remote = parse(url.trim())?;
    Some((remote.host, remote.hostname))
}

/// The path a Bitbucket Data Center is served under, if this is one of its addresses.
fn bitbucket_mount(path: &str) -> Option<&str> {
    static PAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^((?:/[^/]+)*?)/(?:projects|users)/[^/]+/repos/[^/]+(?:/.*)?$")
            .expect("a valid pattern")
    });
    static CLONE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^((?:/[^/]+)*?)/scm/[^/]+/[^/]+/?$").expect("a valid pattern")
    });
    if path.is_empty() || path == "/" {
        return Some("");
    }
    let found = PAGE.captures(path).or_else(|| CLONE.captures(path))?;
    Some(found.get(1)?.as_str())
}

pub fn recognize(url: &str) -> Option<Value> {
    let remote = parse(url.trim())?;
    let (host, hostname) = (&remote.host, remote.hostname.as_str());
    let labelled = |label: &str| hostname.split('.').any(|part| part == label);
    let under = |domain: &str| {
        hostname
            .strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    let secure = format!("https://{host}");
    let named = |public: &str, name: &str| {
        if hostname == public {
            name.to_owned()
        } else {
            format!("{name} Self-Hosted")
        }
    };
    let (kind, name, base) = if matches!(hostname, "git.cafe" | "staging.git.cafe") {
        ("gitcafe", "GitCafe".into(), format!("https://{hostname}"))
    } else if hostname == "source.tanstack.com" {
        let base = "https://source.tanstack.com";
        ("tanstack-source", "TanStack Source".into(), base.into())
    } else if hostname == "origin.cursor.com" {
        let base = "https://cursor.com/codebase";
        ("cursor-origin", "Cursor Origin".into(), base.into())
    } else if hostname == "codeberg.org" || labelled("forgejo") || labelled("gitea") {
        let scheme = remote.web.map_or("https", |(scheme, _)| scheme);
        ("forgejo", "Forgejo".into(), format!("{scheme}://{host}"))
    } else if hostname == "github.com" || hostname.ends_with(".ghe.com") || labelled("github") {
        ("github", named("github.com", "GitHub"), secure)
    } else if hostname == "altssh.gitlab.com" {
        ("gitlab", "GitLab".into(), "https://gitlab.com".into())
    } else if hostname == "gitlab.com" || labelled("gitlab") {
        ("gitlab", named("gitlab.com", "GitLab"), secure)
    } else if is_azure(hostname) {
        ("azure-devops", "Azure DevOps".into(), secure)
    } else if under("bitbucket.org") {
        let base = "https://bitbucket.org";
        ("bitbucket", "Bitbucket".into(), base.into())
    } else if labelled("bitbucket") {
        let base = match remote.web {
            None => Some(secure.clone()),
            Some((scheme, path)) => {
                bitbucket_mount(path).map(|mount| format!("{scheme}://{host}{mount}"))
            }
        };
        match base {
            Some(base) => (
                "bitbucket-data-center",
                "Bitbucket Data Center".into(),
                base,
            ),
            None => ("bitbucket", "Bitbucket Self-Hosted".into(), secure),
        }
    } else {
        ("unknown", host.clone(), secure)
    };
    Some(json!({ "kind": kind, "name": name, "baseUrl": base }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_are_recognized_as_the_original_recognizes_them() {
        let cases: Value = serde_json::from_str(contract::STARTUP_CASES_JSON).unwrap();
        let cases = cases["remotes"].as_object().unwrap();
        assert!(cases.len() > 300);
        let mut wrong = Vec::new();
        for (url, expected) in cases {
            let found = recognize(url).unwrap_or_default();
            if found != *expected {
                wrong.push(format!("{url}\n  expected {expected}\n  found    {found}"));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }
}
