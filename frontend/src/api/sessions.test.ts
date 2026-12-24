/**
 * The session-creation serializer: a bound model account's id rides the
 * request as `model_account_id`, and a native session carries no key at
 * all — the server reads the absent key as "native".
 */
import { describe, expect, it, vi } from "vitest";
import { requestNewSession } from "./sessions";

const BASE = {
  prompt: "do the thing",
  repos: [{ repo: "octocat/hello-world" }],
  harness: "pi" as const,
  budgetLimitDollars: 5,
};

/**
 * The request body `POST /v1/sessions` was last sent — the in-memory
 * control plane behind it answers the endpoint nothing (501), which is
 * fine here: what is checked is what went on the wire, not what came back.
 */
async function bodyOf(
  call: (input: Parameters<typeof requestNewSession>[0]) => Promise<unknown>,
  input: Parameters<typeof requestNewSession>[0],
): Promise<Record<string, unknown>> {
  let body: Record<string, unknown> = {};
  const base = vi.mocked(fetch).getMockImplementation();
  vi.mocked(fetch).mockImplementationOnce(async (_request, init) => {
    body = JSON.parse(String(init?.body));
    return new Response("{}", {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  });
  await call(input).catch(() => undefined);
  vi.mocked(fetch).mockImplementation(base!);
  return body;
}

describe("requestNewSession", () => {
  it("sends model_account_id only when the session is bound", async () => {
    const bound = await bodyOf(requestNewSession, { ...BASE, modelAccountId: "acct-1" });
    expect(bound.model_account_id).toBe("acct-1");
    expect(bound.harness).toBe("pi");

    const native = await bodyOf(requestNewSession, { ...BASE, harness: "claude_code" });
    expect("model_account_id" in native).toBe(false);
    expect(native.harness).toBe("claude_code");
  });
});
