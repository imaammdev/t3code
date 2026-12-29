//! Authenticating HTTP requests and socket upgrades, and the sign-in endpoints.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::{Path as PathParam, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN, PRAGMA, SET_COOKIE, WWW_AUTHENTICATE,
};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::asked::{Asked, encoded};
use super::client::Client;
use super::data::AUTH;
use super::dev::DevAuth;
use super::dpop::{self, Expected, Proof, Used};
use super::pairing::NewLink;
use super::secrets::SecretStore;
use super::sessions::{
    IssuedSession, Rejection, SIGNING_SECRET_NAME, SessionMethod, SessionStore, VerifiedSession,
    VerifyError,
};
use super::signin::SignInFailure;
use super::{EpochMillis, now_millis, to_iso};
use crate::contract_data::{check, js_trim};
use crate::rpc::legacy_scope;

const SESSION_COOKIE_NAME: &str = "t3_session";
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
    /// A token that always signs in, for development only.
    pub dev_token: Option<String>,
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
    pub(super) const INVALID: Self = Self::Invalid {
        credential_failure_reason: None,
        dpop_failure_reason: None,
    };
    const BAD_PROOF: Self = Self::proof("invalid_proof");

    const fn proof(reason: &'static str) -> Self {
        Self::Invalid {
            credential_failure_reason: None,
            dpop_failure_reason: Some(reason),
        }
    }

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

/// A failure the client is told only the kind of.
pub(crate) fn internal(reason: &str, cause: &str) -> Response {
    let trace_id = trace_id();
    eprintln!("{reason} traceId={trace_id}: {cause}");
    let body = json!({
        "_tag": "EnvironmentInternalError",
        "code": "internal_error",
        "reason": reason,
        "traceId": trace_id,
    });
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

pub(crate) fn scope_required(permission: &str) -> Response {
    let body = json!({
        "_tag": "EnvironmentScopeRequiredError",
        "code": "insufficient_scope",
        "requiredScope": legacy_scope(permission),
        "requiredPermission": permission,
        "traceId": trace_id(),
    });
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

fn invalid_request(reason: &str) -> Response {
    let body = json!({
        "_tag": "EnvironmentRequestInvalidError",
        "code": "invalid_request",
        "reason": reason,
        "traceId": trace_id(),
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

impl AuthFailure {
    /// The answer to a client, naming `reason` when the server is at fault.
    fn answer(self, reason: &str) -> Response {
        let mut body = Map::new();
        body.insert("_tag".into(), "EnvironmentAuthInvalidError".into());
        body.insert("code".into(), "auth_invalid".into());
        match self {
            Self::Internal(cause) => return internal(reason, &cause),
            Self::Missing => {
                body.insert("reason".into(), "missing_credential".into());
            }
            Self::Invalid {
                credential_failure_reason,
                dpop_failure_reason,
            } => {
                body.insert("reason".into(), "invalid_credential".into());
                if let Some(reason) = credential_failure_reason {
                    body.insert("credentialFailureReason".into(), reason.into());
                }
                if let Some(reason) = dpop_failure_reason {
                    body.insert("dpopFailureReason".into(), reason.into());
                }
            }
        }
        body.insert("traceId".into(), trace_id().into());
        (StatusCode::UNAUTHORIZED, Json(body)).into_response()
    }
}

impl IntoResponse for AuthFailure {
    fn into_response(self) -> Response {
        self.answer("internal_error")
    }
}

/// Tells a client that a proof is what was missing.
fn challenged(mut response: Response) -> Response {
    if response.status() == StatusCode::UNAUTHORIZED {
        let headers = response.headers_mut();
        headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("DPoP"));
    }
    response
}

pub struct Auth {
    pub sessions: Arc<SessionStore>,
    pub descriptor: AuthDescriptor,
    secrets: SecretStore,
    legacy_cookie_name: Option<&'static str>,
    trusted_origins: HashSet<String>,
    /// Held while signing in or revoking; see `signin`.
    pub(super) revocations: Mutex<u64>,
    pub(super) is_dev: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum CredentialSource {
    Cookie,
    LegacyCookie,
    DevCookie,
    Bearer,
    Dpop,
}

impl CredentialSource {
    fn is_cookie(self) -> bool {
        !matches!(self, Self::Bearer | Self::Dpop)
    }
}

/// How often proofs that can no longer be replayed are forgotten.
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);

impl Auth {
    /// Opens the state directory's session table and signing key.
    pub fn open(config: &AuthConfig) -> io::Result<Self> {
        let secrets = SecretStore::open(config.state_dir.join("secrets"))?;
        let key = secrets.get_or_create_random(SIGNING_SECRET_NAME, 32)?;
        let mut sessions = SessionStore::open(&config.state_dir.join(DATABASE_FILE), key)
            .map_err(io::Error::other)?;
        // It exists only where a developer runs the web app from source.
        let dev = config
            .dev_token
            .as_deref()
            .filter(|_| config.mode == ServerMode::Web && config.dev_origin.is_some())
            .map(DevAuth::new)
            .transpose()
            .map_err(io::Error::other)?
            .flatten();
        if let Some(dev) = &dev {
            sessions.keep_dev_session(dev).map_err(io::Error::other)?;
        }
        sessions.dev = dev;
        Ok(Self::new(config, sessions, secrets))
    }

    pub fn new(config: &AuthConfig, sessions: SessionStore, secrets: SecretStore) -> Self {
        let public_web = config.mode == ServerMode::Web
            && config.dev_origin.is_none()
            && is_remote_reachable(config.host.as_deref());
        let origins = config.dev_origin.iter().chain(&AUTH.cors.desktop_origins);
        Self {
            sessions: Arc::new(sessions),
            descriptor: descriptor(config),
            secrets,
            legacy_cookie_name: public_web.then_some(SESSION_COOKIE_NAME),
            trusted_origins: origins
                .chain(&config.extra_allowed_origins)
                .cloned()
                .collect(),
            revocations: Mutex::default(),
            is_dev: config.dev_origin.is_some(),
        }
    }

    /// Runs work that waits on the disk where that holds up nothing else.
    pub async fn off_thread<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, Response> + Send + 'static,
    ) -> Result<T, Response> {
        let auth = self.clone();
        tokio::task::spawn_blocking(move || work(&auth))
            .await
            .unwrap_or_else(|panic| Err(internal("internal_error", &panic.to_string())))
    }

    pub async fn prune_forever(self: Arc<Self>) {
        let mut hours = tokio::time::interval(PRUNE_EVERY);
        loop {
            hours.tick().await;
            let auth = self.clone();
            let pruned = tokio::task::spawn_blocking(move || {
                let age = Duration::from_millis(AUTH.lifetimes.replay_marker.unsigned_abs());
                let markers = &AUTH.replay_markers.all;
                auth.secrets.prune(markers, SystemTime::now() - age)
            });
            match pruned.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("could not remove old proof markers: {error}"),
                Err(panic) => eprintln!("could not remove old proof markers: {panic}"),
            }
        }
    }

    /// The credential a request presents: this server's cookie first, then
    /// `Authorization`, then the cookie name older public servers used.
    fn credential(&self, asked: &Asked) -> Option<(String, CredentialSource)> {
        let mut cookies = asked.cookies();
        let own = cookies.remove(self.descriptor.session_cookie_name.as_str());
        if let Some(token) = own.filter(|token| !token.is_empty()) {
            return Some((token, CredentialSource::Cookie));
        }
        for (scheme, source) in [
            ("Bearer", CredentialSource::Bearer),
            ("DPoP", CredentialSource::Dpop),
        ] {
            if let Some(token) = asked.authorization(scheme) {
                return Some((token.to_owned(), source));
            }
        }
        let legacy = self
            .legacy_cookie_name
            .and_then(|name| cookies.remove(name));
        if let Some(token) = legacy.filter(|token| !token.is_empty()) {
            return Some((token, CredentialSource::LegacyCookie));
        }
        // The dev cookie yields to anything else a request tries to be.
        if asked.header("authorization").is_some() {
            return None;
        }
        let dev = self.sessions.dev.as_ref()?;
        let token = cookies.remove(dev.cookie_name.as_str())?;
        Some((token, CredentialSource::DevCookie))
    }

    /// Cookies span ports, so a cookie only counts when the request comes from
    /// the app itself. A missing `Origin` covers same-origin reads and
    /// non-browser clients.
    fn origin_allowed(&self, asked: &Asked) -> bool {
        if !asked.headers.contains_key(ORIGIN) {
            return true;
        }
        let Some(origin) = asked.header(ORIGIN.as_str()) else {
            return false;
        };
        if asked.header("sec-fetch-site") == Some("same-origin")
            || self.trusted_origins.contains(origin)
        {
            return true;
        }
        let Some(origin_host) = origin_host(origin) else {
            return false;
        };
        let first = |name: &str| {
            asked
                .header(name)
                .and_then(|value| value.split(',').next())
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
        };
        Some(&origin_host) == first(HOST.as_str()).as_ref()
            || Some(&origin_host) == first("x-forwarded-host").as_ref()
    }

    /// Checks that a proof is for this very request. It is not used up yet.
    fn check_proof(
        &self,
        asked: &Asked,
        proof: Option<&str>,
        key: Option<&str>,
        access_token: Option<&str>,
    ) -> Result<Proof, AuthFailure> {
        let url = asked.url().ok_or(AuthFailure::INVALID)?;
        let expected = Expected {
            method: asked.method.as_str(),
            url: &url,
            key,
            access_token,
            now: now_millis(),
        };
        dpop::check(proof, &expected).map_err(AuthFailure::proof)
    }

    pub(super) fn consume(&self, proof: &Proof) -> Result<(), AuthFailure> {
        proof.consume(&self.secrets).map_err(|used| match used {
            Used::Replayed(reason) => AuthFailure::proof(reason),
            Used::Unknown(error) => AuthFailure::Internal(error.to_string()),
        })
    }

    pub fn authenticate_request(&self, asked: &Asked) -> Result<Session, AuthFailure> {
        let (token, source) = self
            .credential(asked)
            .filter(|(token, _)| !token.is_empty())
            .ok_or(AuthFailure::Missing)?;
        if source.is_cookie() && !self.origin_allowed(asked) {
            return Err(AuthFailure::INVALID);
        }
        let session = self.sessions.verify(&token)?;
        if session.subject == AUTH.subjects.mcp_client {
            // MCP client sessions are only accepted by the MCP endpoint.
            return Err(AuthFailure::INVALID);
        }
        match (&session.proof_key_thumbprint, source) {
            (Some(key), CredentialSource::Dpop) => {
                let proof = asked.proof();
                let proof = self.check_proof(asked, proof, Some(key), Some(&token))?;
                self.consume(&proof)?;
            }
            // Neither a key-bound token without its key, nor a proof for a
            // token that names none.
            (Some(_), _) | (None, CredentialSource::Dpop) => return Err(AuthFailure::BAD_PROOF),
            (None, _) => {}
        }
        Ok(session.into())
    }

    /// Authenticates a socket upgrade for `route` ("rpc" or "media"). Browsers
    /// cannot set headers on a socket, so the ticket travels in the query, and
    /// so does the proof that goes with one bound to a key.
    pub fn authenticate_upgrade(
        &self,
        asked: &Asked,
        query: &HashMap<String, String>,
        route: &str,
    ) -> Result<Session, AuthFailure> {
        let Some(ticket) = query
            .get("wsTicket")
            .filter(|ticket| !js_trim(ticket).is_empty())
        else {
            return self.authenticate_request(asked);
        };
        let session = self.sessions.verify_ticket(ticket)?;
        if session.subject == AUTH.subjects.mcp_client {
            return Err(AuthFailure::INVALID);
        }
        if session
            .audience
            .as_deref()
            .is_some_and(|audience| audience != route)
        {
            return Err(AuthFailure::INVALID);
        }
        if let Some(key) = &session.proof_key_thumbprint {
            let proof = asked
                .proof()
                .or_else(|| query.get("dpop").map(String::as_str));
            let proof = self.check_proof(asked, proof, Some(key), Some(ticket))?;
            self.consume(&proof)?;
        }
        Ok(session.into())
    }

    /// Who a request to a signed-in endpoint is from, or the answer to refuse it with.
    pub fn signed_in(&self, asked: &Asked) -> Result<Session, Response> {
        self.authenticate_request(asked).map_err(|failure| {
            let refused = failure.into_response();
            match asked.uses_dpop() {
                true => challenged(refused),
                false => refused,
            }
        })
    }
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

/// Keeps an answer that carries a credential out of every cache.
fn uncached(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// `Sat, 01 Jan 2000 00:00:00 GMT`, the form cookies use.
fn cookie_date(at: EpochMillis) -> String {
    let format = time::macros::format_description!(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
    );
    time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000))
        .ok()
        .and_then(|at| at.format(format).ok())
        .unwrap_or_default()
}

/// A cookie scripts cannot read. A server on a home network has no TLS and
/// still needs it, so it is `Secure` only behind a proxy that adds TLS.
fn set_cookie(response: &mut Response, asked: &Asked, name: &str, token: &str, life: &str) {
    let secure = if asked.is_secure() { "; Secure" } else { "" };
    let token = encoded(token);
    let cookie = format!("{name}={token}{life}; HttpOnly{secure}; SameSite=Lax");
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(SET_COOKIE, cookie);
    }
}

fn until(expires_at: EpochMillis) -> String {
    format!("; Path=/; Expires={}", cookie_date(expires_at))
}

/// Reads a request's body and checks it against the contract. Fields of text
/// are trimmed, and one that is blank is refused.
fn payload(asked: &Asked, body: &[u8], name: &str, expected: &str) -> Result<Value, Response> {
    let kind = asked.header(CONTENT_TYPE.as_str());
    let kind = kind.unwrap_or("application/json");
    let kind = kind.split(';').next().unwrap_or_default();
    let kind = kind.trim().to_ascii_lowercase();
    if kind != expected {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            [(CONTENT_TYPE, "text/plain")],
            format!("Unsupported content-type: {kind}"),
        )
            .into_response());
    }
    let read = match expected {
        "application/json" => serde_json::from_slice(body).ok(),
        _ => Some(form(body)),
    };
    read.and_then(|value| tidied(value, &AUTH.payloads[name]))
        .ok_or_else(|| StatusCode::BAD_REQUEST.into_response())
}

/// A field given twice becomes a list, which no field here may be.
fn form(body: &[u8]) -> Value {
    let mut fields = Map::new();
    for (name, value) in url::form_urlencoded::parse(body) {
        let value = Value::from(value.into_owned());
        match fields.get_mut(&*name) {
            Some(first) => *first = json!([first, value]),
            None => {
                fields.insert(name.into_owned(), value);
            }
        }
    }
    Value::Object(fields)
}

fn tidied(mut value: Value, schema: &Value) -> Option<Value> {
    check(schema, &value, &mut Vec::new()).ok()?;
    let choices = schema["anyOf"]
        .as_array()
        .map_or(std::slice::from_ref(schema), Vec::as_slice);
    for (name, field) in value.as_object_mut()? {
        let is_text = |choice: &Value| {
            let rule = &choice["properties"][name];
            rule["type"] == "string" && rule.get("enum").is_none()
        };
        if let Some(text) = field.as_str().filter(|_| choices.iter().any(is_text)) {
            let text = js_trim(text);
            if text.is_empty() {
                return None;
            }
            *field = text.into();
        }
    }
    Some(value)
}

/// What a session may do, in the names the first clients knew and in full.
fn with_scopes(mut body: Map<String, Value>, scopes: &[String]) -> Map<String, Value> {
    let legacy: Vec<&String> = scopes
        .iter()
        .filter(|scope| LEGACY_SCOPES.contains(&scope.as_str()))
        .collect();
    body.insert("scopes".into(), json!(legacy));
    body.insert("permissions".into(), json!(scopes));
    body
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        _ => Map::new(),
    }
}

type Outcome = Result<Response, Response>;

fn either(outcome: Outcome) -> Response {
    outcome.unwrap_or_else(|refused| refused)
}

fn session_state(auth: &Auth, asked: &Asked) -> Outcome {
    let session = match auth.authenticate_request(asked) {
        Ok(session) => session,
        Err(failure) if failure.is_credential_problem() => {
            // Being signed out is an answer here, not an error.
            let body = json!({ "authenticated": false, "auth": auth.descriptor });
            return Ok(Json(body).into_response());
        }
        Err(failure) => return Err(failure.into_response()),
    };
    let body = json!({ "authenticated": true, "auth": auth.descriptor });
    let mut body = with_scopes(object(body), &session.scopes);
    body.insert("sessionMethod".into(), session.method.as_str().into());
    body.insert("sessionId".into(), session.session_id.into());
    body.insert("expiresAt".into(), to_iso(session.expires_at).into());
    let mut response = Json(body).into_response();
    // Moves a browser on from the cookie name that servers used to share.
    if let Some((token, CredentialSource::LegacyCookie)) = auth.credential(asked)
        && session.method == SessionMethod::BrowserSessionCookie
    {
        let name = &auth.descriptor.session_cookie_name;
        let life = until(session.expires_at);
        set_cookie(&mut response, asked, name, &token, &life);
        response = uncached(response);
    }
    Ok(response)
}

fn browser_session(auth: &Auth, asked: &Asked, body: &[u8]) -> Outcome {
    let asked_for = payload(asked, body, "browserSession", "application/json")?;
    let credential = asked_for["credential"].as_str().unwrap_or_default();
    let previous = auth
        .credential(asked)
        .filter(|(_, source)| source.is_cookie() && *source != CredentialSource::DevCookie);
    let signed_in = auth
        .sign_in_browser(
            credential,
            Client::of(asked),
            previous.as_ref().map(|(token, _)| token.as_str()),
        )
        .map_err(|failure| failure.answer("browser_session_issuance_failed"))?;
    let mut body = with_scopes(object(json!({ "authenticated": true })), &signed_in.scopes);
    body.insert("sessionMethod".into(), signed_in.method.as_str().into());
    body.insert("expiresAt".into(), to_iso(signed_in.expires_at).into());
    let mut response = Json(body).into_response();
    let own = auth.descriptor.session_cookie_name.as_str();
    let name = signed_in.dev_cookie.as_deref().unwrap_or(own);
    let life = until(signed_in.expires_at);
    set_cookie(&mut response, asked, name, &signed_in.token, &life);
    if signed_in.dev_cookie.is_some() {
        let over = format!("; Max-Age=0{}", until(0));
        set_cookie(&mut response, asked, own, "", &over);
    }
    Ok(uncached(response))
}

/// The scopes in a `scope` field, or `None` when it is not one.
fn parse_scope(text: &str) -> Option<Vec<String>> {
    let is_token = |scope: &str| {
        let mut letters = scope.bytes().peekable();
        letters.peek().is_some()
            && letters.all(|byte| matches!(byte, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
    };
    let mut scopes: Vec<String> = Vec::new();
    for scope in text.split(' ') {
        if !is_token(scope) {
            return None;
        }
        if AUTH.scopes.grantable.iter().any(|known| known == scope)
            && !scopes.iter().any(|known| known == scope)
        {
            scopes.push(scope.to_owned());
        }
    }
    (!scopes.is_empty()).then_some(scopes)
}

fn token_answer(session: &IssuedSession) -> Response {
    let left = (session.expires_at - now_millis()).max(0) / 1000;
    let bound = session.proof_key_thumbprint.is_some();
    Json(json!({
        "access_token": session.token,
        "issued_token_type": AUTH.token_types.access,
        "token_type": if bound { "DPoP" } else { "Bearer" },
        "expires_in": left,
        "scope": session.scopes.join(" "),
    }))
    .into_response()
}

fn token(auth: &Auth, asked: &Asked, body: &[u8]) -> Outcome {
    const FAILED: &str = "access_token_issuance_failed";
    let asked_for = payload(asked, body, "token", "application/x-www-form-urlencoded")?;
    let field = |name: &str| asked_for[name].as_str();
    let requested = field("scope")
        .map(|scope| parse_scope(scope).ok_or_else(|| invalid_request("invalid_scope")))
        .transpose()?;
    let proof = asked
        .proof()
        .map(|proof| auth.check_proof(asked, Some(proof), None, None))
        .transpose()
        .map_err(|failure| challenged(failure.answer(FAILED)))?;
    let subject_token = field("subject_token").unwrap_or_default();

    if field("subject_token_type") == Some(&AUTH.token_types.access) {
        if requested.is_some() {
            return Err(uncached(invalid_request("invalid_scope")));
        }
        let Some(proof) = proof else {
            return Err(uncached(challenged(AuthFailure::INVALID.answer(FAILED))));
        };
        let renewed = auth
            .sessions
            .renew(subject_token, &proof.thumbprint, now_millis(), || {
                auth.consume(&proof)
            })
            .map_err(|failure: AuthFailure| uncached(failure.answer(FAILED)))?;
        return Ok(uncached(token_answer(&renewed)));
    }

    let seen = Client::of(asked);
    let client = Client {
        label: field("client_label").map(str::to_owned),
        device_type: field("client_device_type").map_or(seen.device_type, str::to_owned),
        os: field("client_os").map(str::to_owned).or(seen.os),
        ..seen
    };
    let issued = auth
        .exchange(subject_token, requested.as_deref(), client, proof.as_ref())
        .map_err(|failure| {
            uncached(match failure {
                SignInFailure::Auth(failure) => failure.answer(FAILED),
                SignInFailure::ScopeNotGranted => invalid_request("scope_not_granted"),
            })
        })?;
    Ok(uncached(token_answer(&issued)))
}

const MANAGE_ACCESS: &str = "access:write";

fn needs(session: &Session, scope: &str) -> Result<(), Response> {
    match session.scopes.iter().any(|held| held == scope) {
        true => Ok(()),
        false => Err(scope_required(scope)),
    }
}

/// Makes a pairing link. Nobody can pass on more than they have.
fn pairing_token(auth: &Auth, asked: &Asked, body: &[u8]) -> Outcome {
    let session = auth.signed_in(asked)?;
    let asked_for = payload(asked, body, "pairingToken", "application/json")?;
    needs(&session, MANAGE_ACCESS)?;
    let access = asked_for["access"].as_str();
    let is_peer = asked_for["purpose"] == "peer-link";
    let scopes: Vec<String> = match (access, asked_for["scopes"].as_array()) {
        (Some(level), _) => AUTH.scopes.of_access[level].clone(),
        (None, Some(scopes)) => scopes
            .iter()
            .filter_map(|scope| scope.as_str().map(str::to_owned))
            .collect(),
        (None, None) => AUTH.scopes.standard.clone(),
    };
    let distinct: HashSet<&String> = scopes.iter().collect();
    if scopes.is_empty() || distinct.len() != scopes.len() {
        return Err(invalid_request("invalid_scope"));
    }
    for scope in &scopes {
        needs(&session, scope)?;
    }
    let bound = !is_peer && asked_for["bindToSessionKey"] == true;
    if bound && session.proof_key_thumbprint.is_none() {
        return Err(invalid_request("session_key_required"));
    }
    let mut link = NewLink::plain(scopes);
    link.label = asked_for["label"].as_str().map(str::to_owned);
    link.key = session.proof_key_thumbprint.clone().filter(|_| bound);
    if let Some(level) = access {
        if is_peer {
            link.subject = format!("{}{level}", AUTH.subjects.peer_link_prefix);
        } else {
            link.subject = format!("{}{level}", AUTH.subjects.approval_prefix);
            link.approval = Some(level.to_owned());
        }
    }
    let issued = auth
        .create_link(Some(&session.session_id), link)
        .map_err(|failure| failure.answer("pairing_credential_issuance_failed"))?;
    let mut answer = Map::new();
    answer.insert("id".into(), issued.id.into());
    answer.insert("credential".into(), issued.credential.into());
    if let Some(label) = issued.label {
        answer.insert("label".into(), label.into());
    }
    answer.insert("expiresAt".into(), to_iso(issued.expires_at).into());
    if is_peer {
        answer.insert("purpose".into(), asked_for["purpose"].clone());
    }
    if let Some(level) = access {
        answer.insert("access".into(), level.into());
    }
    Ok(Json(answer).into_response())
}

fn revoke_link(auth: &Auth, asked: &Asked, body: &[u8]) -> Outcome {
    let session = auth.signed_in(asked)?;
    let asked_for = payload(asked, body, "revokeLink", "application/json")?;
    needs(&session, MANAGE_ACCESS)?;
    let revoked = auth
        .revoke_link(asked_for["id"].as_str().unwrap_or_default())
        .map_err(|failure| failure.answer("pairing_link_revoke_failed"))?;
    Ok(Json(json!({ "revoked": revoked })).into_response())
}

fn revoke_client(auth: &Auth, asked: &Asked, body: &[u8]) -> Outcome {
    let session = auth.signed_in(asked)?;
    let asked_for = payload(asked, body, "revokeClient", "application/json")?;
    needs(&session, MANAGE_ACCESS)?;
    let target = asked_for["sessionId"].as_str().unwrap_or_default();
    let revoked = auth
        .revoke_client(&session.session_id, target)
        .map_err(|failure| failure.answer("client_session_revoke_failed"))?;
    let Some(revoked) = revoked else {
        let body = json!({
            "_tag": "EnvironmentOperationForbiddenError",
            "code": "operation_forbidden",
            "reason": "current_session_revoke_not_allowed",
            "traceId": trace_id(),
        });
        return Err((StatusCode::FORBIDDEN, Json(body)).into_response());
    };
    Ok(Json(json!({ "revoked": revoked })).into_response())
}

fn revoke_others(auth: &Auth, asked: &Asked, _body: &[u8]) -> Outcome {
    let session = auth.signed_in(asked)?;
    needs(&session, MANAGE_ACCESS)?;
    let revoked = auth
        .revoke_others(&session.session_id)
        .map_err(|failure| failure.answer("client_session_revoke_failed"))?;
    Ok(Json(json!({ "revokedCount": revoked })).into_response())
}

fn ticket(auth: &Auth, asked: &Asked, route: Option<&str>) -> Outcome {
    let session = auth.signed_in(asked)?;
    let key = session.proof_key_thumbprint.as_deref();
    let ticket = auth
        .sessions
        .issue_ticket(&session.session_id, key, route, now_millis());
    let body = json!({ "ticket": ticket.token, "expiresAt": to_iso(ticket.expires_at) });
    Ok(uncached(Json(body).into_response()))
}

async fn websocket_ticket(State(auth): State<Arc<Auth>>, asked: Asked) -> Response {
    either(
        auth.off_thread(move |auth| ticket(auth, &asked, None))
            .await,
    )
}

async fn websocket_ticket_for(
    State(auth): State<Arc<Auth>>,
    PathParam(route): PathParam<String>,
    asked: Asked,
) -> Response {
    if route != "rpc" && route != "media" {
        return StatusCode::BAD_REQUEST.into_response();
    }
    either(
        auth.off_thread(move |auth| ticket(auth, &asked, Some(&route)))
            .await,
    )
}

type Endpoint = fn(&Auth, &Asked, &[u8]) -> Outcome;

fn takes_body(endpoint: Endpoint) -> axum::routing::MethodRouter<Arc<Auth>> {
    post(
        move |State(auth): State<Arc<Auth>>, asked: Asked, body: Bytes| async move {
            either(
                auth.off_thread(move |auth| endpoint(auth, &asked, &body))
                    .await,
            )
        },
    )
}

/// The sign-in endpoints ported so far. T3 Connect's device approvals and the
/// sign-in for agents over MCP are not among them.
pub fn routes() -> Router<Arc<Auth>> {
    let state = |State(auth): State<Arc<Auth>>, asked: Asked| async move {
        either(
            auth.off_thread(move |auth| session_state(auth, &asked))
                .await,
        )
    };
    Router::new()
        .route("/api/auth/session", get(state))
        .route("/api/auth/browser-session", takes_body(browser_session))
        .route("/oauth/token", takes_body(token))
        .route("/api/auth/websocket-ticket", post(websocket_ticket))
        .route(
            "/api/auth/websocket-ticket/{use}",
            post(websocket_ticket_for),
        )
        .route("/api/auth/pairing-token", takes_body(pairing_token))
        .route("/api/auth/pairing-links/revoke", takes_body(revoke_link))
        .route("/api/auth/clients/revoke", takes_body(revoke_client))
        .route("/api/auth/clients/revoke-others", takes_body(revoke_others))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::dpop::tests::Key;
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
            dev_token: None,
        }
    }

    /// The directory goes when the returned guard does.
    fn auth() -> (Arc<Auth>, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        let secrets = SecretStore::open(home.path().to_owned()).unwrap();
        (Arc::new(Auth::new(&config(), store(), secrets)), home)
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

    fn asked(headers: &[(&str, &str)]) -> Asked {
        Asked::new("GET", "/", headers)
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
        let (auth, _home) = auth();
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
                "terminal:operate",
                "relay:read",
                "access:read",
                "access:write",
                "relay:write"
            ])
        );
        assert_eq!(body["permissions"].as_array().unwrap().len(), 16);
        assert!(body["expiresAt"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn a_ticket_needs_a_session_and_opens_only_its_own_route() {
        let (auth, _home) = auth();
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
            .authenticate_upgrade(&asked(&[]), &query, "rpc")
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
            auth.authenticate_upgrade(&asked(&[]), &media, "media")
                .is_ok()
        );
        assert_eq!(
            auth.authenticate_upgrade(&asked(&[]), &media, "rpc"),
            Err(AuthFailure::INVALID)
        );

        // The long-lived token is not a ticket, and an upgrade without one falls back to headers.
        let wrong = HashMap::from([("wsTicket".to_owned(), token.clone())]);
        assert_eq!(
            auth.authenticate_upgrade(&asked(&[]), &wrong, "rpc"),
            Err(AuthFailure::INVALID)
        );
        assert_eq!(
            auth.authenticate_upgrade(&asked(&[]), &HashMap::new(), "rpc"),
            Err(AuthFailure::Missing)
        );
        assert!(
            auth.authenticate_upgrade(
                &asked(&[("authorization", &authorization)]),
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
            auth.authenticate_upgrade(&asked(&[]), &query, "rpc"),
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
        let (auth, _home) = auth();
        let token = issue(&auth, IssueInput::default());
        let cookie = format!("other=1; t3_session_13773_8ebd28add2cd={token}");
        let with = |extra: &[(&str, &str)]| {
            let mut all = vec![("cookie", cookie.as_str()), ("host", "localhost:13773")];
            all.extend_from_slice(extra);
            auth.authenticate_request(&asked(&all))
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
            auth.authenticate_request(&asked(&[
                ("authorization", &authorization),
                ("origin", "http://evil.test")
            ]))
            .is_ok()
        );

        // A cookie under any other name is not a credential.
        let stray = format!("t3_session={token}");
        assert_eq!(
            auth.authenticate_request(&asked(&[("cookie", &stray)])),
            Err(AuthFailure::Missing)
        );
    }

    fn answers(result: Result<Session, AuthFailure>) -> &'static str {
        match result {
            Ok(_) => "ok",
            Err(AuthFailure::Invalid {
                dpop_failure_reason: Some(reason),
                ..
            }) => reason,
            Err(AuthFailure::Invalid { .. }) => "invalid",
            Err(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_key_bound_token_needs_its_key_on_every_use() {
        let (auth, _home) = auth();
        let key = Key::new(1);
        let bound = issue(
            &auth,
            IssueInput {
                method: Some(SessionMethod::DpopAccessToken),
                proof_key_thumbprint: Some(key.thumbprint()),
                ..IssueInput::default()
            },
        );
        let url = "http://localhost/api";
        let now = now_millis();
        let send = |scheme: &str, token: &str, proof: Option<&str>| {
            let authorization = format!("{scheme} {token}");
            let mut headers = vec![("authorization", authorization.as_str())];
            headers.extend(proof.map(|proof| ("dpop", proof)));
            answers(auth.authenticate_request(&Asked::new("GET", "/api?a=1", &headers)))
        };
        let proof = key.prove("GET", url, Some(&bound), "1", now);
        assert_eq!(send("Bearer", &bound, Some(&proof)), "invalid_proof");
        assert_eq!(send("DPoP", &bound, None), "invalid_proof");
        let plain = bearer(&auth);
        assert_eq!(send("DPoP", &plain, Some(&proof)), "invalid_proof");
        // None of those used the proof up. This does.
        assert_eq!(send("dpop", &bound, Some(&proof)), "ok");
        assert_eq!(send("DPoP", &bound, Some(&proof)), "replay");
        let other = Key::new(2).prove("GET", url, Some(&bound), "2", now);
        assert_eq!(send("DPoP", &bound, Some(&other)), "key_mismatch");

        // The cookie of the same name does not make it a bearer token either.
        let cookie = format!("t3_session_13773_8ebd28add2cd={bound}");
        let result = auth.authenticate_request(&asked(&[("cookie", &cookie)]));
        assert_eq!(answers(result), "invalid_proof");

        let session = auth.sessions.verify(&bound).unwrap();
        let ticket = |route| {
            let id = &session.session_id;
            let key = session.proof_key_thumbprint.as_deref();
            auth.sessions.issue_ticket(id, key, route, now).token
        };
        let open = |ticket: &str, proof: Option<String>, route: &str| {
            let mut query = HashMap::from([("wsTicket".to_owned(), ticket.to_owned())]);
            query.extend(proof.map(|proof| ("dpop".to_owned(), proof)));
            answers(auth.authenticate_upgrade(&Asked::new("GET", "/ws?x", &[]), &query, route))
        };
        let socket = "http://localhost/ws";
        let rpc = ticket(Some("rpc"));
        assert_eq!(open(&rpc, None, "rpc"), "invalid_proof");
        let proof = key.prove("GET", socket, Some(&bound), "3", now);
        assert_eq!(open(&rpc, Some(proof), "rpc"), "token_mismatch");
        let proof = key.prove("GET", socket, Some(&rpc), "4", now);
        assert_eq!(open(&rpc, Some(proof.clone()), "rpc"), "ok");
        assert_eq!(open(&rpc, Some(proof), "rpc"), "replay");
        // Media elements cannot prove anything, so their ticket opens media alone.
        assert_eq!(open(&ticket(Some("media")), None, "media"), "ok");
        assert_eq!(open(&ticket(Some("media")), None, "rpc"), "invalid");
    }

    #[test]
    fn mcp_sessions_are_refused() {
        let (auth, _home) = auth();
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
            auth.authenticate_request(&asked(&[("authorization", &authorization)])),
            Err(AuthFailure::INVALID)
        );
    }

    #[test]
    fn a_scope_field_is_read_like_the_original_reads_it() {
        let read = |text: &str| parse_scope(text).map(|scopes| scopes.join(" "));
        assert_eq!(
            read("terminal:read made:up terminal:read access:read").as_deref(),
            Some("terminal:read access:read")
        );
        for bad in [
            "",
            "made:up",
            "terminal:read  access:read",
            "terminal:read\"",
            "a\tb",
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    #[test]
    fn signing_out_everyone_else_also_stops_a_sign_in_under_way() {
        let (auth, _home) = auth();
        let own = auth.sessions.issue(IssueInput::default()).unwrap();
        let link = auth.create_link(None, NewLink::plain(vec!["access:read".into()]));
        let link = link.unwrap();
        assert_eq!(auth.revoke_others(&own.session_id).unwrap(), 0);
        let failure = auth.sign_in_browser(&link.credential, Client::default(), None);
        assert_eq!(failure.err(), Some(AuthFailure::INVALID));
        assert_eq!(
            auth.revoke_client(&own.session_id, &own.session_id),
            Ok(None)
        );

        let link = auth.create_link(None, NewLink::plain(vec!["access:read".into()]));
        let link = link.unwrap().credential;
        let first = auth
            .sign_in_browser(&link, Client::default(), None)
            .unwrap();
        assert!(
            auth.sign_in_browser(&link, Client::default(), None)
                .is_err()
        );
        assert_eq!(auth.revoke_others(&own.session_id).unwrap(), 1);
        assert!(auth.sessions.verify(&first.token).is_err());
        assert!(auth.sessions.verify(&own.token).is_ok());
    }

    #[test]
    fn a_client_that_signs_in_again_ends_its_last_session_and_renews_with_its_key() {
        let (auth, _home) = auth();
        let link = || {
            let link = auth.create_link(None, NewLink::plain(vec!["access:read".into()]));
            link.unwrap().credential
        };
        let first = auth
            .sign_in_browser(&link(), Client::default(), None)
            .unwrap();
        auth.sign_in_browser(&link(), Client::default(), Some(&first.token))
            .unwrap();
        assert!(auth.sessions.verify(&first.token).is_err());

        let (key, url) = (Key::new(1), "http://localhost/oauth/token");
        let request = Asked::new("POST", "/oauth/token", &[]);
        let proof = |key: &Key, jti: &str| {
            let proof = key.prove("POST", url, None, jti, now_millis());
            auth.check_proof(&request, Some(&proof), None, None)
                .unwrap()
        };
        let proved = proof(&key, "1");
        let issued = auth
            .exchange(&link(), None, Client::default(), Some(&proved))
            .unwrap();
        let later = issued.expires_at + 1;
        assert!(auth.sessions.verify_at(&issued.token, later).is_err());
        let renew = |key: &Key, jti: &str| {
            let proof = proof(key, jti);
            let consume = || auth.consume(&proof);
            let renewed = auth
                .sessions
                .renew(&issued.token, &proof.thumbprint, later, consume);
            renewed.map(|session| session.token)
        };
        assert_eq!(renew(&Key::new(2), "2"), Err(AuthFailure::INVALID));
        assert_eq!(renew(&key, "1"), Err(AuthFailure::proof("replay")));
        let renewed = renew(&key, "3").unwrap();
        assert!(auth.sessions.verify_at(&renewed, later).is_ok());
    }
}
