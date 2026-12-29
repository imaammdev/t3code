// Records what a running server answers to a fixed set of HTTP and WebSocket probes.
// Run against the original TypeScript server and against the Rust server, then
// compare the two recordings with compare.py.
//   REFERENCE_TOKEN=<bearer token> node record.mjs http://127.0.0.1:13773 out.json

import * as NodeFS from "node:fs";

const [baseUrl, outFile] = process.argv.slice(2);
const token = process.env.REFERENCE_TOKEN?.trim();
if (!baseUrl || !outFile || !token) {
  console.error("usage: REFERENCE_TOKEN=... node record.mjs <base-url> <out.json>");
  process.exit(2);
}

// How long a stream sends nothing before its first items count as complete.
const QUIET_MS = 2500;
const PROTOCOL = "orchestrationProtocol=2";
const PROTOCOL_HEADER = { "x-t3-orchestration-protocol": "2" };
const SECRET_KEYS = /token|ticket|secret|proof|credential/i;
const KEPT_HEADERS = [
  "content-type",
  "cache-control",
  "www-authenticate",
  "upgrade",
  "connection",
  "vary",
  "access-control-allow-origin",
  "content-security-policy",
  "x-content-type-options",
  "etag",
  "last-modified",
  "accept-ranges",
  "content-range",
];

function redact(value, key = "") {
  if (typeof value === "string") {
    if (
      value.includes(token) ||
      (process.env.NARROW_TOKEN && value.includes(process.env.NARROW_TOKEN.trim()))
    )
      return "<redacted>";
    return SECRET_KEYS.test(key) && value.length >= 16 ? "<redacted>" : value;
  }
  if (Array.isArray(value)) return value.map((item) => redact(item, key));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, redact(v, k)]));
  }
  return value;
}

// The same claims with the last signature character changed.
const forged = (value) => `${value.slice(0, -1)}${value.endsWith("A") ? "B" : "A"}`;

async function http(
  name,
  method,
  path,
  { auth = false, bearer, scheme = "Bearer", body, headers: extra = {} } = {},
) {
  const headers = { ...extra };
  if (auth || bearer !== undefined) headers.authorization = `${scheme} ${bearer ?? token}`;
  if (body !== undefined) headers["content-type"] = "application/json";
  const response = await fetch(`${baseUrl}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    parsed = text.length > 400 ? `${text.slice(0, 400)}…(${text.length} chars)` : text;
  }
  return {
    name,
    request: {
      method,
      path: redact(path.replace(/wsTicket=[^&]+/, "wsTicket=<redacted>")),
      auth,
      ...(body === undefined ? {} : { body }),
    },
    status: response.status,
    headers: Object.fromEntries(
      KEPT_HEADERS.filter((h) => response.headers.has(h)).map((h) => [h, response.headers.get(h)]),
    ),
    body: redact(parsed),
    raw: parsed,
  };
}

// One scripted WebSocket conversation: each step sends a frame (or nothing) and
// then waits until `until` is satisfied by the frames received so far.
function socket(name, query, steps, { timeoutMs = 8000 } = {}) {
  return new Promise((resolve) => {
    const url = `${baseUrl.replace(/^http/, "ws")}/ws?${query}`;
    const received = [];
    const transcript = [];
    let step = 0;
    let done = false;
    let quiet = false;
    let quietTimer;
    const ws = new WebSocket(url);

    const finish = (outcome) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      clearTimeout(quietTimer);
      try {
        ws.close();
      } catch {}
      resolve({
        name,
        query: redact(query.replace(/wsTicket=[^&]+/, "wsTicket=<redacted>")),
        outcome,
        transcript,
      });
    };
    const timer = setTimeout(() => finish("timeout"), timeoutMs);

    const advance = () => {
      while (!done) {
        if (step > 0 && !steps[step - 1].until(received, quiet)) return;
        if (step === steps.length) return finish("completed");
        const next = steps[step++];
        if (next.send !== undefined) {
          transcript.push({ from: "client", frame: next.send });
          ws.send(JSON.stringify(next.send));
        }
      }
    };

    ws.addEventListener("open", advance);
    ws.addEventListener("message", (event) => {
      let frame;
      try {
        frame = JSON.parse(event.data);
      } catch {
        frame = { unparsed: String(event.data).slice(0, 200) };
      }
      received.push(frame);
      transcript.push({ from: "server", frame: redact(frame) });
      // A stream sends its next chunk only once the last one is acknowledged.
      for (const message of flat([frame])) {
        if (message._tag === "Chunk")
          ws.send(JSON.stringify({ _tag: "Ack", requestId: message.requestId }));
      }
      clearTimeout(quietTimer);
      quietTimer = setTimeout(() => {
        quiet = true;
        advance();
      }, QUIET_MS);
      advance();
    });
    ws.addEventListener("close", (event) => {
      transcript.push({ from: "server", closed: { code: event.code, reason: event.reason } });
      finish("closed");
    });
    ws.addEventListener("error", () => finish("error"));
  });
}

const flat = (frames) => frames.flatMap((frame) => (Array.isArray(frame) ? frame : [frame]));
const sawExit = (id) => (frames) =>
  flat(frames).some((m) => m._tag === "Exit" && m.requestId === id);
const sawPong = (frames) => flat(frames).some((m) => m._tag === "Pong");
const request = (id, tag, payload = {}) => ({ _tag: "Request", id, tag, payload, headers: [] });

async function ticket(route = "", bearer = token) {
  const result = await http("ticket", "POST", `/api/auth/websocket-ticket${route}`, { bearer });
  const value = Object.values(result.raw ?? {}).find(
    (v) => typeof v === "string" && v.length >= 16,
  );
  if (!value) throw new Error(`no ticket in response: ${JSON.stringify(result.body)}`);
  return value;
}

// Subscribes, keeps the items sent until the stream goes quiet, then hangs up.
async function stream(name, tag, payload, bearer = token) {
  const result = await socket(
    name,
    `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket("", bearer))}`,
    [
      {
        send: request("1", tag, payload),
        until: (frames, quiet) => quiet || sawExit("1")(frames),
      },
    ],
    { timeoutMs: 30_000 },
  );
  const frames = flat(result.transcript.filter((t) => t.from === "server").map((t) => t.frame));
  const { transcript: _transcript, ...kept } = result;
  return {
    ...kept,
    tag,
    payload,
    items: frames.filter((frame) => frame?._tag === "Chunk").flatMap((frame) => frame.values),
    exit: frames.find((frame) => frame?._tag === "Exit")?.exit ?? null,
  };
}

// One call that answers once.
const unary = async (name, tag, payload, bearer = token) =>
  socket(name, `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket("", bearer))}`, [
    { send: request("1", tag, payload), until: sawExit("1") },
  ]);

const probes = [];
const push = (entry) => {
  const { raw: _raw, ...kept } = entry;
  probes.push(kept);
};

push(await http("descriptor", "GET", "/.well-known/t3/environment"));
push(await http("session without credentials", "GET", "/api/auth/session"));
push(await http("session with bearer", "GET", "/api/auth/session", { auth: true }));
push(await http("ticket without credentials", "POST", "/api/auth/websocket-ticket"));
push(await http("ticket with bearer", "POST", "/api/auth/websocket-ticket", { auth: true }));
push(
  await http("ticket for the rpc route", "POST", "/api/auth/websocket-ticket/rpc", { auth: true }),
);
push(
  await http("ticket for the media route", "POST", "/api/auth/websocket-ticket/media", {
    auth: true,
  }),
);
push(
  await http("ticket for an unknown route", "POST", "/api/auth/websocket-ticket/bogus", {
    auth: true,
  }),
);
push(
  await http("session with a garbage bearer", "GET", "/api/auth/session", { bearer: "garbage" }),
);
push(
  await http("ticket with a garbage bearer", "POST", "/api/auth/websocket-ticket", {
    bearer: "garbage",
  }),
);
push(
  await http("ticket with a forged bearer", "POST", "/api/auth/websocket-ticket", {
    bearer: forged(token),
  }),
);
push(
  await http("ticket with a DPoP-scheme token", "POST", "/api/auth/websocket-ticket", {
    scheme: "DPoP",
    auth: true,
  }),
);
{
  const media = await ticket("/media");
  push(
    await http(
      "socket route with a media ticket",
      "GET",
      `/ws?${PROTOCOL}&wsTicket=${encodeURIComponent(media)}`,
    ),
  );
  push(
    await http(
      "socket route with the bearer as ticket",
      "GET",
      `/ws?${PROTOCOL}&wsTicket=${encodeURIComponent(token)}`,
    ),
  );
  push(await http("socket route with a bearer header", "GET", `/ws?${PROTOCOL}`, { auth: true }));
}
push(await http("unknown api route", "GET", "/api/does-not-exist"));
push(await http("socket route without protocol version", "GET", "/ws"));
push(await http("socket route with old protocol version", "GET", "/ws?orchestrationProtocol=1"));
push(await http("socket route without credentials", "GET", `/ws?${PROTOCOL}`));
push(
  await http("socket route with bad ticket", "GET", `/ws?${PROTOCOL}&wsTicket=not-a-real-ticket`),
);

push(
  await socket("ping", `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket())}`, [
    { send: { _tag: "Ping" }, until: sawPong },
  ]),
);
push(
  await socket("server.probe", `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket())}`, [
    { send: request("1", "server.probe"), until: sawExit("1") },
  ]),
);
// A session that may read terminals and nothing else, when one is supplied.
const narrow = process.env.NARROW_TOKEN?.trim();
if (narrow) {
  push(
    await socket(
      "server.probe without the permission",
      `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket("", narrow))}`,
      [{ send: request("1", "server.probe"), until: sawExit("1") }],
    ),
  );
  push(
    await stream(
      "stream: shell without the permission",
      "orchestration.subscribeShell",
      { requestCompletionMarker: true },
      narrow,
    ),
  );
  push(
    await http("shell over http without the permission", "GET", "/api/orchestration/shell", {
      bearer: narrow,
      headers: PROTOCOL_HEADER,
    }),
  );
  push(
    await socket(
      "server.getTraceDiagnostics without the permission",
      `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket("", narrow))}`,
      [{ send: request("1", "server.getTraceDiagnostics"), until: sawExit("1") }],
    ),
  );
}
push(
  await socket("server.getConfig", `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket())}`, [
    { send: request("1", "server.getConfig"), until: sawExit("1") },
  ]),
);
push(
  await socket("server.getSettings", `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket())}`, [
    { send: request("1", "server.getSettings"), until: sawExit("1") },
  ]),
);
push(
  await socket("unknown method", `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket())}`, [
    { send: request("1", "server.doesNotExist"), until: sawExit("1") },
  ]),
);
push(
  await socket("bad payload", `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket())}`, [
    {
      send: request("1", "server.getProviderRuntimeModeLimits", { nope: true }),
      until: sawExit("1"),
    },
  ]),
);
{
  const reused = await ticket();
  await socket("first use of a ticket", `${PROTOCOL}&wsTicket=${encodeURIComponent(reused)}`, [
    { send: { _tag: "Ping" }, until: sawPong },
  ]);
  push(
    await http(
      "socket route with a ticket used once already",
      "GET",
      `/ws?${PROTOCOL}&wsTicket=${encodeURIComponent(reused)}`,
    ),
  );
}

// The two streams a client opens first, with the payloads the web client sends.
const WEB_CONFIG = {
  keybindingsOverridesOnly: true,
  keybindingsDefaultsDigest: "2a68d8bffe295eac",
  sparseSettings: true,
  settingsDefaultsDigest: "59f5bf0070abf919",
  environmentThemes: true,
  usageLimitSources: true,
  hostPressure: true,
  usageLimitsCommand: true,
  workspaceSnapshotsOnDemand: true,
  providerCatalogsOnDemand: true,
  providerCatalogDigests: true,
  providerStatusDeltas: true,
  modelCapabilityProfiles: true,
  discoveryDeltas: true,
  checkStampDeltas: true,
};
const CONFIG = "subscribeServerConfig";
push(await stream("stream: config as the web client asks", CONFIG, WEB_CONFIG));
push(await stream("stream: config with no options", CONFIG, {}));
push(await stream("stream: config without keybindings", CONFIG, { omitKeybindings: true }));
push(
  await stream("stream: config with outdated digests", CONFIG, {
    ...WEB_CONFIG,
    keybindingsDefaultsDigest: "0",
    settingsDefaultsDigest: "0",
  }),
);

const SHELL = "orchestration.subscribeShell";
const WEB_SHELL = {
  compactShell: true,
  compactIds: true,
  acceptShellDeltas: true,
  requestCompletionMarker: true,
};
const TRIMS = { omitIdleSubagents: true, omitOlderSettled: true };
const fullShell = await stream("stream: shell with no options", SHELL, {
  requestCompletionMarker: true,
});
push(fullShell);
push(await stream("stream: shell as the web client asks", SHELL, WEB_SHELL));
push(
  await stream("stream: shell as the web client asks, trimmed", SHELL, { ...TRIMS, ...WEB_SHELL }),
);
push(await stream("stream: shell with ids only", SHELL, { compactIds: true }));
const held = fullShell.items.find((item) => item.kind === "snapshot")?.snapshot;
if (held) {
  const cursor = {
    ...WEB_SHELL,
    afterSequence: held.snapshotSequence,
    ...(held.eventLogId === undefined ? {} : { eventLogId: held.eventLogId }),
  };
  push(await stream("stream: shell resumed at the head", SHELL, cursor));
  push(
    await stream("stream: shell resumed past the head", SHELL, {
      ...cursor,
      afterSequence: held.snapshotSequence + 5,
    }),
  );
  push(
    await stream("stream: shell resumed from an unknown log", SHELL, {
      ...cursor,
      eventLogId: "0000000000000000",
      httpSnapshotFallback: true,
    }),
  );
}
const shellHttp = async (name, query, options = {}) =>
  push(
    await http(`shell over http${name}`, "GET", `/api/orchestration/shell${query}`, {
      auth: true,
      headers: PROTOCOL_HEADER,
      ...options,
    }),
  );
await shellHttp("", "");
await shellHttp(" as the web client asks", "?compactShell=1&compactIds=1");
await shellHttp(
  " as the web client asks, trimmed",
  "?omitIdleSubagents=1&omitOlderSettled=1&compactShell=1&compactIds=1",
);
await shellHttp(" without credentials", "", { auth: false });
await shellHttp(" without the protocol header", "", { headers: {} });
await shellHttp(" without credentials or the protocol header", "", { auth: false, headers: {} });
if (held) {
  const log = held.eventLogId === undefined ? "" : `&eventLogId=${held.eventLogId}`;
  await shellHttp(" resumed at the head", `?resumeFrom=${held.snapshotSequence}${log}`);
  await shellHttp(
    " resumed from an unknown log",
    `?resumeFrom=${held.snapshotSequence}&eventLogId=0000000000000000`,
  );
  await shellHttp(" resumed from a bad cursor", `?resumeFrom=-1${log}`);
}

// The other calls a client makes while it starts, against startup-fixtures.mjs's folders.
const fixtures = process.env.STARTUP_FIXTURES;
if (fixtures) {
  const at = (file) => `${fixtures}/${file}`;
  const activity = {
    environmentId: "env",
    clientId: "client",
    clientKind: "web",
    visible: true,
    focused: true,
    recentlyInteracted: true,
    appState: "active",
    lowPowerMode: "unknown",
    scopes: [{ type: "server-config" }],
    observedAt: "2026-01-01T00:00:00.000Z",
    ttlMs: 60_000,
  };
  const ACTIVITY = "server.reportClientActivity";
  push(await unary("activity: reported", ACTIVITY, activity));
  push(await unary("activity: bad payload", ACTIVITY, {}));
  const LIMITS = "server.getProviderRuntimeModeLimits";
  const cwd = at("files");
  push(await unary("limits: of a provider nobody has", LIMITS, { instanceId: "nope", cwd }));
  push(await stream("stream: lifecycle", "subscribeServerLifecycle", {}));
  push(await stream("stream: terminals", "subscribeTerminalMetadata", {}));
  push(await stream("stream: clones", "subscribeProjectClones", {}));
  push(await stream("stream: access", "subscribeAuthAccess", {}));

  const READ = "projects.readFile";
  const read = async (name, relativePath, more = {}) =>
    push(await unary(`read: ${name}`, READ, { cwd, relativePath, ...more }));
  await read("a file", "readme.md");
  await read("a nested file", "sub/deep/note.txt");
  await read("a path that walks back in", "sub/../sub/./deep//note.txt");
  await read("a file with a byte order mark", "bom.txt");
  await read("an empty file", "empty.txt");
  await read("a file past the limit", "large.txt");
  await read("a file past the limit as base64", "large.txt", { encoding: "base64" });
  await read("a binary file", "binary.bin");
  await read("a binary file as base64", "binary.bin", { encoding: "base64" });
  await read("a file that is not UTF-8", "latin1.txt");
  await read("a folder", "sub");
  await read("a missing file", "missing.txt");
  await read("a missing file, allowed", "missing.txt", { allowMissing: true });
  await read("a missing folder, allowed", "no/such/file.txt", { allowMissing: true });
  await read("a path through a file, allowed", "readme.md/x", { allowMissing: true });
  await read("above the root", "../outside/secret.txt");
  await read("above the root, allowed missing", "../missing.txt", { allowMissing: true });
  await read("far above the root", "../../../../../../../../etc/hosts");
  await read("walking out and back", "../files/readme.md");
  await read("the root itself", ".");
  await read("the root by another name", "sub/..");
  await read("an absolute path", at("outside/secret.txt"));
  await read("an absolute missing path", at("outside/none.txt"));
  await read("an absolute missing path, allowed", at("outside/none.txt"), { allowMissing: true });
  await read("a network path", "//host/share/file");
  await read("a network path with backslashes", "\\\\host\\share");
  await read("a backslash path", "sub\\deep\\note.txt");
  await read("a home path that is missing", "~/no-such-file-for-the-startup-probe");
  await read("a link inside the project", "inside-link.txt");
  await read("a link out of the project", "outside-link.txt");
  await read("a file below a link out of the project", "outside-folder/secret.txt");
  await read("a missing file below a link out", "outside-folder/none.txt", { allowMissing: true });
  await read("a dangling link", "dangling-link");
  await read("a dangling link, allowed missing", "dangling-link", { allowMissing: true });
  await read("a null option", "readme.md", { allowMissing: null, encoding: null });
  await read("an empty path", "");
  const state = process.env.STARTUP_STATE_DIR;
  await read("the server's signing key", `${state}/secrets/server-signing-key.bin`);
  await read("the server's database", `${state}/statev2.sqlite`);
  await read("the server's settings", `${state}/environment-id`);
  push(
    await unary("read: a file in a missing project", READ, { cwd: at("no"), relativePath: "x" }),
  );
  push(
    await unary("read: a file in a missing project, allowed", READ, {
      cwd: at("no"),
      relativePath: "x",
      allowMissing: true,
    }),
  );
  push(await unary("read: no path", READ, { cwd }));
  push(await unary("read: a blank project", READ, { cwd: "  ", relativePath: "x" }));

  const VCS = "subscribeVcsStatus";
  const status = async (name, folder, more = {}) =>
    push(await stream(`stream: status of ${name}`, VCS, { cwd: folder, ...more }));
  for (const name of [
    "clean",
    "dirty",
    "feature",
    "feature-untracked",
    "tracking-main",
    "other-remote",
    "based",
    "detached",
    "conflict",
    "unborn",
    "locked",
    "hidden-untracked",
    "broken",
  ])
    await status(name, at(`git/${name}`));
  await status("a folder in a repository", at("git/dirty/sub"));
  await status("dirty without the remote", at("git/dirty"), { includeRemote: false });
  await status("dirty without its files", at("git/dirty"), { omitWorkingTreeFiles: true });
  await status("clean without its files", at("git/clean"), { omitWorkingTreeFiles: true });
  await status("no repository", cwd);
  await status("a missing folder", at("no"));
  await status("a blank folder", " ");

  const ASSET = "assets.createUrl";
  const icon = async (name, folder = at(`icons/${name}`)) => {
    const minted = await unary(`icon: ${name}`, ASSET, {
      resource: { _tag: "project-favicon", cwd: folder },
    });
    push(minted);
    const url = minted.transcript.at(-1)?.frame?.exit?.value?.relativeUrl;
    if (!url || url.endsWith("/project-favicon-missing")) return url;
    push(await http(`icon served: ${name}`, "GET", url));
    return url;
  };
  const url = await icon("candidate");
  for (const name of [
    "html-link",
    "tsx-link",
    "project-file",
    "project-file-invalid",
    "project-file-text",
    "icns",
    "override",
    "override-outside",
    "override-missing",
    "link-inside",
    "link-outside",
    "fallback",
  ])
    await icon(name);
  const none = await icon("none");
  push(await http("icon served: none", "GET", none));
  await icon("no project", at("files"));
  push(await unary("icon: a missing cwd", ASSET, { resource: { _tag: "project-favicon" } }));
  const [, , , signed, file] = url.split("/");
  const served = await http("icon served: again", "GET", url);
  const conditional = { headers: { "if-none-match": served.headers.etag } };
  push(await http("icon served: unchanged", "GET", url, conditional));
  push(await http("icon served: changed", "GET", url, { headers: { "if-none-match": 'W/"0-0"' } }));
  push(await http("icon served: a range", "GET", url, { headers: { range: "bytes=1-4" } }));
  push(await http("icon served: the end", "GET", url, { headers: { range: "bytes=-3" } }));
  push(await http("icon served: past the end", "GET", url, { headers: { range: "bytes=9999-" } }));
  push(await http("icon served: a bad range", "GET", url, { headers: { range: "bytes=4-1" } }));
  push(await http("icon served: head", "HEAD", url));
  push(await http("icon served: another name", "GET", `/api/assets/${signed}/other`));
  push(
    await http("icon served: a name that walks", "GET", `/api/assets/${signed}/%2e%2e%2f${file}`),
  );
  push(await http("icon served: no name", "GET", `/api/assets/${signed}`));
  push(await http("icon served: forged", "GET", `/api/assets/${forged(signed)}/${file}`));
  push(await http("icon served: unsigned", "GET", `/api/assets/${signed.split(".")[0]}/${file}`));
  push(await http("icon served: nonsense", "GET", "/api/assets/a.b/c"));

  if (narrow) {
    for (const [tag, payload] of [
      [ACTIVITY, activity],
      [LIMITS, { instanceId: "nope", cwd }],
      [READ, { cwd, relativePath: "readme.md" }],
      [ASSET, { resource: { _tag: "project-favicon", cwd: at("icons/candidate") } }],
    ])
      push(await unary(`denied: ${tag}`, tag, payload, narrow));
    for (const [tag, payload] of [
      ["subscribeServerLifecycle", {}],
      ["subscribeProjectClones", {}],
      ["subscribeAuthAccess", {}],
      [VCS, { cwd: at("git/clean") }],
      ["subscribeTerminalMetadata", {}],
    ])
      push(await stream(`narrow stream: ${tag}`, tag, payload, narrow));
  }
}
push(await unary("trace diagnostics", "server.getTraceDiagnostics", {}));

NodeFS.writeFileSync(outFile, `${JSON.stringify({ recordedFrom: baseUrl, probes }, null, 2)}\n`);
for (const probe of probes) {
  const summary =
    probe.status ??
    (probe.items && `${probe.outcome}, ${probe.items.length} items`) ??
    `${probe.outcome}, ${probe.transcript.filter((t) => t.from === "server").length} server frames`;
  console.log(`${String(summary).padEnd(28)} ${probe.name}`);
}
