import { For, Show, createEffect, createSignal, on } from "solid-js";
import type {
  MayPeer, MayPeerMode, MayWorkspaceRequest, MayWorkspaceView,
} from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

type ResultView = Extract<MayWorkspaceView, { kind: "peer_result" }>;
type Contact = Extract<MayWorkspaceRequest, { kind: "contact_peer" }>;

/** The frozen review — peer row, channel and text at arm time; the
 *  send uses exactly these, never re-reads the draft. */
interface Arm {
  peer: MayPeer;
  mode: MayPeerMode;
  text: string;
}

/** The owner's other May sessions — select an active one, write a
 *  queued message or a confined private question, review the frozen
 *  target, confirm. A queued message waits on the peer's queue and can
 *  reach its next turn; a `btw` is the read-only question. The reply
 *  lands here only — never in chat. */
export function MayPeers(props: {
  peers: MayPeer[] | undefined;
  result: ResultView | undefined;
  pending: boolean;
  notice: string | undefined;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [draftPeer, setDraftPeer] = createSignal<MayPeer>();
  const [draftMode, setDraftMode] = createSignal<MayPeerMode>("message");
  const [text, setText] = createSignal("");
  const [arm, setArm] = createSignal<Arm>();

  // A fresh listing or a landed result retires the draft and the arm —
  // a private text is never re-sent or rebased onto a new listing.
  createEffect(
    on(
      () => [props.peers, props.result] as const,
      () => {
        setDraftPeer(undefined);
        setText("");
        setArm(undefined);
      },
    ),
  );

  function openDraft(peer: MayPeer, mode: MayPeerMode) {
    setDraftPeer(peer);
    setDraftMode(mode);
    setText("");
    setArm(undefined);
  }

  function armDraft() {
    const peer = draftPeer();
    const body = text().trim();
    if (peer === undefined || body === "") {
      return;
    }
    setArm({ peer, mode: draftMode(), text: body });
    setDraftPeer(undefined);
    setText("");
  }

  function confirm() {
    const a = arm();
    if (a === undefined || props.pending) {
      return;
    }
    const request: Contact = {
      kind: "contact_peer",
      peer: a.peer,
      mode: a.mode,
      text: a.text,
    };
    setArm(undefined);
    props.onRequest(request);
  }

  return (
    <div class={styles.view} role="group" aria-label="Session peers">
      <div class={styles.head}>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={props.onBack}>
          Back
        </button>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => props.onRequest({ kind: "peers" })}>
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
            when={props.peers !== undefined || !props.pending}
            fallback={<p>Reading peers…</p>}
          >
            <Show
              when={props.peers !== undefined}
              fallback={<div class={styles.empty}>Could not read peers</div>}
            >
              <Show
                when={arm()}
                fallback={
                  <Show
                    when={draftPeer()}
                    fallback={
                      <Show
                        when={(props.peers ?? []).length > 0}
                        fallback={<div class={styles.empty}>No other May sessions are running.</div>}
                      >
                        <ul class={styles.list}>
                          <For each={props.peers}>
                            {(peer) => (
                              <li class={styles.card}>
                                <div>
                                  <strong>{peer.title}</strong>
                                  <div class={styles.row}>
                                    <span>{peer.state}</span>
                                    <span class={styles.meta}>
                                      {peer.activity.replaceAll("_", " ")}
                                    </span>
                                  </div>
                                  <p class={styles.meta}>{peer.id}</p>
                                  <p class={styles.meta}>
                                    {[peer.region, peer.machineType]
                                      .filter((fact) => fact != null)
                                      .join(" — ")}
                                  </p>
                                </div>
                                <div>
                                  <button
                                    type="button"
                                    class={actions.action}
                                    disabled={props.pending || peer.state !== "active"}
                                    onClick={() => openDraft(peer, "message")}
                                  >
                                    Message
                                  </button>
                                  <button
                                    type="button"
                                    class={actions.action}
                                    disabled={props.pending || peer.state !== "active"}
                                    onClick={() => openDraft(peer, "btw")}
                                  >
                                    Private question
                                  </button>
                                </div>
                              </li>
                            )}
                          </For>
                        </ul>
                      </Show>
                    }
                  >
                    {(peer) => (
                      <div>
                        <p>
                          {draftMode() === "message"
                            ? `Queue message for ${peer().title}`
                            : `Private question for ${peer().title}`}
                        </p>
                        <p class={styles.meta}>{peer().id}</p>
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
                              setDraftPeer(undefined);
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
                        ? `Queue message for ${a().peer.title}`
                        : `Private question for ${a().peer.title}`}
                    </p>
                    <p class={styles.meta}>{a().peer.id}</p>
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
