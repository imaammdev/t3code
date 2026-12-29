//! What a request says about itself, as far as signing in cares.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::header::{AUTHORIZATION, COOKIE, HOST};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Uri};
use url::Url;

#[derive(Clone)]
pub struct Asked {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub peer: Option<IpAddr>,
}

impl<S: Sync> FromRequestParts<S> for Asked {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Infallible> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        Ok(Self {
            method: parts.method.clone(),
            uri: parts.uri.clone(),
            headers: parts.headers.clone(),
            peer: peer.map(|ConnectInfo(address)| address.ip()),
        })
    }
}

impl Asked {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }

    /// The `DPoP` header. One that is sent twice, or is not text, proves nothing.
    pub fn proof(&self) -> Option<&str> {
        let mut proofs = self.headers.get_all("dpop").iter();
        let proof = proofs.next()?.to_str().unwrap_or_default();
        Some(if proofs.next().is_none() { proof } else { "" })
    }

    /// The address the client asked for. A proxy that ends TLS says so in
    /// `X-Forwarded-Proto`; nothing else can make a request count as secure.
    pub fn url(&self) -> Option<Url> {
        let scheme = match self.header("x-forwarded-proto") {
            Some("https") => "https",
            _ => "http",
        };
        let host = self.header(HOST.as_str()).unwrap_or("localhost");
        let path = self.uri.path_and_query().map_or("/", |path| path.as_str());
        let base = Url::parse(&format!("{scheme}://{host}")).ok()?;
        base.join(&format!(".{path}")).ok()
    }

    pub fn is_secure(&self) -> bool {
        self.url().is_some_and(|url| url.scheme() == "https")
    }

    /// The token an `Authorization` header carries under `scheme`.
    pub fn authorization(&self, scheme: &str) -> Option<&str> {
        let value = self.header(AUTHORIZATION.as_str())?;
        let (used, token) = value.split_at_checked(scheme.len())?;
        let token = token.strip_prefix(' ')?.trim();
        (used.eq_ignore_ascii_case(scheme) && !token.is_empty()).then_some(token)
    }

    /// Whether the client tried to use a key-bound token, bound or not.
    pub fn uses_dpop(&self) -> bool {
        self.header(AUTHORIZATION.as_str())
            .and_then(|value| value.get(..5))
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("DPoP "))
    }

    pub fn cookies(&self) -> HashMap<&str, String> {
        let mut found = HashMap::new();
        for value in self
            .headers
            .get_all(COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
        {
            for (name, value) in value.split(';').filter_map(|pair| pair.split_once('=')) {
                found.entry(name.trim()).or_insert_with(|| {
                    let value = value.trim().trim_matches('"');
                    decoded(value).unwrap_or_else(|| value.to_owned())
                });
            }
        }
        found
    }

    #[cfg(test)]
    pub(crate) fn new(method: &str, uri: &str, headers: &[(&str, &str)]) -> Self {
        Self {
            method: method.parse().unwrap(),
            uri: uri.parse().unwrap(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
                .collect(),
            peer: None,
        }
    }
}

/// `decodeURIComponent`, which refuses what is not valid UTF-8 or half an escape.
fn decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        rest = after;
        if *first == b'%' {
            let (escape, after) = rest.split_at_checked(2)?;
            bytes.push(hex::decode(escape).ok()?[0]);
            rest = after;
        } else {
            bytes.push(*first);
        }
    }
    String::from_utf8(bytes).ok()
}

/// `encodeURIComponent`.
pub(super) fn encoded(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => char::from(byte).to_string(),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requests_address_is_what_the_client_called_it() {
        let url = |uri: &str, headers: &[(&str, &str)]| {
            Asked::new("GET", uri, headers).url().map(String::from)
        };
        for (host, forwarded, uri, expected) in [
            (
                "Other.Example:80",
                "http",
                "/a?b=1",
                Some("http://other.example/a?b=1"),
            ),
            (
                "box.example:443",
                "https",
                "/a",
                Some("https://box.example/a"),
            ),
            (
                "box.example",
                "https,http",
                "/a",
                Some("http://box.example/a"),
            ),
            (
                "box.example",
                "HTTPS",
                "//evil/a",
                Some("http://box.example//evil/a"),
            ),
            ("bad host", "http", "/a", None),
        ] {
            let headers = [("host", host), ("x-forwarded-proto", forwarded)];
            assert_eq!(
                url(uri, &headers).as_deref(),
                expected,
                "{host} {forwarded}"
            );
        }
        assert_eq!(url("/", &[]).as_deref(), Some("http://localhost/"));
    }

    #[test]
    fn authorization_and_cookies_are_read_like_the_original_reads_them() {
        let token = |value: &str| {
            Asked::new("GET", "/", &[("authorization", value)])
                .authorization("Bearer")
                .map(str::to_owned)
        };
        assert_eq!(token("bearer  a.b ").as_deref(), Some("a.b"));
        for value in ["Bearer", "Bearer ", "Bearera.b", "DPoP a.b"] {
            assert_eq!(token(value), None, "{value}");
        }
        let asked = Asked::new("GET", "/", &[("cookie", "a=1; b=\"x%20y\"; a=2; c=%zz; d")]);
        let cookies = asked.cookies();
        assert_eq!(
            [&cookies["a"], &cookies["b"], &cookies["c"]],
            ["1", "x y", "%zz"]
        );
        assert_eq!(cookies.len(), 3);
        assert_eq!(decoded(&encoded("a b/é%;=")).as_deref(), Some("a b/é%;="));
    }
}
