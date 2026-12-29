// Signs in with the clients' own code (packages/client-runtime): a bearer client, a DPoP client and
// a browser. It keeps what it got in <state.json>, which holds live tokens; a second run, against
// another server over the same data, first signs in with what the first run kept. It writes.
//   PAIRING_URLS="<three urls>" ADMIN_TOKEN=<token> node sign-in.mjs <repo> <base-url> <state.json>

import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const [repo, baseUrl, stateFile] = process.argv.slice(2);
const pairingUrls = process.env.PAIRING_URLS.split(/\s+/).filter(Boolean);
const runtime = NodePath.join(repo, "packages/client-runtime");
const require = NodeModule.createRequire(NodePath.join(runtime, "package.json"));
const load = (file) => import(NodeURL.pathToFileURL(file).href);
const effect = (name) => load(require.resolve(`effect/${name}`));
const source = (file) => load(NodePath.join(runtime, "src", file));

const [Effect, Layer, Option, Stream, SubscriptionRef] = await Promise.all(
  ["Effect", "Layer", "Option", "Stream", "SubscriptionRef"].map(effect),
);
const Digest = await effect("crypto/Digest");
const SecureRandom = await effect("crypto/SecureRandom");
const FetchHttpClient = await effect("http/FetchHttpClient");
const Socket = await effect("socket/Socket");
const Onboarding = await source("connection/onboarding.ts");
const Registry = await source("connection/registry.ts");
const Credentials = await source("connection/credentialStore.ts");
const Capabilities = await source("platform/capabilities.ts");
const Authorization = await source("authorization/service.ts");
const TokenStore = await source("authorization/tokenStore.ts");
const Remote = await source("authorization/remote.ts");
const Relay = await source("relay/managedRelay.ts");
const DpopProof = await source("relay/dpopProof.ts");
const RpcSession = await source("rpc/session.ts");
const Http = await source("rpc/http.ts");
const { appendOrchestrationProtocol } = await source("connection/compatibility.ts");
const { DpopConnectionCredential, BearerConnectionCredential } =
  await source("connection/catalog.ts");

await load(NodePath.join(repo, "packages/shared/src/testing/i18n.ts"));

const kept = NodeFS.existsSync(stateFile) ? JSON.parse(NodeFS.readFileSync(stateFile, "utf8")) : {};
let checks = 0;
const check = (name, actual, expected) => {
  NodeAssert.deepEqual(actual, expected, name);
  checks += 1;
  console.log(`ok  ${name}`);
};
const subtle = globalThis.crypto.subtle;
const ES256 = { name: "ECDSA", namedCurve: "P-256" };
kept.key ??= await subtle
  .generateKey(ES256, true, ["sign", "verify"])
  .then((pair) => subtle.exportKey("jwk", pair.privateKey));
const privateKey = await subtle.importKey("jwk", kept.key, ES256, false, ["sign"]);
const { kty, crv, x, y } = kept.key;
const proofKey = {
  publicJwk: { kty, crv, x, y },
  sign: (input) =>
    Effect.promise(() =>
      subtle
        .sign({ name: "ECDSA", hash: "SHA-256" }, privateKey, input)
        .then((bytes) => new Uint8Array(bytes)),
    ),
};

const registered = [];
const credentials = new Map();
const missing = (service) =>
  new Proxy({}, { get: (_, key) => Effect.die(new Error(`${service}.${String(key)} was used`)) });
const metadata = { label: "Harness", deviceType: "desktop", os: "macOS", surface: "web" };
const crypto = Layer.mergeAll(Digest.layerWebCrypto, SecureRandom.layerWebCrypto);
const signer = DpopProof.layerSigner({
  keyStore: "webcrypto",
  loadOrCreateKey: Effect.succeed(proofKey),
}).pipe(Layer.provide(crypto));
// What an app supplies: where it saves connections, and who it is.
const app = Layer.mergeAll(
  FetchHttpClient.layer,
  Layer.succeed(Capabilities.ClientPresentation, { metadata }),
  Layer.succeed(Capabilities.SshEnvironmentGateway, missing("ssh")),
  Layer.succeed(Capabilities.CloudSession, {
    identity: Effect.succeed(Option.none()),
    clerkToken: Effect.die(new Error("no cloud account")),
  }),
  Layer.succeed(Capabilities.RelayDeviceIdentity, missing("relay device")),
  Layer.succeed(Relay.ManagedRelayClient, missing("relay")),
  Layer.succeed(TokenStore.RemoteDpopAccessTokenStore, missing("relay tokens")),
  Layer.succeed(Credentials.ConnectionCredentialStore, {
    get: (id) => Effect.succeed(Option.fromUndefinedOr(credentials.get(id))),
    put: (id, credential) => Effect.sync(() => void credentials.set(id, credential)),
    remove: (id) => Effect.sync(() => void credentials.delete(id)),
  }),
  Layer.effect(
    Registry.EnvironmentRegistry,
    Effect.gen(function* () {
      return {
        entries: yield* SubscriptionRef.make(new Map()),
        assertKnownAddress: () => Effect.void,
        register: (registration) => Effect.sync(() => registered.push(registration) > 0),
        setCompatibility: () => Effect.void,
        setEnabled: () => Effect.void,
      };
    }),
  ),
  Layer.succeed(Socket.WebSocketConstructor, (url, options) => new WebSocket(url, options)),
);
const authorization = Authorization.layerWithOptions({}).pipe(
  Layer.provideMerge(Layer.mergeAll(app, signer)),
);
const sessions = RpcSession.layer({}).pipe(Layer.provide(app));
const run = (work, layer) => Effect.runPromise(work.pipe(Effect.provide(layer), Effect.scoped));
const refusal = (work, layer = authorization) => run(Effect.flip(work), layer);

/** Pairs as the app does; without a signer the runtime falls back to a bearer session. */
const pairWith = (pairingUrl, layer) =>
  Effect.gen(function* () {
    const onboarding = yield* Onboarding.make;
    yield* onboarding.registerPairing({ pairingUrl });
    return registered.at(-1);
  }).pipe(Effect.provide(layer));

/** Opens the socket the runtime prepared and asks as the app does when it starts. */
const connect = (prepared, target) =>
  Effect.gen(function* () {
    const factory = yield* RpcSession.RpcSessionFactory;
    const socketUrl = appendOrchestrationProtocol(prepared.socketUrl);
    const session = yield* factory.connect({ ...prepared, socketUrl, target });
    yield* session.ready;
    const config = yield* session.initialConfig;
    yield* session.probe;
    const access = yield* session.client.subscribeAuthAccess({}).pipe(
      Stream.take(1),
      Stream.runCollect,
      Effect.map((items) => items[0].payload.clientSessions.find((client) => client.current)),
    );
    return { environmentId: config.environment.environmentId, access };
  });
const open = async (name, prepared, target) => {
  const seen = await run(connect(prepared, target), sessions);
  check(`${name}: the socket opens and answers`, seen.environmentId, target.environmentId);
  check(`${name}: and lists this client as connected`, seen.access?.connected, true);
};

const environmentOf = (connection) => ({
  expectedEnvironmentId: connection.target.environmentId,
  httpBaseUrl: connection.profile.httpBaseUrl,
  wsBaseUrl: connection.profile.wsBaseUrl,
});
const bearerIn = async (name, connection, token) => {
  const state = await run(
    Remote.fetchRemoteSessionState({ httpBaseUrl: baseUrl, bearerToken: token }),
    app,
  );
  check(
    `${name}: signed in`,
    [state.authenticated, state.sessionMethod],
    [true, "bearer-access-token"],
  );
  const prepared = await run(
    Effect.flatMap(Authorization.RemoteEnvironmentAuthorization, (service) =>
      service.authorizeBearer({
        ...environmentOf(connection),
        bearerToken: token,
        connectionMethod: "direct",
      }),
    ),
    authorization,
  );
  await open(name, prepared, connection.target);
};
const dpopSession = (connection, renew) =>
  Effect.gen(function* () {
    const service = yield* Authorization.RemoteEnvironmentAuthorization;
    const { connectionId } = connection.target;
    const { httpBaseUrl } = connection.profile;
    if (renew)
      yield* service.authorizeDirectDpopHttp(
        { connectionId, httpBaseUrl },
        credentials.get(connectionId).accessToken,
      );
    return yield* service.authorizeDirectDpop({ ...environmentOf(connection), connectionId });
  });
const sessionStateWithProof = (accessToken, dpop) =>
  Effect.gen(function* () {
    const client = yield* Http.makeEnvironmentHttpApiGroupClient(baseUrl, "auth");
    return yield* client.session({ headers: { authorization: `DPoP ${accessToken}`, dpop } });
  });
const proofFor = (accessToken) =>
  Effect.flatMap(Relay.ManagedRelayDpopSigner, (service) =>
    service.createProof({ method: "GET", url: `${baseUrl}/api/auth/session`, accessToken }),
  );
const dpopIn = async (name, connection, token) => {
  const id = connection.target.connectionId;
  credentials.set(id, token);
  const state = await run(
    Effect.flatMap(proofFor(token.accessToken), (proof) =>
      sessionStateWithProof(token.accessToken, proof),
    ),
    authorization,
  );
  check(
    `${name}: signed in`,
    [state.authenticated, state.sessionMethod],
    [true, "dpop-access-token"],
  );
  await open(name, await run(dpopSession(connection), authorization), connection.target);
  const renewed = await run(dpopSession(connection, true), authorization);
  check(`${name}: renews its token`, credentials.get(id).accessToken !== token.accessToken, true);
  await open(`${name}, renewed`, renewed, connection.target);
  const asBearer = await run(
    Remote.fetchRemoteSessionState({
      httpBaseUrl: baseUrl,
      bearerToken: credentials.get(id).accessToken,
    }),
    app,
  );
  check(`${name}: its token without its key is nobody`, asBearer.authenticated, false);
};

/** The browser's requests go through the same generated client; only the cookie jar is ours. */
const browser = (cookie) => {
  const jar = { cookie };
  const withCookie = async (input, init) => {
    const headers = new Headers(init?.headers);
    if (jar.cookie) headers.set("cookie", jar.cookie);
    const response = await fetch(input, { ...init, headers });
    for (const line of response.headers.getSetCookie()) jar.cookie = line.split(";")[0];
    return response;
  };
  const layer = FetchHttpClient.layer.pipe(
    Layer.provide(Layer.succeed(FetchHttpClient.Fetch, withCookie)),
  );
  const ask = (work) =>
    run(Effect.flatMap(Http.makeEnvironmentHttpApiGroupClient(baseUrl, "auth"), work), layer);
  return { jar, ask };
};
const browserIn = async (name, { jar, ask }, target) => {
  const state = await ask((client) => client.session({ headers: {} }));
  check(
    `${name}: signed in`,
    [state.authenticated, state.sessionMethod],
    [true, "browser-session-cookie"],
  );
  const socketUrl = `${baseUrl.replace("http", "ws")}/ws`;
  const socketHeaders = { cookie: jar.cookie, origin: baseUrl };
  const { environmentId } = target;
  await open(name, { environmentId, socketUrl, socketHeaders, httpAuthorization: null }, target);
};
const credentialOf = (url) => new URLSearchParams(new URL(url).hash.slice(1)).get("token");

if (kept.bearer) {
  const connection = kept.connection;
  await bearerIn("bearer session from the other server", connection, kept.bearer);
  const replayed = await run(sessionStateWithProof(kept.dpop.accessToken, kept.usedProof), app);
  check("a proof the other server saw is not taken again", replayed.authenticated, false);
  await dpopIn(
    "DPoP session from the other server",
    connection,
    new DpopConnectionCredential(kept.dpop),
  );
  await browserIn("browser cookie from the other server", browser(kept.cookie), connection.target);
  const reused = await refusal(pairWith(kept.spentUrl, app));
  check("a link spent at the other server is refused", reused._tag, "ConnectionBlockedError");
}

const [bearerUrl, dpopUrl, browserUrl] = pairingUrls;
const plain = await run(pairWith(bearerUrl, app), app);
check(
  "without a key, pairing gives a bearer session",
  plain.credential._tag,
  "BearerConnectionCredential",
);
NodeAssert.ok(plain.credential instanceof BearerConnectionCredential);
await bearerIn("bearer client", plain, plain.credential.token);

const bound = await run(pairWith(dpopUrl, authorization), authorization);
check(
  "with a key, pairing gives a DPoP session",
  bound.credential._tag,
  "DpopConnectionCredential",
);
await dpopIn("DPoP client", bound, bound.credential);

const spent = await refusal(pairWith(dpopUrl, authorization));
check("the link does not work twice", spent._tag, "ConnectionBlockedError");
console.log(`    told: ${spent.detail}`);

const web = browser();
const nobody = await web.ask((client) => client.session({ headers: {} }));
check("a browser starts as nobody", nobody.authenticated, false);
const signedIn = await web.ask((client) =>
  client.browserSession({ payload: { credential: credentialOf(browserUrl) } }),
);
check("the Pair screen's request signs in", signedIn.authenticated, true);
await browserIn("browser", web, plain.target);
const wrong = await web.ask((client) =>
  Effect.flip(client.browserSession({ payload: { credential: credentialOf(browserUrl) } })),
);
check(
  "and not twice",
  [wrong._tag, wrong.reason],
  ["EnvironmentAuthInvalidError", "invalid_credential"],
);

const last = credentials.get(bound.target.connectionId);
const usedProof = await run(proofFor(last.accessToken), authorization);
const first = await run(sessionStateWithProof(last.accessToken, usedProof), app);
check("a proof works once", first.authenticated, true);
const again = await run(sessionStateWithProof(last.accessToken, usedProof), app);
check("and only once", again.authenticated, false);

/** The owner's Connections page: makes, watches and withdraws access while a client loses it. */
const admin = process.env.ADMIN_TOKEN.trim();
const headers = { authorization: `Bearer ${admin}` };
const asOwner = (work) =>
  run(Effect.flatMap(Http.makeEnvironmentHttpApiGroupClient(baseUrl, "auth"), work), app);
const started = Promise.withResolvers();
const ownerSocket = await run(
  Remote.resolveRemoteWebSocketConnectionUrl({
    wsBaseUrl: plain.profile.wsBaseUrl,
    httpBaseUrl: baseUrl,
    bearerToken: admin,
  }),
  app,
);
const watched = run(
  Effect.gen(function* () {
    const factory = yield* RpcSession.RpcSessionFactory;
    const socketUrl = appendOrchestrationProtocol(ownerSocket);
    const { target } = plain;
    const { environmentId } = target;
    const session = yield* factory.connect({
      environmentId,
      socketUrl,
      httpAuthorization: null,
      target,
    });
    yield* session.ready;
    return yield* session.client.subscribeAuthAccess({}).pipe(
      Stream.tap((event) =>
        event.type === "snapshot" ? Effect.sync(started.resolve) : Effect.void,
      ),
      Stream.takeUntil((event) => event.type === "clientRemoved"),
      Stream.runCollect,
      Effect.timeout("20 seconds"),
    );
  }),
  sessions,
);
await Promise.race([started.promise, watched]);
const link = await asOwner((client) =>
  client.pairingCredential({ headers, payload: { label: "Harness" } }),
);
const withdrawn = await asOwner((client) =>
  client.revokePairingLink({ headers, payload: { id: link.id } }),
);
check("the owner makes a link and withdraws it", withdrawn.revoked, true);
const late = await refusal(pairWith(`${baseUrl}/pair#token=${link.credential}`, app), app);
check("a withdrawn link is refused", late._tag, "ConnectionBlockedError");
const extra = await asOwner((client) => client.pairingCredential({ headers, payload: {} }));
const guest = await run(pairWith(`${baseUrl}/pair#token=${extra.credential}`, app), app);
const stateOf = (bearerToken) =>
  run(Remote.fetchRemoteSessionState({ httpBaseUrl: baseUrl, bearerToken }), app);
check(
  "the owner's link signs a device in",
  (await stateOf(guest.credential.token)).authenticated,
  true,
);
const { sid } = JSON.parse(Buffer.from(guest.credential.token.split(".")[0], "base64url"));
const gone = await asOwner((client) =>
  client.revokeClient({ headers, payload: { sessionId: sid } }),
);
check("the owner signs it out", gone.revoked, true);
check("and it is nobody", (await stateOf(guest.credential.token)).authenticated, false);
const ticket = await refusal(
  Remote.issueRemoteWebSocketTicket({
    httpBaseUrl: baseUrl,
    bearerToken: guest.credential.token,
    use: "rpc",
  }),
  app,
);
check(
  "and is told why",
  [ticket._tag, ticket.credentialFailureReason],
  ["EnvironmentAuthInvalidError", "session_revoked"],
);
console.log(`    the owner saw: ${(await watched).map((event) => event.type).join(", ")}`);
if (process.env.REVOKE_OTHERS) {
  const others = await asOwner((client) => client.revokeOtherClients({ headers, payload: {} }));
  check("the owner signs everyone else out", others.revokedCount > 0, true);
  check("and they are nobody", (await stateOf(plain.credential.token)).authenticated, false);
  check("but the owner stays", (await stateOf(admin)).authenticated, true);
}

NodeFS.writeFileSync(
  stateFile,
  JSON.stringify({
    ...kept,
    connection: { target: { ...plain.target }, profile: { ...plain.profile } },
    bearer: plain.credential.token,
    dpop: { accessToken: last.accessToken, expiresAtEpochMs: last.expiresAtEpochMs },
    cookie: web.jar.cookie,
    usedProof,
    spentUrl: dpopUrl,
  }),
  { mode: 0o600 },
);
console.log(`${checks} checks passed`);
process.exit(0);
