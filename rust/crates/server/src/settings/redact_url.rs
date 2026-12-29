//! Addresses an operator configured, without the credentials they may carry.

/// `url` with its userinfo and every query value replaced, for an address an
/// operator configured, where a credential can sit under any parameter name.
/// Everything else keeps its original spelling.
pub fn redact_url(url: &str) -> String {
    let url = if url.contains('@') {
        redact_userinfo(url)
    } else {
        url.to_owned()
    };
    let Some(query_start) = url.find('?') else {
        return url;
    };
    let hash_start = url.find('#');
    if hash_start.is_some_and(|hash| hash < query_start) {
        return url;
    }
    let query_end = hash_start.unwrap_or(url.len());
    let query: Vec<String> = url[query_start + 1..query_end]
        .split('&')
        .map(|part| match part.find('=') {
            Some(index) => format!("{}REDACTED", &part[..=index]),
            None => part.to_owned(),
        })
        .collect();
    format!(
        "{}{}{}",
        &url[..=query_start],
        query.join("&"),
        &url[query_end..]
    )
}

fn redact_userinfo(url: &str) -> String {
    // Browsers drop tabs, newlines and leading spaces before parsing; do the
    // same to find the userinfo, keeping each character's place in `url`.
    let mut seen_any = false;
    let normalized: Vec<(usize, char)> = url
        .char_indices()
        .filter(|&(_, c)| {
            let skipped = matches!(c, '\t' | '\n' | '\r') || (!seen_any && c <= ' ');
            seen_any |= !skipped;
            !skipped
        })
        .collect();
    let at = |index: usize| normalized.get(index).map(|&(_, c)| c);
    let is_slash = |c: Option<char>| matches!(c, Some('/' | '\\'));

    // Where the authority starts, and whether the scheme is one whose
    // authority a backslash also ends.
    let scheme_end = normalized.iter().position(|&(_, c)| c == ':');
    let scheme: String = normalized[..scheme_end.unwrap_or(0)]
        .iter()
        .map(|&(_, c)| c.to_ascii_lowercase())
        .collect();
    let (start, special) = if let Some(colon) = scheme_end
        && matches!(scheme.as_str(), "http" | "https" | "ftp" | "ws" | "wss")
    {
        let mut start = colon + 1;
        while is_slash(at(start)) {
            start += 1;
        }
        (start, true)
    } else if let Some(colon) = scheme_end
        && scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
        && at(colon + 1) == Some('/')
        && at(colon + 2) == Some('/')
    {
        (colon + 3, false)
    } else if is_slash(at(0)) && is_slash(at(1)) {
        let mut start = 2;
        while is_slash(at(start)) {
            start += 1;
        }
        (start, true)
    } else {
        return url.to_owned();
    };

    let ends_authority = |c: char| matches!(c, '/' | '?' | '#') || (special && c == '\\');
    let rest = &normalized[start.min(normalized.len())..];
    let end = rest
        .iter()
        .position(|&(_, c)| ends_authority(c))
        .unwrap_or(rest.len());
    match rest[..end].iter().rposition(|&(_, c)| c == '@') {
        Some(userinfo_end) => format!(
            "{}REDACTED:REDACTED{}",
            &url[..rest[0].0],
            &url[rest[userinfo_end].0..]
        ),
        None => url.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values are what the original's `redactUrl` returned for these inputs.
    #[test]
    fn url_redaction_matches_the_reference_cases() {
        for (url, expected) in [
            ("https://otlp.test/v1/traces", "https://otlp.test/v1/traces"),
            (
                "https://otlp.test/?a=1&b=&c",
                "https://otlp.test/?a=REDACTED&b=REDACTED&c",
            ),
            ("https://u:p@h.test/x", "https://REDACTED:REDACTED@h.test/x"),
            (
                "HTTP:\\\\u@h.test\\x@y",
                "HTTP:\\\\REDACTED:REDACTED@h.test\\x@y",
            ),
            (" \thttps://u@h.test", " \thttps://REDACTED:REDACTED@h.test"),
            (
                "custom://u:p@h/x?k=v",
                "custom://REDACTED:REDACTED@h/x?k=REDACTED",
            ),
            ("//u@h.test/p", "//REDACTED:REDACTED@h.test/p"),
            ("mailto:someone@h.test", "mailto:someone@h.test"),
            ("https://h.test/a@b", "https://h.test/a@b"),
            ("https://h.test/#frag?x=1", "https://h.test/#frag?x=1"),
            ("ht\ntps://u@h/", "ht\ntps://REDACTED:REDACTED@h/"),
            ("foo:u@h", "foo:u@h"),
            ("https:u@h/x", "https:REDACTED:REDACTED@h/x"),
            ("\\\\/u@h", "\\\\/REDACTED:REDACTED@h"),
            ("custom:\\\\u@h", "custom:\\\\u@h"),
        ] {
            assert_eq!(redact_url(url), expected, "{url}");
        }
    }
}
