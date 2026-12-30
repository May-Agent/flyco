import { For, Show, createEffect, createSignal } from "solid-js";
import type { MaySecretRequest, MaySecretScope, MayWorkspaceRequest, MayWorkspaceView } from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

const scopes = { global: "Global", session: "Session" } as const;

export default function MaySecrets(props: {
  listing: Extract<MayWorkspaceView, { kind: "secrets" }>;
  pending: boolean;
  onDirty: (dirty: boolean) => void;
  onRequest: (request: MayWorkspaceRequest) => void;
}) {
  const [editing, setEditing] = createSignal(false);
  const [name, setName] = createSignal("");
  const [scope, setScope] = createSignal<MaySecretScope>("session");
  const [value, setValue] = createSignal("");
  const [review, setReview] = createSignal(false);
  const [removal, setRemoval] = createSignal<MaySecretRequest>();
  const valid = () => /^[A-Za-z_][A-Za-z0-9_]*$/.test(name());
  const exists = () => props.listing.entries.some((row) => row.name === name() && row.scope === scope());
  const verb = () => exists() ? "Replace" : "Add";

  createEffect(() => {
    if (props.pending) setRemoval(undefined);
  });

  function edit(target?: MaySecretRequest) {
    setScope(target?.scope ?? "session");
    setName(target?.name ?? "");
    setRemoval(undefined);
    setEditing(true);
    props.onDirty(true);
  }

  function clear() {
    setReview(false);
    setValue("");
    setName("");
    setEditing(false);
    props.onDirty(false);
  }

  function save() {
    if (!review() || !valid() || value().length === 0 || props.pending) return;
    const request: MayWorkspaceRequest = {
      kind: "save_secret", revision: props.listing.revision,
      target: { scope: scope(), name: name() }, replace: exists(), value: value(),
    };
    clear();
    props.onRequest(request);
  }

  return (
    <section class={styles.view} aria-label="May secrets">
      <Show when={!editing()} fallback={
        <fieldset class={styles.settings} disabled={props.pending}>
          <legend>{verb()} secret</legend>
          <label class={styles.hosts}>Scope
            <select value={scope()} disabled={review()} onChange={(e) => setScope(e.currentTarget.value as MaySecretScope)}>
              <option value="session">Session</option>
              <option value="global">Global</option>
            </select>
          </label>
          <label class={styles.hosts}>Name
            <input value={name()} autocomplete="off" autocapitalize="off" spellcheck={false}
              disabled={review()} aria-invalid={name() !== "" && !valid()}
              onInput={(e) => setName(e.currentTarget.value)} />
          </label>
          <label class={styles.hosts}>Value
            <input type="password" autocomplete="new-password" value={value()} disabled={review()}
              onInput={(e) => setValue(e.currentTarget.value)} />
          </label>
          <div class={styles.head}>
            <Show when={review()} fallback={
              <button class={actions.action} type="button" disabled={!valid() || value().length === 0}
                onClick={() => setReview(true)}>Review</button>
            }>
              <button class={actions.action} type="button" onClick={save}>
                {verb()} {scopes[scope()]} {name()}
              </button>
              <button class={actions.action} type="button" onClick={() => setReview(false)}>Edit</button>
            </Show>
            <button class={actions.action} type="button" onClick={clear}>Cancel</button>
          </div>
        </fieldset>
      }>
        <button type="button" class={actions.action} disabled={props.pending} onClick={() => edit()}>New secret</button>
        <For each={props.listing.entries} fallback={<p class={actions.meta}>No saved secrets</p>}>
          {(row) => (
            <div class={styles.skill}>
              <strong>{row.name}</strong>
              <span class={actions.meta}>{scopes[row.scope]}</span>
              <div class={styles.head}>
                <Show when={removal() === row} fallback={
                  <>
                    <button type="button" class={actions.action} disabled={props.pending} onClick={() => edit(row)}>Replace</button>
                    <button type="button" class={actions.action} disabled={props.pending} onClick={() => setRemoval(row)}>Remove</button>
                  </>
                }>
                  <button type="button" class={actions.action} disabled={props.pending} onClick={() => {
                    setRemoval(undefined);
                    props.onRequest({ kind: "remove_secret", revision: props.listing.revision, target: row });
                  }}>Remove {scopes[row.scope]} {row.name}</button>
                  <button type="button" class={actions.action} onClick={() => setRemoval(undefined)}>Cancel</button>
                </Show>
              </div>
            </div>
          )}
        </For>
      </Show>
    </section>
  );
}
