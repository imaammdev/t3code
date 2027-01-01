// Follows the provider list while settings change it and clients refresh it, with every form of
// the config stream. It writes: use a copy of the state. Codex and Claude rows are left out.
//   REFERENCE_TOKEN=<token> [NARROW_TOKEN=<token>] node record-providers.mjs <base-url> <out.json>

import * as NodeTimersPromises from "node:timers/promises";

import { connect, narrow, push, save, unary } from "./probe.mjs";

const CONFIG = "subscribeServerConfig";
const REFRESH = "server.refreshProviders";
const UPDATE = "server.updateSettings";
/** Adapters the Rust server lacks: it lists them only while they are off. */
const isCompared = ({ driver, enabled }) =>
  !(enabled && (driver === "codex" || driver === "claudeAgent"));
const TIME = /^\d{4}-\d\d-\d\dT[\d:.]+Z$/;

const masked = (value) => {
  if (typeof value === "string") return TIME.test(value) ? "<time>" : value;
  if (Array.isArray(value)) return value.map(masked);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, masked(inner)]));
};
const compared = (providers) => masked(providers.filter(isCompared));

const web = await connect();
const FORMS = {
  plain: {},
  deltas: { workspaceSnapshotsOnDemand: true, providerStatusDeltas: true },
  web: {
    workspaceSnapshotsOnDemand: true,
    providerStatusDeltas: true,
    checkStampDeltas: true,
    discoveryDeltas: true,
    modelCapabilityProfiles: true,
    providerCatalogsOnDemand: true,
    providerCatalogDigests: true,
    usageLimitsCommand: true,
  },
};
const followers = Object.entries(FORMS).map(([name, payload]) => ({
  name,
  told: 0,
  rows: new Map(),
  probe: web.subscribe(name, CONFIG, payload),
}));

/** What a follower was newly sent about the rows compared here. */
function news(follower) {
  const items = follower.probe.items.slice(follower.told);
  follower.told = follower.probe.items.length;
  const kept = [];
  for (const { type, config, payload } of items) {
    if (type === "checkStampsUpdated") {
      const ids = (payload.providers ?? []).map(({ instanceId }) => instanceId);
      const stamped = ids.filter((id) => follower.rows.has(id));
      if (stamped.length > 0) kept.push({ type, stamped });
      continue;
    }
    const providers = config?.providers ?? payload?.providers;
    if (providers === undefined || type === "usageLimitSourcesUpdated") continue;
    const shown = compared(providers);
    const rows = new Map(
      shown.map((row) => [row.instanceId, { ...follower.rows.get(row.instanceId), ...row }]),
    );
    const isSame =
      JSON.stringify([...rows.values()]) === JSON.stringify([...follower.rows.values()]);
    follower.rows = rows;
    // Another provider's news, or only a new time.
    if (isSame) continue;
    const profiles = config?.modelCapabilityProfiles ?? payload?.modelCapabilityProfiles;
    // Claude's models repeat their options, so only the original has profiles to send.
    const used = JSON.stringify(shown).match(/"optionProfileId":"\w+"/g);
    kept.push({
      type: type.replace("compactSnapshot", "snapshot"),
      providers: shown,
      profiles: used === null ? null : profiles,
    });
  }
  return kept;
}

const settle = async (quiet = 1500, most = 20_000) => {
  const from = Date.now();
  while (Date.now() - from < most) {
    const last = Math.max(from, ...followers.map(({ probe }) => probe.heardAt));
    if (Date.now() - last >= quiet) return;
    await NodeTimersPromises.setTimeout(50);
  }
};
const note = (name, answer) => {
  if (answer !== undefined) push({ name: `${name}: answer`, transcript: [answer] });
  for (const follower of followers)
    push({ name: `${name}: ${follower.name}`, transcript: news(follower) });
};
const answerOf = ({ transcript }) => {
  const { exit } = transcript.at(-1).frame;
  if (exit._tag !== "Success") return exit;
  const { providers } = exit.value;
  return providers === undefined ? "done" : { providers: compared(providers) };
};
const step = async (name, tag, payload, quiet) => {
  const answer = answerOf(await web.call(name, tag, payload));
  await settle(quiet);
  note(name, answer);
};
const change = (name, instanceId, instance, quiet = 7000) =>
  step(
    name,
    UPDATE,
    {
      patch: {},
      providerInstanceMutation: {
        operation: instance === undefined ? "remove" : "upsert",
        instanceId,
        ...(instance === undefined ? {} : { instance }),
      },
    },
    quiet,
  );

await settle(9000);
note("at first");
const settings = (await web.call("settings", "server.getSettings", {})).transcript[1].frame.exit
  .value;
const replay = settings.providerInstances.devReplay;
if (replay === undefined) throw new Error("the replay provider is not set up");

await step("refresh the replay provider", REFRESH, { instanceId: "devReplay" });
await step("refresh an unknown provider", REFRESH, { instanceId: "nobody" });
await step("refresh one that is off", REFRESH, { instanceId: "kiro" });
await step("refresh its folder", REFRESH, { instanceId: "devReplay", cwd: "/tmp" });
await step("refresh its folder for a client that asks", REFRESH, {
  instanceId: "devReplay",
  cwd: "/tmp",
  workspaceSnapshotsOnDemand: true,
});
await step("refresh limits only", REFRESH, { limitsOnly: true });
await step("refresh the catalog only", REFRESH, { modelCatalogOnly: true });
await step("refresh its models", REFRESH, { instanceId: "devReplay", refreshModels: true });
await step("refresh and leave the list out", REFRESH, {
  instanceId: "devReplay",
  omitProviders: true,
});
await step("refresh with a wrong field", REFRESH, { instanceId: 5 });

await change("rename it", "devReplay", { ...replay, displayName: "Tape", accentColor: "#112233" });
await change("name its own models", "devReplay", {
  ...replay,
  config: { ...replay.config, customModels: ["mine", { slug: "named", name: "Named" }] },
});
await change("turn it off", "devReplay", { ...replay, enabled: false });
await change("turn it on", "devReplay", { ...replay, enabled: true });
await change("a command that is not there", "devReplay", {
  ...replay,
  config: { ...replay.config, commandPath: "/nowhere/node" },
});
await change("back again", "devReplay", replay);
await change("an unknown driver", "strange", { driver: "strange", displayName: "Strange" }, 1500);
await change("a retired driver", "grok", { driver: "grok" }, 1500);
await change(
  "a second one that is off",
  "pi_work",
  { driver: "pi", enabled: false, displayName: "Pi at work", config: { customModels: ["m"] } },
  1500,
);
await change("remove the strange one", "strange", undefined, 1500);
await change("remove the second one", "pi_work", undefined, 1500);

const DENIED = {
  [REFRESH]: {},
  "server.updateProvider": { provider: "codex" },
  "server.getProviderRuntimeModeLimits": { instanceId: "devReplay", cwd: "/" },
};
if (narrow)
  for (const [tag, payload] of Object.entries(DENIED))
    push(await unary(`without the permission: ${tag}`, tag, payload, narrow));

web.close();
save();
process.exit(0);
