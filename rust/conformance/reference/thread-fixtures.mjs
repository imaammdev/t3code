// Fills a COPY of a state database with made-up threads whose shapes a replayed
// provider never produces: long histories, folds, forks of forks, every item type.
//   node thread-fixtures.mjs <repo-root> <copy>/statev2.sqlite [threads] [seed]

import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { makeRandom, recordMaker } from "../../tools/random-records.mjs";

const [repo, database, count = "60", seed = "1"] = process.argv.slice(2);
if (!repo || !database || database.includes(".t3")) {
  console.error("usage: node thread-fixtures.mjs <repo-root> <copy of statev2.sqlite> [n] [seed]");
  process.exit(2);
}
const codecs = JSON.parse(
  NodeFS.readFileSync(
    NodePath.join(repo, "rust/crates/contract/schema/thread-codecs.json"),
    "utf8",
  ),
);
const random = makeRandom(Number(seed));
const { chance, pick, whole } = random;
const make = recordMaker(codecs, random);
const db = new NodeSqlite.DatabaseSync(database);
const project = db.prepare("SELECT project_id FROM orchestration_v2_projection_threads").get();

const tables = {
  threads: ["thread_id", "id"],
  runs: ["run_id", "id"],
  run_attempts: ["attempt_id", "id"],
  nodes: ["node_id", "id"],
  subagents: ["subagent_id", "id"],
  provider_sessions: ["provider_session_id", "id"],
  provider_threads: ["provider_thread_id", "id"],
  provider_turns: ["provider_turn_id", "id"],
  runtime_requests: ["runtime_request_id", "id"],
  messages: ["message_id", "id"],
  plans: ["plan_id", "id"],
  turn_items: ["turn_item_id", "id"],
  checkpoint_scopes: ["scope_id", "id"],
  checkpoints: ["checkpoint_id", "id"],
  context_handoffs: ["context_handoff_id", "id"],
  context_transfers: ["context_transfer_id", "id"],
};
const columns = Object.fromEntries(
  Object.keys(tables).map((table) => [
    table,
    db.prepare(`SELECT name FROM pragma_table_info('orchestration_v2_projection_${table}')`).all(),
  ]),
);
const camel = (name) => name.replace(/_(.)/g, (_match, letter) => letter.toUpperCase());

let current = "";
/** Stores a record: each column is the payload field of its name unless `extra` gives it. */
function insert(table, payload, extra = {}) {
  const [key, id] = tables[table];
  const names = [];
  const values = [];
  for (const { name } of columns[table]) {
    let value = extra[name] ?? payload[camel(name)];
    if (name === "thread_id") value ??= current;
    if (name === key) value = payload[id];
    if (name === "payload_json") value = JSON.stringify(payload);
    if (name === "provider") value ??= payload.driver ?? "devReplay";
    if (name === "default_provider") value = "devReplay";
    if (value === undefined || (value !== null && typeof value === "object")) continue;
    names.push(name);
    values.push(typeof value === "boolean" ? Number(value) : value);
  }
  db.prepare(
    `INSERT INTO orchestration_v2_projection_${table} (${names.join(", ")})
     VALUES (${names.map(() => "?").join(", ")})`,
  ).run(...values);
}

let clock = Date.now() - 40 * 86_400_000;
const tick = () => new Date((clock += whole(1, 90_000))).toISOString();
const model = { instanceId: "devReplay", model: "multi-turn" };
const REPLIES = [
  "Done.",
  "Now I will look at the tests.",
  `Here is the answer. ${"It has several parts. ".repeat(30)}`,
  "# Result\n\n- first\n- second\n- third",
  "Should I go on?",
  "",
];
const HARD = { instances: new Set(["fork", "thread_created", "handoff"]) };
const work = ["command_execution", "command_execution", "dynamic_tool", "file_change", "reasoning"];
const others = make.types.filter((type) => !["user_message", ...HARD.instances].includes(type));
const made = [];

function thread(number) {
  const id = `fixture-thread-${String(number).padStart(3, "0")}`;
  current = id;
  const source =
    number > 8 && chance(0.35) ? pick(made.filter((other) => other.runs.length > 0)) : null;
  const createdAt = tick();
  const deleted = chance(0.03);
  const payload = {
    createdBy: "user",
    creationSource: chance(0.1) ? "provider" : "web",
    id,
    projectId: project.project_id,
    title: `Fixture ${number}`,
    providerInstanceId: "devReplay",
    modelSelection: model,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    pullRequests: [],
    activeProviderThreadId: null,
    lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: id },
    forkedFrom: null,
    createdAt,
    updatedAt: createdAt,
    archivedAt: chance(0.1) ? createdAt : null,
    settledOverride: null,
    settledAt: null,
    snoozedUntil: null,
    snoozedAt: null,
    lastVisitedAt: null,
    deletedAt: deleted ? createdAt : null,
  };
  let forkRuns = null;
  if (source !== null) {
    const run = pick(source.runs);
    payload.forkedFrom = { type: "run", threadId: source.id, runId: run.id };
    payload.lineage = {
      parentThreadId: source.id,
      relationshipToParent: "fork",
      rootThreadId: source.root,
      ...(chance(0.1) ? { sideChat: true } : {}),
    };
    if (chance(0.7)) {
      forkRuns = JSON.stringify(
        source.runs
          .filter((other) => other.ordinal <= run.ordinal && other.status !== "rolled_back")
          .map((other) => other.id),
      );
    }
  }
  insert("threads", payload, forkRuns === null ? {} : { fork_run_ids_json: forkRuns });

  const providerThread = `${id}:provider`;
  const own = { threadId: id, appThreadId: id };
  const record = (table, root, fields) => insert(table, { ...make(root), ...fields });
  record("provider_sessions", "providerSessions", {
    id: `${id}:session`,
    providerInstanceId: "devReplay",
    status: "stopped",
  });
  db.prepare("INSERT INTO orchestration_v2_projection_provider_session_bindings VALUES (?, ?)").run(
    `${id}:session`,
    id,
  );
  record("provider_threads", "providerThreads", {
    ...own,
    id: providerThread,
    providerInstanceId: "devReplay",
    providerSessionId: `${id}:session`,
    status: "idle",
    ownerNodeId: null,
    pendingBackgroundTasks: [],
  });

  const state = { id, root: payload.lineage.rootThreadId, runs: [] };
  let ordinal = 0;
  const shape = pick(["short", "short", "short", "long", "busy", "wide", "huge"]);
  const runCount = { short: whole(0, 6), long: whole(25, 60), busy: whole(3, 8), wide: 2, huge: 1 }[
    shape
  ];
  for (let at = 1; at <= runCount; at += 1) {
    const run = `${id}:run:${at}`;
    const last = at === runCount;
    const status = pick([
      ...Array(8).fill("completed"),
      "failed",
      "interrupted",
      "cancelled",
      "rolled_back",
      ...(last ? ["waiting", "queued"] : []),
    ]);
    const attempts = chance(0.15) ? 2 : 1;
    const startedAt = tick();
    const message = `${run}:prompt`;
    const runPayload = {
      id: run,
      threadId: id,
      ordinal: at,
      providerInstanceId: "devReplay",
      modelSelection: model,
      providerThreadId: providerThread,
      userMessageId: message,
      rootNodeId: `${run}:root:${attempts}`,
      activeAttemptId: `${run}:attempt:${attempts}`,
      status,
      queuePosition: status === "queued" ? 1 : null,
      requestedAt: startedAt,
      startedAt: status === "queued" ? null : startedAt,
      completedAt: ["waiting", "queued"].includes(status) ? null : startedAt,
      checkpointId: null,
      contextHandoffId: null,
    };
    insert("runs", runPayload);
    state.runs.push(runPayload);
    record("checkpoint_scopes", "checkpointScopes", {
      id: `${run}:scope`,
      threadId: id,
      runId: run,
      nodeId: `${run}:root:1`,
      parentScopeId: null,
      providerThreadId: providerThread,
    });

    for (let attempt = 1; attempt <= attempts; attempt += 1) {
      const root = `${run}:root:${attempt}`;
      const turn = `${run}:turn:${attempt}`;
      const attemptStatus = attempt < attempts ? "superseded" : "completed";
      record("run_attempts", "attempts", {
        id: `${run}:attempt:${attempt}`,
        runId: run,
        attemptOrdinal: attempt,
        rootNodeId: root,
        providerInstanceId: "devReplay",
        providerThreadId: providerThread,
        providerTurnId: turn,
        status: attemptStatus,
      });
      record("nodes", "nodes", {
        id: root,
        threadId: id,
        runId: run,
        parentNodeId: null,
        rootNodeId: root,
        kind: "root_turn",
        status: "completed",
        providerThreadId: providerThread,
        providerTurnId: turn,
        runtimeRequestId: null,
      });
      insert("provider_turns", {
        ...make("providerTurns"),
        id: turn,
        providerThreadId: providerThread,
        nodeId: root,
        runAttemptId: `${run}:attempt:${attempt}`,
        ordinal: at * 10 + attempt,
        status: "completed",
      });

      const size = {
        short: whole(0, 12),
        long: whole(0, 25),
        busy: whole(30, 260),
        wide: whole(150, 400),
        huge: whole(400, 3000),
      }[shape];
      const plain = shape !== "short" || chance(0.3);
      const place = { run, attempt, root, turn, message, startedAt };
      if (attempt === 1) item("user_message", { ...place, prompt: true });
      for (let step = 0; step < size; step += 1) {
        const roll = whole(1, 100);
        let type = pick(work);
        if (roll > (plain ? 80 : 40)) type = "assistant_message";
        if (plain ? step % 211 === 210 : roll > 65) type = "user_message";
        if (roll > (plain ? 96 : 70)) type = pick(others);
        const stops = ["run_interrupt_request", "run_interrupt_result", "error"].includes(type);
        if (plain && stops && chance(0.98)) continue;
        item(type, place);
      }
      if (chance(0.85)) item("assistant_message", { ...place, final: true });
    }
  }
  made.push(state);

  function item(type, { run, attempt, root, turn, message, startedAt, prompt, final }) {
    const itemId = `${id}:item:${ordinal}`;
    const updatedAt = tick();
    let node = root;
    if (work.includes(type) && chance(0.8)) {
      node = `${itemId}:node`;
      if (chance(0.7)) {
        insert("nodes", {
          id: node,
          threadId: id,
          runId: run,
          parentNodeId: root,
          rootNodeId: root,
          kind: "tool_call",
          status: "completed",
          countsForRun: false,
          providerThreadId: providerThread,
          providerTurnId: turn,
          nativeItemRef: null,
          runtimeRequestId: null,
          checkpointScopeId: null,
          startedAt,
          completedAt: updatedAt,
        });
      }
    }
    const waiting = ["user_input_request", "approval_request", "link_request", "secret_request"];
    const built = {
      ...make.variant("turnItems", type),
      id: itemId,
      threadId: id,
      runId: chance(0.01) ? null : run,
      nodeId: node,
      providerThreadId: providerThread,
      providerTurnId: turn,
      parentItemId: chance(0.05) ? `${id}:item:${Math.max(0, ordinal - 2)}` : null,
      ordinal,
      status: waiting.includes(type) && chance(0.3) ? "waiting" : "completed",
      startedAt,
      updatedAt,
    };
    delete built.deferredWork;
    delete built.failure?.verificationUrl;
    if (chance(0.04)) built.status = pick(["failed", "cancelled", "interrupted"]);
    ordinal += whole(1, 3);
    if (type === "user_message" || type === "assistant_message") {
      const user = type === "user_message";
      Object.assign(built, {
        messageId: prompt ? message : `${itemId}:message`,
        text: user ? `Prompt ${ordinal}` : final ? pick(REPLIES.slice(2)) : pick(REPLIES),
        attachments: [],
        createdBy: user && !prompt && chance(0.3) ? "agent" : user ? "user" : "agent",
        creationSource: "web",
      });
      if (user) built.inputIntent = prompt ? pick(["turn_start", "queued_turn"]) : "steer";
      else built.streaming = false;
      insert("messages", {
        createdBy: built.createdBy,
        creationSource: "web",
        id: built.messageId,
        threadId: id,
        runId: run,
        nodeId: node,
        role: user ? "user" : "assistant",
        text: chance(0.95) ? built.text : `${built.text} (edited)`,
        attachments: [],
        streaming: false,
        createdAt: startedAt,
        updatedAt,
      });
    }
    if (type === "subagent") {
      built.subagentId = `${itemId}:subagent`;
      if (chance(0.8)) built.status = pick(["completed", "failed", "running"]);
      const record = make("subagents");
      // The original acts on work it owes a thread, which would change what is being compared.
      for (const field of Object.keys(record))
        if (/^(completion|remote|cancelled)/.test(field)) delete record[field];
      insert("subagents", {
        ...record,
        origin: "provider_native",
        id: built.subagentId,
        threadId: id,
        runId: run,
        parentNodeId: root,
        providerThreadId: null,
        childThreadId: null,
        providerInstanceId: "devReplay",
        prompt: built.prompt,
        result: chance(0.7) ? built.result : "Another result",
        status: built.status,
        updatedAt,
      });
    }
    if (type === "checkpoint") {
      built.checkpointId = `${itemId}:checkpoint`;
      built.scopeId = `${run}:scope`;
      insert("checkpoints", {
        ...make("checkpoints"),
        id: built.checkpointId,
        scopeId: `${run}:scope`,
        runId: run,
        nodeId: root,
        parentCheckpointId: null,
        files: built.files,
        status: "ready",
      });
    }
    if (type === "proposed_plan" || type === "todo_list") {
      built.planId = `${itemId}:plan`;
      let plan = make("plans");
      while (plan.kind !== type) plan = make("plans");
      insert("plans", {
        ...plan,
        id: built.planId,
        threadId: id,
        runId: run,
        nodeId: root,
        kind: type,
      });
    }
    if (type === "user_input_request" || type === "approval_request") {
      built.requestId = `${itemId}:request`;
      insert("runtime_requests", {
        ...make("runtimeRequests"),
        id: built.requestId,
        nodeId: node,
        providerTurnId: turn,
        status: built.status === "waiting" ? "pending" : "resolved",
      });
    }
    insert("turn_items", built, { inline_work_output: chance(0.02) ? 1 : 0 });
    if (attempt > 1 && chance(0.02)) {
      insert("context_transfers", {
        ...make("contextTransfers"),
        id: `${itemId}:transfer`,
        targetThreadId: id,
        targetRunId: run,
      });
    }
  }
}

db.exec("BEGIN");
for (let number = 1; number <= Number(count); number += 1) thread(number);
db.exec("COMMIT");
const items = db
  .prepare(
    "SELECT count(*) AS items FROM orchestration_v2_projection_turn_items WHERE thread_id LIKE 'fixture-thread-%'",
  )
  .get();
console.log(`${made.length} threads, ${items.items} items`);
db.close();
