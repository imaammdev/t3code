//! The HTTP application: every route ported so far.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router as HttpRouter;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderName, IF_NONE_MATCH, VARY,
};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use wire_rpc::{Options, Router};

use crate::assets::Assets;
use crate::auth::http::{Auth, Session, internal, scope_required, trace_id};
use crate::auth::{Asked, now_millis};
use crate::cors::Cors;
use crate::environment::Environment;
use crate::live::Hub;
use crate::rpc::Caller;
use crate::settings::{CLIENT_CAPABILITIES_QUERY_PARAM, SettingsClient};
use crate::shell::{self, Cursor, ShellStore, Trims, WireOptions};
use crate::thread::{self, ThreadError};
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
    pub hub: Arc<Hub>,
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
    asked: Asked,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let version = query
        .get(ORCHESTRATION_PROTOCOL_QUERY_PARAM)
        .map(String::as_str);
    if let Err(response) = check_protocol_version(version) {
        return response;
    }
    let headers = asked.headers.clone();
    let (session, query) = {
        let verified = state.auth.off_thread(move |auth| {
            let session = auth.authenticate_upgrade(&asked, &query, "rpc");
            Ok((session.map_err(IntoResponse::into_response)?, query))
        });
        match verified.await {
            Ok(verified) => verified,
            Err(refused) => return refused,
        }
    };
    let Ok(upgrade) = upgrade else {
        // The original counts this as a socket that closed at once.
        let sessions = &state.auth.sessions;
        drop(sessions.connect(&session.session_id, now_millis()));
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
        connection: Arc::default(),
        session,
        settings_client: SettingsClient::from_capabilities(
            query
                .get(CLIENT_CAPABILITIES_QUERY_PARAM)
                .map(String::as_str),
        ),
    };
    upgrade.on_upgrade(move |socket| async move {
        let sessions = &state.auth.sessions;
        let Session {
            session_id,
            proof_key_thumbprint,
            ..
        } = caller.session.clone();
        let _connected = sessions.connect(&session_id, now_millis());
        let ended = sessions.ended(&session_id, proof_key_thumbprint.as_deref());
        serve_socket(socket, state.rpc, caller, options, ended).await;
    })
}

/// Reading threads needs the same permission here as over the socket.
const SHELL_SCOPE: &str = "orchestration:read";
const ORCHESTRATION_PROTOCOL_HEADER: &str = "x-t3-orchestration-protocol";

/// Refuses a request to read threads. Checks run in the reference's order:
/// credentials, then the protocol version, then the permission.
async fn refuse_reader(auth: &Arc<Auth>, asked: Asked) -> Option<Response> {
    let checked = auth.off_thread(move |auth| Ok((auth.signed_in(&asked)?, asked)));
    let (session, asked) = match checked.await {
        Ok(checked) => checked,
        Err(refused) => return Some(refused),
    };
    let version = asked.header(ORCHESTRATION_PROTOCOL_HEADER);
    if version != Some(ORCHESTRATION_PROTOCOL_VERSION.to_string().as_str()) {
        return Some((StatusCode::BAD_REQUEST, [(VARY, "Origin")]).into_response());
    }
    if session.scopes.iter().any(|scope| scope == SHELL_SCOPE) {
        return None;
    }
    Some(scope_required(SHELL_SCOPE))
}

const READER_HEADERS: [(HeaderName, &str); 2] = [
    (ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
    (VARY, "Accept-Encoding, Origin"),
];

/// The shell over HTTP, which a client loads before it opens the stream.
async fn shell_snapshot(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    asked: Asked,
) -> Response {
    if let Some(refused) = refuse_reader(&state.auth, asked).await {
        return refused;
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
    let (store, hub) = (state.shell, state.hub);
    let read = tokio::task::spawn_blocking(move || {
        shell::http_snapshot(&store, &hub, cursor.as_ref(), trims, options)
            .map_err(|error| error.to_string())
    });
    match read.await.unwrap_or_else(|panic| Err(panic.to_string())) {
        Ok(body) => (READER_HEADERS, axum::Json(body)).into_response(),
        Err(reason) => internal("orchestration_snapshot_failed", &reason),
    }
}

/// Reads of one thread, by what the address ends with.
async fn thread_view(
    state: AppState,
    asked: Asked,
    reason: &'static str,
    read: impl FnOnce(&ShellStore) -> Result<Response, ThreadError> + Send + 'static,
) -> Response {
    if let Some(refused) = refuse_reader(&state.auth, asked).await {
        return refused;
    }
    let store = state.shell;
    match tokio::task::spawn_blocking(move || read(&store)).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(ThreadError::NotFound)) => {
            let body = json!({
                "_tag": "EnvironmentResourceNotFoundError",
                "code": "not_found",
                "reason": "thread_not_found",
                "traceId": trace_id(),
            });
            (StatusCode::NOT_FOUND, axum::Json(body)).into_response()
        }
        Ok(Err(ThreadError::Read(error))) => internal(reason, &error.to_string()),
        Err(panicked) => internal(reason, &panicked.to_string()),
    }
}

type ThreadQuery = Query<HashMap<String, String>>;

async fn thread_snapshot(
    State(state): State<AppState>,
    Path(id): Path<String>,
    asked: Asked,
) -> Response {
    let reason = "orchestration_thread_snapshot_failed";
    thread_view(state, asked, reason, move |store| {
        let body = thread::http_whole(store, &id)?;
        Ok((READER_HEADERS, axum::Json(body)).into_response())
    })
    .await
}

async fn thread_bounded(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): ThreadQuery,
    asked: Asked,
) -> Response {
    let reason = "orchestration_thread_history_failed";
    let known = asked.headers.get(IF_NONE_MATCH).cloned();
    thread_view(state, asked, reason, move |store| {
        let snapshot = thread::http_bounded(store, &id, &query)?;
        let caching = [
            (ETAG, snapshot.etag.as_str()),
            (CACHE_CONTROL, "private, no-cache"),
        ];
        let known = known.as_ref().and_then(|known| known.to_str().ok());
        if known.is_some_and(|known| etag_matches(known, &snapshot.etag)) {
            return Ok((StatusCode::NOT_MODIFIED, READER_HEADERS, caching).into_response());
        }
        let json = [(CONTENT_TYPE, "application/json")];
        Ok((READER_HEADERS, caching, json, snapshot.body).into_response())
    })
    .await
}

/// Whether an `If-None-Match` header names the tag. Weak tags match strong ones.
fn etag_matches(header: &str, etag: &str) -> bool {
    let bare = |tag: &str| {
        let tag = tag.trim();
        let weak = tag.strip_prefix("W/").or_else(|| tag.strip_prefix("w/"));
        weak.unwrap_or(tag).to_owned()
    };
    header.trim() == "*" || header.split(',').any(|tag| bare(tag) == bare(etag))
}

async fn thread_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): ThreadQuery,
    asked: Asked,
) -> Response {
    let reason = "orchestration_thread_history_failed";
    thread_view(state, asked, reason, move |store| {
        if !thread::is_history_query(&query) {
            return Ok(StatusCode::BAD_REQUEST.into_response());
        }
        let Some(page) = thread::http_history(store, &id, &query) else {
            let body = json!({
                "_tag": "EnvironmentRequestInvalidError",
                "code": "invalid_request",
                "reason": "invalid_history_cursor",
                "traceId": trace_id(),
            });
            return Ok((StatusCode::BAD_REQUEST, axum::Json(body)).into_response());
        };
        Ok((READER_HEADERS, axum::Json(page?)).into_response())
    })
    .await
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

pub fn app(state: AppState, cors: Cors) -> HttpRouter {
    let routes = HttpRouter::new()
        .merge(crate::auth::http::routes().with_state(state.auth.clone()))
        .route("/.well-known/t3/environment", get(environment_descriptor))
        .route("/api/orchestration/shell", get(shell_snapshot))
        .route("/api/orchestration/threads/{id}", get(thread_snapshot))
        .route(
            "/api/orchestration/threads/{id}/bounded",
            get(thread_bounded),
        )
        .route(
            "/api/orchestration/threads/{id}/history",
            get(thread_history),
        )
        .route("/api/assets/{*rest}", get(asset))
        .route("/ws", get(rpc_socket))
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .with_state(state);
    // Around the router, not on its routes, or it would add an `Allow` header
    // to the answers made there.
    HttpRouter::new()
        .fallback_service(routes)
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(cors),
            crate::cors::apply,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_is_known_by_any_of_the_forms_a_client_sends() {
        for header in ["\"a\"", "W/\"a\"", "\"b\", w/\"a\"", " * "] {
            assert!(etag_matches(header, "\"a\""), "{header}");
        }
        for header in ["", "\"b\"", "a"] {
            assert!(!etag_matches(header, "\"a\""), "{header}");
        }
    }
}
