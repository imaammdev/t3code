// A signed-in client as the apps make one (packages/client-runtime), for the client-*.mjs harnesses
// beside this file: node client-<name>.mjs <repo> <base-url>, with REFERENCE_TOKEN set.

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
export const source = (file) => load(NodePath.join(runtime, "src", file));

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
const VcsStatuses = await source("state/vcsStatuses.ts");
const { runAtomCommand } = await source("state/runtime.ts");
const { appendOrchestrationProtocol } = await source("connection/compatibility.ts");

await load(NodePath.join(repo, "packages/shared/src/testing/i18n.ts"));

export const { environmentId } = await fetch(`${baseUrl}/.well-known/t3/environment`).then(
  (response) => response.json(),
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
  loadVcsRefs: () => Effect.succeed(Option.none()),
  saveVcsRefs: () => Effect.void,
  removeVcsRefs: () => Effect.void,
  clearVcsRefs: () => Effect.void,
  loadThread: () => Effect.succeed(Option.none()),
  saveThread: () => Effect.void,
  saveThreadIfNewer: () => Effect.succeed(false),
  removeThread: () => Effect.void,
};

/** What a client needs besides to follow threads and to send to them. */
export const threads = async () => {
  const Threads = await source("state/environmentThreads.ts");
  const Snapshots = await source("state/boundedThreadSnapshotHttp.ts");
  const SecureRandom = await effect("crypto/SecureRandom");
  const random = Layer.effect(
    SecureRandom.SecureRandom,
    Effect.succeed(SecureRandom.make((size) => NodeCrypto.randomBytes(size))),
  );
  return Layer.mergeAll(Threads.layer, random).pipe(Layer.provideMerge(Snapshots.layer));
};

/** One signed-in client: a real session under a supervisor that never has to reconnect. */
export const open = async (token, subscription, more = Layer.empty) => {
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
  const layer = Layer.mergeAll(Servers.layer(subscription), VcsStatuses.layer, more).pipe(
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
  return { atoms, registry, server, run, until, config: () => registry.get(config) };
};
