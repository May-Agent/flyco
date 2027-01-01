import { For, Show, createEffect, createSignal, on } from "solid-js";
import type {
  MaySshChange, MaySshServer, MayWorkspaceRequest, MayWorkspaceView,
} from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

type SshView = Extract<MayWorkspaceView, { kind: "ssh" }>;
type Sheet = SshView["sheet"];

/** The armed confirm — revision, profile and change frozen at arm
 * time; the row it names re-renders inert inside the review. */
interface Arm {
  label: string;
  request: Extract<MayWorkspaceRequest, { kind: "change_ssh" }>;
  server: MaySshServer | undefined;
}

function armLabel(change: MaySshChange): string {
  switch (change.kind) {
    case "add": return `Probe and add ${change.name}`;
    case "set_attached": return change.attached ? `Attach ${change.name}` : `Detach ${change.name}`;
    case "remove": return `Remove ${change.name} from all profiles`;
    default: return "Change";
  }
}

/** The session's private SSH servers and its profile's attachments —
 *  every write is the typed change signed by the sheet's revision and
 *  the session's own profile, never a client-supplied profile id. */
export function MaySsh(props: {
  sheet: Sheet | undefined;
  pending: boolean;
  notice: string | undefined;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [arm, setArm] = createSignal<Arm>();
  const [name, setName] = createSignal("");
  const [target, setTarget] = createSignal("");
  const [adding, setAdding] = createSignal(false);
  createEffect(
    on(
      () => props.sheet,
      () => {
        setArm(undefined);
        setAdding(false);
        setName("");
        setTarget("");
      },
    ),
  );

  function armChange(change: MaySshChange) {
    const sheet = props.sheet;
    if (sheet === undefined) {
      return;
    }
    setArm({
      label: armLabel(change),
      request: {
        kind: "change_ssh",
        revision: sheet.revision,
        profile: sheet.profile,
        change,
      },
      server: change.kind === "add"
        ? undefined
        : sheet.servers.find((server) => server.name === change.name),
    });
  }

  function confirmArm() {
    const armed = arm();
    setArm(undefined);
    if (armed === undefined) {
      return;
    }
    props.onRequest(armed.request);
  }

  const submitAdd = (event: SubmitEvent) => {
    event.preventDefault();
    armChange({
      kind: "add",
      name: name().trim(),
      target: target().trim(),
    });
  };

  return (
    <div class={styles.view} role="group" aria-label="SSH servers">
      <div class={actions.actions}>
        <button type="button" class={actions.action} disabled={props.pending || arm() !== undefined}
          onClick={() => { setArm(undefined); setAdding(false); props.onBack(); }}>Back</button>
        <button type="button" class={actions.action} disabled={props.pending || arm() !== undefined}
          onClick={() => props.onRequest({ kind: "ssh" })}>Refresh</button>
      </div>
      <Show when={props.notice}>{(n) => <p class={styles.notice} role="alert">{n()}</p>}</Show>
      <Show when={props.sheet === undefined && props.pending}>
        <p class={styles.meta}>Loading SSH servers.</p>
      </Show>
      <Show when={props.sheet}>{(sheet) => (
        <>
          <Show when={arm() === undefined}>
            <div class={styles.head}>SSH servers on {sheet().profile}</div>
            <Show when={sheet().servers.length > 0} fallback={<p class={styles.empty}>No SSH servers yet — add one below.</p>}>
              <For each={sheet().servers}>
                {(server) => (
                  <div class={styles.row} data-server={server.name}>
                    <div class={styles.card}>
                      <div class={styles.head}>{server.name}</div>
                      <div class={styles.meta}>{server.target}</div>
                      <div class={styles.meta}>Platform {server.platform.os} {server.platform.arch}</div>
                      <div class={styles.meta}>{server.attached ? "Attached to this profile" : "Not attached"}</div>
                    </div>
                    <div class={actions.actions}>
                      <button type="button" class={actions.action} disabled={props.pending}
                        onClick={() => armChange({
                          kind: "set_attached", name: server.name, attached: !server.attached,
                        })}>
                        {server.attached ? "Detach" : "Attach"}
                      </button>
                      <button type="button" class={actions.action} disabled={props.pending}
                        onClick={() => armChange({ kind: "remove", name: server.name })}>
                        Remove
                      </button>
                    </div>
                  </div>
                )}
              </For>
            </Show>
            <Show when={!adding()}>
              <div class={actions.actions}>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => setAdding(true)}>Add server</button>
              </div>
            </Show>
            <Show when={adding()}>
              <form class={styles.settings} onSubmit={submitAdd}>
                <label class={styles.meta}>
                  Server name
                  <input type="text" value={name()} required
                    onInput={(event) => setName(event.currentTarget.value)}
                    aria-label="Server name" />
                </label>
                <label class={styles.meta}>
                  Target — user@host[:port]
                  <input type="text" value={target()} required
                    onInput={(event) => setTarget(event.currentTarget.value)}
                    aria-label="SSH target" />
                </label>
                <div class={actions.actions}>
                  <button type="submit" class={actions.action} disabled={props.pending}>Review</button>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => { setAdding(false); setName(""); setTarget(""); }}>Cancel</button>
                </div>
              </form>
            </Show>
          </Show>
          <Show when={arm()}>{(armed) => (
            <div class={styles.card}>
              <div class={styles.head}>Confirm — {armed().label}</div>
              <div class={styles.meta}>Profile {sheet().profile}</div>
              <Show when={armed().server}>{(server) => (
                <div class={styles.meta}>{server().target}</div>
              )}</Show>
              <Show when={armed().request.change.kind === "add"}>
                <div class={styles.meta}>Target {(armed().request.change as Extract<MaySshChange, { kind: "add" }>).target}</div>
              </Show>
              <div class={actions.actions}>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={confirmArm}>Confirm</button>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => setArm(undefined)}>Cancel</button>
              </div>
            </div>
          )}</Show>
        </>
      )}</Show>
    </div>
  );
}
