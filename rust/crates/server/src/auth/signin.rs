//! Getting a session, passing one on, and taking it away.

use std::sync::MutexGuard;
use std::time::Duration;

use super::client::Client;
use super::data::AUTH;
use super::dpop::Proof;
use super::http::{Auth, AuthFailure};
use super::pairing::{Grant, IssuedLink, NewLink, Unspent};
use super::sessions::{IssueInput, IssuedSession, Rejection, SessionMethod, VerifyError};
use super::{EpochMillis, now_millis};

/// Why no session came of a request that was otherwise in order.
#[derive(Debug)]
pub enum SignInFailure {
    Auth(AuthFailure),
    ScopeNotGranted,
}

impl<E: Into<AuthFailure>> From<E> for SignInFailure {
    fn from(error: E) -> Self {
        Self::Auth(error.into())
    }
}

/// The cookies a browser that signed in gets.
pub struct BrowserSignIn {
    pub scopes: Vec<String>,
    pub method: SessionMethod,
    pub expires_at: EpochMillis,
    pub token: String,
    /// Set for the reusable dev token, which has a cookie of its own.
    pub dev_cookie: Option<String>,
}

fn millis(duration: EpochMillis) -> Duration {
    Duration::from_millis(duration.unsigned_abs())
}

impl Auth {
    /// Issuing and revoking take turns here, so that a revoke is never undone
    /// by a sign-in that began before it. The number counts how often every
    /// other session was revoked.
    fn turn(&self) -> MutexGuard<'_, u64> {
        self.revocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn issue_unless_revoked_since(
        &self,
        since: u64,
        input: IssueInput,
    ) -> Result<IssuedSession, AuthFailure> {
        let turn = self.turn();
        if *turn != since {
            return Err(VerifyError::Rejected(Rejection::Revoked).into());
        }
        Ok(self.sessions.issue(input)?)
    }

    pub fn create_link(
        &self,
        caller: Option<&str>,
        link: NewLink,
    ) -> Result<IssuedLink, AuthFailure> {
        let _turn = self.turn();
        if let Some(caller) = caller {
            self.sessions.verify_active(caller)?;
        }
        Ok(self.sessions.create_link(link)?)
    }

    pub fn revoke_link(&self, id: &str) -> Result<bool, AuthFailure> {
        let _turn = self.turn();
        Ok(self.sessions.revoke_link(id, now_millis())?)
    }

    /// The code a person at this machine signs in with, in the address the
    /// server prints when it starts.
    pub fn startup_credential(&self) -> Result<String, AuthFailure> {
        if let Some(dev) = &self.sessions.dev {
            match self.sessions.verify(&dev.credential) {
                Ok(_) => return Ok(dev.credential.clone()),
                Err(VerifyError::Rejected(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let link = NewLink {
            subject: AUTH.subjects.startup.clone(),
            ttl: match self.is_dev {
                true => AUTH.lifetimes.dev_startup_link,
                false => AUTH.lifetimes.link,
            },
            ..NewLink::plain(AUTH.scopes.administrative.clone())
        };
        Ok(self.sessions.create_link(link)?.credential)
    }

    /// Signs a browser in. The session it had, if any, ends.
    pub fn sign_in_browser(
        &self,
        credential: &str,
        client: Client,
        previous: Option<&str>,
    ) -> Result<BrowserSignIn, AuthFailure> {
        if let Some(dev) = self
            .sessions
            .dev
            .as_ref()
            .filter(|dev| dev.matches(credential))
        {
            let session = self.sessions.verify(credential)?;
            return Ok(BrowserSignIn {
                scopes: session.scopes,
                method: session.method,
                expires_at: now_millis() + AUTH.lifetimes.dev_cookie,
                token: credential.to_owned(),
                dev_cookie: Some(dev.cookie_name.clone()),
            });
        }
        let since = *self.turn();
        let previous = match previous.map(|token| self.sessions.verify(token)) {
            Some(Err(VerifyError::Internal(cause))) => return Err(AuthFailure::Internal(cause)),
            Some(Ok(session)) => Some(session),
            Some(Err(VerifyError::Rejected(_))) | None => None,
        };
        let grant = self
            .sessions
            .spend_link(credential, None, None, now_millis())
            .map_err(|unspent| match unspent {
                Unspent::Failed(error) => error.into(),
                Unspent::Invalid | Unspent::ScopeNotGranted => AuthFailure::INVALID,
            })?;
        let method = SessionMethod::BrowserSessionCookie;
        let issued = self.issue_unless_revoked_since(
            since,
            IssueInput {
                subject: Some(grant.subject),
                scopes: Some(grant.scopes),
                method: Some(method),
                client: Client {
                    label: grant.label.or(client.label),
                    ..client
                },
                replaces: previous
                    .filter(|session| session.method == method)
                    .map(|session| session.session_id),
                ..IssueInput::default()
            },
        )?;
        Ok(BrowserSignIn {
            scopes: issued.scopes,
            method,
            expires_at: issued.expires_at,
            token: issued.token,
            dev_cookie: None,
        })
    }

    /// Trades a one-time code for a token. With a proof the token is bound to
    /// the client's key, and a plain link's token renews.
    pub fn exchange(
        &self,
        credential: &str,
        requested: Option<&[String]>,
        client: Client,
        proof: Option<&Proof>,
    ) -> Result<IssuedSession, SignInFailure> {
        let Some(proof) = proof else {
            let since = *self.turn();
            let (grant, scopes) = self.granted(credential, requested, None)?;
            let input = IssueInput {
                method: Some(SessionMethod::BearerAccessToken),
                ..session_for(grant, scopes, client)
            };
            return Ok(self.issue_unless_revoked_since(since, input)?);
        };
        // Held from before the link is spent until the key's session exists.
        let _turn = self.turn();
        let (grant, scopes) = self.granted(credential, requested, Some(&proof.thumbprint))?;
        // Only a link a person made renews. Others keep their own lifetime.
        let renews = grant.subject == AUTH.subjects.link;
        if renews {
            self.consume(proof)?;
        }
        let lifetimes = &AUTH.lifetimes;
        let input = IssueInput {
            method: Some(SessionMethod::DpopAccessToken),
            ttl: Some(millis(match renews {
                true => lifetimes.renewable_token,
                false => lifetimes.bound_token,
            })),
            renewal_window: renews.then(|| millis(lifetimes.renewal_window)),
            proof_key_thumbprint: Some(proof.thumbprint.clone()),
            ..session_for(grant, scopes, client)
        };
        Ok(self.sessions.issue(input).map_err(AuthFailure::from)?)
    }

    fn granted(
        &self,
        credential: &str,
        requested: Option<&[String]>,
        key: Option<&str>,
    ) -> Result<(Grant, Vec<String>), SignInFailure> {
        let grant = if let Some(dev) = &self.sessions.dev
            && dev.matches(credential)
        {
            let session = self
                .sessions
                .verify(credential)
                .map_err(AuthFailure::from)?;
            Grant {
                scopes: session.scopes,
                subject: AUTH.subjects.dev_child.clone(),
                label: None,
            }
        } else {
            self.sessions
                .spend_link(credential, key, requested, now_millis())
                .map_err(|unspent| match unspent {
                    Unspent::ScopeNotGranted => SignInFailure::ScopeNotGranted,
                    Unspent::Invalid => AuthFailure::INVALID.into(),
                    Unspent::Failed(error) => AuthFailure::from(error).into(),
                })?
        };
        let scopes: Vec<String> = match requested {
            None => grant.scopes.clone(),
            Some(requested) => requested
                .iter()
                .filter(|scope| grant.scopes.contains(scope))
                .cloned()
                .collect(),
        };
        match scopes.is_empty() {
            true => Err(SignInFailure::ScopeNotGranted),
            false => Ok((grant, scopes)),
        }
    }

    /// Ends another session. `None` means it is the caller's own.
    pub fn revoke_client(&self, caller: &str, target: &str) -> Result<Option<bool>, AuthFailure> {
        if caller == target {
            return Ok(None);
        }
        let _turn = self.turn();
        let now = now_millis();
        let key = self.sessions.key_of(target)?;
        // Revoking the caller's own device would cut the caller off too.
        let own = self.sessions.key_of(caller)?;
        let Some(key) = key.filter(|key| own.as_ref() != Some(key)) else {
            return Ok(Some(self.sessions.revoke(target, now)?));
        };
        let known = self.sessions.drop_device(&key, now)?;
        let ended = self.sessions.revoke_of_key(&key, now)?;
        Ok(Some(known || ended > 0))
    }

    /// Ends every session but the caller's, and every other way in.
    pub fn revoke_others(&self, caller: &str) -> Result<usize, AuthFailure> {
        let own_key = self.sessions.key_of(caller)?;
        let mut turn = self.turn();
        let now = now_millis();
        let revoked = self
            .sessions
            .drop_other_devices(own_key.as_deref(), now)
            .and_then(|()| self.sessions.revoke_all_but(caller, now));
        // Counted last, once nothing that reads the count can use what was revoked.
        *turn += 1;
        Ok(revoked?)
    }
}

fn session_for(grant: Grant, scopes: Vec<String>, client: Client) -> IssueInput {
    IssueInput {
        subject: Some(grant.subject),
        scopes: Some(scopes),
        client: Client {
            label: grant.label.or(client.label),
            ..client
        },
        ..IssueInput::default()
    }
}
