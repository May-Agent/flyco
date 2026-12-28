/**
 * The local May resume picker under the home composer — `harness ===
 * "may"` only. The user hands over either the `.may` folder or
 * `history.db` (+ WAL) directly; the db opens in a worker on an
 * in-memory copy, the sessions it knows are listed, and the one the
 * user picks is dumped to the portable transcript the composer then
 * sends. Nothing is uploaded until the composer itself sends, and the
 * database never travels — only its dump does.
 */
import { Check } from "lucide-solid";
import { For, Show, createMemo, createSignal, onCleanup } from "solid-js";
import type { MayResumePayload } from "../api/sessions";
import type { MayImportSource } from "../lib/mayImport";
import {
  importMayTranscript,
  openMayResume,
  selectDirect,
  selectFromFolder,
  type MayResumeSelection,
  type MayResumeStore,
} from "../lib/mayResume";
import styles from "./MayResume.module.css";

export interface MayResumeProps {
  /** The prepared resume — `null` back the moment there is none. */
  onPrepared(resume: MayResumePayload | null): void;
  /** Whether the picker is open — the composer's input locks while it is. */
  onActive(active: boolean): void;
}

export default function MayResume(props: MayResumeProps) {
  const [open, setOpen] = createSignal(false);
  const [loading, setLoading] = createSignal<string | null>(null);
  const [preparing, setPreparing] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [store, setStore] = createSignal<MayResumeStore | null>(null);
  const [prepared, setPrepared] = createSignal<MayResumePayload | null>(null);
  const [picked, setPicked] = createSignal<string | null>(null);
  const [query, setQuery] = createSignal("");
  // Every load/choose is superseded by the next — a stale worker's
  // answer can never replace a newer pick's outcome.
  let generation = 0;
  let controller: AbortController | null = null;
  let folderInput: HTMLInputElement | undefined;
  let directInput: HTMLInputElement | undefined;
  let transcriptInput: HTMLInputElement | undefined;
  let transcriptSource: MayImportSource | undefined;

  const filtered = createMemo(() => {
    const needle = query().trim().toLowerCase();
    const all = store()?.sessions ?? [];
    return needle === ""
      ? all
      : all.filter(
          (session) =>
            session.id.toLowerCase().includes(needle) ||
            session.title.toLowerCase().includes(needle),
        );
  });

  /** The selection under the pointer is gone — prepared state follows. */
  function clearPrepared(): void {
    setPrepared(null);
    setPicked(null);
    props.onPrepared(null);
  }

  function tearDown(): void {
    controller?.abort();
    controller = null;
    generation += 1;
    store()?.dispose();
    setStore(null);
    clearPrepared();
    setLoading(null);
    setPreparing(false);
    setError(null);
    setQuery("");
  }

  function close(): void {
    tearDown();
    setOpen(false);
    props.onActive(false);
  }

  /** A foreign transcript pick — one file, translated in the worker. */
  async function importTranscript(file: File, source: MayImportSource): Promise<void> {
    const own = ++generation;
    controller?.abort();
    const abort = new AbortController();
    controller = abort;
    clearPrepared();
    setLoading("Reading the transcript…");
    setError(null);
    store()?.dispose();
    setStore(null);
    try {
      const resume = await importMayTranscript(file, source, abort.signal);
      if (generation !== own) {
        return;
      }
      setPrepared(resume);
      props.onPrepared(resume);
      setPicked(file.name);
    } catch (failure) {
      if (generation !== own) {
        return;
      }
      setError(
        failure instanceof Error ? failure.message : "the transcript could not be read",
      );
    } finally {
      if (generation === own) {
        setLoading(null);
      }
    }
  }

  async function load(
    read: (files: Iterable<File>) => MayResumeSelection,
    list: readonly File[],
  ): Promise<void> {
    const own = ++generation;
    controller?.abort();
    const abort = new AbortController();
    controller = abort;
    // A pending pick from a previous selection is dropped before this
    // one starts — nothing stale survives a second choice.
    clearPrepared();
    setLoading("Reading the history db…");
    setError(null);
    try {
      const selection = read(list);
      const opened = await openMayResume(selection, abort.signal);
      if (generation !== own) {
        opened.dispose();
        return;
      }
      store()?.dispose();
      setStore(opened);
    } catch (failure) {
      if (generation !== own) {
        return;
      }
      store()?.dispose();
      setStore(null);
      setError(
        failure instanceof Error ? failure.message : "the history db could not be read",
      );
    } finally {
      if (generation === own) {
        setLoading(null);
      }
    }
  }

  async function choose(sessionId: string): Promise<void> {
    const current = store();
    if (current === null || preparing()) {
      return;
    }
    const own = ++generation;
    // A second pick replaces the first — its payload is gone the moment
    // this one is asked for, so a failure can never leave a stale one.
    clearPrepared();
    setPreparing(true);
    setError(null);
    try {
      const resume = await current.prepare(sessionId);
      if (generation !== own) {
        return;
      }
      setPrepared(resume);
      props.onPrepared(resume);
    } catch (failure) {
      if (generation !== own) {
        return;
      }
      setError(failure instanceof Error ? failure.message : "the session could not be read");
    } finally {
      if (generation === own) {
        setPreparing(false);
      }
    }
  }

  function pickFiles(
    read: (files: Iterable<File>) => MayResumeSelection,
  ): (event: Event & { currentTarget: HTMLInputElement }) => void {
    return (event) => {
      // The FileList is live — snapshot it before clearing the input.
      const files = Array.from(event.currentTarget.files ?? []);
      event.currentTarget.value = "";
      if (files.length === 0) {
        return;
      }
      void load(read, files);
    };
  }

  onCleanup(() => {
    // Same teardown as a cancel, so a stale in-flight answer can never
    // publish onto whatever mounts after.
    tearDown();
    props.onActive(false);
  });

  return (
    <>
      <input
        ref={folderInput}
        type="file"
        // @ts-expect-error — nonstandard but universal directory pick
        webkitdirectory=""
        multiple
        hidden
        onChange={pickFiles(selectFromFolder)}
      />
      <input
        ref={directInput}
        type="file"
        multiple
        hidden
        onChange={pickFiles(selectDirect)}
      />
      <input
        ref={transcriptInput}
        type="file"
        accept=".jsonl,application/jsonl"
        hidden
        onChange={(event) => {
          const file = event.currentTarget.files?.[0];
          const source = transcriptSource;
          event.currentTarget.value = "";
          if (file === undefined || source === undefined) {
            return;
          }
          void importTranscript(file, source);
        }}
      />
      <Show
        when={!open()}
        fallback={
          <section class={styles.panel} aria-label="Resume local May session">
            <Show when={loading() !== null}>
              <p class={styles.status} role="status">{loading()}</p>
            </Show>
            <Show when={store() === null && loading() === null}>
              <div class={styles.sources}>
                <button
                  type="button"
                  class={styles.source}
                  onClick={() => folderInput?.click()}
                >
                  May folder
                </button>
                <button
                  type="button"
                  class={styles.source}
                  onClick={() => directInput?.click()}
                >
                  Database and WAL
                </button>
                <button
                  type="button"
                  class={styles.source}
                  onClick={() => {
                    transcriptSource = "codex";
                    transcriptInput?.click();
                  }}
                >
                  Codex transcript
                </button>
                <button
                  type="button"
                  class={styles.source}
                  onClick={() => {
                    transcriptSource = "claude";
                    transcriptInput?.click();
                  }}
                >
                  Claude Code transcript
                </button>
              </div>
            </Show>
            <Show when={store() !== null && loading() === null}>
              <input
                class={styles.search}
                type="search"
                placeholder="Search sessions"
                aria-label="Search local May sessions"
                value={query()}
                onInput={(event) => setQuery(event.currentTarget.value)}
              />
              <Show
                when={filtered().length > 0}
                fallback={<p class={styles.status}>No matching sessions</p>}
              >
                <div class={styles.list} role="listbox" aria-label="Local May sessions">
                  <For each={filtered()}>
                    {(session) => (
                      <button
                        type="button"
                        role="option"
                        aria-selected={prepared()?.sourceId === session.id}
                        class={styles.row}
                        disabled={preparing()}
                        onClick={() => void choose(session.id)}
                      >
                        <span class={styles.title}>{session.title}</span>
                        <Show when={session.archived}>
                          <span class={styles.badge}>archived</span>
                        </Show>
                        <span class={styles.id}>{session.id}</span>
                        <Show when={prepared()?.sourceId === session.id}>
                          <Check size={13} aria-hidden="true" />
                        </Show>
                      </button>
                    )}
                  </For>
                </div>
              </Show>
            </Show>
            <Show when={picked()}>
              {(name) => (
                <p class={styles.status}>
                  <Check size={13} aria-hidden="true" /> {name()}
                </p>
              )}
            </Show>
            <Show when={preparing()}>
              <p class={styles.status} role="status">Preparing…</p>
            </Show>
            <Show when={error()}>
              {(message) => <p class={styles.error}>{message()}</p>}
            </Show>
            <div class={styles.foot}>
              <button type="button" class={styles.source} onClick={close}>
                Cancel
              </button>
            </div>
          </section>
        }
      >
        <button
          type="button"
          class={styles.source}
          aria-label="Resume local May session"
          onClick={() => {
            setOpen(true);
            props.onActive(true);
          }}
        >
          Resume local May session
        </button>
      </Show>
    </>
  );
}
