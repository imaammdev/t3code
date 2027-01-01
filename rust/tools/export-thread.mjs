// What opening a thread needs from the TypeScript source: how each stored
// record decodes, the SQL the projection store reads a thread with, the paging
// limits, and inputs with the original's own answers.

import * as NodeModule from "node:module";

import { PORTED_COMMANDS } from "./export-commands.mjs";
import { threadCases } from "./export-thread-cases.mjs";
import { historyStatements } from "./export-thread-history.mjs";

/** Each stored record's codec, flattened to numbered nodes the Rust side walks. */
export async function recordCodecs({ effect, load }) {
  const Effect = await effect("Effect");
  const Option = await effect("Option");
  const contracts = await load("packages/contracts/src/orchestrationV2.ts");
  const { ModelSelection } = await load("packages/contracts/src/modelSelection.ts");
  const { ProviderOptionSelections } = await load("packages/contracts/src/model.ts");
  const { ChatFileAttachment, PROVIDER_SEND_TURN_MAX_FILE_BYTES } = await load(
    "packages/contracts/src/chatAttachment.ts",
  );
  const { StoredThreadTags } = await load("packages/contracts/src/threadTags.ts");
  const nodes = [];
  const known = new Map();
  const add = (node) => nodes.push(node) - 1;
  // Decoded shapes the original writes back in an older form; `to` is the form it writes.
  const picks = new Map();
  const source = contracts.OrchestrationV2NotificationSource.members;
  picks.set(source[1].ast, { encoded: true });
  picks.set(source[3].ast, {
    keep: ["childThreadId"],
    set: { kind: "background_task", work: "subagent" },
    to: source[1].ast,
  });
  picks.set(source[4].ast, {
    keep: ["commandCount"],
    set: { kind: "background_command" },
    to: source[2].ast,
  });
  picks.set(source.at(-1).ast, {
    keep: [],
    set: { kind: "background_task" },
    to: source[6].ast,
    known: "delegated_task background_task background_command subagent command monitor system",
  });
  const tasks = contracts.OrchestrationV2PendingBackgroundTask.members;
  picks.set(tasks.at(-1).ast, {
    keep: ["taskId", "runId", "description", "parentTaskId"],
    set: { kind: "background_task" },
    to: tasks[3].ast,
    known: "subagent command monitor background_task",
  });
  /** What a codec's decoding step makes of `value`, or of a missing key when it is undefined. */
  const decoded = (getter, value) => {
    const settle = (effect) => Effect.runSync(effect);
    const option = value === undefined ? Option.none() : Option.some(value);
    switch (getter._tag) {
      case "Passthrough":
        return value;
      case "Transform":
        return value === undefined ? undefined : getter.transform(value, {});
      case "TransformEffect":
        return value === undefined ? undefined : settle(getter.transform(value, {}));
      case "TransformOptional":
        return Option.getOrUndefined(getter.transform(option, {}));
      case "TransformOptionalEffect":
        return Option.getOrUndefined(settle(getter.transform(option, {})));
      default:
        throw new Error(`no rule for a ${getter._tag} step`);
    }
  };

  const checksOf = (ast) => {
    const checks = {};
    for (const check of ast.checks ?? []) {
      const { expected, representation } = check.annotations ?? {};
      const payload = representation?.payload ?? {};
      switch (representation?.id?.replace("effect/schema/", "")) {
        case "isMaxLength":
          checks.maxLength = Math.min(checks.maxLength ?? Infinity, payload.maxLength);
          break;
        case "isMinLength":
          checks.minLength = payload.minLength;
          break;
        case "isInt":
          checks.int = true;
          break;
        case "isFinite":
          break;
        case "isGreaterThanOrEqualTo":
          checks.min = Math.max(checks.min ?? -Infinity, payload.minimum);
          break;
        case "isLessThanOrEqualTo":
          checks.max = Math.min(checks.max ?? Infinity, payload.maximum);
          break;
        case "isPattern": {
          const not = /^\^\(\?!\(\?:([^()]*)\)\$\)$/.exec(payload.source);
          if (not !== null) checks.not = not[1].split("|");
          else (checks.patterns ??= []).push([payload.source, payload.flags]);
          break;
        }
        default:
          if (expected === "a non-blank string") checks.nonBlank = true;
      }
    }
    return checks;
  };

  const walk = (ast) => {
    const seen = known.get(ast);
    if (seen !== undefined) return seen;
    const at = add(null);
    known.set(ast, at);
    nodes[at] = describe(ast);
    return at;
  };
  // Leaves out the last encoding link, for a codec whose meaning is spelled out here.
  const typeSide = (ast) => {
    const plain = Object.create(Object.getPrototypeOf(ast), Object.getOwnPropertyDescriptors(ast));
    Object.defineProperty(plain, "encoding", { value: undefined });
    return plain;
  };
  const describe = (ast) => {
    const pick = picks.get(ast);
    if (pick?.encoded === true) return describe(ast.encoding[0].to);
    if (pick !== undefined) {
      const from = ast.encoding?.[0].to ?? ast;
      const { keep, set } = pick;
      return {
        pick: add(shape(from)),
        ...(pick.known === undefined ? {} : { unlessKind: pick.known.split(" ") }),
        keep,
        set,
        to: walk(pick.to),
      };
    }
    // Rust already reads the older shapes of a model selection, options held in an object included.
    if (ast === ModelSelection.ast) return { model: walk(typeSide(ast)) };
    if (ast === ProviderOptionSelections.ast.types[1]) return { t: "never" };
    if (ast === ChatFileAttachment.ast) {
      return { file: walk(ast.encoding[0].to), cap: PROVIDER_SEND_TURN_MAX_FILE_BYTES };
    }
    if (ast === StoredThreadTags.ast) return { orElse: walk(typeSide(ast)), value: [] };
    if (ast.encoding === undefined) return shape(ast);
    const [link] = ast.encoding;
    if (link.transformation._tag === "Middleware") {
      return { orElse: walk(typeSide(ast)), value: null };
    }
    const { decode } = link.transformation;
    if (ast._tag === "Declaration" && link.to._tag === "String") return { t: "date" };
    if (ast._tag === "Literal") return shape(link.to);
    if (ast._tag === "String") {
      const trimmed = decoded(decode, "\u00a0 x\u00a0 ");
      const inner = { x: "js", "\u00a0 x\u00a0": "ascii", "\u00a0 x\u00a0 ": undefined };
      if (!(trimmed in inner)) throw new Error(`a string codec does more than trim: ${trimmed}`);
      const trim = inner[trimmed];
      return { ...shape(ast), ...(trim === undefined ? {} : { trim }) };
    }
    const fallback = decoded(decode, undefined);
    if (fallback !== undefined) return { ...shape(typeSide(ast)), default: fallback };
    if (ast._tag === "Arrays") {
      // Records a newer version wrote are dropped, then each id must be used once.
      const sides = ast.encoding.map(({ to }) => to);
      const union = sides.map(({ rest }) => rest?.[0]).find((type) => type?._tag === "Union");
      const checks = Object.assign({}, ...sides.map(checksOf));
      return { records: walk(union.types[0]), distinct: "contextId", ...checks };
    }
    throw new Error(`no rule for a ${ast._tag} codec`);
  };
  const shape = (ast) => {
    const checks = checksOf(ast);
    switch (ast._tag) {
      case "Objects": {
        const node = {
          fields: ast.propertySignatures.map((property) => {
            const wire = property.type.encoding?.at(-1)?.to ?? property.type;
            const type = walk(property.type);
            return [
              property.name,
              type,
              wire.context?.isOptional === true || property.type.context?.isOptional === true
                ? 1
                : 0,
            ];
          }),
        };
        if (ast.indexSignatures.length > 0) node.values = walk(ast.indexSignatures[0].type);
        return node;
      }
      case "Arrays":
        if (ast.elements.length > 0 || ast.rest.length !== 1) throw new Error("a tuple");
        return { items: walk(ast.rest[0]), ...checks };
      case "Union":
        return { any: ast.types.filter((type) => type._tag !== "Undefined").map(walk) };
      case "Literal":
        return { is: ast.literal };
      case "String":
        return { t: "string", ...checks };
      case "Number":
        return { t: "number", ...checks };
      case "Boolean":
        return { t: "boolean" };
      case "Null":
        return { is: null };
      case "Unknown":
      case "Declaration":
        return { t: "any" };
      case "Suspend":
        return { any: [walk(ast.thunk())] };
      default:
        throw new Error(`no rule for ${ast._tag}`);
    }
  };
  const roots = Object.fromEntries(
    Object.entries({
      thread: contracts.OrchestrationV2AppThreadJson,
      runs: contracts.OrchestrationV2RunJson,
      attempts: contracts.OrchestrationV2RunAttemptJson,
      nodes: contracts.OrchestrationV2ExecutionNodeJson,
      subagents: contracts.OrchestrationV2SubagentJson,
      providerSessions: contracts.OrchestrationV2ProviderSessionJson,
      providerThreads: contracts.OrchestrationV2ProviderThreadJson,
      providerTurns: contracts.OrchestrationV2ProviderTurnJson,
      runtimeRequests: contracts.OrchestrationV2RuntimeRequestJson,
      messages: contracts.OrchestrationV2ConversationMessageJson,
      plans: contracts.OrchestrationV2PlanArtifact,
      turnItems: contracts.OrchestrationV2TurnItemJson,
      checkpointScopes: contracts.OrchestrationV2CheckpointScopeJson,
      checkpoints: contracts.OrchestrationV2CheckpointJson,
      contextHandoffs: contracts.OrchestrationV2ContextHandoffJson,
      contextTransfers: contracts.OrchestrationV2ContextTransferJson,
    }).map(([name, schema]) => [name, walk(schema.ast)]),
  );
  // What each event carries: one of the records above, or a shape of its own.
  const [first, ...others] = contracts.OrchestrationV2DomainEventJson.members;
  const events = {};
  for (const { fields } of [first, ...others]) {
    const at = walk(fields.payload.ast);
    const literals = fields.type.literals ?? [fields.type.literal];
    const name = Object.keys(roots).find((root) => roots[root] === at) ?? literals[0];
    roots[name] = at;
    for (const type of literals) events[type] = name;
  }
  // What a client asks for, so that its text is trimmed and its times read as the original does.
  const { ProjectMutation } = await load("packages/contracts/src/project.ts");
  for (const { ast, fields } of [
    ...contracts.OrchestrationV2Command.members,
    ...ProjectMutation.members,
  ]) {
    const type = fields.type.literal;
    if (PORTED_COMMANDS.includes(type)) roots[`command:${type}`] = walk(ast);
  }
  roots["command:orchestration.launchThread"] = walk(
    contracts.OrchestrationV2ThreadLaunchInput.ast,
  );
  const eventFields = Object.keys(first.fields).filter((name) => name !== "payload");
  return { roots, nodes, events, eventFields };
}

const TIME = "2020-01-01T00:00:00.000Z";
// Stand-ins the stores bind, and the name each goes by.
const STAND_INS = [
  ["$thread", "threadId"],
  ["$source", "threadId"],
  ["$run", "requiredRunId"],
  ["$anchor", "anchorItemId"],
  ['["$sourceRun"]', "forkRunIds"],
  [1301, "rowLimit"],
  [1300, "lastTailRow"],
  [401, "userTurnLimit"],
  [403, "userTurnLimitAndSpare"],
  [900_001, "boundaryOrdinal"],
  [900_002, "latestTurnOrdinal"],
  [900_003, "workStart"],
  ['["$completed"]', "completedRunIds"],
  ['["$itemRun"]', "runIds"],
  ['["$itemNode"]', "itemNodeIds"],
  ['["$node"]', "nodeIds"],
  ['["$itemProviderThread"]', "providerThreadIds"],
  ['["$itemProviderTurn"]', "providerTurnIds"],
  ['["$itemMessage"]', "messageIds"],
  ['["$itemPlan"]', "planIds"],
  ['["$itemCheckpoint"]', "checkpointIds"],
  ['["$itemHandoff"]', "handoffIds"],
  ["$todoPlan", "todoPlanId"],
  ["$todoLast", "todoLastPlanId"],
  ["$todoRun", "todoRunId"],
  ["$todoProviderThread", "todoProviderThreadId"],
  ['["$subagent"]', "subagentIds"],
  ["$turnItem", "itemId"],
  ["$prefix", "commandPrefix"],
  [900_013, "itemOrdinal"],
  ["$itemRun", "runId"],
  ["$itemProviderThread", "providerThreadId"],
  [900_009, "firstOrdinal"],
  ['["$itemMessage","$m"]', "wantedMessageIds"],
  ['["$elsewhere"]', "otherRunIds"],
  ['["$queued"]', "openRunIds"],
  ['["$queued","$elsewhere"]', "answeredRunIds"],
];
// Flags and lists whose value says nothing about what they are, told by the SQL around them.
const PLACES = [
  [/visible_tail AS[^]*WHEN long_turn THEN $/, /^/, "rowLimit"],
  [/visible_tail AS[^]*(?:LIMIT|ELSE) $/, /^\s*(?:\)|END, 1)/, "tailRows"],
  [/ON $/, /^ = 1 AND node\.node_id/, "defersWork"],
  [/ON $/, /^ = 1 AND attempt\.attempt_id/, "defersWork"],
  [
    /WHERE thread_id = \? AND EXISTS \(SELECT 1 FROM user_anchors\)\s+LIMIT $/,
    /^/,
    "runSizesLimit",
  ],
  [/THEN 0 ELSE $/, /^ END\s+OFFSET/, "seeksNonfolding"],
  [/WHEN $/, /^ = 1 THEN \?/, "longTurn"],
  [/turn_item_id NOT IN \(SELECT value FROM json_each\($/, /^/, "omittedItemIds"],
  [/FROM json_each\($/, /^\) AS wanted\s+-- By key only/, "unreadItemIds"],
  [/WHERE event\.type = $/, /^/, "eventType"],
];

const item = (fields) => ({
  threadId: "$thread",
  runId: "$itemRun",
  nodeId: "$itemNode",
  providerThreadId: "$itemProviderThread",
  providerTurnId: "$itemProviderTurn",
  nativeItemRef: null,
  parentItemId: null,
  status: "completed",
  title: null,
  startedAt: null,
  completedAt: null,
  updatedAt: TIME,
  ...fields,
});
const itemRow = (fields) => ({ payload_json: JSON.stringify(item(fields)) });
const ITEM_ROWS = [
  itemRow({
    id: "$1",
    ordinal: 900_009,
    type: "assistant_message",
    messageId: "$itemMessage",
    text: "",
    streaming: false,
  }),
  itemRow({
    id: "$2",
    ordinal: 900_010,
    type: "proposed_plan",
    planId: "$itemPlan",
    markdown: "",
    streaming: false,
  }),
  itemRow({
    id: "$3",
    ordinal: 900_011,
    type: "checkpoint",
    checkpointId: "$itemCheckpoint",
    scopeId: "$scope",
    files: [],
  }),
];
const HANDOFF_ROW = itemRow({
  id: "$4",
  ordinal: 900_012,
  type: "handoff",
  contextHandoffId: "$itemHandoff",
  fromProviderThreadIds: [],
  toProviderThreadId: "$p",
  fromProviderInstanceIds: [],
  toProviderInstanceId: "p",
  strategy: "manual_context",
});
const RUN_ROW = {
  payload_json: JSON.stringify({
    id: "$queued",
    threadId: "$thread",
    ordinal: 1,
    providerInstanceId: "p",
    modelSelection: { instanceId: "p", model: "m" },
    providerThreadId: null,
    userMessageId: "$m",
    rootNodeId: null,
    activeAttemptId: null,
    status: "queued",
    queuePosition: null,
    requestedAt: TIME,
    startedAt: null,
    completedAt: null,
    checkpointId: null,
    contextHandoffId: null,
  }),
};
const CHECKPOINT_ROW = {
  payload_json: JSON.stringify({
    id: "$c",
    threadId: "$thread",
    scopeId: "$s",
    runId: "$elsewhere",
    nodeId: "$n",
    parentCheckpointId: null,
    ordinalWithinScope: 0,
    appRunOrdinal: null,
    ref: "r",
    status: "ready",
    files: [],
    capturedAt: TIME,
  }),
};
const USER_TURN_ROWS = Array.from({ length: 401 }, (_, index) =>
  itemRow({
    id: `$turn${index}`,
    ordinal: 900_020 + index,
    type: "user_message",
    messageId: `$m${index}`,
    inputIntent: "turn_start",
    createdBy: "user",
    creationSource: "web",
    text: "",
    attachments: [],
  }),
);
const COMMAND_NOTICE = itemRow({
  id: "$turnItem",
  ordinal: 900_013,
  type: "notification",
  source: { kind: "background_command" },
  outcome: "completed",
  summary: 'Command "$prefix…" finished',
});
const threadRow = (id, forkedFrom, lineage = {}) => ({
  payload_json: JSON.stringify({
    createdBy: "user",
    creationSource: lineage.parentThreadId === undefined ? "web" : "provider",
    id,
    projectId: "$project",
    title: "t",
    providerInstanceId: "p",
    modelSelection: { instanceId: "p", model: "m" },
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    activeProviderThreadId: null,
    lineage: {
      parentThreadId: null,
      relationshipToParent: null,
      rootThreadId: id,
      ...lineage,
    },
    forkedFrom,
    createdAt: TIME,
    updatedAt: TIME,
    archivedAt: null,
    deletedAt: null,
  }),
  updated_at: TIME,
});
// A folded run whose plan reads a tool's name, then leaves most of its rows out.
const foldRows = () => {
  const row = (ordinal, type, fields = {}) => ({
    turn_item_id: `$fold${ordinal}`,
    run_id: "$completed",
    parent_item_id: null,
    type,
    status: "completed",
    ordinal,
    persistent_output: 0,
    attempt_id: null,
    attempt_status: null,
    input_intent: null,
    assistant_text: null,
    assistant_phase: null,
    assistant_delivery: null,
    assistant_streaming: null,
    assistant_has_attachments: 0,
    is_workflow_subagent: 0,
    has_question_answer: 0,
    ...fields,
  });
  const reply = (ordinal, text) =>
    row(ordinal, "assistant_message", { assistant_text: text, assistant_streaming: 0 });
  const rows = [row(1, "user_message", { input_intent: "turn_start" })];
  for (let ordinal = 2; ordinal < 200; ordinal += 1) rows.push(row(ordinal, "command_execution"));
  rows.push(reply(200, "An answer. ".repeat(40)), row(201, "dynamic_tool"), reply(202, "Done."));
  return rows;
};

/** Every statement a thread is read with, by the state that makes the original choose it. */
export async function threadStatements({ effect, load, sqlLayerOver }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const Digest = await effect("crypto/Digest");
  const ProjectionStore = await load("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const bindings = new Map(STAND_INS);
  const notes = [];
  let state = {};
  const bind = (sql, params) => {
    let from = 0;
    return params.map((param) => {
      const at = sql.indexOf("?", from);
      from = at + 1;
      const [before, after] = [sql.slice(0, at), sql.slice(from)];
      const place = PLACES.find(([left, right]) => left.test(before) && right.test(after));
      if (place !== undefined) return { bind: place[2] };
      return bindings.has(param) ? { bind: bindings.get(param) } : { value: param };
    });
  };
  const answer = (sql, params) => {
    const has = (text) => sql.includes(text);
    if (has("AS fork_source_run_id") || /SELECT payload_json, updated_at\s+FROM/.test(sql)) {
      if (params[0] === "$source") return [threadRow("$source", null)];
      if (state.native) {
        return [
          threadRow("$thread", null, { parentThreadId: "$p", relationshipToParent: "subagent" }),
        ];
      }
      const fork = { type: "run", threadId: "$source", runId: "$run" };
      return [threadRow("$thread", state.fork ? fork : null)];
    }
    if (has("AS can_fold")) {
      return [
        {
          ordinal: 900_001,
          latest: 900_002,
          run_count: state.unbounded ? 501 : 7,
          item_count: 5_000,
          can_fold: state.folds ? 1 : 0,
        },
      ];
    }
    if (has("AS long_turn FROM turn") || has("(SELECT long_turn FROM turn) AS long_turn")) {
      return [{ ordinal: 900_003, long_turn: 0 }];
    }
    if (has("AS completed\n")) {
      return [
        ...(state.plans ? [{ run_id: "$completed", completed: 1 }] : []),
        ...(state.superseded ? [{ run_id: "$superseded", completed: 0 }] : []),
      ];
    }
    if (has("AS is_workflow_subagent")) return foldRows();
    if (has("AS is_workspace_preparation")) return [];
    if (/WHERE turn_item_id = \? AND thread_id = \?/.test(sql)) return [COMMAND_NOTICE];
    if (state.turns && params.includes("$thread") && has("AS work_last_id")) return USER_TURN_ROWS;
    if (has("AS work_last_id") || (has("_projection_turn_items\n") && has("SELECT payload_json"))) {
      return state.handoff ? [...ITEM_ROWS, HANDOFF_ROW] : ITEM_ROWS;
    }
    if (has("WITH RECURSIVE retained(node_id)")) return [{ node_id: "$node" }];
    if (has("AS last_plan_id")) {
      if (!state.todo) return [];
      return [
        {
          plan_id: "$todoPlan",
          run_id: "$todoRun",
          provider_thread_id: "$todoProviderThread",
          last_plan_id: "$todoLast",
        },
      ];
    }
    if (has("AS run_ids")) return [{ run_ids: '["$sourceRun"]' }];
    if (has("WITH fork_run AS")) return [{ turn_item_id: "$anchor" }];
    if (has("AS inherited_rows")) return [{ inherited_rows: null }];
    if (has("_projection_runs") && /^\s*SELECT payload_json FROM orch\w+runs\b/.test(sql)) {
      return state.messages ? [RUN_ROW] : [];
    }
    if (has("SELECT rowid FROM orchestration_v2_projection_checkpoints") && state.messages) {
      return [CHECKPOINT_ROW];
    }
    return [];
  };
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({ sql, params: bind(sql, params), state });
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
  const found = {};
  const texts = new Map();
  const collect = async (next, read, { whole = false } = {}) => {
    state = next;
    notes.length = 0;
    const exit = await Effect.runPromiseExit(read);
    if (exit._tag === "Failure") throw new Error(`reading a stand-in failed: ${exit.cause}`);
    for (const { sql, params } of notes) {
      if (!/^\s*(--.*\s*)*(SELECT|WITH)/.test(sql)) continue;
      const name = nameOf(sql, params, whole);
      if (name === undefined) throw new Error(`no name for ${sql.slice(0, 400)}`);
      const at = `${name}\n${sql.replaceAll(/\s+/g, " ")}`;
      const named = params.filter((param) => "bind" in param).length;
      const known = texts.get(at);
      if (known !== undefined) {
        // The same text read with nothing chosen binds null where another read names a choice.
        if (named > known.named) Object.assign(known, { named }).query.params = params;
        continue;
      }
      if (found[name] !== undefined) throw new Error(`${name} has two texts`);
      found[name] = { sql, params };
      texts.set(at, { named, query: found[name] });
    }
  };
  const window = (options) =>
    store.getThreadSnapshotWindow("$thread", { rowLimit: 1301, userTurnLimit: 401, ...options });
  const nameOf = (sql, params, whole) => {
    const binds = new Set(params.map((param) => param.bind));
    const has = (text) => sql.includes(text);
    const defers = state.defer === "turn" ? "Turns" : "Work";
    const reach = state.unbounded ? "Seek" : "Probe";
    if (/SELECT payload_json, updated_at\s+FROM/.test(sql)) return "thread";
    if (has("AS can_fold")) return "anchors";
    if (has("(SELECT long_turn FROM turn) AS long_turn"))
      return `tail${defers}${state.folds ? reach : "Seek"}`;
    if (has("AS completed\n")) return `foldCandidates${reach}`;
    if (has("AS is_workflow_subagent")) return "foldRows";
    if (has("AS is_workspace_preparation")) return "workDetails";
    if (has("AS inherited_rows")) return `countInherited${windowShape(sql)}`;
    if (has("AS work_last_id")) return `window${windowShape(sql)}`;
    if (has("WITH RECURSIVE retained(node_id)")) return "windowNodeIds";
    if (has("AS last_plan_id")) return "latestTodoList";
    if (has("AS run_ids")) return "forkRunIds";
    if (has("thread_id, title, project_id")) return "linkMetadata";
    if (has("thread_id, title\n")) return "titles";
    if (has("WITH fork_run AS")) return "forkAnchor";
    if (has("AS crosses_turn")) return "detachedPrompt";
    if (has("request.status = 'pending'\n")) return "pendingCards";
    if (has("AS snapshot_sequence")) return "snapshotSequence";
    if (has(" UNION \n") && has("message_id"))
      return `messageBranches${state.native ? "Native" : ""}`;
    if (/SELECT run_id FROM orch\w+runs\s/.test(sql)) return "latestStartedRun";
    if (/SELECT ordinal FROM orch\w+turn_items/.test(sql)) return "itemOrdinal";
    if (has("SELECT DISTINCT trim(")) return "commandWithPrefix";
    if (/WHERE turn_item_id = \? AND thread_id = \?/.test(sql)) return "turnItem";
    const table = /(?:FROM|JOIN) orchestration_v2_projection_(\w+)/g;
    const tables = [...sql.matchAll(table)].map(([, name]) => name);
    const last = has("json_each") && has("AS message") ? "messages" : tables[0];
    const scope = whole ? "all" : "windowed";
    const name = `${scope}${last.replaceAll(/(?:^|_)(\w)/g, (_, letter) => letter.toUpperCase())}`;
    if (["windowedRuns", "windowedAttempts"].includes(name)) {
      const source = binds.has("requiredRunId") ? "OfSource" : "";
      return `${name}${source}${binds.has("todoRunId") ? "WithTodo" : ""}`;
    }
    if (name === "windowedContextTransfers" && state.handoff) return `${name}Shown`;
    if (name === "allSubagents" && state.subagent) return "subagentById";
    return name;
  };
  const windowShape = (sql) => {
    const keeps = sql.includes("turn_item_id NOT IN (SELECT value FROM json_each(?))");
    if (!sql.includes("blocked_runs AS")) return keeps ? "Omitting" : "";
    const planned = sql.includes("run_status IS NOT 'completed'") ? "Superseded" : "Folding";
    return `${planned}${keeps ? "Omitting" : ""}`;
  };
  for (const deferWork of [true, "turn"]) {
    const defer = deferWork;
    for (const unbounded of [false, true]) {
      for (const more of [{}, { fork: true }]) {
        const run = (next) =>
          collect(
            { defer, unbounded, ...more, ...next },
            window({ deferWork, detachPrompt: true }),
          );
        await run({});
        await run({ handoff: true, todo: true });
        await run({ folds: true });
        await run({ folds: true, plans: true });
        await run({ folds: true, superseded: true });
        await run({ folds: true, plans: true, superseded: true });
        if (more.fork !== true) continue;
        await run({ turns: true });
        await run({ turns: true, folds: true });
        await run({ turns: true, folds: true, plans: true });
        await run({ turns: true, folds: true, superseded: true });
        await run({ turns: true, folds: true, plans: true, superseded: true });
      }
    }
  }
  for (const native of [false, true]) {
    await collect(
      { native, messages: true },
      window({ deferWork: true, pruneOffWindowMessages: true }),
    );
  }
  await collect({}, store.getThreadSnapshot("$thread"), { whole: true });
  await collect(
    { subagent: true },
    store.getThreadRecords("$thread", ["subagents"], { subagentIds: ["$subagent"] }),
    { whole: true },
  );
  await collect({}, store.getTurnItem({ threadId: "$thread", itemId: "$turnItem" }));
  await collect({}, store.getThreadTitles(["$thread"]));
  await collect({}, store.getThreadLinkMetadata(["$thread"]));
  for (const [name, { params }] of Object.entries(found)) {
    const loose = params.filter(({ value }) => /\$|^90000/.test(String(value)));
    if (loose.length > 0) throw new Error(`${name} binds ${loose[0].value} with no name`);
  }
  return found;
}

/** The event log's reads for one thread, from the original's event store. */
export async function threadLogStatements({ effect, load, sqlLayerOver }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const Store = await load("apps/server/src/persistence/OrchestrationEventStore.ts");
  const names = new Map([
    ["$thread", "threadId"],
    [900_001, "afterSequence"],
    [900_002, "throughSequence"],
    [900_003, "eventLimit"],
  ]);
  const notes = [];
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({
        sql,
        params: params.map((param) =>
          names.has(param) ? { bind: names.get(param) } : { value: param },
        ),
      });
      // The store opens on the newest run of its log.
      return sql.includes("substr(projection_name") ? [{ id: "$log", last_sequence: 0 }] : [];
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
      Layer.build(Store.layer.pipe(Layer.provideMerge(await sqlLayerOver(connection)))),
    ),
  );
  const store = Context.get(context, Store.OrchestrationEventStore);
  const Stream = await effect("Stream");
  const only = async (read) => {
    notes.length = 0;
    await Effect.runPromiseExit(read);
    const found = notes.filter(({ sql }) => /^\s*SELECT/.test(sql));
    if (found.length !== 1) throw new Error(`${found.length} statements where one was expected`);
    return found[0];
  };
  return {
    latestSequence: await only(store.latestAgentSequence("$thread")),
    prunedThrough: await only(store.prunedThroughSequence),
    replayStats: await only(
      store.getAgentReplayStats({
        threadId: "$thread",
        afterSequence: 900_001,
        throughSequence: 900_002,
        maxEvents: 900_002,
      }),
    ),
    replayEvents: await only(
      Stream.runDrain(
        store.readAgentEvents({
          threadId: "$thread",
          afterSequence: 900_001,
          throughSequence: 900_002,
          limit: 129,
        }),
      ),
    ),
    shellReplayStats: await only(
      store.getReplayStats({ afterSequence: 900_001, throughSequence: 900_002 }),
    ),
    shellReplayEvents: await only(
      Stream.runDrain(
        store.readApplicationEvents({ afterSequence: 900_001, throughSequence: 900_002 }),
      ),
    ),
  };
}

/** A JavaScript pattern in the syntax of Rust's regex crate. */
function rustPattern({ source, flags }) {
  const SPACES = String.raw`\t\n\x0B\x0C\r\x20\u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}`;
  let inClass = false;
  const body = source.replaceAll(/\\[^]|[[\]$^]/g, (token) => {
    if (token === "[") {
      if (inClass) return "\\[";
      inClass = true;
    } else if (token === "]") inClass = false;
    else if (token === "\\s") return inClass ? SPACES : `[${SPACES}]`;
    else if (token === "\\S") return `[^${SPACES}]`;
    else if (token === "\\d") return "[0-9]";
    else if (token === "\\b") return "(?-u:\\b)";
    return token;
  });
  const kept = `${flags.includes("i") ? "i" : ""}${flags.includes("m") ? "mR" : ""}`;
  return kept === "" ? body : `(?${kept})${body}`;
}

// The policy for a page that must reach a given row is private; its turn count depends on the rows.
function jumpPolicy({ encodeThreadHistoryCursor, olderHistoryPagePolicy }) {
  const row = (id, position) => ({
    position,
    visibility: "local",
    sourceThreadId: "t",
    sourceItemId: id,
    item: { id, type: "reasoning" },
  });
  const items = [row("a", 0), row("b", 1)];
  const cursor = encodeThreadHistoryCursor({ snapshotSequence: 0, ...items[1] });
  const policy = olderHistoryPagePolicy({ items, cursor, throughEntryId: "a" });
  return Object.fromEntries(
    Object.entries(policy).map(([name, most]) => [name, Math.min(most, Number.MAX_SAFE_INTEGER)]),
  );
}

const RECORDS = [
  "runs attempts nodes subagents providerSessions providerThreads providerTurns runtimeRequests",
  "messages plans turnItems checkpointScopes checkpoints contextHandoffs contextTransfers",
].flatMap((names) => names.split(" "));

/** The letters and signs this Node's segmenter joins into one conjunct. */
function conjunctPatterns() {
  const segmenter = new Intl.Segmenter(undefined, { granularity: "grapheme" });
  const joins = (value) => [...segmenter.segment(value)].length === 1;
  const matching = (test) => {
    const ranges = [];
    for (let code = 0x300; code < 0x12000; code += 1) {
      if (code >= 0xd800 && code < 0xe000) continue;
      if (!test(String.fromCodePoint(code))) continue;
      if (ranges.at(-1)?.[1] === code - 1) ranges.at(-1)[1] = code;
      else ranges.push([code, code]);
    }
    const hex = (code) => `\\x{${code.toString(16)}}`;
    return `[${ranges.map(([from, to]) => `${hex(from)}-${hex(to)}`).join("")}]`;
  };
  const linker = matching((sign) => joins(`\u0915${sign}\u0915`));
  const consonant = matching((letter) => joins(`\u0915\u094d${letter}`) && !joins(`a${letter}`));
  return { CONJUNCT_LINKER: linker, CONJUNCT_CONSONANT: consonant };
}

/** Writes everything the Rust thread code reads or is tested against. */
export async function exportThread({ effect, load, sourceOf, sqlLayerOver, write }) {
  const context = { effect, load, sqlLayerOver };
  const paging = await load("apps/server/src/orchestration-v2/threadHistoryPaging.ts");
  const chat = await load("packages/contracts/src/chatAttachment.ts");
  const PRIVATE = new Function(
    "Buffer",
    `${[
      ["apps/server/src/orchestration-v2/WireProjection.ts", /^const [A-Z_]+ = .*;$/gm],
      ["packages/shared/src/turnFoldReplies.ts", /^(?:export )?const [A-Z_]+ =\s.*;$/gm],
      ["packages/shared/src/orchestrationV2Timeline.ts", /^const [A-Z_]+_RE =\s.*;$/gm],
      ["packages/shared/src/mcpApp.ts", /^(?:export )?const [A-Z_]+ = .*;$/gm],
      [
        "packages/shared/src/htmlRender.ts",
        /^(?:export )?const (?:HTML_RENDER_M|MAX_)[A-Z_]+ = \d.*;$/gm,
      ],
      [
        "packages/shared/src/toolOutput.ts",
        /^const (?:MAX_|FAILURE|JSON_|TERMINAL)[A-Z_]+ =\s.*;$/gm,
      ],
      ["packages/shared/src/toolOutput.ts", /^export const SEND_TO_USER_MAX_LENGTH = .*;$/gm],
      ["packages/shared/src/toolActivity.ts", /^const [A-Z_]+ =\s.*;$/gm],
    ]
      .flatMap(([file, pattern]) => {
        const taken = file.endsWith("htmlRender.ts")
          ? "HTML_"
          : file.endsWith("mcpApp.ts")
            ? "MCP_"
            : "";
        return [...sourceOf(file).matchAll(pattern)].map(([line]) =>
          NodeModule.stripTypeScriptTypes(line.replace("export ", "")).replace(
            /const (MAX_)/,
            `const ${taken}$1`,
          ),
        );
      })
      .join("\n")}
    return { LINES: 0, get: (name) => eval(name) };`,
  )(Buffer);
  const value = (name) => PRIVATE.get(name);
  const failureTests = [
    ...sourceOf("packages/shared/src/toolOutput.ts")
      .split("export function toolOutputIndicatesFailure")[1]
      .split("\n}\n")[0]
      .matchAll(/\/((?:\\.|[^/\n])+)\/(i[m]?)\.test/g),
  ].map(([, source, flags]) => rustPattern({ source, flags }));
  if (failureTests.length !== 8) throw new Error(`${failureTests.length} failure patterns`);
  const singleCommand = /\/(\^\(Command .*)\/u\.exec/.exec(
    sourceOf("packages/shared/src/toolActivity.ts"),
  );
  const heading = /\/(.*)\/\.exec\(value\)/.exec(
    sourceOf("apps/server/src/orchestration-v2/WireProjection.ts"),
  );
  const patterns = Object.fromEntries(
    [
      ..."RICH_STRUCTURE_RE LIST_ITEM_RE IMAGE_RE QUESTION_TOOL_RE INTERACTIVE_PAUSE_TOOL_RE".split(
        " ",
      ),
      ..."HOUSEKEEPING_TOOL_RE INTERIM_NARRATION_START_RE ANSWER_OPENER_RE MARKDOWN_LINK".split(
        " ",
      ),
      ..."DOMAIN_PATTERN MULTI_COMMAND_NOTIFICATION_JOINER".split(" "),
    ].map((name) => [name, rustPattern(value(name))]),
  );
  patterns.HEADING = rustPattern({ source: heading[1], flags: "" });
  patterns.SINGLE_COMMAND = rustPattern({ source: singleCommand[1], flags: "u" });
  Object.assign(patterns, conjunctPatterns());
  const limits = Object.fromEntries(
    [
      ..."MAX_WIRE_CHECKPOINT_FILES MAX_DETAIL_STRING_BYTES MAX_DYNAMIC_VALUE_BYTES".split(" "),
      ..."MAX_ON_DEMAND_BYTES COMPACT_REASONING_THRESHOLD_CHARS COMPACT_REASONING_PREVIEW_CHARS".split(
        " ",
      ),
      ..."COMPACT_SUBAGENT_PROMPT_PREVIEW_CHARS COMPACT_SUBAGENT_RESULT_PREVIEW_CHARS".split(" "),
      ..."MAX_HOUSEKEEPING_TOOLS MAX_WORK_AFTER_LONG_ANSWER MIN_ANSWER_LENGTH".split(" "),
      ..."TURN_FOLD_CLASSIFICATION_TEXT_MAX_CHARS MAX_PARSED_BYTES MAX_METADATA_BYTES".split(" "),
      ..."MAX_ID_LENGTH MAX_THREADS MAX_PULL_REQUEST_ITEMS MAX_CONTENT_BLOCKS MAX_ENVELOPE_DEPTH".split(
        " ",
      ),
      ..."MAX_ENVELOPE_NODES SEND_TO_USER_MAX_LENGTH MCP_MAX_DOMAINS MCP_MAX_DOMAIN_LENGTH".split(
        " ",
      ),
      ..."MCP_MAX_NAME_LENGTH MCP_MAX_RESOURCE_URI_LENGTH HTML_MAX_MEASURED_HEIGHTS".split(" "),
      ..."HTML_RENDER_MIN_HEIGHT HTML_RENDER_MAX_HEIGHT HTML_RENDER_MAX_FIT_HEIGHT".split(" "),
      "HTML_RENDER_MAX_TITLE_LENGTH",
    ].map((name) => [name, value(name)]),
  );
  const contracts = await load("packages/contracts/src/orchestrationV2.ts");
  write("thread.json", {
    records: RECORDS,
    policies: {
      page: paging.THREAD_HISTORY_PAGE_POLICY,
      older: paging.OLDER_THREAD_HISTORY_PAGE_POLICY,
      jump: jumpPolicy(paging),
      detached: paging.THREAD_HISTORY_DETACHED_PAGE_POLICY,
    },
    detach: {
      minRows: paging.THREAD_HISTORY_DETACH_MIN_ROWS,
      leadRows: paging.THREAD_HISTORY_DETACHED_LEAD_ROWS,
      leadTurns: paging.THREAD_HISTORY_DETACHED_LEAD_TURNS,
      trailingRows: paging.THREAD_HISTORY_DETACHED_TRAILING_ROWS,
    },
    snapshotRowLimit: paging.THREAD_HISTORY_SNAPSHOT_ROW_LIMIT,
    turnSnapshotRowLimit: paging.THREAD_HISTORY_TURN_SNAPSHOT_ROW_LIMIT,
    maxRawTurns: paging.THREAD_HISTORY_MAX_RAW_TURNS,
    inlineWorkItemLimit: paging.THREAD_HISTORY_INLINE_WORK_ITEM_LIMIT,
    deferredWorkItemTypes: paging.DEFERRED_WORK_ITEM_TYPES,
    stepNodeItemTypes: paging.STEP_NODE_ITEM_TYPES,
    truncationMarker: value("TRUNCATION_MARKER"),
    terminalOutputMarker: value("TERMINAL_OUTPUT_MARKER"),
    imageMimeTypes: chat.PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES,
    limits,
    patterns,
    failurePatterns: failureTests,
    itemFieldOrder: Object.keys(contracts.OrchestrationV2ThreadProjection.fields),
  });
  const codecs = await recordCodecs(context);
  write("thread-codecs.json", codecs, 0);
  write("thread-cases.json", await threadCases({ effect, load, codecs }), 0);
  const statements = {
    ...(await threadStatements(context)),
    ...(await threadLogStatements(context)),
    ...(await historyStatements({ ...context, threadRow })),
  };
  write("thread-queries.json", statements);
  return statements;
}
