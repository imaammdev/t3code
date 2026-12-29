//! What clients say they are looking at. Work that only serves a watcher, such
//! as fetching a repository, waits until someone is there to see it.
//!
//! The machine's own state (locked, on battery) is not read: nothing here
//! pauses for it.

use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;

const DEFAULT_TTL: f64 = 45_000.0;
const MAX_TTL: f64 = 120_000.0;
const MAX_PER_CONNECTION: usize = 16;

struct Lease {
    /// Gone once the client hangs up.
    connection: Weak<()>,
    report: Value,
    updated: Instant,
    expires: Instant,
}

/// When a client counts as looking, from the settings.
pub struct Rules {
    /// Also while its window is in the background.
    pub hidden: bool,
    pub pause_on_low_power: bool,
}

#[derive(Default)]
pub struct Presence(Mutex<Vec<Lease>>);

impl Presence {
    /// `server.reportClientActivity`.
    pub fn report(&self, connection: &Arc<()>, report: Value) {
        let now = Instant::now();
        let ttl = report["ttlMs"].as_f64().unwrap_or(DEFAULT_TTL);
        let ttl = Duration::from_millis(ttl.clamp(1000.0, MAX_TTL) as u64);
        let own = Arc::downgrade(connection);
        let mut leases = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        leases.retain(|lease| {
            let is_same =
                lease.connection.ptr_eq(&own) && lease.report["clientId"] == report["clientId"];
            !is_same && lease.expires > now && lease.connection.strong_count() > 0
        });
        let mine = |lease: &&Lease| lease.connection.ptr_eq(&own);
        if leases.iter().filter(mine).count() >= MAX_PER_CONNECTION {
            // Kept in the order they came in, so the first is the oldest.
            let oldest = leases.iter().position(|lease| mine(&lease));
            oldest.map(|at| leases.remove(at));
        }
        leases.push(Lease {
            connection: own,
            report,
            updated: now,
            expires: now + ttl,
        });
        debug_assert!(leases.is_sorted_by_key(|lease| lease.updated));
    }

    /// Whether someone looks at the git status of a folder.
    pub fn watches_status(&self, cwd: &str, rules: &Rules) -> bool {
        let now = Instant::now();
        let leases = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        leases.iter().any(|lease| {
            let report = &lease.report;
            let mut scopes = report["scopes"].as_array().into_iter().flatten();
            lease.expires > now
                && lease.connection.strong_count() > 0
                && scopes.any(|scope| scope["type"] == "vcs-status" && scope["cwd"] == cwd)
                && !(rules.pause_on_low_power && report["lowPowerMode"] == "true")
                && (rules.hidden
                    || report["visible"] == true
                        && (report["focused"] == true || report["recentlyInteracted"] == true))
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_folder_is_watched_while_a_connected_client_looks_at_it() {
        let presence = Presence::default();
        let connection = Arc::new(());
        let rules = |hidden| Rules {
            hidden,
            pause_on_low_power: true,
        };
        let report = |visible: bool, low: &str| {
            presence.report(
                &connection,
                json!({
                    "clientId": "a", "visible": visible, "focused": true,
                    "recentlyInteracted": false, "lowPowerMode": low,
                    "scopes": [{ "type": "vcs-status", "cwd": "/a" }],
                }),
            );
        };
        assert!(!presence.watches_status("/a", &rules(true)));
        report(true, "false");
        assert!(presence.watches_status("/a", &rules(false)));
        assert!(!presence.watches_status("/b", &rules(true)));
        report(false, "false");
        assert!(!presence.watches_status("/a", &rules(false)));
        assert!(presence.watches_status("/a", &rules(true)));
        report(true, "true");
        assert!(!presence.watches_status("/a", &rules(false)));
        report(true, "false");
        drop(connection);
        assert!(!presence.watches_status("/a", &rules(false)));
    }
}
