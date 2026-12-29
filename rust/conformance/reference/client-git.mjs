// Drives the clients' own git commands (packages/client-runtime) on repositories it builds, while a
// second session watches. It writes. The last line is a digest of what the repositories hold.
//   REFERENCE_TOKEN=<token> WORK=<empty dir> node client-git.mjs <repo> <base-url>

import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { environmentId, open, source } from "./client-session.mjs";
import { build, stateOf } from "./git-fixtures.mjs";

const { createVcsEnvironmentAtoms, createVcsActionManager } = await source("state/vcs.ts");
const { createProjectEnvironmentAtoms } = await source("state/projectCommands.ts");
const work = NodeFS.realpathSync(process.env.WORK);
const { at } = build(work);
const cwd = at("repos/act");

let checks = 0;
const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  ${name}`);
};

const client = await open(process.env.REFERENCE_TOKEN, { sparseSettings: true });
const watcher = await open(process.env.REFERENCE_TOKEN, {});
const vcs = createVcsEnvironmentAtoms(client.atoms);
const actions = createVcsActionManager(client.atoms);
const projects = createProjectEnvironmentAtoms(client.atoms);
const saved = await client.run(projects.writeFile, {
  cwd,
  relativePath: "refused.txt",
  contents: "x\n",
});
check("a folder of no project cannot be written", typeof saved.failed, "string");

const status = createVcsEnvironmentAtoms(watcher.atoms).status({
  environmentId,
  input: { cwd, omitWorkingTreeFiles: false },
});
watcher.registry.mount(status);
const see = async (name, holds) => {
  for (let tries = 0; tries < 800; tries += 1) {
    const seen = watcher.registry.get(status);
    if (seen._tag === "Success" && holds(seen.value)) {
      checks += 1;
      console.log(`ok  the watcher sees ${name}`);
      return seen.value;
    }
    await NodeTimersPromises.setTimeout(25);
  }
  throw new Error(`never saw ${name}: ${JSON.stringify(watcher.registry.get(status))}`);
};
await see("the branch", (now) => now.refName === "main" && now.hasUpstream);

const run = (command, input) => client.run(command, { cwd, ...input });
const refs = async () => (await run(vcs.readRefs, { limit: 100 })).refs.map(({ name }) => name);
check("the branches", (await refs()).includes("main"), true);
check("a branch is made", (await run(vcs.createRef, { refName: "made" })).refName, "made");
check("and listed", (await refs()).includes("made"), true);
check("and checked out", (await run(vcs.switchRef, { refName: "made" })).refName, "made");
await see("the new branch", (now) => now.refName === "made");
check(
  "a missing one is not",
  (await run(vcs.switchRef, { refName: "nowhere" })).failed,
  "GitCommandError",
);

NodeFS.writeFileSync(NodePath.join(cwd, "one.txt"), "client\n");
await see("a changed file", (now) => now.workingTree.files.some(({ path }) => path === "one.txt"));
const act = async (action, more = {}) => {
  const told = [];
  const command = actions.runStackedAction({ environmentId, cwd });
  const onProgress = (event) => told.push(event.kind);
  const input = { actionId: `client-${checks}`, action, onProgress, ...more };
  const { runAtomCommand } = await source("state/runtime.ts");
  const result = await runAtomCommand(client.registry, command, input, { reportFailure: false });
  return { told, result };
};
const both = await act("commit_push", { commitMessage: "From a client" });
check("commit and push", both.result.value?.push.status, "pushed");
check("told step by step", both.told, [
  "action_started",
  "phase_started",
  "hook_output",
  "hook_output",
  "phase_started",
  "action_finished",
]);
check("what to do next", both.result.value.toast.cta.label, "Create change request");
await see("no changes", (now) => !now.hasWorkingTreeChanges && now.aheadCount === 0);
const again = await act("push");
check("nothing more to push", again.result.value?.push.status, "skipped_up_to_date");

const { worktree } = await run(vcs.createWorktree, {
  refName: "main",
  newRefName: "beside",
  path: null,
});
check("a worktree is made", NodeFS.existsSync(NodePath.join(worktree.path, "one.txt")), true);
check("and removed", (await run(vcs.removeWorktree, { path: worktree.path }))?.failed, undefined);
check("from the disk", NodeFS.existsSync(worktree.path), false);
check("a pull", (await run(vcs.pull, {})).status, "skipped_up_to_date");
check(
  "the status is read again",
  (await run(vcs.refreshStatus, { localOnly: true })).refName,
  "made",
);
const plain = at("repos/plain");
await client.run(vcs.init, { cwd: plain });
check("a folder becomes a repository", NodeFS.existsSync(NodePath.join(plain, ".git")), true);

const states = ["repos/act", "remotes/act.git", "repos/plain"].map((name) => stateOf(at(name)));
const digest = NodeCrypto.createHash("sha256")
  .update(JSON.stringify(states).replaceAll(work, "<work>"))
  .digest("hex");
console.log(`${checks} checks passed, ending in ${digest.slice(0, 16)}`);
process.exit(0);
