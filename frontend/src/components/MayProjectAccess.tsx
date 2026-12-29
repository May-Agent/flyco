import { For, Show, createEffect, createSignal } from "solid-js";
import type { MayAccess, MayAccessLevel, MayWorkspaceRequest } from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";
import accessStyles from "./MayProjectAccess.module.css";

const labels: Record<MayAccessLevel, string> = {
  "read-only": "Read only",
  "read-write": "Read and write",
  "local-branch": "Isolated clone, local PRs and issues",
  local: "Direct checkout writes",
  "prs-only": "Screened forge PRs, local issues",
  full: "Forge PRs and issues",
};

export default function MayProjectAccess(props: {
  access: MayAccess | undefined;
  pending: boolean;
  notice: string | undefined;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [armed, setArmed] = createSignal<MayAccessLevel>();
  // Even a failed refresh invalidates a previously reviewed choice.
  createEffect(() => {
    if (props.pending || props.notice) setArmed(undefined);
  });
  function read(repo: string | null) {
    setArmed(undefined);
    props.onRequest({ kind: "access", repo });
  }
  return (
    <section class={styles.view} aria-busy={props.pending} aria-label="Project access">
      <div class={styles.head}>
        <button type="button" class={actions.action} disabled={props.pending} onClick={props.onBack}>Back</button>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => read(props.access?.repo ?? null)}>Refresh</button>
      </div>
      <Show when={props.notice}>{(notice) => <div role="alert" class={styles.notice}>{notice()}</div>}</Show>
      <Show when={props.access} keyed>{(access) => (
        <>
          <fieldset class={styles.settings} disabled={props.pending}>
            <legend>{access.profile ?? "Default home"}</legend>
            <label class={styles.hosts}>Project
              <select value={access.repo ?? ""} onChange={(event) => {
                const repo = event.currentTarget.value;
                // Keep the last verified target visible until its replacement arrives.
                event.currentTarget.value = access.repo ?? "";
                read(repo || null);
              }}>
                <option value="">Launch directory</option>
                <For each={access.checkouts}>{(name) => <option value={name}>{name}</option>}</For>
              </select>
            </label>
            <Show when={access.forge}>{(name) => <div class={accessStyles.forge}>{name()}</div>}</Show>
            <div class={accessStyles.grant}>
              {access.inherited ? "Writable through parent grant" :
                access.writable ? "Direct writes allowed" : "No direct write grant"}
            </div>
          </fieldset>
          <div class={styles.view} role="group" aria-label="Access choices">
            <For each={access.choices}>{(level) =>
              <button type="button" class={accessStyles.choice} disabled={props.pending || (access.saved && access.level === level)}
                aria-pressed={armed() === level} onClick={() => setArmed(level)}>
                {labels[level]}
                <Show when={access.level === level}>
                  <span>{access.saved ? "Saved" : access.forge ? "Forge fallback" : "Default"}</span>
                </Show>
              </button>
            }</For>
          </div>
          <Show when={armed()}>{(level) =>
            <div class={styles.view}>
              <strong>{access.repo ?? "Launch directory"}</strong>
              <div class={styles.head}>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => {
                    const choice = level();
                    setArmed(undefined);
                    props.onRequest({ kind: "save_access", repo: access.repo ?? null,
                      revision: access.revision, level: choice });
                  }}>Save: {labels[level()]}</button>
                <button type="button" class={actions.action} onClick={() => setArmed(undefined)}>Cancel</button>
              </div>
            </div>
          }</Show>
        </>
      )}</Show>
    </section>
  );
}
