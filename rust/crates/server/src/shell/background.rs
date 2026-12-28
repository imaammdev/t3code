//! Work a thread left running after its run ended, and what it waits for.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::tools::t3_tool;
use super::{CONTRACT, Object};
use crate::keybindings::trim;

/// What a thread's background work is worked out from. Turn items are the
/// stored items still open, with two marks the reader adds:
/// `owningProviderInstanceId` and `owedDelivery`.
pub struct Work<'a> {
    /// The latest run's status; `None` when there is no run to speak of.
    pub latest_run_status: Option<&'a str>,
    pub provider_threads: &'a [Value],
    pub items: &'a [Value],
    pub active_provider_thread_id: Option<&'a str>,
    pub has_active_run: bool,
    pub pull_requests: &'a [Value],
}

fn is_active(item: &Value) -> bool {
    matches!(
        item["status"].as_str(),
        Some("pending" | "running" | "waiting")
    )
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(trim).filter(|text| !text.is_empty())
}

/// Follow-ups sent to one child thread, here or in a linked environment, are
/// one agent.
fn child_key(item: &Value) -> Option<String> {
    if let Some(id) = item["childThreadId"].as_str() {
        return Some(id.to_owned());
    }
    let remote = &item["remoteChild"];
    Some(format!(
        "{}:{}",
        remote["environmentId"].as_str()?,
        remote["threadId"].as_str()?
    ))
}

/// The id a task is addressed by: its own for a delegated task, else the
/// provider's, else the item's.
fn task_id(item: &Value) -> &str {
    let named = |value: &'_ Value| value.as_str().is_some_and(|id| !id.is_empty());
    if item["type"] == "subagent" && item["origin"] == "app_owned" && named(&item["subagentId"]) {
        return item["subagentId"].as_str().unwrap_or_default();
    }
    native_id(item)
}

fn native_id(item: &Value) -> &str {
    item["nativeItemRef"]["nativeId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .or(item["id"].as_str())
        .unwrap_or_default()
}

fn description(item: &Value) -> Option<&str> {
    let fallback = match item["type"].as_str() {
        Some("command_execution") => &item["input"],
        Some("dynamic_tool") => &item["toolName"],
        Some("subagent") => &item["prompt"],
        _ => &Value::Null,
    };
    text(&item["title"]).or_else(|| text(fallback))
}

fn task_from_item(id: &str, item: &Value) -> Object {
    let mut task = Object::new();
    task.insert("taskId".into(), id.into());
    if item["runId"].is_string() {
        task.insert("runId".into(), item["runId"].clone());
    }
    if let Some(description) = description(item) {
        task.insert("description".into(), description.into());
    }
    if id != native_id(item) {
        task.insert("nativeItemId".into(), item["id"].clone());
    }
    let kind = match item["type"].as_str() {
        Some("subagent") => {
            for (from, to) in [
                ("owningProviderInstanceId", "providerInstanceId"),
                ("childThreadId", "childThreadId"),
            ] {
                if item[from].is_string() {
                    task.insert(to.into(), item[from].clone());
                }
            }
            "subagent"
        }
        Some("command_execution") if item["monitor"] == true => "monitor",
        Some("command_execution") => "command",
        _ => "background_task",
    };
    task.insert("kind".into(), kind.into());
    task
}

/// A task the provider reported. A kind this server does not know reads as
/// general background work with the fields every kind has.
fn task_from_provider(task: &Value, provider_thread: &Value) -> Object {
    let mut read = Object::new();
    let known = matches!(
        task["kind"].as_str(),
        Some("subagent" | "command" | "monitor" | "background_task")
    );
    for (key, value) in task.as_object().into_iter().flatten() {
        let everywhere = ["taskId", "runId", "description", "parentTaskId"];
        if known || everywhere.contains(&key.as_str()) {
            read.insert(key.clone(), value.clone());
        }
    }
    if !known {
        read.insert("kind".into(), "background_task".into());
    }
    match text(&task["description"]) {
        Some(description) => read.insert("description".into(), description.into()),
        None => read.remove("description"),
    };
    if read["kind"] == "subagent" {
        read.insert(
            "providerInstanceId".into(),
            provider_thread["providerInstanceId"].clone(),
        );
    }
    read
}

/// In the order the contract writes a task's fields.
fn in_wire_order(mut task: Object) -> Value {
    let is_subagent = task["kind"] == "subagent";
    CONTRACT
        .pending_task_fields
        .iter()
        .filter(|field| {
            is_subagent || !["providerInstanceId", "childThreadId"].contains(&field.as_str())
        })
        .filter_map(|field| Some((field.clone(), task.remove(field)?)))
        .collect::<Object>()
        .into()
}

impl Work<'_> {
    /// Only the provider can say its work outlived a rewind.
    fn ended_by_rollback(&self) -> bool {
        self.latest_run_status == Some("rolled_back")
            && !self.provider_threads.iter().any(|thread| {
                thread["id"].as_str() == self.active_provider_thread_id
                    && thread["rollbackKeptBackgroundWork"] == true
            })
    }

    fn provider_tasks(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.provider_threads
            .iter()
            .filter(|thread| {
                self.active_provider_thread_id.is_none()
                    || thread["id"].as_str() == self.active_provider_thread_id
            })
            .flat_map(|thread| {
                let tasks = thread["pendingBackgroundTasks"].as_array();
                tasks.into_iter().flatten().map(move |task| (task, thread))
            })
            .filter(|(task, _)| task["taskId"].as_str().is_some_and(|id| !id.is_empty()))
    }

    fn open_items(&self) -> impl Iterator<Item = &Value> {
        self.items.iter().filter(|item| {
            let tool = item["type"] == "dynamic_tool";
            (tool || item["type"] == "command_execution" || item["type"] == "subagent")
                && is_active(item)
                && !(tool && item["input"]["persistent"] == true)
        })
    }

    pub fn pending_tasks(&self) -> Vec<Value> {
        if self.has_active_run {
            return Vec::new();
        }
        let watches = || self.pull_requests.iter().filter_map(watch_task);
        let Some(status) = self.latest_run_status else {
            return watches().map(in_wire_order).collect();
        };
        if self.ended_by_rollback() {
            return watches().map(in_wire_order).collect();
        }
        if !matches!(
            status,
            "cancelled" | "completed" | "failed" | "interrupted" | "rolled_back" | "waiting"
        ) {
            return Vec::new();
        }

        struct Pending {
            id: String,
            task: Object,
            remote_child: Option<String>,
        }
        let mut pending: Vec<Pending> = Vec::new();
        for (task, thread) in self.provider_tasks() {
            let id = task["taskId"].as_str().unwrap_or_default();
            match pending.iter_mut().find(|known| known.id == id) {
                Some(known) => {
                    if known.task["kind"] == "subagent"
                        && task["kind"] == "subagent"
                        && !known.task.contains_key("childThreadId")
                        && task["childThreadId"].is_string()
                    {
                        let child = task["childThreadId"].clone();
                        known.task.insert("childThreadId".into(), child);
                    }
                }
                None => pending.push(Pending {
                    id: id.to_owned(),
                    task: task_from_provider(task, thread),
                    remote_child: None,
                }),
            }
        }
        for item in self.open_items() {
            let id = task_id(item);
            let is_subagent = item["type"] == "subagent";
            let has_child = item["childThreadId"].is_string();
            let child = if is_subagent { child_key(item) } else { None };
            match pending.iter_mut().find(|known| known.id == id) {
                Some(known) => {
                    if is_subagent
                        && known.task["kind"] == "subagent"
                        && !known.task.contains_key("childThreadId")
                        && known.remote_child.is_none()
                    {
                        if has_child {
                            let child = item["childThreadId"].clone();
                            known.task.insert("childThreadId".into(), child);
                        } else {
                            known.remote_child = child;
                        }
                    }
                }
                None => pending.push(Pending {
                    id: id.to_owned(),
                    task: task_from_item(id, item),
                    remote_child: child.filter(|_| !has_child),
                }),
            }
        }
        for task in watches() {
            let id = task["taskId"].as_str().unwrap_or_default().to_owned();
            match pending.iter_mut().find(|known| known.id == id) {
                Some(known) => known.task = task,
                None => pending.push(Pending {
                    id,
                    task,
                    remote_child: None,
                }),
            }
        }
        let mut children = HashSet::new();
        pending
            .into_iter()
            .filter(|known| {
                let child = known.task.get("childThreadId").and_then(Value::as_str);
                known.task["kind"] != "subagent"
                    || child
                        .map(str::to_owned)
                        .or(known.remote_child.clone())
                        .is_none_or(|child| children.insert(child))
            })
            .map(|known| in_wire_order(known.task))
            .collect()
    }

    /// Subagents at work now, whether or not the thread's own run still is.
    pub fn running_subagents(&self) -> usize {
        if self.ended_by_rollback() {
            return 0;
        }
        let mut children: Vec<(&str, Option<String>)> = Vec::new();
        let mut note =
            |id, child: Option<String>| match children.iter_mut().find(|(known, _)| *known == id) {
                Some((_, known)) if known.is_none() => *known = child,
                Some(_) => {}
                None => children.push((id, child)),
            };
        for (task, _) in self.provider_tasks() {
            if task["kind"] == "subagent" {
                let child = task["childThreadId"].as_str().map(str::to_owned);
                note(task["taskId"].as_str().unwrap_or_default(), child);
            }
        }
        for item in self.open_items() {
            if item["type"] == "subagent" && item["owedDelivery"] != true {
                note(task_id(item), child_key(item));
            }
        }
        let mut seen = HashSet::new();
        children
            .into_iter()
            .filter(|(_, child)| child.clone().is_none_or(|child| seen.insert(child)))
            .count()
    }
}

fn watch_task(link: &Value) -> Option<Object> {
    let watch = link.get("watch").filter(|watch| !watch.is_null())?;
    if link["source"] == "stack-dismissed" {
        return None;
    }
    let lower = |key: &str| link[key].as_str().unwrap_or_default().to_lowercase();
    let number = &link["number"];
    let mut task = Object::new();
    task.insert(
        "taskId".into(),
        format!(
            "pull-request-watch:{}/{}#{number}",
            lower("host"),
            lower("repository")
        )
        .into(),
    );
    task.insert(
        "description".into(),
        format!("Watching pull request #{number}").into(),
    );
    task.insert("kind".into(), "monitor".into());
    // Once its checks finish, a watch holds nothing unless the agent acts on the merge.
    let idle = watch["checksPending"] == false
        && watch["until"] != "merged"
        && link["snapshot"]["state"] != "merged";
    if !idle {
        task.insert("awaited".into(), json!(true));
    }
    Some(task)
}

/// Whether all a running run does is wait for another thread.
pub fn blocked_on_thread_wait(running_run: Option<&str>, items: &[Value]) -> bool {
    let Some(run) = running_run else { return false };
    let mut waits = false;
    for item in items {
        let executes = matches!(
            item["type"].as_str(),
            Some(
                "command_execution"
                    | "dynamic_tool"
                    | "subagent"
                    | "file_change"
                    | "file_search"
                    | "web_search"
                    | "compaction"
            )
        );
        if item["runId"] != run
            || !executes
            || !matches!(item["status"].as_str(), Some("running" | "waiting"))
            // The app's own row for the child a blocking delegate waits for.
            || (item["type"] == "subagent" && item["origin"] == "app_owned")
        {
            continue;
        }
        if item["type"] != "dynamic_tool" {
            return false;
        }
        match item["toolName"].as_str().and_then(t3_tool) {
            Some("t3_thread_wait") => {}
            Some("delegate_task") if item["input"]["mode"] == "wait" => {}
            _ => return false,
        }
        waits = true;
    }
    waits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work<'a>(status: Option<&'a str>, threads: &'a [Value], items: &'a [Value]) -> Work<'a> {
        Work {
            latest_run_status: status,
            provider_threads: threads,
            items,
            active_provider_thread_id: Some("pt"),
            has_active_run: false,
            pull_requests: &[],
        }
    }

    #[test]
    fn open_items_and_reported_tasks_merge_by_id_and_child() {
        let threads = [
            json!({ "id": "pt", "providerInstanceId": "codex", "pendingBackgroundTasks": [
                { "taskId": "a", "kind": "subagent", "description": " Look ", "childThreadId": "child" },
                { "taskId": "n", "kind": "novel", "command": "x", "description": "New" },
            ] }),
            json!({ "id": "other", "pendingBackgroundTasks": [{ "taskId": "z", "kind": "command" }] }),
        ];
        let items = [
            json!({ "id": "i1", "type": "subagent", "status": "running", "childThreadId": "child", "runId": "r" }),
            json!({ "id": "i2", "type": "command_execution", "status": "running", "input": "npm start",
                    "monitor": true, "nativeItemRef": { "nativeId": "native" }, "runId": "r" }),
            json!({ "id": "i3", "type": "dynamic_tool", "status": "running", "input": { "persistent": true } }),
            json!({ "id": "i4", "type": "command_execution", "status": "completed" }),
        ];
        let tasks = work(Some("completed"), &threads, &items).pending_tasks();
        assert_eq!(
            Value::from(tasks).to_string(),
            json!([
                { "taskId": "a", "description": "Look", "kind": "subagent",
                  "providerInstanceId": "codex", "childThreadId": "child" },
                { "taskId": "n", "description": "New", "kind": "background_task" },
                { "taskId": "native", "description": "npm start", "runId": "r", "kind": "monitor" },
            ])
            .to_string()
        );
        assert_eq!(
            work(Some("running"), &threads, &items).running_subagents(),
            1
        );
        assert!(
            work(Some("running"), &threads, &items)
                .pending_tasks()
                .is_empty()
        );
        // After a rewind the roster is dead unless the provider kept it.
        assert!(
            work(Some("rolled_back"), &threads, &items)
                .pending_tasks()
                .is_empty()
        );
        assert_eq!(
            work(Some("rolled_back"), &threads, &items).running_subagents(),
            0
        );
    }

    #[test]
    fn a_pull_request_watch_holds_until_its_checks_finish() {
        let links = [
            json!({ "host": "GitHub.com", "repository": "A/b", "number": 7, "source": "agent",
                    "snapshot": null, "watch": { "checksPending": true } }),
            json!({ "host": "h", "repository": "r", "number": 8, "source": "agent",
                    "snapshot": null, "watch": { "checksPending": false } }),
            json!({ "host": "h", "repository": "r", "number": 9, "source": "stack-dismissed", "watch": {} }),
            json!({ "host": "h", "repository": "r", "number": 10, "source": "agent" }),
        ];
        let mut work = work(None, &[], &[]);
        work.pull_requests = &links;
        assert_eq!(
            Value::from(work.pending_tasks()),
            json!([
                { "taskId": "pull-request-watch:github.com/a/b#7", "description": "Watching pull request #7",
                  "awaited": true, "kind": "monitor" },
                { "taskId": "pull-request-watch:h/r#8", "description": "Watching pull request #8", "kind": "monitor" },
            ])
        );
    }

    #[test]
    fn a_run_is_blocked_only_when_every_open_step_waits_for_a_thread() {
        let wait = json!({ "type": "dynamic_tool", "status": "running", "runId": "r", "toolName": "t3_thread_wait" });
        let delegate = |mode: &str| {
            json!({ "type": "dynamic_tool", "status": "running", "runId": "r",
            "toolName": "delegate_task", "input": { "mode": mode } })
        };
        let command = json!({ "type": "command_execution", "status": "running", "runId": "r" });
        let child =
            json!({ "type": "subagent", "origin": "app_owned", "status": "running", "runId": "r" });
        assert!(blocked_on_thread_wait(
            Some("r"),
            &[wait.clone(), delegate("wait"), child]
        ));
        assert!(!blocked_on_thread_wait(Some("r"), &[delegate("async")]));
        assert!(!blocked_on_thread_wait(Some("r"), &[wait.clone(), command]));
        assert!(!blocked_on_thread_wait(None, &[wait]));
        assert!(!blocked_on_thread_wait(Some("r"), &[]));
    }
}
