// Fills a COPY of a seeded state database with generated threads in unusual states, then writes
// the shells the original's own projection reads from it. Compare with a server on that copy.
//
//   node shell-rows.mjs <repo-root> <copy.sqlite> <expected.json> [threads] [seed]

import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeURL from "node:url";

const [repo, database, outFile, count = "400", seed = "1"] = process.argv.slice(2);
if (!repo || !database || !outFile || /[/\\]\.t3[/\\]/.test(NodePath.resolve(database))) {
  console.error(
    "usage: node shell-rows.mjs <repo-root> <copy.sqlite, outside .t3> <expected.json>",
  );
  process.exit(2);
}

// A small seeded generator, so a difference can be reproduced.
let state = Number(seed) >>> 0;
const random = () => {
  state = (state + 0x6d2b79f5) >>> 0;
  let mixed = Math.imul(state ^ (state >>> 15), 1 | state);
  mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
  return ((mixed ^ (mixed >>> 14)) >>> 0) / 4294967296;
};
const chance = (share) => random() < share;
const pick = (values) => values[Math.floor(random() * values.length)];
const START = Date.parse("2026-11-01T00:00:00.000Z");
const at = (minutes) => new Date(START + Math.floor(minutes * 60_000)).toISOString();
const maybe = (share, fields) => (chance(share) ? fields : {});

const db = new NodeSqlite.DatabaseSync(database);
const template = (table, where = "1") => {
  const row = db.prepare(`SELECT * FROM orchestration_v2_projection_${table} WHERE ${where}`).get();
  if (row === undefined) throw new Error(`the database has no ${table} row to start from`);
  return { row, payload: JSON.parse(row.payload_json) };
};
const templates = {
  threads: template("threads", "json_extract(payload_json, '$.lineage.parentThreadId') IS NULL"),
  runs: template("runs", "status = 'completed'"),
  messages: template("messages", "role = 'user'"),
  items: template("turn_items", "type = 'command_execution'"),
  requests: template("runtime_requests"),
  providerThreads: template("provider_threads"),
  sessions: template("provider_sessions"),
  nodes: template("nodes"),
};
const insert = (table, row) => {
  const columns = Object.keys(row);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_${table} (${columns.join(", ")})
     VALUES (${columns.map(() => "?").join(", ")})`,
  ).run(...Object.values(row));
};
const add = (name, table, columns, payload) => {
  const base = templates[name];
  insert(table, {
    ...base.row,
    ...columns,
    payload_json: JSON.stringify({ ...base.payload, ...payload }),
  });
};

const TOOLS = [
  "Bash",
  "t3_thread_wait",
  "mcp__t3-code__t3_thread_wait",
  "mcp__t3_code__delegate_task",
  "t3-code.send_to_user",
  "send_to_user completed",
  "t3-code-x_y_html_render",
  "execute",
];
const reply = () => {
  const message = { sentMessage: pick(["Done", " ", "x".repeat(4001)]) };
  const page = { htmlRender: { attachmentId: "a", title: "T", height: 90 } };
  const body = pick([message, page, { other: true }]);
  const text = JSON.stringify(body);
  return pick([
    body,
    text,
    { structuredContent: body },
    { content: [{ type: "text", text }] },
    { isError: true, structuredContent: body },
    { output: `x\nCommand output:\n${text}` },
    `plain sentMessage`,
  ]);
};

const projects = db.prepare("SELECT project_id FROM projection_projects").all();
const INSTANCES = ["codex", "devReplay", "claudeAgent"];
const PENDING = ["pending", "running", "waiting"];
const ENDED = ["completed", "failed", "interrupted", "cancelled"];
const made = [];

function addThread(index) {
  const id = `thread:${chance(0.03) ? "import:" : ""}gen:${index}`;
  const parent = made.length > 0 && chance(0.4) ? pick(made) : null;
  const relation = parent === null ? null : pick(["fork", "subagent", "subagent"]);
  const base = index * 7;
  const instance = pick(INSTANCES);
  const active = chance(0.8) ? `provider-thread:gen:${index}:0` : null;
  const runIds = [];
  const settled = chance(0.45);
  const link = (number) => ({
    host: "GitHub.com",
    repository: "Some/Repo",
    number,
    url: `https://github.com/Some/Repo/pull/${number}`,
    source: pick(["agent", "manual", "stack-dismissed"]),
    linkedAt: at(base),
    snapshot: null,
    stack: null,
    ...maybe(0.6, {
      watch: {
        startedAt: at(base),
        headSha: null,
        failedChecks: [],
        passed: false,
        passedChecks: [],
        remarksThrough: at(base),
        remarkIds: [],
        conflicting: false,
        wakes: 0,
        checksPending: chance(0.5),
        ...maybe(0.3, { until: "merged" }),
      },
    }),
  });
  const forkRun = relation === "fork" && parent.runIds.length > 0 ? pick(parent.runIds) : null;
  const creationSource = relation === "subagent" ? pick(["provider", "mcp"]) : "web";
  const linked = {
    projectId: projects[0].project_id,
    repository: "Some/Repo",
    number: 5,
    url: "https://github.com/Some/Repo/pull/5",
  };
  const updatedAt = at(base + random() * 500);
  const payload = {
    createdBy: pick(["user", "agent"]),
    creationSource,
    id,
    projectId: pick(projects).project_id,
    title: `Generated ${index}`,
    providerInstanceId: instance,
    modelSelection: chance(0.2)
      ? { provider: instance, model: "m", options: { effort: "high", fast: true } }
      : { instanceId: pick([instance, "codex"]), model: "m", ...maybe(0.3, { options: [] }) },
    branch: pick([null, "main", "feature"]),
    worktreePath: pick([null, "/w/tree"]),
    pullRequests: chance(0.3) ? [link(1), link(2)] : [],
    activeProviderThreadId: active,
    lineage: {
      parentThreadId: parent?.id ?? null,
      relationshipToParent: relation,
      rootThreadId: parent?.root ?? id,
      ...(relation === "fork" ? maybe(0.3, { sideChat: true }) : {}),
      ...(relation === null ? maybe(0.05, { workflowStep: true }) : {}),
    },
    forkedFrom: forkRun === null ? null : { type: "run", threadId: parent.id, runId: forkRun },
    createdAt: at(base),
    updatedAt,
    settledOverride: settled ? "settled" : pick([null, "active"]),
    settledAt: settled ? at(base + random() * 900) : null,
    ...maybe(0.2, { unsettledAt: at(base) }),
    ...maybe(0.1, { snoozedUntil: pick([at(base), "2099-01-01T00:00:00.000Z"]) }),
    ...maybe(0.1, { pinnedAt: at(base), pinOrderKey: "a0" }),
    ...maybe(0.2, { activeOrderKey: pick([null, "a1"]) }),
    ...maybe(0.1, { activeOrderAt: at(base) }),
    ...maybe(0.3, { tags: pick([[], ["one", "two"], ["one", 3], "none"]) }),
    ...maybe(0.2, { group: pick([null, { id: "g", name: "Group" }]) }),
    ...maybe(0.2, {
      opens: pick([
        null,
        { openedAt: 1, score: 2, picks: [] },
        { openedAt: 1, score: -1, picks: [] },
        { openedAt: 1, score: 1.5, picks: [{ query: "q", at: 3 }] },
      ]),
    }),
    ...maybe(0.2, {
      guestShare: {
        id: "guest",
        host: "h",
        createdAt: at(base),
        expiresAt: at(base),
        guestName: null,
        messages: ["pending", "sent", "pending"].map((status, n) => ({
          id: `m${n}`,
          text: "t",
          status,
          submittedAt: at(base),
        })),
      },
    }),
    ...maybe(0.1, { lastResultAt: at(base) }),
    ...maybe(0.1, { historyOrigin: "v1_import" }),
    ...maybe(0.1, { delegatedFrom: { environmentId: "env", threadId: "far", title: "Far" } }),
  };
  if (chance(0.1)) {
    delete payload.pullRequests;
    payload.linkedPullRequest = linked;
  }
  if (chance(0.1)) {
    for (const key of ["settledOverride", "settledAt", "lastVisitedAt"]) delete payload[key];
  }
  add(
    "threads",
    "threads",
    {
      thread_id: id,
      project_id: payload.projectId,
      title: payload.title,
      created_at: at(base),
      updated_at: chance(0.8) ? updatedAt : at(base + 600),
      provider_instance_id: instance,
      active_provider_thread_id: active,
      archived_at: null,
      deleted_at: null,
      fork_run_ids_json:
        forkRun !== null && chance(0.3)
          ? JSON.stringify(parent.runIds.filter(() => chance(0.6)))
          : null,
    },
    payload,
  );

  let ordinal = 0;
  const addItem = (run, type, status, fields, extra = {}) => {
    ordinal += 1;
    const itemId = `turn-item:gen:${index}:${ordinal}`;
    const itemAt = at(base + 5 + random() * 60);
    const title = pick([null, "Titled"]);
    const kept = [
      "id threadId runId nodeId providerThreadId providerTurnId nativeItemRef parentItemId",
      "ordinal status title startedAt completedAt updatedAt type",
    ]
      .join(" ")
      .split(" ");
    const item = {
      ...templates.items.payload,
      id: itemId,
      threadId: id,
      runId: run,
      nodeId: `node:gen:${index}:${ordinal}`,
      providerThreadId: active,
      providerTurnId: null,
      nativeItemRef: chance(0.4)
        ? { driver: "codex", nativeId: pick(["task:a", null]), strength: "strong" }
        : null,
      parentItemId: null,
      ordinal,
      status,
      title,
      startedAt: chance(0.8) ? itemAt : null,
      completedAt: null,
      updatedAt: itemAt,
      type,
      ...fields,
    };
    for (const key of Object.keys(templates.items.payload)) {
      if (!kept.includes(key) && !Object.hasOwn(fields, key)) delete item[key];
    }
    insert("turn_items", {
      ...templates.items.row,
      turn_item_id: itemId,
      thread_id: id,
      run_id: run,
      node_id: item.nodeId,
      provider_thread_id: active,
      provider_turn_id: null,
      parent_item_id: null,
      ordinal,
      type,
      status,
      updated_at: itemAt,
      inline_work_output: 0,
      ...extra,
      payload_json: JSON.stringify(item),
    });
    return item;
  };

  const runs = Math.floor(random() * 4);
  for (let n = 1; n <= runs; n += 1) {
    const runId = `run:gen:${index}:${n}`;
    runIds.push(runId);
    const last = n === runs;
    const status = last
      ? pick([
          "queued",
          "preparing",
          "starting",
          "running",
          "running",
          "waiting",
          "rolled_back",
          ...ENDED,
          "completed",
        ])
      : pick([...ENDED, "completed", "rolled_back"]);
    const ended = [...ENDED, "rolled_back"].includes(status);
    const started = status !== "queued" && !(status === "cancelled" && chance(0.5));
    const requestedAt = at(base + n * 10);
    const completedAt = ended ? at(base + n * 10 + random() * 30) : null;
    const messageId = `message:gen:${index}:${n}`;
    const nodeId = `node:gen:${index}:root:${n}`;
    const scheduled = chance(0.3);
    const compact = chance(0.1);
    add(
      "messages",
      "messages",
      {
        message_id: messageId,
        thread_id: id,
        run_id: runId,
        node_id: nodeId,
        role: "user",
        streaming: 0,
        created_at: requestedAt,
        updated_at: requestedAt,
        search_text: null,
        cjk_bigrams: null,
      },
      {
        id: messageId,
        threadId: id,
        runId,
        nodeId,
        createdBy: compact ? "agent" : pick(["user", "user", "agent"]),
        creationSource: compact ? "server" : "web",
        text: compact ? " /Compact\n" : "Hello",
        createdAt: requestedAt,
        updatedAt: requestedAt,
        ...(scheduled ? { scheduledTaskId: "task" } : {}),
        ...maybe(0.15, {
          notification: {
            source: { kind: pick(["background_command", "monitor"]), taskId: "t" },
            outcome: pick(["updated", "completed"]),
          },
        }),
      },
    );
    if (!scheduled && chance(0.4)) {
      const answerId = `${messageId}:answer`;
      add(
        "messages",
        "messages",
        {
          message_id: answerId,
          thread_id: id,
          run_id: runId,
          node_id: nodeId,
          role: "assistant",
          streaming: 0,
          created_at: requestedAt,
          updated_at: requestedAt,
          search_text: null,
          cjk_bigrams: null,
        },
        { id: answerId, threadId: id, runId, nodeId, role: "assistant", text: "Hi" },
      );
    }
    add(
      "runs",
      "runs",
      {
        run_id: runId,
        thread_id: id,
        ordinal: n,
        provider_instance_id: instance,
        status,
        requested_at: requestedAt,
        completed_at: completedAt,
        model_anchor: 0,
      },
      {
        id: runId,
        threadId: id,
        ordinal: n,
        providerInstanceId: instance,
        providerThreadId: active,
        userMessageId: messageId,
        rootNodeId: nodeId,
        status,
        requestedAt,
        startedAt: started ? at(base + n * 10 + 1) : null,
        completedAt,
        checkpointId: null,
        ...maybe(0.2, { workStartedAt: at(base + n * 10 + 2) }),
        ...maybe(0.2, { queueHeld: true }),
        ...maybe(0.2, { permissionDenied: true }),
      },
    );
    if (status === "failed" && chance(0.9)) {
      const type = "error";
      addItem(
        runId,
        type,
        "failed",
        {
          nodeId,
          failure: {
            class: pick(["usage_limit", "provider_error", "unknown"]),
            message: pick(["Limit", "Broke"]),
            code: pick([null, "code"]),
            retryable: null,
            ...maybe(0.6, { resetAt: at(base + 100) }),
          },
        },
        { node_id: nodeId },
      );
    }
    for (let extra = Math.floor(random() * 4); extra > 0; extra -= 1) {
      const live = chance(0.6);
      const itemStatus = live ? pick(PENDING) : pick(ENDED);
      const type = pick([
        "command_execution",
        "dynamic_tool",
        "dynamic_tool",
        "subagent",
        "web_search",
        "compaction",
      ]);
      const fields = {
        command_execution: () => ({
          input: pick(["npm start", " "]),
          ...maybe(0.4, { monitor: true }),
        }),
        dynamic_tool: () => {
          const input = pick([{ mode: "wait" }, { persistent: true }, null, "text"]);
          return { toolName: pick([...TOOLS, null]), input, ...maybe(0.6, { output: reply() }) };
        },
        subagent: () => ({
          subagentId: `node:gen:${index}:sub:${pick([1, 2])}`,
          origin: pick(["provider_native", "app_owned"]),
          driver: "codex",
          providerInstanceId: instance,
          childThreadId: pick([null, "thread:gen:0", "thread:gen:1"]),
          ...maybe(0.2, { remoteChild: { environmentId: "env", threadId: "far", label: "Far" } }),
          prompt: pick(["Look into it", ""]),
          result: null,
        }),
        web_search: () => ({}),
        compaction: () => ({ driver: null }),
      }[type]();
      addItem(runId, type, itemStatus, fields, {
        inline_work_output: type === "dynamic_tool" && Object.hasOwn(fields, "output") ? 1 : 0,
      });
    }
    if (chance(0.1)) {
      addItem(runId, "secret_request", "waiting", {
        label: "Key",
        reason: "r",
        secretStatus: "pending",
      });
    }
    if (chance(0.1)) {
      addItem(runId, "link_request", "waiting", { reason: "r", linkStatus: "pending" });
    }
    if (chance(0.1)) {
      addItem(runId, "run_interrupt_request", pick(["completed", "cancelled"]), { message: "m" });
    }
  }

  for (let n = 0; n < (chance(0.8) ? 1 + Math.floor(random() * 3) : 0); n += 1) {
    const providerThreadId = `provider-thread:gen:${index}:${n}`;
    const task = (taskId) => ({
      taskId,
      kind: pick(["subagent", "command", "monitor", "background_task", "novel"]),
      ...maybe(0.5, { description: "Reported" }),
      ...maybe(0.3, { childThreadId: "thread:gen:1" }),
      ...maybe(0.3, { awaited: true }),
      ...maybe(0.3, { command: "make" }),
      ...maybe(0.3, { runId: `run:gen:${index}:1` }),
    });
    const createdAt = at(base + pick([1, 1, 2]));
    add(
      "providerThreads",
      "provider_threads",
      {
        provider_thread_id: providerThreadId,
        thread_id: id,
        provider_instance_id: instance,
        updated_at: updatedAt,
      },
      {
        id: providerThreadId,
        providerInstanceId: pick(INSTANCES),
        appThreadId: chance(0.9) ? id : null,
        ownerNodeId: chance(0.2) ? "node:owner" : null,
        createdAt,
        ...maybe(0.5, { pendingBackgroundTasks: ["task:a", "task:b", "task:a"].map(task) }),
        ...maybe(0.3, { rollbackKeptBackgroundWork: true }),
        ...maybe(0.3, {
          goal: {
            objective: "Ship",
            status: "active",
            tokensUsed: 1,
            tokenBudget: null,
            timeUsedSeconds: 1,
          },
        }),
      },
    );
  }
  if (chance(0.25)) {
    const requestId = `runtime-request:gen:${index}`;
    const kind = pick(["user_input", "command"]);
    const createdAt = at(base + random() * 60);
    add(
      "requests",
      "runtime_requests",
      {
        runtime_request_id: requestId,
        thread_id: id,
        kind,
        status: "pending",
        created_at: createdAt,
      },
      {
        id: requestId,
        kind,
        status: "pending",
        createdAt,
        ...maybe(0.3, { responseCapability: { type: "message" } }),
      },
    );
  }
  if (chance(0.3)) {
    const sessionId = `provider-session:gen:${index}`;
    add(
      "sessions",
      "provider_sessions",
      { provider_session_id: sessionId, thread_id: id, provider_instance_id: instance },
      { id: sessionId, providerInstanceId: instance, lastError: pick([null, "Limit", "Gone"]) },
    );
    insert("provider_session_bindings", { provider_session_id: sessionId, thread_id: id });
  }
  if (relation === "subagent" && chance(0.4)) {
    const nodeId = `node:gen:${index}:runless`;
    const status = pick(["pending", "running", "waiting", "completed"]);
    add(
      "nodes",
      "nodes",
      {
        node_id: nodeId,
        thread_id: id,
        run_id: null,
        root_node_id: nodeId,
        kind: "root_turn",
        status,
        started_at: at(base),
      },
      {
        id: nodeId,
        threadId: id,
        runId: null,
        rootNodeId: nodeId,
        kind: "root_turn",
        status,
        startedAt: at(base),
      },
    );
  }
  made.push({ id, root: payload.lineage.rootThreadId, runIds });
}

db.exec("BEGIN");
for (let index = 0; index < Number(count); index += 1) addThread(index);
db.exec("COMMIT");
db.close();

const serverRequire = NodeModule.createRequire(NodePath.join(repo, "apps/server/package.json"));
const effect = (name) =>
  import(NodeURL.pathToFileURL(serverRequire.resolve(`effect/${name}`)).href);
const load = (relative) => import(NodeURL.pathToFileURL(NodePath.join(repo, relative)).href);
const Effect = await effect("Effect");
const Layer = await effect("Layer");
const Schema = await effect("Schema");
const Digest = await effect("crypto/Digest");
const SqlClient = await effect("sql/SqlClient");
const NodeSqliteClient = await load("packages/shared/src/nodeSqliteClient.ts");
const { ProjectionStoreV2, layer } = await load(
  "apps/server/src/orchestration-v2/ProjectionStore.ts",
);
const { loadSubscriberShellSnapshot } = await load(
  "apps/server/src/orchestration-v2/ShellStream.ts",
);
const { OrchestrationV2ShellSnapshot } = await load("packages/contracts/src/orchestrationV2.ts");
const encode = Schema.encodeEffect(Schema.toCodecJson(OrchestrationV2ShellSnapshot));

const program = Effect.gen(function* () {
  const store = yield* ProjectionStoreV2;
  const sql = yield* SqlClient.SqlClient;
  const read = (options) =>
    loadSubscriberShellSnapshot({
      sql,
      listShellIndex: store.listActiveShellIndex(),
      readThreads: (threadIds) =>
        store.readShellSnapshot({ location: "active", ...(threadIds ? { threadIds } : {}) }),
      listProjects: Effect.succeed([]),
      latestSequence: Effect.succeed(0),
      options,
    }).pipe(Effect.flatMap(({ snapshot }) => encode(snapshot)));
  return {
    full: yield* read({ omitIdleSubagents: false, omitOlderSettled: false }),
    trimmed: yield* read({ omitIdleSubagents: true, omitOlderSettled: true }),
  };
});
const environment = layer.pipe(
  Layer.provideMerge(
    Layer.mergeAll(
      NodeSqliteClient.layer({ filename: database }),
      Layer.succeed(Digest.Digest, {}),
    ),
  ),
);
const expected = await Effect.runPromise(program.pipe(Effect.provide(environment)));
NodeFS.writeFileSync(outFile, JSON.stringify(expected));
console.log(
  `${expected.full.threads.length} threads, ${expected.trimmed.threads.length} after the trims`,
);
