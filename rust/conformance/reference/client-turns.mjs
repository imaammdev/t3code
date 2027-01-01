// Sends messages to the "Replay (dev)" provider with the clients' own code (packages/client-runtime)
// and follows the threads as a client shows them. It writes. The last line is a digest of them.
//   REFERENCE_TOKEN=<token> WORK=<empty dir> node client-turns.mjs <repo> <base-url>

import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { environmentId, open, source, threads } from "./client-session.mjs";

const Commands = await source("operations/commands.ts");
const { request } = await source("rpc/client.ts");
const { createEnvironmentCommand } = await source("state/runtime.ts");
const { createEnvironmentThreadStateAtoms } = await source("state/threads.ts");

const root = NodePath.join(NodeFS.realpathSync(process.env.WORK), "client");
NodeFS.mkdirSync(root);
NodeFS.writeFileSync(NodePath.join(root, "a.txt"), "a\n");
const git = (...args) => NodeChildProcess.execFileSync("git", args, { cwd: root });
git("init", "-q", "-b", "main");
git("add", ".");
git("-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-qm", "one");

let checks = 0;
const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  ${name}`);
};

const client = await open(process.env.REFERENCE_TOKEN, { sparseSettings: true }, await threads());
const command = (label, execute) => createEnvironmentCommand(client.atoms, { label, execute });
const run = async (name, input) => {
  const done = await client.run(command(name, Commands[name]), input);
  NodeAssert.equal(done?.failed, undefined, `${name}: ${done?.message}`);
  return done;
};
const send = command("dispatch", (input) => request("orchestration.dispatchCommand", input));
const provider = await client.until("the replay provider ready", (config) =>
  config.providers.some(
    ({ instanceId, status }) => instanceId === "devReplay" && status === "ready",
  ),
);
const replay = provider.providers.find(({ instanceId }) => instanceId === "devReplay");
check(
  "it offers what it can play",
  ["command-output", "approval", "question"].every((slug) =>
    replay.models.some((model) => model.slug === slug),
  ),
  true,
);

const projectId = "client-turns";
await run("createProject", { projectId, title: "client", workspaceRoot: root });

const states = createEnvironmentThreadStateAtoms(client.atoms);
const shown = [];
const conversation = async (name, model, runtimeMode = "full-access") => {
  const threadId = `thread:client-${name}`;
  const modelSelection = { instanceId: "devReplay", model };
  // The clients start a thread with `launchThread`: see client-launches.mjs.
  const made = await client.run(send, {
    type: "thread.create",
    commandId: `client-${name}`,
    createdBy: "user",
    creationSource: "web",
    threadId,
    projectId,
    title: "New thread",
    modelSelection,
    runtimeMode,
    interactionMode: "default",
    branch: null,
    worktreePath: null,
  });
  NodeAssert.equal(made.failed, undefined, made.message);
  const state = states.stateAtom(environmentId, threadId);
  client.registry.mount(state);
  const see = async (what, holds) => {
    for (let tries = 0; tries < 1600; tries += 1) {
      const { value } = client.registry.get(state);
      const thread = value?.data?.value;
      if (thread !== undefined && holds(thread)) {
        checks += 1;
        console.log(`ok  the client sees ${what}`);
        return thread;
      }
      await NodeTimersPromises.setTimeout(25);
    }
    throw new Error(`never saw ${what}`);
  };
  const say = (text, more = {}) =>
    run("startThreadTurn", {
      threadId,
      message: { messageId: `message:${name}:${text}`, role: "user", text, attachments: [] },
      runtimeMode,
      interactionMode: "default",
      ...more,
    });
  const done = (count) => (thread) =>
    thread.runs.length === count &&
    thread.runs.every(({ status }) => ["completed", "interrupted"].includes(status)) &&
    thread.turnItems.filter(({ type }) => type === "checkpoint").length >= count;
  const keep = (thread) =>
    shown.push({
      name,
      runs: thread.runs.map(({ ordinal, status }) => [ordinal, status]),
      messages: thread.messages.map(({ role, text, streaming }) => [role, text, streaming]),
      items: thread.turnItems.map(({ type, status, title, ordinal }) => [
        ordinal,
        type,
        status,
        title,
      ]),
      visible: thread.visibleTurnItems.length,
    });
  return { threadId, see, say, done, keep };
};

const plain = await conversation("plain", "command-output");
await plain.say("first");
await plain.see("the finished turn", plain.done(1));
await plain.say("second", { modelSelection: { instanceId: "devReplay", model: "showcase" } });
const streamed = await plain.see("the answer as it is written", (thread) =>
  thread.messages.some(({ streaming, text }) => streaming && text !== ""),
);
check("it is the second turn's", streamed.runs.length, 2);
plain.keep(await plain.see("the second turn finished", plain.done(2)));

const approval = await conversation("approval", "approval", "approval-required");
await approval.say("first");
const waiting = ({ runtimeRequests }) => runtimeRequests.find(({ status }) => status === "pending");
const asked = waiting(await approval.see("the approval it waits for", waiting));
await run("respondToThreadApproval", {
  threadId: approval.threadId,
  requestId: asked.id,
  decision: "accept",
});
approval.keep(await approval.see("the approved turn finished", approval.done(1)));

const question = await conversation("question", "question");
await question.say("first");
const open_ = await question.see("the question", waiting);
const item = open_.turnItems.find(({ type }) => type === "user_input_request");
const [{ id, options }] = item.questions;
await run("respondToThreadUserInput", {
  threadId: question.threadId,
  requestId: item.requestId,
  answers: { [id]: options[0].value ?? options[0].label },
});
question.keep(await question.see("the answered turn finished", question.done(1)));

const stopped = await conversation("stopped", "approval", "approval-required");
await stopped.say("first");
await stopped.see("what is to be stopped", waiting);
await stopped.say("second", { dispatchMode: "queue" });
await stopped.see("the message that waits", ({ runs }) => runs[1]?.status === "queued");
await run("interruptThreadTurn", { threadId: stopped.threadId });
stopped.keep(
  await stopped.see(
    "the stopped turn, and the other still waiting",
    ({ runs }) => runs[0].status === "interrupted" && runs[1].queueHeld === true,
  ),
);

const digest = NodeCrypto.createHash("sha256").update(JSON.stringify(shown)).digest("hex");
if (process.env.SHOWN) NodeFS.writeFileSync(process.env.SHOWN, JSON.stringify(shown, null, 1));
console.log(`${checks} checks passed, ending in ${digest.slice(0, 16)}`);
process.exit(0);
