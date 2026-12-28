// Exports the TypeScript server's wire contract as one JSON document, so the
// Rust side is generated from (and checked against) the same definitions
// instead of a hand copy.
//   node export-contract.mjs <repo-root> <out.json> [<methods.rs>]

import * as NodeModule from "node:module";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const [repoRoot, outFile, rustFile] = process.argv.slice(2);
if (!repoRoot || !outFile) {
  console.error("usage: node export-contract.mjs <repo-root> <out.json>");
  process.exit(2);
}
const load = (relative) => import(NodeURL.pathToFileURL(NodePath.join(repoRoot, relative)).href);
// The contracts package's own copy of effect, so schemas and helpers agree.
const requireFromContracts = NodeModule.createRequire(
  NodePath.join(repoRoot, "packages/contracts/package.json"),
);
const effect = (name) =>
  import(NodeURL.pathToFileURL(requireFromContracts.resolve(`effect/${name}`)).href);

const Schema = await effect("Schema");
const RpcSchema = await effect("rpc/RpcSchema");
const { WsRpcGroup } = await load("packages/contracts/src/rpc.ts");
const { RPC_REQUIRED_SCOPES } = await load("apps/server/src/auth/RpcAuthorization.ts");
const { AuthEnvironmentScope, authScopeRequiredResponse } = await load(
  "packages/contracts/src/auth.ts",
);

const failures = [];
const jsonSchema = (tag, part, schema) => {
  try {
    return Schema.toJsonSchemaDocument(schema);
  } catch (error) {
    failures.push({ tag, part, message: String(error?.message ?? error).split("\n")[0] });
    return null;
  }
};

const methods = {};
for (const [tag, rpc] of WsRpcGroup.requests) {
  const stream = RpcSchema.isStreamSchema(rpc.successSchema);
  const success = stream ? rpc.successSchema.success : rpc.successSchema;
  const error = stream ? rpc.successSchema.error : rpc.errorSchema;
  methods[tag] = {
    stream,
    scope: RPC_REQUIRED_SCOPES[tag] ?? null,
    payload: jsonSchema(tag, "payload", rpc.payloadSchema),
    success: jsonSchema(tag, "success", success),
    error: jsonSchema(tag, "error", error),
  };
}

NodeFS.writeFileSync(outFile, `${JSON.stringify({ methods }, null, 1)}\n`);
const tags = Object.keys(methods);
console.log(`${tags.length} methods, ${tags.filter((t) => methods[t].stream).length} streaming`);
console.log(`${tags.filter((t) => methods[t].scope === null).length} without a fixed scope`);
console.log(`${failures.length} schemas could not be exported`);
for (const failure of failures.slice(0, 12))
  console.log(`  ${failure.tag} ${failure.part}: ${failure.message}`);

// Settings: the encoded shape as a standalone JSON Schema, the document a
// server with an empty settings file answers with, and which fields are secrets.
// These are small and checked in, next to the Rust types generated from them.
if (rustFile) {
  const settings = await load("packages/contracts/src/settings.ts");
  const device = await load("packages/contracts/src/device.ts");
  const hostSecrets = await load("apps/server/src/sourceControl/sourceControlHostSecrets.ts");
  const requireFromServer = NodeModule.createRequire(
    NodePath.join(repoRoot, "apps/server/package.json"),
  );
  const client = async (name, binding) =>
    (
      await import(
        NodeURL.pathToFileURL(requireFromServer.resolve(`@t3tools/provider-${name}/client`)).href
      )
    )[binding];
  const fields = settings.secretSettingsFields;
  const providerClients = await Promise.all(
    [
      ["cursor", "cursorClient"],
      ["kiro", "kiroClient"],
      ["muse", "museClient"],
      ["opencode", "openCodeClient"],
      ["pi", "piClient"],
      ["acp-registry", "acpRegistryClient"],
    ].map(([name, binding]) => client(name, binding)),
  );
  const secrets = {
    providerConfig: {
      codex: fields(settings.CodexSettings),
      claudeAgent: fields(settings.ClaudeSettings),
      antigravity: fields(settings.AntigravitySettings),
      ...Object.fromEntries(
        providerClients.map((definition) => [
          definition.driverKind,
          fields(definition.settingsSchema),
        ]),
      ),
    },
    sourceControlHosts: Object.fromEntries(hostSecrets.SOURCE_CONTROL_HOST_SECRET_FIELDS),
    usageLimitSources: fields(settings.UsageLimitSourceConfig),
    textGenerators: fields(settings.TextGeneratorConfig),
    cloudSpeechCredentials: fields(settings.CloudSpeechCredentials),
    easDeviceHosts: fields(device.EasDeviceHostConfig),
    simlockDeviceHosts: fields(device.SimlockDeviceHostConfig),
  };
  const document = Schema.toJsonSchemaDocument(settings.ServerSettings);
  const standalone = {
    $schema: "https://json-schema.org/draft/2020-12/schema",
    title: "ServerSettings",
    ...document.schema,
    $defs: document.definitions,
  };
  const directory = NodePath.join(rustFile, "../../../../contract/schema");
  NodeFS.mkdirSync(directory, { recursive: true });
  const write = (name, value) =>
    NodeFS.writeFileSync(NodePath.join(directory, name), `${JSON.stringify(value, null, 2)}\n`);
  write("settings.schema.json", standalone);
  write(
    "settings.defaults.json",
    Schema.encodeSync(settings.ServerSettings)(settings.DEFAULT_SERVER_SETTINGS),
  );
  write("settings.secrets.json", secrets);

  // Keybindings: the commands a rule may name and the rules a server starts with.
  const keybindingContracts = await load("packages/contracts/src/keybindings.ts");
  const keybindings = await load("packages/shared/src/keybindings.ts");
  write("keybindings.json", {
    commands: keybindingContracts.STATIC_KEYBINDING_COMMANDS,
    defaults: keybindings.DEFAULT_RESOLVED_KEYBINDINGS,
  });
  // The upstream release whose wire contract all of this was exported from.
  const serverPackage = requireFromServer("./package.json");
  write("upstream.json", { serverVersion: serverPackage.version });
  console.log(
    `settings: ${Object.keys(standalone.properties).length} keys; secret fields: ${JSON.stringify(secrets)}`,
  );
}

if (rustFile) {
  const rows = tags
    .toSorted()
    .map(
      (tag) =>
        `    Method { tag: ${JSON.stringify(tag)}, scope: ${JSON.stringify(methods[tag].scope)}, stream: ${methods[tag].stream} },`,
    );
  // What a denial names for clients that only know the original scope list.
  const legacy = AuthEnvironmentScope.literals
    .map((scope) => [scope, authScopeRequiredResponse(scope).requiredScope])
    .filter(([scope, parent]) => scope !== parent)
    .map(([scope, parent]) => `    (${JSON.stringify(scope)}, ${JSON.stringify(parent)}),`);
  NodeFS.writeFileSync(
    rustFile,
    [
      "// @generated by rust/tools/export-contract.mjs from the TypeScript contracts. Do not edit.",
      "",
      "use super::Method;",
      "",
      "/// Every RPC method the clients know, sorted by tag.",
      `pub const METHODS: [Method; ${rows.length}] = [`,
      ...rows,
      "];",
      "",
      "/// Fine-grained permissions and the original scope each one grew out of.",
      `pub const LEGACY_SCOPE_PARENTS: [(&str, &str); ${legacy.length}] = [`,
      ...legacy,
      "];",
      "",
    ].join("\n"),
  );
  console.log(`wrote ${rows.length} methods to ${rustFile}`);
}
