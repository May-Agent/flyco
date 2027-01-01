/**
 * The session's private browser: the room's JPEG relay behind one
 * controlling viewer.
 *
 * Watching is the SSE stream — it opens when the panel mounts and the
 * watcher lease its `hello` mints is the only id this panel may ever
 * name. Driving is a `POST /browser/action` `take` — `202` means the
 * room queued it, never that it landed; the only word that arms input
 * is a `state` frame saying `driving` with `mine` under the current
 * hello's watcher. A frame's `revision` is the epoch — input queued
 * under a stale one is dead on arrival at the room, so this panel drops
 * it earlier: every revision change clears the picture and the queue.
 *
 * Coordinates are CSS pixels over an `object-fit: contain` image; the
 * remote page is fixed-resolution, so every event is scaled through the
 * image's *content* box (letterbox bars are not pixels) before it
 * leaves.
 */
import {
  For,
  Show,
  createEffect,
  createSignal,
  onCleanup,
  onMount,
} from "solid-js";
import { browserAction, type BrowserPhase, type BrowserRequest } from "../../api/client";
import { createBrowserFeed, type BrowserFeed } from "../../api/browser";
import { ApiProblem } from "../../api/problem";
import { isBudgetExhausted } from "../../api/events";
import type { DesktopInputEvent } from "../../api/wire";
import { cx } from "../../lib/cx";
import styles from "./BrowserPanel.module.css";

export interface BrowserPanelProps {
  sessionId: string;
  onError: (error: unknown) => void;
}

/** Smallest spacing two input posts may have. */
const INPUT_FLUSH_MS = 300;
/** A backlog of moves is worth only its latest value. */
const INPUT_EVENTS_MAX = 4096;
/** The viewport choices the toolbar offers. */
const VIEWPORTS: readonly { label: string; width: number; height: number }[] = [
  { label: "1280 × 720", width: 1280, height: 720 },
  { label: "1920 × 1080", width: 1920, height: 1080 },
  { label: "390 × 844", width: 390, height: 844 },
];
const VIEWPORT_MAX_WIDTH = 1920;
const VIEWPORT_MAX_HEIGHT = 1200;

/** A `MouseEvent.button` index that names a wire button. */
const WIRE_BUTTONS = ["left", "middle", "right"] as const;

export default function BrowserPanel(props: BrowserPanelProps) {
  // Keyed on the session: switching sessions unmounts this whole panel
  // — the lease, drive and queued input die with it — and builds one
  // fresh feed for the new one. Nothing carries over.
  return (
    <Show when={props.sessionId} keyed>
      {(id) => <SessionBrowser sessionId={id} onError={props.onError} />}
    </Show>
  );
}

function SessionBrowser(props: BrowserPanelProps) {
  let image: HTMLImageElement | undefined;
  let stage: HTMLDivElement | undefined;
  let textSink: HTMLInputElement | undefined;
  const session = props.sessionId;

  const [feed, setFeed] = createSignal<BrowserFeed | null>(null);
  const [phase, setPhase] = createSignal<BrowserPhase | null>(null);
  const [mine, setMine] = createSignal(false);
  const [revision, setRevision] = createSignal<string | null>(null);
  const [jpeg, setJpeg] = createSignal<string | null>(null);
  const [actionBusy, setActionBusy] = createSignal(false);
  // The user's release blocks input instantly, cleared by the next
  // state edge or by the release itself failing.
  const [releasing, setReleasing] = createSignal(false);
  // The shared Retry-After floor every POST waits out.
  const [cooldownUntil, setCooldownUntil] = createSignal(0);
  const [stopConfirm, setStopConfirm] = createSignal(false);
  const [navKind, setNavKind] = createSignal<"address" | "port">("address");
  const [navInvalid, setNavInvalid] = createSignal(false);
  const [sizeInvalid, setSizeInvalid] = createSignal(false);
  const [navValue, setNavValue] = createSignal("");
  const [viewportChoice, setViewportChoice] = createSignal("preset0");
  const [customWidth, setCustomWidth] = createSignal("1280");
  const [customHeight, setCustomHeight] = createSignal("800");

  /**
   * The room's word for "this panel drives": `driving` and `mine`
   * under the current hello — a watcher the stream replaced can never
   * mean it.
   */
  const driving = () =>
    phase() === "driving" &&
    mine() &&
    feed() !== null &&
    feed()?.state() === "live";

  /** The epoch the room's state is speaking for — the action token. */
  const epoch = () => {
    const rev = revision();
    const watcher = feed()?.watcher() ?? null;
    if (rev === null || watcher === null) {
      return null;
    }
    return { watcher, revision: rev };
  };

  // ---- the queue: ordered input, one flight, latest move ----

  const pending: DesktopInputEvent[] = [];
  let flushTimer: ReturnType<typeof setTimeout> | undefined;
  let cooldownTimer: ReturnType<typeof setTimeout> | undefined;
  let lastFlushAt = 0;
  let unmounted = false;
  /** The live input POST — the answer is judged by exact epoch token. */
  let inputFlight: { watcher: string; revision: string } | undefined;
  /** The live lifecycle POST — same rule as the input flight. */
  let actionFlight: { watcher: string; revision: string } | undefined;
  /** The ask the flight carries — a state edge is its real answer. */
  let pendingKind: string | undefined;
  /** Every POST the panel owns — epochs and unmount abort them all. */
  const activePosts = new Set<AbortController>();

  function retireInput(): void {
    if (flushTimer !== undefined) {
      clearTimeout(flushTimer);
      flushTimer = undefined;
    }
    pending.length = 0;
    inputFlight = undefined;
  }

  /** Everything an epoch owned — pixels, input, flights, prompts. */
  function resetEpoch(): void {
    retireInput();
    actionFlight = undefined;
    pendingKind = undefined;
    setActionBusy(false);
    for (const controller of activePosts) {
      controller.abort();
    }
    activePosts.clear();
    setJpeg(null);
    setStopConfirm(false);
    setReleasing(false);
    setMine(false);
    setNavValue("");
    setNavInvalid(false);
    setSizeInvalid(false);
  }

  /** The lease/epoch is gone: the buffered and in-flight input with it. */
  function loseControl(): void {
    retireInput();
    setMine(false);
  }

  /** Fixed words only — a server's error body never leaves the wire. */
  function fail(label: string): void {
    props.onError(new Error(label));
  }

  /**
   * A 429's Retry-After is a floor every send waits out — input, take,
   * stop, all of it. The daily ceiling is a stop: the feed dies, the
   * panel says so, and nothing retries.
   */
  function applyRateLimit(error: ApiProblem): void {
    if (isBudgetExhausted(error)) {
      resetEpoch();
      setPhase(null);
      setRevision(null);
      feed()?.dispose();
      fail("The daily request budget is spent on the browser");
      return;
    }
    const wait = error.retryAfterMs;
    const deadline =
      wait !== undefined
        ? Math.max(cooldownUntil(), Date.now() + wait)
        : Number.POSITIVE_INFINITY;
    setCooldownUntil(deadline);
    // The backlog aimed at a state the wait moved past — it is dead,
    // not buffered.
    retireInput();
    if (cooldownTimer !== undefined) {
      clearTimeout(cooldownTimer);
      cooldownTimer = undefined;
    }
    if (deadline !== Number.POSITIVE_INFINITY) {
      cooldownTimer = setTimeout(() => {
        cooldownTimer = undefined;
        setCooldownUntil(0);
      }, Math.max(deadline - Date.now(), 0) + 20);
    }
    fail("Rate limited — the browser waits");
  }

  function flushInput(): void {
    if (flushTimer !== undefined) {
      clearTimeout(flushTimer);
      flushTimer = undefined;
    }
    lastFlushAt = Date.now();
    if (
      inputFlight !== undefined ||
      pending.length === 0 ||
      unmounted ||
      !driving() ||
      releasing() ||
      Date.now() < cooldownUntil()
    ) {
      return;
    }
    const current = epoch();
    if (current === null) {
      pending.length = 0;
      return;
    }
    const flight = { watcher: current.watcher, revision: current.revision };
    inputFlight = flight;
    const events = pending.splice(0, pending.length);
    const controller = new AbortController();
    activePosts.add(controller);
    const request: BrowserRequest = {
      watcher: current.watcher,
      revision: current.revision,
      action: { kind: "input", events },
    };
    void browserAction(session, request, controller.signal)
      .catch((error: unknown) => {
        if (unmounted || inputFlight !== flight) {
          // The epoch or the overlay moved on — the answer is history.
          return;
        }
        if (error instanceof ApiProblem && error.status === 429) {
          applyRateLimit(error);
          fail("The input batch was dropped — rate limited");
          return;
        }
        if (
          error instanceof ApiProblem &&
          (error.status === 409 || error.status === 410)
        ) {
          // The wheel moved, or the lease died — either way this watcher
          // is not driving.
          loseControl();
          return;
        }
        if (error instanceof Error && error.name === "AbortError") {
          return;
        }
        retireInput();
        fail("The input batch was refused");
      })
      .finally(() => {
        activePosts.delete(controller);
        if (inputFlight !== flight) {
          return;
        }
        inputFlight = undefined;
        if (unmounted || pending.length === 0 || !driving()) {
          return;
        }
        scheduleFlush();
      });
  }

  function scheduleFlush(): void {
    if (flushTimer !== undefined) {
      return;
    }
    // Every batch waits the spacing — moves, keys, pastes alike. A press
    // that bursts ahead of the interval reads as a stuck key on the
    // far side.
    const wait = Math.max(INPUT_FLUSH_MS - (Date.now() - lastFlushAt), 0);
    flushTimer = setTimeout(flushInput, wait);
  }

  function pushInput(event: DesktopInputEvent): void {
    if (
      !driving() ||
      releasing() ||
      Date.now() < cooldownUntil() ||
      unmounted
    ) {
      return;
    }
    if (epoch() === null) {
      loseControl();
      return;
    }
    // The newest adjacent move replaces the last — everything else is
    // ordered and every batch waits the spacing.
    if (event.kind === "move" && pending[pending.length - 1]?.kind === "move") {
      pending[pending.length - 1] = event;
    } else {
      if (pending.length >= INPUT_EVENTS_MAX) {
        return;
      }
      pending.push(event);
    }
    scheduleFlush();
  }

  // ---- the stream ----

  onMount(() => {
    setFeed(
      createBrowserFeed(session, {
        listener: {
          hello() {
            // A reconnect minted a new watcher — the old lease's drive,
            // pixels, posts and every queue under it died with it.
            resetEpoch();
            setPhase(null);
            setRevision(null);
          },
          state(state) {
            if (revision() !== state.revision) {
              // A new epoch — the old one's pixels, posts and queued
              // input are not its.
              resetEpoch();
            }
            if (state.phase === "off" || state.phase === "failed") {
              // The browser is gone — nothing it painted or queued is
              // owed the new state, same revision or not.
              resetEpoch();
            }
            setRevision(state.revision);
            setPhase(state.phase);
            setMine(state.mine);
            // The room's word on the drive clears the user's release,
            // and a lifecycle ask whose outcome the phase already shows
            // is settled — `202` only ever queued it.
            setReleasing(false);
            if (pendingKind !== undefined && actionSettled(pendingKind, state.phase)) {
              actionFlight = undefined;
              pendingKind = undefined;
              setActionBusy(false);
            }
            if (!(state.phase === "driving" && state.mine)) {
              retireInput();
            }
          },
          picture(picture) {
            // Only the current epoch's frame may paint, and only while
            // the browser is actually up — off and failed hold none.
            const current = phase();
            if (
              picture.revision === revision() &&
              (current === "watching" || current === "driving")
            ) {
              setJpeg(picture.jpeg);
            }
          },
        },
      }),
    );
    stage?.addEventListener("wheel", onWheel, { passive: false });
  });

  // A dead feed or a watcher swap loses the drive immediately.
  createEffect(() => {
    const f = feed();
    if (f === null) {
      return;
    }
    if (f.failure() !== null && f.failure() !== undefined) {
      const failure = f.failure();
      resetEpoch();
      setPhase(null);
      setRevision(null);
      fail(
        failure instanceof ApiProblem && isBudgetExhausted(failure)
          ? "The daily request budget is spent on the browser stream"
          : "The browser stream failed",
      );
      return;
    }
    if (f.state() === "closed" || f.watcher() === null) {
      // No stream, no watcher — nothing may paint or post.
      resetEpoch();
      setPhase(null);
      setRevision(null);
      return;
    }
  });

  onCleanup(() => {
    unmounted = true;
    if (cooldownTimer !== undefined) {
      clearTimeout(cooldownTimer);
      cooldownTimer = undefined;
    }
    stage?.removeEventListener("wheel", onWheel);
    // Closing the stream IS the release — the room drops the watcher
    // lease, its takeover and its queued commands when the feed dies.
    // The posts it answered die too — nothing lands on a dead panel.
    loseControl();
    for (const controller of activePosts) {
      controller.abort();
    }
    activePosts.clear();
    feed()?.dispose();
  });

  // ---- actions ----

  /** Whether the phase shows the ask's outcome — take drove, release
   *  stopped driving, start left off, stop returned to off. */
  function actionSettled(kind: string, phase: BrowserPhase): boolean {
    switch (kind) {
      case "take":
        return phase === "driving";
      case "release":
        return phase !== "driving";
      case "start":
        return phase !== "off" && phase !== "failed";
      case "stop":
        return phase === "off";
      default:
        return false;
    }
  }

  /** One lifecycle ask — `202` is queued, the state frame is the answer. */
  async function act(action: BrowserRequest["action"]): Promise<void> {
    const current = epoch();
    if (
      current === null ||
      actionFlight !== undefined ||
      Date.now() < cooldownUntil() ||
      unmounted
    ) {
      return;
    }
    const flight = { watcher: current.watcher, revision: current.revision };
    actionFlight = flight;
    pendingKind = action.kind;
    setActionBusy(true);
    const controller = new AbortController();
    activePosts.add(controller);
    try {
      await browserAction(
        session,
        {
          watcher: current.watcher,
          revision: current.revision,
          action,
        },
        controller.signal,
      );
    } catch (error) {
      if (unmounted || actionFlight !== flight) {
        return;
      }
      if (action.kind === "release") {
        // The release never left — the drive is still this panel's to
        // give, so input may go again.
        setReleasing(false);
      }
      if (error instanceof ApiProblem && error.status === 429) {
        applyRateLimit(error);
        return;
      }
      if (error instanceof Error && error.name === "AbortError") {
        return;
      }
      fail("The browser refused the action");
    } finally {
      activePosts.delete(controller);
      if (actionFlight === flight && !unmounted) {
        actionFlight = undefined;
        pendingKind = undefined;
        setActionBusy(false);
      }
    }
  }

  /**
   * The user's release: the queue dies instantly and nothing new types
   * until the room's next word — or until the release itself fails.
   */
  function release(): void {
    if (
      !driving() ||
      actionFlight !== undefined ||
      Date.now() < cooldownUntil()
    ) {
      return;
    }
    retireInput();
    setReleasing(true);
    void act({ kind: "release" });
  }

  function submitNav(): void {
    const value = navValue().trim();
    if (value === "") {
      return;
    }
    if (navKind() === "port") {
      // Strict digits only — `parseInt` forgiving "8080x" is a wrong port.
      if (!/^\d+$/.test(value)) {
        setNavInvalid(true);
        return;
      }
      const port = Number(value);
      if (port < 1 || port > 65535) {
        setNavInvalid(true);
        return;
      }
      void act({ kind: "tunnel", port });
    } else {
      // http(s) only — the daemon refuses a local address, and a
      // string that is no URL is no URL here either.
      let url: URL | undefined;
      try {
        url = new URL(value);
      } catch {
        url = undefined;
      }
      if (url === undefined || (url.protocol !== "http:" && url.protocol !== "https:")) {
        setNavInvalid(true);
        return;
      }
      void act({ kind: "navigate", url: value });
    }
    setNavInvalid(false);
    setNavValue("");
  }

  function submitViewport(): void {
    const choice = viewportChoice();
    if (choice === "custom") {
      const widthText = customWidth().trim();
      const heightText = customHeight().trim();
      if (!/^\d+$/.test(widthText) || !/^\d+$/.test(heightText)) {
        setSizeInvalid(true);
        return;
      }
      const width = Number(widthText);
      const height = Number(heightText);
      if (
        width < 1 ||
        height < 1 ||
        width > VIEWPORT_MAX_WIDTH ||
        height > VIEWPORT_MAX_HEIGHT
      ) {
        setSizeInvalid(true);
        return;
      }
      setSizeInvalid(false);
      void act({ kind: "viewport", width, height });
      return;
    }
    const preset = VIEWPORTS[Number.parseInt(choice.replace("preset", ""), 10)];
    if (preset !== undefined) {
      void act({ kind: "viewport", width: preset.width, height: preset.height });
    }
  }

  // ---- pointer / key / text onto the contained image ----

  /**
   * A DOM point inside the image's *content* box — the letterbox bars
   * `object-fit: contain` adds are not pixels the page can see.
   */
  function pagePoint(event: MouseEvent): { x: number; y: number } | null {
    if (image === undefined || image.naturalWidth === 0 || image.naturalHeight === 0) {
      return null;
    }
    const box = image.getBoundingClientRect();
    if (box.width === 0 || box.height === 0) {
      return null;
    }
    const scale = Math.min(
      box.width / image.naturalWidth,
      box.height / image.naturalHeight,
    );
    const contentWidth = image.naturalWidth * scale;
    const contentHeight = image.naturalHeight * scale;
    const left = box.left + (box.width - contentWidth) / 2;
    const top = box.top + (box.height - contentHeight) / 2;
    const x = Math.round((event.clientX - left) / scale);
    const y = Math.round((event.clientY - top) / scale);
    if (x < 0 || y < 0 || x >= image.naturalWidth || y >= image.naturalHeight) {
      return null;
    }
    return { x, y };
  }

  /** The last point that mapped inside the page — a drag's tail end. */
  let lastPoint: { x: number; y: number } | undefined;

  function onPointerMove(event: PointerEvent): void {
    if (!driving()) {
      return;
    }
    const point = pagePoint(event);
    if (point !== null) {
      lastPoint = point;
      pushInput({ kind: "move", x: point.x, y: point.y });
    }
  }

  function onPointerButton(event: PointerEvent, pressed: boolean): void {
    if (!driving()) {
      return;
    }
    event.preventDefault();
    const point = pagePoint(event);
    // A press only counts inside the page; a release outside it still
    // lands — at the last in-bounds point the drag left.
    const at = pressed ? point : (point ?? lastPoint);
    const button = WIRE_BUTTONS[event.button];
    if (at === null || at === undefined || button === undefined) {
      return;
    }
    if (pressed) {
      lastPoint = at;
    }
    pushInput({ kind: "button", button, pressed, x: at.x, y: at.y });
  }

  function onWheel(event: WheelEvent): void {
    if (!driving()) {
      return;
    }
    event.preventDefault();
    const point = pagePoint(event);
    if (point === null) {
      return;
    }
    const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? 400 : 1;
    const dx = Math.round(event.deltaX * unit);
    const dy = Math.round(event.deltaY * unit);
    if (dx !== 0 || dy !== 0) {
      pushInput({ kind: "scroll", x: point.x, y: point.y, delta_x: dx, delta_y: dy });
    }
  }

  function onKey(event: KeyboardEvent, pressed: boolean): void {
    if (!driving()) {
      return;
    }
    // Keys that belong to the page never reach the app's shortcuts.
    event.preventDefault();
    event.stopPropagation();
    if (event.repeat) {
      return;
    }
    pushInput({ kind: "key", code: event.code, key: event.key, pressed });
  }

  function onPaste(event: ClipboardEvent): void {
    if (!driving()) {
      return;
    }
    event.preventDefault();
    const text = event.clipboardData?.getData("text") ?? "";
    sendText(text);
  }

  /**
   * Text that is not a keystroke — paste, and the transient field mobile
   * keyboards type into — becomes press/release pairs per character,
   * CRLF and lone line breaks folded into Enter. The whole batch is
   * preflighted against the cap: a paste is all or nothing, never a
   * truncated secret.
   */
  function sendText(text: string): void {
    const events: DesktopInputEvent[] = [];
    // Scalars, not UTF-16 units — a for-of over the string never splits
    // a surrogate pair, and line breaks fold into Enter first.
    for (const char of text.replace(/\r\n?/g, "\n")) {
      const key = char === "\n" ? "Enter" : char;
      events.push({ kind: "key", code: key, key, pressed: true });
      events.push({ kind: "key", code: key, key, pressed: false });
      // The cap refuses the whole paste — never a truncated one.
      if (pending.length + events.length > INPUT_EVENTS_MAX) {
        fail("The paste is too large to send");
        return;
      }
    }
    if (events.length === 0) {
      return;
    }
    if (!driving() || releasing() || Date.now() < cooldownUntil() || unmounted) {
      return;
    }
    if (epoch() === null) {
      loseControl();
      return;
    }
    pending.push(...events);
    scheduleFlush();
  }

  function onTextSink(event: InputEvent): void {
    if (!driving()) {
      return;
    }
    const data = (event as InputEvent).data;
    if (data !== null && data !== undefined && data !== "") {
      sendText(data);
    }
    // The sink is a transient channel, never a value that persists.
    if (textSink !== undefined) {
      textSink.value = "";
    }
  }

  // ---- what the bar says ----

  function stateLabel(): string {
    const current = phase();
    const stream = feed()?.state() ?? "connecting";
    if (stream === "connecting" || stream === "reconnecting") {
      return "Connecting…";
    }
    if (stream === "failed") {
      return "The browser stream failed";
    }
    if (current === null) {
      return "Waiting for the browser's state…";
    }
    if (current === "off") {
      return "Browser is off";
    }
    if (current === "failed") {
      return "The browser failed";
    }
    if (current === "watching") {
      return "Browser is on";
    }
    if (current === "driving") {
      return mine() ? "You are driving" : "Someone is driving";
    }
    return "Working…";
  }

  const canStart = () => phase() === "off" || phase() === "failed";
  const canTake = () =>
    phase() === "watching" || (phase() === "driving" && !mine());
  // While this panel drives, stopping the browser under it is not
  // offered — Release is the exit; Stop is for watching and failed.
  const canStop = () => phase() === "watching" || phase() === "failed";
  const ready = () =>
    epoch() !== null &&
    !actionBusy() &&
    !releasing() &&
    Date.now() >= cooldownUntil();

  return (
    <div class={styles.wrapper}>
      <div class={styles.bar}>
        <span class={styles.state}>{stateLabel()}</span>
        <div class={styles.actions}>
          <Show when={canStart()}>
            <button
              type="button"
              class={styles.action}
              disabled={!ready()}
              onClick={() => void act({ kind: "start" })}
            >
              Start browser
            </button>
          </Show>
          <Show when={canTake()}>
            <button
              type="button"
              class={styles.action}
              disabled={!ready()}
              onClick={() => void act({ kind: "take" })}
            >
              Take over
            </button>
          </Show>
          <Show when={driving()}>
            <button
              type="button"
              class={styles.action}
              disabled={!ready()}
              onClick={release}
            >
              Release
            </button>
          </Show>
          <Show when={driving()}>
            <button
              type="button"
              class={styles.action}
              onClick={() => textSink?.focus()}
            >
              Keyboard
            </button>
          </Show>
          <Show when={canStop()}>
            <Show
              when={stopConfirm()}
              fallback={
                <button
                  type="button"
                  class={styles.action}
                  disabled={!ready()}
                  onClick={() => setStopConfirm(true)}
                >
                  Stop browser
                </button>
              }
            >
              <button
                type="button"
                class={cx(styles.action, styles.actionDanger)}
                disabled={!ready()}
                onClick={() => {
                  setStopConfirm(false);
                  void act({ kind: "stop" });
                }}
              >
                Confirm stop
              </button>
              <button
                type="button"
                class={styles.action}
                onClick={() => setStopConfirm(false)}
              >
                Cancel
              </button>
            </Show>
          </Show>
        </div>
      </div>

      <div
        ref={stage}
        class={cx(styles.stage, driving() && styles.driving)}
        tabIndex={driving() ? 0 : -1}
        onPointerMove={onPointerMove}
        onPointerDown={(event) => {
          if (driving()) {
            stage?.focus();
            // Capture keeps a drag honest: the release lands here even
            // if the pointer slips off the image mid-gesture.
            event.currentTarget.setPointerCapture(event.pointerId);
          }
          onPointerButton(event, true);
        }}
        onPointerUp={(event) => onPointerButton(event, false)}
        onPointerCancel={(event) => onPointerButton(event, false)}
        onKeyDown={(event) => onKey(event, true)}
        onKeyUp={(event) => onKey(event, false)}
        onPaste={onPaste}
        onContextMenu={(event) => {
          if (driving()) {
            event.preventDefault();
          }
        }}
      >
        <Show when={jpeg() !== null}>
          <img
            ref={image}
            class={styles.page}
            src={`data:image/jpeg;base64,${jpeg()}`}
            alt="The session's browser"
            draggable={false}
          />
        </Show>
        <Show when={jpeg() === null}>
          <div class={styles.empty} aria-hidden="true" />
        </Show>
        {/*
          * Mobile keyboards type into a real input, not a keydown — the
          * transient sink takes their text and hands it to sendText.
          * Its own key and paste events are swallowed here so text
          * never counts twice.
          */}
        <Show when={driving()}>
          <input
            ref={textSink}
            class={styles.textSink}
            type="text"
            autocomplete="off"
            autocapitalize="off"
            aria-label="Type into the session's browser"
            onInput={onTextSink}
            onKeyDown={(event) => event.stopPropagation()}
            onKeyUp={(event) => event.stopPropagation()}
            onPaste={(event) => event.stopPropagation()}
          />
        </Show>
      </div>

      <Show when={driving()}>
        <form
          class={styles.controls}
          onSubmit={(event) => {
            event.preventDefault();
            submitNav();
          }}
        >
          <div class={styles.field}>
            <label class={styles.fieldLabel} for="browser-nav-kind">Open</label>
            <select
              id="browser-nav-kind"
              class={styles.select}
              value={navKind()}
              onChange={(event) =>
                setNavKind(event.currentTarget.value === "port" ? "port" : "address")
              }
            >
              <option value="address">Address</option>
              <option value="port">Local port</option>
            </select>
            <input
              class={styles.input}
              type="text"
              autocomplete="off"
              spellcheck={false}
              value={navValue()}
              placeholder={navKind() === "port" ? "3000" : "https://example.com"}
              aria-label="Page address or local port"
              aria-invalid={navInvalid()}
              onInput={(event) => {
                setNavValue(event.currentTarget.value);
                setNavInvalid(false);
              }}
            />
            <button
              type="submit"
              class={styles.action}
              disabled={!ready()}
              onClick={submitNav}
            >
              Open
            </button>
          </div>
          <div class={styles.field}>
            <label class={styles.fieldLabel} for="browser-viewport">Size</label>
            <select
              id="browser-viewport"
              class={styles.select}
              value={viewportChoice()}
              onChange={(event) => setViewportChoice(event.currentTarget.value)}
            >
              <For each={VIEWPORTS}>
                {(preset, index) => (
                  <option value={`preset${index()}`}>{preset.label}</option>
                )}
              </For>
              <option value="custom">Custom</option>
            </select>
            <Show when={viewportChoice() === "custom"}>
              <input
                class={cx(styles.input, styles.inputNarrow)}
                type="number"
                min="1"
                max={VIEWPORT_MAX_WIDTH}
                value={customWidth()}
                aria-label="Width"
                aria-invalid={sizeInvalid()}
                onInput={(event) => {
                  setCustomWidth(event.currentTarget.value);
                  setSizeInvalid(false);
                }}
              />
              <span class={styles.fieldLabel}>×</span>
              <input
                class={cx(styles.input, styles.inputNarrow)}
                type="number"
                min="1"
                max={VIEWPORT_MAX_HEIGHT}
                value={customHeight()}
                aria-label="Height"
                aria-invalid={sizeInvalid()}
                onInput={(event) => {
                  setCustomHeight(event.currentTarget.value);
                  setSizeInvalid(false);
                }}
              />
            </Show>
            <button
              type="button"
              class={styles.action}
              onClick={() => submitViewport()}
            >
              Resize
            </button>
          </div>
        </form>
      </Show>
    </div>
  );
}
