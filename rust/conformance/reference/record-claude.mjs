// Plays turns with the Claude provider and the stand-in for its CLI, fake-claude.mjs, and records
// what record-turns.mjs does, and also every run of the CLI: its arguments and what it was told.
//   REFERENCE_TOKEN=<token> STATE=<userdata> WORK=<empty dir> CALLS=<FAKE_CLAUDE_LOG of the server>
//     node record-claude.mjs <base-url> <out.json>

import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { push, save } from "./probe.mjs";
import {
  SHELL_WEB,
  THREAD_WEB,
  asked,
  command,
  follow,
  masked,
  note as noteState,
  now,
  observer,
  quiet,
  respond,
  rest,
  runs,
  say,
  scene,
  seen,
  until,
  waits,
  web,
} from "./scenes.mjs";

const MODEL = "claude-sonnet-5";
const claude = process.env.CLAUDE_INSTANCE ?? "claudeAgent";
now.provider = claude;

const told = new Map();
/** What each run of the CLI was given since the last look. Its request ids are random. */
const calls = () =>
  NodeFS.readdirSync(process.env.CALLS)
    .sort()
    .flatMap((file) => {
      const lines = NodeFS.readFileSync(NodePath.join(process.env.CALLS, file), "utf8")
        .split("\n")
        .filter((line) => line !== "")
        .map((line) => JSON.parse(line));
      const news = lines.slice(told.get(file) ?? 0);
      told.set(file, lines.length);
      return news.map((entry) => {
        if (entry.stdin?.type === "control_request") entry.stdin.request_id = "<request>";
        return masked(entry);
      });
    });
const note = async (name) => {
  await noteState(name);
  const found = calls();
  if (found.length > 0) push({ name: `${name}: the CLI`, transcript: found });
};

/** A project in a repository of its own, a thread in it, and followers of the thread. */
const open = async (name, { model = MODEL, options, ...more } = {}) => {
  const root = NodePath.join(NodeFS.realpathSync(process.env.WORK), name.replaceAll(" ", "-"));
  NodeFS.mkdirSync(root, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(root, "a.txt"), "a\n");
  const run = (...args) => NodeChildProcess.execFileSync("git", args, { cwd: root });
  run("init", "-q", "-b", "main");
  run("add", ".");
  run("-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-qm", "one");
  const project = `claude-${name.replaceAll(" ", "-")}`;
  await web.call("project", "projects.mutate", {
    type: "project.create",
    commandId: `cmd-${project}`,
    projectId: project,
    title: name,
    workspaceRoot: root,
  });
  now.thread = `thread:${project}`;
  await command("thread.create", {
    createdBy: "user",
    creationSource: "web",
    projectId: project,
    title: "A thread",
    modelSelection: selected(model, options),
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    ...more,
  });
  const THREAD = "orchestration.subscribeThread";
  follow(`${name}, no flags`, THREAD, { threadId: now.thread });
  follow(`${name}, as the web client asks`, THREAD, { threadId: now.thread, ...THREAD_WEB });
  await quiet(700);
};
const selected = (model, options) => ({
  instanceId: claude,
  model,
  ...(options === undefined ? {} : { options }),
});
/** Waits until the last turn asks or ends. */
const settled = async () => {
  await NodeTimersPromises.setTimeout(1500);
  const busy = ["preparing", "starting", "running"];
  await until(
    "it asks or ends",
    () => asked(now.thread) ?? !busy.includes(runs(now.thread).at(-1)?.status),
  );
};
const play = async (name, text, more) => {
  await say(text, undefined, more);
  await rest(now.thread);
  await note(name);
};

await web.call("settings", "server.updateSettings", {
  patch: { textGenerationModelSelection: { instanceId: "devReplay", model: "nothing" } },
});
follow("shell, no flags", "orchestration.subscribeShell", {});
follow("shell, as the web client asks", "orchestration.subscribeShell", SHELL_WEB);
await quiet(4000);
calls();

await scene("plain", async (name) => {
  await open(name);
  await play("a turn", "play plain");
  await play("another turn", "play plain again");
});
for (const name of [
  "thinking",
  "unstreamed",
  "only a result",
  "tools",
  "todos",
  "failure",
  "api error",
  "crash",
  "subagent",
  "compaction",
  "retry",
])
  await scene(name, async () => {
    await open(name);
    await play(`the ${name} turn`, `play ${name}`);
    await play(`a turn after the ${name} turn`, "and now");
  });
for (const name of ["approval", "file approval"])
  await scene(name, async () => {
    await open(`asks for ${name}`, { runtimeMode: "approval-required" });
    for (const decision of ["accept", "decline", "cancel", "acceptForSession"]) {
      await say(`play ${name} ${decision}`);
      await waits(now.thread);
      await note(`${name}: asked before ${decision}`);
      await respond({ decision });
      await rest(now.thread);
      await note(`${name}: answered with ${decision}`);
    }
    await say(`play ${name} once more`);
    await settled();
    if (asked(now.thread)) await respond({ decision: "accept" });
    await rest(now.thread);
    await note(`${name}: after it was accepted for the session`);
  });
for (const runtimeMode of ["auto-accept-edits", "auto"])
  await scene(runtimeMode, async (name) => {
    await open(name, { runtimeMode });
    await say("play approval");
    await settled();
    if (asked(now.thread)) await respond({ decision: "accept" });
    await rest(now.thread);
    await note(`a turn in ${name} mode`);
  });
await scene("full access asks", async (name) => {
  await open(name);
  await play("a request in full access", "play approval");
});
await scene("questions", async (name) => {
  await open(name);
  await say("play questions");
  await waits(now.thread);
  await note("questions");
  await respond({ answers: { "Which colour?": "Red", "Which sizes?": ["Small", "Large"] } });
  await rest(now.thread);
  await note("answered questions");
  await say("play questions again");
  await waits(now.thread);
  await respond({ decision: "cancel" });
  await rest(now.thread);
  await note("questions turned down");
});
await scene("plan", async (name) => {
  await open(name, { interactionMode: "plan" });
  await play("a plan", "play plan");
  await command("thread.interaction-mode.set", { interactionMode: "default" });
  await play("a turn after the plan", "do it");
});
for (const name of ["slow", "slow tool"])
  await scene(name, async () => {
    await open(name);
    now.cut = true;
    await say(`play ${name}`);
    await until("it runs", () => runs(now.thread)[0]?.status === "running");
    await NodeTimersPromises.setTimeout(1500);
    await command("run.interrupt", { runId: runs(now.thread).at(-1).id });
    await rest(now.thread);
    await note(`${name}: stopped`);
    await play(`${name}: a turn after the stop`, "go on");
  });
await scene("stop while it asks", async (name) => {
  await open(name, { runtimeMode: "approval-required" });
  await say("play approval");
  await waits(now.thread);
  await command("run.interrupt", { runId: runs(now.thread).at(-1).id });
  await rest(now.thread);
  await note("stopped while it asks");
});
await scene("models", async (name) => {
  await open(name, { options: [{ id: "effort", value: "high" }] });
  await play("with an effort", "first");
  await say("second", undefined, { modelSelection: selected("claude-haiku-4-5") });
  await rest(now.thread);
  await note("another model");
  await say("third", undefined, {
    modelSelection: selected(MODEL, [{ id: "effort", value: "low" }]),
  });
  await rest(now.thread);
  await note("the first model with less effort");
});
await scene("modes", async (name) => {
  await open(name);
  await play("in full access", "first");
  await command("thread.runtime-mode.set", { runtimeMode: "approval-required" });
  await play("now asking", "second");
});
await scene("lost", async (name) => {
  await open(name);
  await play("a turn that is not kept", "play forget");
  await command("thread.runtime-mode.set", { runtimeMode: "approval-required" });
  await play("a turn that begins anew", "and now");
  await play("a turn after it began anew", "go on");
});
await scene("lost at work", async (name) => {
  await open(name, { options: [{ id: "effort", value: "high" }] });
  await play("a turn that is lost", "play forget");
  const quick = { modelSelection: selected("claude-haiku-4-5") };
  await play("a turn that finds nothing to go on with", "and now", quick);
  await play("a turn that finds its way back", "go on", quick);
});
await scene("steered", async (name) => {
  await open(name);
  await say("play steered");
  await until("it runs", () => runs(now.thread)[0]?.status === "running");
  await NodeTimersPromises.setTimeout(1500);
  await say("one more thing", undefined, {
    dispatchMode: { type: "steer_active", targetRunId: runs(now.thread)[0].id },
  });
  await rest(now.thread);
  await note("a turn that was told more");
});
await scene("queued", async (name) => {
  await open(name);
  await say("play steered");
  await until("it runs", () => runs(now.thread)[0]?.status === "running");
  await say("the next", undefined, { dispatchMode: { type: "queue_after_active" } });
  await quiet(1000);
  await note("one waits");
  await command("run.interrupt", { runId: runs(now.thread)[0].id });
  await rest(now.thread);
  await note("the one that waited");
});
console.log(`${seen.streamed} streaming updates were left out`);
web.close();
observer.close();
save(1);
process.exit(0);
