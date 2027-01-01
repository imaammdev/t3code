//! `subscribeServerConfig`: the configuration a client loads on startup, sent
//! as the short form the client says it can expand.
//!
//! Each later change to the settings or keybindings follows, whether a client
//! or an editor made it.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use futures::stream::{self, Stream};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::sync::watch;
use tokio::time::sleep;
use wire_rpc::StreamItem;

use crate::environment::Environment;
use crate::keybindings::{Keybindings, overrides_only};
use crate::providers::{Reports, limit, wire};
use crate::settings::{Settings, SettingsClient, difference, sparse};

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

/// Whether a call says it has the default shortcuts, and wants only the others.
fn wants_overrides(payload: &Value, asked: &str) -> bool {
    payload[asked] == true && payload["keybindingsDefaultsDigest"] == DIGESTS.keybindings
}

fn wants_sparse(payload: &Value, asked: &str) -> bool {
    payload[asked] == true && payload["settingsDefaultsDigest"] == DIGESTS.settings
}

/// The answer to a change of keybindings.
pub fn keybindings_answer(keybindings: &Keybindings, payload: &Value) -> Value {
    keybindings_payload(keybindings, wants_overrides(payload, "overridesOnly"))
}

/// The answer to a change of settings.
pub fn settings_answer(settings: &Settings, client: SettingsClient, payload: &Value) -> Value {
    let settings = settings.for_client(client);
    match wants_sparse(payload, "sparseResult") {
        true => json!({ "_tag": "SparseServerSettings", "settings": sparse(&settings) }),
        false => settings,
    }
}

fn keybindings_payload(keybindings: &Keybindings, compact: bool) -> Value {
    let Keybindings { rules, issues } = keybindings;
    match compact.then(|| overrides_only(rules)).flatten() {
        Some(overrides) => {
            json!({ "keybindings": overrides, "issues": issues, "overridesOnly": true })
        }
        None => json!({ "keybindings": rules, "issues": issues }),
    }
}

struct Subscription {
    environment: Arc<Environment>,
    client: SettingsClient,
    payload: Value,
    settings: Receiver<Settings>,
    keybindings: Receiver<Arc<Keybindings>>,
    providers: watch::Receiver<Reports>,
    /// The provider list as this client has it by now.
    held: Vec<Value>,
    /// The whole configuration as this client has it by now.
    config: Value,
    owed: VecDeque<Value>,
}

pub fn subscribe(
    environment: Arc<Environment>,
    client: SettingsClient,
    payload: Value,
) -> impl Stream<Item = StreamItem> + Send + 'static {
    // Listening starts first, so that no change falls between it and the snapshot.
    let settings = environment.settings.subscribe();
    let keybindings = environment.keybindings.subscribe();
    let mut providers = environment.providers.subscribe();
    let mut config = environment.config(client);
    let held = wire::shown(&providers.borrow_and_update(), &payload);
    config["providers"] = held.clone().into();
    let owed = opening_items(config.clone(), &payload, environment.state_dir()).into();
    let subscription = Subscription {
        environment,
        client,
        payload,
        settings,
        keybindings,
        providers,
        held,
        config,
        owed,
    };
    stream::unfold(subscription, |mut subscription| async move {
        let item = subscription.next().await?;
        Some((Ok(item), subscription))
    })
}

impl Subscription {
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(item) = self.wait().await? {
                return Some(item);
            }
        }
    }

    /// The next change, or nothing when it is none for this client.
    async fn wait(&mut self) -> Option<Option<Value>> {
        if let Some(item) = self.owed.pop_front() {
            return Some(Some(item));
        }
        let omits_keybindings = self.payload["omitKeybindings"] == true;
        tokio::select! {
            changed = self.keybindings.recv(), if !omits_keybindings => {
                let keybindings = match changed {
                    Ok(keybindings) => keybindings,
                    // Too far behind to be told of each, so only of the last.
                    Err(RecvError::Lagged(_)) => {
                        self.keybindings = self.keybindings.resubscribe();
                        self.environment.keybindings.get()
                    }
                    Err(RecvError::Closed) => return None,
                };
                Some(Some(self.keybindings_changed(&keybindings)))
            }
            changed = self.settings.recv() => {
                let settings = match changed {
                    Ok(settings) => settings,
                    Err(RecvError::Lagged(_)) => {
                        self.settings = self.settings.resubscribe();
                        self.environment.settings.get_or_careful()
                    }
                    Err(RecvError::Closed) => return None,
                };
                Some(Some(self.settings_changed(&settings)))
            }
            changed = settled(&mut self.providers) => {
                changed.ok()?;
                Some(self.providers_changed())
            }
        }
    }

    fn providers_changed(&mut self) -> Option<Value> {
        let next = wire::shown(&self.providers.borrow_and_update(), &self.payload);
        let (news, held) = wire::change(&self.held, &next, &self.payload);
        if held {
            self.config["providers"] = next.clone().into();
            self.held = next;
        }
        news
    }

    fn keybindings_changed(&mut self, keybindings: &Keybindings) -> Value {
        self.config["keybindings"] = keybindings.rules.clone().into();
        self.config["issues"] = keybindings.issues.clone().into();
        let compact = wants_overrides(&self.payload, "keybindingsOverridesOnly");
        json!({
            "version": 1,
            "type": "keybindingsUpdated",
            "payload": keybindings_payload(keybindings, compact),
        })
    }

    fn settings_changed(&mut self, settings: &Settings) -> Value {
        let next = settings.for_client(self.client);
        let previous = self.config["settings"].take();
        self.config["settings"] = next.clone();
        // Clients read the environment's name from snapshots only.
        let label = Value::from(self.environment.label(settings));
        if self.config["environment"]["label"] != label {
            self.config["environment"]["label"] = label;
            return snapshot(self.config.clone(), &self.payload);
        }
        match wants_sparse(&self.payload, "sparseSettings") {
            true => json!({
                "version": 1,
                "type": "settingsPatched",
                "payload": difference(&previous, &next),
            }),
            false => json!({
                "version": 1,
                "type": "settingsUpdated",
                "payload": { "settings": next },
            }),
        }
    }
}

/// Waits for a change that no other follows at once: a check gives several.
async fn settled(providers: &mut watch::Receiver<Reports>) -> Result<(), watch::error::RecvError> {
    providers.changed().await?;
    // Left unseen until it is read, so a change is not lost with this future.
    providers.mark_changed();
    let mut later = providers.clone();
    loop {
        later.mark_unchanged();
        tokio::select! {
            () = sleep(limit("statusDebounce")) => return Ok(()),
            changed = later.changed() => changed?,
        }
    }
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
    let fields: &mut Map<String, Value> = config.as_object_mut().expect("a config object");
    if payload["omitKeybindings"] == true {
        fields.insert("keybindings".into(), json!([]));
    }
    let overrides = (payload["omitKeybindings"] != true
        && wants_overrides(payload, "keybindingsOverridesOnly"))
    .then(|| overrides_only(fields["keybindings"].as_array().expect("a list of rules")))
    .flatten();
    let sparse_settings = wants_sparse(payload, "sparseSettings");
    let providers = fields["providers"].as_array().cloned().unwrap_or_default();
    let mut compact = wire::compact(providers, payload);
    let profiles = compact.get_mut("modelCapabilityProfiles").map(Value::take);
    fields.insert("providers".into(), compact["providers"].take());
    if overrides.is_none() && !sparse_settings && profiles.is_none() {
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
    if let Some(profiles) = profiles {
        fields.insert("modelCapabilityProfiles".into(), profiles);
    }
    json!({ "version": 1, "type": "compactSnapshot", "config": config })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(settings: &str, bindings: &str) -> Value {
        json!({
            "cwd": "/w",
            "keybindings": Keybindings::of_text(bindings).rules,
            "providers": [],
            "settings": Settings::of_file(settings).for_client(SettingsClient::default()),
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
