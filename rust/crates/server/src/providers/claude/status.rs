//! What an instance of Claude reports: whether its program is there, who is
//! signed in, which models it has and how much of a plan is used.

use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::time::timeout;

use super::catalog::{self, Catalog};
use super::cli::Cli;
use super::{DATA, Setup};
use crate::auth::{from_iso, now_millis, to_iso};
use crate::contract_data::js_trim;

const VERSION_LIMIT: Duration = Duration::from_secs(20);
const PROBE_LIMIT: Duration = Duration::from_secs(25);
const USAGE_LIMIT: Duration = Duration::from_secs(4);
const MISSING: &str = "Error: claude native binary not installed.";

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bv?([0-9]+\.[0-9]+\.[0-9]+)\b").expect("a valid pattern"));

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// What running the program for its version showed.
#[derive(Clone, Debug)]
pub enum Version {
    Missing,
    CannotRun,
    TooSlow,
    /// It ended badly; whether because its real program is not there.
    Failed {
        lacks_program: bool,
    },
    Found(Option<String>),
}

/// What the program says of itself, its account and its settings.
#[derive(Clone, Debug, Default)]
pub struct Said {
    account: Value,
    commands: Vec<Value>,
    pub models: Value,
    /// `None` when it did not tell, with the time it was asked.
    usage: Option<(Value, String)>,
    /// The settings of each place they come from.
    settings: Vec<Value>,
    base_url: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum Silence {
    TooSlow,
    Failed,
}

pub async fn version(setup: &Setup, cwd: &Path) -> Version {
    if !setup.is_installed() {
        return Version::Missing;
    }
    let mut command = Command::new(&setup.program);
    setup.dress(&mut command);
    command
        .arg("--version")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = match timeout(VERSION_LIMIT, command.output()).await {
        Err(_) => return Version::TooSlow,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return Version::Missing,
        Ok(Err(_)) => return Version::CannotRun,
        Ok(Ok(output)) => output,
    };
    let read = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (said, complaint) = (read(&output.stdout), read(&output.stderr));
    if !output.status.success() {
        let lacks_program = complaint.lines().next() == Some(MISSING);
        return Version::Failed { lacks_program };
    }
    let both = format!("{said}\n{complaint}");
    Version::Found(VERSION.captures(&both).map(|found| found[1].to_owned()))
}

/// The arguments and the environment of a run that is only asked about itself.
fn probe_args() -> Vec<String> {
    let args = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--setting-sources=user,project,local",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--settings",
        r#"{"disableAllHooks":true}"#,
    ];
    let forbids_strict = Path::new(managed_mcp()).exists();
    let args = args.into_iter();
    args.filter(|arg| !(forbids_strict && *arg == "--strict-mcp-config"))
        .map(str::to_owned)
        .collect()
}

/// A computer whose owner decides over MCP servers forbids strict mode.
fn managed_mcp() -> &'static str {
    match cfg!(target_os = "macos") {
        true => "/Library/Application Support/ClaudeCode/managed-mcp.json",
        false => "/etc/claude-code/managed-mcp.json",
    }
}

/// Starts the program without asking it anything that costs, and reads what it
/// tells of itself. `in_full` is whether its settings are wanted too.
pub async fn probe(setup: &Setup, cwd: &Path, in_full: bool) -> Result<Said, Silence> {
    let env = [
        ("ENABLE_CLAUDEAI_MCP_SERVERS", "false".to_owned()),
        ("CLAUDE_CODE_AUTO_CONNECT_IDE", "0".to_owned()),
        ("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1".to_owned()),
        ("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1".to_owned()),
    ];
    let started = Cli::start(setup, &probe_args(), &env, cwd);
    let (cli, _heard) = started.map_err(|_| Silence::Failed)?;
    let hello = json!({ "subtype": "initialize", "systemPrompt": [""] });
    let hello = match timeout(PROBE_LIMIT, cli.call(hello)).await {
        Err(_) => return Err(Silence::TooSlow),
        Ok(Err(_)) => return Err(Silence::Failed),
        Ok(Ok(hello)) => hello,
    };
    let asked_at = to_iso(now_millis());
    let usage = cli.call_within(
        USAGE_LIMIT,
        json!({ "subtype": "get_usage", "skip_behaviors": true }),
    );
    let settings = async {
        match in_full {
            true => cli
                .call_within(USAGE_LIMIT, json!({ "subtype": "get_settings" }))
                .await
                .ok(),
            false => None,
        }
    };
    let (usage, settings) = tokio::join!(usage, settings);
    Ok(Said::read(
        &hello,
        usage.ok().map(|usage| (usage, asked_at)),
        &settings.unwrap_or_default(),
    ))
}

impl Said {
    fn read(hello: &Value, usage: Option<(Value, String)>, settings: &Value) -> Self {
        let commands = list(&hello["commands"]).filter_map(|command| {
            let field = |name: &str| {
                command[name]
                    .as_str()
                    .map(js_trim)
                    .filter(|t| !t.is_empty())
            };
            let mut read = json!({ "name": field("name")? });
            if let Some(description) = field("description") {
                read["description"] = description.into();
            }
            if let Some(hint) = field("argumentHint") {
                read["input"] = json!({ "hint": hint });
            }
            Some(read)
        });
        let sources = match settings["sources"].as_array() {
            Some(sources) => sources
                .iter()
                .map(|source| source["settings"].clone())
                .collect(),
            None => vec![settings["effective"].clone()],
        };
        let base_url = settings["effective"]["env"]["ANTHROPIC_BASE_URL"].as_str();
        Self {
            account: hello["account"].clone(),
            commands: commands.collect(),
            models: hello["models"].clone(),
            usage,
            settings: sources,
            base_url: base_url.map(str::to_owned),
        }
    }

    /// The same without the usage, which grows old.
    pub fn without_usage(mut self) -> Self {
        self.usage = None;
        self
    }

    pub fn has_usage(&self) -> bool {
        self.usage.is_some()
    }

    fn is_signed_in(&self) -> bool {
        let field = |name: &str| text(&self.account[name]);
        field("apiProvider").is_some_and(|provider| provider != "firstParty")
            || field("tokenSource") != Some("none")
            || self.has_key()
            || field("email").is_some()
            || field("subscriptionType").is_some()
    }

    fn has_key(&self) -> bool {
        text(&self.account["apiKeySource"]).is_some_and(|source| source != "none")
    }

    /// How it is signed in: a kind and its name.
    fn sign_in(&self, endpoint: Option<&url::Url>) -> Option<Value> {
        let provider = text(&self.account["apiProvider"]).filter(|name| *name != "firstParty");
        match provider {
            Some("gateway") if endpoint.is_some() => {}
            Some("bedrock") => {
                return Some(json!({ "type": "bedrock", "label": "Amazon Bedrock" }));
            }
            Some(_) => return Some(json!({ "type": "cloudProvider", "label": "Cloud provider" })),
            None => {}
        }
        if let Some(endpoint) = endpoint {
            return Some(json!({
                "type": "customEndpoint",
                "label": "Custom API endpoint",
                "endpoint": endpoint.origin().ascii_serialization(),
            }));
        }
        let method = text(&self.account["tokenSource"])
            .map(plain)
            .unwrap_or_default();
        let is_key = ["apikey", "anthropicapikey", "anthropicauthtoken"].contains(&method.as_str());
        if is_key || self.has_key() {
            return Some(json!({ "type": "apiKey", "label": "Claude API Key" }));
        }
        let plan = text(&self.account["subscriptionType"])?;
        Some(json!({ "type": plan, "label": plan_label(plan) }))
    }
}

/// Lower case, without blanks, dashes and underscores.
fn plain(text: &str) -> String {
    let parts = text.split(|c: char| c.is_whitespace() || c == '_' || c == '-');
    parts.collect::<String>().to_lowercase()
}

fn titled(text: &str) -> String {
    let parts = text.split(|c: char| c.is_whitespace() || c == '_' || c == '-');
    let words = parts.filter(|part| !part.is_empty()).map(|part| {
        let mut letters = part.chars();
        let first = letters.next().into_iter().flat_map(char::to_uppercase);
        first
            .chain(letters.as_str().to_lowercase().chars())
            .collect()
    });
    words.collect::<Vec<String>>().join(" ")
}

fn plan_label(plan: &str) -> String {
    let short = plain(plan);
    let short = short
        .strip_prefix("claude")
        .and_then(|rest| rest.strip_suffix("subscription"))
        .unwrap_or(&short);
    let name = match short {
        "max" | "max5x" | "maxplan" | "max5" => "Max".to_owned(),
        "max20x" | "max20" => "Ultra".to_owned(),
        "enterprise" => "Enterprise".to_owned(),
        "team" => "Team".to_owned(),
        "pro" => "Pro".to_owned(),
        "free" => "Free".to_owned(),
        _ => titled(plan),
    };
    let known = plain(&name);
    match (known.starts_with("claude"), known.ends_with("subscription")) {
        (true, true) => name,
        (true, false) => format!("{name} Subscription"),
        (false, true) => format!("Claude {name}"),
        (false, false) => format!("Claude {name} Subscription"),
    }
}

/// How much of a plan is used, from the program's own words.
fn limits(usage: Option<&(Value, String)>, checked_at: &str) -> Value {
    let none = |at: &str, reason: &str| json!({ "checkedAt": at, "windows": [], "unavailable": { "reason": reason } });
    let Some((usage, at)) = usage else {
        return none(checked_at, "probeFailed");
    };
    let limits = &usage["rate_limits"];
    if usage["rate_limits_available"] != true {
        return none(at, "unsupported");
    }
    if limits.is_null() {
        return none(at, "probeFailed");
    }
    let mut windows: Vec<(u8, Value)> = Vec::new();
    for (id, order, kind, label, minutes) in [
        ("five_hour", 0, "session", "Session", 5 * 60),
        ("seven_day", 1, "weekly", "Weekly", 7 * 24 * 60),
    ] {
        if let Some(used) = limits[id]["utilization"].as_f64() {
            let resets = &limits[id]["resets_at"];
            windows.push((order, window(id, kind, label, used, resets, Some(minutes))));
        }
    }
    for entry in list(&limits["model_scoped"]) {
        let (Some(name), Some(used)) = (
            entry["display_name"].as_str(),
            entry["utilization"].as_f64(),
        ) else {
            continue;
        };
        let id = format!("seven_day_{}", token(name));
        let resets = &entry["resets_at"];
        windows.push((
            1,
            window(&id, "weekly", name, used, resets, Some(7 * 24 * 60)),
        ));
    }
    if let Some(used) = spent(limits) {
        let window = window(
            "monthly_spend",
            "monthly",
            "Monthly spend",
            used,
            &Value::Null,
            None,
        );
        windows.push((2, window));
    }
    windows.sort_by(|(order, one), (other_order, other)| {
        let id = |window: &Value| window["id"].as_str().unwrap_or_default().to_owned();
        order
            .cmp(other_order)
            .then_with(|| crate::vcs::compare_names(&id(one), &id(other)))
    });
    let windows: Vec<Value> = windows.into_iter().map(|(_, window)| window).collect();
    let mut shown = json!({ "checkedAt": at, "windows": windows });
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] == true && extra["monthly_limit"].as_f64() == Some(0.0) {
        shown["zeroSpendCap"] = true.into();
    }
    shown
}

/// A name in the letters an id may have.
fn token(name: &str) -> String {
    let mut token = String::new();
    for letter in name.to_lowercase().chars() {
        match letter.is_ascii_lowercase() || letter.is_ascii_digit() {
            true => token.push(letter),
            false if token.ends_with('_') => {}
            false => token.push('_'),
        }
    }
    token
}

/// A number as JavaScript writes it: whole ones without a fraction.
fn number(value: f64) -> Value {
    match value.fract() == 0.0 {
        true => (value as i64).into(),
        false => value.into(),
    }
}

fn window(
    id: &str,
    kind: &str,
    label: &str,
    used: f64,
    resets: &Value,
    minutes: Option<u32>,
) -> Value {
    let mut window = json!({
        "id": id,
        "kind": kind,
        "label": label,
        "usedPercent": number(used.clamp(0.0, 100.0)),
    });
    if let Some(at) = text(resets).and_then(from_iso) {
        window["resetsAt"] = to_iso(at).into();
    }
    if let Some(minutes) = minutes {
        window["windowDurationMins"] = minutes.into();
    }
    window
}

fn spent(limits: &Value) -> Option<f64> {
    let percent = |used: &Value, limit: &Value| {
        let (used, limit) = (used.as_f64()?, limit.as_f64()?);
        (used >= 0.0 && limit > 0.0).then(|| used / limit * 100.0)
    };
    let spend = &limits["spend"];
    let (used, limit) = (&spend["used"], &spend["limit"]);
    let currency = |money: &Value| {
        text(&money["currency"])
            .map(js_trim)
            .unwrap_or("")
            .to_owned()
    };
    let is_comparable = spend["enabled"] == true
        && !currency(used).is_empty()
        && currency(used) == currency(limit)
        && used["exponent"].is_u64()
        && used["exponent"] == limit["exponent"];
    if is_comparable && let Some(percent) = percent(&used["amount_minor"], &limit["amount_minor"]) {
        return Some(percent);
    }
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] != true {
        return None;
    }
    percent(&extra["used_credits"], &extra["monthly_limit"])
        .or_else(|| extra["utilization"].as_f64())
        .filter(|percent| *percent >= 0.0)
}

fn commands(said: Option<&Said>) -> Value {
    let mut commands: Vec<Value> = vec![DATA["compactCommand"].clone()];
    for command in said.into_iter().flat_map(|said| &said.commands) {
        let name = |command: &Value| text(&command["name"]).unwrap_or_default().to_lowercase();
        let known = commands
            .iter_mut()
            .find(|known| name(known) == name(command));
        let Some(known) = known else {
            commands.push(command.clone());
            continue;
        };
        let mut whole = json!({ "name": known["name"] });
        for field in ["description", "input"] {
            if let Some(value) = known.get(field).or_else(|| command.get(field)) {
                whole[field] = value.clone();
            }
        }
        *known = whole;
    }
    commands.into()
}

/// How well an installed version works with this program.
fn compatibility(version: Option<&str>) -> Value {
    let policy = &DATA["compatibility"];
    let status = version.and_then(|version| {
        let fits = |range: &&Value| {
            catalog::is_in_range(version, range["range"].as_str().unwrap_or_default())
        };
        let found = list(&policy["ranges"]).find(fits)?;
        found["status"].as_str()
    });
    let message = match status {
        Some("broken") => {
            "This provider version is known to be incompatible with this T3 Code release."
        }
        Some("unsupported") => {
            "This provider version is outside the supported range for this T3 Code release."
        }
        Some("graceful") => {
            "This provider version has limited compatibility with this T3 Code release."
        }
        _ => "",
    };
    let named = |name: &str| text(&policy[name]);
    let wanted = named("recommendedVersion").or(named("recommendedRange"));
    let message = match (message, wanted) {
        ("", _) => Value::Null,
        (message, Some(wanted)) => format!("{message} Use {wanted}.").into(),
        (message, None) => message.into(),
    };
    json!({
        "status": status.unwrap_or("unknown"),
        "message": message,
        "recommendedVersion": policy.get("recommendedVersion"),
        "recommendedRange": policy.get("recommendedRange"),
    })
}

/// The report while nothing is known yet.
pub fn pending(base: &Value, setup: &Setup) -> Value {
    let catalog = Catalog::new(&Value::Null);
    let models = catalog::with_custom(catalog.models(), &setup.custom_models);
    let message = "Claude provider status has not been checked in this session yet.";
    let fields = json!({
        "installed": false,
        "version": null,
        "status": "warning",
        "auth": { "status": "unknown" },
        "message": message,
        "models": models,
        "slashCommands": [],
        "skills": [],
    });
    on(base, fields)
}

/// The fields of a report that is off, with those of one that is on.
fn on(base: &Value, fields: Value) -> Value {
    let mut report = Map::new();
    let kept = [
        "instanceId",
        "driver",
        "displayName",
        "continuation",
        "showInteractionModeToggle",
        "reportsContextWindow",
        "investigatesCheckout",
    ];
    for name in kept {
        if let Some(value) = base.get(name) {
            report.insert(name.into(), value.clone());
        }
    }
    // Signing in and installing are not done from here.
    let setup = json!({ "canAuthenticate": false, "canInstall": false });
    report.insert("setup".into(), setup);
    report.insert("enabled".into(), true.into());
    let Value::Object(fields) = fields else {
        return report.into();
    };
    for (name, value) in fields {
        if name == "message" && report.get("checkedAt").is_none() {
            report.insert("checkedAt".into(), base["checkedAt"].clone());
        }
        if name == "models" && report.get("checkedAt").is_none() {
            report.insert("checkedAt".into(), base["checkedAt"].clone());
        }
        report.insert(name, value);
    }
    let version = report["version"].clone();
    let advice = json!({
        "status": "unknown",
        "currentVersion": version,
        "latestVersion": null,
        "updateCommand": null,
        "canUpdate": false,
        "canInstallVersion": false,
        "checkedAt": base["checkedAt"],
        "message": null,
    });
    report.insert("versionAdvisory".into(), advice);
    if report["installed"] == true {
        let advice = compatibility(version.as_str());
        report.insert("compatibilityAdvisory".into(), advice);
    }
    report.into()
}

/// The report of an instance that is switched on, from what a check of it
/// found. `said` is `None` for one that was not asked.
pub fn report(
    base: &Value,
    setup: &Setup,
    cwd: &str,
    version: &Version,
    said: Option<&Result<Said, Silence>>,
) -> Value {
    let catalog = Catalog::new(&Value::Null);
    let Version::Found(version) = version else {
        let message = match version {
            Version::Missing => "Claude Agent CLI (`claude`) was not found on PATH.".to_owned(),
            Version::CannotRun => "Failed to execute Claude Agent CLI health check.".to_owned(),
            Version::TooSlow => {
                "Claude Agent CLI is installed but failed to run. Timed out while running command."
                    .to_owned()
            }
            _ => match version {
                Version::Failed {
                    lacks_program: true,
                } => format!(
                    "{MISSING} Reinstall Claude Code with optional dependencies and install scripts enabled."
                ),
                _ => "Claude Agent CLI is installed but failed to run.".to_owned(),
            },
        };
        let models = catalog::with_custom(catalog.models(), &setup.custom_models);
        let fields = json!({
            "installed": !matches!(version, Version::Missing),
            "version": null,
            "status": "error",
            "auth": { "status": "unknown" },
            "message": message,
            "models": models,
            "slashCommands": [],
            "skills": [],
        });
        return on(base, fields);
    };
    let version = version.as_deref();
    let (waiting, upgrade) = catalog.out_of_reach(version);
    let heard = said.and_then(|said| said.as_ref().ok());
    let none = Value::Null;
    let reported = catalog.reported(
        &setup.custom_models,
        heard.map_or(&none, |said| &said.models),
    );
    let mut models = catalog.for_version(version);
    models.extend(reported.models);
    let mut models = catalog::with_custom(models, &setup.custom_models);
    catalog.capped(&mut models, heard.map_or(&[], |said| &said.settings));
    let mut fields = json!({ "installed": true, "version": version });
    let mut tell = |status: &str, auth: Value, message: Option<String>| {
        fields["status"] = status.into();
        fields["auth"] = auth;
        if let Some(message) = message {
            fields["message"] = message.into();
        }
    };
    let (mut usage, mut is_incomplete) = (None, false);
    let base_url = heard.and_then(|said| {
        said.base_url
            .clone()
            .or_else(|| setup.user_variable("ANTHROPIC_BASE_URL"))
            .or_else(|| setup.variable("ANTHROPIC_BASE_URL"))
    });
    let endpoint = base_url
        .and_then(|url| url::Url::parse(js_trim(&url)).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .filter(|url| {
            url.host_str()
                .is_some_and(|host| host != "api.anthropic.com")
        });
    match heard {
        None => {
            let message = match said {
                Some(Err(Silence::TooSlow)) => format!(
                    "Timed out after {}s while checking Claude account status.",
                    PROBE_LIMIT.as_secs()
                ),
                Some(_) => "Claude Agent CLI failed while checking account status.".to_owned(),
                None => "Could not verify Claude authentication status from initialization result."
                    .to_owned(),
            };
            tell("warning", json!({ "status": "unknown" }), Some(message));
        }
        Some(said) if endpoint.is_none() && !said.is_signed_in() => {
            let message = match setup.named_config_dir() {
                None => "Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again.".to_owned(),
                Some(folder) => signed_out(&folder, cwd),
            };
            tell(
                "error",
                json!({ "status": "unauthenticated" }),
                Some(message),
            );
        }
        Some(said) => {
            let mut auth = json!({ "status": "authenticated" });
            let sign_in = said.sign_in(endpoint.as_ref());
            for name in ["type", "label"] {
                if let Some(value) = sign_in.as_ref().and_then(|sign_in| sign_in.get(name)) {
                    auth[name] = value.clone();
                }
            }
            if let Some(email) = text(&said.account["email"]) {
                auth["email"] = email.into();
            }
            if let Some(endpoint) = sign_in.as_ref().and_then(|sign_in| sign_in.get("endpoint")) {
                auth["endpoint"] = endpoint.clone();
            }
            tell("ready", auth, upgrade);
            let checked_at = base["checkedAt"].as_str().unwrap_or_default();
            usage = Some(limits(said.usage.as_ref(), checked_at));
            is_incomplete = endpoint.is_some() && !reported.has_others;
        }
    }
    fields["models"] = models.into();
    if is_incomplete {
        fields["modelsIncomplete"] = true.into();
    }
    if !waiting.is_empty() {
        fields["updateRequiredModels"] = waiting.into();
    }
    fields["slashCommands"] = commands(heard);
    fields["skills"] = json!([]);
    if let Some(usage) = usage {
        fields["usageLimits"] = usage;
    }
    on(base, fields)
}

/// The usage alone, as a report shows it.
pub fn usage(said: &Result<Said, Silence>) -> Value {
    let said = said.as_ref().ok().and_then(|said| said.usage.as_ref());
    limits(said, &to_iso(now_millis()))
}

/// Why nobody is signed in, and how to change that.
pub fn signed_out(folder: &str, cwd: &str) -> String {
    let (folder, cwd) = (Value::from(folder), Value::from(cwd));
    format!(
        "Claude could not authenticate. Sign in to Claude Code in this provider's settings, or run `claude auth login` on this environment's machine from {cwd}, with CLAUDE_CONFIG_DIR set to {folder}, then start a new thread. For API-key authentication, check this instance's configured credentials."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(input: &Value) -> Option<Result<Said, Silence>> {
        if input["unanswered"] == true {
            return Some(Err(Silence::Failed));
        }
        let given = input.get("said")?;
        let sources = list(&given["effortCapSources"]).map(|source| {
            let models = source["modelMaxEffortLevels"]
                .as_object()
                .into_iter()
                .flatten();
            let models: Map<String, Value> = models
                .map(|(name, level)| (name.clone(), json!({ "maxEffortLevel": level })))
                .collect();
            json!({ "maxEffortLevel": source["maxEffortLevel"], "modelSettings": models })
        });
        Some(Ok(Said {
            account: given.clone(),
            commands: list(&given["slashCommands"]).cloned().collect(),
            models: given["models"].clone(),
            usage: given
                .get("usage")
                .map(|usage| (usage.clone(), "$now".to_owned())),
            settings: sources.collect(),
            base_url: given["settingsBaseUrl"].as_str().map(str::to_owned),
        }))
    }

    #[test]
    fn reports_say_what_the_original_says() {
        let cases: Value = serde_json::from_str(contract::CLAUDE_CASES_JSON).expect("json");
        let cases = cases["status"].as_array().expect("cases");
        assert!(cases.len() > 10);
        let mut base = super::super::super::snapshot::PROVIDERS["off"]["claudeAgent"].clone();
        for field in ["continuation", "investigatesCheckout"] {
            base.as_object_mut().expect("a report").shift_remove(field);
        }
        for case in cases {
            let input = &case["input"];
            let instance = json!({ "config": {
                "homePath": "/home/claude",
                "customModels": input["settings"]["customModels"],
            } });
            let version = match input["broken"].as_str() {
                Some("missing") => Version::Missing,
                Some(_) => Version::Failed {
                    lacks_program: false,
                },
                None => Version::Found(Some(
                    input["version"].as_str().unwrap_or("2.1.358").to_owned(),
                )),
            };
            let answer = said(input);
            let mut report = report(&base, &Setup::of(&instance), "/", &version, answer.as_ref());
            let fields = report.as_object_mut().expect("a report");
            fields.shift_remove("versionAdvisory");
            fields.shift_remove("compatibilityAdvisory");
            let expected = case["snapshot"].as_object().expect("a report");
            let fields = report.as_object().expect("a report");
            let names = |fields: &Map<String, Value>| fields.keys().cloned().collect::<Vec<_>>();
            assert_eq!(names(fields), names(expected), "{input}");
            for (name, value) in expected {
                let (found, value) = (fields[name].to_string(), value.to_string());
                assert_eq!(found, value, "{name} of {input}");
            }
        }
    }
}
