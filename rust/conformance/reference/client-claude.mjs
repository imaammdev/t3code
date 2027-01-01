// Like client-turns.mjs, for a Claude instance whose `binaryPath` is fake-claude.mjs.
//   REFERENCE_TOKEN=<token> WORK=<empty dir> node client-claude.mjs <repo> <base-url>

import { check, conversations, finish, waiting } from "./client-conversation.mjs";

const { conversation, provider, run } = await conversations("claudeAgent", "client-claude");
const model = "claude-sonnet-5";
check(
  "it offers a model",
  provider.models.some(({ slug }) => slug === model),
  true,
);

const plain = await conversation("claude-plain", model);
await plain.say("play tools");
await plain.see("the tools at work", plain.done(1));
await plain.say("play thinking");
plain.keep(await plain.see("the second turn finished", plain.done(2)));

const approval = await conversation("claude-approval", model, "approval-required");
await approval.say("play approval");
const asked = waiting(await approval.see("the approval it waits for", waiting));
await run("respondToThreadApproval", {
  threadId: approval.threadId,
  requestId: asked.id,
  decision: "accept",
});
approval.keep(await approval.see("the approved turn finished", approval.done(1)));

const question = await conversation("claude-question", model);
await question.say("play questions");
const open = await question.see("the questions", waiting);
const item = open.turnItems.find(({ type }) => type === "user_input_request");
await run("respondToThreadUserInput", {
  threadId: question.threadId,
  requestId: item.requestId,
  answers: Object.fromEntries(item.questions.map(({ id, options }) => [id, options[0].label])),
});
question.keep(await question.see("the answered turn finished", question.done(1)));

const stopped = await conversation("claude-stopped", model);
await stopped.say("play slow");
await stopped.see("the answer as it is written", ({ messages }) =>
  messages.some(({ role, text }) => role === "assistant" && text !== ""),
);
await run("interruptThreadTurn", { threadId: stopped.threadId });
await stopped.see("the stopped turn", ({ runs }) => runs[0].status === "interrupted");
await stopped.say("and now");
stopped.keep(await stopped.see("the turn after it", stopped.done(2)));
finish();
