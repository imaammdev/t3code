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

const PROTOCOL = "orchestrationProtocol=2";
const SECRET_KEYS = /token|ticket|secret|proof|credential/i;
const KEPT_HEADERS = [
  "content-type",
  "cache-control",
  "www-authenticate",
  "upgrade",
  "connection",
  "vary",
  "access-control-allow-origin",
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

async function http(name, method, path, { auth = false, bearer, scheme = "Bearer", body } = {}) {
  const headers = {};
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
    const ws = new WebSocket(url);

    const finish = (outcome) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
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
        if (step > 0 && !steps[step - 1].until(received)) return;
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

NodeFS.writeFileSync(outFile, `${JSON.stringify({ recordedFrom: baseUrl, probes }, null, 2)}\n`);
for (const probe of probes) {
  const summary =
    probe.status ??
    `${probe.outcome}, ${probe.transcript.filter((t) => t.from === "server").length} server frames`;
  console.log(`${String(summary).padEnd(28)} ${probe.name}`);
}
