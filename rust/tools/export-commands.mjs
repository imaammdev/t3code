// What recording a visit to a thread needs from the TypeScript source: the SQL
// the original's own stores write it with, how a search text folds, and the
// original's answers for a run of opens.

/** The commands the Rust server carries out, thread commands first. */
export const PORTED_COMMANDS = [
  "thread.create",
  "thread.archive",
  "thread.unarchive",
  "thread.delete",
  "thread.settle",
  "thread.unsettle",
  "thread.snooze",
  "thread.unsnooze",
  "thread.auto-settle.set",
  "thread.pin",
  "thread.unpin",
  "thread.pin.reorder",
  "thread.active.reorder",
  "thread.tag.set",
  "thread.group.set",
  "thread.tool-overrides.set",
  "thread.visit",
  "thread.mark-unread",
  "thread.metadata.update",
  "thread.issue.link",
  "thread.issue.unlink",
  "thread.runtime-mode.set",
  "thread.interaction-mode.set",
  "thread.stop",
  "message.dispatch",
  "run.interrupt",
  "runtime-request.respond",
  "queued-run.cancel",
  "queue.resume",
  "prepared-run.release",
  "prepared-run.progress",
  "prepared-run.fail",
  "prepared-run.retry",
  "queued-run.edit",
  "queued-run.reorder",
  "queued-run.start",
  "queued-message.promote-to-steer",
  "thread.model-selection.set",
  "thread.user-input.dismiss",
  "provider-session.detach",
  "project.create",
  "project.update",
  "project.delete",
];

const SEARCH = "packages/shared/src/paletteSearch.ts";

/** Runs of characters as `[first, last]`, for a list too long to spell out. */
function ranges(codes) {
  const found = [];
  for (const code of codes) {
    if (found.at(-1)?.[1] === code - 1) found.at(-1)[1] = code;
    else found.push([code, code]);
  }
  return found;
}

const isSurrogate = (code) => code >= 0xd800 && code <= 0xdfff;

/** Each character of the first plane that folds to another, beside what it folds to. */
function folds(foldWords) {
  const pairs = [];
  for (let code = 0x80; code < 0x10000; code++) {
    if (isSurrogate(code)) continue;
    const character = String.fromCharCode(code);
    if (character.normalize("NFC") !== character) continue;
    // Between letters, so that a mark or a space is not taken for an edge.
    const folded = foldWords(`a${character}a`);
    const plain = `a${character.toLowerCase()}a`;
    if (folded !== plain && folded.length === 3) pairs.push([character, folded[1]]);
  }
  return Object.fromEntries(pairs);
}

/** Characters that normalizing can change, join to the one before, or trade with it. */
function unsettled() {
  const joining = new Set();
  const codes = [];
  for (let code = 0x80; code < 0x110000; code++) {
    if (isSurrogate(code)) continue;
    for (const part of [...String.fromCodePoint(code).normalize("NFD")].slice(1))
      joining.add(part.codePointAt(0));
  }
  for (let code = 0x1161; code <= 0x11c2; code++) joining.add(code);
  for (let code = 0x80; code < 0x110000; code++) {
    if (isSurrogate(code)) continue;
    const character = String.fromCodePoint(code);
    const nfd = (text) => text.normalize("NFD");
    const moves =
      nfd(`a${character}\u0334`) === `a\u0334${character}` ||
      nfd(`a\u0301${character}`) === `a${character}\u0301`;
    if (joining.has(code) || moves || character.normalize("NFC") !== character) codes.push(code);
  }
  return ranges(codes);
}

async function statements({ effect, load, sqlLayerOver }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const DateTime = await effect("DateTime");
  const Digest = await effect("crypto/Digest");
  const Events = await load("apps/server/src/persistence/OrchestrationEventStore.ts");
  const Receipts = await load("apps/server/src/orchestration-v2/CommandReceiptStore.ts");
  const Projections = await load("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const Outbox = await load("apps/server/src/orchestration-v2/EffectOutbox.ts");
  const Projects = await load("apps/server/src/orchestration-v2/ProjectStore.ts");
  const time = (day) => DateTime.makeUnsafe(`2020-01-0${day}T00:00:00.000Z`);
  const names = new Map([
    ["$thread", "threadId"],
    ["$project", "projectId"],
    ["$title", "title"],
    ["instance", "providerInstanceId"],
    ["auto", "runtimeMode"],
    ["plan", "interactionMode"],
    ["$active", "activeProviderThreadId"],
    ["$command", "commandId"],
    ["$event", "eventId"],
    ["$oldest", "oldestLog"],
    ["$type", "commandType"],
    ["$worktree", "worktreePath"],
    ["$session", "providerSessionId"],
    ["$effect", "effectId"],
    ["$reason", "reason"],
    ["preview.cleanup", "effectType"],
    ["thread.visit-recorded", "eventType"],
    [900_001, "sequence"],
    [DateTime.formatIso(time(1)), "createdAt"],
    [DateTime.formatIso(time(2)), "updatedAt"],
    [DateTime.formatIso(time(3)), "archivedAt"],
    [DateTime.formatIso(time(4)), "deletedAt"],
    [DateTime.formatIso(time(5)), "occurredAt"],
    [DateTime.formatIso(time(7)), "settledAt"],
  ]);
  const thread = {
    createdBy: "user",
    creationSource: "web",
    id: "$thread",
    projectId: "$project",
    title: "$title",
    providerInstanceId: "instance",
    modelSelection: { instanceId: "instance", model: "m" },
    runtimeMode: "auto",
    interactionMode: "plan",
    branch: null,
    worktreePath: null,
    activeProviderThreadId: "$active",
    lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: "$thread" },
    forkedFrom: null,
    createdAt: DateTime.formatIso(time(1)),
    updatedAt: DateTime.formatIso(time(2)),
    archivedAt: DateTime.formatIso(time(3)),
    deletedAt: DateTime.formatIso(time(4)),
  };
  const notes = [];
  const bind = (param) => {
    if (names.has(param)) return { bind: names.get(param) };
    if (typeof param === "string" && param.startsWith("event-log-run:$"))
      return { bind: "oldestLogName" };
    if (typeof param === "string" && param.startsWith("{")) {
      if (param.includes('"lineage"')) return { bind: "threadPayload" };
      if (param.includes('"preview.cleanup"')) return { bind: "effectPayload" };
      return { bind: param.includes("lastVisitedAt") ? "eventPayload" : "eventMetadata" };
    }
    // The clock at the time of the write.
    if (typeof param === "string" && /^\d{4}-\d\d-\d\dT/.test(param)) return { bind: "now" };
    return { value: param };
  };
  const answer = (sql) => {
    if (sql.includes("substr(projection_name"))
      return Array.from({ length: 1001 }, (_, at) => ({ id: `$${at}`, startedAfter: at }));
    if (/INSERT INTO orchestration_events/.test(sql)) return [{ sequence: 900_001 }];
    if (/SELECT payload_json, updated_at\s+FROM/.test(sql))
      return [{ payload_json: JSON.stringify(thread), updated_at: thread.updatedAt }];
    return [];
  };
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({ sql, params: params.map(bind) });
      return answer(sql);
    });
  const connection = {
    execute,
    executeRaw: execute,
    executeValues: execute,
    executeValuesUnprepared: execute,
    executeUnprepared: execute,
  };
  const base = Layer.mergeAll(await sqlLayerOver(connection), Layer.succeed(Digest.Digest, {}));
  const context = await Effect.runPromise(
    Effect.scoped(
      Layer.build(
        Layer.mergeAll(
          Events.layer,
          Receipts.layer,
          Projections.layer,
          Outbox.layer,
          Projects.layer,
        ).pipe(Layer.provideMerge(base)),
      ),
    ),
  );
  const taken = (pattern) => {
    const found = notes.filter(({ sql }) => pattern.test(sql));
    if (found.length !== 1) throw new Error(`${found.length} statements fit ${pattern}`);
    return found[0];
  };
  const startLog = taken(/^\s*INSERT INTO orchestration_v2_projection_metadata/);
  const logs = taken(/^\s*SELECT substr\(projection_name/);
  const dropLog = taken(/^\s*DELETE FROM orchestration_v2_projection_metadata/);
  const run = async (call, pattern) => {
    notes.length = 0;
    await Effect.runPromise(call);
    return taken(pattern);
  };
  const events = Context.get(context, Events.OrchestrationEventStore);
  const receipts = Context.get(context, Receipts.CommandReceiptStoreV2);
  const projections = Context.get(context, Projections.ProjectionStoreV2);
  const receipt = {
    commandId: "$command",
    threadId: "$thread",
    commandType: "$type",
    acceptedAt: time(5),
    resultSequence: 900_001,
    status: "accepted",
    error: null,
  };
  const named = ({ sql, params }, places) => ({
    sql,
    params: params.map((param, at) => (at in places ? { bind: places[at] } : param)),
  });
  const receiptPlaces = { 1: "aggregateKind", 4: "acceptedAt", 6: "status", 7: "error" };
  const event = {
    id: "$event",
    type: "thread.visit-recorded",
    threadId: "$thread",
    providerInstanceId: "instance",
    occurredAt: time(5),
    payload: { lastVisitedAt: time(6) },
  };
  const [stored] = await Effect.runPromise(
    events.appendAgentEvents({ commandId: "$command", events: [event] }),
  );
  const append = taken(/INSERT INTO orchestration_events/);
  notes.length = 0;
  await Effect.runPromise(projections.applyStoredEvents([stored]));
  const writes = notes.filter(({ sql }) => /^\s*(INSERT|UPDATE|DELETE)/.test(sql));
  if (writes.length !== 2) throw new Error(`a visit changes ${writes.length} projections`);
  const applied = async (type, payload, count) => {
    notes.length = 0;
    const next = { ...event, type, payload };
    await Effect.runPromise(
      projections.applyStoredEvents([{ sequence: 900_001, commandId: "$command", event: next }]),
    );
    const found = notes.filter(({ sql }) => /^\s*(INSERT|UPDATE|DELETE)/.test(sql));
    if (found.length !== count) throw new Error(`${type} changes ${found.length} projections`);
    return found;
  };
  const decoded = {
    ...thread,
    createdAt: time(1),
    updatedAt: time(2),
    archivedAt: time(3),
    deletedAt: time(4),
    worktreePath: "$worktree",
    pullRequests: [],
  };
  const [queueScript] = await applied(
    "thread.settled",
    { ...decoded, settledOverride: "settled", settledAt: time(7) },
    3,
  );
  const [dropScript] = await applied("thread.metadata-updated", decoded, 3);
  const [detachSession] = await applied(
    "provider-session.detached",
    { providerSessionId: "$session", detachedAt: time(5), reason: "$reason" },
    2,
  );
  const projects = Context.get(context, Projects.ProjectStoreV2);
  const created = {
    type: "project.created",
    payload: {
      projectId: "$project",
      title: "$title",
      workspaceRoot: "$root",
      defaultModelSelection: null,
      scripts: [],
      createdAt: "",
      updatedAt: "",
    },
  };
  const upsertProject = await run(projects.apply(created), /INSERT INTO projection_projects/);
  const columns = /INSERT INTO projection_projects \(([^)]*)\)/.exec(upsertProject.sql)[1];
  const appendProject = await run(
    Effect.ignore(
      events.appendProjectEvent({
        type: "project.deleted",
        eventId: "$event",
        aggregateKind: "project",
        aggregateId: "$project",
        occurredAt: DateTime.formatIso(time(5)),
        commandId: "$command",
        causationEventId: null,
        correlationId: "$command",
        metadata: {},
        payload: { projectId: "$project", deletedAt: DateTime.formatIso(time(4)) },
      }),
    ),
    /INSERT INTO orchestration_events/,
  );
  const outbox = Context.get(context, Outbox.EffectOutboxV2);
  const effectOf = (type, id) => ({
    id,
    commandId: "$command",
    threadId: "$thread",
    availableAt: time(5),
    request: { type },
  });
  return {
    findProject: await run(
      projects.get("$project", { includeDeleted: true }),
      /FROM projection_projects/,
    ),
    // Bound by column, which is the order the original writes them in.
    upsertProject: {
      sql: upsertProject.sql,
      params: columns.split(",").map((column) => ({ bind: column.trim() })),
    },
    appendProject: named(appendProject, { 3: "eventType", 8: "actorKind", 9: "eventPayload" }),
    queueScript,
    dropScript,
    detachSession,
    enqueue: await run(
      outbox.enqueue([effectOf("preview.cleanup", "$effect")]),
      /INSERT INTO orchestration_v2_effect_outbox/,
    ),
    markCleanup: await run(
      outbox.enqueue([effectOf("thread-content.purge", "$effect")]),
      /^\s*UPDATE orchestration_v2_effect_outbox/,
    ),
    cancelEffects: await run(
      outbox.cancelUnsettled({
        threadId: "$thread",
        effectTypes: ["preview.cleanup"],
        reason: "$reason",
      }),
      /^\s*UPDATE orchestration_v2_effect_outbox/,
    ),
    startLog,
    logs,
    dropLog,
    receipt: await run(
      receipts.getByCommandId("$command"),
      /SELECT[^]*FROM orchestration_command_receipts/,
    ),
    reserve: named(
      await run(receipts.insertIfAbsent(receipt), /INSERT INTO orchestration_command_receipts/),
      receiptPlaces,
    ),
    settle: named(
      await run(receipts.upsert(receipt), /INSERT INTO orchestration_command_receipts/),
      receiptPlaces,
    ),
    append,
    project: writes[0],
    projected: writes[1],
  };
}

/** A run of opens, each on top of the last, with the original's stats after it. */
function openCases({ recordThreadOpen }) {
  const minute = 60_000;
  const day = 24 * 60 * minute;
  const start = Date.parse("2026-01-01T00:00:00.000Z");
  const opens = [
    [0],
    [5 * minute, "Fix sidebar"],
    [9 * minute, "fix  SIDEBAR"],
    [11 * minute, '"Ørsted’s Straße"'],
    [day, "a very long query that is cut at thirty-two"],
    [day + 1, "thirty-one letters then a rocket 🚀"],
    [day - minute, "back"],
    [3 * day, "   "],
    [20 * day, "ΣΊΣΥΦΟΣ İstanbul"],
    [23 * day + 12_345, "日本語 検索"],
    [60 * day],
    [61 * day, "thirty-one letters in this one🚀 x"],
  ];
  let previous = null;
  return opens.map(([after, query]) => {
    const at = start + after;
    previous = recordThreadOpen(previous, at, query);
    return { at, query: query ?? null, opens: JSON.stringify(previous) };
  });
}

export async function exportCommands({ effect, load, sourceOf, sqlLayerOver, write }) {
  const search = await load(SEARCH);
  const lines = sourceOf(SEARCH).match(
    /^const (?:DAY_MS|PICK_WINDOW_MS|THREAD_SEARCH_\w+) = .*;$/gm,
  );
  const limits = new Function(
    `${lines.join("\n")}
    return {
      pickWindowMs: PICK_WINDOW_MS,
      pickLimit: THREAD_SEARCH_PICK_LIMIT,
      pickMaxLength: THREAD_SEARCH_PICK_MAX_LENGTH,
    };`,
  )();
  const recorded = await statements({ effect, load, sqlLayerOver });
  write("commands.json", {
    statements: recorded,
    opens: {
      halfLifeMs: search.SEARCH_RECENCY_HALF_LIFE_MS,
      dedupeMs: search.THREAD_OPEN_DEDUPE_MS,
      ...limits,
    },
    folds: folds(search.foldWords),
    unsettled: unsettled(),
  });
  write("command-cases.json", openCases(search));
  return recorded;
}
