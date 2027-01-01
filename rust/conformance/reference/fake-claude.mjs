#!/usr/bin/env node
// A stand-in for the `claude` CLI that plays scenes from claude-scenes.mjs, for `binaryPath`.
//   FAKE_CLAUDE_LOG=<folder> keeps what each run was given: arguments, settings, stdin lines.
//   FAKE_CLAUDE_STATUS, FAKE_CLAUDE_VERSION say who is signed in and how old it is.
// With a CLAUDE_CONFIG_DIR it keeps its conversations there, and resumes only what it finds.

import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeTimersPromises from "node:timers/promises";

import { ACCOUNTS, COMMANDS, MODELS, SCENES, SETTINGS, USAGE } from "./claude-scenes.mjs";

const args = process.argv.slice(2);
const version = process.env.FAKE_CLAUDE_VERSION ?? "2.1.358";
const status = process.env.FAKE_CLAUDE_STATUS ?? "subscription";
if (args[0] === "--version") {
  if (status === "broken") {
    process.stderr.write("it does not run\n");
    process.exit(3);
  }
  process.stdout.write(`${version} (Claude Code)\n`);
  process.exit(0);
}

/** The variables a server sets for the CLI. Others may belong to whoever runs the recorder. */
const LOGGED = [
  "ANTHROPIC_DEFAULT_OPUS_MODEL",
  "CLAUDE_AGENT_SDK_VERSION",
  "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
  "CLAUDE_CODE_AUTO_CONNECT_IDE",
  "CLAUDE_CODE_ENTRYPOINT",
  "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL",
  "CLAUDE_CODE_MCP_APPS_HOST",
  "CLAUDE_CODE_RESUME_INTERRUPTED_TURN",
  "CLAUDE_CODE_RESUME_REASON",
  "CLAUDE_CODE_SDK_READS_SESSION_STATE",
  "CLAUDE_CODE_STARTUP_FAILURE_RESULTS",
  "CLAUDE_CODE_TASK_LIST_ID",
  "CLAUDE_CONFIG_DIR",
  "ENABLE_CLAUDEAI_MCP_SERVERS",
  "ENABLE_TOOL_SEARCH",
  "MCP_CONNECTION_NONBLOCKING",
  "T3CODE_THREAD_ID",
  "T3CODE_CLAUDE_CLI",
];
const folder = process.env.FAKE_CLAUDE_LOG;
const file =
  folder === undefined
    ? undefined
    : NodePath.join(folder, `${process.hrtime.bigint()}-${process.pid}.jsonl`);
const log = (entry) => {
  if (file !== undefined) NodeFS.appendFileSync(file, `${JSON.stringify(entry)}\n`);
};
log({
  args,
  cwd: process.cwd(),
  env: Object.fromEntries(
    LOGGED.filter((name) => process.env[name] !== undefined).map((name) => [
      name,
      process.env[name],
    ]),
  ),
});

const flag = (name) => {
  const found = args.find((arg) => arg.startsWith(`--${name}=`));
  if (found !== undefined) return found.slice(name.length + 3);
  const at = args.indexOf(`--${name}`);
  return at < 0 ? undefined : args[at + 1];
};
const isResumed = flag("resume") !== undefined;
const session = flag("resume") ?? flag("session-id") ?? NodeCrypto.randomUUID();
const state = {
  model: flag("model") ?? "claude-sonnet-5",
  mode: flag("permission-mode") ?? "default",
  interrupted: false,
  turns: 0,
};

const write = (frame) => process.stdout.write(`${JSON.stringify(frame)}\n`);
const send = (frame) => write({ ...frame, uuid: NodeCrypto.randomUUID(), session_id: session });

/** Where the CLI keeps what was said, which a server looks for before it resumes a conversation. */
const home = process.env.CLAUDE_CONFIG_DIR;
const transcript =
  home === undefined
    ? undefined
    : NodePath.join(
        home,
        "projects",
        process.cwd().replaceAll(/[^a-zA-Z0-9]/g, "-"),
        `${session}.jsonl`,
      );
const keep = (frame) => {
  if (transcript === undefined) return;
  NodeFS.mkdirSync(NodePath.dirname(transcript), { recursive: true });
  NodeFS.appendFileSync(transcript, `${JSON.stringify({ ...frame, sessionId: session })}\n`);
};
if (isResumed && transcript !== undefined && !NodeFS.existsSync(transcript)) {
  const missing = `No conversation found with session ID: ${session}`;
  send({
    type: "result",
    subtype: "error_during_execution",
    is_error: true,
    num_turns: 0,
    duration_ms: 0,
    duration_api_ms: 0,
    total_cost_usd: 0,
    usage: {},
    modelUsage: {},
    permission_denials: [],
    errors: [missing],
  });
  process.stderr.write(`${missing}\n`);
  process.exit(1);
}
const answers = new Map();
const messages = [];
const waiting = new Set();
const wake = () => {
  for (const look of waiting) look();
};
const until = (holds) =>
  new Promise((resolve) => {
    const look = () => {
      if (!holds()) return;
      waiting.delete(look);
      resolve();
    };
    waiting.add(look);
    look();
  });
const answered = (id, response) =>
  write({ type: "control_response", response: { subtype: "success", request_id: id, response } });

const CONTROLS = {
  initialize: () => ({
    commands: COMMANDS,
    agents: [],
    output_style: "default",
    available_output_styles: ["default"],
    models: MODELS,
    account: ACCOUNTS[status] ?? {},
    pid: process.pid,
  }),
  get_usage: () => USAGE[status] ?? USAGE.none,
  get_settings: () => SETTINGS,
  set_model: ({ model }) => {
    state.model = model ?? state.model;
  },
  set_permission_mode: ({ mode }) => {
    state.mode = mode;
    return { mode };
  },
  interrupt: () => {
    state.interrupted = true;
    return { still_queued: [] };
  },
  mcp_set_servers: ({ servers }) => ({ added: Object.keys(servers), removed: [], errors: {} }),
  background_tasks: () => ({ backgrounded: false }),
};

NodeReadline.createInterface({ input: process.stdin })
  .on("line", (line) => {
    const frame = JSON.parse(line);
    const shown = JSON.stringify(frame).replaceAll(/"Bearer [^"]+"/g, '"Bearer <redacted>"');
    log({ stdin: JSON.parse(shown) });
    if (frame.type === "control_request") {
      if (status === "silent" && frame.request.subtype === "initialize") return;
      if (status === "failing" && frame.request.subtype === "initialize") {
        process.stderr.write("could not read the account\n");
        process.exit(1);
      }
      const answer = CONTROLS[frame.request.subtype]?.(frame.request);
      answered(frame.request_id, answer);
      if (frame.request.subtype === "set_permission_mode")
        send({ type: "system", subtype: "status", status: null, permissionMode: state.mode });
    } else if (frame.type === "control_response") {
      answers.set(frame.response.request_id, frame.response);
    } else if (frame.type === "user") messages.push(frame);
    wake();
  })
  .on("close", () => process.exit(0));

let asked = 0;
const USED = {
  input_tokens: 12,
  cache_creation_input_tokens: 300,
  cache_read_input_tokens: 4000,
  output_tokens: 25,
  service_tier: "standard",
};
/** What a scene plays a turn with. */
const turnOf = (message) => {
  const text = [message.message.content]
    .flat()
    .map((part) => (typeof part === "string" ? part : (part.text ?? "")))
    .join("");
  let count = 0;
  // Ids are the CLI's own, so each turn has others, and the same on every run.
  const mark = NodeCrypto.createHash("sha256").update(text).digest("hex").slice(0, 8);
  const id = () => `msg_${mark}_${(count += 1)}`;
  const assistant = (messageId, content, more = {}) =>
    send({
      type: "assistant",
      message: {
        model: state.model,
        id: messageId,
        type: "message",
        role: "assistant",
        content,
        stop_reason: null,
        stop_sequence: null,
        usage: USED,
      },
      parent_tool_use_id: more.parent ?? null,
    });
  const stream = (event, parent = null) =>
    send({ type: "stream_event", event, parent_tool_use_id: parent });
  const block = (messageId, index, start, deltas, parent) => {
    stream({ type: "content_block_start", index, content_block: start }, parent);
    for (const delta of deltas) stream({ type: "content_block_delta", index, delta }, parent);
    stream({ type: "content_block_stop", index }, parent);
  };
  const opens = (messageId) =>
    stream({
      type: "message_start",
      message: {
        model: state.model,
        id: messageId,
        type: "message",
        role: "assistant",
        content: [],
        usage: USED,
      },
    });
  const closes = (reason) => {
    stream({ type: "message_delta", delta: { stop_reason: reason }, usage: USED });
    stream({ type: "message_stop" });
  };
  const cut = (value) => value.match(/[\s\S]{1,24}/g) ?? [];
  const turn = {
    text,
    tool: (name) => `toolu_${name}_${mark}`,
    message,
    state,
    session,
    send,
    assistant,
    stream,
    until,
    pause: (ms) => NodeTimersPromises.setTimeout(ms),
    isInterrupted: () => state.interrupted,
    /** Loses what was said, as when the CLI's folder was cleaned. */
    forget: () => {
      if (transcript !== undefined) NodeFS.rmSync(transcript, { force: true });
    },
    say: (value, { thinking } = {}) => {
      const messageId = id();
      opens(messageId);
      let index = 0;
      if (thinking !== undefined) {
        block(
          messageId,
          index++,
          { type: "thinking", thinking: "", signature: "" },
          cut(thinking).map((part) => ({ type: "thinking_delta", thinking: part })),
        );
        assistant(messageId, [{ type: "thinking", thinking, signature: "sig" }]);
      }
      block(
        messageId,
        index,
        { type: "text", text: "" },
        cut(value).map((part) => ({ type: "text_delta", text: part })),
      );
      assistant(messageId, [{ type: "text", text: value }]);
      closes("end_turn");
    },
    call: (toolId, name, input, parent) => {
      const messageId = id();
      if (parent === undefined) {
        opens(messageId);
        block(messageId, 0, { type: "tool_use", id: toolId, name, input: {} }, [
          { type: "input_json_delta", partial_json: JSON.stringify(input) },
        ]);
      }
      assistant(messageId, [{ type: "tool_use", id: toolId, name, input }], { parent });
      if (parent === undefined) closes("tool_use");
    },
    result: (toolId, content, { isError, details, parent } = {}) =>
      send({
        type: "user",
        message: {
          role: "user",
          content: [
            {
              tool_use_id: toolId,
              type: "tool_result",
              content,
              ...(isError ? { is_error: true } : {}),
            },
          ],
        },
        parent_tool_use_id: parent ?? null,
        ...(details === undefined ? {} : { tool_use_result: details }),
      }),
    /** Asks the host something and waits for its answer, or for the stop. */
    ask: async (request) => {
      const requestId = `ask-${(asked += 1)}`;
      write({ type: "control_request", request_id: requestId, request });
      await until(() => answers.has(requestId) || state.interrupted);
      return answers.get(requestId)?.response;
    },
    /** The next message that arrives while the turn runs. */
    next: async () => {
      await until(() => messages.length > 0 || state.interrupted);
      return messages.shift();
    },
    echo: (sent) =>
      write({ ...sent, session_id: session, isReplay: true, uuid: sent.uuid, type: "user" }),
    end: (more = {}) =>
      send({
        type: "result",
        subtype: "success",
        is_error: false,
        duration_ms: 900,
        duration_api_ms: 800,
        num_turns: 1,
        result: "",
        stop_reason: "end_turn",
        total_cost_usd: 0.01,
        usage: USED,
        modelUsage: {
          [state.model]: {
            inputTokens: 12,
            outputTokens: 25,
            cacheReadInputTokens: 4000,
            cacheCreationInputTokens: 300,
            webSearchRequests: 0,
            costUSD: 0.01,
            contextWindow: 200000,
            maxOutputTokens: 32000,
          },
        },
        permission_denials: [],
        terminal_reason: "completed",
        ...more,
      }),
  };
  return turn;
};

for (;;) {
  await until(() => messages.length > 0);
  const message = messages.shift();
  state.turns += 1;
  keep(message);
  state.interrupted = false;
  const turn = turnOf(message);
  send({
    type: "system",
    subtype: "init",
    agents: [],
    apiKeySource: "none",
    claude_code_version: version,
    cwd: process.cwd(),
    tools: ["Bash", "Edit", "Read", "Task"],
    mcp_servers: [],
    model: state.model,
    permissionMode: state.mode,
    slash_commands: [],
    output_style: "default",
    skills: [],
    plugins: [],
  });
  const names = Object.keys(SCENES).sort((a, b) => b.length - a.length);
  // History that comes along holds the scenes of earlier turns.
  const asks = turn.text.split("User message:\n").at(-1);
  const name = names.find((each) => asks.includes(`play ${each}`)) ?? "plain";
  await SCENES[name]({ ...turn, isResumed });
  if (state.interrupted)
    turn.end({
      subtype: "error_during_execution",
      is_error: true,
      result: undefined,
      errors: ["Request was aborted."],
      terminal_reason: "aborted_streaming",
    });
}
