// Questions about opening a thread with the original's own answers, for tests
// of the port: how stored records read, how items shorten, and what folds.

import { makeRandom, recordMaker } from "./random-records.mjs";

const TEXTS = [
  "plain text that goes on for a while",
  "e\u0301e\u0301e\u0301 combining",
  "👩‍👩‍👧‍👦👍🏽🇮🇩🇫🇷x",
  "한국어 각\u1100\u1161\u11a8",
  "a\r\nb\u200dc\u0600d",
  "नमस्ते क्षत्रिय",
  "ক্ষ ক্\u200dষ ക്ഷ",
  "",
];

const SCHEMAS = {
  thread: "OrchestrationV2AppThreadJson",
  runs: "OrchestrationV2RunJson",
  attempts: "OrchestrationV2RunAttemptJson",
  nodes: "OrchestrationV2ExecutionNodeJson",
  subagents: "OrchestrationV2SubagentJson",
  providerSessions: "OrchestrationV2ProviderSessionJson",
  providerThreads: "OrchestrationV2ProviderThreadJson",
  providerTurns: "OrchestrationV2ProviderTurnJson",
  runtimeRequests: "OrchestrationV2RuntimeRequestJson",
  messages: "OrchestrationV2ConversationMessageJson",
  plans: "OrchestrationV2PlanArtifact",
  turnItems: "OrchestrationV2TurnItemJson",
  checkpointScopes: "OrchestrationV2CheckpointScopeJson",
  checkpoints: "OrchestrationV2CheckpointJson",
  contextHandoffs: "OrchestrationV2ContextHandoffJson",
  contextTransfers: "OrchestrationV2ContextTransferJson",
};

const REPLIES = [
  "Done.",
  "Now I will look at the tests.",
  "Let me check that next",
  `Here is the answer. ${"It has several parts. ".repeat(30)}`,
  "# Result\n\n- first\n- second\n- third",
  "",
];

/** A stretch of history in the shape the paging rules read. */
function randomHistory({ chance, pick, whole }) {
  const rows = [];
  const runs = whole(1, 4);
  for (let run = 0; run < runs; run += 1) {
    const runStatus = pick(["completed", "completed", "completed", "running", "failed"]);
    const attempts = chance(0.2) ? ["superseded", "completed"] : [null];
    for (const attemptStatus of attempts) {
      for (let count = whole(0, 14); count > 0; count -= 1) {
        const type = pick([
          ..."command_execution command_execution dynamic_tool file_change reasoning".split(" "),
          ..."assistant_message assistant_message user_message subagent checkpoint".split(" "),
          ..."user_input_request approval_request run_interrupt_request error web_search".split(
            " ",
          ),
        ]);
        if (["run_interrupt_request", "error"].includes(type) && chance(0.7)) continue;
        const id = `i${rows.length}`;
        const item = {
          id,
          type,
          runId: chance(0.05) ? null : `r${run}`,
          status: pick(["completed", "completed", "completed", "completed", "failed", "running"]),
          parentItemId: chance(0.1) ? "p" : null,
          ordinal: rows.length * 2,
          runStatus,
          attemptId: attemptStatus === null ? null : `a${run}${attemptStatus}`,
          attemptStatus,
          persistentOutput: chance(0.05),
        };
        if (type === "assistant_message") {
          Object.assign(item, {
            messageId: `m${id}`,
            text: pick(REPLIES),
            streaming: chance(0.02),
          });
          if (chance(0.3)) item.phase = pick(["commentary", "partial_answer", "final_answer"]);
          if (chance(0.1)) item.delivery = "async";
        } else if (type === "user_message") {
          item.inputIntent = pick([
            "turn_start",
            "steer",
            "queued_turn",
            "promoted_queued_to_steer",
          ]);
          Object.assign(item, {
            messageId: `m${id}`,
            createdBy: pick(["user", "agent"]),
            text: "x",
          });
        } else if (type === "dynamic_tool") {
          item.toolName = pick([
            "TodoWrite",
            "AskUserQuestion",
            "mcp__t3__preview",
            "Read",
            "update_plan",
          ]);
        } else if (type === "subagent") {
          item.isWorkflowSubagent = chance(0.1);
        }
        rows.push({
          position: rows.length,
          visibility: "local",
          sourceThreadId: "t",
          sourceItemId: id,
          item,
        });
      }
    }
  }
  return rows;
}

export async function threadCases({ effect, load, codecs }) {
  const Schema = await effect("Schema");
  const contracts = await load("packages/contracts/src/orchestrationV2.ts");
  const wire = await load("apps/server/src/orchestration-v2/WireProjection.ts");
  const paging = await load("apps/server/src/orchestration-v2/threadHistoryPaging.ts");
  const { graphemePrefix } = await load("packages/shared/src/graphemes.ts");
  const random = makeRandom(20);
  const make = recordMaker(codecs, random);
  const codec = Object.fromEntries(
    Object.entries(SCHEMAS).map(([root, name]) => {
      const schema = Schema.toCodecJson(contracts[name]);
      return [root, { read: Schema.decodeUnknownSync(schema), write: Schema.encodeSync(schema) }];
    }),
  );
  const plain = (value) => JSON.parse(JSON.stringify(value));
  const read = (root, stored) => {
    try {
      return plain(codec[root].write(codec[root].read(stored)));
    } catch {
      return null;
    }
  };
  const small = (build) => {
    for (;;) {
      const built = build();
      if (JSON.stringify(built).length < 3000) return built;
    }
  };
  const broken = (stored) => {
    const key = random.pick(Object.keys(stored));
    const { [key]: value, ...rest } = stored;
    return random.chance(0.5) ? rest : { ...rest, [key]: typeof value === "string" ? 7 : "?" };
  };

  const codecCases = Object.keys(SCHEMAS).flatMap((root) =>
    Array.from({ length: root === "turnItems" ? 30 : 4 }, (_, index) => {
      const made = small(() => make(root));
      const stored = index % 3 === 2 ? broken(made) : made;
      return { root, stored, read: read(root, stored) };
    }),
  );
  const cap = 50 * 1024 * 1024;
  for (const sizes of [[cap], [cap + 1], [cap, cap + 1], [cap, 3], [3, cap], [cap + 1, 3]]) {
    const [sizeBytes, ...full] = sizes;
    const file = { type: "file", id: "file-1", name: "a.zip", mimeType: "application/zip" };
    const fullSizeBytes = full.length === 0 ? {} : { fullSizeBytes: full[0] };
    let stored = make("messages");
    while (read("messages", stored) === null) stored = make("messages");
    stored = { ...stored, attachments: [{ ...file, sizeBytes, ...fullSizeBytes }] };
    codecCases.push({ root: "messages", stored, read: read("messages", stored) });
  }
  const items = make.types.flatMap((type) => {
    const many = ["command_execution", "dynamic_tool", "subagent", "file_change", "notification"];
    return Array.from({ length: many.includes(type) ? 6 : 2 }, () => {
      const stored = small(() => {
        const made = make.variant("turnItems", type);
        return read("turnItems", made) === null ? "x".repeat(3000) : made;
      });
      if (type === "reasoning") {
        Object.assign(stored, { status: "completed", streaming: false });
        stored.text = `# Plan\n\n${"Think about the next step. ".repeat(random.whole(1, 40))}`;
      }
      if (type === "subagent" && random.chance(0.7)) {
        stored.status = random.pick(["completed", "failed"]);
        stored.result = `See [the file](a.ts). ${"Then do it. ".repeat(random.whole(1, 60))}`;
      }
      const item = codec.turnItems.read(stored);
      const sent = (projected) => plain(codec.turnItems.write(projected));
      return {
        item: sent(item),
        projected: sent(wire.projectTurnItemForWire(item)),
        compacted: sent(wire.projectTurnItemForWire(item, { compactItemBodies: true })),
        detail: wire.isToolOutputExpired(item) ? null : sent(wire.projectTurnItemForDetail(item)),
      };
    });
  });
  const folds = Array.from({ length: 40 }, (_, index) => {
    const rows = randomHistory(random);
    const mode = index % 4 === 0 ? "work" : "turn";
    const inlineLimit = random.whole(0, 4);
    const groups = paging.planDeferredWorkGroups(rows, {
      mode,
      inlineLimit,
      latestStartedRunId: "r1",
    });
    const cursor = random.pick(rows)?.sourceItemId;
    return {
      mode,
      inlineLimit,
      rows,
      groups: groups.map((group) => ({
        rows: group.rows.map((row) => rows.indexOf(row)),
        deferredTurn: group.deferredTurn,
        deferredSubagents: group.deferredSubagents,
      })),
      page: cursor === undefined ? null : pageBefore(paging, rows, cursor),
    };
  });
  return {
    codecs: codecCases,
    letters: TEXTS.flatMap((text) =>
      Array.from({ length: 16 }, (_, limit) => [text, limit, graphemePrefix(text, limit)]),
    ),
    items,
    folds,
  };
}

/** The page a small policy takes before one row. */
function pageBefore(paging, items, sourceItemId) {
  const row = items.find((candidate) => candidate.sourceItemId === sourceItemId);
  const cursor = paging.encodeThreadHistoryCursor({
    snapshotSequence: 3,
    sourceThreadId: row.sourceThreadId,
    sourceItemId,
    position: row.position,
    ordinal: row.item.ordinal,
  });
  const policy = {
    maxUserTurns: 2,
    maxItems: 4,
    maxTurnItems: 9,
    maxRawTurns: 3,
    maxEncodedBytes: 40,
    trimUnmatchedTurn: true,
  };
  const page = paging.selectHistoryPageFromCursor({
    items,
    cursor,
    policy,
    snapshotSequence: 7,
    rowEncodedBytes: ({ position }) => (position % 5) + 1,
  });
  return {
    cursor,
    policy,
    ids: page.items.map((item) => item.sourceItemId),
    next: page.nextCursor,
    earlier: page.hasEarlierUserMessage === true,
  };
}
