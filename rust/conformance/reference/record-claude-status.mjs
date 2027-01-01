// Records what Claude reports about itself as its program, sign-in and settings change, against the
// stand-in program. It writes: use a copy of the state.
//   REFERENCE_TOKEN=<token> node record-claude-status.mjs <base-url> <out.json>

import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { connect, push, save } from "./probe.mjs";

const PROGRAM = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const TIME = /^\d{4}-\d\d-\d\dT[\d:.]+Z$/;
const web = await connect();

const masked = (value, key) => {
  if (typeof value === "string") return TIME.test(value) && key !== "resetsAt" ? "<time>" : value;
  if (Array.isArray(value)) return value.map((inner) => masked(inner));
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value).map(([name, inner]) => [name, masked(inner, name)]),
  );
};
const call = async (tag, payload) => {
  const { exit } = (await web.call(tag, tag, payload)).transcript.at(-1).frame;
  if (exit._tag !== "Success") throw new Error(`${tag}: ${JSON.stringify(exit).slice(0, 300)}`);
  return exit.value;
};
const row = async () => {
  const { providers } = await call("server.getConfig", {});
  return masked(providers.find(({ instanceId }) => instanceId === "claudeAgent") ?? null);
};
const settings = await call("server.getSettings", {});
const held = settings.providerInstances?.claudeAgent ?? { driver: "claudeAgent", config: {} };

const VARIANTS = {
  subscription: {},
  key: { FAKE_CLAUDE_STATUS: "key" },
  "signed out": { FAKE_CLAUDE_STATUS: "out" },
  broken: { FAKE_CLAUDE_STATUS: "broken" },
  failing: { FAKE_CLAUDE_STATUS: "failing" },
  "an old version": { FAKE_CLAUDE_VERSION: "2.1.200" },
  "a very old version": { FAKE_CLAUDE_VERSION: "2.1.90" },
  "not installed": { program: "/nowhere/claude" },
  "custom models": { models: ["mine", { slug: "claude-opus-5-6", name: "My Opus" }] },
  off: { off: true },
  "on again": {},
};
for (const [name, { program, models, off, ...environment }] of Object.entries(VARIANTS)) {
  const instance = {
    ...held,
    enabled: off !== true,
    environment: Object.entries(environment).map(([key, value]) => ({
      name: key,
      value,
      sensitive: false,
    })),
    config: {
      ...held.config,
      enabled: off !== true,
      binaryPath: program ?? PROGRAM,
      ...(models ? { customModels: models } : {}),
    },
  };
  await call("server.updateSettings", {
    patch: {},
    providerInstanceMutation: { operation: "upsert", instanceId: "claudeAgent", instance },
  });
  await NodeTimersPromises.setTimeout(6000);
  const pushed = await row();
  const answer = await call("server.refreshProviders", { instanceId: "claudeAgent" });
  const own = answer.providers.find(({ instanceId }) => instanceId === "claudeAgent");
  push({ name: `${name}: after the settings changed`, transcript: [pushed] });
  push({ name: `${name}: the answer to a refresh`, transcript: [masked(own ?? null)] });
}
await call("server.refreshProviders", { instanceId: "claudeAgent", limitsOnly: true });
push({ name: "limits only", transcript: [await row()] });
save();
process.exit(0);
