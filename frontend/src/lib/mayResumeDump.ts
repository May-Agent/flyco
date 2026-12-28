/**
 * The portable May session dump — the same JSONL `read_checkpoint.py`
 * emits for `flycod`, built in the browser off an in-memory copy of a
 * local `history.db`.
 *
 * One `BEGIN` read transaction, the same queries, column sets and
 * filtering rules the daemon's script runs: session-scoped rows only,
 * `hidden_context`, `ask_user` calls and orphaned tool completions never
 * leave the device, and only stored files a committed user attachment
 * names travel as `flyco_file` records. Nothing else on the user's
 * filesystem is ever opened — the stored leaves arrive as a map the
 * picker built from the exact paths it was given.
 */
import type { Database, Sqlite3Static } from "@sqlite.org/sqlite-wasm";
import { readBlob, sha256Hex } from "./blobs";

/** The wire ceiling on one stored file — the May command frame's own. */
export const MAY_UPLOAD_BYTES_MAX = 1024 * 1024;

/**
 * A selection-shaped failure — safe to show verbatim; every other dump
 * error is collapsed to the generic db message by the worker.
 */
export class MayFileSelectionError extends Error {}

/** One session the local history db knows, as the picker lists it. */
export interface MaySessionSummary {
  id: string;
  title: string;
  archived: boolean;
}

/** A May session id is a word name — the shape `check_handoff_source` requires. */
function validSourceName(id: string): boolean {
  return /^[A-Za-z0-9_-]+$/.test(id);
}

type Row = Record<string, string | number | bigint | Uint8Array | null>;

function rows(db: Database, sql: string, bind: readonly (string | number)[]): Row[] {
  return db.exec(sql, { bind: [...bind], rowMode: "object" }) as unknown as Row[];
}

function text(value: Row[string] | undefined): string | null {
  return typeof value === "string" ? value : null;
}

/** A stored binary — a row that did not hold bytes is refused, never faked. */
function blobOf(value: Row[string] | undefined, field: string): Uint8Array {
  if (!(value instanceof Uint8Array)) {
    throw new Error(`a ${field} row held no bytes`);
  }
  return value;
}

// --- stored-file rules (checkpoint_files.py) -------------------------------

const ATTACHMENT_KINDS = new Set([
  "image",
  "file",
  "text",
  "document",
  "pdf",
  "audio",
  "video",
]);

// Encoded traversal, separators and the double-encoded percent — a raw
// percent is a legitimate name (`100%.txt`), an encoded one is not.
const ENCODED_ESCAPE = /%(?:2f|5c|2e|00|25)/i;

function unsafeComponent(name: unknown): boolean {
  if (typeof name !== "string" || name === "" || name === "." || name === "..") {
    return true;
  }
  if (
    name.includes("/") ||
    name.includes("\\") ||
    name.includes("?") ||
    name.includes("#") ||
    ENCODED_ESCAPE.test(name)
  ) {
    return true;
  }
  for (const char of name) {
    const code = char.codePointAt(0) ?? 0;
    if (code < 0x20 || code === 0x7f) {
      return true;
    }
  }
  return false;
}

/**
 * The stored-file leaves one message row's `attachments` names — inline
 * text mentions carry no url and never touch the filesystem. A malformed
 * record, an unknown kind, or a url that is not exactly this session's
 * own served path is an error, never a guess.
 */
function attachmentLeaves(raw: string | null, sessionId: string): string[] {
  if (raw === null) {
    return [];
  }
  let items: unknown;
  try {
    items = JSON.parse(raw);
  } catch {
    throw new Error("a message record's attachments did not parse");
  }
  if (!Array.isArray(items)) {
    throw new Error("a message record's attachments is not a list");
  }
  const prefix = `/api/sessions/${sessionId}/files/`;
  const leaves: string[] = [];
  for (const item of items) {
    if (typeof item !== "object" || item === null || Array.isArray(item)) {
      throw new Error("an attachment record is not an object");
    }
    const record = item as Record<string, unknown>;
    const kind = record["type"];
    if (typeof kind !== "string" || !ATTACHMENT_KINDS.has(kind)) {
      throw new Error("an attachment record's type is unknown");
    }
    for (const key of ["id", "name"] as const) {
      if (typeof record[key] !== "string" || record[key] === "") {
        throw new Error("an attachment record has no id or name");
      }
    }
    if (record["textContent"] !== undefined && record["textContent"] !== null) {
      if (typeof record["textContent"] !== "string") {
        throw new Error("an attachment's textContent is not a string");
      }
    }
    const url = record["url"];
    if (typeof url !== "string") {
      throw new Error("an attachment's url is not a string");
    }
    if (url === "") {
      // An inline mention is `text` with string textContent — any other
      // shape is not a mention.
      if (kind === "text" && typeof record["textContent"] === "string") {
        continue;
      }
      throw new Error("an attachment's url is missing");
    }
    if (!url.startsWith(prefix)) {
      throw new Error("an attachment's url is not the session's own");
    }
    const leaf = url.slice(prefix.length);
    if (unsafeComponent(leaf)) {
      throw new Error("an attachment's leaf is unsafe");
    }
    leaves.push(leaf);
  }
  return leaves;
}

/**
 * The path the picker was allowed to collect for `leaf` — the only two
 * shapes a stored file can legitimately live at.
 */
export function storedFilePath(
  profileId: string | null,
  sessionId: string,
  leaf: string,
): string {
  if (unsafeComponent(sessionId) || unsafeComponent(leaf)) {
    throw new Error("an unsafe path component was refused");
  }
  if (profileId !== null) {
    if (unsafeComponent(profileId)) {
      throw new Error("the session's profile id is unsafe");
    }
    return `profiles/${profileId}/sessions/${sessionId}/files/${leaf}`;
  }
  return `sessions/${sessionId}/files/${leaf}`;
}

/**
 * `true` when `path` — relative to the picked `.may` folder — names a
 * file the dump may ever touch. Anything else is never opened.
 */
export function collectablePath(path: string): boolean {
  if (path === "history.db" || path === "history.db-wal") {
    return true;
  }
  const parts = path.split("/");
  // `sessions/<id>/files/<leaf>` or `profiles/<pid>/sessions/<id>/files/<leaf>`
  // — exact shapes only, no suffix or prefix guessing.
  if (parts.length === 4) {
    return parts[0] === "sessions" && parts[2] === "files" && parts.every((p) => p !== "");
  }
  if (parts.length === 6) {
    return (
      parts[0] === "profiles" &&
      parts[2] === "sessions" &&
      parts[4] === "files" &&
      parts.every((p) => p !== "")
    );
  }
  return false;
}

// --- base64 + sha256 -------------------------------------------------------

function base64Encode(bytes: Uint8Array): string {
  let out = "";
  const chunk = 0x8000;
  for (let at = 0; at < bytes.length; at += chunk) {
    out += String.fromCharCode(...bytes.subarray(at, at + chunk));
  }
  return btoa(out);
}

// --- the dump --------------------------------------------------------------

/**
 * Opens the in-memory `history.db` the caller planted, under the exact
 * pragmas the read side runs, and lists the sessions a user prompt
 * commits. The handle is the caller's to close.
 */
export function openHistory(
  sqlite: Sqlite3Static,
  dbBytes: Uint8Array,
  walBytes: Uint8Array | null,
): Database {
  sqlite.capi.sqlite3_js_posix_create_file("/history.db", dbBytes);
  if (walBytes !== null) {
    sqlite.capi.sqlite3_js_posix_create_file("/history.db-wal", walBytes);
  }
  const db = new sqlite.oo1.DB("/history.db", "w");
  db.exec(
    "PRAGMA locking_mode=EXCLUSIVE; PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN",
  );
  return db;
}

/** The picker's session list — id/title/archived only, no content. */
export function listSessions(db: Database): MaySessionSummary[] {
  const found = rows(
    db,
    "SELECT s.id, s.title, s.archived, s.updated_at FROM sessions s" +
      " WHERE EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id AND m.role = 'user')" +
      " ORDER BY s.updated_at DESC",
    [],
  );
  return found.map((row) => {
    const id = String(row["id"] ?? "");
    const title = text(row["title"]);
    return {
      id,
      title: title === null || title.trim() === "" ? id : title.trim().split("\n")[0] ?? id,
      archived: row["archived"] === 1,
    };
  });
}

/**
 * The portable JSONL dump for `sessionId` — one header line, every
 * transcript entry, the visible messages, and one `flyco_file` per
 * stored leaf those messages reference, exactly `read_checkpoint.py`'s
 * order and shape.
 *
 * `files` is a read-only map of the stored handles the picker was
 * handed — only the paths a committed user attachment references are
 * opened; a referenced leaf absent from it is an error, never a skip.
 *
 * @returns `null` when the db never heard of the session.
 */
export async function buildDump(
  db: Database,
  sessionId: string,
  files: ReadonlyMap<string, Blob>,
): Promise<string | null> {
  if (!validSourceName(sessionId)) {
    throw new Error("the session's name is not resumable");
  }
  const bind = [sessionId];
  const lines: string[] = [];
  const snap = rows(
    db,
    "SELECT checkpoint_blob, applied_seq, updated_at, format_version" +
      " FROM session_context_snapshots WHERE session_id = ?",
    bind,
  )[0];
  const meta = rows(
    db,
    "SELECT updated_at, archived, profile_id FROM sessions WHERE id = ?",
    bind,
  )[0];
  if (meta === undefined) {
    return null;
  }
  const profileId = text(meta["profile_id"]);
  const archived = meta["archived"] === 1;
  let header: Record<string, unknown>;
  if (snap !== undefined) {
    header = {
      type: "checkpoint",
      checkpoint_blob: base64Encode(blobOf(snap["checkpoint_blob"], "checkpoint")),

      applied_seq: snap["applied_seq"],
      updated_at: snap["updated_at"],
      format_version: snap["format_version"],
      archived,
    };
  } else {
    header = {
      type: "history",
      applied_seq: -1,
      updated_at: meta["updated_at"],
      archived,
    };
  }
  header["source_session"] = sessionId;
  const alert = rows(
    db,
    "SELECT created_at FROM session_rewind_alerts WHERE session_id = ?",
    bind,
  )[0];
  if (alert !== undefined) {
    header["rewind_alert"] = alert["created_at"];
  }
  lines.push(JSON.stringify(header));

  for (const entry of rows(
    db,
    "SELECT seq, message_blob, committed_at FROM session_transcript_entries" +
      " WHERE session_id = ? ORDER BY seq",
    bind,
  )) {
    lines.push(
      JSON.stringify({
        type: "entry",
        seq: entry["seq"],
        message_blob: base64Encode(blobOf(entry["message_blob"], "entry")),
        committed_at: entry["committed_at"],
      }),
    );
  }

  // Private ask_user tool calls never leave the device — neither the
  // call nor its completion.
  const excluded = new Set<string>();
  for (const card of rows(
    db,
    "SELECT call_id FROM message_tool_cards WHERE session_id = ?" +
      " AND json_extract(card, '$.kind') IN ('askUser', 'ask_user')",
    bind,
  )) {
    const callId = text(card["call_id"]);
    if (callId !== null) {
      excluded.add(callId);
    }
  }

  const started = new Set<string>();
  const userLeaves = new Set<string>();
  const messages = rows(
    db,
    "SELECT m.role, m.content, m.timestamp, m.tool_call_id," +
      " m.provider_id, m.prompt_tokens, m.completion_tokens," +
      " m.total_tokens, m.cache_read_tokens, m.cache_write_tokens," +
      " m.context_window, m.elapsed_ms, m.attachments, m.reasoning," +
      " m.tool_calls, m.translation, m.thinking, w.transcript_seq" +
      " FROM messages m" +
      " LEFT JOIN session_prompt_watermarks w" +
      " ON w.session_id = m.session_id AND w.message_id = m.id" +
      " WHERE m.session_id = ?" +
      " AND m.role IN ('user', 'assistant', 'tool', 'recap', 'turn_end')" +
      " ORDER BY m.id",
    bind,
  );
  for (const message of messages) {
    const role = message["role"];
    const content = message["content"];
    const toolCallId = text(message["tool_call_id"]);
    if (role === "tool") {
      let record: unknown;
      try {
        record = JSON.parse(typeof content === "string" ? content : "");
      } catch {
        // An unreadable tool payload never leaves the device.
        continue;
      }
      if (typeof record !== "object" || record === null || Array.isArray(record)) {
        continue;
      }
      const parsed = record as Record<string, unknown>;
      const rawId = parsed["id"];
      const call = typeof rawId === "string" && rawId !== "" ? rawId : toolCallId;
      if (
        (call !== null && excluded.has(call)) ||
        (toolCallId !== null && excluded.has(toolCallId))
      ) {
        continue;
      }
      const name = typeof parsed["name"] === "string" ? parsed["name"] : "";
      // `arguments` is structured — stringify so a nested ask_user call
      // is caught wherever the tool argument sits.
      const argumentsText = JSON.stringify(parsed["arguments"] ?? "");
      if (name === "ask_user" || argumentsText.includes("ask_user")) {
        if (call !== null) {
          excluded.add(call);
        }
        if (toolCallId !== null) {
          excluded.add(toolCallId);
        }
        continue;
      }
      const stage = parsed["stage"];
      if (stage === "start") {
        if (call !== null) {
          started.add(call);
        }
        if (toolCallId !== null) {
          started.add(toolCallId);
        }
      } else if (
        (stage === "end" || stage === "stopped") &&
        ((call !== null && started.has(call)) || (toolCallId !== null && started.has(toolCallId)))
      ) {
        // A completion rides only behind its start.
      } else {
        continue;
      }
    }
    const attachments = text(message["attachments"]);
    if (role === "user") {
      for (const leaf of attachmentLeaves(attachments, sessionId)) {
        userLeaves.add(leaf);
      }
    }
    lines.push(
      JSON.stringify({
        type: "message",
        role,
        content,
        timestamp: message["timestamp"],
        tool_call_id: message["tool_call_id"],
        provider_id: message["provider_id"],
        prompt_tokens: message["prompt_tokens"],
        completion_tokens: message["completion_tokens"],
        total_tokens: message["total_tokens"],
        cache_read_tokens: message["cache_read_tokens"],
        cache_write_tokens: message["cache_write_tokens"],
        context_window: message["context_window"],
        elapsed_ms: message["elapsed_ms"],
        attachments: message["attachments"],
        reasoning: message["reasoning"],
        tool_calls: message["tool_calls"],
        translation: message["translation"],
        thinking: message["thinking"],
        transcript_seq: message["transcript_seq"],
      }),
    );
  }

  // One `flyco_file` per distinct referenced stored leaf, sorted, after
  // every message. A referenced leaf the picker was not handed is an
  // error — a half conversation is never uploaded.
  for (const leaf of [...userLeaves].sort()) {
    const path = storedFilePath(profileId, sessionId, leaf);
    const blob = files.get(path);
    if (blob === undefined) {
      throw new MayFileSelectionError(
        "a referenced attachment file is missing — choose the May folder to include attached files",
      );
    }
    if (blob.size > MAY_UPLOAD_BYTES_MAX) {
      throw new MayFileSelectionError("a stored attachment exceeds the upload limit");
    }
    const data = new Uint8Array(await readBlob(blob));
    lines.push(
      JSON.stringify({
        type: "flyco_file",
        leaf,
        sha256: await sha256Hex(data),
        data: base64Encode(data),
      }),
    );
  }
  return lines.join("\n") + "\n";
}
