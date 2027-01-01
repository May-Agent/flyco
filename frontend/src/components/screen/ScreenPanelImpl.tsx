/**
 * The live desktop: an AV1 stream decoded by WebCodecs onto a canvas,
 * with a takeover that turns the same surface into the machine's input.
 *
 * Watching and driving are separate claims. Watching is the SSE stream —
 * it opens the moment the panel mounts and the watcher lease it mints is
 * what turns the daemon's encoder on. Driving is a `POST /desktop/takeover`
 * naming that lease; while it holds, pointer, wheel and key events on the
 * canvas are batched into `POST /desktop/input` calls. The room enforces
 * single-driver — a takeover clears every other watcher's flag — so this
 * panel never has to negotiate; a refused input is how it learns the
 * wheel moved.
 *
 * Pointer coordinates are CSS pixels over a letterboxed canvas; the
 * desktop is fixed-resolution, so every event is scaled by the ratio of
 * the rendered box to the decoded frame size before it leaves.
 */
import {
  createEffect,
  createSignal,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import { desktopInput, desktopTakeover } from "../../api/client";
import { createDesktopFeed, type DesktopFeed } from "../../api/desktop";
import { ApiProblem } from "../../api/problem";
import type { SessionRelay } from "../../api/relay";
import type { DesktopInputEvent, DesktopStatus } from "../../api/wire";
import {
  DesktopDecoder,
  desktopDecodeSupported,
} from "../../lib/desktopDecoder";
import { cx } from "../../lib/cx";
import ScreenSwitch from "./ScreenSwitch";
import styles from "./ScreenPanel.module.css";

export interface ScreenPanelImplProps {
  sessionId: string;
  relay: SessionRelay;
  /** Performs the session's screen enable/disable — the toolbar switch. */
  onComputerUse: (sessionId: string, enabled: boolean) => Promise<void>;
  onError: (error: unknown) => void;
}

/** How long pointer positions sit before they are sent as one batch. */
const INPUT_FLUSH_MS = 50;

/** A `MouseEvent.button`/`buttons` index that names a wire button. */
const WIRE_BUTTONS = ["left", "middle", "right", "back", "forward"] as const;

interface DesktopGeometry {
  width: number;
  height: number;
}

export default function ScreenPanelImpl(props: ScreenPanelImplProps) {
  // Keyed on the session: switching sessions unmounts this whole panel
  // (releasing a held lease against the old session) and builds one
  // fresh feed for the new one — nothing carries over.
  return (
    <Show when={props.sessionId} keyed>
      {(id) => (
        <SessionScreen
          sessionId={id}
          relay={props.relay}
          onComputerUse={props.onComputerUse}
          onError={props.onError}
        />
      )}
    </Show>
  );
}

function SessionScreen(props: ScreenPanelImplProps) {
  let canvas: HTMLCanvasElement | undefined;
  let stage: HTMLDivElement | undefined;
  // The session this mount talks to — the keyed wrapper guarantees it
  // never changes while this component lives.
  const session = props.sessionId;

  // Whether this browser can decode the stream at all; `null` is "checking".
  const [supported, setSupported] = createSignal<boolean | null>(null);
  // The decoder's last-known frame size — input events scale against it.
  const [geometry, setGeometry] = createSignal<DesktopGeometry | null>(null);
  // The lease identity this panel drives under — session plus watcher,
  // captured at the takeover's POST. `drive` is compared by identity,
  // so a release-then-reacquire of the same watcher id can never let
  // the old lease's effects land on the new one.
  type Drive = { session: string; watcher: number };
  const [drive, setDrive] = createSignal<Drive>();
  const driving = () => drive() !== undefined;
  // Whether the stream has delivered at least one frame since the last
  // reset — until then the canvas shows a status line, not a black box.
  const [painted, setPainted] = createSignal(false);
  // The decoder's complaint, surfaced inline until a keyframe clears it.
  const [decodeError, setDecodeError] = createSignal<string | null>(null);
  const [takeoverBusy, setTakeoverBusy] = createSignal(false);

  // ---- state folded out of the session's relay events ----

  const [status, setStatus] = createSignal<{
    status: DesktopStatus;
    detail: string | null;
  } | null>(null);
  /** Whether anyone drives — `desktop_takeover` is the room's truth. */
  const [held, setHeld] = createSignal(false);

  // `processed` tracks how far the fold has read — `events` changes on
  // every frame, not just desktop ones, so re-reading history is skipped.
  let processed = 0;
  createEffect(() => {
    const events = props.relay.events();
    for (let i = processed; i < events.length; i += 1) {
      const entry = events[i];
      if (entry === undefined) {
        continue;
      }
      const event = entry.event;
      if (event.type === "desktop_state") {
        setStatus({ status: event.status, detail: event.detail ?? null });
      } else if (event.type === "desktop_takeover") {
        setHeld(event.active);
        if (!event.active) {
          // The room says nobody drives — whatever this lease believed,
          // it is not behind the wheel anymore.
          loseControl();
        }
      }
    }
    processed = events.length;
  });

  // ---- the stream and decoder ----

  const decoder = new DesktopDecoder({
    onFrame(frame) {
      const ctx = canvas?.getContext("2d");
      if (ctx === undefined || ctx === null || canvas === undefined) {
        frame.close();
        return;
      }
      const size = { width: frame.displayWidth, height: frame.displayHeight };
      const known = geometry();
      if (known === null || known.width !== size.width || known.height !== size.height) {
        canvas.width = size.width;
        canvas.height = size.height;
        setGeometry(size);
      }
      ctx.drawImage(frame, 0, 0);
      frame.close();
      setPainted(true);
      setDecodeError(null);
    },
    onError(error) {
      setDecodeError(
        error instanceof Error ? error.message : "the stream could not be decoded",
      );
      setPainted(false);
    },
  });

  /**
   * The canvas holds the dead stream's last frame — a reconnect, a
   * resync or a disconnect has to blank the actual pixels and the
   * geometry input scaled against, not just the "painted" flag.
   */
  function clearScreen(): void {
    if (canvas !== undefined) {
      canvas.width = 0;
      canvas.height = 0;
    }
    setGeometry(null);
    setPainted(false);
  }

  const [feed, setFeed] = createSignal<DesktopFeed | null>(null);
  let unmounted = false;

  // The watcher the stream reports, or a feed failure, decides whether
  // this panel may still drive — a null/changed watcher or a dead feed
  // drops the drive immediately (not on the next key press).
  createEffect(() => {
    const f = feed();
    if (f === null) {
      return;
    }
    const watcher = f.watcher();
    const failed = f.failure() !== null && f.failure() !== undefined;
    const held = drive();
    if (failed || watcher === null) {
      // A dead stream's pixels are not its successor's — the frame, the
      // geometry and the drive all end here.
      decoder.reset();
      clearScreen();
    }
    if (failed || (held !== undefined && watcher !== held.watcher)) {
      loseControl();
    }
  });

  onMount(() => {
    void desktopDecodeSupported().then((ok) => {
      if (unmounted) {
        return;
      }
      setSupported(ok);
      if (!ok) {
        return;
      }
      setFeed(
        createDesktopFeed(session, {
          listener: {
            hello(hello) {
              // A reconnect minted a new watcher — the old lease's takeover died
              // with it, and the decoder restarts at the next keyframe anyway.
              // The hello's takeover flag is also the room's freshest word on
              // whether anyone drives, ahead of the relay's fold catching up.
              loseControl();
              if (!Number.isFinite(inputCooldownUntil)) inputCooldownUntil = 0;
              setHeld(hello.takeover);
              decoder.reset();
              clearScreen();
            },
            chunk(data, keyframe) {
              decoder.push(data, keyframe);
            },
            resync() {
              decoder.reset();
              clearScreen();
            },
          },
        }),
      );
    });
    // Wheel listeners default to passive, where preventDefault is a no-op —
    // while driving, the page scrolling under the cursor is exactly the
    // thing the wheel event is supposed to be replacing.
    stage?.addEventListener("wheel", onWheel, { passive: false });
  });

  onCleanup(() => {
    unmounted = true;
    stage?.removeEventListener("wheel", onWheel);
    const currentFeed = feed();
    // Releasing the panel releases the wheel: the room drops takeover when
    // the watcher lapses anyway, but asking first keeps the screen honest
    // rather than waiting out the lease — and it has to happen before
    // `dispose`, which forgets the watcher id this request names.
    const heldDrive = drive();
    if (heldDrive !== undefined && currentFeed !== null) {
      const watcher = currentFeed.watcher();
      if (watcher !== null && watcher === heldDrive.watcher) {
        void desktopTakeover(heldDrive.session, { watcher, active: false }).catch(
          () => {},
        );
      }
    }
    loseControl();
    currentFeed?.dispose();
    decoder.dispose();
  });

  // ---- input ----

  const pending: DesktopInputEvent[] = [];
  let flushTimer: ReturnType<typeof setTimeout> | undefined;
  // Monotonic ticket: every takeover/release/loseControl bumps it, so
  // a promise resolving late knows its lease is already dead.
  let ticket = 0;
  // The flight's identity: a settled promise's late callbacks only act
  // while the token they closed over is still the flight — a release
  // and reacquire inside one wait never lets the old lease's effects
  // land on the new one.
  // while the token they closed over is still the flight — a release
  // and reacquire inside one wait never lets the old lease's effects
  // land on the new one.
  let inputFlight: { drive: Drive } | undefined;
  // A 429's Retry-After deadline — while it runs, no input leaves and
  // the backlog is already gone.
  let inputCooldownUntil = 0;

  /** Drops every queued, timed and in-flight piece of input state —
   *  the flight token is replaced so a late `.finally` finds nothing
   *  to act on. */
  function retireInput(): void {
    if (flushTimer !== undefined) {
      clearTimeout(flushTimer);
      flushTimer = undefined;
    }
    pending.length = 0;
    inputFlight = undefined;
  }

  /** The lease is gone: the buffered, timed and in-flight input with
   *  it. */
  function loseControl(): void {
    ticket += 1;
    setTakeoverBusy(false);
    retireInput();
    setDrive(undefined);
  }

  function flushInput(): void {
    if (flushTimer !== undefined) {
      clearTimeout(flushTimer);
      flushTimer = undefined;
    }
    // Never during a takeover or release, never inside a cooldown,
    // never twice in flight.
    if (
      inputFlight !== undefined ||
      pending.length === 0 ||
      unmounted ||
      takeoverBusy() ||
      Date.now() < inputCooldownUntil
    ) {
      return;
    }
    const held = drive();
    // The lease must still exist — and it must still be this watcher's
    // on this stream.
    if (held === undefined) {
      pending.length = 0;
      return;
    }
    if (feed()?.watcher() !== held.watcher) {
      loseControl();
      return;
    }
    const flight = { drive: held };
    inputFlight = flight;
    const events = pending.splice(0, pending.length);
    void desktopInput(held.session, { watcher: held.watcher, events })
      .catch((error: unknown) => {
        if (unmounted) {
          return;
        }
        if (error instanceof ApiProblem && error.status === 429) {
          // A wait, not a transport error — honored even if this flight
          // already lost the lease: the backlog is dead (it names a
          // screen state the wait moved past) and nothing sends until
          // Retry-After passes. No header means block until the next
          // reconnect or a real failure clears it.
          retireInput();
          inputCooldownUntil =
            error.retryAfterMs !== undefined
              ? Math.max(inputCooldownUntil, Date.now() + error.retryAfterMs)
              : Number.POSITIVE_INFINITY;
          props.onError(error);
          return;
        }
        if (inputFlight !== flight || drive() !== held) {
          return;
        }
        if (error instanceof ApiProblem && (error.status === 409 || error.status === 410)) {
          // 409: another watcher drives — the wheel moved. 410: our lease
          // died — a reconnect is already minting a new one. Either way
          // this watcher is no longer driving.
          loseControl();
          return;
        }
        // Any other failure: the backlog aimed at a screen state that
        // is gone — drop it rather than replay stale gestures.
        retireInput();
        props.onError(error);
      })
      .finally(() => {
        if (inputFlight !== flight) {
          return;
        }
        inputFlight = undefined;
        if (unmounted || pending.length === 0 || drive() !== held) {
          return;
        }
        if (pending.some((event) => event.kind !== "move")) {
          flushInput();
        } else if (flushTimer === undefined) {
          flushTimer = setTimeout(flushInput, INPUT_FLUSH_MS);
        }
      });
  }

  function pushInput(event: DesktopInputEvent): void {
    const held = drive();
    if (
      held === undefined ||
      takeoverBusy() ||
      Date.now() < inputCooldownUntil
    ) {
      return;
    }
    if (feed()?.watcher() !== held.watcher) {
      loseControl();
      return;
    }
    // A move is only worth its latest value — collapse a backlog of them.
    if (event.kind === "move") {
      for (let i = pending.length - 1; i >= 0; i -= 1) {
        if (pending[i]?.kind === "move") {
          pending.splice(i, 1);
        }
      }
    }
    pending.push(event);
    if (inputFlight === undefined && flushTimer === undefined) {
      flushTimer = setTimeout(flushInput, INPUT_FLUSH_MS);
    }
  }

  /** Maps a DOM pointer position onto desktop pixel coordinates. */
  function desktopPoint(event: MouseEvent): { x: number; y: number } | null {
    const size = geometry();
    if (size === null || canvas === undefined) {
      return null;
    }
    const box = canvas.getBoundingClientRect();
    if (box.width === 0 || box.height === 0) {
      return null;
    }
    const x = Math.round(((event.clientX - box.left) / box.width) * size.width);
    const y = Math.round(((event.clientY - box.top) / box.height) * size.height);
    return {
      x: Math.min(Math.max(x, 0), size.width - 1),
      y: Math.min(Math.max(y, 0), size.height - 1),
    };
  }

  function onPointerMove(event: PointerEvent): void {
    if (!driving()) {
      return;
    }
    const point = desktopPoint(event);
    if (point !== null) {
      pushInput({ kind: "move", x: point.x, y: point.y });
    }
  }

  function onPointerButton(event: PointerEvent, pressed: boolean): void {
    if (!driving()) {
      return;
    }
    event.preventDefault();
    const point = desktopPoint(event);
    const button = WIRE_BUTTONS[event.button];
    if (point === null || button === undefined) {
      return;
    }
    pushInput({ kind: "button", button, pressed, x: point.x, y: point.y });
    flushInput();
  }

  function onWheel(event: WheelEvent): void {
    if (!driving()) {
      return;
    }
    event.preventDefault();
    const point = desktopPoint(event);
    if (point === null) {
      return;
    }
    // deltaMode: 0 = pixels, 1 = lines, 2 = pages.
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
    event.preventDefault();
    // The X server typematics a held key on its own; repeats would double it.
    if (event.repeat) {
      return;
    }
    pushInput({ kind: "key", code: event.code, key: event.key, pressed });
    flushInput();
  }

  // ---- takeover ----

  async function takeOver(): Promise<void> {
    const watcher = feed()?.watcher() ?? null;
    if (watcher === null || takeoverBusy()) {
      return;
    }
    // Nothing flies while the flip is being asked — buffered or held
    // input under the old (non)driver dies.
    const mine = ++ticket;
    retireInput();
    setTakeoverBusy(true);
    try {
      await desktopTakeover(session, { watcher, active: true });
      // A late resolve must not arm a lease the stream already dropped,
      // a watcher a reconnect already replaced, or a call that was
      // superseded while it waited — but the POST did land, so the
      // lease it flipped is real: release the watcher it named, once.
      if (unmounted || feed()?.watcher() !== watcher) {
        void desktopTakeover(session, { watcher, active: false }).catch(() => {});
        return;
      }
      // A relay release invalidates the request, not the watcher. Releasing
      // again could revoke a newer acquisition on this same connection.
      if (mine !== ticket) return;
      setDrive({ session, watcher });
      stage?.focus();
    } catch (error) {
      if (unmounted || mine !== ticket) {
        return;
      }
      if (error instanceof ApiProblem && error.status === 410) {
        props.onError(
          "the screen connection dropped just as takeover was requested — try again once it reconnects",
        );
      } else {
        props.onError(error);
      }
    } finally {
      if (!unmounted && mine === ticket) {
        setTakeoverBusy(false);
      }
    }
  }

  async function release(): Promise<void> {
    if (takeoverBusy()) {
      return;
    }
    const held = drive();
    if (held === undefined || feed()?.watcher() !== held.watcher) {
      loseControl();
      return;
    }
    // The wheel is handed back BEFORE the POST lands: nothing queued or
    // captured under the old lease may send once release is underway.
    const mine = ++ticket;
    retireInput();
    setDrive(undefined);
    setTakeoverBusy(true);
    try {
      await desktopTakeover(held.session, { watcher: held.watcher, active: false });
    } catch (error) {
      if (unmounted || mine !== ticket) {
        return;
      }
      if (error instanceof ApiProblem && error.status === 410) {
        // Releasing a lease that already lapsed is the success case.
      } else {
        // The room still believes this watcher drives — restoring the
        // drive keeps a real Release on screen to retry with rather
        // than silently abandoning a held lease.
        if (drive() === undefined && feed()?.watcher() === held.watcher) {
          setDrive(held);
        }
        props.onError(error);
      }
    } finally {
      if (!unmounted && mine === ticket) {
        setTakeoverBusy(false);
      }
    }
  }

  // ---- what the banner says ----

  function banner(): string | null {
    if (supported() === false) {
      return "This browser cannot decode AV1 — the screen needs a browser with WebCodecs.";
    }
    const lifecycle = status();
    if (lifecycle?.status === "failed") {
      return lifecycle.detail ?? "The desktop failed to start.";
    }
    const currentFeed = feed();
    const stream = currentFeed?.state() ?? "connecting";
    if (currentFeed?.failure() !== null && currentFeed?.failure() !== undefined) {
      return "The screen stream failed.";
    }
    if (stream === "failed") {
      return "The screen stream failed.";
    }
    if (stream === "connecting") {
      return "Connecting to the screen…";
    }
    if (stream === "reconnecting") {
      return "Reconnecting to the screen…";
    }
    if (stream === "closed") {
      return "Paused while this tab is hidden.";
    }
    if (!painted()) {
      if (decodeError() !== null) {
        return `The stream could not be decoded (${decodeError()}) — waiting for the next keyframe.`;
      }
      if (lifecycle?.status === "starting") {
        return "The machine is bringing its desktop up.";
      }
      return "Waiting for the first frame…";
    }
    return null;
  }

  return (
    <div class={styles.wrapper}>
      <div class={styles.bar}>
        <span class={styles.state}>
          {driving()
            ? "You are driving"
            : held()
              ? "The screen is being driven"
              : "Watching"}
        </span>
        <Show
          when={driving()}
          fallback={
            <button
              type="button"
              class={styles.drive}
              disabled={takeoverBusy() || (feed()?.watcher() ?? null) === null}
              title={
                (feed()?.watcher() ?? null) === null
                  ? "The stream is reconnecting"
                  : "Take control of the machine's desktop"
              }
              onClick={() => void takeOver()}
            >
              Take over
            </button>
          }
        >
          <button
            type="button"
            class={styles.drive}
            disabled={takeoverBusy()}
            onClick={() => void release()}
          >
            Release
          </button>
        </Show>
        <Show when={!driving() && !held()}>
          <ScreenSwitch
            sessionId={session}
            enabled={true}
            disabled={takeoverBusy()}
            onComputerUse={props.onComputerUse}
            onError={props.onError}
          />
        </Show>
      </div>
      <div
        ref={stage}
        class={cx(styles.stage, driving() && styles.driving)}
        tabIndex={driving() ? 0 : -1}
        onPointerMove={onPointerMove}
        onPointerDown={(event) => {
          if (driving()) {
            stage?.focus();
            // Capture keeps a drag honest: the release lands here even if
            // the pointer slips off the canvas mid-gesture.
            event.currentTarget.setPointerCapture(event.pointerId);
          }
          onPointerButton(event, true);
        }}
        onPointerUp={(event) => onPointerButton(event, false)}
        onKeyDown={(event) => onKey(event, true)}
        onKeyUp={(event) => onKey(event, false)}
        onContextMenu={(event) => {
          if (driving()) {
            event.preventDefault();
          }
        }}
      >
        <canvas ref={canvas} class={styles.canvas} />
        <Show when={banner() !== null}>
          <div class={styles.banner}>{banner()}</div>
        </Show>
      </div>
      <Show when={driving()}>
        <p class={styles.hint}>
          Clicks and keys go to the machine. Combos the browser keeps —
          ⌘W, ⌘T — still do.
        </p>
      </Show>
    </div>
  );
}
