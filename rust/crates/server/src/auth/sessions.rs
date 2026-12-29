//! Sessions: issuing and checking the tokens clients present.
//!
//! A token is `<base64url(JSON claims)>.<signature>`. The signature proves the
//! server issued it; the `auth_sessions` row decides whether it still counts.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::signer::{Signer, decode_base64url, encode_base64url};
use super::{EpochMillis, from_iso, now_millis, to_iso};

pub const SIGNING_SECRET_NAME: &str = "server-signing-key";
pub const DEFAULT_SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub const WEBSOCKET_TICKET_TTL: Duration = Duration::from_secs(5 * 60);

/// What a client without a narrower grant may do.
pub const STANDARD_CLIENT_SCOPES: [&str; 12] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionMethod {
    BrowserSessionCookie,
    BearerAccessToken,
    DpopAccessToken,
}

impl SessionMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BrowserSessionCookie => "browser-session-cookie",
            Self::BearerAccessToken => "bearer-access-token",
            Self::DpopAccessToken => "dpop-access-token",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "browser-session-cookie" => Some(Self::BrowserSessionCookie),
            "bearer-access-token" => Some(Self::BearerAccessToken),
            "dpop-access-token" => Some(Self::DpopAccessToken),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SessionClaims {
    v: u8,
    kind: String,
    sid: String,
    sub: String,
    scopes: Vec<String>,
    method: SessionMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jkt: Option<String>,
    /// Set on a peer link's token: the session row holds its deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plk: Option<u8>,
    #[serde(deserialize_with = "lenient_millis")]
    iat: EpochMillis,
    #[serde(deserialize_with = "lenient_millis")]
    exp: EpochMillis,
}

#[derive(Serialize, Deserialize)]
struct WebSocketClaims {
    v: u8,
    kind: String,
    sid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jkt: Option<String>,
    #[serde(deserialize_with = "lenient_millis")]
    iat: EpochMillis,
    #[serde(deserialize_with = "lenient_millis")]
    exp: EpochMillis,
}

/// Claims written by JavaScript may carry a time as any JSON number.
fn lenient_millis<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<EpochMillis, D::Error> {
    let number = f64::deserialize(deserializer)?;
    if number.is_finite() {
        Ok(number as EpochMillis)
    } else {
        Err(serde::de::Error::custom("time is not a finite number"))
    }
}

/// Why a credential was turned away. None of these is a server fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    Malformed,
    BadSignature,
    BadPayload,
    UnknownSession,
    Expired,
    Revoked,
}

impl Rejection {
    /// The reason a client is told, when telling it helps it recover.
    pub fn credential_failure_reason(self) -> Option<&'static str> {
        match self {
            Self::Expired => Some("session_expired"),
            Self::Revoked => Some("session_revoked"),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum VerifyError {
    Rejected(Rejection),
    /// The store could not answer; the credential may be perfectly good.
    Internal(String),
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(rejection) => write!(f, "credential rejected: {rejection:?}"),
            Self::Internal(cause) => write!(f, "session store failure: {cause}"),
        }
    }
}

impl std::error::Error for VerifyError {}

impl From<rusqlite::Error> for VerifyError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedSession {
    pub session_id: String,
    pub subject: String,
    pub method: SessionMethod,
    pub scopes: Vec<String>,
    pub expires_at: EpochMillis,
    pub proof_key_thumbprint: Option<String>,
    /// Only set for a WebSocket ticket issued for one route.
    pub audience: Option<String>,
}

#[derive(Default)]
pub struct IssueInput {
    pub ttl: Option<Duration>,
    pub subject: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub method: Option<SessionMethod>,
    pub client_label: Option<String>,
    pub client_device_type: Option<String>,
    /// Binds the session to a client key; such a session needs a proof on every use.
    pub proof_key_thumbprint: Option<String>,
}

pub struct IssuedSession {
    pub session_id: String,
    pub token: String,
    pub expires_at: EpochMillis,
}

pub struct IssuedTicket {
    pub token: String,
    pub expires_at: EpochMillis,
}

struct SessionRow {
    subject: String,
    scopes: Vec<String>,
    method: SessionMethod,
    expires_at: EpochMillis,
    revoked: bool,
}

pub struct SessionStore {
    // One short primary-key query per call. When the persistence layer is
    // ported this moves onto its dedicated database thread.
    db: Mutex<Connection>,
    signer: Signer,
    /// How many sockets each session has open.
    sockets: Arc<Mutex<HashMap<String, usize>>>,
}

/// One open socket of a session. Dropping it says the socket closed.
pub struct Connected {
    session_id: String,
    sockets: Arc<Mutex<HashMap<String, usize>>>,
}

impl Drop for Connected {
    fn drop(&mut self) {
        let mut sockets = locked(&self.sockets);
        if let Some(open) = sockets.get_mut(&self.session_id) {
            *open -= 1;
            if *open == 0 {
                sockets.remove(&self.session_id);
            }
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SessionStore {
    pub fn open(database: &Path, signing_key: Vec<u8>) -> rusqlite::Result<Self> {
        let db = Connection::open(database)?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Self::with_connection(db, signing_key))
    }

    pub fn with_connection(db: Connection, signing_key: Vec<u8>) -> Self {
        Self {
            db: Mutex::new(db),
            signer: Signer::new(signing_key),
            sockets: Arc::default(),
        }
    }

    pub(super) fn database(&self) -> MutexGuard<'_, Connection> {
        locked(&self.db)
    }

    /// The sessions with a socket open now.
    pub(super) fn connected(&self) -> Vec<String> {
        locked(&self.sockets).keys().cloned().collect()
    }

    /// Counts a socket as open until the answer is dropped. The first one of a
    /// session also stamps when it was last here.
    pub fn connect(&self, session_id: &str, now: EpochMillis) -> Connected {
        let first = {
            let mut sockets = locked(&self.sockets);
            let open = sockets.entry(session_id.to_owned()).or_default();
            *open += 1;
            *open == 1
        };
        if first
            && let Err(error) =
                super::access::mark_connected(&self.database(), session_id, &to_iso(now))
        {
            eprintln!("could not record that a session connected: {error}");
        }
        Connected {
            session_id: session_id.to_owned(),
            sockets: self.sockets.clone(),
        }
    }

    fn load(&self, session_id: &str) -> Result<Option<SessionRow>, VerifyError> {
        let db = self.database();
        let row = db
            .query_row(
                "SELECT subject, scopes, method, expires_at, revoked_at
                 FROM auth_sessions WHERE session_id = ?1",
                params![session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((subject, scopes, method, expires_at, revoked_at)) = row else {
            return Ok(None);
        };
        let corrupt =
            |column: &str| VerifyError::Internal(format!("unreadable {column} in session row"));
        Ok(Some(SessionRow {
            subject,
            scopes: serde_json::from_str(&scopes).map_err(|_| corrupt("scopes"))?,
            method: SessionMethod::parse(&method).ok_or_else(|| corrupt("method"))?,
            expires_at: from_iso(&expires_at).ok_or_else(|| corrupt("expires_at"))?,
            revoked: revoked_at.is_some(),
        }))
    }

    fn sign<T: Serialize>(&self, claims: &T) -> String {
        let payload = encode_base64url(
            &serde_json::to_vec(claims).expect("claims are plain data and always serialize"),
        );
        let signature = self.signer.sign(&payload);
        format!("{payload}.{signature}")
    }

    /// Splits a token, checks its signature, and decodes its claims.
    fn open_token<T: for<'de> Deserialize<'de>>(&self, token: &str) -> Result<T, Rejection> {
        let mut parts = token.split('.');
        let (Some(payload), Some(signature), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(Rejection::Malformed);
        };
        if payload.is_empty() || signature.is_empty() {
            return Err(Rejection::Malformed);
        }
        if !self.signer.verify(payload, signature) {
            return Err(Rejection::BadSignature);
        }
        let bytes = decode_base64url(payload).ok_or(Rejection::BadPayload)?;
        serde_json::from_slice(&bytes).map_err(|_| Rejection::BadPayload)
    }

    pub fn issue(&self, input: IssueInput) -> Result<IssuedSession, VerifyError> {
        self.issue_at(input, now_millis())
    }

    pub fn issue_at(
        &self,
        input: IssueInput,
        now: EpochMillis,
    ) -> Result<IssuedSession, VerifyError> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let expires_at = now + input.ttl.unwrap_or(DEFAULT_SESSION_TTL).as_millis() as EpochMillis;
        let claims = SessionClaims {
            v: 1,
            kind: "session".into(),
            sid: session_id.clone(),
            sub: input.subject.unwrap_or_else(|| "browser".into()),
            scopes: input.scopes.unwrap_or_else(|| {
                STANDARD_CLIENT_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect()
            }),
            method: input.method.unwrap_or(SessionMethod::BrowserSessionCookie),
            jkt: input.proof_key_thumbprint.clone(),
            plk: None,
            iat: now,
            exp: expires_at,
        };
        let token = self.sign(&claims);
        let scopes = serde_json::to_string(&claims.scopes).expect("scopes always serialize");
        let db = self.database();
        db.execute(
            "INSERT INTO auth_sessions (
                session_id, subject, scopes, method, client_label, client_device_type,
                issued_at, expires_at, proof_key_thumbprint
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                session_id,
                claims.sub,
                scopes,
                claims.method.as_str(),
                input.client_label,
                input.client_device_type.as_deref().unwrap_or("unknown"),
                to_iso(now),
                to_iso(expires_at),
                input.proof_key_thumbprint,
            ],
        )?;
        Ok(IssuedSession {
            session_id,
            token,
            expires_at,
        })
    }

    pub fn verify(&self, token: &str) -> Result<VerifiedSession, VerifyError> {
        self.verify_at(token, now_millis())
    }

    pub fn verify_at(&self, token: &str, now: EpochMillis) -> Result<VerifiedSession, VerifyError> {
        let claims: SessionClaims = self.open_token(token).map_err(VerifyError::Rejected)?;
        if !(claims.v == 1 || claims.v == 2) || claims.kind != "session" {
            return Err(VerifyError::Rejected(Rejection::BadPayload));
        }
        let token_expires_at = claims.exp;
        let row_holds_deadline = claims.plk == Some(1);

        let Some(row) = self.load(&claims.sid)? else {
            return Err(VerifyError::Rejected(Rejection::UnknownSession));
        };
        if row.revoked {
            return Err(VerifyError::Rejected(Rejection::Revoked));
        }
        if (!row_holds_deadline && token_expires_at <= now) || row.expires_at <= now {
            return Err(VerifyError::Rejected(Rejection::Expired));
        }
        Ok(VerifiedSession {
            session_id: claims.sid,
            subject: claims.sub,
            method: claims.method,
            // The row, not the token, says what the session may do now.
            scopes: row.scopes,
            expires_at: if row_holds_deadline {
                row.expires_at
            } else {
                token_expires_at
            },
            proof_key_thumbprint: claims.jkt,
            audience: None,
        })
    }

    /// A short-lived credential for opening a socket, so long-lived tokens
    /// never travel in a URL.
    pub fn issue_ticket(
        &self,
        session: &VerifiedSession,
        audience: Option<&str>,
        now: EpochMillis,
    ) -> IssuedTicket {
        let expires_at = now + WEBSOCKET_TICKET_TTL.as_millis() as EpochMillis;
        let claims = WebSocketClaims {
            v: 1,
            kind: "websocket".into(),
            sid: session.session_id.clone(),
            aud: audience.map(str::to_owned),
            // Only the RPC socket's ticket is bound to the client's proof key.
            jkt: if audience == Some("rpc") {
                session.proof_key_thumbprint.clone()
            } else {
                None
            },
            iat: now,
            exp: expires_at,
        };
        IssuedTicket {
            token: self.sign(&claims),
            expires_at,
        }
    }

    pub fn verify_ticket(&self, token: &str) -> Result<VerifiedSession, VerifyError> {
        self.verify_ticket_at(token, now_millis())
    }

    pub fn verify_ticket_at(
        &self,
        token: &str,
        now: EpochMillis,
    ) -> Result<VerifiedSession, VerifyError> {
        let claims: WebSocketClaims = self.open_token(token).map_err(VerifyError::Rejected)?;
        if claims.v != 1 || claims.kind != "websocket" {
            return Err(VerifyError::Rejected(Rejection::BadPayload));
        }
        if matches!(claims.aud.as_deref(), Some(use_) if use_ != "rpc" && use_ != "media") {
            return Err(VerifyError::Rejected(Rejection::BadPayload));
        }
        if claims.exp <= now {
            return Err(VerifyError::Rejected(Rejection::Expired));
        }
        let Some(row) = self.load(&claims.sid)? else {
            return Err(VerifyError::Rejected(Rejection::UnknownSession));
        };
        if row.revoked {
            return Err(VerifyError::Rejected(Rejection::Revoked));
        }
        if row.expires_at <= now {
            return Err(VerifyError::Rejected(Rejection::Expired));
        }
        Ok(VerifiedSession {
            session_id: claims.sid,
            subject: row.subject,
            method: row.method,
            scopes: row.scopes,
            expires_at: row.expires_at,
            proof_key_thumbprint: claims.jkt,
            audience: claims.aud,
        })
    }

    pub fn revoke(&self, session_id: &str, now: EpochMillis) -> Result<bool, VerifyError> {
        let db = self.database();
        let changed = db.execute(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id = ?1 AND revoked_at IS NULL",
            params![session_id, to_iso(now)],
        )?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The table as the TypeScript server's migrations leave it.
    pub(crate) const AUTH_SESSIONS_SCHEMA: &str = "
        CREATE TABLE auth_sessions (
          session_id TEXT PRIMARY KEY,
          subject TEXT NOT NULL,
          scopes TEXT NOT NULL,
          method TEXT NOT NULL,
          client_label TEXT,
          client_ip_address TEXT,
          client_user_agent TEXT,
          client_device_type TEXT NOT NULL DEFAULT 'unknown',
          client_os TEXT,
          client_browser TEXT,
          issued_at TEXT NOT NULL,
          expires_at TEXT NOT NULL,
          last_connected_at TEXT,
          revoked_at TEXT,
          client_surface TEXT, client_app_version TEXT, proof_key_thumbprint TEXT);";

    pub(crate) fn store() -> SessionStore {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(AUTH_SESSIONS_SCHEMA).unwrap();
        SessionStore::with_connection(db, vec![7u8; 32])
    }

    const NOW: EpochMillis = 1_798_470_000_000;
    const HOUR: EpochMillis = 60 * 60 * 1000;

    fn rejection(result: Result<VerifiedSession, VerifyError>) -> Rejection {
        match result {
            Err(VerifyError::Rejected(rejection)) => rejection,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    fn issue(store: &SessionStore) -> IssuedSession {
        let input = IssueInput {
            ttl: Some(Duration::from_secs(3600)),
            subject: Some("cli-issued-session".into()),
            method: Some(SessionMethod::BearerAccessToken),
            ..IssueInput::default()
        };
        store.issue_at(input, NOW).unwrap()
    }

    #[test]
    fn an_issued_token_verifies_until_it_expires() {
        let store = store();
        let issued = issue(&store);

        let session = store.verify_at(&issued.token, NOW + 1).unwrap();
        assert_eq!(session.session_id, issued.session_id);
        assert_eq!(session.subject, "cli-issued-session");
        assert_eq!(session.method, SessionMethod::BearerAccessToken);
        assert_eq!(session.scopes, STANDARD_CLIENT_SCOPES);
        assert_eq!(session.expires_at, NOW + HOUR);

        assert!(store.verify_at(&issued.token, NOW + HOUR - 1).is_ok());
        assert_eq!(
            rejection(store.verify_at(&issued.token, NOW + HOUR)),
            Rejection::Expired
        );
    }

    #[test]
    fn tampering_and_forgery_are_rejected() {
        let store = store();
        let issued = issue(&store);
        let (payload, signature) = issued.token.split_once('.').unwrap();

        for malformed in ["", "no-dot", "a.b.c", ".sig", "payload."] {
            assert_eq!(
                rejection(store.verify_at(malformed, NOW)),
                Rejection::Malformed,
                "{malformed}"
            );
        }

        // Claims edited to widen the grant, signature left alone.
        let mut claims: serde_json::Value =
            serde_json::from_slice(&decode_base64url(payload).unwrap()).unwrap();
        claims["sub"] = "someone-else".into();
        let edited = encode_base64url(&serde_json::to_vec(&claims).unwrap());
        assert_eq!(
            rejection(store.verify_at(&format!("{edited}.{signature}"), NOW)),
            Rejection::BadSignature
        );

        // The same claims signed with another server's key.
        let other =
            SessionStore::with_connection(Connection::open_in_memory().unwrap(), vec![8u8; 32]);
        let forged = format!("{payload}.{}", other.signer.sign(payload));
        assert_eq!(
            rejection(store.verify_at(&forged, NOW)),
            Rejection::BadSignature
        );

        // Correctly signed, but not session claims.
        let nonsense = encode_base64url(b"{\"hello\":1}");
        let signed = format!("{nonsense}.{}", store.signer.sign(&nonsense));
        assert_eq!(
            rejection(store.verify_at(&signed, NOW)),
            Rejection::BadPayload
        );
    }

    #[test]
    fn the_session_row_has_the_last_word() {
        let store = store();
        let issued = issue(&store);

        assert!(store.revoke(&issued.session_id, NOW + 5).unwrap());
        assert_eq!(
            rejection(store.verify_at(&issued.token, NOW + 6)),
            Rejection::Revoked
        );
        assert!(
            !store.revoke(&issued.session_id, NOW + 7).unwrap(),
            "already revoked"
        );

        let gone = issue(&store);
        store
            .db
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM auth_sessions WHERE session_id = ?1",
                params![gone.session_id],
            )
            .unwrap();
        assert_eq!(
            rejection(store.verify_at(&gone.token, NOW)),
            Rejection::UnknownSession
        );

        // The row can end a session before its token would.
        let shortened = issue(&store);
        store
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE auth_sessions SET expires_at = ?2 WHERE session_id = ?1",
                params![shortened.session_id, to_iso(NOW + 10)],
            )
            .unwrap();
        assert!(store.verify_at(&shortened.token, NOW + 9).is_ok());
        assert_eq!(
            rejection(store.verify_at(&shortened.token, NOW + 10)),
            Rejection::Expired
        );

        // And narrow what it may do without reissuing the token.
        let narrowed = issue(&store);
        store.db.lock().unwrap().execute(
            "UPDATE auth_sessions SET scopes = '[\"orchestration:read\"]' WHERE session_id = ?1",
            params![narrowed.session_id],
        ).unwrap();
        assert_eq!(
            store.verify_at(&narrowed.token, NOW).unwrap().scopes,
            ["orchestration:read"]
        );
    }

    #[test]
    fn tickets_are_short_lived_and_are_not_session_tokens() {
        let store = store();
        let issued = issue(&store);
        let session = store.verify_at(&issued.token, NOW).unwrap();

        let ticket = store.issue_ticket(&session, Some("rpc"), NOW);
        assert_eq!(ticket.expires_at, NOW + 5 * 60 * 1000);
        let verified = store.verify_ticket_at(&ticket.token, NOW + 1).unwrap();
        assert_eq!(verified.session_id, session.session_id);
        assert_eq!(verified.audience.as_deref(), Some("rpc"));
        assert_eq!(verified.scopes, session.scopes);
        assert_eq!(
            rejection(store.verify_ticket_at(&ticket.token, NOW + 5 * 60 * 1000)),
            Rejection::Expired
        );

        // Neither credential passes for the other.
        assert_eq!(
            rejection(store.verify_at(&ticket.token, NOW)),
            Rejection::BadPayload
        );
        assert_eq!(
            rejection(store.verify_ticket_at(&issued.token, NOW)),
            Rejection::BadPayload
        );

        // A ticket dies with its session.
        store.revoke(&session.session_id, NOW + 2).unwrap();
        assert_eq!(
            rejection(store.verify_ticket_at(&ticket.token, NOW + 3)),
            Rejection::Revoked
        );
    }
}
