//! `subscribeServerLifecycle`: what a client hears about the server it joined.

use serde_json::{Value, json};

use crate::environment::Environment;

/// The two events every subscriber gets, fixed when the server started.
pub struct Lifecycle {
    events: Vec<Value>,
}

impl Lifecycle {
    pub fn starting(environment: &Environment, at: &str) -> Self {
        let descriptor = environment.descriptor();
        let cwd = environment.cwd().to_string_lossy();
        let event = |sequence: u8, kind: &str, payload: Value| json!({ "version": 1, "sequence": sequence, "type": kind, "payload": payload });
        Self {
            events: vec![
                event(
                    1,
                    "welcome",
                    json!({
                        "environment": descriptor,
                        "cwd": cwd,
                        "projectName": project_name(&cwd),
                    }),
                ),
                event(2, "ready", json!({ "at": at, "environment": descriptor })),
            ],
        }
    }

    pub fn events(&self) -> Vec<Value> {
        self.events.clone()
    }
}

/// The folder's own name.
fn project_name(cwd: &str) -> &str {
    let last = cwd.split(['/', '\\']).rfind(|part| !part.is_empty());
    match last.map(str::trim) {
        Some(name) if !name.is_empty() => name,
        _ => "project",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_is_named_after_its_folder() {
        assert_eq!(project_name("/work/app/"), "app");
        assert_eq!(project_name("C:\\work\\app"), "app");
        assert_eq!(project_name("/"), "project");
        assert_eq!(project_name("/work/ "), "project");
    }
}
