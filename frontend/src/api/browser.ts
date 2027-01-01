/**
 * The private browser relay: one SSE stream per watching panel.
 *
 * `GET /v1/sessions/{id}/browser/stream` answers with a
 * `text/event-stream` whose frames are `hello` (the watcher lease this
 * connection minted — the only id this panel may ever act under),
 * `state` (`{revision, phase, mine}` — `mine` is the room's word for
 * "this watcher drives", true only while the lease and the drive's
 * revision both match) and `picture` (`{revision, jpeg}` — the latest
 * base64 JPEG, newest-only).
 *
 * The stream is shared viewer machinery (`api/viewer.ts`); this module
 * is the browser protocol's frame interpreter. Actions the panel sends
 * are ordinary REST calls in `src/api/client.ts`, named by the watcher
 * id `hello` announced — and only ever trusted while the room itself
 * says `driving && mine` on the current hello.
 */
import { openBrowserStream, type BrowserPhase } from "./client";
import { createViewerFeed, type ViewerFeed } from "./viewer";
import type { BackoffOptions } from "./events";

/** What a `state` frame reports — the room's word on the drive. */
export interface BrowserState {
  revision: string;
  phase: BrowserPhase;
  mine: boolean;
}

/** What a `picture` frame carries — one bounded base64 JPEG. */
export interface BrowserPicture {
  revision: string;
  jpeg: string;
}

/** What a browser feed tells its panel. */
export interface BrowserListener {
  /** A new watcher lease was minted (the first frame of every connect). */
  hello(watcher: string): void;
  /** The drive's phase moved — `mine` is the only word on ownership. */
  state(state: BrowserState): void;
  /** The newest frame the room holds for this revision. */
  picture(picture: BrowserPicture): void;
}

/** The panel's view of its browser stream. */
export type BrowserFeed = ViewerFeed<string>;

const PHASES: readonly string[] = [
  "off",
  "starting",
  "watching",
  "taking",
  "driving",
  "releasing",
  "stopping",
  "failed",
];

// The room's cap on a decoded picture — mirrored locally, it is not a
// wire type.
const JPEG_BYTES_MAX = 512 * 1024;
// The base64 bound matching it — a frame past it is malformed, not a
// bigger picture.
const JPEG_BASE64_MAX = Math.ceil(JPEG_BYTES_MAX / 3) * 4;

export interface BrowserFeedOptions {
  /** The frame listener — the panel wires itself in. */
  listener: BrowserListener;
  backoff?: BackoffOptions;
  /**
   * Pause while the tab is hidden (default true): a covered panel is an
   * audience of nobody, and closing the stream is what stops the relay.
   */
  pauseWhenHidden?: boolean;
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/**
 * Follows one session's browser stream. Malformed frames fail the pump —
 * a stream that lies is a stream that is dead, never one to guess at.
 */
export function createBrowserFeed(
  sessionId: string,
  options: BrowserFeedOptions,
): BrowserFeed {
  const listener = options.listener;
  // Validation throws kill the stream (a frame that lies is dead, not
  // guessed at); listener exceptions stay isolated from the network.
  const notify = (action: () => void): void => {
    try {
      action();
    } catch {
      // Isolate listener exceptions from triggering reconnects.
    }
  };
  return createViewerFeed<string>(
    sessionId,
    openBrowserStream,
    (kind, value, hello) => {
      if (!isObject(value)) {
        throw new Error("a browser frame arrived malformed");
      }
      if (kind === "hello") {
        const watcher = value["watcher"];
        if (typeof watcher !== "string" || watcher.length === 0) {
          throw new Error("a browser hello arrived without a watcher");
        }
        hello(watcher);
        notify(() => listener.hello(watcher));
        return;
      }
      if (kind === "state") {
        const { revision, phase, mine } = value;
        if (
          typeof revision !== "string" ||
          typeof phase !== "string" ||
          typeof mine !== "boolean"
        ) {
          throw new Error("a browser state arrived malformed");
        }
        if (!PHASES.includes(phase)) {
          throw new Error("a browser state arrived with a phase it never named");
        }
        const state = { revision, phase: phase as BrowserPhase, mine };
        notify(() => listener.state(state));
        return;
      }
      if (kind === "picture") {
        const { revision, jpeg } = value;
        if (typeof revision !== "string" || typeof jpeg !== "string") {
          throw new Error("a browser picture arrived malformed");
        }
        // Past the room's own cap the frame is skipped, never painted.
        if (jpeg.length > JPEG_BASE64_MAX) {
          return;
        }
        const picture = { revision, jpeg };
        notify(() => listener.picture(picture));
      }
    },
    options,
  );
}
