// A bounded model of how a work session's submission is proven and closed.
//
// It mirrors `submit`, `advance_submission`, `return_submission` and `answer_proof` in
// src/lanes/proof.rs, and `close`/`commit_close` in src/lanes/life.rs (spec/lane-lifecycle.md,
// requirements 53-62). Check it with `bun run model` in extension/ (TLA-ts, https://tla-ts.com).
//
// Every exported action is one step under the lane's turn. `advance_submission` gives the turn
// up while the checks run, so it is two actions here: `beginCheck` and `finishCheck`; any other
// action may run between them. Splitting the rest of `advance_submission` (settle, return, close)
// into separate steps allows more interleavings than the hub does, never fewer.
//
// Left out: Discord cards and receipts, quiet mode, the objection window, hold and park, idle and
// undelivered-message checks (they only postpone a close), legacy claims, session identity, and
// what the checks themselves run. A submission's id is its position: the hub's `retain` that drops
// rendered results is a display matter and is not modelled. Bounds: 3 submissions, 1 reopen.

type Phase = "queued" | "checking" | "owner" | "ready" | "return" | "returned";
type Outcome = "fail" | "owner" | "pass";
type Closer = "none" | "proof" | "lead" | "owner";
type Submission = { id: number; run: number; phase: Phase; checks: number; resultOf: number };

const MAX_SUBMISSIONS = 3;
const MAX_RUN = 1;
// `resultOf` values that are not a submission id.
const UNSETTLED = -1;
const INTERRUPTED = -2;

/** `rec.state`; `held` and `starting` are not modelled. */
let state: "opening" | "running" | "claimed" | "rejected" | "closing" | "closed" = "opening";
/** Requested checks are fixed at open and survive reopen. */
let checksRequested = false;
/** `rec.intent`: a close intent is recorded, and nothing may change the decision after it. */
let intent = false;
/** `rec.run_id`; a reopen starts a new run. */
let run = 0;
let submissions: Submission[] = [];
/** The `proving` set plus its detached task: the id whose checks run outside the turn, or -1. */
let proving = -1;
/** Git state governs only worktree removal, outside this model. */
let closedBy: Closer = "none";

const hasCurrent = () => submissions.length > 0 && submissions[submissions.length - 1].run === run;
const lastPhase = () => submissions[submissions.length - 1].phase;
const lastId = () => submissions[submissions.length - 1].id;
const proofOpen = () => state === "claimed" && !intent && hasCurrent();

const setLast = (phase: Phase, resultOf: number, checks: number) => {
  submissions = submissions.map((s, i) =>
    i === submissions.length - 1 ? { id: s.id, run: s.run, phase, checks, resultOf } : s,
  );
};

const recordIntent = (by: Closer) => {
  intent = true;
  closedBy = by;
  state = "closing";
};

/** Choose whether the session has any requested checks. */
export const open = (checks: boolean) => {
  if (state !== "opening") return;
  checksRequested = checks;
  state = "running";
};

/** `submit`: allowed from running or rejected without a close intent. */
export const submit = () => {
  if (intent || !(state === "running" || state === "rejected")) return;
  if (submissions.length >= MAX_SUBMISSIONS) return;
  submissions = [
    ...submissions,
    { id: submissions.length, run, phase: "queued", checks: 0, resultOf: UNSETTLED },
  ];
  state = "claimed";
};

/** With no requested checks, settle under the turn without entering Checking. */
export const settleWithoutChecks = () => {
  if (checksRequested || proving !== -1 || !proofOpen() || lastPhase() !== "queued") return;
  setLast("ready", lastId(), 0);
};

/** `start_proof` and `advance_submission` up to `drop(turn)`: record Checking, then run checks. */
export const beginCheck = () => {
  if (!checksRequested || proving !== -1 || !proofOpen() || lastPhase() !== "queued") return;
  const s = submissions[submissions.length - 1];
  setLast("checking", UNSETTLED, s.checks + 1);
  proving = s.id;
};

/** `advance_submission` after the checks: retake the turn, reload, and settle only if unchanged. */
export const finishCheck = (outcome: Outcome) => {
  if (proving === -1) return;
  const id = proving;
  proving = -1;
  if (!proofOpen() || lastId() !== id) return;
  const s = submissions[submissions.length - 1];
  setLast(outcome === "fail" ? "return" : outcome === "owner" ? "owner" : "ready", id, s.checks);
};

/** The detached task ends without settling: a hub restart, or the turn or reload failing. */
export const loseTask = () => {
  if (proving === -1) return;
  proving = -1;
};

/** `advance_submission` on a Checking submission no task holds: never rerun the checks. */
export const settleInterrupted = () => {
  if (proving !== -1 || !proofOpen() || lastPhase() !== "checking") return;
  const s = submissions[submissions.length - 1];
  setLast("return", INTERRUPTED, s.checks);
};

/** `advance_submission` on Ready: close once delivery and idle gates allow it. */
export const closeOnPass = () => {
  if (!proofOpen() || lastPhase() !== "ready") return;
  recordIntent("proof");
};

/** `return_submission`: tell the session and go to rejected. */
export const returnWork = () => {
  if (!proofOpen() || lastPhase() !== "return") return;
  const s = submissions[submissions.length - 1];
  setLast("returned", s.resultOf, s.checks);
  state = "rejected";
};

/** `answer_proof`: the owner confirms or returns a submission awaiting him. */
export const answer = (finish: boolean) => {
  if (!proofOpen() || lastPhase() !== "owner") return;
  const s = submissions[submissions.length - 1];
  setLast(finish ? "ready" : "return", s.resultOf, s.checks);
};

/** `close` by the lead without the owner's word: it never overrides an unsettled proof. */
export const leadClose = (checksPass: boolean) => {
  if (intent || !(state === "running" || state === "rejected" || state === "claimed")) return;
  let pass = !checksRequested || checksPass;
  if (state === "claimed" && hasCurrent()) {
    const phase = lastPhase();
    if (phase === "ready") pass = true;
    else if (phase !== "returned") return; // Standing::Owner or Standing::Proving: refused
  }
  if (!pass) return;
  recordIntent("lead");
};

/** `close` on the owner's word: waives the requested proof. */
export const ownerClose = () => {
  if (intent || !(state === "running" || state === "rejected" || state === "claimed")) return;
  recordIntent("owner");
};

/** `finish_close`: the writer is gone. */
export const finishClose = () => {
  if (state !== "closing") return;
  state = "closed";
};

/** Reopen: a new run of the same session. */
export const reopen = () => {
  if (state !== "closed" || run >= MAX_RUN) return;
  run += 1;
  intent = false;
  closedBy = "none";
  state = "running";
};

/** A settled result comes from its own submission's checks, never from an earlier one's. */
export const resultsAreOwn = () =>
  submissions.every((s) => s.resultOf < 0 || s.resultOf === s.id);

/** Only requested checks run, at most once across restarts. */
export const checksRunOnce = () => submissions.every((s) => s.checks <= (checksRequested ? 1 : 0));

/** A close by the proof follows a pass of the current run's own submission. */
export const proofCloseIsProven = () =>
  closedBy !== "proof" ||
  (hasCurrent() && lastPhase() === "ready" &&
    submissions[submissions.length - 1].resultOf === lastId() &&
    submissions[submissions.length - 1].checks === (checksRequested ? 1 : 0));

/** A claimed lane has a submission of its current run. */
export const claimedHasSubmission = () => state !== "claimed" || hasCurrent();
