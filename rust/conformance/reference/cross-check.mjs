// Checks that the two servers accept each other's credentials when both run
// against the same state directory.
//
//   ORIGINAL_TOKEN=... RUST_TOKEN=... node cross-check.mjs <original-url> <rust-url>

const [originalUrl, rustUrl] = process.argv.slice(2);
const tokens = {
  original: process.env.ORIGINAL_TOKEN?.trim(),
  rust: process.env.RUST_TOKEN?.trim(),
};
const urls = { original: originalUrl, rust: rustUrl };
if (!originalUrl || !rustUrl || !tokens.original || !tokens.rust) {
  console.error(
    "usage: ORIGINAL_TOKEN=... RUST_TOKEN=... node cross-check.mjs <original-url> <rust-url>",
  );
  process.exit(2);
}

let failures = 0;
const check = (name, ok, detail = "") => {
  if (!ok) failures += 1;
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${detail ? `  (${detail})` : ""}`);
};

const sessionState = async (server, token) => {
  const response = await fetch(`${urls[server]}/api/auth/session`, {
    headers: { authorization: `Bearer ${token}` },
  });
  return response.json();
};

const ticketFrom = async (server, token) => {
  const response = await fetch(`${urls[server]}/api/auth/websocket-ticket`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
  });
  return (await response.json()).ticket;
};

const ping = (server, ticket) =>
  new Promise((resolve) => {
    const url = `${urls[server].replace(/^http/, "ws")}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`;
    const ws = new WebSocket(url);
    const timer = setTimeout(() => resolve("timeout"), 5000);
    const finish = (outcome) => {
      clearTimeout(timer);
      try {
        ws.close();
      } catch {}
      resolve(outcome);
    };
    ws.addEventListener("open", () => ws.send(JSON.stringify({ _tag: "Ping" })));
    ws.addEventListener("message", (event) => finish(JSON.parse(event.data)._tag));
    ws.addEventListener("error", () => finish("refused"));
  });

const other = { original: "rust", rust: "original" };
for (const issuer of ["original", "rust"]) {
  const verifier = other[issuer];
  const own = await sessionState(issuer, tokens[issuer]);
  const cross = await sessionState(verifier, tokens[issuer]);
  check(`${verifier} accepts a session token issued by ${issuer}`, cross.authenticated === true);
  const { auth: _a, ...ownRest } = own;
  const { auth: _b, ...crossRest } = cross;
  check(
    `both describe the ${issuer}-issued session identically`,
    JSON.stringify(ownRest) === JSON.stringify(crossRest),
    JSON.stringify(ownRest) === JSON.stringify(crossRest)
      ? `${Object.keys(crossRest).length} fields`
      : `${issuer}: ${JSON.stringify(ownRest)} | ${verifier}: ${JSON.stringify(crossRest)}`.replace(
          /[0-9a-f-]{36}/g,
          "<id>",
        ),
  );
  const ticket = await ticketFrom(issuer, tokens[issuer]);
  check(
    `${verifier} opens a socket for a ticket minted by ${issuer}`,
    (await ping(verifier, ticket)) === "Pong",
  );
  check(`${issuer} opens a socket for its own ticket`, (await ping(issuer, ticket)) === "Pong");
}
check(
  "original refuses a tampered rust ticket",
  (await ping("original", `${await ticketFrom("rust", tokens.rust)}x`)) === "refused",
);

console.log(failures === 0 ? "all cross-checks passed" : `${failures} cross-check(s) failed`);
process.exit(failures === 0 ? 0 : 1);
