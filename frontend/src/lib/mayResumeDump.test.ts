/**
 * The portable dump builder against a real `history.db`: the daemon's
 * own `may_schema.sql` + `machine_change_seed.sql` create the store in
 * memory, and the dump must carry only what `read_checkpoint.py` would
 * print — one session's visible rows, its stored file, never the
 * private or foreign ones.
 */
import { describe, expect, it } from "vitest";
import sqlite3InitModule from "@sqlite.org/sqlite-wasm";
import { File as NodeFile } from "node:buffer";
import { createMayResumeHandler, type MayResumeReply } from "./mayResumeHandler";
import { readBlob } from "./blobs";
import { buildDump, collectablePath, listSessions, openHistory, storedFilePath } from "./mayResumeDump";
import { mkdtempSync, rmSync, readFileSync, existsSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
const sqlite = await sqlite3InitModule();

// The daemon's own schema and machine-change rows — read off disk since
// Vite's fs.allow keeps `?raw` inside frontend/. Vitest's cwd is frontend/.
const testdata = join(process.cwd(), "../daemon/src/harness/may/testdata");
const maySchema = readFileSync(join(testdata, "may_schema.sql"), "utf8");
const machineChange = readFileSync(join(testdata, "machine_change_seed.sql"), "utf8");

/** A scratch db with the daemon's own schema and machine-change rows. */
function scratchDb() {
  const db = new sqlite.oo1.DB(":memory:");
  db.exec(maySchema);
  db.exec(machineChange);
  return db;
}

/** A `files` map with `a.txt` under the unprofiled session path. */
function storedFiles(): Map<string, Blob> {
  return new Map([[storedFilePath(null, "old-session", "a.txt"), new Blob(["stored bytes"])]]);
}

function kinds(text: string): string[] {
  return text
    .trimEnd()
    .split("\n")
    .map((line) => (JSON.parse(line) as { type: string }).type);
}

describe("the portable May dump", () => {
  it("lists only sessions that commit a user prompt", () => {
    const db = scratchDb();
    // `other-session` has messages but no sessions row; an unprompted one
    // is not resumable either.
    db.exec(
      "INSERT INTO sessions (id, message_count, pinned, archived, created_at, updated_at)" +
        " VALUES ('empty-session', 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    );
    expect(listSessions(db).map((session) => session.id)).toEqual(["old-session"]);
    db.close();
  });

  it("carries the visible rows, the watermark and the referenced file only", async () => {
    const db = scratchDb();
    const dump = await buildDump(db, "old-session", storedFiles());
    db.close();
    expect(dump).not.toBeNull();
    const text = dump!;
    const types = kinds(text);
    expect(types[0]).toBe("checkpoint");
    for (const kind of types) {
      expect(["checkpoint", "history", "entry", "message", "flyco_file"]).toContain(kind);
    }
    const roles = text
      .trimEnd()
      .split("\n")
      .map((line) => (JSON.parse(line) as { role?: string }).role)
      .filter((role) => role !== undefined);
    for (const role of roles) {
      expect(["user", "assistant", "tool", "recap", "turn_end"]).toContain(role);
    }
    // The private rows never travel: no askUser card's call, no hidden
    // context, no foreign session's row, no orphaned completion.
    expect(text).not.toContain("hidden_context");
    expect(text).not.toContain("a foreign row");
    expect(text).not.toContain("call-9");
    expect(text).not.toContain("call-2");
    // The prompt's watermark and both visible user rows ride along.
    expect(text).toContain('"transcript_seq":8');
    const fileLines = text.trimEnd().split("\n").filter((line) => line.includes('"flyco_file"'));
    expect(fileLines).toHaveLength(1);
    const file = JSON.parse(fileLines[0]!) as { leaf: string; sha256: string; data: string };
    expect(file.leaf).toBe("a.txt");
    const bytes = Uint8Array.from(atob(file.data), (char) => char.charCodeAt(0));
    expect(new TextDecoder().decode(bytes)).toBe("stored bytes");
    expect(file.sha256).toMatch(/^[0-9a-f]{64}$/);
  });

  it("skips nested ask_user calls, orphans and hidden records", async () => {
    const db = scratchDb();
    // A tool start whose *structured* arguments nest ask_user — caught
    // through JSON.stringify — plus its completion, an orphan end and a
    // hidden-context row; none may leave the dump.
    const nested = JSON.stringify({
      id: "nest-1",
      name: "agent",
      arguments: { steps: [{ tool: "ask_user", q: "private" }] },
      stage: "start",
    });
    const nestedEnd = JSON.stringify({ id: "nest-1", stage: "end", output: "x" });
    const orphan = JSON.stringify({ id: "orphan-1", stage: "end", output: "x" });
    db.exec({
      sql:
        "INSERT INTO messages (session_id, role, content, timestamp, tool_call_id) VALUES" +
        " ('old-session','tool',?,'t','nest-1')," +
        " ('old-session','tool',?,'t','nest-1')," +
        " ('old-session','tool',?,'t','orphan-1')," +
        " ('old-session','hidden_context','secret','t',NULL)",
      bind: [nested, nestedEnd, orphan],
    });
    const dump = await buildDump(db, "old-session", storedFiles());
    db.close();
    const text = dump!;
    expect(text).not.toContain("nest-1");
    expect(text).not.toContain("orphan-1");
    expect(text).not.toContain("secret");
    expect(text).not.toContain("hidden_context");
  });

  it("reads only the stored leaves a user attachment references", async () => {
    const db = scratchDb();
    const read: string[] = [];
    const files = new Map<string, Blob>([
      [storedFilePath(null, "old-session", "a.txt"), new Blob(["stored bytes"])],
      // A sibling the dump never references — reading it would fail the
      // spy the moment it happened.
      [storedFilePath(null, "old-session", "unrelated.txt"), new Blob(["never"] )],
    ]);
    const spy = new Proxy(files.get(storedFilePath(null, "old-session", "unrelated.txt"))!, {
      get(target, prop, receiver) {
        if (prop === "arrayBuffer" || prop === "stream" || prop === "text") {
          read.push("unrelated.txt");
        }
        return Reflect.get(target, prop, receiver);
      },
    });
    files.set(storedFilePath(null, "old-session", "unrelated.txt"), spy);
    const dump = await buildDump(db, "old-session", files);
    db.close();
    expect(dump).not.toBeNull();
    expect(read).toEqual([]);
  });

  it("refuses an oversized referenced file before reading it", async () => {
    const db = scratchDb();
    const huge = new Blob([]);
    Object.defineProperty(huge, "size", { value: 2 * 1024 * 1024 });
    const files = new Map([[storedFilePath(null, "old-session", "a.txt"), huge]]);
    await expect(buildDump(db, "old-session", files)).rejects.toThrow(/upload limit/);
    db.close();
  });

  it("refuses a non-blob checkpoint or entry row", async () => {
    const db = scratchDb();
    db.exec(
      "UPDATE session_context_snapshots SET checkpoint_blob = CAST('text' AS TEXT)" +
        " WHERE session_id = 'old-session'",
    );
    await expect(buildDump(db, "old-session", storedFiles())).rejects.toThrow(
      /checkpoint.*no bytes/,
    );
    db.close();
  });

  it("refuses a missing stored file, a bad name and a foreign session", async () => {
    const db = scratchDb();
    await expect(
      buildDump(db, "old-session", new Map<string, Blob>()),
    ).rejects.toThrow(/choose the May folder/);
    await expect(buildDump(db, "a/b", storedFiles())).rejects.toThrow(/not resumable/);
    await expect(buildDump(db, "never-heard", storedFiles())).resolves.toBeNull();
    db.close();
  });

  it("keeps `collectablePath` to the exact stored shapes", () => {
    for (const ok of [
      "history.db",
      "history.db-wal",
      "sessions/word/files/a.txt",
      "profiles/p1/sessions/word/files/a.txt",
    ]) {
      expect(collectablePath(ok), ok).toBe(true);
    }
    for (const bad of [
      "sessions/word/files",
      "sessions/word/other/a.txt",
      "profiles/p1/history.db",
      "config.json",
      "sessions//files/a.txt",
      "backup/history.db",
    ]) {
      expect(collectablePath(bad), bad).toBe(false);
    }
  });

  it("lists, prepares and restores through the real handler", async () => {
    // The exact worker transport — createMayResumeHandler with a fake
    // post callback — over a real history.db file.
    const src = scratchDb();
    const pointer = src.pointer;
    if (pointer === undefined) {
      throw new Error("the scratch db has no pointer");
    }
    const dbBytes = new Uint8Array(sqlite.capi.sqlite3_js_db_export(pointer));
    src.close();
    const replies: MayResumeReply[] = [];
    const handle = createMayResumeHandler((reply) => replies.push(reply));
    await handle({
      kind: "load",
      generation: 1,
      db: new NodeFile([dbBytes], "history.db") as unknown as File,
      wal: null,
      files: new Map<string, File>([
        // A Blob is enough — the handler's `files` are `Blob` handles.
        [storedFilePath(null, "old-session", "a.txt"), new Blob(["stored bytes"]) as File],
      ]),
    });
    expect(replies[0]?.kind).toBe("sessions");
    const sessions =
      replies[0]?.kind === "sessions" ? replies[0].sessions.map((entry) => entry.id) : [];
    expect(sessions).toEqual(["old-session"]);
    await handle({ kind: "payload", generation: 2, sessionId: "old-session" });
    expect(replies[1]?.kind).toBe("payload");
    if (replies[1]?.kind !== "payload") {
      throw new Error("the payload reply never landed");
    }
    const dump = new TextDecoder().decode(await readBlob(replies[1].transcript));

    // The emitted JSONL restores byte-exact through the daemon's own
    // restore script: a scratch `.may` seeded only with the schema.
    const dir = mkdtempSync(join(tmpdir(), "flyco-restore-"));
    try {
      const destDb = join(dir, "history.db");
      execFileSync("python3", [
        "-c",
        "import sqlite3,sys; " +
          "db=sqlite3.connect(sys.argv[1]); " +
          "db.executescript(open(sys.argv[2]).read()); " +
          // The destination session exists — create_session's own row —
          // the restore only fills its history.
          "db.execute(\"INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at) VALUES ('fresh-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')\"); " +
          "db.commit()",
        destDb,
        join(testdata, "may_schema.sql"),
      ]);
      const scripts = readFileSync(
        join(process.cwd(), "../daemon/src/harness/may/scripts/checkpoint_files.py"),
        "utf8",
      ) + readFileSync(
        join(process.cwd(), "../daemon/src/harness/may/scripts/restore_checkpoint.py"),
        "utf8",
      );
      execFileSync("python3", ["-I", "-c", scripts, destDb, "fresh-session", "1048576"], {
        input: dump,
      });
      const restored = execFileSync("python3", [
        "-c",
        "import sqlite3,sys,json; " +
          "rows=sqlite3.connect(sys.argv[1]).execute(" +
          "'SELECT role,content FROM messages WHERE session_id=? ORDER BY id'," +
          "('fresh-session',)).fetchall(); " +
          "print(json.dumps(rows))",
        destDb,
      ], { encoding: "utf8" }) as string;
      const rows = JSON.parse(restored) as [string, string][];
      expect(rows.length).toBeGreaterThan(0);
      for (const [role] of rows) {
        expect(["user", "assistant", "tool", "recap", "turn_end"]).toContain(role);
      }
      expect(JSON.stringify(rows)).toContain("same words");
      expect(JSON.stringify(rows)).not.toContain("a foreign row");
      expect(JSON.stringify(rows)).not.toContain("call-9");
      expect(readFileSync(join(dir, "sessions/fresh-session/files/a.txt"))).toEqual(
        Buffer.from("stored bytes"),
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("opens a real history.db with its WAL on the in-memory copy", async () => {
    const dir = mkdtempSync(join(tmpdir(), "flyco-mayresume-"));
    const dbPath = join(dir, "history.db");
    try {
      execFileSync("python3", [
        "-c",
        "import sqlite3,sys,os; " +
          "db=sqlite3.connect(sys.argv[1]); " +
          "db.execute('pragma journal_mode=WAL'); " +
          "db.execute('create table t(x)'); " +
          "db.execute('insert into t values (42)'); " +
          "db.commit(); " +
          "os._exit(0)",
        dbPath,
      ]);
      const dbBytes = new Uint8Array(readFileSync(dbPath));
      const walPath = dbPath + "-wal";
      const walBytes = existsSync(walPath) ? new Uint8Array(readFileSync(walPath)) : null;
      // The fixture is only honest when the WAL actually shipped bytes.
      expect(walBytes).not.toBeNull();
      expect(walBytes!.length).toBeGreaterThan(0);
      const db = openHistory(sqlite, dbBytes, walBytes);
      const rows = db.exec("SELECT x FROM t", { rowMode: "object" }) as unknown as { x: number }[];
      expect(rows).toEqual([{ x: 42 }]);
      db.close();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
