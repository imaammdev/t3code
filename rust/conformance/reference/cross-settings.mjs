// Checks that one server takes over the settings, secrets and keybindings another one wrote. Run it
// against each server in turn over the same folder: it checks what the last run left, moves the
// secrets by name, and leaves more. Values are only compared as hashes.
//   REFERENCE_TOKEN=<token> SETTINGS_STATE_DIR=<userdata> node cross-settings.mjs <base-url> <state.json>

import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { connect } from "./probe.mjs";

const stateFile = process.argv[3];
const stateDir = process.env.SETTINGS_STATE_DIR;
const last = NodeFS.existsSync(stateFile)
  ? JSON.parse(NodeFS.readFileSync(stateFile, "utf8"))
  : undefined;
const round = (last?.round ?? 0) + 1;
const client = await connect(undefined, "settingsSecretReferences,httpUsageLimitSources");
const ask = async (tag, payload) => {
  const { transcript } = await client.call(tag, tag, payload);
  const { exit } = transcript[1].frame;
  NodeAssert.equal(exit._tag, "Success", `${tag}: ${JSON.stringify(exit).slice(0, 300)}`);
  return exit.value;
};
const update = (patch, more = {}) => ask("server.updateSettings", { patch, ...more });
const hash = (bytes) => NodeCrypto.createHash("sha256").update(bytes).digest("hex");
const secret = (value) =>
  NodeFS.readdirSync(NodePath.join(stateDir, "secrets"))
    .filter((name) => {
      const bytes = NodeFS.readFileSync(NodePath.join(stateDir, "secrets", name));
      return hash(bytes) === hash(value);
    })
    .toSorted();
const text = (name) => NodeFS.readFileSync(NodePath.join(stateDir, name), "utf8");
const seen = async () => ({
  settings: await ask("server.getSettings", {}),
  keybindings: (await ask("server.getConfig", {})).keybindings,
  files: [text("settings.json"), text("keybindings.json"), text("keybindings-migrations")],
});
let checks = 0;
const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  round ${round}: ${name}`);
};
const variable = (name, value, more = {}) => ({ name, value, sensitive: true, ...more });
const stdio = (env) => ({ transport: { type: "stdio", command: "run", env: [env] } });
const provider = (environment) => ({
  providerInstanceMutation: {
    operation: "upsert",
    instanceId: "cross",
    instance: { driver: "pi", enabled: false, environment },
  },
});

if (last !== undefined) {
  const { settings, keybindings, files } = await seen();
  check("the files are as they were left", files, last.files);
  check("the settings read the same", settings, last.settings);
  check("the shortcuts read the same", keybindings, last.keybindings);
  const before = secret(last.values.server);
  const server = `server-${last.round}`;
  const moved = stdio(
    variable("K", "", { valueRedacted: true, storedAs: { server, variable: "K" } }),
  );
  await update({ mcpServers: { [server]: null, [`${server}-moved`]: moved } });
  const after = secret(last.values.server);
  check(
    "a server's secret keeps its value under a new name",
    [before.length, after.length],
    [1, 1],
  );
  check("and has moved", before[0] === after[0], false);
  await update({}, provider([variable("A", "", { valueRedacted: true })]));
  check("a provider's secret stays", secret(last.values.provider).length, 1);
  await update({ cloudSpeechCredentials: { openai: "" } });
  check("a key is forgotten", secret(last.values.speech).length, 0);
}

const values = Object.fromEntries(
  ["server", "provider", "speech"].map((name) => [name, NodeCrypto.randomUUID()]),
);
await update({ mcpServers: { [`server-${round}`]: stdio(variable("K", values.server)) } });
await update({}, provider([variable("A", values.provider)]));
await update({ cloudSpeechCredentials: { openai: values.speech }, environmentName: `R${round}` });
await ask("server.upsertKeybinding", { key: `mod+shift+${round}`, command: "sidebar.toggle" });
const shown = JSON.stringify(await seen());
for (const value of Object.values(values)) NodeAssert.ok(!shown.includes(value));
NodeFS.writeFileSync(stateFile, JSON.stringify({ round, values, ...(await seen()) }), {
  mode: 0o600,
});
console.log(`${checks} checks passed`);
process.exit(0);
