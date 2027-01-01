// Sends messages to the "Replay (dev)" provider with the clients' own code (packages/client-runtime)
// and follows the threads as a client shows them. It writes. The last line is a digest of them.
//   REFERENCE_TOKEN=<token> WORK=<empty dir> node client-turns.mjs <repo> <base-url>

import { check, conversations, finish, waiting } from "./client-conversation.mjs";

const { conversation, provider: replay, run } = await conversations("devReplay", "client-turns");
check(
  "it offers what it can play",
  ["command-output", "approval", "question"].every((slug) =>
    replay.models.some((model) => model.slug === slug),
  ),
  true,
);

const plain = await conversation("plain", "command-output");
await plain.say("first");
await plain.see("the finished turn", plain.done(1));
await plain.say("second", { modelSelection: { instanceId: "devReplay", model: "showcase" } });
const streamed = await plain.see("the answer as it is written", (thread) =>
  thread.messages.some(({ streaming, text }) => streaming && text !== ""),
);
check("it is the second turn's", streamed.runs.length, 2);
plain.keep(await plain.see("the second turn finished", plain.done(2)));

const approval = await conversation("approval", "approval", "approval-required");
await approval.say("first");
const asked = waiting(await approval.see("the approval it waits for", waiting));
await run("respondToThreadApproval", {
  threadId: approval.threadId,
  requestId: asked.id,
  decision: "accept",
});
approval.keep(await approval.see("the approved turn finished", approval.done(1)));

const question = await conversation("question", "question");
await question.say("first");
const open_ = await question.see("the question", waiting);
const item = open_.turnItems.find(({ type }) => type === "user_input_request");
const [{ id, options }] = item.questions;
await run("respondToThreadUserInput", {
  threadId: question.threadId,
  requestId: item.requestId,
  answers: { [id]: options[0].value ?? options[0].label },
});
question.keep(await question.see("the answered turn finished", question.done(1)));

const stopped = await conversation("stopped", "approval", "approval-required");
await stopped.say("first");
await stopped.see("what is to be stopped", waiting);
await stopped.say("second", { dispatchMode: "queue" });
await stopped.see("the message that waits", ({ runs }) => runs[1]?.status === "queued");
await run("interruptThreadTurn", { threadId: stopped.threadId });
stopped.keep(
  await stopped.see(
    "the stopped turn, and the other still waiting",
    ({ runs }) => runs[0].status === "interrupted" && runs[1].queueHeld === true,
  ),
);

finish();
