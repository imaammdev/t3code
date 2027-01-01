//! The provider instances named in settings and what each reports.
//!
//! Two agents run here: Claude Code, and the development agent that replays
//! recorded turns. An instance of any other driver is listed only while it is off, which is then
//! the whole truth about it; one that is on is left out, because this server
//! cannot tell whether it would work.

pub mod abilities;
pub mod agent;
pub mod claude;
mod probe;
pub mod snapshot;
pub mod wire;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::AbortHandle;

use crate::auth::{now_millis, to_iso};
use crate::settings::{Settings, SettingsError, SettingsStore};
use agent::Launch;
use claude::Setup;
use claude::status::{self, Said, Silence, Version};
pub use probe::limit;
use probe::{ProbeFailure, Probed};
use snapshot::{Checked, Instance, Kind, PROVIDERS};

const REPLAY_ID: &str = "devReplay";
/// How long what Claude said of its account is good for.
const SAID_FOR: Duration = Duration::from_secs(5 * 60);

pub type Reports = Arc<Vec<Value>>;

struct Entry {
    instance: Instance,
    /// `None` for one whose adapter is not ported.
    report: Option<Value>,
    /// The version the agent last gave.
    version: Option<String>,
    /// The agent's own models, once it listed more than one.
    accepted: Option<Vec<Value>>,
    cached: Option<(Probed, Instant)>,
    short_answers: u32,
    /// What Claude last said of itself, and until when it counts.
    said: Option<(Said, Instant)>,
    asking: Option<AbortHandle>,
    /// Which question an answer belongs to: an older one no longer counts.
    question: u64,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(asking) = &self.asking {
            asking.abort();
        }
    }
}

pub struct Registry {
    cwd: PathBuf,
    settings: Arc<SettingsStore>,
    entries: Mutex<Vec<Entry>>,
    reports: watch::Sender<Reports>,
    /// Told whenever a check ends.
    checked: Notify,
}

fn now() -> String {
    to_iso(now_millis())
}

/// Every instance the settings name, and the default one of each other driver.
pub fn instances(settings: &Settings) -> Vec<Instance> {
    let named = settings.get("providerInstances").as_object().cloned();
    let mut instances = named.unwrap_or_default();
    for driver in PROVIDERS["drivers"].as_array().expect("contract data") {
        let name = driver["driver"].as_str().expect("contract data");
        if driver["hasDefaultInstance"] == true && !instances.contains_key(name) {
            instances.insert(name.into(), json!({ "driver": name }));
        }
    }
    // A project may turn on what is off elsewhere, so the provider has to run.
    let projects = settings.get("projectSettingsOverrides").as_object();
    for overrides in projects.into_iter().flat_map(Map::values) {
        let switches = overrides["providerInstances"].as_object();
        for (id, switch) in switches.into_iter().flatten() {
            if switch["enabled"] == true
                && let Some(instance) = instances.get_mut(id)
            {
                instance["enabled"] = true.into();
                if instance["config"]["enabled"] == false {
                    instance["config"]["enabled"] = true.into();
                }
            }
        }
    }
    let instances = instances.into_iter();
    instances
        .map(|(id, config)| Instance { id, config })
        .collect()
}

/// Names the replay agent in settings when the server runs from its sources,
/// as the original does. Whatever else the user set there stays.
pub fn seed_replay(
    settings: &SettingsStore,
    node: &Path,
    script: &Path,
) -> Result<(), SettingsError> {
    let current = settings.get()?;
    let existing = &current.get("providerInstances")[REPLAY_ID];
    let (node, script) = (node.to_string_lossy(), script.to_string_lossy());
    let config = &existing["config"];
    if config["commandPath"] == *node && config["commandArgs"][0] == *script {
        return Ok(());
    }
    let mut instance = existing.as_object().cloned().unwrap_or_default();
    if !instance.contains_key("displayName") {
        instance.shift_insert(0, "displayName".into(), "Replay (dev)".into());
    }
    let mut config = config.as_object().cloned().unwrap_or_default();
    config.insert("source".into(), "local".into());
    config.insert("commandPath".into(), node.into());
    config.insert("commandArgs".into(), json!([script]));
    instance.insert("driver".into(), "acpRegistry".into());
    instance.insert("config".into(), config.into());
    let mutation = json!({
        "operation": "upsert",
        "instanceId": REPLAY_ID,
        "instance": instance,
    });
    settings.update(Map::new(), Some(&mutation)).map(drop)
}

impl Registry {
    pub fn new(cwd: PathBuf, settings: Arc<SettingsStore>) -> Self {
        Self {
            cwd,
            settings,
            entries: Mutex::default(),
            reports: watch::channel(Reports::default()).0,
            checked: Notify::new(),
        }
    }

    pub fn get(&self) -> Reports {
        self.reports.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Reports> {
        self.reports.subscribe()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks every provider, then follows the settings.
    pub async fn run(self: Arc<Self>) {
        let mut changes = self.settings.subscribe();
        self.apply(&self.settings.get_or_careful());
        loop {
            let settings = match changes.recv().await {
                Ok(settings) => settings,
                Err(broadcast::error::RecvError::Lagged(_)) => self.settings.get_or_careful(),
                Err(broadcast::error::RecvError::Closed) => return,
            };
            self.apply(&settings);
        }
    }

    /// Brings the list in line with the settings, checking what is new or differs.
    fn apply(self: &Arc<Self>, settings: &Settings) {
        let mut entries = self.lock();
        let mut held = std::mem::take(&mut *entries);
        for instance in instances(settings) {
            let at = held
                .iter()
                .position(|entry| entry.instance.id == instance.id);
            let before = at.map(|at| held.swap_remove(at));
            let entry = match before {
                Some(entry) if entry.instance == instance => entry,
                Some(mut entry) if entry.instance.differs_only_in_looks(&instance) => {
                    entry.report = entry.report.take().map(|report| instance.dress(&report));
                    entry.instance = instance;
                    entry
                }
                before => {
                    let same_driver = before
                        .as_ref()
                        .filter(|entry| entry.instance.driver() == instance.driver());
                    let previous = same_driver.and_then(|entry| entry.report.clone());
                    let mut entry = Entry {
                        question: before.as_ref().map_or(0, |entry| entry.question + 1),
                        instance,
                        report: previous,
                        version: None,
                        accepted: None,
                        cached: None,
                        short_answers: 0,
                        said: None,
                        asking: None,
                    };
                    self.check(&mut entry);
                    entry
                }
            };
            entries.push(entry);
        }
        self.publish(&entries);
    }

    fn publish(&self, entries: &[Entry]) {
        let mut reports: Vec<Value> = entries
            .iter()
            .filter_map(|entry| entry.report.clone())
            .collect();
        snapshot::sort(&mut reports);
        self.reports.send_if_modified(|shown| {
            let changed = **shown != reports;
            if changed {
                *shown = Arc::new(reports);
            }
            changed
        });
    }

    /// Looks whether an instance could run, and asks its agent what it offers.
    fn check(self: &Arc<Self>, entry: &mut Entry) {
        let now = now();
        let launch = match entry.instance.kind() {
            Kind::NotPorted => {
                entry.report = None;
                return;
            }
            Kind::Unknown | Kind::Off => {
                let report = entry.instance.at_rest(&now);
                entry.report = Some(snapshot::merge(entry.report.as_ref(), report));
                return;
            }
            Kind::Claude(setup) => {
                if entry.report.is_none() {
                    let base = entry.instance.base(&now);
                    entry.report = Some(status::pending(&base, &setup));
                }
                if let Some(asking) = entry.asking.take() {
                    asking.abort();
                }
                entry.question += 1;
                entry.asking = Some(self.ask_claude(entry, setup));
                return;
            }
            Kind::Replay(launch) => launch,
        };
        if let Some(asking) = entry.asking.take() {
            asking.abort();
        }
        entry.question += 1;
        if !launch.is_runnable() {
            let report = entry.instance.checked(&now, Checked::Missing);
            entry.report = Some(snapshot::merge(entry.report.as_ref(), report));
            return;
        }
        let cached = entry.cached.clone();
        if let Some((probed, _)) = cached.filter(|(_, until)| Instant::now() < *until) {
            let report = entry.instance.checked(&now, Checked::Answered(probed));
            entry.report = Some(snapshot::merge(entry.report.as_ref(), report));
            return;
        }
        let found = Checked::Found(entry.version.clone());
        let mut report = entry.instance.checked(&now, found);
        if let Some(accepted) = &entry.accepted {
            let models = report["models"].as_array().into_iter().flatten();
            let named = models.filter(|model| model["isCustom"] == true).cloned();
            let models: Vec<Value> = accepted.iter().cloned().chain(named).collect();
            report["models"] = models.into();
        }
        entry.report = Some(snapshot::merge(entry.report.as_ref(), report));
        entry.asking = Some(self.ask(&entry.instance.id, entry.question, launch));
    }

    fn ask(self: &Arc<Self>, id: &str, question: u64, launch: Launch) -> AbortHandle {
        let (registry, id) = (self.clone(), id.to_owned());
        tokio::spawn(async move {
            let started = now();
            let answer = probe::probe(&launch, &registry.cwd).await;
            let mut entries = registry.lock();
            let entry = entries
                .iter_mut()
                .find(|entry| entry.instance.id == id && entry.question == question);
            if let Some(entry) = entry {
                entry.asking = None;
                entry.answered(&started, answer);
                registry.publish(&entries);
            }
        })
        .abort_handle()
    }

    fn ask_claude(self: &Arc<Self>, entry: &Entry, setup: Setup) -> AbortHandle {
        let registry = self.clone();
        let (instance, question) = (entry.instance.clone(), entry.question);
        let known = entry.said.clone();
        tokio::spawn(async move {
            let base = instance.base(&now());
            let held = known.clone().filter(|(_, until)| Instant::now() < *until);
            let is_held = held.is_some();
            let (version, said) = tokio::join!(status::version(&setup, &registry.cwd), async {
                match held {
                    Some((said, _)) => Ok(said),
                    None => status::probe(&setup, &registry.cwd, true).await,
                }
            });
            // One miss may pass with what was said before, without its old usage.
            let (said, keeps) = match (said, known) {
                (Ok(said), known) if is_held => (Ok(said), known),
                (Ok(said), _) => {
                    let lasts = if said.has_usage() {
                        SAID_FOR
                    } else {
                        Duration::ZERO
                    };
                    (Ok(said.clone()), Some((said, Instant::now() + lasts)))
                }
                (Err(_), Some((said, _))) => (Ok(said.without_usage()), None),
                (Err(silence), None) => (Err(silence), None),
            };
            let folder = registry.cwd.to_string_lossy().into_owned();
            let asked = matches!(version, Version::Found(_)).then_some(&said);
            let report = status::report(&base, &setup, &folder, &version, asked);
            let mut entries = registry.lock();
            let entry = entries
                .iter_mut()
                .find(|entry| entry.instance.id == instance.id && entry.question == question);
            if let Some(entry) = entry {
                let is_signed_out = report["auth"]["status"] == "unauthenticated";
                entry.said = keeps.filter(|_| !is_signed_out);
                entry.asking = None;
                let report = entry.instance.dress(&report);
                entry.report = Some(snapshot::merge(entry.report.as_ref(), report));
                registry.publish(&entries);
            }
            drop(entries);
            registry.checked.notify_waiters();
        })
        .abort_handle()
    }

    /// Waits until no check of Claude is under way.
    async fn settled(&self, instance_id: Option<&str>) {
        loop {
            let checked = self.checked.notified();
            let is_busy = self.lock().iter().any(|entry| {
                instance_id.is_none_or(|id| id == entry.instance.id)
                    && entry.instance.driver() == claude::DRIVER
                    && entry
                        .asking
                        .as_ref()
                        .is_some_and(|task| !task.is_finished())
            });
            if !is_busy {
                return;
            }
            // A check that was replaced tells no one.
            let _ = tokio::time::timeout(Duration::from_millis(500), checked).await;
        }
    }

    /// Asks again how much of a plan is used, and nothing else.
    async fn refresh_limits(self: &Arc<Self>, instance_id: Option<&str>) {
        let asked: Vec<(String, Setup)> = (self.lock().iter())
            .filter(|entry| instance_id.is_none_or(|id| id == entry.instance.id))
            .filter_map(|entry| match entry.instance.kind() {
                Kind::Claude(setup) => Some((entry.instance.id.clone(), setup)),
                _ => None,
            })
            .collect();
        for (id, setup) in asked {
            let said: Result<Said, Silence> = status::probe(&setup, &self.cwd, false).await;
            let usage = status::usage(&said);
            let mut entries = self.lock();
            let entry = entries.iter_mut().find(|entry| entry.instance.id == id);
            let report = entry.and_then(|entry| entry.report.as_mut());
            if let Some(report) = report.filter(|report| report["status"] == "ready") {
                report["usageLimits"] = usage;
                self.publish(&entries);
            }
        }
    }

    /// Checks one instance again, or all of them. An unknown id checks nothing.
    pub fn refresh(self: &Arc<Self>, instance_id: Option<&str>, forget_models: bool) -> Reports {
        let mut entries = self.lock();
        for entry in entries.iter_mut() {
            if instance_id.is_none_or(|id| id == entry.instance.id) {
                if forget_models {
                    entry.cached = None;
                    entry.accepted = None;
                    entry.said = None;
                }
                self.check(entry);
            }
        }
        self.publish(&entries);
        drop(entries);
        self.get()
    }
}

impl Entry {
    fn answered(&mut self, started: &str, answer: Result<Probed, ProbeFailure>) {
        let checked = match answer {
            Ok(probed) => {
                self.version = probed.version.clone();
                let is_full = probed.models.len() > 1;
                self.short_answers = if is_full { 0 } else { self.short_answers + 1 };
                let kept_for = match self.short_answers {
                    0 => limit("probeSuccessTtl"),
                    // A catalog that looks unfinished is asked for again, less and less often.
                    n => limit("probeProvisionalTtl")
                        .saturating_mul(1 << (n - 1).min(16))
                        .min(limit("probeProvisionalMaxTtl")),
                };
                self.cached = Some((probed.clone(), Instant::now() + kept_for));
                Checked::Answered(probed)
            }
            Err(failure) => Checked::Failed(failure),
        };
        let accepts = matches!(&checked, Checked::Answered(probed) if probed.models.len() > 1);
        let report = self.instance.checked(started, checked);
        if accepts {
            let models = report["models"].as_array().into_iter().flatten();
            let own = models.filter(|model| model["isCustom"] != true).cloned();
            self.accepted = Some(own.collect());
        }
        self.report = Some(snapshot::merge(self.report.as_ref(), report));
    }
}

/// The answer to `server.refreshProviders`.
pub async fn refreshed(registry: &Arc<Registry>, input: &Value) -> Value {
    let asked = |key: &str| input[key] == true;
    let id = input["instanceId"].as_str();
    if asked("limitsOnly") && !asked("modelCatalogOnly") {
        registry.refresh_limits(id).await;
    }
    // The catalog here is the one this server was built with.
    if asked("modelCatalogOnly") || asked("limitsOnly") {
        return json!({ "providers": [] });
    }
    let cwd = input["cwd"].as_str();
    let reports = match (id, cwd) {
        // No provider that runs here has commands of its own per folder.
        (Some(_), Some(_)) if !asked("reloadSecrets") => registry.get(),
        _ => {
            registry.refresh(id, asked("refreshModels"));
            registry.settled(id).await;
            registry.get()
        }
    };
    let scope = id.zip(cwd);
    if asked("omitProviders") && scope.is_none() {
        return json!({ "providers": [] });
    }
    if !asked("workspaceSnapshotsOnDemand") {
        return json!({ "providers": *reports });
    }
    let Some((id, _)) = scope else {
        return json!({ "providers": without_folders(&reports) });
    };
    let only = reports.iter().filter(|report| report["instanceId"] == id);
    let only: Vec<Value> = only
        .map(|report| {
            let mut report = report.clone();
            report["models"] = json!([]);
            let folders = report["workspaceSnapshots"].take();
            report["workspaceSnapshots"] = if folders.is_null() {
                json!([])
            } else {
                folders
            };
            report
        })
        .collect();
    json!({ "providers": only })
}

/// The reports without what each knows about single folders.
pub fn without_folders(reports: &[Value]) -> Vec<Value> {
    let mut reports = reports.to_vec();
    for report in &mut reports {
        if let Some(report) = report.as_object_mut() {
            report.shift_remove("workspaceSnapshots");
        }
    }
    reports
}

#[cfg(test)]
mod tests;
