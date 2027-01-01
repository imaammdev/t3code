// Scenes that recorders play: what the followers of a server are told, the event log, the
// projections and the outbox after each step. ONLY=<words> keeps the steps of some scenes.
//   STATE=<userdata> names the state of the server that is recorded; the rest is in probe.mjs.

import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

import { connect, push } from "./probe.mjs";

export const DISPATCH = "orchestration.dispatchCommand";
export const REPLAY = "devReplay";
const db = new NodeSqlite.DatabaseSync(NodePath.join(process.env.STATE, "statev2.sqlite"));
db.exec("PRAGMA busy_timeout = 5000");
export const all = (sql, ...params) => db.prepare(sql).all(...params);
const head = all("SELECT MAX(sequence) AS at FROM orchestration_events")[0].at;
export const only = process.env.ONLY?.split(" ");

export const THREAD_WEB = {
  requestCompletionMarker: true,
  acceptBoundedSnapshot: true,
  acceptDeferredWork: true,
  acceptDeferredTurns: true,
  acceptCompactTurnItems: true,
  acceptDedupedBodies: true,
  acceptCompactIds: true,
  acceptTextDeltas: true,
  acceptCompactItemBodies: true,
  acceptPrunedOffWindowMessages: true,
  acceptHistoryGap: true,
};
export const SHELL_WEB = {
  requestCompletionMarker: true,
  compactShell: true,
  compactIds: true,
  omitIdleSubagents: true,
  omitOlderSettled: true,
  acceptShellDeltas: true,
};

// What differs on every run: random ids are numbered as each scene first shows them, and times,
// durations, and the log's name and places in it, are left out.
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
const numbers = new Map();
const number = (id) => {
  if (!numbers.has(id)) numbers.set(id, `<id ${numbers.size + 1}>`);
  return numbers.get(id);
};
// A branch named for the time being, and the folder of its worktree.
const TEMPORARY = /\bt3[-/][0-9a-f]{8}(-[0-9a-f]{16})?\b/g;
const text = (value) =>
  value
    .replace(/event:[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f-]{21}/g, "<event>")
    .replace(UUID, number)
    .replace(TEMPORARY, number)
    .replace(/\d{4}-\d\d-\d\dT[\d:]+\.\d{3}Z/g, "<time>");
const DROPPED = new Set([
  "deliveredInstructions",
  "eventLogId",
  "sequence",
  "snapshotSequence",
  "stream_version",
]);
const isTime = (value) => value > 1.7e12 && value < 2e12;
/** The thread a scene is about, the provider it asks, and whether its turn is cut off while it
 *  streams: it then keeps as much text as had arrived. */
export const now = { thread: "", cut: false, provider: REPLAY };
export const masked = (value, key = "") => {
  if (Array.isArray(value)) return value.map((item) => masked(item, key));
  if (value !== null && typeof value === "object")
    return Object.fromEntries(
      Object.entries(value)
        .filter(([name]) => !DROPPED.has(name))
        .map(([name, inner]) => {
          const isSpoken = value.role === "assistant" || value.type === "assistant_message";
          return now.cut && name === "text" && isSpoken
            ? [name, "<cut>"]
            : [name, masked(inner, name)];
        }),
    );
  if (typeof value === "number") return isTime(value) ? 0 : key === "durationMs" ? 0 : value;
  if (typeof value !== "string") return value;
  if (key.endsWith("_json") && value !== "") return masked(JSON.parse(value));
  return text(value);
};
const isStreaming = (item) => {
  const written = JSON.stringify(item);
  return /\\?"streaming\\?":true|"(type|kind)":"[a-z.-]*delta"/i.test(written);
};
export const seen = { streamed: 0 };
const kept = (items) => {
  const settled = items.filter((item) => !isStreaming(item));
  seen.streamed += items.length - settled.length;
  const shown = settled.map((item) => masked(item));
  // A streaming update only moves times in the thread's row, so what it leaves repeats.
  return shown.filter((item, index) => JSON.stringify(item) !== JSON.stringify(shown[index - 1]));
};

export const PROJECTIONS = all(
  `SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'orchestration_v2_projection_%'
   ORDER BY name`,
)
  .map(({ name }) => name)
  .filter((name) =>
    all(`PRAGMA table_info(${name})`).some((column) => column.name === "thread_id"),
  );
const OUTBOX = `SELECT effect_id, command_id, thread_id, effect_type, status, attempt_count, last_error,
  payload_json FROM orchestration_v2_effect_outbox WHERE thread_id = ? ORDER BY rowid`;
const RECEIPTS = `SELECT command_id, command_type, status, error FROM orchestration_command_receipts
  WHERE command_id LIKE ? ORDER BY command_id`;
const ordered = (rows) =>
  rows
    .map((row) => JSON.stringify(row))
    .sort()
    .map((row) => JSON.parse(row));

export const web = await connect();
export const observer = await connect();
export const followers = [];
export const follow = (name, tag, payload) => {
  const probe = observer.subscribe(name, tag, payload);
  followers.push({ name, probe, told: 0 });
};
export const quiet = async (still, most = 10_000) => {
  const from = Date.now();
  while (Date.now() - from < most) {
    if (Date.now() - Math.max(from, ...followers.map(({ probe }) => probe.heardAt)) >= still)
      return;
    await NodeTimersPromises.setTimeout(25);
  }
};
export const until = async (name, holds, most = 90_000) => {
  const from = Date.now();
  while (Date.now() - from < most) {
    if (holds()) return;
    await NodeTimersPromises.setTimeout(20);
  }
  console.log(`gave up waiting: ${name}`);
};
export const rest = (thread) =>
  until(`${thread} at rest`, () => {
    const busy = all(
      `SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?
         AND status IN ('preparing', 'starting', 'running', 'waiting')
       UNION ALL SELECT 1 FROM orchestration_v2_effect_outbox WHERE thread_id = ?
         AND status IN ('pending', 'running')`,
      thread,
      thread,
    );
    return busy.length === 0;
  });
export const asked = (thread) =>
  all(
    `SELECT payload_json AS p FROM orchestration_v2_projection_runtime_requests
     WHERE thread_id = ? AND status = 'pending'`,
    thread,
  ).map(({ p }) => JSON.parse(p))[0];
export const waits = (thread) => until(`${thread} asks`, () => asked(thread) !== undefined);
export const runs = (thread) =>
  all(
    `SELECT run_id AS id, status FROM orchestration_v2_projection_runs WHERE thread_id = ?
     ORDER BY ordinal`,
    thread,
  );

let at = head;
let count = 0;
export const note = async (name) => {
  await quiet(700);
  const events = all("SELECT * FROM orchestration_events WHERE sequence > ? ORDER BY sequence", at);
  at = events.at(-1)?.sequence ?? at;
  const rows = events.map(({ event_id: _id, causation_event_id: _cause, ...row }) => row);
  push({ name: `${name}: events`, transcript: kept(rows) });
  const answers = pending.splice(0);
  if (answers.length > 0)
    push({ name: `${name}: answers`, transcript: answers.map((a) => masked(a)) });
  for (const follower of followers) {
    const items = follower.probe.items.slice(follower.told);
    follower.told = follower.probe.items.length;
    push({ name: `${name}: ${follower.name}`, transcript: kept(items) });
  }
  for (const table of PROJECTIONS) {
    const found = all(`SELECT * FROM ${table} WHERE thread_id = ?`, now.thread);
    if (found.length === 0) continue;
    const short = table.replace("orchestration_v2_projection_", "");
    push({ name: `${name}: rows of ${short}`, transcript: ordered(masked(found)) });
  }
  push({ name: `${name}: outbox`, transcript: masked(all(OUTBOX, now.thread)) });
};
export const pending = [];
export const command = async (type, more = {}) => {
  const commandId = `cmd-turns-${count++}`;
  const sent = { type, commandId, threadId: now.thread, ...more };
  const answer = (await web.call(type, DISPATCH, sent)).transcript[1].frame.exit;
  const receipt = all(RECEIPTS, commandId);
  pending.push({
    type,
    answer: answer._tag === "Success" ? "accepted" : answer,
    receipt,
  });
  return answer;
};
export const selection = (model) => ({ instanceId: now.provider, model });
export const say = (message, model, more = {}) =>
  command("message.dispatch", {
    createdBy: "user",
    creationSource: "web",
    messageId: `message:${now.thread}:${message}`,
    text: message,
    attachments: [],
    ...(model === undefined ? {} : { modelSelection: selection(model) }),
    dispatchMode: { type: "start_immediately" },
    ...more,
  });
export const respond = (more) =>
  command("runtime-request.respond", { requestId: asked(now.thread).id, ...more });
export const scene = async (name, play) => {
  if (only && !only.some((word) => name.includes(word))) return;
  for (const { probe } of followers.splice(2)) probe.items.length = 0;
  for (const follower of followers) follower.told = follower.probe.items.length;
  now.cut = false;
  numbers.clear();
  console.log(`-- ${name}`);
  await play(name);
};
