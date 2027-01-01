//! Types and data generated from the TypeScript contracts.
//!
//! `schema/` is written by `tools/export-contract.mjs`; the Rust types are
//! generated from it by `tools/gen-types`. Regenerate both when upstream's
//! contracts change, and let the compiler point at what moved.

#[rustfmt::skip]
#[allow(clippy::all, missing_docs)]
pub mod settings;

/// The settings a server with an empty settings file answers with.
pub const SETTINGS_DEFAULTS_JSON: &str = include_str!("../schema/settings.defaults.json");
/// Which settings fields hold secrets, by where they sit.
pub const SETTINGS_SECRETS_JSON: &str = include_str!("../schema/settings.secrets.json");
/// The JSON Schema the settings types were generated from.
pub const SETTINGS_SCHEMA_JSON: &str = include_str!("../schema/settings.schema.json");

/// How settings and keybindings decode and encode, as numbered nodes.
pub const SETTINGS_CODECS_JSON: &str = include_str!("../schema/settings-codecs.json");
/// The fallbacks, presets and key lists that saving settings follows.
pub const SETTINGS_RULES_JSON: &str = include_str!("../schema/settings-rules.json");
/// Patches, files and payloads with the original's own answers, for tests.
pub const SETTINGS_CASES_JSON: &str = include_str!("../schema/settings-cases.json");
/// The rules a new `keybindings.json` holds, and the ones added to older files.
pub const KEYBINDING_RULES_JSON: &str = include_str!("../schema/keybinding-rules.json");

/// The commands a keybinding may name, and the rules a server starts with.
pub const KEYBINDINGS_JSON: &str = include_str!("../schema/keybindings.json");
/// The provider drivers, what each reports while it is off, and the timings of a check.
pub const PROVIDERS_JSON: &str = include_str!("../schema/providers.json");
/// Provider instances with the original's own answers, for tests.
pub const PROVIDER_CASES_JSON: &str = include_str!("../schema/provider-cases.json");
/// Digests, shell field order and shortening rules, and T3 tool names, for the
/// streams a client opens first.
pub const STARTUP_JSON: &str = include_str!("../schema/startup.json");
/// Payload schemas, icon lookup rules, sign-in SQL and file kinds, for the other
/// calls a client makes while it starts.
pub const STARTUP_CALLS_JSON: &str = include_str!("../schema/startup-calls.json");
/// Inputs with the original's own answers to them, for tests.
pub const STARTUP_CASES_JSON: &str = include_str!("../schema/startup-cases.json");
/// The SQL the original reads thread and project shells with, and what each
/// `?` stands for.
pub const SHELL_QUERIES_JSON: &str = include_str!("../schema/shell-queries.json");
/// Paging limits, shortening limits and patterns for opening a thread.
pub const THREAD_JSON: &str = include_str!("../schema/thread.json");
/// How each stored thread record decodes, as numbered nodes.
pub const THREAD_CODECS_JSON: &str = include_str!("../schema/thread-codecs.json");
/// The SQL the original reads one thread with, and what each `?` stands for.
pub const THREAD_QUERIES_JSON: &str = include_str!("../schema/thread-queries.json");
/// Records, items and histories with the original's own answers, for tests.
pub const THREAD_CASES_JSON: &str = include_str!("../schema/thread-cases.json");
/// The SQL that records a visit to a thread, and how the text it was found with folds.
pub const COMMANDS_JSON: &str = include_str!("../schema/commands.json");
/// Opens of a thread with the original's own stats after each, for tests.
pub const COMMAND_CASES_JSON: &str = include_str!("../schema/command-cases.json");
/// The SQL that carries out what deleting a thread leaves to do, and the files
/// an attachment id names.
pub const CLEANUP_JSON: &str = include_str!("../schema/cleanup.json");
/// The SQL, payloads and limits of signing in, and how a client is described.
pub const AUTH_JSON: &str = include_str!("../schema/auth.json");
/// Clients and codes with what the original makes of them, for tests.
pub const AUTH_CASES_JSON: &str = include_str!("../schema/auth-cases.json");
/// The tables and indexes that SQL names, for tests to run it against.
pub const STATE_TABLES_SQL: &str = include_str!("../schema/state-tables.sql");
/// How much the streams that follow a client hold back, resend and replay.
pub const LIVE_JSON: &str = include_str!("../schema/live.json");
/// The upstream release whose wire contract this crate was exported from.
pub const UPSTREAM_JSON: &str = include_str!("../schema/upstream.json");

/// What a project made from nothing starts with.
pub const MANAGED_JSON: &str = include_str!("../schema/managed.json");

/// The patterns git's failures are told apart by, and what is said about each.
pub const GIT_JSON: &str = include_str!("../schema/git.json");
/// Remotes with the repository the original makes of each, for tests.
pub const GIT_CASES_JSON: &str = include_str!("../schema/git-cases.json");
/// Limits of looking through a project's folder.
/// What running a turn takes: the SQL that keeps each event, the places of a
/// thread's items, the outbox lanes and what an ACP session can do.
pub const TURNS_JSON: &str = include_str!("../schema/turns.json");
/// What preparing the folder of a new chat needs: names, stages and limits.
pub const LAUNCH_JSON: &str = include_str!("../schema/launch.json");
/// Texts as a search reads them, with what the original answers.
pub const TURN_CASES_JSON: &str = include_str!("../schema/turn-cases.json");
/// Claude's models and what each is asked for with, and what it is told.
pub const CLAUDE_JSON: &str = include_str!("../schema/claude.json");
pub const CLAUDE_CASES_JSON: &str = include_str!("../schema/claude-cases.json");
pub const WORKSPACE_JSON: &str = include_str!("../schema/workspace.json");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exported_defaults_fit_the_generated_types() {
        let defaults: serde_json::Value = serde_json::from_str(SETTINGS_DEFAULTS_JSON).unwrap();
        let typed: settings::ServerSettings = serde_json::from_value(defaults.clone()).unwrap();
        assert_eq!(
            typed.enable_provider_update_checks,
            defaults["enableProviderUpdateChecks"].as_bool()
        );
        // Through the types and back, nothing is lost but two things change:
        // a null becomes an absent key, and every number becomes a float. So
        // the types are for checking and reading a document, never for
        // producing the one sent to a client.
        assert!(same(&serde_json::to_value(&typed).unwrap(), &defaults));
    }

    fn same(a: &serde_json::Value, b: &serde_json::Value) -> bool {
        use serde_json::Value;
        match (a, b) {
            (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
            }
            (Value::Object(a), Value::Object(b)) => {
                let present = |object: &serde_json::Map<String, Value>| {
                    object.values().filter(|value| !value.is_null()).count()
                };
                present(a) == present(b)
                    && a.iter()
                        .all(|(key, a)| a.is_null() || b.get(key).is_some_and(|b| same(a, b)))
            }
            _ => a == b,
        }
    }
}
