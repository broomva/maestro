// Tests for owner.js toast settlement and copy (ask.dismiss vs ask.answer).
// Runs the script's own code cut between `toast:begin` and `toast:end`: `bun crates/view/assets/owner.test.js`.
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const path = process.argv[2] ?? new URL("./owner.js", import.meta.url).pathname;
const source = readFileSync(path, "utf8");
const from = source.indexOf("  // toast:begin");
const to = source.indexOf("  // toast:end");
if (from < 0 || to < 0) throw new Error(`${path}: no toast:begin and toast:end markers`);

const api = runInNewContext(
  `(() => {\n${source.slice(from, to)}\nreturn { isDismissAction, isWrittenSettled, failureToastCopy, toastInitialCopy, summarizeOutcome };\n})()`,
  {},
);

let failed = 0;
const check = (name, ok) => {
  console.log(`${ok ? "ok  " : "FAIL"}  ${name}`);
  if (!ok) failed++;
};

// 1. Dismiss settlement: woke is null, landing populated -> MUST settle immediately.
const dismissMeta = { id: "r1", verb: "ask.dismiss", title: "Rotate token?", handle: "q1" };
const dismissWrittenSettled = {
  id: "r1",
  intent: { verb: "ask.dismiss", ledger: "demo.yaml", handle: "q1", hash: "abc", option: "", note: "skip" },
  stage: "written",
  woke: null,
  delivery: "written_only",
  landing: "local only (not pushed)",
};
check(
  "dismiss receipt settles when landing is populated and woke is null",
  api.isWrittenSettled(dismissMeta, dismissWrittenSettled) === true,
);
check(
  "dismiss receipt also settles via receipt.intent.verb even if meta.verb is absent",
  api.isWrittenSettled({ id: "r1", title: "Rotate token?" }, dismissWrittenSettled) === true,
);
check(
  "dismiss receipt stays unsettled until landing is populated",
  api.isWrittenSettled(dismissMeta, { ...dismissWrittenSettled, landing: null }) === false,
);

// 2. Answer settlement still requires both woke and landing.
const answerMeta = { id: "r2", title: "Ship?", option: "yes", optionLabel: "Yes" };
const answerWrittenNoWake = {
  id: "r2",
  intent: { verb: "ask.answer", ledger: "demo.yaml", handle: "q2", hash: "def", option: "yes", note: null },
  stage: "written",
  woke: null,
  landing: "local only (not pushed)",
};
check(
  "answer receipt waits for woke before settling",
  api.isWrittenSettled(answerMeta, answerWrittenNoWake) === false,
);
check(
  "answer receipt settles once both woke and landing are populated",
  api.isWrittenSettled(answerMeta, { ...answerWrittenNoWake, woke: "told T3 thread t1" }) === true,
);

// 3. Copy: dismissal never prefixes "Answered" or uses answer failure copy.
const initDismiss = api.toastInitialCopy(dismissMeta);
check(
  "dismiss initial toast title uses Dismissing, not Answered",
  initDismiss.title.startsWith("Dismissing · ") && !initDismiss.title.includes("Answered"),
);
check(
  "dismiss initial ARIA uses Dismissing / Archiving",
  initDismiss.announce.startsWith("Dismissing ") && initDismiss.announce.includes("Archiving"),
);

const initAnswer = api.toastInitialCopy(answerMeta);
check("answer initial toast title keeps Answered prefix", initAnswer.title === "Answered · Yes");

const failDismiss = api.failureToastCopy("Rotate token?", "network error", true);
check(
  "dismiss failure copy uses Could not dismiss",
  failDismiss.title === "Could not dismiss · Rotate token?" && failDismiss.announce.startsWith("Could not dismiss ask:"),
);

const failDismissDefault = api.failureToastCopy("Rotate token?", "", true);
check("dismiss failure default message says Dismissal failed.", failDismissDefault.sub === "Dismissal failed.");

const failAnswer = api.failureToastCopy("Ship?", "", false);
check(
  "answer failure copy keeps Could not submit",
  failAnswer.title === "Could not submit · Ship?" && failAnswer.sub === "Answer submission failed.",
);

const outcome = api.summarizeOutcome(dismissWrittenSettled);
check(
  "dismiss outcome summarizes Archived · no agent woken · Saved locally",
  outcome.text === "Archived · no agent woken · Saved locally" && outcome.warn === false,
);

check(
  "owner.js passes verb: ask.dismiss in completeDismiss and uses isWrittenSettled in poll",
  source.includes('verb: "ask.dismiss"') && source.includes("const done = isWrittenSettled(meta, receipt);") && source.includes("announceToast(initCopy.announce);") && source.includes("sub.textContent = initCopy.sub;"),
);

if (failed > 0) {
  console.error(`owner.test.js: ${failed} failed`);
  process.exit(1);
}
console.log("owner toast settlement & copy: all checks passed");
