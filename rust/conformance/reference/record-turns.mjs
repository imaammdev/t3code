// Plays turns with the development replay provider while followers listen, and records the answers,
// what each was sent, the event log, the projections and the outbox after each step. It writes:
// use a copy of the state. ONLY=<words> keeps the steps of some threads.
//   REFERENCE_TOKEN=<token> [NARROW_TOKEN=…] STATE=<userdata> WORK=<empty dir> node record-turns.mjs <base-url> <out.json>

import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { narrow, push, save, unary } from "./probe.mjs";
import {
  DISPATCH,
  SHELL_WEB,
  THREAD_WEB,
  all,
  asked,
  command,
  follow,
  now,
  observer,
  only,
  quiet,
  respond,
  rest,
  runs,
  say,
  scene,
  seen,
  selection,
  note,
  until,
  waits,
  web,
} from "./scenes.mjs";

/** A project in a repository of its own, a thread in it, and followers of the thread. */
const open = async (name, model, { git = true, flags = true, ...more } = {}) => {
  const root = NodePath.join(process.env.WORK, name);
  NodeFS.mkdirSync(root, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(root, "a.txt"), "a\n");
  const run = (...args) => NodeChildProcess.execFileSync("git", args, { cwd: root });
  if (git) {
    run("init", "-q", "-b", "main");
    run("add", ".");
    run("-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-qm", "one");
  }
  const project = `turns-${name}`;
  await web.call("project", "projects.mutate", {
    type: "project.create",
    commandId: `cmd-${project}`,
    projectId: project,
    title: name,
    workspaceRoot: root,
  });
  now.thread = `thread:turns-${name}`;
  await command("thread.create", {
    createdBy: "user",
    creationSource: "web",
    projectId: project,
    title: "New thread",
    modelSelection: selection(model),
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    ...more,
  });
  const THREAD = "orchestration.subscribeThread";
  follow(`${name}, no flags`, THREAD, { threadId: now.thread });
  if (flags)
    follow(`${name}, as the web client asks`, THREAD, { threadId: now.thread, ...THREAD_WEB });
  await quiet(700);
};
// No real provider may be asked for a title: both are off, and the model named here is not there.
await web.call("settings", "server.updateSettings", {
  patch: {
    providers: { codex: { enabled: false }, claudeAgent: { enabled: false } },
    textGenerationModelSelection: selection("nothing"),
  },
});
follow("shell, no flags", "orchestration.subscribeShell", {});
follow("shell, as the web client asks", "orchestration.subscribeShell", SHELL_WEB);
await quiet(1500);

await scene("plain", async (name) => {
  await open(name, "command-output");
  await say("first");
  await rest(now.thread);
  await note("a turn");
  await say("second");
  await rest(now.thread);
  await note("another turn");
  await say("third", "todo-list");
  await rest(now.thread);
  await note("a turn with another model");
  NodeFS.writeFileSync(NodePath.join(process.env.WORK, name, "b.txt"), "b\nc\n");
  await say("fourth", "command-output");
  await rest(now.thread);
  await note("a turn after a file changed");
  await say("first");
  await note("a message that was already sent");
});
await scene("folder", async (name) => {
  await open(name, "command-output", { git: false });
  await say("first");
  await rest(now.thread);
  await note("a turn in a folder without a repository");
});
for (const model of ["showcase", "multi-turn"])
  await scene(model, async (name) => {
    await open(name, model);
    await say("first");
    await rest(now.thread);
    await note(`the ${model} turn`);
  });
await scene("approval", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  for (const decision of ["accept", "decline", "acceptForSession", "cancel"]) {
    await say(decision);
    await waits(now.thread);
    await note(`asked before ${decision}`);
    await respond({ decision });
    await rest(now.thread);
    await note(`answered with ${decision}`);
  }
  await command("runtime-request.respond", { requestId: "nothing", decision: "accept" });
  const [{ id }] = all(
    `SELECT runtime_request_id AS id FROM orchestration_v2_projection_runtime_requests
     WHERE thread_id = ? ORDER BY created_at`,
    now.thread,
  );
  await command("runtime-request.respond", { requestId: id, decision: "accept" });
  await note("answers to requests that do not wait");
});
await scene("question", async (name) => {
  await open(name, "question");
  await say("first");
  await waits(now.thread);
  await note("a question");
  await respond({ answers: { nothing: "x" } });
  await note("an answer to another question");
  const { id } = JSON.parse(
    all(
      `SELECT payload_json AS p FROM orchestration_v2_projection_turn_items
       WHERE thread_id = ? AND type = 'user_input_request'`,
      now.thread,
    )[0].p,
  ).questions[0];
  await respond({ answers: { [id]: "UI flexibility" } });
  await rest(now.thread);
  await note("an answered question");
  await say("second");
  await waits(now.thread);
  await respond({ decision: "cancel" });
  await rest(now.thread);
  await note("a question turned down");
});
await scene("interrupt", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  await say("first");
  await waits(now.thread);
  await command("run.interrupt", { runId: runs(now.thread).at(-1).id });
  await rest(now.thread);
  await note("interrupted while it asks");
  await command("run.interrupt", { runId: runs(now.thread).at(-1).id });
  await command("run.interrupt", { runId: "nothing" });
  await note("interrupting what has ended");
  await say("second");
  await waits(now.thread);
  await command("run.interrupt", { runId: runs(now.thread).at(-1).id, holdQueue: true });
  await rest(now.thread);
  await note("stopped by a client");
  await say("third", "command-output");
  await rest(now.thread);
  await note("a turn after the stop");
  await command("thread.stop");
  await note("stopping a thread at rest");
});
await scene("cut", async (name) => {
  await open(name, "bench-stream");
  now.cut = true;
  await say("first");
  const spoken = `SELECT 1 FROM orchestration_events WHERE stream_id = ?
    AND event_type = 'message.updated' AND payload_json LIKE '%"streaming":true%'`;
  await until("text", () => all(spoken, now.thread).length > 2);
  await command("thread.stop");
  await rest(now.thread);
  await note("stopped while it speaks");
});
await scene("early", async (name) => {
  await open(name, "command-output");
  await say("first");
  await command("run.interrupt", { runId: runs(now.thread).at(-1).id });
  await rest(now.thread);
  await note("interrupted before it starts");
  await say("second");
  await rest(now.thread);
  await note("a turn after that");
});
await scene("failing", async (name) => {
  await open(name, "nothing");
  await say("first");
  await rest(now.thread);
  await note("a model that is not there");
  await say("second", "command-output");
  await rest(now.thread);
  await note("a turn after the failure");
});
await scene("queue", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  await say("first");
  await waits(now.thread);
  await say("second", undefined, { deliveryIntent: "auto" });
  await say("third", "command-output", { dispatchMode: { type: "queue_after_active" } });
  await note("two messages wait");
  await command("queued-run.cancel", { runId: runs(now.thread).at(-1).id });
  await command("queued-run.cancel", { runId: runs(now.thread)[0].id });
  await note("one is taken back");
  await respond({ decision: "accept" });
  await until("the next turn", () => runs(now.thread)[1].status === "running");
  await waits(now.thread);
  await note("the queue moves on");
  await say("fourth", "command-output", { deliveryIntent: "auto" });
  await command("thread.stop");
  await rest(now.thread);
  await note("stopped with a message waiting");
  await command("queue.resume");
  await rest(now.thread);
  await note("the queue goes on");
  await command("queue.resume");
  await note("nothing waits");
});
await scene("title", async (name) => {
  await open(name, "command-output");
  await say("first", undefined, { titleSeed: "Find the slow query" });
  await rest(now.thread);
  await note("a first message that names the thread");
});
await scene("away", async (name) => {
  await open(name, "command-output");
  await command("thread.settle");
  await say("first");
  await rest(now.thread);
  await note("a message to a settled thread");
  await command("thread.archive");
  await say("second");
  await command("thread.stop");
  await note("a message to an archived thread");
});
await scene("modes", async (name) => {
  await open(name, "command-output");
  await say("first");
  await rest(now.thread);
  await note("before the modes change");
  await command("thread.runtime-mode.set", { runtimeMode: "approval-required" });
  await note("another runtime mode");
  await say("second");
  await rest(now.thread);
  await note("a turn in that mode");
  await command("thread.settle");
  await note("settled with a session open");
  await say("third");
  await rest(now.thread);
  await note("a turn that wakes it");
  await command("thread.delete");
  await note("deleted with a session open");
});
const at = (index) => runs(now.thread)[index].id;
const asksAgain = async (before) => {
  await until("another question", () => ![undefined, before.id].includes(asked(now.thread)?.id));
};
await scene("steered", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  await say("first");
  await waits(now.thread);
  await note("before it is steered");
  const first = asked(now.thread);
  await say("steered", undefined, { deliveryIntent: "steer" });
  await asksAgain(first);
  await note("steered while it asks");
  const second = asked(now.thread);
  const target = { type: "steer_active", targetRunId: at(0) };
  await say("steered again", undefined, { dispatchMode: target });
  await asksAgain(second);
  await note("steered a second time");
  const third = asked(now.thread);
  await say("restarted", undefined, { dispatchMode: { ...target, type: "restart_active" } });
  await asksAgain(third);
  await respond({ decision: "accept" });
  await rest(now.thread);
  await note("restarted and answered");
  await say("too late", "command-output", { dispatchMode: target });
  await rest(now.thread);
  await note("steering a turn that is over");
  await say("next", "approval");
  await waits(now.thread);
  await say("another model", "command-output", { deliveryIntent: "steer" });
  await rest(now.thread);
  await note("steered with another model");
  await say("nothing to steer", undefined, { deliveryIntent: "steer" });
  await rest(now.thread);
  await note("steering a thread at rest");
  await say("lost", undefined, { dispatchMode: { type: "steer_active", targetRunId: "nothing" } });
  await rest(now.thread);
  await note("steering a turn that never was");
});
await scene("promoted", async (name) => {
  await open(name, "approval", { runtimeMode: "approval-required" });
  await say("first");
  await waits(now.thread);
  for (const message of ["second", "third", "fourth"])
    await say(message, undefined, { deliveryIntent: "auto" });
  await note("three messages wait");
  const edit = (runId, more) => command("queued-run.edit", { runId, text: "changed", ...more });
  await edit(at(1), { text: "the second, changed" });
  await edit(at(1), { text: "  " });
  await edit(at(0));
  await edit(at(2), { modelSelection: selection("command-output") });
  await edit("nothing");
  await note("queued messages are edited");
  const move = (runId, beforeRunId) => command("queued-run.reorder", { runId, beforeRunId });
  await move(at(3), at(1));
  await note("the last goes first");
  await move(at(3), at(1));
  await move(at(3), null);
  await move(at(1), at(2));
  await move(at(0), null);
  await move(at(1), "nothing");
  await note("the queue is put in order");
  const first = asked(now.thread);
  const promote = (queuedRunId, targetRunId = at(0)) =>
    command("queued-message.promote-to-steer", { queuedRunId, targetRunId });
  await promote("nothing");
  await promote(at(0));
  await promote(at(3));
  await asksAgain(first);
  await note("a queued message steers the turn");
  await command("queued-run.start", { runId: at(1) });
  await note("nothing starts beside a turn");
  await command("thread.stop");
  await rest(now.thread);
  await note("stopped with two messages waiting");
  await command("queued-run.start", { runId: "nothing" });
  await command("queued-run.start", { runId: at(2) });
  await until("the next turn", () => runs(now.thread)[2].status !== "queued");
  await until("both", () => runs(now.thread)[1].status === "completed");
  await rest(now.thread);
  await note("the later one is sent now, then the other");
});
await scene("chosen", async (name) => {
  await open(name, "command-output");
  const choose = (model, instanceId) =>
    command("thread.model-selection.set", {
      modelSelection: { ...selection(model), ...(instanceId ? { instanceId } : {}) },
    });
  await choose("approval");
  await choose("approval");
  await note("another model before the first turn");
  await choose("command-output");
  await say("first");
  await rest(now.thread);
  await choose("todo-list");
  await choose("m", "nothing");
  await note("another model after a turn");
  await say("second");
  await rest(now.thread);
  await note("a turn with it");
  await choose("approval");
  await command("thread.runtime-mode.set", { runtimeMode: "approval-required" });
  await say("third");
  await waits(now.thread);
  await note("a turn that asks");
  await choose("command-output");
  await note("another model while it works");
  await respond({ decision: "accept" });
  await rest(now.thread);
  const [{ id } = {}] = all(
    `SELECT provider_session_id AS id FROM orchestration_v2_projection_provider_session_bindings
     WHERE thread_id = ?`,
    now.thread,
  );
  const detach = (providerSessionId, more) =>
    command("provider-session.detach", { providerSessionId, ...more });
  await detach("nothing");
  await detach(id, { reason: "No longer needed." });
  await rest(now.thread);
  await note("its session is let go");
  await say("fourth");
  await rest(now.thread);
  await note("a turn in a new session");
});
await scene("dismissed", async (name) => {
  await open(name, "question");
  await say("first");
  await waits(now.thread);
  const { id } = asked(now.thread);
  await command("thread.user-input.dismiss", { requestId: id });
  await command("thread.user-input.dismiss", { requestId: "nothing" });
  await note("a question that needs an answer");
  await respond({ decision: "cancel" });
  await rest(now.thread);
  await command("thread.user-input.dismiss", { requestId: id });
  await note("a question that was turned down");
});
// The Rust server does not hold a message for a turn that only starts, and must refuse it.
if (only?.includes("parked"))
  await scene("parked", async (name) => {
    await open(name, "command-output");
    await say("first");
    await say("second", undefined, { deliveryIntent: "steer" });
    await rest(now.thread);
    await note("steered before it starts");
  });
if (narrow && !only) {
  const base = { commandId: "cmd-narrow", threadId: now.thread };
  const message = { createdBy: "user", creationSource: "web", messageId: "m", attachments: [] };
  const dispatchMode = { type: "start_immediately" };
  const failure = { class: "validation_error", message: "No.", code: null, retryable: false };
  for (const payload of [
    { type: "message.dispatch", ...base, ...message, text: "no", dispatchMode },
    { type: "message.dispatch", ...base, ...message, text: "/logout", dispatchMode },
    { type: "run.interrupt", ...base, runId: "r" },
    { type: "thread.stop", ...base },
    { type: "runtime-request.respond", ...base, requestId: "r", decision: "accept" },
    { type: "queue.resume", ...base },
    { type: "queued-run.cancel", ...base, runId: "r" },
    { type: "queued-run.start", ...base, runId: "r" },
    { type: "queued-run.reorder", ...base, runId: "r", beforeRunId: null },
    { type: "queued-run.edit", ...base, runId: "r", text: "no" },
    { type: "queued-run.edit", ...base, runId: "r", text: "/logout", attachments: [] },
    { type: "queued-message.promote-to-steer", ...base, queuedRunId: "q", targetRunId: "r" },
    { type: "thread.model-selection.set", ...base, modelSelection: selection("m") },
    { type: "thread.user-input.dismiss", ...base, requestId: "r" },
    { type: "provider-session.detach", ...base, providerSessionId: "s" },
    { type: "prepared-run.release", ...base, runId: "r" },
    { type: "prepared-run.progress", ...base, runId: "r", phase: "setup" },
    { type: "prepared-run.fail", ...base, runId: "r", failure },
    { type: "prepared-run.retry", ...base, runId: "r" },
  ])
    for (const [who, bearer] of [
      ["reading terminals", narrow],
      ["operating", process.env.OPERATE_TOKEN],
    ])
      if (bearer && (who !== "operating" || payload.text === "/logout"))
        push(
          await unary(
            `only ${who}: ${payload.type} ${payload.text ?? ""}`,
            DISPATCH,
            payload,
            bearer,
          ),
        );
}
if (!only) push({ name: "text was streamed", transcript: [seen.streamed > 20] });
console.log(`${seen.streamed} streaming updates were left out`);
web.close();
observer.close();
save(1);
process.exit(0);
