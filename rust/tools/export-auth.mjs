// What signing in needs from the TypeScript source: the SQL of pairing links,
// sessions and T3 Connect devices, the payloads of the sign-in routes, the
// limits of codes, sessions and proofs, and how a client is described.

const CONTRACTS = "packages/contracts/src/auth.ts";
const SERVER = "apps/server/src/auth";

/** One statement each repository call runs, with every `?` named by what was bound there. */
async function statements({ effect, load, sqlLayerOver }) {
  const Effect = await effect("Effect");
  const Layer = await effect("Layer");
  const Context = await effect("Context");
  const DateTime = await effect("DateTime");
  const PairingLinks = await load("apps/server/src/persistence/AuthPairingLinks.ts");
  const Sessions = await load("apps/server/src/persistence/AuthSessions.ts");
  const Devices = await load("apps/server/src/persistence/AuthConnectDevices.ts");
  const at = (millis) => DateTime.makeUnsafe(millis);
  const [now, created, expires, step] = [0, 1, 2, 3].map(at);
  const names = new Map([
    [DateTime.formatIso(now), "now"],
    [DateTime.formatIso(created), "createdAt"],
    [DateTime.formatIso(expires), "expiresAt"],
    [DateTime.formatIso(step), "onlyIfExpiresBy"],
    ['["relay:read"]', "scopes"],
    ...["id", "credential", "subject", "label", "key", "keep", "sessionId", "replaced"].map(
      (name) => [`$${name}`, name],
    ),
    ...["ipAddress", "userAgent", "os", "browser"].map((name) => [`$${name}`, name]),
    ["tablet", "deviceType"],
    ["dpop-access-token", "method"],
  ]);
  const notes = [];
  const execute = (sql, params) =>
    Effect.sync(() => {
      notes.push({
        sql,
        params: params.map((param) =>
          names.has(param) ? { bind: names.get(param) } : { value: param },
        ),
      });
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
        Layer.mergeAll(PairingLinks.layer, Sessions.layer, Devices.layer).pipe(
          Layer.provideMerge(await sqlLayerOver(connection)),
        ),
      ),
    ),
  );
  const record = async (call) => {
    notes.length = 0;
    await Effect.runPromise(call);
    return notes.filter(({ sql }) => !/^\s*(BEGIN|COMMIT|SAVEPOINT|RELEASE|PRAGMA)/.test(sql));
  };
  const one = async (call) => {
    const found = await record(call);
    if (found.length !== 1) throw new Error(`${found.length} statements where one was expected`);
    return found[0];
  };
  const links = Context.get(context, PairingLinks.AuthPairingLinkRepository);
  const sessions = Context.get(context, Sessions.AuthSessionRepository);
  const devices = Context.get(context, Devices.AuthConnectDeviceRepository);
  const session = {
    sessionId: "$sessionId",
    subject: "$subject",
    scopes: ["relay:read"],
    method: "dpop-access-token",
    client: {
      label: "$label",
      ipAddress: "$ipAddress",
      userAgent: "$userAgent",
      deviceType: "tablet",
      os: "$os",
      browser: "$browser",
    },
    issuedAt: created,
    expiresAt: expires,
    proofKeyThumbprint: "$key",
  };
  const spend = { credential: "$credential", proofKeyThumbprint: "$key", consumedAt: now, now };
  const [replaceActive, createAfter] = await record(
    sessions.createReplacingActive({ session, revokedAt: now, replaceSessionId: "$replaced" }),
  );
  const createSession = await one(sessions.create(session));
  if (createAfter?.sql !== createSession.sql) throw new Error("replacing a session changed");
  return {
    createLink: await one(
      links.create({
        id: "$id",
        credential: "$credential",
        method: "one-time-token",
        scopes: ["relay:read"],
        subject: "$subject",
        label: "$label",
        proofKeyThumbprint: "$key",
        createdAt: created,
        expiresAt: expires,
      }),
    ),
    spendLink: await one(links.consumeAvailable(spend)),
    spendLinkFor: await one(links.consumeAvailable({ ...spend, requestedScopes: ["relay:read"] })),
    linkByCredential: await one(links.getByCredential({ credential: "$credential" })),
    revokeLink: await one(links.revoke({ id: "$id", revokedAt: now })),
    revokeLinksOfKey: await one(
      links.revokeUnspentByProofKey({
        proofKeyThumbprint: "$key",
        keepProofKeyThumbprint: null,
        includeUnbound: false,
        revokedAt: now,
      }),
    ),
    revokeOtherLinks: await one(
      links.revokeUnspentByProofKey({
        proofKeyThumbprint: null,
        keepProofKeyThumbprint: "$keep",
        includeUnbound: true,
        revokedAt: now,
      }),
    ),
    createSession,
    createSessionIfAbsent: await one(sessions.createIfAbsent(session)),
    replaceActive,
    sessionById: await one(sessions.getById({ sessionId: "$sessionId" })),
    revokeSession: await one(sessions.revoke({ sessionId: "$sessionId", revokedAt: now })),
    extendSession: await one(sessions.extend({ sessionId: "$sessionId", expiresAt: expires, now })),
    revokeOtherSessions: await one(
      sessions.revokeAllExcept({ currentSessionId: "$sessionId", revokedAt: now }),
    ),
    keyOfSession: await one(sessions.getProofKeyThumbprint({ sessionId: "$sessionId" })),
    revokeSessionsOfKey: await one(
      sessions.revokeByProofKey({ proofKeyThumbprint: "$key", revokedAt: now }),
    ),
    removeDevice: await one(devices.remove("$key")),
    removeOtherDevices: await one(devices.removeAllExcept("$keep")),
  };
}

/** What a private function answers for each pattern it tries, in order. */
function patterns(source, name) {
  const start = source.indexOf(`function ${name}(`);
  const body = source.slice(start, source.indexOf("\n}\n", start));
  const found = [...body.matchAll(/if \((.*\.test\(.*)\)\s*\{?\s*return "([\w]+)"/g)].map(
    ([, test, answer]) => [
      [...test.matchAll(/(?<!!)\/((?:\\.|[^/\\])+)\/\.test/g)].map(([, text]) => text).join("|"),
      answer,
    ],
  );
  if (start === -1 || found.length === 0 || found.some(([pattern]) => pattern === ""))
    throw new Error(`${name} changed`);
  return found;
}

const AGENTS = [
  "",
  "  ",
  "curl/8.7.1",
  "node",
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36",
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15",
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/138.0.0.0 Safari/537.36 Edg/138.0.0.0",
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/138.0.0.0 Safari/537.36 OPR/120.0.0.0",
  "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
  "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15 CriOS/138.0 Mobile/15E148 Safari/604.1",
  "Mozilla/5.0 (iPad; CPU OS 18_5 like Mac OS X) AppleWebKit/605.1.15 Version/18.5 Mobile/15E148 Safari/604.1",
  "Mozilla/5.0 (Linux; Android 16; Pixel 9) AppleWebKit/537.36 Chrome/138.0.0.0 Mobile Safari/537.36",
  "Mozilla/5.0 (Linux; Android 16) AppleWebKit/537.36 Chrome/138.0.0.0 Safari/537.36",
  "T3Code/1.0 Electron/37.0.0 Chrome/138.0.0.0 Safari/537.36 (Macintosh)",
  "Googlebot/2.1 (+http://www.google.com/bot.html)",
];

const PEERS = [
  ["127.0.0.1", undefined],
  ["127.0.0.1", "10.0.0.1, 10.0.0.2"],
  ["127.0.0.1", "unknown"],
  ["127.0.0.1", "10.0.0.1,"],
  ["::1", "fd7a::1"],
  ["::ffff:127.0.0.9", "::ffff:10.0.0.3"],
  ["192.168.1.4", "10.0.0.1"],
  ["::ffff:192.168.1.4", undefined],
];

export async function exportAuth({ effect, load, sourceOf, sqlLayerOver, write }) {
  const Schema = await effect("Schema");
  const DateTime = await effect("DateTime");
  const auth = await load(CONTRACTS);
  const dpop = await load("packages/shared/src/dpop.ts");
  const serverDpop = await load(`${SERVER}/dpop.ts`);
  const cors = await load("apps/server/src/httpCors.ts");
  const cloud = await load("apps/server/src/cloud/CloudLink.ts");
  const environment = await load(`${SERVER}/EnvironmentAuth.ts`);
  const dev = await load(`${SERVER}/ReusableDevAuth.ts`);
  const utils = await load(`${SERVER}/utils.ts`);
  const links = await load("apps/server/src/persistence/AuthPairingLinks.ts");
  const { RuntimeMode } = await load("packages/contracts/src/providerPolicy.ts");
  const [store, grants, service, replayMarkers] = [
    `${SERVER}/SessionStore.ts`,
    `${SERVER}/PairingGrantStore.ts`,
    `${SERVER}/EnvironmentAuth.ts`,
    `${SERVER}/replayMarkers.ts`,
  ].map(sourceOf);
  const millis = (source, name) => {
    const found = new RegExp(`${name} = Duration\\.(minutes|hours|days)\\((\\d+)\\)`).exec(source);
    if (found === null) throw new Error(`${name} moved`);
    return Number(found[2]) * { minutes: 60_000, hours: 3_600_000, days: 86_400_000 }[found[1]];
  };
  const text = (source, pattern) => {
    const found = pattern.exec(source);
    if (found === null) throw new Error(`${pattern} matches nothing`);
    return found[1];
  };
  const payload = (schema) => {
    const document = Schema.toJsonSchemaDocument(schema);
    if (JSON.stringify(document.schema).includes("$ref")) throw new Error("a payload names a type");
    return document.schema;
  };
  // A purpose nothing may name exports with a null type, so the first form says so itself.
  const pairing = payload(auth.AuthCreatePairingCredentialInput);
  const recorded = await statements({ effect, load, sqlLayerOver });
  const clients = sourceOf(`${SERVER}/utils.ts`);
  const levels = auth.AuthMcpClientAccess.literals;
  write("auth.json", {
    statements: recorded,
    scopes: {
      all: auth.AuthEnvironmentScope.literals,
      grantable: auth.AuthGrantScope.literals,
      standard: auth.AuthStandardClientScopes,
      administrative: auth.AuthAdministrativeClientScopes,
      ofAccess: Object.fromEntries(levels.map((level) => [level, auth.mcpClientScopes(level)])),
    },
    codes: {
      alphabet: auth.PAIRING_CODE_ALPHABET,
      length: auth.PAIRING_CODE_LENGTH,
      approvalPrefixes: Object.fromEntries(
        levels.map((level) => [level, auth.mcpApprovalCode(level, "")]),
      ),
    },
    subjects: {
      link: text(service, /const PAIRING_LINK_SUBJECT = "([^"]+)"/),
      startup: environment.INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT,
      connect: environment.CLOUD_CONNECT_SUBJECT,
      mcpClient: text(service, /const MCP_CLIENT_SUBJECT = "([^"]+)"/),
      approvalPrefix: links.MCP_APPROVAL_SUBJECT_PREFIX,
      peerLinkPrefix: links.PEER_LINK_PAIRING_SUBJECT_PREFIX,
      dev: text(store, /subject: "(reusable-dev-token)"/),
      devChild: text(service, /subject: "(reusable-dev-token-child)"/),
    },
    lifetimes: {
      session: millis(store, "DEFAULT_SESSION_TTL"),
      ticket: millis(store, "DEFAULT_WEBSOCKET_TOKEN_TTL"),
      link: millis(grants, "DEFAULT_ONE_TIME_TOKEN_TTL_MINUTES"),
      devStartupLink: millis(grants, "DEV_STARTUP_TTL_HOURS"),
      renewableToken: millis(service, "RENEWABLE_ACCESS_TOKEN_TTL"),
      renewalWindow: millis(service, "RENEWABLE_SESSION_WINDOW"),
      boundToken: 3_600_000 * Number(text(service, /: Duration\.hours\((\d+)\),\n\s*\}\n/)),
      devCookie: 86_400_000 * Number(text(service, /DateTime\.add\(now, \{ days: (\d+) \}\)/)),
      replayMarker: millis(replayMarkers, "REPLAY_MARKER_MAX_AGE"),
      proofClockSkew: dpop.DPOP_MAX_CLOCK_SKEW_SECONDS * 1000,
    },
    runtimeModes: RuntimeMode.literals,
    dev: {
      label: text(store, /label: "(Reusable dev token)"/),
      sessionPrefix: dev.REUSABLE_DEV_SESSION_PREFIX,
      expiresAt: DateTime.formatIso(dev.REUSABLE_DEV_SESSION_EXPIRES_AT),
      cookiePrefix: text(sourceOf(`${SERVER}/ReusableDevAuth.ts`), /cookieName: `(\w+)\$\{/),
      shortestToken: Number(
        text(sourceOf("apps/server/src/cli/config.ts"), /must contain at least (\d+) characters/),
      ),
    },
    replayMarkers: {
      proof: serverDpop.DPOP_REPLAY_MARKER_PREFIX,
      all: [serverDpop.DPOP_REPLAY_MARKER_PREFIX, ...cloud.CLOUD_REPLAY_MARKER_PREFIXES],
    },
    tokenTypes: {
      grant: auth.AuthTokenExchangeGrantType,
      access: auth.AuthAccessTokenType,
      pairing: auth.AuthEnvironmentBootstrapTokenType,
    },
    cors: {
      methods: cors.browserApiCorsAllowedMethods,
      headers: cors.browserApiCorsAllowedHeaders,
      exposed: cors.browserApiCorsExposedHeaders,
      desktopOrigins: cors.DESKTOP_RENDERER_ORIGINS,
      maxAge: Number(
        text(
          sourceOf("apps/server/src/server.ts") + sourceOf("apps/server/src/http.ts"),
          /maxAge: (\d+)/,
        ),
      ),
    },
    clients: {
      deviceTypes: patterns(clients, "inferDeviceType"),
      browsers: patterns(clients, "inferBrowser"),
      systems: patterns(clients, "inferOs"),
    },
    payloads: {
      browserSession: payload(auth.AuthBrowserSessionRequest),
      token: payload(auth.AuthTokenExchangeRequest),
      pairingToken: pairing,
      revokeLink: payload(auth.AuthRevokePairingLinkInput),
      revokeClient: payload(auth.AuthRevokeClientSessionInput),
    },
  });
  const metadata = (agent, peer, forwarded) =>
    utils.deriveAuthClientMetadata({
      request: {
        headers: {
          ...(agent === undefined ? {} : { "user-agent": agent }),
          ...(forwarded === undefined ? {} : { "x-forwarded-for": forwarded }),
        },
        source: { socket: { remoteAddress: peer } },
      },
    });
  write("auth-cases.json", {
    agents: AGENTS.map((agent) => ({ agent, client: metadata(agent, "127.0.0.1") })),
    peers: PEERS.map(([peer, forwarded]) => ({
      peer,
      forwarded: forwarded ?? null,
      ipAddress: metadata(undefined, peer, forwarded).ipAddress,
    })),
    approvalCodes: Object.fromEntries(
      [
        "READ-23456789ABCD",
        " full-23456789abcd ",
        "FULL-23456789ABC1",
        "FULL-23456789ABC",
        "NONE-23456789ABCD",
        "FULL 23456789ABCD",
      ].map((code) => [code, auth.parseMcpApprovalCode(code)?.code ?? null]),
    ),
  });
  return Object.fromEntries(
    Object.entries(recorded).map(([name, statement]) => [`auth-${name}`, statement]),
  );
}
