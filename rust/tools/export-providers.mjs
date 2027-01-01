// What reporting providers needs from the TypeScript source: which drivers there are and in what
// order, what each one reports while it is off, and the answers of the original's own drivers.

const REGISTRY_TEST_ID = "00000000-0000-4000-8000-000000000001";

/** Every service a driver asks for when it is created, none of which runs a provider. */
async function driverLayer({ effect, load, fromServer }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const HttpClient = await effect("http/HttpClient");
  const NodeServices = await fromServer("@effect/platform-node/NodeServices");
  const NodeCrypto = await fromServer("@effect/platform-node/NodeCrypto");
  const HostProcess = await load("packages/shared/src/HostProcess.ts");
  const core = (name) => load(`packages/provider-core/src/server/${name}.ts`);
  const server = (name) => load(`apps/server/src/${name}.ts`);
  const Loggers = await core("ProviderEventLoggers");
  const LatestVersions = await core("ProviderLatestVersions");
  const McpSessions = await core("McpProviderSessions");
  const BackgroundPolicy = await server("background/BackgroundPolicy");
  const ServerConfig = await server("config");
  const ServerSettings = await server("serverSettings");
  const SecretStore = await server("auth/ServerSecretStore");
  const ServerEnvironment = await server("environment/ServerEnvironment");
  const CodexInstallation = await server("provider/CodexInstallation");
  const TokenBroker = await server("provider/CodexManagedTokenBroker");
  const ModelManifest = await server("provider/ModelManifest");
  const ResetCredits = await server("provider/resetCreditCoordinator");
  const Gate = await server("provider/ProviderInstallationGate");
  const Infrastructure = await server("provider/ProviderOrchestrationAdapterInfrastructure");
  const ProviderHost = await server("provider/ProviderHostLive");
  const PortScanner = await server("preview/PortScanner");
  const Sqlite = await server("persistence/Sqlite");
  const OpenCode = await load("packages/provider-opencode/src/server/OpenCodeRuntime.ts");
  const AcpRegistry = await load("packages/provider-acp-registry/src/server/AcpRegistrySupport.ts");
  const Antigravity = await server("provider/AntigravityInstallation");
  const SecretResolver = await load("packages/secret-provider-core/src/server/SecretResolver.ts");
  const noHttp = Layer.succeed(
    HttpClient.HttpClient,
    HttpClient.make(() => Effect.die("a driver that is off asked the network")),
  );
  const infra = Layer.mergeAll(
    NodeServices.layer,
    NodeCrypto.layer,
    noHttp,
    ModelManifest.layerTest,
    ServerSettings.layerTest({ enableProviderUpdateChecks: false }),
    Layer.succeed(ServerEnvironment.ServerEnvironmentIdentity, {
      getEnvironmentId: Effect.succeed(REGISTRY_TEST_ID),
    }),
    Layer.succeed(BackgroundPolicy.BackgroundPolicy, {
      shouldRunScopeWork: () => Effect.succeed(false),
      shouldRunOpportunisticWork: Effect.succeed(false),
      shouldRunHostWork: Effect.succeed(false),
    }),
    Layer.succeed(Loggers.ProviderEventLoggers, Loggers.NoOpProviderEventLoggers),
    LatestVersions.layer,
    McpSessions.layer,
    Gate.layer,
    ResetCredits.layerTest,
    Layer.succeed(TokenBroker.CodexManagedTokenBroker, {
      endpoint: Effect.succeed("unused"),
      awaitIdle: Effect.void,
    }),
  );
  const base = Layer.mergeAll(
    SecretStore.layer,
    SecretResolver.layer({ drivers: [], secretProviders: Effect.succeed({}) }),
    CodexInstallation.CodexInstallation.layer.pipe(
      Layer.provide(Layer.succeed(HostProcess.Environment, {})),
    ),
  ).pipe(
    Layer.provideMerge(ServerConfig.layerTest("/work", { prefix: "export-providers" })),
    Layer.provideMerge(infra),
  );
  return Infrastructure.layer.pipe(
    Layer.provide(Sqlite.layerMemory),
    Layer.provideMerge(PortScanner.layerTest),
    Layer.provideMerge(Layer.succeed(OpenCode.OpenCodeRuntime, {})),
    Layer.provideMerge(Antigravity.AntigravityInstallation.layer),
    Layer.provideMerge(AcpRegistry.layerFromHost),
    Layer.provideMerge(ProviderHost.layer.pipe(Layer.provideMerge(base))),
  );
}

const CUSTOM = [
  " mine ",
  "default",
  "auto",
  { slug: "named", name: "Named one" },
  {
    slug: "able",
    capabilities: {
      optionDescriptors: [{ id: "fast", label: "Fast", type: "boolean", currentValue: true }],
    },
  },
  "mine",
];

/** The answers of the ACP driver for one local agent, by what its check found. */
async function localAgentCases({ effect, load, encode }) {
  const Schema = await effect("Schema");
  const driver = await load("packages/provider-acp-registry/src/server/driver.ts");
  const probe = await load("packages/provider-acp-registry/src/server/probe.ts");
  const { AcpRegistrySettings } = await load("packages/provider-acp-registry/src/settings.ts");
  const { AcpRegistryOperationError } = await load("packages/contracts/src/acpRegistry.ts");
  const started = (initializeResult, sessionSetupResult) => ({
    sessionId: "s",
    initializeResult,
    sessionSetupResult,
  });
  const agents = {
    replay: started(
      {
        protocolVersion: 1,
        agentCapabilities: { loadSession: true, promptCapabilities: { audio: true } },
        authMethods: [],
        agentInfo: { name: "agent", version: " 1 " },
      },
      {
        models: {
          currentModelId: "b",
          availableModels: [
            { modelId: "a", name: "A" },
            { modelId: "b", name: " B  b " },
            { modelId: "a", name: "Again" },
          ],
        },
      },
    ),
    bare: started({ protocolVersion: 1, agentCapabilities: {} }, {}),
  };
  const readSettings = Schema.decodeSync(AcpRegistrySettings);
  const settings = (customModels) =>
    readSettings({ source: "local", commandPath: "node", customModels });
  const checked = (extra, customModels = []) => {
    const input = {
      instanceId: "devReplay",
      displayName: "Replay (dev)",
      accentColor: undefined,
      continuationKey: "acpRegistry:instance:devReplay",
      settings: settings(customModels),
      checkedAt: "$now",
      ...extra,
    };
    return encode({
      ...driver.buildCheckedAcpRegistrySnapshot(input),
      investigatesCheckout: false,
    });
  };
  const ready = { status: "ready", version: null, distribution: "local" };
  const failed = (reason, message) =>
    checked({
      inspection: ready,
      probeError: new AcpRegistryOperationError({ reason, message, cause: undefined }),
    });
  const probed = (agent, customModels) => ({
    agent: { initialized: agent.initializeResult, session: agent.sessionSetupResult },
    customModels,
    snapshot: checked(
      {
        inspection: ready,
        probe: {
          supportsAudioInput:
            agent.initializeResult.agentCapabilities?.promptCapabilities?.audio === true,
          probe: probe.acpRegistryProbeResult("devReplay", agent),
          ...probe.normalizeAcpRegistryCommands([]),
        },
      },
      customModels,
    ),
  });
  return {
    missing: checked({
      inspection: { status: "missing_runner", version: null, distribution: "local" },
    }),
    noSession: failed("probe_failed", "The ACP agent could not create a test session."),
    noSignIn: failed("authentication_failed", "The ACP agent could not complete authentication."),
    tooSlow: failed(
      "probe_failed",
      "The ACP agent did not create a test session within $seconds seconds. Agent startup may be slow; this check retries on the next provider refresh.",
    ),
    probed: [
      probed(agents.replay, []),
      probed(agents.replay, CUSTOM),
      probed(agents.bare, ["mine"]),
    ],
  };
}

function limits(sourceOf) {
  const driver = sourceOf("packages/provider-acp-registry/src/server/driver.ts");
  const probe = sourceOf("packages/provider-acp-registry/src/server/probe.ts");
  const number = (source, name) => {
    const found = new RegExp(`const ${name} = ([\\d_ *]+);`).exec(source)?.[1];
    if (found === undefined) throw new Error(`${name} moved`);
    return found
      .replaceAll("_", "")
      .split("*")
      .reduce((product, factor) => product * Number(factor), 1);
  };
  const seconds = (name) => {
    const found = new RegExp(`const ${name} = "(\\d+) seconds"`).exec(probe);
    if (found === null) throw new Error(`${name} moved`);
    return Number(found[1]) * 1000;
  };
  const debounce = /PROVIDER_STATUS_DEBOUNCE_MS = (\d+)/.exec(sourceOf("apps/server/src/ws.ts"));
  if (debounce === null) throw new Error("the provider status debounce moved");
  return {
    probeSuccessTtl: number(driver, "PROBE_SUCCESS_TTL_MS"),
    probeProvisionalTtl: number(driver, "PROBE_PROVISIONAL_TTL_MS"),
    probeProvisionalMaxTtl: number(driver, "PROBE_PROVISIONAL_MAX_TTL_MS"),
    probeTimeout: number(probe, "PROBE_TIMEOUT_MS"),
    commandGrace: seconds("COMMAND_ADVERTISEMENT_GRACE"),
    modelGrace: seconds("MODEL_ADVERTISEMENT_GRACE"),
    statusDebounce: Number(debounce[1]),
  };
}

export async function exportProviders(tools) {
  const { effect, load, privateList, sourceOf, write } = tools;
  const Effect = await effect("Effect");
  const References = await effect("References");
  const Schema = await effect("Schema");
  const Registry = await load("apps/server/src/provider/ProviderInstanceRegistry.ts");
  const { BUILT_IN_DRIVERS } = await load("apps/server/src/provider/builtInDrivers.ts");
  const { ServerProvider } = await load("packages/contracts/src/server.ts");
  const layer = await driverLayer(tools);
  const home = process.env.HOME;
  const writeSnapshot = Schema.encodeSync(ServerProvider);
  /** A snapshot as clients get it, with what belongs to this machine and moment named. */
  const encode = (snapshot) => {
    const now = snapshot.checkedAt;
    const text = JSON.stringify(
      writeSnapshot({ ...snapshot, checkedAt: "2000-01-01T00:00:00.000Z" }),
    );
    return JSON.parse(
      text
        .replaceAll("2000-01-01T00:00:00.000Z", "$now")
        .replaceAll(now, "$now")
        // Taken a moment later than the rest, so it may be another millisecond.
        .replace(/"checkedAt":"\d{4}-[^"]*"/g, '"checkedAt":"$now"')
        .replace(/"groupKey":"(codex|claude):home:[^"]*"/, '"groupKey":"$1:home:$home"'),
    );
  };
  const scanning = new Set();
  /** What the original's registry reports for these instances, none of which runs. */
  const reported = async (configMap) => {
    const found = await Effect.runPromise(
      Effect.gen(function* () {
        const { registry } = yield* Registry.makeProviderInstanceRegistry({
          drivers: BUILT_IN_DRIVERS,
          configMap,
        });
        const instances = yield* registry.listInstances;
        for (const { driverKind, snapshotForCwd } of instances)
          if (snapshotForCwd !== undefined) scanning.add(driverKind);
        const live = yield* Effect.forEach(instances, ({ snapshot }) => snapshot.getSnapshot);
        return [...live, ...(yield* registry.listUnavailable)];
      }).pipe(
        Effect.scoped,
        Effect.provide(layer),
        Effect.provideService(References.MinimumLogLevel, "None"),
      ),
    );
    return Object.fromEntries(found.map((snapshot) => [snapshot.instanceId, encode(snapshot)]));
  };
  const kinds = BUILT_IN_DRIVERS.map(({ driverKind }) => driverKind);
  const each = (entry) => Object.fromEntries(kinds.map((driver) => [driver, entry(driver)]));
  const off = await reported(each((driver) => ({ driver, enabled: false })));
  const dressed = each((driver) => ({
    driver,
    enabled: false,
    displayName: "Mine",
    accentColor: "#123456",
    config: { customModels: CUSTOM },
  }));
  const served = { driver: "opencode", enabled: false, config: { serverUrl: "http://x" } };
  const unknown = {
    grok: { driver: "grok" },
    other: { driver: "other", displayName: "Other", accentColor: "#123456" },
  };
  const { served: withServer } = await reported({ served });
  const unavailable = await reported(unknown);
  const text = JSON.stringify([off, withServer, unavailable]);
  if (home !== undefined && text.includes(home)) throw new Error("a snapshot names this machine");
  const answers = await reported(dressed);
  // What a model named in settings can do where its entry does not say. Antigravity ignores them.
  const customCapabilities = Object.fromEntries(
    Object.entries(answers).flatMap(([driver, { models }]) => {
      const mine = models.find(({ slug }) => slug === "mine");
      return mine === undefined ? [] : [[driver, mine.capabilities]];
    }),
  );
  const checking = /message: "(Checking ACP [^"]+)"/.exec(
    sourceOf("packages/provider-acp-registry/src/server/driver.ts"),
  );
  if (checking === null) throw new Error("the message of a running check moved");
  const local = await localAgentCases({ effect, load, encode });
  write("providers.json", {
    drivers: BUILT_IN_DRIVERS.map(({ driverKind, metadata }) => ({
      driver: driverKind,
      hasDefaultInstance: metadata.hasDefaultInstance !== false,
    })),
    order: privateList("BUILT_IN_DRIVER_ORDER", "apps/server/src/provider/providerStatusCache.ts"),
    customCapabilities,
    off,
    openCodeServerMessage: withServer.message,
    unavailable: {
      snapshot: unavailable.other,
      names: { grok: unavailable.grok.displayName },
      reasons: {
        grok: unavailable.grok.unavailableReason,
        other: unavailable.other.unavailableReason.replace("other", "$driver"),
      },
    },
    checking: checking[1],
    missing: local.missing.message,
    failures: {
      noSession: local.noSession.message,
      noSignIn: local.noSignIn.message,
      tooSlow: local.tooSlow.message,
    },
    scansFolders: kinds.filter((driver) => scanning.has(driver)),
    limits: limits(sourceOf),
  });
  write("provider-cases.json", {
    dressed: { instances: dressed, snapshots: answers },
    unknown: { instances: unknown, snapshots: unavailable },
    local,
  });
}
