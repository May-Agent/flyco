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

describe("requestNewSession with a May resume", () => {
  const DETAIL = {
    id: "57b973e2-d7ac-4a42-b174-5a9263145222",
    title: "Resumed May session",
    machine_origin: "user",
    harness: "may",
    repos: [{ slug: "octocat/hello-world", branch: "main", dir: "hello-world", added_by: "user" }],
    state: "provisioning",
    activity: "idle",
    created_at_unix: 1,
    last_active_unix: 1,
    model: { model: "gpt-5.6-terra" },
    model_account_id: "7531114e-e46e-40c8-a1ee-f25572d5f370",
    permission_mode: "default",
    computer_use: true,
    budget: { limit: 5000000, spent: 0, remaining: 5000000, stage: "ok" },
    failure: null,
  };

  const INPUT = {
    prompt: "",
    repos: [{ repo: "octocat/hello-world" }],
    harness: "may" as const,
    modelAccountId: "7531114e-e46e-40c8-a1ee-f25572d5f370",
    budgetLimitDollars: 5,
    mayResume: {
      sourceId: "old-session",
      transcript: new Blob(['{"type":"history"}\n'], { type: "application/x-ndjson" }),
    },
  };

  it("creates with the source then completes the handoff manifest", async () => {
    const calls: { method: string; path: string; body: unknown }[] = [];
    vi.mocked(fetch).mockImplementation(async (request, init) => {
      const path = new URL(String(request)).pathname;
      calls.push({ method: init?.method ?? "GET", path, body: init?.body });
      if (path === "/v1/sessions") {
        return new Response(JSON.stringify(DETAIL), {
          status: 201,
          headers: { "content-type": "application/json" },
        });
      }
      return new Response(null, { status: 204 });
    });

    const created = await requestNewSession(INPUT);

    // Four calls: create, the empty patch, the dump, the manifest.
    expect(calls.map(({ method, path }) => `${method} ${path}`)).toEqual([
      "POST /v1/sessions",
      `PUT /v1/sessions/${DETAIL.id}/handoff/patch`,
      `PUT /v1/sessions/${DETAIL.id}/handoff/transcript`,
      `POST /v1/sessions/${DETAIL.id}/handoff/complete`,
    ]);
    // The objects that went on the wire are real Blobs — an empty patch
    // and the dump itself.
    expect(calls[1]!.body).toBeInstanceOf(Blob);
    expect((calls[1]!.body as Blob).size).toBe(0);
    expect(calls[2]!.body).toBeInstanceOf(Blob);
    const putBytes = new Uint8Array(
      await new Promise<ArrayBuffer>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result as ArrayBuffer);
        reader.onerror = () => reject(reader.error);
        reader.readAsArrayBuffer(calls[2]!.body as Blob);
      }),
    );
    const transcriptBytes = new Uint8Array(
      await new Promise<ArrayBuffer>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result as ArrayBuffer);
        reader.onerror = () => reject(reader.error);
        reader.readAsArrayBuffer(INPUT.mayResume.transcript);
      }),
    );
    expect(putBytes).toEqual(transcriptBytes);
    const create = JSON.parse(String(calls[0]!.body)) as Record<string, unknown>;
    expect(create["harness"]).toBe("may");
    expect(create["prompt"]).toBe("");
    expect(create["model_account_id"]).toBe(INPUT.modelAccountId);
    const source = create["source"] as Record<string, unknown>;
    expect(source["kind"]).toBe("local_handoff");
    expect(source["harness"]).toBe("may");
    expect(source["session_id"]).toBe("old-session");
    // No local metadata rides the source — no cwd, no base commit.
    expect(source["base_commit"]).toBe("");
    expect(source["local_workdir"]).toBe("");
    const manifest = JSON.parse(String(calls[3]!.body)) as Record<string, unknown>;
    expect(manifest["patch_bytes"]).toBe(0);
    expect(manifest["transcript_bytes"]).toBe(transcriptBytes.length);
    const digest = await crypto.subtle.digest("SHA-256", transcriptBytes as BufferSource);
    const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
    expect(manifest["transcript_sha256"]).toBe(hex);
    expect(created.id).toBe(DETAIL.id);
  });

  it("refuses the wrong shapes before any request", async () => {
    await expect(
      requestNewSession({ ...INPUT, harness: "claude_code" }),
    ).rejects.toThrow(/`may` harness/);
    const { modelAccountId: _dropped, ...unbound } = INPUT;
    await expect(requestNewSession(unbound)).rejects.toThrow(/model account/);
    await expect(requestNewSession({ ...INPUT, prompt: "not empty" })).rejects.toThrow(
      /no prompt/,
    );
    expect(vi.mocked(fetch).mock.calls).toHaveLength(0);
  });

  it("archives a refused PUT, and a 429 spends nothing further", async () => {
    const calls: string[] = [];
    vi.mocked(fetch).mockImplementation(async (request) => {
      const path = new URL(String(request)).pathname;
      calls.push(path);
      if (path === "/v1/sessions") {
        return new Response(JSON.stringify(DETAIL), {
          status: 201,
          headers: { "content-type": "application/json" },
        });
      }
      if (path.endsWith("/handoff/transcript")) {
        return new Response(
          JSON.stringify({ type: "about:blank#bad", title: "nope", status: 400, detail: "refused" }),
          { status: 400, headers: { "content-type": "application/problem+json" } },
        );
      }
      return new Response(null, { status: 204 });
    });
    await expect(requestNewSession(INPUT)).rejects.toThrow();
    expect(calls.some((path) => path.endsWith("/archive"))).toBe(true);
    expect(calls.some((path) => path.endsWith("/handoff/complete"))).toBe(false);

    // A 429 on the same PUT issues no cleanup request at all.
    calls.length = 0;
    vi.mocked(fetch).mockImplementation(async (request) => {
      const path = new URL(String(request)).pathname;
      calls.push(path);
      if (path === "/v1/sessions") {
        return new Response(JSON.stringify(DETAIL), {
          status: 201,
          headers: { "content-type": "application/json" },
        });
      }
      if (path.endsWith("/handoff/transcript")) {
        return new Response(
          JSON.stringify({
            type: "about:blank#budget",
            title: "wait",
            status: 429,
            detail: "slow down",
          }),
          {
            status: 429,
            headers: { "content-type": "application/problem+json", "retry-after": "30" },
          },
        );
      }
      return new Response(null, { status: 204 });
    });
    await expect(requestNewSession(INPUT)).rejects.toThrow();
    expect(calls).toEqual([
      "/v1/sessions",
      `/v1/sessions/${DETAIL.id}/handoff/patch`,
      `/v1/sessions/${DETAIL.id}/handoff/transcript`,
    ]);
  });

  it("never archives a session whose complete failed", async () => {
    const calls: string[] = [];
    vi.mocked(fetch).mockImplementation(async (request) => {
      const path = new URL(String(request)).pathname;
      calls.push(path);
      if (path === "/v1/sessions") {
        return new Response(JSON.stringify(DETAIL), {
          status: 201,
          headers: { "content-type": "application/json" },
        });
      }
      if (path.endsWith("/handoff/complete")) {
        return new Response(
          JSON.stringify({
            type: "about:blank#boom",
            title: "Internal",
            status: 500,
            detail: "maybe landed",
          }),
          { status: 500, headers: { "content-type": "application/problem+json" } },
        );
      }
      return new Response(null, { status: 204 });
    });
    await expect(requestNewSession(INPUT)).rejects.toThrow();
    expect(calls).toEqual([
      "/v1/sessions",
      `/v1/sessions/${DETAIL.id}/handoff/patch`,
      `/v1/sessions/${DETAIL.id}/handoff/transcript`,
      `/v1/sessions/${DETAIL.id}/handoff/complete`,
    ]);
    expect(calls.some((path) => path.endsWith("/archive"))).toBe(false);
  });
});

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
