// Fills a running ORIGINAL server with projects and threads through its own RPC, so a recording
// has real rows. Needs the free `devReplay` provider; run it only against isolated state.
//   REFERENCE_TOKEN=<bearer token> node seed.mjs http://127.0.0.1:13773 <workspaces-dir>

import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const [baseUrl, workspaces] = process.argv.slice(2);
const token = process.env.REFERENCE_TOKEN?.trim();
if (!baseUrl || !workspaces || !token) {
  console.error("usage: REFERENCE_TOKEN=... node seed.mjs <base-url> <workspaces-dir>");
  process.exit(2);
}

const response = await fetch(`${baseUrl}/api/auth/websocket-ticket`, {
  method: "POST",
  headers: { authorization: `Bearer ${token}` },
});
const { ticket } = await response.json();
const socketUrl = `${baseUrl.replace(/^http/, "ws")}/ws?orchestrationProtocol=2`;
const ws = new WebSocket(`${socketUrl}&wsTicket=${encodeURIComponent(ticket)}`);
await new Promise((resolve, reject) => {
  ws.addEventListener("open", resolve);
  ws.addEventListener("error", reject);
});
const waiting = new Map();
ws.addEventListener("message", (event) => {
  for (const message of [JSON.parse(event.data)].flat()) {
    if (message._tag === "Exit") waiting.get(message.requestId)?.(message.exit);
  }
});
let nextId = 1;
const call = async (tag, payload) => {
  const id = String(nextId++);
  const exit = await new Promise((resolve) => {
    waiting.set(id, resolve);
    ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
  });
  if (exit._tag !== "Success") console.log(`${tag} ${payload.type ?? ""}: ${JSON.stringify(exit)}`);
  return exit.value;
};
const uuid = () => NodeCrypto.randomUUID();
const command = (type, fields) =>
  call("orchestration.dispatchCommand", { type, commandId: `command:${uuid()}`, ...fields });
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const project = async (title, extra = {}) => {
  const workspaceRoot = NodePath.join(NodePath.resolve(workspaces), title);
  NodeFS.mkdirSync(workspaceRoot, { recursive: true });
  const projectId = uuid();
  await call("projects.mutate", {
    type: "project.create",
    commandId: `command:${uuid()}`,
    projectId,
    title,
    workspaceRoot,
    ...extra,
  });
  return projectId;
};
const thread = async (projectId, title, fields = {}) => {
  const threadId = `thread:${uuid()}`;
  await command("thread.create", {
    createdBy: "user",
    creationSource: "web",
    threadId,
    projectId,
    title,
    modelSelection: { instanceId: "devReplay", model: "multi-turn" },
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    ...fields,
  });
  return threadId;
};
const launch = async (projectId, title, model, runtimeMode = "full-access") => {
  const launched = await call("orchestration.launchThread", {
    commandId: `command:${uuid()}`,
    projectId,
    title,
    modelSelection: { instanceId: "devReplay", model },
    runtimeMode,
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
    initialMessage: { text: `Replay ${model}`, attachments: [] },
  });
  return launched?.threadId;
};

const alpha = await project("alpha", {
  defaultModelSelection: { instanceId: "devReplay", model: "multi-turn" },
  scripts: [
    { id: "test", name: "Test", command: "true", icon: "test", runOnWorktreeCreate: false },
  ],
});
const beta = await project("beta");

await thread(alpha, "Never started");
const pinned = await thread(alpha, "Pinned", { branch: "feature/pinned" });
await command("thread.pin", { threadId: pinned, orderKey: "a0" });
const snoozed = await thread(beta, "Snoozed", { runtimeMode: "approval-required" });
await command("thread.snooze", {
  threadId: snoozed,
  snoozedUntil: new Date(Date.now() + 7 * 86_400_000).toISOString(),
});
await command("thread.archive", { threadId: await thread(beta, "Archived") });
// More than the 25 newest a trimmed snapshot keeps.
for (let index = 0; index < 30; index += 1) {
  const threadId = await thread(index % 2 ? alpha : beta, `Settled ${index}`);
  await command("thread.settle", { threadId });
  if (index === 1) await command("thread.pin", { threadId });
}
const finished = await launch(alpha, "Finished", "multi-turn");
await launch(alpha, "Command output", "command-output");
await launch(beta, "Plan", "todo-list");
await pause(20_000);
if (finished) {
  const forked = (title, extra) =>
    command("thread.fork", {
      createdBy: "user",
      creationSource: "web",
      sourceThreadId: finished,
      targetThreadId: `thread:${uuid()}`,
      sourcePoint: { type: "latest_stable" },
      title,
      ...extra,
    });
  await forked("Forked");
  await forked("Side chat", { sideChat: true });
}
await launch(alpha, "Wants approval", "approval", "approval-required");
await launch(beta, "Asks a question", "question");
const stopped = await launch(beta, "Stopped", "bench-stream");
await pause(8000);
// A stream left running would change the rows under the recording.
const live = await call("orchestration.getThreadProjection", {
  threadId: stopped,
  fields: ["runs"],
});
await command("run.interrupt", { threadId: stopped, runId: live.runs.at(-1).id });
await pause(3000);
ws.close();
console.log("seeded");
