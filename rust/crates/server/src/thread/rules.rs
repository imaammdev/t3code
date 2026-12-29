//! The paging and shortening limits, exported from the original.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Deserializer};

/// How far one page of history reaches.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub max_user_turns: usize,
    pub max_items: usize,
    pub max_turn_items: Option<usize>,
    pub max_raw_turns: Option<usize>,
    pub max_encoded_bytes: usize,
    #[serde(default)]
    pub trim_unmatched_turn: bool,
}

#[derive(Deserialize)]
pub struct Policies {
    pub page: Policy,
    pub older: Policy,
    pub jump: Policy,
    pub detached: Policy,
}

/// When a page far from the rows a client holds leaves a gap before them.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detach {
    pub min_rows: i64,
    pub lead_rows: i64,
    pub lead_turns: usize,
    pub trailing_rows: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rules {
    /// The record lists of a projection, in the order they are read.
    pub records: Vec<String>,
    pub policies: Policies,
    pub detach: Detach,
    pub snapshot_row_limit: i64,
    pub turn_snapshot_row_limit: i64,
    pub max_raw_turns: usize,
    pub inline_work_item_limit: usize,
    pub deferred_work_item_types: Vec<String>,
    pub step_node_item_types: Vec<String>,
    pub truncation_marker: String,
    pub image_mime_types: Vec<String>,
    pub limits: HashMap<String, usize>,
    #[serde(deserialize_with = "patterns")]
    patterns: HashMap<String, Regex>,
    #[serde(deserialize_with = "pattern_list")]
    pub failure_patterns: Vec<Regex>,
    /// The fields of a projection, in wire order.
    pub item_field_order: Vec<String>,
}

fn compiled<E: serde::de::Error>(source: String) -> Result<Regex, E> {
    Regex::new(&source).map_err(E::custom)
}

fn patterns<'de, D: Deserializer<'de>>(from: D) -> Result<HashMap<String, Regex>, D::Error> {
    HashMap::<String, String>::deserialize(from)?
        .into_iter()
        .map(|(name, source)| Ok((name, compiled(source)?)))
        .collect()
}

fn pattern_list<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Regex>, D::Error> {
    Vec::<String>::deserialize(from)?
        .into_iter()
        .map(compiled)
        .collect()
}

pub static RULES: LazyLock<Rules> =
    LazyLock::new(|| serde_json::from_str(contract::THREAD_JSON).expect("contract data"));

pub fn limit(name: &str) -> usize {
    RULES.limits[name]
}

pub fn pattern(name: &str) -> &'static Regex {
    &RULES.patterns[name]
}
