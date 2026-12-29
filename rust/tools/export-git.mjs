// What reading and changing repositories needs from the TypeScript source: the
// patterns and messages git's failures are told apart by, and remotes with the
// original's own answers for the Rust tests.

import * as NodeModule from "node:module";

/** Runs a private stretch of a source file and returns what it defines. */
function run(source, [from, to], names, scope = {}) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  if (start === -1 || end === -1) throw new Error(`${from} moved`);
  const code = NodeModule.stripTypeScriptTypes(
    source.slice(start, end).replaceAll(/^export /gm, ""),
  );
  return new Function(...Object.keys(scope), `${code}\nreturn { ${names} };`)(
    ...Object.values(scope),
  );
}

const patterns = (rules) =>
  rules.map(([pattern, value]) => ({ pattern: pattern.source, flags: pattern.flags, value }));

const REMOTES = {
  origin: "origin\thttps://github.com/Owner/Repo.git (fetch)\norigin\tx (push)",
  fork:
    "origin\tgit@github.com:me/Repo.git (fetch)\n" +
    "upstream\thttps://user:pw@github.com/Owner/Repo.git (fetch)",
  marked:
    "a\tgit@github.com:me/Repo.git (fetch)\nb\thttps://github.com/Owner/Repo (fetch) [blob:none]",
  literal: "origin\thttps://dev.azure.com/org/A Project/_git/Repo.git (fetch)",
  local: "gb-local\t. (fetch)\norigin\t/srv/git/a.git (fetch)\nwork\tfile:///srv/a (fetch)",
  short: "origin\tgithub:owner/repo (fetch)",
  scp: "origin\tgit@host.example:a%20b/c d.git (fetch)",
  many: "Zed\tgit@z.example:a/b (fetch)\nalpha\tgit@y.example:a/b (fetch)",
};
const CONFIGS = [
  "",
  "remote.origin.url https://github.com/Other/Name.git",
  "remote.origin.url github:short/hand",
  "remote.a.gh-resolved base",
  "remote.a.gh-resolved Owner/Repo",
  "remote.a.gh-resolved base\nremote.b.gh-resolved base",
  "remote.origin.url https://github.com/one/one\nremote.origin.url \nremote.origin.url https://github.com/two/two",
];

export async function exportGit({ load, sourceOf, write }) {
  const core = sourceOf("apps/server/src/vcs/GitVcsDriverCore.ts");
  const failures = run(
    core,
    ["const GIT_FAILURE_REASON_PATTERNS", "// Hook output reaches stderr"],
    "GIT_FAILURE_REASON_PATTERNS, GIT_FAILURE_REASON_DETAILS",
  );
  const checkout = run(
    core,
    ["const CHECKOUT_FAILURE_DETAILS", "function checkoutFailureDetail"],
    "CHECKOUT_FAILURE_DETAILS",
  );
  const pull = run(
    core,
    ["const PULL_FAILURE_DETAILS", "function pullFailureDetail"],
    "PULL_FAILURE_DETAILS",
  );
  // The fetch rules sit inside a function, one `lines.some` for each message.
  const diagnoses = core.slice(core.indexOf("function fetchFailureDetail"));
  const fetching = [
    ...diagnoses
      .slice(0, diagnoses.indexOf("\n}\n"))
      .matchAll(
        /\n\s+\/(\^.+)\/i\.test\([\s\S]*?return "([^"]+)"|isRefLockFailure\(stderr\)\) \{\s*return "([^"]+)"|=> \/(\^fatal: bad.+)\/i\.test[\s\S]*?return "([^"]+)"/g,
      ),
  ].map(([, pattern, message, locked, broken, brokenMessage]) => ({
    pattern: pattern ?? broken ?? null,
    flags: "im",
    value: message ?? locked ?? brokenMessage,
  }));
  const lock = /function isRefLockFailure[\s\S]*?\n\s+\/(\^.+)\/i\.test/.exec(core)?.[1];
  if (fetching.length !== 5 || !lock) throw new Error("fetchFailureDetail moved");
  const driver = sourceOf("apps/server/src/vcs/GitVcsDriver.ts");
  const moves = /const REF_MOVE_REFLOG_SUBJECT =\s+\/(.+)\/i;/.exec(driver)?.[1];
  if (!moves) throw new Error("REF_MOVE_REFLOG_SUBJECT moved");
  const { CHECKPOINT_DIFF_TRUNCATED_MARKER } = await load(
    "packages/contracts/src/checkpointDiff.ts",
  );
  const { CHECKPOINT_DIFF_MAX_OUTPUT_BYTES } = await load("apps/server/src/vcs/VcsDriver.ts");
  const context = sourceOf("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const contextSql = context
    .slice(context.indexOf("const getCheckpointContext: "))
    .split("sql`", 4)
    .slice(1)
    .map((query) => query.slice(0, query.indexOf("`")).replace("${threadId}", "?1").trim());
  if (contextSql.some((query) => !query.startsWith("SELECT") || query.includes("${"))) {
    throw new Error("getCheckpointContext moved");
  }
  const definitions = await load("apps/server/src/sourceControl/sourceControlDefinitions.ts");
  const { UNKNOWN_SOURCE_CONTROL_CLIENT } = await load(
    "packages/source-control-core/src/shared/definition.ts",
  );
  const { LATIN_FOLDS } = run(
    sourceOf("packages/shared/src/path.ts"),
    ["const LATIN_FOLDS", "const LATIN_FOLD_PATTERN"],
    "LATIN_FOLDS",
  );
  const manager = sourceOf("apps/server/src/git/GitManager.ts");
  const unsynced = /COMMIT_INDEX_SYNC_FAILED_DESCRIPTION =\s+"([^"]+)"/.exec(manager)?.[1];
  if (!unsynced) throw new Error("COMMIT_INDEX_SYNC_FAILED_DESCRIPTION moved");
  write("git.json", {
    latinFolds: LATIN_FOLDS,
    requests: {
      ...Object.fromEntries(
        definitions.sourceControlDefinitions.definitions.map(({ kind, changeRequest }) => [
          kind,
          changeRequest.shortLabel,
        ]),
      ),
      unknown: UNKNOWN_SOURCE_CONTROL_CLIENT.changeRequest.shortLabel,
    },
    unsynced,
    refMove: [{ pattern: moves, flags: "i", value: "moved" }],
    checkpointDiff: {
      maxBytes: CHECKPOINT_DIFF_MAX_OUTPUT_BYTES,
      truncated: CHECKPOINT_DIFF_TRUNCATED_MARKER,
      sql: contextSql,
    },
    fetch: fetching.map((rule) => ({ ...rule, pattern: rule.pattern ?? lock })),
    refLock: [{ pattern: lock, flags: "im", value: "locked" }],
    reasons: patterns(failures.GIT_FAILURE_REASON_PATTERNS),
    reasonDetails: failures.GIT_FAILURE_REASON_DETAILS,
    checkout: patterns(checkout.CHECKOUT_FAILURE_DETAILS),
    pull: patterns(pull.PULL_FAILURE_DETAILS),
  });

  const project = await load("packages/contracts/src/project.ts");
  const files = "apps/server/src/workspace";
  const entries = sourceOf(`${files}/WorkspaceEntries.ts`);
  const saves = sourceOf(`${files}/WorkspaceFileSystem.ts`);
  const constant = (source, name) => {
    const found = new RegExp(`const ${name}(?:: [^=]+)? = ([\\d_]+)`).exec(source);
    if (!found) throw new Error(`${name} moved`);
    return Number(found[1].replaceAll("_", ""));
  };
  const text = (source, from, to) => {
    const start = source.indexOf(from);
    const end = source.indexOf(to, start + from.length);
    if (start === -1 || end === -1) throw new Error(`${from} moved`);
    return source.slice(start + from.length, end).trim();
  };
  const threads = "orchestration_v2_projection_threads";
  const bound = sourceOf(`${files}/KnownWorkspaces.ts`);
  const projections = sourceOf("apps/server/src/orchestration-v2/ProjectionStore.ts");
  const taskFolders = sourceOf(`${files}/TaskFolderStore.ts`);
  const worktreeThreads = text(
    projections.slice(projections.indexOf("const getThreadWorktreePaths")),
    "}>`",
    "`.pipe(",
  ).replace(/\$\{options.*`\}/, "");
  if (!worktreeThreads.includes(threads) || worktreeThreads.includes("${")) {
    throw new Error("getThreadWorktreePaths moved");
  }
  write("workspace.json", {
    limits: {
      trackedFolders: project.PROJECT_TRACKED_FOLDERS_MAX,
      ignoredFiles: constant(entries, "IGNORED_FILES_LIMIT"),
      ignoreCheckChunk: constant(entries, "IGNORE_CHECK_CHUNK_SIZE"),
      trackedLookupFiles: constant(entries, "MIN_FILES_FOR_TRACKED_LOOKUP"),
      ignoreBatchCharacters: Number(
        /gitPath\.length > ([\d_]+)/.exec(entries)[1].replaceAll("_", ""),
      ),
      compareBytes:
        constant(saves, "SAVE_COMPARE_MAX_BYTES") *
        constant(saves, "PROJECT_READ_FILE_MAX_BYTES") ** 2,
    },
    sql: {
      projectWorktrees: text(bound, "readonly projectId: string }>`", "`.pipe("),
      threadWorktrees: worktreeThreads,
      taskFolderColumns: text(taskFolders, "const selectColumns = sql`", "`;"),
    },
  });

  await exportManaged({ load, sourceOf, write });

  const { sourceControlDefinitions } = await load(
    "apps/server/src/sourceControl/sourceControlDefinitions.ts",
  );
  const git = await load("packages/shared/src/git.ts");
  const clone = await load("packages/shared/src/cloneUrl.ts");
  const { isSshRemoteUrl } = await load("packages/shared/src/sourceControl.ts");
  const provider = await load("packages/source-control-core/src/server/SourceControlProvider.ts");
  const { parseGitRemoteHost } = await load(
    "packages/source-control-core/src/shared/definition.ts",
  );
  const resolver = sourceOf("apps/server/src/project/RepositoryIdentityResolver.ts");
  const scope = {
    ...git,
    ...clone,
    sourceControlDefinitions,
    parseGitRemoteHost,
    repositoryPathFromRemoteUrl: provider.repositoryPathFromRemoteUrl,
  };
  const pick = run(
    resolver,
    ["// Local paths such as GitButler's", "// A leading `-` on the user or host"],
    "parseConfiguredRemoteUrls, parseRemoteFetchUrls, pickPrimaryRemote, repositoryPathOf",
    scope,
  );
  const { buildRepositoryIdentity } = run(
    resolver,
    ["function buildRepositoryOrigin(", "class RepositoryIdentityCacheKey"],
    "buildRepositoryIdentity",
    { ...scope, repositoryPathOf: pick.repositoryPathOf },
  );

  const identities = [];
  for (const stdout of Object.values(REMOTES)) {
    for (const config of CONFIGS) {
      for (const emptyClears of [false, true]) {
        const remotes = pick.parseRemoteFetchUrls(
          stdout,
          pick.parseConfiguredRemoteUrls(config, emptyClears),
        );
        const remote = pick.pickPrimaryRemote(remotes, config);
        const originUrl = remotes.get("origin");
        const identity = remote
          ? buildRepositoryIdentity({
              ...remote,
              keyUrl: remote.remoteUrl,
              originUrl,
              originKeyUrl: originUrl,
              rootPath: "/repo",
            })
          : null;
        identities.push({ stdout, config, emptyClears, identity });
      }
    }
  }
  write("git-cases.json", {
    remotes: Object.fromEntries(
      remoteUrls().map((url) => [
        url,
        {
          key: sourceControlDefinitions.repositoryKeyFromRemote(url),
          plain: clone.withoutRemoteUrlCredentials(url),
          path: provider.repositoryPathFromRemoteUrl(url),
          scp: clone.isScpLikeCloneUrl(url),
          ssh: isSshRemoteUrl(url),
        },
      ]),
    ),
    identities,
  });
}

/** What a project made from nothing starts with, and the original's own answers for some names. */
async function exportManaged({ load, sourceOf, write }) {
  const source = sourceOf("apps/server/src/project/ManagedProjectFolders.ts");
  const made = run(
    source,
    ["const ICON_BACKGROUNDS", "function describeCommitFailure"],
    "ICON_BACKGROUNDS, MAX_NAMED_FOLDER_ATTEMPTS, namedProjectIconSvg, namedProjectReadme",
  );
  const { newProjectFolderName } = await load("packages/shared/src/path.ts");
  const { background } = /fill="(?<background>#[^"]+)"/.exec(
    made.namedProjectIconSvg("a b"),
  ).groups;
  const names = [
    "Demo",
    "my cool-app",
    "Stra\u00dfe \u00c9t\u00e9",
    "a<b & c",
    "\ud83d\ude80",
    "con",
    "x".repeat(80),
    "--1 2",
  ];
  const said = (pattern) => {
    const found = pattern.exec(source)?.[1];
    if (!found) throw new Error(`${pattern} moved`);
    return found;
  };
  write("managed.json", {
    attempts: made.MAX_NAMED_FOLDER_ATTEMPTS,
    backgrounds: made.ICON_BACKGROUNDS,
    icon: made
      .namedProjectIconSvg("a b")
      .replace(background, "{background}")
      .replace('"26"', '"{size}"')
      .replace(">AB<", ">{initials}<"),
    readme: made.namedProjectReadme("{name}"),
    noIdentity: said(/return "(Git has no name or email[^"]+)"/),
    noCommit: said(/lines\.at\(-1\) \?\? "([^"]+)"/),
    noScratch: said(/return "(Threads without a project are not[^"]+)"/),
    scratchInRepository: said(/return `(Threads without a project are off[^`]+)`/)
      .replaceAll("${this.baseDir}", "{baseDir}")
      .replaceAll("${this.repositoryRoot}", "{repositoryRoot}"),
    noGit: said(/\? "(Git isn't installed[^"]+)"/),
    cases: names.map((name) => ({
      name,
      folder: newProjectFolderName(name),
      icon: made.namedProjectIconSvg(name),
    })),
  });
}

function remoteUrls() {
  const hosts = [
    ..."github.com GitHub.com ssh.github.com altssh.gitlab.com ssh.bitbucket.org git.example".split(
      " ",
    ),
    ..."altssh.bitbucket.org dev.azure.com ssh.dev.azure.com vs-ssh.visualstudio.com".split(" "),
    ..."org.visualstudio.com source.tanstack.com origin.cursor.com localhost [::1] m\u00fcnchen.example".split(
      " ",
    ),
  ];
  const paths = [
    ..."a/b a/b.git A/B.GIT/ v3/Org/Pro%20ject/Re.git @own/er.git a/b/c.git a%zz/b x a//b".split(
      " ",
    ),
    "a b/c d.git",
    "a/b?x=1#y",
    "\u00c4/b(c)",
    "a#b/c",
  ];
  return [
    ...hosts.flatMap((host) =>
      paths.flatMap((path) => [
        `https://${host}/${path}`,
        `https://me:p@w@${host}:8443/${path}`,
        `ssh://git:pw@${host}:22/${path}`,
        `git@${host}:${path}`,
        `${host}:/${path}`,
      ]),
    ),
    ..."/srv/a.git ../a.git file:///srv/a.git C:\\repo\\a C:/repo/a a::b ext::ssh://u:p@h/a/b".split(
      " ",
    ),
    ..."rsync://u:p@h/a.git?q git://h/a/b.git codecommit::us-east-1://repo ssh://git@h/a h:a".split(
      " ",
    ),
    "",
    "  git@github.com:a/b  ",
  ];
}
