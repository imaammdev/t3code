//! The keybindings in force, and the one way to change them.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::{Keybindings, MAX_KEYBINDINGS, compile, encode_shortcut, encode_when, from_rules};
use super::{parse_shortcut, parse_when, read_entries, read_text};
use crate::js_value::pretty;
use crate::ownership::Ownership;
use crate::{atomic_file, watch};

const BACKLOG: usize = 64;

struct Rules {
    defaults: Vec<Value>,
    /// Defaults added since the first release, and what they replace.
    late: Vec<Value>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let data: Value = serde_json::from_str(contract::KEYBINDING_RULES_JSON).expect("contract data");
    let list = |key: &str| data[key].as_array().expect("a list").clone();
    Rules {
        defaults: list("defaults"),
        late: list("lateDefaults"),
    }
});

/// Why the keybindings could not be changed, for the client that asked.
#[derive(Debug)]
pub struct KeybindingsError {
    path: String,
    detail: &'static str,
    cause: Option<Value>,
}

impl KeybindingsError {
    pub fn to_wire(&self) -> Value {
        let mut error = json!({
            "_tag": "KeybindingsConfigParseError",
            "configPath": self.path,
            "detail": self.detail,
        });
        if let Some(cause) = &self.cause {
            error["cause"] = cause.clone();
        }
        error
    }
}

/// One entry of the file. Those this build cannot read, such as a command from
/// a newer one, have no rule; they are written back as they are.
struct Entry {
    raw: Value,
    rule: Option<Value>,
}

fn text<'a>(rule: &'a Value, key: &str) -> &'a str {
    rule[key].as_str().unwrap_or_default()
}

fn when_of(rule: &Value) -> Option<String> {
    let when = rule.get("when")?.as_str()?;
    let parsed = parse_when(when).map(|tree| encode_when(&tree));
    Some(parsed.unwrap_or_else(|| when.to_owned()))
}

fn shortcut_of(rule: &Value) -> Option<String> {
    encode_shortcut(&parse_shortcut(text(rule, "key"))?)
}

/// Settings names a rule in its own spelling, which can differ from a file
/// edited by hand, so rules are compared by what they mean.
fn is_same(left: &Value, right: &Value) -> bool {
    let key = |rule| shortcut_of(rule).unwrap_or_else(|| text(rule, "key").to_owned());
    left["command"] == right["command"]
        && key(left) == key(right)
        && when_of(left) == when_of(right)
}

fn has_same_shortcut_and_context(left: &Value, right: &Value) -> bool {
    let of = |rule: &Value| Some((shortcut_of(rule)?, when_of(rule).unwrap_or_default()));
    of(left).is_some_and(|left| of(right) == Some(left))
}

/// The rule a call names, without what else the call carries.
fn named(input: &Value) -> Value {
    let mut rule = json!({ "key": input["key"], "command": input["command"] });
    if let Some(when) = input.get("when") {
        rule["when"] = when.clone();
    }
    rule
}

pub struct KeybindingsStore {
    path: PathBuf,
    owner: Arc<Ownership>,
    /// The keybindings in force, once read.
    current: Mutex<Option<Arc<Keybindings>>>,
    /// Held while the file is changed.
    changing: Mutex<()>,
    changes: broadcast::Sender<Arc<Keybindings>>,
}

impl KeybindingsStore {
    pub fn new(state_dir: &Path, owner: Arc<Ownership>) -> Self {
        Self {
            path: state_dir.join("keybindings.json"),
            owner,
            current: Mutex::new(None),
            changing: Mutex::new(()),
            changes: broadcast::channel(BACKLOG).0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every later value. Subscribe before reading them, so that no change is
    /// missed.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Keybindings>> {
        self.changes.subscribe()
    }

    fn current(&self) -> MutexGuard<'_, Option<Arc<Keybindings>>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The keybindings in force.
    pub fn get(&self) -> Arc<Keybindings> {
        let mut current = self.current();
        current.get_or_insert_with(|| Arc::new(self.read())).clone()
    }

    fn read(&self) -> Keybindings {
        let read = read_text(&self.path).map(|text| text.map(|text| read_entries(&text)));
        match read {
            Ok(None) => from_rules(vec![], vec![]),
            Ok(Some(read)) => Keybindings::of(read),
            Err(error) => from_rules(vec![], vec![super::unreadable(&error)]),
        }
    }

    /// Reads the file again and tells everyone, unless `only_if_changed` and
    /// it says what it did.
    fn reload(&self, only_if_changed: bool) -> Arc<Keybindings> {
        let read = Arc::new(self.read());
        let previous = self.current().replace(read.clone());
        if !(only_if_changed && previous.is_some_and(|previous| previous == read)) {
            let _ = self.changes.send(read.clone());
        }
        read
    }

    fn changing(&self) -> MutexGuard<'_, ()> {
        self.changing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn error(&self, detail: &'static str, name: &str, message: String) -> KeybindingsError {
        KeybindingsError {
            path: self.path.to_string_lossy().into_owned(),
            detail,
            cause: Some(json!({ "name": name, "message": message })),
        }
    }

    fn entries(&self) -> Result<Vec<Entry>, KeybindingsError> {
        let unread = |error: io::Error| {
            let detail = "failed to read keybindings config";
            self.error(detail, "PlatformError", error.to_string())
        };
        let Some(text) = read_text(&self.path).map_err(unread)? else {
            return Ok(Vec::new());
        };
        let entries = super::parse_entries(&text)
            .map_err(|reason| self.error("expected JSON array", "SchemaError", reason))?;
        let entries = entries.into_iter().map(|raw| {
            let rule = super::rule(&raw).ok().map(|(rule, _)| rule);
            Entry { raw, rule }
        });
        Ok(entries.collect())
    }

    fn write(&self, entries: Vec<Value>) -> Result<(), KeybindingsError> {
        let failed = "failed to write keybindings config";
        self.owner
            .take()
            .map_err(|error| self.error(failed, "ServerAlreadyRunningError", error.to_string()))?;
        atomic_file::write(&self.path, &format!("{}\n", pretty(&entries.into())))
            .map_err(|error| self.error(failed, "PlatformError", error.to_string()))
    }

    /// `server.upsertKeybinding`.
    pub fn upsert(&self, input: &Value) -> Result<Arc<Keybindings>, KeybindingsError> {
        let _changing = self.changing();
        let entries = self.entries()?;
        let rule = named(input);
        let replaced = input
            .get("replace")
            .filter(|replaced| !replaced.is_null())
            .map(named);
        let is_replaced = |entry: &Value| {
            replaced
                .as_ref()
                .is_some_and(|replaced| is_same(entry, replaced))
        };
        // A saved rule overrides every inherited default for its command, so
        // the first one saved brings its siblings along.
        let mut siblings = Vec::new();
        let saved = || entries.iter().filter_map(|entry| entry.rule.as_ref());
        if !saved().any(|entry| entry["command"] == rule["command"]) && compile(&rule).is_some() {
            let visible = from_rules(saved().filter_map(compile).collect(), vec![]).rules;
            siblings = RULES.defaults.clone();
            siblings.retain(|entry| {
                entry["command"] == rule["command"]
                    && !is_replaced(entry)
                    && !is_same(entry, &rule)
                    && compile(entry).is_some_and(|entry| visible.contains(&entry))
            });
        }
        let mut retained: Vec<Value> = entries
            .iter()
            .filter(|entry| {
                let known = entry.rule.as_ref();
                known.is_none_or(|entry| !is_replaced(entry) && !is_same(entry, &rule))
            })
            .map(|entry| entry.raw.clone())
            .collect();
        let slots = MAX_KEYBINDINGS - 1;
        if !siblings.is_empty() && retained.len() + siblings.len() > slots {
            return Err(KeybindingsError {
                path: self.path.to_string_lossy().into_owned(),
                detail: "Not enough room to save this shortcut and its inherited shortcuts.",
                cause: None,
            });
        }
        retained = super::last(retained, slots);
        siblings.extend(retained);
        siblings.push(rule);
        self.write(siblings)?;
        Ok(self.reload(false))
    }

    /// `server.removeKeybinding`.
    pub fn remove(&self, input: &Value) -> Result<Arc<Keybindings>, KeybindingsError> {
        let _changing = self.changing();
        let target = named(input);
        let mut entries = self.entries()?;
        entries.retain(|entry| {
            entry
                .rule
                .as_ref()
                .is_none_or(|rule| !is_same(rule, &target))
        });
        self.write(entries.into_iter().map(|entry| entry.raw).collect())?;
        Ok(self.reload(false))
    }

    /// Writes the defaults into a new file, and those added since into an older
    /// one, where they would not take a shortcut the user gave away.
    fn add_new_defaults(&self) -> Result<(), KeybindingsError> {
        let _changing = self.changing();
        let marker = self.path.with_file_name("keybindings-migrations");
        let applied = std::fs::read_to_string(&marker).unwrap_or_default();
        let mut applied: Vec<&str> = applied.split('\n').filter(|id| !id.is_empty()).collect();
        let mut seen = HashSet::new();
        applied.retain(|id| seen.insert(*id));
        let record = |settled: &[&Value]| {
            let mut ids = applied.clone();
            for late in settled {
                if !ids.contains(&text(late, "id")) {
                    ids.push(text(late, "id"));
                }
            }
            atomic_file::write(&marker, &format!("{}\n", ids.join("\n"))).map_err(|error| {
                let detail = "failed to record keybinding migrations";
                self.error(detail, "PlatformError", error.to_string())
            })
        };
        let late = || RULES.late.iter();
        let pending: Vec<&Value> = late()
            .filter(|late| !applied.contains(&text(late, "id")))
            .collect();
        if !self.path.exists() {
            self.write(RULES.defaults.clone())?;
            if !pending.is_empty() {
                record(&late().collect::<Vec<_>>())?;
            }
            self.current().take();
            return Ok(());
        }
        let entries = self.entries().unwrap_or_default();
        let saved: Option<Vec<&Value>> = entries.iter().map(|entry| entry.rule.as_ref()).collect();
        let Some(saved) = saved.filter(|_| self.read().issues.is_empty()) else {
            eprintln!("keybindings.json has issues, so new default shortcuts are not added");
            return Ok(());
        };
        let mut missing: Vec<&Value> = RULES
            .defaults
            .iter()
            .filter(|default| {
                !saved.iter().any(|entry| {
                    entry["command"] == default["command"]
                        || has_same_shortcut_and_context(entry, default)
                })
            })
            .collect();
        let matched = pending.iter().copied().filter(|late| {
            let stock = &late["match"];
            saved.iter().any(|entry| is_same(entry, stock))
                && !(late["onlyStock"] == true
                    && saved.iter().any(|entry| {
                        entry["command"] == stock["command"] && !is_same(entry, stock)
                    }))
        });
        let matched: Vec<&Value> = matched.collect();
        for add in matched.iter().filter_map(|late| late.get("add")) {
            let mut turned_off = add.clone();
            turned_off["when"] = "false".into();
            let taken = |entry: &&Value| {
                has_same_shortcut_and_context(entry, add) || is_same(entry, &turned_off)
            };
            if !saved.iter().any(taken) {
                missing.push(add);
            }
        }
        let slots = MAX_KEYBINDINGS.saturating_sub(saved.len());
        let skipped = missing.split_off(slots.min(missing.len()));
        // A later default is one of the defaults, so it can be left out as either.
        let is_in = |list: &[&Value], add: &Value| list.contains(&add);
        let replacements: Vec<&Value> = matched
            .iter()
            .copied()
            .filter(|late| late.get("replaceWith").is_some())
            .filter(|late| late.get("add").is_none_or(|add| is_in(&missing, add)))
            .collect();
        if !missing.is_empty() || !replacements.is_empty() {
            // Before the user's own, so that those win where conditions overlap.
            let mut next: Vec<Value> = missing.iter().map(|default| (*default).clone()).collect();
            next.extend(entries.iter().zip(&saved).map(|(entry, rule)| {
                let replaced = replacements
                    .iter()
                    .find(|late| is_same(rule, &late["match"]));
                replaced
                    .map_or(&entry.raw, |late| &late["replaceWith"])
                    .clone()
            }));
            self.write(next)?;
            self.reload(true);
        }
        let settled = pending
            .iter()
            .copied()
            .filter(|late| late.get("add").is_none_or(|add| !is_in(&skipped, add)));
        let settled: Vec<&Value> = settled.collect();
        match settled.is_empty() {
            true => Ok(()),
            false => record(&settled),
        }
    }

    /// Adds new defaults to the file, then follows it for as long as the
    /// server runs.
    pub fn start(self: &Arc<Self>) -> impl Future<Output = ()> + Send + use<> {
        let seen = watch::look(&self.path);
        self.get();
        // Another server's folder is only read.
        if self.owner.take().is_ok()
            && let Err(error) = self.add_new_defaults()
        {
            eprintln!("{}: {:?}", error.detail, error.cause);
        }
        let store = self.clone();
        let changed = move || {
            let _changing = store.changing();
            store.reload(true);
        };
        watch::forever(self.path.clone(), seen, Arc::new(changed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(home: &Path) -> KeybindingsStore {
        KeybindingsStore::new(home, Arc::new(Ownership::of(home)))
    }

    fn saved(store: &KeybindingsStore) -> Vec<Value> {
        serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap()
    }

    #[test]
    fn the_first_rule_of_a_command_brings_its_defaults_along() {
        let home = tempfile::tempdir().unwrap();
        let store = store(home.path());
        let siblings = |command: &str| {
            let defaults = RULES.defaults.iter();
            defaults.filter(|rule| rule["command"] == command).count()
        };
        let rule = json!({ "key": "mod+9", "command": "sidebar.toggle" });
        store.upsert(&rule).unwrap();
        let first = saved(&store);
        assert_eq!(first.len(), siblings("sidebar.toggle") + 1);
        assert_eq!(first.last(), Some(&rule));

        // The same rule in other words takes the place of the first.
        let again = json!({ "key": " mod+9 ", "command": "sidebar.toggle", "replace": null });
        store.upsert(&again).unwrap();
        assert_eq!(saved(&store).len(), first.len());
        store.remove(&rule).unwrap();
        assert_eq!(saved(&store).len(), first.len() - 1);
    }

    #[test]
    fn what_cannot_be_read_stays_in_the_file() {
        let home = tempfile::tempdir().unwrap();
        let store = store(home.path());
        let unknown = json!({ "key": "mod+1", "command": "from.the.future", "extra": 1 });
        std::fs::write(store.path(), json!([unknown, 5]).to_string()).unwrap();
        let rule = json!({ "key": "mod+r", "command": "script.build.run" });
        store.upsert(&rule).unwrap();
        assert_eq!(saved(&store), [unknown, json!(5), rule]);

        std::fs::write(store.path(), "{}").unwrap();
        assert!(
            store
                .upsert(&json!({ "key": "a", "command": "x" }))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{}");
    }

    #[test]
    fn a_new_file_holds_every_default_and_settles_the_later_ones() {
        let home = tempfile::tempdir().unwrap();
        let store = store(home.path());
        store.add_new_defaults().unwrap();
        assert_eq!(saved(&store), RULES.defaults);
        let marker = home.path().join("keybindings-migrations");
        let settled = std::fs::read_to_string(marker).unwrap();
        assert_eq!(settled.lines().count(), RULES.late.len());
    }
}
