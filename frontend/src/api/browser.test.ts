import { afterEach, describe, expect, it, vi } from "vitest";
import { createBrowserFeed, type BrowserListener } from "./browser";

const SESSION = "session-1";

/** An SSE body the test writes frames into and closes when it likes. */
function sseBody(): {
  body: ReadableStream<Uint8Array>;
  push(...frames: string[]): void;
  close(): void;
  error(cause: unknown): void;
} {
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const encoder = new TextEncoder();
  const body = new ReadableStream<Uint8Array>({
    start(c) {
      controller = c;
    },
  });
  return {
    body,
    push: (...frames) => {
      for (const frame of frames) {
        controller.enqueue(encoder.encode(frame));
      }
    },
    close: () => controller.close(),
    error: (cause) => controller.error(cause),
  };
}

function sse(frame: { event: string; data: unknown }): string {
  return `event: ${frame.event}\ndata: ${JSON.stringify(frame.data)}\n\n`;
}

/** A listener that records everything it is told. */
function recording(): BrowserListener & {
  hellos: string[];
  states: { revision: string; phase: string; mine: boolean }[];
  pictures: { revision: string; jpeg: string }[];
} {
  const seen = {
    hellos: [] as string[],
    states: [] as { revision: string; phase: string; mine: boolean }[],
    pictures: [] as { revision: string; jpeg: string }[],
  };
  return {
    ...seen,
    hello(watcher) {
      seen.hellos.push(watcher);
    },
    state(state) {
      seen.states.push(state);
    },
    picture(picture) {
      seen.pictures.push(picture);
    },
  };
}

/** Lets the feed's async connect/pump chain run to a settle point. */
async function settle(rounds = 10): Promise<void> {
  for (let i = 0; i < rounds; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

/** Stubs `fetch` to answer each call from `queue`, then hold `tail`. */
function stubStreams(
  ...queue: (Response | (() => Response))[]
): { calls: string[]; tail: ReturnType<typeof sseBody> } {
  const tail = sseBody();
  const calls: string[] = [];
  const remaining = [...queue];
  vi.stubGlobal("fetch", (input: RequestInfo | URL) => {
    calls.push(String(input));
    const next = remaining.shift();
    if (next !== undefined) {
      return Promise.resolve(typeof next === "function" ? next() : next);
    }
    return Promise.resolve(
      new Response(tail.body, {
        status: 200,
        headers: { "Content-Type": "text/event-stream" },
      }),
    );
  });
  return { calls, tail };
}

function problem(status: number): Response {
  return new Response(
    JSON.stringify({ type: "https://flyco.dev/problems/gone", title: "Gone", status }),
    { status, headers: { "Content-Type": "application/problem+json" } },
  );
}

function sseResponse(stream: ReturnType<typeof sseBody>): Response {
  return new Response(stream.body, {
    status: 200,
    headers: { "Content-Type": "text/event-stream" },
  });
}

/** A 429 problem document carrying `Retry-After`, as the budget answers. */
function rateLimited(seconds: number): Response {
  return new Response(
    JSON.stringify({
      type: "https://flyco.dev/problems/rate-limited",
      title: "Too Many Requests",
      status: 429,
      detail: "per-minute request budget reached",
    }),
    {
      status: 429,
      headers: {
        "Content-Type": "application/problem+json",
        "Retry-After": String(seconds),
      },
    },
  );
}

/**
 * Flushes the async connect/pump chain without moving the fake clock —
 * stream reads and fetch resolution are microtasks, not timers.
 */
async function flush(rounds = 20): Promise<void> {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(0);
  }
}

const feedOptions = {
  backoff: { baseMs: 1, random: () => 0 },
  pauseWhenHidden: false,
};

// Every feed the suite opens — a leaked one's reconnects would churn
// whichever fetch stub the next test installed.
const feeds: { dispose(): void }[] = [];
function openFeed(session: string, listener: BrowserListener): ReturnType<typeof createBrowserFeed> {
  const created = createBrowserFeed(session, { listener, ...feedOptions });
  feeds.push(created);
  return created;
}
function openTimedFeed(
  session: string,
  listener: BrowserListener,
  backoff: { baseMs: number; random: () => number },
  pauseWhenHidden: boolean,
): ReturnType<typeof createBrowserFeed> {
  const created = createBrowserFeed(session, { listener, backoff, pauseWhenHidden });
  feeds.push(created);
  return created;
}

afterEach(() => {
  for (const f of feeds.splice(0)) {
    f.dispose();
  }
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("createBrowserFeed", () => {
  it("opens the browser stream and announces the watcher the hello minted", async () => {
    const stub = stubStreams();
    const listener = recording();
    const feed = openFeed(SESSION, listener);
    stub.tail.push(sse({ event: "hello", data: { watcher: "w-1" } }));
    await settle();
    expect(stub.calls[0]).toContain(`/v1/sessions/${SESSION}/browser/stream`);
    expect(feed.watcher()).toBe("w-1");
    expect(feed.state()).toBe("live");
    expect(listener.hellos).toEqual(["w-1"]);
    feed.dispose();
  });

  it("forwards state edges and pictures with their revisions", async () => {
    const stub = stubStreams();
    const listener = recording();
    const feed = openFeed(SESSION, listener);
    stub.tail.push(sse({ event: "hello", data: { watcher: "w-1" } }));
    stub.tail.push(
      sse({ event: "state", data: { revision: "r1", phase: "watching", mine: false } }),
      sse({ event: "picture", data: { revision: "r1", jpeg: "aGVsbG8=" } }),
      sse({ event: "state", data: { revision: "r2", phase: "driving", mine: true } }),
      sse({ event: "picture", data: { revision: "r2", jpeg: "b2s=" } }),
    );
    await settle();
    expect(listener.states).toEqual([
      { revision: "r1", phase: "watching", mine: false },
      { revision: "r2", phase: "driving", mine: true },
    ]);
    expect(listener.pictures).toEqual([
      { revision: "r1", jpeg: "aGVsbG8=" },
      { revision: "r2", jpeg: "b2s=" },
    ]);
    feed.dispose();
  });

  it("dies on a malformed frame rather than trusting it", async () => {
    const first = sseBody();
    const second = sseBody();
    stubStreams(() => sseResponse(first), () => sseResponse(second));
    const listener = recording();
    const feed = openFeed(SESSION, recording());
    first.push(sse({ event: "hello", data: { watcher: "w-1" } }));
    first.push(sse({ event: "state", data: { revision: "r1", mine: true } }));
    await settle();
    // A malformed state kills the pump — the reconnect mints a new
    // hello rather than guessing at a phase.
    expect(feed.watcher()).toBeNull();
    expect(listener.states).toEqual([]);
    second.push(sse({ event: "hello", data: { watcher: "w-2" } }));
    await settle();
    expect(feed.watcher()).toBe("w-2");
  });

  it("mints a new watcher on reconnect when the stream ends", async () => {
    const first = sseBody();
    const stub = stubStreams(
      () =>
        new Response(first.body, {
          status: 200,
          headers: { "Content-Type": "text/event-stream" },
        }),
    );
    const feed = openFeed(SESSION, recording());
    first.push(sse({ event: "hello", data: { watcher: "w-1" } }));
    await settle();
    expect(feed.watcher()).toBe("w-1");

    first.close();
    await settle();
    expect(feed.watcher()).toBeNull();

    stub.tail.push(sse({ event: "hello", data: { watcher: "w-2" } }));
    await settle();
    expect(stub.calls.length).toBe(2);
    expect(feed.watcher()).toBe("w-2");
    feed.dispose();
  });

  it("stops for good on a definitive failure rather than retrying", async () => {
    const stub = stubStreams(() => problem(404));
    const feed = openFeed(SESSION, recording());
    await settle();
    expect(feed.state()).toBe("failed");
    expect(feed.failure()).not.toBeNull();
    expect(feed.watcher()).toBeNull();
    expect(stub.calls.length).toBe(1);
    feed.dispose();
  });

  it("waits out Retry-After on a 429 instead of re-requesting at once", async () => {
    vi.useFakeTimers();
    const stub = stubStreams(() => rateLimited(30));
    const feed = openTimedFeed(SESSION, recording(), { baseMs: 1000, random: () => 0.5 }, false);
    await flush();
    expect(stub.calls).toHaveLength(1);
    expect(feed.state()).toBe("reconnecting");

    await vi.advanceTimersByTimeAsync(29_999);
    expect(stub.calls).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    await flush();
    expect(stub.calls).toHaveLength(2);
    expect(feed.state()).toBe("live");
    feed.dispose();
  });

  it("closes the lease with the feed — no reconnect after dispose", async () => {
    const stub = stubStreams();
    const feed = openFeed(SESSION, recording());
    stub.tail.push(sse({ event: "hello", data: { watcher: "w-9" } }));
    await settle();
    feed.dispose();
    expect(feed.state()).toBe("closed");
    expect(feed.watcher()).toBeNull();
    stub.tail.close();
    await settle();
    expect(stub.calls.length).toBe(1);
  });

  it("a hidden tab closes the stream; visible reopens it", async () => {
    vi.useFakeTimers();
    let visibility: DocumentVisibilityState = "visible";
    vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visibility);
    const first = sseBody();
    const second = sseBody();
    const stub = stubStreams(() => sseResponse(first), () => sseResponse(second));
    const feed = openTimedFeed(SESSION, recording(), { baseMs: 1000, random: () => 0.5 }, true);
    await flush();
    first.push(sse({ event: "hello", data: { watcher: "w-1" } }));
    await flush();
    expect(feed.watcher()).toBe("w-1");

    visibility = "hidden";
    document.dispatchEvent(new Event("visibilitychange"));
    expect(feed.state()).toBe("closed");
    expect(feed.watcher()).toBeNull();

    visibility = "visible";
    document.dispatchEvent(new Event("visibilitychange"));
    await flush();
    expect(stub.calls.length).toBe(2);
    second.push(sse({ event: "hello", data: { watcher: "w-2" } }));
    await flush();
    expect(feed.watcher()).toBe("w-2");
    feed.dispose();
  });

  it("opens no stream at all while the tab starts hidden", async () => {
    vi.useFakeTimers();
    let visibility: DocumentVisibilityState = "hidden";
    vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visibility);
    const first = sseBody();
    const stub = stubStreams(() => sseResponse(first));
    const feed = openTimedFeed(SESSION, recording(), { baseMs: 1000, random: () => 0.5 }, true);
    await flush();
    // Nothing fetched — a hidden audience pays nothing.
    expect(stub.calls.length).toBe(0);
    expect(feed.watcher()).toBeNull();

    visibility = "visible";
    document.dispatchEvent(new Event("visibilitychange"));
    await flush();
    expect(stub.calls.length).toBe(1);
    first.push(sse({ event: "hello", data: { watcher: "w-1" } }));
    await flush();
    expect(feed.watcher()).toBe("w-1");
    feed.dispose();
  });
});
