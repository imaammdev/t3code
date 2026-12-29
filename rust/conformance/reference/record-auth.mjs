// Signs in every way a client can, and is refused in every way it can be, keeping the answers, the
// live updates and the rows. It writes: use a copy. DEV_TOKEN=<token> records dev sign-in instead.
//   REFERENCE_TOKEN=<token> STARTUP_STATE_DIR=<userdata> node record-auth.mjs <base-url> <out.json>

import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

import { flat, PROTOCOL, push, request, save } from "./probe.mjs";

const baseUrl = process.argv[2];
const host = new URL(baseUrl).host;
const stateDir = process.env.STARTUP_STATE_DIR;
const devToken = process.env.DEV_TOKEN;
const wait = (ms) => NodeTimersPromises.setTimeout(ms);
const db = new NodeSqlite.DatabaseSync(NodePath.join(stateDir, "statev2.sqlite"));
db.exec("PRAGMA busy_timeout = 5000");
const all = (sql, ...params) => db.prepare(sql).all(...params);
const run = (sql, ...params) => db.prepare(sql).run(...params);

const digest = (text) => NodeCrypto.createHash("sha256").update(text).digest("base64url");
const encoded = (value) => Buffer.from(JSON.stringify(value)).toString("base64url");
const signingKey = NodeFS.readFileSync(NodePath.join(stateDir, "secrets/server-signing-key.bin"));
/** A token as this server signs them, for claims no route would issue. */
const signed = (claims) => {
  const payload = encoded(claims);
  const signature = NodeCrypto.createHmac("sha256", signingKey).update(payload);
  return `${payload}.${signature.digest("base64url")}`;
};

const known = new Map();
const newKey = (name) => {
  const pair = NodeCrypto.generateKeyPairSync("ec", { namedCurve: "P-256" });
  const { kty, crv, x, y } = pair.publicKey.export({ format: "jwk" });
  const thumbprint = digest(JSON.stringify({ crv, kty, x, y }));
  known.set(thumbprint, `<key ${name}>`);
  return { jwk: { kty, crv, x, y }, privateKey: pair.privateKey, thumbprint };
};
const seconds = () => Math.floor(Date.now() / 1000);
/** A proof of the key, with any part of it replaced. */
const proof = (key, method, path, { token, header, payload, signature } = {}) => {
  const input = `${encoded({ typ: "dpop+jwt", alg: "ES256", jwk: key.jwk, ...header })}.${encoded({
    htm: method,
    htu: `${baseUrl}${path}`,
    jti: NodeCrypto.randomUUID(),
    iat: seconds(),
    ...(token === undefined ? {} : { ath: digest(token) }),
    ...payload,
  })}`;
  const bytes = NodeCrypto.sign("sha256", Buffer.from(input), {
    key: key.privateKey,
    dsaEncoding: "ieee-p1363",
  });
  return `${input}.${signature ? signature(bytes) : bytes.toString("base64url")}`;
};

// What differs between two runs, named by the order it is met in.
const ids = new Map();
const idOf = (id) => {
  if (!ids.has(id)) ids.set(id, `<id ${ids.size + 1}>`);
  return ids.get(id);
};
const round = (ms) => {
  const minutes = Math.round(ms / 60_000);
  if (minutes > 600_000) return "<far ahead>";
  const sign = minutes < 0 ? "-" : "+";
  if (Math.abs(minutes) > 600) return `<now ${sign} ${Math.round(Math.abs(minutes) / 1440)} days>`;
  return `<now ${sign} ${Math.abs(minutes)} min>`;
};
const claimsOf = (token) => {
  const { iat, exp, ...claims } = JSON.parse(Buffer.from(token.split(".")[0], "base64url"));
  return { ...claims, iat: round(iat - Date.now()), life: exp - iat };
};
const steadyText = (text) => {
  for (const [value, name] of known) text = text.replaceAll(value, name);
  if (/^[\w-]{40,}\.[\w-]{43}$/.test(text)) return steady({ signed: claimsOf(text) });
  return text
    .replaceAll(/\bt3_session_\w+/g, "<cookie>")
    .replaceAll(/[\w-]{60,}\.[\w-]{43}(?![\w-])/g, (token) =>
      JSON.stringify(steady({ signed: claimsOf(token) })),
    )
    .replaceAll(/\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b/g, idOf)
    .replaceAll(/\b[0-9a-f]{32}\b/g, "<trace>")
    .replaceAll(/\b[2-9A-HJ-NP-Z]{12}\b/g, "<code>")
    .replaceAll(/\d{4}-\d\d-\d\dT[\d:]+\.\d{3}Z/g, (time) =>
      Date.parse(time) > Date.now() - 3_600_000 && !time.startsWith("9999")
        ? round(Date.parse(time) - Date.now())
        : time,
    )
    .replaceAll(/\w{3}, \d\d \w{3} \d{4} [\d:]+ GMT/g, (time) =>
      Date.parse(time) > Date.now() - 3_600_000 ? round(Date.parse(time) - Date.now()) : time,
    );
};
const steady = (value, key = "") => {
  if (typeof value === "string") return key === "traceId" ? "<trace>" : steadyText(value);
  if (Array.isArray(value)) return value.map((item) => steady(item, key));
  if (value && typeof value === "object")
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, steady(v, k)]));
  return key === "expires_in" ? Math.round(value / 60) : value;
};

const HEADERS =
  /^(content-type|cache-control|pragma|www-authenticate|set-cookie|vary|allow|access-control-.*)$/;
const send = (method, path, { headers = {}, body } = {}) =>
  new Promise((resolve, reject) => {
    const [hostname, port] = host.split(":");
    const message = NodeHttp.request({ hostname, port, method, path, agent: false }, (answer) => {
      const chunks = [];
      answer.on("data", (chunk) => chunks.push(chunk));
      answer.on("end", () => {
        const text = Buffer.concat(chunks).toString();
        let parsed = text;
        try {
          parsed = JSON.parse(text);
        } catch {}
        resolve({ status: answer.statusCode, headers: answer.headers, body: parsed });
      });
    });
    message.on("error", reject);
    message.setHeader("user-agent", "recorder/1");
    for (const [name, value] of Object.entries(headers)) message.setHeader(name, value);
    message.end(body);
  });
const keep = (name, value) => push({ name, outcome: "kept", items: [value], exit: null });
const ask = async (name, method, path, { json, form, headers = {}, ...rest } = {}) => {
  if (json !== undefined) {
    rest.body = JSON.stringify(json);
    headers = { "content-type": "application/json", ...headers };
  }
  if (form !== undefined) {
    rest.body = new URLSearchParams(form).toString();
    headers = { "content-type": "application/x-www-form-urlencoded", ...headers };
  }
  const answer = await send(method, path, { ...rest, headers });
  const kept = Object.entries(answer.headers).filter(([header]) => HEADERS.test(header));
  keep(
    name,
    steady({
      status: answer.status,
      headers: Object.fromEntries(kept.toSorted(([a], [b]) => (a < b ? -1 : 1))),
      body: answer.body,
    }),
  );
  return answer;
};

const bearer = (token) => ({ authorization: `Bearer ${token}` });
const dpop = (key, method, path, token, options = {}) => ({
  authorization: `DPoP ${token}`,
  dpop: proof(key, method, path, { token, ...options }),
});
const EXCHANGE = {
  grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
  subject_token_type: "urn:t3:params:oauth:token-type:environment-bootstrap",
  requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
};
const ACCESS_TOKEN = "urn:ietf:params:oauth:token-type:access_token";
const exchange = (name, credential, { form = {}, headers, key, ...options } = {}) =>
  ask(name, "POST", "/oauth/token", {
    form: { ...EXCHANGE, subject_token: credential, ...form },
    headers: { ...(key ? { dpop: proof(key, "POST", "/oauth/token", options) } : {}), ...headers },
  });
const signIn = (name, credential, headers) =>
  ask(name, "POST", "/api/auth/browser-session", { json: { credential }, headers });
const cookieOf = (answer) => answer.headers["set-cookie"][0].split(";")[0];
const count = (answers) => {
  const counts = {};
  for (const { status } of answers) counts[status] = (counts[status] ?? 0) + 1;
  return counts;
};
const repeat = (times, work) => Promise.all(Array.from({ length: times }, work));

/** Opens a socket, and keeps what a stream on it says and how it ends. */
const follow = async (name, query, headers) => {
  const socket = new WebSocket(`${baseUrl.replace(/^http/, "ws")}/ws?${PROTOCOL}${query}`, {
    headers,
  });
  const seen = { name, items: [], exit: null };
  socket.addEventListener("message", (event) => {
    for (const frame of flat([JSON.parse(event.data)])) {
      if (frame._tag === "Exit") seen.exit = frame.exit;
      if (frame._tag !== "Chunk") continue;
      seen.items.push(...frame.values.map((value) => steady(value)));
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
    }
  });
  seen.closed = new Promise((resolve) => {
    socket.addEventListener("close", (event) => resolve({ closed: event.code }));
  });
  const opened = await Promise.race([
    new Promise((resolve) => {
      socket.addEventListener("open", () => resolve("open"));
    }),
    seen.closed,
    wait(5000).then(() => "no answer"),
  ]);
  return {
    seen,
    opened,
    close: () => socket.close(),
    subscribe: () => socket.send(JSON.stringify(request("1", "subscribeAuthAccess", {}))),
  };
};
const ticketOf = async (use, headers) =>
  (await send("POST", `/api/auth/websocket-ticket${use}`, { headers })).body.ticket;
const upgrade = (name, query, headers = {}) =>
  ask(name, "GET", `/ws?${PROTOCOL}${query}`, { headers });

const tables = () => {
  for (const [table, order] of [
    ["auth_pairing_links", "subject, created_at, label"],
    ["auth_sessions", "subject, issued_at, session_id"],
    ["auth_connect_devices", "approved_at"],
  ])
    push({
      name: `rows: ${table}`,
      items: steady(all(`SELECT * FROM ${table} ORDER BY ${order}`).map((row) => ({ ...row }))),
      exit: null,
    });
};

const PREFLIGHT = {
  origin: "https://app.example",
  "access-control-request-method": "POST",
  "access-control-request-headers": "authorization,dpop",
};

async function cors() {
  for (const path of ["/oauth/token", "/api/auth/pairing-token", "/ws", "/nowhere"]) {
    await ask(`preflight ${path}`, "OPTIONS", path, { headers: PREFLIGHT });
    await ask(`preflight ${path}, no origin`, "OPTIONS", path);
  }
  await ask("preflight, dev web origin", "OPTIONS", "/oauth/token", {
    headers: { ...PREFLIGHT, origin: "http://localhost:5733" },
  });
  for (const origin of ["https://app.example", "http://localhost:5733", "t3code://app"])
    await ask(`session from ${origin}`, "GET", "/api/auth/session", { headers: { origin } });
}

async function recordDev() {
  await cors();
  const signedIn = await signIn("dev token signs in", devToken);
  const cookie = cookieOf(signedIn);
  known.set(devToken, "<dev token>");
  await ask("dev cookie", "GET", "/api/auth/session", { headers: { cookie } });
  await ask("dev cookie, other origin", "GET", "/api/auth/session", {
    headers: { cookie, origin: "http://evil.example" },
  });
  await ask("dev cookie beside an authorization", "GET", "/api/auth/session", {
    headers: { cookie, authorization: "Basic x" },
  });
  await ask("dev token as bearer", "GET", "/api/auth/session", { headers: bearer(devToken) });
  const child = await exchange("dev token exchanged", devToken);
  await ask("child session", "GET", "/api/auth/session", {
    headers: bearer(child.body.access_token),
  });
  await exchange("dev token exchanged, bound", devToken, { key: newKey("dev") });
  await exchange("dev token, narrower", devToken, { form: { scope: "terminal:read" } });
  await signIn("another dev token", `${devToken}x`);
  const ticket = await ticketOf("/rpc", { cookie });
  await upgrade("ticket of the dev session", `&wsTicket=${ticket}`);
  const other = `dev-auth-${"0".repeat(64)}`;
  const now = Date.now();
  await upgrade(
    "ticket of another dev session",
    `&wsTicket=${signed({ v: 1, kind: "websocket", sid: other, iat: now, exp: now + 60_000 })}`,
  );
  const [{ session_id: id }] = all(
    "SELECT session_id FROM auth_sessions WHERE session_id LIKE 'dev-auth-%'",
  );
  run("UPDATE auth_sessions SET revoked_at = ? WHERE session_id = ?", new Date().toISOString(), id);
  await signIn("revoked dev token", devToken);
  tables();
}

async function record() {
  await cors();
  await ask("signed out", "GET", "/api/auth/session");
  await ask("oauth metadata", "GET", "/.well-known/oauth-authorization-server");

  const [startup] = all(
    `SELECT credential FROM auth_pairing_links WHERE subject = 'administrative-bootstrap'
     ORDER BY created_at DESC`,
  );
  const adminAnswer = await signIn("startup link", startup.credential);
  const admin = cookieOf(adminAnswer);
  const me = { cookie: admin };
  await ask("signed in by cookie", "GET", "/api/auth/session", { headers: me });
  const live = await follow("live: everything", `&wsTicket=${await ticketOf("/rpc", me)}`);
  live.subscribe();
  await wait(500);

  const PAIR = "/api/auth/pairing-token";
  const pair = async (name, json, headers = me) =>
    (await ask(name, "POST", PAIR, { json, headers })).body;
  const link = async (json = {}) =>
    (
      await send("POST", PAIR, {
        body: JSON.stringify(json),
        headers: { ...me, "content-type": "application/json" },
      })
    ).body;

  // Creating links.
  const plain = await pair("link", {});
  const labelled = await pair("link with a label", { label: "  Phone  " });
  await pair("link with scopes", { scopes: ["orchestration:read", "terminal:read"] });
  for (const access of [
    "read-only",
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
  ])
    await pair(`approval code: ${access}`, { access });
  const peer = await pair("peer link code", {
    access: "auto",
    purpose: "peer-link",
    label: "Peer",
  });
  await pair("peer link code without access", { purpose: "peer-link" });
  await pair("link for another purpose", { purpose: "x" });
  await pair("link bound to no key", { bindToSessionKey: true });
  await pair("link, bind is false", { bindToSessionKey: false });
  await pair("link without scopes", { scopes: [] });
  await pair("link with a scope twice", { scopes: ["access:read", "access:read"] });
  await pair("link with an old scope", { scopes: ["review:write"] });
  await pair("link with an unknown scope", { scopes: ["everything"] });
  await pair("link with an unknown access", { access: "root" });
  await pair("link with a blank label", { label: " " });
  await pair("link with a numeric label", { label: 1 });
  await pair("link with an extra field", { extra: 1 });
  await pair("link from a list", []);
  await ask("link without a body", "POST", PAIR, { headers: me });
  await ask("link from broken JSON", "POST", PAIR, {
    body: "{",
    headers: { ...me, "content-type": "application/json" },
  });
  await ask("link of no content type", "POST", PAIR, { body: "{}", headers: me });
  await ask("link from a form", "POST", PAIR, { form: { label: "x" }, headers: me });
  await ask("link from text", "POST", PAIR, {
    body: "{}",
    headers: { ...me, "content-type": "text/plain" },
  });
  await ask("link by GET", "GET", PAIR, { headers: me });
  await pair("link, signed out", {}, {});
  await pair("link, signed out, broken", { label: 1 }, {});
  await pair("link from another origin", {}, { ...me, origin: "http://evil.example" });
  await pair("link from this origin", {}, { ...me, origin: baseUrl });
  await pair("link from another port", {}, { ...me, origin: "http://127.0.0.1:1" });
  await pair(
    "link, browser says same origin",
    {},
    {
      ...me,
      origin: "http://evil.example",
      "sec-fetch-site": "same-origin",
    },
  );
  await pair(
    "link through a proxy",
    {},
    {
      ...me,
      origin: "https://box.example",
      "x-forwarded-host": "box.example",
    },
  );

  // Signing in with one.
  const typed = plain.credential.toLowerCase().replaceAll(/(.{4})(?=.)/g, "$1-");
  const browser = cookieOf(await signIn("code as typed", ` ${typed} `));
  await signIn("code again", plain.credential);
  await signIn("unknown code", "ABCDEFGHJKLM");
  await signIn("approval code to a browser", (await link({ access: "auto" })).credential);
  await signIn("peer code to a browser", peer.credential);
  await signIn("blank code", "  ");
  await ask("no code", "POST", "/api/auth/browser-session", { json: {} });
  await ask("code from a form", "POST", "/api/auth/browser-session", { form: { credential: "x" } });
  const again = await signIn("signed in again in one browser", labelled.credential, {
    cookie: browser,
  });
  await ask("the replaced cookie", "GET", "/api/auth/session", { headers: { cookie: browser } });
  await signIn("over https", (await link()).credential, {
    "x-forwarded-proto": "https",
    "x-forwarded-for": "10.0.0.1, 10.0.0.2",
    "user-agent":
      "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1",
  });
  await signIn("behind an unreadable proxy", (await link()).credential, {
    "x-forwarded-for": "unknown",
    "user-agent": "Mozilla/5.0 (Windows NT 10.0) Chrome/130.0 Safari/537.36 Edg/130.0",
  });
  const late = await link();
  run(
    "UPDATE auth_pairing_links SET expires_at = ? WHERE id = ?",
    new Date(Date.now() - 1000).toISOString(),
    late.id,
  );
  await signIn("expired code", late.credential);
  await exchange("expired code for a token", late.credential);

  // Exchanging one for a token.
  const token = (await exchange("token", (await link()).credential)).body.access_token;
  await ask("token used", "GET", "/api/auth/session", { headers: bearer(token) });
  await ask("token in lower case", "GET", "/api/auth/session", {
    headers: { authorization: `bearer ${token}` },
  });
  await exchange("token as described by the client", (await link({ label: "Named" })).credential, {
    form: { client_label: "Mine", client_device_type: "mobile", client_os: "iOS 18" },
  });
  await exchange("token, unnamed link", (await link()).credential, {
    form: { client_label: "Mine", client_device_type: "tablet" },
  });
  const some = await link({ scopes: ["orchestration:read", "terminal:read"] });
  await exchange("scope the link lacks", some.credential, { form: { scope: "access:write" } });
  await exchange("scope with a bad letter", some.credential, { form: { scope: 'a"b' } });
  await exchange("scope with two spaces", some.credential, { form: { scope: "a  b" } });
  await exchange("scope nobody knows", some.credential, { form: { scope: "everything" } });
  await exchange("scope of old", some.credential, { form: { scope: "review:write" } });
  await exchange("blank scope", some.credential, { form: { scope: " " } });
  const narrow = await exchange("part of the scopes", some.credential, {
    form: { scope: "terminal:read access:write terminal:read x" },
  });
  await pair("link by a narrow token", {}, bearer(narrow.body.access_token));
  await exchange("spent code for a token", some.credential);
  await exchange("no token named", "", {});
  await exchange("another grant type", "x", { form: { grant_type: "authorization_code" } });
  await exchange("another subject type", "x", { form: { subject_token_type: "x" } });
  await exchange("an unknown device type", "x", { form: { client_device_type: "watch" } });
  await ask("token from JSON", "POST", "/oauth/token", {
    json: { ...EXCHANGE, subject_token: "x" },
  });
  await ask("token by GET", "GET", "/oauth/token");
  await ask("token asked for twice", "POST", "/oauth/token", {
    body: `${new URLSearchParams({ ...EXCHANGE, subject_token: "x" })}&subject_token=y`,
    headers: { "content-type": "application/x-www-form-urlencoded; charset=utf-8" },
  });
  for (const [name, code] of [
    ["approval code", (await link({ access: "read-only" })).credential],
    ["an access token", token],
  ])
    await exchange(`${name} for a token`, code);

  // Links and sign-ins that more than one asks for at once.
  const raced = await link();
  const race = (body, path, type) =>
    repeat(20, () => send("POST", path, { body, headers: { "content-type": type } }));
  const FORM = "application/x-www-form-urlencoded";
  keep(
    "one code, twenty browsers",
    count(
      await race(
        JSON.stringify({ credential: raced.credential }),
        "/api/auth/browser-session",
        "application/json",
      ),
    ),
  );
  const racedToken = await link();
  keep(
    "one code, twenty tokens",
    count(
      await race(
        new URLSearchParams({ ...EXCHANGE, subject_token: racedToken.credential }).toString(),
        "/oauth/token",
        FORM,
      ),
    ),
  );

  // Tokens bound to a key.
  const [a, b] = [newKey("a"), newKey("b")];
  const boundAnswer = await exchange("bound token", (await link()).credential, { key: a });
  const bound = boundAnswer.body.access_token;
  const TICKET = "/api/auth/websocket-ticket/rpc";
  const bad = (name, options) =>
    ask(name, "POST", TICKET, { headers: dpop(a, "POST", TICKET, bound, options) });
  await bad("bound token used");
  await ask("bound token over GET", "GET", "/api/auth/session", {
    headers: dpop(a, "GET", "/api/auth/session", bound),
  });
  const once = { headers: dpop(a, "POST", TICKET, bound) };
  await ask("proof once", "POST", TICKET, once);
  await ask("proof twice", "POST", TICKET, once);
  const many = dpop(a, "POST", TICKET, bound);
  keep(
    "one proof, twenty requests",
    count(await repeat(20, () => send("POST", TICKET, { headers: many }))),
  );
  await ask("proof of another key", "POST", TICKET, { headers: dpop(b, "POST", TICKET, bound) });
  await bad("proof of another method", { payload: { htm: "GET" } });
  await bad("proof of a method in lower case", { payload: { htm: "post" } });
  await bad("proof of another address", { payload: { htu: `${baseUrl}/api/auth/session` } });
  await bad("proof of an address with a query", { payload: { htu: `${baseUrl}${TICKET}?a=1` } });
  await bad("proof of the address over https", {
    payload: { htu: `https://${host}${TICKET}` },
  });
  await ask("address with a query", "POST", `${TICKET}?a=1`, {
    headers: dpop(a, "POST", TICKET, bound),
  });
  await ask("behind an https proxy", "POST", TICKET, {
    headers: {
      ...dpop(a, "POST", TICKET, bound, { payload: { htu: `https://${host}${TICKET}` } }),
      "x-forwarded-proto": "https",
    },
  });
  await ask("proof for another host", "POST", TICKET, {
    headers: { ...dpop(a, "POST", TICKET, bound), host: "other.example:1" },
  });
  await ask("asked as another host", "POST", TICKET, {
    headers: {
      ...dpop(a, "POST", TICKET, bound, { payload: { htu: `http://Other.Example${TICKET}` } }),
      host: "Other.Example:80",
    },
  });
  await ask("asked as another host, as normalized", "POST", TICKET, {
    headers: {
      ...dpop(a, "POST", TICKET, bound, { payload: { htu: `http://other.example${TICKET}` } }),
      host: "Other.Example:80",
    },
  });
  await bad("proof of another token", { token: "x" });
  await bad("proof of no token", { token: undefined });
  await bad("proof 6 minutes old", { payload: { iat: seconds() - 360 } });
  await bad("proof 6 minutes ahead", { payload: { iat: seconds() + 360 } });
  await bad("proof 4 minutes old", { payload: { iat: seconds() - 240 } });
  await bad("proof with a time in parts", { payload: { iat: seconds() + 0.5 } });
  await bad("proof with a time as text", { payload: { iat: `${seconds()}` } });
  await bad("proof without an id", { payload: { jti: "" } });
  await bad("proof of another type", { header: { typ: "jwt" } });
  await bad("proof by no algorithm", { header: { alg: "none" } });
  await bad("proof of the wrong curve", { header: { jwk: { ...a.jwk, crv: "P-384" } } });
  await bad("proof with its private key", { header: { jwk: { ...a.jwk, d: "x" } } });
  await bad("proof of a key off the curve", { header: { jwk: { ...a.jwk, y: a.jwk.x } } });
  await bad("proof of a short key", { header: { jwk: { ...a.jwk, x: "AAAA" } } });
  await bad("proof with an extra field in its key", { header: { jwk: { ...a.jwk, kid: "1" } } });
  await bad("proof with a wrong signature", {
    signature: (bytes) => Buffer.from(bytes.toReversed()).toString("base64url"),
  });
  await bad("proof with a short signature", {
    signature: (bytes) => bytes.subarray(1).toString("base64url"),
  });
  await bad("proof with a padded signature", {
    signature: (bytes) => `${bytes.toString("base64url")}==`,
  });
  await bad("proof with a garbled signature", { signature: () => "!!!!" });
  const ORDER = 0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551n;
  await bad("proof with the other valid signature", {
    signature: (bytes) => {
      const s = ORDER - BigInt(`0x${bytes.subarray(32).toString("hex")}`);
      const flipped = Buffer.from(s.toString(16).padStart(64, "0"), "hex");
      return Buffer.concat([bytes.subarray(0, 32), flipped]).toString("base64url");
    },
  });
  for (const [name, value] of [
    ["blank", " "],
    ["two parts", "a.b"],
    ["empty parts", "a..b"],
    ["garbled", "!.!.!"],
    ["not JSON", "YQ.YQ.YQ"],
  ])
    await ask(`proof that is ${name}`, "POST", TICKET, {
      headers: { authorization: `DPoP ${bound}`, dpop: value },
    });
  await ask("bound token without a proof", "POST", TICKET, {
    headers: { authorization: `DPoP ${bound}` },
  });
  await ask("bound token as bearer", "POST", TICKET, { headers: bearer(bound) });
  await ask("bound token as bearer with its proof", "POST", TICKET, {
    headers: { ...dpop(a, "POST", TICKET, bound), ...bearer(bound) },
  });
  await ask("plain token with a proof", "POST", TICKET, {
    headers: dpop(a, "POST", TICKET, token),
  });
  await ask("bound token refused on the state route", "GET", "/api/auth/session", {
    headers: bearer(bound),
  });
  await ask("bound token reads threads", "GET", "/api/orchestration/shell", {
    headers: {
      ...dpop(b, "GET", "/api/orchestration/shell", bound),
      "x-t3-orchestration-protocol": "2",
    },
  });

  // Exchanging with a key.
  await exchange("exchange with a garbled proof", "x", { headers: { dpop: "x" } });
  await exchange("exchange with a proof of another address", "x", {
    key: a,
    payload: { htu: baseUrl },
  });
  const spare = await link();
  const exchangeProof = { dpop: proof(a, "POST", "/oauth/token") };
  await exchange("exchange once", spare.credential, { headers: exchangeProof });
  await exchange("exchange again with that proof", (await link()).credential, {
    headers: exchangeProof,
  });
  const keyed = {
    ...dpop(a, "POST", PAIR, bound),
  };
  const mine = await pair("link bound to the key", { bindToSessionKey: true }, keyed);
  await exchange("bound link without a key", mine.credential);
  await signIn("bound link in a browser", mine.credential);
  await exchange("bound link by another key", mine.credential, { key: b });
  await exchange("bound link by its key", mine.credential, { key: a });
  await exchange("bound link again", mine.credential, { key: a });

  // Renewing.
  const renew = (name, subject, options) =>
    exchange(name, subject, {
      ...options,
      form: { subject_token_type: ACCESS_TOKEN, ...options?.form },
    });
  const renewed = (await renew("renewed", bound, { key: a })).body.access_token;
  const renewal = { dpop: proof(a, "POST", "/oauth/token") };
  await renew("renewed once", bound, { headers: renewal });
  await renew("renewed again with that proof", bound, { headers: renewal });
  await renew("renewed by another key", bound, { key: b });
  await renew("renewed without a proof", bound);
  await renew("renewed with a scope", bound, { key: a, form: { scope: "terminal:read" } });
  await renew("a plain token renewed", token, { key: a });
  await renew("a garbled token renewed", "x", { key: a });
  await renew("a forged token renewed", `${bound.slice(0, -4)}AAAA`, { key: a });
  const claims = JSON.parse(Buffer.from(bound.split(".")[0], "base64url"));
  const old = signed({ ...claims, iat: claims.iat - 7_200_000, exp: claims.exp - 7_200_000 });
  await ask("expired bound token", "POST", TICKET, { headers: dpop(a, "POST", TICKET, old) });
  await renew("an expired token renewed", old, { key: a });
  await ask("renewed token used", "POST", TICKET, { headers: dpop(a, "POST", TICKET, renewed) });

  const ticketFor = (use, key, held) =>
    ticketOf(use, dpop(key, "POST", `/api/auth/websocket-ticket${use}`, held));
  const socketProof = (key, ticket, options) =>
    `&wsTicket=${ticket}&dpop=${encodeURIComponent(proof(key, "GET", "/ws", { token: ticket, ...options }))}`;
  const rpc = await ticketFor("/rpc", a, bound);
  await upgrade("bound ticket without a proof", `&wsTicket=${rpc}`);
  await upgrade("bound ticket, another key", socketProof(b, rpc));
  await upgrade("bound ticket, proof of the token", socketProof(a, rpc, { token: bound }));
  await upgrade("bound ticket, another method", socketProof(a, rpc, { payload: { htm: "POST" } }));
  await upgrade("bound ticket, proof in a header", `&wsTicket=${rpc}`, {
    dpop: proof(a, "GET", "/ws", { token: rpc }),
  });
  const socketQuery = socketProof(a, rpc);
  await upgrade("bound ticket", socketQuery);
  await upgrade("bound ticket, proof again", socketQuery);
  await upgrade("media ticket on the socket", `&wsTicket=${await ticketFor("/media", a, bound)}`);
  await upgrade("ticket for either use", `&wsTicket=${await ticketFor("", a, bound)}`);
  await upgrade("no ticket", "");
  await upgrade("blank ticket", "&wsTicket=%20");
  await upgrade("a token as ticket", `&wsTicket=${token}`);
  await upgrade("cookie", "", me);
  await upgrade("cookie from another origin", "", { ...me, origin: "http://evil.example" });
  const now = Date.now();
  const own = JSON.parse(Buffer.from(token.split(".")[0], "base64url")).sid;
  const ticket = (claims) =>
    `&wsTicket=${signed({ v: 1, kind: "websocket", sid: own, iat: now, exp: now + 60_000, ...claims })}`;
  await upgrade("expired ticket", ticket({ iat: now - 2, exp: now - 1 }));
  await upgrade("ticket of no session", ticket({ sid: NodeCrypto.randomUUID() }));
  await upgrade("ticket for another use", ticket({ aud: "x" }));
  await upgrade("ticket of a dev session", ticket({ sid: "dev-auth-1" }));
  await ask("ticket for an unknown use", "POST", "/api/auth/websocket-ticket/x", { headers: me });

  // Sockets of a bound session, and what ends them.
  const socketed = await follow("socket: bound", socketProof(a, await ticketFor("/rpc", a, bound)));
  keep("bound socket opens", { opened: socketed.opened });
  const shortLived = await link();
  const short = (await exchange("a session about to end", shortLived.credential)).body.access_token;
  const shortId = JSON.parse(Buffer.from(short.split(".")[0], "base64url")).sid;
  run(
    "UPDATE auth_sessions SET expires_at = ? WHERE session_id = ?",
    new Date(Date.now() + 3000).toISOString(),
    shortId,
  );
  const ending = await follow("socket: ending", `&wsTicket=${await ticketOf("", bearer(short))}`);
  keep("socket of an ending session", {
    opened: ending.opened,
    ...(await Promise.race([ending.seen.closed, wait(8000).then(() => ({ closed: false }))])),
  });
  await ask("ended session", "POST", TICKET, { headers: bearer(short) });
  await wait(300);

  // Revoking.
  const REVOKE_LINK = "/api/auth/pairing-links/revoke";
  const REVOKE = "/api/auth/clients/revoke";
  const doomed = await link();
  const post = (name, path, json, headers = me) => ask(name, "POST", path, { json, headers });
  await post("link revoked", REVOKE_LINK, { id: doomed.id });
  await post("link revoked again", REVOKE_LINK, { id: doomed.id });
  await post("unknown link revoked", REVOKE_LINK, { id: "x" });
  await post("blank link revoked", REVOKE_LINK, { id: " " });
  await post("link revoked, signed out", REVOKE_LINK, { id: "x" }, {});
  await post(
    "link revoked by a narrow token",
    REVOKE_LINK,
    { id: "x" },
    bearer(narrow.body.access_token),
  );
  await signIn("revoked code", doomed.credential);
  await exchange("revoked code for a token", doomed.credential);
  const myId = JSON.parse(Buffer.from(admin.split("=")[1].split(".")[0], "base64url")).sid;
  await post("own session revoked", REVOKE, { sessionId: myId });
  await post("unknown session revoked", REVOKE, { sessionId: "x" });
  await post("no session named", REVOKE, {});
  await post("session revoked", REVOKE, { sessionId: own });
  await post("session revoked again", REVOKE, { sessionId: own });
  await ask("revoked token", "POST", TICKET, { headers: bearer(token) });
  await ask("revoked token on the state route", "GET", "/api/auth/session", {
    headers: bearer(token),
  });
  await upgrade("ticket of a revoked session", ticket({}));

  const second = (await exchange("the key again", (await link()).credential, { key: a })).body
    .access_token;
  const sidOf = (value) => JSON.parse(Buffer.from(value.split(".")[0], "base64url")).sid;
  await post(
    "same key revoked by itself",
    REVOKE,
    { sessionId: sidOf(second) },
    dpop(a, "POST", REVOKE, bound),
  );
  await ask("the key's other session", "POST", TICKET, { headers: dpop(a, "POST", TICKET, bound) });
  run(
    "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at) VALUES (?, NULL, ?)",
    a.thumbprint,
    new Date().toISOString(),
  );
  const unspent = await pair(
    "a link the key will lose",
    { bindToSessionKey: true },
    dpop(a, "POST", PAIR, bound),
  );
  await post("the key's session revoked", REVOKE, { sessionId: sidOf(bound) });
  keep("bound socket ends", {
    ...(await Promise.race([socketed.seen.closed, wait(5000).then(() => ({ closed: false }))])),
  });
  await ask("the key's session after", "POST", TICKET, {
    headers: dpop(a, "POST", TICKET, renewed),
  });
  await renew("revoked session renewed", renewed, { key: a });
  await exchange("the link it lost", unspent.credential, { key: a });

  const other = (await exchange("another key", (await link()).credential, { key: b })).body
    .access_token;
  const left = await link();
  await post("others revoked", "/api/auth/clients/revoke-others", undefined);
  await post("others revoked again", "/api/auth/clients/revoke-others", undefined);
  await ask("others revoked, signed out", "POST", "/api/auth/clients/revoke-others");
  await ask("another key after", "POST", TICKET, { headers: dpop(b, "POST", TICKET, other) });
  await signIn("a code left over", left.credential);
  await ask("the browser that stayed", "GET", "/api/auth/session", { headers: me });
  await ask("the browser that did not", "GET", "/api/auth/session", {
    headers: { cookie: cookieOf(again) },
  });

  // Tokens nothing here issues.
  const session = (claims) =>
    signed({
      v: 1,
      kind: "session",
      sid: myId,
      sub: "x",
      scopes: ["access:write"],
      method: "bearer-access-token",
      iat: now,
      exp: now + 60_000,
      ...claims,
    });
  for (const [name, claims] of [
    ["of version 2", { v: 2 }],
    ["of version 3", { v: 3 }],
    ["of another kind", { kind: "x" }],
    ["with an unknown scope", { scopes: ["x"] }],
    ["with an unknown method", { method: "x" }],
    ["with an unknown ceiling", { rtc: "x" }],
    ["that says it renews twice", { rnw: 2 }],
    ["of an agent", { sub: "mcp-client" }],
    ["that expired", { exp: now - 1 }],
    ["that expired but is a peer link's", { exp: now - 1, plk: 1 }],
    ["of no session", { sid: "x" }],
  ])
    await ask(`a token ${name}`, "POST", TICKET, { headers: bearer(session(claims)) });

  await wait(1000);
  live.close();
  push({ name: live.seen.name, items: live.seen.items, exit: live.seen.exit });
  tables();
}

await (devToken ? recordDev() : record());
save(1);
db.close();
process.exit(0);
