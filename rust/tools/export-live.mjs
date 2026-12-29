// What the streams that follow an open client need from the TypeScript source:
// how much they hold back, resend and replay, and which events a client's own
// action waits for.

const SOURCES = {
  "ShellStream.ts": {
    batch: "SHELL_EVENT_BATCH_SIZE",
    resumeGap: "SHELL_RESUME_MAX_GAP",
    resumeBytes: "SHELL_REPLAY_PAYLOAD_BUDGET_BYTES",
    resumeRows: "SHELL_RESUME_MAX_CHANGED_ROWS",
    resendMs: "UNCHANGED_THREAD_SHELL_RESEND_MS",
    patchFields: "MAX_SHELL_PATCH_FIELDS",
    trackedThreads: "MAX_TRACKED_SHELL_THREADS",
  },
  "ShellChangeLog.ts": { retainedAggregates: "MAX_RETAINED_AGGREGATES" },
  "ThreadStream.ts": {
    replayEvents: "THREAD_RESUME_MAX_REPLAY_EVENTS",
    replayBytes: "THREAD_RESUME_MAX_REPLAY_ENCODED_BYTES",
    replayStoredBytes: "THREAD_RESUME_MAX_RAW_PAYLOAD_BYTES",
    deltaMemory: "LIVE_TEXT_DELTA_MEMORY",
  },
  "ThreadLiveEventCoalescer.ts": { pendingUpdates: "MAX_PENDING_UPDATES" },
  "LiveStreamBudget.ts": {
    bufferedItems: "LIVE_STREAM_MAX_ITEMS",
    bufferedBytes: "LIVE_STREAM_MAX_SERIALIZED_BYTES",
  },
  "WireProjection.ts": { bodyMemory: "LIVE_DEDUPE_MEMORY" },
};

export function exportLive({ sourceOf, write }) {
  const from = (file) => sourceOf(`apps/server/src/orchestration-v2/${file}`);
  const limits = {};
  for (const [file, names] of Object.entries(SOURCES)) {
    const source = from(file);
    for (const [name, constant] of Object.entries(names)) {
      const found = new RegExp(`const ${constant} = ([\\d_ *]+);`).exec(source);
      if (found === null) throw new Error(`${constant} is not in ${file}`);
      limits[name] = found[1]
        .replaceAll("_", "")
        .split("*")
        .reduce((product, factor) => product * Number(factor), 1);
    }
  }
  const window = /COALESCE_WINDOW = Duration\.millis\((\d+)\)/.exec(
    from("ThreadLiveEventCoalescer.ts"),
  );
  const acknowledged = /ACKNOWLEDGED_THREAD_EVENTS[^]*?\(\[([^\]]*)\]\)/.exec(
    from("ShellStream.ts"),
  );
  const pruned = /EVENT_LOG_PRUNED_THROUGH = "([^"]+)"/.exec(
    sourceOf("apps/server/src/persistence/OrchestrationEventStore.ts"),
  );
  write("live.json", {
    prunedThrough: pruned[1],
    limits: { ...limits, windowMs: Number(window[1]) },
    acknowledged: [...acknowledged[1].matchAll(/"([^"]+)"/g)].map(([, type]) => type),
  });
}
