/**
 * The foreign-import translator — real fixtures shared with the Rust
 * port, restored end-to-end through the daemon's own scripts.
 */
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { readBlob } from "./blobs";
import { mayImportId, translate } from "./mayImport";
import { createMayResumeHandler } from "./mayResumeHandler";

// Vitest's cwd is frontend/ — the shared fixtures live beside the daemon.
const TESTDATA = join(process.cwd(), "../daemon/src/harness/may/testdata");
const SCRIPTS = join(process.cwd(), "../daemon/src/harness/may/scripts");

const fixture = (name: string) => readFileSync(join(TESTDATA, name), "utf-8");
const FOREIGN_CODEX = fixture("foreign_codex.jsonl");
const FOREIGN_CLAUDE = fixture("foreign_claude.jsonl");
const EXPECTED_CODEX = fixture("foreign_codex.expected.jsonl");
const EXPECTED_CLAUDE = fixture("foreign_claude.expected.jsonl");

interface DumpLine {
  type: string;
  role?: string;
  content?: string;
  attachments?: string;
  reasoning?: string;
  tool_call_id?: string | null;
}

/** The semantic parse both sides compare against. */
function parseDump(text: string): unknown[] {
  return text
    .trim()
    .split("\n")
    .map((line) => {
      const record = JSON.parse(line) as Record<string, unknown>;
      for (const key of ["content", "attachments", "reasoning"] as const) {
        const raw = record[key];
        if (typeof raw === "string") {
          try {
            record[key] = JSON.parse(raw);
          } catch {
            /* plain text stays */
          }
        }
      }
      const content = record["content"] as Record<string, unknown> | undefined;
      if (typeof content?.["arguments"] === "string") {
        try {
          content["arguments"] = JSON.parse(content["arguments"]);
        } catch {
          /* plain text stays */
        }
      }
      const reasoning = record["reasoning"];
      if (Array.isArray(reasoning)) {
        for (const state of reasoning) {
          const payload = (state as Record<string, unknown>)["payload"];
          if (typeof payload === "string") {
            try {
              (state as Record<string, unknown>)["payload"] = JSON.parse(payload);
            } catch {
              /* plain text stays */
            }
          }
        }
      }
      return record;
    });
}

async function dumpOf(source: "codex" | "claude", input: string): Promise<unknown[]> {
  const blob = await translate(source, input);
  return parseDump(new TextDecoder().decode(await readBlob(blob)));
}

describe("mayImport translate", () => {
  it("codex fixture matches the expected dump semantically", async () => {
    const actual = await dumpOf("codex", FOREIGN_CODEX);
    expect(actual).toEqual(parseDump(EXPECTED_CODEX));
  });

  it("claude fixture matches the expected dump semantically", async () => {
    const actual = await dumpOf("claude", FOREIGN_CLAUDE);
    expect(actual).toEqual(parseDump(EXPECTED_CLAUDE));
  });

  it("the codex dump carries no foreign metadata or private rows", async () => {
    const lines = (await dumpOf("codex", FOREIGN_CODEX)) as DumpLine[];
    const text = JSON.stringify(lines);
    for (const secret of [
      "abc-123",
      "private?",
      "the private answer",
      "/tmp/project",
      "dropped by compaction",
      "secret developer instructions",
      "private env",
      "never shown",
      "an echo the response_item",
    ]) {
      expect(text).not.toContain(secret);
    }
    const roles = lines.map((l) => l.role);
    expect(roles).toEqual([
      undefined, // header
      "assistant",
      "user",
      "assistant",
      "tool",
      "tool",
      "tool",
      "tool",
      "assistant",
      "user",
      undefined, // flyco_file
    ]);
    const calls = lines
      .filter((l) => l.role === "tool")
      .map((l) => ((l.content ?? {}) as unknown as Record<string, unknown>)["id"]);
    expect(calls).toEqual(["call_1", "call_1", "call_2", "call_2"]);
  });

  it("the claude dump keeps only the live branch", async () => {
    const lines = (await dumpOf("claude", FOREIGN_CLAUDE)) as DumpLine[];
    const text = JSON.stringify(lines);
    for (const secret of [
      "abandoned branch prompt",
      "a task sidechain entry",
      "the private answer",
      "tu_orphan",
      "bookkeeping",
      "sess-1",
    ]) {
      expect(text).not.toContain(secret);
    }
    const users = lines.filter((l) => l.role === "user").map((l) => l.content);
    expect(users).toEqual(["first prompt", "second prompt"]);
  });

  it.each([
    ["malformed line", '{"type":"x\n', "did not parse"],
    ["agent only", '{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"x"}]}}', "no conversation"],
    ["mixed sessions", '{"type":"session_meta","payload":{"id":"one"}}\n{"type":"session_meta","payload":{"id":"two"}}', "more than one session"],
    ["a remote image", '{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"},{"type":"input_image","image_url":"https://x/y.png"}]}}', "not a data URL"],
    ["a claude transcript", FOREIGN_CLAUDE, "no conversation"],
    ["an empty file", "", "no conversation"],
  ])("codex refuses %s", async (_label, input, reason) => {
    await expect(translate("codex", input as string)).rejects.toThrow(reason);
  });

  it.each([
    ["torn parent", '{"uuid":"a","parentUuid":"missing","type":"user","message":{"role":"user","content":"hi"}}', "parent chain is broken"],
    ["a cycle", '{"uuid":"a","parentUuid":"b","type":"user","message":{"role":"user","content":"x"}}\n{"uuid":"b","parentUuid":"a","type":"assistant","message":{"role":"assistant","content":[]}}', "loops"],
    ["duplicate uuids", '{"uuid":"a","type":"user","message":{"role":"user","content":"x"}}\n{"uuid":"a","type":"user","message":{"role":"user","content":"y"}}', "repeats a record uuid"],
    ["mixed sessions", '{"uuid":"a","sessionId":"one","type":"user","message":{"role":"user","content":"x"}}\n{"uuid":"b","sessionId":"two","parentUuid":"a","type":"assistant","message":{"role":"assistant","content":[]}}', "more than one session"],
    ["agent only", '{"uuid":"a","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"x"}]}}', "no conversation"],
  ])("claude refuses %s", async (_label, input, reason) => {
    await expect(translate("claude", input as string)).rejects.toThrow(reason);
  });
});

describe("mayImport ordering", () => {
  const shape = (dump: unknown[]): string[] =>
    (dump as DumpLine[]).map((l) => {
      const role = l.role ?? "-";
      const stage =
        typeof l.content === "object" && l.content !== null
          ? `${(l.content as Record<string, unknown>)["stage"] ?? ""}${(l.content as Record<string, unknown>)["id"] ?? ""}`
          : "";
      return `${role}:${stage}`;
    });

  it("codex pairs out-of-order results with their own calls", async () => {
    const input = [
      '{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]}}',
      '{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"a","arguments":"{\\"cmd\\":\\"one\\"}"}}',
      '{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"b","arguments":"{\\"cmd\\":\\"two\\"}"}}',
      '{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c","arguments":"{\\"cmd\\":\\"three\\"}"}}',
      '{"type":"response_item","payload":{"type":"function_call_output","call_id":"b","output":"bee"}}',
      '{"type":"response_item","payload":{"type":"function_call_output","call_id":"a","output":"ay"}}',
      '{"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"cee"}}',
      // A second missing call seals as missing behind its own start.
      '{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"d","arguments":"{}"}}',
      '{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"e","arguments":"{}"}}',
      '{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}}',
    ].join("\n");
    const dump = await dumpOf("codex", input);
    expect(shape(dump)).toEqual([
      "-:",
      "user:",
      "tool:starta",
      "tool:enda",
      "tool:startb",
      "tool:endb",
      "tool:startc",
      "tool:endc",
      "tool:startd",
      "tool:endd",
      "tool:starte",
      "tool:ende",
      "user:",
    ]);
  });

  it("refuses duplicate, empty, late results and ignores orphans", async () => {
    const user =
      '{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}';
    const call = (id: string) =>
      `{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"${id}","arguments":"{}"}}`;
    const out = (id: string) =>
      `{"type":"response_item","payload":{"type":"function_call_output","call_id":"${id}","output":"x"}}`;

    await expect(
      translate("codex", [user, call("a"), call("a")].join("\n")),
    ).rejects.toThrow("repeats a call id");
    await expect(
      translate(
        "codex",
        [user, call("a"), out("a"), out("a")].join("\n"),
      ),
    ).rejects.toThrow("repeats a tool result");
    const prompt2 =
      '{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"two"}]}}';
    await expect(
      translate("codex", [user, call("a"), prompt2, out("a")].join("\n")),
    ).rejects.toThrow("after the next prompt");
    // An orphan output is dropped, never counted toward a later call.
    const dump = await dumpOf(
      "codex",
      [user, call("a"), out("orphan")].join("\n"),
    );
    expect(JSON.stringify(dump)).not.toContain("orphan");
  });

  it("a foreign output that is not a block list still serializes", async () => {
    const input = [
      '{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}',
      '{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"a","arguments":"{}"}}',
      '{"type":"response_item","payload":{"type":"function_call_output","call_id":"a","output":{"answer":42}}}',
    ].join("\n");
    const dump = (await dumpOf("codex", input)) as DumpLine[];
    const end = dump.find((l) => {
      const c = l.content as Record<string, unknown> | undefined;
      return c?.["stage"] === "end";
    });
    const result = (end?.content as unknown as Record<string, unknown>)["result"] as Record<string, unknown>;
    expect(result["text"]).toBe('{"answer":42}');
  });
});

describe("claude tool mapping", () => {
  const callOf = async (name: string, input: unknown) => {
    // claudeCall is module-private — drive it through a real record.
    const lines = [
      '{"uuid":"u1","type":"user","message":{"role":"user","content":"go"}}',
      `{"uuid":"a1","parentUuid":"u1","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"${name}","input":${JSON.stringify(input)}}]}}`,
    ].join("\n");
    const dump = (await dumpOf("claude", lines)) as DumpLine[];
    const start = dump.find((l) => {
      const c = l.content as unknown as Record<string, unknown>;
      return c?.["stage"] === "start";
    });
    const content = start?.content as unknown as Record<string, unknown>;
    // parseDump already un-nests content/arguments.
    return content["arguments"] as unknown as {
      description: string;
      script: string;
    };
  };

  it("maps each foreign tool to its pinned script", async () => {
    expect(
      await callOf("Bash", { command: "ls -la", description: "list files" }),
    ).toEqual({ description: "list files", script: "ls -la", timeout: 600 });
    expect((await callOf("Bash", { command: "pwd" })).description).toBe(
      "shell command",
    );

    expect(
      await callOf("Read", { file_path: "/tmp/a.txt", offset: 10, limit: 5 }),
    ).toEqual({
      description: "read /tmp/a.txt",
      script: "sed -n '11,15p' '/tmp/a.txt'",
      timeout: 600,
    });
    // A limit without an offset is not a range.
    expect(
      (await callOf("Read", { file_path: "/tmp/a.txt", limit: 5 })).script,
    ).toBe("cat -n '/tmp/a.txt'");

    const write = await callOf("Write", {
      file_path: "/tmp/b.txt",
      content: "body",
    });
    expect(write.description).toBe("write /tmp/b.txt");
    expect(write.script).toContain("<<'MAY_IMPORT_EOF'");
    expect(write.script).toContain("\nbody\n");

    const edit = await callOf("MultiEdit", {
      file_path: "/tmp/c.txt",
      edits: [
        { old_string: "a", new_string: "b" },
        { old_string: "c", new_string: "d", replace_all: true },
      ],
    });
    expect(edit.description).toBe("edit /tmp/c.txt");
    expect(edit.script).toContain('s = s.replace("a", "b", 1)');
    expect(edit.script).toContain('s = s.replace("c", "d", -1)');

    expect(
      await callOf("Grep", {
        pattern: "needle",
        glob: "*.rs",
        "-i": true,
        path: "src",
      }),
    ).toEqual({
      description: "grep needle",
      script: "rg --line-number 'needle' --glob '*.rs' -i 'src'",
      timeout: 600,
    });

    expect(await callOf("Glob", { pattern: "*.toml", path: "crates" })).toEqual({
      description: "glob *.toml",
      script: "rg --files 'crates' --glob '*.toml'",
      timeout: 600,
    });

    expect(await callOf("WebFetch", { url: "https://x.test/y" })).toEqual({
      description: "webfetch",
      script: "webfetch 'https://x.test/y'",
      timeout: 600,
    });

    const unknown = await callOf("Task", { prompt: "find things" });
    expect(unknown.description).toBe("Task (imported, not re-runnable)");
    expect(unknown.script.startsWith("# Task")).toBe(true);
  });
});

describe("mayResume worker import", () => {
  it("translates a file in the handler — no db needed", async () => {
    const replies: unknown[] = [];
    const handle = createMayResumeHandler((reply) => replies.push(reply));
    const file = new File([FOREIGN_CLAUDE], "rollout.jsonl");
    await handle({
      kind: "import",
      generation: 1,
      source: "claude",
      file,
    });
    expect(replies).toHaveLength(1);
    const reply = replies[0] as {
      kind: string;
      generation: number;
      sourceId: string;
      transcript: Blob;
    };
    expect(reply.kind).toBe("payload");
    expect(reply.generation).toBe(1);
    expect(reply.sourceId).toBe(mayImportId("claude"));
    expect(
      parseDump(new TextDecoder().decode(await readBlob(reply.transcript))),
    ).toEqual(parseDump(EXPECTED_CLAUDE));
  });

  it("non-UTF-8 bytes refuse as a selection error", async () => {
    const replies: unknown[] = [];
    const handle = createMayResumeHandler((reply) => replies.push(reply));
    const bad = new File([new Uint8Array([0xff, 0xfe, 0x21])], "rollout.jsonl");
    await handle({ kind: "import", generation: 2, source: "codex", file: bad });
    const reply = replies[0] as { kind: string; error: string };
    expect(reply.kind).toBe("error");
    // UTF-8 decode failure is a content error — a selection message, not
    // the generic db failure.
    expect(reply.error).not.toBe("the history db could not be read");
  });
});

describe("a foreign dump restores through the daemon's scripts", () => {
  // `checkpoint_files.py` + `restore_checkpoint.py` plant the dump into
  // a seeded db; `read_checkpoint.py` reads the same session back out —
  // the restored messages and file bytes are the imported conversation.
  for (const [source, foreign] of [
    ["codex", FOREIGN_CODEX],
    ["claude", FOREIGN_CLAUDE],
  ] as const) {
    it(`${source}: translate -> restore -> read_checkpoint`, async () => {
      const scratch = mkdtempSync(join(tmpdir(), `flyco-import-${source}-`));
      try {
        const db = join(scratch, "history.db");
        execFileSync("python3", [
          "-I",
          "-c",
          "import sqlite3,sys\nc=sqlite3.connect(sys.argv[1])\nc.executescript(open(sys.argv[2]).read())\nc.execute(\"INSERT INTO sessions (id,title,model,message_count,pinned,archived,created_at,updated_at) VALUES ('fresh-import','imported','m',0,0,0,'now','now')\")\nc.commit()\nc.close()",
          db,
          join(TESTDATA, "may_schema.sql"),
        ]);
        // The translated dump — never a raw foreign line — is the input.
        const dump = Buffer.from(
          new Uint8Array(
            await readBlob(await translate(source, foreign)),
          ),
        );
        const checkpoint = readFileSync(join(SCRIPTS, "checkpoint_files.py"), "utf-8");
        const restore = readFileSync(join(SCRIPTS, "restore_checkpoint.py"), "utf-8");
        execFileSync(
          "python3",
          ["-I", "-c", checkpoint + "\n" + restore, db, "fresh-import", "1048576"],
          { input: dump },
        );
        // Read the session back through the same script the native
        // resume uses, and compare against the translated dump.
        const read = readFileSync(join(SCRIPTS, "read_checkpoint.py"), "utf-8");
        const back = execFileSync(
          "python3",
          [
            "-I",
            "-c",
            checkpoint + "\n" + read,
            db,
            "fresh-import",
            "1048576",
          ],
        ).toString();
        const restored = back
          .trim()
          .split("\n")
          .map((line) => JSON.parse(line) as Record<string, unknown>);
        const back_lines = parseDump(back) as DumpLine[];
        const stages = back_lines
          .filter((l) => l.role === "tool")
          .map((l) => {
            const c = l.content as unknown as Record<string, unknown>;
            return `${c["stage"]}:${c["id"]}`;
          });
        expect(stages).toEqual(
          source === "codex"
            ? ["start:call_1", "end:call_1", "start:call_2", "end:call_2"]
            : ["start:tu_1", "end:tu_1", "start:tu_2", "end:tu_2"],
        );
        // The missing result carries the explicit error through restore.
        const ends = restored.filter(
          (r) => (r as Record<string, unknown>)["role"] === "tool",
        );
        if (source === "codex") {
          expect(JSON.stringify(ends)).toContain(
            "[tool result missing in transcript]",
          );
        }
        // Only visible rows restored; no foreign/session metadata.
        expect(JSON.stringify(restored)).not.toContain("abc-123");
        expect(JSON.stringify(restored)).not.toContain("sess-1");
        // The imported image's stored bytes are exact.
        const leaf = restored.find(
          (r) => (r as Record<string, unknown>)["type"] === "flyco_file",
        );
        expect(leaf).toBeTruthy();
        const file = join(
          scratch,
          "sessions",
          "fresh-import",
          "files",
          "imported-image-0",
        );
        expect(readFileSync(file)).toEqual(
          Buffer.from("iVBORw0KGgo=", "base64"),
        );
      } finally {
        rmSync(scratch, { recursive: true, force: true });
      }
    });
  }
});
