// Changes settings and keybindings over RPC and by hand while clients follow along, and records the
// answers, what each was sent, and the files. It writes: use a copy of the state. Secrets are hashed.
//   REFERENCE_TOKEN=<token> SETTINGS_STATE_DIR=<userdata> [SCOPED_TOKENS=<json>] node record-settings.mjs <base-url> <out.json>

import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { PATCHES } from "../../tools/export-settings-cases.mjs";
import { connect, push, save } from "./probe.mjs";

const stateDir = process.env.SETTINGS_STATE_DIR;
const startup = JSON.parse(
  NodeFS.readFileSync(new URL("../../crates/contract/schema/startup.json", import.meta.url)),
);
const file = (name) => NodePath.join(stateDir, name);
const settingsFile = file("settings.json");
const keysFile = file("keybindings.json");
const NEW_CLIENT = "settingsSecretReferences,httpUsageLimitSources";
const UPDATE = "server.updateSettings";
const UPSERT = "server.upsertKeybinding";
const REMOVE = "server.removeKeybinding";
const CONFIG = "subscribeServerConfig";
const HIDDEN = "\u2022".repeat(6);
const digests = {
  settingsDefaultsDigest: startup.settingsDefaultsDigest,
  keybindingsDefaultsDigest: startup.keybindingsDefaultsDigest,
};
const COMPACT = { sparseSettings: true, keybindingsOverridesOnly: true, ...digests };

const mode = (path) => (NodeFS.statSync(path).mode & 0o777).toString(8);
const textOf = (path) =>
  NodeFS.existsSync(path) ? { mode: mode(path), text: NodeFS.readFileSync(path, "utf8") } : null;
const OTHERS = /^(asset-access|server-|cloud-|environment-|session|telemetry|dev-)/;
const secrets = () =>
  Object.fromEntries(
    NodeFS.readdirSync(file("secrets"))
      .filter((name) => !OTHERS.test(name))
      .toSorted()
      .map((name) => {
        const path = NodePath.join(file("secrets"), name);
        const hash = NodeCrypto.createHash("sha256").update(NodeFS.readFileSync(path));
        return [name, `${mode(path)} ${hash.digest("hex").slice(0, 16)}`];
      }),
  );
const files = () => ({
  settings: textOf(settingsFile),
  keybindings: textOf(keysFile),
  migrations: textOf(file("keybindings-migrations")),
  secrets: secrets(),
});

const old = await connect();
const web = await connect(undefined, NEW_CLIENT);
const followers = [
  old.subscribe("an old client", CONFIG, {}),
  old.subscribe("without keybindings", CONFIG, { omitKeybindings: true }),
  web.subscribe("the web client", CONFIG, COMPACT),
];
// The rest is about providers, editors, telemetry and themes, which other recorders cover.
const KEPT = /^(snapshot|compactSnapshot|keybindingsUpdated|settingsUpdated|settingsPatched)$/;
const isKept = ({ type }) => KEPT.test(type);
const trimmed = (item) => {
  if (item.config === undefined) return item;
  const { settings, sparseSettings, keybindings, keybindingsOverridesOnly, issues } = item.config;
  const label = item.config.environment.label;
  return {
    ...item,
    config: { label, settings, sparseSettings, keybindings, keybindingsOverridesOnly, issues },
  };
};
const settle = async (quiet = 700) => {
  const from = Date.now();
  while (Date.now() - from < 10_000) {
    const last = Math.max(from, ...followers.map(({ heardAt }) => heardAt));
    if (Date.now() - last >= quiet) return;
    await NodeTimersPromises.setTimeout(25);
  }
};
let told = followers.map(() => 0);
const sent = () => {
  const items = followers.map(({ items, name }, index) => [
    name,
    items.slice(told[index]).filter(isKept).map(trimmed),
  ]);
  told = followers.map(({ items }) => items.length);
  return Object.fromEntries(items);
};
const note = (name, answers) => {
  push({ name: `${name}: answer`, transcript: answers });
  push({ name: `${name}: pushed`, transcript: [sent()] });
  push({ name: `${name}: files`, transcript: [files()] });
};
const ask = async (name, tag, payload, connection = web) => {
  const { transcript } = await connection.call(name, tag, payload);
  await settle();
  note(name, [transcript[1].frame.exit]);
};
const patch = (name, patch, more = {}, connection = web) =>
  ask(name, UPDATE, { patch, ...more }, connection);
const byHand = async (name, path, change) => {
  change(path);
  await settle(1200);
  const { transcript } = await web.call(name, "server.getSettings", {});
  note(name, [transcript[1].frame.exit]);
};
const inPlace = (text) => (path) => NodeFS.writeFileSync(path, text);
const renamed = (text) => (path) => {
  NodeFS.writeFileSync(`${path}.new`, text, { mode: 0o644 });
  NodeFS.renameSync(`${path}.new`, path);
};

await settle(4000);
note("at first", []);

// Shortcuts
const key = (key, command, more = {}) => ({ key, command, ...more });
await ask("bind a second key", UPSERT, key("mod+9", "sidebar.toggle"));
await ask("bind it again in other words", UPSERT, key("Shift+cmd+9", "sidebar.toggle"));
await ask(
  "replace a key",
  UPSERT,
  key("mod+8", "sidebar.toggle", { replace: key("meta+shift+9", "sidebar.toggle") }),
);
await ask("bind with a condition", UPSERT, {
  ...key(" mod+7 ", "terminal.toggle", { when: " a&&!b " }),
  overridesOnly: true,
  ...digests,
});
await ask("bind a script", UPSERT, key("mod+r", "script.build-all.run"), old);
await ask("bind nonsense", UPSERT, key("mod+a+b", "diff.toggle"));
await ask("bind an unknown command", UPSERT, key("mod+a", "not.a.command"));
await ask("bind an empty key", UPSERT, key("", "diff.toggle"));
await ask("bind nothing", UPSERT, {});
await ask("unbind nonsense", REMOVE, key("mod+a+b", "diff.toggle"));
await ask("unbind", REMOVE, { ...key("mod+7", "terminal.toggle", { when: "(a && !(b))" }) });
await ask("unbind what is not bound", REMOVE, key("mod+0", "diff.toggle"));

// Every patch the exported cases hold. One would open a tunnel.
const isSafe = (patch) => patch.enablePreviewTunnel === undefined;
for (const [index, sent] of PATCHES.filter(isSafe).entries())
  await patch(`patch ${index} (${Object.keys(sent).join()})`, sent);

// Secrets
const reference = { provider: "vault", reference: "op://a/b/c" };
const variable = (name, value, more = {}) => ({ name, value, sensitive: true, ...more });
const stdio = (...env) => ({ transport: { type: "stdio", command: "run", env } });
const generator = (apiKey, baseUrl = "http://a/v1") => ({
  textGenerators: { gen: { kind: "openaiCompatible", label: "G", baseUrl, model: "m", apiKey } },
});
const provider = (instanceId, instance, operation = "upsert") => ({
  providerInstanceMutation: {
    operation,
    instanceId,
    ...(instance === undefined ? {} : { instance }),
  },
});
const work = (environment, config = {}) => ({
  driver: "opencode",
  enabled: false,
  config,
  environment,
});
await patch(
  "a provider's variables",
  {},
  provider("work", work([variable("A", "one"), variable("B", "two")]), "create"),
);
await patch("create it twice", {}, provider("work", work([]), "create"));
await patch(
  "keep one, change one",
  {},
  provider("work", work([variable("A", "", { valueRedacted: true }), variable("B", "three")])),
);
await patch(
  "a password with an address",
  {},
  provider("work", work([], { serverUrl: "http://one", serverPassword: "pw" })),
);
await patch(
  "the same address in other words",
  {},
  provider("work", work([], { serverUrl: "http://one/", serverPassword: HIDDEN })),
);
await patch(
  "another address",
  {},
  provider("work", work([], { serverUrl: "http://two", serverPassword: HIDDEN })),
);
await patch(
  "switches that disagree",
  {},
  provider("work", { ...work([]), enabled: true, config: { enabled: false } }),
);
await patch("a choice of the provider", {
  defaultModelSelection: { instanceId: "work", model: "m" },
  setModelFavorites: [{ provider: "work", model: "m", favorite: true }],
  projectSettingsOverrides: { p1: { providerInstances: { work: { enabled: true } } } },
});
await patch("remove the provider", {}, provider("work", undefined, "remove"));
await patch("a generator's key", generator("key-1"));
await patch("the marker back", generator(HIDDEN), {}, old);
await patch("sparse answer", { environmentName: "Desk 2" }, { sparseResult: true, ...digests });
await patch("a generator elsewhere", generator(HIDDEN, "http://b/v1"));
await patch("an unknown secret provider", {
  secretProviders: { vault: { kind: "brand_new", label: "V", config: { a: 1 } } },
});
await patch("a bad secret provider", {
  secretProviders: { vault: { kind: "one_password", label: "V", config: { account: 5 } } },
});
await patch("a secret provider", {
  secretProviders: { vault: { kind: "one_password", label: "V", config: { account: "team" } } },
});
await patch("a reference", generator(reference));
await patch("the marker for a reference", generator(HIDDEN), {}, old);
await patch(
  "a variable by reference",
  {},
  provider("pi", {
    driver: "pi",
    enabled: false,
    environment: [{ name: "A", value: "", sensitive: true, secret: reference }],
  }),
);
await patch("drop the secret provider", { secretProviders: { vault: null } });
await patch("tokens by host", {
  sourceControlHosts: { github: { tokens: { " GitHub.com ": "t-1", "ghe.test": "t-2" } } },
});
await patch("one host dropped", {
  sourceControlHosts: { github: { tokens: { "github.com": HIDDEN } } },
});
await patch("speech keys", { cloudSpeechCredentials: { openai: "s-1" } });
await patch("a server's variables", {
  mcpServers: { one: stdio(variable("K", "v-1"), variable("P", "plain", { sensitive: false })) },
});
await patch("the server renamed", {
  mcpServers: {
    one: null,
    two: stdio(
      variable("L", "", { valueRedacted: true, storedAs: { server: "one", variable: "K" } }),
    ),
  },
});
await patch("an oauth secret", {
  mcpServers: {
    web: {
      transport: {
        type: "http",
        url: "http://a/",
        headers: [variable("H", "h-1")],
        oauth: { clientId: "c", clientSecret: { value: "o-1", sensitive: true } },
      },
    },
  },
});
await patch("a project's server", {
  setProjectMcpServer: { projectId: "p1", name: "own", server: stdio(variable("K", "v-2")) },
});
await patch("and without it", { removeProjectMcpServer: { projectId: "p1", name: "own" } });
await patch("addresses with a login", {
  observability: { otlpTracesUrl: "http://u:p@h/v1?key=abc" },
});
await patch("shown back", {
  observability: {
    otlpTracesUrl: "http://REDACTED:REDACTED@h/v1?key=REDACTED",
    otlpLogsUrl: "http://h/logs",
  },
});

// Two writers at once, on two connections.
const beforeSettings = NodeFS.readFileSync(settingsFile, "utf8");
const beforeKeys = NodeFS.readFileSync(keysFile, "utf8");
const names = Array.from({ length: 12 }, (_, index) => `tag-${index}`);
const together = await Promise.all(
  names.map((name, index) =>
    (index % 2 ? old : web).call(
      name,
      index % 3 ? UPDATE : UPSERT,
      index % 3
        ? { patch: { projectAutoPullOverrides: { [name]: true } } }
        : key(`mod+alt+${index}`, `script.${name}.run`),
    ),
  ),
);
await settle();
sent();
const bound = JSON.parse(NodeFS.readFileSync(keysFile, "utf8")).map(({ key: name }) => name);
push({
  name: "writers at once",
  transcript: [
    together.map(({ transcript }) => transcript[1].frame.exit._tag),
    Object.keys(
      JSON.parse(NodeFS.readFileSync(settingsFile, "utf8")).projectSettingsOverrides,
    ).toSorted(),
    bound.toSorted(),
  ],
});
// Which came first differs by run, so what follows starts from the files as they were before.
NodeFS.writeFileSync(keysFile, beforeKeys);
await settle(1200);
sent();
await byHand("the settings before them", settingsFile, inPlace(beforeSettings));

// Edits by hand
const saved = NodeFS.readFileSync(settingsFile, "utf8");
const savedKeys = NodeFS.readFileSync(keysFile, "utf8");
const json = (value) => `${JSON.stringify(value, null, 2)}\n`;
await byHand(
  "comments and commas",
  settingsFile,
  inPlace('{\n  // mine\n  "environmentName": "By hand", /* x */\n}\n'),
);
await byHand("the same value again", settingsFile, inPlace('{ "environmentName": "By hand" }'));
await byHand(
  "a new file in its place",
  settingsFile,
  renamed(
    '{ "environmentName": "Renamed", "unknownKey": 1, "storageCleanup": { "logsAfterDays": 3, "odd": 1 } }',
  ),
);
await patch("a change keeps its mode", { deleteOldToolCalls: true });
await byHand("not JSON", settingsFile, inPlace("{ nope"));
await patch("a change is refused", { deleteOldToolCalls: false });
await byHand("a wrong type", settingsFile, inPlace('{ "environmentName": 7 }'));
await byHand("a list", settingsFile, inPlace("[]"));
await byHand("no file", settingsFile, (path) => NodeFS.rmSync(path));
await patch("a change makes one", { environmentName: "Again" });
await byHand(
  "bad provider ids",
  settingsFile,
  inPlace(
    json({
      providerInstances: {
        "9x": { driver: "codex" },
        ok: { driver: "codex", binaryPath: "/bin/x" },
      },
      projectSettingsOverrides: { p: { providerInstances: { "8y": { enabled: true } } } },
    }),
  ),
);
await patch("and they stay in the file", { deleteOldToolCalls: true });
await byHand(
  "servers as others write them",
  settingsFile,
  inPlace(
    json({
      mcpServers: {
        a: { command: "a", args: ["b"], env: { K: "v" } },
        b: { serverUrl: "http://b/", headers: { H: "secret-h" }, disabled: true },
        c: { url: "http://c/", oauth: { clientId: "c", clientSecret: "secret-o" } },
      },
    }),
  ),
);
await patch("which a change writes in full", { deleteOldToolCalls: true });
await byHand(
  "secrets written by hand",
  settingsFile,
  inPlace(
    json({
      textGenerators: generator("typed").textGenerators,
      cloudSpeechCredentials: { openai: "typed-2" },
      providerInstances: {
        pi: { driver: "pi", enabled: false, environment: [variable("A", "typed-3")] },
      },
    }),
  ),
);
await patch("a variable written by hand is moved with a change", { deleteOldToolCalls: true });
await byHand(
  "a marker with nothing behind it",
  settingsFile,
  inPlace(json({ mcpServers: { gone: stdio(variable("K", "", { valueRedacted: true })) } })),
);

// Files from older versions
const legacy = {
  "older hosts": {
    bitbucket: { email: "a@b.test", accessToken: "bb" },
    github: { tokens: { "github.com": "gh" } },
  },
  "older providers": {
    providers: {
      codex: { binaryPath: "/bin/codex" },
      cursor: {},
      opencode: { serverUrl: "http://o", enabled: true },
      claudeAgent: { enabled: false },
    },
  },
  "older projects": {
    projectScriptOverrides: { p: [], q: null },
    projectAutoPullOverrides: { p: true },
    projectAgentBrowserAccessOverrides: { r: false },
  },
  "older values": {
    responseStreamingMode: "token",
    compactIdleThreads: true,
    textGenerationModelSelection: { provider: "codex", model: "m", options: { a: "b" } },
    sourceControlWritingStyle: "Be brief",
  },
  "older names": {
    providerInstances: {
      cursor: { driver: "cursor", displayName: "Cursor" },
      grok: { driver: "grok", displayName: "Grok", enabled: false },
    },
  },
  "a generator that is off": { textGenerationModelSelection: { instanceId: "grok", model: "x" } },
};
for (const [name, value] of Object.entries(legacy)) {
  await byHand(name, settingsFile, inPlace(json(value)));
  await patch(`${name}, then a change`, { environmentName: name });
}
await byHand("as it was", settingsFile, inPlace(saved));

await byHand(
  "shortcuts with comments",
  keysFile,
  inPlace('[\n  // mine\n  { "key": "mod+9", "command": "sidebar.toggle", },\n]\n'),
);
await byHand(
  "the same shortcuts again",
  keysFile,
  inPlace('[{ "key": "mod+9", "command": "sidebar.toggle" }]'),
);
await byHand(
  "shortcuts with mistakes",
  keysFile,
  renamed(
    json([
      key("mod+9", "sidebar.toggle"),
      key("mod+a+b", "diff.toggle"),
      key("mod+x", "not.a.command"),
      "text",
      { key: 5, command: "diff.toggle" },
      { command: "diff.toggle" },
      key("mod+1", "diff.toggle", { when: "a b" }),
      key("x".repeat(80), "diff.toggle"),
    ]),
  ),
);
await ask("a change keeps the mistakes", UPSERT, key("mod+2", "diff.toggle"));
await byHand("shortcuts that are no list", keysFile, inPlace("{}"));
await ask("which cannot be added to", UPSERT, key("mod+2", "diff.toggle"));
await byHand("shortcuts that are not JSON", keysFile, inPlace("[1 2]"));
await byHand("no shortcuts", keysFile, (path) => NodeFS.rmSync(path));
await ask("a shortcut makes a file", UPSERT, key("mod+2", "sidebar.toggle"));
await byHand(
  "too many shortcuts",
  keysFile,
  inPlace(json(Array.from({ length: 300 }, (_, index) => key("mod+k", `script.s${index}.run`)))),
);
await ask("and one more", UPSERT, key("mod+2", "script.last.run"));
await ask("and one with siblings", UPSERT, key("mod+3", "sidebar.toggle"));
await byHand("shortcuts as they were", keysFile, inPlace(savedKeys));

// What the settings keep of a project
const TIMES = new Set(["createdAt", "updatedAt", "deletedAt"]);
const timeless = (value) =>
  JSON.parse(JSON.stringify(value), (name, at) =>
    TIMES.has(name) && typeof at === "string" ? "<time>" : at,
  );
let sentCommands = 0;
const mutate = async (name, type, payload) => {
  const command = { type: `project.${type}`, commandId: `settings-${sentCommands++}`, ...payload };
  const { transcript } = await web.call(name, "projects.mutate", command);
  await settle();
  note(name, [timeless(transcript[1].frame.exit)]);
};
const folder = (name) => {
  const root = NodePath.join(NodePath.dirname(stateDir), "work", name);
  NodeFS.mkdirSync(root, { recursive: true });
  return NodeFS.realpathSync(root);
};
const script = (id, more = {}) => {
  const words = { name: "Build", command: "true", icon: "build" };
  return { id, ...words, runOnWorktreeCreate: false, ...more };
};
const model = { instanceId: "codex", model: "m", options: [{ id: "a", value: "b" }] };
const kept = {
  defaultModelSelection: model,
  defaultThreadEnvMode: "worktree",
  autoPull: true,
  scripts: [script("build")],
};
const added = { projectId: "kept", title: "Kept", workspaceRoot: folder("kept") };
await mutate("a project with settings", "create", { ...added, ...kept });
await mutate("the same again", "create", { ...added, ...kept });
await mutate("the same folder", "create", { ...added, ...kept, projectId: "other" });
const bad = { projectId: "bad", title: "Bad", workspaceRoot: folder("bad") };
await mutate("a script no shortcut can name", "create", { ...bad, scripts: [script("Bad id")] });
await mutate("a project without settings", "create", { ...bad, title: "Plain" });
for (const [field, value] of Object.entries(kept))
  await mutate(`save ${field}`, "update", { projectId: "bad", [field]: value });
await mutate("no such script name", "update", { projectId: "bad", scripts: [script("-x")] });
await mutate("another script", "update", {
  projectId: "bad",
  title: "Renamed",
  scripts: [script("build"), script("test", { runOnWorktreeCreate: true })],
});
for (const field of ["defaultModelSelection", "defaultThreadEnvMode", "autoPull"])
  await mutate(`forget ${field}`, "update", { projectId: "bad", [field]: null });
await mutate("no scripts", "update", { projectId: "bad", scripts: [] });
await mutate("settings of no project", "update", { projectId: "nobody", autoPull: true });
await patch("a rule its threads stay under", {
  projectSettingsOverrides: { kept: { worktreeCleanup: { mode: "off" } } },
});
await mutate("delete it", "delete", { projectId: "kept" });
await mutate("delete it again", "delete", { projectId: "kept" });
await mutate("delete the other", "delete", { projectId: "bad" });

// What a session with fewer permissions may change
const scoped = JSON.parse(process.env.SCOPED_TOKENS ?? "{}");
for (const [scopes, bearer] of Object.entries(scoped)) {
  const caller = await connect(bearer, NEW_CLIENT);
  const calls = {
    nothing: [UPDATE, { patch: {} }],
    "a plain setting": [UPDATE, { patch: { deleteOldToolCalls: true } }],
    "a provider setting": [UPDATE, { patch: { usageLimitSources: { gone: null } } }],
    both: [UPDATE, { patch: { deleteOldToolCalls: true, mcpServers: { gone: null } } }],
    "a secret by name": [UPDATE, { patch: { cloudSpeechCredentials: { openai: reference } } }],
    "a secret provider away": [UPDATE, { patch: { secretProviders: { vault: null } } }],
    "a script": [UPDATE, { patch: { defaultProjectScripts: [] } }],
    "a project's script": [
      UPDATE,
      { patch: { projectSettingsOverrides: { p: { defaultProjectScripts: [] } } } },
    ],
    "a project's server": [
      UPDATE,
      { patch: { projectSettingsOverrides: { p: { mcpServers: { a: stdio() } } } } },
    ],
    "who may connect": [UPDATE, { patch: { requireConnectDeviceApproval: true } }],
    "a provider": [UPDATE, { patch: {}, ...provider("gone", undefined, "remove") }],
    "a provider and a setting": [
      UPDATE,
      { patch: { deleteOldToolCalls: true }, ...provider("gone", undefined, "remove") },
    ],
    "a bad patch": [UPDATE, { patch: 5 }],
    "a shortcut": [REMOVE, key("mod+0", "diff.toggle")],
    "a project's scripts": [
      "projects.mutate",
      { type: "project.update", commandId: `c-${scopes}-1`, projectId: "nope", scripts: [] },
    ],
    "a project's title": [
      "projects.mutate",
      { type: "project.update", commandId: `c-${scopes}-2`, projectId: "nope", title: "x" },
    ],
    "removing a project": [
      "projects.mutate",
      { type: "project.delete", commandId: `c-${scopes}-3`, projectId: "nope" },
    ],
  };
  for (const [name, [tag, payload]] of Object.entries(calls)) {
    const { transcript } = await caller.call(name, tag, payload);
    const { exit } = transcript[1].frame;
    const kept = exit._tag === "Success" ? { _tag: exit._tag } : exit;
    push({ name: `with ${scopes}: ${name}`, transcript: [kept] });
  }
  caller.close();
}

save(1);
process.exit(0);
