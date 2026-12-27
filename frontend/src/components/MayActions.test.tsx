import { fireEvent, render } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayActions from "./MayActions";

const SESSION = "0190e8c6-0000-7000-8000-000000000001";
const OTHER = "0190e8c6-0000-7000-8000-000000000002";

function mount(sessionId: () => string = () => SESSION) {
  return render(() => <MayActions sessionId={sessionId()} />);
}

function usageReply() {
  return {
    kind: "usage",
    report: {
      session_id: SESSION,
      api_ms: 12_000,
      wall_ms: 60_000,
      split: { api_ms: 12_000, tools_ms: 8_000, user_wait_ms: 20_000, idle_ms: 20_000 },
      total_cost: 1_250_000,
      models: [
        {
          model: "mock-model",
          requests: 4,
          prompt_tokens: 30_000,
          completion_tokens: 2_000,
          cache_read_tokens: 20_000,
          cache_write_tokens: 10_000,
          api_ms: 12_000,
          cache_misses: 1,
          cache_miss_tokens: 4_000,
          cost: 1_250_000,
          keep_warm_requests: 1,
        },
      ],
      cache_miss_causes: [{ cause: "compaction", misses: 1, missed_tokens: 4_000 }],
      recent_cache_misses: [],
    },
  };
}

function ok(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function mayCalls(session: string = SESSION): Array<{ body: unknown }> {
  return vi
    .mocked(fetch)
    .mock.calls.filter(([input]) =>
      String(input instanceof Request ? input.url : input).endsWith(`/v1/sessions/${session}/may`),
    )
    .map(([, init]) => ({ body: JSON.parse(String(init?.body ?? "null")) }));
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("MayActions", () => {
  it("posts the typed action and shows the reply privately", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(ok(usageReply()));
      }
      return base!(input, init);
    });

    const { getByRole, findByText, findAllByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Usage" }));

    expect(mayCalls()).toEqual([{ body: { action: "usage" } }]);
    // The report lands inside the panel — rows, not raw JSON.
    expect(await findByText("mock-model")).toBeInTheDocument();
    // Report and per-model each carry an API-time row.
    expect((await findAllByText("API time")).length).toBe(2);
    expect(await findByText("compaction")).toBeInTheDocument();
    expect(await findByText("1 misses")).toBeInTheDocument();
    expect(await findByText("4,000 tokens")).toBeInTheDocument();
  });

  it("sends the btw question the input collected", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(ok({ kind: "btw", answer: "fourteen files" }));
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    const input = getByRole("textbox", { name: "Side question" });
    fireEvent.input(input, { target: { value: "how many files?" } });
    fireEvent.click(getByRole("button", { name: "Ask" }));

    expect(mayCalls()).toEqual([
      { body: { action: "btw", question: "how many files?" } },
    ]);
    expect(await findByText("fourteen files")).toBeInTheDocument();
  });

  it("sends the compact focus the input collected", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({
            kind: "compact",
            compacted: true,
            messages_compacted: 12,
            messages_remaining: 3,
            summary: null,
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    const input = getByRole("textbox", { name: "Compaction focus" });
    fireEvent.input(input, { target: { value: "keep the tests" } });
    fireEvent.click(getByRole("button", { name: "Compact" }));

    expect(mayCalls()).toEqual([
      { body: { action: "compact", focus: "keep the tests" } },
    ]);
    expect(await findByText(/12 compacted, 3 kept/)).toBeInTheDocument();
  });

  it("renders the window breakdown a context action returns", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({
            kind: "context",
            usage: {
              model: "mock-model",
              window: { used_tokens: 4_200, size_tokens: 100_000 },
              auto_compact: 80_000,
              categories: [
                { name: "system", tokens: 3_000 },
                { name: "conversation", tokens: 1_200 },
              ],
            },
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Context" }));

    expect(mayCalls()).toEqual([{ body: { action: "context" } }]);
    expect(await findByText("mock-model")).toBeInTheDocument();
    expect(await findByText(/4,200 \/ 100,000 \(4%\)/)).toBeInTheDocument();
    expect(await findByText("system")).toBeInTheDocument();
  });

  it("shows the exported context's text, not just its path", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({
            kind: "context_dump",
            path: "outputs/session/context.md",
            message_count: 17,
            text: "# Assembled context\n\nthe system prompt",
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Export context" }));

    expect(mayCalls()).toEqual([{ body: { action: "context_dump" } }]);
    expect(await findByText("17")).toBeInTheDocument();
    expect(await findByText(/Assembled context/)).toBeInTheDocument();
    expect(getByRole("button", { name: "Download" })).toBeInTheDocument();
  });

  it("starts a recap and says so", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(ok({ kind: "recap", started: true }));
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Recap" }));

    expect(await findByText(/Recap started/)).toBeInTheDocument();
  });

  it("shows a refusal as the action's answer, not a failure", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({ kind: "refused", message: "the session is paused" }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Progress" }));

    expect(await findByText("the session is paused")).toBeInTheDocument();
  });

  it("says when the request itself failed", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          new Response(
            JSON.stringify({
              type: "https://flyco.dev/problems/session-daemon-offline",
              title: "Service Unavailable",
              detail: "the session's daemon is not answering",
              status: 503,
            }),
            { status: 503, headers: { "content-type": "application/problem+json" } },
          ),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Recap" }));

    expect(await findByText("the session's daemon is not answering")).toBeInTheDocument();
  });

  it("never double-submits while an answer is outstanding", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    let resolveHeld: ((r: Response) => void) | undefined;
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return new Promise<Response>((resolve) => {
          resolveHeld = resolve;
        });
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    const usage = getByRole("button", { name: "Usage" });
    fireEvent.click(usage);
    fireEvent.click(usage);
    expect(mayCalls()).toHaveLength(1);
    resolveHeld!(ok(usageReply()));
    expect(await findByText("mock-model")).toBeInTheDocument();
  });

  it("drops a held answer when the session under it changes", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    let resolveHeld: ((r: Response) => void) | undefined;
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        // The first session's request stays open until the test says.
        return new Promise<Response>((resolve) => {
          resolveHeld = resolve;
        });
      }
      if (url.endsWith(`/v1/sessions/${OTHER}/may`)) {
        return Promise.resolve(ok({ kind: "recap", started: true }));
      }
      return base!(input, init);
    });

    const [session, setSession] = createSignal(SESSION);
    const { getByRole, findByText, queryByText } = mount(session);
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Usage" }));

    // The first session's request is still outstanding; the switch
    // clears its pending mark rather than holding it.
    setSession(OTHER);
    await new Promise((r) => setTimeout(r, 0));

    // A new request against the new session — not blocked by the old
    // one, and answered into the panel.
    fireEvent.click(getByRole("button", { name: "Recap" }));
    expect(mayCalls(OTHER)).toEqual([{ body: { action: "recap" } }]);
    expect(await findByText(/Recap started/)).toBeInTheDocument();

    // The stale answer lands — and goes nowhere: it does not replace the
    // new session's reply or mark anything pending.
    resolveHeld!(ok(usageReply()));
    await new Promise((r) => setTimeout(r, 0));
    expect(await findByText(/Recap started/)).toBeInTheDocument();
    expect(queryByText("mock-model")).not.toBeInTheDocument();
  });

  it("drops a held failure when the session under it changes", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    let rejectHeld: ((e: unknown) => void) | undefined;
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return new Promise<Response>((_resolve, reject) => {
          rejectHeld = reject;
        });
      }
      if (url.endsWith(`/v1/sessions/${OTHER}/may`)) {
        return Promise.resolve(ok({ kind: "recap", started: true }));
      }
      return base!(input, init);
    });

    const [session, setSession] = createSignal(SESSION);
    const { getByRole, findByText, queryByText } = mount(session);
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Usage" }));

    setSession(OTHER);
    await new Promise((r) => setTimeout(r, 0));

    // The stale failure lands — and the new session's panel carries no
    // error and no pending mark.
    rejectHeld!(new Error("the old request failed"));
    await new Promise((r) => setTimeout(r, 0));
    expect(queryByText("the old request failed")).not.toBeInTheDocument();

    fireEvent.click(getByRole("button", { name: "Recap" }));
    expect(mayCalls(OTHER)).toEqual([{ body: { action: "recap" } }]);
    expect(await findByText(/Recap started/)).toBeInTheDocument();
  });
});
