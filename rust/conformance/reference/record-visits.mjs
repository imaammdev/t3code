// Records visits to every thread of a running server, and the rows they leave. It writes, so
// point the server at a copy of its state that nothing else reads.
//   REFERENCE_TOKEN=<token> STARTUP_STATE_DIR=<userdata> node record-visits.mjs <base-url> <out.json>

import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { narrow, push, save, unary } from "./probe.mjs";

const db = new NodeSqlite.DatabaseSync(
  NodePath.join(process.env.STARTUP_STATE_DIR, "statev2.sqlite"),
  { readOnly: true },
);
const all = (sql, ...params) => db.prepare(sql).all(...params);
const threads = all(
  `SELECT thread_id AS id, deleted_at AS deleted FROM orchestration_v2_projection_threads
   ORDER BY thread_id`,
);
const head = all("SELECT MAX(sequence) AS at FROM orchestration_events")[0].at;
const started = Date.now();
const LATER = "2027-06-01T12:00:00.000Z";

let count = 0;
const send = async (name, command, bearer) => {
  const commandId = `visit-command-${count++}`;
  push(
    await unary(
      `visit: ${name}`,
      "orchestration.dispatchCommand",
      { type: "thread.visit", commandId, visitedAt: LATER, opened: true, ...command },
      bearer,
    ),
  );
};

for (const [index, { id }] of threads.entries()) {
  await send(`opened ${id}`, {
    threadId: id,
    ...(index % 3 === 0 ? { searchQuery: `  "Größe №${index}” ØL ` } : {}),
  });
}
const [first, second] = threads.filter(({ deleted }) => deleted === null).map(({ id }) => id);
await send("again", { threadId: first });
await send("again, found by its name", { threadId: first, searchQuery: "Command OUTPUT" });
await send("again, with a long search", { threadId: first, searchQuery: "é日本語 ".repeat(20) });
await send("again, with a blank search", { threadId: first, searchQuery: "  “ ” " });
await send("not opened", { threadId: second, opened: false, visitedAt: "2027-06-02T00:00:00Z" });
await send("not opened, in the past", {
  threadId: second,
  opened: false,
  visitedAt: "2020-01-01T00:00:00Z",
});
await send("opened in the past", { threadId: second, visitedAt: "2020-01-01T00:00:00.000Z" });
await send("with a zone", { threadId: second, visitedAt: "2027-06-03T01:02:03.456+07:00" });
await send("no word of opening", { threadId: second, opened: undefined });
await send("null options", { threadId: second, opened: null, searchQuery: null });
await send("spaces around ids", { threadId: ` ${second} `, commandId: " visit-spaced " });
await send("the same command", { threadId: threads[0].id, commandId: "visit-command-0" });
await send("a command of another thread", { threadId: second, commandId: "visit-command-0" });
await send("missing thread", { threadId: "thread:missing", commandId: "visit-missing" });
await send("missing thread again", { threadId: "thread:missing", commandId: "visit-missing" });
await send("bad time", { threadId: second, visitedAt: "yesterday", commandId: "visit-bad-time" });
await send("blank thread", { threadId: " " });
await send("blank command", { threadId: second, commandId: "" });
await send("no time", { threadId: second, visitedAt: undefined });
await send("a search too long", { threadId: second, searchQuery: "a".repeat(201) });
if (narrow) await send("denied", { threadId: second }, narrow);

// The server's clock, and what depends on it, differ from run to run.
const isNow = (at) => at >= started - 1000 && at <= Date.now() + 1000;
const steady = (value, key = "") => {
  if (Array.isArray(value)) return value.map((item) => steady(item));
  if (value !== null && typeof value === "object")
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, steady(v, k)]));
  if (typeof value === "number") {
    if (key === "score") return Math.round(value * 1e4) / 1e4;
    return isNow(value) ? "<now>" : value;
  }
  if (typeof value !== "string") return value;
  if (key.endsWith("_json")) return JSON.stringify(steady(JSON.parse(value)));
  if (/^\d{4}-\d\d-\d\dT[\d:]+\.\d{3}Z$/.test(value) && isNow(Date.parse(value))) return "<now>";
  return value
    .replace(
      /^event:[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
      "<event>",
    )
    .replace(/^event-log-run:[0-9a-f]{16}$/, "<run>");
};
const rows = (name, sql, ...params) =>
  push({
    name: `rows: ${name}`,
    items: all(sql, ...params).map((row) => steady({ ...row })),
    exit: null,
  });
rows("events", "SELECT * FROM orchestration_events WHERE sequence > ? ORDER BY sequence", head);
rows("receipts", "SELECT * FROM orchestration_command_receipts ORDER BY command_id");
rows("threads", "SELECT * FROM orchestration_v2_projection_threads ORDER BY thread_id");
rows("metadata", "SELECT * FROM orchestration_v2_projection_metadata ORDER BY rowid");
const TABLES = "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name";
push({
  name: "rows: how many in each table",
  items: all(TABLES).map(({ name }) => [name, all(`SELECT COUNT(*) AS n FROM "${name}"`)[0].n]),
  exit: null,
});
save();
