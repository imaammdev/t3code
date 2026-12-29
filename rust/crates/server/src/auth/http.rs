//! Authenticating HTTP requests and socket upgrades, and the sign-in endpoints.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path as PathParam, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, COOKIE, HOST, ORIGIN};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::secrets::SecretStore;
use super::sessions::{
    Rejection, SIGNING_SECRET_NAME, SessionMethod, SessionStore, VerifiedSession, VerifyError,
};
use super::{now_millis, to_iso};

const SESSION_COOKIE_NAME: &str = "t3_session";
const MCP_CLIENT_SUBJECT: &str = "mcp-client";
const DESKTOP_RENDERER_ORIGINS: [&str; 2] = ["t3code://app", "t3code-dev://app"];
pub(crate) const DATABASE_FILE: &str = "statev2.sqlite";

/// Scopes that predate fine-grained permissions. Old clients read only these.
const LEGACY_SCOPES: [&str; 8] = [
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "review:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ServerMode {
    Web,
    Desktop,
}

pub struct AuthConfig {
    /// The `userdata` directory: database, secrets, settings.
    pub state_dir: PathBuf,
    pub mode: ServerMode,
    pub port: u16,
    /// The interface the server was asked to listen on; `None` means loopback.
    pub host: Option<String>,
    pub environment_id: String,
    /// The web dev server's origin, when running in development.
    pub dev_origin: Option<String>,
    pub extra_allowed_origins: Vec<String>,
}

/// What a client is told about how to sign in, before it has.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthDescriptor {
    pub policy: &'static str,
    pub bootstrap_methods: Vec<&'static str>,
    pub session_methods: [&'static str; 3],
    pub session_cookie_name: String,
    pub server_update_scope: &'static str,
}

/// The loopback address a server given `host` listens on, or `None` when it
/// may be reached from another machine.
fn loopback_bind_address(host: Option<&str>) -> Option<String> {
    let Some(host) = host else {
        return Some("127.0.0.1".into());
    };
    let address = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if address == "localhost" {
        return Some("127.0.0.1".into());
    }
    let loopback_v4 = address.parse::<Ipv4Addr>().is_ok() && address.starts_with("127.");
    (loopback_v4 || address == "::1").then_some(address)
}

fn is_remote_reachable(host: Option<&str>) -> bool {
    loopback_bind_address(host).is_none()
}

/// Cookies span ports, so servers sharing a hostname need separate names.
pub fn session_cookie_name(config: &AuthConfig) -> String {
    if config.mode == ServerMode::Desktop {
        return format!("{SESSION_COOKIE_NAME}_{}", config.port);
    }
    let public = config.dev_origin.is_none() && is_remote_reachable(config.host.as_deref());
    let seed = if public {
        config.environment_id.clone()
    } else {
        config.state_dir.to_string_lossy().into_owned()
    };
    let hash = &hex::encode(Sha256::digest(seed.as_bytes()))[..12];
    if public {
        format!("{SESSION_COOKIE_NAME}_{hash}")
    } else {
        format!("{SESSION_COOKIE_NAME}_{}_{hash}", config.port)
    }
}

pub fn descriptor(config: &AuthConfig) -> AuthDescriptor {
    let remote = is_remote_reachable(config.host.as_deref());
    let (policy, bootstrap_methods) = match (remote, config.mode) {
        (true, ServerMode::Desktop) => (
            "remote-reachable",
            vec!["desktop-bootstrap", "one-time-token"],
        ),
        (true, ServerMode::Web) => ("remote-reachable", vec!["one-time-token"]),
        (false, ServerMode::Desktop) => ("desktop-managed-local", vec!["desktop-bootstrap"]),
        (false, ServerMode::Web) => ("loopback-browser", vec!["one-time-token"]),
    };
    AuthDescriptor {
        policy,
        bootstrap_methods,
        session_methods: [
            "browser-session-cookie",
            "bearer-access-token",
            "dpop-access-token",
        ],
        session_cookie_name: session_cookie_name(config),
        server_update_scope: "environment:maintain",
    }
}

/// Who an authenticated request or socket belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub session_id: String,
    pub subject: String,
    pub method: SessionMethod,
    pub scopes: Vec<String>,
    pub expires_at: i64,
    pub proof_key_thumbprint: Option<String>,
}

impl From<VerifiedSession> for Session {
    fn from(session: VerifiedSession) -> Self {
        Self {
            session_id: session.session_id,
            subject: session.subject,
            method: session.method,
            scopes: session.scopes,
            expires_at: session.expires_at,
            proof_key_thumbprint: session.proof_key_thumbprint,
        }
    }
}

/// Why a request was not authenticated.
#[derive(Debug, PartialEq)]
pub enum AuthFailure {
    Missing,
    Invalid {
        credential_failure_reason: Option<&'static str>,
        dpop_failure_reason: Option<&'static str>,
    },
    /// The server could not check the credential. Never reported as a bad credential.
    Internal(String),
}

impl AuthFailure {
    const INVALID: Self = Self::Invalid {
        credential_failure_reason: None,
        dpop_failure_reason: None,
    };
    const BAD_PROOF: Self = Self::Invalid {
        credential_failure_reason: None,
        dpop_failure_reason: Some("invalid_proof"),
    };

    fn is_credential_problem(&self) -> bool {
        !matches!(self, Self::Internal(_))
    }
}

impl From<VerifyError> for AuthFailure {
    fn from(error: VerifyError) -> Self {
        match error {
            VerifyError::Rejected(rejection) => Self::Invalid {
                credential_failure_reason: Rejection::credential_failure_reason(rejection),
                dpop_failure_reason: None,
            },
            VerifyError::Internal(cause) => Self::Internal(cause),
        }
    }
}

pub(crate) fn trace_id() -> String {
    hex::encode(uuid::Uuid::new_v4().as_bytes())
}

impl IntoResponse for AuthFailure {
    fn into_response(self) -> Response {
        let trace_id = trace_id();
        let (status, body) = match self {
            Self::Internal(cause) => {
                eprintln!("auth internal error traceId={trace_id}: {cause}");
                let body = json!({
                    "_tag": "EnvironmentInternalError",
                    "code": "internal_error",
                    "reason": "internal_error",
                    "traceId": trace_id,
                });
                (StatusCode::INTERNAL_SERVER_ERROR, body)
            }
            failure => {
                let mut body = serde_json::Map::new();
                body.insert("_tag".into(), "EnvironmentAuthInvalidError".into());
                body.insert("code".into(), "auth_invalid".into());
                let reason = if failure == Self::Missing {
                    "missing_credential"
                } else {
                    "invalid_credential"
                };
                body.insert("reason".into(), reason.into());
                if let Self::Invalid {
                    credential_failure_reason,
                    dpop_failure_reason,
                } = failure
                {
                    if let Some(reason) = credential_failure_reason {
                        body.insert("credentialFailureReason".into(), reason.into());
                    }
                    if let Some(reason) = dpop_failure_reason {
                        body.insert("dpopFailureReason".into(), reason.into());
                    }
                }
                body.insert("traceId".into(), trace_id.into());
                (StatusCode::UNAUTHORIZED, body.into())
            }
        };
        (status, Json(body)).into_response()
    }
}

pub struct Auth {
    pub sessions: SessionStore,
    pub descriptor: AuthDescriptor,
    legacy_cookie_name: Option<&'static str>,
    trusted_origins: HashSet<String>,
}

enum CredentialSource {
    Cookie,
    Bearer,
    Dpop,
}

impl Auth {
    /// Opens the state directory's session table and signing key.
    pub fn open(config: &AuthConfig) -> io::Result<Self> {
        let secrets = SecretStore::open(config.state_dir.join("secrets"))?;
        let key = secrets.get_or_create_random(SIGNING_SECRET_NAME, 32)?;
        let sessions = SessionStore::open(&config.state_dir.join(DATABASE_FILE), key)
            .map_err(io::Error::other)?;
        Ok(Self::new(config, sessions))
    }

    pub fn new(config: &AuthConfig, sessions: SessionStore) -> Self {
        let public_web = config.mode == ServerMode::Web
            && config.dev_origin.is_none()
            && is_remote_reachable(config.host.as_deref());
        Self {
            sessions,
            descriptor: descriptor(config),
            legacy_cookie_name: public_web.then_some(SESSION_COOKIE_NAME),
            trusted_origins: config
                .dev_origin
                .iter()
                .cloned()
                .chain(
                    DESKTOP_RENDERER_ORIGINS
                        .iter()
                        .map(|origin| (*origin).to_owned()),
                )
                .chain(config.extra_allowed_origins.iter().cloned())
                .collect(),
        }
    }

    /// The credential a request presents: this server's cookie first, then
    /// `Authorization`, then the cookie name older public servers used.
    fn credential(&self, headers: &HeaderMap) -> Option<(String, CredentialSource)> {
        let cookies = cookies(headers);
        if let Some(token) = cookies
            .get(self.descriptor.session_cookie_name.as_str())
            .filter(|t| !t.is_empty())
        {
            return Some((token.clone(), CredentialSource::Cookie));
        }
        if let Some(token) = authorization_token(headers, "Bearer ") {
            return Some((token, CredentialSource::Bearer));
        }
        if let Some(token) = authorization_token(headers, "DPoP ") {
            return Some((token, CredentialSource::Dpop));
        }
        let legacy = cookies.get(self.legacy_cookie_name?)?;
        Some((legacy.clone(), CredentialSource::Cookie))
    }

    /// Cookies span ports, so a cookie only counts when the request comes from
    /// the app itself. A missing `Origin` covers same-origin reads and
    /// non-browser clients.
    fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        let Some(origin) = header(headers, ORIGIN.as_str()) else {
            return true;
        };
        if header(headers, "sec-fetch-site") == Some("same-origin")
            || self.trusted_origins.contains(origin)
        {
            return true;
        }
        let Some(origin_host) = origin_host(origin) else {
            return false;
        };
        let first = |name: &str| {
            header(headers, name)
                .and_then(|value| value.split(',').next())
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
        };
        Some(&origin_host) == first(HOST.as_str()).as_ref()
            || Some(&origin_host) == first("x-forwarded-host").as_ref()
    }

    pub fn authenticate_request(&self, headers: &HeaderMap) -> Result<Session, AuthFailure> {
        let (token, source) = self
            .credential(headers)
            .filter(|(token, _)| !token.is_empty())
            .ok_or(AuthFailure::Missing)?;
        if matches!(source, CredentialSource::Cookie) && !self.origin_allowed(headers) {
            return Err(AuthFailure::INVALID);
        }
        let session = self.sessions.verify(&token)?;
        if session.subject == MCP_CLIENT_SUBJECT {
            // MCP client sessions are only accepted by the MCP endpoint.
            return Err(AuthFailure::INVALID);
        }
        // Proof-of-possession is not ported yet. Until it is, a key-bound
        // session is refused outright; it must never pass as a bearer token.
        if session.proof_key_thumbprint.is_some() || matches!(source, CredentialSource::Dpop) {
            return Err(AuthFailure::BAD_PROOF);
        }
        Ok(session.into())
    }

    /// Authenticates a socket upgrade for `route` ("rpc" or "media"). Browsers
    /// cannot set headers on a socket, so the ticket travels in the query.
    pub fn authenticate_upgrade(
        &self,
        headers: &HeaderMap,
        query: &HashMap<String, String>,
        route: &str,
    ) -> Result<Session, AuthFailure> {
        let Some(ticket) = query
            .get("wsTicket")
            .filter(|ticket| !ticket.trim().is_empty())
        else {
            return self.authenticate_request(headers);
        };
        let session = self.sessions.verify_ticket(ticket)?;
        if session.subject == MCP_CLIENT_SUBJECT {
            return Err(AuthFailure::INVALID);
        }
        if session
            .audience
            .as_deref()
            .is_some_and(|audience| audience != route)
        {
            return Err(AuthFailure::INVALID);
        }
        if session.proof_key_thumbprint.is_some() {
            return Err(AuthFailure::BAD_PROOF);
        }
        Ok(session.into())
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn cookies(headers: &HeaderMap) -> HashMap<&str, String> {
    let mut found = HashMap::new();
    for value in headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        for pair in value.split(';') {
            if let Some((name, value)) = pair.split_once('=') {
                found
                    .entry(name.trim())
                    .or_insert_with(|| value.trim().trim_matches('"').to_owned());
            }
        }
    }
    found
}

fn authorization_token(headers: &HeaderMap, scheme: &str) -> Option<String> {
    let value = header(headers, AUTHORIZATION.as_str())?;
    let prefix = value.get(..scheme.len())?;
    if !prefix.eq_ignore_ascii_case(scheme) {
        return None;
    }
    let token = value[scheme.len()..].trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// The `host[:port]` of an origin such as `http://localhost:5733`.
fn origin_host(origin: &str) -> Option<String> {
    let (scheme, rest) = origin.split_once("://")?;
    let host = rest
        .split(['/', '?', '#'])
        .next()?
        .rsplit('@')
        .next()?
        .to_ascii_lowercase();
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => ":80",
        "https" | "wss" => ":443",
        _ => "",
    };
    let host = match default_port {
        "" => host,
        port => host.strip_suffix(port).map(str::to_owned).unwrap_or(host),
    };
    (!host.is_empty()).then_some(host)
}

fn scope_response(scopes: &[String]) -> (Vec<&str>, Vec<&str>) {
    let legacy = scopes
        .iter()
        .map(String::as_str)
        .filter(|scope| LEGACY_SCOPES.contains(scope))
        .collect();
    (legacy, scopes.iter().map(String::as_str).collect())
}

async fn session_state(State(auth): State<Arc<Auth>>, headers: HeaderMap) -> Response {
    match auth.authenticate_request(&headers) {
        Ok(session) => {
            let (scopes, permissions) = scope_response(&session.scopes);
            Json(json!({
                "authenticated": true,
                "auth": auth.descriptor,
                "scopes": scopes,
                "permissions": permissions,
                "sessionMethod": session.method.as_str(),
                "sessionId": session.session_id,
                "expiresAt": to_iso(session.expires_at),
            }))
            .into_response()
        }
        // Being signed out is an answer here, not an error.
        Err(failure) if failure.is_credential_problem() => {
            Json(json!({ "authenticated": false, "auth": auth.descriptor })).into_response()
        }
        Err(failure) => failure.into_response(),
    }
}

fn ticket_response(auth: &Auth, headers: &HeaderMap, route: Option<&str>) -> Response {
    let session = match auth.authenticate_request(headers) {
        Ok(session) => session,
        Err(failure) => return failure.into_response(),
    };
    let verified = VerifiedSession {
        session_id: session.session_id,
        subject: session.subject,
        method: session.method,
        scopes: session.scopes,
        expires_at: session.expires_at,
        proof_key_thumbprint: session.proof_key_thumbprint,
        audience: None,
    };
    let ticket = auth.sessions.issue_ticket(&verified, route, now_millis());
    let body = json!({ "ticket": ticket.token, "expiresAt": to_iso(ticket.expires_at) });
    ([(CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn websocket_ticket(State(auth): State<Arc<Auth>>, headers: HeaderMap) -> Response {
    ticket_response(&auth, &headers, None)
}

async fn websocket_ticket_for(
    State(auth): State<Arc<Auth>>,
    PathParam(route): PathParam<String>,
    headers: HeaderMap,
) -> Response {
    if route != "rpc" && route != "media" {
        return StatusCode::BAD_REQUEST.into_response();
    }
    ticket_response(&auth, &headers, Some(&route))
}

/// The sign-in endpoints ported so far.
pub fn routes() -> Router<Arc<Auth>> {
    Router::new()
        .route("/api/auth/session", get(session_state))
        .route("/api/auth/websocket-ticket", post(websocket_ticket))
        .route(
            "/api/auth/websocket-ticket/{use}",
            post(websocket_ticket_for),
        )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::sessions::{IssueInput, tests::store};

    fn config() -> AuthConfig {
        AuthConfig {
            state_dir: "/srv/t3/userdata".into(),
            mode: ServerMode::Web,
            port: 13773,
            host: None,
            environment_id: "env-1".into(),
            dev_origin: Some("http://localhost:5733".into()),
            extra_allowed_origins: vec![],
        }
    }

    fn auth() -> Arc<Auth> {
        Arc::new(Auth::new(&config(), store()))
    }

    fn issue(auth: &Auth, input: IssueInput) -> String {
        let input = IssueInput {
            ttl: Some(Duration::from_secs(3600)),
            ..input
        };
        auth.sessions.issue(input).unwrap().token
    }

    fn bearer(auth: &Auth) -> String {
        issue(
            auth,
            IssueInput {
                method: Some(SessionMethod::BearerAccessToken),
                ..IssueInput::default()
            },
        )
    }

    async fn call(
        auth: &Arc<Auth>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = routes()
            .with_state(auth.clone())
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect()
    }

    #[test]
    fn the_cookie_name_is_derived_like_the_reference() {
        assert_eq!(
            session_cookie_name(&config()),
            "t3_session_13773_8ebd28add2cd"
        );
        let desktop = AuthConfig {
            mode: ServerMode::Desktop,
            ..config()
        };
        assert_eq!(session_cookie_name(&desktop), "t3_session_13773");
        let public = AuthConfig {
            host: Some("0.0.0.0".into()),
            dev_origin: None,
            ..config()
        };
        assert_eq!(session_cookie_name(&public), "t3_session_61ddabbff1eb");
        assert_eq!(descriptor(&public).policy, "remote-reachable");
        for local in [
            None,
            Some("localhost"),
            Some("127.0.0.1"),
            Some("127.5.5.5"),
            Some("[::1]"),
        ] {
            assert!(!is_remote_reachable(local), "{local:?}");
        }
        for remote in [
            "",
            "0.0.0.0",
            "192.168.1.4",
            "::",
            "example.com",
            "1270.0.0.1",
        ] {
            assert!(is_remote_reachable(Some(remote)), "{remote}");
        }
    }

    #[tokio::test]
    async fn session_state_reports_signed_out_and_signed_in() {
        let auth = auth();
        let (status, _, body) = call(&auth, "GET", "/api/auth/session", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"authenticated": false, "auth": {
                "policy": "loopback-browser",
                "bootstrapMethods": ["one-time-token"],
                "sessionMethods": ["browser-session-cookie", "bearer-access-token", "dpop-access-token"],
                "sessionCookieName": "t3_session_13773_8ebd28add2cd",
                "serverUpdateScope": "environment:maintain",
            }})
        );

        // A bad credential is still just "signed out" here.
        let (status, _, body) = call(
            &auth,
            "GET",
            "/api/auth/session",
            &[("authorization", "Bearer nope")],
        )
        .await;
        assert_eq!(
            (status, &body["authenticated"]),
            (StatusCode::OK, &json!(false))
        );

        let token = bearer(&auth);
        let (status, _, body) = call(
            &auth,
            "GET",
            "/api/auth/session",
            &[("authorization", &format!("Bearer {token}"))],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["sessionMethod"], "bearer-access-token");
        assert_eq!(
            body["scopes"],
            json!([
                "orchestration:read",
                "orchestration:operate",
                "terminal:operate"
            ])
        );
        assert_eq!(body["permissions"].as_array().unwrap().len(), 12);
        assert!(body["expiresAt"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn a_ticket_needs_a_session_and_opens_only_its_own_route() {
        let auth = auth();
        let (status, _, body) = call(&auth, "POST", "/api/auth/websocket-ticket", &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["_tag"], "EnvironmentAuthInvalidError");
        assert_eq!(body["code"], "auth_invalid");
        assert_eq!(body["reason"], "missing_credential");
        assert_eq!(body["traceId"].as_str().unwrap().len(), 32);

        let (status, _, body) = call(
            &auth,
            "POST",
            "/api/auth/websocket-ticket",
            &[("authorization", "Bearer a.b")],
        )
        .await;
        assert_eq!(
            (status, &body["reason"]),
            (StatusCode::UNAUTHORIZED, &json!("invalid_credential"))
        );
        assert!(body.get("credentialFailureReason").is_none());

        let token = bearer(&auth);
        let authorization = format!("Bearer {token}");
        let (status, response_headers, body) = call(
            &auth,
            "POST",
            "/api/auth/websocket-ticket",
            &[("authorization", &authorization)],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_headers["cache-control"], "no-store");
        let query = HashMap::from([(
            "wsTicket".to_owned(),
            body["ticket"].as_str().unwrap().to_owned(),
        )]);
        let session = auth
            .authenticate_upgrade(&HeaderMap::new(), &query, "rpc")
            .unwrap();
        assert_eq!(session.method, SessionMethod::BearerAccessToken);

        let (_, _, media) = call(
            &auth,
            "POST",
            "/api/auth/websocket-ticket/media",
            &[("authorization", &authorization)],
        )
        .await;
        let media = HashMap::from([(
            "wsTicket".to_owned(),
            media["ticket"].as_str().unwrap().to_owned(),
        )]);
        assert!(
            auth.authenticate_upgrade(&HeaderMap::new(), &media, "media")
                .is_ok()
        );
        assert_eq!(
            auth.authenticate_upgrade(&HeaderMap::new(), &media, "rpc"),
            Err(AuthFailure::INVALID)
        );

        // The long-lived token is not a ticket, and an upgrade without one falls back to headers.
        let wrong = HashMap::from([("wsTicket".to_owned(), token.clone())]);
        assert_eq!(
            auth.authenticate_upgrade(&HeaderMap::new(), &wrong, "rpc"),
            Err(AuthFailure::INVALID)
        );
        assert_eq!(
            auth.authenticate_upgrade(&HeaderMap::new(), &HashMap::new(), "rpc"),
            Err(AuthFailure::Missing)
        );
        assert!(
            auth.authenticate_upgrade(
                &headers(&[("authorization", &authorization)]),
                &HashMap::new(),
                "rpc"
            )
            .is_ok()
        );

        // Revoking the session kills its outstanding tickets, and says why.
        auth.sessions
            .revoke(&session.session_id, now_millis())
            .unwrap();
        assert_eq!(
            auth.authenticate_upgrade(&HeaderMap::new(), &query, "rpc"),
            Err(AuthFailure::Invalid {
                credential_failure_reason: Some("session_revoked"),
                dpop_failure_reason: None
            })
        );
        let (status, _, body) = call(
            &auth,
            "POST",
            "/api/auth/websocket-ticket",
            &[("authorization", &authorization)],
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["credentialFailureReason"], "session_revoked");
    }

    #[test]
    fn a_cookie_only_counts_from_the_apps_own_origin() {
        let auth = auth();
        let token = issue(&auth, IssueInput::default());
        let cookie = format!("other=1; t3_session_13773_8ebd28add2cd={token}");
        let with = |extra: &[(&str, &str)]| {
            let mut all = vec![("cookie", cookie.as_str()), ("host", "localhost:13773")];
            all.extend_from_slice(extra);
            auth.authenticate_request(&headers(&all))
        };

        assert!(
            with(&[]).is_ok(),
            "no Origin: same-origin read or a non-browser client"
        );
        assert!(
            with(&[("origin", "http://localhost:13773")]).is_ok(),
            "the server's own host"
        );
        assert!(
            with(&[("origin", "http://localhost:5733")]).is_ok(),
            "the dev web origin"
        );
        assert!(
            with(&[("origin", "t3code://app")]).is_ok(),
            "the desktop app"
        );
        assert!(
            with(&[
                ("origin", "http://evil.test"),
                ("sec-fetch-site", "same-origin")
            ])
            .is_ok()
        );
        assert_eq!(
            with(&[("origin", "http://localhost:9999")]),
            Err(AuthFailure::INVALID),
            "another port"
        );
        assert_eq!(
            with(&[("origin", "http://evil.test")]),
            Err(AuthFailure::INVALID)
        );
        assert_eq!(with(&[("origin", "null")]), Err(AuthFailure::INVALID));

        // A bearer token is not ambient, so the origin does not matter.
        let token = bearer(&auth);
        let authorization = format!("Bearer {token}");
        assert!(
            auth.authenticate_request(&headers(&[
                ("authorization", &authorization),
                ("origin", "http://evil.test")
            ]))
            .is_ok()
        );

        // A cookie under any other name is not a credential.
        let stray = format!("t3_session={token}");
        assert_eq!(
            auth.authenticate_request(&headers(&[("cookie", &stray)])),
            Err(AuthFailure::Missing)
        );
    }

    #[test]
    fn key_bound_and_mcp_sessions_are_refused() {
        let auth = auth();
        let bound = issue(
            &auth,
            IssueInput {
                method: Some(SessionMethod::DpopAccessToken),
                proof_key_thumbprint: Some("thumbprint".into()),
                ..IssueInput::default()
            },
        );
        for scheme in ["Bearer", "DPoP"] {
            let authorization = format!("{scheme} {bound}");
            assert_eq!(
                auth.authenticate_request(&headers(&[("authorization", &authorization)])),
                Err(AuthFailure::BAD_PROOF),
                "{scheme}"
            );
        }
        let plain = bearer(&auth);
        let authorization = format!("DPoP {plain}");
        assert_eq!(
            auth.authenticate_request(&headers(&[("authorization", &authorization)])),
            Err(AuthFailure::BAD_PROOF)
        );

        let mcp = issue(
            &auth,
            IssueInput {
                subject: Some("mcp-client".into()),
                method: Some(SessionMethod::BearerAccessToken),
                ..IssueInput::default()
            },
        );
        let authorization = format!("Bearer {mcp}");
        assert_eq!(
            auth.authenticate_request(&headers(&[("authorization", &authorization)])),
            Err(AuthFailure::INVALID)
        );
    }
}
