// How the recorders beside this file ask a running server, over HTTP and over its
// WebSocket, and what they keep of its answers.
//   REFERENCE_TOKEN=<bearer token> [NARROW_TOKEN=<token>] node <recorder> <base-url> <out.json>

import * as NodeFS from "node:fs";

const [baseUrl, outFile] = process.argv.slice(2);
export const token = process.env.REFERENCE_TOKEN?.trim();
/** A session that may read terminals and nothing else, when one is supplied. */
export const narrow = process.env.NARROW_TOKEN?.trim();
if (!baseUrl || !outFile || !token) {
  console.error("usage: REFERENCE_TOKEN=... node <recorder> <base-url> <out.json>");
  process.exit(2);
}

// How long a stream sends nothing before its first items count as complete.
const QUIET_MS = 2500;
export const PROTOCOL = "orchestrationProtocol=2";
export const PROTOCOL_HEADER = { "x-t3-orchestration-protocol": "2" };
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
export const forged = (value) => `${value.slice(0, -1)}${value.endsWith("A") ? "B" : "A"}`;

export async function http(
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
export function socket(name, query, steps, { timeoutMs = 8000 } = {}) {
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

export const flat = (frames) => frames.flatMap((frame) => (Array.isArray(frame) ? frame : [frame]));
export const sawExit = (id) => (frames) =>
  flat(frames).some((m) => m._tag === "Exit" && m.requestId === id);
export const sawPong = (frames) => flat(frames).some((m) => m._tag === "Pong");
export const request = (id, tag, payload = {}) => ({
  _tag: "Request",
  id,
  tag,
  payload,
  headers: [],
});

export async function ticket(route = "", bearer = token) {
  const result = await http("ticket", "POST", `/api/auth/websocket-ticket${route}`, { bearer });
  const value = Object.values(result.raw ?? {}).find(
    (v) => typeof v === "string" && v.length >= 16,
  );
  if (!value) throw new Error(`no ticket in response: ${JSON.stringify(result.body)}`);
  return value;
}

// Subscribes, keeps the items sent until the stream goes quiet, then hangs up.
// `last` can say sooner that the items are complete.
export async function stream(name, tag, payload, bearer = token, last = () => false) {
  const result = await socket(
    name,
    `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket("", bearer))}`,
    [
      {
        send: request("1", tag, payload),
        until: (frames, quiet) => quiet || sawExit("1")(frames) || last(frames),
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
export const unary = async (name, tag, payload, bearer = token) =>
  socket(name, `${PROTOCOL}&wsTicket=${encodeURIComponent(await ticket("", bearer))}`, [
    { send: request("1", tag, payload), until: sawExit("1") },
  ]);

export const probes = [];
export const push = (entry) => {
  const { raw: _raw, ...kept } = entry;
  probes.push(kept);
};

export function save(indent = 2) {
  NodeFS.writeFileSync(
    outFile,
    `${JSON.stringify({ recordedFrom: baseUrl, probes }, null, indent)}\n`,
  );
  for (const probe of probes) {
    const summary =
      probe.status ??
      (probe.items && `${probe.outcome}, ${probe.items.length} items`) ??
      `${probe.outcome}, ${[probe.transcript].flat().filter((t) => t?.from === "server").length} server frames`;
    console.log(`${String(summary).padEnd(28)} ${probe.name}`);
  }
}

/** A connection that stays open: calls and streams share it, as in a client. */
export async function connect(bearer = token, capabilities = "") {
  const url = `${baseUrl.replace(/^http/, "ws")}/ws?${PROTOCOL}&clientCapabilities=${capabilities}&wsTicket=${encodeURIComponent(await ticket("", bearer))}`;
  const ws = new WebSocket(url);
  const waiting = new Map();
  const streams = new Map();
  let last = 0;
  ws.addEventListener("message", (event) => {
    for (const frame of flat([JSON.parse(event.data)])) {
      const probe = streams.get(frame.requestId);
      if (frame._tag === "Chunk") {
        probe.items.push(...frame.values);
        probe.heardAt = Date.now();
        ws.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      } else if (frame._tag === "Exit") {
        if (probe) probe.exit = frame.exit;
        waiting.get(frame.requestId)?.(frame);
      }
    }
  });
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve);
    ws.addEventListener("error", reject);
  });
  const send = (tag, payload) => {
    const frame = request(String(++last), tag, payload);
    ws.send(JSON.stringify(frame));
    return frame;
  };
  return {
    call: (name, tag, payload) =>
      new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`no answer: ${name}`)), 20_000);
        const frame = send(tag, payload);
        waiting.set(frame.id, (answer) => {
          clearTimeout(timer);
          const transcript = [
            { from: "client", frame },
            { from: "server", frame: answer },
          ];
          resolve({ name, outcome: "completed", transcript });
        });
      }),
    subscribe: (name, tag, payload) => {
      const probe = { name, tag, payload, items: [], exit: null, heardAt: Date.now() };
      streams.set(send(tag, payload).id, probe);
      return probe;
    },
    close: () => ws.close(),
  };
}
