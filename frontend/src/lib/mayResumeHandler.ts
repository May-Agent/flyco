/**
 * The worker's message handling, isolated from the `self.onmessage`
 * wiring so tests drive it with a fake `post` — the same code the
 * real worker runs: db + WAL planted on the in-memory filesystem, the
 * session list, and the portable dump for one named session.
 */
import sqlite3InitModule from "@sqlite.org/sqlite-wasm";
import type { Database, Sqlite3Static } from "@sqlite.org/sqlite-wasm";
import {
  MayFileSelectionError,
  buildDump,
  listSessions,
  openHistory,
  type MaySessionSummary,
} from "./mayResumeDump";

export interface MayResumeLoad {
  kind: "load";
  generation: number;
  db: File;
  wal: File | null;
  /** Stored-file handles by their `.may`-relative path — read on demand. */
  files: Map<string, File>;
}

export interface MayResumePayloadRequest {
  kind: "payload";
  generation: number;
  sessionId: string;
}

export type MayResumeRequest = MayResumeLoad | MayResumePayloadRequest;

export type MayResumeReply =
  | { kind: "sessions"; generation: number; sessions: MaySessionSummary[] }
  | { kind: "payload"; generation: number; sourceId: string; transcript: Blob }
  | { kind: "error"; generation: number; error: string };

interface Loaded {
  db: Database;
  files: ReadonlyMap<string, Blob>;
}

/**
 * The handler behind `self.onmessage`: `load` plants the selection and
 * answers the session list; `payload` answers the dump. A failure
 * reports its fixed [`MayFileSelectionError`] message when it is one —
 * any other error becomes a generic one, since a SQLite error can name
 * the user's own files.
 */
export function createMayResumeHandler(
  post: (reply: MayResumeReply) => void,
): (message: MayResumeRequest) => Promise<void> {
  let sqlite: Sqlite3Static | null = null;
  let loaded: Loaded | null = null;

  async function api(): Promise<Sqlite3Static> {
    return (sqlite ??= await sqlite3InitModule());
  }

  async function run(message: MayResumeRequest): Promise<void> {
    if (message.kind === "load") {
      loaded?.db.close();
      const wal = message.wal !== null && message.wal.size > 0 ? message.wal : null;
      const [dbBytes, walBytes] = await Promise.all([
        message.db.arrayBuffer(),
        wal === null ? Promise.resolve(null) : wal.arrayBuffer(),
      ]);
      loaded = {
        db: openHistory(
          await api(),
          new Uint8Array(dbBytes),
          walBytes === null ? null : new Uint8Array(walBytes),
        ),
        files: message.files,
      };
      post({
        kind: "sessions",
        generation: message.generation,
        sessions: listSessions(loaded.db),
      });
      return;
    }
    if (loaded === null) {
      throw new Error("no history db is loaded");
    }
    const dump = await buildDump(loaded.db, message.sessionId, loaded.files);
    if (dump === null) {
      throw new Error("the session is not in this history db");
    }
    post({
      kind: "payload",
      generation: message.generation,
      sourceId: message.sessionId,
      transcript: new Blob([dump], { type: "application/x-ndjson" }),
    });
  }

  return (message) =>
    run(message).catch((error: unknown) => {
      post({
        kind: "error",
        generation: message.generation,
        error:
          error instanceof MayFileSelectionError
            ? error.message
            : "the history db could not be read",
      });
    });
}
