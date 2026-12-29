// Asks everything that needs only git and the file system, on repositories it builds, and records
// the answers, what followers are sent and what each change leaves in the repositories. It writes.
//   REFERENCE_TOKEN=<token> HOME_DIR=<home> WORK=<empty dir> node record-git.mjs <base-url> <out.json>

import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

import { build, commit, git, stateOf, turns } from "./git-fixtures.mjs";
import { connect, narrow, push, save } from "./probe.mjs";

const work = NodeFS.realpathSync(process.env.WORK);
const home = NodeFS.realpathSync(process.env.HOME_DIR);
const { at, seed } = build(work);
const main = at("repos/main");

const started = Date.now();
const steady = (value, key = "") => {
  if (Array.isArray(value)) return value.map((item) => steady(item));
  if (value !== null && typeof value === "object")
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, steady(v, k)]));
  // Made with a key of its own by each server.
  if (key === "completionToken") return "<token>";
  // A counter of its own in each server, which only tells that something moved.
  if (key === "refsRevision") return "<revision>";
  if (key === "durationMs" && value !== null) return "<time>";
  if (key === "modifiedAt" || key === "generatedAt") return "<time>";
  if (typeof value === "number" && value >= started - 60_000 && value <= Date.now() + 1000)
    return "<time>";
  if (typeof value !== "string") return value;
  if (key === "projectId" && /^[0-9a-f]{8}-[0-9a-f-]{27}$/.test(value)) return "<id>";
  return value
    .replaceAll(work, "<work>")
    .replaceAll(home, "<home>")
    .replace(/^\d{4}-\d\d-\d\dT[\d:.]+Z$/, (at) =>
      Date.parse(at) > started - 60_000 ? "<time>" : at,
    )
    .replaceAll(/index [0-9a-f]{7,40}\.\./g, "index <id>..");
};

const connection = await connect();
const watcher = await connect();
const denied = narrow ? await connect(narrow) : null;
const followers = [];
const follow = (name, tag, payload) => {
  const probe = watcher.subscribe(`follow ${name}`, tag, payload);
  followers.push(probe);
  return probe;
};
const settle = async (quiet = 900) => {
  const from = Date.now();
  while (Date.now() - from < 10_000) {
    const last = Math.max(from, ...followers.map(({ heardAt }) => heardAt));
    if (Date.now() - last >= quiet) return;
    await NodeTimersPromises.setTimeout(25);
  }
};
const ask = async (name, tag, payload, on = connection) => {
  const probe = await on.call(`${tag}: ${name}`, tag, payload);
  push(steady(probe));
  return probe.transcript[1].frame.exit;
};
// A change, what followers heard of it and what it left behind.
const change = async (name, tag, payload, ...repositories) => {
  const exit = await ask(name, tag, payload);
  await settle();
  for (const repository of repositories)
    push(
      steady({
        name: `state after ${tag}: ${name}: ${repository}`,
        status: 0,
        headers: {},
        body: stateOf(at(repository)),
      }),
    );
  return exit;
};

let count = 0;
const project = (id, folder, more = {}) =>
  ask(`create ${id}`, "projects.mutate", {
    type: "project.create",
    commandId: `git-${count++}`,
    projectId: id,
    title: id,
    workspaceRoot: folder,
    ...more,
  });
const FOLDERS = [
  "main",
  "topic",
  "empty",
  "plain",
  "detached",
  "conflict",
  "parent",
  "large",
  "odd",
];
for (const name of FOLDERS) await project(`git-${name}`, at(`repos/${name}`));
await project("git-side", at("repos/main-side"));
await project("git-missing", at("repos/missing"));

// Reading.
const cwds = Object.fromEntries(FOLDERS.map((name) => [name, at(`repos/${name}`)]));
cwds.subfolder = at("repos/main/src");
cwds.worktree = at("repos/main-side");
cwds.submodule = at("repos/parent/sub");
cwds.bare = at("remotes/main.git");
cwds.missing = at("repos/missing");
cwds.file = at("repos/main/a.txt");
for (const [name, cwd] of Object.entries(cwds)) {
  await ask(name, "vcs.listRefs", { cwd });
  await ask(`${name} local`, "vcs.refreshStatus", { cwd, localOnly: true });
  await ask(name, "vcs.refreshStatus", { cwd });
  await ask(name, "review.getBranchCommits", { cwd });
  await ask(name, "review.getDiffPreview", { cwd });
  await ask(`${name} names`, "review.getDiffPreview", { cwd, metadataOnly: true });
  await ask(name, "workspace.taskFolder", { worktreePath: cwd });
  await ask(name, "filesystem.browse", { partialPath: `${cwd}/` });
  await ask(name, "projects.listEntries", { cwd, directoryPath: "" });
  await ask(name, "orchestration.getWorktreeThreadIds", { worktreePath: cwd });
}
for (const name of [...FOLDERS, "side", "missing", "unknown"])
  await ask(name, "workspace.listFolders", { projectId: `git-${name}` });
for (const [name, more] of Object.entries({
  search: { query: "feature" },
  "no match": { query: "zzz" },
  "two at a time": { limit: 2 },
  "next two": { limit: 2, cursor: 2 },
  local: { refKind: "local" },
  remote: { refKind: "remote" },
  "with remotes": { includeMatchingRemoteRefs: true },
}))
  await ask(name, "vcs.listRefs", { cwd: main, ...more });
for (const omitResult of [true, false])
  await ask(`omitted ${omitResult}`, "vcs.refreshStatus", {
    cwd: main,
    localOnly: true,
    omitResult,
  });
await ask("main", "vcs.refreshBranch", { cwd: main });

const topic = at("repos/topic");
for (const [name, payload] of Object.entries({
  "one kind": { cwd: main, sourceKind: "working-tree" },
  "branch kind": { cwd: topic, sourceKind: "branch-range" },
  "tracked only": { cwd: main, trackedOnly: true },
  "no space": { cwd: main, ignoreWhitespace: true },
  "named base": { cwd: topic, baseRef: "main" },
  "remote base": { cwd: topic, baseRef: "origin/main" },
  "unknown base": { cwd: topic, baseRef: "nowhere" },
  "not known": { cwd: work },
  file: {
    cwd: main,
    file: { path: "a.txt", previousPath: null, sourceKind: "working-tree", changeType: "change" },
  },
  "new file": {
    cwd: main,
    file: { path: "new.txt", previousPath: null, sourceKind: "working-tree", changeType: "new" },
  },
  "renamed file": {
    cwd: main,
    file: { path: "renamed.txt", previousPath: "b.txt", sourceKind: "working-tree" },
  },
  "large file": {
    cwd: at("repos/large"),
    file: { path: "large.txt", previousPath: null, sourceKind: "working-tree" },
  },
  disagreeing: {
    cwd: main,
    sourceKind: "branch-range",
    file: { path: "a.txt", previousPath: null, sourceKind: "working-tree" },
  },
  "several files": {
    cwd: main,
    files: [
      { path: "a.txt", previousPath: null, sourceKind: "working-tree", changeType: "change" },
      { path: "new.txt", previousPath: null, sourceKind: "working-tree", changeType: "new" },
      {
        path: "renamed.txt",
        previousPath: "b.txt",
        sourceKind: "working-tree",
        changeType: "rename-pure",
      },
      { path: "nothing.txt", previousPath: null, sourceKind: "working-tree", changeType: "change" },
    ],
  },
}))
  await ask(name, "review.getDiffPreview", payload);
const topicHead = git(topic, ["rev-parse", "HEAD"]).trim();
const topicParent = git(topic, ["rev-parse", "HEAD~1"]).trim();
const first = git(topic, ["rev-list", "--max-parents=0", "HEAD"]).trim();
for (const [name, commitSha] of Object.entries({
  head: topicHead,
  root: first,
  short: topicHead.slice(0, 8),
  gone: "0".repeat(40),
}))
  await ask(`commit ${name}`, "review.getDiffPreview", { cwd: topic, commitSha });
await ask("commit names", "review.getDiffPreview", {
  cwd: topic,
  commitSha: topicHead,
  metadataOnly: true,
});
await ask("base", "review.getBranchCommits", { cwd: topic, baseRef: "origin/main" });
const contents = (name, cwd, more) =>
  ask(name, "review.getDiffFileContents", {
    cwd,
    sourceKind: "working-tree",
    changeType: "change",
    baseRef: "HEAD",
    headRef: null,
    oldPath: "a.txt",
    newPath: "a.txt",
    ...more,
  });
await contents("changed", main, {});
await contents("new", main, { changeType: "new", newPath: "new.txt" });
await contents("deleted", main, { changeType: "deleted", oldPath: "gone.txt" });
await contents("binary", main, { oldPath: "picture.png", newPath: "picture.png" });
await contents("outside", main, { changeType: "new", newPath: "../plain/p.txt" });
await contents("through a link", main, { changeType: "new", newPath: "outside/main.git/HEAD" });
await contents("missing", main, { changeType: "new", newPath: "none.txt" });
await contents("a folder", main, { changeType: "new", newPath: "src" });
await contents("too large", at("repos/large"), { changeType: "deleted", oldPath: "none.txt" });
await contents("branch", topic, {
  sourceKind: "branch-range",
  baseRef: "origin/main",
  oldPath: "src/one.ts",
  newPath: "src/one.ts",
});
await contents("commit", topic, {
  sourceKind: "commit",
  baseRef: topicParent,
  headRef: topicHead,
  oldPath: "topic.txt",
  newPath: "topic.txt",
});
await contents("another commit", topic, {
  sourceKind: "commit",
  baseRef: topicHead,
  headRef: topicHead,
  oldPath: "topic.txt",
  newPath: "topic.txt",
});
await contents("not a repository", at("repos/plain"), {});

for (const [name, payload] of Object.entries({
  prefix: { partialPath: at("repos/m") },
  relative: { partialPath: "./src/", cwd: main },
  "relative without a folder": { partialPath: "./src/" },
  "a missing folder": { partialPath: at("none/x") },
  hidden: { partialPath: at("repos/plain/.") },
}))
  await ask(name, "filesystem.browse", payload);
const paths = {
  file: at("repos/main/a.txt"),
  folder: main,
  link: at("repos/main/outside"),
  missing: at("none"),
  private: NodePath.join(home, "userdata/statev2.sqlite"),
};
for (const [name, path] of Object.entries(paths))
  await ask(name, "filesystem.getMetadata", { paths: [path] });
await ask("several", "filesystem.getMetadata", { paths: Object.values(paths) });
for (const [name, directoryPath] of Object.entries({
  folder: "src",
  ignored: "ignored",
  missing: "none",
  outside: "../plain",
  "through a link": "outside",
  "a file": "a.txt",
}))
  await ask(name, "projects.listEntries", { cwd: main, directoryPath });
await ask("main", "projects.listIgnoredFiles", { cwd: main });
await ask("plain", "projects.listIgnoredFiles", { cwd: at("repos/plain") });
await ask("repos", "workspace.scanFolders", { workspaceRoot: at("repos") });
await ask("missing", "workspace.scanFolders", { workspaceRoot: at("none") });

// Followers, then changes made here and outside.
follow("main", "subscribeVcsStatus", { cwd: main });
await settle(2500);
follow("main without files", "subscribeVcsStatus", { cwd: main, omitWorkingTreeFiles: true });
follow("main without its remote", "subscribeVcsStatus", { cwd: main, includeRemote: false });
follow("topic", "subscribeVcsStatus", { cwd: topic });
follow("empty", "subscribeVcsStatus", { cwd: at("repos/empty") });
follow("plain", "subscribeVcsStatus", { cwd: at("repos/plain") });
follow("missing", "subscribeVcsStatus", { cwd: at("repos/missing") });
follow("branch of main", "subscribeVcsBranch", { cwd: main });
follow("branch of plain", "subscribeVcsBranch", { cwd: at("repos/plain") });
await settle(2500);

const save_ = (name, relativePath, more = {}, cwd = main) =>
  change(
    name,
    "projects.writeFile",
    { cwd, relativePath, contents: "saved\n", ...more },
    "repos/main",
  );
const saved = await save_("new", "saved/deep.txt");
await save_("again", "saved/deep.txt", { contents: "again\n" });
await save_("outside", "../out.txt");
await save_("through a link", "outside/out.txt");
await save_("absolute", at("repos/out.txt"));
await save_("folder", "src");
await save_("stale", "saved/deep.txt", { expectedRevision: "0".repeat(64) });
if (saved.value?.revision)
  await save_("old revision", "saved/deep.txt", { expectedRevision: saved.value.revision });

const ref = (name, more, repository = "main") =>
  change(name, "vcs.createRef", { cwd: at(`repos/${repository}`), ...more }, `repos/${repository}`);
await ref("branch", { refName: "made" });
await ref("taken", { refName: "made" });
await ref("bad name", { refName: "bad..name" });
await ref("option", { refName: "--force" });
await ref("and switch", { refName: "made-too", switchRef: true });
await ref("in no repository", { refName: "x" }, "plain");
await ref("without a commit", { refName: "x" }, "empty");
const to = (name, refName, repository = "main") =>
  change(name, "vcs.switchRef", { cwd: at(`repos/${repository}`), refName }, `repos/${repository}`);
await to("back", "main");
await to("missing", "nowhere");
await to("changes in the way", "10-x");
await to("used by a worktree", "side");
await to("a remote branch", "origin/only-remote", "topic");
await to("a remote branch again", "origin/feature/shared", "topic");
await to("topic", "topic", "topic");
await to("a tag", "v1", "topic");
await to("topic back", "topic", "topic");
await to("in conflict", "other", "conflict");
await to("from detached", "main", "detached");

await change("no upstream", "vcs.pull", { cwd: topic }, "repos/topic");
await change("diverged", "vcs.pull", { cwd: main }, "repos/main");
await to("to pull", "main", "topic");
await change("behind", "vcs.pull", { cwd: topic }, "repos/topic");
await change("up to date", "vcs.pull", { cwd: topic }, "repos/topic");
await change("detached", "vcs.pull", { cwd: at("repos/parent/sub") }, "repos/parent/sub");
await change("no repository", "vcs.pull", { cwd: at("repos/plain") });

const worktree = (name, more, repository = "main") =>
  change(
    name,
    "vcs.createWorktree",
    { cwd: at(`repos/${repository}`), ...more },
    `repos/${repository}`,
  );
const made = await worktree("new branch", { refName: "main", newRefName: "wt/one", path: null });
await worktree("with a base", {
  refName: "main",
  newRefName: "wt/two",
  baseRefName: "main",
  path: null,
});
await worktree("existing branch", { refName: "9-x", path: null });
await worktree("used branch", { refName: "side", path: null });
await worktree("own path", { refName: "main", newRefName: "wt/three", path: at("repos/three") });
await worktree("taken path", { refName: "main", newRefName: "wt/four", path: at("repos/three") });
await worktree("missing base", { refName: "nowhere", newRefName: "wt/five", path: null });
await worktree("remote branch", {
  refName: "origin/only-remote",
  newRefName: "wt/six",
  path: null,
});
await worktree("with submodules", { refName: "main", newRefName: "wt/sub", path: null }, "parent");
await worktree("no repository", { refName: "main", newRefName: "x", path: null }, "plain");
await worktree("no commit", { refName: "main", newRefName: "x", path: null }, "empty");
const remove = (name, path, more = {}) =>
  change(name, "vcs.removeWorktree", { cwd: main, path, ...more }, "repos/main");
await remove("used by a project", at("repos/main-side"));
if (made.value?.worktree) {
  NodeFS.writeFileSync(NodePath.join(made.value.worktree.path, "extra.txt"), "x\n");
  await remove("with a new file", made.value.worktree.path);
  await remove("forced", made.value.worktree.path, { force: true });
  await remove("gone", made.value.worktree.path);
}
await remove("clean", at("repos/three"));
await remove("not a worktree", at("repos/plain"));

await change("new", "vcs.init", { cwd: at("repos/plain"), kind: "git" }, "repos/plain");
await change("again", "vcs.init", { cwd: at("repos/plain") }, "repos/plain");
await change("no kind", "vcs.init", { cwd: at("repos/plain"), kind: "unknown" });
await change("other kind", "vcs.init", { cwd: at("repos/plain"), kind: "jj" });
await change("missing", "vcs.init", { cwd: at("repos/none"), kind: "git" });

// Commits and pushes, told step by step.
let acts = 0;
const act = async (name, repository, action, more = {}, files = {}) => {
  const cwd = at(`repos/${repository}`);
  for (const [file, content] of Object.entries(files))
    NodeFS.writeFileSync(NodePath.join(cwd, file), content);
  const payload = { actionId: `act-${acts++}`, cwd, action, ...more };
  const probe = watcher.subscribe(`git.runStackedAction: ${name}`, "git.runStackedAction", payload);
  for (let waited = 0; probe.exit === null && waited < 20_000; waited += 25)
    await NodeTimersPromises.setTimeout(25);
  const { heardAt: _at, ...kept } = probe;
  push(steady(kept));
  await settle();
  for (const path of [`repos/${repository}`, `remotes/${repository}.git`])
    push(
      steady({
        name: `state after git.runStackedAction: ${name}: ${path}`,
        status: 0,
        headers: {},
        body: stateOf(at(path)),
      }),
    );
};
const said = (commitMessage, more = {}) => ({ commitMessage, ...more });
follow("act", "subscribeVcsStatus", { cwd: at("repos/act") });
await settle(2500);
await act("nothing to commit", "act", "commit", said("Nothing"));
await act("nothing and no message", "act", "commit");
await act("nothing to push", "act", "push");
await act("all", "act", "commit", said("Commit all\n\nWith a body.\n\n- one"), {
  "one.txt": "11\n",
  "added.txt": "a\n",
});
await act("some files", "act", "commit", said("Some", { filePaths: ["two.txt"] }), {
  "two.txt": "22\n",
  "one.txt": "111\n",
});
await act(
  "a file that did not change",
  "act",
  "commit",
  said("None", { filePaths: ["added.txt"] }),
);
await act("a file outside", "act", "commit", said("None", { filePaths: ["../main/a.txt"] }));
await act("another branch expected", "act", "commit", said("No", { expectedBranch: "other" }));
await act("push", "act", "push", { expectedBranch: "main" });
await act("commit and push", "act", "commit_push", said("Both at once"));
await act("a feature branch for a push", "act", "push", { featureBranch: true });
const long = "Ajouté: the naïve “café” feature, with a subject that is far too long for a toast";
await act("feature branch", "act", "commit_push", said(long, { featureBranch: true }), {
  "one.txt": "feature\n",
});
await act("the same feature branch", "act", "commit", said(long, { featureBranch: true }), {
  "one.txt": "feature again\n",
});
await act("feature branch, no changes", "act", "commit", said("x", { featureBranch: true }));
await act("publish", "act", "push");
await act("published already", "act", "push");
git(at("repos/act"), ["checkout", "--quiet", "-b", "from-main", "--track", "origin/main"]);
await act("own name beside its base", "act", "commit_push", said("Based"), {
  "two.txt": "based\n",
});
git(at("repos/act"), ["remote", "add", "fork", at("remotes/fork.git")]);
git(at("repos/act"), ["config", "remote.pushDefault", "fork"]);
await act("another push remote", "act", "push");
await act("another push remote again", "act", "push");
git(at("repos/act"), ["config", "--unset", "remote.pushDefault"]);
git(at("repos/act"), ["checkout", "--quiet", "--detach"]);
await act("push detached", "act", "push");
await act("commit detached", "act", "commit", said("Loose"), { "two.txt": "loose\n" });
await act("behind its remote", "main", "push");
await act("no remote", "local", "commit_push", said("Local"), { "one.txt": "local\n" });
await act("first commit", "empty", "commit", said("First"));
await act("in conflict", "conflict", "commit", said("Conflict"));
await act("no repository", "none", "commit", said("x"));
await act("hooks", "hooked", "commit", said("Hooked"), { "one.txt": "h\n" });
await act("a hook refuses a push", "hooked", "push");
await act("a hook refuses", "hooked", "commit", said("Refused"), { "fail.txt": "f\n" });

const database = new NodeSqlite.DatabaseSync(process.env.THREADS);
database.exec("PRAGMA busy_timeout = 5000");
const { thread_id: thread } = database
  .prepare("SELECT min(thread_id) AS thread_id FROM orchestration_v2_projection_checkpoints")
  .get();
turns(at, database, { thread });
for (const [from, to] of [
  [0, 0],
  [0, 1],
  [1, 2],
  [2, 3],
  [0, 3],
  [1, 3],
  [3, 4],
])
  for (const ignoreWhitespace of [true, false])
    await ask(`${from} to ${to}, ${ignoreWhitespace}`, "orchestration.getTurnDiff", {
      threadId: thread,
      fromTurnCount: from,
      toTurnCount: to,
      ignoreWhitespace,
    });
for (const toTurnCount of [0, 2, 9])
  await ask(`to ${toTurnCount}`, "orchestration.getFullThreadDiff", {
    threadId: thread,
    toTurnCount,
  });
await ask("no thread", "orchestration.getFullThreadDiff", { threadId: "none", toTurnCount: 1 });

// A thread at work in a checkout keeps others from moving it.
const setRun = (status) =>
  database
    .prepare(
      `UPDATE orchestration_v2_projection_runs SET status = ?1,
         payload_json = json_set(payload_json, '$.status', ?1)
       WHERE thread_id = ?2 AND ordinal = 3`,
    )
    .run(status, thread);
database
  .prepare(
    `UPDATE orchestration_v2_projection_threads
     SET payload_json = json_set(payload_json, '$.worktreePath', ?1) WHERE thread_id = ?2`,
  )
  .run(at("repos/turns"), thread);
setRun("running");
await to("while a thread works", "main", "turns");
await ref("and switch while a thread works", { refName: "busy", switchRef: true }, "turns");
await ref("while a thread works", { refName: "free" }, "turns");
await act("feature branch while a thread works", "turns", "commit", {
  ...said("Busy", { featureBranch: true }),
});
setRun("completed");
await to("once it is done", "free", "turns");

// Projects whose folder the server makes.
const roots = database.prepare(
  "SELECT * FROM projection_projects WHERE workspace_root = ? AND deleted_at IS NULL",
);
const keep = (name, root, body) =>
  push(
    steady({
      name: `state after ${name}`,
      status: 0,
      headers: {},
      body: { ...body, rows: roots.all(root).map((row) => ({ ...row, project_id: "<id>" })) },
    }),
  );
for (const [name, title] of [
  ["a name", "My Straße <App>"],
  ["the same name", "My Straße <App>"],
  ["only signs", "\u{1f680}"],
  ["blank", "  "],
  ["too long", "x".repeat(201)],
]) {
  const exit = await ask(name, "projects.createNew", { name: title });
  const root = exit.value?.workspaceRoot;
  if (root) keep(`projects.createNew: ${name}`, root, { repository: stateOf(root) });
}
for (const name of ["first", "again"]) {
  await ask(name, "projects.ensureScratch", {});
  keep(`projects.ensureScratch: ${name}`, NodePath.join(home, "scratch"), {});
}
database.close();

git(topic, ["checkout", "--quiet", "-b", "outside-made"]);
await settle(2500);
commit(topic, "Outside", { "outside.txt": "o\n" });
await settle(2500);
git(at("repos/plain"), ["checkout", "--quiet", "-b", "other"]);
await settle(2500);
commit(seed, "Later", { "later.txt": "later\n" });
git(seed, ["push", "--quiet", "origin", "main"]);
await ask("after a push elsewhere", "vcs.refreshStatus", { cwd: main });
await settle(2500);

if (denied) {
  const inside = { cwd: main };
  for (const [tag, payload] of Object.entries({
    "filesystem.browse": { partialPath: main },
    "filesystem.getMetadata": { paths: [main] },
    "projects.listEntries": { ...inside, directoryPath: "" },
    "projects.listIgnoredFiles": inside,
    "projects.createNew": { name: "x" },
    "projects.ensureScratch": {},
    "projects.writeFile": { ...inside, relativePath: "x", contents: "" },
    "workspace.listFolders": { projectId: "git-main" },
    "workspace.scanFolders": { workspaceRoot: main },
    "workspace.taskFolder": { worktreePath: main },
    "orchestration.getWorktreeThreadIds": { worktreePath: main },
    "orchestration.getTurnDiff": { threadId: "x", fromTurnCount: 0, toTurnCount: 1 },
    "orchestration.getFullThreadDiff": { threadId: "x", toTurnCount: 1 },
    "review.getBranchCommits": inside,
    "review.getDiffPreview": inside,
    "review.getDiffFileContents": {
      ...inside,
      sourceKind: "working-tree",
      changeType: "new",
      baseRef: null,
      headRef: null,
      oldPath: "a",
      newPath: "a",
    },
    "vcs.listRefs": inside,
    "vcs.createRef": { ...inside, refName: "x" },
    "vcs.switchRef": { ...inside, refName: "x" },
    "vcs.init": inside,
    "vcs.pull": inside,
    "vcs.createWorktree": { ...inside, refName: "main", path: null },
    "vcs.removeWorktree": { ...inside, path: main },
    "vcs.refreshStatus": inside,
    "vcs.refreshBranch": inside,
    subscribeVcsStatus: inside,
    subscribeVcsBranch: inside,
    "git.runStackedAction": { ...inside, actionId: "a", action: "commit" },
  }))
    await ask("narrow", tag, payload, denied);
}
for (const probe of followers) {
  const { heardAt: _at, ...kept } = probe;
  push(steady(kept));
}
save(1);
connection.close();
watcher.close();
denied?.close();
process.exit(0);
