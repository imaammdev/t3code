// Records how a running server opens and pages every thread it lists. The state
// must hold still, so point each server at its own copy (see thread-fixtures.mjs).
//   REFERENCE_TOKEN=<token> THREADS=<statev2.sqlite> node record-threads.mjs <base-url> <out.json>

import * as NodeSqlite from "node:sqlite";

import { PROTOCOL_HEADER, http, narrow, push, save, stream, token, unary } from "./probe.mjs";

const db = new NodeSqlite.DatabaseSync(process.env.THREADS, { readOnly: true });
const threads = db
  .prepare("SELECT thread_id AS id FROM orchestration_v2_projection_threads ORDER BY thread_id")
  .all()
  .map(({ id }) => id);
const itemsOf = db.prepare(
  `SELECT turn_item_id AS id, message_id AS message FROM (
     SELECT turn_item_id, json_extract(payload_json, '$.messageId') AS message_id, type,
       row_number() OVER (PARTITION BY type ORDER BY ordinal) AS place
     FROM orchestration_v2_projection_turn_items WHERE thread_id = ?
   ) WHERE place <= 2`,
);

const FLAGS = {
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
const OPEN = "orchestration.subscribeThread";
const WEB = { requestCompletionMarker: true, ...FLAGS };
const synchronized = (frames) =>
  frames.flat().some((frame) => frame.values?.some((item) => item.kind === "synchronized"));
const open = async (name, payload) => {
  const probe = await stream(`open: ${name}`, OPEN, payload, token, synchronized);
  push(probe);
  return probe;
};
const get = async (name, path, options = {}) => {
  const probe = await http(name, "GET", `/api/orchestration/threads/${path}`, {
    auth: true,
    headers: PROTOCOL_HEADER,
    ...options,
  });
  push(probe);
  return probe;
};
const SHORT = "dedupeBodies=1&compactIds=1&compactItemBodies=1&deferWork=1&deferTurns=1";
const query = (values) => new URLSearchParams(values).toString();

for (const [index, threadId] of threads.entries()) {
  const at = encodeURIComponent(threadId);
  const page = (name, values, short = SHORT) =>
    get(`history ${name}: ${threadId}`, `${at}/history?${query(values)}&${short}`);
  const opened = await open(`as the web client asks: ${threadId}`, { threadId, ...WEB });
  const first = opened.items[0];
  const rows = first?.projection?.visibleTurnItems ?? first?.snapshot?.projection?.visibleTurnItems;
  const folds = (list) =>
    (list ?? []).map((row) => row.item?.deferredWork).filter((work) => work !== undefined);
  let cursor = first?.historyCursor ?? first?.nextCursor ?? first?.olderHistoryCursor;
  const works = folds(rows).slice(-3);
  for (let turn = 1; turn <= 5 && typeof cursor === "string"; turn += 1) {
    const older = await page(`page ${turn}`, { cursor });
    works.push(...folds(older.body.items).slice(0, 2));
    if (turn === 1) {
      await page("page without folds", { cursor }, "");
      await page("page folding work", { cursor }, "deferWork=1");
      await page("conversation", { cursor, view: "conversation" });
      await page("from the start", { cursor, throughStart: "1" });
      await page("conversation from the start", {
        cursor,
        throughStart: "1",
        view: "conversation",
      });
    }
    cursor = older.body.nextCursor;
  }
  for (const [place, work] of works.entries()) {
    await page(`fold ${place}`, { cursor: work.cursor, view: "work" });
  }
  for (const [place, entry] of itemsOf.all(threadId).entries()) {
    push(
      await unary(`item ${place}: ${threadId}`, "orchestration.getTurnItem", {
        threadId,
        itemId: entry.id,
      }),
    );
    if (typeof first?.historyCursor === "string" && place % 5 === 0) {
      const throughEntryId = entry.message ?? entry.id;
      await page(`through ${place}`, { cursor: first.historyCursor, throughEntryId });
      await page(`jump ${place}`, { cursor: first.historyCursor, throughEntryId, detach: "1" });
    }
  }
  await get(
    `bounded: ${threadId}`,
    `${at}/bounded?${SHORT}&compactTurnItems=1&pruneOffWindowMessages=1&historyGap=1`,
  );
  if (index % 3 !== 0) continue;
  for (const flag of Object.keys(FLAGS)) {
    const { [flag]: _off, ...rest } = WEB;
    await open(`without ${flag}: ${threadId}`, { threadId, ...rest });
  }
  await open(`with no flags: ${threadId}`, { threadId, requestCompletionMarker: true });
  await get(`bounded plain: ${threadId}`, `${at}/bounded`);
  await get(`whole: ${threadId}`, at);
  const read = async (name, payload) =>
    push(
      await unary(`projection ${name}: ${threadId}`, "orchestration.getThreadProjection", {
        threadId,
        ...payload,
      }),
    );
  await read("plain", {});
  await read("without files", { omitCheckpointFiles: true });
  await read("runs", { fields: ["runs", "messages"] });
  await read("records", {
    fields: ["runs", "subagents", "checkpoints"],
    omitCheckpointFiles: true,
  });
  push(await unary(`family: ${threadId}`, "orchestration.getThreadFamily", { threadId }));
  push(
    await stream(
      `suggestion: ${threadId}`,
      "orchestration.subscribePromptSuggestion",
      { threadId },
      token,
      (frames) => frames.length > 0,
    ),
  );
}

const threadId = threads.findLast((id) => !id.startsWith("fixture-"));
const opened = await open("at the head", { threadId, ...WEB });
const { eventLogId } = opened.items.at(-1);
const latest = opened.items[0].snapshotSequence;
for (const [name, more] of [
  ["resumed at the head", { afterSequence: latest }],
  ["resumed at the head of its log", { afterSequence: latest, eventLogId }],
  ["resumed past the head", { afterSequence: latest + 5, eventLogId }],
  ["resumed from before the head", { afterSequence: latest - 1, eventLogId }],
  ["resumed from the start", { afterSequence: 0, eventLogId }],
  ["resumed from an unknown log", { afterSequence: latest, eventLogId: "0000000000000000" }],
  ["without a marker", { requestCompletionMarker: false }],
])
  await open(name, { threadId, ...WEB, ...more });
const missing = "thread:missing";
await open("missing", { threadId: missing, ...WEB });
await get("whole: missing", missing);
await get("bounded: missing", `${missing}/bounded`);
await get("history: missing", `${missing}/history?cursor=abc`);
await get("history: bad cursor", `${encodeURIComponent(threadId)}/history?cursor=abc`);
await get("history: no cursor", `${encodeURIComponent(threadId)}/history`);
for (const query of ["cursor=%20", "cursor=abc&view=all", "cursor=abc&throughStart=2"])
  await get(`history: ${query}`, `${encodeURIComponent(threadId)}/history?${query}`);
const SHELL = { compactShell: true, compactIds: true };
const settled = db
  .prepare(
    `SELECT thread_id AS id, project_id AS project, json_extract(payload_json, '$.settledAt') AS at
     FROM orchestration_v2_projection_threads
     WHERE json_extract(payload_json, '$.settledOverride') = 'settled'
     AND deleted_at IS NULL ORDER BY at DESC, id LIMIT 1`,
  )
  .get();
const projectId = settled.project;
const settledFirst = { before: { settledAt: "2099-01-01T00:00:00.000Z" } };
const ids = { threadIds: [...threads.slice(0, 5), missing] };
const calls = [
  ["orchestration.getTurnItem", { threadId, itemId: "none" }],
  ["orchestration.getThreadProjection", { threadId: missing }],
  ["orchestration.getThreadFamily", { threadId: missing }],
  ["orchestration.getThreadTitles", ids],
  ["orchestration.getThreadTitles", { threadIds: [] }],
  ["orchestration.getThreadLinkMetadata", ids],
  ["orchestration.getThreadLinkMetadata", { threadIds: [] }],
  ["orchestration.getArchivedShellSnapshot", {}],
  ["orchestration.getArchivedShellSnapshot", SHELL],
  ["orchestration.getThreadFamily", { threadId, ...SHELL }],
  ["orchestration.getThreadFamily", { threadId: missing, ...SHELL }],
  ...[{}, { projectIds: [projectId] }, { projectIds: [projectId, "none"] }].flatMap((scope) =>
    [settledFirst.before, { settledAt: settled.at, threadId: settled.id }].flatMap((before) =>
      [0, 1, 50].map((limit) => [
        "orchestration.getOlderSettledThreads",
        { ...scope, before, limit },
      ]),
    ),
  ),
  ["orchestration.getOlderSettledThreads", { ...settledFirst, limit: 50, ...SHELL }],
  [
    "orchestration.getOlderSettledThreads",
    { before: { settledAt: "2000-01-01T00:00:00.000Z" }, limit: 0, ...SHELL },
  ],
];
for (const [place, [tag, payload]] of calls.entries()) {
  push(await unary(`call ${place}: ${tag}`, tag, payload));
  if (narrow) push(await unary(`denied ${place}: ${tag}`, tag, payload, narrow));
}
if (narrow) {
  push(await stream("denied: open", OPEN, { threadId, ...WEB }, narrow));
  await get("denied: whole", encodeURIComponent(threadId), { bearer: narrow });
}
save(0);
