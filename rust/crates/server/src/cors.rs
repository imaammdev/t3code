//! Which web pages may read this server's answers.
//!
//! Outside development any page may, but never with a browser's cookies: a
//! page elsewhere has to bring a token it was given. In development the web
//! app comes from another origin, and may use its cookies from there.

use std::sync::Arc;

use axum::body::HttpBody;
use axum::extract::{Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE, ORIGIN,
    VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::cors_rules;

const ANY: HeaderValue = HeaderValue::from_static("*");

pub struct Cors {
    /// The origins that may use cookies, in development only.
    trusted: Option<Vec<String>>,
    methods: HeaderValue,
    headers: HeaderValue,
    exposed: HeaderValue,
    max_age: HeaderValue,
}

impl Cors {
    pub fn new(dev_origin: Option<&str>, extra: &[String]) -> Self {
        let rules = cors_rules();
        let list = |names: &[String], by: &str| {
            HeaderValue::from_str(&names.join(by)).expect("contract data")
        };
        Self {
            trusted: dev_origin.map(|own| {
                let own = std::iter::once(own.to_owned());
                own.chain(rules.desktop_origins.iter().chain(extra).cloned())
                    .collect()
            }),
            methods: list(&rules.methods, ", "),
            headers: list(&rules.headers, ","),
            exposed: list(&rules.exposed, ","),
            max_age: rules.max_age.into(),
        }
    }

    fn mark(&self, headers: &mut HeaderMap, origin: Option<&HeaderValue>) {
        headers.remove(ACCESS_CONTROL_ALLOW_ORIGIN);
        match (&self.trusted, origin) {
            (Some(trusted), Some(origin)) => {
                headers.insert(
                    ACCESS_CONTROL_ALLOW_CREDENTIALS,
                    HeaderValue::from_static("true"),
                );
                if trusted.iter().any(|known| *known == *origin) {
                    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
                }
            }
            _ => {
                headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, ANY);
            }
        }
        headers.insert(ACCESS_CONTROL_EXPOSE_HEADERS, self.exposed.clone());
    }

    /// Says what else an answer depends on. The origin matters only in development.
    fn vary(&self, headers: &mut HeaderMap, has_body: bool) {
        let said = headers.remove(VARY);
        let mut names: Vec<&str> = match &said {
            Some(said) => said.to_str().unwrap_or_default().split(',').collect(),
            None if has_body => vec!["Accept-Encoding"],
            None => vec![],
        };
        names.retain(|name| !name.trim().eq_ignore_ascii_case("origin"));
        if self.trusted.is_some() {
            names.push("Origin");
        }
        let names: Vec<&str> = names.into_iter().map(str::trim).collect();
        if let Ok(names) = HeaderValue::from_str(&names.join(", "))
            && !names.is_empty()
        {
            headers.insert(VARY, names);
        }
    }
}

pub async fn apply(State(cors): State<Arc<Cors>>, request: Request, next: Next) -> Response {
    let origin = request.headers().get(ORIGIN).cloned();
    if request.method() == Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        cors.mark(headers, origin.as_ref());
        headers.insert(ACCESS_CONTROL_ALLOW_METHODS, cors.methods.clone());
        headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, cors.headers.clone());
        headers.insert(ACCESS_CONTROL_MAX_AGE, cors.max_age.clone());
        cors.vary(headers, false);
        return response;
    }
    let mut response = next.run(request).await;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let has_body = response.body().size_hint().exact() != Some(0);
        let headers = response.headers_mut();
        cors.mark(headers, origin.as_ref());
        cors.vary(headers, has_body);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(cors: &Cors, origin: Option<&'static str>, vary: Option<&'static str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(vary) = vary {
            headers.insert(VARY, HeaderValue::from_static(vary));
        }
        let origin = origin.map(HeaderValue::from_static);
        cors.mark(&mut headers, origin.as_ref());
        cors.vary(&mut headers, true);
        headers
    }

    #[test]
    fn cookies_are_never_offered_to_every_origin() {
        let packaged = Cors::new(None, &[]);
        let headers = answer(&packaged, Some("https://app.example"), Some("Origin"));
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_CREDENTIALS));
        assert!(!headers.contains_key(VARY));

        let dev = Cors::new(Some("http://localhost:5733"), &["http://box:1".to_owned()]);
        for known in ["http://localhost:5733", "t3code://app", "http://box:1"] {
            let headers = answer(&dev, Some(known), None);
            assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], known);
            assert_eq!(headers[ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
            assert_eq!(headers[VARY], "Accept-Encoding, Origin");
        }
        let headers = answer(&dev, Some("https://app.example"), None);
        assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));
        let headers = answer(&dev, None, Some("Accept-Encoding, Origin"));
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_CREDENTIALS));
    }
}
