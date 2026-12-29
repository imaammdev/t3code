//! The HTTP application: every route ported so far.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router as HttpRouter;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_TYPE, VARY};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use wire_rpc::{Options, Router};

use crate::assets::Assets;
use crate::auth::http::{Auth, trace_id};
use crate::auth::now_millis;
use crate::environment::Environment;
use crate::rpc::Caller;
use crate::settings::{CLIENT_CAPABILITIES_QUERY_PARAM, SettingsClient};
use crate::shell::{self, Cursor, ShellStore, Trims, WireOptions};
use crate::ws::{
    ACK_WINDOW_QUERY_PARAM, ORCHESTRATION_PROTOCOL_QUERY_PARAM, ORCHESTRATION_PROTOCOL_VERSION,
    check_protocol_version, parse_ack_window, serve_socket,
};

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<Auth>,
    /// The RPC methods a signed-in socket may call.
    pub rpc: Arc<Router<Caller>>,
    pub environment: Arc<Environment>,
    pub shell: Arc<ShellStore>,
    pub assets: Arc<Assets>,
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
    upgrade.on_upgrade(move |socket| async move {
        let session = &caller.session.session_id;
        let _connected = state.auth.sessions.connect(session, now_millis());
        serve_socket(socket, state.rpc, caller, options).await;
    })
}

/// Reading threads needs the same permission here as over the socket.
const SHELL_SCOPE: &str = "orchestration:read";
const ORCHESTRATION_PROTOCOL_HEADER: &str = "x-t3-orchestration-protocol";

/// The shell over HTTP, which a client loads before it opens the stream.
/// Checks run in the reference's order: credentials, then the protocol
/// version, then the permission.
async fn shell_snapshot(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let session = match state.auth.authenticate_request(&headers) {
        Ok(session) => session,
        Err(failure) => return failure.into_response(),
    };
    let version = headers
        .get(ORCHESTRATION_PROTOCOL_HEADER)
        .and_then(|value| value.to_str().ok());
    if version != Some(ORCHESTRATION_PROTOCOL_VERSION.to_string().as_str()) {
        return (StatusCode::BAD_REQUEST, [(VARY, "Origin")]).into_response();
    }
    if !session.scopes.iter().any(|scope| scope == SHELL_SCOPE) {
        let body = json!({
            "_tag": "EnvironmentScopeRequiredError",
            "code": "insufficient_scope",
            "requiredScope": SHELL_SCOPE,
            "requiredPermission": SHELL_SCOPE,
            "traceId": trace_id(),
        });
        return (StatusCode::FORBIDDEN, axum::Json(body)).into_response();
    }
    let flag = |key: &str| query.get(key).is_some_and(|value| value == "1");
    let cursor = query
        .get("resumeFrom")
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|sequence| *sequence >= 0)
        .map(|sequence| Cursor {
            sequence,
            event_log_id: query.get("eventLogId").cloned(),
        });
    let trims = Trims {
        idle_subagents: flag("omitIdleSubagents"),
        older_settled: flag("omitOlderSettled"),
    };
    let options = WireOptions {
        compact: flag("compactShell"),
        intern: flag("compactIds"),
    };
    let store = state.shell;
    let read = tokio::task::spawn_blocking(move || {
        shell::http_snapshot(&store, cursor.as_ref(), trims, options)
            .map_err(|error| error.to_string())
    });
    match read.await.unwrap_or_else(|panic| Err(panic.to_string())) {
        Ok(body) => (
            [
                (ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                (VARY, "Accept-Encoding, Origin"),
            ],
            axum::Json(body),
        )
            .into_response(),
        Err(reason) => {
            let trace_id = trace_id();
            eprintln!("shell snapshot failed traceId={trace_id}: {reason}");
            let body = json!({
                "_tag": "EnvironmentInternalError",
                "code": "internal_error",
                "reason": "orchestration_snapshot_failed",
                "traceId": trace_id,
            });
            (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(body)).into_response()
        }
    }
}

/// A signed file. The URL itself is the credential, so any page may load it.
async fn asset(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let served = tokio::task::spawn_blocking(move || {
        let rest = uri.path().strip_prefix("/api/assets/").unwrap_or_default();
        state.assets.serve(rest, &method, &headers)
    });
    served
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
        .route("/api/orchestration/shell", get(shell_snapshot))
        .route("/api/assets/{*rest}", get(asset))
        .route("/ws", get(rpc_socket))
        .fallback(not_found)
        .with_state(state)
}
