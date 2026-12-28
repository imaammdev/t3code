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

// The SQL the original reads thread shells with, compiled by the original's own
// stores against a database that only takes notes. Each `?` is named by what
// the original bound there, or carries the constant it bound.
async function shellStatements() {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const Digest = await effect("crypto/Digest");
  const Reactivity = await effect("reactivity/Reactivity");
  const SqlClient = await effect("sql/SqlClient");
  const Statement = await effect("sql/Statement");
  const ProjectionStore = await load("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const ProjectStore = await load("apps/server/src/orchestration-v2/ProjectStore.ts");

  // One running thread that is a fork, so no read the original can skip is skipped.
  const names = new Map([
    ['["$thread"]', "threadIds"],
    ['["$fork"]', "forkIds"],
    ['["$run"]', "activeRunIds"],
    ['{"$source":7}', "sourceLimits"],
  ]);
  const thread = { thread_id: "$thread", inherits_history: 0, active_run_id: null };
  const fork = {
    thread_id: "$fork",
    inherits_history: 1,
    active_run_id: "$run",
    active_run_status: "running",
  };
  const notes = [];
  const answer = (sql) => {
    if (sql.includes("AS inherits_history")) return rows;
    if (sql.includes("AS source_ordinal")) {
      return [{ thread_id: "$fork", source_thread_id: "$source", source_ordinal: 7 }];
    }
    return [];
  };
  let rows = [];
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({
        sql,
        params: params.map((param) =>
          names.has(param) ? { bind: names.get(param) } : { value: param },
        ),
      });
      return answer(sql);
    });
  const connection = {
    execute,
    executeRaw: execute,
    executeValues: execute,
    executeValuesUnprepared: execute,
    executeUnprepared: execute,
  };
  const sqlLayer = Layer.effect(
    SqlClient.SqlClient,
    SqlClient.make({
      acquirer: Effect.succeed(connection),
      compiler: Statement.makeCompilerSqlite(),
      spanAttributes: [],
    }),
  ).pipe(Layer.provideMerge(Reactivity.layer));
  const digestLayer = Layer.succeed(Digest.Digest, {});
  const context = await Effect.runPromise(
    Effect.scoped(
      Layer.build(
        Layer.mergeAll(ProjectionStore.layer, ProjectStore.layer).pipe(
          Layer.provideMerge(Layer.mergeAll(sqlLayer, digestLayer)),
        ),
      ),
    ),
  );
  const projection = Context.get(context, ProjectionStore.ProjectionStoreV2);
  const projects = Context.get(context, ProjectStore.ProjectStoreV2);
  const record = async (read) => {
    notes.length = 0;
    await Effect.runPromiseExit(read);
    return notes.filter(({ sql }) => /^\s*(--.*\s*)*(SELECT|WITH)/.test(sql)).slice();
  };
  // The ids bound for the fork-only reads differ from the thread list, so ask for each alone.
  rows = [fork];
  const forked = await record(projection.readShellSnapshot({ location: "active" }));
  const named = (reads, text) => {
    const found = reads.filter(({ sql }) => sql.includes(text));
    if (found.length !== 1) throw new Error(`${found.length} statements contain ${text}`);
    return found[0];
  };
  const listed = (read) => ({
    ...read,
    params: read.params.map((param) => (param.bind === "forkIds" ? { bind: "threadIds" } : param)),
  });
  rows = [thread];
  const idle = await record(projection.readShellSnapshot({ location: "active" }));
  const statements = {
    threads: named(idle, "AS inherits_history"),
    forks: named(forked, "AS source_ordinal"),
    forkRuns: named(forked, "AS rolled_back_at"),
    itemCounts: named(idle, "FROM orchestration_v2_projection_thread_item_counts totals"),
    providerThreads: named(idle, "FROM orchestration_v2_projection_provider_threads\n"),
    pendingItems: named(idle, "AS owed_delivery"),
    pendingItemsWithRunning: listed(named(forked, "AS owed_delivery")),
    index: named(await record(projection.listActiveShellIndex()), "AS may_be_live"),
    projects: named(await record(projects.listShells()), "FROM projection_projects"),
  };
  for (const [name, { params }] of Object.entries(statements)) {
    const unnamed = params.filter((param) => String(param.value).includes("$thread"));
    if (unnamed.length > 0) throw new Error(`${name} binds an id with no name`);
  }
  return {
    statements,
    projectionSchemaVersion: ProjectionStore.ORCHESTRATION_V2_PROJECTION_SCHEMA_VERSION,
  };
}

// The tables and indexes those statements name, as the original's migrations leave them, for the
// Rust tests to run the statements against.
async function stateTables(statements) {
  const Effect = await effect("Effect");
  const SqlClient = await effect("sql/SqlClient");
  const References = await effect("References");
  const Sqlite = await load("apps/server/src/persistence/Sqlite.ts");
  const text = Object.values(statements)
    .map(({ sql }) => sql)
    .join("\n");
  const named = new Set(text.match(/\b(?:orchestration|projection)_\w+/g));
  // Read by statements written in Rust.
  for (const name of [
    "orchestration_events",
    "idx_orchestration_events_application_high_water",
    "orchestration_v2_projection_metadata",
  ])
    named.add(name);
  const rows = await Effect.runPromise(
    Effect.gen(function* () {
      const sql = yield* SqlClient.SqlClient;
      return yield* sql`SELECT name, sql FROM sqlite_master
        WHERE sql IS NOT NULL AND type IN ('table', 'index') ORDER BY type DESC, name`;
    }).pipe(
      Effect.provide(Sqlite.layerMemory),
      Effect.scoped,
      Effect.provideService(References.MinimumLogLevel, "None"),
    ),
  );
  return rows.filter(({ name }) => named.has(name)).map(({ sql }) => `${sql};\n`);
}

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

  // What the two startup streams need: the digests that gate a compact config,
  // how a shell row is ordered and shortened, and the tool names a row reads.
  const shellWire = await load("packages/contracts/src/orchestrationV2ShellWire.ts");
  const orchestration = await load("packages/contracts/src/orchestrationV2.ts");
  const tools = await load("packages/shared/src/t3McpToolPresentation.ts");
  const shellFields = Object.keys(orchestration.OrchestrationV2ThreadShell.fields);
  const policyOf = (fields, policy) =>
    Object.fromEntries(fields.map((field) => [field, policy[field]]));
  const { statements, projectionSchemaVersion } = await shellStatements();
  // Two key lists the contracts keep private. The digest covers both, so a
  // list read wrongly stops the export.
  const { canonicalJsonDigest } = await load("packages/contracts/src/canonicalDigest.ts");
  const settingsSource = NodeFS.readFileSync(
    NodePath.join(repoRoot, "packages/contracts/src/settings.ts"),
    "utf8",
  );
  const privateList = (name) => {
    const list = new RegExp(`const ${name}\\b[^\\[]*\\[([^\\]]*)\\]`).exec(settingsSource);
    if (list === null) throw new Error(`${name} is not in settings.ts`);
    return [...list[1].matchAll(/"([^"]+)"/g)].map((match) => match[1]);
  };
  const nestedSettings = privateList("SPARSE_NESTED_SETTINGS_KEYS").sort();
  const digest = canonicalJsonDigest({
    defaults: JSON.parse(
      NodeFS.readFileSync(NodePath.join(directory, "settings.defaults.json"), "utf8"),
    ),
    nested: nestedSettings,
    legacy: privateList("LEGACY_PROJECT_OVERRIDE_KEYS"),
  });
  if (digest !== settings.SERVER_SETTINGS_DEFAULTS_DIGEST) {
    throw new Error("the sparse settings rules no longer match their digest");
  }
  write("startup.json", {
    keybindingsDefaultsDigest: keybindings.KEYBINDINGS_DEFAULTS_DIGEST,
    settingsDefaultsDigest: settings.SERVER_SETTINGS_DEFAULTS_DIGEST,
    nestedSettings,
    projectionSchemaVersion,
    threadShell: policyOf(shellFields, shellWire.THREAD_SHELL_WIRE_POLICY),
    projectShell: shellWire.PROJECT_SHELL_WIRE_POLICY,
    pendingTaskFields: Object.keys(
      orchestration.OrchestrationV2PendingBackgroundTask.members[0].fields,
    ),
    t3Tools: [...tools.T3_MCP_TOOL_NAMES],
  });
  write("shell-queries.json", statements);
  NodeFS.writeFileSync(
    NodePath.join(directory, "state-tables.sql"),
    [
      "-- @generated by rust/tools/export-contract.mjs from the original's migrations. Do not edit.\n",
      ...(await stateTables(statements)),
    ].join(""),
  );
  console.log(`shell: ${shellFields.length} fields, ${Object.keys(statements).length} queries`);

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
