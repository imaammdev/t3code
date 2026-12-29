// Sends chains of commands on one connection while others follow along, and records the answers,
// what each follower was sent and the rows left behind. It writes: use a copy of the state.
//   REFERENCE_TOKEN=<token> STARTUP_STATE_DIR=<userdata> WORK=<empty dir> node record-commands.mjs <base-url> <out.json>

import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

import { connect, narrow, push, save, stream } from "./probe.mjs";

const stateDir = process.env.STARTUP_STATE_DIR;
const work = process.env.WORK;
const db = new NodeSqlite.DatabaseSync(NodePath.join(stateDir, "statev2.sqlite"));
db.exec("PRAGMA busy_timeout = 5000");
const all = (sql, ...params) => db.prepare(sql).all(...params);
const DISPATCH = "orchestration.dispatchCommand";
const MUTATE = "projects.mutate";
const SHELL = "orchestration.subscribeShell";
const THREAD = "orchestration.subscribeThread";
const headOf = () => all("SELECT MAX(sequence) AS at FROM orchestration_events")[0].at;
const started = Date.now();
const head = headOf();
const logId = () =>
  all(
    `SELECT projection_name AS name FROM orchestration_v2_projection_metadata
     WHERE projection_name LIKE 'event-log-run:%' ORDER BY rowid DESC LIMIT 1`,
  )[0].name.slice("event-log-run:".length);

const SHELL_WEB = {
  requestCompletionMarker: true,
  compactShell: true,
  compactIds: true,
  omitIdleSubagents: true,
  omitOlderSettled: true,
  acceptShellDeltas: true,
};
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

// The server's clock and random ids differ from run to run. A masked time stays decodable.
const MASKED = new Date(0).toISOString();
const isNow = (at) => at >= started - 60_000 && at <= Date.now() + 1000;
const steady = (value, key = "") => {
  // The original reads repositories' identities with git and sends them once known.
  if (key === "repositoryIdentity") return null;
  if (Array.isArray(value))
    return value
      .filter((item) => item?.resolvedRepositoryIdentityRoots === undefined)
      .map((item) => steady(item));
  if (value !== null && typeof value === "object")
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, steady(v, k)]));
  if (typeof value === "number") {
    if (key === "score") return Math.round(value * 100) / 100;
    return isNow(value) ? 0 : value;
  }
  if (typeof value !== "string") return value;
  if (key.endsWith("_json") && value !== "") return JSON.stringify(steady(JSON.parse(value)));
  if (/^\d{4}-\d\d-\d\dT[\d:]+\.\d{3}Z$/.test(value) && isNow(Date.parse(value))) return MASKED;
  return value
    .replace(/^event:[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f-]{21}$/, "<event>")
    .replace(/^event-log-run:[0-9a-f]{16}$/, "<run>")
    .replace(logId(), "<log>");
};

// Every row as it is written, because the original rewrites a deleted thread's soon after.
const WATCHED = {
  outbox: [
    "orchestration_v2_effect_outbox",
    ["INSERT"],
    "effect_id, command_id, thread_id, effect_type, payload_json",
  ],
  events: [
    "orchestration_events",
    ["INSERT"],
    "sequence, event_type, stream_id, stream_version, command_id, correlation_id, actor_kind, payload_json, metadata_json",
  ],
  threads: [
    "orchestration_v2_projection_threads",
    ["INSERT", "UPDATE"],
    "thread_id, title, updated_at, archived_at, deleted_at, payload_json",
  ],
};
for (const [name, [table, on, columns]] of Object.entries(WATCHED)) {
  db.exec(`CREATE TABLE written_${name} AS SELECT ${columns} FROM ${table} WHERE 0`);
  const values = columns.replaceAll(/\w+/g, "NEW.$&");
  for (const event of on)
    db.exec(`CREATE TRIGGER written_${name}_${event} AFTER ${event} ON ${table}
      BEGIN INSERT INTO written_${name} VALUES (${values}); END`);
}

const sender = await connect();
const observer = await connect();
const denied = narrow ? await connect(narrow) : null;
const followers = [];
const follow = (name, tag, payload) => {
  const probe = observer.subscribe(name, tag, payload);
  followers.push(probe);
  return probe;
};
// Waits until every follower has been quiet for longer than any server holds events back.
const settle = async (quiet = 350) => {
  const from = Date.now();
  while (Date.now() - from < 8000) {
    const last = Math.max(from, ...followers.map(({ heardAt }) => heardAt));
    if (Date.now() - last >= quiet) return;
    await NodeTimersPromises.setTimeout(25);
  }
};
let count = 0;
const ask = async (name, tag, command, connection = sender) => {
  const probe = await connection.call(name, tag, { commandId: `cmd-${count++}`, ...command });
  push(steady(probe));
  await settle();
  return probe.transcript[1].frame.exit;
};
const send = (type, threadId, more = {}, name = type) =>
  ask(`${name} ${threadId}`, DISPATCH, { type, threadId, ...more });
const mutate = (type, projectId, more = {}, name = type) =>
  ask(`${name} ${projectId}`, MUTATE, { type, projectId, ...more });

const live = all(
  `SELECT thread_id AS id, project_id AS project, payload_json AS payload
   FROM orchestration_v2_projection_threads
   WHERE deleted_at IS NULL AND archived_at IS NULL ORDER BY thread_id`,
).map((row) => Object.assign(row, { payload: JSON.parse(row.payload) }));
const finished = all(
  `SELECT DISTINCT run.thread_id AS id FROM orchestration_v2_projection_runs AS run
   JOIN orchestration_v2_projection_threads AS thread USING (thread_id)
   WHERE run.status = 'completed' AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
     AND run.thread_id NOT LIKE 'fixture%' ORDER BY run.thread_id`,
).map(({ id }) => id);
const [main] = finished;
const model = live[0].payload.modelSelection;
const DAY = 86_400_000;
const at = (offset) => new Date(started - (started % DAY) + offset * DAY).toISOString();

follow("live: shell, no flags", SHELL, {});
follow("live: shell, as the web client asks", SHELL, SHELL_WEB);
follow("live: shell, compact", SHELL, { compactShell: true });
follow("live: shell, deltas only", SHELL, { acceptShellDeltas: true });
follow("live: thread with runs, no flags", THREAD, { threadId: main });
follow("live: thread with runs, as the web client asks", THREAD, { threadId: main, ...THREAD_WEB });
await settle(3000);

const root = (name) => NodePath.join(work, name);
const make = (name) => {
  NodeFS.mkdirSync(root(name), { recursive: true });
  return root(name);
};

// Projects
await mutate("project.create", "p-one", {
  title: " One ",
  workspaceRoot: ` ${root("one")}/./x/.. `,
  createWorkspaceRootIfMissing: true,
});
await mutate("project.create", "p-one", { title: "Again", workspaceRoot: make("two") });
await mutate("project.create", "p-two", { title: "Taken", workspaceRoot: root("one") });
await mutate("project.create", "p-two", {
  title: "Taken",
  workspaceRoot: root("one"),
  commandId: "cmd-2",
});
await mutate("project.create", "p-two", { title: "Gone", workspaceRoot: root("missing") });
NodeFS.writeFileSync(root("file"), "");
await mutate("project.create", "p-two", { title: "File", workspaceRoot: root("file") });
await mutate("project.create", "p-two", { title: "Two", workspaceRoot: root("two") });
await mutate("project.create", "p-one", {
  title: "One",
  workspaceRoot: root("one"),
  commandId: "cmd-0",
});
await mutate("project.create", " ", { title: "x", workspaceRoot: root("two") });
await mutate("project.create", "p-x", { title: "x" });
await mutate("project.update", "p-one", { title: "Renamed", pinned: true });
await mutate("project.update", "p-one", { pinned: true, archived: true });
await mutate("project.update", "p-one", { pinned: false, archived: false });
await mutate("project.update", "p-one", { faviconPath: "icon.png" });
await mutate("project.update", "p-one", {
  faviconPath: null,
  projectIcon: { kind: "emoji", emoji: "🦀" },
});
await mutate("project.update", "p-one", {
  projectIcon: { kind: "monogram", text: "AB", color: "red" },
});
await mutate("project.update", "p-one", {
  commandId: "p-long",
  projectIcon: { kind: "monogram", text: "ABC", color: "red" },
});
await mutate("project.update", "p-one", { commandId: "p-long", title: "x" });
await mutate("project.update", "p-one", { projectIcon: null });
await mutate("project.update", "p-one", {});
await mutate("project.update", "p-one", { title: "x", commandId: "cmd-0" });
await mutate("project.update", "p-gone", { title: "x" });
await mutate("project.delete", "p-gone");

// Threads
const create = (threadId, more = {}, name) =>
  send(
    "thread.create",
    threadId,
    {
      createdBy: "user",
      creationSource: "web",
      projectId: "p-one",
      title: ` ${threadId} `,
      modelSelection: model,
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      ...more,
    },
    name,
  );
await create("t-1");
follow("live: new thread, no flags", THREAD, { threadId: "t-1" });
follow("live: new thread, as the web client asks", THREAD, { threadId: "t-1", ...THREAD_WEB });
await settle(1000);
await create("t-1");
await create("t-2", {
  titleRenamed: true,
  branch: "main",
  toolOverrides: { mcpServers: { a: false }, skills: {} },
  group: { id: "g", name: "Group", icon: { kind: "emoji", emoji: "🦀" } },
  linkOrigin: undefined,
});
await create("t-3", { createdBy: "agent", creationSource: "mobile" });
await create("t-4", { title: " " });
await create("t-4", { projectId: "p-none" });
const beforeChain = headOf();
await send("thread.pin", "t-1", { orderKey: "a0" });
await send("thread.pin", "t-1", { orderKey: "b0" });
await send("thread.pin.reorder", "t-1", { orderKey: "c0" });
await send("thread.pin.reorder", "t-1", { orderKey: "c0" });
await send("thread.active.reorder", "t-1", { orderKey: "c0" });
await send("thread.archive", "t-1");
await send("thread.archive", "t-1");
for (const type of ["thread.pin", "thread.unpin", "thread.settle", "thread.unsnooze"])
  await send(type, "t-1", { reason: "user" }, `archived: ${type}`);
await send("thread.metadata.update", "t-1", { title: "While archived" });
await send("thread.mark-unread", "t-1");
await send("thread.unarchive", "t-1");
await send("thread.unarchive", "t-1");
await send("thread.unpin", "t-1");
await send("thread.unpin", "t-1");
await send("thread.pin.reorder", "t-1", { orderKey: "d0" });
await send("thread.active.reorder", "t-1", { orderKey: "d0" });
await send("thread.active.reorder", "t-1", { orderKey: "e0" });
await send("thread.settle", "t-1");
await send("thread.settle", "t-1");
await send("thread.active.reorder", "t-1", { orderKey: "f0" });
await send("thread.pin", "t-1");
await send("thread.settle", "t-1", { settledAt: at(-3), expectedLatestRunId: "run:none" });
await send("thread.settle", "t-1", { settledAt: at(-3) });
await send("thread.unsettle", "t-1", { reason: "user" });
await send("thread.unsettle", "t-1", { reason: "user" });
await send("thread.settle", "t-1");
await send("thread.unsettle", "t-1", { reason: "user", restoreUnsettledAt: at(-2) });
await send("thread.settle", "t-1");
await send("thread.unsettle", "t-1", { reason: "user", restoreUnsettledAt: null });
await send("thread.settle", "t-1");
await send("thread.unsettle", "t-1", { reason: "user", restoreUnsettledAt: "nonsense" });
await send("thread.unsettle", "t-1", { reason: "user" });
await send("thread.snooze", "t-1", { snoozedUntil: at(5) });
await send("thread.snooze", "t-1", { snoozedUntil: at(-5) });
await send("thread.snooze", "t-1", { snoozedUntil: "nonsense" });
await send("thread.unsnooze", "t-1", { reason: "user" });
await send("thread.unsnooze", "t-1", { reason: "user" });
await send("thread.snooze", "t-1", { snoozedUntil: at(6) });
await send("thread.pin", "t-1");
await send("thread.unpin", "t-1");
await send("thread.snooze", "t-1", { snoozedUntil: at(6) });
await send("thread.settle", "t-1");
await send("thread.settle", "t-1");
await send("thread.pin", "t-1", { orderKey: "z" });
await send("thread.unpin", "t-1");
for (const enabled of [false, false, true, true])
  await send("thread.auto-settle.set", "t-1", { enabled });
for (const [tag, tagged] of [
  ["later", true],
  ["later", true],
  [" urgent ", true],
  ["later", false],
  ["none", false],
])
  await send("thread.tag.set", "t-1", { tag, tagged }, `tag ${tag} ${tagged}`);
const group = { id: "g2", name: "Two", icon: { kind: "lucide", name: "star", color: "red" } };
await send("thread.group.set", "t-1", { group }, "groups are off:");
const settingsFile = NodePath.join(stateDir, "settings.json");
const settings = JSON.parse(NodeFS.readFileSync(settingsFile, "utf8"));
NodeFS.writeFileSync(settingsFile, JSON.stringify({ ...settings, threadGroupsEnabled: true }));
await NodeTimersPromises.setTimeout(3000);
await send("thread.group.set", "t-1", { group });
await send("thread.group.set", "t-1", { group });
await send("thread.group.set", "t-1", { group: { ...group, name: "New" }, expectedGroup: null });
await send("thread.group.set", "t-1", { group: { ...group, name: "New" }, expectedGroup: group });
for (const text of ["AB", "ABC"])
  await send(
    "thread.group.set",
    "t-1",
    { group: { ...group, icon: { kind: "monogram", text, color: "blue" } } },
    `group monogram ${text}`,
  );
await send("thread.group.set", "t-1", { group: null });
await create("t-5", { group });
const tools = { mcpServers: { a: true, b: false }, skills: {} };
await send("thread.tool-overrides.set", "t-1", { toolOverrides: tools });
await send("thread.tool-overrides.set", "t-1", { toolOverrides: tools });
for (const more of [
  { title: " Named " },
  { title: "Named" },
  { branch: "work" },
  { branch: null, worktreePath: root("one") },
  { worktreePath: null, expectedWorktreePath: root("one") },
  { worktreePath: root("one"), expectedWorktreePath: root("one") },
  { branch: "x", expectedBranch: "other" },
  { branch: "x", expectedBranch: null, expectedEmpty: true },
  { regenerateTitle: false },
  { limitRecovery: null },
  { title: null },
  {},
])
  await send(
    "thread.metadata.update",
    "t-1",
    more,
    `metadata ${JSON.stringify(Object.keys(more))}`,
  );
const issue = {
  tracker: "github",
  host: " GitHub.com ",
  scope: " Some/Repo ",
  key: " 12 ",
  projectId: "p-one",
  url: "https://github.com/some/repo/issues/12",
  displayKey: "#12",
  title: "An issue",
  source: "manual",
};
await send("thread.issue.link", "t-1", issue);
await send("thread.issue.link", "t-1", { ...issue, title: "Again", host: "GITHUB.COM" });
await send("thread.issue.link", "t-1", { ...issue, key: "13" });
const { tracker, host, scope, key } = issue;
await send("thread.issue.unlink", "t-1", { tracker, host, scope, key });
await send("thread.issue.unlink", "t-1", { tracker, host, scope, key });
for (const runtimeMode of ["approval-required", "approval-required", "bogus"])
  await send("thread.runtime-mode.set", "t-1", { runtimeMode }, `runtime ${runtimeMode}`);
for (const interactionMode of ["plan", "default"])
  await send("thread.interaction-mode.set", "t-1", { interactionMode });

// A thread that ran
await send("thread.visit", main, { visitedAt: at(1), opened: true });
await send("thread.mark-unread", main);
await send("thread.visit", main, { visitedAt: at(1) });
await send("thread.settle", main);
await send("thread.unsettle", main, { reason: "user" });
await send("thread.metadata.update", main, { title: "A thread that ran", expectedEmpty: false });
await send("thread.metadata.update", main, { title: "x", expectedEmpty: true });
await send("thread.archive", main);
await send("thread.unarchive", main);

// Work under way, written into the rows because no provider runs here
const put = (table, row) => {
  const names = Object.keys(row);
  const marks = names.map(() => "?").join(", ");
  db.prepare(
    `INSERT INTO orchestration_v2_projection_${table} (${names.join(", ")}) VALUES (${marks})`,
  ).run(...Object.values(row));
};
const lastRun = all(
  "SELECT * FROM orchestration_v2_projection_runs WHERE thread_id = ? ORDER BY ordinal DESC LIMIT 1",
  main,
)[0];
const { model_anchor: _anchor, ...runRow } = lastRun;
const BLOCKED = [
  ["thread.settle", {}],
  ["thread.snooze", { snoozedUntil: at(5) }],
  ["thread.tool-overrides.set", { toolOverrides: { mcpServers: { z: true }, skills: {} } }],
];
for (const [name, status, extra] of [
  ["a queued message", "queued", {}],
  ["a running turn", "running", {}],
  ["a scheduled run waiting", "queued", { scheduledTaskId: "s" }],
]) {
  const message = JSON.parse(
    all(
      "SELECT payload_json AS json FROM orchestration_v2_projection_messages WHERE thread_id = ? AND role = 'user' LIMIT 1",
      main,
    )[0].json,
  );
  const messageRow = {
    message_id: "m-extra",
    thread_id: "t-2",
    role: "user",
    streaming: 0,
    created_at: at(0),
    updated_at: at(0),
    payload_json: JSON.stringify({ ...message, id: "m-extra", threadId: "t-2", ...extra }),
  };
  put("messages", messageRow);
  put("runs", {
    ...runRow,
    run_id: "r-extra",
    thread_id: "t-2",
    ordinal: 1,
    status,
    completed_at: null,
    payload_json: JSON.stringify({
      ...JSON.parse(runRow.payload_json),
      id: "r-extra",
      threadId: "t-2",
      ordinal: 1,
      status,
      userMessageId: "m-extra",
      completedAt: null,
    }),
  });
  for (const [type, more] of extra.scheduledTaskId ? BLOCKED.slice(1, 2) : BLOCKED)
    await send(type, "t-2", more, `${name}: ${type}`);
  db.exec("DELETE FROM orchestration_v2_projection_runs WHERE run_id = 'r-extra'");
  db.exec("DELETE FROM orchestration_v2_projection_messages WHERE message_id = 'm-extra'");
}
const request = {
  id: "q-extra",
  nodeId: "node:none",
  providerTurnId: null,
  nativeRequestRef: null,
  kind: "command",
  status: "pending",
  responseCapability: { type: "live", providerSessionId: "session:none" },
  createdAt: at(0),
  resolvedAt: null,
};
put("runtime_requests", {
  runtime_request_id: "q-extra",
  thread_id: "t-2",
  node_id: "node:none",
  kind: "command",
  status: "pending",
  created_at: at(0),
  payload_json: JSON.stringify(request),
});
for (const [type, more] of BLOCKED) await send(type, "t-2", more, `an approval waits: ${type}`);
db.exec(
  "DELETE FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id = 'q-extra'",
);

// Replays
await send("thread.pin", "t-1", { commandId: "again" });
await send("thread.pin", "t-1", { commandId: "again" });
await send("thread.unpin", "t-1", { commandId: "again" });
await send("thread.pin", "t-3", { commandId: "again" });
await send("thread.unarchive", "t-3", { commandId: "never" });
await send("thread.unarchive", "t-3", { commandId: "never" });
await send("thread.pin", "t-none");
await send("thread.pin", "t-1", { commandId: "cmd-0" }, "the id of a project's command:");
await mutate("project.update", "p-one", { title: "x", commandId: "again" });

if (denied) {
  const deny = (name, tag, payload) => ask(`denied: ${name}`, tag, payload, denied);
  await deny("pin", DISPATCH, { type: "thread.pin", threadId: "t-1" });
  await deny("delete", DISPATCH, { type: "thread.delete", threadId: "t-1" });
  for (const type of ["create", "update", "delete"])
    await deny(type, MUTATE, {
      type: `project.${type}`,
      projectId: "p-one",
      title: "x",
      workspaceRoot: root("one"),
    });
}
if (process.env.OPERATE_TOKEN) {
  const operator = await connect(process.env.OPERATE_TOKEN.trim());
  const operate = (name, tag, payload) => ask(`may only operate: ${name}`, tag, payload, operator);
  await operate("pin", DISPATCH, { type: "thread.pin", threadId: "t-3" });
  const by = { createdBy: "user", creationSource: "web" };
  const message = {
    ...by,
    type: "message.dispatch",
    threadId: "t-3",
    messageId: "m-out",
    attachments: [],
    dispatchMode: { type: "start_immediately" },
    modelSelection: model,
  };
  await operate("sign out", DISPATCH, { ...message, text: " /Logout " });
  await operate("ask for a sign out", DISPATCH, {
    ...by,
    type: "delegated_task.request",
    parentThreadId: "t-3",
    task: "/logout",
    parentRunId: "run:none",
    parentNodeId: "node:none",
    modelSelection: model,
    runtimeMode: "full-access",
    interactionMode: "default",
  });
  const script = {
    id: "s",
    name: "S",
    command: "true",
    icon: "play",
    runOnWorktreeCreate: false,
  };
  await operate("rename", MUTATE, { type: "project.update", projectId: "p-two", title: "Two!" });
  await operate("save a script", MUTATE, {
    type: "project.update",
    projectId: "p-two",
    scripts: [script],
  });
}

const steadyRows = (name, sql, ...params) =>
  push({
    name: `rows: ${name}`,
    items: all(sql, ...params).map((row) => steady({ ...row })),
    exit: null,
  });
const OUTBOX = `SELECT effect_id, command_id, thread_id, effect_type, payload_json
  FROM orchestration_v2_effect_outbox ORDER BY rowid`;
const RECEIPTS = `SELECT * FROM orchestration_command_receipts WHERE command_id NOT LIKE 'command:%'
  ORDER BY command_id`;
const dump = (when) => {
  steadyRows(
    `events ${when}`,
    "SELECT * FROM orchestration_events WHERE sequence > ? ORDER BY sequence",
    head,
  );
  steadyRows(`receipts ${when}`, RECEIPTS);
  steadyRows(
    `threads ${when}`,
    "SELECT * FROM orchestration_v2_projection_threads ORDER BY thread_id",
  );
  steadyRows(`projects ${when}`, "SELECT * FROM projection_projects ORDER BY project_id");
  steadyRows(`outbox ${when}`, OUTBOX);
  steadyRows(`settle scripts ${when}`, "SELECT * FROM pending_settle_scripts ORDER BY thread_id");
  steadyRows(
    `metadata ${when}`,
    "SELECT * FROM orchestration_v2_projection_metadata ORDER BY rowid",
  );
};
dump("before deleting");

// Streams that come back
const eventLogId = logId();
for (const [name, afterSequence] of [
  ["from before everything", head],
  ["from the middle", beforeChain],
  ["from just now", headOf() - 1],
  ["at the head", headOf()],
]) {
  const cursor = { afterSequence, eventLogId, requestCompletionMarker: true };
  for (const [flags, more] of [
    ["no flags", {}],
    ["web flags", SHELL_WEB],
  ])
    push(steady(await stream(`resume: shell ${name}, ${flags}`, SHELL, { ...more, ...cursor })));
  for (const threadId of ["t-1", main])
    for (const [flags, more] of [
      ["no flags", {}],
      ["web flags", THREAD_WEB],
    ])
      push(
        steady(
          await stream(`resume: ${threadId} ${name}, ${flags}`, THREAD, {
            threadId,
            ...more,
            ...cursor,
          }),
        ),
      );
}

// Side chats and subagents go with their thread
const nest = (id, lineage, transfer) => {
  const row = all(
    "SELECT payload_json AS json FROM orchestration_v2_projection_threads WHERE thread_id = ?",
    id,
  )[0];
  // The original settles idle subagents by itself.
  const thread = { ...JSON.parse(row.json), lineage, autoSettleDisabledAt: at(0) };
  db.prepare(
    "UPDATE orchestration_v2_projection_threads SET payload_json = ? WHERE thread_id = ?",
  ).run(JSON.stringify(thread), id);
  if (transfer) put("context_transfers", transfer);
};
for (const id of ["s-1", "s-2", "s-3"]) await create(id);
const SIDE_CHAT = {
  parentThreadId: "t-2",
  relationshipToParent: "fork",
  rootThreadId: "t-2",
  sideChat: true,
};
const transferTo = (id) => ({
  context_transfer_id: `x-${id}`,
  source_thread_id: "t-2",
  target_thread_id: id,
  type: "fork",
  status: "consumed",
  updated_at: at(0),
  payload_json: JSON.stringify({
    id: `x-${id}`,
    type: "fork",
    sourceThreadId: "t-2",
    targetThreadId: id,
    sourcePoint: { threadId: "t-2" },
    basePoint: null,
    sourceProviderInstanceId: model.instanceId,
    targetProviderInstanceId: null,
    targetRunId: null,
    status: "consumed",
    resolution: null,
    createdBy: "user",
    error: null,
    createdAt: at(0),
    updatedAt: at(0),
    consumedAt: null,
  }),
});
nest("s-1", SIDE_CHAT, transferTo("s-1"));
nest("s-2", SIDE_CHAT, transferTo("s-2"));
nest("s-3", {
  parentThreadId: "s-1",
  relationshipToParent: "subagent",
  rootThreadId: "t-2",
});
await send("thread.archive", "s-2");
await send("thread.archive", "t-2");
await send("thread.unarchive", "t-2");
follow("live: side chat, no flags", THREAD, { threadId: "s-1" });
follow("live: its parent, no flags", THREAD, { threadId: "t-2" });
await settle(1000);

// Deleting
await send("thread.delete", main, { onlyIfUnused: true });
await send("thread.delete", "t-3", { onlyIfUnused: true });
await send("thread.pin", "t-3");
await create("t-3");
await send("thread.delete", "t-2");
await send("thread.delete", "t-1");
await send("thread.delete", "t-1");
await create("d-1", { projectId: "p-two" });
await create("d-2", { projectId: "p-two" });
await send("thread.archive", "d-2");
await mutate("project.delete", "p-two");
const seen = headOf();
await create("d-3", { projectId: "p-two" });
await mutate("project.delete", "p-two", {
  force: true,
  expectedThreadIds: ["d-1", "d-2"],
  snapshotSequence: seen,
});
await mutate("project.delete", "p-two", {
  commandId: "p-delete",
  force: true,
  expectedThreadIds: ["d-1", "d-2", "d-3"],
  snapshotSequence: seen,
});
await mutate("project.delete", "p-two", { commandId: "p-delete" });
await mutate("project.delete", "p-two");
await mutate("project.update", "p-two", { title: "x" });
await mutate("project.create", "p-two", { title: "Two", workspaceRoot: root("two") });
await mutate("project.create", "p-three", { title: "Three", workspaceRoot: root("two") });
await NodeTimersPromises.setTimeout(3000);
steadyRows("receipts after deleting", RECEIPTS);
steadyRows("projects after deleting", "SELECT * FROM projection_projects ORDER BY project_id");
for (const name of Object.keys(WATCHED))
  steadyRows(
    `${name} as written`,
    `SELECT * FROM written_${name} ${name === "threads" ? "WHERE title <> 'Deleted thread'" : ""} ORDER BY rowid`,
  );
for (const probe of followers) {
  const { heardAt: _at, ...kept } = probe;
  push(steady(kept));
}
save(1);
sender.close();
observer.close();
denied?.close();
db.close();
process.exit(0);
