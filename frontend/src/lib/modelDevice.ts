/**
 * A ChatGPT or Grok device sign-in, as a state machine the settings page
 * renders.
 *
 * Both vendors print a code and a link and then wait; flyco does the same
 * thing in the page, and the waiting is a poll of
 * `GET /v1/model-accounts/oauth/{attempt_id}` every `interval_seconds`.
 * xAI's `slow_down` is part of the protocol rather than an error, so a
 * pending answer carries the interval the next poll must wait. The attempt
 * itself carries its expiry because the two vendors give device codes
 * different lifetimes.
 *
 * All of that lives here rather than in the component, so it can be
 * asserted without a timer: the component owns the `setTimeout` and the
 * fetch, and asks this module what state it is in and how long to wait.
 */

/** Where a person turns OpenAI device-code authorization on. */
export const CHATGPT_SECURITY_SETTINGS_URL = "https://chatgpt.com/#settings/Security";

/**
 * The floor on how often the page polls.
 *
 * flyco's control-plane rules forbid timer polling under two seconds, even
 * when a vendor's RFC 8628 answer states one.
 */
export const MIN_POLL_INTERVAL_SECONDS = 2;

/** What `POST .../{provider}/oauth/start` handed the page to show. */
export interface ModelAttempt {
  /** Names the attempt when polling. */
  attemptId: string;
  /** The one-time code the user types. */
  userCode: string;
  /** Where they type it. */
  verificationUrl: string;
  /** The approval URL with the code already filled in, when there is one. */
  verificationUrlComplete: string | null;
  /** How often the vendor currently says to ask. */
  intervalSeconds: number;
  /** When the device authorization stops being approvable, seconds since epoch. */
  expiresAtUnix: number;
}

/** Every state the device sign-in can be in. */
export type ModelSignIn =
  | { step: "idle" }
  | { step: "starting" }
  | { step: "waiting"; attempt: ModelAttempt }
  | { step: "linked" }
  /** The code was never approved in time; the attempt is kept so the page
   *  can say *which* code went stale rather than just "try again". */
  | { step: "expired"; attempt: ModelAttempt }
  /** OpenAI will not start a device sign-in for this account at all. */
  | { step: "blocked" }
  | { step: "failed"; error: unknown };

/** Everything that moves the sign-in from one state to the next. */
export type ModelSignInEvent =
  | { kind: "start" }
  | { kind: "started"; attempt: ModelAttempt }
  | { kind: "pending"; intervalSeconds: number }
  | { kind: "linked" }
  | { kind: "failed"; error: unknown }
  | { kind: "deadline" };

/** The state a sign-in opens in. */
export const IDLE: ModelSignIn = { step: "idle" };

/** A problem document, as far as this module needs to read one. */
interface ProblemLike {
  type?: unknown;
}

/** The `type` URI of an error, when it carries one. */
function problemType(error: unknown): string | null {
  const type = (error as ProblemLike | null)?.type;
  return typeof type === "string" ? type : null;
}

/** Whether `error` is the control plane saying this attempt is over. */
export function isAttemptExpired(error: unknown): boolean {
  return problemType(error)?.endsWith("/model-oauth-attempt-expired") ?? false;
}

/**
 * The wait a per-minute `429` asks for, in seconds.
 *
 * `rate-limited` is the request budget's short window, unlike
 * `request-budget-exhausted`, whose hours-long wait is surfaced instead of
 * slept through. The header is the instruction; without it there is no
 * honest delay to choose.
 */
export function rateLimitedWaitSeconds(error: unknown): number | null {
  if (problemType(error)?.endsWith("/rate-limited") !== true) {
    return null;
  }
  const retryAfterMs = (error as { retryAfterMs?: unknown } | null)?.retryAfterMs;
  return typeof retryAfterMs === "number" && Number.isFinite(retryAfterMs) && retryAfterMs > 0
    ? Math.max(MIN_POLL_INTERVAL_SECONDS, Math.ceil(retryAfterMs / 1000))
    : null;
}

/**
 * Whether `error` is OpenAI refusing to start a device sign-in.
 *
 * The one failure with a fix the user can apply themselves, which is why
 * the page gives it a state of its own rather than an error message.
 */
export function isDeviceAuthDisabled(error: unknown): boolean {
  return problemType(error)?.endsWith("/model-oauth-device-auth-disabled") ?? false;
}

/**
 * The next state.
 *
 * Poll results are only accepted while the page is waiting: a response that
 * arrives after the user left, or after an earlier poll already finished
 * the sign-in, must not put it back on screen.
 */
export function nextSignIn(state: ModelSignIn, event: ModelSignInEvent): ModelSignIn {
  switch (event.kind) {
    case "start":
      return { step: "starting" };
    case "started":
      return { step: "waiting", attempt: event.attempt };
    case "pending":
      if (state.step !== "waiting") {
        return state;
      }
      return {
        step: "waiting",
        attempt: { ...state.attempt, intervalSeconds: event.intervalSeconds },
      };
    case "linked":
      return state.step === "waiting" ? { step: "linked" } : state;
    case "deadline":
      return state.step === "waiting" ? { step: "expired", attempt: state.attempt } : state;
    case "failed":
      return failure(state, event.error);
  }
}

/** How a failure lands, which depends on what kind of failure it is. */
function failure(state: ModelSignIn, error: unknown): ModelSignIn {
  if (isDeviceAuthDisabled(error)) {
    return { step: "blocked" };
  }
  if (isAttemptExpired(error)) {
    return state.step === "waiting" ? { step: "expired", attempt: state.attempt } : state;
  }
  return { step: "failed", error };
}

/**
 * How long to wait before the next poll, in milliseconds, or `null` when
 * there is nothing to poll. A poll interval that outlasts the device
 * authorization is cut short at its deadline: expiring is the answer due
 * then, not one more question the vendor has already closed.
 *
 * `nowMs` is explicit rather than read inside, so the expiry edge is a pure
 * test case. `null` is what the component reads to stop its timer.
 */
export function pollDelayMs(state: ModelSignIn, nowMs: number): number | null {
  if (state.step !== "waiting") {
    return null;
  }
  if (state.attempt.expiresAtUnix * 1000 <= nowMs) {
    return null;
  }
  const raw = state.attempt.intervalSeconds;
  const seconds =
    Number.isFinite(raw) && raw >= MIN_POLL_INTERVAL_SECONDS
      ? raw
      : MIN_POLL_INTERVAL_SECONDS;
  return Math.min(seconds * 1000, state.attempt.expiresAtUnix * 1000 - nowMs);
}

/** Whether the attempt's own lifetime has already run out. */
export function isPastDeadline(state: ModelSignIn, nowMs: number): boolean {
  return state.step === "waiting" && state.attempt.expiresAtUnix * 1000 <= nowMs;
}
