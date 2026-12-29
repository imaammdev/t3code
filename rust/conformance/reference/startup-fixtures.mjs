// Builds the folders, git repositories and database rows the startup probes of
// record.mjs read. Run it with no server running; it replaces its own output.
//   node startup-fixtures.mjs <fixture-dir> <state-dir>/statev2.sqlite

import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeZlib from "node:zlib";

const [root, database] = process.argv.slice(2).map((value) => NodePath.resolve(value));
if (!root || !database || NodePath.basename(root) !== "startup-fixtures") {
  console.error("usage: node startup-fixtures.mjs <.../startup-fixtures> <statev2.sqlite>");
  process.exit(2);
}
NodeFS.rmSync(root, { recursive: true, force: true });
const put = (file, contents) => {
  const target = NodePath.join(root, file);
  NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
  NodeFS.writeFileSync(target, contents);
};
const link = (file, target) => {
  NodeFS.mkdirSync(NodePath.dirname(NodePath.join(root, file)), { recursive: true });
  NodeFS.symlinkSync(target, NodePath.join(root, file));
};

function png(size) {
  const chunk = (type, data) => {
    const body = Buffer.concat([Buffer.from(type), data]);
    const length = Buffer.alloc(4);
    length.writeUInt32BE(data.length);
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(NodeZlib.crc32(body));
    return Buffer.concat([length, body, crc]);
  };
  const header = Buffer.alloc(13);
  header.writeUInt32BE(size, 0);
  header.writeUInt32BE(size, 4);
  header[8] = 8;
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", header),
    chunk("IDAT", NodeZlib.deflateSync(Buffer.alloc((size + 1) * size, 0))),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}
function icns(entries) {
  const parts = entries.map(([type, data]) => {
    const head = Buffer.alloc(8);
    head.write(type, 0, "latin1");
    head.writeUInt32BE(data.length + 8, 4);
    return Buffer.concat([head, data]);
  });
  const body = Buffer.concat(parts);
  const head = Buffer.alloc(8);
  head.write("icns", 0, "latin1");
  head.writeUInt32BE(body.length + 8, 4);
  return Buffer.concat([head, body]);
}
const svg = (id) => `<svg xmlns="http://www.w3.org/2000/svg" id="${id}"/>\n`;

// projects.readFile
put("files/readme.md", "# Hello\n");
put("files/sub/deep/note.txt", "café\n");
put("files/bom.txt", "\uFEFFwith a mark\n");
put("files/empty.txt", "");
put("files/binary.bin", Buffer.from([1, 0, 2]));
put("files/latin1.txt", Buffer.from([0x63, 0x61, 0x66, 0xe9]));
// The read limit falls inside the last character that is read.
put("files/large.txt", `${"a".repeat(1024 * 1024 - 1)}é and more`);
put("outside/secret.txt", "outside the project\n");
link("files/inside-link.txt", "sub/deep/note.txt");
link("files/outside-link.txt", "../outside/secret.txt");
link("files/outside-folder", "../outside");
link("files/dangling-link", "nowhere");

// subscribeVcsStatus
const git = (repository, ...args) =>
  NodeChildProcess.execFileSync("git", args, {
    cwd: NodePath.join(root, "git", repository),
    stdio: ["ignore", "pipe", "pipe"],
    env: {
      ...process.env,
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_AUTHOR_NAME: "Fixture",
      GIT_AUTHOR_EMAIL: "fixture@example.com",
      GIT_COMMITTER_NAME: "Fixture",
      GIT_COMMITTER_EMAIL: "fixture@example.com",
      GIT_AUTHOR_DATE: "2026-01-01T00:00:00Z",
      GIT_COMMITTER_DATE: "2026-01-01T00:00:00Z",
    },
  }).toString();
const repository = (name) => {
  put(`git/${name}/tracked.txt`, "one\ntwo\nthree\n");
  put(`git/${name}/old name.txt`, "a\nb\nc\nd\ne\nf\ng\n");
  put(`git/${name}/gone.txt`, "bye\n");
  put(`git/${name}/image.png`, "text that is named like an image\n");
  put(`git/${name}/sub/inner.txt`, "inner\n");
  git(name, "init", "-q", "-b", "main");
  git(name, "add", ".");
  git(name, "commit", "-q", "-m", "first");
};
const remote = (name, url, remoteName = "origin") => {
  git(name, "remote", "add", remoteName, url);
  git(name, "update-ref", `refs/remotes/${remoteName}/main`, "main");
  git(name, "symbolic-ref", `refs/remotes/${remoteName}/HEAD`, `refs/remotes/${remoteName}/main`);
};
const edit = (name) => {
  put(`git/${name}/tracked.txt`, "one\n2\nthree\nfour\n");
  put(`git/${name}/image.png`, "text that is named like an image\nand grew\n");
  NodeFS.rmSync(NodePath.join(root, `git/${name}/gone.txt`));
  git(name, "mv", "old name.txt", "new näme.txt");
};
repository("clean");
repository("dirty");
edit("dirty");
put("git/dirty/untracked.txt", "u1\nu2\n");
put("git/dirty/untracked folder/B.txt", "b\n");
put("git/dirty/untracked folder/a.txt", "a\n");
repository("feature");
remote("feature", "git@github.com:example/feature.git");
git("feature", "config", "branch.main.remote", "origin");
git("feature", "config", "branch.main.merge", "refs/heads/main");
git("feature", "checkout", "-q", "-b", "work");
put("git/feature/committed.txt", "1\n2\n3\n");
git("feature", "add", ".");
git("feature", "commit", "-q", "-m", "second");
edit("feature");
repository("feature-untracked");
remote("feature-untracked", "https://gitlab.com/example/nested/project.git");
git("feature-untracked", "checkout", "-q", "-b", "work");
put("git/feature-untracked/committed.txt", "1\n2\n3\n");
git("feature-untracked", "add", ".");
git("feature-untracked", "commit", "-q", "-m", "second");
put("git/feature-untracked/more/new.txt", "x\ny\n");
repository("tracking-main");
remote("tracking-main", "https://git.example.com:8443/scm/forgejo.git");
git("tracking-main", "remote", "set-url", "origin", "https://forgejo.example.com:8443/a/b.git");
git("tracking-main", "config", "branch.main.remote", "origin");
git("tracking-main", "config", "branch.main.merge", "refs/heads/main");
put("git/tracking-main/tracked.txt", "one\ntwo\nthree\nahead\n");
git("tracking-main", "commit", "-q", "-am", "ahead");
repository("other-remote");
remote("other-remote", "ssh://git@bitbucket.org/example/project.git", "upstream");
repository("based");
git("based", "checkout", "-q", "-b", "develop");
put("git/based/tracked.txt", "one\n");
git("based", "commit", "-q", "-am", "develop");
git("based", "checkout", "-q", "-b", "topic");
git("based", "config", "branch.topic.t3-merge-base", "develop");
put("git/based/tracked.txt", "one\nmore\n");
git("based", "commit", "-q", "-am", "topic");
repository("detached");
git("detached", "checkout", "-q", "--detach");
put("git/detached/tracked.txt", "changed\n");
repository("conflict");
git("conflict", "checkout", "-q", "-b", "side");
put("git/conflict/tracked.txt", "side\n");
git("conflict", "commit", "-q", "-am", "side");
git("conflict", "checkout", "-q", "main");
put("git/conflict/tracked.txt", "main\n");
git("conflict", "commit", "-q", "-am", "main");
try {
  git("conflict", "merge", "side");
} catch {}
NodeFS.mkdirSync(NodePath.join(root, "git/unborn"), { recursive: true });
git("unborn", "init", "-q", "-b", "main");
put("git/unborn/first.txt", "1\n");
put("git/unborn/staged.txt", "1\n2\n");
git("unborn", "add", "staged.txt");
repository("locked");
put("git/locked/.git/index.lock", "");
repository("hidden-untracked");
git("hidden-untracked", "config", "status.showUntrackedFiles", "no");
put("git/hidden-untracked/new.txt", "n\n");
NodeFS.mkdirSync(NodePath.join(root, "git/broken/.git"), { recursive: true });

// assets.createUrl, one project per way an icon is found
const icons = {
  candidate: { "public/favicon.svg": svg("candidate"), "app/icon.png": png(16) },
  "html-link": {
    "index.html":
      '<!-- <link rel="icon" href="/no.svg"> --><link rel="shortcut icon" href="/brand&sol;logo.svg?v=1">',
    "public/brand/logo.svg": svg("html"),
    "public/no.svg": svg("no"),
  },
  "tsx-link": {
    "src/root.tsx":
      'export const links = () => [\n// { rel: "icon", href: "/no.svg" },\n{ rel: "icon", type: "image/svg+xml", href: "/yes.svg" }];\n',
    "public/yes.svg": svg("yes"),
    "public/no.svg": svg("no"),
  },
  "project-file": {
    "t3.json": '{ // where\n "iconPath": " art/logo.svg ", }',
    "art/logo.svg": svg("project-file"),
    "favicon.svg": svg("candidate"),
  },
  "project-file-invalid": {
    "t3.json": '{ "iconPath": "art/logo.svg", "scripts": [{ "name": "x" }] }',
    "art/logo.svg": svg("project-file"),
    "favicon.svg": svg("candidate"),
  },
  "project-file-text": { "t3.json": '{ "iconPath": "notes.txt" }', "notes.txt": "not an image" },
  icns: {
    "AppIcon.icns": icns([
      ["ic07", png(128)],
      ["ic08", png(256)],
      ["icp4", png(16)],
    ]),
  },
  override: { "mine.svg": svg("override"), "favicon.svg": svg("candidate") },
  "override-outside": { "favicon.svg": svg("candidate") },
  "override-missing": { "favicon.svg": svg("candidate") },
  "link-inside": { "art/logo.svg": svg("linked") },
  "link-outside": { "readme.md": "" },
  fallback: { "web/favicon.png": png(16) },
  none: { "readme.md": "" },
};
for (const [name, files] of Object.entries(icons))
  for (const [file, contents] of Object.entries(files)) put(`icons/${name}/${file}`, contents);
put("outside/icon.svg", svg("outside"));
link("icons/link-inside/favicon.svg", "art/logo.svg");
link("icons/link-outside/favicon.svg", "../../outside/icon.svg");
// Fixed times keep the validators of served files the same in every run.
const at = new Date("2026-01-01T00:00:00.000Z");
for (const file of NodeFS.readdirSync(root, { recursive: true }))
  if (/^(?:icons|outside)\//.test(file)) {
    const full = NodePath.join(root, file);
    if (NodeFS.lstatSync(full).isFile()) NodeFS.utimesSync(full, at, at);
  }

const db = new NodeSqlite.DatabaseSync(database);
const now = "2026-01-01T00:00:00.000Z";
const overrides = {
  override: "mine.svg",
  "override-outside": NodePath.join(root, "outside/icon.svg"),
  "override-missing": "not-there.svg",
};
db.exec("BEGIN");
db.exec("DELETE FROM projection_projects WHERE project_id LIKE 'fixture-%'");
db.exec("DELETE FROM auth_pairing_links WHERE id LIKE 'fixture-%'");
db.exec("DELETE FROM auth_connect_devices WHERE proof_key_thumbprint LIKE 'fixture%'");
db.exec("DELETE FROM auth_sessions WHERE session_id LIKE 'fixture-%'");
for (const name of Object.keys(icons)) {
  db.prepare(
    `INSERT INTO projection_projects
      (project_id, title, workspace_root, scripts_json, created_at, updated_at, favicon_path)
     VALUES (?, ?, ?, '[]', ?, ?, ?)`,
  ).run(
    `fixture-${name}`,
    `Icon ${name}`,
    NodePath.join(root, "icons", name),
    now,
    now,
    overrides[name] ?? null,
  );
}
const later = "2099-01-01T00:00:00.000Z";
const scopes = JSON.stringify(["orchestration:read", "settings:write", "access:write"]);
const pair = (id, row) =>
  db
    .prepare(
      `INSERT INTO auth_pairing_links
        (id, credential, method, scopes, subject, label, created_at, expires_at, consumed_at,
         proof_key_thumbprint, requires_connect_approval, requested_client_json)
       VALUES (?, ?, 'one-time-token', ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
    )
    .run(
      `fixture-${id}`,
      `fixture-credential-${id}`,
      scopes,
      row.subject ?? "one-time-token",
      row.label ?? null,
      row.createdAt ?? now,
      row.expiresAt ?? later,
      row.consumedAt ?? null,
      row.key ?? null,
      row.approval ?? 0,
      row.client ?? null,
    );
pair("plain", {});
pair("labelled", { label: "Tablet", createdAt: "2026-01-02T00:00:00.000Z" });
pair("expired", { expiresAt: "2026-01-02T00:00:00.000Z" });
pair("used", { consumedAt: now });
pair("bootstrap", { subject: "administrative-bootstrap" });
pair("mcp", { subject: "mcp-approval:one" });
pair("waiting", {
  key: "fixtureWaiting_-Key",
  approval: 1,
  client: JSON.stringify({ label: "Phone", deviceType: "mobile", os: "iOS" }),
});
pair("approved", { key: "fixtureApprovedKey", approval: 1 });
pair("undescribed", { key: "fixtureOtherKey", approval: 1 });
const device = db.prepare(
  "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at) VALUES (?, ?, ?)",
);
device.run(
  "fixtureApprovedKey",
  JSON.stringify({ deviceType: "desktop", browser: "Firefox" }),
  now,
);
device.run("fixtureBareKey", null, "2026-01-03T00:00:00.000Z");
const session = db.prepare(
  `INSERT INTO auth_sessions
    (session_id, subject, scopes, method, client_label, client_ip_address, client_user_agent,
     client_device_type, client_os, client_browser, issued_at, expires_at, last_connected_at,
     proof_key_thumbprint)
   VALUES (?, 'browser', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
);
session.run(
  "fixture-full",
  scopes,
  "dpop-access-token",
  "Laptop",
  "127.0.0.1",
  "Agent/1.0",
  "desktop",
  "macOS",
  "Firefox",
  now,
  later,
  "2026-01-02T03:04:05.678Z",
  "fixtureApprovedKey",
);
session.run(
  "fixture-bare",
  '["orchestration:read"]',
  "browser-session-cookie",
  null,
  null,
  null,
  "unknown",
  null,
  null,
  "2026-01-05T00:00:00.000Z",
  later,
  null,
  null,
);
db.exec("COMMIT");
db.close();
console.log(`fixtures in ${root}`);
