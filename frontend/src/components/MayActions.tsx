/**
 * The May side channel, as a chip in the composer.
 *
 * The session's own daemon verbs — a side question, the work left, the
 * catch-up card, the usage report, the window breakdown, a context dump,
 * a compaction — each one request to `POST /v1/sessions/{id}/may`
 * answered privately in the panel: nothing typed or answered here
 * enters the transcript, which is what makes it a side channel rather
 * than a message.
 */
import { For, Show, createEffect, createMemo, createSignal, on } from "solid-js";
import type { JSX } from "solid-js";
import {
  mayAction,
  type MayAction,
  type MayAcpChoice,
  type MayBackground,
  type MayBoard,
  type MayClone,
  type MayExecution,
  type MayIssue,
  type MayAnswer,
  type MayModes,
  type MayOutputTarget,
  type MayProfileChange,
  type MayProfileView,
  type MayQuestionSet,
  type MayDelivery,
  type MayDiagnostics,
  type MayAccess,
  type MayAttachmentInput,
  type MayQueuedEntry,
  type MayHistoryEntry,
  type MayPlan,
  type MayPr,
  type MayPrDecision,
  type MayReply,
  type MayUsage,
  type MayWorkSection,
  type MayBotSelection,
  type MayNativeDirectory,
  type MayPeer,
  type MayWorkspaceRequest,
  type MayWorkspaceView,
  type ContextUsage,
  type ModelOption,
} from "../api/client";
import type { MayTimelineMarker } from "../api/wire";
import { ApiProblem } from "../api/problem";
import { formatUsd } from "../lib/money";
import { formatMs } from "../lib/duration";
import Logomark, { HARNESS_MARK } from "./Logomark";
import Popover from "./Popover";
import composer from "./Composer.module.css";
import styles from "./MayActions.module.css";
import {
  JobsView,
  OutputView,
  RepositoriesView,
  SwarmView,
  TasksView,
  jobStatusLabel,
  stageStatusLabel,
} from "./MayWork";
import MayProfiles from "./MayProfiles";
import MayLibrary, { libraryRoot } from "./MayLibrary";
import MayDiagnosticsPanel from "./MayDiagnosticsPanel";
import MayProjectAccess from "./MayProjectAccess";
import MaySecrets from "./MaySecrets";
import MayRules from "./MayRules";
import { MaySleep, MaySchedules } from "./MayAutomation";
import { MayBots } from "./MayBots";
import { MayPeers, type PeerSource } from "./MayPeers";
import { MaySsh } from "./MaySsh";
import MayWorkspace from "./MayWorkspace";
import MayQuestions from "./MayQuestions";
import MayTurns from "./MayTurns";

export interface MayActionsProps {
  /** The May session the actions run on. */
  sessionId: string;
  /** No actions while the session is off or its daemon is away. */
  disabled?: boolean;
  /** The bound account's model catalog — Fusion/Truman selects pick from it. */
  models?: ModelOption[] | undefined;
  /** Live modes from the relay's `may_modes` harness events, newest wins. */
  modes?: MayModes | null;
  /**
   * The newest `may_work_changed` event — the wire object itself:
   * successive invalidations of the same section are different objects
   * and each refresh the open view; an unrelated event re-yields the
   * same object and never does.
   */
  workSection?: { type: "may_work_changed"; section: MayWorkSection } | null;
  /**
   * The newest `may_questions_changed` event — the wire object itself,
   * same identity rules as `workSection`. Its `pending` is the badge.
   */
  questionsEvent?: { type: "may_questions_changed"; pending: number } | null;
  /**
   * The newest timeline marker — `may_rewound` or
   * `may_history_synced` — the same identity rules as `workSection`:
   * each one re-ends the panels' paging and arms, whichever client
   * landed it, even mid-request.
   */
  rewindEvent?: MayTimelineMarker | null;
  /** The machine's link — a rising edge re-reads an open panel. */
  machineUp?: boolean;
  /** The relay's link — a rising edge re-reads an open panel too. */
  relayLive?: boolean;
  /**
   * The parent's shared read cooldown (ms epoch) — a refused
   * retained-timeline read's wait gates this panel's reads too, same
   * route and budget.
   */
  retryUntil?: () => number;
  /**
   * Reports this panel's own `Retry-After` deadline up — the timeline
   * read honors it the same way.
   */
  onRetryUntil?: (deadline: number) => void;
}

/** One action button's wire body, and the panel label it answers under. */
interface ActionSpec {
  label: string;
  action: () => MayAction;
}

/** A cache-miss cause as a person reads it — the wire's snake name. */
function causeLabel(cause: string): string {
  switch (cause) {
    case "tools_changed":
      return "tools changed";
    case "compaction":
      return "compaction";
    case "expired":
      return "expired";
    case "agent_rebuilt":
      return "agent rebuilt";
    case "prefix_changed":
      return "prefix changed";
    case "model_switched":
      return "model switched";
    case "provider_dropped":
      return "provider dropped";
    default:
      return cause;
  }
}

/** A label/value row of a report — the facts stay separate, not joined. */
function Metric(props: { label: string; children: JSX.Element }) {
  return (
    <div class={styles.metric}>
      <dt>{props.label}</dt>
      <dd>{props.children}</dd>
    </div>
  );
}

/** The dump text saved locally — the browser cannot reach the path. */
function downloadDump(path: string, text: string) {
  const name = path.split("/").pop() ?? "context-dump.md";
  const blob = new Blob([text], { type: "text/markdown" });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = name;
  anchor.click();
  URL.revokeObjectURL(url);
}

/** The reply rendered per `kind` — readable rows, never raw JSON. */
function ReplyView(props: { reply: MayReply }): JSX.Element {
  const view = createMemo((): JSX.Element => {
    const r = props.reply;
    switch (r.kind) {
      case "refused":
        return <p class={styles.refused}>{r.message}</p>;
      case "btw":
        return <p class={styles.answer}>{r.answer}</p>;
      case "progress":
        return (
          <div class={styles.result}>
            <p class={styles.answer}>
              {r.done} done of {r.total}
            </p>
            <For
              each={
                [
                  ["Waiting to land", r.waiting_to_land],
                  ["Waiting on other", r.waiting_on_other],
                  ["Not started", r.not_started],
                  ["Waiting on you", r.waiting_on_user],
                ] as const
              }
            >
              {([label, items]) => (
                <Show when={items.length > 0}>
                  <p class={styles.groupTitle}>{label}</p>
                  <ul class={styles.group}>
                    <For each={items}>{(item) => <li>{item}</li>}</For>
                  </ul>
                </Show>
              )}
            </For>
          </div>
        );
      case "recap":
        return (
          <p class={styles.answer}>{r.started ? "Recap started" : "Nothing to recap"}</p>
        );
      case "usage":
        return <UsageView report={r.report} />;
      case "context":
        return <ContextView usage={r.usage} />;
      case "context_dump":
        return (
          <div class={styles.result}>
            <dl class={styles.metrics}>
              <Metric label="Messages">{r.message_count}</Metric>
              <Metric label="Path">{r.path}</Metric>
            </dl>
            <pre class={styles.dump}>{r.text}</pre>
            <button
              type="button"
              class={styles.action}
              onClick={() => downloadDump(r.path, r.text)}
            >
              Download
            </button>
          </div>
        );
      case "compact":
        return (
          <div class={styles.result}>
            <p class={styles.answer}>
              {r.compacted
                ? `${r.messages_compacted} compacted, ${r.messages_remaining} kept`
                : "Nothing to compact"}
            </p>
            <Show when={r.summary}>{(summary) => <p class={styles.summary}>{summary()}</p>}</Show>
          </div>
        );
      case "modes":
        // A modes reply is state on the modes view, never a reply card.
        return null;
    }
  });
  return <>{view()}</>;
}

/** What `/context` reports: model, totals, threshold, categories. */
function ContextView(props: { usage: ContextUsage }) {
  const usage = () => props.usage;
  const percent = createMemo(() => {
    const window = usage().window;
    if (window == null || window.size_tokens === 0) {
      return null;
    }
    return Math.round((window.used_tokens / window.size_tokens) * 100);
  });
  return (
    <div class={styles.result}>
      <dl class={styles.metrics}>
        <Show when={usage().model}>
          {(model) => <Metric label="Model">{model()}</Metric>}
        </Show>
        <Show when={usage().window}>
          {(window) => (
            <Metric label="Window">
              {window().used_tokens.toLocaleString()} /{" "}
              {window().size_tokens.toLocaleString()}
              <Show when={percent() !== null}> ({percent()}%)</Show>
            </Metric>
          )}
        </Show>
        <Show when={usage().auto_compact != null}>
          <Metric label="Auto-compaction at">
            {(usage().auto_compact ?? 0).toLocaleString()}
          </Metric>
        </Show>
      </dl>
      <Show when={(usage().agents?.length ?? 0) > 0}>
        <dl class={styles.metrics}>
          <For each={usage().agents}>
            {(row) => <Metric label={row.name}>{row.tokens.toLocaleString()}</Metric>}
          </For>
        </dl>
      </Show>
      <Show when={(usage().categories?.length ?? 0) > 0}>
        <dl class={styles.metrics}>
          <For each={usage().categories}>
            {(row) => <Metric label={row.name}>{row.tokens.toLocaleString()}</Metric>}
          </For>
        </dl>
      </Show>
    </div>
  );
}

/** The Fusion pair's sidekick selector, typed — never cast to a shape
 *  the wire does not carry (`sidekickModel` on the wire). */
function sidekickOf(execution: MayExecution): string | undefined {
  return execution.mode === "fusion" ? execution.sidekickModel : undefined;
}


/** The usage report: totals, then per-model sections, then cache misses. */
function UsageView(props: { report: MayUsage }) {
  const report = () => props.report;
  return (
    <div class={styles.result}>
      <dl class={styles.metrics}>
        <Metric label="API time">{formatMs(report().api_ms)}</Metric>
        <Metric label="Wall time">{formatMs(report().wall_ms)}</Metric>
        <Metric label="Cost">
          {report().total_cost == null ? "—" : formatUsd(report().total_cost!)}
        </Metric>
        <Metric label="In requests">{formatMs(report().split.api_ms)}</Metric>
        <Metric label="In tools">{formatMs(report().split.tools_ms)}</Metric>
        <Metric label="Waiting on you">{formatMs(report().split.user_wait_ms)}</Metric>
        <Metric label="Idle">{formatMs(report().split.idle_ms)}</Metric>
      </dl>
      <For each={report().models}>
        {(model) => (
          <section class={styles.model}>
            <p class={styles.groupTitle}>{model.model}</p>
            <dl class={styles.metrics}>
              <Metric label="Requests">
                {model.requests.toLocaleString()}
                <Show when={model.keep_warm_requests > 0}>
                  {" "}
                  ({model.keep_warm_requests.toLocaleString()} keep-warm)
                </Show>
              </Metric>
              <Metric label="Prompt tokens">{model.prompt_tokens.toLocaleString()}</Metric>
              <Metric label="Completion tokens">
                {model.completion_tokens.toLocaleString()}
              </Metric>
              <Metric label="Cache read">{model.cache_read_tokens.toLocaleString()}</Metric>
              <Metric label="Cache written">
                {model.cache_write_tokens.toLocaleString()}
              </Metric>
              <Metric label="API time">{formatMs(model.api_ms)}</Metric>
              <Metric label="Cost">
                {model.cost == null ? "—" : formatUsd(model.cost!)}
              </Metric>
              <Show when={model.cache_misses > 0}>
                <Metric label="Misses">{model.cache_misses.toLocaleString()}</Metric>
                <Metric label="Tokens not read">
                  {model.cache_miss_tokens.toLocaleString()}
                </Metric>
              </Show>
            </dl>
          </section>
        )}
      </For>
      <For each={report().roles ?? []}>
        {(role) => (
          <section class={styles.model}>
            <p class={styles.groupTitle}>Role — {role.role}</p>
            <dl class={styles.metrics}>
              <Metric label="Requests">
                {role.requests.toLocaleString()}
                <Show when={role.keep_warm_requests > 0}>
                  {" "}
                  ({role.keep_warm_requests.toLocaleString()} keep-warm)
                </Show>
              </Metric>
              <Metric label="Prompt tokens">{role.prompt_tokens.toLocaleString()}</Metric>
              <Metric label="Completion tokens">
                {role.completion_tokens.toLocaleString()}
              </Metric>
              <Metric label="Cache read">{role.cache_read_tokens.toLocaleString()}</Metric>
              <Metric label="Cache written">
                {role.cache_write_tokens.toLocaleString()}
              </Metric>
              <Metric label="API time">{formatMs(role.api_ms)}</Metric>
              <Metric label="Cost">
                {role.cost == null ? "—" : formatUsd(role.cost!)}
              </Metric>
            </dl>
            <Show when={role.models.length > 0}>
              <ul class={styles.group}>
                <For each={role.models}>
                  {(model) => (
                    <li>
                      {model.model} — {model.requests.toLocaleString()} requests
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          </section>
        )}
      </For>
      <Show when={report().cache_miss_causes.length > 0}>
        <section class={styles.model}>
          <p class={styles.groupTitle}>Cache misses</p>
          <dl class={styles.metrics}>
      <For each={report().cache_miss_causes}>
              {(cause) => (
                <Metric label={causeLabel(cause.cause)}>
                  <span>{cause.misses.toLocaleString()} misses</span>
                  <span>{cause.missed_tokens.toLocaleString()} tokens</span>
                </Metric>
              )}
            </For>
          </dl>
        </section>
      </Show>
      <Show when={report().recent_cache_misses.length > 0}>
        <section class={styles.model}>
          <p class={styles.groupTitle}>Recent misses</p>
          <ul class={styles.group}>
            <For each={report().recent_cache_misses}>
              {(miss) => (
                <li class={styles.missRow}>
                  <span class={styles.missWhat}>
                    {miss.model} — {causeLabel(miss.cause)}
                  </span>
                  <span class={styles.missCount}>
                    {miss.missed_tokens.toLocaleString()} tokens
                  </span>
                  <span class={styles.missCount}>{formatMs(miss.gap_ms)} gap</span>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>
    </div>
  );
}

export default function MayActions(props: MayActionsProps) {
  const [question, setQuestion] = createSignal("");
  const [focus, setFocus] = createSignal("");
  const [reply, setReply] = createSignal<MayReply | undefined>();
  const [replyLabel, setReplyLabel] = createSignal("");
  const [pending, setPending] = createSignal<string | undefined>();
  const [error, setError] = createSignal<string | undefined>();
  const [modesState, setModesState] = createSignal<MayModes | undefined>(
    props.modes ?? undefined,
  );
  const [view, setView] = createSignal<
    | "main"
    | "modes"
    | "jobs"
    | "tasks"
    | "repos"
    | "swarm"
    | "output"
    | "questions"
    | "profiles"
    | "library"
    | "diagnostics"
    | "access"
    | "secrets"
    | "rules"
    | "sleep"
    | "schedules"
    | "bots"
    | "ssh"
    | "peers"
    | "queue"
    | "history"
  >("main");
  // The work views' data — each reply writes its own view's state.
  const [workData, setWorkData] = createSignal<MayBackground>();
  const [reposData, setReposData] = createSignal<{
    issues: MayIssue[];
    prs: MayPr[];
    clones: MayClone[];
  }>();
  const [boards, setBoards] = createSignal<MayBoard[]>();
  // The questions surface — the last `questions` reply, refreshed by
  // `may_questions_changed` events while its view is open.
  const [questionsData, setQuestionsData] = createSignal<MayQuestionSet[]>();
  // The profiles surface — the last `profiles` reply; selecting
  // another profile re-reads it under that id.
  const [profilesData, setProfilesData] = createSignal<MayProfileView>();
  const [profilesNotice, setProfilesNotice] = createSignal<string>();
  const [workspace, setWorkspace] = createSignal<Exclude<MayWorkspaceView, { kind: "library" | "file" | "diagnostics" | "access" | "secrets" | "rules" | "sleep" | "schedules" | "bots" | "ssh" | "peers" | "peer_result" | "native_peers" | "native_peer_result" }>>();
  const [secrets, setSecrets] = createSignal<Extract<MayWorkspaceView, { kind: "secrets" }>>();
  const [rules, setRules] = createSignal<Extract<MayWorkspaceView, { kind: "rules" }>>();
  const [sleepSheet, setSleepSheet] = createSignal<Extract<MayWorkspaceView, { kind: "sleep" }>>();
  const [scheduleSheet, setScheduleSheet] = createSignal<Extract<MayWorkspaceView, { kind: "schedules" }>>();
  const [botSheet, setBotSheet] = createSignal<Extract<MayWorkspaceView, { kind: "bots" }>["sheet"]>();
  const [sshSheet, setSshSheet] = createSignal<Extract<MayWorkspaceView, { kind: "ssh" }>["sheet"]>();
  const [peersData, setPeersData] = createSignal<MayPeer[]>();
  // A frozen review call — the exact row the confirm names, cleared on
  // refresh, invalidation, disconnect or refusal.
  const [prArm, setPrArm] = createSignal<{
    identity: string;
    decision: MayPrDecision;
  }>();
  const [prNotice, setPrNotice] = createSignal<string>();

  const [nativePeersData, setNativePeersData] = createSignal<MayNativeDirectory>();
  const [peerSource, setPeerSource] = createSignal<PeerSource>("flyco");
  const [peerResult, setPeerResult] = createSignal<
    | Extract<MayWorkspaceView, { kind: "peer_result" }>
    | Extract<MayWorkspaceView, { kind: "native_peer_result" }>
  >();
  // The panel the user last asked for — a `bots` invalidation re-reads
  // the same selection instead of falling back to the list.
  let botSelection: MayBotSelection | null = null;
  const [rulesSource, setRulesSource] = createSignal<"claude" | "codex">("claude");
  const [access, setAccess] = createSignal<MayAccess>();
  const [diagnostics, setDiagnostics] = createSignal<MayDiagnostics>();
  const [listing, setListing] = createSignal<Extract<MayWorkspaceView, { kind: "library" }>>();
  const [workspaceDirty, setWorkspaceDirty] = createSignal(false);
  const [acpChoice, setAcpChoice] = createSignal<MayAcpChoice>();

  function clearWorkspace() {
    setSecrets(undefined);
    setRules(undefined);
    setSleepSheet(undefined);
    setScheduleSheet(undefined);
    setBotSheet(undefined);
    setSshSheet(undefined);
    setPeersData(undefined);
    setNativePeersData(undefined);
    setPrArm(undefined);
    setPrNotice(undefined);
    setPeerSource("flyco");
    setPeerResult(undefined);
    botSelection = null;
    setAccess(undefined);
    setDiagnostics(undefined);
    setListing(undefined);
    setAcpChoice(undefined);
    setWorkspace(undefined);
    setWorkspaceDirty(false);
  }
  // The turns surface — the last `queue` reply and the paged history.
  const [queueData, setQueueData] = createSignal<MayQueuedEntry[]>();
  const [historyData, setHistoryData] = createSignal<MayHistoryEntry[]>();
  const [historyBefore, setHistoryBefore] = createSignal<string>();
  // The session's own archive flag and the view's opaque revision —
  // `set_archived` signs the write with it, an older page must echo it.
  const [archived, setArchived] = createSignal<boolean | undefined>();
  const [historyRevision, setHistoryRevision] = createSignal<string>();
  // The rewind confirm's armed target — the row's own id, the view's
  // revision at arm and the text the reply recovers; a single object
  // so the three can never disagree.
  const [rewindArmed, setRewindArmed] = createSignal<{
    id: string;
    revision: string;
    text: string;
  }>();
  // The text the in-flight rewind recovers — stable across the reply.
  let submittedRewind: { id: string; text: string } | undefined;
  // The recovered draft MayTurns' composer consumes once — bumped
  // per success so two rewinds each land.
  const [restoredDraft, setRestoredDraft] = createSignal<{
    text: string;
    attachments: import("../api/client").MayRestoredAttachment[];
  }>();
  // The request a submit is in flight for — its `answered` drops the set.
  let answeringRequest: string | undefined;
  const [questionsNotice, setQuestionsNotice] = createSignal<string>();
  const [tasksState, setTasksState] = createSignal<{
    revision: string;
    saved: string;
    plan: string;
  }>();
  const [draft, setDraft] = createSignal("");
  const [saveNotice, setSaveNotice] = createSignal<string>();
  // Whether the editor's draft was ever typed into — an untouched draft
  // tracks the read; a touched one is the user's and is never
  // overwritten.
  let draftTouched = false;
  const [pager, setPager] = createSignal<{
    target: MayOutputTarget;
    cursor: number;
    text: string;
    status: string;
  }>();
  // A TextDecoder carries a split UTF-8 sequence across pages.
  let decoder: TextDecoder | undefined;
  const dirty = createMemo(
    () => tasksState() !== undefined && draft() !== tasksState()!.saved,
  );
  // An event refresh while a request was in flight — at most one.
  let refreshQueued = false;
  // The user paged into older history — event-driven (and queued)
  // refresh pauses until an explicit latest read.
  let historyPagedBack = false;
  // A failed refresh ends event-driven refreshes until the user asks.
  let autosBlocked = false;
  // A `429` names its seconds — no read fires until they pass.
  let retryCooldownUntil = 0;
  // The popover's own state — a hidden panel never refreshes.
  const [workOpen, setWorkOpen] = createSignal(false);
  // A tasks read that arrived under a dirty draft — held beside the
  // draft's own pair; the explicit Reload adopts it.
  const [staleTasks, setStaleTasks] = createSignal<{
    revision: string;
    saved: string;
    plan: string;
  }>();
  const [confirming, setConfirming] = createSignal<string | undefined>();
  const [fusionModel, setFusionModel] = createSignal("");
  const [trumanPrompt, setTrumanPrompt] = createSignal("");
  const [trumanModel, setTrumanModel] = createSignal("");
  const [trumanEffort, setTrumanEffort] = createSignal("");

  /** Newest modes known. Relay truth (`props.modes`) supersedes any
   *  earlier request readback: it resyncs the panel whenever it changes,
   *  and a reply only writes state under the props epoch it was asked in
   *  — a relay snapshot emitted between ask and answer stays the answer. */
  const modes = createMemo(() => modesState() ?? undefined);
  /** The model id a `flyco::<id>` selector or bare catalog id resolves to. */
  const bare = (selector: string) =>
    selector.startsWith("flyco::") ? selector.slice(7) : selector;
  /** Catalog row for the Truman model select's current value. */
  const trumanCatalog = createMemo(() =>
    (props.models ?? []).find(
      (m) => m.id === bare(trumanModel() !== "" ? trumanModel() : (modes()?.truman?.model ?? "")),
    ),
  );

  // A request is written to this session's panel or nobody's: the
  // generation names the session at ask time, and a late answer that
  // arrives under another session's panel is dropped whole — including
  // its pending mark, which a newer request owns instead.
  let generation = 0;
  let propsEpoch = 0;
  // A reset lands before the answer it produced: a history or queue
  // READ in flight when it arrived is stale — its reply must not fill
  // panels the reset already emptied. Mutations keep their pending.
  let resetEpoch = 0;

  createEffect(
    on(
      () => props.sessionId,
      () => {
        generation += 1;
        setQuestion("");
        setFocus("");
        setReply(undefined);
        setPending(undefined);
        setError(undefined);
        setModesState(undefined);
        setConfirming(undefined);
        setFusionModel("");
        setTrumanPrompt("");
        setTrumanModel("");
        setTrumanEffort("");
        setView("main");
        setWorkData(undefined);
        setReposData(undefined);
        setBoards(undefined);
        setQuestionsData(undefined);
        setQuestionsNotice(undefined);
        setProfilesData(undefined);
        setProfilesNotice(undefined);
        clearWorkspace();
        answeringRequest = undefined;
        setQueueData(undefined);
        setHistoryData(undefined);
        setHistoryBefore(undefined);
        setArchived(undefined);
        setHistoryRevision(undefined);
        setRewindArmed(undefined);
        setRestoredDraft(undefined);
        submittedRewind = undefined;
        historyPagedBack = false;
        setTasksState(undefined);
        setDraft("");
        setSaveNotice(undefined);
        setStaleTasks(undefined);
        draftTouched = false;
        retryCooldownUntil = 0;
        setPager(undefined);
        decoder = undefined;
        refreshQueued = false;
        autosBlocked = false;
      },
    ),
  );

  // The room's relay is the newest truth there is: when it lands, the
  // readback it supersedes is resynced away — a reply in flight keeps
  // only what the relay has not covered yet.
  createEffect(
    on(
      () => props.modes,
      (latest) => {
        propsEpoch += 1;
        setModesState(latest ?? undefined);
      },
    ),
  );

  const run = (label: string, action: MayAction, then?: (reply: MayReply) => void) => {
    // A `429`'s wait gates the call itself — a queued or manual read
    // inside the window simply does not fire. The parent's deadline
    // (the retained-timeline read's refusal) gates the same way; an
    // explicit attempt inside it says so rather than doing nothing.
    const cooling = Date.now() < Math.max(retryCooldownUntil, props.retryUntil?.() ?? 0);
    if (props.disabled || pending() !== undefined || cooling) {
      if (cooling) {
        setError("the control plane asked us to wait");
      }
      return;
    }
    const gen = ++generation;
    const epoch = propsEpoch;
    const atReset = resetEpoch;
    const session = props.sessionId;
    setPending(label);
    setError(undefined);
    setReply(undefined);
    setReplyLabel(label);
    void mayAction(session, action)
      .then((r) => {
        if (gen !== generation) {
          return;
        }
        // A refusal is an error everywhere — the modes view hides reply
        // cards, never a refusal. A modes readback is state, not a reply
        // card: it lands on the modes view (and only while the relay has
        // not superseded it). Any landed reply that is not a refusal
        // re-opens the stream's updates a failure had shut.
        if (r.kind !== "refused") {
          autosBlocked = false;
        }
        // A read that was already in flight when a reset landed is
        // stale — the coalesced All refresh re-reads it; a refusal
        // still falls through to its own arm below. A send's own queue
        // reply is a mutation's acknowledgement — it still lands. An
        // automation view — sleep, schedules or a revealed webhook —
        // invalidated mid-flight is dropped the same way.
        if (
          (r.kind === "history" ||
            r.kind === "queue" ||
            r.kind === "pr_reviewed" ||
            (r.kind === "workspace" &&
              (r.view.kind === "sleep" ||
                r.view.kind === "schedules" ||
                r.view.kind === "bots" ||
                r.view.kind === "ssh" ||
                r.view.kind === "peers" ||
                r.view.kind === "native_peers" ||
                r.view.kind === "peer_result" ||
                r.view.kind === "native_peer_result"))) &&
          atReset !== resetEpoch
        ) {
          if (action.action === "send_turn") {
            then?.(r);
          }
          setPending(undefined);
          return;
        }
        if (r.kind === "refused") {
          // A refusal is a failure — a queued refresh does not fire,
          // the stream stops driving until the user asks, and a save
          // conflict waits for an explicit Reload or Refresh: the
          // revision the draft names is never silently rebased.
          autosBlocked = true;
          refreshQueued = false;
          if (action.action === "rewind") {
            submittedRewind = undefined;
          }
          if (action.action === "review_pr" || action.action === "repositories") {
            setPrArm(undefined);
          }
          if (action.action === "save_tasks") {
            setSaveNotice(`${r.message} — Refresh reads the newer list`);
          } else if (action.action === "questions" || action.action === "answer_questions") {
            answeringRequest = undefined;
            setQuestionsNotice(r.message);
          } else if (action.action === "profiles" || action.action === "edit_profiles" || action.action === "workspace") {
            setProfilesNotice(r.message);
          } else {
            setError(r.message);
          }
        } else if (r.kind === "modes") {
          if (epoch === propsEpoch) {
            setModesState(r.state);
          }
          setConfirming(undefined);
        } else if (r.kind === "background") {
          setWorkData(r.work);
        } else if (r.kind === "output") {
          decoder ??= new TextDecoder("utf-8");
          const bytes = Uint8Array.from(atob(r.bytes), (ch) => ch.charCodeAt(0));
          const status =
            r.stage_status != null
              ? `stage ${stageStatusLabel(r.stage_status)} — ${jobStatusLabel(r.status)}`
              : jobStatusLabel(r.status);
          const current = pager();
          // The text is bounded — past the cap the oldest drops first.
          const OUTPUT_CAP = 256 * 1024;
          const append = decoder.decode(bytes, { stream: true });
          const base =
            current !== undefined && current.cursor <= r.cursor ? current.text : "";
          let text = base + append;
          if (text.length > OUTPUT_CAP) {
            text = `…${text.slice(text.length - OUTPUT_CAP)}`;
          }
          setPager({
            target: r.target,
            cursor: r.cursor,
            text,
            status,
          });
        } else if (r.kind === "stopped") {
          // The row may already have vanished — one trailing refresh in
          // `finally` shows the truth, never the request's optimism.
          refreshQueued = true;
        } else if (r.kind === "tasks") {
          if (action.action === "save_tasks") {
            setSaveNotice(undefined);
            // A save is a fresh read — the draft is now the saved text
            // and tracks the next read again.
            draftTouched = false;
            setStaleTasks(undefined);
          }
          if (
            draftTouched &&
            draft() !== r.content &&
            r.revision !== tasksState()?.revision
          ) {
            // A read under a dirty draft lands beside it — `Reload`
            // adopts the newer text, the pair it replaces is the
            // draft's own.
            setStaleTasks({ revision: r.revision, saved: r.content, plan: r.plan });
            setSaveNotice("the task list changed — Reload uses the newer text");
          } else {
            setTasksState({ revision: r.revision, saved: r.content, plan: r.plan });
            setStaleTasks(undefined);
            if (!draftTouched) {
              setDraft(r.content);
            }
          }
        } else if (r.kind === "repositories") {
          setReposData({ issues: r.issues, prs: r.prs, clones: r.clones });
          // A row that stopped minting its handle retires the arm — the
          // frozen call can never fire on a moved listing.
          const armed = prArm();
          if (
            armed &&
            !r.prs.some((pr) => pr.review?.identity === armed.identity)
          ) {
            setPrArm(undefined);
          }
        } else if (r.kind === "pr_reviewed") {
          // The ack binds to the call this panel asked — the action's
          // own identity and decision, and an outcome the decision
          // admits. Submitted is not merged; a terminal word lands
          // only on its own call.
          setPrArm(undefined);
          const honest =
            action.action === "review_pr" &&
            r.identity === action.identity &&
            r.decision === action.decision &&
            (r.outcome === "submitted" ||
              (r.outcome === "merged" && action.decision === "merge") ||
              (r.outcome === "closed" && action.decision === "close"));
          if (honest) {
            setPrNotice(
              r.outcome === "submitted"
                ? "Submitted"
                : r.outcome === "merged"
                  ? "Merged"
                  : "Closed",
            );
            // One trailing refresh re-lists the truth — never a loop.
            refreshQueued = true;
          } else {
            setError("the review answer did not match the request");
          }
        } else if (r.kind === "swarm") {
          setBoards(r.boards);
        } else if (r.kind === "questions") {
          setQuestionsNotice(undefined);
          setQuestionsData(r.requests);
        } else if (r.kind === "acp_choice") {
          refreshQueued = false;
          setAcpChoice(r.choice);
        } else if (r.kind === "workspace") {
          setProfilesNotice(undefined);
          if (r.view.kind === "file") {
            // Only the still-mounted preview consumes the bytes, via `then`.
            refreshQueued = false;
          } else {
            setAcpChoice(undefined);
            setWorkspaceDirty(false);
            if (r.view.kind === "library") setListing(r.view);
            else if (r.view.kind === "secrets") setSecrets(r.view);
            else if (r.view.kind === "rules") setRules(r.view);
            else if (r.view.kind === "sleep") setSleepSheet(r.view);
            else if (r.view.kind === "schedules") setScheduleSheet(r.view);
            else if (r.view.kind === "bots") {
              botSelection = r.view.sheet.selected ?? null;
              setBotSheet(r.view.sheet);
            }
            else if (r.view.kind === "ssh") setSshSheet(r.view.sheet);
            else if (r.view.kind === "peers") {
              setPeersData(r.view.peers);
              setPeerResult(undefined);
            }
            else if (r.view.kind === "native_peers") {
              setNativePeersData(r.view.directory);
              setPeerResult(undefined);
            }
            else if (r.view.kind === "native_peer_result") {
              // The native result binds to this request's own contact —
              // the exact peer row (a renamed or re-suspended row is a
              // different answer), the channel and a nonempty btw
              // answer, or it is a fixed error, never displayed.
              const contact =
                action.action === "workspace" &&
                action.request.kind === "contact_native_peer"
                  ? action.request
                  : undefined;
              const answered = r.view.peer;
              const answerOk =
                contact !== undefined &&
                (contact.mode === "btw"
                  ? (r.view.answer?.trim() ?? "") !== ""
                  : r.view.answer == null);
              if (
                contact === undefined ||
                contact.peer.machine !== answered.machine ||
                contact.peer.session !== answered.session ||
                contact.peer.title !== answered.title ||
                contact.peer.running !== answered.running ||
                contact.peer.suspended ||
                answered.suspended ||
                r.view.mode !== contact.mode ||
                !answerOk
              ) {
                setProfilesNotice("The peer's answer did not match the request");
              } else {
                setPeerResult(r.view);
              }
            }
            else if (r.view.kind === "peer_result") {
              // The result binds to this request's own contact —
              // session, peer, mode and answer shape all match, or it
              // is a fixed error, never a displayed answer.
              const contact =
                action.action === "workspace" && action.request.kind === "contact_peer"
                  ? action.request
                  : undefined;
              if (
                contact === undefined ||
                r.view.sender !== props.sessionId ||
                r.view.peer !== contact.peer.id ||
                r.view.mode !== contact.mode ||
                (r.view.answer != null) !== (contact.mode === "btw")
              ) {
                setProfilesNotice("The peer's answer did not match the request");
              } else {
                setPeerResult(r.view);
              }
            }
            else if (r.view.kind === "access") setAccess(r.view.access);
            else if (r.view.kind === "diagnostics") setDiagnostics(r.view.snapshot);
            else setWorkspace(r.view);
          }
        } else if (r.kind === "profiles") {
          // A write's reply is the post-write view — it replaces the
          // one the write was made under.
          setProfilesNotice(undefined);
          setProfilesData(r.view);
        } else if (r.kind === "answered") {
          setQuestionsNotice(undefined);
          const done = answeringRequest;
          answeringRequest = undefined;
          if (done !== undefined) {
            setQuestionsData((current) =>
              current?.filter((set) => set.request !== done),
            );
          }
        } else if (r.kind === "rewound") {
          // Only the rewind this client submitted becomes the
          // recovered draft — the reply's id must be the submitted
          // action's own, and the text is the armed pair's, never a
          // guess.
          if (
            action.action === "rewind" &&
            submittedRewind?.id === action.entry_id &&
            r.entry_id === action.entry_id
          ) {
            const text = submittedRewind.text;
            submittedRewind = undefined;
            setRewindArmed(undefined);
            setRestoredDraft({ text, attachments: r.attachments });
            // The old timeline's rows are gone — the view moves to
            // the queue the recovered draft edits.
            setHistoryData(undefined);
            setHistoryBefore(undefined);
            setHistoryRevision(undefined);
            setArchived(undefined);
            historyPagedBack = false;
            setQueueData(undefined);
            botSelection = null;
            setView("queue");
          } else {
            // Another client's rewind — the stale rows go away.
            submittedRewind = undefined;
            botSelection = null;
            setHistoryData(undefined);
            setHistoryBefore(undefined);
            setHistoryRevision(undefined);
            setArchived(undefined);
            historyPagedBack = false;
          }
        } else if (r.kind === "queue") {
          // A send's or removal's reply IS the fresh queue.
          setQueueData(r.entries);
        } else if (r.kind === "history") {
          const older = action.action === "history" && action.before != null;
          if (older && r.revision !== historyRevision()) {
            // The page answers a different moment than the view — its
            // rows stay out AND its state is never adopted: the shown
            // rows stay readable but no paging or archive may ride them,
            // and automatic refresh blocks until an explicit latest read.
            setHistoryBefore(undefined);
            setHistoryRevision(undefined);
            setArchived(undefined);
            historyPagedBack = false;
            autosBlocked = true;
            setError("the history changed — refresh");
          } else {
            if (older) {
              setHistoryData((current) => [...r.entries, ...(current ?? [])]);
            } else {
              // A latest read — explicit refresh or the archive
              // write's own reply — re-reads the head and ends the
              // paged-back pause.
              setHistoryData(r.entries);
              historyPagedBack = false;
            }
            setHistoryBefore(r.before ?? undefined);
            setArchived(r.archived);
            setHistoryRevision(r.revision);
          }
          // Any History answer ends an armed archive or rewind — the
          // view they quoted is gone either way.
          if (confirming() === "archive" || confirming() === "rewind") {
            setConfirming(undefined);
            setRewindArmed(undefined);
          }
        } else {
          setReply(r);
        }
        then?.(r);
      })
      .catch((cause: unknown) => {
        // Dismissing a panel drops its answer, not a wait on this route.
        if (session === props.sessionId && cause instanceof ApiProblem && cause.retryAfterMs != null) {
          retryCooldownUntil = Math.max(retryCooldownUntil, Date.now() + cause.retryAfterMs);
          props.onRetryUntil?.(retryCooldownUntil);
        }
        if (gen !== generation) {
          return;
        }
        // A failed request ends event-driven refreshes and drops a
        // queued one — the next read is the user's, never a timer's.
        autosBlocked = true;
        refreshQueued = false;
        if (confirming() === "archive" || confirming() === "rewind") {
          setConfirming(undefined);
          setRewindArmed(undefined);
        }
        if (action.action === "rewind") {
          submittedRewind = undefined;
        }
        if (action.action === "repositories" || action.action === "review_pr") {
          setPrArm(undefined);
        }
        if (cause instanceof ApiProblem && cause.retryAfterMs != null) {
          setError(
            `${cause.message} — try again after ${Math.ceil(cause.retryAfterMs / 1000)}s`,
          );
        } else {
          setError(
            cause instanceof Error ? cause.message : "the action could not run",
          );
        }
      })
      .finally(() => {
        if (gen !== generation) {
          return;
        }
        setPending(undefined);
        // A queued invalidation or a finished stop fires exactly one
        // trailing refresh — never a queue of them. A dirty draft is
        // safe: a tasks read lands beside it, never over it.
        if (refreshQueued) {
          refreshQueued = false;
          if (view() === "questions") {
            if (Date.now() >= retryCooldownUntil) {
              void run("Questions", { action: "questions" });
            }
            return;
          }
          const which = sectionView("all");
          if (
            which !== undefined &&
            Date.now() >= retryCooldownUntil &&
            !(which === "history" && historyPagedBack)
          ) {
            void refreshView(which);
          }
        }
      });
  };

  /** The action a work view refreshes with. */
  function viewAction(
    which: "jobs" | "tasks" | "repos" | "swarm" | "queue" | "history",
  ): MayAction {
    switch (which) {
      case "jobs":
        return { action: "background" };
      case "tasks":
        return { action: "tasks" };
      case "repos":
        setPrArm(undefined);
        return { action: "repositories" };
      case "swarm":
        return { action: "swarm" };
      case "queue":
        return { action: "queue" };
      case "history":
        return { action: "history" };
    }
  }

  /** One work view's refresh — the panel's only automatic read. */
  const reviewPr = () => {
    const arm = prArm();
    if (!arm) {
      return;
    }
    setPrNotice(undefined);
    // The submit freezes — the frozen row's own Confirm/Cancel is gone
    // while the call is in flight, and pending disables the rest.
    setPrArm(undefined);
    run("review", {
      action: "review_pr",
      identity: arm.identity,
      decision: arm.decision,
    });
  };

  function refreshView(
    which: "jobs" | "tasks" | "repos" | "swarm" | "queue" | "history" | "profiles" | "bots",
  ) {
    if (which === "profiles") {
      if (view() === "secrets") {
        // Secrets drafts die on the invalidation itself — this arm
        // just re-reads.
        runTool({ kind: "secrets" });
        return;
      }
      if (view() === "rules") {
        runTool({ kind: "rules", source: rulesSource() });
        return;
      }
      if (view() === "sleep") {
        runTool({ kind: "sleep" });
        return;
      }
      if (view() === "schedules") {
        runTool({ kind: "schedules" });
        return;
      }
      if (view() === "bots") {
        runTool({ kind: "bots", selected: botSheet()?.selected ?? botSelection });
        return;
      }
      if (view() === "ssh") {
        runTool({ kind: "ssh" });
        return;
      }
      if (view() === "peers") {
        // A fresh read replaces both stores — a failed read shows
        // "Could not read", never a stale target under either network.
        setPeersData(undefined);
        setNativePeersData(undefined);
        setPeerResult(undefined);
        runTool(peerSource() === "native" ? { kind: "native_peers" } : { kind: "peers" });
        return;
      }
      if (view() === "access") return runTool({ kind: "access", repo: access()?.repo ?? null });
      if (view() === "diagnostics") return runTool({ kind: "diagnostics" });
      if (view() === "library") {
        if (!workspaceDirty()) runTool({ kind: "library", directory: listing()?.directory ?? libraryRoot });
        return;
      }
      const tool = workspace();
      if (tool !== undefined) {
        if (workspaceDirty()) {
          setProfilesNotice("Workspace changed. Reload to discard this draft.");
          return;
        }
        return reloadTool(tool);
      }
      return run("Profiles", {
        action: "profiles",
        profile: profilesData()?.selected ?? null,
      });
    }
    if (which === "bots") {
      runTool({ kind: "bots", selected: botSheet()?.selected ?? botSelection });
      return;
    }
    return run("Refresh", viewAction(which));
  }

  /** Opens a turns view with its first read. */
  function openTurns(which: "queue" | "history") {
    setConfirming(undefined);
    setPager(undefined);
    decoder = undefined;
    // A fresh open shows nothing cached — a failed first read must not
    // leave another session's rows behind.
    if (which === "queue") {
      setQueueData(undefined);
    } else {
      setHistoryData(undefined);
      setHistoryBefore(undefined);
      setArchived(undefined);
      setHistoryRevision(undefined);
      setRewindArmed(undefined);
      historyPagedBack = false;
    }
    setView(which);
    setWorkOpen(true);
    autosBlocked = false;
    void refreshView(which);
  }

  /** The draft's send — one `send_turn`, the reply writes the queue.
   * `onSent` fires on the send's success alone — a refused or failed
   * send keeps the draft. */
  function sendTurn(
    mode: MayDelivery,
    content: string,
    attachments: MayAttachmentInput[],
    onSent: () => void,
  ) {
    void run(
      "Sending",
      {
        action: "send_turn",
        mode,
        content,
        attachments,
      },
      (reply) => {
        if (reply.kind === "queue") {
          onSent();
        }
      },
    );
  }

  /** A confirmed queue removal. */
  function removeQueued(target: string) {
    void run("Removing", { action: "remove_queued", target });
  }

  /** Drops the armed archive — the same state a cancel confirms. */
  function cancelArchive() {
    setConfirming(undefined);
  }

  /** The two-step rewind — the arm binds the row's own id, the view's
   * revision and the row's text as ONE target; firing submits the
   * armed values, never whatever the view now shows. */
  function rewindSession(entryId: string, text: string) {
    const armed = rewindArmed();
    if (confirming() !== "rewind" || armed?.id !== entryId) {
      const revision = historyRevision();
      if (revision === undefined) {
        return;
      }
      // Whatever the arm now holds — a different row's or nothing —
      // this click retargets it to THIS row, whole.
      setRewindArmed({ id: entryId, revision, text });
      setConfirming("rewind");
      return;
    }
    setConfirming(undefined);
    setRewindArmed(undefined);
    // The submitted pair survives the reset that precedes the reply —
    // a second click during the request is a no-op, never a repost.
    submittedRewind = { id: armed.id, text: armed.text };
    void run("Rewinding", {
      action: "rewind",
      entry_id: armed.id,
      revision: armed.revision,
    });
  }

  /** Drops the armed rewind — the same state a cancel confirms. */
  function cancelRewind() {
    setConfirming(undefined);
    setRewindArmed(undefined);
  }

  /** The native archive/reopen — confirmed against the view's own
   * revision; a view that never read one cannot fire it. */
  function archiveSession() {
    const revision = historyRevision();
    if (revision === undefined) {
      return;
    }
    if (confirming() !== "archive") {
      // An armed rewind answers the same view — its arm goes first;
      // the archive confirm is a different question.
      setRewindArmed(undefined);
      setConfirming("archive");
      return;
    }
    setConfirming(undefined);
    const next = !archived();
    void run(
      next ? "Archiving" : "Reopening",
      { action: "set_archived", archived: next, revision },
    );
  }

  /** The next older history page — `before` the last reply's cursor.
   * Paging back pauses the event-driven latest refresh until an
   * explicit Refresh. */
  function olderHistory() {

    const before = historyBefore();
    if (before === undefined) {
      return;
    }
    historyPagedBack = true;
    void run("Older", { action: "history", before });
  }

  /** The latest read the Refresh button asks for — ends a paged-back
   * pause. */
  function latestTurns(which: "queue" | "history") {
    autosBlocked = false;
    historyPagedBack = false;
    void refreshView(which);
  }

  /** Opens a work view with its first read. */
  function openWork(which: "jobs" | "tasks" | "repos" | "swarm") {
    setConfirming(undefined);
    setPager(undefined);
    decoder = undefined;
    setView(which);
    setWorkOpen(true);
    autosBlocked = false;
    if (which === "tasks") {
      setStaleTasks(undefined);
      setSaveNotice(undefined);
    }
    void refreshView(which);
  }

  /** Opens the questions form with its first read. */
  function openQuestions() {
    setConfirming(undefined);
    setPager(undefined);
    decoder = undefined;
    setQuestionsNotice(undefined);
    setView("questions");
    setWorkOpen(true);
    autosBlocked = false;
    void run("Questions", { action: "questions" });
  }

  /** Opens the profiles surface with its first read. */
  function openProfiles() {
    setConfirming(undefined);
    setPager(undefined);
    decoder = undefined;
    refreshQueued = false;
    setProfilesData(undefined);
    setProfilesNotice(undefined);
    setView("profiles");
    setWorkOpen(true);
    autosBlocked = false;
    void run("Profiles", { action: "profiles" });
  }

  function runTool(request: MayWorkspaceRequest) {
    setProfilesNotice(undefined);
    if (request.kind === "bots") {
      botSelection = request.selected ?? null;
    }
    if (
      request.kind === "change_bot" &&
      request.change.kind === "remove"
    ) {
      botSelection = null;
    }
    run("Workspace", { action: "workspace", request });
  }

  function reloadTool(tool: NonNullable<ReturnType<typeof workspace>>) {
    if (tool.kind === "skills") {
      runTool({ kind: "skills", profile: tool.profile });
    } else {
      runTool({ kind: tool.kind });
    }
  }

  /** Selecting another profile re-reads it — never a live switch. */
  function selectProfile(id: string) {
    setProfilesNotice(undefined);
    void run("Profiles", { action: "profiles", profile: id });
  }

  /** One profiles write — signed with the view's own revision. */
  function editProfiles(change: MayProfileChange) {
    const view = profilesData();
    if (view === undefined) {
      return;
    }
    setProfilesNotice(undefined);
    void run("Profiles", {
      action: "edit_profiles",
      profile: view.selected,
      revision: view.revision,
      change,
    });
  }

  /** A confirmed submit — the set's own request, its own order. */
  function submitAnswers(request: string, answers: MayAnswer[]) {
    answeringRequest = request;
    run("Answers", { action: "answer_questions", request, answers });
  }

  /** A job or stage output read from the start. */
  function readOutput(target: MayOutputTarget) {
    decoder = new TextDecoder("utf-8");
    setPager(undefined);
    setView("output");
    run("Read output", { action: "read_output", target, cursor: 0 });
  }

  /** The next chunk of the open read. */
  function readMore() {
    const current = pager();
    if (current === undefined) {
      return;
    }
    run("Read output", {
      action: "read_output",
      target: current.target,
      cursor: current.cursor,
    });
  }

  /** Arms a job's stop — the second click on the same row fires it. */
  function stopJob(pid: number, identity: string) {
    const key = `job:${identity}`;
    if (confirming() !== key) {
      setConfirming(key);
      return;
    }
    setConfirming(undefined);
    run("Stop job", { action: "kill_job", target: { pid, identity } });
  }

  /** Arms a run's cancel — the second click on the same row fires it. */
  function cancelRun(runId: string, identity: string) {
    const key = `run:${identity}`;
    if (confirming() !== key) {
      setConfirming(key);
      return;
    }
    setConfirming(undefined);
    run("Cancel run", {
      action: "cancel_subagent",
      target: { runId, identity },
    });
  }

  /** Saves the draft under the revision it was read at. */
  function saveDraft() {
    const state = tasksState();
    if (state === undefined) {
      return;
    }
    run("Save tasks", {
      action: "save_tasks",
      revision: state.revision,
      content: draft(),
    });
  }

  /** The read that waited beside the draft becomes the draft. */
  function reloadDraft() {
    const stale = staleTasks();
    if (stale === undefined) {
      return;
    }
    setTasksState(stale);
    setStaleTasks(undefined);
    // The draft is the adopted text — its dirt starts from it.
    draftTouched = false;
    setDraft(stale.saved);
    setSaveNotice(undefined);
  }

  /** The draft goes back to the saved text. */
  function discardDraft() {
    setStaleTasks(undefined);
    const state = tasksState();
    if (state === undefined) {
      return;
    }
    draftTouched = false;
    setDraft(state.saved);
    setSaveNotice(undefined);
  }

  /** A `may_work` section → the view it concerns — `all` the open one. */
  function sectionView(
    section: MayWorkSection,
  ): "jobs" | "tasks" | "repos" | "swarm" | "queue" | "history" | "profiles" | "bots" | undefined {
    if (section === "all") {
      const v = view();
      if (v === "bots") return "bots";
      if (v === "library" || v === "diagnostics" || v === "access" || v === "secrets" || v === "rules" || v === "sleep" || v === "schedules" || v === "ssh" || v === "peers") return "profiles";
      return v === "output"
        ? "jobs"
        : v === "jobs" ||
            v === "tasks" ||
            v === "repos" ||
            v === "swarm" ||
            v === "queue" ||
            v === "history" ||
            v === "profiles"
          ? v
          : undefined;
    }
    if (section === "profiles") {
      return view() === "profiles" || view() === "access" || view() === "secrets" || view() === "rules" || view() === "sleep" || view() === "schedules" || view() === "bots" || view() === "ssh" || view() === "peers" ? "profiles" : undefined;
    }
    // A bots frame refreshes only the open bots sheet — never the
    // picker or another tool.
    if (section === "bots") {
      return view() === "bots" ? "bots" : undefined;
    }
    const which =
      section === "background"
        ? "jobs"
        : section === "tasks"
          ? "tasks"
          : section === "repositories"
            ? "repos"
            : section === "queue"
              ? "queue"
              : section === "history"
                ? "history"
                : "swarm";
    // Only the open relevant panel refreshes.
    return view() === which || (view() === "output" && which === "jobs") ? which : undefined;
  }

  /** An event invalidation → one refresh of the open relevant panel. */
  createEffect(
    on(
      () => props.workSection,
      (latest) => {
        if (latest == null || !workOpen()) {
          return;
        }
        const which = sectionView(latest.section);
        if (which === undefined) {
          return;
        }
        // Secrets are volatile — the invalidation drops armed edits
        // and the listing before any refresh decides anything.
        if (view() === "secrets") {
          clearWorkspace();
        }
        // Rules drafts and armed confirms never rebase onto a refresh.
        if (view() === "rules") {
          setRules(undefined);
        }
        // Armed sleep/schedules intent and revealed webhook addresses
        // die with the invalidation, never rebased onto a new revision.
        if (view() === "sleep") {
          setSleepSheet(undefined);
        }
        if (view() === "schedules") {
          setScheduleSheet(undefined);
        }
        if (view() === "bots") {
          setBotSheet(undefined);
        }
        if (view() === "ssh") {
          setSshSheet(undefined);
        }
        if (view() === "peers") {
          setPeersData(undefined);
          setNativePeersData(undefined);
          setPeerResult(undefined);
        }
        // An automation sheet invalidated mid-flight: bump the epoch
        // so a sleep/schedules/reveal reply is dropped in `run` — a
        // pending request's own refresh still queues instead.
        if (view() === "schedules" || view() === "sleep" || view() === "bots" || view() === "ssh" || view() === "peers") {
          resetEpoch += 1;
        }
        // Older pages on screen hold the latest read — an event or a
        // queued invalidation waits for an explicit Refresh.
        if (which === "history" && historyPagedBack) {
          return;
        }
        // A dirty draft holds only the tasks view — jobs, repos and the
        // board refresh under any draft; a pending request coalesces
        // the invalidation into one trailing refresh.
        if (
          autosBlocked ||
          (which === "tasks" && dirty()) ||
          Date.now() < retryCooldownUntil
        ) {
          return;
        }
        if (pending() !== undefined) {
          refreshQueued = true;
          return;
        }
        void refreshView(which);
      },
    ),
  );

  /** A `may_rewound` — whichever client landed it, the old timeline
   *  is gone: arms, paging and stale rows clear even mid-request; the
   *  draft the user is typing stays. */
  createEffect(
    on(
      () => props.rewindEvent,
      (latest) => {
        if (latest == null) {
          return;
        }
        if (view() === "secrets") {
          clearWorkspace();
        }
        if (view() === "rules") {
          setRules(undefined);
        }
        if (view() === "sleep" || view() === "schedules" || view() === "bots" || view() === "ssh" || view() === "peers") {
          setSleepSheet(undefined);
          setScheduleSheet(undefined);
          setBotSheet(undefined);
          setSshSheet(undefined);
          setPeersData(undefined);
          setNativePeersData(undefined);
          setPeerResult(undefined);
        }
        setConfirming(undefined);
        setRewindArmed(undefined);
        historyPagedBack = false;
        setHistoryData(undefined);
        setHistoryBefore(undefined);
        setHistoryRevision(undefined);
        setArchived(undefined);
        setQueueData(undefined);
        // Reads already answered by a newer moment are dropped in
        // `run`; Retry-After and pending mutations are untouched.
        resetEpoch += 1;
      },
      { defer: true },
    ),
  );

  /** A `may_questions_changed` refreshes the open form once — a closed
   *  panel reads nothing, the badge still moves. */
  createEffect(
    on(
      () => props.questionsEvent,
      (latest) => {
        if (latest == null || !workOpen() || view() !== "questions") {
          return;
        }
        if (autosBlocked || Date.now() < retryCooldownUntil) {
          return;
        }
        if (pending() !== undefined) {
          refreshQueued = true;
          return;
        }
        void run("Questions", { action: "questions" });
      },
    ),
  );

  /**
   * The repos surface's clears — arm, notice, listing and any call in
   * flight — shared by the Back button and the dead-link path.
   */
  function clearRepos() {
    setPrArm(undefined);
    setPrNotice(undefined);
    setReposData(undefined);
    if (pending() !== undefined) {
      generation += 1;
      setPending(undefined);
      refreshQueued = false;
    }
  }

  /** The machine or the relay returning invalidates the open panel. */
  let lastUp: boolean | undefined;
  createEffect(() => {
    const up = (props.machineUp ?? false) && (props.relayLive ?? true);
    const was = lastUp;
    lastUp = up;
    if (was === true && !up && workOpen() && view() === "repos") {
      // A dead link retires the armed call and the listing it armed —
      // a pending review's late reply is refused by generation.
      clearRepos();
    }
    if (was === true && !up && workOpen() && (view() === "secrets" || view() === "rules" || view() === "sleep" || view() === "schedules" || view() === "bots" || view() === "ssh" || view() === "peers")) {
      // No stale secrets readback after a disconnect: the listing and
      // edits die, and a pending secrets request's reply is refused by
      // generation so it never lands.
      clearWorkspace();
      if (pending() === "Workspace") {
        generation += 1;
        setPending(undefined);
        refreshQueued = false;
      }
    }
    if (was === false && up && workOpen()) {
      if (view() === "questions") {
        if (!autosBlocked && pending() === undefined && Date.now() >= retryCooldownUntil) {
          void run("Questions", { action: "questions" });
        }
        return;
      }
      const which = sectionView("all");
      if (which === "profiles" && !autosBlocked && pending() !== undefined && Date.now() >= retryCooldownUntil) {
        refreshQueued = true;
        return;
      }
      if (
        which !== undefined &&
        !autosBlocked &&
        !(which === "tasks" && dirty()) &&
        !(which === "history" && historyPagedBack) &&
        pending() === undefined &&
        Date.now() >= retryCooldownUntil
      ) {
        void refreshView(which);
      }
    }
  });

  const ask = () => {
    const text = question().trim();
    if (text.length === 0) {
      return;
    }
    // The question stays until its answer does — a failure or a refusal
    // keeps the words for a retry rather than dropping them.
    run("Side question", { action: "btw", question: text }, (r) => {
      if (r.kind !== "refused") {
        setQuestion("");
      }
    });
  };

  const compact = () => {
    const text = focus().trim();
    run("Compact", { action: "compact", focus: text.length > 0 ? text : null });
  };

  const actions: ActionSpec[] = [
    { label: "Progress", action: () => ({ action: "progress" }) },
    { label: "Recap", action: () => ({ action: "recap" }) },
    { label: "Usage", action: () => ({ action: "usage" }) },
    { label: "Context", action: () => ({ action: "context" }) },
    { label: "Export context", action: () => ({ action: "context_dump" }) },
  ];

  /** The modes view is a destination, not an action card: opening it
   *  refreshes the readback once and the panel shows the newest state —
   *  the relay's or the reply's, whichever is later. */
  const openModes = () => {
    setConfirming(undefined);
    setView("modes");
    run("Modes", { action: "modes" });
  };

  const PLANS: { value: MayPlan; label: string }[] = [
    { value: "disabled", label: "Disabled" },
    { value: "draft", label: "Draft" },
    { value: "approved", label: "Approved" },
  ];

  const setPlan = (plan: MayPlan) =>
    run("Plan", { action: "set_plan", plan });
  const setExecution = (execution: MayExecution) =>
    run("Execution", { action: "set_execution", execution });
  const disableMemory = () => run("Memory", { action: "disable_memory" });
  const setYolo = (enabled: boolean) => run("Approvals", { action: "set_yolo", enabled });
  const applyTruman = () => {
    const prompt = trumanPrompt().trim() || modes()?.truman?.prompt || "";
    const model = trumanModel() || modes()?.truman?.model || "";
    if (prompt.length === 0 || model.length === 0) {
      setError("a Truman prompt and model are required");
      return;
    }
    // Effort: "" keeps what runs, "__clear" clears it explicitly — a
    // prompt-only edit never loses the effort it already had.
    const chosen = trumanEffort();
    const effort =
      chosen === "__clear"
        ? null
        : chosen !== ""
          ? chosen
          : (modes()?.truman?.effort ?? null);
    run("Truman", {
      action: "set_truman",
      truman: { prompt, model, effort },
    });
  };

  /** A Truman model change drops an effort the new model does not take —
   *  sending it would be a wire the catalog refuses. */
  const changeTrumanModel = (model: string) => {
    setTrumanModel(model);
    const effort = trumanEffort() || modes()?.truman?.effort || "";
    const offered = (props.models ?? []).find((o) => `flyco::${o.id}` === model);
    if (effort !== "" && offered != null && !offered.efforts.includes(effort)) {
      setTrumanEffort("__clear");
    }
  };
  const clearTruman = () => run("Truman", { action: "set_truman", truman: null });

  /** Two-step confirm: first click arms, second runs. */
  const confirmable = (key: string, label: string, act: () => void, armedLabel?: string) => (
    <button
      type="button"
      class={styles.action}
      disabled={pending() !== undefined}
      onClick={() => {
        if (confirming() === key) {
          setConfirming(undefined);
          act();
        } else {
          setConfirming(key);
        }
      }}
    >
      {confirming() === key ? (armedLabel ?? `Confirm ${label}?`) : label}
    </button>
  );

  return (
    <Popover
      label="May"
      align="end"
      side="top"
      panelClass={styles.panel}
      onOpenChange={(open) => {
        if (!open) {
          // A dismissal — trigger, outside press or Esc alike — drops
          // the work surface: in-flight answers die by generation, an
          // armed confirm disarms, a queued refresh drops, the view
          // returns to the menu, and no stream event refreshes a
          // hidden panel.
          setWorkOpen(false);
          setView("main");
          setConfirming(undefined);
          setPending(undefined);
          setPager(undefined);
          decoder = undefined;
          generation += 1;
          refreshQueued = false;
          setQueueData(undefined);
          setHistoryData(undefined);
          setHistoryBefore(undefined);
          historyPagedBack = false;
          // A dismissed form drops its half-typed answers — secrets
          // included; the sets re-read on the next open.
          setQuestionsData(undefined);
          setQuestionsNotice(undefined);
          answeringRequest = undefined;
          setProfilesData(undefined);
          setProfilesNotice(undefined);
          clearWorkspace();
        }
      }}
      trigger={(attrs) => (
        <button
          id={attrs.id}
          onClick={attrs.onClick}
          aria-expanded={attrs.expanded()}
          aria-haspopup="dialog"
          type="button"
          class={composer.chip}
          title="May actions"
          disabled={props.disabled}
        >
          <Logomark mark={HARNESS_MARK["may"]} size={13} />
          <span class={composer.chipLabel}>May</span>
          <Show when={(props.questionsEvent?.pending ?? 0) > 0}>
            <span class={styles.chipBadge} aria-hidden="true">
              {props.questionsEvent!.pending}
            </span>
          </Show>
        </button>
      )}
    >
      {() => (
        <div
          class={composer.popover}
          onKeyDown={(event) => {
            if (event.key !== "Escape") {
              event.stopPropagation();
            }
          }}
        >
          <Show when={view() === "main"}>
          <form
            class={styles.askRow}
            onSubmit={(event) => {
              event.preventDefault();
              event.stopPropagation();
              ask();
            }}
          >
            <input
              class={styles.input}
              type="text"
              value={question()}
              onInput={(event) => setQuestion(event.currentTarget.value)}
              placeholder="Ask a side question…"
              aria-label="Side question"
              disabled={pending() !== undefined}
            />
            <button
              type="submit"
              class={styles.action}
              disabled={pending() !== undefined || question().trim().length === 0}
            >
              Ask
            </button>
          </form>
          <div class={styles.actions} role="group" aria-label="May actions">
            <For each={actions}>
              {(spec) => (
                <button
                  type="button"
                  class={styles.action}
                  disabled={pending() !== undefined}
                  onClick={() => run(spec.label, spec.action())}
                >
                  {spec.label}
                </button>
              )}
            </For>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={openQuestions}
            >
              Questions
              <Show when={(props.questionsEvent?.pending ?? 0) > 0}>
                <span class={styles.badge} aria-hidden="true">
                  {props.questionsEvent!.pending}
                </span>
              </Show>
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={openProfiles}
            >
              Profiles
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("access");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "access", repo: null });
              }}>
              Project access
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("secrets");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "secrets" });
              }}>
              Secrets
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("rules");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "rules", source: rulesSource() });
              }}>
              Import rules
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("sleep");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "sleep" });
              }}>
              Sleep
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("schedules");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "schedules" });
              }}>
              Scheduled tasks
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("bots");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "bots", selected: null });
              }}>
              Bots
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("ssh");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "ssh" });
              }}>
              SSH
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("peers");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "peers" });
              }}>
              Peers
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("library");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "library", directory: libraryRoot });
              }}>
              Library
            </button>
            <button type="button" class={styles.action} disabled={pending() !== undefined}
              onClick={() => {
                clearWorkspace();
                setView("diagnostics");
                setWorkOpen(true);
                autosBlocked = false;
                runTool({ kind: "diagnostics" });
              }}>
              Diagnostics
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={openModes}
            >
              Modes
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={() => openWork("jobs")}
            >
              Jobs
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={() => openWork("tasks")}
            >
              Tasks
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={() => openWork("repos")}
            >
              Repos
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={() => openWork("swarm")}
            >
              Swarm
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={() => openTurns("queue")}
            >
              Queue
            </button>
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={() => openTurns("history")}
            >
              History
            </button>
            <input
              class={styles.input}
              type="text"
              value={focus()}
              onInput={(event) => setFocus(event.currentTarget.value)}
              placeholder="Focus…"
              aria-label="Compaction focus"
              disabled={pending() !== undefined}
            />
            <button
              type="button"
              class={styles.action}
              disabled={pending() !== undefined}
              onClick={compact}
            >
              Compact
            </button>
          </div>
          </Show>
          <Show when={view() === "modes"}>
            <button
              type="button"
              class={styles.action}
              aria-label="Back to May actions"
              onClick={() => {
                setConfirming(undefined);
                setView("main");
              }}
            >
              Back
            </button>
            <Show when={modes()}>
            {(m) => (
              <section class={styles.modes} aria-label="May modes">
                <dl class={styles.metrics}>
                  <Metric label="Plan">{m().plan}</Metric>
                  <Metric label="Execution">
                    {m().execution.mode}
                    <Show when={sidekickOf(m().execution) != null}>
                      {" "}
                      {bare(sidekickOf(m().execution) ?? "")}
                    </Show>
                  </Metric>
                  <Metric label="Truman">
                    {m().truman == null ? "off" : bare(m().truman!.model)}
                  </Metric>
                  <Show when={m().truman != null}>
                    <Metric label="Truman premise">{m().truman!.prompt}</Metric>
                    <Show when={m().truman!.effort != null}>
                      <Metric label="Truman effort">{m().truman!.effort}</Metric>
                    </Show>
                  </Show>
                  <Metric label="Memory">{m().memory_off ? "off" : "on"}</Metric>
                  <Metric label="Unattended">{m().yolo ? "on" : "off"}</Metric>
                  <Show when={m().fusion_active_agent != null}>
                    <Metric label="Active member">{m().fusion_active_agent}</Metric>
                  </Show>
                </dl>
                <div class={styles.actions} role="group" aria-label="Plan state">
                  <For each={PLANS}>
                    {(plan) => (
                      <button
                        type="button"
                        class={styles.action}
                        aria-pressed={m().plan === plan.value}
                        disabled={pending() !== undefined || m().plan === plan.value}
                        onClick={() => setPlan(plan.value)}
                      >
                        {plan.label}
                      </button>
                    )}
                  </For>
                </div>
                <div class={styles.actions} role="group" aria-label="Execution mode">
                  <button
                    type="button"
                    class={styles.action}
                    aria-pressed={m().execution.mode === "standard"}
                    disabled={pending() !== undefined || m().execution.mode === "standard"}
                    onClick={() => setExecution({ mode: "standard" })}
                  >
                    Standard
                  </button>
                  <button
                    type="button"
                    class={styles.action}
                    aria-pressed={m().execution.mode === "orchestrator"}
                    disabled={
                      pending() !== undefined || m().execution.mode === "orchestrator"
                    }
                    onClick={() => setExecution({ mode: "orchestrator" })}
                  >
                    Orchestrator
                  </button>
                  <select
                    class={styles.input}
                    aria-label="Fusion sidekick model"
                    disabled={pending() !== undefined}
                    value={fusionModel()}
                    onChange={(event) => setFusionModel(event.currentTarget.value)}
                  >
                    <option value="">Sidekick model…</option>
                    <For each={props.models ?? []}>
                      {(model) => <option value={model.id}>{model.id}</option>}
                    </For>
                  </select>
                  <button
                    type="button"
                    class={styles.action}
                    disabled={pending() !== undefined || fusionModel().length === 0}
                    onClick={() =>
                      setExecution({
                        mode: "fusion",
                        sidekickModel: `flyco::${fusionModel()}`,
                      })
                    }
                  >
                    Fuse
                  </button>
                </div>
                <div class={styles.actions} role="group" aria-label="Truman simulator">
                  <input
                    class={styles.input}
                    type="text"
                    value={trumanPrompt()}
                    onInput={(event) => setTrumanPrompt(event.currentTarget.value)}
                    placeholder={m().truman?.prompt ?? "Truman premise…"}
                    aria-label="Truman premise"
                    disabled={pending() !== undefined}
                  />
                  <select
                    class={styles.input}
                    aria-label="Truman model"
                    disabled={pending() !== undefined}
                    value={trumanModel() || m().truman?.model || ""}
                    onChange={(event) => changeTrumanModel(event.currentTarget.value)}
                  >
                    <option value="">Model…</option>
                    <For each={props.models ?? []}>
                      {(model) => (
                        <option value={`flyco::${model.id}`}>{model.id}</option>
                      )}
                    </For>
                  </select>
                  <select
                    class={styles.input}
                    aria-label="Truman effort"
                    disabled={pending() !== undefined}
                    value={trumanEffort() || m().truman?.effort || ""}
                    onChange={(event) => setTrumanEffort(event.currentTarget.value)}
                  >
                    <option value="">Effort…</option>
                    <For each={trumanCatalog()?.efforts ?? []}>
                      {(level) => <option value={level}>{level}</option>}
                    </For>
                    <option value="__clear">Clear effort</option>
                  </select>
                  <Show
                    when={m().truman != null}
                    fallback={confirmable(
                      "truman",
                      "Enable Truman",
                      applyTruman,
                      "Enable Truman and turn memory off for this session?",
                    )}
                  >
                    <button
                      type="button"
                      class={styles.action}
                      disabled={pending() !== undefined}
                      onClick={applyTruman}
                    >
                      Set
                    </button>
                  </Show>
                  <Show when={m().truman != null}>
                    <button
                      type="button"
                      class={styles.action}
                      disabled={pending() !== undefined}
                      onClick={clearTruman}
                    >
                      Off
                    </button>
                  </Show>
                </div>
                <div class={styles.actions} role="group" aria-label="Session flags">
                  <Show when={!m().memory_off}>
                    {confirmable("memory", "Turn memory off", disableMemory)}
                  </Show>
                  <Show when={m().yolo}>
                    <button
                      type="button"
                      class={styles.action}
                      disabled={pending() !== undefined}
                      onClick={() => setYolo(false)}
                    >
                      Disable unattended approvals
                    </button>
                  </Show>
                  <Show when={!m().yolo}>
                    <button
                      type="button"
                      class={styles.action}
                      disabled
                      aria-label="Unattended approvals: managed by Flyco policy"
                      title="Managed by Flyco policy"
                    >
                      Unattended approvals
                    </button>
                  </Show>
                </div>
              </section>
            )}
            </Show>
          </Show>
          <Show when={view() === "jobs"}>
            <div class={styles.actions}>
              <button
                type="button"
                class={styles.action}
                aria-label="Back to May actions"
                onClick={() => {
                  setConfirming(undefined);
                  setView("main");
                }}
              >
                Back
              </button>
              <button
                type="button"
                class={styles.action}
                disabled={pending() !== undefined}
                onClick={() => void refreshView("jobs")}
              >
                Refresh
              </button>
            </div>
            <JobsView
              work={workData()}
              outputTarget={undefined}
              confirming={confirming()}
              pending={pending()}
              onStopJob={stopJob}
              onCancelRun={cancelRun}
              onRead={readOutput}
            />
          </Show>
          <Show when={view() === "output"}>
            <OutputView
              pending={pending()}
              text={pager()?.text ?? ""}
              status={pager()?.status ?? ""}
              onMore={readMore}
              onBack={() => {
                setPager(undefined);
                setView("jobs");
              }}
            />
          </Show>
          <Show when={view() === "tasks"}>
            <div class={styles.actions}>
              <button
                type="button"
                class={styles.action}
                aria-label="Back to May actions"
                onClick={() => setView("main")}
              >
                Back
              </button>
              <button
                type="button"
                class={styles.action}
                disabled={pending() !== undefined}
                onClick={() => void refreshView("tasks")}
              >
                Refresh
              </button>
            </div>
            <TasksView
              saved={tasksState()?.saved}
              plan={tasksState()?.plan}
              draft={draft()}
              dirty={dirty()}
              stale={staleTasks() !== undefined}
              notice={saveNotice()}
              pending={pending()}
              onDraft={(text) => {
                draftTouched = true;
                setDraft(text);
              }}
              onSave={saveDraft}
              onReload={reloadDraft}
              onDiscard={discardDraft}
            />
          </Show>
          <Show when={view() === "repos"}>
            <div class={styles.actions}>
              <button
                type="button"
                class={styles.action}
                aria-label="Back to May actions"
                onClick={() => {
                  clearRepos();
                  setView("main");
                }}
              >
                Back
              </button>
              <button
                type="button"
                class={styles.action}
                disabled={pending() !== undefined}
                onClick={() => void refreshView("repos")}
              >
                Refresh
              </button>
            </div>
            <RepositoriesView
              pending={pending()}
              busy={
                props.disabled === true ||
                props.machineUp === false ||
                props.relayLive === false
              }
              issues={reposData()?.issues}
              prs={reposData()?.prs}
              clones={reposData()?.clones}
              arm={prArm()}
              notice={prNotice()}
              onArm={(arm) => setPrArm(arm)}
              onConfirm={reviewPr}
              onCancel={() => setPrArm(undefined)}
            />
          </Show>
          <Show when={view() === "swarm"}>
            <div class={styles.actions}>
              <button
                type="button"
                class={styles.action}
                aria-label="Back to May actions"
                onClick={() => setView("main")}
              >
                Back
              </button>
              <button
                type="button"
                class={styles.action}
                disabled={pending() !== undefined}
                onClick={() => void refreshView("swarm")}
              >
                Refresh
              </button>
            </div>
            <SwarmView pending={pending()} boards={boards()} />
          </Show>
          <Show when={pending() !== undefined && view() !== "library" && view() !== "diagnostics"}>
            <p class={styles.meta} aria-live="polite">
              {pending()}…
            </p>
          </Show>
          <Show when={error()}>
            {(message) => <p class={styles.refused}>{message()}</p>}
          </Show>
          <Show when={view() === "queue" || view() === "history"}>
            <MayTurns
              which={view() as "queue" | "history"}
              sessionId={props.sessionId}
              entries={queueData()}
              history={historyData()}
              historyBefore={historyBefore()}
              archived={archived()}
              archiveArmed={confirming() === "archive"}
              pending={pending()}
              notice={questionsNotice()}
              onBack={() => {
                setConfirming(undefined);
                setView("main");
              }}
              onRefresh={() => latestTurns(view() as "queue" | "history")}
              onOlder={olderHistory}
              onArchive={archiveSession}
              onCancelArchive={cancelArchive}
              rewindArmed={rewindArmed()?.id}
              rewindConfirming={confirming() === "rewind"}
              restoredDraft={restoredDraft()}
              onConsumeRestored={() => setRestoredDraft(undefined)}
              onRewind={rewindSession}
              onCancelRewind={cancelRewind}
              onSend={sendTurn}
              onRemove={removeQueued}
            />
          </Show>
          <Show when={view() === "secrets"}>
            <div class={styles.actions}>
              <button type="button" class={styles.action} disabled={pending() !== undefined}
                onClick={() => {
                  clearWorkspace();
                  setProfilesNotice(undefined);
                  setView("main");
                  setWorkOpen(false);
                }}>{workspaceDirty() ? "Discard & back" : "Back"}</button>
              <button type="button" class={styles.action} disabled={pending() !== undefined || workspaceDirty()}
                onClick={() => runTool({ kind: "secrets" })}>Refresh</button>
            </div>
            <Show when={profilesNotice()}>{(notice) => <p role="alert">{notice()}</p>}</Show>
            <Show when={secrets()} keyed>{(listing) =>
              <MaySecrets listing={listing} pending={pending() !== undefined}
                onDirty={setWorkspaceDirty} onRequest={runTool} />
            }</Show>
          </Show>
          <Show when={view() === "rules"}>
            <MayRules
              rules={rules()}
              source={rulesSource()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onSource={(next) => {
                setRulesSource(next);
                setRules(undefined);
                setProfilesNotice(undefined);
                runTool({ kind: "rules", source: next });
              }}
              onRequest={runTool}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
            />
          </Show>
          <Show when={view() === "sleep"}>
            <MaySleep
              sheet={sleepSheet()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onRequest={runTool}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
            />
          </Show>
          <Show when={view() === "schedules"}>
            <MaySchedules
              sheet={scheduleSheet()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onRequest={runTool}
              onHideWebhook={() => {
                const sheet = scheduleSheet();
                if (sheet !== undefined) {
                  setScheduleSheet({ ...sheet, webhook: null });
                }
              }}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
            />
          </Show>
          <Show when={view() === "ssh"}>
            <MaySsh
              sheet={sshSheet()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onRequest={runTool}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
            />
          </Show>
          <Show when={view() === "peers"}>
            <MayPeers
              source={peerSource()}
              peers={peersData()}
              native={nativePeersData()}
              result={peerResult()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onSource={(source) => {
                // A switch retires drafts, prior results and BOTH
                // listings before the read — a failed read shows
                // "Could not read", never a stale target.
                setPeerSource(source);
                setPeersData(undefined);
                setNativePeersData(undefined);
                setPeerResult(undefined);
                runTool(source === "native" ? { kind: "native_peers" } : { kind: "peers" });
              }}
              onRequest={runTool}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
            />
          </Show>
          <Show when={view() === "bots"}>
            <MayBots
              sheet={botSheet()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onRequest={runTool}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
            />
          </Show>
          <Show when={view() === "access"}>
            <MayProjectAccess access={access()} pending={pending() !== undefined}
              notice={profilesNotice()} onRequest={runTool}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }} />
          </Show>
          <Show when={view() === "diagnostics"}>
            <MayDiagnosticsPanel snapshot={diagnostics()} pending={pending() !== undefined}
              notice={profilesNotice()} onRefresh={() => runTool({ kind: "diagnostics" })}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }} />
          </Show>
          <Show when={view() === "library"}>
            <MayLibrary
              listing={listing()}
              pending={pending() !== undefined}
              notice={profilesNotice()}
              onPreview={setWorkspaceDirty}
              onBack={() => {
                clearWorkspace();
                setProfilesNotice(undefined);
                setView("main");
                setWorkOpen(false);
              }}
              onBrowse={(directory) => runTool({ kind: "library", directory })}
              onRead={(target, receive) => {
                setProfilesNotice(undefined);
                run("Read file", { action: "workspace", request: { kind: "read_file", target } }, (reply) => {
                  if (reply.kind === "workspace" && reply.view.kind === "file") receive(reply.view);
                });
              }}
            />
          </Show>
          <Show when={view() === "profiles" && workspace()} keyed>
            {(tool) => (
              <MayWorkspace
                tool={tool}
                choice={acpChoice()}
                clearChoice={() => setAcpChoice(undefined)}
                pending={pending() !== undefined}
                notice={profilesNotice()}
                dirty={workspaceDirty()}
                onDirty={setWorkspaceDirty}
                onRequest={runTool}
                onRefresh={() => reloadTool(tool)}
                onBack={() => {
                  clearWorkspace();
                  setProfilesNotice(undefined);
                  refreshView("profiles");
                }}
              />
            )}
          </Show>
          <Show when={view() === "profiles" && workspace() === undefined}>
            <MayProfiles
              view={profilesData()}
              pending={pending()}
              notice={profilesNotice()}
              onBack={() => {
                setConfirming(undefined);
                setProfilesData(undefined);
                setProfilesNotice(undefined);
                setView("main");
              }}
              onRefresh={() => {
                autosBlocked = false;
                void run("Profiles", {
                  action: "profiles",
                  profile: profilesData()?.selected ?? null,
                });
              }}
              onSelect={selectProfile}
              onTool={runTool}
              onEdit={editProfiles}
              onCreateProfile={(name) =>
                editProfiles({ kind: "create_profile", name })
              }
              onCreateFolder={(name) =>
                editProfiles({ kind: "create_folder", name })
              }
            />
          </Show>
          <Show when={view() === "questions"}>
            <MayQuestions
              sets={questionsData()}
              pending={pending()}
              notice={questionsNotice()}
              onBack={() => {
                setConfirming(undefined);
                setView("main");
              }}
              onRefresh={() => {
                autosBlocked = false;
                void run("Questions", { action: "questions" });
              }}
              onSubmit={submitAnswers}
            />
          </Show>
          <Show
            when={view() === "main" && reply() !== undefined && pending() === undefined}
          >
            <div class={styles.reply} aria-label={`${replyLabel()} result`}>
              <ReplyView reply={reply()!} />
            </div>
          </Show>
        </div>
      )}
    </Popover>
  );
}
