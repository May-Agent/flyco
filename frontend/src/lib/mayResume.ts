/**
 * The component-facing half of the local May resume: a dedicated module
 * worker holds the in-memory SQLite copy, answers the session list, and
 * builds the portable dump for the one session the user picks. The
 * database itself never leaves this device — only its dump rides the
 * handoff the API client completes.
 *
 * `load` answers `sessions`; `prepare` answers the dump. `File`s move
 * by structured clone — no bytes are read on this side; the worker
 * opens only the db, its WAL and the stored leaves a dump references.
 * `openMayResume` takes an `AbortSignal`: cancellation, a worker error
 * or a failed load rejects every outstanding call and terminates the
 * worker, and nothing posts after disposal.
 */
import type { MayResumePayload } from "../api/sessions";
import { collectablePath, type MaySessionSummary } from "./mayResumeDump";
import type { MayImportSource } from "./mayImport";
import type { MayResumeReply, MayResumeRequest } from "./mayResume.worker";

export type { MaySessionSummary };

/** The files a folder or direct pick became, already `.may`-relative. */
export interface MayResumeSelection {
  db: File;
  wal: File | null;
  /** `.may`-relative path → the file under it. */
  files: Map<string, File>;
}

/**
 * Reads one `webkitdirectory` pick into a [`MayResumeSelection`]: the
 * picked directory is the `.may` folder, so the root component is
 * stripped. Only the paths a dump can ever touch are kept — a real
 * store's configs, locks and `history.db-shm` are ignored without being
 * read, and a duplicate known path or a second root component is an
 * error.
 */
export function selectFromFolder(fileList: Iterable<File>): MayResumeSelection {
  const files = new Map<string, File>();
  let db: File | null = null;
  let wal: File | null = null;
  let root: string | undefined;
  for (const file of fileList) {
    const relative = file.webkitRelativePath || file.name;
    const parts = relative.split("/");
    const path = parts.slice(1).join("/");
    // Unrelated entries are ignored — the store holds far more than the
    // dump needs and only the known shapes ever become File references.
    if (!collectablePath(path)) {
      continue;
    }
    if (!parts[0] || (root !== undefined && root !== parts[0])) {
      throw new Error("Choose one May folder");
    }
    root = parts[0];
    if (path === "history.db") {
      if (db !== null) {
        throw new Error("the selection names two history databases");
      }
      db = file;
    } else if (path === "history.db-wal") {
      if (wal !== null) {
        throw new Error("the selection names two WAL files");
      }
      wal = file;
    } else {
      if (files.has(path)) {
        throw new Error(`the selection names ${path} twice`);
      }
      files.set(path, file);
    }
  }
  if (db === null) {
    throw new Error("the folder holds no history.db — pick the May folder");
  }
  return { db, wal, files };
}

/** Reads a direct "Database and WAL" pick — `history.db` plus at most its WAL. */
export function selectDirect(fileList: Iterable<File>): MayResumeSelection {
  let db: File | null = null;
  let wal: File | null = null;
  for (const file of fileList) {
    if (file.name === "history.db") {
      if (db !== null) {
        throw new Error("the selection names two history databases");
      }
      db = file;
    } else if (file.name === "history.db-wal") {
      if (wal !== null) {
        throw new Error("the selection names two WAL files");
      }
      wal = file;
    } else {
      throw new Error(`${file.name} is not a May history file`);
    }
  }
  if (db === null) {
    throw new Error("no history.db in the selection — pick the May folder");
  }
  return { db, wal, files: new Map() };
}

/** One open local history store: its session list and the dump builder. */
export interface MayResumeStore {
  /** The sessions a committed user prompt makes resumable. */
  readonly sessions: MaySessionSummary[];
  /** Builds the portable dump for `sessionId`. */
  prepare(sessionId: string): Promise<MayResumePayload>;
  /** Terminates the worker — the loaded copy is dropped with it. */
  dispose(): void;
}

/**
 * One worker's message channel: `ask` sends a request and resolves on
 * its matching reply kind; `dispose`/`abort` terminate the worker and
 * reject every outstanding call — nothing posts after disposal.
 */
interface MayResumeChannel {
  readonly alive: boolean;
  ask<T extends MayResumeReply["kind"]>(
    request: MayResumeRequest,
    kind: T,
  ): Promise<Extract<MayResumeReply, { kind: T }>>;
  nextGeneration(): number;
  dispose(error?: Error): void;
}

function openChannel(signal: AbortSignal): MayResumeChannel {
  const state = { alive: !signal.aborted };
  const worker = state.alive
    ? new Worker(new URL("./mayResume.worker.ts", import.meta.url), {
        type: "module",
      })
    : null;
  const waiters = new Map<
    number,
    {
      resolve: (reply: MayResumeReply) => void;
      reject: (error: Error) => void;
    }
  >();
  let generation = 0;

  function failAll(error: Error): void {
    for (const waiter of waiters.values()) {
      waiter.reject(error);
    }
    waiters.clear();
  }

  const channel: MayResumeChannel = {
    get alive() {
      return state.alive;
    },
    nextGeneration() {
      generation += 1;
      return generation;
    },
    ask(request, kind) {
      return new Promise((resolve, reject) => {
        if (!state.alive || worker === null) {
          reject(new Error("the pick was cancelled"));
          return;
        }
        waiters.set(request.generation, {
          resolve: (reply) => {
            if (reply.kind === "error") {
              reject(new Error(reply.error));
            } else if (reply.kind === kind) {
              resolve(reply as Parameters<typeof resolve>[0]);
            } else {
              reject(new Error("an unexpected reply arrived"));
            }
          },
          reject,
        });
        worker.postMessage(request);
      });
    },
    dispose(error = new Error("the store was closed")) {
      if (!state.alive) {
        return;
      }
      state.alive = false;
      worker?.terminate();
      failAll(error);
    },
  };

  if (worker !== null) {
    worker.onmessage = (event: MessageEvent<MayResumeReply>) => {
      const reply = event.data;
      const waiter = waiters.get(reply.generation);
      waiters.delete(reply.generation);
      waiter?.resolve(reply);
    };
    worker.onerror = () =>
      channel.dispose(new Error("the history db could not be read"));
    signal.addEventListener(
      "abort",
      () => channel.dispose(new Error("the pick was cancelled")),
      { once: true },
    );
  }

  return channel;
}

/**
 * Opens `selection` in a fresh module worker and lists its sessions —
 * the one network-free step before any session can be resumed. `signal`
 * aborts the load and every outstanding `prepare`, and terminates the
 * worker — nothing it owns survives cancellation.
 */
export async function openMayResume(
  selection: MayResumeSelection,
  signal: AbortSignal,
): Promise<MayResumeStore> {
  const channel = openChannel(signal);
  const generation = channel.nextGeneration();
  const ready = await channel.ask<"sessions">(
    {
      kind: "load",
      generation,
      db: selection.db,
      wal: selection.wal,
      files: selection.files,
    },
    "sessions",
  ).catch((error: unknown) => {
    channel.dispose(
      error instanceof Error ? error : new Error("the history db could not be read"),
    );
    throw error;
  });
  let current = generation;
  return {
    sessions: ready.sessions,
    prepare(sessionId) {
      if (!channel.alive) {
        return Promise.reject(new Error("the pick was cancelled"));
      }
      const own = channel.nextGeneration();
      current = own;
      return channel
        .ask<"payload">({ kind: "payload", generation: own, sessionId }, "payload")
        .then((reply) => {
          if (!channel.alive || current !== own) {
            return Promise.reject(new Error("the selection changed under the read"));
          }
          return { sourceId: reply.sourceId, transcript: reply.transcript };
        });
    },
    dispose() {
      channel.dispose();
    },
  };
}

/**
 * Translates a foreign transcript into the portable dump — in a worker,
 * never on the UI thread — and disposes the worker when the answer
 * lands. `signal` cancels the read before it produces anything.
 */
export async function importMayTranscript(
  file: File,
  source: MayImportSource,
  signal: AbortSignal,
): Promise<MayResumePayload> {
  const channel = openChannel(signal);
  const generation = channel.nextGeneration();
  try {
    const reply = await channel.ask<"payload">(
      { kind: "import", generation, source, file },
      "payload",
    );
    return { sourceId: reply.sourceId, transcript: reply.transcript };
  } finally {
    channel.dispose();
  }
}
