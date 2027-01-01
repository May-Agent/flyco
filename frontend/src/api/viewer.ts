/**
 * The shared viewer-feed engine: one SSE stream per watching panel.
 *
 * A viewer stream *is* the audience — the room keeps the watcher lease
 * alive while it is open, and reconnects mint a new watcher rather than
 * resuming the old one, because state that lapsed while the stream was
 * down cannot be recovered per-event anyway. This module owns that
 * connection for the one panel that created it; the protocol-specific
 * `handle` callback turns each SSE frame into listener calls.
 *
 * Lifecycle: Retry-After waits floor the reconnect ladder, a held stream
 * resets it, definitive failures stop it for good, and a hidden tab's
 * stream closes so nothing is spent on an audience of nobody.
 */
import { createParser, type EventSourceParser } from "eventsource-parser";
import { createSignal, type Accessor } from "solid-js";
import {
  isDefinitiveFailure,
  nextBackoffDelay,
  STABLE_MS,
  type BackoffOptions,
  type ConnectionState,
} from "./events";

export type { BackoffOptions };
import { ApiProblem } from "./problem";

export { STABLE_MS };

/** The panel's view of its viewer stream. */
export interface ViewerFeed<W> {
  /** Connection lifecycle: never a silently dead stream. */
  state: Accessor<ConnectionState>;
  /**
   * The watcher lease the open connection holds, `null` between
   * connects. It changes on every reconnect — anything taken under the
   * old id died with it, which is why the id is a signal rather than a
   * field.
   */
  watcher: Accessor<W | null>;
  /** Why the feed stopped, when it stopped for good; `null` otherwise. */
  failure: Accessor<unknown>;
  /** Tears the feed down for good: the watcher lease lapses with it. */
  dispose(): void;
}

export interface ViewerFeedOptions {
  backoff?: BackoffOptions;
  /**
   * Pause while the tab is hidden (default true): a covered panel is an
   * audience of nobody, and closing the stream is what stops the feed.
   */
  pauseWhenHidden?: boolean;
}

/** How long the stream may stay silent before the connection is dead. */
const VIEWER_SILENCE_LIMIT_MS = 90_000;
const WATCHDOG_MS = 5_000;

/**
 * Follows one session's viewer stream, driven from Solid signals a
 * panel renders directly. `open` issues the stream request; `handle`
 * interprets frames.
 */
export function createViewerFeed<W>(
  sessionId: string,
  open: (id: string, signal?: AbortSignal) => Promise<Response>,
  handle: (kind: string, value: unknown, hello: (watcher: W) => void) => void,
  options: ViewerFeedOptions,
): ViewerFeed<W> {
  const [state, setState] = createSignal<ConnectionState>("connecting");
  const [watcher, setWatcher] = createSignal<W | null>(null);
  const [failure, setFailure] = createSignal<unknown>(null);

  let attempt = 0;
  let running = false;
  let disposed = false;
  let definitiveFailure = false;
  let retryNotBefore = 0;
  let generation = 0;
  let abort: AbortController | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | undefined;

  async function pump(
    response: Response,
    controller: AbortController,
    gen: number,
  ): Promise<void> {
    const body = response.body;
    if (body === null) {
      throw new Error("the viewer stream answered without a body");
    }
    let silenced = false;
    let normalEnd = false;
    let lastByteAt = Date.now();
    const watchdog = setInterval(() => {
      if (Date.now() - lastByteAt > VIEWER_SILENCE_LIMIT_MS) {
        silenced = true;
        controller.abort();
      }
    }, WATCHDOG_MS);
    const parser: EventSourceParser = createParser({
      onEvent(event) {
        const parsed: unknown = JSON.parse(event.data);
        const kind = event.event ?? "";
        // A throw here is a protocol failure — it kills the pump so the
        // stream reconnects rather than trusting a frame that lied.
        handle(kind, parsed, (watcher: W) => setWatcher(() => watcher));
      },
      onComment() {
        // A ping is data: it already moved lastByteAt by arriving.
      },
    });
    const reader = body.getReader();
    const decoder = new TextDecoder();
    try {
      for (;;) {
        const chunk = await reader.read();
        if (!running || gen !== generation) {
          return;
        }
        if (chunk.done) {
          normalEnd = true;
          return;
        }
        lastByteAt = Date.now();
        parser.feed(decoder.decode(chunk.value, { stream: true }));
      }
    } catch (error) {
      if (silenced) {
        throw new Error("the viewer stream went silent", { cause: error });
      }
      throw error;
    } finally {
      clearInterval(watchdog);
      if (!normalEnd) {
        await reader.cancel().catch(() => {});
        controller.abort();
      }
      try {
        reader.releaseLock();
      } catch {
        // Ignore if cancel already released the reader lock.
      }
    }
  }

  async function connect(gen: number): Promise<void> {
    if (!running || gen !== generation || disposed || definitiveFailure) {
      return;
    }
    const controller = new AbortController();
    abort = controller;
    // The old lease is gone the moment a new connect starts: calls must
    // never name it again.
    setWatcher(null);
    setState(attempt === 0 ? "connecting" : "reconnecting");
    try {
      const response = await open(sessionId, controller.signal);
      if (!running || gen !== generation || disposed || definitiveFailure) {
        controller.abort();
        await response.body?.cancel().catch(() => {});
        return;
      }
      // The ladder resets on a stream that *held*, not on one that
      // merely opened — the open alone proves nothing.
      const openedAt = Date.now();
      setFailure(null);
      setState("live");
      try {
        await pump(response, controller, gen);
      } finally {
        if (gen === generation && Date.now() - openedAt >= STABLE_MS) {
          attempt = 0;
        }
      }
      if (!running || gen !== generation) {
        return;
      }
      scheduleReconnect(gen);
    } catch (error) {
      if (!running || gen !== generation) {
        return;
      }
      if (isDefinitiveFailure(error)) {
        definitiveFailure = true;
        setFailure(error);
        // The lease is dead for good — no watcher survives a
        // definitive refusal.
        setWatcher(null);
        setState("failed");
        running = false;
        generation += 1;
        abort = null;
        return;
      }
      scheduleReconnect(gen, error);
    }
  }

  function scheduleTimer(gen: number, delayMs: number): void {
    if (reconnectTimer !== undefined) {
      clearTimeout(reconnectTimer);
      reconnectTimer = undefined;
    }
    reconnectTimer = setTimeout(() => {
      reconnectTimer = undefined;
      if (!running || gen !== generation || disposed || definitiveFailure) {
        return;
      }
      void connect(gen);
    }, delayMs);
  }

  function scheduleReconnect(gen: number, error?: unknown): void {
    if (!running || gen !== generation || disposed || definitiveFailure) {
      return;
    }
    setWatcher(null);
    setState("reconnecting");
    // A 429's Retry-After is a wait, not a transport error: it floors
    // the delay whatever rung the ladder is on.
    const now = Date.now();
    const retryAfterMs = error instanceof ApiProblem ? error.retryAfterMs : undefined;
    const rawDelay = Math.max(nextBackoffDelay(attempt, options.backoff), retryAfterMs ?? 0);
    retryNotBefore = Math.max(retryNotBefore, now + rawDelay);
    const delay = Math.max(0, retryNotBefore - now);
    attempt += 1;
    scheduleTimer(gen, delay);
  }

  function stop(): void {
    running = false;
    generation += 1;
    if (reconnectTimer !== undefined) {
      clearTimeout(reconnectTimer);
      reconnectTimer = undefined;
    }
    abort?.abort();
    abort = null;
    setWatcher(null);
    if (!definitiveFailure) {
      setState("closed");
    }
  }

  function onVisibility(): void {
    if (options.pauseWhenHidden === false || disposed || definitiveFailure) {
      return;
    }
    if (document.visibilityState === "hidden") {
      stop();
      return;
    }
    if (!running) {
      running = true;
      generation += 1;
      const gen = generation;
      const remaining = retryNotBefore - Date.now();
      if (remaining > 0) {
        setState("reconnecting");
        scheduleTimer(gen, remaining);
      } else {
        void connect(gen);
      }
    }
  }

  // A feed that opens under a hidden tab holds no stream — the
  // visibility handler opens it the moment it is looked at.
  const opensHidden =
    options.pauseWhenHidden !== false &&
    typeof document !== "undefined" &&
    document.visibilityState === "hidden";
  if (!opensHidden) {
    running = true;
    generation += 1;
    void connect(generation);
  } else {
    setState("closed");
  }
  if (options.pauseWhenHidden !== false && typeof document !== "undefined") {
    document.addEventListener("visibilitychange", onVisibility);
  }

  function dispose(): void {
    disposed = true;
    stop();
    if (definitiveFailure) {
      setState("closed");
    }
    if (options.pauseWhenHidden !== false && typeof document !== "undefined") {
      document.removeEventListener("visibilitychange", onVisibility);
    }
  }

  return { state, watcher, failure, dispose };
}
