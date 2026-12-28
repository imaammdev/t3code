//! The HTTP application: every route ported so far.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router as HttpRouter;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_TYPE, VARY};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use wire_rpc::{Options, Router};

use crate::auth::http::Auth;
use crate::environment::Environment;
use crate::rpc::Caller;
use crate::settings::{CLIENT_CAPABILITIES_QUERY_PARAM, SettingsClient};
use crate::ws::{
    ACK_WINDOW_QUERY_PARAM, ORCHESTRATION_PROTOCOL_QUERY_PARAM, check_protocol_version,
    parse_ack_window, serve_socket,
};

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<Auth>,
    /// The RPC methods a signed-in socket may call.
    pub rpc: Arc<Router<Caller>>,
    pub environment: Arc<Environment>,
}

/// The public descriptor. Any origin may read it: a client uses it to learn
/// which environment an address leads to before it signs in.
async fn environment_descriptor(State(state): State<AppState>) -> Response {
    (
        [
            (ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (VARY, "Accept-Encoding, Origin"),
        ],
        axum::Json(state.environment.descriptor()),
    )
        .into_response()
}

/// The RPC socket. Checks run in the reference's order: protocol version,
/// then credentials, and only then whether the request is an upgrade at all.
async fn rpc_socket(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let version = query
        .get(ORCHESTRATION_PROTOCOL_QUERY_PARAM)
        .map(String::as_str);
    if let Err(response) = check_protocol_version(version) {
        return response;
    }
    let session = match state.auth.authenticate_upgrade(&headers, &query, "rpc") {
        Ok(session) => session,
        Err(failure) => return failure.into_response(),
    };
    let Ok(upgrade) = upgrade else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let options = Options {
        ack_window: parse_ack_window(query.get(ACK_WINDOW_QUERY_PARAM).map(String::as_str)),
        headers: headers
            .iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect(),
    };
    let caller = Caller {
        session,
        settings_client: SettingsClient::from_capabilities(
            query
                .get(CLIENT_CAPABILITIES_QUERY_PARAM)
                .map(String::as_str),
        ),
    };
    upgrade.on_upgrade(move |socket| serve_socket(socket, state.rpc, caller, options))
}

async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(CONTENT_TYPE, "text/plain")],
        "Not Found",
    )
        .into_response()
}

pub fn app(state: AppState) -> HttpRouter {
    HttpRouter::new()
        .merge(crate::auth::http::routes().with_state(state.auth.clone()))
        .route("/.well-known/t3/environment", get(environment_descriptor))
        .route("/ws", get(rpc_socket))
        .fallback(not_found)
        .with_state(state)
}
