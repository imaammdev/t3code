//! `subscribeAuthAccess`: who can sign in, and who has.

use std::sync::LazyLock;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use super::sessions::{Change, SessionStore};
use super::{EpochMillis, to_iso};
use crate::contract_data::{CALLS, strings};

static ACCESS: LazyLock<&'static Value> = LazyLock::new(|| &CALLS["access"]);

type Row = Map<String, Value>;

/// Runs one of the original's statements. A bound list of sessions stands in
/// for the single one it was exported with.
fn rows(db: &Connection, name: &str, now: &str, sessions: &str) -> rusqlite::Result<Vec<Row>> {
    let statement = &ACCESS["statements"][name];
    let sql = statement["sql"]
        .as_str()
        .expect("contract data")
        .replace("IN (?)", "IN (SELECT value FROM json_each(?))");
    let params = strings(&statement["params"]);
    let mut statement = db.prepare_cached(&sql)?;
    let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let mut found = statement.query(params_from_iter(params.iter().map(|param| match *param {
        "now" => now,
        _ => sessions,
    })))?;
    let mut rows = Vec::new();
    while let Some(row) = found.next()? {
        let mut object = Row::new();
        for (index, column) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Integer(number) => number.into(),
                ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
                _ => Value::Null,
            };
            object.insert(column.clone(), value);
        }
        rows.push(object);
    }
    Ok(rows)
}

fn json_column(row: &Row, column: &str) -> Value {
    row[column]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

/// What a grant allows, in the names the first clients knew and in full.
fn scopes(row: &Row) -> (Value, Value) {
    let permissions = json_column(row, "scopes");
    let legacy = ACCESS["legacyScopes"].as_array().expect("contract data");
    let known = permissions
        .as_array()
        .into_iter()
        .flatten()
        .filter(|scope| legacy.contains(scope))
        .cloned()
        .collect();
    (Value::Array(known), permissions)
}

/// Eight characters both sides can compare, read from the device's key.
fn verification_code(thumbprint: &str) -> String {
    let alphabet = |name: &str| ACCESS[name].as_str().expect("contract data");
    let (from, to) = (alphabet("thumbprintAlphabet"), alphabet("codeAlphabet"));
    let code: String = thumbprint
        .chars()
        .take(8)
        .map(|letter| from.find(letter).unwrap_or(0) % to.len())
        .map(|index| char::from(to.as_bytes()[index]))
        .collect();
    let (start, end) = code.split_at(code.len().min(4));
    format!("{start}-{end}")
}

pub(super) fn pairing_link(row: &Row) -> Value {
    let (scopes, permissions) = scopes(row);
    let mut link = Map::new();
    link.insert("id".into(), row["id"].clone());
    link.insert("scopes".into(), scopes);
    link.insert("permissions".into(), permissions);
    link.insert("subject".into(), row["subject"].clone());
    if !row["label"].is_null() {
        link.insert("label".into(), row["label"].clone());
    }
    link.insert("createdAt".into(), row["createdAt"].clone());
    link.insert("expiresAt".into(), row["expiresAt"].clone());
    if let (Some(1), Some(key)) = (
        row["requiresConnectApproval"].as_i64(),
        row["proofKeyThumbprint"].as_str(),
    ) {
        let mut request = json!({ "verificationCode": verification_code(key) });
        let client = json_column(row, "requestedClient");
        if !client.is_null() {
            request["client"] = client;
        }
        link.insert("connectDeviceRequest".into(), request);
    }
    Value::Object(link)
}

/// Links still waiting to be used. The server's own first link, approvals of
/// an agent's sign-in, and devices already let in are not among them.
fn is_listed(row: &Row) -> bool {
    let subject = row["subject"].as_str().unwrap_or_default();
    let approved = row["requiresConnectApproval"] == 1 && row["connectApproved"] == 1;
    !approved
        && ACCESS["hiddenSubject"] != subject
        && !subject.starts_with(
            ACCESS["hiddenSubjectPrefix"]
                .as_str()
                .expect("contract data"),
        )
}

pub(super) fn client_session(row: &Row, connected: &[String], current: &str) -> Value {
    let (scopes, permissions) = scopes(row);
    let id = row["sessionId"].as_str().unwrap_or_default();
    let mut client = Map::new();
    for (field, column) in [
        ("label", "clientLabel"),
        ("ipAddress", "clientIpAddress"),
        ("userAgent", "clientUserAgent"),
        ("deviceType", "clientDeviceType"),
        ("os", "clientOs"),
        ("browser", "clientBrowser"),
    ] {
        if !row[column].is_null() {
            client.insert(field.into(), row[column].clone());
        }
    }
    let mut session = json!({
        "sessionId": id,
        "subject": row["subject"],
        "scopes": scopes,
        "permissions": permissions,
        "method": row["method"],
        "client": client,
        "issuedAt": row["issuedAt"],
        "expiresAt": row["expiresAt"],
        "lastConnectedAt": row["lastConnectedAt"],
        "connected": connected.iter().any(|session| session == id),
        "current": id == current,
    });
    if !row["proofKeyThumbprint"].is_null() {
        session["proofKeyThumbprint"] = row["proofKeyThumbprint"].clone();
    }
    session
}

fn connect_device(row: &Row) -> Value {
    let key = &row["proofKeyThumbprint"];
    let mut device = Map::new();
    device.insert("proofKeyThumbprint".into(), key.clone());
    device.insert(
        "verificationCode".into(),
        verification_code(key.as_str().unwrap_or_default()).into(),
    );
    let client = json_column(row, "client");
    if !client.is_null() {
        device.insert("client".into(), client);
    }
    device.insert("approvedAt".into(), row["approvedAt"].clone());
    Value::Object(device)
}

/// The stream's opening item, as the given session sees it. A failure comes
/// with the words a client gets.
pub fn snapshot(
    store: &SessionStore,
    current: &str,
    now: EpochMillis,
    revision: u64,
) -> Result<Value, (&'static str, rusqlite::Error)> {
    let connected = store.connected();
    let ids = Value::from(connected.clone()).to_string();
    let now = to_iso(now);
    let db = store.database();
    let read = |name: &str, failure: &'static str| {
        rows(&db, name, &now, &ids).map_err(|error| (failure, error))
    };
    let links = read("pairingLinks", "Failed to list pairing links.")?;
    let sessions = read("sessions", "Failed to list sessions.")?;
    let devices = read("connectDevices", "Failed to update T3 Connect devices.")?;
    drop(db);

    let mut sessions: Vec<Value> = sessions
        .iter()
        .map(|row| client_session(row, &connected, current))
        .collect();
    // Those who can manage sign-ins first, then those here now, then the newest.
    sessions.sort_by_cached_key(|session| {
        let manages = session["permissions"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "access:write"));
        std::cmp::Reverse((
            manages,
            session["connected"] == true,
            session["issuedAt"].as_str().unwrap_or_default().to_owned(),
        ))
    });
    Ok(json!({
        "version": 1,
        "revision": revision,
        "type": "snapshot",
        "payload": {
            "pairingLinks": links
                .iter()
                .filter(|row| is_listed(row))
                .map(pairing_link)
                .collect::<Vec<_>>(),
            "clientSessions": sessions,
            "connectDevices": devices.iter().map(connect_device).collect::<Vec<_>>(),
        },
    }))
}

/// Records that a session opened its first socket.
pub(super) fn mark_connected(db: &Connection, session: &str, now: &str) -> rusqlite::Result<()> {
    rows(db, "connected", now, session).map(|_| ())
}

/// What a change looks like to the given session. `None` means it only shows
/// in a new snapshot.
pub fn event(change: &Change, current: &str, revision: u64) -> Option<Value> {
    let (kind, payload) = match change {
        Change::LinkUpserted(link) => ("pairingLinkUpserted", link.clone()),
        Change::LinkRemoved(id) => ("pairingLinkRemoved", json!({ "id": id })),
        Change::ClientUpserted(client) => {
            let mut client = client.clone();
            client["current"] = (client["sessionId"] == current).into();
            ("clientUpserted", client)
        }
        Change::ClientRemoved(session) => ("clientRemoved", json!({ "sessionId": session })),
        Change::ConnectDevices => return None,
    };
    Some(json!({ "version": 1, "revision": revision, "type": kind, "payload": payload }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::auth::sessions::IssueInput;

    const NOW: EpochMillis = 1_798_470_000_000;

    fn store() -> Arc<SessionStore> {
        Arc::new(crate::auth::sessions::tests::store())
    }

    fn issue(store: &SessionStore, scopes: &[&str], at: EpochMillis) -> String {
        let input = IssueInput {
            scopes: Some(scopes.iter().map(|scope| (*scope).to_owned()).collect()),
            ..IssueInput::default()
        };
        store.issue_at(input, at).unwrap().session_id
    }

    fn link(store: &SessionStore, id: &str, subject: &str, key: Option<&str>, approval: i64) {
        store
            .database()
            .execute(
                "INSERT INTO auth_pairing_links
                   (id, credential, method, scopes, subject, created_at, expires_at,
                    proof_key_thumbprint, requires_connect_approval)
                 VALUES (?1, ?1, 'one-time-token', '[\"settings:write\"]', ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![id, subject, to_iso(NOW), to_iso(NOW + 1000), key, approval],
            )
            .unwrap();
    }

    fn ids(list: &Value, field: &str) -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|entry| entry[field].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn verification_codes_match_the_original() {
        let cases: Value = serde_json::from_str(contract::STARTUP_CASES_JSON).unwrap();
        for (key, code) in cases["verificationCodes"].as_object().unwrap() {
            assert_eq!(code, verification_code(key).as_str(), "{key:?}");
        }
    }

    #[test]
    fn sessions_are_listed_with_managers_and_connected_ones_first() {
        let store = store();
        let manager = issue(&store, &["access:write"], NOW);
        let old = issue(&store, &["orchestration:read"], NOW + 1);
        let new = issue(&store, &["settings:write"], NOW + 2);
        let revoked = issue(&store, &["access:write"], NOW);
        store.revoke(&revoked, NOW).unwrap();
        let here = store.connect(&old, NOW + 5);

        let item = snapshot(&store, &new, NOW + 6, 1).unwrap();
        let sessions = &item["payload"]["clientSessions"];
        assert_eq!(ids(sessions, "sessionId"), [&*manager, &old, &new]);
        assert_eq!(sessions[1]["connected"], true);
        assert_eq!(sessions[1]["lastConnectedAt"], to_iso(NOW + 5));
        assert_eq!(sessions[2]["current"], true);
        assert_eq!(sessions[2]["lastConnectedAt"], Value::Null);
        // A new permission shows in full, and not among the original scopes.
        assert_eq!(sessions[2]["scopes"], json!([]));
        assert_eq!(sessions[2]["permissions"], json!(["settings:write"]));

        // Leaving one of two sockets keeps the session connected.
        let again = store.connect(&old, NOW + 7);
        drop(here);
        assert_eq!(store.connected(), [&*old]);
        drop(again);
        assert!(store.connected().is_empty());
        let item = snapshot(&store, &new, NOW + 8, 1).unwrap();
        assert_eq!(
            ids(&item["payload"]["clientSessions"], "sessionId"),
            [&*manager, &new, &old]
        );
        assert_eq!(
            item["payload"]["clientSessions"][2]["lastConnectedAt"],
            to_iso(NOW + 5)
        );
    }

    #[test]
    fn an_expired_session_is_listed_only_while_connected() {
        let store = store();
        let id = issue(&store, &["orchestration:read"], NOW);
        let later = NOW + 365 * 24 * 60 * 60 * 1000;
        let count = |store: &SessionStore| {
            let item = snapshot(store, "", later, 1).unwrap();
            item["payload"]["clientSessions"].as_array().unwrap().len()
        };
        assert_eq!(count(&store), 0);
        let _here = store.connect(&id, NOW);
        assert_eq!(count(&store), 1);
    }

    #[test]
    fn only_links_a_person_could_use_are_listed() {
        let store = store();
        link(&store, "plain", "one-time-token", None, 0);
        link(&store, "own", "administrative-bootstrap", None, 0);
        link(&store, "agent", "mcp-approval:x", None, 0);
        link(&store, "waiting", "one-time-token", Some("waiting-key"), 1);
        link(&store, "let-in", "one-time-token", Some("known-key"), 1);
        store
            .database()
            .execute(
                "INSERT INTO auth_connect_devices (proof_key_thumbprint, approved_at)
                 VALUES ('known-key', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
        let item = snapshot(&store, "", NOW, 1).unwrap();
        let links = &item["payload"]["pairingLinks"];
        assert_eq!(ids(links, "id"), ["waiting", "plain"]);
        assert_eq!(
            links[0]["connectDeviceRequest"],
            json!({ "verificationCode": verification_code("waiting-key") })
        );
        // What it takes to use a link is never part of the list.
        assert!(!item.to_string().contains("credential"));
        assert_eq!(
            ids(&item["payload"]["connectDevices"], "proofKeyThumbprint"),
            ["known-key"]
        );
        let empty = snapshot(&store, "", NOW + 1000, 1).unwrap();
        assert_eq!(empty["payload"]["pairingLinks"], json!([]));
    }
}
