// The statements the original reads a page of a thread's history with, found by
// asking its own store for pages over a connection that only takes notes.

const LISTS = "FROM json_each(?) AS wanted";

// What each statement binds, in order; a string starting with "=" is a constant.
const NAMES = [
  ["timelineRuns", /SELECT run_id AS id, status, ordinal,/, ["threadId"]],
  ["timelineAttempts", /SELECT attempt_id AS id, run_id AS runId/, ["threadId"]],
  ["timelineItems", /item\.inline_work_output AS persistent_output/, ["threadId"]],
  ["timelineMeta", /END AS parent_item_id/, ["rowIds"]],
  ["nodeRoots", /SELECT node\.node_id, node\.root_node_id/, ["nodeIds"]],
  ["historySequence", /SELECT COALESCE\(MAX\(sequence\), 0\) AS sequence\s/, ["threadId"]],
  ["foldMeta", /END AS assistant_raw_text/, null],
  [
    "oversizedRuns",
    /SELECT value FROM json_each\(\?\)[\s\S]*AND item_count > \?/,
    ["threadIds", "="],
  ],
  ["historyItems", /SELECT item\.thread_id, item\.turn_item_id, item\.payload_json/, ["sources"]],
  ["historySizes", /AS subagent_bytes/, ["threadId", "threadId", "threadId", "sources"]],
  ["historyMessageSizes", /octet_length\(message\.payload_json\)/, ["messageIds", "threadId"]],
  ["historySubagents", /AND subagent_id IN \(SELECT value/, ["threadId", "subagentIds"]],
  ["historyMessages", /SELECT message\.payload_json/, ["messageIds", "threadId"]],
  ["isFork", /SELECT 1 FROM orchestration_v2_projection_threads/, ["threadId"]],
  [
    "ordinalOfItem",
    /SELECT ordinal FROM[^?]*WHERE turn_item_id = \? AND thread_id = \?/,
    ["itemId", "threadId"],
  ],
  ["ordinalOfMessage", /message_ordinal_idx/, ["threadId", "messageId"]],
  ["rowsBetween", /SELECT COUNT\(\*\) AS rows FROM \(/, ["threadId", "after", "before", "="]],
  ["rowPast", /LIMIT 1 OFFSET \?/, ["threadId", "after", "before", "offset"]],
  [
    "turnsAfter",
    /ordinal <= \?[\s\S]*ORDER BY ordinal LIMIT \?/,
    ["threadId", "after", "through", "="],
  ],
  ["rowsReached", /SELECT COUNT\(\*\) AS rows FROM orch/, ["threadId", "after", "before"]],
];

export async function historyStatements({ effect, load, sqlLayerOver, threadRow }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const Digest = await effect("crypto/Digest");
  const ProjectionStore = await load("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const paging = await load("apps/server/src/orchestration-v2/threadHistoryPaging.ts");
  // A completed run whose reply, tool call and subagent all fold, then a newer prompt.
  const types = [
    ..."user_message command_execution dynamic_tool subagent assistant_message".split(" "),
    ..."command_execution assistant_message".split(" "),
  ];
  const time = "2026-01-01T00:00:00.000Z";
  const payload = (type, at) => ({
    id: `$item${at}`,
    threadId: "$thread",
    runId: "$run",
    nodeId: "$node",
    providerThreadId: null,
    providerTurnId: null,
    nativeItemRef: null,
    parentItemId: null,
    ordinal: at,
    status: "completed",
    title: null,
    startedAt: null,
    completedAt: null,
    updatedAt: time,
    type,
    messageId: `$message${at}`,
    text: "Now more.",
    streaming: false,
    attachments: [],
    inputIntent: "turn_start",
    createdBy: "user",
    creationSource: "web",
    subagentId: "$subagent",
    origin: "provider_native",
    driver: "codex",
    prompt: "",
    providerInstanceId: "p",
    childThreadId: null,
    result: null,
    input: "",
    toolName: "x",
  });
  const packed = types.map((type, at) => [
    at + 1,
    `$item${at}`,
    "$run",
    "$node",
    type,
    "completed",
    at,
    0,
  ]);
  const answer = (sql, params) => {
    const has = (text) => sql.includes(text);
    if (/SELECT payload_json, updated_at\s+FROM/.test(sql)) return [threadRow("$thread", null)];
    if (has("SELECT run_id AS id, status, ordinal,")) {
      return [{ id: "$run", status: "completed", ordinal: 1, startedAt: null }];
    }
    if (has("SELECT attempt_id AS id, run_id AS runId")) {
      return [
        { id: "$a", runId: "$run", rootNodeId: "$node", attemptOrdinal: 1, status: "completed" },
      ];
    }
    if (has("json_group_array(json_array(")) return [{ items: JSON.stringify(packed) }];
    if (has("AS parent_item_id")) {
      return packed.map(([rowid], at) => ({
        rowid,
        parent_item_id: null,
        input_intent: at === 0 ? "turn_start" : null,
        created_by: at === 0 ? "user" : null,
        message_id: /message/.test(types[at]) ? `$message${at}` : null,
      }));
    }
    if (has("AS subagent_bytes")) {
      return packed.map(([, id]) => ({
        thread_id: "$thread",
        turn_item_id: id,
        bytes: 1,
        subagent_id: null,
        subagent_bytes: 0,
      }));
    }
    if (has("SELECT item.thread_id, item.turn_item_id, item.payload_json")) {
      return types.map((type, at) => ({
        thread_id: "$thread",
        turn_item_id: `$item${at}`,
        payload_json: JSON.stringify(payload(type, at)),
      }));
    }
    if (has("AS version")) return [{ version: "1" }];
    if (has("AS sequence")) return [{ sequence: 1 }];
    if (has("COUNT(*) AS rows FROM (")) return [{ rows: 1001 }];
    if (has("COUNT(*) AS rows")) return [{ rows: 1000 }];
    if (has("message_ordinal_idx")) return [{ ordinal: 1 }];
    if (has("OFFSET ?")) return [{ id: "$item5", ordinal: 5 + params.at(-1) }];
    if (has("user_message_idx") && has("SELECT turn_item_id AS id, ordinal")) {
      return [{ id: "$item5", ordinal: 5 }];
    }
    if (/SELECT ordinal FROM[^?]*WHERE turn_item_id = \? AND thread_id/.test(sql)) {
      return [{ ordinal: 2000 }];
    }
    return [];
  };
  const notes = [];
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({ sql, params });
      return answer(sql, params);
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
        ProjectionStore.layer.pipe(
          Layer.provideMerge(
            Layer.mergeAll(await sqlLayerOver(connection), Layer.succeed(Digest.Digest, {})),
          ),
        ),
      ),
    ),
  );
  const store = Context.get(context, ProjectionStore.ProjectionStoreV2);
  const cursor = (at, more = {}) =>
    paging.encodeThreadHistoryCursor({
      snapshotSequence: 1,
      sourceThreadId: "$thread",
      sourceItemId: `$item${at}`,
      position: at,
      ordinal: at,
      ...more,
    });
  const turn = { inclusive: true, deferredTurn: true, deferredSubagents: true };
  const asked = [
    [cursor(6), undefined, false, "work"],
    [cursor(6), "$item1", false, "deferred-turns"],
    [cursor(6), "$item1", false, undefined],
    [cursor(6), "$message4", false, "detached-turns"],
    // The whole index is held by now, so a fold is read from it too.
    [cursor(5, turn), "$item1", false, "work"],
  ];
  const found = {};
  for (const [at, through, conversation, mode] of asked) {
    const exit = await Effect.runPromiseExit(
      store.getThreadHistoryPage("$thread", at, through, conversation, mode),
    );
    if (exit._tag === "Failure") throw new Error(`reading a stand-in page failed: ${exit.cause}`);
  }
  for (const [name, text, binds] of NAMES) {
    const texts = new Map(
      notes
        .filter(({ sql }) => text.test(sql))
        .map(({ sql, params }) => [sql.replaceAll(/\s+/g, " "), { sql, params }]),
    );
    if (texts.size !== 1) throw new Error(`${name} has ${texts.size} texts`);
    const [{ sql, params }] = texts.values();
    // The one list among a long statement's constants.
    const names = binds ?? params.map((param) => (/^\[\{/.test(String(param)) ? "runs" : "="));
    if (names.length !== params.length) {
      throw new Error(`${name} binds ${params.length} values, not ${names.length}`);
    }
    if (binds === null && !sql.replaceAll(/\s+/g, " ").includes(LISTS)) {
      throw new Error(`${name} reads no list`);
    }
    found[name] = {
      sql,
      params: params.map((value, index) =>
        names[index] === "=" ? { value } : { bind: names[index] },
      ),
    };
    if (found[name].params.some(({ value }) => String(value).includes("$t"))) {
      throw new Error(`${name} binds an id with no name`);
    }
  }
  return found;
}
