import { For, Show, createEffect, createSignal, on } from "solid-js";
import type {
  MaySchedule, MayScheduleChange, MayScript, MayScheduleTrigger, MayWorkspaceRequest,
  MayWorkspaceView,
} from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

type SleepView = Extract<MayWorkspaceView, { kind: "sleep" }>;
type SchedulesView = Extract<MayWorkspaceView, { kind: "schedules" }>;

/** The daemon sleep sheet — state only, an armed y-confirm toggles it. */
export function MaySleep(props: {
  sheet: SleepView | undefined;
  pending: boolean;
  notice: string | undefined;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [confirming, setConfirming] = createSignal<"on" | "off">();
  createEffect(on(() => props.sheet, () => setConfirming(undefined)));
  const send = (asleep: boolean) => {
    setConfirming(undefined);
    const revision = props.sheet?.revision;
    if (revision !== undefined) {
      props.onRequest({ kind: "set_sleep", revision, asleep });
    }
  };

  return (
    <div class={styles.view} role="group" aria-label="Sleep">
      <div class={actions.actions}>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => { setConfirming(undefined); props.onBack(); }}>Back</button>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => props.onRequest({ kind: "sleep" })}>Refresh</button>
      </div>
      <Show when={props.notice}>{(n) => <p role="alert">{n()}</p>}</Show>
      <Show when={props.sheet}>{(sheet) => (
        <>
          <p>Sleep is {sheet().asleep ? "on" : "off"} for every session on this daemon</p>
          <Show when={sheet().asleep}>
            <p>Run in {sheet().here ? "this session" : "another session"}</p>
          </Show>
          <p>Reminders sent: {sheet().reminders}</p>
          <Show when={confirming() === undefined}
            fallback={
              <div class={actions.actions} role="group" aria-label="Confirm sleep change">
                <p>{sheet().asleep ? "Turn sleep off?" : "Turn sleep on? The model in this session gets /sleep."}</p>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => send(!sheet().asleep)}>Confirm</button>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => setConfirming(undefined)}>Cancel</button>
              </div>
            }>
            <button type="button" class={actions.action} disabled={props.pending}
              onClick={() => setConfirming(sheet().asleep ? "off" : "on")}>
              {sheet().asleep ? "Turn off" : "Sleep"}
            </button>
          </Show>
        </>
      )}</Show>
      <Show when={props.sheet === undefined}>
        <p>Loading the sleep state.</p>
      </Show>
    </div>
  );
}

/** The session's scheduled tasks — a signed listing and every control
 *  bound to its opaque target. A webhook address appears only for the
 *  request that asked for it. */
export function MaySchedules(props: {
  sheet: SchedulesView | undefined;
  pending: boolean;
  notice: string | undefined;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
  onHideWebhook: () => void;
}) {
  const [confirming, setConfirming] = createSignal<{ action: string; target: string } | undefined>();
  const [editing, setEditing] = createSignal<MaySchedule | "new" | undefined>();
  /** An approved task's save waits on this explicit review. */
  const [saveReview, setSaveReview] = createSignal(false);
  const [formError, setFormError] = createSignal<string | undefined>();
  const [name, setName] = createSignal("");
  const [triggerKind, setTriggerKind] = createSignal<"once" | "cron" | "event" | "webhook">("once");
  const [triggerText, setTriggerText] = createSignal("");
  const [sigSecret, setSigSecret] = createSignal("");
  const [sigHeader, setSigHeader] = createSignal("");
  const [scriptPath, setScriptPath] = createSignal(false);
  const [script, setScript] = createSignal("");
  const [timeout, setTimeoutSecs] = createSignal("300");
  const [network, setNetwork] = createSignal(false);
  // A new listing, disconnect-blank or a dismissed form disarms
  // everything — a draft is never rebased onto a moved revision.
  createEffect(on(() => props.sheet, () => {
    setConfirming(undefined);
    dismissForm();
  }));

  const resetForm = () => {
    setName(""); setTriggerKind("once"); setTriggerText("");
    setSigSecret(""); setSigHeader("");
    setScriptPath(false); setScript(""); setTimeoutSecs("300"); setNetwork(false);
    setSaveReview(false); setFormError(undefined);
  };
  const dismissForm = () => {
    resetForm();
    setEditing(undefined);
  };

  const revision = () => props.sheet?.revision;
  const send = (change: MayScheduleChange) => {
    setConfirming(undefined);
    const rev = revision();
    if (rev !== undefined) {
      props.onRequest({ kind: "change_schedule", revision: rev, change });
    }
  };
  const trigger = (): MayScheduleTrigger => {
    const text = triggerText().trim();
    switch (triggerKind()) {
      case "once": return { kind: "once", at: text };
      case "cron": return { kind: "cron", expression: text };
      case "event": return { kind: "event", name: text };
      case "webhook": {
        const secret = sigSecret().trim();
        const header = sigHeader().trim();
        return {
          kind: "webhook",
          signature: secret !== "" && header !== "" ? { secret, header } : null,
        };
      }
    }
  };
  const submitDraft = () => {
    const target = editing();
    const nameValue = name().trim();
    // Both signature fields or neither — one alone never saves.
    const secret = sigSecret().trim();
    const header = sigHeader().trim();
    if (triggerKind() === "webhook" && (secret === "") !== (header === "")) {
      setFormError("Name the signature secret and its header, or leave both empty.");
      return;
    }
    // An invalid timeout refuses; it is never silently replaced.
    const timeoutValue = Number(timeout());
    if (!Number.isInteger(timeoutValue) || timeoutValue <= 0 || timeoutValue > 4294967295) {
      setFormError("Timeout must be a positive whole number of seconds.");
      return;
    }
    // Saving over an approved task needs its own explicit review.
    if (target !== "new" && target !== undefined && target.approved && !saveReview()) {
      setSaveReview(true);
      return;
    }
    const scriptBody: MayScript = scriptPath()
      ? { kind: "path", path: script().trim() }
      : { kind: "inline", text: script() };
    const frozenTrigger = trigger();
    const draft = {
      name: nameValue,
      trigger: frozenTrigger,
      script: scriptBody,
      timeout_secs: timeoutValue,
      needs_network: network(),
    };
    dismissForm();
    if (target === "new") {
      send({ kind: "create", draft });
    } else if (target !== undefined) {
      const time = frozenTrigger.kind === "once"
        ? (frozenTrigger as { kind: "once"; at: string }).at
        : frozenTrigger.kind === "cron"
          ? (frozenTrigger as { kind: "cron"; expression: string }).expression
          : null;
      send({
        kind: "edit",
        target: target.target,
        name: nameValue,
        script: scriptBody,
        timeout_secs: timeoutValue,
        time,
      });
    }
  };
  const openEdit = (task: MaySchedule | "new") => {
    setConfirming(undefined);
    resetForm();
    if (task !== "new") {
      setName(task.draft.name);
      const t = task.draft.trigger;
      setTriggerKind(t.kind);
      setTriggerText(t.kind === "once" ? t.at : t.kind === "cron" ? t.expression : t.kind === "event" ? t.name : "");
      if (t.kind === "webhook" && t.signature !== null && t.signature !== undefined) {
        setSigSecret(t.signature.secret);
        setSigHeader(t.signature.header);
      }
      setScriptPath(task.draft.script.kind === "path");
      setScript(task.draft.script.kind === "path" ? task.draft.script.path : task.draft.script.text);
      setTimeoutSecs(String(task.draft.timeout_secs));
      setNetwork(task.draft.needs_network);
    }
    setEditing(task);
  };
  const confirmLabel = (action: string) => {
    switch (action) {
      case "approve": return "Approve this script? The task can then run.";
      case "run": return "Run this task now?";
      case "remove": return "Delete this task?";
      case "reveal": return "Reveal the webhook address? It is shown only here.";
      case "enable": return "Enable this task?";
      case "disable": return "Pause this task?";
      default: return "Confirm?";
    }
  };

  return (
    <div class={styles.view} role="group" aria-label="Scheduled tasks">
      <div class={actions.actions}>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => { setConfirming(undefined); setEditing(undefined); props.onBack(); }}>Back</button>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => props.onRequest({ kind: "schedules" })}>Refresh</button>
        <button type="button" class={actions.action} disabled={props.pending || props.sheet === undefined || editing() !== undefined}
          onClick={() => openEdit("new")}>New task</button>
      </div>
      <Show when={props.notice}>{(n) => <p role="alert">{n()}</p>}</Show>
      <Show when={editing()}>{(target) => (
        <form class={styles.view} role="group" aria-label={target() === "new" ? "New scheduled task" : "Edit scheduled task"}
          onSubmit={(e) => { e.preventDefault(); submitDraft(); }}>
          <fieldset disabled={saveReview() || props.pending} class={styles.settings}>
          <label>Name<input value={name()} onInput={(e) => setName(e.currentTarget.value)} required /></label>
          <label>Trigger
            <select value={triggerKind()} disabled={target() !== "new"}
              onChange={(e) => setTriggerKind(e.currentTarget.value as typeof triggerKind extends () => infer T ? T : never)}>
              <option value="once">Once</option>
              <option value="cron">Cron</option>
              <option value="event">Event</option>
              <option value="webhook">Webhook</option>
            </select>
          </label>
          <Show when={triggerKind() !== "webhook"}>
            <label>{triggerKind() === "once" ? "Run at (UTC)" : triggerKind() === "cron" ? "Cron expression" : "Event name"}
              <input value={triggerText()} disabled={saveReview() || (target() !== "new" && triggerKind() === "event")}
                onInput={(e) => setTriggerText(e.currentTarget.value)} required />
            </label>
          </Show>
          <Show when={triggerKind() === "webhook"}>
            <label>Signature secret name
              <input value={sigSecret()} disabled={saveReview() || (target() !== "new" && target() !== undefined)}
                onInput={(e) => setSigSecret(e.currentTarget.value)} placeholder="Name of a stored secret" />
            </label>
            <label>Signature header
              <input value={sigHeader()} disabled={saveReview() || (target() !== "new" && target() !== undefined)}
                onInput={(e) => setSigHeader(e.currentTarget.value)} placeholder="X-Hub-Signature-256" />
            </label>
          </Show>
          <Show when={formError()}>{(error) => <p role="alert">{error()}</p>}</Show>
          <label>Script
            <select value={scriptPath() ? "path" : "inline"} disabled={target() !== "new"}
              onChange={(e) => setScriptPath(e.currentTarget.value === "path")}>
              <option value="inline">Inline</option>
              <option value="path">Path</option>
            </select>
          </label>
          <Show when={scriptPath()} fallback={
            <label class={styles.hosts}>Script text<textarea class={styles.document} rows={6} value={script()} onInput={(e) => setScript(e.currentTarget.value)} required /></label>
          }>
            <label>Script path<input value={script()} onInput={(e) => setScript(e.currentTarget.value)} required /></label>
          </Show>
          <label>Timeout seconds<input type="number" min="1" value={timeout()} onInput={(e) => setTimeoutSecs(e.currentTarget.value)} /></label>
          <label><input type="checkbox" checked={network()} disabled={target() !== "new"}
            onChange={(e) => setNetwork(e.currentTarget.checked)} /> Needs network</label>
          </fieldset>
          <div class={actions.actions}>
            <button type="submit" class={actions.action} disabled={props.pending}>
              {saveReview() ? "Confirm changes" : target() === "new" ? "Create" : "Save"}
            </button>
            <button type="button" class={actions.action} onClick={dismissForm}>Cancel</button>
          </div>
          <Show when={saveReview()}>
            <div role="group" aria-label="Review changes to approved task">
              <p>Save changes to an approved task?</p>
              <pre class={styles.document}>{script()}</pre>
              <p>{network() ? "Runs with network access" : "Runs without network"}</p>
            </div>
          </Show>
        </form>
      )}</Show>
      <Show when={editing() === undefined ? props.sheet : undefined}>{(sheet) => (
        <>
          <p>Profile: {sheet().profile}</p>
          <Show when={sheet().tasks.length === 0}>
            <p>No scheduled tasks in this session.</p>
          </Show>
          <For each={sheet().tasks}>{(task) => { const trigger = task.draft.trigger; return (
            <div role="group" aria-label={task.draft.name}>
              <p>
                {task.draft.name} — {trigger.kind}
                {trigger.kind !== "webhook" ? ` ${trigger.kind === "once" ? trigger.at : trigger.kind === "cron" ? trigger.expression : trigger.name}` : ""}
              </p>
              <p>{task.enabled ? "Enabled" : "Paused"}</p>
              <p>{task.approved ? "Approved" : "Not approved"}</p>
              <p>Timeout: {task.draft.timeout_secs}s</p>
              <p>{task.draft.needs_network ? "Runs with network" : "Runs without network"}</p>
              <Show when={trigger.kind === "webhook" ? trigger.signature : undefined}>{(signature) => (
                <p>Signature: {signature().secret} in {signature().header}</p>
              )}</Show>
              <Show when={task.last_run_status !== null && task.last_run_status !== undefined}>
                <p>Last run: {task.last_run_status} at {task.last_run_at}</p>
              </Show>
              <Show when={task.last_run_status === null || task.last_run_status === undefined}>
                <p>Never run</p>
              </Show>
              <Show when={task.draft.script.kind === "inline"}>
                <pre class={styles.document}>{(task.draft.script as { kind: "inline"; text: string }).text}</pre>
              </Show>
              <Show when={task.draft.script.kind === "path"}>
                <p>Script path: {(task.draft.script as { kind: "path"; path: string }).path}</p>
                <p>Runs the file at this path, including future edits.</p>
              </Show>
              <Show when={task.last_run_output !== null && task.last_run_output !== undefined}>
                <pre class={styles.document}>{task.last_run_output}</pre>
              </Show>
              <Show when={confirming()?.target === task.target} fallback={
                <div class={actions.actions}>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => openEdit(task)}>Edit</button>
                  <Show when={!task.approved}>
                    <button type="button" class={actions.action} disabled={props.pending}
                      onClick={() => setConfirming({ action: "approve", target: task.target })}>Approve</button>
                  </Show>
                  <Show when={task.approved}>
                    <button type="button" class={actions.action} disabled={props.pending}
                      onClick={() => setConfirming({ action: "run", target: task.target })}>Run now</button>
                  </Show>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => setConfirming({ action: task.enabled ? "disable" : "enable", target: task.target })}>
                    {task.enabled ? "Pause" : "Enable"}
                  </button>
                  <Show when={task.draft.trigger.kind === "webhook"}>
                    <button type="button" class={actions.action} disabled={props.pending}
                      onClick={() => setConfirming({ action: "reveal", target: task.target })}>Reveal webhook</button>
                  </Show>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => setConfirming({ action: "remove", target: task.target })}>Delete</button>
                </div>
              }>
                <div class={actions.actions} role="group" aria-label="Confirm">
                  <p>{confirmLabel(confirming()!.action)}</p>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => {
                      const action = confirming()!.action;
                      if (action === "reveal") {
                        const rev = revision();
                        if (rev !== undefined) {
                          props.onRequest({ kind: "reveal_webhook", revision: rev, target: task.target });
                        }
                        setConfirming(undefined);
                      } else if (action === "approve") {
                        send({ kind: "approve", target: task.target });
                      } else if (action === "run") {
                        send({ kind: "run", target: task.target });
                      } else if (action === "remove") {
                        send({ kind: "remove", target: task.target });
                      } else {
                        send({ kind: "enable", target: task.target, enabled: action === "enable" });
                      }
                    }}>Confirm</button>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => setConfirming(undefined)}>Cancel</button>
                </div>
              </Show>
              <Show when={sheet().webhook !== null && sheet().webhook?.target === task.target}>
                <p class={styles.document}>Webhook: {sheet().webhook!.path}</p>
                <Show when={sheet().webhook!.public_url !== null}>
                  <p class={styles.document}>{sheet().webhook!.public_url}</p>
                </Show>
                <button type="button" class={actions.action} onClick={props.onHideWebhook}>Hide webhook</button>
              </Show>
            </div>
          ); }}</For>
        </>
      )}</Show>
      <Show when={props.sheet === undefined && editing() === undefined && props.pending}>
        <p>Loading scheduled tasks.</p>
      </Show>
    </div>
  );
}
