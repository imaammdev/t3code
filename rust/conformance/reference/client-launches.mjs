// Starts new chats as the web composer does (useComposerSend.ts), with the clients' own code from
// packages/client-runtime, then steers, edits and orders messages. It writes; git dates must be fixed.
//   REFERENCE_TOKEN=<token> WORK=<empty dir> node client-launches.mjs <repo> <base-url>

import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { environmentId, open, source, threads } from "./client-session.mjs";

const Commands = await source("operations/commands.ts");
const { createEnvironmentCommand } = await source("state/runtime.ts");
const { createEnvironmentThreadStateAtoms } = await source("state/threads.ts");
const { createVcsEnvironmentAtoms } = await source("state/vcs.ts");

const root = NodePath.join(NodeFS.realpathSync(process.env.WORK), "client");
NodeFS.mkdirSync(root);
NodeFS.writeFileSync(NodePath.join(root, "a.txt"), "a\n");
const git = (...args) => NodeChildProcess.execFileSync("git", args, { cwd: root }).toString();
git("init", "-q", "-b", "main");
git("config", "user.name", "Fixture");
git("config", "user.email", "fixture@example.invalid");
git("add", ".");
git("commit", "-qm", "one");

let checks = 0;
const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  ${name}`);
};
const client = await open(process.env.REFERENCE_TOKEN, { sparseSettings: true }, await threads());
const vcs = createVcsEnvironmentAtoms(client.atoms);
const run = async (name, input) => {
  const command = createEnvironmentCommand(client.atoms, {
    label: name,
    execute: Commands[name],
  });
  const done = await client.run(command, input);
  NodeAssert.equal(done?.failed, undefined, `${name}: ${done?.message}`);
  return done;
};
await client.until("the replay provider ready", (config) =>
  config.providers.some(
    ({ instanceId, status }) => instanceId === "devReplay" && status === "ready",
  ),
);
const projectId = "client-launches";
await run("createProject", { projectId, title: "client", workspaceRoot: root });

const states = createEnvironmentThreadStateAtoms(client.atoms);
const shown = [];
const settled = (count) => (thread) =>
  thread.runs.length === count &&
  thread.runs.every(({ status }) => ["completed", "interrupted", "cancelled"].includes(status)) &&
  thread.turnItems.some(({ type }) => type === "checkpoint");
const waiting = ({ runtimeRequests }) => runtimeRequests.find(({ status }) => status === "pending");

/** A draft whose first message is sent, and the thread as the client then shows it. */
const draft = async (name, model, more = {}, runtimeMode = "full-access") => {
  const threadId = `thread:launch-${name}`;
  const modelSelection = { instanceId: "devReplay", model };
  const setup = vcs.worktreeSetup({ environmentId, input: { threadId } });
  client.registry.mount(setup);
  const say = (text, rest = {}) =>
    run("startThreadTurn", {
      threadId,
      message: { messageId: `message:${name}:${text}`, role: "user", text, attachments: [] },
      modelSelection,
      runtimeMode,
      interactionMode: "default",
      dispatchMode: "auto",
      waitForSession: true,
      ...rest,
    });
  await say("first", {
    titleSeed: `The ${name} chat`,
    bootstrap: {
      createThread: {
        projectId,
        title: `The ${name} chat`,
        modelSelection,
        runtimeMode,
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdAt: new Date().toISOString(),
        ...more.createThread,
      },
      ...(more.prepareWorktree
        ? { prepareWorktree: { projectCwd: root, ...more.prepareWorktree }, runSetupScript: true }
        : {}),
    },
  });
  const state = states.stateAtom(environmentId, threadId);
  client.registry.mount(state);
  const see = async (what, holds) => {
    for (let tries = 0; tries < 2400; tries += 1) {
      const thread = client.registry.get(state).value?.data?.value;
      if (thread !== undefined && holds(thread)) {
        checks += 1;
        console.log(`ok  the client sees ${what}`);
        return thread;
      }
      await NodeTimersPromises.setTimeout(25);
    }
    throw new Error(`never saw ${what}`);
  };
  const keep = ({ thread, runs, messages, turnItems, contextHandoffs }) => {
    const id = (value) => value && value.replaceAll(/[0-9a-f]{8}(-[0-9a-f]{16})?\b/g, "<id>");
    shown.push({
      name,
      branch: id(thread.branch),
      worktree: thread.worktreePath && id(NodePath.basename(thread.worktreePath)),
      runs: runs.map(({ ordinal, status, queueHeld }) => [ordinal, status, queueHeld ?? null]),
      messages: messages.map(({ role, text, streaming }) => [role, text, streaming]),
      items: turnItems
        .filter(({ title }) => title !== "Branch not renamed")
        .map(({ type, status, title, inputIntent }) => [type, status, title, inputIntent ?? null]),
      handoffs: contextHandoffs?.length ?? 0,
      setup: client.registry
        .get(setup)
        .value?.stages?.map(({ id: stage, status }) => [stage, status]),
    });
    return thread;
  };
  return { threadId, modelSelection, see, say, keep };
};

const local = await draft("local", "command-output");
const first = await local.see("the first turn of a chat in the checkout", settled(1));
check("it works in the project's folder", first.thread.worktreePath, null);
await local.say("second");
local.keep(await local.see("its second turn", settled(2)));

const made = await draft("worktree", "command-output", { prepareWorktree: { baseBranch: "main" } });
const { worktreePath, branch } = made.keep(
  await made.see("the first turn of a chat in a new worktree", settled(1)),
);
check("the worktree is there", NodeFS.existsSync(NodePath.join(worktreePath, "a.txt")), true);
check("git knows it", git("worktree", "list").includes(`[${branch}]`), true);

const shared = await draft("shared", "command-output", {
  createThread: { branch, worktreePath },
});
const other = shared.keep(await shared.see("a chat in the same worktree", settled(1)));
check("it works in that one", other.worktreePath, worktreePath);

const before = await client.run(vcs.createWorktree, {
  cwd: root,
  refName: "main",
  newRefName: "before",
  path: null,
});
NodeAssert.equal(before.failed, undefined, before.message);
const typed = await draft("before", "command-output", {
  createThread: { branch: "before", worktreePath: before.worktree.path },
});
typed.keep(await typed.see("a chat in a worktree that was made before", settled(1)));

const busy = await draft("busy", "approval", {}, "approval-required");
const asked = waiting(await busy.see("the question of the first turn", waiting));
await busy.say("steered", { dispatchMode: "steer" });
await busy.see("the question of the steered turn", (thread) => {
  const now = waiting(thread);
  return now !== undefined && now.id !== asked.id;
});
for (const text of ["third", "fourth"]) await busy.say(text, { dispatchMode: "queue" });
const { runs } = await busy.see("two messages that wait", (thread) => thread.runs.length === 3);
await run("editQueuedRun", { threadId: busy.threadId, runId: runs[1].id, text: "third, changed" });
await run("reorderQueuedRun", {
  threadId: busy.threadId,
  runId: runs[2].id,
  beforeRunId: runs[1].id,
});
await busy.see("the other order", (thread) => {
  const place = (at) => thread.runs.find(({ id }) => id === runs[at].id).queuePosition;
  return place(2) < place(1);
});
await run("interruptThreadTurn", { threadId: busy.threadId });
await busy.see("the stop, and both held", (thread) =>
  thread.runs.slice(1).every(({ queueHeld }) => queueHeld === true),
);
await run("updateThreadMetadata", {
  threadId: busy.threadId,
  modelSelection: { instanceId: "devReplay", model: "command-output" },
});
await run("cancelQueuedRun", { threadId: busy.threadId, runId: runs[2].id });
await run("resumeThreadQueue", { threadId: busy.threadId, runId: runs[1].id });
const last = await busy.see("the one that was asked for", waiting);
await run("respondToThreadApproval", {
  threadId: busy.threadId,
  requestId: waiting(last).id,
  decision: "accept",
});
busy.keep(await busy.see("its end", settled(3)));

const digest = NodeCrypto.createHash("sha256").update(JSON.stringify(shown)).digest("hex");
if (process.env.SHOWN) NodeFS.writeFileSync(process.env.SHOWN, JSON.stringify(shown, null, 1));
console.log(`${checks} checks passed, ending in ${digest.slice(0, 16)}`);
process.exit(0);
