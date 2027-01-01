// Plays turns with the development replay provider while followers listen, and records the answers,
// what each was sent, the event log, the projections and the outbox after each step. It writes:
// use a copy of the state. ONLY=<words> keeps the steps of some threads.
//   REFERENCE_TOKEN=<token> [NARROW_TOKEN=…] STATE=<userdata> WORK=<empty dir> node record-turns.mjs <base-url> <out.json>

import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

import { connect, narrow, push, save, unary } from "./probe.mjs";

const DISPATCH = "orchestration.dispatchCommand";
const REPLAY = "devReplay";
const db = new NodeSqlite.DatabaseSync(NodePath.join(process.env.STATE, "statev2.sqlite"));
db.exec("PRAGMA busy_timeout = 5000");
const all = (sql, ...params) => db.prepare(sql).all(...params);
const head = all("SELECT MAX(sequence) AS at FROM orchestration_events")[0].at;
const only = process.env.ONLY?.split(" ");

const THREAD_WEB = {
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
const SHELL_WEB = {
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
const text = (value) =>
  value
    .replace(/event:[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f-]{21}/g, "<event>")
    .replace(UUID, (id) => {
      if (!numbers.has(id)) numbers.set(id, `<id ${numbers.size + 1}>`);
      return numbers.get(id);
    })
    .replace(/\d{4}-\d\d-\d\dT[\d:]+\.\d{3}Z/g, "<time>");
const DROPPED = new Set([
  "deliveredInstructions",
  "eventLogId",
  "sequence",
  "snapshotSequence",
  "stream_version",
]);
const isTime = (value) => value > 1.7e12 && value < 2e12;
/** A turn cut off while it streams keeps as much text as had arrived. */
let cut = false;
const masked = (value, key = "") => {
  if (Array.isArray(value)) return value.map((item) => masked(item, key));
  if (value !== null && typeof value === "object")
    return Object.fromEntries(
      Object.entries(value)
        .filter(([name]) => !DROPPED.has(name))
        .map(([name, inner]) => {
          const isSpoken = value.role === "assistant" || value.type === "assistant_message";
          return cut && name === "text" && isSpoken ? [name, "<cut>"] : [name, masked(inner, name)];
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
const seen = { streamed: 0 };
const kept = (items) => {
  const settled = items.filter((item) => !isStreaming(item));
  seen.streamed += items.length - settled.length;
  const shown = settled.map((item) => masked(item));
  // A streaming update only moves times in the thread's row, so what it leaves repeats.
  return shown.filter((item, index) => JSON.stringify(item) !== JSON.stringify(shown[index - 1]));
};

const PROJECTIONS = all(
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

const web = await connect();
const observer = await connect();
const followers = [];
const follow = (name, tag, payload) => {
  const probe = observer.subscribe(name, tag, payload);
  followers.push({ name, probe, told: 0 });
};
const quiet = async (still, most = 10_000) => {
  const from = Date.now();
  while (Date.now() - from < most) {
    if (Date.now() - Math.max(from, ...followers.map(({ probe }) => probe.heardAt)) >= still)
      return;
    await NodeTimersPromises.setTimeout(25);
  }
};
const until = async (name, holds, most = 90_000) => {
  const from = Date.now();
  while (Date.now() - from < most) {
    if (holds()) return;
    await NodeTimersPromises.setTimeout(20);
  }
  console.log(`gave up waiting: ${name}`);
};
const rest = (thread) =>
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
const asked = (thread) =>
  all(
    `SELECT payload_json AS p FROM orchestration_v2_projection_runtime_requests
     WHERE thread_id = ? AND status = 'pending'`,
    thread,
  ).map(({ p }) => JSON.parse(p))[0];
const waits = (thread) => until(`${thread} asks`, () => asked(thread) !== undefined);
const runs = (thread) =>
  all(
    `SELECT run_id AS id, status FROM orchestration_v2_projection_runs WHERE thread_id = ?
     ORDER BY ordinal`,
    thread,
  );

let at = head;
let count = 0;
let current = "";
const note = async (name) => {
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
    const found = all(`SELECT * FROM ${table} WHERE thread_id = ?`, current);
    if (found.length === 0) continue;
    const short = table.replace("orchestration_v2_projection_", "");
    push({ name: `${name}: rows of ${short}`, transcript: ordered(masked(found)) });
  }
  push({ name: `${name}: outbox`, transcript: masked(all(OUTBOX, current)) });
};
const pending = [];
const command = async (type, more = {}) => {
  const commandId = `cmd-turns-${count++}`;
  const sent = { type, commandId, threadId: current, ...more };
  const answer = (await web.call(type, DISPATCH, sent)).transcript[1].frame.exit;
  const receipt = all(RECEIPTS, commandId);
  pending.push({
    type,
    answer: answer._tag === "Success" ? "accepted" : answer,
    receipt,
  });
  return answer;
};
const selection = (model) => ({ instanceId: REPLAY, model });
const say = (message, model, more = {}) =>
  command("message.dispatch", {
    createdBy: "user",
    creationSource: "web",
    messageId: `message:${current}:${message}`,
    text: message,
    attachments: [],
    ...(model === undefined ? {} : { modelSelection: selection(model) }),
    dispatchMode: { type: "start_immediately" },
    ...more,
  });
const respond = (more) =>
  command("runtime-request.respond", { requestId: asked(current).id, ...more });
/** A project in a repository of its own, a thread in it, and followers of the thread. */
const open = async (name, model, { git = true, flags = true, ...more } = {}) => {
  const root = NodePath.join(process.env.WORK, name);
  NodeFS.mkdirSync(root, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(root, "a.txt"), "a\n");
  const run = (...args) => NodeChildProcess.execFileSync("git", args, { cwd: root });
  if (git) {
    run("init", "-q", "-b", "main");
    run("add", ".");
    run("-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-qm", "one");
  }
  const project = `turns-${name}`;
  await web.call("project", "projects.mutate", {
    type: "project.create",
    commandId: `cmd-${project}`,
    projectId: project,
    title: name,
    workspaceRoot: root,
  });
  current = `thread:turns-${name}`;
  await command("thread.create", {
    createdBy: "user",
    creationSource: "web",
    projectId: project,
    title: "New thread",
    modelSelection: selection(model),
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    ...more,
  });
  const THREAD = "orchestration.subscribeThread";
  follow(`${name}, no flags`, THREAD, { threadId: current });
  if (flags)
    follow(`${name}, as the web client asks`, THREAD, { threadId: current, ...THREAD_WEB });
  await quiet(700);
};
const scene = async (name, play) => {
  if (only && !only.some((word) => name.includes(word))) return;
  for (const { probe } of followers.splice(2)) probe.items.length = 0;
  for (const follower of followers) follower.told = follower.probe.items.length;
  cut = false;
  numbers.clear();
  console.log(`-- ${name}`);
  await play(name);
};

// No real provider may be asked for a title: both are off, and the model named here is not there.
await web.call("settings", "server.updateSettings", {
  patch: {
    providers: { codex: { enabled: false }, claudeAgent: { enabled: false } },
    textGenerationModelSelection: selection("nothing"),
  },
});
follow("shell, no flags", "orchestration.subscribeShell", {});
follow("shell, as the web client asks", "orchestration.subscribeShell", SHELL_WEB);
await quiet(1500);

await scene("plain", async (name) => {
  await open(name, "command-output");
  await say("first");
  await rest(current);
  await note("a turn");
  await say("second");
  await rest(current);
  await note("another turn");
  await say("third", "todo-list");
  await rest(current);
  await note("a turn with another model");
  NodeFS.writeFileSync(NodePath.join(process.env.WORK, name, "b.txt"), "b\nc\n");
  await say("fourth", "command-output");
  await rest(current);
  await note("a turn after a file changed");
  await say("first");
  await note("a message that was already sent");
});
await scene("folder", async (name) => {
  await open(name, "command-output", { git: false });
  await say("first");
  await rest(current);
  await note("a turn in a folder without a repository");
});
for (const model of ["showcase", "multi-turn"])
  await scene(model, async (name) => {
    await open(name, model);
    await say("first");
    await rest(current);
    await note(`the ${model} turn`);
  });
await scene("approval", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  for (const decision of ["accept", "decline", "acceptForSession", "cancel"]) {
    await say(decision);
    await waits(current);
    await note(`asked before ${decision}`);
    await respond({ decision });
    await rest(current);
    await note(`answered with ${decision}`);
  }
  await command("runtime-request.respond", { requestId: "nothing", decision: "accept" });
  const [{ id }] = all(
    `SELECT runtime_request_id AS id FROM orchestration_v2_projection_runtime_requests
     WHERE thread_id = ? ORDER BY created_at`,
    current,
  );
  await command("runtime-request.respond", { requestId: id, decision: "accept" });
  await note("answers to requests that do not wait");
});
await scene("question", async (name) => {
  await open(name, "question");
  await say("first");
  await waits(current);
  await note("a question");
  await respond({ answers: { nothing: "x" } });
  await note("an answer to another question");
  const { id } = JSON.parse(
    all(
      `SELECT payload_json AS p FROM orchestration_v2_projection_turn_items
       WHERE thread_id = ? AND type = 'user_input_request'`,
      current,
    )[0].p,
  ).questions[0];
  await respond({ answers: { [id]: "UI flexibility" } });
  await rest(current);
  await note("an answered question");
  await say("second");
  await waits(current);
  await respond({ decision: "cancel" });
  await rest(current);
  await note("a question turned down");
});
await scene("interrupt", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  await say("first");
  await waits(current);
  await command("run.interrupt", { runId: runs(current).at(-1).id });
  await rest(current);
  await note("interrupted while it asks");
  await command("run.interrupt", { runId: runs(current).at(-1).id });
  await command("run.interrupt", { runId: "nothing" });
  await note("interrupting what has ended");
  await say("second");
  await waits(current);
  await command("run.interrupt", { runId: runs(current).at(-1).id, holdQueue: true });
  await rest(current);
  await note("stopped by a client");
  await say("third", "command-output");
  await rest(current);
  await note("a turn after the stop");
  await command("thread.stop");
  await note("stopping a thread at rest");
});
await scene("cut", async (name) => {
  await open(name, "bench-stream");
  cut = true;
  await say("first");
  const spoken = `SELECT 1 FROM orchestration_events WHERE stream_id = ?
    AND event_type = 'message.updated' AND payload_json LIKE '%"streaming":true%'`;
  await until("text", () => all(spoken, current).length > 2);
  await command("thread.stop");
  await rest(current);
  await note("stopped while it speaks");
});
await scene("early", async (name) => {
  await open(name, "command-output");
  await say("first");
  await command("run.interrupt", { runId: runs(current).at(-1).id });
  await rest(current);
  await note("interrupted before it starts");
  await say("second");
  await rest(current);
  await note("a turn after that");
});
await scene("failing", async (name) => {
  await open(name, "nothing");
  await say("first");
  await rest(current);
  await note("a model that is not there");
  await say("second", "command-output");
  await rest(current);
  await note("a turn after the failure");
});
await scene("queue", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  await say("first");
  await waits(current);
  await say("second", undefined, { deliveryIntent: "auto" });
  await say("third", "command-output", { dispatchMode: { type: "queue_after_active" } });
  await note("two messages wait");
  await command("queued-run.cancel", { runId: runs(current).at(-1).id });
  await command("queued-run.cancel", { runId: runs(current)[0].id });
  await note("one is taken back");
  await respond({ decision: "accept" });
  await until("the next turn", () => runs(current)[1].status === "running");
  await waits(current);
  await note("the queue moves on");
  await say("fourth", "command-output", { deliveryIntent: "auto" });
  await command("thread.stop");
  await rest(current);
  await note("stopped with a message waiting");
  await command("queue.resume");
  await rest(current);
  await note("the queue goes on");
  await command("queue.resume");
  await note("nothing waits");
});
await scene("title", async (name) => {
  await open(name, "command-output");
  await say("first", undefined, { titleSeed: "Find the slow query" });
  await rest(current);
  await note("a first message that names the thread");
});
await scene("away", async (name) => {
  await open(name, "command-output");
  await command("thread.settle");
  await say("first");
  await rest(current);
  await note("a message to a settled thread");
  await command("thread.archive");
  await say("second");
  await command("thread.stop");
  await note("a message to an archived thread");
});
await scene("modes", async (name) => {
  await open(name, "command-output");
  await say("first");
  await rest(current);
  await note("before the modes change");
  await command("thread.runtime-mode.set", { runtimeMode: "approval-required" });
  await note("another runtime mode");
  await say("second");
  await rest(current);
  await note("a turn in that mode");
  await command("thread.settle");
  await note("settled with a session open");
  await say("third");
  await rest(current);
  await note("a turn that wakes it");
  await command("thread.delete");
  await note("deleted with a session open");
});
if (narrow && !only) {
  const base = { commandId: "cmd-narrow", threadId: current };
  const message = { createdBy: "user", creationSource: "web", messageId: "m", attachments: [] };
  const dispatchMode = { type: "start_immediately" };
  for (const payload of [
    { type: "message.dispatch", ...base, ...message, text: "no", dispatchMode },
    { type: "message.dispatch", ...base, ...message, text: "/logout", dispatchMode },
    { type: "run.interrupt", ...base, runId: "r" },
    { type: "thread.stop", ...base },
    { type: "runtime-request.respond", ...base, requestId: "r", decision: "accept" },
    { type: "queue.resume", ...base },
    { type: "queued-run.cancel", ...base, runId: "r" },
  ])
    for (const [who, bearer] of [
      ["reading terminals", narrow],
      ["operating", process.env.OPERATE_TOKEN],
    ])
      if (bearer && (who !== "operating" || payload.text === "/logout"))
        push(
          await unary(
            `only ${who}: ${payload.type} ${payload.text ?? ""}`,
            DISPATCH,
            payload,
            bearer,
          ),
        );
}
if (!only) push({ name: "text was streamed", transcript: [seen.streamed > 20] });
console.log(`${seen.streamed} streaming updates were left out`);
web.close();
observer.close();
save(1);
process.exit(0);
