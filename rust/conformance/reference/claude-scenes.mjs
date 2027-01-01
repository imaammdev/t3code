// The scenes fake-claude.mjs plays. A message holding "play <name>" picks one; any other message
// gets the plain one. What it says of the account, models and settings is here as well.

const efforts = ["low", "medium", "high", "xhigh", "max"];
export const MODELS = [
  {
    value: "default",
    resolvedModel: "claude-sonnet-5",
    displayName: "Default (recommended)",
    description: "The default",
    supportsEffort: true,
    supportedEffortLevels: efforts,
  },
  {
    value: "haiku",
    resolvedModel: "claude-haiku-4-5-20251001",
    displayName: "Haiku",
    description: "The quick one",
  },
  {
    value: "claude-made-up-9",
    resolvedModel: "claude-made-up-9",
    displayName: "Made up 9",
    description: "One the catalog does not know",
    supportsEffort: true,
    supportedEffortLevels: ["low", "high"],
  },
];
export const COMMANDS = [
  { name: "review", description: "Review the changes", argumentHint: "[what]" },
  { name: "compact", description: "Compact the conversation", argumentHint: "" },
  { name: "review", description: "The same one again", argumentHint: "" },
];
export const ACCOUNTS = {
  subscription: {
    email: "someone@example.invalid",
    subscriptionType: "Claude Max Subscription",
    tokenSource: "claude.ai",
    apiProvider: "firstParty",
  },
  key: { apiKeySource: "ANTHROPIC_API_KEY", tokenSource: "none", apiProvider: "firstParty" },
  out: { tokenSource: "none", apiProvider: "firstParty" },
};
export const USAGE = {
  subscription: {
    session: null,
    subscription_type: "max",
    rate_limits_available: true,
    rate_limits: {
      five_hour: { utilization: 12, resets_at: "2030-01-01T00:00:00.000Z" },
      seven_day: { utilization: 40, resets_at: "2030-01-05T00:00:00.000Z" },
    },
  },
  none: { session: null, subscription_type: null, rate_limits_available: false, rate_limits: null },
};
export const SETTINGS = { effective: {}, sources: [] };

const ANSWER = "Here is the answer.\n\nIt has two paragraphs, and it ends here.";
const may = (name, input, id, more = {}) => ({
  subtype: "can_use_tool",
  tool_name: name,
  input,
  tool_use_id: id,
  ...more,
});
const bash = async (turn, id, command, output, more = {}) => {
  const input = { command, description: "Runs it" };
  turn.call(id, "Bash", input);
  const answer = more.asks ? await turn.ask(may("Bash", input, id, more.asks)) : undefined;
  if (turn.isInterrupted()) return answer;
  if (answer?.behavior === "deny")
    turn.result(id, answer.message, { isError: true, details: `Error: ${answer.message}` });
  else
    turn.result(id, output, {
      isError: more.isError,
      details: { stdout: output, stderr: "", interrupted: false, isImage: false },
    });
  return answer;
};
const QUESTIONS = [
  {
    question: "Which colour?",
    header: "Colour",
    multiSelect: false,
    options: [
      { label: "Red", description: "Like a brick" },
      { label: "Blue", description: "Like the sea" },
    ],
  },
  {
    question: "Which sizes?",
    header: "Sizes",
    multiSelect: true,
    options: [
      { label: "Small", description: "One hand" },
      { label: "Large", description: "Two hands" },
    ],
  },
];

export const SCENES = {
  plain: (turn) => {
    turn.say(ANSWER);
    turn.end({ result: ANSWER });
  },
  forget: (turn) => {
    turn.say(ANSWER);
    turn.end({ result: ANSWER });
    turn.forget();
  },
  thinking: (turn) => {
    turn.say("Done thinking.", { thinking: "First this, then that, and then the rest of it." });
    turn.end({ result: "Done thinking." });
  },
  unstreamed: (turn) => {
    turn.assistant(`${turn.tool("whole")}_message`, [{ type: "text", text: "All at once." }]);
    turn.end({ result: "All at once." });
  },
  "only a result": (turn) => turn.end({ result: "Said at the end." }),
  tools: async (turn) => {
    turn.say("I will look around.");
    await bash(turn, turn.tool("ls"), "ls", "a.txt");
    await bash(turn, turn.tool("bad"), "false", "Exit code 1\nno luck", { isError: true });
    turn.call(turn.tool("read"), "Read", { file_path: `${process.cwd()}/a.txt` });
    turn.result(turn.tool("read"), "1\ta");
    turn.call(turn.tool("edit"), "Edit", {
      file_path: `${process.cwd()}/a.txt`,
      old_string: "a",
      new_string: "b",
    });
    turn.result(turn.tool("edit"), "The file was updated.", {
      details: {
        filePath: `${process.cwd()}/a.txt`,
        oldString: "a",
        newString: "b",
        structuredPatch: [
          { oldStart: 1, oldLines: 1, newStart: 1, newLines: 1, lines: ["-a", "+b"] },
        ],
      },
    });
    turn.call(turn.tool("write"), "Write", { file_path: `${process.cwd()}/c.txt`, content: "c\n" });
    turn.result(turn.tool("write"), "File created.", {
      details: {
        type: "create",
        filePath: `${process.cwd()}/c.txt`,
        content: "c\n",
        structuredPatch: [],
      },
    });
    turn.call(turn.tool("grep"), "Grep", { pattern: "a", path: "." });
    turn.result(turn.tool("grep"), "a.txt:1:a");
    turn.call(turn.tool("web"), "WebSearch", { query: "weather" });
    turn.result(turn.tool("web"), 'Web search results for query: "weather"');
    turn.call(turn.tool("other"), "mcp__helper__look", { at: "this" });
    turn.result(turn.tool("other"), [{ type: "text", text: "seen" }]);
    turn.say("All looked at.");
    turn.end({ result: "All looked at." });
  },
  approval: async (turn) => {
    const answer = await bash(turn, turn.tool("ask"), "touch made", "", {
      asks: {
        title: "Claude wants to run touch made",
        description: "Runs it",
        permission_suggestions: [
          {
            type: "addRules",
            rules: [{ toolName: "Bash", ruleContent: "touch made" }],
            behavior: "allow",
            destination: "localSettings",
          },
        ],
      },
    });
    if (turn.isInterrupted()) return;
    const said = answer.behavior === "allow" ? "I ran it." : "I did not run it.";
    turn.say(said);
    turn.end({ result: said });
  },
  "file approval": async (turn) => {
    const input = { file_path: `${process.cwd()}/new.txt`, content: "new\n" };
    turn.call(turn.tool("file"), "Write", input);
    const answer = await turn.ask(may("Write", input, turn.tool("file")));
    if (turn.isInterrupted()) return;
    turn.result(turn.tool("file"), answer.behavior === "allow" ? "File created." : answer.message, {
      isError: answer.behavior !== "allow",
    });
    turn.say("That was the file.");
    turn.end({ result: "That was the file." });
  },
  questions: async (turn) => {
    turn.call(turn.tool("q"), "AskUserQuestion", { questions: QUESTIONS });
    const answer = await turn.ask(may("AskUserQuestion", { questions: QUESTIONS }, turn.tool("q")));
    if (turn.isInterrupted()) return;
    turn.result(turn.tool("q"), "The user answered.", { details: answer.updatedInput });
    turn.say("Thank you.");
    turn.end({ result: "Thank you." });
  },
  plan: async (turn) => {
    const plan = "# The plan\n\n1. Do it\n2. Check it";
    turn.say("I have a plan.");
    turn.call(turn.tool("plan"), "ExitPlanMode", { plan });
    const answer = await turn.ask(may("ExitPlanMode", { plan }, turn.tool("plan")));
    if (turn.isInterrupted()) return;
    turn.result(turn.tool("plan"), answer.message ?? "Approved.", {
      isError: answer.behavior !== "allow",
    });
    turn.end();
  },
  todos: (turn) => {
    const todo = (content, status) => ({ content, status, activeForm: `Doing ${content}` });
    const write = (id, todos) => {
      turn.call(id, "TodoWrite", { todos });
      turn.result(id, "Todos have been modified.");
    };
    write(turn.tool("t1"), [todo("one", "in_progress"), todo("two", "pending")]);
    write(turn.tool("t2"), [todo("one", "completed"), todo("two", "in_progress")]);
    write(turn.tool("t3"), [todo("one", "completed"), todo("two", "completed")]);
    turn.say("Both done.");
    turn.end({ result: "Both done." });
  },
  failure: (turn) => {
    turn.say("I start.");
    turn.end({
      subtype: "error_during_execution",
      is_error: true,
      result: undefined,
      errors: ["Something broke."],
      terminal_reason: "error",
    });
  },
  "api error": (turn) =>
    turn.end({
      is_error: true,
      result: "API Error: 529 Overloaded",
      api_error_status: 529,
      terminal_reason: "api_error",
    }),
  crash: async (turn) => {
    turn.say("I start.");
    process.stderr.write("it fell over\n");
    await turn.pause(100);
    process.exit(7);
  },
  slow: async (turn) => {
    turn.say("I am at work.");
    await turn.until(turn.isInterrupted);
  },
  "slow tool": async (turn) => {
    turn.call(turn.tool("slow"), "Bash", { command: "sleep 100" });
    await turn.until(turn.isInterrupted);
  },
  steered: async (turn) => {
    turn.say("I am at work.");
    const more = await turn.next();
    if (more === undefined) return;
    turn.echo(more);
    turn.say("I heard you.");
    turn.end({ result: "I heard you." });
  },
  subagent: (turn) => {
    const input = { description: "Look at it", prompt: "Look at a.txt", subagent_type: "Explore" };
    turn.call(turn.tool("agent"), "Agent", input);
    const task = { task_id: turn.tool("task"), tool_use_id: turn.tool("agent") };
    const usage = { total_tokens: 900, tool_uses: 1, duration_ms: 50 };
    turn.send({
      type: "system",
      subtype: "task_started",
      ...task,
      description: "Look at it",
      task_type: "local_agent",
      prompt: "Look at a.txt",
    });
    turn.call(turn.tool("inner"), "Read", { file_path: "a.txt" }, turn.tool("agent"));
    turn.result(turn.tool("inner"), "1\ta", { parent: turn.tool("agent") });
    turn.assistant(`${turn.tool("inner")}_message`, [{ type: "text", text: "It holds an a." }], {
      parent: turn.tool("agent"),
    });
    turn.send({
      type: "system",
      subtype: "task_progress",
      ...task,
      description: "Reading",
      usage,
      last_tool_name: "Read",
    });
    turn.send({
      type: "system",
      subtype: "task_notification",
      ...task,
      status: "completed",
      output_file: "",
      summary: "It holds an a.",
      usage,
    });
    turn.result(turn.tool("agent"), [{ type: "text", text: "It holds an a." }], {
      details: { status: "completed", content: [{ type: "text", text: "It holds an a." }] },
    });
    turn.say("The helper is done.");
    turn.end({ result: "The helper is done." });
  },
  compaction: async (turn) => {
    turn.say("This is getting long.");
    turn.send({ type: "system", subtype: "status", status: "compacting" });
    await turn.pause(50);
    turn.send({ type: "system", subtype: "status", status: null });
    turn.send({
      type: "system",
      subtype: "compact_boundary",
      compact_metadata: { trigger: "auto", pre_tokens: 150000, post_tokens: 9000 },
    });
    turn.say("Shorter now.");
    turn.end({ result: "Shorter now." });
  },
  retry: async (turn) => {
    turn.send({
      type: "system",
      subtype: "api_retry",
      attempt: 1,
      max_retries: 10,
      retry_delay_ms: 50,
      error_status: 529,
      error: "overloaded",
    });
    await turn.pause(50);
    turn.say("It worked at last.");
    turn.end({ result: "It worked at last." });
  },
};
