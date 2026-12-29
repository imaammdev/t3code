// Drives the clients' own settings and keybinding commands (packages/client-runtime): two sessions,
// one that changes things and one that watches. It writes. The last line is a digest of the config
// both ended with, which is the same against any correct server.
//   REFERENCE_TOKEN=<token> [NARROW_TOKEN=<token>] node client-settings.mjs <repo> <base-url>

import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const [repo, baseUrl] = process.argv.slice(2);
const runtime = NodePath.join(repo, "packages/client-runtime");
const require = NodeModule.createRequire(NodePath.join(runtime, "package.json"));
const load = (file) => import(NodeURL.pathToFileURL(file).href);
const effect = (name) => load(require.resolve(`effect/${name}`));
const source = (file) => load(NodePath.join(runtime, "src", file));

const [Effect, Layer, Option, Stream, SubscriptionRef] = await Promise.all(
  ["Effect", "Layer", "Option", "Stream", "SubscriptionRef"].map(effect),
);
const FetchHttpClient = await effect("http/FetchHttpClient");
const Socket = await effect("socket/Socket");
const Atom = await effect("reactivity/Atom");
const AtomRegistry = await effect("reactivity/AtomRegistry");
const { PrimaryConnectionTarget } = await source("connection/model.ts");
const Registry = await source("connection/registry.ts");
const Supervisor = await source("connection/supervisor.ts");
const Capabilities = await source("platform/capabilities.ts");
const Persistence = await source("platform/persistence.ts");
const Remote = await source("authorization/remote.ts");
const RpcSession = await source("rpc/session.ts");
const Servers = await source("state/environmentServers.ts");
const { createEnvironmentSessionAtoms } = await source("state/session.ts");
const { createServerEnvironmentAtoms } = await source("state/server.ts");
const { runAtomCommand } = await source("state/runtime.ts");
const { appendOrchestrationProtocol } = await source("connection/compatibility.ts");

await load(NodePath.join(repo, "packages/shared/src/testing/i18n.ts"));

let checks = 0;
const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  ${name}`);
};

const { environmentId } = await fetch(`${baseUrl}/.well-known/t3/environment`).then((response) =>
  response.json(),
);
const target = new PrimaryConnectionTarget({
  environmentId,
  label: "Harness",
  httpBaseUrl: baseUrl,
  wsBaseUrl: baseUrl.replace("http", "ws"),
});
const app = Layer.mergeAll(
  FetchHttpClient.layer,
  Layer.succeed(Capabilities.ClientPresentation, {
    metadata: { label: "Harness", deviceType: "desktop", os: "macOS", surface: "web" },
  }),
  Layer.succeed(Socket.WebSocketConstructor, (url, options) => new WebSocket(url, options)),
);
const noCache = {
  loadServerConfig: () => Effect.succeed(Option.none()),
  saveServerConfig: () => Effect.void,
};

/** One signed-in client: a real session under a supervisor that never has to reconnect. */
const open = async (token, subscription) => {
  const supervised = Layer.effect(
    Registry.EnvironmentRegistry,
    Effect.gen(function* () {
      const factory = yield* RpcSession.RpcSessionFactory;
      const socketUrl = yield* Remote.resolveRemoteWebSocketConnectionUrl({
        wsBaseUrl: target.wsBaseUrl,
        httpBaseUrl: baseUrl,
        bearerToken: token,
      });
      const prepared = {
        environmentId,
        label: "Harness",
        httpBaseUrl: baseUrl,
        socketUrl: appendOrchestrationProtocol(socketUrl),
        httpAuthorization: { _tag: "Bearer", token },
        target,
      };
      const session = yield* factory.connect(prepared);
      yield* session.ready;
      const connected = { desired: true, network: "online", phase: "connected", stage: null };
      const supervisor = {
        target,
        state: yield* SubscriptionRef.make({
          ...connected,
          attempt: 1,
          generation: 1,
          lastFailure: null,
          retryAt: null,
          refusedRouteIds: [],
        }),
        session: yield* SubscriptionRef.make(Option.some(session)),
        prepared: yield* SubscriptionRef.make(Option.some(prepared)),
        connect: Effect.void,
        disconnect: Effect.void,
        retryNow: Effect.void,
      };
      const supervise = Effect.provideService(Supervisor.EnvironmentSupervisor, supervisor);
      const follow = Stream.provideService(Supervisor.EnvironmentSupervisor, supervisor);
      return {
        entries: yield* SubscriptionRef.make(new Map([[environmentId, { target }]])),
        run: (_, work) => supervise(work),
        runStream: (_, stream) => follow(stream),
        followStream: (_, stream) => follow(stream),
      };
    }),
  );
  const layer = Servers.layer(subscription).pipe(
    Layer.provideMerge(supervised),
    Layer.provideMerge(RpcSession.layer(subscription)),
    Layer.provideMerge(Layer.succeed(Persistence.EnvironmentCacheStore, noCache)),
    Layer.provideMerge(app),
  );
  const atoms = Atom.runtime(layer);
  const registry = AtomRegistry.make();
  const { initialConfigValueAtom } = createEnvironmentSessionAtoms(atoms);
  const server = createServerEnvironmentAtoms(atoms, { initialConfigValueAtom });
  const config = server.configValueAtom(environmentId);
  registry.mount(config);
  const until = async (name, holds) => {
    for (let tries = 0; tries < 400; tries += 1) {
      const value = registry.get(config);
      if (value !== null && holds(value)) return value;
      await NodeTimersPromises.setTimeout(25);
    }
    throw new Error(`never saw: ${name}`);
  };
  const run = async (command, input) => {
    const result = await runAtomCommand(
      registry,
      command,
      { environmentId, input },
      {},
      { error: () => {}, warn: () => {} },
    );
    if (result._tag === "Success") return result.value;
    const { error, defect } = result.cause.reasons[0];
    return { failed: error?._tag ?? "a defect", message: String(error?.message ?? defect) };
  };
  await until("a config", () => true);
  return { server, run, until, config: () => registry.get(config) };
};

// The web client's options, and none, as an older client asks.
const web = await open(process.env.REFERENCE_TOKEN, {
  keybindingsOverridesOnly: true,
  sparseSettings: true,
});
const plain = await open(process.env.REFERENCE_TOKEN, {});
check("both start with the same settings", web.config().settings, plain.config().settings);
check("and shortcuts", web.config().keybindings, plain.config().keybindings);

const both = async (name, holds) => {
  const seen = await Promise.all([web, plain].map((client) => client.until(name, holds)));
  check(`${name}: both see it`, seen[0].settings, seen[1].settings);
  return seen[0];
};
const set = (patch, client = web) => client.run(client.server.updateSettings, { patch });
const saved = async (work) => {
  const answer = await work;
  NodeAssert.equal(answer.failed, undefined, `${answer.failed}: ${answer.message}`);
};

const answer = await set({ environmentName: "Harness desk", deleteOldToolCalls: true });
check("a setting is saved", answer.environmentName ?? answer, "Harness desk");
await both("a setting", ({ settings }) => settings.environmentName === "Harness desk");

await saved(
  set({
    textGenerators: {
      gen: {
        kind: "openaiCompatible",
        enabled: true,
        label: "G",
        baseUrl: "http://a/v1",
        model: "m",
        apiKey: "harness-key",
      },
    },
  }),
);
const withKey = await both("a key", ({ settings }) => settings.textGenerators.gen !== undefined);
check(
  "the key itself is not sent",
  JSON.stringify(withKey.settings).includes("harness-key"),
  false,
);

const instance = {
  driver: "pi",
  enabled: false,
  environment: [{ name: "A", value: "harness-value", sensitive: true }],
};
await saved(
  web.run(web.server.mutateProviderInstance, {
    patch: {},
    providerInstanceMutation: { operation: "create", instanceId: "harness", instance },
  }),
);
const withInstance = await both(
  "a provider instance",
  ({ settings }) => settings.providerInstances.harness !== undefined,
);
check(
  "its secret is not sent",
  JSON.stringify(withInstance.settings).includes("harness-value"),
  false,
);
const twice = await web.run(web.server.mutateProviderInstance, {
  patch: {},
  providerInstanceMutation: { operation: "create", instanceId: "harness", instance },
});
check("it cannot be made twice", twice.failed, "ServerSettingsError");
console.log(`    told: ${twice.message.split(" at ")[0]}`);

const rule = { key: "mod+shift+9", command: "sidebar.toggle" };
const bound = await web.run(web.server.upsertKeybinding, rule);
const hasKey = (key) => (config) =>
  config.keybindings.some(({ shortcut }) => shortcut.key === key && shortcut.shiftKey);
check("a shortcut is saved, defaults with it", hasKey("9")(bound), true);
const withRule = await Promise.all([web, plain].map((c) => c.until("the shortcut", hasKey("9"))));
check("both see the shortcut", withRule[0].keybindings, withRule[1].keybindings);
await web.run(web.server.upsertKeybinding, { ...rule, key: "mod+shift+8", replace: rule });
await plain.until("the shortcut moved", hasKey("8"));
await plain.run(plain.server.removeKeybinding, { ...rule, key: "mod+shift+8" });
const without = await Promise.all(
  [web, plain].map((client) => client.until("no shortcut", (config) => !hasKey("8")(config))),
);
check("and lose it when it is removed", without[0].keybindings, without[1].keybindings);

await Promise.all(
  [web, plain, web, plain].map((client, index) =>
    set({ projectAutoPullOverrides: { [`harness-${index}`]: true } }, client),
  ),
);
await both("four writers at once", ({ settings }) =>
  [0, 1, 2, 3].every((index) => settings.projectSettingsOverrides[`harness-${index}`]),
);

if (process.env.NARROW_TOKEN) {
  const narrow = await open(process.env.NARROW_TOKEN, {});
  const refused = await set({ environmentName: "no" }, narrow);
  check(
    "a session without the permission is refused",
    refused.failed,
    "EnvironmentAuthorizationError",
  );
  check("and nothing changed", web.config().settings.environmentName, "Harness desk");
}

const { settings, keybindings, issues } = web.config();
const digest = NodeCrypto.createHash("sha256")
  .update(JSON.stringify({ settings, keybindings, issues }))
  .digest("hex");
console.log(`${checks} checks passed, ending in ${digest.slice(0, 16)}`);
process.exit(0);
