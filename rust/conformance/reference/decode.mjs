// Decodes a recording of the Rust server (record.mjs) with the real client
// contract schemas, so a shape the clients would reject is caught here.
//
//   node decode.mjs <repo-root> <capture.json>

import * as NodeModule from "node:module";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
const [repo, capture] = process.argv.slice(2);
const require = NodeModule.createRequire(NodePath.join(repo, "packages/contracts/package.json"));
const Schema = await import(NodeURL.pathToFileURL(require.resolve("effect/Schema")).href);
const { WsRpcGroup } = await import(
  NodeURL.pathToFileURL(NodePath.join(repo, "packages/contracts/src/rpc.ts")).href
);
const env = await import(
  NodeURL.pathToFileURL(NodePath.join(repo, "packages/contracts/src/environment.ts")).href
);
const probes = JSON.parse(NodeFS.readFileSync(capture, "utf8")).probes;

const decodeAs = (schema, value) => {
  const decode = Schema.decodeUnknownSync(Schema.toCodecJson(schema));
  return decode(value);
};
const decodedCalls = {};
for (const probe of probes) {
  const sent = probe.transcript?.[0]?.frame;
  const rpc = WsRpcGroup.requests.get(sent?.tag);
  const exit = probe.transcript?.find((entry) => entry.frame?._tag === "Exit")?.frame.exit;
  if (rpc === undefined || exit === undefined) continue;
  if (exit._tag === "Success") decodeAs(rpc.successSchema, exit.value);
  const failures = (exit.cause ?? []).filter((reason) => reason._tag === "Fail");
  for (const { error } of failures) decodeAs(rpc.errorSchema, error);
  const counts = (decodedCalls[sent.tag] ??= { answers: 0, errors: 0, defects: 0 });
  if (exit._tag === "Success") counts.answers += 1;
  else if (failures.length > 0) counts.errors += 1;
  else counts.defects += 1;
}
console.log("unary calls that decode:", decodedCalls);
const descriptor = probes.find((p) => p.name === "descriptor")?.body;
if (descriptor !== undefined) {
  const d = Schema.decodeUnknownSync(env.ExecutionEnvironmentDescriptor)(descriptor);
  console.log("descriptor decodes; capabilities:", JSON.stringify(d.capabilities));
}

const contract = await import(
  NodeURL.pathToFileURL(NodePath.join(repo, "packages/contracts/src/orchestrationV2.ts")).href
);
const { OrchestrationV2ShellHttpSnapshot, OrchestrationV2ShellResumable } = contract;
const THREADS = [
  [/^[^/?]+$/, contract.OrchestrationV2ThreadDetailSnapshot],
  [/^[^/?]+\/bounded/, contract.OrchestrationV2ThreadBoundedSnapshot],
  [/^[^/?]+\/history/, contract.OrchestrationV2ThreadHistoryPage],
].map(([route, schema]) => [route, Schema.decodeUnknownSync(Schema.toCodecJson(schema))]);
const threadBodies = {};
const shapeOf = (item) => {
  if (item === null) return "nothing";
  const snapshot = item.snapshot ?? item;
  const threads = snapshot.threads ? `(${snapshot.threads.length} threads)` : "";
  return `${item.type ?? item.kind ?? "body"}${threads}`;
};
for (const probe of probes) {
  if (Array.isArray(probe.items) && WsRpcGroup.requests.has(probe.tag)) {
    const schema = WsRpcGroup.requests.get(probe.tag).successSchema.success;
    const decode = Schema.decodeUnknownSync(Schema.toCodecJson(schema));
    console.log(probe.name, "decodes:", probe.items.map(decode).map(shapeOf).join(", "));
  } else if (probe.name.startsWith("shell over http") && probe.status === 200) {
    const schema = probe.body.resumable
      ? OrchestrationV2ShellResumable
      : OrchestrationV2ShellHttpSnapshot;
    const decode = Schema.decodeUnknownSync(Schema.toCodecJson(schema));
    console.log(probe.name, "decodes:", shapeOf(decode(probe.body)));
  }
  const route = probe.request?.path.split("/api/orchestration/threads/")[1];
  if (route !== undefined && probe.status === 200) {
    const [name, decode] = THREADS.find(([pattern]) => pattern.test(route));
    decode(probe.body);
    threadBodies[name.source] = (threadBodies[name.source] ?? 0) + 1;
  }
}
console.log("thread bodies that decode:", threadBodies);
