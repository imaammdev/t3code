//! Pairing links: one-time codes that let another device sign in.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::data::AUTH;
use super::sessions::{Change, SessionStore, VerifyError, ids};
use super::{EpochMillis, access, now_millis, to_iso};
use crate::contract_data::{is_js_space, js_trim};
use crate::shell::{Object, Query, run};

pub struct NewLink {
    pub scopes: Vec<String>,
    pub subject: String,
    pub label: Option<String>,
    /// Only this key may use the link.
    pub key: Option<String>,
    /// Starts the code with what an agent it lets in may do.
    pub approval: Option<String>,
    pub ttl: EpochMillis,
}

impl NewLink {
    pub fn plain(scopes: Vec<String>) -> Self {
        Self {
            scopes,
            subject: AUTH.subjects.link.clone(),
            label: None,
            key: None,
            approval: None,
            ttl: AUTH.lifetimes.link,
        }
    }
}

pub struct IssuedLink {
    pub id: String,
    pub credential: String,
    pub label: Option<String>,
    pub expires_at: EpochMillis,
}

/// What a spent link gives whoever spent it.
#[derive(Debug)]
pub struct Grant {
    pub scopes: Vec<String>,
    pub subject: String,
    pub label: Option<String>,
}

#[derive(Debug)]
pub enum Unspent {
    /// Unknown, used, revoked, expired, or for another key. A client is not told which.
    Invalid,
    /// It grants none of what was asked for, and can still be used.
    ScopeNotGranted,
    Failed(VerifyError),
}

impl<E: Into<VerifyError>> From<E> for Unspent {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

fn is_approval(subject: &str) -> bool {
    subject.starts_with(&AUTH.subjects.approval_prefix)
}

/// A code people can type: letters and digits that do not look alike.
fn random_code() -> Result<String, VerifyError> {
    let codes = &AUTH.codes;
    let letters = codes.alphabet.as_bytes();
    // Bytes past the last whole multiple would make some letters likelier.
    let fair = 256 / letters.len() * letters.len();
    let mut code = String::with_capacity(codes.length);
    let mut bytes = [0; 32];
    while code.len() < codes.length {
        getrandom::fill(&mut bytes).map_err(|error| VerifyError::Internal(error.to_string()))?;
        for byte in bytes.map(usize::from) {
            if byte < fair && code.len() < codes.length {
                code.push(char::from(letters[byte % letters.len()]));
            }
        }
    }
    Ok(code)
}

static PLAIN: LazyLock<Regex> = LazyLock::new(|| {
    let codes = &AUTH.codes;
    let pattern = format!("^(?i:[{}]{{{}}})$", codes.alphabet, codes.length);
    Regex::new(&pattern).expect("contract data")
});
static APPROVAL: LazyLock<Regex> = LazyLock::new(|| {
    let codes = &AUTH.codes;
    let prefixes: Vec<_> = codes.approval_prefixes.values().cloned().collect();
    let (prefixes, alphabet) = (prefixes.join("|"), &codes.alphabet);
    let pattern = format!("^(?i:(?:{prefixes})[{alphabet}]{{{}}})$", codes.length);
    Regex::new(&pattern).expect("contract data")
});

/// The code of an agent's approval as it was issued, if `text` is one.
fn approval_code(text: &str) -> Option<String> {
    let text = js_trim(text);
    // An ASCII-only test, as the pattern folds a few other letters into these.
    (text.is_ascii() && APPROVAL.is_match(text)).then(|| text.to_ascii_uppercase())
}

/// Codes may be typed in any case, in groups. Anything else has to match exactly.
fn issued_form(credential: &str) -> String {
    let compact: String = credential
        .chars()
        .filter(|c| !is_js_space(*c) && *c != '-')
        .collect();
    if compact.is_ascii() && PLAIN.is_match(&compact) {
        return compact.to_ascii_uppercase();
    }
    approval_code(credential).unwrap_or_else(|| credential.to_owned())
}

fn text(row: &Object, column: &str) -> Option<String> {
    row[column].as_str().map(str::to_owned)
}

fn scopes_of(row: &Object) -> Vec<String> {
    let scopes = row["scopes"].as_str().unwrap_or_default();
    serde_json::from_str(scopes).unwrap_or_default()
}

/// T3 Connect's links wait for a person's approval, which is not ported, so
/// none of them may be spent here.
fn is_for_connect(row: &Object) -> bool {
    row["requiresConnectApproval"] != 0 || row["subject"] == *AUTH.subjects.connect
}

impl SessionStore {
    pub(super) fn create_link(&self, link: NewLink) -> Result<IssuedLink, VerifyError> {
        let id = uuid::Uuid::new_v4().to_string();
        let prefix = link
            .approval
            .map_or("", |level| AUTH.codes.approval_prefixes[&level].as_str());
        let credential = format!("{prefix}{}", random_code()?);
        let created_at = now_millis();
        let expires_at = created_at + link.ttl;
        let binds = [
            ("id", &id.as_str().into()),
            ("credential", &credential.as_str().into()),
            ("scopes", &Value::from(link.scopes).to_string().into()),
            ("subject", &link.subject.as_str().into()),
            ("label", &link.label.as_deref().into()),
            ("key", &link.key.as_deref().into()),
            ("createdAt", &to_iso(created_at).into()),
            ("expiresAt", &to_iso(expires_at).into()),
        ];
        run(&self.database(), &AUTH.statements.create_link, &binds)?;
        if !is_approval(&link.subject)
            && let Some(row) = self.link(&credential)?
        {
            self.tell(Change::LinkUpserted(access::pairing_link(&row)));
        }
        Ok(IssuedLink {
            id,
            credential,
            label: link.label,
            expires_at,
        })
    }

    fn link(&self, credential: &str) -> Result<Option<Object>, VerifyError> {
        let query = &AUTH.statements.link_by_credential;
        let binds = [("credential", &credential.into())];
        Ok(run(&self.database(), query, &binds)?.pop())
    }

    /// Uses a link up, unless it would not give what is asked for. Of any
    /// number of clients that try at once, one gets it: the check and the
    /// mark are one statement.
    pub(super) fn spend_link(
        &self,
        credential: &str,
        key: Option<&str>,
        requested: Option<&[String]>,
        now: EpochMillis,
    ) -> Result<Grant, Unspent> {
        let credential = issued_form(credential);
        let link = self.link(&credential)?.ok_or(Unspent::Invalid)?;
        if is_for_connect(&link) {
            return Err(Unspent::Invalid);
        }
        let statements = &AUTH.statements;
        let query = match requested {
            Some(_) => &statements.spend_link_for,
            None => &statements.spend_link,
        };
        let binds = [
            ("now", &to_iso(now).into()),
            ("credential", &credential.as_str().into()),
            ("key", &key.into()),
            (
                "scopes",
                &Value::from(requested.unwrap_or_default())
                    .to_string()
                    .into(),
            ),
        ];
        let spent = run(&self.database(), query, &binds)?.pop();
        if let Some(row) = spent {
            let subject = text(&row, "subject").unwrap_or_default();
            if !is_approval(&subject) {
                self.tell(Change::LinkRemoved(text(&row, "id").unwrap_or_default()));
            }
            return Ok(Grant {
                scopes: scopes_of(&row),
                label: text(&row, "label").filter(|label| !label.is_empty()),
                subject,
            });
        }
        // Read again: another client may have just used it.
        let link = self.link(&credential)?.ok_or(Unspent::Invalid)?;
        let bound = text(&link, "proofKeyThumbprint");
        let usable = link["revokedAt"].is_null()
            && link["consumedAt"].is_null()
            && text(&link, "expiresAt").is_some_and(|expires_at| to_iso(now) < expires_at)
            && bound.is_none_or(|bound| key == Some(&bound));
        let granted = scopes_of(&link);
        let gives_none =
            requested.is_some_and(|scopes| !scopes.iter().any(|scope| granted.contains(scope)));
        Err(match usable && gives_none {
            true => Unspent::ScopeNotGranted,
            false => Unspent::Invalid,
        })
    }

    pub(super) fn revoke_link(&self, id: &str, now: EpochMillis) -> Result<bool, VerifyError> {
        let binds = [("id", &id.into()), ("now", &to_iso(now).into())];
        self.drop_links(&AUTH.statements.revoke_link, &binds)
    }

    fn drop_links(&self, query: &Query, binds: &[(&str, &Value)]) -> Result<bool, VerifyError> {
        let gone = ids(run(&self.database(), query, binds)?, "id");
        let any = !gone.is_empty();
        for id in gone {
            self.tell(Change::LinkRemoved(id));
        }
        Ok(any)
    }

    /// Stops trusting a device's key. Its unused links go too, or using one
    /// would bring the trust back.
    pub(super) fn drop_device(&self, key: &str, now: EpochMillis) -> Result<bool, VerifyError> {
        let binds = [("key", &key.into()), ("now", &to_iso(now).into())];
        self.drop_links(&AUTH.statements.revoke_links_of_key, &binds)?;
        self.drop_devices(&AUTH.statements.remove_device, &binds)
    }

    /// Takes back every unused link and every trusted device but one.
    pub(super) fn drop_other_devices(
        &self,
        keep: Option<&str>,
        now: EpochMillis,
    ) -> Result<(), VerifyError> {
        let binds = [("keep", &keep.into()), ("now", &to_iso(now).into())];
        self.drop_links(&AUTH.statements.revoke_other_links, &binds)?;
        self.drop_devices(&AUTH.statements.remove_other_devices, &binds)?;
        Ok(())
    }

    fn drop_devices(&self, query: &Query, binds: &[(&str, &Value)]) -> Result<bool, VerifyError> {
        let any = !run(&self.database(), query, binds)?.is_empty();
        if any {
            self.tell(Change::ConnectDevices);
        }
        Ok(any)
    }
}

#[cfg(test)]
mod tests {
    use super::super::sessions::tests::store;
    use super::*;

    fn scopes(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn codes_are_read_in_the_forms_people_type_them() {
        let cases: Value = serde_json::from_str(contract::AUTH_CASES_JSON).unwrap();
        for (typed, code) in cases["approvalCodes"].as_object().unwrap() {
            assert_eq!(approval_code(typed).as_deref(), code.as_str(), "{typed:?}");
        }
        assert_eq!(issued_form(" 2345-6789\tabcd "), "23456789ABCD");
        // A dotted or long letter that only looks like one of these is another code.
        for other in ["23456789ABC", "23456789ABC0", "23456789ABCſ", "token"] {
            assert_eq!(issued_form(other), other);
        }
        let code = random_code().unwrap();
        assert_eq!(issued_form(&code.to_lowercase()), code);
    }

    #[test]
    fn of_many_clients_with_one_link_one_gets_in() {
        let store = store();
        let link = store.create_link(NewLink::plain(scopes(&["orchestration:read"])));
        let code = link.unwrap().credential;
        let now = now_millis();
        let spent = std::thread::scope(|scope| {
            let clients: Vec<_> = (0..20)
                .map(|_| scope.spawn(|| store.spend_link(&code, None, None, now).is_ok()))
                .collect();
            let spent = clients.into_iter().map(|client| client.join().unwrap());
            spent.filter(|spent| *spent).count()
        });
        assert_eq!(spent, 1);
    }

    #[test]
    fn a_link_that_cannot_give_what_is_asked_is_not_used_up() {
        let store = store();
        let mut link = NewLink::plain(scopes(&["orchestration:read"]));
        link.key = Some("key".into());
        let link = store.create_link(link).unwrap();
        let now = now_millis();
        let spend = |key, wanted: &[&str], now| {
            store.spend_link(&link.credential, key, Some(&scopes(wanted)), now)
        };
        assert!(matches!(
            spend(Some("key"), &["terminal:read"], now),
            Err(Unspent::ScopeNotGranted)
        ));
        for (key, now) in [
            (None, now),
            (Some("other"), now),
            (Some("key"), link.expires_at),
        ] {
            assert!(matches!(
                spend(key, &["orchestration:read"], now),
                Err(Unspent::Invalid)
            ));
        }
        let grant = spend(Some("key"), &["orchestration:read", "terminal:read"], now);
        assert_eq!(grant.unwrap().scopes, ["orchestration:read"]);
        assert!(matches!(
            spend(Some("key"), &["terminal:read"], now),
            Err(Unspent::Invalid)
        ));
    }

    #[test]
    fn revoked_links_and_ones_that_wait_for_approval_do_not_work() {
        let store = store();
        let now = now_millis();
        let link = store
            .create_link(NewLink::plain(scopes(&["terminal:read"])))
            .unwrap();
        assert!(store.revoke_link(&link.id, now).unwrap());
        assert!(!store.revoke_link(&link.id, now).unwrap());
        assert!(store.spend_link(&link.credential, None, None, now).is_err());

        for (subject, approval) in [("cloud-connect", 0), ("one-time-token", 1)] {
            let mut link = NewLink::plain(scopes(&["terminal:read"]));
            link.subject = subject.into();
            let link = store.create_link(link).unwrap();
            let sql = "UPDATE auth_pairing_links SET requires_connect_approval = ?1 WHERE id = ?2";
            store
                .database()
                .execute(sql, rusqlite::params![approval, link.id])
                .unwrap();
            assert!(store.spend_link(&link.credential, None, None, now).is_err());
            let row = store.link(&link.credential).unwrap().unwrap();
            assert!(row["consumedAt"].is_null());
        }

        let mut agent = NewLink::plain(scopes(&["terminal:read"]));
        agent.subject = format!("{}auto", AUTH.subjects.approval_prefix);
        agent.approval = Some("auto".into());
        let agent = store.create_link(agent).unwrap();
        assert!(agent.credential.starts_with("AUTO-"));
        assert!(
            store
                .spend_link(&agent.credential, None, None, now)
                .is_err()
        );
    }
}
