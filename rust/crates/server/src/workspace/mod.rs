//! The files and folders of a project on disk.

mod busy;
pub mod files;
pub mod folders;
mod known;
mod write;

use std::sync::LazyLock;

use serde_json::Value;

pub use known::Workspaces;

static RULES: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(contract::WORKSPACE_JSON).expect("contract data"));

fn limit(name: &str) -> usize {
    RULES["limits"][name].as_u64().expect("contract data") as usize
}

fn sql(name: &str) -> &'static str {
    RULES["sql"][name].as_str().expect("contract data")
}
