// What running a turn needs from the TypeScript source: the SQL that keeps what each event
// says, the places of a thread's items, the outbox lanes of turn work, and what an ACP
// session can do.

const STORE = "apps/server/src/orchestration-v2/";

/** The lanes of work this server takes up for the turns it runs itself. */
const LANES = ["control", "turns", "titles"];

/** One record per kind of event. Every field holds a value no other field has. */
function samples(at) {
  const handoff = {
    id: "$id",
    threadId: "$thread",
    targetRunId: "$run",
    fromProviderThreadIds: [],
    toProviderThreadId: "$providerThread",
    coveredRunOrdinals: { from: 1, to: 1 },
    strategy: "manual_context",
    status: "ready",
    summaryMessageId: null,
    summaryText: "summary",
    createdByProviderInstanceId: null,
    createdAt: at(1),
    updatedAt: at(2),
  };
  const ref = (name) => ({ driver: "acpRegistry", nativeId: name, strength: "weak" });
  return {
    "run.updated": {
      id: "$id",
      threadId: "$thread",
      ordinal: 41,
      providerInstanceId: "instance",
      modelSelection: { instanceId: "instance", model: "m" },
      providerThreadId: "$providerThread",
      userMessageId: "$message",
      rootNodeId: "$root",
      activeAttemptId: "$attempt",
      status: "running",
      queuePosition: null,
      requestedAt: at(1),
      startedAt: at(2),
      completedAt: at(3),
      checkpointId: null,
      contextHandoffId: null,
    },
    "run-attempt.updated": {
      id: "$id",
      runId: "$run",
      attemptOrdinal: 42,
      rootNodeId: "$root",
      providerInstanceId: "instance",
      providerThreadId: "$providerThread",
      providerTurnId: "$turn",
      reason: "initial",
      status: "running",
      startedAt: at(1),
      completedAt: at(2),
    },
    "node.updated": {
      id: "$id",
      threadId: "$thread",
      runId: "$run",
      parentNodeId: "$parent",
      rootNodeId: "$root",
      kind: "tool_call",
      status: "running",
      countsForRun: true,
      providerThreadId: "$providerThread",
      providerTurnId: "$turn",
      nativeItemRef: ref("$native"),
      runtimeRequestId: null,
      checkpointScopeId: null,
      startedAt: at(1),
      completedAt: at(2),
    },
    "provider-session.attached": {
      id: "$id",
      driver: "driver",
      providerInstanceId: "instance",
      status: "ready",
      cwd: "/",
      model: "m",
      capabilities: null,
      createdAt: at(1),
      updatedAt: at(2),
      lastError: null,
    },
    "provider-thread.updated": {
      id: "$id",
      driver: "driver",
      providerInstanceId: "instance",
      providerSessionId: "$session",
      appThreadId: "$thread",
      ownerNodeId: "$owner",
      nativeThreadRef: ref("$native"),
      nativeConversationHeadRef: null,
      status: "active",
      firstRunOrdinal: 43,
      lastRunOrdinal: 44,
      handoffIds: [],
      forkedFrom: null,
      createdAt: at(1),
      updatedAt: at(2),
    },
    "provider-turn.updated": {
      id: "$id",
      providerThreadId: "$providerThread",
      nodeId: "$node",
      runAttemptId: "$attempt",
      nativeTurnRef: ref("$native"),
      ordinal: 45,
      status: "running",
      startedAt: at(1),
      completedAt: at(2),
    },
    "runtime-request.updated": {
      id: "$id",
      nodeId: "$node",
      providerTurnId: "$turn",
      nativeRequestRef: ref("$native"),
      kind: "command",
      status: "pending",
      responseCapability: { type: "live", providerSessionId: "$session" },
      createdAt: at(1),
      resolvedAt: at(2),
    },
    "message.updated": {
      createdBy: "user",
      creationSource: "web",
      id: "$id",
      threadId: "$thread",
      runId: "$run",
      nodeId: "$node",
      role: "assistant",
      text: "\\*漢字",
      attachments: [],
      streaming: false,
      createdAt: at(1),
      updatedAt: at(2),
    },
    "plan.updated": {
      id: "$id",
      threadId: "$thread",
      runId: "$run",
      nodeId: "$node",
      status: "active",
      kind: "todo_list",
      steps: [],
    },
    "turn-item.updated": {
      id: "$id",
      threadId: "$thread",
      runId: "$run",
      nodeId: "$node",
      providerThreadId: "$providerThread",
      providerTurnId: "$turn",
      nativeItemRef: null,
      parentItemId: "$parent",
      ordinal: 46,
      status: "running",
      title: null,
      startedAt: at(1),
      completedAt: null,
      updatedAt: at(2),
      type: "command_execution",
      input: "true",
    },
    "context-handoff.updated": handoff,
    "context-handoff.updated bodyOmitted": { ...handoff, bodyOmitted: true },
    "context-transfer.updated": {
      id: "$id",
      type: "provider_handoff",
      sourceThreadId: "$source",
      targetThreadId: "$target",
      sourcePoint: { threadId: "$source" },
      basePoint: null,
      sourceProviderInstanceId: "instance",
      targetProviderInstanceId: "instance",
      targetRunId: "$run",
      status: "resolved_portable",
      resolution: { strategy: "portable_context", contextHandoffId: "$handoff" },
      createdBy: "system",
      error: null,
      createdAt: at(1),
      updatedAt: at(2),
      consumedAt: null,
    },
    "checkpoint-scope.created": {
      id: "$id",
      threadId: "$thread",
      runId: "$run",
      nodeId: "$node",
      parentScopeId: null,
      providerThreadId: "$providerThread",
      kind: "root_run",
      ordinalWithinParent: 47,
      advancesAppRunCount: false,
      cwd: "/",
      createdAt: at(1),
    },
    "checkpoint.captured": {
      id: "$id",
      threadId: "$thread",
      scopeId: "$scope",
      runId: "$run",
      nodeId: "$node",
      parentCheckpointId: null,
      ordinalWithinScope: 48,
      appRunOrdinal: 49,
      ref: "r",
      status: "ready",
      files: [],
      capturedAt: at(1),
    },
  };
}

/** What a value is called where it is bound, or the value itself. */
function binder(payload) {
  const names = new Map(
    Object.entries(payload)
      .filter(([, value]) => value !== null && typeof value !== "object")
      .map(([name, value]) => [value, name]),
  );
  return (param) => {
    if (typeof param === "string" && param.startsWith("{"))
      return { bind: param.includes('"lineage"') ? "threadPayload" : "payload" };
    if (names.has(param)) return { bind: names.get(param) };
    if (param === "$thread") return { bind: "threadId" };
    if (param === "*漢字") return { bind: "searchText" };
    if (param === "漢字") return { bind: "cjkPairs" };
    if (typeof param === "string" && param.startsWith("2020-01-31")) return { bind: "occurredAt" };
    return { value: param };
  };
}

async function statements({ effect, load, sqlLayerOver }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const DateTime = await effect("DateTime");
  const Schema = await effect("Schema");
  const SqlClient = await effect("sql/SqlClient");
  const Digest = await effect("crypto/Digest");
  const contracts = await load("packages/contracts/src/orchestrationV2.ts");
  const Projections = await load(`${STORE}ProjectionStore.ts`);
  const Outbox = await load(`${STORE}EffectOutbox.ts`);
  const Positions = await load(`${STORE}TurnItemPositionStore.ts`);
  const at = (day) => `2020-01-0${day}T00:00:00.000Z`;
  const thread = {
    createdBy: "user",
    creationSource: "web",
    id: "$thread",
    projectId: "$project",
    title: "$title",
    providerInstanceId: "instance",
    modelSelection: { instanceId: "instance", model: "m" },
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    activeProviderThreadId: null,
    lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: "$thread" },
    forkedFrom: null,
    createdAt: at(1),
    updatedAt: at(2),
    archivedAt: null,
    deletedAt: null,
  };
  const notes = [];
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({ sql, params });
      return /SELECT payload_json, updated_at\s+FROM/.test(sql)
        ? [{ payload_json: JSON.stringify(thread), updated_at: thread.updatedAt }]
        : [];
    });
  const connection = {
    execute,
    executeRaw: execute,
    executeValues: execute,
    executeValuesUnprepared: execute,
    executeUnprepared: execute,
  };
  const context = await Effect.runPromise(
    Effect.scoped(
      Layer.build(
        Layer.mergeAll(Projections.layer, Outbox.layer).pipe(
          Layer.provideMerge(
            Layer.mergeAll(await sqlLayerOver(connection), Layer.succeed(Digest.Digest, {})),
          ),
        ),
      ),
    ),
  );
  const sql = Context.get(context, SqlClient.SqlClient);
  const record = async (call) => {
    notes.length = 0;
    await Effect.runPromise(call);
    return notes.slice();
  };
  const projections = Context.get(context, Projections.ProjectionStoreV2);
  const rest = samples(at);
  const acp = await load("packages/provider-acp/src/server/capabilities.ts");
  const capabilities = acp.AcpProviderCapabilities;
  rest["provider-session.attached"].capabilities = capabilities;
  rest["provider-session.updated"] = rest["provider-session.attached"];
  rest["provider-session.detached"] = { providerSessionId: "$session", detachedAt: at(1) };
  const written = {};
  const readEvent = Schema.decodeUnknownSync(contracts.OrchestrationV2DomainEventJson);
  for (const [type, payload] of Object.entries(rest)) {
    const event = readEvent({
      id: "$event",
      type: type.split(" ")[0],
      threadId: "$thread",
      occurredAt: "2020-01-31T00:00:00.000Z",
      payload,
    });
    const found = await record(
      projections.applyStoredEvents([{ sequence: 900_001, commandId: null, event }]),
    );
    const bind = binder(payload);
    written[type] = found
      .filter((note) => /^\s*(INSERT|UPDATE|DELETE)/.test(note.sql))
      // How far the log is kept is written once for all events.
      .filter((note) => !note.sql.includes("orchestration_v2_projection_metadata"))
      .map((note) => ({ sql: note.sql, params: note.params.map(bind) }));
  }
  const place = (type, name, column) => {
    for (const { sql: text, params } of written[type]) {
      if (!/^\s*INSERT/.test(text)) continue;
      const [, list] = /\(([^)]*)\)/.exec(text);
      const index = list.split(",").findIndex((part) => part.trim() === column);
      if (!("value" in params[index])) throw new Error(`${column} moved`);
      params[index] = { bind: name };
    }
  };
  place("message.updated", "streaming", "streaming");
  place("turn-item.updated", "inlineOutput", "inline_work_output");
  place("checkpoint-scope.created", "advancesAppRunCount", "advances_app_run_count");
  for (const [type, found] of Object.entries(written))
    for (const { sql: text, params } of found)
      for (const param of params)
        // A path into a stored document is the statement's own.
        if ("value" in param && !String(param.value).startsWith("$."))
          throw new Error(`${type}: ${JSON.stringify(param)} in ${text}`);

  const placed = async (input) => {
    const { writes, position } = Positions.preparePosition(sql, {
      threadId: "$thread",
      turnItemId: "$item",
      runId: "$run",
      ...input,
    });
    const found = await record(Effect.all([...writes, position]));
    const names = { $thread: "threadId", $item: "turnItemId", $run: "runId", 41: "runOrdinal" };
    return found.map((note) => ({
      sql: note.sql,
      params: note.params.map((param) =>
        param in names ? { bind: names[param] } : { value: param },
      ),
    }));
  };

  const outbox = Context.get(context, Outbox.EffectOutboxV2);
  // Work an earlier run left is the original's to take up or to cancel, so what each lane
  // claims is narrowed to what was queued since this server started.
  const own = ({ sql: text, params }) => {
    const mark = "AND candidate.status = 'pending'";
    const parts = text.split(mark);
    if (parts.length < 2) throw new Error("the candidates moved");
    const bound = [];
    let rest = params.map((param) =>
      param === "$worker"
        ? { bind: "worker" }
        : typeof param === "string" && /^\d{4}-\d\d-\d\dT/.test(param)
          ? { bind: "now" }
          : { value: param },
    );
    for (const part of parts.slice(0, -1)) {
      const count = part.split("?").length - 1;
      bound.push(...rest.slice(0, count), { bind: "since" });
      rest = rest.slice(count);
    }
    return {
      sql: parts.join(`${mark}\n        AND candidate.created_at >= ?`),
      params: [...bound, ...rest],
    };
  };
  const claims = {};
  const nexts = {};
  for (const lane of LANES) {
    const claimed = await record(outbox.claimNext({ workerId: "$worker", lane }));
    claims[lane] = own(claimed.find((note) => note.sql.includes("candidate.status")));
    const [next] = await record(outbox.nextClaimableAt({ lane }));
    nexts[lane] = own(next);
  }
  const lost = (await record(outbox.reconcileAfterProcessLoss))
    .filter((note) => note.sql.includes("'Cancelled because"))
    .map(({ sql: text, params }) => ({
      sql: text,
      params: params.map((param) =>
        /^\d{4}-\d\d-\d\dT/.test(param) ? { bind: "now" } : { value: param },
      ),
    }));
  if (lost.length !== 1) throw new Error("what a restart cancels moved");
  return {
    capabilities,
    lost: lost[0],
    writes: written,
    positions: {
      known: await placed({ runOrdinal: 41 }),
      kept: await placed({ runOrdinal: 41, keepExisting: true }),
      first: await placed({ runOrdinal: 41, placement: "run_start" }),
      unassigned: await placed({ runId: null, placement: "newest_run" }),
    },
    claims,
    nexts,
    dateTime: DateTime.formatIso(DateTime.makeUnsafe(0)),
  };
}

/** What preparing the folder of a new chat needs: names, stages and limits. */
async function launchData(load, sourceOf) {
  const setup = await load("packages/contracts/src/worktreeSetup.ts");
  const contracts = await load("packages/contracts/src/orchestrationV2.ts");
  const git = await load("packages/shared/src/git.ts");
  const patterns = [];
  const { test } = RegExp.prototype;
  RegExp.prototype.test = function (text) {
    patterns.push(this.source);
    return test.call(this, text);
  };
  try {
    git.isTemporaryWorktreeBranch("t3/0123abcd");
  } finally {
    RegExp.prototype.test = test;
  }
  const only = (found) => {
    if (found?.length !== 2) throw new Error("what a launch needs moved");
    return found[1];
  };
  const tracker = sourceOf("apps/server/src/project/WorktreeSetupTracker.ts");
  const orchestrator = sourceOf(`${STORE}Orchestrator.ts`);
  const driver = sourceOf("apps/server/src/vcs/GitVcsDriverCore.ts");
  const dropped = ["isHttpTransferFailure", "isSshConnectionDrop"].map((name) =>
    only(new RegExp(`function ${name}[^]*?\\/(\\^.+)\\/i\\.test\\(`).exec(driver)),
  );
  const names = ["t3/0123abcd", "t3code/0123abcd", "t3code/0b0e7c52-55d8-4f6e-9a5b-0123456789ab"];
  return {
    stages: setup.WORKTREE_SETUP_STAGE_ORDER,
    detailLength: setup.WORKTREE_SETUP_DETAIL_MAX_LENGTH,
    errorLength: setup.WORKTREE_SETUP_ERROR_MAX_LENGTH,
    retentionSeconds: Number(only(/FINISHED_RETENTION = "(\d+) seconds"/.exec(tracker))),
    temporaryBranch: only([null, ...patterns]),
    temporaryPrefix: git.buildTemporaryWorktreeBranchName(() => "").replace(/\W?$/, ""),
    flattened: names.map((name) => [name, git.flattenTemporaryWorktreeBranchName(name)]),
    failureCode: contracts.ORCHESTRATION_V2_WORKSPACE_PREPARATION_FAILURE_CODE,
    fetch: {
      minutes: Number(only(/FETCH_REMOTE_TIMEOUT_MS = \S+minutes\((\d+)\)/.exec(driver))),
      slowBytes: only(/FETCH_REMOTE_LOW_SPEED_BYTES_PER_SECOND = "(\d+)"/.exec(driver)),
      slowSeconds: only(/FETCH_REMOTE_LOW_SPEED_SECONDS = "(\d+)"/.exec(driver)),
      dropped,
    },
    preparation: only(/WORKSPACE_PREPARATION_INPUT = "([^"]+)"/.exec(orchestrator)),
  };
}

/** What an unread turn passes on to the next: what is read for it, and what comes out. */
async function handoffData({ effect, load, sourceOf }) {
  const Effect = await effect("Effect");
  const budgets = await load("packages/provider-core/src/server/handoffBudget.ts");
  const { deliverContextHandoffs, isSlashCommandMessage, withInlineContext } = await load(
    `${STORE}ContextHandoffDelivery.ts`,
  );
  const store = sourceOf(`${STORE}ProjectionStore.ts`);
  const only = (pattern) => {
    const found = pattern.exec(store);
    if (!found) throw new Error("what a handoff reads moved");
    return found[1];
  };
  const list = (name) =>
    Array.from(only(new RegExp(`const ${name}[^=]*= [^[]*\\[([^\\]]+)`)).matchAll(/"(\w+)"/g)).map(
      (found) => found[1],
    );
  const item = (type, index, more) => ({
    id: `item:${index}`,
    threadId: "thread:a",
    runId: `run:${Math.floor(index / 3)}`,
    providerThreadId: "provider-thread:a",
    status: "completed",
    title: null,
    type,
    ...more,
  });
  const user = (index, text, more = {}) =>
    item("user_message", index, {
      text,
      attachments: [],
      createdBy: "user",
      creationSource: "web",
      ...more,
    });
  const command = (index, output) =>
    item("command_execution", index, { input: `run ${index}`, output, exitCode: index % 2 });
  const long = '漢字 and "quotes"\n\t🚀 ';
  const lists = [
    [user(0, "Do this")],
    [
      user(0, "See /help and /path/to/file, then /plan it"),
      command(1, "out"),
      item("error", 2, { failure: { message: "It broke.\n/retry" } }),
    ],
    [
      user(0, "/compact"),
      user(1, " /Compact ", { attachments: [{ type: "file" }] }),
      user(2, "from a task", { scheduledTaskId: "task:1" }),
      user(3, "from a tool", { createdBy: "agent", creationSource: "mcp" }),
      user(4, "/go", { createdBy: "agent", senderThreadId: "thread:b" }),
    ],
    [
      item("dynamic_tool", 0, { toolName: "read" }),
      item("dynamic_tool", 1, { toolName: null }),
      item("web_search", 2, { title: "a search", patterns: ["one", "two", "one"] }),
      item("web_search", 3, {
        title: "b",
        results: [
          { url: "u1" },
          {},
          { url: "u2" },
          { url: "u3" },
          { url: "u4" },
          { url: "u5" },
          { url: "u6" },
        ],
      }),
      item("web_search", 4, { title: "only a title" }),
      item("run_interrupt_result", 5, { message: "Stopped." }),
      item("file_change", 6, { fileName: "a.ts" }),
      item("file_change", 7, { fileName: "a.ts", changes: [{ path: "b.ts" }, { path: "c.ts" }] }),
      item("proposed_plan", 8, { markdown: "# Plan" }),
      item("assistant_message", 9, { text: "Done." }),
      item("reasoning", 10, { text: "hidden" }),
      { ...command(11, undefined), exitCode: null },
    ],
    Array.from({ length: 24 }, (_, index) =>
      index % 4 === 0
        ? user(index, long.repeat(index + 1))
        : index % 4 === 3
          ? item("assistant_message", index, { text: long.repeat(index) })
          : command(index, `${long.repeat(index * 12)}end`),
    ),
  ];
  const cases = [];
  for (const items of lists)
    for (const budget of [64_000, 9_000, 4_500, 2_200]) {
      const coveredRunOrdinals = { from: 1, to: 1 + Math.floor(items.length / 3) };
      const coverage = budgets.handoffCoverage({ threadId: "thread:a", coveredRunOrdinals, items });
      const selected = budgets.selectHistory({
        messages: items.flatMap((item) => {
          const message = budgets.historicalMessage(budgets.limitCommandOutput(item));
          return message === null ? [] : [{ ...message, runStatus: "failed" }];
        }),
        coverage,
        omittedItems: 2,
        budget: 64_000,
      });
      const handoff = {
        id: "handoff",
        threadId: "thread:a",
        coveredRunOrdinals,
        strategy: "delta_since_target_last_seen",
        summaryText: budgets.renderHistory(selected.messages, selected.context),
        history: {
          messages: selected.messages,
          coverage,
          omittedItems: selected.omittedItems,
          omittedItemIds: selected.omittedItemIds,
        },
      };
      const told = [];
      const delivery = await Effect.runPromise(
        Effect.result(
          deliverContextHandoffs({
            handoffs: [handoff],
            providerThread: { nativeThreadRef: { nativeId: "native" }, appThreadId: "thread:a" },
            runId: "run:now",
            budget,
            alreadyDeliveredItemIds: new Set(),
            persist: (record) => Effect.sync(() => told.push(record.delivery)),
          }),
        ),
      );
      const isSent = delivery._tag === "Success";
      if (isSent) await Effect.runPromise(delivery.success.offered);
      cases.push({
        items,
        budget,
        summary: handoff.summaryText,
        history: handoff.history,
        prompt: isSent ? withInlineContext(delivery.success.context, "Go on") : null,
        delivery: told[0] ?? null,
      });
    }
  return {
    kinds: list("HANDOFF_HISTORY_ITEM_TYPES"),
    toolKinds: list("HANDOFF_TOOL_ITEM_TYPES"),
    toolItems: Number(only(/HANDOFF_TOOL_ITEMS_READ = (\d+)/)),
    inputLength: Number(only(/HANDOFF_COMMAND_INPUT_CHARS = ([\d_]+)/).replaceAll("_", "")),
    outputLength: budgets.HANDOFF_COMMAND_OUTPUT_CHARS,
    tokenCap: budgets.DEFAULT_HANDOFF_TOKEN_CAP,
    byteCap: budgets.handoffByteCap(Number.MAX_SAFE_INTEGER),
    slash: ["/go", " /go on", "/a/b", "/a/b c", "say /go", "/", "/go\nnow"].map((text) => [
      text,
      isSlashCommandMessage({ role: "user", text }),
    ]),
    cases,
  };
}

/** Texts a search reads otherwise than they are stored, and pairs of letters it keeps. */
async function searchCases(load) {
  const { readableSearchText, cjkSearchPairs } = await load(`${STORE}messageSearchIndex.ts`);
  const texts = [
    "plain",
    "a \\*star\\* and a \\_line\\_",
    "see [the file](/a/b.ts:3) now",
    "![picture](/a.png) after",
    "[nested [inner](/x) outer](/y)",
    "`[code](/x) \\*` and [text](/y)",
    "``two ` ticks`` [a](b)",
    "an open ` tick [a](b)\nnext [c](d)",
    "C:\\logs\\[old]\\.t3 stays",
    "&#91;quoted&#93; text",
    "[broken](no\nclose)",
    "[angle](<a b>) [angle](<>)",
    "[x](a (b) c) tail",
    "漢字かなカナ and 한국어",
    "か\u3099く single 漢 alone",
    "漢字 [漢字](/x)",
    "]( stray [ ]",
    "[a]  (b)",
    '[t](/u "title")',
    "line\r\n[a](b)\r\n`[c](d)",
  ];
  return texts.map((text) => {
    const readable = readableSearchText(text);
    return { text, readable, pairs: cjkSearchPairs(readable ?? text) };
  });
}

/** Texts that grow as an agent writes them, and what clients are told of them when. */
async function streamingCases(load) {
  const { makeAssistantStreamingFilter } = await load(`${STORE}assistantStreaming.ts`);
  const texts = [
    "One line that stays one line.",
    "First paragraph.\n\nSecond paragraph goes on.\n\nThird.",
    "Intro:\n- one\n- two and more\n- three\n\nAfter.",
    "Title below\n\n## Heading\n\nBody text.\n\n**Bold title**\n\nMore.",
    "Text\n# Top\nbody\n## Next\nbody two\n",
    "Code:\n\n```ts\nconst a = 1;\n\nconst b = 2;\n```\nafter the fence\n\nend",
    "- ```sh\n  ls\n\n  pwd\n  ```\n- next item\n\ndone",
    "1. - ~~~\n     a\n\n     b\n  out\n\nlast",
    "```npm test``` runs inline\n\nnext\n\nlast",
    "Windows\r\n\r\nline two\r\n\r\n- item\r\n- item two\r\n",
    "Old mac\r\rline two\r\r1) first\r2) second\r",
    "~~~~\n~~~\nstill code\n~~~~\nout\n\nend",
    "漢字の段落。\n\n🚀 emoji paragraph\n\n* star\n* star two\n",
    '::browser-complete{title="Done it"}',
    '::browser-complete{title="Done \\"it',
    "**not a title** because text follows\n\nnext\n\nend",
  ];
  const cases = [];
  for (const type of ["assistant_message", "reasoning"])
    for (const text of texts)
      for (const [size, every] of [
        [7, 50],
        [13, 450],
      ]) {
        const filter = makeAssistantStreamingFilter("paragraph");
        const steps = [];
        let at = 1_000;
        const told = (events) => events.map((event) => event.turnItem.text);
        const write = (shown, streaming) => {
          const turnItem = { id: "item", type, text: shown, streaming };
          const event = filter.filter({ type: "turn_item.updated", turnItem }, at);
          steps.push({ at, type, text: shown, streaming, told: told(event ? [event] : []) });
        };
        const letters = Array.from(text);
        for (let end = size; end < letters.length + size; end += size) {
          write(letters.slice(0, end).join(""), true);
          at += every;
          if (end % 3 === 0) {
            steps.push({ at, type, text: null, told: told(filter.takeIdleFlushes(at)) });
            at += end % 2 === 0 ? 900 : 10;
          }
        }
        write(text, false);
        cases.push(steps);
      }
  return cases;
}

/** Changes to a file as the patches an item shows. */
async function patchCases(load) {
  const { FILE_HEADERS_ONLY, formatPatch, structuredPatch } = await load(
    "packages/provider-acp/node_modules/diff/libesm/index.js",
  );
  const line = (at) => `line ${at}\n`;
  const many = Array.from({ length: 30 }, (_, at) => line(at));
  const swapped = (...at) => many.map((text, index) => (at.includes(index) ? "new\n" : text));
  const pairs = [
    ["a\nb\nc\n", "a\nx\nc\n"],
    ["a\nb", "a\nb\n"],
    ["a\nb\n", "a\nb"],
    ["", "a\nb\n"],
    ["a\nb\n", ""],
    [many.join(""), swapped(4).join("")],
    [many.join(""), swapped(4, 11).join("")],
    [many.join(""), swapped(4, 12).join("")],
    [many.join(""), swapped(0, 29).join("")],
    [many.join(""), many.slice(3, 20).join("")],
    ["one\ntwo\nthree\n", "zero\none\nthree\nfour\n"],
  ];
  return pairs.map(([before, after]) => ({
    before,
    after,
    patch: formatPatch(
      structuredPatch("/a/file", "/a/file", before, after, undefined, undefined, { context: 3 }),
      FILE_HEADERS_ONLY,
    ),
  }));
}

export async function exportTurns({ effect, load, sourceOf, sqlLayerOver, write }) {
  const { dateTime: _dateTime, ...recorded } = await statements({ effect, load, sqlLayerOver });
  const attachments = await load("packages/contracts/src/chatAttachment.ts");
  const orchestration = await load("packages/contracts/src/orchestrationV2.ts");
  const { cases: handoffs, slash, ...handoff } = await handoffData({ effect, load, sourceOf });
  const sessions = sourceOf(`${STORE}ProviderSessionManager.ts`);
  const minutes = (name) => {
    const found = new RegExp(`const ${name} = (\\d+) \\* 60 \\* 1000;`).exec(sessions);
    if (!found) throw new Error(`${name} moved`);
    return Number(found[1]);
  };
  write("turns.json", {
    ...recorded,
    idleMinutes: {
      resumable: minutes("DEFAULT_IDLE_TIMEOUT_MS"),
      other: minutes("NO_RESUME_IDLE_TIMEOUT_MS"),
    },
    handoff,
    missingFolder: {
      code: orchestration.WORKSPACE_MISSING_ERROR_CODE,
      message: orchestration.missingWorkspaceMessage(""),
    },
    maxInputLength: attachments.PROVIDER_SEND_TURN_MAX_INPUT_CHARS,
  });
  write("launch.json", await launchData(load, sourceOf));
  write("turn-cases.json", {
    handoffs,
    slash,
    search: await searchCases(load),
    streaming: await streamingCases(load),
    patches: await patchCases(load),
  });
  return Object.fromEntries(
    Object.values(recorded.writes)
      .flat()
      .map((statement, at) => [`turns${at}`, statement]),
  );
}
