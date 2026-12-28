// Checks a server's RPC transport with the real Effect RPC client, wired the way
// packages/client-runtime wires it. Usage: node client.mjs ws://127.0.0.1:<port>/ws
import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Schedule from "effect/Schedule";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import * as Rpc from "effect/rpc/Rpc";
import * as RpcClient from "effect/rpc/RpcClient";
import * as RpcGroup from "effect/rpc/RpcGroup";
import * as RpcSerialization from "effect/rpc/RpcSerialization";
import * as Socket from "effect/socket/Socket";

const url = process.argv[2];
if (!url) throw new Error("usage: node client.mjs <ws url>");

const FixtureError = Schema.Struct({
  _tag: Schema.Literal("FixtureError"),
  message: Schema.String,
});
const N = Schema.Struct({ n: Schema.Number });
const Echo = Schema.Struct({ text: Schema.String, nested: Schema.Struct({ n: Schema.Number }) });

const Group = RpcGroup.make(
  Rpc.make("echo", { payload: Echo, success: Echo }),
  Rpc.make("voidOk", { payload: Schema.Struct({}) }),
  Rpc.make("fail", { payload: Schema.Struct({ message: Schema.String }), error: FixtureError }),
  Rpc.make("die", { payload: Schema.Struct({}) }),
  Rpc.make("panic", { payload: Schema.Struct({}) }),
  Rpc.make("missing", { payload: Schema.Struct({}) }),
  Rpc.make("header", {
    payload: Schema.Struct({ name: Schema.String }),
    success: Schema.Struct({ value: Schema.NullOr(Schema.String) }),
  }),
  Rpc.make("count", { payload: N, success: Schema.Number, stream: true }),
  Rpc.make("countWindowed", { payload: N, success: Schema.Number, stream: true }),
  Rpc.make("ticks", { payload: Schema.Struct({}), success: Schema.Number, stream: true }),
  Rpc.make("failAfter", { payload: N, success: Schema.Number, error: FixtureError, stream: true }),
);

let socketsOpened = 0;
const countingConstructor = (socketUrl, options) => {
  socketsOpened += 1;
  return new WebSocket(socketUrl, options);
};

const protocol = Layer.effect(
  RpcClient.Protocol,
  RpcClient.makeProtocolSocket({
    pingInterval: "200 millis",
    retryTransientErrors: false,
    retryPolicy: Schedule.recurs(0),
  }),
).pipe(
  Layer.provide(
    Layer.mergeAll(
      Socket.layerWebSocket(url).pipe(
        Layer.provide(Layer.succeed(Socket.WebSocketConstructor, countingConstructor)),
      ),
      RpcSerialization.layerJson,
    ),
  ),
);

const results = [];
const check = (name, ok, detail = "") => {
  results.push({ name, ok });
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${detail ? `  (${detail})` : ""}`);
};
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const failureOf = (exit) =>
  Exit.isFailure(exit) ? exit.cause.reasons?.find((r) => r._tag === "Fail")?.error : undefined;
const defectOf = (exit) =>
  Exit.isFailure(exit) ? exit.cause.reasons?.find((r) => r._tag === "Die")?.defect : undefined;
const sequence = (n) => Array.from({ length: n }, (_, i) => i);

const program = Effect.gen(function* () {
  const client = yield* RpcClient.make(Group);
  const sample = { text: "héllo ✓", nested: { n: 42 } };

  check("unary success round-trips", same(yield* client.echo(sample), sample));
  check("void success decodes", (yield* client.voidOk({})) === undefined);

  const failed = yield* Effect.exit(client.fail({ message: "nope" }));
  check(
    "declared error arrives typed",
    same(failureOf(failed), { _tag: "FixtureError", message: "nope" }),
    Exit.isFailure(failed) ? Cause.pretty(failed.cause).split("\n")[0] : "succeeded",
  );

  const died = yield* Effect.exit(client.die({}));
  check("defect arrives as a defect", defectOf(died) === "fixture defect", String(defectOf(died)));

  const panicked = yield* Effect.exit(client.panic({}));
  check("a panicking handler becomes a defect", defectOf(panicked) !== undefined);
  check("the connection survives the panic", same(yield* client.echo(sample), sample));

  const missing = yield* Effect.exit(client.missing({}));
  check(
    "unknown method is rejected as a defect",
    String(defectOf(missing)).includes("Unknown request tag: missing"),
    String(defectOf(missing)),
  );

  const host = yield* client.header({ name: "host" });
  check("upgrade headers reach handlers", host.value === new URL(url).host, String(host.value));

  const strictStart = performance.now();
  const strict = yield* Stream.runCollect(client.count({ n: 20000 }));
  check(
    "strict stream delivers every value in order",
    same(Array.from(strict), sequence(20000)),
    `${Math.round(performance.now() - strictStart)} ms for 20,000 values`,
  );

  const windowedStart = performance.now();
  const windowed = yield* Stream.runCollect(client.countWindowed({ n: 20000 }));
  check(
    "windowed stream delivers every value in order",
    same(Array.from(windowed), sequence(20000)),
    `${Math.round(performance.now() - windowedStart)} ms for 20,000 values`,
  );

  const ticks = yield* Stream.runCollect(Stream.take(client.ticks({}), 5));
  check("an endless stream can be cut short", same(Array.from(ticks), sequence(5)));

  const seen = [];
  const streamFailed = yield* Effect.exit(
    Stream.runForEach(client.failAfter({ n: 3 }), (value) => Effect.sync(() => seen.push(value))),
  );
  check(
    "a stream failure arrives after its values",
    same(seen, [0, 1, 2]) &&
      same(failureOf(streamFailed), { _tag: "FixtureError", message: "stream failed" }),
  );

  const many = yield* Effect.all(
    sequence(300).map((n) => client.echo({ text: `c${n}`, nested: { n } })),
    { concurrency: "unbounded" },
  );
  check(
    "300 concurrent calls each get their own reply",
    many.every((reply, n) => reply.nested.n === n && reply.text === `c${n}`),
  );

  // Seven ping intervals: a server that never answers gets its socket dropped, and with
  // retries off the next call fails.
  yield* Effect.sleep("1500 millis");
  check("pings are answered", same(yield* client.echo(sample), sample));
  check("one socket served the whole run", socketsOpened === 1, `${socketsOpened} opened`);
}).pipe(Effect.scoped, Effect.provide(protocol), Effect.timeout("60 seconds"));

const exit = await Effect.runPromiseExit(program);
if (Exit.isFailure(exit)) {
  console.log(`FAIL run aborted: ${Cause.pretty(exit.cause)}`);
  process.exit(1);
}
const failures = results.filter((result) => !result.ok).length;
console.log(`${results.length - failures}/${results.length} checks passed`);
process.exit(failures === 0 ? 0 : 1);
