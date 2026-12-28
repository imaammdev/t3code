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
