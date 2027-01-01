// Starts chats with the development replay provider as the web composer does, and records the
// answers, the streams, the event log, the projections, the outbox and git's state. It writes:
// use a copy of the state. ONLY=<words> keeps the steps of some scenes.
//   REFERENCE_TOKEN=<token> [NARROW_TOKEN=…] STATE=<userdata> WORK=<empty dir> node record-launches.mjs <base-url> <out.json>

import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { narrow, push, save, unary } from "./probe.mjs";
import {
  SHELL_WEB,
  THREAD_WEB,
  all,
  command,
  follow,
  masked,
  note as noteRows,
  now,
  observer,
  only,
  quiet,
  rest,
  runs,
  say,
  scene,
  selection,
  web,
} from "./scenes.mjs";

const LAUNCH = "orchestration.launchThread";
const DATE = "2026-01-02T03:04:05Z";
const env = { ...process.env, GIT_AUTHOR_DATE: DATE, GIT_COMMITTER_DATE: DATE };
const WHO = ["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid"];
let root = "";
let project = "";
const git = (...args) => {
  const { stdout, stderr } = NodeChildProcess.spawnSync("git", args, { cwd: root, env });
  return `${stdout}${stderr}`.split("\n").filter((line) => line !== "");
};
/** What each new worktree waits for, or fails on. */
const hook = (script) => {
  const file = NodePath.join(root, ".git/hooks/post-checkout");
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, `#!/bin/sh\n${script}\n`, { mode: 0o755 });
};
const note = async (name) => {
  await noteRows(name);
  if (!NodeFS.existsSync(NodePath.join(root, ".git"))) return;
  const folders = git("worktree", "list", "--porcelain").filter((line) =>
    line.startsWith("worktree "),
  );
  push({
    name: `${name}: git`,
    transcript: masked({
      worktrees: git("worktree", "list", "--porcelain"),
      branches: git("for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"),
      bases: git("config", "--get-regexp", "merge-base"),
      files: folders.slice(1).map((line) => NodeFS.readdirSync(line.slice(9)).toSorted()),
    }),
  });
};
const create = async (name, { repository = true, scripts } = {}) => {
  root = NodePath.join(process.env.WORK, name);
  NodeFS.mkdirSync(root, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(root, "a.txt"), "a\n");
  if (repository) {
    git("init", "-q", "-b", "main");
    git("add", ".");
    git(...WHO, "commit", "-qm", "one");
    git("branch", "other");
    hook("sleep 4");
  }
  project = `launches-${name}`;
  await web.call("project", "projects.mutate", {
    type: "project.create",
    commandId: `cmd-${project}`,
    projectId: project,
    title: name,
    workspaceRoot: root,
    ...(scripts ? { scripts } : {}),
  });
};
let count = 0;
const launch = async (name, { text = "Hello there", follows = true, ...more } = {}) => {
  now.thread = more.threadId ?? `thread:launches-${name.replaceAll(" ", "-")}`;
  if (follows) {
    const setup = { threadId: now.thread, acceptProjectStage: true };
    follow(`${name}, its setup`, "subscribeWorktreeSetup", setup);
  }
  const sent = {
    commandId: `cmd-launches-${count++}`,
    creationSource: "web",
    threadId: now.thread,
    projectId: project,
    title: text,
    generateTitle: true,
    modelSelection: selection("command-output"),
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
    initialMessage: { messageId: `message:${now.thread}:first`, text, attachments: [] },
    ...more,
  };
  const answer = (await web.call(name, LAUNCH, sent)).transcript[1].frame.exit;
  const shown = masked(answer);
  // How far the preparation is when the answer is read differs from run to run.
  if (shown._tag === "Success") {
    const { projection, ...kept } = shown.value;
    shown.value = { ...kept, keys: Object.keys(projection), thread: projection.thread };
    shown.value.messages = projection.messages;
  }
  push({ name: `${name}: answer`, transcript: [shown] });
  return answer;
};
const followThread = (name) => {
  const tag = "orchestration.subscribeThread";
  follow(`${name}, no flags`, tag, { threadId: now.thread });
  follow(`${name}, as the web client asks`, tag, { threadId: now.thread, ...THREAD_WEB });
};
const worktree = (more = {}) => ({ type: "worktree", baseRef: "main", ...more });
const last = () => runs(now.thread).at(-1);
const settled = async (name) => {
  await rest(now.thread);
  await quiet(1000);
  await note(name);
};

await web.call("settings", "server.updateSettings", {
  patch: { textGenerationModelSelection: selection("nothing") },
});
follow("shell, no flags", "orchestration.subscribeShell", {});
follow("shell, as the web client asks", "orchestration.subscribeShell", SHELL_WEB);
await quiet(1500);

await scene("root", async (name) => {
  await create(name);
  const first = `cmd-launches-${count}`;
  await launch(name);
  await settled("a chat in the checkout");
  followThread(name);
  await quiet(700);
  await say("second");
  await settled("its second turn");
  await launch("the same launch", { commandId: first, threadId: now.thread, follows: false });
  await launch("a taken thread", { threadId: now.thread, follows: false });
  await note("launches that start nothing");
});
await scene("branch", async (name) => {
  await create(name);
  await launch(name, { workspaceStrategy: { type: "root", branch: "other" } });
  await settled("a chat on a named branch");
});
await scene("worktree", async (name) => {
  await create(name);
  await launch(name, { workspaceStrategy: worktree() });
  followThread(name);
  await note("the worktree is being made");
  await settled("a chat in a new worktree");
});
await scene("named", async (name) => {
  await create(name);
  await launch(name, {
    generateTitle: false,
    workspaceStrategy: worktree({ branch: "feature/one" }),
  });
  followThread(name);
  await settled("a worktree for a named branch");
  const [, line] = git("worktree", "list", "--porcelain").filter((text) =>
    text.startsWith("worktree "),
  );
  const shared = { type: "existing_worktree", worktreePath: line?.slice(9) ?? "/nothing" };
  await launch("shared", { workspaceStrategy: { ...shared, branch: "feature/one" } });
  await settled("another chat in that worktree");
  const taken = worktree({ branch: "feature/one" });
  await launch("a taken branch", { workspaceStrategy: taken, follows: false });
  await note("a branch that is taken");
});
await scene("plain", async (name) => {
  await create(name, { repository: false });
  await launch(name, { workspaceStrategy: worktree() });
  await settled("a worktree of a folder without a repository");
});
await scene("scratch", async (name) => {
  await create(name);
  const made = (await web.call("scratch", "projects.ensureScratch", {})).transcript[1].frame;
  project = made.exit.value.projectId;
  await launch(name, { text: "What is a monad?" });
  followThread(name);
  await settled("a chat without a project");
  await launch("scratch worktree", { workspaceStrategy: worktree() });
  await settled("a worktree asked for without a project");
});
await scene("refused", async (name) => {
  await create(name);
  const strategies = {
    "no base": { type: "worktree" },
    "an unknown base": worktree({ baseRef: "nothing" }),
    "a taken branch": worktree({ branch: "other" }),
    "a nested branch": worktree({ branch: "other/one" }),
    "a folder that is not there": { type: "existing_worktree", worktreePath: "/nothing/here" },
  };
  for (const [what, workspaceStrategy] of Object.entries(strategies)) {
    await launch(what, { workspaceStrategy, follows: false });
    await settled(`refused for ${what}`);
  }
  await launch("a model of no provider", {
    modelSelection: { instanceId: "nothing", model: "m" },
    follows: false,
  });
  await note("refused for its provider");
  await launch("reuse of no thread", { reuseExistingThread: true, follows: false });
  await note("refused for its thread");
  project = "nothing";
  await launch("no project", { follows: false });
  await note("refused for its project");
});
await scene("failing", async (name) => {
  await create(name);
  hook("echo broken >&2; exit 1");
  await launch(name, { workspaceStrategy: worktree() });
  followThread(name);
  await settled("the worktree cannot be made");
  await say("second");
  await settled("a message after that");
  hook("sleep 1");
  await command("prepared-run.retry", { runId: runs(now.thread)[0].id });
  await settled("prepared again");
});
await scene("cancelled", async (name) => {
  await create(name);
  await launch(name, { workspaceStrategy: worktree() });
  followThread(name);
  await note("before it is cancelled");
  const answer = await web.call("cancel", "worktreeSetup.cancel", { threadId: now.thread });
  push({ name: "cancel: answer", transcript: masked([answer.transcript[1].frame.exit]) });
  await settled("the setup is cancelled");
});
await scene("interrupted", async (name) => {
  await create(name);
  await launch(name, { workspaceStrategy: worktree() });
  followThread(name);
  await note("before it is interrupted");
  await command("run.interrupt", { runId: last().id });
  await settled("interrupted while it prepares");
  hook("sleep 1");
  await command("prepared-run.retry", { runId: runs(now.thread)[0].id });
  await settled("prepared after the stop");
});
await scene("queued", async (name) => {
  await create(name);
  await launch(name, { workspaceStrategy: worktree() });
  followThread(name);
  await quiet(700);
  await say("second", undefined, { deliveryIntent: "auto" });
  await note("a message waits for the worktree");
  await settled("both are answered");
});
const empty = (name) => {
  now.thread = `thread:launches-${name}`;
  return command("thread.create", {
    createdBy: "user",
    creationSource: "web",
    projectId: project,
    title: "New thread",
    modelSelection: selection("command-output"),
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
  });
};
await scene("deferred", async (name) => {
  await create(name);
  await empty(name);
  followThread(name);
  const later = { type: "defer_start", workspaceStrategy: { type: "root" } };
  await say("first", undefined, { dispatchMode: later });
  await note("a deferred turn");
  await command("prepared-run.progress", { runId: last().id, phase: "worktree" });
  await command("prepared-run.progress", { runId: last().id, phase: "setup" });
  await note("its preparation goes on");
  await command("prepared-run.release", { runId: last().id });
  await settled("it is released");
  await command("prepared-run.release", { runId: last().id });
  await command("prepared-run.progress", { runId: "nothing", phase: "setup" });
  await command("prepared-run.retry", { runId: last().id });
  await note("what is not being prepared");
  await say("second", undefined, { dispatchMode: later });
  await say("third");
  await note("a message behind a deferred one");
  const failure = { class: "validation_error", message: "No room.", code: null, retryable: false };
  await command("prepared-run.fail", { runId: runs(now.thread)[1].id, failure });
  await settled("its preparation failed");
  await command("prepared-run.retry", { runId: runs(now.thread)[1].id });
  await settled("prepared once more");
});
await scene("reused", async (name) => {
  await create(name);
  await empty(name);
  followThread(name);
  const thread = now.thread;
  await launch(name, {
    threadId: thread,
    reuseExistingThread: true,
    workspaceStrategy: worktree(),
  });
  await settled("a thread that was there takes the launch");
  await launch("reused again", { threadId: thread, reuseExistingThread: true, follows: false });
  await note("a thread with messages takes no launch");
});
// The Rust server starts no terminals, so it must refuse this one.
if (only?.includes("script"))
  await scene("script", async (name) => {
    const setup = { id: "s", name: "S", command: "true", icon: "play", runOnWorktreeCreate: true };
    await create(name, { scripts: [setup] });
    await launch(name, { workspaceStrategy: worktree() });
    await settled("a project with a setup script");
  });
// Leaves runs that are being prepared, for a look at what the next start of the server makes of them.
for (const [name, workspaceStrategy] of [
  ["left", undefined],
  ["left-root", { type: "root", branch: "main" }],
  ["left-worktree", worktree()],
])
  if (only?.includes("left"))
    await scene(name, async () => {
      await create(name);
      await empty(name);
      await say("first", undefined, { dispatchMode: { type: "defer_start", workspaceStrategy } });
      await say("second");
      await note("left to the next start");
    });
if (narrow && !only) {
  const message = (text) => ({ messageId: "m", text, attachments: [] });
  const base = {
    commandId: "cmd-narrow",
    projectId: "p",
    title: "t",
    modelSelection: selection("m"),
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
  };
  const wide = process.env.OPERATE_TOKEN;
  for (const [who, tag, payload, bearer] of [
    ["reading terminals", LAUNCH, { ...base, initialMessage: message("no") }, narrow],
    ["reading terminals", "worktreeSetup.cancel", { threadId: "t" }, narrow],
    ["operating", LAUNCH, { ...base, initialMessage: message("/logout") }, wide],
  ])
    if (bearer) push(await unary(`only ${who}: ${tag}`, tag, payload, bearer));
}
push({
  name: "threads",
  transcript: masked(
    all(`SELECT thread_id, payload_json FROM orchestration_v2_projection_threads
      WHERE thread_id LIKE 'thread:launches%' ORDER BY thread_id`),
  ),
});
web.close();
observer.close();
save(1);
process.exit(0);
