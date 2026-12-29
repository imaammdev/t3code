// Worked examples of the settings and keybinding rules, answered by the
// TypeScript source itself, for the Rust tests to agree with.

const selection = { instanceId: "codex", model: "gpt-6" };
const script = {
  id: "build",
  name: "Build",
  command: "make",
  icon: "play",
  runOnWorktreeCreate: false,
};
const host = { id: "mac", label: "Mac", target: "user@mac" };
const reference = { provider: "vault", reference: "op://a/b/c" };

export const PATCHES = [
  { deleteOldToolCalls: true, environmentName: "  Desk  " },
  { environmentName: 5 },
  { environmentName: "x".repeat(500) },
  { nothingLikeThis: true },
  { storageCleanup: { logsAfterDays: 3, unknownNested: 1 } },
  { storageCleanup: { logsAfterDays: 3.5 } },
  { storageCleanup: { logsAfterDays: -1 } },
  { storageCleanup: { logsAfterDays: null } },
  { observability: { otlpTracesUrl: " http://a/ " } },
  { responseStreamingMode: "token" },
  { responseStreamingMode: "message" },
  { idleCompaction: "off" },
  { compactIdleThreads: false },
  { compactIdleThreads: true },
  { automaticGitFetchInterval: 45000 },
  { automaticGitFetchInterval: -5 },
  { automaticGitFetchInterval: "soon" },
  { providerHealthRefreshInterval: 1500.5 },
  { backgroundActivityProfile: "performance" },
  { backgroundActivityProfile: "battery-saver", automaticGitFetchInterval: 1000 },
  { backgroundActivity: { profile: "custom", overrides: { pauseWhenOnBattery: true } } },
  { backgroundActivity: { profile: "custom", baseProfile: "performance", overrides: {} } },
  { backgroundActivity: { overrides: { hostPowerMonitorIdleInterval: 1 } } },
  { favorites: [{ provider: "codex", model: "a" }] },
  { favorites: null },
  {
    setModelFavorites: [
      { provider: "codex", model: "a", favorite: true },
      { provider: "codex", model: "b", favorite: true },
      { provider: "codex", model: "a", favorite: false },
    ],
  },
  { setModelsHidden: [{ provider: "codex", model: "a", hidden: true }] },
  { setProviderModelOrder: { provider: "codex", modelOrder: ["b", "a"] } },
  { providerModelPreferences: { codex: { hiddenModels: null } } },
  { migrateModelPreferences: { favorites: [{ provider: "codex", model: "z" }] } },
  { worktreeCleanup: { mode: "custom", rules: { worktreeOnMerge: true } } },
  { worktreeCleanup: { mode: "other" } },
  { worktreeCleanup: null },
  { worktreesDirectory: "/tmp/one" },
  { worktreesDirectory: "/tmp/two" },
  { worktreesDirectory: "" },
  { defaultModelSelection: selection },
  {
    defaultModelSelection: {
      provider: "codex",
      model: "legacy",
      options: { effort: " high ", fast: true, empty: " ", n: 1 },
    },
  },
  { defaultModelSelection: { model: "x" } },
  { defaultModelSelection: { instanceId: "codex" } },
  { defaultModelSelection: { instanceId: "1bad", model: "x" } },
  { defaultModelSelection: null },
  { textGenerationModelSelection: { model: "small" } },
  {
    textGenerationModelSelection: {
      options: [
        { id: "reasoningEffort", value: "high" },
        { id: "more", value: true },
      ],
    },
  },
  { textGenerationModelSelection: { options: [] } },
  { textGenerationModelSelection: { instanceId: "claudeAgent", model: "haiku" } },
  { defaultThreadEnvMode: "worktree" },
  { defaultThreadEnvMode: null },
  { defaultProjectScripts: [script] },
  { defaultProjectScripts: [{ ...script, id: "" }] },
  {
    projectSettingsOverrides: {
      p1: { defaultAutoPull: true, surprise: 1, defaultThreadEnvMode: "local" },
    },
  },
  { projectSettingsOverrides: { p1: { providerInstances: { codex: { enabled: false } } } } },
  { projectSettingsOverrides: { p1: { defaultModelSelection: selection } } },
  {
    projectSettingsOverrides: {
      p1: { sourceControlWritingStyle: { mode: "custom" }, sidebarAutoSettleAfterDays: 2.5 },
    },
  },
  { projectSettingsOverrides: { p2: {} } },
  { projectSettingsOverrides: { p1: null } },
  { projectSettingsOverrides: { p1: { mcpServers: { files: { enabled: false } } } } },
  {
    projectSettingsOverrides: {
      p1: { mcpServers: { files: { transport: { type: "stdio", command: "f" } } } },
    },
  },
  { projectSettingsOverrides: { p1: { mcpServers: { "t3-code": { enabled: false } } } } },
  { projectAutoPullOverrides: { p3: true, p1: null } },
  { projectAgentBrowserAccessOverrides: { p3: false } },
  { projectScriptOverrides: { p3: [script] } },
  { projectScriptOverrides: { p3: null } },
  {
    mcpServers: {
      files: {
        transport: {
          type: "stdio",
          command: "run",
          env: [{ name: "KEY", value: "v", sensitive: true }],
        },
      },
    },
  },
  {
    mcpServers: {
      web: {
        transport: {
          type: "http",
          url: "http://a/",
          headers: [{ name: "A", value: "b" }],
          oauth: { clientId: "c" },
        },
      },
    },
  },
  { mcpServers: { web: { transport: { type: "smoke" } } } },
  { mcpServers: { web: { transport: {} } } },
  { mcpServers: { "t3-code": { transport: { type: "stdio", command: "x" } } } },
  { mcpServers: { files: null } },
  {
    setProjectMcpServer: {
      projectId: "p1",
      name: "own",
      server: { transport: { type: "stdio", command: "x" }, eager: true },
    },
  },
  {
    setProjectMcpServer: {
      projectId: "p1",
      name: "own",
      server: { transport: { type: "stdio", command: "y" } },
    },
  },
  { removeProjectMcpServer: { projectId: "p1", name: "own" } },
  { removeProjectMcpServer: { projectId: "p9", name: "own" } },
  { setAgentMcpServerOff: { name: "agent", off: true } },
  { setAgentMcpServerOff: { name: "agent", off: false } },
  { setMcpServerEager: { name: "web", eager: true } },
  { deviceHosts: [host] },
  { deviceHosts: [host, host] },
  { deviceHosts: [{ ...host, id: "local" }] },
  { deviceHosts: [{ ...host, port: 70000 }] },
  { deviceHosts: [{ ...host, target: "-bad" }] },
  {
    easDeviceHosts: [
      { kind: "eas", id: "e", label: "E", project: "p", idleMinutes: 9, maxSessionMinutes: 9 },
    ],
  },
  {
    easDeviceHosts: [
      { kind: "eas", id: "e", label: "E", idleMinutes: 5, maxSessionMinutes: 9, accessToken: "t" },
    ],
  },
  {
    simlockDeviceHosts: [
      { kind: "simlock", id: "s", label: "S", gatewayUrl: "http://a", agentToken: reference },
    ],
  },
  { speechProjectCustomWords: [{ term: "Caf\u00e9", aliases: ["cafe\u0301"] }] },
  { speechProjectCustomWords: [{ term: "Tailscale", aliases: ["tail scale"] }] },
  {
    snoozePresets: [
      { kind: "after", minutes: 5 },
      { kind: "at", day: "today", time: "25:00" },
    ],
  },
  { snoozePresets: [{ kind: "after", minutes: 5 }] },
  {
    providerInstances: {
      codex: {
        driver: "codex",
        enabled: true,
        config: { a: { b: 1 } },
        environment: [{ name: "TOKEN", value: "x", sensitive: true }],
      },
    },
  },
  { providerInstances: { codex: { driver: "codex", environment: [{ name: "T-", value: "x" }] } } },
  { providerInstances: { "9x": { driver: "codex" } } },
  {
    providerInstances: {
      pi: { driver: "pi", environment: [{ name: "A", value: "", secret: reference }] },
    },
  },
  { usageLimitSources: { u1: { kind: "cliproxy", url: "http://a", managementKey: "k" } } },
  { usageLimitSources: { u1: null, gone: null } },
  {
    textGenerators: {
      gen: { kind: "openaiCompatible", label: "G", baseUrl: "http://a/v1?q=1", model: "m" },
    },
  },
  {
    textGenerators: {
      gen: { kind: "openaiCompatible", label: "G", baseUrl: "ftp://a", model: "m" },
    },
  },
  {
    textGenerators: {
      gen: {
        kind: "openaiCompatible",
        label: "G",
        baseUrl: "http://a/v1",
        model: "m",
        apiKey: "k",
      },
    },
  },
  {
    textGenerators: {
      gen: { update: { kind: "openaiCompatible", label: "H", baseUrl: "http://b/v1", model: "m" } },
      none: {
        update: { kind: "openaiCompatible", label: "H", baseUrl: "http://b/v1", model: "m" },
      },
    },
  },
  { textGenerators: { gen: null } },
  { secretProviders: { vault: { kind: "one_password", label: "V", config: { account: "team" } } } },
  { secretProviders: { vault: null } },
  { cloudSpeechCredentials: { openai: " key " } },
  { cloudSpeechCredentials: { openai: reference } },
  { sourceControlHosts: { github: { tokens: { " GitHub.com ": "a" }, account: "me" } } },
  { sourceControlHosts: { github: { tokens: { "other.host": "b" } } } },
  { sourceControlHosts: { github: { tokens: {} } } },
  { usagePriceOverrides: { m: { inputCostPerMillionTokens: 1.5, outputCostPerMillionTokens: 2 } } },
  { usagePriceOverrides: { m: { inputCostPerMillionTokens: -1, outputCostPerMillionTokens: 2 } } },
  { usagePriceOverrides: { m: null } },
  { usageModelAliases: { " a ": "b", c: null } },
  { usageHistoryRetentionDays: 0 },
  { usageHistoryRetentionDays: "unlimited" },
  { disabledSkills: [{ name: "a", path: "/s" }, 5] },
  { disabledSkills: "no" },
  { requireConnectDeviceApproval: true },
  { enablePreviewTunnel: true, telemetryTier: "off" },
  { environmentIcon: "\u{1F600}" },
  { hiddenThreadTags: ["a"] },
  { sidebarAutoSettleAfterDays: null },
  { speechAcceleration: "gpu:x y" },
  { reviewGuideModelSelection: selection, sourceControlWriterModelSelection: null },
  {},
];

const project = { commandId: "c", projectId: "p" };
const PAYLOADS = [
  [
    "projects.mutate",
    { type: "project.update", ...project, autoPull: null, title: null, scripts: null },
  ],
  [
    "projects.mutate",
    { type: "project.update", ...project, defaultModelSelection: null, faviconPath: " a " },
  ],
  [
    "projects.mutate",
    { type: "project.update", ...project, projectIcon: { kind: "monogram", text: "AB" }, extra: 1 },
  ],
  ["projects.mutate", { type: "project.update", ...project, projectIcon: { kind: "new" } }],
  ["projects.mutate", { type: "project.update", ...project, scripts: [{ id: "a" }] }],
  ["projects.mutate", { type: "project.update", ...project, autoPull: "yes" }],
  ["projects.mutate", { type: "project.create", ...project, title: " T ", workspaceRoot: "/a " }],
  ["projects.mutate", { type: "project.create", ...project, title: "", autoPull: true }],
  ["projects.mutate", { type: "project.delete", ...project, force: true, snapshotSequence: -1 }],
  ["projects.mutate", { type: "project.move", ...project }],
  ["projects.mutate", {}],
  ["server.updateSettings", {}],
  ["server.updateSettings", null],
  ["server.updateSettings", { patch: null }],
  ["server.updateSettings", { patch: [], sparseResult: "x" }],
  ["server.updateSettings", { patch: { environmentName: null }, sparseResult: null, extra: 1 }],
  [
    "server.updateSettings",
    { patch: {}, providerInstanceMutation: { operation: "remove", instanceId: "pi" } },
  ],
  [
    "server.updateSettings",
    { patch: {}, providerInstanceMutation: { operation: "create", instanceId: "pi" } },
  ],
  [
    "server.updateSettings",
    { patch: {}, providerInstanceMutation: { operation: "burn", instanceId: "pi" } },
  ],
  [
    "server.updateSettings",
    {
      patch: {},
      providerInstanceMutation: {
        operation: "upsert",
        instanceId: "pi",
        instance: { driver: "pi", enabled: true },
      },
    },
  ],
  ["server.upsertKeybinding", { key: "mod+k", command: "terminal.toggle" }],
  [
    "server.upsertKeybinding",
    {
      key: " mod+k ",
      command: "script.build.run",
      when: " a && b ",
      replace: { key: "mod+j", command: "terminal.toggle", when: null },
    },
  ],
  ["server.upsertKeybinding", { key: "", command: "terminal.toggle" }],
  ["server.upsertKeybinding", { key: "mod+k", command: "nothing.like.it" }],
  ["server.upsertKeybinding", { key: "mod+k", command: "script.Bad.run" }],
  ["server.upsertKeybinding", { key: "mod+k" }],
  ["server.upsertKeybinding", { key: "x".repeat(100), command: "terminal.toggle" }],
  ["server.upsertKeybinding", { key: "mod+k", command: "terminal.toggle", when: "" }],
  ["server.removeKeybinding", { key: "mod+k", command: "terminal.toggle", overridesOnly: true }],
  ["server.removeKeybinding", { command: "terminal.toggle" }],
];

const FILES = [
  {},
  [],
  null,
  { responseStreamingMode: "token" },
  {
    projectSettingsOverrides: {
      p: { responseStreamingMode: "token", unknownKey: [1], worktreeSubmodules: "odd" },
    },
  },
  {
    projectSettingsOverrides: {
      p: { sourceControlWritingStyle: "Be brief" },
      q: { sourceControlWritingStyle: "" },
    },
  },
  {
    telemetryTier: "everything",
    environmentIcon: 5,
    defaultThreadEnvMode: "nowhere",
    worktreeSubmodules: 1,
  },
  { hiddenThreadTags: ["a", 5, null] },
  { disabledSkills: [5, { bad: true }] },
  { compactIdleThreads: "off" },
  { textGenerationModelSelection: { provider: "codex", model: "m", options: { a: "b" } } },
  { textGenerationModelSelection: { provider: 5, model: "m" } },
  { deleteOldToolCalls: "yes" },
  { environmentName: null },
  { automaticGitFetchInterval: -3 },
  { deviceHosts: [host] },
  { usageLimitSources: { a: { kind: "cliproxy", url: "u" } } },
  { providerInstances: { pi: { driver: "pi", environment: [{ name: "A" }] } } },
];

const TEXTS = [
  '{"a":1}',
  '\uFEFF{"a":1}',
  '{"a":1,}',
  "[1,2,]",
  "{,}",
  "[,]",
  '{"a":1,,}',
  "// c\n{}",
  '{"u":"http://x"/* y */}',
  '{"a":"// no"}',
  "/* open",
  "",
  "   ",
  "{",
  "[",
  '{"a"',
  '{"a":',
  '{"a":1',
  '{"a" 1}',
  "{a:1}",
  "{'a':1}",
  '{"a":1 "b":2}',
  '{"a":1]',
  "[1 2]",
  "[1",
  '"abc',
  '"a\nb"',
  '"\\x"',
  '"\\u12"',
  "01",
  "1.",
  "1e",
  "-",
  "-a",
  "+1",
  "tru",
  "nul",
  "nulls",
  "undefined",
  "NaN",
  "{} {}",
  "{}x",
  "1 2",
  '{"a":1,\n  bad}',
  '{"a":1, "b"}',
  "[1,\n2,\n x]",
  '{"a":[1,2,3,4,5,6,7,8,9,10,11,12], "long": tru, "tail": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}',
  '{"\u{1F600}": x}',
  "x",
  '{"a":1}//',
  '{\n  "a": 1,\n  // note\n}',
  "[1.5e3, -0, 1.0]",
  '{"a":.5}',
  '{"a":1.}',
  '{"a":-}',
  '{"a":tRue}',
];

const RULES = [
  { key: "mod+k", command: "terminal.toggle" },
  { key: "mod+k", command: "x" },
  { key: 5, command: "terminal.toggle" },
  { command: "terminal.toggle" },
  5,
  null,
  [],
  "a",
  { key: "mod+k", command: "terminal.toggle", when: null },
  { key: "mod+k", command: "script.a.run", when: "x" },
  { key: "mod+k", command: "terminal.toggle", when: 5 },
];

export async function exportSettingsCases({ effect, load, persisted, payloadOf, write }) {
  const Schema = await effect("Schema");
  const Cause = await effect("Cause");
  const Exit = await effect("Exit");
  const Duration = await effect("Duration");
  const settings = await load("packages/contracts/src/settings.ts");
  const { KeybindingRule } = await load("packages/contracts/src/keybindings.ts");
  const { applyServerSettingsPatch } = await load("packages/shared/src/serverSettings.ts");
  const { fromLenientJson } = await load("packages/shared/src/schemaJson.ts");

  const plain = (value) => {
    if (Duration.isDuration(value)) return Duration.toMillis(value);
    if (Array.isArray(value)) return value.map(plain);
    if (value === null || typeof value !== "object") return value;
    return Object.fromEntries(
      Object.entries(value).flatMap(([key, field]) =>
        field === undefined ? [] : [[key, plain(field)]],
      ),
    );
  };
  const decoderOf = (schema) => Schema.decodeUnknownExit(schema);
  const answer = (schema, input) => {
    const exit = decoderOf(schema)(input);
    return Exit.isSuccess(exit)
      ? { value: plain(exit.value) }
      : { error: Cause.squash(exit.cause).message };
  };
  const encode = Schema.encodeSync(settings.ServerSettings);
  const decode = Schema.decodeUnknownSync(settings.ServerSettings);
  const decodePatch = decoderOf(payloadOf("server.updateSettings"));
  const decodeText = decoderOf(fromLenientJson(Schema.Unknown));
  const decodeRule = decoderOf(KeybindingRule);
  let current = decode({});
  const patches = PATCHES.map((patch) => {
    const exit = decodePatch({ patch });
    if (Exit.isFailure(exit)) return { patch, error: Cause.squash(exit.cause).message };
    const decoded = exit.value.patch;
    current = applyServerSettingsPatch(current, decoded);
    // Through the codec as the server does after every write.
    current = decode(encode(current));
    return {
      patch,
      scopes: settings.requiredScopesForServerSettingsPatch(decoded),
      settings: encode(current),
    };
  });
  write(
    "settings-cases.json",
    {
      patches,
      payloads: PAYLOADS.map(([tag, input]) => ({ tag, input, ...answer(payloadOf(tag), input) })),
      files: FILES.map((input) => ({ input, ...answer(persisted, input) })),
      texts: TEXTS.map((text) => {
        const exit = decodeText(text);
        return Exit.isSuccess(exit)
          ? { text, json: JSON.stringify(exit.value) }
          : { text, error: Cause.squash(exit.cause).message, pretty: Cause.pretty(exit.cause) };
      }),
      rules: RULES.map((input) => {
        const exit = decodeRule(input);
        return Exit.isSuccess(exit)
          ? { input, value: plain(exit.value) }
          : { input, pretty: Cause.pretty(exit.cause) };
      }),
    },
    0,
  );
}
