/**
 * The desktop video pipe: one SSE stream per watching panel.
 *
 * `GET /v1/sessions/{id}/desktop/stream` answers with a `text/event-stream`
 * whose frames are `hello` (the watcher lease this connection minted, and
 * whether anyone already drives), `chunk` (one encoded AV1 temporal unit,
 * `data` base64, `keyframe` where a decoder can start from it) and
 * `resync` (the room's tail was cut ahead of this watcher — the decoder
 * must wait for the next keyframe, which the daemon is asked to send).
 *
 * The stream *is* the audience: the room keeps the watcher lease alive
 * while it is open and the daemon encodes only while a lease lives, so a
 * backgrounded tab that closes the stream is what turns the encoder off.
 * The connection itself is the shared viewer engine in `api/viewer.ts` —
 * this module is the desktop protocol's frame interpreter.
 *
 * Commands the panel sends — takeover and input — are ordinary REST calls
 * in `src/api/client.ts`, named by the watcher id the `hello` announced.
 */
import { openDesktopStream } from "./client";
import { STABLE_MS, createViewerFeed, type BackoffOptions, type ViewerFeed } from "./viewer";

export { STABLE_MS };

/**
 * What a `hello` frame announces: the watcher lease this connection holds
 * (which takeover and input calls name) and whether the screen is already
 * driven — so the panel opens on the truth rather than on a refusal.
 */
export interface DesktopHello {
  watcher: number;
  takeover: boolean;
}

/** What a desktop feed tells its panel. */
export interface DesktopListener {
  /** One encoded temporal unit; `data` is the raw AV1 bytes. */
  chunk(data: Uint8Array, keyframe: boolean): void;
  /** The stream's tail was cut — drop everything until the next keyframe. */
  resync(): void;
  /** A new watcher lease was minted (the first frame of every connect). */
  hello(hello: DesktopHello): void;
}

/** The panel's view of its desktop stream. */
export type DesktopFeed = ViewerFeed<number>;

export interface DesktopFeedOptions {
  /** The frame listener — the decoder the panel wires in. */
  listener: DesktopListener;
  backoff?: BackoffOptions;
  /**
   * Pause while the tab is hidden (default true): a covered screen is an
   * audience of nobody, and closing the stream is what stops the encoder.
   */
  pauseWhenHidden?: boolean;
}

function decodeBase64(data: string): Uint8Array {
  const text = atob(data);
  const bytes = new Uint8Array(text.length);
  for (let i = 0; i < text.length; i += 1) {
    bytes[i] = text.charCodeAt(i);
  }
  return bytes;
}

/**
 * Follows one session's desktop stream, driven from Solid signals a panel
 * renders directly.
 */
export function createDesktopFeed(
  sessionId: string,
  options: DesktopFeedOptions,
): DesktopFeed {
  const listener = options.listener;
  // Listener exceptions stay isolated from the network path — a panel's
  // bug must never read as a dropped stream.
  const notify = (action: () => void): void => {
    try {
      action();
    } catch {
      // Isolate listener exceptions from triggering reconnects.
    }
  };
  return createViewerFeed<number>(
    sessionId,
    openDesktopStream,
    (kind, value, hello) => {
      if (kind === "hello") {
        const frame = value as DesktopHello;
        hello(frame.watcher);
        notify(() => listener.hello(frame));
        return;
      }
      if (kind === "chunk") {
        const chunk = value as { keyframe: boolean; data: string };
        const bytes = decodeBase64(chunk.data);
        notify(() => listener.chunk(bytes, chunk.keyframe));
        return;
      }
      if (kind === "resync") {
        notify(() => listener.resync());
      }
    },
    options,
  );
}
