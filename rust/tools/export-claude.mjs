// What running Claude needs from the TypeScript source: its models and what each is asked for with,
// its capabilities, the words it is told and refused with, and answers of the original's own code.

import * as NodePath from "node:path";

const ADAPTER = "apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts";
const HOME = "apps/server/src/provider/Drivers/ClaudeHome.ts";

/** The value of a constant the original keeps to itself. */
function constant(source, name) {
  const found = new RegExp(`const ${name} =\\s*([\\s\\S]*?);\\n`).exec(source);
  if (found === null) throw new Error(`${name} moved`);
  return new Function(`return (${found[1].replace(/ as const$/, "")});`)();
}

const account = (fields) => ({
  email: undefined,
  subscriptionType: undefined,
  tokenSource: undefined,
  apiKeySource: undefined,
  apiProvider: undefined,
  slashCommands: [],
  ...fields,
});

const EFFORTS = ["low", "medium", "high", "xhigh", "max"];
const REPORTED = [
  { value: "default", displayName: "Default", resolvedModel: "claude-opus-5-6" },
  { value: "opus", displayName: "Opus", resolvedModel: "claude-opus-5-6" },
  {
    value: "my-gateway-model",
    displayName: "Mine",
    supportsEffort: true,
    supportedEffortLevels: EFFORTS,
  },
  { value: "haiku", displayName: "Haiku", resolvedModel: "us.vendor.small-v1" },
  { value: "us.vendor.small-v1", displayName: "Small" },
];
const USAGE = {
  rate_limits_available: true,
  rate_limits: {
    five_hour: { utilization: 12.5, resets_at: "2030-01-01T00:00:00Z" },
    seven_day: { utilization: 140, resets_at: null },
    model_scoped: [{ display_name: "Opus only", utilization: 3, resets_at: "nonsense" }],
    spend: {
      enabled: true,
      used: { amount_minor: 250, currency: "USD", exponent: 2 },
      limit: { amount_minor: 1000, currency: "USD", exponent: 2 },
    },
    extra_usage: { is_enabled: true, monthly_limit: 0, used_credits: 0, utilization: null },
  },
};

/** What the original says of Claude for a version and for what the program said of itself. */
async function statusCases({ effect, fromServer, load, repoRoot }, encode) {
  const Effect = await effect("Effect");
  const References = await effect("References");
  const NodeServices = await fromServer("@effect/platform-node/NodeServices");
  const { checkClaudeProviderStatus } = await load("apps/server/src/provider/ClaudeProvider.ts");
  const fake = NodePath.join(repoRoot, "rust/conformance/reference/fake-claude.mjs");
  const check = async ({ version = "2.1.358", broken, said, settings = {}, unanswered }) => {
    const environment = {
      PATH: process.env.PATH,
      FAKE_CLAUDE_VERSION: version,
      FAKE_CLAUDE_STATUS: broken ? "broken" : "subscription",
    };
    const config = {
      enabled: true,
      binaryPath: broken === "missing" ? "/nowhere/claude" : fake,
      homePath: "/home/claude",
      customModels: [],
      launchArgs: "",
      ...settings,
    };
    const answer = unanswered
      ? Effect.fail(new Error("no answer"))
      : Effect.succeed(said === undefined ? undefined : account(said));
    return encode(
      await Effect.runPromise(
        checkClaudeProviderStatus(config, () => answer, environment, "/").pipe(
          Effect.provide(NodeServices.layer),
          Effect.provideService(References.MinimumLogLevel, "None"),
          Effect.scoped,
        ),
      ),
    );
  };
  const inputs = [
    { broken: "missing" },
    { broken: "exit" },
    { unanswered: true },
    { said: { tokenSource: "none" } },
    { said: { tokenSource: "none", apiKeySource: "ANTHROPIC_API_KEY" } },
    { said: { email: "someone@example.com", subscriptionType: "max", usage: USAGE } },
    { said: { subscriptionType: "claude_pro_subscription" } },
    { said: { subscriptionType: "some other plan" } },
    { said: { tokenSource: "ANTHROPIC_AUTH_TOKEN", usage: { rate_limits_available: false } } },
    { said: { apiProvider: "bedrock", models: REPORTED } },
    { said: { apiProvider: "vertex" } },
    {
      version: "2.1.100",
      said: { subscriptionType: "pro", usage: { rate_limits_available: true } },
    },
    {
      said: {
        subscriptionType: "team",
        settingsBaseUrl: "https://gateway.example/v1",
        models: REPORTED,
        slashCommands: [
          { name: "Compact", description: "Again" },
          { name: "review", input: { hint: "[n]" } },
          { name: "REVIEW", description: "Looks" },
        ],
      },
    },
    { said: { settingsBaseUrl: "http://localhost:1/x", apiProvider: "gateway" } },
    {
      said: {
        subscriptionType: "pro",
        effortCapSources: [
          { maxEffortLevel: "high" },
          { modelMaxEffortLevels: new Map([["opus", "medium"]]) },
        ],
      },
      settings: { customModels: ["mine", { slug: "opus", name: "My Opus" }] },
    },
  ];
  const cases = [];
  for (const input of inputs) {
    const plain = (key, value) => (value instanceof Map ? Object.fromEntries(value) : value);
    cases.push({
      input: JSON.parse(JSON.stringify(input, plain)),
      snapshot: await check(input),
    });
  }
  return cases;
}

async function selectionCases(load) {
  const { compileClaudeModelSelection } = await load("apps/server/src/claudeModelOptions.ts");
  const Catalog = await load("apps/server/src/provider/ClaudeModelCatalog.ts");
  const customModels = ["mine", "haiku", { slug: "able", capabilities: { optionDescriptors: [] } }];
  const catalog = Catalog.scopeClaudeModelCatalog(
    Catalog.BUNDLED_CLAUDE_MODEL_CATALOG,
    customModels,
  );
  const choices = [
    undefined,
    [{ id: "effort", value: "low" }],
    [{ id: "effort", value: "ultracode" }],
    [{ id: "effort", value: "ultrathink" }],
    [
      { id: "effort", value: "max" },
      { id: "ultracode", value: true },
      { id: "fastMode", value: true },
      { id: "thinking", value: false },
      { id: "contextWindow", value: "1m" },
    ],
    [
      { id: "effort", value: "nonsense" },
      { id: "contextWindow", value: "200k" },
      { id: "thinking", value: true },
    ],
  ];
  const names = [
    ...catalog.models.map(({ model }) => model.slug),
    "opus",
    "SONNET",
    "mine",
    "haiku",
  ];
  const cases = [];
  for (const model of names)
    for (const options of choices) {
      const selection = { instanceId: "claudeAgent", model, ...(options ? { options } : {}) };
      const { queryIdentity: _, ...compiled } = compileClaudeModelSelection(selection, catalog);
      cases.push({
        selection,
        compiled,
        contextWindow: Catalog.resolveClaudeCatalogContextWindowTokens(catalog, selection),
      });
    }
  return { customModels, cases };
}

async function usageCases(load) {
  const Usage = await load("apps/server/src/provider/ClaudeTurnTokenUsage.ts");
  const full = {
    input_tokens: 10,
    cache_read_input_tokens: 20,
    cache_creation_input_tokens: 5,
    output_tokens: 7,
    output_tokens_details: { thinking_tokens: 9 },
  };
  const ok = (usage) => ({ subtype: "success", usage });
  const inputs = [
    [undefined, false, "interrupted"],
    [ok(full), false, "completed"],
    [ok(full), true, "completed", [], { models: ["claude-haiku-5-5"], ledger: [50, 20] }],
    [ok(full), false, "completed", [{ input_tokens: 3, output_tokens: 1 }]],
    [ok({ input_tokens: 4, output_tokens: 2 }), false, "completed"],
    [ok({ input_tokens: 0, output_tokens: 0 }), false, "completed"],
    [{ ...ok({ input_tokens: 0, output_tokens: 0 }), local_command: "cost" }, false, "completed"],
    [{ subtype: "error_during_execution", usage: full }, false, "failed"],
    [{ subtype: "error_during_execution", usage: { input_tokens: 0 } }, false, "failed"],
    [ok({ ...full, output_tokens: null }), false, "completed"],
    [ok(full), false, "interrupted"],
  ];
  return inputs.map(([result, hasSubagents, status, earlier = [], seen]) => ({
    input: { result, hasSubagents, status, earlier, seen },
    usage: Usage.normalizeClaudeTurnTokenUsage(result, hasSubagents, status, earlier, {
      ...(seen ? { rootModels: new Set(seen.models) } : {}),
      ...(seen ? { ledger: { inputTokens: seen.ledger[0], outputTokens: seen.ledger[1] } } : {}),
    }),
  }));
}

export async function exportClaude(tools) {
  const { effect, load, sourceOf, write } = tools;
  const Schema = await effect("Schema");
  const Catalog = await load("apps/server/src/provider/ClaudeModelCatalog.ts");
  const Support = await load("apps/server/src/orchestration-v2/Adapters/ClaudeAdapterSupport.ts");
  const Manifest = await load("apps/server/src/provider/ModelManifest.ts");
  const Probe = await load("packages/provider-core/src/server/snapshotProbe.ts");
  const Runtime = await load("packages/provider-core/src/server/runtimeInstructions.ts");
  const { ServerProvider } = await load("packages/contracts/src/server.ts");
  const encodeReport = Schema.encodeSync(ServerProvider);
  const adapter = sourceOf(ADAPTER);
  const compatibility = Manifest.BUNDLED_MODEL_MANIFEST.compatibility.find(
    ({ driver }) => driver === "claudeAgent",
  );
  // The linking instructions name tools this server does not give an agent.
  const runtime = Runtime.buildRuntimeInstructions({
    harness: "Claude Code",
    pullRequestLinking: false,
  });
  write("claude.json", {
    models: Catalog.BUNDLED_CLAUDE_MODEL_CATALOG.models,
    compatibility,
    capabilities: Support.ClaudeProviderCapabilities,
    compactCommand: Probe.COMPACT_SLASH_COMMAND,
    hostSessionVariables: constant(sourceOf(HOME), "CLAUDE_HOST_SESSION_VARIABLES"),
    instructions: runtime + constant(adapter, "CLAUDE_BACKGROUND_MOVE_INSTRUCTIONS"),
  });
  const encode = (draft) => {
    const report = { instanceId: "claudeAgent", driver: "claudeAgent", ...draft };
    const at = JSON.stringify(draft.checkedAt);
    return JSON.parse(JSON.stringify(encodeReport(report)).replaceAll(at, '"$now"'));
  };
  write("claude-cases.json", {
    status: await statusCases(tools, encode),
    selections: await selectionCases(load),
    usage: await usageCases(load),
  });
}
