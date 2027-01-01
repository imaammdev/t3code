// What reading and writing settings.json and keybindings.json needs from the
// TypeScript source: the schemas as numbered nodes the Rust side walks the way
// Effect does, the rules kept in private constants, and worked examples.

import { exportSettingsCases } from "./export-settings-cases.mjs";

/** Each conversion is recognised by its source, so a new one stops the export. */
const CONVERSIONS = [
  ["Effect.succeed(trim(value))", () => "trim"],
  ["self => self.trim()", () => "trim"],
  ["Effect.succeed(trimAsciiWhitespace(value))", () => "trimAscii"],
  ["Predicate.isNotUndefined", (probe) => ({ default: probe() })],
  ["Effect.succeed(input) : fallback", (probe) => ({ default: probe() })],
  ["() => undefined", () => "undefined"],
  ["() => Option.some(t)", () => "undefined"],
  ["raw.instanceId ??", () => "modelSelection"],
  ["coerceLegacyOptionsObjectToArray(", () => "optionsArray"],
  ["canonicalSelectionsToLegacyObject(", () => "unused"],
  ["value.customInstructions", () => "unused"],
  ["? Option.some(raw.value) : Option.none()", () => "omitNull"],
  [": Option.none()", (_probe, link) => (link.fallible ? "validOrAbsent" : "pass")],
  ["function Number()", () => "pass"],
  ["Duration_.millis(i)", () => "pass"],
  ["Duration_.toMillis(a)", () => "pass"],
  ["value: secret, sensitive: true", () => "variableIn"],
  ['value: "", secret: value', () => "variableOut"],
  ["value !== undefined)", () => "pass"],
  ['value : "off"', () => ({ validOr: "off" })],
  ['typeof value === "string")', () => "strings"],
  ["repo_conventions", () => "writingStyle"],
  ["decodeValue(raw)) ? raw : null", () => ({ validOr: null })],
  ["decodeValue(raw.value)) ? raw.value : null", () => ({ validOr: null, absent: null })],
  ["(tier) => tier", () => "pass"],
  ["(raw) => raw", () => "pass"],
  ["(values) => values", () => "pass"],
  ['? "paragraph" : mode', () => ({ replace: ["token", "paragraph"] })],
  ["instanceId: value.instanceId", () => "pass"],
];

const DECODED_PAYLOADS = [
  "server.updateSettings",
  "server.upsertKeybinding",
  "server.removeKeybinding",
  "projects.mutate",
  "server.refreshProviders",
  "filesystem.browse",
  "filesystem.getMetadata",
  "git.runStackedAction",
  "orchestration.getFullThreadDiff",
  "orchestration.getTurnDiff",
  "orchestration.getWorktreeThreadIds",
  "projects.createNew",
  "projects.ensureScratch",
  "projects.listEntries",
  "projects.listIgnoredFiles",
  "projects.searchContents",
  "projects.searchEntries",
  "projects.writeFile",
  "review.getBranchCommits",
  "review.getDiffFileContents",
  "review.getDiffPreview",
  "subscribeVcsBranch",
  "subscribeVcsStatus",
  "subscribeWorktreeSetup",
  "vcs.createRef",
  "vcs.createWorktree",
  "vcs.init",
  "vcs.listRefs",
  "vcs.pull",
  "vcs.refreshBranch",
  "vcs.refreshStatus",
  "vcs.removeWorktree",
  "vcs.switchRef",
  "workspace.layoutCommands",
  "workspace.listFolders",
  "workspace.scanFolders",
  "workspace.taskFolder",
  "worktreeSetup.cancel",
];

export async function exportSettings({ effect, load, sourceOf, write }) {
  const Schema = await effect("Schema");
  const SchemaAST = await effect("SchemaAST");
  const SchemaIssue = await effect("SchemaIssue");
  const SchemaTransformation = await effect("SchemaTransformation");
  const Effect = await effect("Effect");
  const Option = await effect("Option");
  const Cause = await effect("Cause");
  const settings = await load("packages/contracts/src/settings.ts");
  const keybindingContracts = await load("packages/contracts/src/keybindings.ts");
  const { WsRpcGroup } = await load("packages/contracts/src/rpc.ts");
  const { ProjectId } = await load("packages/contracts/src/baseSchemas.ts");
  const { ProviderInstanceId } = await load("packages/contracts/src/providerInstance.ts");
  const { SecretReference } = await load("packages/contracts/src/secretReference.ts");
  const model = await load("packages/contracts/src/model.ts");
  const keybindings = await load("packages/shared/src/keybindings.ts");
  const activity = await load("packages/shared/src/backgroundActivitySettings.ts");
  const Duration = await effect("Duration");
  const { T3ProjectFile } = await load("packages/contracts/src/t3ProjectFile.ts");
  const secretProviders = await load("packages/secret-provider-definitions/src/registry.ts");

  // The union the file accepts for a retired mode is private to the server.
  const SERVER = "apps/server/src/serverSettings.ts";
  const between = (source, start, end) => {
    const from = source.indexOf(start);
    const to = source.indexOf(end, from);
    if (from < 0 || to < 0) throw new Error(`${start} is not in the source`);
    return source.slice(from, to);
  };
  const persisted = new Function(
    "Schema",
    "SchemaTransformation",
    "Effect",
    "ResponseStreamingMode",
    "ServerSettings",
    "ProjectId",
    "keepUnknownOverrideKeys",
    "ProjectSettingsOverrides",
    `${between(sourceOf(SERVER), "const PersistedResponseStreamingMode", "// Parse first").replaceAll(" as const", "")}
     return PersistedServerSettings;`,
  )(
    Schema,
    SchemaTransformation,
    Effect,
    settings.ResponseStreamingMode,
    settings.ServerSettings,
    ProjectId,
    settings.keepUnknownOverrideKeys,
    settings.ProjectSettingsOverrides,
  );

  const reservedNames = new Function(
    `${between(sourceOf("packages/contracts/src/agentTools.ts"), "const T3_MCP_SERVER_NAME", "\n\nexport").replace(": ReadonlySet<string>", "")}
     return [...RESERVED_MCP_SERVER_NAMES];`,
  )();

  const format = SchemaIssue.defaultFormatter;
  const nodes = [];
  const numbers = new Map();
  const numberOf = (ast) => {
    const known = numbers.get(ast);
    if (known !== undefined) return known;
    const number = nodes.length;
    numbers.set(ast, number);
    nodes.push(null);
    nodes[number] = describe(ast);
    return number;
  };
  const convert = (link) => {
    const { transformation } = link;
    if (transformation._tag === "Middleware") return "pass";
    const getter = transformation.decode;
    if (getter._tag === "Passthrough") return "pass";
    const source = String(getter.transform)
      .replace(/\s+/g, " ")
      .replace(/\(raw(\.value)? \)/g, "raw$1");
    const probe = () => {
      const exit = Effect.runSync(getter.transform(Option.none()));
      const value = exit.value;
      const plain = JSON.parse(JSON.stringify(value));
      if (JSON.stringify(plain) !== JSON.stringify(value)) throw new Error("a default is not JSON");
      return plain;
    };
    const found = CONVERSIONS.find(([part]) => source.includes(part));
    if (!found) throw new Error(`an unknown conversion: ${source}`);
    return found[1](probe, { fallible: source.includes("decodeValue(") });
  };
  const message = (issue) => format(issue).split("\n  at ")[0];
  const filterMessage = (ast, check, sample) => {
    const issue = check.run(sample, ast, {});
    if (!issue) throw new Error("a sample that should fail passes its check");
    return message(new SchemaIssue.Filter(check, issue, sample, {}));
  };
  const checkOf = (ast, check) => {
    if (check._tag === "FilterGroup") return check.checks.flatMap((inner) => checkOf(ast, inner));
    const { representation, expected } = check.annotations ?? {};
    const text = expected === undefined ? undefined : `Expected ${expected}`;
    const id = representation?.id?.replace("effect/schema/", "");
    const payload = representation?.payload ?? {};
    if (id === "isPattern") {
      const { source, flags } = payload.regExp ?? payload;
      return [{ rule: "pattern", source, flags: flags ?? "", message: text }];
    }
    if (id) return [{ rule: id, ...payload, message: text }];
    if (expected === "a non-blank string") {
      const rule = check.run("\u00a0", ast, {}) === undefined ? "nonBlankAscii" : "nonBlank";
      return [{ rule, message: text }];
    }
    if (expected === "an array without holes") return [];
    const custom = customCheck(ast, check);
    if (!custom) throw new Error(`an unknown check: ${check.run}`);
    return [custom];
  };
  const samples = [
    ["reservedName", reservedNames[0], "ok-name"],
    ["notLocalHost", "local", "remote"],
    ["uniqueHosts", [{ id: "a" }, { id: "a" }], [{ id: "a" }]],
    [
      "idleWithinSession",
      { idleMinutes: 5, maxSessionMinutes: 5 },
      { idleMinutes: 1, maxSessionMinutes: 5 },
    ],
    ["customWords", [{ term: "a", aliases: ["A"] }], [{ term: "a", aliases: [] }]],
    ["plainUrl", "http://a.b/?q=1", "http://a.b/v1"],
    ["accountName", "a b", "team.1password.com"],
    ["turnRange", { fromTurnCount: 2, toTurnCount: 1 }, { fromTurnCount: 1, toTurnCount: 2 }],
  ];
  function customCheck(ast, check) {
    for (const [rule, bad, good] of samples) {
      try {
        if (check.run(good, ast, {}) !== undefined) continue;
        if (check.run(bad, ast, {}) === undefined) continue;
      } catch {
        continue;
      }
      return {
        rule,
        message: filterMessage(ast, check, bad).replace(
          bad,
          rule === "reservedName" ? "{name}" : bad,
        ),
      };
    }
    return null;
  }
  // How a union picks the members worth trying, as Effect's candidate index does.
  const typesOf = (ast) => {
    switch (ast._tag) {
      case "Null":
        return ["null"];
      case "Undefined":
        return ["undefined"];
      case "String":
      case "TemplateLiteral":
        return ["string"];
      case "Number":
        return ["number"];
      case "Boolean":
        return ["boolean"];
      case "Arrays":
        return ["array"];
      case "Objects":
        return ast.propertySignatures.length || ast.indexSignatures.length
          ? ["object"]
          : ["string", "number", "boolean", "object", "array"];
      case "Literal":
        return [typeof ast.literal];
      case "Union":
        return [...new Set(ast.types.flatMap(typesOf))];
      default:
        return ["null", "undefined", "string", "number", "boolean", "object", "array"];
    }
  };
  const decoderOf = (schema) => Schema.decodeUnknownExit(schema);
  const candidate = (type) => {
    const encoded = SchemaAST.toCandidate(type);
    if (encoded._tag === "Literal") return { literal: encoded.literal };
    const tags = SchemaAST.collectSentinels(encoded);
    return tags.length > 0
      ? { tags: tags.map(({ key, literal }) => [key, literal]) }
      : { types: typesOf(encoded) };
  };
  const describe = (ast) => {
    const node = { tag: ast._tag };
    const checks = (ast.checks ?? []).flatMap((check) => checkOf(ast, check));
    if (checks.length > 0) node.checks = checks;
    const before = (ast.encodingChecks ?? []).flatMap((check) => checkOf(ast, check));
    if (before.length > 0) node.encodingChecks = before;
    if (ast.encoding) {
      // As they run: from what is stored towards the type.
      node.links = ast.encoding
        .toReversed()
        .map((link) => ({ to: numberOf(link.to), convert: convert(link) }));
    }
    const expected = () =>
      format(new SchemaIssue.InvalidType(ast, undefined, {})).split(", got")[0];
    switch (ast._tag) {
      case "Objects":
        node.message = expected();
        node.fields = ast.propertySignatures.map(({ name, type }) => ({
          name,
          type: numberOf(type),
          ...(type.context?.isOptional === true && { optional: true }),
          ...(!type.encoding && type._tag !== "Suspend" && { plain: true }),
        }));
        if (ast.indexSignatures.length > 0) {
          node.rest = ast.indexSignatures.map(({ parameter, type }) => ({
            key: numberOf(parameter),
            type: numberOf(type),
          }));
        }
        break;
      case "Arrays":
        if (ast.elements.length > 0 || ast.rest.length !== 1) throw new Error("a tuple");
        node.message = expected();
        node.item = numberOf(ast.rest[0]);
        break;
      case "Union":
        node.message = format(new SchemaIssue.AnyOf(ast, [], undefined, {})).split(", got")[0];
        node.members = ast.types.map((type) => ({ type: numberOf(type), ...candidate(type) }));
        break;
      case "Literal":
        node.message = expected();
        node.literal = ast.literal;
        break;
      case "TemplateLiteral":
        node.message = Cause.squash(decoderOf(Schema.make(ast))("\0").cause).message;
        node.parts = ast.parts.map((part) =>
          part._tag === "Literal" ? part.literal : { type: numberOf(part) },
        );
        break;
      case "String":
      case "Number":
      case "Boolean":
      case "Null":
      case "Undefined":
        node.message = expected();
        break;
      case "Unknown":
      case "Declaration":
        node.tag = "Unknown";
        break;
      default:
        throw new Error(`an unknown schema node: ${ast._tag}`);
    }
    return node;
  };

  const payloadOf = (tag) => Schema.toCodecJson(WsRpcGroup.requests.get(tag).payloadSchema);
  const roots = {
    file: numberOf(persisted.ast),
    decode: numberOf(settings.ServerSettings.ast),
    encode: numberOf(SchemaAST.flip(settings.ServerSettings.ast)),
    providerInstanceId: numberOf(ProviderInstanceId.ast),
    secretReference: numberOf(SchemaAST.toType(SecretReference.ast)),
    keybindingRule: numberOf(keybindingContracts.KeybindingRule.ast),
    legacy: numberOf(
      Schema.Struct({
        providers: Schema.optionalKey(Schema.Record(Schema.String, Schema.Unknown)),
        bitbucket: Schema.optionalKey(Schema.Record(Schema.String, Schema.Unknown)),
        github: Schema.optionalKey(Schema.Record(Schema.String, Schema.Unknown)),
      }).ast,
    ),
    keybindingEntries: numberOf(Schema.Array(Schema.Unknown).ast),
    projectScripts: numberOf(settings.ServerSettings.fields.defaultProjectScripts.ast),
    modelSelection: numberOf(settings.ServerSettings.fields.defaultModelSelection.ast),
    payloads: {
      ...Object.fromEntries(DECODED_PAYLOADS.map((tag) => [tag, numberOf(payloadOf(tag).ast)])),
      projectFile: numberOf(T3ProjectFile.ast),
    },
    secretProviderConfigs: Object.fromEntries(
      secretProviders.builtInSecretProviderDefinitions.definitions.map((definition) => [
        definition.kind,
        numberOf(SchemaAST.toType(definition.configSchema.ast)),
      ]),
    ),
  };
  write("settings-codecs.json", { roots, nodes }, 0);

  const settingsSource = sourceOf("packages/contracts/src/settings.ts");
  const serverSource = sourceOf(SERVER);
  const list = (source, start) => {
    const found = new RegExp(
      `${start}[^\\[]*?(?:=|\\()\\s*(?:new Set\\()?\\s*\\[([^\\]]*)\\]`,
    ).exec(source);
    if (!found) throw new Error(`${start} is not in the source`);
    return [...found[1].matchAll(/"([^"]+)"/g)].map((match) => match[1]);
  };
  const millis = (value) =>
    Object.fromEntries(
      Object.entries(value).map(([key, field]) => [
        key,
        Duration.isDuration(field) ? Duration.toMillis(field) : field,
      ]),
    );
  const unreadable = new Function(
    `return ({${between(serverSource, "...managed.defaults,\n  continueThreads", "});").replace("...managed.defaults,", "")}})`,
  )();
  const lateDefaults = new Function(
    "defaultKeybinding",
    `return [${between(
      sourceOf("apps/server/src/keybindings.ts"),
      '\n  {\n    id: "thread.next:ctrl+tab"',
      "\n];",
    )}]`,
  )((command, key) =>
    keybindings.DEFAULT_KEYBINDINGS.find((rule) => rule.command === command && rule.key === key),
  );
  const history = list(serverSource, "HISTORY_RESTORED_DRIVERS");
  write("settings-rules.json", {
    // Kept whole when compared with the default; so is each default that is null.
    atomic: list(serverSource, "ATOMIC_SETTINGS_KEYS"),
    unreadable,
    projectOverrideKeys: Object.keys(settings.ProjectSettingsOverrides.fields),
    patchKeys: Object.keys(settings.ServerSettingsPatch.fields),
    disabledDrivers: list(settingsSource, "DEFAULT_DISABLED_PROVIDER_DRIVERS"),
    enabledInstances: list(settingsSource, "DEFAULT_ENABLED_DEFAULT_INSTANCES"),
    historyDrivers: history,
    nullableModelKeys: list(serverSource, "NULLABLE_MODEL_SELECTION_KEYS"),
    projectModelKeys: list(serverSource, "PROJECT_MODEL_SELECTION_KEYS"),
    displayNames: model.PROVIDER_DISPLAY_NAMES,
    fallbackDrivers: list(
      sourceOf("packages/shared/src/serverSettings.ts"),
      "TEXT_GENERATION_FALLBACK_DRIVERS",
    ),
    textModels: model.DEFAULT_TEXT_GENERATION_MODEL_BY_PROVIDER,
    models: model.DEFAULT_MODEL_BY_PROVIDER,
    textModel: model.DEFAULT_TEXT_GENERATION_MODEL,
    reservedMcpServers: reservedNames,
    activity: {
      profile: settings.DEFAULT_BACKGROUND_ACTIVITY_PROFILE,
      presets: Object.fromEntries(
        ["performance", "balanced", "battery-saver"].map((profile) => [
          profile,
          millis(activity.getBackgroundActivityPresetSettings(profile)),
        ]),
      ),
    },
    openCodeDriver: "opencode",
  });
  write("keybinding-rules.json", {
    defaults: keybindings.DEFAULT_KEYBINDINGS,
    lateDefaults,
    maxCount: keybindingContracts.MAX_KEYBINDINGS_COUNT,
  });
  await exportSettingsCases({ effect, load, persisted, payloadOf, write });
  console.log(`settings: ${nodes.length} schema nodes`);
}
