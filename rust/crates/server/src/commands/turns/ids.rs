//! The ids of what a turn consists of. Most are derived from what they belong
//! to, so that either server finds the same row again.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// What JavaScript's `encodeURIComponent` makes of a part.
fn encoded(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => out.push(char::from(byte)),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn joined(prefix: &str, parts: &[&str]) -> String {
    let mut id = prefix.to_owned();
    for part in parts {
        id.push(':');
        id.push_str(&encoded(part));
    }
    id
}

fn digest(key: &str) -> String {
    let mut digest = URL_SAFE_NO_PAD.encode(Sha256::digest(key));
    digest.truncate(22);
    digest
}

pub fn run(thread: &str, ordinal: i64) -> String {
    joined("run", &["thread", thread, "ordinal", &ordinal.to_string()])
}

pub fn attempt(run: &str, ordinal: i64) -> String {
    joined("run-attempt", &[&digest(run), &ordinal.to_string()])
}

pub fn root_node(run: &str) -> String {
    joined("node", &["run", &digest(run)])
}

/// The node a later attempt of a run works on.
pub fn root_node_again(run: &str, attempt: i64) -> String {
    joined("node", &["run", &digest(run), &attempt.to_string()])
}

pub fn scope(thread: &str) -> String {
    joined("checkpoint-scope", &["thread", thread, "name", "root"])
}

pub fn checkpoint(scope: &str, ordinal: i64) -> String {
    let ordinal = ordinal.to_string();
    joined("checkpoint", &["scope", scope, "name", &ordinal])
}

pub fn message_item(message: &str) -> String {
    joined("turn-item", &["message", message])
}

pub fn signal_item(run: &str, signal: &str) -> String {
    joined("turn-item", &["run", run, "signal", signal])
}

/// A provider's thread before the provider has named it.
pub fn pending_provider_thread(driver: &str, attempt: &str) -> String {
    let key = joined("pending", &[driver, attempt]);
    joined("provider-thread", &[&digest(&key)])
}

pub fn queued_provider_thread(driver: &str, run: &str) -> String {
    let native = format!("pending:{run}");
    joined(
        "provider-thread",
        &["provider", driver, "native-thread", &native],
    )
}

pub fn provider_session(instance: &str, thread: &str) -> String {
    let unique = Uuid::new_v4().to_string();
    joined(
        "provider-session",
        &["provider-instance", instance, "thread", thread, &unique],
    )
}

pub fn provider_turn(driver: &str, native: &str) -> String {
    joined(
        "provider-turn",
        &["provider", driver, "native-turn", native],
    )
}

/// A node, message or item for something the provider named itself.
pub fn of_item(prefix: &str, driver: &str, native: &str) -> String {
    joined(prefix, &["provider", driver, "native-item", native])
}

pub fn of_request(prefix: &str, request: &str) -> String {
    joined(prefix, &["runtime-request", request])
}

pub fn runtime_request(driver: &str, turn: &str, native: Option<&str>) -> String {
    let unique = Uuid::new_v4().to_string();
    let mut parts = vec!["provider", driver, "provider-turn", turn];
    if let Some(native) = native {
        parts.extend(["native-request", native]);
    }
    parts.push(&unique);
    joined("runtime-request", &parts)
}

pub fn plan(thread: &str, driver: &str, run: &str) -> String {
    let unique = Uuid::new_v4().to_string();
    joined(
        "plan",
        &["thread", thread, "provider", driver, "run", run, &unique],
    )
}

pub fn handoff(thread: &str, from: &str, to: &str) -> String {
    let unique = Uuid::new_v4().to_string();
    let to = [
        "from-provider-instance",
        from,
        "to-provider-instance",
        to,
        &unique,
    ];
    joined(
        "context-handoff",
        &[&["thread", thread][..], &to[..]].concat(),
    )
}

/// What moves a thread's history to a conversation that begins anew.
pub fn recovery(thread: &str) -> String {
    let unique = Uuid::new_v4().to_string();
    let kind = ["type", "provider_resume_fallback"];
    let threads = ["source-thread", thread, "target-thread", thread, &unique];
    joined("context-transfer", &[&kind[..], &threads[..]].concat())
}

/// An id of the provider's own, kept apart from those of other instances.
pub fn scoped(instance: &str, native: &str) -> String {
    format!("provider-instance:{}:{native}", encoded(instance))
}
