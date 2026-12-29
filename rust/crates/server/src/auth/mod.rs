//! Sign-in: who a request or socket belongs to, and what it may do.
//!
//! The on-disk formats (the signing key file, the `auth_sessions` table, the
//! token and ticket encodings) are the TypeScript server's, so either server
//! can run against a state directory the other created.

pub mod access;
mod asked;
pub mod client;
mod data;
pub mod dev;
pub mod dpop;
pub mod http;
pub mod pairing;
pub mod secrets;
pub mod sessions;
pub mod signer;
pub mod signin;

pub use asked::Asked;
pub(crate) use data::Cors as CorsRules;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;

pub(crate) fn cors_rules() -> &'static CorsRules {
    &data::AUTH.cors
}

/// Milliseconds since the Unix epoch, the unit every token claim uses.
pub type EpochMillis = i64;

pub fn now_millis() -> EpochMillis {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as EpochMillis
}

/// Formats a timestamp the way JavaScript's `toISOString` does, which is how
/// timestamps are stored in the database and sent to clients.
pub fn now_iso() -> String {
    to_iso(now_millis())
}

pub fn to_iso(millis: EpochMillis) -> String {
    let format =
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000)
        .ok()
        .and_then(|at| at.format(format).ok())
        .unwrap_or_default()
}

pub fn from_iso(text: &str) -> Option<EpochMillis> {
    let at = OffsetDateTime::parse(text, &Rfc3339).ok()?;
    Some((at.unix_timestamp_nanos() / 1_000_000) as EpochMillis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_round_trip_in_the_stored_format() {
        let stored = "2026-12-28T16:56:36.722Z";
        let millis = from_iso(stored).unwrap();
        assert_eq!(millis, 1_798_476_996_722);
        assert_eq!(to_iso(millis), stored);
        assert_eq!(to_iso(0), "1970-01-01T00:00:00.000Z");
    }
}
