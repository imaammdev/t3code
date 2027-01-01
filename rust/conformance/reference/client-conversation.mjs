// Threads as the clients' own code (packages/client-runtime) runs and shows them, for the harnesses
// that hold conversations. `conversations` makes a project and gives a function that starts one.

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
export const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  ${name}`);
};

/** Waits for a provider and makes the project the conversations are in. */
export const conversations = async (instanceId, projectId) => {
  const client = await open(process.env.REFERENCE_TOKEN, { sparseSettings: true }, await threads());
  const command = (label, execute) => createEnvironmentCommand(client.atoms, { label, execute });
  const run = async (name, input) => {
    const done = await client.run(command(name, Commands[name]), input);
    NodeAssert.equal(done?.failed, undefined, `${name}: ${done?.message}`);
    return done;
  };
  const send = command("dispatch", (input) => request("orchestration.dispatchCommand", input));
  const config = await client.until(`${instanceId} ready`, (config) =>
    config.providers.some(
      (provider) => provider.instanceId === instanceId && provider.status === "ready",
    ),
  );
  const provider = config.providers.find((provider) => provider.instanceId === instanceId);
  await run("createProject", { projectId, title: "client", workspaceRoot: root });

  const states = createEnvironmentThreadStateAtoms(client.atoms);
  const conversation = async (name, model, runtimeMode = "full-access") => {
    const threadId = `thread:client-${name}`;
    const modelSelection = { instanceId, model };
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

  return { conversation, provider, run };
};

const shown = [];
export const waiting = ({ runtimeRequests }) =>
  runtimeRequests.find(({ status }) => status === "pending");

/** Prints a digest of what was kept of the conversations, and ends. */
export const finish = () => {
  const digest = NodeCrypto.createHash("sha256").update(JSON.stringify(shown)).digest("hex");
  if (process.env.SHOWN) NodeFS.writeFileSync(process.env.SHOWN, JSON.stringify(shown, null, 1));
  console.log(`${checks} checks passed, ending in ${digest.slice(0, 16)}`);
  process.exit(0);
};
