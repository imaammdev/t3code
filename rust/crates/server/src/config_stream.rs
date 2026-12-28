//! `subscribeServerConfig`: the configuration a client loads on startup, sent
//! as the short form the client says it can expand.
//!
//! No file is watched yet, so nothing follows the opening items; a client
//! sees an edited settings or keybindings file when it next subscribes.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use futures::stream::{self, Stream, StreamExt};
use serde_json::{Map, Value, json};
use wire_rpc::StreamItem;

use crate::environment::Environment;
use crate::keybindings::overrides_only;
use crate::settings::{SettingsClient, sparse};

struct Digests {
    keybindings: String,
    settings: String,
}

/// Names of the defaults this server was built with. A client that has the
/// same ones can fill in what a short form leaves out.
static DIGESTS: LazyLock<Digests> = LazyLock::new(|| {
    let data: Value = serde_json::from_str(contract::STARTUP_JSON).expect("contract data");
    let text = |key: &str| data[key].as_str().expect("a digest").to_owned();
    Digests {
        keybindings: text("keybindingsDefaultsDigest"),
        settings: text("settingsDefaultsDigest"),
    }
});

pub fn subscribe(
    environment: Arc<Environment>,
    client: SettingsClient,
    payload: Value,
) -> impl Stream<Item = StreamItem> + Send + 'static {
    let config = environment.config(client);
    let items = opening_items(config, &payload, environment.state_dir());
    stream::iter(items.into_iter().map(Ok)).chain(stream::pending())
}

fn opening_items(config: Value, payload: &Value, state_dir: &Path) -> Vec<Value> {
    let asked = |key: &str| payload[key] == true;
    let mut items = Vec::new();
    let has_usage_sources = config["settings"]["usageLimitSources"]
        .as_object()
        .is_some_and(|sources| !sources.is_empty());
    items.push(snapshot(config, payload));
    // Readings and published themes are not ported. "None" is sent only when
    // it is true; otherwise the client is told nothing.
    if asked("usageLimitSources") && !has_usage_sources {
        items.push(json!({
            "version": 1,
            "type": "usageLimitSourcesUpdated",
            "payload": { "sources": [] },
        }));
    }
    if asked("environmentThemes") && !has_themes(state_dir) {
        items.push(json!({
            "version": 1,
            "type": "environmentThemesUpdated",
            "payload": { "themes": [] },
        }));
    }
    items
}

fn has_themes(state_dir: &Path) -> bool {
    std::fs::read_dir(state_dir.join("themes")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|kind| kind == "json"))
    })
}

fn snapshot(mut config: Value, payload: &Value) -> Value {
    let asked = |key: &str, digest_key: &str, digest: &str| {
        payload[key] == true && payload[digest_key] == digest
    };
    let fields: &mut Map<String, Value> = config.as_object_mut().expect("a config object");
    if payload["omitKeybindings"] == true {
        fields.insert("keybindings".into(), json!([]));
    }
    let overrides = (payload["omitKeybindings"] != true
        && asked(
            "keybindingsOverridesOnly",
            "keybindingsDefaultsDigest",
            &DIGESTS.keybindings,
        ))
    .then(|| overrides_only(fields["keybindings"].as_array().expect("a list of rules")))
    .flatten();
    let sparse_settings = asked(
        "sparseSettings",
        "settingsDefaultsDigest",
        &DIGESTS.settings,
    );
    if overrides.is_none() && !sparse_settings {
        return json!({ "version": 1, "type": "snapshot", "config": config });
    }
    if sparse_settings {
        let settings = fields.shift_remove("settings").expect("settings");
        fields.insert("sparseSettings".into(), sparse(&settings));
    }
    if let Some(overrides) = overrides {
        fields.insert("keybindings".into(), overrides.into());
        fields.insert("keybindingsOverridesOnly".into(), true.into());
    }
    json!({ "version": 1, "type": "compactSnapshot", "config": config })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{keybindings, settings::Settings};

    fn config(settings: &str, bindings: &str) -> Value {
        json!({
            "cwd": "/w",
            "keybindings": keybindings::from_file_text(bindings).rules,
            "providers": [],
            "settings": Settings::from_file_text(settings).unwrap().for_client(SettingsClient::default()),
            "serverTime": "now",
        })
    }

    fn web_payload() -> Value {
        json!({
            "keybindingsOverridesOnly": true,
            "keybindingsDefaultsDigest": DIGESTS.keybindings,
            "sparseSettings": true,
            "settingsDefaultsDigest": DIGESTS.settings,
            "environmentThemes": true,
            "usageLimitSources": true,
            "hostPressure": true,
        })
    }

    #[test]
    fn a_client_with_the_same_defaults_is_sent_only_what_differs() {
        let config = config(r#"{ "environmentName": "Lab" }"#, "[]");
        let items = opening_items(config, &web_payload(), Path::new("/nowhere"));
        let types: Vec<&Value> = items.iter().map(|item| &item["type"]).collect();
        assert_eq!(
            types,
            [
                "compactSnapshot",
                "usageLimitSourcesUpdated",
                "environmentThemesUpdated"
            ]
        );
        assert_eq!(
            items[0]["config"].to_string(),
            r#"{"cwd":"/w","keybindings":[],"providers":[],"serverTime":"now","sparseSettings":{"environmentName":"Lab"},"keybindingsOverridesOnly":true}"#
        );
    }

    #[test]
    fn a_client_with_other_defaults_is_sent_everything() {
        let full = config("{}", "[]");
        let mut payload = web_payload();
        payload["keybindingsDefaultsDigest"] = "old".into();
        payload["settingsDefaultsDigest"] = "old".into();
        let sent = snapshot(full.clone(), &payload);
        assert_eq!(sent["type"], "snapshot");
        assert_eq!(sent["config"], full);
        assert_eq!(snapshot(full.clone(), &json!({}))["config"], full);
        let omitted = snapshot(full, &json!({ "omitKeybindings": true }));
        assert_eq!(omitted["config"]["keybindings"], json!([]));
        assert_eq!(omitted["type"], "snapshot");
    }

    #[test]
    fn nothing_is_claimed_about_themes_or_usage_that_exist_but_are_not_read() {
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir(state.path().join("themes")).unwrap();
        std::fs::write(state.path().join("themes/a.json"), "{}").unwrap();
        let mut config = config("{}", "[]");
        config["settings"]["usageLimitSources"] = json!({ "a": {} });
        assert_eq!(opening_items(config, &web_payload(), state.path()).len(), 1);
    }
}
