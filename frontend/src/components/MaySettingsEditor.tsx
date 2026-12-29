import { Show, createSignal } from "solid-js";
import { createStore, unwrap } from "solid-js/store";
import { ExternalLink } from "lucide-solid";
import type { MaySettings, MayWorkspaceRequest, MayWorkspaceView } from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

type Preferences = MaySettings["preferences"];

function count(text: string): number | undefined {
  return /^\d+$/.test(text) && Number.isSafeInteger(Number(text)) ? Number(text) : undefined;
}

export default function MaySettingsEditor(props: {
  view: Extract<MayWorkspaceView, { kind: "settings" }>;
  pending: boolean;
  onDirty: (dirty: boolean) => void;
  onRequest: (request: MayWorkspaceRequest) => void;
}) {
  const initial = props.view.settings;
  const [draft, set] = createStore(structuredClone(initial));
  const [iterations, setIterations] = createSignal(String(initial.maxIterations));
  const [jobs, setJobs] = createSignal(String(initial.sandbox.jobPoolSize ?? ""));
  const [idle, setIdle] = createSignal(String(initial.recap.idleMinutes));
  const [recent, setRecent] = createSignal(String(initial.sessions.recentHours));
  const [hosts, setHosts] = createSignal(initial.preferences.networkPolicyHosts.join("\n"));
  const [edited, setEdited] = createSignal(false);
  const valid = () => count(iterations()) !== undefined && count(idle()) !== undefined
    && count(recent()) !== undefined && (jobs() === "" || (count(jobs()) ?? 0) > 0);
  function changed() {
    setEdited(true);
    props.onDirty(true);
  }
  function save() {
    if (!valid() || !edited() || props.pending) return;
    const settings = structuredClone(unwrap(draft));
    settings.maxIterations = Number(iterations());
    settings.sandbox.jobPoolSize = jobs() === "" ? null : Number(jobs());
    settings.recap.idleMinutes = Number(idle());
    settings.sessions.recentHours = Number(recent());
    settings.preferences.networkPolicyHosts = hosts().split("\n").map((host) => host.trim()).filter(Boolean);
    props.onRequest({ kind: "save_settings", revision: props.view.revision, settings });
  }
  return (
    <>
      <div class={styles.row}>
        <strong>May home settings</strong>
        <span class={styles.badge}>{props.view.provider === "openai" ? "ChatGPT" : "Grok"}</span>
        <a class={actions.action} href="/settings/models" target="_blank" rel="noopener noreferrer">
          Provider sign-in <ExternalLink size={12} aria-hidden="true" />
        </a>
      </div>
      <fieldset class={styles.settings} disabled={props.pending} onInput={changed} onChange={changed}>
        <legend>Execution</legend>
        <label>Iterations per turn (0 unlimited)
          <input inputmode="numeric" value={iterations()} aria-invalid={count(iterations()) === undefined}
            onInput={(e) => setIterations(e.currentTarget.value)} />
        </label>
        <label>Parallel jobs
          <input inputmode="numeric" value={jobs()} placeholder="Automatic"
            aria-invalid={jobs() !== "" && !(count(jobs()) ?? 0)}
            onInput={(e) => setJobs(e.currentTarget.value)} />
        </label>
        <label>Command priority
          <select value={draft.sandbox.commandPriority}
            onChange={(e) => set("sandbox", "commandPriority", e.currentTarget.value as MaySettings["sandbox"]["commandPriority"])}>
            <option value="normal">Normal</option>
            <option value="low">Low</option>
            <option value="lowest">Lowest</option>
          </select>
        </label>
        <label>Command titles
          <select value={draft.preferences.toolDescriptionMode}
            onChange={(e) => set("preferences", "toolDescriptionMode", e.currentTarget.value as Preferences["toolDescriptionMode"])}>
            <option value="pattern_only">Patterns only</option>
            <option value="pattern_with_fast_fallback">Patterns, then fast model</option>
            <option value="model_and_pattern">Model and patterns</option>
          </select>
        </label>
      </fieldset>
      <fieldset class={styles.settings} disabled={props.pending} onInput={changed} onChange={changed}>
        <legend>Sandbox network</legend>
        <label>Access
          <select value={draft.preferences.networkPolicyMode}
            onChange={(e) => set("preferences", "networkPolicyMode", e.currentTarget.value as Preferences["networkPolicyMode"])}>
            <option value="disabled">Unrestricted</option>
            <option value="restricted">Block all</option>
            <option value="allow_list">Allow listed hosts</option>
            <option value="deny_list">Block listed hosts</option>
          </select>
        </label>
        <label class={styles.hosts}>Host patterns (one per line)
          <textarea class={styles.document} rows={3} value={hosts()} spellcheck={false}
            autocomplete="off" onInput={(e) => setHosts(e.currentTarget.value)} />
        </label>
      </fieldset>
      <fieldset class={styles.settings} disabled={props.pending} onInput={changed} onChange={changed}>
        <legend>Conversations</legend>
        <label>Prompt suggestions
          <input type="checkbox" checked={draft.suggestions.enabled}
            onChange={(e) => set("suggestions", "enabled", e.currentTarget.checked)} />
        </label>
        <label>Automatic recaps
          <input type="checkbox" checked={draft.recap.auto}
            onChange={(e) => set("recap", "auto", e.currentTarget.checked)} />
        </label>
        <label>Recap after (minutes)
          <input inputmode="numeric" value={idle()} aria-invalid={count(idle()) === undefined}
            onInput={(e) => setIdle(e.currentTarget.value)} />
        </label>
        <label>Archive after (hours)
          <input inputmode="numeric" value={recent()} aria-invalid={count(recent()) === undefined}
            onInput={(e) => setRecent(e.currentTarget.value)} />
        </label>
      </fieldset>
      <fieldset class={styles.settings} disabled={props.pending} onInput={changed} onChange={changed}>
        <legend>May display</legend>
        <label>Warn on model change
          <input type="checkbox" checked={draft.preferences.warnOnModelChange}
            onChange={(e) => set("preferences", "warnOnModelChange", e.currentTarget.checked)} />
        </label>
        <label>Token usage
          <input type="checkbox" checked={draft.preferences.showTokenUsage}
            onChange={(e) => set("preferences", "showTokenUsage", e.currentTarget.checked)} />
        </label>
        <label>Decode speed
          <input type="checkbox" checked={draft.preferences.showDecodeSpeed}
            onChange={(e) => set("preferences", "showDecodeSpeed", e.currentTarget.checked)} />
        </label>
        <label>May web font
          <input value={draft.appearance.font} autocomplete="off"
            onInput={(e) => set("appearance", "font", e.currentTarget.value)} />
        </label>
        <label>May web theme
          <input value={draft.appearance.theme} autocomplete="off"
            onInput={(e) => set("appearance", "theme", e.currentTarget.value)} />
        </label>
      </fieldset>
      <Show when={!valid()}>
        <span role="alert" class={styles.notice}>Use whole numbers. Parallel jobs must be positive or blank.</span>
      </Show>
      <button class={actions.action} type="button" disabled={props.pending || !edited() || !valid()}
        onClick={save}>Save settings</button>
    </>
  );
}
