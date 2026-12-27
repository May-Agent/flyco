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
  type MayExecution,
  type MayModes,
  type MayPlan,
  type MayReply,
  type MayUsage,
  type ContextUsage,
  type ModelOption,
} from "../api/client";
import { formatUsd } from "../lib/money";
import { formatMs } from "../lib/duration";
import Logomark, { HARNESS_MARK } from "./Logomark";
import Popover from "./Popover";
import composer from "./Composer.module.css";
import styles from "./MayActions.module.css";

export interface MayActionsProps {
  /** The May session the actions run on. */
  sessionId: string;
  /** No actions while the session is off or its daemon is away. */
  disabled?: boolean;
  /** The bound account's model catalog — Fusion/Truman selects pick from it. */
  models?: ModelOption[] | undefined;
  /** Live modes from the relay's `may_modes` harness events, newest wins. */
  modes?: MayModes | null;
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
  const [view, setView] = createSignal<"main" | "modes">("main");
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
    if (props.disabled || pending() !== undefined) {
      return;
    }
    const gen = ++generation;
    const epoch = propsEpoch;
    setPending(label);
    setError(undefined);
    setReply(undefined);
    setReplyLabel(label);
    void mayAction(props.sessionId, action)
      .then((r) => {
        if (gen !== generation) {
          return;
        }
        // A refusal is an error everywhere — the modes view hides reply
        // cards, never a refusal. A modes readback is state, not a reply
        // card: it lands on the modes view (and only while the relay has
        // not superseded it).
        if (r.kind === "refused") {
          setError(r.message);
        } else if (r.kind === "modes") {
          if (epoch === propsEpoch) {
            setModesState(r.state);
          }
          setConfirming(undefined);
        } else {
          setReply(r);
        }
        then?.(r);
      })
      .catch((cause: unknown) => {
        if (gen !== generation) {
          return;
        }
        setError(cause instanceof Error ? cause.message : "the action could not run");
      })
      .finally(() => {
        if (gen !== generation) {
          return;
        }
        setPending(undefined);
      });
  };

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
              onClick={openModes}
            >
              Modes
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
          <Show when={pending() !== undefined}>
            <p class={styles.meta} aria-live="polite">
              {pending()}…
            </p>
          </Show>
          <Show when={error()}>
            {(message) => <p class={styles.refused}>{message()}</p>}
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
