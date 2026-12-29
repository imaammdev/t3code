//! Sessions: issuing and checking the tokens clients present.
//!
//! A token is `<base64url(JSON claims)>.<signature>`. The signature proves the
//! server issued it; the `auth_sessions` row decides whether it still counts.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use super::access;
use super::client::Client;
use super::data::AUTH;
use super::dev::DevAuth;
use super::signer::{Signer, decode_base64url, encode_base64url};
use super::{EpochMillis, from_iso, now_millis, to_iso};
use crate::shell::{Object, run};

pub const SIGNING_SECRET_NAME: &str = "server-signing-key";

/// Changes a subscriber may fall behind by before it is sent the whole list again.
const CHANGES_HELD: usize = 1024;

/// What a client without a narrower grant may do.
pub fn standard_scopes() -> Vec<String> {
    AUTH.scopes.standard.clone()
}

/// Something about who can sign in, or who has, that a person watching sees.
#[derive(Clone, Debug)]
pub enum Change {
    LinkUpserted(Value),
    LinkRemoved(String),
    ClientUpserted(Value),
    ClientRemoved(String),
    ConnectDevices,
}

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
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    jkt: Option<String>,
    /// The most an agent's session may ask of a provider. Only `/mcp` reads it.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    rtc: Option<String>,
    /// Set on a peer link's token: the session row holds its deadline.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    plk: Option<u8>,
    /// Set on a token that its key may exchange for a newer one.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    rnw: Option<u8>,
    #[serde(deserialize_with = "lenient_millis")]
    iat: EpochMillis,
    #[serde(deserialize_with = "lenient_millis")]
    exp: EpochMillis,
}

impl SessionClaims {
    /// Whether these are claims this server could have written.
    fn is_valid(&self) -> bool {
        let flag = |claim: Option<u8>| claim.is_none_or(|flag| flag == 1);
        (self.v == 1 || self.v == 2)
            && self.kind == "session"
            && self
                .scopes
                .iter()
                .all(|scope| AUTH.scopes.all.contains(scope))
            && self
                .rtc
                .as_ref()
                .is_none_or(|mode| AUTH.runtime_modes.contains(mode))
            && flag(self.plk)
            && flag(self.rnw)
    }
}

/// A claim may be left out, but not be null.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Serialize, Deserialize)]
struct WebSocketClaims {
    v: u8,
    kind: String,
    sid: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    aud: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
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
    /// The session is over.
    Expired,
    /// Only the ticket is; the session may be fine.
    TicketExpired,
    Revoked,
    /// The session does not renew, or not for this key.
    NotRenewable,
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
    /// How long the token lasts.
    pub ttl: Option<Duration>,
    /// Makes the session outlast its token by this much, for its key to renew.
    pub renewal_window: Option<Duration>,
    pub subject: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub method: Option<SessionMethod>,
    pub client: Client,
    /// Binds the session to a client key; such a session needs a proof on every use.
    pub proof_key_thumbprint: Option<String>,
    /// A session this one takes the place of.
    pub replaces: Option<String>,
}

#[derive(Debug)]
pub struct IssuedSession {
    pub session_id: String,
    pub token: String,
    pub method: SessionMethod,
    pub scopes: Vec<String>,
    pub expires_at: EpochMillis,
    pub proof_key_thumbprint: Option<String>,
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
    columns: Object,
}

impl SessionRow {
    fn read(columns: Object) -> Result<Self, VerifyError> {
        let corrupt =
            |column: &str| VerifyError::Internal(format!("unreadable {column} in session row"));
        let text = |column: &str| columns[column].as_str().ok_or_else(|| corrupt(column));
        Ok(Self {
            subject: text("subject")?.to_owned(),
            scopes: serde_json::from_str(text("scopes")?).map_err(|_| corrupt("scopes"))?,
            method: SessionMethod::parse(text("method")?).ok_or_else(|| corrupt("method"))?,
            expires_at: from_iso(text("expiresAt")?).ok_or_else(|| corrupt("expiresAt"))?,
            revoked: !columns["revokedAt"].is_null(),
            columns,
        })
    }

    fn usable_at(&self, now: EpochMillis) -> Result<(), Rejection> {
        if self.revoked {
            Err(Rejection::Revoked)
        } else if self.expires_at <= now {
            Err(Rejection::Expired)
        } else {
            Ok(())
        }
    }
}

pub struct SessionStore {
    // One short primary-key query per call. When the persistence layer is
    // ported this moves onto its dedicated database thread.
    db: Mutex<Connection>,
    signer: Signer,
    /// How many sockets each session has open.
    sockets: Mutex<HashMap<String, usize>>,
    /// The newest session of each key, which an older one's socket lives on in.
    latest_of_key: Mutex<HashMap<String, String>>,
    changes: broadcast::Sender<Change>,
    pub(super) dev: Option<DevAuth>,
}

/// One open socket of a session. Dropping it says the socket closed.
pub struct Connected {
    session_id: String,
    store: Arc<SessionStore>,
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.store.disconnect(&self.session_id);
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The ids a statement answers with.
pub(super) fn ids(rows: Vec<Object>, column: &str) -> Vec<String> {
    rows.into_iter()
        .filter_map(|row| row[column].as_str().map(str::to_owned))
        .collect()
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
            sockets: Mutex::default(),
            latest_of_key: Mutex::default(),
            changes: broadcast::Sender::new(CHANGES_HELD),
            dev: None,
        }
    }

    pub(super) fn database(&self) -> MutexGuard<'_, Connection> {
        locked(&self.db)
    }

    pub fn changes(&self) -> broadcast::Receiver<Change> {
        self.changes.subscribe()
    }

    pub(super) fn tell(&self, change: Change) {
        // An error only means that nobody is watching.
        let _ = self.changes.send(change);
    }

    /// The sessions with a socket open now.
    pub(super) fn connected(&self) -> Vec<String> {
        locked(&self.sockets).keys().cloned().collect()
    }

    /// Counts a socket as open until the answer is dropped. The first one of a
    /// session also stamps when it was last here.
    pub fn connect(self: &Arc<Self>, session_id: &str, now: EpochMillis) -> Connected {
        let first = {
            let mut sockets = locked(&self.sockets);
            let open = sockets.entry(session_id.to_owned()).or_default();
            *open += 1;
            *open == 1
        };
        let stamped = match first {
            true => access::mark_connected(&self.database(), session_id, &to_iso(now)),
            false => Ok(()),
        };
        match stamped
            .map_err(VerifyError::from)
            .and_then(|()| self.listed(session_id, now))
        {
            Ok(Some(client)) => self.tell(Change::ClientUpserted(client)),
            Ok(None) => {}
            Err(error) => eprintln!("could not record that a session connected: {error}"),
        }
        Connected {
            session_id: session_id.to_owned(),
            store: self.clone(),
        }
    }

    fn disconnect(&self, session_id: &str) {
        {
            let mut sockets = locked(&self.sockets);
            // A revoked session is no longer counted when its socket closes.
            if let Some(open) = sockets.get_mut(session_id) {
                *open -= 1;
                if *open == 0 {
                    sockets.remove(session_id);
                }
            }
        }
        match self.listed(session_id, now_millis()) {
            Ok(Some(client)) => self.tell(Change::ClientUpserted(client)),
            Ok(None) => self.tell(Change::ClientRemoved(session_id.to_owned())),
            Err(error) => eprintln!("could not tell that a session disconnected: {error}"),
        }
    }

    /// The session as a list of clients shows it, while such a list would.
    fn listed(&self, session_id: &str, now: EpochMillis) -> Result<Option<Value>, VerifyError> {
        let connected = self.connected();
        let Some(row) = self.load(session_id)? else {
            return Ok(None);
        };
        let here = connected.iter().any(|open| open == session_id);
        if row.revoked || (!here && row.expires_at <= now) {
            return Ok(None);
        }
        Ok(Some(access::client_session(&row.columns, &connected, "")))
    }

    fn load(&self, session_id: &str) -> Result<Option<SessionRow>, VerifyError> {
        let query = &AUTH.statements.session_by_id;
        let rows = run(
            &self.database(),
            query,
            &[("sessionId", &session_id.into())],
        )?;
        rows.into_iter().next().map(SessionRow::read).transpose()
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

    fn open_session_token(&self, token: &str) -> Result<SessionClaims, Rejection> {
        let claims: SessionClaims = self.open_token(token)?;
        match claims.is_valid() {
            true => Ok(claims),
            false => Err(Rejection::BadPayload),
        }
    }

    pub fn issue(&self, input: IssueInput) -> Result<IssuedSession, VerifyError> {
        self.issue_at(input, now_millis())
    }

    pub fn issue_at(
        &self,
        input: IssueInput,
        now: EpochMillis,
    ) -> Result<IssuedSession, VerifyError> {
        let millis = |duration: Duration| duration.as_millis() as EpochMillis;
        let session_id = uuid::Uuid::new_v4().to_string();
        let expires_at = now + input.ttl.map_or(AUTH.lifetimes.session, millis);
        let session_expires_at = input
            .renewal_window
            .map_or(expires_at, |window| now + millis(window));
        let claims = SessionClaims {
            v: 1,
            kind: "session".into(),
            sid: session_id.clone(),
            sub: input.subject.unwrap_or_else(|| "browser".into()),
            scopes: input.scopes.unwrap_or_else(standard_scopes),
            method: input.method.unwrap_or(SessionMethod::BrowserSessionCookie),
            jkt: input.proof_key_thumbprint,
            rtc: None,
            plk: None,
            rnw: input.renewal_window.map(|_| 1),
            iat: now,
            exp: expires_at,
        };
        let token = self.sign(&claims);
        let statements = &AUTH.statements;
        let replaced = {
            let db = self.database();
            let transaction = db.unchecked_transaction()?;
            let replaced = match &input.replaces {
                Some(replaced) => {
                    let binds = [
                        ("now", &to_iso(now).into()),
                        ("replaced", &replaced.as_str().into()),
                        ("method", &claims.method.as_str().into()),
                    ];
                    ids(run(&db, &statements.replace_active, &binds)?, "sessionId")
                }
                None => Vec::new(),
            };
            insert(
                &db,
                &statements.create_session,
                &NewRow {
                    session_id: &session_id,
                    subject: &claims.sub,
                    scopes: &claims.scopes,
                    method: claims.method,
                    client: &input.client,
                    issued_at: now,
                    expires_at: &to_iso(session_expires_at),
                    key: claims.jkt.as_deref(),
                },
            )?;
            transaction.commit()?;
            replaced
        };
        if let Some(key) = &claims.jkt {
            locked(&self.latest_of_key).insert(key.clone(), session_id.clone());
        }
        self.gone(&replaced);
        if let Some(client) = self.listed(&session_id, now)? {
            self.tell(Change::ClientUpserted(client));
        }
        Ok(IssuedSession {
            session_id,
            token,
            method: claims.method,
            scopes: claims.scopes,
            expires_at,
            proof_key_thumbprint: claims.jkt,
        })
    }

    /// Gives a client a newer token for the session it already has. The token
    /// it holds may be past its own time; the session must not be.
    pub fn renew<E: From<VerifyError>>(
        &self,
        token: &str,
        key: &str,
        now: EpochMillis,
        consume_proof: impl FnOnce() -> Result<(), E>,
    ) -> Result<IssuedSession, E> {
        let rejected = |rejection| VerifyError::Rejected(rejection);
        let mut claims = self.open_session_token(token).map_err(rejected)?;
        if claims.rnw != Some(1) || claims.jkt.as_deref() != Some(key) {
            return Err(rejected(Rejection::NotRenewable).into());
        }
        let row = self.load(&claims.sid)?;
        let row = row.ok_or(rejected(Rejection::UnknownSession))?;
        row.usable_at(now).map_err(rejected)?;
        consume_proof()?;
        let until = to_iso(now + AUTH.lifetimes.renewal_window);
        let binds = [
            ("expiresAt", &until.into()),
            ("sessionId", &claims.sid.as_str().into()),
            ("now", &to_iso(now).into()),
        ];
        let extended = run(&self.database(), &AUTH.statements.extend_session, &binds)
            .map_err(VerifyError::from)?;
        if extended.is_empty() {
            // It was revoked after it was read.
            return Err(rejected(Rejection::NotRenewable).into());
        }
        claims.iat = now;
        claims.exp = now + AUTH.lifetimes.renewable_token;
        if let Some(client) = self.listed(&claims.sid, now)? {
            self.tell(Change::ClientUpserted(client));
        }
        Ok(IssuedSession {
            token: self.sign(&claims),
            session_id: claims.sid,
            method: claims.method,
            scopes: row.scopes,
            expires_at: claims.exp,
            proof_key_thumbprint: claims.jkt,
        })
    }

    pub fn verify(&self, token: &str) -> Result<VerifiedSession, VerifyError> {
        self.verify_at(token, now_millis())
    }

    pub fn verify_at(&self, token: &str, now: EpochMillis) -> Result<VerifiedSession, VerifyError> {
        let rejected = |rejection| VerifyError::Rejected(rejection);
        if let Some(dev) = self.dev.as_ref().filter(|dev| dev.matches(token)) {
            let row = self.load(&dev.session_id)?;
            let row = row.ok_or(rejected(Rejection::UnknownSession))?;
            row.usable_at(now).map_err(rejected)?;
            return Ok(VerifiedSession {
                session_id: dev.session_id.clone(),
                subject: row.subject,
                method: row.method,
                scopes: row.scopes,
                expires_at: row.expires_at,
                proof_key_thumbprint: None,
                audience: None,
            });
        }
        let claims = self.open_session_token(token).map_err(rejected)?;
        let row_holds_deadline = claims.plk == Some(1);
        let row = self.load(&claims.sid)?;
        let row = row.ok_or(rejected(Rejection::UnknownSession))?;
        row.usable_at(now).map_err(rejected)?;
        if !row_holds_deadline && claims.exp <= now {
            return Err(rejected(Rejection::Expired));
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
                claims.exp
            },
            proof_key_thumbprint: claims.jkt,
            audience: None,
        })
    }

    /// Whether a session could still be used, whatever token it came with.
    pub(super) fn verify_active(&self, session_id: &str) -> Result<(), VerifyError> {
        let row = self.load(session_id)?;
        let row = row.ok_or(VerifyError::Rejected(Rejection::UnknownSession))?;
        row.usable_at(now_millis()).map_err(VerifyError::Rejected)
    }

    /// A short-lived credential for opening a socket, so long-lived tokens
    /// never travel in a URL.
    pub fn issue_ticket(
        &self,
        session_id: &str,
        proof_key_thumbprint: Option<&str>,
        audience: Option<&str>,
        now: EpochMillis,
    ) -> IssuedTicket {
        let expires_at = now + AUTH.lifetimes.ticket;
        let claims = WebSocketClaims {
            v: 1,
            kind: "websocket".into(),
            sid: session_id.to_owned(),
            aud: audience.map(str::to_owned),
            // Only the RPC socket's ticket is bound to the client's proof key.
            jkt: proof_key_thumbprint
                .filter(|_| audience == Some("rpc"))
                .map(str::to_owned),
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
        let rejected = |rejection| VerifyError::Rejected(rejection);
        let claims: WebSocketClaims = self.open_token(token).map_err(rejected)?;
        if claims.v != 1 || claims.kind != "websocket" {
            return Err(rejected(Rejection::BadPayload));
        }
        if matches!(claims.aud.as_deref(), Some(use_) if use_ != "rpc" && use_ != "media") {
            return Err(rejected(Rejection::BadPayload));
        }
        // A dev session's ticket dies with the token it was made for.
        let dev = self.dev.as_ref().map(|dev| dev.session_id.as_str());
        if claims.sid.starts_with(&AUTH.dev.session_prefix) && dev != Some(&claims.sid) {
            return Err(rejected(Rejection::UnknownSession));
        }
        if claims.exp <= now {
            return Err(rejected(Rejection::TicketExpired));
        }
        let row = self.load(&claims.sid)?;
        let row = row.ok_or(rejected(Rejection::UnknownSession))?;
        row.usable_at(now).map_err(rejected)?;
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

    /// Tells that sessions ended. Their sockets no longer count, and close.
    fn gone(&self, sessions: &[String]) {
        {
            let mut sockets = locked(&self.sockets);
            for session in sessions {
                sockets.remove(session);
            }
        }
        for session in sessions {
            self.tell(Change::ClientRemoved(session.clone()));
        }
    }

    fn revoke_with(
        &self,
        query: &crate::shell::Query,
        name: &str,
        value: &str,
        now: EpochMillis,
    ) -> Result<usize, VerifyError> {
        let binds = [("now", &to_iso(now).into()), (name, &value.into())];
        let revoked = ids(run(&self.database(), query, &binds)?, "sessionId");
        self.gone(&revoked);
        Ok(revoked.len())
    }

    pub fn revoke(&self, session_id: &str, now: EpochMillis) -> Result<bool, VerifyError> {
        let query = &AUTH.statements.revoke_session;
        let revoked = self.revoke_with(query, "sessionId", session_id, now)?;
        Ok(revoked > 0)
    }

    pub(super) fn revoke_all_but(
        &self,
        session_id: &str,
        now: EpochMillis,
    ) -> Result<usize, VerifyError> {
        let query = &AUTH.statements.revoke_other_sessions;
        self.revoke_with(query, "sessionId", session_id, now)
    }

    pub(super) fn revoke_of_key(&self, key: &str, now: EpochMillis) -> Result<usize, VerifyError> {
        self.revoke_with(&AUTH.statements.revoke_sessions_of_key, "key", key, now)
    }

    pub(super) fn key_of(&self, session_id: &str) -> Result<Option<String>, VerifyError> {
        let query = &AUTH.statements.key_of_session;
        let binds = [("sessionId", &session_id.into())];
        let keys = run(&self.database(), query, &binds)?;
        Ok(ids(keys, "proofKeyThumbprint").pop())
    }

    /// Makes sure the row that a dev token stands for is there. One that was
    /// revoked stays revoked.
    pub(super) fn keep_dev_session(&self, dev: &DevAuth) -> rusqlite::Result<()> {
        insert(
            &self.database(),
            &AUTH.statements.create_session_if_absent,
            &NewRow {
                session_id: &dev.session_id,
                subject: &AUTH.subjects.dev,
                scopes: &AUTH.scopes.administrative,
                method: SessionMethod::BrowserSessionCookie,
                client: &Client {
                    label: Some(AUTH.dev.label.clone()),
                    ..Client::default()
                },
                issued_at: now_millis(),
                expires_at: &AUTH.dev.expires_at,
                key: None,
            },
        )
    }

    /// Returns once a socket opened by `session` must close: its session was
    /// revoked, or ran out with no newer one of the same key to carry it on.
    pub async fn ended(&self, session_id: &str, key: Option<&str>) {
        // Watching starts before the first look, as a revoke can come between.
        let mut changes = self.changes();
        let Ok(Some(original)) = self.load(session_id) else {
            return;
        };
        // A media ticket names no key, so its socket follows the session's own.
        let key = match key {
            Some(key) => Some(key.to_owned()),
            None => match self.key_of(session_id) {
                Ok(key) => key,
                Err(_) => return,
            },
        };
        // Revoking any session the socket has lived on closes it.
        let mut chain = vec![session_id.to_owned()];
        loop {
            let mut expires_at = 0;
            for session in &chain {
                match self.load(session) {
                    Ok(Some(row)) if !row.revoked => expires_at = row.expires_at,
                    _ => return,
                }
            }
            let left = expires_at - now_millis();
            if left > 0 {
                let removed = async {
                    loop {
                        match changes.recv().await {
                            Ok(Change::ClientRemoved(session)) if chain.contains(&session) => {
                                return;
                            }
                            Ok(_) => {}
                            // Something was missed, so the rows have to say.
                            Err(broadcast::error::RecvError::Lagged(_)) => return,
                            Err(broadcast::error::RecvError::Closed) => return,
                        }
                    }
                };
                let expiry = tokio::time::sleep(Duration::from_millis(left as u64));
                tokio::select! { () = removed => {}, () = expiry => {} }
                continue;
            }
            let current = chain.last().expect("the chain starts with one");
            let newest = key
                .as_ref()
                .and_then(|key| locked(&self.latest_of_key).get(key).cloned());
            let Some(newest) = newest.filter(|newest| newest != current) else {
                return;
            };
            // The socket keeps what it was allowed, so the newer session must allow it too.
            let carries_on = matches!(
                self.load(&newest),
                Ok(Some(row)) if row.subject == original.subject
                    && original.scopes.iter().all(|scope| row.scopes.contains(scope))
            );
            if !carries_on || chain.contains(&newest) {
                return;
            }
            chain.push(newest);
        }
    }
}

struct NewRow<'a> {
    session_id: &'a str,
    subject: &'a str,
    scopes: &'a [String],
    method: SessionMethod,
    client: &'a Client,
    issued_at: EpochMillis,
    expires_at: &'a str,
    key: Option<&'a str>,
}

fn insert(db: &Connection, query: &crate::shell::Query, row: &NewRow) -> rusqlite::Result<()> {
    let scopes = Value::from(row.scopes).to_string();
    let binds = [
        ("sessionId", &row.session_id.into()),
        ("subject", &row.subject.into()),
        ("scopes", &scopes.into()),
        ("method", &row.method.as_str().into()),
        ("label", &row.client.label.as_deref().into()),
        ("ipAddress", &row.client.ip_address.as_deref().into()),
        ("userAgent", &row.client.user_agent.as_deref().into()),
        ("deviceType", &row.client.device_type.as_str().into()),
        ("os", &row.client.os.as_deref().into()),
        ("browser", &row.client.browser.as_deref().into()),
        ("createdAt", &to_iso(row.issued_at).into()),
        ("expiresAt", &row.expires_at.into()),
        ("key", &row.key.into()),
    ];
    run(db, query, &binds).map(|_| ())
}

#[cfg(test)]
pub(crate) mod tests {
    use rusqlite::params;

    use super::*;

    pub(crate) fn store() -> SessionStore {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(contract::STATE_TABLES_SQL).unwrap();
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
        assert_eq!(session.scopes, standard_scopes());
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

        let ticket = store.issue_ticket(&session.session_id, None, Some("rpc"), NOW);
        assert_eq!(ticket.expires_at, NOW + 5 * 60 * 1000);
        let verified = store.verify_ticket_at(&ticket.token, NOW + 1).unwrap();
        assert_eq!(verified.session_id, session.session_id);
        assert_eq!(verified.audience.as_deref(), Some("rpc"));
        assert_eq!(verified.scopes, session.scopes);
        assert_eq!(
            rejection(store.verify_ticket_at(&ticket.token, NOW + 5 * 60 * 1000)),
            Rejection::TicketExpired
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
