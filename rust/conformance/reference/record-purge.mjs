// Deletes a thread that has content of every kind, and records what is left of it, of one that a
// purge never reached, and what followers are told. It writes: use a copy without `compacted-at-v2`.
//   REFERENCE_TOKEN=<token> STARTUP_STATE_DIR=<userdata> node record-purge.mjs <base-url> <out.json>

import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

import { connect, push, save } from "./probe.mjs";

const stateDir = process.env.STARTUP_STATE_DIR;
const db = new NodeSqlite.DatabaseSync(NodePath.join(stateDir, "statev2.sqlite"));
db.exec("PRAGMA busy_timeout = 5000");
const all = (sql, ...params) => db.prepare(sql).all(...params);
const started = Date.now();
const wait = (ms) => NodeTimersPromises.setTimeout(ms);
const AT = "2026-01-01T00:00:00.000Z";

const [gone, swept] = all(
  `SELECT run.thread_id AS id, COUNT(*) AS runs FROM orchestration_v2_projection_runs AS run
   JOIN orchestration_v2_projection_threads AS thread USING (thread_id)
   WHERE thread.archived_at IS NULL AND thread.deleted_at IS NULL
   GROUP BY run.thread_id HAVING SUM(run.status NOT IN ('completed', 'failed')) = 0
   ORDER BY run.thread_id LIKE 'fixture%', runs DESC, run.thread_id`,
).map(({ id }) => id);

const put = (table, row) => {
  const names = Object.keys(row);
  db.prepare(
    `INSERT INTO ${table} (${names.join(", ")}) VALUES (${names.map(() => "?").join(", ")})`,
  ).run(...Object.values(row));
};
const file = (name) => {
  const at = NodePath.join(stateDir, name);
  NodeFS.mkdirSync(NodePath.dirname(at), { recursive: true });
  NodeFS.writeFileSync(at, "secret words");
};

const UUID = "00000000-0000-4000-8000-00000000000";
const encoded = (text) => Buffer.from(text).toString("base64url");
const plant = (thread, n) => {
  const message = all(
    "SELECT * FROM orchestration_v2_projection_messages WHERE thread_id = ? LIMIT 1",
    thread,
  )[0];
  const image = `gone${n}-${UUID}1`;
  const document = `gone${n}-${UUID}2-docx`;
  put("orchestration_v2_projection_messages", {
    ...message,
    message_id: `planted-${n}`,
    payload_json: JSON.stringify({
      ...JSON.parse(message.payload_json),
      id: `planted-${n}`,
      text: "secret words",
      attachments: [
        { type: "image", id: image, name: "a.png", mimeType: "image/png", sizeBytes: 1 },
        { type: "file", id: document, name: "b.docx", mimeType: "x/y", sizeBytes: 1 },
      ],
    }),
  });
  file(`attachments/${image}.png`);
  file(`attachments/${image}.png.txt`);
  file(`attachments/${document}.docx`);
  file(`attachments/${document}.docx-v3.txt`);
  file(`attachments/kept${n}-${UUID}3.png`);
  const legacy = thread.replaceAll(/[^a-zA-Z0-9._-]/g, "_");
  file(`logs/terminals/${legacy}.log`);
  file(`logs/terminals/terminal_${encoded(thread)}.log`);
  file(`logs/terminals/terminal_${encoded(thread)}_${encoded("term-2")}.log`);
  file(`logs/terminals/terminal_${encoded(`${thread}1`)}_${encoded("term-2")}.log`);
  put("mcp_app_model_context", {
    thread_id: thread,
    item_id: "i",
    server: "s",
    tool: "t",
    text: "secret words",
    updated_at: AT,
  });
  put("orchestration_v2_projection_metadata", {
    projection_name: `expired-output:${thread}`,
    schema_version: 1,
    last_sequence: 1,
    updated_at: AT,
  });
  const effect = {
    thread_id: thread,
    attempt_count: 1,
    available_at: AT,
    created_at: AT,
    updated_at: AT,
    completed_at: AT,
  };
  for (const [status, request] of [
    ["succeeded", { type: "thread-title.generate" }],
    ["cancelled", { type: "provider-turn.start" }],
    ["failed", { type: "provider-session.apply-thread-title", title: "secret words" }],
  ])
    put("orchestration_v2_effect_outbox", {
      ...effect,
      effect_id: `planted-${status}-${n}`,
      command_id: `planted-${n}`,
      effect_type: request.type,
      payload_json: JSON.stringify(request),
      status,
      last_error: status === "failed" ? "secret words" : null,
    });
  const task = {
    title: "secret words",
    prompt: "secret words",
    enabled: 0,
    schedule_json: JSON.stringify({ type: "webhook" }),
    project_id: "p",
    workspace_strategy_json: "{}",
    model_selection_json: "{}",
    runtime_mode: "full-access",
    interaction_mode: "default",
    created_by: "user",
    creation_source: "web",
    created_at: AT,
    updated_at: AT,
    last_run_status: "succeeded",
    run_count: 1,
  };
  put("scheduled_tasks", { ...task, task_id: `of-${n}`, thread_id: thread });
  put("scheduled_tasks", {
    ...task,
    task_id: `waits-${n}`,
    pending_outcome_thread_id: thread,
    pending_outcome_message_id: "m",
    last_run_queued: 1,
  });
  put("scheduled_task_webhook_deliveries", {
    delivery_id: `of-${n}`,
    task_id: `of-${n}`,
    received_at: AT,
    method: "POST",
    query: "",
    headers_json: "{}",
    body: "secret words",
    body_bytes: 1,
    body_truncated: 0,
    outcome: "accepted",
    signature_verified: 0,
    missing_fields_json: "[]",
  });
};

const isNow = (at) => at >= started - 60_000 && at <= Date.now() + 1000;
const steady = (value) =>
  JSON.parse(
    JSON.stringify(value)
      .replaceAll(/\d{4}-\d\d-\d\dT[\d:]+\.\d{3}Z/g, (text) =>
        isNow(Date.parse(text)) ? new Date(0).toISOString() : text,
      )
      .replaceAll(/event:[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f-]{21}/g, "<event>")
      .replaceAll(/event-log-run:[0-9a-f]{16}/g, "<run>")
      .replaceAll(/orchestration-v2:\d+/g, "<worker>"),
  );
const rows = (name, items) =>
  push({ name, items: items.map((row) => steady({ ...row })), exit: null });

const tables = all(
  `SELECT name FROM sqlite_schema AS known WHERE type = 'table'
     AND EXISTS (SELECT 1 FROM pragma_table_info(known.name) WHERE name = 'thread_id')
   ORDER BY name`,
).map(({ name }) => name);
const dump = (when, thread) => {
  for (const table of tables)
    rows(
      `rows ${when}: ${table}`,
      all(`SELECT * FROM "${table}" WHERE thread_id = ? ORDER BY 1, 2`, thread),
    );
  rows(
    `rows ${when}: orchestration_events`,
    all("SELECT * FROM orchestration_events WHERE stream_id = ? ORDER BY sequence", thread),
  );
  rows(`rows ${when}: scheduled_tasks`, all("SELECT * FROM scheduled_tasks ORDER BY task_id"));
  rows(
    `rows ${when}: deliveries`,
    all("SELECT * FROM scheduled_task_webhook_deliveries ORDER BY delivery_id"),
  );
  rows(
    `rows ${when}: metadata`,
    all(
      `SELECT * FROM orchestration_v2_projection_metadata
       WHERE projection_name LIKE 'expired-output:%' ORDER BY projection_name`,
    ),
  );
};
const files = (when) =>
  push({
    name: `files ${when}`,
    items: ["attachments", "logs/terminals"].map((directory) =>
      NodeFS.readdirSync(NodePath.join(stateDir, directory)).toSorted(),
    ),
    exit: null,
  });

plant(gone, 1);
const connection = await connect();
const followers = [
  connection.subscribe("live: shell", "orchestration.subscribeShell", {}),
  connection.subscribe("live: the thread", "orchestration.subscribeThread", { threadId: gone }),
];
await wait(3000);
dump("before deleting", gone);
files("before deleting");
const answer = await connection.call("delete", "orchestration.dispatchCommand", {
  type: "thread.delete",
  commandId: "purge-1",
  threadId: gone,
});
push(steady(answer));
await wait(4000);
dump("after deleting", gone);
files("after deleting");
const later = connection.subscribe("later: the thread", "orchestration.subscribeThread", {
  threadId: gone,
});
await wait(2000);

plant(swept, 2);
db.prepare("UPDATE orchestration_v2_projection_threads SET deleted_at = ? WHERE thread_id = ?").run(
  AT,
  swept,
);
const isSwept = () =>
  all("SELECT title FROM orchestration_v2_projection_threads WHERE thread_id = ?", swept)[0]
    .title === "Deleted thread";
for (let tries = 0; tries < 240 && !isSwept(); tries += 1) await wait(500);
await wait(1000);
dump("after the sweep", swept);
files("after the sweep");
// The whole list is sent again whenever a repository is looked up, which has no part in this.
for (const { heardAt: _at, items, ...probe } of [...followers, later])
  push(steady({ ...probe, items: items.filter(({ kind }) => kind !== "snapshot") }));
save(1);
connection.close();
db.close();
process.exit(0);
