//! What signing in shares with the original server, exported from its source.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use crate::shell::Query;

pub(crate) static AUTH: LazyLock<Data> =
    LazyLock::new(|| serde_json::from_str(contract::AUTH_JSON).expect("contract data"));

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Data {
    pub statements: Statements,
    pub scopes: Scopes,
    pub codes: Codes,
    pub subjects: Subjects,
    pub lifetimes: Lifetimes,
    pub runtime_modes: Vec<String>,
    pub dev: Dev,
    pub replay_markers: ReplayMarkers,
    pub token_types: TokenTypes,
    pub cors: Cors,
    pub clients: Clients,
    /// The body each route takes, by the route.
    pub payloads: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Statements {
    pub create_link: Query,
    /// Spends a link for all it grants.
    pub spend_link: Query,
    /// Spends a link that grants at least one of the scopes asked for.
    pub spend_link_for: Query,
    pub link_by_credential: Query,
    pub revoke_link: Query,
    pub revoke_links_of_key: Query,
    pub revoke_other_links: Query,
    pub create_session: Query,
    pub create_session_if_absent: Query,
    pub replace_active: Query,
    pub session_by_id: Query,
    pub revoke_session: Query,
    pub extend_session: Query,
    pub revoke_other_sessions: Query,
    pub key_of_session: Query,
    pub revoke_sessions_of_key: Query,
    pub remove_device: Query,
    pub remove_other_devices: Query,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Scopes {
    /// Every scope a stored session or token may name.
    pub all: Vec<String>,
    /// The ones a client may ask for.
    pub grantable: Vec<String>,
    pub standard: Vec<String>,
    pub administrative: Vec<String>,
    /// What an agent may do at each level of access.
    pub of_access: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Codes {
    pub alphabet: String,
    pub length: usize,
    /// How the code that lets an agent in starts, by the access it gives.
    pub approval_prefixes: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Subjects {
    pub link: String,
    pub startup: String,
    pub connect: String,
    pub mcp_client: String,
    pub approval_prefix: String,
    pub peer_link_prefix: String,
    pub dev: String,
    pub dev_child: String,
}

/// All in milliseconds.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Lifetimes {
    pub session: i64,
    pub ticket: i64,
    pub link: i64,
    pub dev_startup_link: i64,
    pub renewable_token: i64,
    pub renewal_window: i64,
    pub bound_token: i64,
    pub dev_cookie: i64,
    pub replay_marker: i64,
    pub proof_clock_skew: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Dev {
    pub label: String,
    pub session_prefix: String,
    pub expires_at: String,
    pub cookie_prefix: String,
    pub shortest_token: usize,
}

#[derive(Deserialize)]
pub(crate) struct ReplayMarkers {
    pub proof: String,
    /// Every kind of marker a state directory may hold.
    pub all: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct TokenTypes {
    pub access: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Cors {
    pub methods: Vec<String>,
    pub headers: Vec<String>,
    pub exposed: Vec<String>,
    pub desktop_origins: Vec<String>,
    pub max_age: u32,
}

/// Patterns to try on a lower-case user agent, each with what it means.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Clients {
    pub device_types: Vec<(String, String)>,
    pub browsers: Vec<(String, String)>,
    pub systems: Vec<(String, String)>,
}
