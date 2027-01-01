//! What one provider instance reports about itself: whether it is on, whether
//! its program is there, and the models it offers.

use std::path::Path;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::agent::Launch;
use super::claude::{self, Setup};
use super::probe::{ProbeFailure, Probed};
use crate::contract_data::js_trim;
use crate::paths;

pub static PROVIDERS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::PROVIDERS_JSON).expect("contract data"));

const REGISTRY_DRIVER: &str = "acpRegistry";

/// One configured instance with its driver, its switch resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct Instance {
    pub id: String,
    pub config: Value,
}

/// Which report an instance gets.
#[derive(Debug, PartialEq)]
pub enum Kind {
    /// This server, like the original, has no such driver.
    Unknown,
    /// The original can run it and it is switched off.
    Off,
    /// The development agent, which runs here.
    Replay(Launch),
    Claude(Setup),
    /// Switched on, but its adapter is not ported: nothing true can be said.
    NotPorted,
}

impl Instance {
    pub fn driver(&self) -> &str {
        self.config["driver"].as_str().unwrap_or_default()
    }

    pub fn kind(&self) -> Kind {
        if PROVIDERS["off"].get(self.driver()).is_none() {
            return Kind::Unknown;
        }
        if !crate::settings::is_enabled(&self.config) {
            return Kind::Off;
        }
        if self.driver() == claude::DRIVER {
            return Kind::Claude(Setup::of(&self.config));
        }
        let launch = (self.driver() == REGISTRY_DRIVER)
            .then(|| Launch::local(&self.config))
            .flatten();
        match launch {
            Some(launch) if launch.is_replay() => Kind::Replay(launch),
            _ => Kind::NotPorted,
        }
    }

    fn name(&self) -> Option<&str> {
        self.config["displayName"].as_str()
    }

    /// Whether only what is shown of it differs, so nothing has to be checked again.
    pub fn differs_only_in_looks(&self, other: &Self) -> bool {
        let without = |instance: &Self| {
            let mut config = instance.config.clone();
            if let Some(config) = config.as_object_mut() {
                for key in ["displayName", "accentColor", "usageAccess"] {
                    config.shift_remove(key);
                }
            }
            config
        };
        without(self) == without(other)
    }

    /// The report with this instance's own id, name, color and account group.
    pub fn dress(&self, report: &Value) -> Value {
        let mut dressed = Map::new();
        let known = PROVIDERS["off"].get(self.driver());
        dressed.insert("instanceId".into(), self.id.as_str().into());
        dressed.insert("driver".into(), self.driver().into());
        let default_name = match known {
            Some(known) => known["displayName"].as_str(),
            None => Some(
                PROVIDERS["unavailable"]["names"][self.driver()]
                    .as_str()
                    .unwrap_or(self.driver()),
            ),
        };
        if let Some(name) = self.name().or(default_name) {
            dressed.insert("displayName".into(), name.into());
        }
        if let Some(color) = self.config["accentColor"].as_str() {
            dressed.insert("accentColor".into(), color.into());
        }
        for (key, value) in report.as_object().into_iter().flatten() {
            if matches!(
                key.as_str(),
                "instanceId" | "driver" | "displayName" | "accentColor"
            ) {
                continue;
            }
            let value = match key.as_str() {
                "continuation" => json!({ "groupKey": self.group_key() }),
                "setup" if self.has_own_program() => {
                    let mut setup = value.clone();
                    setup["canInstall"] = false.into();
                    setup
                }
                _ => value.clone(),
            };
            dressed.insert(key.clone(), value);
        }
        dressed.into()
    }

    /// Whether it runs a program other than the one its vendor installs.
    fn has_own_program(&self) -> bool {
        let usual = match self.driver() {
            "codex" => "codex",
            claude::DRIVER => "claude",
            _ => return false,
        };
        let program = self.config["config"]["binaryPath"].as_str();
        let program = js_trim(program.unwrap_or_default());
        !program.is_empty() && program != usual
    }

    /// Instances that share a login can continue each other's threads.
    pub fn group_key(&self) -> String {
        let configured = self.config["config"]["homePath"].as_str().unwrap_or("");
        let configured = js_trim(configured);
        let home = |name: &str| match configured {
            "" => paths::expand_home(&format!("~/{name}")),
            path => paths::resolve(&current_dir(), &paths::expand_home(path)),
        };
        match self.driver() {
            "codex" => format!("codex:home:{}", home(".codex")),
            "claudeAgent" => {
                let inherited = std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_default();
                let inherited = match variable(&self.config, "CLAUDE_CONFIG_DIR") {
                    Some(own) => own.to_owned(),
                    None => inherited,
                };
                let folder = match (configured, js_trim(&inherited)) {
                    ("", "") | (_, "") => home(".claude"),
                    ("", inherited) => paths::resolve(&current_dir(), inherited),
                    _ => home(".claude"),
                };
                let real = paths::real(&folder).unwrap_or(folder);
                format!("claude:home:{real}")
            }
            driver => format!("{driver}:instance:{}", self.id),
        }
    }

    /// The report of an instance nothing runs for.
    pub fn at_rest(&self, now: &str) -> Value {
        let known = PROVIDERS["off"].get(self.driver());
        let mut report = known
            .unwrap_or(&PROVIDERS["unavailable"]["snapshot"])
            .clone();
        stamp(&mut report, now);
        if known.is_none() {
            let reasons = &PROVIDERS["unavailable"]["reasons"];
            let reason = reasons
                .get(self.driver())
                .unwrap_or(&reasons["other"])
                .as_str()
                .expect("contract data")
                .replace("$driver", self.driver());
            report["message"] = reason.as_str().into();
            report["unavailableReason"] = reason.into();
            return self.dress(&report);
        }
        let config = &self.config["config"];
        let has_server = !js_trim(config["serverUrl"].as_str().unwrap_or("")).is_empty();
        if self.driver() == "opencode" && has_server {
            report["message"] = PROVIDERS["openCodeServerMessage"].clone();
        }
        report["models"] = self.with_custom(report["models"].as_array().expect("models"));
        self.dress(&report)
    }

    /// What one that runs says beside what this check finds.
    pub fn base(&self, now: &str) -> Value {
        let mut report = PROVIDERS["off"][self.driver()].clone();
        stamp(&mut report, now);
        self.dress(&report)
    }

    /// The built-in models with the ones named in settings.
    fn with_custom(&self, built_in: &[Value]) -> Value {
        let mut models = built_in.to_vec();
        let Some(capabilities) = PROVIDERS["customCapabilities"].get(self.driver()) else {
            return models.into();
        };
        let mut seen: Vec<String> = Vec::new();
        let named = self.config["config"]["customModels"].as_array();
        for entry in named.into_iter().flatten() {
            let text = |value: &Value| value.as_str().map(js_trim).unwrap_or("").to_owned();
            let slug = match entry {
                Value::String(_) => text(entry),
                _ => text(&entry["slug"]),
            };
            if slug.is_empty() || seen.contains(&slug) {
                continue;
            }
            seen.push(slug.clone());
            let name = Some(text(&entry["name"])).filter(|name| !name.is_empty());
            let offered = models
                .iter_mut()
                .find(|model| model["slug"] == slug.as_str());
            if let Some(model) = offered {
                if let Some(name) = name.filter(|name| *name != slug) {
                    let model = model.as_object_mut().expect("a model");
                    model.shift_remove("shortName");
                    // A replaced name is written last, as the original spreads it.
                    model.insert("name".into(), name.into());
                }
                continue;
            }
            let own = entry["capabilities"].get("optionDescriptors");
            models.push(json!({
                "slug": slug,
                "name": name.as_deref().unwrap_or(&slug),
                "isCustom": true,
                "capabilities": match own {
                    Some(own) => json!({ "optionDescriptors": own }),
                    None => capabilities.clone(),
                },
            }));
        }
        models.into()
    }

    /// The report of a local agent that is switched on.
    pub fn checked(&self, now: &str, agent: Checked) -> Value {
        let mut report = PROVIDERS["off"][REGISTRY_DRIVER].clone();
        stamp(&mut report, now);
        report["enabled"] = true.into();
        report["installed"] = (!matches!(agent, Checked::Missing)).into();
        let message = match &agent {
            Checked::Missing => {
                report["status"] = "error".into();
                PROVIDERS["missing"].as_str().map(str::to_owned)
            }
            Checked::Found(version) => {
                report["status"] = "ready".into();
                report["version"] = version.clone().into();
                PROVIDERS["checking"].as_str().map(str::to_owned)
            }
            Checked::Failed(failure) => {
                report["status"] = "warning".into();
                if matches!(failure, ProbeFailure::NoSignIn) {
                    report["auth"]["status"] = "unauthenticated".into();
                }
                Some(failure.message())
            }
            Checked::Answered(probed) => {
                report["status"] = "ready".into();
                report["version"] = probed.version.clone().into();
                report["auth"]["canLogout"] = probed.can_log_out.into();
                None
            }
        };
        let models = match &agent {
            Checked::Answered(probed) if !probed.models.is_empty() => probed.models.clone(),
            _ => report["models"].as_array().expect("models").clone(),
        };
        report["models"] = self.with_custom(&models);
        let fields = report.as_object_mut().expect("a report");
        match message {
            Some(message) => drop(fields.insert("message".into(), message.into())),
            None => drop(fields.shift_remove("message")),
        }
        if let Checked::Answered(probed) = agent {
            if probed.hears {
                for model in fields["models"].as_array_mut().expect("models") {
                    let model = model.as_object_mut().expect("a model");
                    let capabilities = model.shift_remove("capabilities");
                    model.insert("supportsAudioInput".into(), true.into());
                    model.insert("capabilities".into(), capabilities.unwrap_or_default());
                }
            }
            fields["slashCommands"] = probed.slash_commands.into();
            fields["skills"] = probed.skills.into();
            let at = place(fields, "enabled");
            fields.shift_insert(at, "nativeSessions".into(), probed.native_sessions);
            fields.shift_insert(
                at + 1,
                "configurableProviders".into(),
                probed.can_configure.into(),
            );
        }
        self.dress(&report)
    }
}

/// How far the check of a local agent got.
pub enum Checked {
    Missing,
    /// The program is there; its last known version. What it offers is being asked.
    Found(Option<String>),
    Failed(ProbeFailure),
    Answered(Probed),
}

fn current_dir() -> String {
    let folder = std::env::current_dir().unwrap_or_default();
    Path::new(&folder).to_string_lossy().into_owned()
}

fn variable<'a>(instance: &'a Value, name: &str) -> Option<&'a str> {
    let variables = instance["environment"].as_array()?;
    let own = variables
        .iter()
        .rfind(|variable| variable["name"] == name)?;
    own["value"].as_str()
}

fn stamp(report: &mut Value, now: &str) {
    report["checkedAt"] = now.into();
    if report["versionAdvisory"]["checkedAt"] == "$now" {
        report["versionAdvisory"]["checkedAt"] = now.into();
    }
    if report["usageLimits"]["checkedAt"] == "$now" {
        report["usageLimits"]["checkedAt"] = now.into();
    }
}

fn place(fields: &Map<String, Value>, key: &str) -> usize {
    let at = fields.keys().position(|name| name == key);
    at.unwrap_or(fields.len())
}

fn has_options(model: &Value) -> bool {
    let options = model["capabilities"]["optionDescriptors"].as_array();
    options.is_some_and(|options| !options.is_empty())
}

/// Whether models the new report lacks may still be offered.
fn may_lack_models(report: &Value) -> bool {
    let is_ready = report["installed"] == true && report["status"] == "ready";
    match report["driver"].as_str().unwrap_or_default() {
        "pi" => !(is_ready && report["auth"]["status"] != "unknown"),
        REGISTRY_DRIVER => !(is_ready && report.get("nativeSessions").is_some()),
        "kiro" => true,
        "claudeAgent" => report["status"] != "ready" || report["modelsIncomplete"] == true,
        // Reports made here for these are of ones that are off.
        "codex" | "antigravity" | "opencode" => false,
        _ => !is_ready,
    }
}

/// A new report keeps what the last one knew and this check could not say.
pub fn merge(previous: Option<&Value>, mut next: Value) -> Value {
    let Some(previous) = previous else {
        return next;
    };
    let retains = may_lack_models(&next);
    let held = previous["models"].as_array().cloned().unwrap_or_default();
    let mut models = next["models"].as_array().cloned().unwrap_or_default();
    let keeps_default =
        !models.is_empty() && !models.iter().any(|model| model["isDefault"] == true);
    let of = |slug: &Value| held.iter().find(|model| model["slug"] == *slug);
    for model in &mut models {
        let Some(before) = of(&model["slug"]) else {
            continue;
        };
        if !has_options(model) && has_options(before) {
            model["capabilities"] = before["capabilities"].clone();
        }
        if keeps_default && before["isDefault"] == true {
            model["isDefault"] = true.into();
        }
    }
    if retains {
        let missing: Vec<Value> = held
            .iter()
            .filter(|model| model["isCustom"] != true)
            .filter(|model| !models.iter().any(|next| next["slug"] == model["slug"]))
            .cloned()
            .collect();
        models.extend(missing);
    }
    let failed = matches!(next["status"].as_str(), Some("error" | "warning"));
    let was_ready = previous["status"] == "ready"
        || (previous["modelsRetained"] == true && previous["checkedAt"] == next["checkedAt"]);
    let offers = next["enabled"] == true
        && next["installed"] == true
        && next["auth"]["status"] != "unauthenticated"
        && !models.is_empty();
    next["models"] = models.into();
    if failed && was_ready && offers {
        let fields = next.as_object_mut().expect("a report");
        let at = place(fields, "models") + 1;
        fields.shift_insert(at, "modelsRetained".into(), true.into());
    }
    next
}

/// The order pickers show providers in.
pub fn sort(reports: &mut [Value]) {
    let rank = |report: &Value| {
        let order = PROVIDERS["order"].as_array().expect("contract data");
        order
            .iter()
            .position(|driver| *driver == report["driver"])
            .unwrap_or(order.len())
    };
    let text = |report: &Value, key: &str| report[key].as_str().unwrap_or("").to_owned();
    let compare =
        |a: &Value, b: &Value, key: &str| crate::vcs::compare_names(&text(a, key), &text(b, key));
    reports.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| compare(a, b, "driver"))
            .then_with(|| compare(a, b, "displayName"))
            .then_with(|| compare(a, b, "instanceId"))
    });
}
