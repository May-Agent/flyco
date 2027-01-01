import { For, Show, createEffect, createSignal, on } from "solid-js";
import type {
  MayNativeDirectory,
  MayNativePeer,
  MayPeer,
  MayPeerMode,
  MayWorkspaceRequest,
  MayWorkspaceView,
} from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

type ResultView =
  | Extract<MayWorkspaceView, { kind: "peer_result" }>
  | Extract<MayWorkspaceView, { kind: "native_peer_result" }>;
type Contact =
  | Extract<MayWorkspaceRequest, { kind: "contact_peer" }>
  | Extract<MayWorkspaceRequest, { kind: "contact_native_peer" }>;

/** Which peer network the surface is on. */
export type PeerSource = "flyco" | "native";

/** One contactable row — discriminated so a draft or arm can never
 *  mix networks: the review and the wire request come from the same
 *  row the listing showed. */
type Target = { kind: "flyco"; peer: MayPeer } | { kind: "native"; peer: MayNativePeer };

/** The frozen review — peer row, channel and text at arm time; the
 *  send uses exactly these, never re-reads the draft. */
interface Arm {
  target: Target;
  mode: MayPeerMode;
  text: string;
}

function targetTitle(target: Target): string {
  return target.peer.title;
}

function targetAddress(target: Target): string {
  return target.kind === "flyco"
    ? target.peer.id
    : `${target.peer.machine}:${target.peer.session}`;
}

function targetEnabled(target: Target): boolean {
  return target.kind === "flyco"
    ? target.peer.state === "active"
    : !target.peer.suspended;
}

function targetRequest(target: Target, mode: MayPeerMode, text: string): Contact {
  return target.kind === "flyco"
    ? { kind: "contact_peer", peer: target.peer, mode, text }
    : { kind: "contact_native_peer", peer: target.peer, mode, text };
}

/** The owner's peer surfaces — the Flyco network's other May sessions
 *  by default, `Tab`/`May network` switching to the discovered
 *  tailnet+cloud-home directory the session's own daemon answers.
 *  Select an enabled row, write a queued message or a confined private
 *  question, review the frozen target, confirm. A queued message waits
 *  on the peer's queue and can reach its next turn; a `btw` is the
 *  read-only question. The reply lands here only — never in chat. */
export function MayPeers(props: {
  source: PeerSource;
  peers: MayPeer[] | undefined;
  native: MayNativeDirectory | undefined;
  result: ResultView | undefined;
  pending: boolean;
  notice: string | undefined;
  onSource: (source: PeerSource) => void;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [draftTarget, setDraftTarget] = createSignal<Target>();
  const [draftMode, setDraftMode] = createSignal<MayPeerMode>("message");
  const [text, setText] = createSignal("");
  const [arm, setArm] = createSignal<Arm>();

  // A fresh listing, a landed result or a source switch retires the
  // draft and the arm — a private text is never re-sent or rebased
  // onto a new listing.
  createEffect(
    on(
      () => [props.source, props.peers, props.native, props.result] as const,
      () => {
        setDraftTarget(undefined);
        setText("");
        setArm(undefined);
      },
    ),
  );

  const targets = (): Target[] =>
    props.source === "flyco"
      ? (props.peers ?? []).map((peer) => ({ kind: "flyco", peer }))
      : (props.native?.peers ?? []).map((peer) => ({ kind: "native", peer }));

  function openDraft(target: Target, mode: MayPeerMode) {
    setDraftTarget(target);
    setDraftMode(mode);
    setText("");
    setArm(undefined);
  }

  function armDraft() {
    const target = draftTarget();
    const body = text().trim();
    if (target === undefined || body === "") {
      return;
    }
    setArm({ target, mode: draftMode(), text: body });
    setDraftTarget(undefined);
    setText("");
  }

  function confirm() {
    const a = arm();
    if (a === undefined || props.pending) {
      return;
    }
    const request = targetRequest(a.target, a.mode, a.text);
    setArm(undefined);
    props.onRequest(request);
  }

  const listingLoaded = () =>
    props.source === "flyco" ? props.peers !== undefined : props.native !== undefined;
  const emptyText = () =>
    props.source === "flyco"
      ? "No other May sessions are running."
      : "No May peers discovered.";

  return (
    <div class={styles.view} role="group" aria-label="Session peers">
      <div class={styles.head}>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={props.onBack}>
          Back
        </button>
        <div role="group" aria-label="Peer network">
          <button
            type="button"
            class={actions.action}
            aria-pressed={props.source === "flyco"}
            disabled={props.pending || props.source === "flyco"}
            onClick={() => props.onSource("flyco")}
          >
            Flyco
          </button>
          <button
            type="button"
            class={actions.action}
            aria-pressed={props.source === "native"}
            disabled={props.pending || props.source === "native"}
            onClick={() => props.onSource("native")}
          >
            May network
          </button>
        </div>
        <button
          type="button"
          class={actions.action}
          disabled={props.pending}
          onClick={() => props.onSource(props.source)}
        >
          Refresh
        </button>
      </div>
      <Show when={props.notice}>
        <div role="alert" class={styles.notice}>{props.notice}</div>
      </Show>
      <Show
        when={props.result}
        fallback={
          <Show
            when={listingLoaded() || !props.pending}
            fallback={<p>Reading peers…</p>}
          >
            <Show
              when={listingLoaded()}
              fallback={<div class={styles.empty}>Could not read peers</div>}
            >
              <Show
                when={arm()}
                fallback={
                  <Show
                    when={draftTarget()}
                    fallback={
                      <Show
                        when={targets().length > 0 || props.source === "native"}
                        fallback={<div class={styles.empty}>{emptyText()}</div>}
                      >
                        <ul class={styles.list}>
                          <For each={targets()}>
                            {(target) => (
                              <li class={styles.card}>
                                <div>
                                  <strong>{target.peer.title}</strong>
                                  <div class={styles.row}>
                                    {target.kind === "flyco" ? (
                                      <>
                                        <span>{target.peer.state}</span>
                                        <span class={styles.meta}>
                                          {target.peer.activity.replaceAll("_", " ")}
                                        </span>
                                      </>
                                    ) : (
                                      <span class={styles.meta}>
                                        {target.peer.suspended
                                          ? "suspended"
                                          : target.peer.running
                                            ? "running"
                                            : "idle"}
                                      </span>
                                    )}
                                  </div>
                                  <p class={styles.meta}>{targetAddress(target)}</p>
                                  <Show when={target.kind === "flyco"}>
                                    <p class={styles.meta}>
                                      {target.kind === "flyco" &&
                                        [target.peer.region, target.peer.machineType]
                                          .filter((fact) => fact != null)
                                          .join(" — ")}
                                    </p>
                                  </Show>
                                </div>
                                <div>
                                  <button
                                    type="button"
                                    class={actions.action}
                                    disabled={props.pending || !targetEnabled(target)}
                                    onClick={() => openDraft(target, "message")}
                                  >
                                    Message
                                  </button>
                                  <button
                                    type="button"
                                    class={actions.action}
                                    disabled={props.pending || !targetEnabled(target)}
                                    onClick={() => openDraft(target, "btw")}
                                  >
                                    Private question
                                  </button>
                                </div>
                              </li>
                            )}
                          </For>
                        </ul>
                        <Show when={props.source === "native" && (props.native?.unavailable.length ?? 0) > 0}>
                          <p class={styles.meta}>
                            {(props.native?.unavailable ?? []).join(" — ")} unreachable
                          </p>
                        </Show>
                        <Show
                          when={props.source === "native" && (props.native?.peers.length ?? 0) === 0}
                        >
                          <div class={styles.empty}>{emptyText()}</div>
                        </Show>
                      </Show>
                    }
                  >
                    {(target) => (
                      <div>
                        <p>
                          {draftMode() === "message"
                            ? `Queue message for ${targetTitle(target())}`
                            : `Private question for ${targetTitle(target())}`}
                        </p>
                        <p class={styles.meta}>{targetAddress(target())}</p>
                        <textarea
                          class={styles.document}
                          rows={5}
                          aria-label="Private text"
                          value={text()}
                          disabled={props.pending}
                          onInput={(event) => setText(event.currentTarget.value)}
                        />
                        <div>
                          <button
                            type="button"
                            class={actions.action}
                            disabled={props.pending || text().trim() === ""}
                            onClick={armDraft}
                          >
                            Review
                          </button>
                          <button
                            type="button"
                            class={actions.action}
                            disabled={props.pending}
                            onClick={() => {
                              setDraftTarget(undefined);
                              setText("");
                            }}
                          >
                            Cancel
                          </button>
                        </div>
                      </div>
                    )}
                  </Show>
                }
              >
                {(a) => (
                  <div>
                    <p>
                      {a().mode === "message"
                        ? `Queue message for ${targetTitle(a().target)}`
                        : `Private question for ${targetTitle(a().target)}`}
                    </p>
                    <p class={styles.meta}>{targetAddress(a().target)}</p>
                    <p style={{ "white-space": "pre-wrap", "overflow-wrap": "anywhere" }}>
                      {a().text}
                    </p>
                    <div>
                      <button
                        type="button"
                        class={actions.action}
                        disabled={props.pending}
                        onClick={confirm}
                      >
                        Confirm
                      </button>
                      <button
                        type="button"
                        class={actions.action}
                        disabled={props.pending}
                        onClick={() => setArm(undefined)}
                      >
                        Cancel
                      </button>
                    </div>
                  </div>
                )}
              </Show>
            </Show>
          </Show>
        }
      >
        {(result) => (
          <div>
            <strong>
              {result().mode === "message" ? "Message queued" : "Private answer"}
            </strong>
            <Show when={result().kind === "native_peer_result" ? result().peer : false}>
              {(peer) => (
                <p class={styles.meta}>
                  {(peer() as MayNativePeer).machine}:{(peer() as MayNativePeer).session}
                </p>
              )}
            </Show>
            <Show when={result().answer}>
              {(answer) => (
                <p style={{ "white-space": "pre-wrap", "overflow-wrap": "anywhere" }}>
                  {answer()}
                </p>
              )}
            </Show>
          </div>
        )}
      </Show>
    </div>
  );
}
