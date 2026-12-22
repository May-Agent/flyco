import { describe, expect, it } from "vitest";
import {
  CHATGPT_SECURITY_SETTINGS_URL,
  IDLE,
  MIN_POLL_INTERVAL_SECONDS,
  type ModelAttempt,
  type ModelSignIn,
  isAttemptExpired,
  isDeviceAuthDisabled,
  isPastDeadline,
  nextSignIn,
  pollDelayMs,
  rateLimitedWaitSeconds,
} from "./modelDevice";

const ATTEMPT: ModelAttempt = {
  attemptId: "11111111-2222-4333-8444-555555555555",
  userCode: "XAI-8QK2",
  verificationUrl: "https://accounts.x.ai/oauth2/device",
  verificationUrlComplete: "https://accounts.x.ai/oauth2/device?user_code=XAI-8QK2",
  intervalSeconds: 5,
  expiresAtUnix: 2_000,
};

/** A problem document as the API answers with one. */
function problem(slug: string): { type: string; title: string; status: number; detail: string } {
  return {
    type: `https://flyco.dev/problems/${slug}`,
    title: "Conflict",
    status: 409,
    detail: `see ${CHATGPT_SECURITY_SETTINGS_URL}`,
  };
}

/** The state a sign-in is in once the vendor has issued a code. */
function waiting(): ModelSignIn {
  return nextSignIn(nextSignIn(IDLE, { kind: "start" }), {
    kind: "started",
    attempt: ATTEMPT,
  });
}

describe("nextSignIn", () => {
  it("walks from idle to a code the user can type", () => {
    expect(nextSignIn(IDLE, { kind: "start" })).toEqual({ step: "starting" });
    expect(waiting()).toEqual({ step: "waiting", attempt: ATTEMPT });
  });

  it("updates the interval while nobody has approved the code", () => {
    expect(nextSignIn(waiting(), { kind: "pending", intervalSeconds: 10 })).toEqual({
      step: "waiting",
      attempt: { ...ATTEMPT, intervalSeconds: 10 },
    });
  });

  it("links the account when a poll finds the code approved", () => {
    expect(nextSignIn(waiting(), { kind: "linked" })).toEqual({ step: "linked" });
  });

  it("expires at the device authorization's own deadline", () => {
    expect(nextSignIn(waiting(), { kind: "deadline" })).toEqual({
      step: "expired",
      attempt: ATTEMPT,
    });
    expect(nextSignIn(IDLE, { kind: "deadline" })).toBe(IDLE);
  });

  it("keeps the stale code when the attempt expires, so the page can name it", () => {
    expect(
      nextSignIn(waiting(), { kind: "failed", error: problem("model-oauth-attempt-expired") }),
    ).toEqual({ step: "expired", attempt: ATTEMPT });
  });

  it("gives a switched-off OpenAI device flow a state of its own", () => {
    expect(
      nextSignIn(
        { step: "starting" },
        { kind: "failed", error: problem("model-oauth-device-auth-disabled") },
      ),
    ).toEqual({ step: "blocked" });
  });

  it("keeps any other failure as itself, so the page can show what it was", () => {
    const error = new Error("the network went away");
    expect(nextSignIn(waiting(), { kind: "failed", error })).toEqual({ step: "failed", error });
  });

  it("ignores a poll that lands after the sign-in closed", () => {
    expect(nextSignIn(IDLE, { kind: "linked" })).toBe(IDLE);
    const linked = nextSignIn(waiting(), { kind: "linked" });
    expect(nextSignIn(linked, { kind: "linked" })).toBe(linked);
    expect(nextSignIn(IDLE, { kind: "pending", intervalSeconds: 10 })).toBe(IDLE);
  });

});

describe("pollDelayMs", () => {
  it("obeys the interval the vendor stated", () => {
    expect(pollDelayMs(waiting(), 1_000_000)).toBe(5000);
  });

  it("never polls faster than the floor, whatever the server said", () => {
    expect(MIN_POLL_INTERVAL_SECONDS).toBeGreaterThanOrEqual(2);
    for (const intervalSeconds of [0, -5, 1, Number.NaN, Number.POSITIVE_INFINITY]) {
      const impatient = nextSignIn(IDLE, {
        kind: "started",
        attempt: { ...ATTEMPT, intervalSeconds },
      });
      expect(pollDelayMs(impatient, 1_000_000)).toBe(MIN_POLL_INTERVAL_SECONDS * 1000);
    }
  });

  it("cuts a longer poll interval short at the authorization's deadline", () => {
    expect(pollDelayMs(waiting(), 1_997_000)).toBe(3000);
  });

  it("stops the timer once the device authorization has expired", () => {
    expect(isPastDeadline(waiting(), 2_000_000)).toBe(true);
    expect(pollDelayMs(waiting(), 2_000_000)).toBeNull();
    expect(isPastDeadline(waiting(), 1_999_999)).toBe(false);
  });

  it("stops the timer once there is nothing left to poll", () => {
    for (const state of [
      IDLE,
      { step: "starting" } as const,
      { step: "linked" } as const,
      { step: "blocked" } as const,
      { step: "expired", attempt: ATTEMPT } as const,
      { step: "failed", error: new Error("nope") } as const,
    ]) {
      expect(pollDelayMs(state, 1_000_000)).toBeNull();
    }
  });
});

describe("rateLimitedWaitSeconds", () => {
  const rateLimited = (retryAfterMs: number | undefined) => ({
    type: "https://flyco.dev/problems/rate-limited",
    retryAfterMs,
  });

  it("reads the server's Retry-After as the next wait, never below the floor", () => {
    expect(rateLimitedWaitSeconds(rateLimited(30_000))).toBe(30);
    expect(rateLimitedWaitSeconds(rateLimited(1_500))).toBe(2);
    expect(rateLimitedWaitSeconds(rateLimited(500))).toBe(MIN_POLL_INTERVAL_SECONDS);
  });

  it("is absent for budget exhaustion, other failures, or a missing header", () => {
    expect(rateLimitedWaitSeconds(problem("request-budget-exhausted"))).toBeNull();
    expect(rateLimitedWaitSeconds(problem("model-oauth-rejected"))).toBeNull();
    expect(rateLimitedWaitSeconds(rateLimited(undefined))).toBeNull();
    expect(rateLimitedWaitSeconds(new Error("offline"))).toBeNull();
  });
});

describe("classifying a failure", () => {
  it("reads the problem type rather than the message", () => {
    expect(isDeviceAuthDisabled(problem("model-oauth-device-auth-disabled"))).toBe(true);
    expect(isDeviceAuthDisabled(problem("model-oauth-rejected"))).toBe(false);
    expect(isAttemptExpired(problem("model-oauth-attempt-expired"))).toBe(true);
    expect(isAttemptExpired(problem("model-oauth-device-auth-disabled"))).toBe(false);
  });

  it("treats anything that is not a problem document as neither", () => {
    for (const error of [null, undefined, new Error("offline"), "model-oauth-rejected", {}]) {
      expect(isDeviceAuthDisabled(error)).toBe(false);
      expect(isAttemptExpired(error)).toBe(false);
    }
  });
});
