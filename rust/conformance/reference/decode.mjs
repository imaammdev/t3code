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
const value = (name) => probes.find((p) => p.name === name).transcript[1].frame.exit.value;
for (const tag of ["server.getConfig", "server.getSettings", "server.probe"]) {
  const decoded = Schema.decodeUnknownSync(WsRpcGroup.requests.get(tag).successSchema)(value(tag));
  console.log(tag, "decodes; keys:", Object.keys(decoded).length);
}
const descriptor = probes.find((p) => p.name === "descriptor").body;
const d = Schema.decodeUnknownSync(env.ExecutionEnvironmentDescriptor)(descriptor);
console.log("descriptor decodes; capabilities:", JSON.stringify(d.capabilities));

const { OrchestrationV2ShellHttpSnapshot, OrchestrationV2ShellResumable } = await import(
  NodeURL.pathToFileURL(NodePath.join(repo, "packages/contracts/src/orchestrationV2.ts")).href
);
const shapeOf = (item) => {
  const snapshot = item.snapshot ?? item;
  const threads = snapshot.threads ? `(${snapshot.threads.length} threads)` : "";
  return `${item.type ?? item.kind ?? "body"}${threads}`;
};
for (const probe of probes) {
  if (Array.isArray(probe.items)) {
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
}
