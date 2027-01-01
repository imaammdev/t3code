use std::sync::LazyLock;

use serde_json::{Value, json};

use super::probe::{ProbeFailure, read};
use super::snapshot::{Checked, Instance, Kind, merge};
use super::{agent::Launch, instances, wire};
use crate::settings::Settings;

static CASES: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::PROVIDER_CASES_JSON).expect("contract data"));

fn instance(id: &str, config: &Value) -> Instance {
    Instance {
        id: id.into(),
        config: config.clone(),
    }
}

/// The account folder depends on the machine, so the cases leave it out.
fn without_home(mut report: Value) -> String {
    let key = report["continuation"]["groupKey"].as_str().unwrap_or("");
    if let Some((driver, _)) = key.split_once(":home:") {
        report["continuation"]["groupKey"] = format!("{driver}:home:$home").into();
    }
    report.to_string()
}

#[test]
fn an_instance_that_is_off_or_unknown_reports_what_the_original_does() {
    for group in ["dressed", "unknown"] {
        let configs = CASES[group]["instances"].as_object().unwrap();
        for (id, config) in configs {
            let report = instance(id, config).at_rest("$now");
            let expected = CASES[group]["snapshots"][id].to_string();
            assert_eq!(without_home(report), expected, "{group} {id}");
        }
    }
}

fn replay(custom_models: &Value) -> Instance {
    let config = json!({
        "driver": "acpRegistry",
        "displayName": "Replay (dev)",
        "config": {
            "source": "local",
            "commandPath": "/bin/sh",
            "commandArgs": ["/x/dev-replay-agent.ts"],
            "customModels": custom_models,
        },
    });
    instance("devReplay", &config)
}

#[test]
fn a_checked_agent_reports_what_the_original_does() {
    let local = &CASES["local"];
    let checked = |agent| replay(&json!([])).checked("$now", agent).to_string();
    assert_eq!(checked(Checked::Missing), local["missing"].to_string());
    for (name, failure) in [
        ("noSession", ProbeFailure::NoSession),
        ("noSignIn", ProbeFailure::NoSignIn),
    ] {
        let expected = local[name].to_string();
        assert_eq!(checked(Checked::Failed(failure)), expected, "{name}");
    }
    for case in local["probed"].as_array().unwrap() {
        let probed = read(&case["agent"]["initialized"], &case["agent"]["session"]);
        let report = replay(&case["customModels"]).checked("$now", Checked::Answered(probed));
        assert_eq!(report.to_string(), case["snapshot"].to_string());
    }
}

#[test]
fn only_the_replay_agent_runs_and_others_that_are_on_are_not_judged() {
    let named = replay(&json!([]));
    assert!(matches!(named.kind(), Kind::Replay(launch) if launch.is_runnable()));
    let mut other = named.clone();
    other.config["config"]["commandArgs"] = json!(["agent.js"]);
    assert_eq!(other.kind(), Kind::NotPorted);
    let on = |driver: &str| instance("a", &json!({ "driver": driver, "enabled": true })).kind();
    assert_eq!(on("codex"), Kind::NotPorted);
    assert_eq!(on("nobody"), Kind::Unknown);
    let absent = Launch {
        command: "no-such-program-anywhere".into(),
        args: vec![],
        env: vec![],
    };
    assert!(!absent.is_runnable());
}

#[test]
fn a_project_can_turn_on_what_is_off_elsewhere() {
    let settings = Settings::of_file(
        r#"{"providerInstances": {"pi": {"driver": "pi", "enabled": false}},
            "projectSettingsOverrides": {"p": {"providerInstances": {"pi": {"enabled": true}}}}}"#,
    );
    let found = instances(&settings);
    let pi = found.iter().find(|instance| instance.id == "pi").unwrap();
    assert_eq!(pi.kind(), Kind::NotPorted);
    assert!(found.iter().any(|instance| instance.id == "codex"));
    assert!(!found.iter().any(|instance| instance.id == "acpRegistry"));
}

#[test]
fn a_check_under_way_keeps_the_models_known_before() {
    let agent = &CASES["local"]["probed"][0]["agent"];
    let known = read(&agent["initialized"], &agent["session"]);
    let full = replay(&json!([])).checked("1", Checked::Answered(known));
    let found = replay(&json!([])).checked("2", Checked::Found(None));
    let slugs = |report: &Value| {
        let models = report["models"].as_array().unwrap().clone();
        models
            .iter()
            .map(|model| model["slug"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let merged = merge(Some(&full), found);
    assert_eq!(slugs(&merged), ["default", "a", "b"]);
    assert_eq!(slugs(&merge(Some(&merged), full)), ["a", "b"]);
}

#[test]
fn a_client_is_sent_what_it_lacks_in_the_form_it_asked_for() {
    let option = json!([{ "id": "effort" }]);
    let model =
        |slug: &str| json!({ "slug": slug, "capabilities": { "optionDescriptors": option } });
    let held = vec![json!({
        "instanceId": "a", "checkedAt": "2026-01-01T00:00:00.000Z",
        "models": [model("x"), model("y")], "slashCommands": [], "skills": [],
    })];
    let mut later = held.clone();
    later[0]["checkedAt"] = "2026-01-01T00:01:00.000Z".into();
    let web = json!({ "providerStatusDeltas": true, "checkStampDeltas": true });
    let (news, holds) = wire::change(&held, &later, &web);
    assert!(holds);
    assert_eq!(
        news.unwrap()["payload"],
        json!({ "providers": [{ "instanceId": "a", "checkedAt": "2026-01-01T00:01:00.000Z" }] })
    );
    // An older client is told once its own time is old enough.
    let deltas = json!({ "providerStatusDeltas": true });
    assert_eq!(wire::change(&held, &later, &deltas), (None, false));
    later[0]["checkedAt"] = "2026-01-01T00:05:00.000Z".into();
    let (news, _) = wire::change(&held, &later, &deltas);
    assert_eq!(
        news.unwrap()["payload"]["providers"][0],
        json!({ "instanceId": "a", "checkedAt": "2026-01-01T00:05:00.000Z" })
    );
    let compact = wire::compact(held, &json!({ "modelCapabilityProfiles": true }));
    assert_eq!(compact["modelCapabilityProfiles"], json!({ "p0": option }));
    assert_eq!(
        compact["providers"][0]["models"][1],
        json!({ "slug": "y", "capabilities": { "optionProfileId": "p0" } })
    );
}
