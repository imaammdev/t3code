//! What a command does to one thread, decided from its rows. The checks come
//! in the original's order, because the first that fails is what a client sees.

use super::commit::{Draft, Effect, Plan};
use super::delete;
use super::turns::{control, dispatch, prepare, queue};
use super::*;
use crate::auth::from_iso;
use crate::shell;

/// Runs that have not finished, whether or not they began.
const UNFINISHED: &str = "'queued', 'preparing', 'starting', 'running', 'waiting'";
const AT_WORK: &str = "'preparing', 'starting', 'running', 'waiting'";

pub(super) fn exists(
    connection: &Connection,
    from: &str,
    thread: &str,
) -> Result<bool, rusqlite::Error> {
    let sql = format!("SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_{from})");
    connection
        .prepare_cached(&sql)?
        .query_row([thread], |row| row.get(0))
}

fn has_run(connection: &Connection, thread: &str, among: &str) -> Result<bool, rusqlite::Error> {
    let from = format!("runs WHERE thread_id = ?1 AND status IN ({among})");
    exists(connection, &from, thread)
}

const PENDING_REQUEST: &str = "runtime_requests WHERE thread_id = ?1 AND status = 'pending'";

/// Ending a turn to change its thread is more than this server can do.
fn refuse_at_work(connection: &Connection, thread: &str) -> Result<(), Refusal> {
    match has_run(connection, thread, AT_WORK)? {
        true => Err(Refusal::unported(
            "changing this while the thread has a turn at work",
        )),
        false => Ok(()),
    }
}

/// The JSON a command gives for a field. Null for one it may leave out counts
/// as left out.
fn given<'a>(payload: &'a Value, field: &str) -> Option<&'a Value> {
    payload.get(field).filter(|value| !value.is_null())
}

fn time(value: &Value) -> Option<EpochMillis> {
    value.as_str().and_then(from_iso)
}

/// Reads a time a client sent. JavaScript reads more forms than this server.
fn sent_time(text: &str, or: impl FnOnce() -> Refusal) -> Result<EpochMillis, Refusal> {
    from_iso(text).ok_or_else(|| match text.contains(|c: char| c.is_ascii_digit()) {
        true => Refusal::unported(format!("reading the time {text}")),
        false => or(),
    })
}

/// A thread being changed. Fields the original writes as `undefined` when the
/// thread has none are kept by name.
struct Change {
    thread: Value,
    undefined: Vec<&'static str>,
}

impl Change {
    fn set(&mut self, field: &str, value: impl Into<Value>) -> &mut Self {
        self.thread[field] = value.into();
        self
    }

    fn clear(&mut self, fields: &[&str]) -> &mut Self {
        for field in fields {
            self.thread[*field] = Value::Null;
        }
        self
    }

    /// Writes a field back as it was, which for one never set is `undefined`.
    fn keep(&mut self, field: &'static str) {
        if self.thread.get(field).is_none() {
            self.undefined.push(field);
        }
    }

    fn into_draft(self, kind: &'static str) -> Draft {
        Draft {
            kind,
            thread: self.thread,
            undefined: self.undefined,
            about: None,
            carries: None,
        }
    }

    /// Ends the watches on the thread's pull requests, keeping each as ended.
    fn end_watches(&mut self) {
        self.keep("pullRequests");
        for link in self.thread["pullRequests"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            let Some(link) = link.as_object_mut() else {
                continue;
            };
            if let Some(watch) = link.shift_remove("watch") {
                link.insert("endedWatch".into(), watch);
            }
        }
    }
}

pub(super) fn decide(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
    held: bool,
) -> Result<Plan, Refusal> {
    match call.kind {
        "thread.create" => create(connection, call, payload, now, settings),
        "thread.visit" => visit(connection, call, payload, now),
        "thread.delete" => delete::decide(connection, call, payload, now),
        "thread.archive" | "thread.unarchive" => archive(connection, call, now),
        "message.dispatch" => dispatch::decide(connection, call, payload, now, settings, held),
        "prepared-run.progress" | "prepared-run.release" | "prepared-run.fail" => {
            prepare::decide(connection, call, payload, now, settings)
        }
        "prepared-run.retry" => prepare::decide_retry(connection, call, payload, now),
        "run.interrupt" => control::decide_interrupt(connection, call, payload, now),
        "thread.stop" => control::decide_stop(connection, call, payload, now),
        "runtime-request.respond" => control::decide_respond(connection, call, payload, now),
        "queue.resume" => control::decide_resume(connection, call, now),
        "queued-run.start" => queue::decide_start(connection, call, payload, now, settings),
        "queued-run.reorder" => queue::decide_reorder(connection, call, payload, now),
        "queued-run.edit" => queue::decide_edit(connection, call, payload, now, settings),
        "queued-message.promote-to-steer" => {
            queue::decide_promote(connection, call, payload, now, settings)
        }
        "thread.user-input.dismiss" => control::decide_dismiss(connection, call, payload),
        "provider-session.detach" => control::decide_detach(connection, call, payload, now),
        "queued-run.cancel" => control::decide_cancel(connection, call, payload, now),
        _ => {
            let thread = stored(connection, call.thread)?;
            if !thread["deletedAt"].is_null() {
                return Err(call.refused_thread("is deleted."));
            }
            mutate(connection, call, payload, thread, now, settings)
        }
    }
}

pub(super) fn stored(connection: &Connection, thread: &str) -> Result<Value, Refusal> {
    thread::stored_thread(connection, thread).map_err(|error| Refusal::of_thread(thread, error))
}

fn groups_are_on(settings: impl Fn() -> Settings) -> bool {
    settings().get("threadGroupsEnabled") == true
}

fn create(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
) -> Result<Plan, Refusal> {
    if given(payload, "importedNativeThread").is_some() {
        return Err(Refusal::unported("importing a provider's own thread"));
    }
    match thread::stored_thread(connection, call.thread) {
        Err(ThreadError::NotFound) => {}
        Err(ThreadError::Read(error)) => return Err(error.into()),
        // One that was deleted still holds its id.
        Ok(_) => {
            return Err(Refusal::told(
                "OrchestratorThreadAlreadyExistsError",
                format!(
                    "Thread {} already exists. Use a new thread id.",
                    call.thread
                ),
            ));
        }
    }
    let (sent_at, now) = (now, to_iso(now));
    let selection = &payload["modelSelection"];
    let mut thread = json!({
        "createdBy": "user",
        "creationSource": payload["creationSource"],
        "id": call.thread,
        "projectId": payload["projectId"],
        "title": payload["title"],
        "providerInstanceId": selection["instanceId"],
        "modelSelection": selection,
        "runtimeMode": payload["runtimeMode"],
        "interactionMode": payload["interactionMode"],
        "branch": payload["branch"],
        "worktreePath": payload["worktreePath"],
        "activeProviderThreadId": null,
        "pullRequests": [],
        "lineage": {
            "parentThreadId": null,
            "relationshipToParent": null,
            "rootThreadId": call.thread,
        },
        "forkedFrom": null,
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "snoozedAt": null,
        "lastVisitedAt": null,
        "deletedAt": null,
    });
    if payload["titleRenamed"] == true {
        thread["titleRenamed"] = true.into();
    }
    if let Some(tools) = given(payload, "toolOverrides") {
        thread["toolOverrides"] = tools.clone();
    }
    // Clients hide groups while the setting is off, so one is not kept then.
    if let Some(group) = given(payload, "group")
        && groups_are_on(&settings)
    {
        thread["group"] = group.clone();
    }
    let mut plan = match first_message(payload) {
        Some(message) => {
            let thread = thread.clone();
            dispatch::send(connection, call, &message, thread, sent_at, settings, false)?
        }
        None => Plan::default(),
    };
    let change = Change {
        thread,
        undefined: Vec::new(),
    };
    plan.drafts.push(change.into_draft("thread.created"));
    Ok(plan)
}

/// The message a thread is made with, as sending it would say.
fn first_message(payload: &Value) -> Option<Value> {
    let mut message = given(payload, "initialMessage")?.clone();
    let strategy = message.as_object_mut()?.shift_remove("workspaceStrategy");
    message["modelSelection"] = payload["modelSelection"].clone();
    message["creationSource"] = payload["creationSource"].clone();
    message["dispatchMode"] = match strategy {
        Some(strategy) => json!({ "type": "defer_start", "workspaceStrategy": strategy }),
        None => json!({ "type": "start_immediately" }),
    };
    Some(message)
}

/// Records that the user saw a thread, and that they opened it.
fn visit(
    connection: &Connection,
    call: Call,
    payload: &Value,
    now: EpochMillis,
) -> Result<Plan, Refusal> {
    let mut thread = stored(connection, call.thread)?;
    if !thread["deletedAt"].is_null() {
        return Err(call.refused_thread("is deleted."));
    }
    let sent = thread::text(&payload["visitedAt"]);
    let visited = sent_time(sent, || {
        call.refused_thread(&format!("visit time {sent} is not a valid timestamp."))
    })?;
    let moves = time(&thread["lastVisitedAt"]).is_none_or(|last| visited > last);
    if moves {
        thread["lastVisitedAt"] = to_iso(visited).into();
    }
    let opened = payload["opened"] == true;
    if opened {
        // Timed by this server's clock, so that devices with skewed ones agree.
        let pick = opens::picked_query(thread::text(&payload["searchQuery"]))
            .ok_or_else(|| Refusal::unported("normalizing this search text"))?;
        thread["opens"] = opens::record(&thread["opens"], now, &pick);
    }
    let mut plan = Plan {
        may_be_empty: true,
        ..Plan::default()
    };
    if moves || opened {
        let mut carries = json!({ "lastVisitedAt": thread["lastVisitedAt"] });
        if opened {
            carries["opens"] = thread["opens"].clone();
        }
        plan.drafts.push(Draft {
            kind: "thread.visit-recorded",
            thread,
            undefined: Vec::new(),
            about: None,
            carries: Some(carries),
        });
    }
    Ok(plan)
}

/// The side chats of a thread that are not deleted, oldest first.
pub(super) fn side_chats(connection: &Connection, thread: &str) -> Result<Vec<Value>, Refusal> {
    let bound = [("threadId", &thread.into())];
    let transfers = run(connection, thread::query("allContextTransfers"), &bound)?;
    let mut found = Vec::new();
    for transfer in transfers {
        let transfer = shell::document(&transfer["payload_json"], "a context transfer")?;
        if transfer["type"] != "fork" || transfer["sourceThreadId"] != thread {
            continue;
        }
        match thread::stored_thread(connection, thread::text(&transfer["targetThreadId"])) {
            Ok(child) if child["lineage"]["sideChat"] == true && child["deletedAt"].is_null() => {
                found.push(child);
            }
            Ok(_) | Err(ThreadError::NotFound) => {}
            Err(ThreadError::Read(error)) => return Err(error.into()),
        }
    }
    Ok(found)
}

/// Archives or restores a thread, and the side chats that go with it.
fn archive(connection: &Connection, call: Call, now: EpochMillis) -> Result<Plan, Refusal> {
    let archives = call.kind == "thread.archive";
    let thread = stored(connection, call.thread)?;
    if !thread["deletedAt"].is_null() {
        return Err(call.refused_thread("is deleted."));
    }
    let archived_at = time(&thread["archivedAt"]);
    let mut plan = Plan::default();
    match (archives, archived_at) {
        (true, Some(_)) => return Err(call.refused_thread("is already archived.")),
        (false, None) => return Err(call.refused_thread("is not archived.")),
        _ => {}
    }
    if archives && has_delegated_work(connection, call.thread)? {
        return Err(call.refused_thread(
            "has running delegated tasks. Wait for them or cancel them before archiving.",
        ));
    }
    let side_chats = side_chats(connection, call.thread)?;
    push_archived(connection, &mut plan, call.command, thread, archives, now)?;
    for side_chat in side_chats {
        let taken_at = time(&side_chat["archivedAt"]);
        // Restores the ones this thread's archive took, not those archived before.
        let follows = match archives {
            true => taken_at.is_none(),
            false => taken_at.is_some_and(|taken| Some(taken) >= archived_at),
        };
        let id = thread::text(&side_chat["id"]).to_owned();
        if !follows || (archives && has_delegated_work(connection, &id)?) {
            continue;
        }
        let command = format!("{}:side-chat:{id}", call.command);
        push_archived(connection, &mut plan, &command, side_chat, archives, now)?;
    }
    Ok(plan)
}

/// Whether tasks it gave to other threads are still at work.
fn has_delegated_work(connection: &Connection, thread: &str) -> Result<bool, rusqlite::Error> {
    let at_work = "subagents WHERE thread_id = ?1 AND origin = 'app_owned'
        AND child_thread_id IS NOT NULL AND status IN ('pending', 'starting', 'running', 'waiting')";
    exists(connection, at_work, thread)
}

const DELEGATED: &str = "runs WHERE thread_id = ?1
    AND json_type(payload_json, '$.delegatedCompletion') IS NOT NULL";
pub(super) const DELEGATED_TASK: &str = "subagents WHERE thread_id = ?1 AND origin = 'app_owned'";
const PENDING_LINK: &str = "turn_items WHERE thread_id = ?1 AND type = 'link_request'
    AND status = 'waiting'";

pub(super) fn has_cohort(connection: &Connection, thread: &str) -> Result<bool, rusqlite::Error> {
    Ok(exists(connection, DELEGATED, thread)? || exists(connection, DELEGATED_TASK, thread)?)
}

fn push_archived(
    connection: &Connection,
    plan: &mut Plan,
    command: &str,
    thread: Value,
    archives: bool,
    now: EpochMillis,
) -> Result<(), Refusal> {
    let id = thread::text(&thread["id"]).to_owned();
    let mut change = Change {
        thread,
        undefined: Vec::new(),
    };
    let now = to_iso(now);
    if !archives {
        change.clear(&["archivedAt"]).set("updatedAt", now);
        plan.drafts.push(change.into_draft("thread.unarchived"));
        return Ok(());
    }
    if has_run(connection, &id, UNFINISHED)? || exists(connection, PENDING_REQUEST, &id)? {
        return Err(Refusal::unported(
            "stopping the unfinished work of the thread it archives",
        ));
    }
    if has_cohort(connection, &id)? {
        return Err(Refusal::unported("closing the tasks this thread delegated"));
    }
    if exists(connection, PENDING_LINK, &id)? {
        return Err(Refusal::unported("closing the link this thread waits for"));
    }
    if !change.thread["guestShare"].is_null() {
        return Err(Refusal::unported("ending the guest share of the thread"));
    }
    control::detach(connection, plan, command, &id, "Thread archived.", &now)?;
    change.set("archivedAt", now.clone()).set("updatedAt", now);
    change.clear(&["titleRegeneration", "guestShare"]);
    change.end_watches();
    plan.drafts.push(change.into_draft("thread.archived"));
    plan.effects.push(Effect {
        command: command.to_owned(),
        thread: id,
        request: json!({ "type": "terminal.cleanup" }),
        id: None,
    });
    Ok(())
}

/// Every other command: one thread, one event.
fn mutate(
    connection: &Connection,
    call: Call,
    payload: &Value,
    thread: Value,
    now: EpochMillis,
    settings: impl Fn() -> Settings,
) -> Result<Plan, Refusal> {
    let kind = call.kind;
    if kind == "thread.group.set"
        && let Some(plan) = check_group(call, payload, &thread, &settings)?
    {
        return Ok(plan);
    }
    let was = thread.clone();
    let is_set = |field: &str| !was[field].is_null();
    let is_settled = was["settledOverride"] == "settled";
    let at = to_iso(now);
    if kind == "thread.metadata.update" {
        check_metadata(connection, call, payload, &was)?;
    }
    let works_archived = matches!(
        kind,
        "thread.tag.set"
            | "thread.group.set"
            | "thread.tool-overrides.set"
            | "thread.mark-unread"
            | "thread.metadata.update"
            | "thread.issue.link"
            | "thread.issue.unlink"
            | "thread.runtime-mode.set"
            | "thread.interaction-mode.set"
    );
    if !works_archived && is_set("archivedAt") {
        return Err(call.refused_thread("is archived."));
    }
    let mut change = Change {
        thread,
        undefined: Vec::new(),
    };
    let mut effects = Vec::new();
    // Why the thread's provider has to start over, if it has to.
    let mut ends = None;
    // Whether the thread counts as touched, which moves it up a list.
    let mut touched = true;
    let event = match kind {
        "thread.settle" => {
            let settled_at = match given(payload, "settledAt") {
                Some(sent) => Some(sent_time(thread::text(sent), || {
                    Refusal::Unported(format!("Expected a time, got {sent}"))
                })?),
                None => None,
            };
            check_settle(connection, call, payload)?;
            let already = is_settled && is_set("settledAt") && !is_set("pinnedAt");
            touched = !already || is_set("snoozedUntil") || is_set("snoozedAt");
            change.set("settledOverride", "settled");
            if !already {
                change.set("settledAt", settled_at.map_or(at.clone(), to_iso));
            }
            change.keep("limitRecovery");
            if is_set("limitRecovery") {
                change.thread["limitRecovery"]["autoResume"] = false.into();
                change.thread["limitRecovery"]["snooze"] = false.into();
            }
            change.end_watches();
            let reopened = match is_set("activeOrderKey") {
                true => Value::Null,
                false => was["unsettledAt"].clone(),
            };
            change.set("unsettledAt", reopened).clear(&[
                "lastResultAt",
                "pinnedAt",
                "pinOrderKey",
                "activeOrderKey",
                "activeOrderAt",
                "snoozedUntil",
                "snoozedAt",
            ]);
            ends = Some("Thread settled.");
            "thread.settled"
        }
        "thread.unsettle" => {
            let anchor = match payload.get("restoreUnsettledAt") {
                None => at.clone().into(),
                Some(Value::Null) => Value::Null,
                Some(sent) => {
                    let sent = thread::text(sent);
                    let invalid = || {
                        call.refused_thread(&format!("unsettle anchor {sent} is not a valid time."))
                    };
                    to_iso(sent_time(sent, invalid)?).into()
                }
            };
            touched = was["settledOverride"] != "active";
            let anchor = match touched {
                true => anchor,
                false => was["unsettledAt"].clone(),
            };
            change
                .set("settledOverride", "active")
                .set("unsettledAt", anchor)
                .clear(&["settledAt"]);
            "thread.unsettled"
        }
        "thread.snooze" => {
            let sent = thread::text(&payload["snoozedUntil"]);
            let past =
                || call.refused_thread(&format!("snooze wake time {sent} is not in the future."));
            let until = sent_time(sent, past)?;
            if until <= now {
                return Err(past());
            }
            if let Some(blocker) = snooze_blocker(connection, call.thread)? {
                let reason = format!("{blocker} and cannot be snoozed.");
                return Err(call.refused_thread(&reason));
            }
            match is_set("limitRecovery") {
                true => change.thread["limitRecovery"]["snooze"] = false.into(),
                false => change.thread["limitRecovery"] = Value::Null,
            }
            change
                .set("snoozedUntil", to_iso(until))
                .set("snoozedAt", at.clone());
            "thread.snoozed"
        }
        "thread.unsnooze" => {
            touched = is_set("snoozedUntil");
            wake(&mut change, touched, &at);
            "thread.unsnoozed"
        }
        "thread.auto-settle.set" => {
            let enabled = payload["enabled"] == true;
            touched = enabled == is_set("autoSettleDisabledAt");
            if enabled {
                change.clear(&["autoSettleDisabledAt"]);
            } else if touched {
                change.set("autoSettleDisabledAt", at.clone());
            }
            "thread.auto-settle-set"
        }
        "thread.pin" => {
            let pinned = is_set("pinnedAt");
            touched = !pinned || is_settled || is_set("snoozedUntil");
            if !pinned {
                change.set("pinnedAt", at.clone());
                if let Some(key) = given(payload, "orderKey") {
                    change.set("pinOrderKey", key.clone());
                }
            }
            if is_settled {
                change
                    .set("settledOverride", "active")
                    .set("unsettledAt", at.clone())
                    .clear(&["settledAt"]);
            }
            wake(&mut change, is_set("snoozedUntil"), &at);
            "thread.pinned"
        }
        "thread.unpin" => {
            touched = is_set("pinnedAt");
            change.clear(&["pinnedAt", "pinOrderKey"]);
            "thread.unpinned"
        }
        // After an unpin, a request that raced it must not bring the pin back.
        "thread.pin.reorder" => {
            if !is_set("pinnedAt") {
                return Err(call.refused_thread("is not pinned and cannot be reordered."));
            }
            touched = was["pinOrderKey"] != payload["orderKey"];
            change.set("pinOrderKey", payload["orderKey"].clone());
            "thread.pin-reordered"
        }
        "thread.active.reorder" => {
            if is_set("pinnedAt") || is_settled {
                return Err(call.refused_thread("is not active and cannot be reordered."));
            }
            touched = false;
            change
                .set("activeOrderKey", payload["orderKey"].clone())
                .set("activeOrderAt", at.clone());
            "thread.active-reordered"
        }
        "thread.tag.set" => {
            touched = false;
            let tag = &payload["tag"];
            let mut tags = was["tags"].as_array().cloned().unwrap_or_default();
            if payload["tagged"] != true {
                tags.retain(|known| known != tag);
            } else if !tags.contains(tag) {
                tags.push(tag.clone());
            }
            change.set("tags", tags);
            "thread.tags-updated"
        }
        "thread.group.set" => {
            touched = false;
            refuse_joining_sleepers(connection, payload, &was, now)?;
            change.set("group", payload["group"].clone());
            "thread.tags-updated"
        }
        "thread.tool-overrides.set" => {
            touched = false;
            let tools = &payload["toolOverrides"];
            if !same_tools(tools, &was["toolOverrides"]) {
                ends = Some("Tools changed.");
                if has_run(connection, call.thread, UNFINISHED)?
                    || exists(connection, PENDING_REQUEST, call.thread)?
                {
                    return Err(
                        call.refused("Tools can change once the thread's current work finishes.")
                    );
                }
            }
            change.set("toolOverrides", tools.clone());
            "thread.tool-overrides-updated"
        }
        "thread.mark-unread" => {
            touched = false;
            let finished = finished_at(connection, call.thread)?
                .ok_or_else(|| call.refused_thread("has no completed run to mark unread."))?;
            change.set("lastVisitedAt", to_iso(finished - 1));
            // A snooze that ran out ends here, or it would hide the thread's news.
            if time(&was["snoozedUntil"]).is_some_and(|until| until <= now) {
                change
                    .set("lastSnoozeWakeAt", was["snoozedUntil"].clone())
                    .clear(&["snoozedUntil", "snoozedAt"]);
            }
            "thread.marked-unread"
        }
        "thread.metadata.update" => {
            update_metadata(payload, &was, &mut change, &at)?;
            if change.thread["worktreePath"] != was["worktreePath"] {
                // A run that waits for its folder is given one this way.
                if has_run(connection, call.thread, "'starting', 'running', 'waiting'")? {
                    return Err(Refusal::unported(
                        "changing the folder while the thread has a turn at work",
                    ));
                }
                ends = Some("Workspace changed.");
            }
            if change.thread["title"] != was["title"] {
                effects.push(Effect {
                    command: call.command.to_owned(),
                    thread: call.thread.to_owned(),
                    request: json!({
                        "type": "provider-session.apply-thread-title",
                        "title": change.thread["title"],
                    }),
                    id: None,
                });
            }
            "thread.metadata-updated"
        }
        "thread.issue.link" | "thread.issue.unlink" => {
            touched = set_issue(
                &mut change.thread,
                payload,
                kind == "thread.issue.link",
                &at,
            );
            "thread.issue-synced"
        }
        "thread.runtime-mode.set" => {
            refuse_at_work(connection, call.thread)?;
            ends = Some("Runtime mode changed.");
            change.set("runtimeMode", payload["runtimeMode"].clone());
            "thread.runtime-mode-updated"
        }
        "thread.interaction-mode.set" => {
            change.set("interactionMode", payload["interactionMode"].clone());
            "thread.interaction-mode-updated"
        }
        "thread.model-selection.set" => {
            let (settings, model) = (settings(), &payload["modelSelection"]);
            let instance = thread::text(&model["instanceId"]);
            if !settings.knows_provider(instance) {
                let message =
                    format!("No orchestration provider adapter is registered for {instance}.");
                let command = call.command;
                let cause = json!({
                    "name": "OrchestratorProviderAdapterError",
                    "message": format!(
                        "Provider adapter failed while dispatching orchestration command {command}."
                    ),
                    "cause": { "name": "ProviderAdapterRegistryLookupError", "message": message },
                });
                return Err(Refusal::Told { message, cause });
            }
            dispatch::refuse_unrunnable(&settings, model)?;
            if model["instanceId"] != was["providerInstanceId"] {
                return Err(Refusal::unported(
                    "handing a conversation over to another provider",
                ));
            }
            change.set("modelSelection", model.clone());
            "thread.model-selection-updated"
        }
        kind => {
            return Err(Refusal::Unported(format!(
                "{kind} is not ported to the Rust server yet."
            )));
        }
    };
    if touched {
        change.set("updatedAt", at.clone());
    }
    let mut plan = Plan {
        drafts: vec![change.into_draft(event)],
        effects,
        ..Plan::default()
    };
    if let Some(reason) = ends {
        control::detach(
            connection,
            &mut plan,
            call.command,
            call.thread,
            reason,
            &at,
        )?;
    }
    Ok(plan)
}

/// Ends a snooze. A thread that was awake keeps when it last woke.
fn wake(change: &mut Change, slept: bool, at: &str) {
    change.clear(&["snoozedUntil", "snoozedAt"]);
    match slept {
        true => {
            change.set("lastSnoozeWakeAt", at);
        }
        false => change.keep("lastSnoozeWakeAt"),
    }
}

fn check_settle(connection: &Connection, call: Call, payload: &Value) -> Result<(), Refusal> {
    let thread = call.thread;
    if let Some(expected) = given(payload, "expectedLatestRunId") {
        let latest: Option<String> = connection
            .prepare_cached(
                "SELECT (SELECT run_id FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 ORDER BY ordinal DESC LIMIT 1)",
            )?
            .query_row([thread], |row| row.get(0))?;
        if latest.as_deref() != expected.as_str() {
            return Err(call.refused("The thread received another run before settlement."));
        }
    }
    let waits =
        "runtime_requests WHERE thread_id = ?1 AND status = 'pending' AND (kind <> 'user_input'
        OR json_extract(payload_json, '$.responseCapability.type') <> 'message')";
    let queued = queued_runs(connection, thread)?;
    let blocker = if exists(connection, waits, thread)? {
        "is waiting on an approval or question. Answer it before settling."
    } else if has_run(connection, thread, AT_WORK)? {
        "is still running. Stop it before settling."
    } else if queued.by_user {
        "has a queued message. Send it or remove it from the queue before settling."
    } else {
        ""
    };
    if !blocker.is_empty() {
        return Err(call.refused_thread(blocker));
    }
    if queued.any || exists(connection, PENDING_REQUEST, thread)? {
        return Err(Refusal::unported(
            "cancelling the questions and runs that wait in the thread it settles",
        ));
    }
    let shell = shell::thread_shell(connection, thread)?;
    let background = shell.and_then(|shell| shell.get("pendingBackgroundTasks").cloned());
    if background.is_some_and(|tasks| tasks.as_array().is_some_and(|tasks| !tasks.is_empty())) {
        return Err(Refusal::unported(
            "settling a thread that has background work",
        ));
    }
    if exists(connection, PENDING_LINK, thread)? {
        return Err(Refusal::unported("closing the link this thread waits for"));
    }
    Ok(())
}

struct Queued {
    any: bool,
    /// Whether the user wrote one, rather than a schedule or a finished task.
    by_user: bool,
    /// The same, but counting what an agent wrote as the user's.
    by_anyone: bool,
}

fn queued_runs(connection: &Connection, thread: &str) -> Result<Queued, Refusal> {
    let mut statement = connection.prepare_cached(
        "SELECT message.payload_json FROM orchestration_v2_projection_runs AS run
         LEFT JOIN orchestration_v2_projection_messages AS message
           ON message.message_id = json_extract(run.payload_json, '$.userMessageId')
             AND message.thread_id = run.thread_id
         WHERE run.thread_id = ?1 AND run.status = 'queued'",
    )?;
    let mut rows = statement.query([thread])?;
    let mut queued = Queued {
        any: false,
        by_user: false,
        by_anyone: false,
    };
    while let Some(row) = rows.next()? {
        queued.any = true;
        let text: Option<String> = row.get(0)?;
        let message: Value = serde_json::from_str(text.as_deref().unwrap_or("{}"))
            .map_err(|error| ReadError::Document(format!("a queued message: {error}")))?;
        let is_sent_for = ["scheduledTaskId", "notification", "delegatedCompletion"]
            .iter()
            .any(|field| !message[*field].is_null());
        queued.by_anyone |= !is_sent_for;
        let is_automatic =
            message["role"] == "user" && (is_sent_for || message["createdBy"] != "user");
        queued.by_user |= !is_automatic;
    }
    Ok(queued)
}

fn snooze_blocker(connection: &Connection, thread: &str) -> Result<Option<&'static str>, Refusal> {
    let approval =
        "runtime_requests WHERE thread_id = ?1 AND status = 'pending' AND kind <> 'user_input'";
    if exists(connection, approval, thread)? {
        return Ok(Some("has a pending approval"));
    }
    if !queued_runs(connection, thread)?.by_anyone {
        return Ok(None);
    }
    // Work held back by a provider's usage limit may sleep until its reset.
    match has_run(connection, thread, "'failed'")? {
        true => Err(Refusal::unported(
            "telling whether a usage limit holds the queue of this thread",
        )),
        false => Ok(Some("has a queued run")),
    }
}

/// When the last run a user would read finished.
fn finished_at(connection: &Connection, thread: &str) -> Result<Option<EpochMillis>, Refusal> {
    let Some(shell) = shell::thread_shell(connection, thread)? else {
        return Ok(None);
    };
    let of = |field: &str| shell.get(field).and_then(time);
    let quiet = shell.get("latestRunQuiet") == Some(&Value::Bool(true));
    let result = if quiet { of("lastResultAt") } else { None };
    Ok(result.or_else(|| of("latestRunCompletedAt")))
}

fn same(left: &Value, right: &Value, field: &str) -> bool {
    left[field] == right[field]
}

/// Refuses a change of group that cannot be made. A plan answers one that
/// changes nothing.
fn check_group(
    call: Call,
    payload: &Value,
    thread: &Value,
    settings: impl Fn() -> Settings,
) -> Result<Option<Plan>, Refusal> {
    let (group, current) = (&payload["group"], &thread["group"]);
    if !groups_are_on(settings) {
        return Err(call
            .refused("Thread groups is off on this machine. Turn it on in its Settings → Labs."));
    }
    if let Some(expected) = payload.get("expectedGroup")
        && !(same(expected, current, "id") && same(expected, current, "name"))
    {
        return Err(call.refused("The thread group changed. Review its membership and try again."));
    }
    let icon = &group["icon"];
    if icon["kind"] == "monogram" {
        check_monogram(thread::text(&icon["text"]), || {
            call.refused("Group monograms must contain at most two characters.")
        })?;
    }
    let unchanged =
        same(group, current, "id") && same(group, current, "name") && same(group, current, "icon");
    Ok(unchanged.then(|| Plan {
        may_be_empty: true,
        ..Plan::default()
    }))
}

/// Counts what a reader sees as one character. Beyond ASCII that takes tables
/// this server does not have.
pub(super) fn check_monogram(
    text: &str,
    too_long: impl FnOnce() -> Refusal,
) -> Result<(), Refusal> {
    match (text.chars().count(), text.is_ascii()) {
        (0..=2, _) => Ok(()),
        (_, true) => Err(too_long()),
        (_, false) => Err(Refusal::unported("counting the letters of this monogram")),
    }
}

/// Joining a group whose every thread sleeps puts the newcomer to sleep too.
fn refuse_joining_sleepers(
    connection: &Connection,
    payload: &Value,
    thread: &Value,
    now: EpochMillis,
) -> Result<(), Refusal> {
    let group = &payload["group"];
    let sleeps = time(&thread["snoozedUntil"]).is_some_and(|until| until > now);
    if group.is_null()
        || same(group, &thread["group"], "id")
        || sleeps
        || ["archivedAt", "pinnedAt", "settledAt"]
            .iter()
            .any(|field| !thread[*field].is_null())
        || thread["settledOverride"] == "settled"
    {
        return Ok(());
    }
    let (members, awake): (i64, i64) = connection
        .prepare_cached(
            "SELECT COUNT(*), COUNT(*) FILTER (
                 WHERE COALESCE(json_extract(payload_json, '$.snoozedUntil'), '') <= ?2)
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND archived_at IS NULL
               AND json_extract(payload_json, '$.group.id') = ?1
               AND json_extract(payload_json, '$.settledAt') IS NULL
               AND json_extract(payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
               AND json_extract(payload_json, '$.lineage.sideChat') IS NOT 1
               AND json_extract(payload_json, '$.lineage.workflowStep') IS NOT 1",
        )?
        .query_row((thread::text(&group["id"]), to_iso(now)), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    match members > 0 && awake == 0 {
        true => Err(Refusal::unported("joining a group that is snoozed")),
        false => Ok(()),
    }
}

/// Equal whatever the order of the names. None and an empty list read alike.
fn same_tools(left: &Value, right: &Value) -> bool {
    ["mcpServers", "skills"].iter().all(|kind| {
        let of = |tools: &Value| tools[*kind].as_object().cloned().unwrap_or_default();
        of(left) == of(right)
    })
}

fn check_metadata(
    connection: &Connection,
    call: Call,
    payload: &Value,
    thread: &Value,
) -> Result<(), Refusal> {
    for (expected, field, name) in [
        ("expectedWorktreePath", "worktreePath", "worktree"),
        ("expectedBranch", "branch", "branch"),
    ] {
        if payload
            .get(expected)
            .is_some_and(|expected| *expected != thread[field])
        {
            return Err(call.refused_thread(&format!(
                "{name} changed before the metadata update could be applied."
            )));
        }
    }
    if payload["expectedEmpty"] == true && is_used(connection, call.thread)? {
        return Err(call.refused_thread("is no longer empty."));
    }
    let unported = [
        ("continuation", "moving a running turn to another worktree"),
        ("linkedPullRequest", "linking a pull request"),
        ("limitRecovery", "resuming after a provider's usage limit"),
    ];
    for (field, what) in unported {
        if given(payload, field).is_some() {
            return Err(Refusal::unported(what));
        }
    }
    if payload["regenerateTitle"] == true {
        return Err(Refusal::unported("writing a title with a provider"));
    }
    if payload.get("linkedPullRequest").is_some() {
        return Err(Refusal::unported("unlinking a pull request"));
    }
    Ok(())
}

pub(super) fn is_used(connection: &Connection, thread: &str) -> Result<bool, rusqlite::Error> {
    Ok(exists(connection, "runs WHERE thread_id = ?1", thread)?
        || exists(connection, "messages WHERE thread_id = ?1", thread)?)
}

fn update_metadata(
    payload: &Value,
    was: &Value,
    change: &mut Change,
    at: &str,
) -> Result<(), Refusal> {
    if let Some(title) = given(payload, "title") {
        change
            .set("title", title.clone())
            .set("titleRenamed", true)
            .clear(&["titleRegeneration"]);
    }
    if payload["regenerateTitle"] == false {
        change.clear(&["titleRegeneration"]);
    }
    for field in ["branch", "worktreePath"] {
        if let Some(value) = payload.get(field) {
            change.set(field, value.clone());
        }
    }
    if payload.get("limitRecovery").is_some() {
        change.clear(&["limitRecovery"]);
        let recovery = &was["limitRecovery"];
        let until = time(&was["snoozedUntil"]);
        if recovery["snooze"] == true && until.is_some() && until == time(&recovery["resetAt"]) {
            wake(change, true, at);
        }
    }
    Ok(())
}

/// Issue keys are numbers, or words like ENG-7 that either case may spell.
fn issue_key(issue: &Value) -> [String; 4] {
    let folded =
        |field: &str| crate::contract_data::js_trim(thread::text(&issue[field])).to_lowercase();
    [
        thread::text(&issue["tracker"]).to_owned(),
        folded("host"),
        folded("scope"),
        folded("key"),
    ]
}

/// Answers whether the thread's issues changed.
fn set_issue(thread: &mut Value, payload: &Value, links: bool, at: &str) -> bool {
    let key = issue_key(payload);
    let mut issues = thread["issues"].as_array().cloned().unwrap_or_default();
    let known = issues.iter().any(|issue| issue_key(issue) == key);
    if known == links {
        return false;
    }
    if links {
        issues.push(json!({
            "tracker": payload["tracker"],
            "host": key[1],
            "scope": payload["scope"],
            "key": payload["key"],
            "projectId": payload["projectId"],
            "url": payload["url"],
            "displayKey": payload["displayKey"],
            "title": payload["title"],
            "source": payload["source"],
            "linkedAt": at,
        }));
    } else {
        issues.retain(|issue| issue_key(issue) != key);
    }
    thread["issues"] = issues.into();
    true
}
