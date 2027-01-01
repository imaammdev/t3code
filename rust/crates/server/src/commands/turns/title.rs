//! Naming a thread after its first message.

use super::*;

const KIND: &str = "thread.title.regeneration.complete";

impl Commands {
    /// This server has no model to write a title with, so the thread keeps the
    /// one it was sent with, as it does when the original gets none.
    pub(super) fn keep_title(&self, thread: &str, asked_by: &str) -> Result<(), String> {
        let command = format!("{asked_by}:title-complete");
        let call = Call {
            command: &command,
            kind: KIND,
            thread,
        };
        let done = self.write(|database| {
            commit::whole(database, |connection| {
                commit::thread_command(connection, call, now_millis(), |connection, now| {
                    let mut thread = thread::stored_thread(connection, thread)
                        .map_err(|error| Refusal::of_thread(thread, error))?;
                    let mut plan = Plan {
                        may_be_empty: true,
                        ..Plan::default()
                    };
                    let is_awaited = thread["titleRegeneration"]["requestId"] == asked_by;
                    if thread["deletedAt"].is_null() && is_awaited {
                        let at = to_iso(now);
                        let fields = json!({
                            "titleRenamed": false, "titleRegeneration": null, "updatedAt": at,
                        });
                        thread = with(&thread, fields);
                        plan.facts
                            .push(of_thread("thread.metadata-updated", &thread, &at));
                    }
                    Ok(plan)
                })
            })
        });
        match done {
            Ok(_) | Err(Refusal::Told { .. }) => Ok(()),
            Err(Refusal::Failed(error)) => Err(error.to_string()),
            Err(Refusal::Unported(reason)) => Err(reason),
        }
    }
}
