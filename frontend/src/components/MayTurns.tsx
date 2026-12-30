/** The May turns surface — `/queue`: the session's pending-message
 * queue plus a drafted send; `/history`: the stored conversation,
 * paged on demand. A draft lives entirely inside this component: a
 * queue update flows through props and never rewrites the text, a
 * refusal keeps it, a view close or session switch drops it. */
import { For, Show, createEffect, createSignal, on, onCleanup, onMount } from "solid-js";
import {
  listSessionFiles,
  type MayAttachmentInput,
  type MayDelivery,
  type MayHistoryEntry,
  type MayQueuedEntry,
} from "../api/client";
import { ApiProblem } from "../api/problem";
import { isSecretCommand, protectMayDraft } from "./ComposerShell";
import actions from "./MayActions.module.css";
import styles from "./MayTurns.module.css";

/** The largest RAW upload — the wire pays base64: 4/3 of the file. */
const MAX_UPLOAD_BYTES = 720 * 1024;

/** A picked file, a workspace path or a rewind's recovered handle —
 * the draft's attachment. */
interface DraftAttachment {
  /** The display name — chip text. */
  name: string;
  /** The wire input the send builds. */
  input: MayAttachmentInput;
}

/** One folder the mention browser shows. */
interface FolderState {
  path: string;
  entries: { name: string; path: string; directory: boolean }[];
}

/** Turns a file into the wire's base64 upload. */
async function uploadInput(file: File): Promise<MayAttachmentInput> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  let binary = "";
  const CHUNK = 0x8000;
  for (let at = 0; at < bytes.length; at += CHUNK) {
    binary += String.fromCharCode(...bytes.subarray(at, at + CHUNK));
  }
  return {
    kind: "upload",
    name: file.name,
    media_type: file.type || "application/octet-stream",
    bytes: btoa(binary),
  };
}

/** The queue view — pending entries and the draft. */
function QueuePanel(props: {
  entries: MayQueuedEntry[] | undefined;
  pending: string | undefined;
  notice: string | undefined;
  sessionId: string;
  /**
   * The draft a landed rewind recovered — consumed once: the prompt's
   * text and its attachment handles, never auto-sent. The component
   * mounts AFTER the draft is set, so the signals initialize from it
   * directly — a deferred effect would miss it, and consuming clears
   * the parent's copy so a remount never resurrects it.
   */
  restoredDraft:
    | { text: string; attachments: { name: string; target: string }[] }
    | undefined;
  /** Consumed — the parent's copy clears so a remount starts empty. */
  onConsumeRestored: () => void;
  onSend: (
    mode: MayDelivery,
    content: string,
    attachments: MayAttachmentInput[],
    onSent: () => void,
  ) => void;
  onRemove: (target: string) => void;
  onRefresh: () => void;
}) {
  const [text, setText] = createSignal(props.restoredDraft?.text ?? "");
  const [attachments, setAttachments] = createSignal<DraftAttachment[]>(
    (props.restoredDraft?.attachments ?? []).map((a) => ({
      name: a.name,
      input: { kind: "restored" as const, target: a.target },
    })),
  );
  const [removing, setRemoving] = createSignal<string>();
  const [folder, setFolder] = createSignal<FolderState>();
  const [folderLoading, setFolderLoading] = createSignal(false);
  const [uploadsPending, setUploadsPending] = createSignal(0);
  const [refused, setRefused] = createSignal<string>();
  let fileInput: HTMLInputElement | undefined;
  // Async answers land only for the session and generation they left
  // under — a switch or a second open makes their result stale.
  let asyncGen = 0;
  // A `429` names its seconds — no folder read fires before them.
  let folderRetryAt = 0;

  onCleanup(() => {
    // An unmount drops every async answer still in flight.
    asyncGen += 1;
  });

  // The recovered draft initializes the signals at construction and
  // is consumed exactly once — the parent's copy clears here so the
  // same draft can never land twice, remount or not.
  onMount(() => {
    if (props.restoredDraft !== undefined) {
      props.onConsumeRestored();
    }
  });

  // A session switch clears everything — the draft, the armed remove,
  // the open folder: nothing crosses a session boundary.
  createEffect(
    on(
      () => props.sessionId,
      () => {
        asyncGen += 1;
        folderRetryAt = 0;
        setText("");
        setAttachments([]);
        setRemoving(undefined);
        setFolder(undefined);
        setFolderLoading(false);
        setUploadsPending(0);
        setRefused(undefined);
      },
      { defer: true },
    ),
  );

  /** The folder browser's open — an explicit click reads one level,
   * and only one listing is ever in flight. */
  async function openFolder(path: string) {
    if (folderLoading() || Date.now() < folderRetryAt) {
      return;
    }
    setFolderLoading(true);
    const gen = asyncGen;
    try {
      const listing = await listSessionFiles(props.sessionId, path);
      if (gen !== asyncGen) {
        return;
      }
      setFolder({
        path,
        entries: listing.entries.map((entry) => ({
          name: entry.name,
          path: entry.path,
          directory: entry.kind === "directory",
        })),
      });
    } catch (cause) {
      if (gen !== asyncGen) {
        return;
      }
      if (cause instanceof ApiProblem && cause.retryAfterMs != null) {
        folderRetryAt = Date.now() + cause.retryAfterMs;
        setRefused(
          `${cause.message} — try again after ${Math.ceil(cause.retryAfterMs / 1000)}s`,
        );
      } else {
        setRefused(
          cause instanceof Error ? cause.message : "the folder did not open",
        );
      }
    } finally {
      if (gen === asyncGen) {
        setFolderLoading(false);
      }
    }
  }

  /** A pick → base64 upload under the wire's byte ceiling — the size
   * check precedes the read; a send waits out an in-flight read. */
  async function pick(file: File) {
    const gen = asyncGen;
    if (file.size > MAX_UPLOAD_BYTES) {
      setRefused(`\`${file.name}\` is over the upload ceiling — the wire pays base64`);
      return;
    }
    setRefused(undefined);
    setUploadsPending((count) => count + 1);
    try {
      const input = await uploadInput(file);
      if (gen !== asyncGen) {
        return;
      }
      setAttachments((list) => [...list, { name: file.name, input }]);
    } catch {
      if (gen !== asyncGen) {
        return;
      }
      setRefused(`\`${file.name}\` could not be read`);
    } finally {
      if (gen === asyncGen) {
        setUploadsPending((count) => count - 1);
      }
    }
  }

  /** One delivery button fires the send — armed until the reply.
   * The wire frame caps at 1 MiB: preflight the whole action before
   * anything leaves — a refusal keeps the draft. */
  function send(mode: MayDelivery) {
    if (isSecretCommand(text())) {
      setRefused("Use May → Secrets for keychain values.");
      return;
    }
    if (text().trim() === "" && attachments().length === 0) {
      return;
    }
    if (props.pending !== undefined || uploadsPending() > 0) {
      return;
    }
    const inputs = attachments().map((attachment) => attachment.input);
    const wire = new TextEncoder().encode(
      JSON.stringify({
        type: "may_action",
        id: "00000000-0000-0000-0000-000000000000",
        action: { action: "send_turn", mode, content: text(), attachments: inputs },
      }),
    ).length;
    if (wire > 1024 * 1024) {
      setRefused("the message plus its attachments is over the 1 MiB limit");
      return;
    }
    props.onSend(
      mode,
      text(),
      attachments().map((attachment) => attachment.input),
      () => {
        // The draft closes on the send's own success alone — a
        // refusal keeps the text.
        setText("");
        setAttachments([]);
      },
    );
  }

  return (
    <div class={styles.queue}>
      <For each={props.entries ?? []}>
        {(entry) => (
          <div class={styles.entry}>
            <span class={styles.mode}>{entry.mode}</span>
            <span class={styles.state} data-state={entry.state}>
              {entry.state}
            </span>
            <span class={styles.text}>{entry.content}</span>
            <Show when={entry.attachments.length > 0}>
              <span class={styles.files}>({entry.attachments.join(", ")})</span>
            </Show>
            <Show when={entry.state === "pending"}>
              <button
                type="button"
                class={actions.action}
                disabled={props.pending !== undefined}
                onClick={() => setRemoving(entry.target)}
              >
                Remove
              </button>
            </Show>
          </div>
        )}
      </For>
      <Show when={(props.entries ?? []).length === 0 && props.pending === undefined}>
        <p class={styles.empty}>no messages are waiting</p>
      </Show>
      <Show when={removing()}>
        {(target) => (
          <div class={styles.confirm}>
            <span>Remove this queued message?</span>
            <button
              type="button"
              class={actions.action}
              onClick={() => {
                props.onRemove(target());
                setRemoving(undefined);
              }}
            >
              Remove
            </button>
            <button type="button" class={actions.action} onClick={() => setRemoving(undefined)}>
              Keep
            </button>
          </div>
        )}
      </Show>
      <div class={styles.draft}>
        <textarea
          class={styles.message}
          aria-label="Message"
          placeholder="Message…"
          value={text()}
          onInput={(event) => setText(protectMayDraft(event.currentTarget))}
          disabled={props.pending !== undefined}
        />
        <Show when={attachments().length > 0}>
          <div class={styles.chips}>
            <For each={attachments()}>
              {(attachment, at) => (
                <span class={styles.chip}>
                  {attachment.name}
                  <button
                    type="button"
                    class={styles.drop}
                    aria-label={`Remove ${attachment.name}`}
                    disabled={props.pending !== undefined}
                    onClick={() =>
                      setAttachments((list) => list.filter((_, i) => i !== at()))
                    }
                  >
                    ×
                  </button>
                </span>
              )}
            </For>
          </div>
        </Show>
        <div class={styles.attachRow}>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={() => fileInput?.click()}
          >
            File
          </button>
          <input
            ref={fileInput}
            type="file"
            class={styles.hiddenInput}
            aria-label="Attach a file"
            onChange={(event) => {
              const file = event.currentTarget.files?.[0];
              if (file) {
                void pick(file);
              }
              event.currentTarget.value = "";
            }}
          />
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={() => {
              if (folder() === undefined) {
                void openFolder("");
              } else {
                setFolder(undefined);
              }
            }}
          >
            @ Mention
          </button>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={props.onRefresh}
          >
            Refresh
          </button>
        </div>
        <Show when={folder()}>
          {(open) => (
            <div class={styles.browser} role="listbox" aria-label="Workspace files">
              <Show when={open().path !== ""}>
                <button
                  type="button"
                  class={styles.browseRow}
                  disabled={props.pending !== undefined || folderLoading()}
                  onClick={() => {
                    const parent = open()
                      .path.split("/")
                      .slice(0, -1)
                      .join("/");
                    void openFolder(parent);
                  }}
                >
                  ..
                </button>
              </Show>
              <For each={open().entries}>
                {(entry) => (
                  <button
                    type="button"
                    class={styles.browseRow}
                    disabled={props.pending !== undefined}
                    onClick={() => {
                      if (entry.directory) {
                        void openFolder(entry.path);
                      } else {
                        setAttachments((list) => [
                          ...list,
                          {
                            name: entry.name,
                            input: { kind: "mention", path: entry.path },
                          },
                        ]);
                        setFolder(undefined);
                      }
                    }}
                  >
                    {entry.directory ? `${entry.name}/` : entry.name}
                  </button>
                )}
              </For>
            </div>
          )}
        </Show>
        <div class={styles.sendRow}>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={() => send("start")}
          >
            Send now
          </button>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={() => send("steer")}
          >
            Steer
          </button>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={() => send("queue")}
          >
            Queue
          </button>
        </div>
      </div>
      <Show when={refused() ?? props.notice}>
        {(message) => <p class={actions.refused}>{message()}</p>}
      </Show>
    </div>
  );
}

/** The history view — stored rows, newest last, older pages above. */
function HistoryPanel(props: {
  entries: MayHistoryEntry[] | undefined;
  before: string | undefined;
  archived: boolean | undefined;
  archiveArmed: boolean;
  rewindArmed: string | undefined;
  rewindConfirming: boolean;
  pending: string | undefined;
  onOlder: () => void;
  onRefresh: () => void;
  onArchive: () => void;
  onCancelArchive: () => void;
  onRewind: (id: string, text: string) => void;
  onCancelRewind: () => void;
}) {
  return (
    <div class={styles.history}>
      <For each={props.entries ?? []}>
        {(entry) => (
          <div class={styles.row}>
            <Show when={entry.kind === "user"}>
              <span class={styles.who}>you</span>
              <span class={styles.text}>
                {entry.kind === "user" ? entry.text : ""}
                <Show when={entry.kind === "user" && entry.attachments.length > 0}>
                  <span class={styles.files}>
                    {" "}
                    ({entry.kind === "user" ? entry.attachments.join(", ") : ""})
                  </span>
                </Show>
              </span>
              <span class={styles.rowEnd}>
                <Show
                  when={props.rewindArmed === entry.id && props.rewindConfirming}
                  fallback={
                    <button
                      type="button"
                      class={actions.action}
                      disabled={props.pending !== undefined}
                      onClick={() => {
                        if (entry.kind === "user") {
                          props.onRewind(entry.id, entry.text);
                        }
                      }}
                    >
                      Rewind
                    </button>
                  }
                >
                  <button
                    type="button"
                    class={actions.action}
                    disabled={props.pending !== undefined}
                    onClick={() => {
                      if (entry.kind === "user") {
                        props.onRewind(entry.id, entry.text);
                      }
                    }}
                  >
                    Remove this prompt, later turns and queue?
                  </button>
                  <button
                    type="button"
                    class={actions.action}
                    disabled={props.pending !== undefined}
                    onClick={props.onCancelRewind}
                  >
                    Cancel
                  </button>
                </Show>
              </span>
            </Show>
            <Show when={entry.kind === "assistant"}>
              <span class={styles.who}>may</span>
              <span class={styles.text}>
                {entry.kind === "assistant" ? entry.text : ""}
                <Show when={entry.kind === "assistant" && entry.thinking}>
                  <span class={styles.thinking}>
                    {entry.kind === "assistant" ? entry.thinking : ""}
                  </span>
                </Show>
              </span>
            </Show>
            <Show when={entry.kind === "tool"}>
              <span class={styles.who}>tool</span>
              <span class={styles.text}>
                {entry.kind === "tool"
                  ? `${entry.name} ${entry.arguments} [${entry.status}]${entry.result != null ? ` ⇒ ${entry.result}` : ""}`
                  : ""}
              </span>
            </Show>
            <Show when={entry.kind === "recap"}>
              <span class={styles.who}>recap</span>
              <span class={styles.text}>
                {entry.kind === "recap" ? entry.content : ""}
              </span>
            </Show>
          </div>
        )}
      </For>
      <Show when={(props.entries ?? []).length === 0 && props.pending === undefined}>
        <p class={styles.empty}>nothing stored yet</p>
      </Show>
      <div class={styles.attachRow}>
        <Show when={props.archived !== undefined}>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={props.onArchive}
          >
            {props.archiveArmed
              ? props.archived
                ? "Reopen May session?"
                : "Archive May session and unpin?"
              : props.archived
                ? "Reopen"
                : "Archive"}
          </button>
        </Show>
        <Show when={props.archiveArmed}>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={props.onCancelArchive}
          >
            Cancel
          </button>
        </Show>
        <Show when={props.before !== undefined}>
          <button
            type="button"
            class={actions.action}
            disabled={props.pending !== undefined}
            onClick={props.onOlder}
          >
            Older
          </button>
        </Show>
        <button
          type="button"
          class={actions.action}
          disabled={props.pending !== undefined}
          onClick={props.onRefresh}
        >
          Refresh
        </button>
      </div>
    </div>
  );
}

/** The turns panel — queue or history, whichever the menu opened. */
export default function MayTurns(props: {
  which: "queue" | "history";
  sessionId: string;
  entries: MayQueuedEntry[] | undefined;
  history: MayHistoryEntry[] | undefined;
  historyBefore: string | undefined;
  archived: boolean | undefined;
  archiveArmed: boolean;
  rewindArmed: string | undefined;
  rewindConfirming: boolean;
  restoredDraft:
    | { text: string; attachments: { name: string; target: string }[] }
    | undefined;
  onConsumeRestored: () => void;
  pending: string | undefined;
  notice: string | undefined;
  onBack: () => void;
  onRefresh: () => void;
  onOlder: () => void;
  onSend: (
    mode: MayDelivery,
    content: string,
    attachments: MayAttachmentInput[],
    onSent: () => void,
  ) => void;
  onRemove: (target: string) => void;
  onArchive: () => void;
  onCancelArchive: () => void;
  onRewind: (id: string, text: string) => void;
  onCancelRewind: () => void;
}) {
  return (
    <div class={styles.root}>
      <div class={styles.head}>
        <button
          type="button"
          class={actions.action}
          aria-label="Back to May actions"
          onClick={props.onBack}
        >
          ← May
        </button>
        <span class={styles.title}>{props.which === "queue" ? "Queue" : "History"}</span>
      </div>
      <Show
        when={props.which === "queue"}
        fallback={
          <HistoryPanel
            entries={props.history}
            before={props.historyBefore}
            archived={props.archived}
            archiveArmed={props.archiveArmed}
            pending={props.pending}
            onOlder={props.onOlder}
            onRefresh={props.onRefresh}
            onArchive={props.onArchive}
            onCancelArchive={props.onCancelArchive}
            rewindArmed={props.rewindArmed}
            rewindConfirming={props.rewindConfirming}
            onRewind={props.onRewind}
            onCancelRewind={props.onCancelRewind}
          />
        }
      >
        <QueuePanel
          entries={props.entries}
          pending={props.pending}
          notice={props.notice}
          sessionId={props.sessionId}
          restoredDraft={props.restoredDraft}
          onConsumeRestored={props.onConsumeRestored}
          onSend={props.onSend}
          onRemove={props.onRemove}
          onRefresh={props.onRefresh}
        />
      </Show>
    </div>
  );
}
