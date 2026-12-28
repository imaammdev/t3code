//! Connects an upgraded axum WebSocket to the RPC protocol.

use std::sync::Arc;

use axum::Json;
use axum::extract::ws::{Message, WebSocket};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use wire_rpc::{Frame, Options, Router};

/// The query parameter a client uses to ask for several chunks per acknowledgement.
pub const ACK_WINDOW_QUERY_PARAM: &str = "ackWindow";

/// The orchestration protocol this server speaks. A client built for another
/// version is turned away before authentication, so it can tell the user to update.
pub const ORCHESTRATION_PROTOCOL_VERSION: u32 = 2;
pub const ORCHESTRATION_PROTOCOL_QUERY_PARAM: &str = "orchestrationProtocol";

/// Checks the `orchestrationProtocol` query value of a socket request. The
/// answer for a mismatch does not depend on whether the request is an upgrade.
pub fn check_protocol_version(value: Option<&str>) -> Result<(), Response> {
    if value == Some(ORCHESTRATION_PROTOCOL_VERSION.to_string().as_str()) {
        return Ok(());
    }
    let body = json!({
        "code": "orchestration_protocol_incompatible",
        "message": format!(
            "Update this client to one that supports orchestration protocol {ORCHESTRATION_PROTOCOL_VERSION}."
        ),
        "orchestrationProtocolVersion": ORCHESTRATION_PROTOCOL_VERSION,
    });
    Err((StatusCode::UPGRADE_REQUIRED, Json(body)).into_response())
}

/// The most stream chunks one acknowledgement may release.
pub const MAX_ACK_WINDOW: usize = 4;

/// `?ackWindow=<n>`: digits only, held between 1 and the maximum.
pub fn parse_ack_window(value: Option<&str>) -> usize {
    value
        .filter(|raw| !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|raw| raw.parse::<usize>().unwrap_or(MAX_ACK_WINDOW))
        .map_or(1, |window| window.clamp(1, MAX_ACK_WINDOW))
}

pub async fn serve_socket<C>(socket: WebSocket, router: Arc<Router<C>>, ctx: C, options: Options)
where
    C: Clone + Send + 'static,
{
    let (sink, stream) = socket.split();
    let reader = stream.filter_map(|message| async move {
        match message {
            Ok(Message::Text(text)) => Some(Frame::Text(text.to_string())),
            Ok(Message::Binary(bytes)) => Some(Frame::Binary(bytes.to_vec())),
            Ok(Message::Close(_)) | Err(_) => Some(Frame::Close),
            Ok(Message::Ping(_) | Message::Pong(_)) => None,
        }
    });
    let writer =
        sink.with(|text: String| async move { Ok::<_, axum::Error>(Message::Text(text.into())) });
    wire_rpc::serve(Box::pin(reader), Box::pin(writer), router, ctx, options).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn another_protocol_version_is_turned_away_with_the_reference_answer() {
        for value in [None, Some("1"), Some("3"), Some("2 "), Some("")] {
            let response = check_protocol_version(value).expect_err("must be rejected");
            assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
            assert_eq!(response.headers()["content-type"], "application/json");
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            // Byte-for-byte what the TypeScript server sends.
            assert_eq!(
                bytes,
                r#"{"code":"orchestration_protocol_incompatible","message":"Update this client to one that supports orchestration protocol 2.","orchestrationProtocolVersion":2}"#
            );
        }
        assert!(check_protocol_version(Some("2")).is_ok());
    }

    #[test]
    fn the_ack_window_is_digits_only_and_capped() {
        for (raw, window) in [
            (None, 1),
            (Some("0"), 1),
            (Some("3"), 3),
            (Some("4"), 4),
            (Some("99"), 4),
            (Some("+3"), 1),
            (Some("2x"), 1),
            (Some(""), 1),
            (Some("99999999999999999999999"), 4),
        ] {
            assert_eq!(parse_ack_window(raw), window, "{raw:?}");
        }
    }
}
