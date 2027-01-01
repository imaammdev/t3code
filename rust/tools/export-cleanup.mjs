// What carrying out the work a deleted thread leaves needs from the TypeScript
// source: the SQL of the purge, the outbox and the scheduled tasks, and which
// files an attachment id names.

/** The work the Rust server carries out. A new title is only told to a running provider. */
const PORTED_EFFECTS = [
  "checkpoint.capture",
  "provider-session.apply-thread-title",
  "scheduled-tasks.cleanup",
  "terminal.cleanup",
  "preview.cleanup",
  "attachment.cleanup",
  "thread-content.purge",
];

const TASKS = "apps/server/src/scheduledTasks/ScheduledTaskService.ts";

/** The statements of a function that is private to its service, read from its text. */
function taskStatements(source) {
  const start = source.indexOf("const deleteForThread = Effect.fn(");
  const body = source.slice(start, source.indexOf("yield* Effect.forEach(removed", start));
  const cancelled = /UNSUCCESSFUL_RUN_ERRORS = \{[^}]*cancelled: "([^"]+)"/.exec(source)?.[1];
  const found = [...body.matchAll(/sql(?:<[^`]*>)?`([^`]*)`/g)].map(([, text]) => {
    const params = [];
    const sql = text.replaceAll(/\$\{([^}]*)\}/g, (_, name) => {
      if (name === "threadId") params.push({ bind: "threadId" });
      else if (name === "UNSUCCESSFUL_RUN_ERRORS.cancelled") params.push({ value: cancelled });
      else throw new Error(`the scheduled task cleanup binds ${name}`);
      return "?";
    });
    return { sql, params };
  });
  if (start === -1 || found.length !== 3 || cancelled === undefined)
    throw new Error("the scheduled task cleanup changed");
  return found;
}

/** The names one attachment's extracted text can have, by the file's extension. */
function textSuffixes(source, storagePaths) {
  const extensions = [...source.matchAll(/^ {2}\["(\.\w+)", \d+\],$/gm)].map(([, name]) => name);
  if (extensions.length === 0) throw new Error("the extracted text versions moved");
  return Object.fromEntries(
    extensions.map((extension) => [
      extension,
      storagePaths(`a${extension}`)
        .slice(1)
        .map((name) => name.slice(1 + extension.length)),
    ]),
  );
}

async function statements({ effect, load, sqlLayerOver }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const Maintenance = await load("apps/server/src/orchestration-v2/ProjectionMaintenance.ts");
  const Outbox = await load("apps/server/src/orchestration-v2/EffectOutbox.ts");
  const names = new Map([
    ["$deleted", "threadId"],
    ["$thread", "threadId"],
    ["expired-output:$thread", "outputMark"],
    ["$effect", "effectId"],
    ["$worker", "worker"],
    ["$error", "error"],
  ]);
  const notes = [];
  const bind = (param) => {
    if (names.has(param)) return { bind: names.get(param) };
    if (typeof param === "string" && /^\d{4}-\d\d-\d\dT/.test(param)) return { bind: "now" };
    return { value: param };
  };
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({ sql, params: params.map(bind) });
      return /^\s*WITH RECURSIVE shown/.test(sql) ? [{ thread_id: "$thread" }] : [];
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
        Layer.mergeAll(Maintenance.layer, Outbox.layer).pipe(
          Layer.provideMerge(await sqlLayerOver(connection)),
        ),
      ),
    ),
  );
  const record = async (call) => {
    notes.length = 0;
    await Effect.runPromise(call);
    return notes.slice();
  };
  const taken = (found, pattern) => {
    const fitting = found.filter(({ sql }) => pattern.test(sql));
    if (fitting.length !== 1) throw new Error(`${fitting.length} statements fit ${pattern}`);
    return fitting[0];
  };
  const maintenance = Context.get(context, Maintenance.ProjectionMaintenanceV2);
  const outbox = Context.get(context, Outbox.EffectOutboxV2);
  const [ofThread, ...steps] = await record(maintenance.purgeDeletedThread("$deleted"));
  const lease = { effectId: "$effect", workerId: "$worker" };
  const [claim] = await record(outbox.claimNext({ workerId: "$worker", lane: "housekeeping" }));
  const [next] = await record(outbox.nextClaimableAt({ lane: "housekeeping" }));
  // Work this server cannot do stays queued. The original would claim it, so only the list of
  // types differs from the original's statement.
  const ported = ({ sql, params }) => {
    const others = /candidate\.effect_type NOT IN \((\?(?:, ?\?)*)\)/g;
    const lists = [...sql.matchAll(others)];
    if (lists.length === 0) throw new Error("the housekeeping lane moved");
    let rest = params;
    let text = "";
    let from = 0;
    const kept = [];
    for (const list of lists) {
      const before = sql.slice(from, list.index);
      const bound = before.split("?").length - 1;
      kept.push(...rest.slice(0, bound), ...PORTED_EFFECTS.map((value) => ({ value })));
      rest = rest.slice(bound + list[1].split("?").length - 1);
      text += `${before}(candidate.effect_type IN (${PORTED_EFFECTS.map(() => "?").join(", ")})
          AND json_extract(candidate.payload_json, '$.skipReferenced') IS NULL)`;
      from = list.index + list[0].length;
    }
    return { sql: text + sql.slice(from), params: [...kept, ...rest] };
  };
  const requeue = taken(await record(outbox.reconcileAfterProcessLoss), /'Requeued after/);
  const types = requeue.sql.replace(
    /effect_type IN \([^)]*\)/,
    `effect_type IN (${PORTED_EFFECTS.map(() => "?").join(", ")})`,
  );
  const settle = (call) => record(call).then((found) => taken(found, /^\s*UPDATE/));
  const retry = await settle(outbox.retry({ ...lease, error: "$error", delayMs: 0 }));
  return {
    purge: {
      ofThread,
      leftOver: taken(await record(maintenance.pruneEventStore()), /^\s*WITH RECURSIVE shown/),
      // A step that answers what it removed is run until it removes less than a batch.
      steps: steps.map((step) => ({ ...step, drains: /RETURNING 1 AS purged/.test(step.sql) })),
      batch: steps.flatMap(({ sql, params }) =>
        /LIMIT \?/.test(sql) ? params.filter(({ value }) => typeof value === "number") : [],
      )[0].value,
      title: Maintenance.DELETED_THREAD_TITLE,
    },
    outbox: {
      claim: ported(claim),
      next: ported(next),
      requeue: {
        sql: types,
        params: [
          ...requeue.params.filter((param) => param.bind === "now"),
          ...PORTED_EFFECTS.map((value) => ({ value })),
        ],
      },
      succeed: await settle(outbox.succeed(lease)),
      fail: await settle(outbox.fail({ ...lease, error: "$error" })),
      // The first time it binds is when the work may be tried again.
      retry: { ...retry, params: [{ bind: "availableAt" }, ...retry.params.slice(1)] },
    },
  };
}

export async function exportCleanup({ effect, load, sourceOf, sqlLayerOver, write }) {
  const paths = await load("apps/server/src/attachmentPaths.ts");
  const mime = await load("apps/server/src/imageMime.ts");
  const recorded = await statements({ effect, load, sqlLayerOver });
  const pattern = (name) =>
    new RegExp(`const ATTACHMENT_ID_${name}_PATTERN = "([^"]+)"`).exec(
      sourceOf("apps/server/src/attachmentStore.ts"),
    )[1];
  const tasks = taskStatements(sourceOf(TASKS));
  write("cleanup.json", {
    ...recorded,
    scheduledTasks: tasks,
    attachments: {
      idPattern: `^(?i:(${pattern("THREAD_SEGMENT")})-(${pattern("UUID")})(?:-(${pattern("FILE_EXTENSION")}))?)$`,
      extensions: [...mime.SAFE_IMAGE_FILE_EXTENSIONS, ".bin"],
      textSuffixes: textSuffixes(
        sourceOf("apps/server/src/attachmentPaths.ts"),
        paths.attachmentStoragePaths,
      ),
    },
  });
  return Object.fromEntries(
    [
      recorded.purge.ofThread,
      recorded.purge.leftOver,
      ...recorded.purge.steps,
      ...Object.values(recorded.outbox),
      ...tasks,
    ].map((statement, at) => [`cleanup${at}`, statement]),
  );
}
