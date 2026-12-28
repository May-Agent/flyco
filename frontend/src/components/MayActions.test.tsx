import { fireEvent, render, waitFor } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayActions from "./MayActions";
import type { MayModes } from "../api/client";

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

function modesReply() {
  return {
    kind: "modes",
    state: {
      plan: "disabled",
      execution: { mode: "standard" },
      truman: null,
      memory_off: false,
      yolo: false,
      fusion_active_agent: null,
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

function queueReply(content: string, target: string) {
  return {
    kind: "queue",
    entries: [
      {
        target,
        mode: "queue",
        content,
        attachments: [],
        state: "pending",
        created_at: "2026-03-08T12:00:00Z",
      },
    ],
  };
}

describe("MayActions", () => {
  it("clears the queue view's rows on a session switch's failed read", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(ok(queueReply("the old session's row", "t-old")));
      }
      if (url.endsWith(`/v1/sessions/${OTHER}/may`)) {
        return Promise.resolve(ok({ kind: "refused", message: "the daemon is offline" }));
      }
      return base!(input, init);
    });

    const [sessionId, setSessionId] = createSignal(SESSION);
    const { getByRole, findByText, queryByText } = mount(() => sessionId());
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Queue" }));
    expect(await findByText("the old session's row")).toBeInTheDocument();

    // The switch drops the view to the menu inside the still-open
    // popover — a Queue read on the new session fails, and the old
    // session's row must not be left showing.
    setSessionId(OTHER);
    fireEvent.click(getByRole("button", { name: "Queue" }));
    await findByText(/the daemon is offline/);
    expect(queryByText("the old session's row")).toBeNull();
  });

  it("pages history older on the cursor, and the pause holds refreshes", async () => {
    const calls: unknown[] = [];
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        calls.push(JSON.parse(String(init?.body ?? "null")));
        return Promise.resolve(
          ok({
            kind: "history",
            entries: [
              { kind: "user", id: "40", text: "earlier 中文 日本語 한국어", attachments: [] },
            ],
            before: "40",
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByText } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    expect(await findByText(/earlier 中文 日本語 한국어/)).toBeInTheDocument();
    // The open's read clears before the page asks — a pending request
    // holds the button.
    await waitFor(() =>
      expect(getByRole("button", { name: "Older" })).not.toBeDisabled(),
    );
    fireEvent.click(getByRole("button", { name: "Older" }));
    await waitFor(() =>
      expect(calls).toContainEqual({ action: "history", before: "40" }),
    );
  });

  it("archives and reopens through the native confirm, bound to the view's revision", async () => {
    const calls: unknown[] = [];
    let archived = false;
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null")) as {
          action: string;
          archived?: boolean;
        };
        calls.push(body);
        if (body.action === "set_archived") {
          archived = body.archived ?? false;
        }
        return Promise.resolve(
          ok({
            kind: "history",
            entries: [
              { kind: "user", id: "40", text: "earlier 中文 日本語 한국어", attachments: [] },
            ],
            before: null,
            archived,
            revision: archived ? "r-archived" : "r-live",
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByRole, queryByRole } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    const archive = await findByRole("button", { name: "Archive" });
    await waitFor(() => expect(archive).not.toBeDisabled());

    // First click arms — the confirm names the side effect.
    fireEvent.click(archive);
    expect(await findByRole("button", { name: "Archive May session and unpin?" })).toBeTruthy();

    // Second click fires the session's own route — signed with the
    // revision this view was read under.
    fireEvent.click(getByRole("button", { name: "Archive May session and unpin?" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        action: "set_archived",
        archived: true,
        revision: "r-live",
      }),
    );
    // The reply IS the fresh view — the flag reads back, the button
    // relabels.
    const reopen = await findByRole("button", { name: "Reopen" });
    await waitFor(() => expect(reopen).not.toBeDisabled());
    fireEvent.click(reopen);
    expect(await findByRole("button", { name: "Reopen May session?" })).toBeTruthy();
    fireEvent.click(getByRole("button", { name: "Reopen May session?" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        action: "set_archived",
        archived: false,
        revision: "r-archived",
      }),
    );
    expect(queryByRole("button", { name: "Archive May session and unpin?" })).toBeNull();
  });

  it("an older page under another revision is rejected", async () => {
    const calls: unknown[] = [];
    let pages = 0;
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null")) as { action: string };
        calls.push(body);
        pages += 1;
        return Promise.resolve(
          ok({
            kind: "history",
            entries: [
              {
                kind: "user",
                id: pages === 1 ? "40" : "39",
                text: pages === 1 ? "newest" : "a stale older page",
                attachments: [],
              },
            ],
            before: pages === 1 ? "40" : "39",
            archived: false,
            revision: pages === 1 ? "r1" : "r-moved",
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByRole, findByText, queryByText, queryByRole } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    expect(await findByText("newest")).toBeInTheDocument();
    const older = await findByRole("button", { name: "Older" });
    await waitFor(() => expect(older).not.toBeDisabled());
    fireEvent.click(older);
    // The older page echoes a moved revision — its rows stay out AND
    // its state is not adopted: no paging, no archive, no automatic
    // refresh until an explicit latest read.
    expect(await findByText(/the history changed — refresh/)).toBeInTheDocument();
    expect(queryByText("a stale older page")).toBeNull();
    expect(queryByRole("button", { name: "Older" })).toBeNull();
    expect(queryByRole("button", { name: "Archive" })).toBeNull();
    const callsAfterReject = calls.length;
    // Nothing new fires until the user asks for the latest read.
    const refresh = getByRole("button", { name: "Refresh" });
    await waitFor(() => expect(refresh).not.toBeDisabled());
    fireEvent.click(refresh);
    await waitFor(() => expect(calls.length).toBeGreaterThan(callsAfterReject));
  });

  it("the archive confirm cancels, and a failed request disarms it", async () => {
    const calls: Array<{ action: string; archived?: boolean; revision?: string }> = [];
    let fail = false;
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null")) as {
          action: string;
          archived?: boolean;
        };
        calls.push(body);
        if (body.action === "set_archived") {
          return fail
            ? Promise.reject(new Error("the daemon never wrote"))
            : Promise.resolve(
                ok({
                  kind: "history",
                  entries: [],
                  before: null,
                  archived: body.archived,
                  revision: "r-after",
                }),
              );
        }
        return Promise.resolve(
          ok({
            kind: "history",
            entries: [],
            before: null,
            archived: false,
            revision: "r1",
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, findByRole, findByText, queryByRole } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    const archive = await findByRole("button", { name: "Archive" });
    await waitFor(() => expect(archive).not.toBeDisabled());

    // Arm, then Cancel — the arm dies, nothing was ever fired.
    fireEvent.click(archive);
    fireEvent.click(await findByRole("button", { name: "Cancel" }));
    expect(queryByRole("button", { name: "Archive May session and unpin?" })).toBeNull();
    expect(calls.filter((body) => body.action === "set_archived")).toEqual([]);

    // Arm and fire — a failed request disarms the confirm.
    fail = true;
    fireEvent.click(getByRole("button", { name: "Archive" }));
    fireEvent.click(await findByRole("button", { name: "Archive May session and unpin?" }));
    expect(await findByText(/the daemon never wrote/)).toBeInTheDocument();
    expect(queryByRole("button", { name: "Archive May session and unpin?" })).toBeNull();
    expect(calls.filter((body) => body.action === "set_archived")).toEqual([
      { action: "set_archived", archived: true, revision: "r1" },
    ]);
  });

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
              agents: [{ name: "sidekick", tokens: 1_500 }],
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
    // Companion roles break out with their own tokens — never folded
    // away inside "agents" the user cannot see.
    expect(await findByText("sidekick")).toBeInTheDocument();
    expect(await findByText("1,500")).toBeInTheDocument();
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

  it("shows a refusal as the panel's error, visible on either view", async () => {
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

    // A refusal from the modes view must not vanish behind the missing
    // reply card — same error, other view.
    fireEvent.click(getByRole("button", { name: "Modes" }));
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

  it("shows the modes readback and drives plan, fusion and truman", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(ok(modesReply()));
      }
      return base!(input, init);
    });

    const models = [
      { id: "gpt-a", label: "A", description: "", is_default: true, efforts: ["high"], default_effort: null },
      { id: "gpt-b", label: "B", description: "", is_default: false, efforts: [], default_effort: null },
    ];
    const { getByRole, findByRole, findByText, findAllByText } = render(() => (
      <MayActions sessionId={SESSION} models={models} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));

    // Modes fetches the readback and shows it as labeled rows.
    fireEvent.click(getByRole("button", { name: "Modes" }));
    expect(mayCalls()).toEqual([{ body: { action: "modes" } }]);
    expect(await findByText("disabled")).toBeInTheDocument();
    expect((await findAllByText("standard")).length).toBeGreaterThan(0);

    const flush = () => new Promise((r) => setTimeout(r, 0));

    // Plan — the verb carries the wire state.
    fireEvent.click(getByRole("button", { name: "Draft" }));
    expect(mayCalls().at(-1)).toEqual({ body: { action: "set_plan", plan: "draft" } });
    await flush();

    // Fusion — the picker model is flyco-qualified on the wire.
    fireEvent.change(getByRole("combobox", { name: "Fusion sidekick model" }), {
      target: { value: "gpt-b" },
    });
    fireEvent.click(getByRole("button", { name: "Fuse" }));
    expect(mayCalls().at(-1)).toEqual({
      body: {
        action: "set_execution",
        execution: { mode: "fusion", sidekickModel: "flyco::gpt-b" },
      },
    });
    await flush();

    // Truman — premise, qualified model, optional effort.
    fireEvent.input(getByRole("textbox", { name: "Truman premise" }), {
      target: { value: "play the sceptic" },
    });
    fireEvent.change(getByRole("combobox", { name: "Truman model" }), {
      target: { value: "flyco::gpt-a" },
    });
    fireEvent.change(getByRole("combobox", { name: "Truman effort" }), {
      target: { value: "high" },
    });
    // Enabling Truman confirms first — it turns memory off for the
    // session, so one click only arms.
    fireEvent.click(getByRole("button", { name: "Enable Truman" }));
    expect(mayCalls().length).toBe(3);
    fireEvent.click(
      await findByRole("button", {
        name: "Enable Truman and turn memory off for this session?",
      }),
    );
    expect(mayCalls().at(-1)).toEqual({
      body: {
        action: "set_truman",
        truman: { prompt: "play the sceptic", model: "flyco::gpt-a", effort: "high" },
      },
    });
  });

  it("confirms before disabling memory and declines to offer unattended approvals", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(ok(modesReply()));
      }
      return base!(input, init);
    });

    const { getByRole, findByRole } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Modes" }));
    const memoryButton = await findByRole("button", { name: "Turn memory off" });
    await waitFor(() => expect(memoryButton).not.toBeDisabled());

    const flush = () => new Promise((r) => setTimeout(r, 0));

    // First click arms, second runs — nothing fires on one click.
    fireEvent.click(getByRole("button", { name: "Turn memory off" }));
    expect(mayCalls().length).toBe(1);
    fireEvent.click(await findByRole("button", { name: "Confirm Turn memory off?" }));
    expect(mayCalls().at(-1)).toEqual({ body: { action: "disable_memory" } });
    await flush();

    // Enabling unattended approvals is flyco's boundary, not a control:
    // the panel names the policy and offers nothing to click.
    const policy = await findByRole("button", {
      name: "Unattended approvals: managed by Flyco policy",
    });
    expect(policy).toBeDisabled();
    fireEvent.click(policy);
    expect(mayCalls().length).toBe(2);
  });

  it("a relay snapshot supersedes a modes readback in flight", async () => {
    // The room's relay is the newest truth there is: a snapshot that
    // lands while a `modes` reply is still in flight wins, and the late
    // reply cannot roll the panel back to what it asked about.
    const base = vi.mocked(fetch).getMockImplementation();
    let resolveReply: ((reply: Response) => void) | undefined;
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return new Promise<Response>((resolve) => {
          resolveReply = resolve;
        });
      }
      return base!(input, init);
    });

    const [modesProp, setModesProp] = createSignal<MayModes>({
      plan: "disabled",
      execution: { mode: "standard" },
      truman: null,
      memory_off: false,
      yolo: false,
      fusion_active_agent: null,
    });
    const { getByRole, findByText, queryByText } = render(() => (
      <MayActions sessionId={SESSION} modes={modesProp()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Modes" }));
    expect(await findByText("disabled")).toBeInTheDocument();

    // Relay answers first: the live modes it carries supersede whatever
    // the in-flight readback still holds.
    setModesProp({
      plan: "draft",
      execution: { mode: "orchestrator" },
      truman: null,
      memory_off: false,
      yolo: false,
      fusion_active_agent: null,
    });
    resolveReply?.(
      ok({
        kind: "modes",
        state: {
          plan: "disabled",
          execution: { mode: "standard" },
          truman: null,
          memory_off: false,
          yolo: false,
          fusion_active_agent: null,
        },
      }),
    );
    await waitFor(() => expect(queryByText("draft")).toBeInTheDocument());
    expect(await findByText("orchestrator")).toBeInTheDocument();
    // Two superseded sources — the prop that started the view and the
    // reply that landed after the relay — are both gone.
    expect(queryByText("standard")).not.toBeInTheDocument();
  });

  it("a prompt-only Truman edit keeps the effort it runs under", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({
            kind: "modes",
            state: {
              plan: "disabled",
              execution: { mode: "standard" },
              truman: {
                prompt: "be the sceptic",
                model: "flyco::gpt-a",
                effort: "high",
              },
              memory_off: true,
              yolo: false,
              fusion_active_agent: null,
            },
          }),
        );
      }
      return base!(input, init);
    });

    const models = [
      {
        id: "gpt-a",
        label: "A",
        description: "",
        is_default: true,
        efforts: ["high"],
        default_effort: null,
      },
    ];
    const { getByRole, findByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} models={models} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Modes" }));
    await findByText("be the sceptic");

    // Change only the premise — a running Truman keeps model and effort.
    // The controls un-disable when the readback's request finishes.
    const input = getByRole("textbox", { name: "Truman premise" }) as HTMLInputElement;
    await waitFor(() => expect(input).not.toBeDisabled());
    fireEvent.input(input, {
      target: { value: "argue both sides" },
    });
    const set = await findByRole("button", { name: "Set" });
    await waitFor(() => expect(set).not.toBeDisabled());
    fireEvent.click(set);
    expect(mayCalls().at(-1)).toEqual({
      body: {
        action: "set_truman",
        truman: {
          prompt: "argue both sides",
          model: "flyco::gpt-a",
          effort: "high",
        },
      },
    });
  });

  it("a Truman model switch drops an effort the new model does not take", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({
            kind: "modes",
            state: {
              plan: "disabled",
              execution: { mode: "standard" },
              truman: {
                prompt: "be the sceptic",
                model: "flyco::gpt-a",
                effort: "ultra",
              },
              memory_off: true,
              yolo: false,
              fusion_active_agent: null,
            },
          }),
        );
      }
      return base!(input, init);
    });

    const models = [
      {
        id: "gpt-a",
        label: "A",
        description: "",
        is_default: true,
        efforts: ["ultra"],
        default_effort: null,
      },
      {
        id: "gpt-b",
        label: "B",
        description: "",
        is_default: false,
        efforts: ["low"],
        default_effort: null,
      },
    ];
    const { getByRole, findByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} models={models} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Modes" }));
    await findByText("be the sceptic");

    const model = getByRole("combobox", { name: "Truman model" });
    await waitFor(() => expect(model).not.toBeDisabled());
    fireEvent.change(model, { target: { value: "flyco::gpt-b" } });
    const set = await findByRole("button", { name: "Set" });
    await waitFor(() => expect(set).not.toBeDisabled());
    fireEvent.click(set);
    // `ultra` is not a level gpt-b takes — it cleared rather than ride
    // the switch as a stale override the catalog would refuse.
    expect(mayCalls().at(-1)).toEqual({
      body: {
        action: "set_truman",
        truman: {
          prompt: "be the sceptic",
          model: "flyco::gpt-b",
          effort: null,
        },
      },
    });
  });
});

describe("MayActions rewind", () => {
  it("arms per user row, confirms once, and the reply's reset precedes the prefill", async () => {
    const calls: unknown[] = [];
    let resolveRewind: ((reply: Response) => void) | undefined;
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null")) as { action: string };
        calls.push(body);
        if (body.action === "rewind") {
          return new Promise<Response>((resolve) => {
            resolveRewind = resolve;
          });
        }
        if (body.action === "history") {
          return Promise.resolve(
            ok({
              kind: "history",
              entries: [
                { kind: "user", id: "1", text: "first", attachments: [] },
                { kind: "assistant", id: "2", text: "one reply" },
                { kind: "user", id: "3", text: "second", attachments: ["notes.txt"] },
                { kind: "assistant", id: "4", text: "two reply" },
              ],
              before: null,
              archived: false,
              revision: "r1",
            }),
          );
        }
        return Promise.resolve(ok(queueReply("next", "t1")));
      }
      return base!(input, init);
    });

    // The reset event rides a signal — it can land mid-request, before
    // the action's own reply.
    const [rewindEvent, setRewindEvent] = createSignal<{
      type: "may_rewound";
      retained_prompts: number;
    } | null>(null);
    const { getByRole, findByRole, findByText, queryByRole, findAllByRole } = render(() => (
      <MayActions sessionId={SESSION} rewindEvent={rewindEvent()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    await findByText("second");

    // Arm the row's own Rewind — the confirm names the cut.
    const rewinds = await findAllByRole("button", { name: "Rewind" });
    expect(rewinds.length).toBe(2);
    fireEvent.click(rewinds[0]!);
    const confirm = await findByRole("button", {
      name: "Remove this prompt, later turns and queue?",
    });

    // Cancel disarms; re-arm binds id + revision + text again.
    fireEvent.click(getByRole("button", { name: "Cancel" }));
    expect(queryByRole("button", { name: "Remove this prompt, later turns and queue?" })).toBeNull();
    fireEvent.click((await findAllByRole("button", { name: "Rewind" }))[0]!);
    await findByRole("button", { name: "Remove this prompt, later turns and queue?" });
    void confirm;

    // Fire — one POST signed with the armed revision; a second press
    // while the request is in flight submits nothing twice.
    fireEvent.click(getByRole("button", { name: "Remove this prompt, later turns and queue?" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        action: "rewind",
        entry_id: "1",
        revision: "r1",
      }),
    );
    // A second press while the request is in flight submits nothing
    // twice — both rows' Rewind sit disabled under `pending`.
    for (const button of document.querySelectorAll("button")) {
      if (button.textContent === "Rewind") {
        expect(button).toBeDisabled();
      }
    }
    expect(calls.filter((b) => (b as { action: string }).action === "rewind")).toHaveLength(1);

    // The reset lands BEFORE the reply — the stale rows clear under
    // the in-flight request; the reply then prefills the composer.
    setRewindEvent({ type: "may_rewound", retained_prompts: 0 });
    resolveRewind?.(
      ok({
        kind: "rewound",
        entry_id: "1",
        attachments: [{ name: "notes.txt", target: "handle-9" }],
      }),
    );

    // Queue view with the recovered prompt + removable handle chip.
    expect(await findByText("notes.txt")).toBeInTheDocument();
    const draft = document.querySelector("textarea") as HTMLTextAreaElement;
    await waitFor(() => expect(draft.value).toBe("first"));

    // Editing and resubmitting carries the handle, never raw values.
    fireEvent.click(await findByRole("button", { name: "Send now" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        action: "send_turn",
        mode: "start",
        content: "first",
        attachments: [{ kind: "restored", target: "handle-9" }],
      }),
    );
  });

  it("a second client's reset clears the armed rewind and stale rows", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return Promise.resolve(
          ok({
            kind: "history",
            entries: [
              { kind: "user", id: "1", text: "first", attachments: [] },
            ],
            before: null,
            archived: false,
            revision: "r1",
          }),
        );
      }
      return base!(input, init);
    });

    const [rewindEvent, setRewindEvent] = createSignal<{
      type: "may_rewound";
      retained_prompts: number;
    } | null>(null);
    const { getByRole, findByText, findByRole, queryByText, queryByRole } = render(() => (
      <MayActions sessionId={SESSION} rewindEvent={rewindEvent()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    await findByText("first");
    const rewind = getByRole("button", { name: "Rewind" });
    await waitFor(() => expect(rewind).not.toBeDisabled());
    fireEvent.click(rewind);
    await findByRole("button", { name: "Remove this prompt, later turns and queue?" });

    // Another client's rewind — the arm drops, the stale row goes.
    setRewindEvent({ type: "may_rewound", retained_prompts: 0 });
    await waitFor(() =>
      expect(queryByRole("button", { name: "Remove this prompt, later turns and queue?" })).toBeNull(),
    );
    await waitFor(() => expect(queryByText("first")).toBeNull());
    const calls = mayCalls();
    expect(calls.filter((c) => (c.body as { action: string }).action === "rewind")).toHaveLength(0);
  });
});

describe("MayActions rewind guards", () => {
  const historyReply = {
    kind: "history",
    entries: [{ kind: "user", id: "1", text: "first", attachments: [] }],
    before: null,
    archived: false,
    revision: "r1",
  };

  function historyMock(calls: unknown[], history?: unknown) {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null")) as { action: string };
        calls.push(body);
        return Promise.resolve(ok((history ?? historyReply) as Record<string, unknown>));
      }
      return base!(input, init);
    });
  }

  it("Rewind → Archive → Cancel → Rewind arms once and posts nothing until confirm", async () => {
    const calls: unknown[] = [];
    historyMock(calls);
    const { getByRole, findByText, findByRole, findAllByRole, queryByRole } = mount();
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    await findByText("first");
    const rewind = getByRole("button", { name: "Rewind" });
    await waitFor(() => expect(rewind).not.toBeDisabled());

    // Arm the rewind, then answer Archive instead — the rewind arm
    // drops; the archive arm stands alone.
    fireEvent.click(rewind);
    await findByRole("button", { name: "Remove this prompt, later turns and queue?" });
    fireEvent.click(getByRole("button", { name: "Archive" }));
    await findByRole("button", { name: "Archive May session and unpin?" });
    expect(
      queryByRole("button", { name: "Remove this prompt, later turns and queue?" }),
    ).toBeNull();

    // Cancelling the archive leaves no arm; re-arming the rewind is a
    // fresh confirm — still no POST anywhere.
    fireEvent.click(getByRole("button", { name: "Cancel" }));
    expect(queryByRole("button", { name: "Archive May session and unpin?" })).toBeNull();
    const rewinds = await findAllByRole("button", { name: "Rewind" });
    fireEvent.click(rewinds[0]!);
    await findByRole("button", { name: "Remove this prompt, later turns and queue?" });
    const mutations = calls.filter(
      (b) => (b as { action: string }).action === "rewind" ||
        (b as { action: string }).action === "set_archived",
    );
    expect(mutations).toHaveLength(0);
  });

  it("a reset lands before an in-flight history read's reply — the stale page is dropped", async () => {
    const calls: unknown[] = [];
    let resolveRead: ((r: Response) => void) | undefined;
    const base = vi.mocked(fetch).getMockImplementation();
    let reads = 0;
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null")) as { action: string };
        calls.push(body);
        reads += 1;
        if (reads === 1) {
          return Promise.resolve(ok(historyReply as Record<string, unknown>));
        }
        // The second read stays in flight until the test says.
        return new Promise<Response>((resolve) => {
          resolveRead = resolve;
        });
      }
      return base!(input, init);
    });

    const [rewindEvent, setRewindEvent] = createSignal<{
      type: "may_rewound";
      retained_prompts: number;
    } | null>(null);
    const { getByRole, findByText, queryByText } = render(() => (
      <MayActions sessionId={SESSION} rewindEvent={rewindEvent()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "History" }));
    await findByText("first");

    // A manual refresh is in flight when another client's reset
    // lands — the stale page the request answered with never lands.
    fireEvent.click(getByRole("button", { name: "Refresh" }));
    setRewindEvent({ type: "may_rewound", retained_prompts: 0 });
    resolveRead?.(
      ok({
        ...historyReply,
        entries: [{ kind: "user", id: "1", text: "stale rows", attachments: [] }],
      } as Record<string, unknown>),
    );
    await waitFor(() => expect(queryByText("stale rows")).toBeNull());
    expect(queryByText("first")).toBeNull();
  });
});
