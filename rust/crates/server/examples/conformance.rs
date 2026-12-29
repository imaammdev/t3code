//! A server with fixture methods, for checking the RPC transport against the real Effect RPC
//! client (`rust/conformance/client.mjs`). Prints `listening <port>` once it accepts sockets.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router as HttpRouter;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::StreamExt;
use futures::stream;
use serde_json::{Value, json};
use server::ws::{
    ACK_WINDOW_QUERY_PARAM, ORCHESTRATION_PROTOCOL_QUERY_PARAM, check_protocol_version,
    parse_ack_window, serve_socket,
};
use wire_rpc::{Failure, Options, Router};

fn fixtures() -> Router<()> {
    Router::new()
        .unary("echo", |(), call| async move { Ok(call.payload) })
        .unary("voidOk", |(), _| async { Ok(Value::Null) })
        .unary("fail", |(), call| async move {
            Err(Failure::Fail(json!({
                "_tag": "FixtureError",
                "message": call.payload["message"],
            })))
        })
        .unary("die", |(), _| async {
            Err(Failure::Die(json!("fixture defect")))
        })
        .unary("panic", |(), _| async { panic!("fixture panic") })
        .unary("header", |(), call| async move {
            let name = call.payload["name"].as_str().unwrap_or_default().to_owned();
            let found = call
                .headers
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case(&name))
                .map(|(_, value)| value.clone());
            Ok(json!({ "value": found }))
        })
        .stream("count", |(), call| {
            let n = call.payload["n"].as_u64().unwrap_or(0);
            stream::iter((0..n).map(|i| Ok(json!(i))))
        })
        .windowed_stream("countWindowed", |(), call| {
            let n = call.payload["n"].as_u64().unwrap_or(0);
            stream::iter((0..n).map(|i| Ok(json!(i))))
        })
        .stream("ticks", |(), _| {
            stream::unfold(0u64, |i| async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Some((Ok(json!(i)), i + 1))
            })
        })
        .stream("failAfter", |(), call| {
            let n = call.payload["n"].as_u64().unwrap_or(0);
            stream::iter((0..n).map(|i| Ok(json!(i)))).chain(stream::once(async {
                Err(Failure::Fail(
                    json!({"_tag": "FixtureError", "message": "stream failed"}),
                ))
            }))
        })
}

async fn upgrade(
    State(router): State<Arc<Router<()>>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if let Err(response) = check_protocol_version(
        query
            .get(ORCHESTRATION_PROTOCOL_QUERY_PARAM)
            .map(String::as_str),
    ) {
        return response;
    }
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let options = Options {
        ack_window: parse_ack_window(query.get(ACK_WINDOW_QUERY_PARAM).map(String::as_str)),
        headers: headers
            .iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect(),
    };
    upgrade
        .on_upgrade(move |socket| serve_socket(socket, router, (), options, std::future::pending()))
}

#[tokio::main]
async fn main() {
    let app = HttpRouter::new()
        .route("/ws", get(upgrade))
        .with_state(Arc::new(fixtures()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("listening {}", listener.local_addr().unwrap().port());
    axum::serve(listener, app).await.unwrap();
}
