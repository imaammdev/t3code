// Exports the TypeScript server's wire contract as one JSON document, so the
// Rust side is generated from (and checked against) the same definitions
// instead of a hand copy.
//   node export-contract.mjs <repo-root> <out.json> [<methods.rs>]

import * as NodeModule from "node:module";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { exportAuth } from "./export-auth.mjs";
import { exportClaude } from "./export-claude.mjs";
import { exportCleanup } from "./export-cleanup.mjs";
import { exportCommands, PORTED_COMMANDS } from "./export-commands.mjs";
import { exportGit } from "./export-git.mjs";
import { exportLive } from "./export-live.mjs";
import { exportProviders } from "./export-providers.mjs";
import { exportSettings } from "./export-settings.mjs";
import { exportThread } from "./export-thread.mjs";
import { exportTurns } from "./export-turns.mjs";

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

async function sqlLayerOver(connection) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Reactivity = await effect("reactivity/Reactivity");
  const SqlClient = await effect("sql/SqlClient");
  const Statement = await effect("sql/Statement");
  return Layer.effect(
    SqlClient.SqlClient,
    SqlClient.make({
      acquirer: Effect.succeed(connection),
      compiler: Statement.makeCompilerSqlite(),
      spanAttributes: [],
    }),
  ).pipe(Layer.provideMerge(Reactivity.layer));
}

// The SQL the original lists sign-ins and finds a folder's project with, taken from its own stores
// the same way.
async function storeStatements() {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const DateTime = await effect("DateTime");
  const PairingLinks = await load("apps/server/src/persistence/AuthPairingLinks.ts");
  const Sessions = await load("apps/server/src/persistence/AuthSessions.ts");
  const Devices = await load("apps/server/src/persistence/AuthConnectDevices.ts");
  const Projects = await load("apps/server/src/orchestration-v2/ProjectStore.ts");
  const notes = [];
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({ sql, params });
      return [];
    });
  const connection = {
    execute,
    executeRaw: execute,
    executeValues: execute,
    executeValuesUnprepared: execute,
    executeUnprepared: execute,
  };
  const context = await Effect.runPromise(
    Effect.scoped(
      Layer.build(
        Layer.mergeAll(PairingLinks.layer, Sessions.layer, Devices.layer, Projects.layer).pipe(
          Layer.provideMerge(await sqlLayerOver(connection)),
        ),
      ),
    ),
  );
  const now = DateTime.makeUnsafe(0);
  const session = "00000000-0000-4000-8000-000000000000";
  const names = new Map([
    [DateTime.formatIso(now), "now"],
    [session, "session"],
    ["/$root", "workspaceRoot"],
  ]);
  const record = async (call) => {
    notes.length = 0;
    await Effect.runPromise(call);
    const found = notes.filter(({ sql }) => /^\s*(SELECT|UPDATE)/.test(sql));
    if (found.length !== 1) throw new Error(`${found.length} statements where one was expected`);
    const params = found[0].params.map((param) => {
      if (!names.has(param)) throw new Error(`a statement binds ${param}`);
      return names.get(param);
    });
    return { sql: found[0].sql, params };
  };
  const sessions = Context.get(context, Sessions.AuthSessionRepository);
  return {
    pairingLinks: await record(
      Context.get(context, PairingLinks.AuthPairingLinkRepository).listActive({ now }),
    ),
    sessions: await record(sessions.listActive({ now, connectedSessionIds: [session] })),
    connectDevices: await record(Context.get(context, Devices.AuthConnectDeviceRepository).list()),
    connected: await record(
      sessions.setLastConnectedAt({ sessionId: session, lastConnectedAt: now }),
    ),
    projectAt: await record(
      Context.get(context, Projects.ProjectStoreV2).findActiveByWorkspaceRoot("/$root"),
    ),
  };
}

// The SQL the original reads thread shells with, compiled by the original's own
// stores against a database that only takes notes. Each `?` is named by what
// the original bound there, or carries the constant it bound.
async function shellStatements() {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const Digest = await effect("crypto/Digest");
  const ProjectionStore = await load("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const ProjectStore = await load("apps/server/src/orchestration-v2/ProjectStore.ts");

  // One running thread that is a fork, so no read the original can skip is skipped.
  const names = new Map([
    ['["$thread"]', "threadIds"],
    ['["$fork"]', "forkIds"],
    ['["$run"]', "activeRunIds"],
    ['{"$source":7}', "sourceLimits"],
    ["$member", "memberId"],
    ["$project", "projectId"],
    ["$settled", "settledBefore"],
    ["$after", "threadAfter"],
    [50, "limit"],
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
  const sqlLayer = await sqlLayerOver(connection);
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
  const family = await record(
    projection.readShellSnapshot({ location: "active", familyOf: "$member" }),
  );
  const archive = await record(projection.readShellSnapshot({ location: "archive" }));
  const older = {};
  for (const [scope, projectIds] of [
    ["", undefined],
    ["InProjects", ["$project"]],
  ])
    for (const [from, threadId] of [
      ["Below", undefined],
      ["After", "$after"],
    ])
      for (const [kind, limit] of [
        ["Threads", 50],
        ["Counts", 0],
      ]) {
        const before = { settledAt: "$settled", ...(threadId === undefined ? {} : { threadId }) };
        const query = { before, limit, ...(projectIds === undefined ? {} : { projectIds }) };
        const reads = await record(projection.listOlderSettledThreads(query));
        older[`older${kind}${from}${scope}`] = named(reads, "WITH older AS");
      }
  const statements = {
    ...older,
    threads: named(idle, "AS inherits_history"),
    familyThreads: named(family, "AS inherits_history"),
    archivedThreads: named(archive, "AS inherits_history"),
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
  const named = new Set(
    text.match(/\b(?:idx_orchestration|orchestration|projection|scheduled_task|mcp_app)_?\w+/g),
  );
  // Read by statements written in Rust.
  for (const name of [
    "orchestration_events",
    "idx_orchestration_events_application_high_water",
    "orchestration_v2_projection_metadata",
    "auth_sessions",
    "auth_pairing_links",
    "auth_connect_devices",
    "pending_settle_scripts",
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

// What the other calls a client makes while it starts need: the payloads they take, how a project's
// icon is found and served, how sign-ins are listed, and which files git counts lines of.
async function exportCalls({ write, sourceOf, privateList }) {
  const projectFile = await load("packages/contracts/src/t3ProjectFile.ts");
  const favicon = await load("packages/shared/src/projectFavicon.ts");
  const media = await load("packages/shared/src/mediaPreview.ts");
  const auth = await load("packages/contracts/src/auth.ts");
  const environmentAuth = await load("apps/server/src/auth/EnvironmentAuth.ts");
  const pairingLinks = await load("apps/server/src/persistence/AuthPairingLinks.ts");
  const { isBinaryFormat } = await load("apps/server/src/vcs/binaryFormatDiff.ts");
  const requireFromServer = NodeModule.createRequire(
    NodePath.join(repoRoot, "apps/server/package.json"),
  );
  const fromServer = (name) => import(NodeURL.pathToFileURL(requireFromServer.resolve(name)).href);
  const { characterEntities } = await fromServer("character-entities");
  const { characterEntitiesLegacy } = await fromServer("character-entities-legacy");

  const RESOLVER = "apps/server/src/project/ProjectFaviconResolver.ts";
  const resolver = sourceOf(RESOLVER);
  const c1 = /HTML_C1_REPLACEMENTS[^{]*(\{[^}]*\})/.exec(
    resolver.slice(resolver.indexOf("const HTML_C1_REPLACEMENTS")),
  );
  const alphabet = /BASE64URL_ALPHABET = "([^"]+)"/.exec(
    sourceOf("packages/contracts/src/auth.ts"),
  );
  // Every extension the classifiers name, asked of the original one by one.
  const extensions = new Set(
    ["filePreview", "mediaPreview", "video", "image"]
      .flatMap((name) => [
        ...sourceOf(`packages/shared/src/${name}.ts`)
          .toLowerCase()
          .matchAll(/[a-z0-9-]+/g),
      ])
      .map(([word]) => word),
  );
  const letters = "abcdefghijklmnopqrstuvwxyz0123456789";
  for (const a of letters)
    for (const b of ["", ...letters]) for (const c of ["", ...letters]) extensions.add(a + b + c);
  const definitions = (tag) => methods[tag].payload.definitions;
  const payloads = {};
  for (const tag of [
    "assets.createUrl",
    "projects.readFile",
    "server.getProviderRuntimeModeLimits",
    "server.reportClientActivity",
    "subscribeVcsStatus",
    "orchestration.subscribeThread",
    "orchestration.subscribePromptSuggestion",
    "orchestration.getThreadProjection",
    "orchestration.getThreadTitles",
    "orchestration.getThreadLinkMetadata",
    "orchestration.getTurnItem",
    "orchestration.getThreadFamily",
    "orchestration.getArchivedShellSnapshot",
    "orchestration.getOlderSettledThreads",
  ]) {
    if (Object.keys(definitions(tag)).length > 0) throw new Error(`${tag} has shared definitions`);
    payloads[tag] = methods[tag].payload.schema;
  }
  const commands = methods["orchestration.dispatchCommand"].payload.schema.anyOf;
  const shared = definitions("orchestration.dispatchCommand");
  // A definition within itself is left open: it holds documents only the server reads.
  const inlined = (value, known, within = []) => {
    if (Array.isArray(value)) return value.map((item) => inlined(item, known, within));
    if (value === null || typeof value !== "object") return value;
    const name = /^#\/(?:\$defs|definitions)\/(.+)$/.exec(value.$ref ?? "")?.[1];
    if (name === undefined)
      return Object.fromEntries(
        Object.entries(value).map(([key, item]) => [key, inlined(item, known, within)]),
      );
    return within.includes(name) ? {} : inlined(known[name], known, [...within, name]);
  };
  const mutations = methods["projects.mutate"].payload.schema.anyOf;
  for (const schema of [...commands, ...mutations]) {
    const type = schema.properties.type.enum[0];
    if (!PORTED_COMMANDS.includes(type)) continue;
    // Only the server sets this, and the Rust server refuses a command with it.
    delete schema.properties.initialMessage;
    payloads[type] = inlined(schema, shared);
  }
  for (const tag of [
    "orchestration.launchThread",
    "subscribeWorktreeSetup",
    "worktreeSetup.cancel",
  ]) {
    payloads[tag] = inlined(methods[tag].payload.schema, definitions(tag));
  }
  // Letters that differ only by case or accent share a group, as `localeCompare` ranks them.
  const base = new Intl.Collator("en", { sensitivity: "base" });
  const collation = [];
  for (const letter of Array.from({ length: 0x17f }, (_, index) =>
    String.fromCharCode(1 + index),
  ).toSorted((a, b) => a.localeCompare(b, "en"))) {
    const last = collation.at(-1);
    if (last !== undefined && base.compare(last[0], letter) === 0) last.push(letter);
    else collation.push([letter]);
  }
  const { projectAt, ...access } = await storeStatements();
  write("startup-calls.json", {
    payloads,
    collation: collation.map((group) => group.join("")),
    projectFile: {
      name: projectFile.T3_PROJECT_FILE_NAME,
      schema: Schema.toJsonSchemaDocument(projectFile.T3ProjectFile).schema,
    },
    favicon: {
      candidates: privateList("FAVICON_CANDIDATES", RESOLVER),
      sourceFiles: privateList("ICON_SOURCE_FILES", RESOLVER),
      fallbacks: privateList("FALLBACK_FAVICON_CANDIDATES", RESOLVER),
      missing: favicon.PROJECT_FAVICON_FALLBACK_MARKER,
      mimeTypes: Object.fromEntries(
        favicon.PROJECT_FAVICON_EXTENSIONS.map((extension) => [
          extension,
          media.mediaMimeTypeFromExtension(extension),
        ]),
      ),
      expressionKeywords: privateList("JS_EXPRESSION_KEYWORDS", RESOLVER),
      statementHeads: privateList("JS_STATEMENT_HEAD_KEYWORDS", RESOLVER),
      entities: characterEntities,
      legacyEntities: characterEntitiesLegacy,
      c1Replacements: Object.fromEntries(
        [...c1[1].matchAll(/(0x\w+): (0x\w+)/g)].map(([, from, to]) => [Number(from), Number(to)]),
      ),
    },
    projectAt,
    access: {
      statements: access,
      legacyScopes: auth.authScopeResponse(AuthEnvironmentScope.literals).scopes,
      codeAlphabet: auth.PAIRING_CODE_ALPHABET,
      thumbprintAlphabet: alphabet[1],
      hiddenSubject: environmentAuth.INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT,
      hiddenSubjectPrefix: pairingLinks.MCP_APPROVAL_SUBJECT_PREFIX,
    },
    binaryExtensions: [...extensions].filter((name) => isBinaryFormat(`x.${name}`)).sort(),
  });
  write("startup-cases.json", {
    remotes: await remoteCases(),
    iconSources: await iconSourceCases(resolver, { characterEntities, characterEntitiesLegacy }),
    verificationCodes: Object.fromEntries(
      ["", "short", "AZaz09-_", "fixture+/key"].map((key) => [
        key,
        auth.connectDeviceVerificationCode(key),
      ]),
    ),
    sortedNames: [
      ..."b a B A _z -y .x 10 9 a.b a-b a_b ab a/b é e f src/a.rs src/A.rs Src/b.rs src.rs".split(
        " ",
      ),
      ..."README.md readme.txt ~x #x x~ xé xe xf package.json packages/a".split(" "),
      "a b",
      "new name",
      "new\nname",
      "new/",
    ].toSorted((a, b) => a.localeCompare(b, "en")),
    binaryNames: Object.fromEntries(
      [
        "a.PNG",
        "a.png.txt",
        "png",
        "a.svg",
        "a.db",
        "a.webm-audio",
        ".zip",
        "d.zip/a",
        "é.pdf",
      ].map((name) => [name, isBinaryFormat(name)]),
    ),
  });
}

// Inputs with the answers the original's own code gives, for the Rust tests.
async function remoteCases() {
  const { sourceControlDefinitions } = await load(
    "apps/server/src/sourceControl/sourceControlDefinitions.ts",
  );
  const hosts = [
    ..."github.com GitHub.com ssh.github.com team.ghe.com github.example.com my-github.example.com".split(
      " ",
    ),
    ..."gitlab.com altssh.gitlab.com gitlab.example.com bitbucket.org altssh.bitbucket.org".split(
      " ",
    ),
    ..."bitbucket.example.com dev.azure.com ssh.dev.azure.com team.visualstudio.com codeberg.org".split(
      " ",
    ),
    ..."gitea.example.com forgejo.example.com git.cafe staging.git.cafe git.example.com localhost".split(
      " ",
    ),
    ..."source.tanstack.com origin.cursor.com notgithub.com github.com.example.com 10.0.0.1 [::1]".split(
      " ",
    ),
  ];
  const urls = hosts.flatMap((host) => [
    `https://${host}/a/b.git`,
    `https://user:pw@${host}/a/b`,
    `http://${host}:8080/a/b.git`,
    `https://${host}/scm/KEY/slug.git`,
    `https://${host}/mount/projects/KEY/repos/slug`,
    `https://${host}`,
    `ssh://git@${host}:2222/a/b.git`,
    `git@${host}:a/b.git`,
    `${host}:a/b.git`,
    `git://${host}/a/b`,
  ]);
  urls.push(
    ..."/srv/git/a.git ../a.git file:///srv/a.git C:\\repo C:/repo a::b git@host::x -a@b:c".split(
      " ",
    ),
    ..."git@[::1]:a/b git@github.com:/a/b git@github.com: @github.com:a/b https:// github.com/a/b".split(
      " ",
    ),
    ..."user@name@github.com:a/b git@github.com:22:a/b ssh://github.com https://github.com:443/a/b".split(
      " ",
    ),
    "",
    " git@github.com:a/b ",
    "git@github.com:a b/c d",
  );
  return Object.fromEntries(
    urls.map((url) => [url, sourceControlDefinitions.recognizeRemote(url) ?? null]),
  );
}

async function iconSourceCases(resolver, entities) {
  // The scanner is private, so its own source text is run here.
  const start = resolver.indexOf("// A quote opens a value only right after");
  const end = resolver.indexOf("export class ProjectFaviconResolutionError");
  const scannerStart = resolver.indexOf("export function decodeHtmlAttribute");
  const scannerEnd = resolver.indexOf("export const optionOnNotFound");
  if ([start, end, scannerStart, scannerEnd].includes(-1))
    throw new Error("the icon scanner moved");
  const code = NodeModule.stripTypeScriptTypes(
    `${resolver.slice(start, end)}\n${resolver.slice(scannerStart, scannerEnd)}`.replaceAll(
      /^export /gm,
      "",
    ),
  );
  const extract = new Function(
    "characterEntities",
    "characterEntitiesLegacy",
    `${code}\nreturn extractIconHrefs;`,
  )(entities.characterEntities, entities.characterEntitiesLegacy);
  const link = (attributes) => `<link ${attributes}>`;
  const sources = [
    link('rel="icon" href="/a.svg"'),
    link("rel=icon href=/a.svg"),
    link("rel=icon href=/a.svg/"),
    link("rel='shortcut icon' href='a b.svg'"),
    link('rel="iconic" href="/a.svg"'),
    link('rel="mask-icon" href="/a.svg"'),
    link('REL="ICON" HREF="/A.svg?v=1#x"'),
    link('href="/a.svg" rel="apple icon"'),
    link('rel="stylesheet" rel="icon" href="/a.svg"'),
    link('rel="icon" href="?v=1"'),
    link('rel="icon" href=""'),
    link('rel="icon"'),
    link('data-x="a>b" rel="icon" href="/a.svg"'),
    link('rel="icon" title="x href="/a.svg"'),
    link("rel = icon href = {logo}"),
    link('rel="icon" href="{logo}"'),
    link(
      'rel="&#105;con" href="/a&amp;b&sol;c&#x2f;d&#47e&copy&copy=1&copyx&notin;&bogus;&#0;&#128;&#x110000;"',
    ),
    "<linkrel='icon' href='/a.svg'>",
    "<link\nrel='icon'\n\thref='/a.svg'\n/>",
    "<link rel='icon' <link rel='icon' href='/b.svg'>",
    "<link rel='icon' href='/unclosed.svg>",
    "<!-- <link rel='icon' href='/no.svg'> --><link rel='icon' href='/yes.svg'>",
    "<!--><link rel='icon' href='/yes.svg'>",
    "<!---><link rel='icon' href='/yes.svg'>",
    "<!-- a --!><link rel='icon' href='/yes.svg'>",
    "<!-- open <link rel='icon' href='/no.svg'>",
    '<Link rel="icon" href="/component.svg" />',
    '<link rel="icon" href={`/x.svg`} />',
    '{ rel: "icon", href: "/a.svg" }',
    "{ 'rel': 'shortcut icon', 'href': '/a.svg' }",
    '{ href: "/a.svg", rel: "icon" }, { rel: "icon", href: "/b.svg" }',
    '{ rel: "iconic", href: "/a.svg" }',
    '{ xrel: "icon", href: "/a.svg" }',
    '{ rel: "icon", xhref: "/a.svg" }',
    '{ rel: "icon", href: "/a\\"b\\c.svg?v=1" }',
    "{ rel: \"icon\", href: '/it\\'s.svg' }",
    '{/* x */rel: "icon",/* y */href: "/a.svg" }',
    '// { rel: "icon", href: "/no.svg" }\n{ rel: "icon", href: "/yes.svg" }',
    '/* { rel: "icon", href: "/no.svg" } */',
    'const u = "http://x"; const v = { rel: "icon", href: "/a.svg" };',
    'const r = /[/*]/; const v = { rel: "icon", href: "/a.svg" }; // */',
    'if (x) /\\/*/.test(y); const v = { rel: "icon", href: "/a.svg" };',
    'a / b; // c\nconst v = { rel: "icon", href: "/a.svg" };',
    'x = a++ / 2 /* { rel: "icon", href: "/no.svg" } */;',
    "const t = `// ${a /* ` */} /* `; const v = { rel: 'icon', href: '/a.svg' };",
    'return <p>// text {/* { rel: "icon", href: "/no.svg" } */} <link rel="icon" href="/a.svg" /></p>;',
    'return <><a href="//x">/* text</a><link rel="icon" href="/a.svg"/></>;',
    'const f = <T,>(x: T) => x; // <link rel="icon" href="/no.svg">',
    'const f = <T extends object>(x: T) => x; // <link rel="icon" href="/no.svg">',
    'const x = a < b; // <link rel="icon" href="/no.svg">',
    'const s = "unclosed\n// <link rel=icon href=/no.svg>\n<link rel="icon" href="/a.svg">',
    'yield /* c */ <link rel="icon" href="/a.svg" />',
    'obj.return / 2 // <link rel="icon" href="/no.svg">',
    "/* never closed { rel: 'icon', href: '/no.svg' }",
    'rel: "icon", href: "/top.svg"',
    '{ rel: "icon"\n, href\t:\n"/spaced.svg" }',
  ];
  return sources.flatMap((source) =>
    [true, false].map((html) => ({ source, html, hrefs: [...extract(source, html)] })),
  );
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
  const write = (name, value, indent = 2) =>
    NodeFS.writeFileSync(
      NodePath.join(directory, name),
      `${JSON.stringify(value, null, indent)}\n`,
    );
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
  const sourceOf = (relative) => NodeFS.readFileSync(NodePath.join(repoRoot, relative), "utf8");
  const SETTINGS_SOURCE = "packages/contracts/src/settings.ts";
  const privateList = (name, file = SETTINGS_SOURCE) => {
    const list = new RegExp(`const ${name}\\b[^\\[]*\\[([^\\]]*)\\]`).exec(sourceOf(file));
    if (list === null) throw new Error(`${name} is not in ${file}`);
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
  const commandStatements = await exportCommands({ effect, load, sourceOf, sqlLayerOver, write });
  const cleanupStatements = await exportCleanup({ effect, load, sourceOf, sqlLayerOver, write });
  const authStatements = await exportAuth({ effect, load, sourceOf, sqlLayerOver, write });
  const threadStatements = await exportThread({ effect, load, sourceOf, sqlLayerOver, write });
  const turnStatements = await exportTurns({ effect, load, sourceOf, sqlLayerOver, write });
  await exportGit({ load, sourceOf, write });
  exportLive({ sourceOf, write });
  const fromServer = (name) => import(NodeURL.pathToFileURL(requireFromServer.resolve(name)).href);
  await exportProviders({ effect, fromServer, load, privateList, sourceOf, write });
  await exportClaude({ effect, fromServer, load, repoRoot, sourceOf, write });
  await exportSettings({ effect, load, sourceOf, write });
  NodeFS.writeFileSync(
    NodePath.join(directory, "state-tables.sql"),
    [
      "-- @generated by rust/tools/export-contract.mjs from the original's migrations. Do not edit.\n",
      ...(await stateTables({
        ...statements,
        ...threadStatements,
        ...commandStatements,
        ...cleanupStatements,
        ...authStatements,
        ...turnStatements,
      })),
    ].join(""),
  );
  console.log(`shell: ${shellFields.length} fields, ${Object.keys(statements).length} queries`);

  await exportCalls({ write, sourceOf, privateList });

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
