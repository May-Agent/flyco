/**
 * The session (docs/ux.md §9).
 *
 * Three parts and nothing else: a header saying what this session is and
 * how it is doing, a transcript of everything that has happened, and a
 * composer to say the next thing. Everything occasional — the terminal, the
 * working tree, the machine, the `.env` — is in a drawer that starts
 * closed, so the conversation gets the width.
 *
 * The page holds no state the relay already has. Status, transcript,
 * approvals, usage and the provisioning timeline are all folded from one
 * event list (src/lib/transcript.ts, src/lib/status.ts), so two things on
 * screen can never disagree about what happened.
 */
import { useNavigate, useParams } from "@solidjs/router";
import {
  Match,
  Show,
  Switch,
  createEffect,
  createMemo,
  createSignal,
  on,
  onCleanup,
} from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import { Dynamic } from "solid-js/web";
import { cx } from "../lib/cx";
import { createQuery } from "../lib/query";
import {
  AlertTriangle,
  Archive,
  CircleSlash,
  Clock,
  PauseCircle,
  RefreshCw,
  Wallet,
  WifiOff,
} from "lucide-solid";
import ApprovalPrompt from "../components/ApprovalPrompt";
import { BudgetRaise } from "../components/BudgetPicker";
import ConfirmDialog from "../components/ConfirmDialog";
import MayActions from "../components/MayActions";
import ModelChip from "../components/ModelChip";
import ModeChip from "../components/ModeChip";
import ProblemNotice from "../components/ProblemNotice";
import { useReadiness } from "../components/Readiness";
import ContextRing, { type SessionTotals } from "../components/ContextRing";
import SessionComposer, { type SessionCommand } from "../components/SessionComposer";
import SessionPlusMenu from "../components/SessionPlusMenu";
import SessionDrawer from "../components/SessionDrawer";
import SessionHeader from "../components/SessionHeader";
import { useSessions } from "../components/SessionNav";
import SwarmPanel from "../components/SwarmPanel";
import Transcript, { ProvisioningTimeline } from "../components/Transcript";
import {
  addSessionRepo,
  archiveSession,
  decideApproval,
  getSession,
  getSessionMachine,
  keepSessionAwake,
  resumeSession,
  startSessionMachine,
  stopSessionMachine,
  updateSession,
  type ModelChoice,
  type ModelOption,
  type PermissionMode,
} from "../api/client";
import { ApiProblem } from "../api/problem";
import type {
  ContextUsage,
  ContextWindow,
  MayTimelineMarker,
  MayWorkSection,
  UsageWindow,
} from "../api/wire";
import { isMayTimelineMarker } from "../api/wire";
import type { MayModes } from "../api/client";
import { createSessionRelay } from "../api/relay";
import { retainedMayHistory } from "../lib/mayTimeline";
import type { HarnessCommand } from "../api/wire";
import { formatTimeOfDay } from "../lib/dates";
import { reposLabel } from "../lib/repos";
import { PROVIDER_LABEL } from "../lib/providers";
import { modesFor } from "../lib/modes";
import { orderedWindows } from "../lib/planUsage";
import { dollarsToUsdMicros, usdMicrosToDollars } from "../lib/money";
import { shellCommandIn } from "../lib/shell";
import {
  REFUSING,
  deriveStatus,
  liveSignalsFrom,
  sessionNotice,
  type NoticeIcon,
  type StatusView,
} from "../lib/status";
import {
  foldTranscript,
  pendingApprovals,
  type TranscriptItem,
  type RetainedTimeline,
} from "../lib/transcript";
import { foldSwarmState } from "../lib/swarm";
import styles from "./SessionDetail.module.css";

/**
 * How often the clock the page renders against advances.
 *
 * The provisioning timeline counts the stage it is waiting on, and the
 * status pill counts how long a machine has been building. One second is
 * the smallest unit either of them prints.
 */
const TICK_MS = 1000;

/**
 * The session page, as one instance per session.
 *
 * The router keeps a route's component mounted across a change of its
 * parameters, and almost everything on this page is state about one
 * session: the relay's own connection and its events, the transcript
 * store folded from them, the drawer's tab, the composer's draft. Bound
 * once at setup, they went on describing the session that was open when
 * the page first mounted while the header — which reads a query keyed on
 * the parameter — described the one that was clicked. Keying the instance
 * on the id is the reset: a new session is a new page.
 */
export default function SessionDetail() {
  const params = useParams<{ id: string }>();
  return (
    <Show when={params.id} keyed>
      {(id) => <SessionView id={id} />}
    </Show>
  );
}

/** One session's page, for the id it was mounted with. */
function SessionView(props: { id: string }) {
  const navigate = useNavigate();
  const readiness = useReadiness();
  const { syncSession } = useSessions();
  const [session, { refetch: refetchSession, mutate: mutateSession }] = createQuery(
    () => props.id,
    getSession,
  );
  const [machine, { refetch: refetchMachine }] = createQuery(() => props.id, getSessionMachine);

  createEffect(
    on(session, (current) => {
      if (current !== undefined) {
        syncSession(current);
      }
    }),
  );

  const relay = createSessionRelay(props.id);
  let disposed = false;
  onCleanup(() => {
    disposed = true;
    relay.dispose();
  });

  const [now, setNow] = createSignal(Date.now());
  const ticker = setInterval(() => setNow(Date.now()), TICK_MS);
  onCleanup(() => clearInterval(ticker));

  /**
   * How many times the room has said something that changes the machine
   * or the session it serves.
   *
   * Both are fetched once and would otherwise stay as they were read: the
   * header would go on quoting a rate for a machine the session was moved
   * off, or one that was released when the session failed (issue #135),
   * and a session that failed while the page was open would keep its
   * provisioning timeline ticking until a reload. A `machine_changed`
   * frame says the session moved; a `session_state_changed` frame says the
   * lifecycle moved — the session row carries the new state and its
   * failure reason, and the machine follows it into `deallocated` or
   * `destroyed`. Counting them rather than watching the last one means two
   * changes in a row are two refetches.
   */
  const machineNews = createMemo(
    () =>
      relay
        .events()
        .filter(
          ({ event }) =>
            event.type === "machine_changed" ||
            event.type === "session_state_changed" ||
            // A repository landed mid-session: the header's checkout list
            // and the drawer's diff selector both read `session.repos`,
            // which is stale until re-fetched.
            event.type === "repo_added" ||
            // The Screen tab switches between setup and the live desktop.
            event.type === "computer_use_changed",
        ).length,
  );
  createEffect(
    on(
      machineNews,
      () => {
        void refetchMachine();
        void refetchSession();
      },
      { defer: true },
    ),
  );

  /**
   * When the session stopped being built, for the timeline to stop at.
   *
   * A session that is no longer provisioning and never reached `ready` did
   * not finish: failing stamps `last_active_unix` as it records the
   * reason, and archiving stamps it as it releases the machine, so either
   * way that is the instant the build ended. A spinner past it is the page
   * claiming something is still happening.
   */
  const stoppedAtUnix = createMemo(() => {
    const current = session();
    if (current === undefined || current.state === "provisioning") {
      return null;
    }
    return current.state === "active" || current.state === "paused"
      ? null
      : current.last_active_unix;
  });

  /**
   * Whether a machine is being built and the room has not yet said so.
   *
   * The prompt reaches the room before the queue reaches the job, so for
   * the first seconds the transcript holds the user's message and nothing
   * else; a page that showed the timeline only over an empty transcript
   * went blank exactly then.
   */
  const awaitingFirstStage = createMemo(
    () =>
      session()?.state === "provisioning" &&
      !transcript.some((item) => item.kind === "provisioning"),
  );

  /**
   * The transcript as a store, reconciled into place once per frame.
   *
   * Two things about why it is built this way rather than as a memo of
   * `foldTranscript(relay.events())`:
   *
   * - A fresh array every delta means `<For>` keys nothing: every row is a
   *   new object, so the whole column unmounts and remounts on every token.
   *   That is what made streaming expensive, and — because remounting
   *   resets the scroll position — what threw a reading user back to the
   *   top. `reconcile` keys rows by `TranscriptItem.key` and patches them
   *   in place, so a streamed paragraph is the same DOM node before and
   *   after its next delta.
   * - Folding is work, and the relay can deliver a burst of deltas inside
   *   one frame. Batching the fold onto `requestAnimationFrame` keeps it
   *   to once a frame without dropping a single event: the callback reads
   *   the event list as it stands when the frame fires.
   */
  /**
   * The retained rows the newest `may_rewound` splice restored —
   * `{marker, entries}` bound to the exact marker object the read
   * answered, so a marker that is not it still clears the cut's rows
   * without them.
   */
  const [retainedTimeline, setRetainedTimeline] = createSignal<
    RetainedTimeline | undefined
  >();
  /** The retained read's own state — loading, or a failure and its wait. */
  const [rewindSync, setRewindSync] = createSignal<
    | { state: "loading" }
    | { state: "error"; message: string; retryAfterMs: number | undefined }
    | undefined
  >();
  let rewindRetryUntil = 0;
  const [transcript, setTranscript] = createStore<TranscriptItem[]>([]);
  // The empty-state copy below reads `transcript`, which lags the event
  // list by the frame the fold waits on. A fold in flight means items are
  // coming, so it counts as non-empty — otherwise the "queued" line would
  // flash for one frame over a prompt that already arrived.
  const [foldQueued, setFoldQueued] = createSignal(false);
  let foldFrame = 0;
  createEffect(() => {
    // The effect subscribes to the event list AND the retained read — a
    // splice landing refolds the frame; the fold itself runs in the
    // animation frame so a burst costs one fold, not one per event. The
    // first run, on an empty list, folds nothing into nothing — skip it so
    // the empty state does not blink out for a frame on mount.
    const events = relay.events();
    retainedTimeline();
    if (foldFrame !== 0 || (events.length === 0 && transcript.length === 0)) {
      return;
    }
    setFoldQueued(true);
    foldFrame = requestAnimationFrame(() => {
      foldFrame = 0;
      setTranscript(
        reconcile(foldTranscript(relay.events(), retainedTimeline()), { key: "key" }),
      );
      setFoldQueued(false);
    });
  });
  onCleanup(() => {
    if (foldFrame !== 0) {
      cancelAnimationFrame(foldFrame);
    }
  });

  /*
   * The transcript scrolls inside the page, not with it, so the composer
   * stays at the foot of the window. That makes following the agent the
   * page's job: a reader at the bottom is kept there as lines arrive, and
   * one who has scrolled up to reread something is left where they are.
   *
   * Growth is watched, not counted: a streamed delta changes a row's
   * height without changing the item count, so a `ResizeObserver` on the
   * column's contents is what notices. "At the bottom" is a few lines of
   * slack, so the last line's own height never counts as having scrolled
   * away from it — and a reader who *did* scroll away keeps their place,
   * because nothing here runs when `pinned` is false.
   */
  let scroller: HTMLDivElement | undefined;
  let transcriptBody: HTMLDivElement | undefined;
  let pinned = true;
  const PIN_SLACK_PX = 96;
  function noteScroll(): void {
    if (scroller === undefined) {
      return;
    }
    pinned = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= PIN_SLACK_PX;
  }
  createEffect(() => {
    const watched = transcriptBody;
    if (watched === undefined) {
      return;
    }
    const observer = new ResizeObserver(() => {
      if (scroller !== undefined && pinned) {
        scroller.scrollTop = scroller.scrollHeight;
      }
    });
    observer.observe(watched);
    onCleanup(() => observer.disconnect());
  });
  const waiting = createMemo(() => pendingApprovals(transcript));
  const signals = createMemo(() => liveSignalsFrom(relay.events()));
  const swarm = createMemo(() => foldSwarmState(relay.events()));

  const status = createMemo((): StatusView | undefined => {
    const current = session();
    // No session, no status: a page whose request 404'd has no lifecycle to
    // report, and a pill reading `Loading` over a session that will never
    // arrive is the header claiming something the notice below it denies.
    return current === undefined ? undefined : deriveStatus(current, now(), signals());
  });

  // The status is also what decides whether the composer offers Stop.
  // `turnInFlight` alone is a fold over frames that *stopped arriving*: an
  // archived session whose last turn never completed goes on offering to
  // stop it, and so does one whose machine fell off the room, where the
  // interrupt would reach nobody. `working` is the one state where there
  // is genuinely something running to stop.

  /**
   * The one failure that makes the whole page moot: the session could not
   * be read, or the relay stopped for good (a 404, a 403 — see
   * `isDefinitiveFailure`). Both mean there is nothing here to look at, so
   * the notice carries the way out rather than leaving the reader on a dead
   * page.
   */
  const fatal = createMemo(() => session.error ?? relay.failure());

  /**
   * The newest token accounting the room has reported.
   *
   * A standalone `usage` frame and a turn's closing `turn_completed.usage`
   * are the same reading on different schedules, so the newest of either
   * wins. (The context ring below reads `latestContext`, which adds the
   * `context_usage` answer as a third source.)
   */
  const latestUsage = createMemo(() => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (entry === undefined) {
        continue;
      }
      const event = entry.event;
      if (event.type === "usage") {
        return event.usage;
      }
      if (event.type === "harness" && event.event.type === "turn_completed") {
        return event.event.usage;
      }
    }
    return null;
  });

  /**
   * The newest timeline marker — `may_rewound` or `may_history_synced`
   * — the same identity rules as `latestMayWork`: each one re-ends the
   * open panels' paging and confirms, whichever client landed it.
   */
  const latestMayRewound = createMemo((): MayTimelineMarker | null => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (
        entry !== undefined &&
        entry.event.type === "harness" &&
        isMayTimelineMarker(entry.event.event)
      ) {
        return entry.event.event;
      }
    }
    return null;
  });

  /**
   * The read a `may_rewound` marker owes — keyed by the marker object
   * itself: each rewind asks once, a session switch's `current()` dies
   * with the page, and a late answer from a superseded read lands on
   * nothing.
   */
  createEffect(
    on(latestMayRewound, (marker) => {
      setRetainedTimeline(undefined);
      if (marker === null) {
        setRewindSync(undefined);
        return;
      }
      if (marker.retained_prompts === 0) {
        // A cut to nothing restores nothing — the fold's own clearing
        // is the whole answer.
        setRewindSync(undefined);
        return;
      }
      loadRetained(marker);
    }),
  );

  /** The retained read, keyed on the marker that asked for it. */
  function loadRetained(marker: MayTimelineMarker): void {
    if (Date.now() < rewindRetryUntil) {
      // Inside the wait a refusal named — the row stays up, Retry
      // stays dead until it ends.
      setRewindSync({
        state: "error",
        message: "the control plane asked us to wait",
        retryAfterMs: rewindRetryUntil - Date.now(),
      });
      return;
    }
    setRewindSync({ state: "loading" });
    const id = props.id;
    const current = () => !disposed && latestMayRewound() === marker;
    void retainedMayHistory(id, marker.retained_prompts, current)
      .then((entries) => {
        if (!current()) {
          return;
        }
        setRetainedTimeline({ marker, entries });
        setRewindSync(undefined);
      })
      .catch((error: unknown) => {
        if (!current()) {
          // A cancelled read warns nobody.
          return;
        }
        const wait =
          error instanceof ApiProblem ? error.retryAfterMs : undefined;
        if (wait !== undefined) {
          rewindRetryUntil = Date.now() + wait;
        }
        setRewindSync({
          state: "error",
          message:
            error instanceof Error
              ? error.message
              : "the rewound timeline did not come back",
          retryAfterMs: wait,
        });
      });
  }

  /** The error row's retry — explicit, and never inside the named wait. */
  function retryRetained(): void {
    const marker = latestMayRewound();
    if (marker === null || Date.now() < rewindRetryUntil) {
      return;
    }
    loadRetained(marker);
  }

  /**
   * The newest `may_work_changed` event — the wire object itself, so
   * the memo's identity is stable: two consecutive invalidations of the
   * same section are different objects and each refresh, and an
   * unrelated event re-yields the same object and never does.
   */
  const latestMayWork = createMemo(():
    | { type: "may_work_changed"; section: MayWorkSection }
    | null => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (
        entry !== undefined &&
        entry.event.type === "harness" &&
        entry.event.event.type === "may_work_changed"
      ) {
        return entry.event.event;
      }
    }
    return null;
  });

  /**
   * The newest `may_questions_changed` wire object — the same identity
   * rules as `latestMayWork`: successive events are different objects
   * and each re-read the open form; its `pending` is the badge.
   */
  const latestMayQuestions = createMemo(():
    | { type: "may_questions_changed"; pending: number }
    | null => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (entry === undefined) {
        continue;
      }
      if (entry.event.type === "harness" && isMayTimelineMarker(entry.event.event)) {
        // The questions the cut owed went with it — the marker's own
        // count is what follows.
        break;
      }
      if (
        entry.event.type === "harness" &&
        entry.event.event.type === "may_questions_changed"
      ) {
        return entry.event.event;
      }
    }
    return null;
  });

  /**
   * How full the context window is, from wherever said so last.
   *
   * Three frames carry a window reading, newest wins: a `usage` report, a
   * completed turn's usage, and a `context_usage` answer — the last of
   * which is what makes the ring move when a breakdown is asked for
   * mid-turn.
   */
  const latestContext = createMemo((): ContextWindow | null => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (entry === undefined) {
        continue;
      }
      const event = entry.event;
      if (event.type === "usage" && event.usage.context !== null && event.usage.context !== undefined) {
        return event.usage.context;
      }
      if (event.type !== "harness") {
        continue;
      }
      if (isMayTimelineMarker(event.event)) {
        // The window the cut's turns filled is gone with them — no
        // roll-back of a metered reading, just no stale one.
        break;
      }
      const harness = event.event;
      if (harness.type === "context_usage" && harness.usage.window !== undefined) {
        return harness.usage.window;
      }
      if (
        harness.type === "turn_completed" &&
        harness.usage.context !== null &&
        harness.usage.context !== undefined
      ) {
        return harness.usage.context;
      }
    }
    return null;
  });

  /**
   * The newest `context_usage` answer itself, where one has been asked for.
   *
   * `latestContext` above keeps only the window out of it; the usage
   * panel's compaction threshold, category bar and breakdown need the
   * whole frame, which is what this hands them. `null` until a breakdown has been
   * requested once this page — and that is the honest state, not a
   * loading skeleton: the panel draws what it has.
   */
  const latestContextUsage = createMemo((): ContextUsage | null => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (entry === undefined) {
        continue;
      }
      if (entry.event.type === "harness" && isMayTimelineMarker(entry.event.event)) {
        // A breakdown the cut belonged to is gone with it.
        break;
      }
      if (
        entry.event.type === "harness" &&
        entry.event.event.type === "context_usage"
      ) {
        return entry.event.event.usage;
      }
    }
    return null;
  });

  /**
   * The May session's modes, newest `may_modes` harness event wins.
   *
   * `runtime.changed` on May carries plan/execution/Truman/memory/yolo
   * state; the daemon re-types it as `may_modes` so the panel shows what
   * is actually in effect — including changes made outside this page.
   */
  const latestMayModes = createMemo((): MayModes | null => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (
        entry !== undefined &&
        entry.event.type === "harness" &&
        entry.event.event.type === "may_modes"
      ) {
        return entry.event.event.state;
      }
    }
    return null;
  });

  /**
   * The model subscription this session is bound to, when it is bound.
   *
   * A bound session keeps everything on the account it was created with:
   * the model is read out, never re-picked, and there is no plan-usage
   * quota of a native account to show because no native credential was
   * ever involved.
   */
  const bound = createMemo(() => {
    const id = session()?.model_account_id;
    return id === null || id === undefined
      ? null
      : (readiness.models().find((account) => account.id === id) ?? undefined);
  });

  /**
   * The models this session's agent offers.
   *
   * The list the agent itself reported over the relay is the newest and
   * wins; until it has said, the linked account's list — which is what the
   * last session on it reported, or flyco's built-in one — stands in.
   */
  const models = createMemo<ModelOption[]>(() => {
    // A bound session's catalog is its account's — a native account's
    // list, or whatever a gateway session reported, does not apply.
    if (session()?.model_account_id != null) {
      return bound()?.models ?? [];
    }
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (entry !== undefined && entry.event.type === "models") {
        return entry.event.models;
      }
    }
    const harness = session()?.harness;
    return readiness.harness().find((account) => account.harness === harness)?.models ?? [];
  });

  /**
   * How much of the plan behind this session's harness account is spent.
   *
   * Read from the vendor by the control plane while the account list was
   * answered, so the rings are right on a page opened before the machine
   * says anything — and right *after* one has been idle for a week, which
   * a snapshot filed by the last session was not (#381). Empty where the
   * credential has no plan or the vendor would not answer: nothing true to
   * draw is nothing drawn.
   */
  const planUsage = createMemo<UsageWindow[]>(() => {
    if (session()?.model_account_id != null) {
      // A bound session draws no native quota — the model account's plan
      // is what limits it, and the gateway meters it the same way.
      return [];
    }
    const harness = session()?.harness;
    const usage = readiness.harness().find((account) => account.harness === harness)?.usage;
    return orderedWindows(usage?.state === "windows" ? usage.windows : []);
  });

  /**
   * The slash commands this session's agent offers.
   *
   * Per session and never per account, unlike the model list above it: the
   * set carries the checkout's own skills, so the last session's answer
   * says nothing about this one's. Until the daemon has reported one the
   * palette shows flyco's own three and nothing else.
   */
  const commands = createMemo<HarnessCommand[]>(() => {
    const events = relay.events();
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const entry = events[i];
      if (entry !== undefined && entry.event.type === "commands") {
        return entry.event.commands;
      }
    }
    return [];
  });

  /** Who the machine came from, for the timeline's `Reserving on …` line. */
  const providerLabel = createMemo(() => {
    const view = machine();
    return view === undefined ? null : PROVIDER_LABEL[view.spec.provider];
  });

  /**
   * The latest `repo_dirty` summary per checkout, keyed by the `dir` the
   * event carries — `""` for the developer-machine root, whose events name
   * no dir. The newest frame wins per checkout, which is what lets the
   * diff panel's status strip stay right when two trees go dirty at once.
   */
  const liveRepoSummaries = createMemo(() => {
    const latest = new Map<string, string>();
    for (const { event } of relay.events()) {
      if (event.type === "repo_dirty") {
        latest.set(event.dir ?? "", event.summary);
      }
    }
    return latest;
  });

  /**
   * What this session says for itself while it is not running, and the one
   * thing to do about it (docs/ux.md §6, issue #133).
   */
  const notice = createMemo(() => {
    const view = status();
    return view === undefined
      ? null
      : sessionNotice(view, {
          failure: session()?.failure,
          interruptedReason: session()?.interrupted_reason,
          budgetLimit: session()?.budget.limit,
          usageLimit: session()?.usage_limit,
          now: now(),
        });
  });

  /**
   * What the composer says about a message it will not deliver yet.
   *
   * Two states have something to say. The plan wait is measured in hours,
   * so the field says where the message goes before it is typed rather
   * than after it is sent. An interrupted session's machine is off until
   * something wakes it — and the message itself is the wake (docs/ux.md
   * §9.9), which a reader cannot guess from a field that looks ordinary.
   * Every other state that holds a message — a machine still being built,
   * a daemon reconnecting — delivers within the minute, and a line about
   * it would be chrome that appears and disappears.
   */
  const deferredNote = createMemo(() => {
    const view = status();
    if (view?.status !== "usage_limit") {
      return undefined;
    }
    const resets = session()?.usage_limit?.resets_at_unix;
    return resets === undefined
      ? "Sent when the plan's window resets"
      : `Sent when the window resets, at ${formatTimeOfDay(resets)}`;
  });

  /**
   * Whether this session can be written to at all.
   *
   * A composer that would refuse every message is not a composer, so the
   * state notice takes its place rather than sitting above a box nobody
   * can use (issue #133).
   */
  const refused = createMemo(() => {
    const view = status();
    return view !== undefined && REFUSING.has(view.status);
  });

  /**
   * Whether the notice blocks the composer until its action is taken.
   *
   * A session whose machine is gone has one thing to do first, and the
   * notice carries it directly above the composer while the composer stays
   * inert underneath until resumed. States with nothing to do — a machine
   * coming back on its own, a plan window resetting — leave the box open,
   * because a message typed into those is held and sent.
   */
  const blocked = createMemo(() => !refused() && notice()?.action?.kind === "resume");

  /**
   * The pending approval currently occupying the composer slot, if any.
   *
   * Permission requests replace the composer instead of appearing as chat cards
   * in the transcript, so the decision sits where the user acts next.
   */
  const activeApproval = createMemo(() =>
    !refused() && !blocked() ? waiting()[0] : undefined,
  );

  /**
   * Whether a daemon is holding the room — what a `!` command, a
   * `/compact`, a terminal keystroke or a context breakdown needs.
   *
   * Two facts answer it, because each sees a failure the other cannot: the
   * machine's own state, which knows a stopped or still-building machine
   * cannot be holding a daemon; and the room's `machine_connection`
   * frames, which know a running machine whose daemon fell off the
   * network. Prompts are deliberately not gated on this — the mailbox
   * holds them — only what is delivered-or-nothing is.
   */
  const machineUp = createMemo(
    () => machine()?.state === "running" && signals().machineOffline !== true,
  );

  const [error, setError] = createSignal<unknown>(null);
  const [deciding, setDeciding] = createSignal(false);
  const [resuming, setResuming] = createSignal(false);
  const [archiving, setArchiving] = createSignal(false);
  const [settingBudget, setSettingBudget] = createSignal(false);
  const [settingModel, setSettingModel] = createSignal(false);
  const [settingMode, setSettingMode] = createSignal(false);
  const [pendingDirtySummary, setPendingDirtySummary] = createSignal<string | null>(null);
  const [drawerOpen, setDrawerOpen] = createSignal(false);
  /**
   * Requests to open the machine's popover — `⋯` Resize, `/resize`, the
   * drawer's offline notice — or the drawer's `.env` tab (`Edit .env`).
   * Each carries its instant so that asking twice is two requests.
   */
  const [machinePanelAt, setMachinePanelAt] = createSignal<number>();
  const [machineResizeAt, setMachineResizeAt] = createSignal<number>();
  const [envPanelAt, setEnvPanelAt] = createSignal<number>();
  /**
   * The instant the agent last stepped onto the screen — `desktop_active`
   * is the daemon's once-per-burst announcement, and it is what opens the
   * drawer's `Screen` tab without the user going looking for it.
   */
  const [screenPanelAt, setScreenPanelAt] = createSignal<number>();
  let screenSeen = 0;
  createEffect(() => {
    const events = relay.events();
    for (let i = screenSeen; i < events.length; i += 1) {
      const entry = events[i];
      // `desktop_active` is recorded, so catch-up replays it — a minute-old
      // announcement from a session being opened now is history, not a
      // knock on the drawer's door.
      if (
        entry?.event.type === "desktop_active" &&
        entry.atUnix > Date.now() / 1000 - 60
      ) {
        setScreenPanelAt(Date.now());
      }
    }
    screenSeen = events.length;
  });

  function requestPanel(request: { panel: "machine" | "env"; resize?: boolean }): void {
    const at = Date.now();
    if (request.panel === "machine") {
      setMachinePanelAt(at);
      if (request.resize === true) {
        setMachineResizeAt(at);
      }
      return;
    }
    setEnvPanelAt(at);
  }

  /**
   * Runs one control, showing whatever it throws instead of losing it.
   */
  async function attempt(action: () => Promise<void>): Promise<void> {
    setError(null);
    try {
      await action();
    } catch (failure) {
      setError(failure);
    }
  }

  /**
   * Sends what was typed to whichever of the two it was addressed to.
   *
   * A message beginning with `!` is for the machine's bash, not for the
   * agent (docs/ux.md §9.3). A user message always goes — the room's
   * command log holds it for a daemon that is away or a machine still
   * being built, and the `/messages` handler holds it against a plan
   * window's wait (docs/ux.md §9.8) — but a shell command recorded now and
   * run whenever the daemon comes back would run against a working tree
   * the user is no longer looking at. So `!` asks that the stream be
   * live, and the composer says so when it is not rather than swallowing
   * the command.
   */
  async function onSend(text: string): Promise<boolean> {
    const command = shellCommandIn(text);
    setError(null);
    if (command === null) {
      try {
        await relay.send({ type: "user_message", text });
        return true;
      } catch (failure) {
        setError(failure);
        return false;
      }
    }
    if (relay.state() !== "live") {
      setError(new Error("Reconnecting to the session — a shell command needs a live connection."));
      return false;
    }
    try {
      await relay.send({ type: "shell_command", command });
      return true;
    } catch (failure) {
      setError(failure);
      return false;
    }
  }

  function onStop(): void {
    void attempt(() => relay.send({ type: "interrupt" }));
  }

  /**
   * Asks the daemon what the context window holds.
   *
   * The usage panel's "detailed breakdown" is the only caller — there is
   * no `/context` in the palette; the ring is the door (docs/ux.md §9.3).
   * The question goes to the daemon, never to the model, and its answer
   * comes back on the stream as a `context_usage` event, which
   * `latestContextUsage` picks up for the panel.
   */
  function requestContextBreakdown(): void {
    void attempt(() => relay.send({ type: "context_usage" }));
  }

  function onCommand(command: SessionCommand): void {
    switch (command) {
      case "compact":
        void attempt(() => relay.send({ type: "compact" }));
        break;
      case "archive":
        void onArchive(false);
        break;
      case "resize":
        // Resizing is a choice among machine types, and the machine chip's
        // panel is where that choice is made; the request carries the
        // intent so the panel opens on the control rather than beside it
        // (issue #138).
        requestPanel({ panel: "machine", resize: true });
        break;
    }
  }

  const [addingRepo, setAddingRepo] = createSignal(false);

  /**
   * Attaches a repository to the running session, from the header's
   * repositories popover.
   *
   * The answer is the session already carrying the row — `repos` gains an
   * entry and the header's `+N` updates without a second read.
   */
  async function onAddRepo(selection: { repo: string; branch?: string }): Promise<void> {
    if (addingRepo()) {
      return;
    }
    setError(null);
    setAddingRepo(true);
    try {
      mutateSession(await addSessionRepo(props.id, selection));
    } catch (failure) {
      setError(failure);
    } finally {
      setAddingRepo(false);
    }
  }

  async function onRename(title: string): Promise<void> {
    setError(null);
    const previous = session();
    // Shown immediately, because a rename the user typed should not wait a
    // round trip to appear; a refused rename puts the old title back.
    if (previous !== undefined) {
      mutateSession({ ...previous, title });
    }
    try {
      const updated = await updateSession(props.id, { title });
      mutateSession(updated);
    } catch (failure) {
      setError(failure);
      mutateSession(previous);
    }
  }

  /** Do not overwrite a fresher session snapshot with the PATCH response. */
  async function onComputerUse(id: string, enabled: boolean): Promise<void> {
    const current = session();
    if (
      disposed ||
      id !== props.id ||
      current?.id !== id ||
      !machineUp() ||
      current.computer_use === enabled
    ) {
      return;
    }
    const updated = await updateSession(id, { computerUse: enabled });
    if (disposed || props.id !== id || session()?.id !== id) {
      return;
    }
    if (updated.id !== id || updated.computer_use !== enabled) {
      throw new Error("Screen change was not confirmed");
    }
    const latest = session();
    if (latest === current) {
      mutateSession({ ...latest, computer_use: enabled });
    }
  }

  /**
   * Sets the session's compute budget.
   *
   * Not shown before the answer lands, unlike the rename: raising a budget
   * can move the session out of `paused`, and a header that showed the new
   * limit beside the old status would be showing two halves of one change.
   * The answer carries both.
   */
  async function onSetBudget(dollars: number): Promise<void> {
    if (settingBudget()) {
      return;
    }
    setError(null);
    setSettingBudget(true);
    try {
      mutateSession(
        await updateSession(props.id, {
          budgetLimit: dollarsToUsdMicros(dollars),
        }),
      );
    } catch (failure) {
      setError(failure);
    } finally {
      setSettingBudget(false);
    }
  }

  /**
   * Moves the session onto another model.
   *
   * Like the budget, not shown before the answer lands: the change has to
   * reach the running agent through its room, and a chip that read the new
   * model while the agent was still on the old one would be a claim the
   * next turn could contradict. The answer is the session already on it.
   */
  async function onSetModel(choice: ModelChoice): Promise<void> {
    if (settingModel()) {
      return;
    }
    setError(null);
    setSettingModel(true);
    try {
      mutateSession(await updateSession(props.id, { model: choice }));
    } catch (failure) {
      setError(failure);
    } finally {
      setSettingModel(false);
    }
  }

  /**
   * Moves the session onto another permission mode.
   *
   * On the model's terms exactly: the change has to reach the running
   * agent through its room, so the chip shows the answer the control
   * plane returned rather than the click that asked for it.
   */
  async function onSetMode(mode: PermissionMode): Promise<void> {
    if (settingMode()) {
      return;
    }
    setError(null);
    setSettingMode(true);
    try {
      mutateSession(await updateSession(props.id, { permissionMode: mode }));
    } catch (failure) {
      setError(failure);
    } finally {
      setSettingMode(false);
    }
  }

  async function onArchive(discardUncommitted: boolean): Promise<void> {
    if (archiving()) {
      return;
    }
    setError(null);
    setArchiving(true);
    try {
      await archiveSession(props.id, { discardUncommitted });
      setPendingDirtySummary(null);
      await refetchSession();
    } catch (failure) {
      if (
        !discardUncommitted &&
        failure instanceof ApiProblem &&
        failure.type.endsWith("/dirty-archive")
      ) {
        setPendingDirtySummary(failure.detail);
      } else {
        setError(failure);
      }
    } finally {
      setArchiving(false);
    }
  }

  /**
   * Puts a stopped session back on a machine.
   *
   * The answer is the session in `provisioning`, so the page it comes back
   * to is the provisioning timeline rather than the dead end it was — no
   * refetch needed, and no window where the notice still offers a resume
   * that has already happened.
   */
  async function onResume(): Promise<boolean> {
    if (resuming()) {
      return false;
    }
    setError(null);
    setResuming(true);
    try {
      mutateSession(await resumeSession(props.id));
      await refetchMachine();
      return true;
    } catch (failure) {
      setError(failure);
      return false;
    } finally {
      setResuming(false);
    }
  }

  async function onDecide(id: string, decision: "approved" | "denied"): Promise<void> {
    setError(null);
    setDeciding(true);
    try {
      await decideApproval(id, decision);
    } catch (failure) {
      setError(failure);
    } finally {
      setDeciding(false);
    }
  }

  /**
   * Holds the machine awake, or gives it back to the idle sweep.
   *
   * The answer is the whole session, so the menu's row reads the hold the
   * control plane actually recorded rather than the one the click asked
   * for — the two differ by however long the round trip took, and the row
   * counts down from the answer.
   */
  async function onKeepAwake(minutes: number | null): Promise<void> {
    setError(null);
    try {
      mutateSession(await keepSessionAwake(props.id, minutes));
    } catch (failure) {
      setError(failure);
    }
  }

  async function onMachine(action: "start" | "stop"): Promise<void> {
    setError(null);
    try {
      await (action === "start" ? startSessionMachine(props.id) : stopSessionMachine(props.id));
      await refetchMachine();
    } catch (failure) {
      setError(failure);
    }
  }

  const budgetSpentUsd = () => {
    const usage = latestUsage();
    if (usage?.estimated_cost !== null && usage?.estimated_cost !== undefined) {
      return usdMicrosToDollars(usage.estimated_cost);
    }
    const budget = session()?.budget;
    return budget === undefined ? undefined : usdMicrosToDollars(budget.spent);
  };
  const budgetLimitUsd = () => {
    const budget = session()?.budget;
    return budget === undefined ? undefined : usdMicrosToDollars(budget.limit);
  };

  /**
   * The session's cumulative accounting, for the ring panel's `This
   * session` — the answer a `/usage` command used to spell out: what the
   * last usage report counted, plus how long the turns have run. `null`
   * while nothing has been metered and no turn has finished.
   */
  const sessionTotals = createMemo((): SessionTotals | null => {
    const usage = latestUsage();
    const clock = now() / 1000;
    let worked = 0;
    for (const item of transcript) {
      // A retained turn's times are the marker's — it has no elapsed
      // to count.
      if (item.kind !== "turn" || item.historical === true) {
        continue;
      }
      worked += Math.max(0, (item.endedAtUnix ?? clock) - item.startedAtUnix);
    }
    if (usage === null && worked === 0) {
      return null;
    }
    return {
      inputTokens: usage?.input_tokens ?? 0,
      outputTokens: usage?.output_tokens ?? 0,
      costMicros: usage?.estimated_cost ?? null,
      workedSeconds: worked,
    };
  });

  return (
    <section class={styles.page}>
      <Show when={pendingDirtySummary()}>
        {(summary) => (
          <ConfirmDialog
            title="Uncommitted changes"
            body="Archiving releases the disk without keeping this work. Commit it first, or discard it to archive anyway."
            tone="danger"
            confirmLabel="Discard and archive"
            cancelLabel="Keep session"
            busy={archiving()}
            onConfirm={() => void onArchive(true)}
            onCancel={() => setPendingDirtySummary(null)}
          >
            <pre class={styles.archiveSummary}>{summary()}</pre>
          </ConfirmDialog>
        )}
      </Show>

      <div class={styles.body}>
        <div class={styles.column}>
          <div class={styles.headerSlot}>
            <SessionHeader
              session={session()}
              sessionId={props.id}
              connection={relay.state()}
              machine={machine()}
              onRename={(title) => void onRename(title)}
              onArchive={() => void onArchive(false)}
              archiving={archiving()}
              onStartMachine={() => void onMachine("start")}
              onStopMachine={() => void onMachine("stop")}
              onKeepAwake={(minutes) => void onKeepAwake(minutes)}
              drawerOpen={drawerOpen()}
              onToggleDrawer={() => setDrawerOpen((was) => !was)}
              onOpenPanel={requestPanel}
              onAddRepo={
                session()?.state === "archived" || session()?.state === "failed"
                  ? undefined
                  : (selection) => void onAddRepo(selection)
              }
              addingRepo={addingRepo()}
            />
          </div>

          <div class={styles.noticesSlot}>
            <Show when={fatal()} fallback={<ProblemNotice error={machine.error} />}>
              <ProblemNotice
                error={fatal()}
                action={{ label: "Back to sessions", onClick: () => navigate("/") }}
              />
            </Show>
            <ProblemNotice error={error()} />
          </div>

          <Show when={swarm()}>
            {(current) => <SwarmPanel swarm={current()} />}
          </Show>
          <div class={styles.scroller} ref={scroller} onScroll={noteScroll}>
            <div ref={transcriptBody}>
            {/*
            An empty transcript says something different in every state,
            and the first one a new user meets is the one that matters
            most: the prompt has already gone out with `POST /v1/sessions`
            and the machine is being built, so asking for a message there
            would be asking for what was just given. The daemon has not
            spoken yet, so the timeline starts from the fact the page does
            hold — when the session was opened — and moves with the clock.
          */}
            <Show
              when={transcript.length > 0 || foldQueued() || rewindSync() !== undefined}
              fallback={
                <Switch>
                  <Match when={session()?.state === "provisioning"}>
                    <p class={styles.empty}>
                      Your task is queued and will start as soon as the machine is ready.
                    </p>
                  </Match>
                  <Match when={session()?.state === "active"}>
                    <p class={styles.empty}>
                      Nothing has happened yet. Send a message to get the agent started.
                    </p>
                  </Match>
                  {/*
                    Only the fact the transcript itself holds. Every state
                    that lands here — paused, interrupted, failed,
                    archived — has a notice in the composer's place
                    carrying the label, the reason and the way out, and
                    repeating `Paused · budget exhausted` here made one
                    screen say it twice.
                  */}
                  <Match when={session()}>
                    <p class={styles.empty}>Nothing ran before it stopped.</p>
                  </Match>
                </Switch>
              }
            >
              <Transcript
                items={transcript}
                repo={reposLabel(session()?.repos ?? [])}
                provider={providerLabel()}
                models={models()}
                now={now()}
                stoppedAtUnix={stoppedAtUnix()}
              />
            </Show>
            {/*
            The retained read's own state — a marker's splice is part of
            the transcript's story, so its progress and a failed read's
            way back sit at the foot where the next line lands. Retry is
            the user's, never a timer's.
          */}
            <Show when={rewindSync()}>
              {(sync) => (
                <div class={styles.rewindSync}>
                  <Show
                    when={(() => {
                      const value = sync();
                      return value.state === "error" ? value : undefined;
                    })()}
                    fallback={<p>Loading conversation…</p>}
                  >
                    {(error) => (
                      <p class={styles.rewindError}>
                        {error().message}
                        <button
                          type="button"
                          onClick={retryRetained}
                          disabled={now() < rewindRetryUntil}
                        >
                          Retry
                        </button>
                      </p>
                    )}
                  </Show>
                </div>
              )}
            </Show>

            {/*
            Until the queue announces its first stage, the page holds the
            timeline's place from the one fact it has — when the session was
            opened — whether the transcript is empty or already carries the
            prompt the session was opened with. The first `reserving` event
            takes over, in the same place, without the page having gone
            blank in between.
          */}
            <Show when={awaitingFirstStage() && session()}>
              {(current) => (
                <ProvisioningTimeline
                  steps={[
                    {
                      key: "awaiting",
                      stage: "reserving",
                      atUnix: current().created_at_unix,
                    },
                  ]}
                  recovery={status()?.status === "migrating"}
                  attempt={1}
                  endedAtUnix={null}
                  repo={reposLabel(current().repos)}
                  provider={providerLabel()}
                  now={now()}
                  stoppedAtUnix={stoppedAtUnix()}
                />
              )}
            </Show>

            {/*
            The agent at work, said where the work appears (docs/ux.md §6).
            A pill in the header said `Working` from across the page; this
            says it at the foot of the transcript, where the next line will
            land, and goes away the moment it does.
          */}
            <Show when={status()?.status === "working"}>
              <p class={styles.working} aria-live="polite">
                <span class={styles.workingDot} aria-hidden="true" />
                Working…
              </p>
            </Show>
            </div>
          </div>

          {/*
            The state notice and the composer are the same slot, because
            they answer the same question — what can I do next. A session
            that cannot be written to shows why instead of showing a box
            that will refuse; one that can, and has something to say about
            itself first, says it directly above the box.
          */}
          <div class={styles.composer}>
            <Show when={notice()}>
              {(state) => (
                <section
                  class={styles.stateNotice}
                  data-tone={state().tone}
                  aria-label="Session state"
                >
                  <NoticeMark icon={state().icon} />
                  <h2 class={styles.stateTitle}>{state().title}</h2>
                  <p class={styles.stateBody}>{state().body}</p>
                  {/*
                    Each way out is the control it actually is: a resume is a
                    button because it is one request, and a budget raise is
                    the picker of docs/ux.md §9.1 because the user has to say
                    how much before there is a request at all.
                  */}
                  <Show when={state().action}>
                    {(action) => (
                      <Switch>
                        <Match when={action().kind === "resume"}>
                          <button
                            type="button"
                            class={styles.stateAction}
                            disabled={resuming()}
                            onClick={() => void onResume()}
                          >
                            {resuming() ? "Resuming…" : action().label}
                          </button>
                        </Match>
                        <Match when={action().kind === "raise_budget" && session()}>
                          {(current) => (
                            <BudgetRaise
                              limitUsd={usdMicrosToDollars(current().budget.limit)}
                              spentUsd={usdMicrosToDollars(current().budget.spent)}
                              saving={settingBudget()}
                              onSet={(dollars) => void onSetBudget(dollars)}
                              label="Raise the session budget"
                              trigger={(attrs) => (
                                <button
                                  id={attrs.id}
                                  onClick={attrs.onClick}
                                  aria-expanded={attrs.expanded()}
                                  aria-haspopup="dialog"
                                  type="button"
                                  class={styles.stateAction}
                                >
                                  {action().label}
                                </button>
                              )}
                            />
                          )}
                        </Match>
                      </Switch>
                    )}
                  </Show>
                </section>
              )}
            </Show>
            <Show
              when={activeApproval()}
              fallback={
                <Show when={!refused()}>
                  <div
                    class={cx(styles.composerBox, blocked() && styles.composerInert)}
                    ref={(el) => {
                      // `inert` takes the box out of tabbing and hit-testing
                      // while the session needs to be resumed first; Solid's
                      // JSX types do not know the attribute yet, so it is set
                      // on the node.
                      createEffect(() => el.toggleAttribute("inert", blocked()));
                    }}
                  >
                  <SessionComposer
                may={session()?.harness === "may"}
                turnInFlight={status()?.status === "working"}
                commands={commands()}
                onSend={onSend}
                onStop={onStop}
                onCommand={onCommand}
                machineUp={machineUp()}
                deferred={deferredNote()}
                controls={
                  <>
                    <SessionPlusMenu
                      sessionId={props.id}
                      machine={machine()}
                      onMachineChanged={() => void refetchMachine()}
                      openMachineAt={machinePanelAt()}
                      openResizeAt={machineResizeAt()}
                      budgetSpentUsd={budgetSpentUsd()}
                      budgetLimitUsd={budgetLimitUsd()}
                      savingBudget={settingBudget()}
                      onSetBudget={(dollars) => void onSetBudget(dollars)}
                      repos={session()?.repos ?? []}
                      onAddRepo={
                        session()?.state === "archived" || session()?.state === "failed"
                          ? undefined
                          : (selection) => void onAddRepo(selection)
                      }
                      addingRepo={addingRepo()}
                      onOpenEnv={() => requestPanel({ panel: "env" })}
                      goalDescription={commands().find((c) => c.name === "goal")?.description}
                      onSetGoal={
                        commands().some((c) => c.name === "goal")
                          ? (condition) => void onSend(`/goal ${condition}`)
                          : undefined
                      }
                    />
                    <Show when={session() && modesFor(session()!.harness).length > 1 && session()}>
                      {(current) => (
                        <ModeChip
                          modes={modesFor(current().harness)}
                          mode={current().permission_mode}
                          saving={settingMode()}
                          align="start"
                          onChoose={(mode) => void onSetMode(mode)}
                        />
                      )}
                    </Show>
                  </>
                }
                trailing={
                  <>
                    <Show when={session()?.harness === "may"}>
                      <MayActions
                        sessionId={props.id}
                        disabled={session()?.state !== "active" || !machineUp()}
                        models={bound()?.models}
                        modes={latestMayModes()}
                        workSection={latestMayWork()}
                        questionsEvent={latestMayQuestions()}
                        rewindEvent={latestMayRewound()}
                        machineUp={machineUp()}
                        relayLive={relay.state() === "live"}
                        retryUntil={() => rewindRetryUntil}
                        onRetryUntil={(until) => {
                          rewindRetryUntil = Math.max(rewindRetryUntil, until);
                        }}
                      />
                    </Show>
                    <Show when={session()}>
                      {(current) => (
                        <Show
                          when={
                            current().model_account_id == null ||
                            current().harness === "may"
                          }
                          fallback={
                            <span class={styles.boundModel}>
                              {current().model.model}
                              <Show when={bound()}>
                                {(account) => (
                                  <span class={styles.boundAccount}>
                                    {account().label}
                                  </span>
                                )}
                              </Show>
                            </span>
                          }
                        >
                          <Show when={models().length > 0}>
                            <ModelChip
                              models={models()}
                              choice={current().model}
                              saving={settingModel()}
                              align="end"
                              onChoose={(choice) => void onSetModel(choice)}
                            />
                          </Show>
                        </Show>
                      )}
                    </Show>
                    <Show when={latestContext() !== null || planUsage().length > 0}>
                      <ContextRing
                        context={latestContext()}
                        usage={latestContextUsage()}
                        windows={planUsage()}
                        session={sessionTotals()}
                        now={now()}
                        machineUp={machineUp()}
                        onBreakdown={requestContextBreakdown}
                      />
                    </Show>
                  </>
                }
              />
                  </div>
                </Show>
              }
            >
              {(approval) => (
                <ApprovalPrompt
                  approval={approval()}
                  remaining={waiting().length}
                  deciding={deciding()}
                  onDecide={(id, decision) => {
                    void onDecide(id, decision).then(() => refetchSession());
                  }}
                />
              )}
            </Show>
          </div>
        </div>

        <SessionDrawer
          sessionId={props.id}
          relay={relay}
          machineUp={machineUp()}
          repos={session()?.repos ?? []}
          devMachine={machine()?.spec.provider === "host"}
          liveRepoSummaries={liveRepoSummaries()}
          open={drawerOpen()}
          onOpenChange={setDrawerOpen}
          openEnv={envPanelAt()}
          openScreen={screenPanelAt()}
          may={session()?.harness === "may" && session()?.state === "active"}
          computerUse={session()?.computer_use === true}
          onComputerUse={onComputerUse}
          onError={setError}
        />
      </div>
    </section>
  );
}

/**
 * The mark beside a state notice, from the name the notice carries.
 *
 * The map is here rather than in `lib/status.ts` because it is the page's
 * icon set: the notice states what happened, and this states what that
 * looks like.
 */
function NoticeMark(props: { icon: NoticeIcon }) {
  const glyph = () => {
    switch (props.icon) {
      case "stopped":
        return AlertTriangle;
      case "paused":
        return PauseCircle;
      case "archived":
        return Archive;
      case "waiting":
        return Clock;
      case "budget":
        return Wallet;
      case "offline":
        return WifiOff;
      case "moving":
        return RefreshCw;
      default:
        return CircleSlash;
    }
  };
  return <Dynamic component={glyph()} class={cx(styles.stateIcon)} size={20} aria-hidden="true" />;
}
