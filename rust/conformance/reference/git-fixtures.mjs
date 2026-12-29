// Repositories for record-git.mjs, the same on every run: fixed dates give fixed commit ids. Every
// remote is a folder beside them or a host that cannot exist, so nothing reaches a network.

import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const AT = "2026-01-02T03:04:05Z";
export const git = (cwd, args, options = {}) => {
  const done = NodeChildProcess.spawnSync("git", args, {
    cwd,
    encoding: "utf8",
    ...options,
    env: {
      ...process.env,
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_ALLOW_PROTOCOL: "file",
      GIT_AUTHOR_DATE: AT,
      GIT_COMMITTER_DATE: AT,
      GIT_OPTIONAL_LOCKS: "0",
    },
  });
  if (done.status !== 0 && !options.mayFail)
    throw new Error(`git ${args.join(" ")} in ${cwd}: ${done.stderr}`);
  return done.stdout;
};

const identify = (cwd) => {
  git(cwd, ["config", "user.name", "Fixture"]);
  git(cwd, ["config", "user.email", "fixture@example.invalid"]);
  git(cwd, ["config", "commit.gpgsign", "false"]);
  return cwd;
};
const init = (cwd) => {
  NodeFS.mkdirSync(cwd, { recursive: true });
  git(cwd, ["init", "--quiet", "--initial-branch=main"]);
  return identify(cwd);
};
const write = (cwd, files) => {
  for (const [name, content] of Object.entries(files)) {
    const file = NodePath.join(cwd, name);
    NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
    NodeFS.writeFileSync(file, content);
  }
};
export const commit = (cwd, message, files) => {
  write(cwd, files);
  git(cwd, ["add", "--all"]);
  git(cwd, ["commit", "--quiet", "--message", message]);
};
const numbers = (from, to) =>
  Array.from({ length: to - from }, (_, index) => `line ${from + index}\n`).join("");

export function build(work) {
  const at = (name) => NodePath.join(work, name);
  const remote = at("remotes/main.git");
  NodeFS.mkdirSync(remote, { recursive: true });
  git(remote, ["init", "--quiet", "--bare", "--initial-branch=main"]);
  const seed = init(at("seed"));
  commit(seed, "First", {
    "a.txt": numbers(0, 40),
    "b.txt": "b\n",
    "gone.txt": "gone\n",
    "src/one.ts": "export const one = 1;\n",
    "src/deep/two.ts": "export const two = 2;\n",
    "picture.png": Buffer.from([137, 80, 78, 71, 0, 1, 2, 3]),
    "note.pdf": "%PDF text only\n",
    "with space.txt": "space\n",
    "é.txt": "accent\n",
    ".gitignore": "ignored/\n*.log\n",
  });
  commit(seed, "Second", { "b.txt": "b\nbb\n" });
  git(seed, ["remote", "add", "origin", remote]);
  git(seed, ["push", "--quiet", "origin", "main", "main:only-remote", "main:feature/shared"]);

  const main = at("repos/main");
  NodeFS.mkdirSync(at("repos"));
  git(work, ["clone", "--quiet", remote, main]);
  identify(main);
  git(main, ["branch", "feature/a"]);
  git(main, ["branch", "9-x"]);
  git(main, ["branch", "10-x", "HEAD~1"]);
  git(main, ["tag", "v1"]);
  git(main, ["worktree", "add", "--quiet", at("repos/main-side"), "-b", "side"]);
  commit(main, "Mine", { "mine.txt": "mine\n" });
  commit(seed, "Theirs", { "theirs.txt": "theirs\n" });
  git(seed, ["push", "--quiet", "origin", "main"]);
  write(main, {
    "a.txt": `${numbers(0, 10)}changed\n${numbers(11, 42)}`,
    "new.txt": "new\nfile\n",
    "new folder/x.txt": "x\n",
    "ignored/i.txt": "i\n",
    "run.log": "log\n",
    "note.pdf": "%PDF other text\n",
  });
  git(main, ["rm", "--quiet", "gone.txt"]);
  git(main, ["mv", "b.txt", "renamed.txt"]);

  const topic = at("repos/topic");
  git(work, ["clone", "--quiet", remote, topic]);
  identify(topic);
  git(topic, ["checkout", "--quiet", "-b", "topic"]);
  commit(topic, "Topic one", { "topic.txt": "1\n" });
  commit(topic, "Topic two", { "topic.txt": "1\n2\n", "src/one.ts": "export const one = 11;\n" });

  init(at("repos/empty"));
  write(at("repos/empty"), { "first.txt": "first\n" });
  NodeFS.mkdirSync(at("repos/plain/inside"), { recursive: true });
  write(at("repos/plain"), { "p.txt": "p\n", ".hidden/h.txt": "h\n" });
  NodeFS.symlinkSync(at("repos/main"), at("repos/plain/link"));
  NodeFS.symlinkSync(at("remotes"), at("repos/main/outside"));

  const detached = init(at("repos/detached"));
  commit(detached, "One", { "d.txt": "1\n" });
  commit(detached, "Two", { "d.txt": "2\n" });
  git(detached, ["checkout", "--quiet", "HEAD~1"]);
  // A host that cannot resolve, and no branch that follows it.
  git(detached, ["remote", "add", "origin", "https://git.example.invalid/Owner/Repo.git"]);

  const conflict = init(at("repos/conflict"));
  commit(conflict, "Base", { "c.txt": "base\n" });
  git(conflict, ["checkout", "--quiet", "-b", "other"]);
  commit(conflict, "Other", { "c.txt": "other\n" });
  git(conflict, ["checkout", "--quiet", "main"]);
  commit(conflict, "Main", { "c.txt": "main\n" });
  git(conflict, ["merge", "other"], { mayFail: true });

  const parent = init(at("repos/parent"));
  commit(parent, "Parent", { "parent.txt": "parent\n" });
  // A relative address keeps the commit the same wherever the fixtures are.
  const sub = ["submodule", "--quiet", "add", "../../remotes/main.git", "sub"];
  git(parent, ["-c", "protocol.file.allow=always", ...sub]);
  commit(parent, "Sub", {});

  const large = init(at("repos/large"));
  commit(large, "Large", { "large.txt": numbers(0, 100), "blob.bin": Buffer.alloc(9000) });
  write(large, { "large.txt": numbers(500, 20_500), "blob.bin": Buffer.alloc(9000, 1) });

  // A name that is not UTF-8, which macOS cannot put on disk: only the index has it.
  const odd = init(at("repos/odd"));
  commit(odd, "Odd", { "odd.txt": "odd\n" });
  const id = git(odd, ["rev-parse", "HEAD:odd.txt"]).trim();
  const entry = Buffer.concat([
    Buffer.from(`100644 ${id}\t`),
    Buffer.from([0x63, 0x61, 0x66, 0xe9]),
    Buffer.from("\0"),
  ]);
  git(odd, ["update-index", "-z", "--index-info"], { input: entry });
  git(odd, ["commit", "--quiet", "--message", "Name"]);
  actions(at);
  return { at, seed };
}

// Repositories to commit in and push from, each with a remote of its own.
function actions(at) {
  for (const name of ["act", "fork", "hooked", "local"]) {
    const bare = at(`remotes/${name}.git`);
    NodeFS.mkdirSync(bare, { recursive: true });
    git(bare, ["init", "--quiet", "--bare", "--initial-branch=main"]);
    if (name === "fork") continue;
    const cwd = init(at(`repos/${name}`));
    commit(cwd, "Start", { "one.txt": "1\n", "two.txt": "2\n", "gone.txt": "g\n" });
    if (name === "local") continue;
    git(cwd, ["remote", "add", "origin", bare]);
    git(cwd, ["push", "--quiet", "--set-upstream", "origin", "main"]);
    git(cwd, ["remote", "set-head", "origin", "main"]);
  }
  const hook = (name, lines) =>
    NodeFS.writeFileSync(
      at(`repos/hooked/.git/hooks/${name}`),
      ["#!/bin/sh", ...lines, ""].join("\n"),
      { mode: 0o755 },
    );
  hook("pre-commit", [
    "printf '\\033[31mchecking\\033[0m\\n'",
    "echo warned >&2",
    "[ ! -f fail.txt ]",
  ]);
  hook("pre-push", ["cat >/dev/null", "echo no pushing >&2", "exit 1"]);
}

/** A repository with the snapshots of three turns, and the turns as the server keeps them. */
export function turns(at, database, names) {
  const cwd = init(at("repos/turns"));
  const snapshot = (name) => {
    git(cwd, ["add", "--all"]);
    const tree = git(cwd, ["write-tree"]).trim();
    const id = git(cwd, ["commit-tree", tree, "-m", "snapshot"]).trim();
    git(cwd, ["update-ref", name, id]);
    git(cwd, ["reset", "--quiet"]);
  };
  commit(cwd, "Start", {
    "a.txt": numbers(0, 20),
    "blob.bin": Buffer.alloc(300),
    "old.txt": "o\n",
  });
  const steps = [
    () => {},
    () => write(cwd, { "a.txt": numbers(1, 21), "made.txt": "made\n" }),
    () => {
      commit(cwd, "Turn two", { "blob.bin": Buffer.alloc(300, 1), "a.txt": numbers(2, 22) });
      git(cwd, ["mv", "old.txt", "moved.txt"]);
    },
    () => write(cwd, { "a.txt": `  ${numbers(2, 22)}` }),
  ];
  const scope = database
    .prepare("SELECT * FROM orchestration_v2_projection_checkpoint_scopes WHERE thread_id = ?")
    .get(names.thread);
  const change = (table, row, columns, payload) => {
    const next = { ...row, ...columns };
    next.payload_json = JSON.stringify({ ...JSON.parse(row.payload_json), ...payload });
    const fields = Object.keys(next);
    database
      .prepare(
        `INSERT OR REPLACE INTO orchestration_v2_projection_${table} (${fields.join(", ")})
         VALUES (${fields.map(() => "?").join(", ")})`,
      )
      .run(...Object.values(next));
  };
  change("checkpoint_scopes", scope, {}, { cwd });
  const rows = (table) =>
    database
      .prepare(`SELECT * FROM orchestration_v2_projection_${table} WHERE thread_id = ?`)
      .all(names.thread);
  const [run] = rows("runs");
  const checkpoint = rows("checkpoints").find((row) => row.ordinal_within_scope === 1);
  const base = JSON.parse(checkpoint.payload_json).ref.replace(/1$/, "");
  steps.forEach((step, ordinal) => {
    step();
    snapshot(`${base}${ordinal}`);
    const id = ordinal === 0 ? null : `${run.run_id}`.replace(/1$/, String(ordinal));
    if (ordinal > 1) change("runs", run, { run_id: id, ordinal }, { id, ordinal });
    const checkpointId = checkpoint.checkpoint_id.replace(/1$/, String(ordinal));
    change(
      "checkpoints",
      checkpoint,
      {
        checkpoint_id: checkpointId,
        run_id: id,
        ordinal_within_scope: ordinal,
        app_run_ordinal: ordinal || null,
        status: "ready",
      },
      {
        id: checkpointId,
        runId: id,
        ordinalWithinScope: ordinal,
        appRunOrdinal: ordinal || null,
        ref: `${base}${ordinal}`,
        status: "ready",
      },
    );
  });
}

/** What a repository holds: refs, the index, the checkouts, config and the files on disk. */
export function stateOf(cwd) {
  if (!NodeFS.existsSync(cwd)) return null;
  const read = (...args) => git(cwd, args, { mayFail: true });
  return {
    refs: read("for-each-ref", "--format=%(refname) %(objectname) %(symref) %(upstream)"),
    head: read("symbolic-ref", "HEAD") || read("rev-parse", "HEAD"),
    index: read("ls-files", "--stage"),
    status: read("status", "--porcelain=v2", "--branch", "--ignored"),
    worktrees: read("worktree", "list", "--porcelain"),
    stash: read("stash", "list"),
    config: read("config", "--local", "--list").split("\n").sort(),
  };
}
