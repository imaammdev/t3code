//! The messages exchanged over the socket, as the Effect RPC JSON serialization encodes them
//! (`effect/rpc/RpcMessage`: `FromClientEncoded` and `FromServerEncoded`).

use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

/// A request id as the client chose it. Clients send numbers or strings, and every reply must
/// echo the id unchanged, so both forms are kept as they arrived.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(Number),
    String(String),
}

impl RequestId {
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Number(n) => Some(Self::Number(n.clone())),
            Value::String(s) => Some(Self::String(s.clone())),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "_tag")]
pub enum FromClient {
    Request(Box<Request>),
    Ack {
        #[serde(rename = "requestId")]
        request_id: RequestId,
    },
    Interrupt {
        #[serde(rename = "requestId")]
        request_id: RequestId,
    },
    Ping,
    Eof,
}

/// A request envelope. `id` and `headers` stay untyped here because a bad one is answered per
/// request, not by failing the whole frame.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    #[serde(default)]
    pub id: Value,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub headers: Value,
    /// Runs like any request, but nothing is ever sent back for it.
    #[serde(default)]
    pub is_notification: bool,
    /// Answered with a successful exit as soon as it is accepted; its result is dropped.
    #[serde(default)]
    pub discard: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "_tag")]
pub enum FromServer {
    Chunk {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        values: Vec<Value>,
    },
    Exit {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        exit: Exit,
    },
    /// A failure that belongs to no request, such as a frame that could not be parsed.
    Defect {
        defect: Value,
    },
    Pong,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "_tag")]
pub enum Exit {
    Success {
        /// `null` for a void result and for the end of a stream; the client requires the key.
        value: Value,
    },
    Failure {
        cause: Vec<Cause>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "_tag")]
pub enum Cause {
    /// An error the RPC declares in its schema.
    Fail { error: Value },
    /// An unexpected failure.
    Die { defect: Value },
    Interrupt {
        #[serde(rename = "fiberId")]
        fiber_id: Option<i64>,
    },
}

impl Exit {
    pub fn void() -> Self {
        Self::Success { value: Value::Null }
    }

    pub fn die(defect: impl Into<Value>) -> Self {
        Self::Failure {
            cause: vec![Cause::Die {
                defect: defect.into(),
            }],
        }
    }

    pub fn interrupt() -> Self {
        Self::Failure {
            cause: vec![Cause::Interrupt { fiber_id: None }],
        }
    }
}

/// Decodes one socket frame. The JSON serialization lets a frame hold a single message or an
/// array of them.
pub fn decode(text: &str) -> Result<Vec<FromClient>, serde_json::Error> {
    match serde_json::from_str::<Value>(text)? {
        Value::Array(items) => items.into_iter().map(serde_json::from_value).collect(),
        single => Ok(vec![serde_json::from_value(single)?]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_a_single_message_and_a_batch() {
        let one = decode(r#"{"_tag":"Ping"}"#).unwrap();
        assert!(matches!(one.as_slice(), [FromClient::Ping]));

        let batch = decode(
            r#"[{"_tag":"Request","id":"7","tag":"echo","payload":{"a":1},"headers":[["x","y"]],"traceId":"t"},
                {"_tag":"Ack","requestId":3},
                {"_tag":"Interrupt","requestId":"7","interruptors":[]}]"#,
        )
        .unwrap();
        let [
            FromClient::Request(request),
            FromClient::Ack { request_id: ack },
            FromClient::Interrupt {
                request_id: interrupt,
            },
        ] = batch.as_slice()
        else {
            panic!("unexpected batch: {batch:?}");
        };
        assert_eq!(request.tag, "echo");
        assert_eq!(request.payload, json!({"a": 1}));
        assert!(!request.is_notification && !request.discard);
        assert_eq!(*ack, RequestId::Number(3.into()));
        assert_eq!(*interrupt, RequestId::String("7".into()));
    }

    // Expected shapes are what effect 4.2.2 itself encodes for each exit.
    #[test]
    fn encodes_replies_the_way_effect_does() {
        let id = RequestId::Number(4.into());
        let encode = |message: FromServer| serde_json::to_value(message).unwrap();

        assert_eq!(encode(FromServer::Pong), json!({"_tag": "Pong"}));
        assert_eq!(
            encode(FromServer::Chunk {
                request_id: id.clone(),
                values: vec![json!(1), json!(2)]
            }),
            json!({"_tag": "Chunk", "requestId": 4, "values": [1, 2]})
        );
        assert_eq!(
            encode(FromServer::Exit {
                request_id: id.clone(),
                exit: Exit::void()
            }),
            json!({"_tag": "Exit", "requestId": 4, "exit": {"_tag": "Success", "value": null}})
        );
        assert_eq!(
            encode(FromServer::Exit {
                request_id: id,
                exit: Exit::interrupt()
            }),
            json!({"_tag": "Exit", "requestId": 4,
                   "exit": {"_tag": "Failure", "cause": [{"_tag": "Interrupt", "fiberId": null}]}})
        );
    }
}
