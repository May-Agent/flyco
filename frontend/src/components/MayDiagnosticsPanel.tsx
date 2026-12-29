import { Download } from "lucide-solid";
import { For, Match, Show, Switch, createSignal } from "solid-js";
import type { MayDiagnostics } from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayDiagnosticsPanel.module.css";

const filters = {
  Health: [],
  Requests: ["All", "Failed", "Successful"],
  Network: ["All", "Denied", "Allowed"],
  Notifications: ["All", "Failed", "Pending", "Delivered"],
} as const;
type Tab = keyof typeof filters;

function download(report: MayDiagnostics["report"]) {
  const url = URL.createObjectURL(new Blob([JSON.stringify(report, null, 2)], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = `may-report-${report.capturedAt}.json`;
  link.click();
  URL.revokeObjectURL(url);
}

function Health(props: { report: MayDiagnostics["report"] }) {
  const report = () => props.report;
  return (
    <dl class={styles.metrics}>
      <dt>Wire protocol</dt><dd>{report().wireVersion}</dd>
      <Show when={report().health} fallback={<><dt>Daemon</dt><dd>Unavailable</dd></>}>
        {(health) => <>
          <dt>Daemon</dt><dd>{health().ok ? "Healthy" : "Unhealthy"}</dd>
          <dt>Build</dt><dd>{health().build}</dd>
          <dt>Search index</dt><dd>{health().indexFailed ? "Failed" : "Ready"}</dd>
          <dt>Pending entries</dt><dd>{health().pending}</dd>
        </>}
      </Show>
      <dt class={styles.heading}>Recent session activity</dt>
      <Show when={report().requests} fallback={<><dt>Requests</dt><dd>Unavailable</dd></>}>
        {(stats) => <>
          <dt>Requests</dt><dd>{stats().count}</dd>
          <dt>Failed</dt><dd>{stats().failed}</dd>
          <dt>Average latency</dt><dd>{stats().averageMs == null ? "-" : `${stats().averageMs} ms`}</dd>
          <dt>Prompt tokens</dt><dd>{stats().promptTokens ?? "-"}</dd>
          <dt>Cache read</dt><dd>{stats().cacheReadTokens ?? "-"}</dd>
          <dt>Cache written</dt><dd>{stats().cacheWriteTokens ?? "-"}</dd>
        </>}
      </Show>
      <Show when={report().network} fallback={<><dt>Network</dt><dd>Unavailable</dd></>}>
        {(stats) => <>
          <dt>Allowed</dt><dd>{stats().allowed}</dd>
          <dt>Denied</dt><dd>{stats().denied}</dd>
        </>}
      </Show>
      <Show when={report().notifications} fallback={<><dt>Notifications</dt><dd>Unavailable</dd></>}>
        {(stats) => <>
          <dt>Delivered</dt><dd>{stats().delivered}</dd>
          <dt>Pending</dt><dd>{stats().pending}</dd>
          <dt>Delivery failed</dt><dd>{stats().failed}</dd>
        </>}
      </Show>
    </dl>
  );
}

export default function MayDiagnosticsPanel(props: {
  snapshot: MayDiagnostics | undefined;
  pending: boolean;
  notice: string | undefined;
  onRefresh: () => void;
  onBack: () => void;
}) {
  const [tab, setTab] = createSignal<Tab>("Health");
  const [filter, setFilter] = createSignal("All");
  const matches = (state: string) => filter() === "All" || filter().toLowerCase() === state;
  const empty = (rows: unknown) => <p class={actions.meta}>{rows == null ? "Unavailable" : "No matching activity"}</p>;
  return (
    <section class={styles.panel} aria-label="May diagnostics" aria-busy={props.pending}>
      <div class={actions.actions}>
        <button type="button" class={actions.action} disabled={props.pending} onClick={props.onBack}>Back</button>
        <button type="button" class={actions.action} disabled={props.pending} onClick={props.onRefresh}>Refresh</button>
        <Show when={props.snapshot}>{(data) =>
          <button type="button" class={actions.action} disabled={props.pending} onClick={() => download(data().report)}>
            <Download size={13} aria-hidden="true" /> Save summary
          </button>
        }</Show>
      </div>
      <Show when={props.pending}><span role="status">Reading diagnostics…</span></Show>
      <Show when={props.notice}>{(notice) => <div role="alert">{notice()}</div>}</Show>
      <Show when={props.snapshot}>{(data) => <>
        <div class={styles.tabs} role="group" aria-label="Diagnostic views">
          <For each={Object.keys(filters) as Tab[]}>{(name) =>
            <button type="button" aria-pressed={tab() === name} onClick={() => {
              setTab(name);
              setFilter("All");
            }}>{name}</button>
          }</For>
        </div>
        <Show when={tab() !== "Health"}>
          <div class={actions.actions} role="group" aria-label="Filter activity">
            <For each={filters[tab()]}>{(name) =>
              <button type="button" class={actions.action} aria-pressed={filter() === name}
                onClick={() => setFilter(name)}>{name}</button>
            }</For>
          </div>
        </Show>
        <Switch>
          <Match when={tab() === "Health"}><Health report={data().report} /></Match>
          <Match when={tab() === "Requests"}>
            <For each={data().requests?.filter((r) => matches(r.ok ? "successful" : "failed"))}
              fallback={empty(data().requests)}>{(row) =>
              <details class={styles.entry}>
                <summary>
                  <strong data-failed={!row.ok}>{row.ok ? "OK" : "Failed"}</strong> {row.model ?? "Unknown model"}
                  <span>{row.elapsedMs} ms</span>
                  <time dateTime={row.timestamp}>{row.timestamp}</time>
                </summary>
                <dl class={styles.metrics}>
                  <dt>Type</dt><dd>{row.keepWarm ? "Cache refresh" : "Model request"}</dd>
                  <dt>Input</dt><dd>{row.promptTokens ?? "-"}</dd>
                  <dt>Output</dt><dd>{row.completionTokens ?? "-"}</dd>
                  <dt>Total</dt><dd>{row.totalTokens ?? "-"}</dd>
                  <dt>Context</dt><dd>{row.contextWindow ?? "-"}</dd>
                  <dt>Cache read</dt><dd>{row.cacheReadTokens ?? "-"}</dd>
                  <dt>Cache written</dt><dd>{row.cacheWriteTokens ?? "-"}</dd>
                </dl>
              </details>
            }</For>
          </Match>
          <Match when={tab() === "Network"}>
            <For each={data().network?.filter((r) => matches(r.allowed ? "allowed" : "denied"))}
              fallback={empty(data().network)}>{(row) =>
              <div class={styles.entry}>
                <strong data-failed={!row.allowed}>{row.allowed ? "Allowed" : "Denied"}</strong> {row.domain ?? "Hidden host"}:{row.port}
                <span>{row.source.replaceAll("_", " ")}</span>
                <time dateTime={row.timestamp}>{row.timestamp}</time>
              </div>
            }</For>
          </Match>
          <Match when={tab() === "Notifications"}>
            <For each={data().notifications?.filter((r) => matches(r.status))}
              fallback={empty(data().notifications)}>{(row) =>
              <div class={styles.entry}>
                <strong data-failed={row.status === "failed"}>{row.status}</strong> {row.category}
                <span>Sent {row.sentCount}</span>
                <time dateTime={row.createdAt}>{row.createdAt}</time>
                <Show when={row.deliveredAt}>{(at) => <time dateTime={at()}>Delivered {at()}</time>}</Show>
              </div>
            }</For>
          </Match>
        </Switch>
      </>}</Show>
    </section>
  );
}
