/**
 * Foreign agent transcripts (Codex rollouts, Claude Code sessions)
 * translated into May's portable `history` dump — the same JSONL a
 * native checkpoint handoff carries, produced locally before any
 * network activity; the raw foreign transcript never uploads.
 *
 * A faithful port of `src/local_sessions/may_import.rs` — the shared
 * fixtures in `daemon/src/harness/may/testdata/` hold both ports to
 * the same dump, byte-semantic.
 */
import {
  base64Decode,
  base64Encode,
  MAY_TRANSCRIPT_BYTES_MAX,
  MAY_UPLOAD_BYTES_MAX,
  sha256Hex,
} from "./blobs";
import { MayFileSelectionError } from "./mayResumeDump";

/** A foreign transcript source. */
export type MayImportSource = "codex" | "claude";

const SOURCE_IDS: Record<MayImportSource, string> = {
  codex: "import-codex",
  claude: "import-claude",
};

/** The synthetic source-session id — shared by dump and handoff. */
export function mayImportId(source: MayImportSource): string {
  return SOURCE_IDS[source];
}

const PRIVATE_TOOLS = [
  "AskUserQuestion",
  "ask_user",
  "askUser",
  "request_user_input",
];


function isMetaUserText(text: string): boolean {
  const SKIP = [
    "<environment_context",
    "# AGENTS.md instructions",
    "<task-notification",
    "<local-command",
    "<command-name",
    "<command-message",
    "<command-args",
  ];
  return SKIP.some((prefix) => text.startsWith(prefix));
}

function fail(message: string): MayFileSelectionError {
  return new MayFileSelectionError(message);
}

type Json = Record<string, unknown>;

/** The source's human name — diagnostics only, never on the wire. */
function sourceLabel(source: MayImportSource): string {
  return source === "codex" ? "Codex" : "Claude Code";
}

const str = (value: unknown): string | null =>
  typeof value === "string" ? value : null;

/** A record field read as a block list, or empty. */
const arr = (value: unknown): Json[] => (Array.isArray(value) ? (value as Json[]) : []);

/** The portable dump under construction — message lines plus stored leaves. */
class Dump {
  lines: string[] = [];
  files: [leaf: string, bytes: Uint8Array][] = [];
  /** Real user prompts emitted — the dump refuses with none. */
  prompts = 0;
  /** The last emitted record's timestamp feeds `updated_at`. */
  lastTimestamp: string | null = null;

  message(record: Json): void {
    if (typeof record["timestamp"] === "string") {
      this.lastTimestamp = record["timestamp"];
    }
    if (record["role"] === "user") {
      this.prompts += 1;
    }
    this.lines.push(JSON.stringify(record));
  }

  /**
   * A `data:` URL decoded into a `flyco_file` plus the attachment
   * record pointing at it. Anything else — remote, `file:`, a
   * non-image MIME, bad base64, over the 1 MiB file ceiling — is an
   * explicit refusal: an image is imported or refused, never dropped.
   */
  imageAttachment(url: string, source: MayImportSource): Json {
    const rest = url.startsWith("data:") ? url.slice(5) : null;
    const marker = rest === null ? -1 : rest.indexOf(";base64,");
    if (rest === null || marker < 0) {
      throw fail(
        "the transcript's image is not a data URL — remote and file: images are not imported",
      );
    }
    const mime = rest.slice(0, marker);
    const data = rest.slice(marker + ";base64,".length);
    if (!mime.startsWith("image/")) {
      throw fail("the transcript's image is not an image type");
    }
    // The encoded form is bounded before a byte decodes.
    if (data.length > Math.floor(MAY_UPLOAD_BYTES_MAX / 3) * 4 + 4) {
      throw fail("an image attachment exceeds the upload limit");
    }
    if (data === "") {
      throw fail("the transcript's image carries no data");
    }
    const bytes = base64Decode(data);
    if (bytes === null) {
      throw fail("the transcript's image did not decode");
    }
    if (bytes.length > MAY_UPLOAD_BYTES_MAX) {
      throw fail("an image attachment exceeds the upload limit");
    }
    const leaf = `imported-image-${this.files.length}`;
    this.files.push([leaf, bytes]);
    return {
      id: leaf,
      name: leaf,
      type: "image",
      url: `/api/sessions/${mayImportId(source)}/files/${leaf}`,
      textContent: null,
    };
  }

  /** The finished dump: header, message lines in order, stored leaves. */
  async finish(source: MayImportSource): Promise<Blob> {
    const out = [
      JSON.stringify({
        type: "history",
        source_session: mayImportId(source),
        applied_seq: -1,
        updated_at: this.lastTimestamp ?? "1970-01-01T00:00:00Z",
      }),
    ];
    for (const line of this.lines) {
      out.push(line);
    }
    for (const [leaf, bytes] of this.files) {
      out.push(
        JSON.stringify({
          type: "flyco_file",
          leaf,
          sha256: await sha256Hex(bytes),
          data: base64Encode(bytes),
        }),
      );
    }
    return new Blob([out.join("\n") + "\n"]);
  }
}

/**
 * The pairing state between `tool` starts and their results. Every
 * start reserves the slot right behind itself; a result lands there so
 * the pair stays consecutive in call order. A real user prompt seals
 * the open calls — anything answered after it is a late result from a
 * rewound or mixed transcript and refuses, while a call never answered
 * earns the explicit missing-result error.
 */
class Calls {
  /**
   * Live calls: call id → the line index of the missing-result row
   * emitted eagerly behind its start; the real answer replaces it.
   */
  private pending = new Map<string, number>();
  /** Every call id the transcript claimed — repeats refuse. */
  private seen = new Set<string>();
  /** Ids whose results already landed. */
  private closed = new Set<string>();
  /** Ids sealed by a prompt boundary — results arriving later refuse. */
  private sealed = new Set<string>();
  /** Private interaction calls — suppressed, and their outputs too. */
  private suppressed = new Set<string>();

  /** One emitted call's start; empty or repeated ids refuse. */
  start(dump: Dump, id: string, private_: boolean, record: Json): void {
    if (id === "") {
      throw fail("the transcript's call carries no id");
    }
    if (this.seen.has(id)) {
      throw fail("the transcript repeats a call id");
    }
    this.seen.add(id);
    if (private_) {
      this.suppressed.add(id);
      return;
    }
    dump.message(record);
    // The missing-result error sits behind the start immediately; a
    // real answer replaces this line, a seal leaves it.
    dump.message(
      missingEnd(id, typeof record["timestamp"] === "string" ? record["timestamp"] : null),
    );
    this.pending.set(id, dump.lines.length - 1);
  }

  /**
   * One output closing its own call — paired; refused when the call is
   * answered or sealed or the output repeats; a private call's output
   * drops with it; an unknown id is a discarded branch, ignored.
   */
  result(dump: Dump, id: string, record: Json): void {
    if (this.suppressed.has(id)) {
      return;
    }
    if (this.closed.has(id)) {
      throw fail("the transcript repeats a tool result");
    }
    if (this.sealed.has(id)) {
      throw fail("a tool result arrives after the next prompt");
    }
    const index = this.pending.get(id);
    if (index === undefined) {
      return;
    }
    this.pending.delete(id);
    this.closed.add(id);
    dump.lines[index] = JSON.stringify(record);
  }

  /**
   * The prompt boundary marks every open call — its missing-result row
   * already sits behind its start, so nothing moves here.
   */
  seal(): void {
    for (const id of this.pending.keys()) {
      this.sealed.add(id);
    }
    this.pending.clear();
  }

  finish(): void {
    this.seal();
  }
}

/** The explicit error for a call whose output the transcript lost. */
function missingEnd(id: string, ts: string | null): Json {
  return toolEnd(id, { kind: "error", message: "[tool result missing in transcript]" }, ts);
}

function message(role: string, content: string, timestamp: string | null): Json {
  return {
    type: "message",
    role,
    content,
    timestamp,
    tool_call_id: null,
  };
}

function userMessage(content: string, attachments: Json[], ts: string | null): Json {
  const record = message("user", content, ts);
  if (attachments.length > 0) {
    record["attachments"] = JSON.stringify(attachments);
  }
  return record;
}

function assistantMessage(content: string, reasoning: Json[], ts: string | null): Json {
  const record = message("assistant", content, ts);
  if (reasoning.length > 0) {
    record["reasoning"] = JSON.stringify(reasoning);
  }
  return record;
}

function toolStart(id: string, description: string, script: string, ts: string | null): Json {
  return {
    type: "message",
    role: "tool",
    content: JSON.stringify({
      stage: "start",
      id,
      name: "terminal",
      arguments: JSON.stringify({ description, script, timeout: 600 }),
    }),
    timestamp: ts,
    tool_call_id: id,
  };
}

function toolEnd(id: string, result: Json, ts: string | null): Json {
  return {
    type: "message",
    role: "tool",
    content: JSON.stringify({
      stage: "end",
      id,
      name: "terminal",
      result,
      refused: false,
    }),
    timestamp: ts,
    tool_call_id: id,
  };
}


function isPrivateCall(name: string, args: unknown): boolean {
  const text = JSON.stringify(args ?? null);
  return (
    PRIVATE_TOOLS.includes(name) || PRIVATE_TOOLS.some((private_) => text.includes(private_))
  );
}

// --- shared shell mapping ----------------------------------------------------

function shq(s: string): string {
  return `'${s.replace(/'/g, "'\\''")}'`;
}

function commentScript(name: string, args: unknown): string {
  const body = `${name} ${JSON.stringify(args ?? null)}`;
  return body
    .split("\n")
    .map((line) => `# ${line}`)
    .join("\n");
}

// --- Codex -------------------------------------------------------------------

interface CodexTurn {
  timestamp: string | null;
  text: string[];
  reasoning: Json[];
}

function codexCall(callId: string, name: string, input: string): {
  id: string;
  description: string;
  script: string;
} {
  let args: unknown;
  try {
    args = JSON.parse(input);
  } catch {
    args = null;
  }
  const arg = (key: string): string | undefined =>
    typeof args === "object" && args !== null
      ? ((args as Json)[key] as string | undefined)
      : undefined;
  switch (name) {
    case "exec_command":
    case "shell":
    case "local_shell":
    case "container.exec":
      return { id: callId, description: name, script: arg("cmd") ?? arg("command") ?? input };
    case "write_stdin":
      return {
        id: callId,
        description: "write to a running terminal session",
        script: arg("chars") ?? input,
      };
    case "apply_patch":
      return {
        id: callId,
        description: "apply_patch",
        script: `apply_patch <<'PATCH'\n${arg("input") ?? input}\nPATCH`,
      };
    case "exec":
      return { id: callId, description: "exec orchestration script", script: input };
    default:
      return {
        id: callId,
        description: `${name} (imported, not re-runnable)`,
        script: commentScript(name, args),
      };
  }
}

function codexBlocksText(value: unknown): string {
  if (Array.isArray(value)) {
    const parts = value
      .map((block) => (block as Json)["text"])
      .filter((t): t is string => typeof t === "string");
    if (parts.length > 0) {
      return parts.join("\n");
    }
  }
  if (typeof value === "string") {
    return value;
  }
  if (value === null || value === undefined) {
    return "";
  }
  // A scalar or object answer is real output — serialize it rather
  // than losing it for not being a block list.
  return JSON.stringify(value);
}

/** Parse a call's serialized arguments; non-JSON input stays a string. */
function parseArgs(input: string): unknown {
  try {
    return JSON.parse(input) as Json;
  } catch {
    return input;
  }
}

/**
 * One user item emits a user row — text blocks minus the foreign
 * runtime's own context, images as stored attachments.
 */
function codexUser(
  item: Json,
  ts: string | null,
  source: MayImportSource,
  dump: Dump,
): void {
  const text: string[] = [];
  const images: Json[] = [];
  for (const block of arr(item["content"])) {
    switch (str(block["type"])) {
      case "input_text": {
        const t = str(block["text"]);
        if (t !== null) {
          const trimmed = t.trimStart();
          if (!isMetaUserText(trimmed)) {
            text.push(t);
          }
        }
        break;
      }
      case "input_image": {
        const url = str(block["image_url"]);
        if (url === null) {
          throw fail("the transcript's image carries no URL");
        }
        images.push(dump.imageAttachment(url, source));
        break;
      }
      default:
        break;
    }
  }
  if (text.length > 0 || images.length > 0) {
    dump.message(userMessage(text.join("\n"), images, ts));
  }
}

function codexOutputText(value: unknown): string {
  if (typeof value === "string") {
    try {
      return codexBlocksText(JSON.parse(value));
    } catch {
      return value;
    }
  }
  return codexBlocksText(value);
}

async function codexDump(source: MayImportSource, input: string): Promise<Blob> {
  const items: { timestamp: string | null; item: Json }[] = [];
  let sessionId: string | null = null;
  input.split("\n").forEach((raw, index) => {
    const line = raw.trim();
    if (line === "") {
      return;
    }
    let record: Json;
    try {
      record = JSON.parse(line) as Json;
    } catch {
      throw fail(`the Codex transcript did not parse at line ${index + 1}`);
    }
    const timestamp =
      typeof record["timestamp"] === "string" ? (record["timestamp"] as string) : null;
    switch (record["type"]) {
      case "session_meta": {
        const payload = record["payload"] as Json;
        const id = payload["id"];
        if (typeof id === "string") {
          if (sessionId !== null && sessionId !== id) {
            throw fail("the transcript mixes more than one session");
          }
          sessionId = id;
        }
        break;
      }
      case "compacted": {
        const list = (record["payload"] as Json)["replacement_history"];
        items.length = 0;
        if (Array.isArray(list)) {
          for (const item of list) {
            items.push({ timestamp, item: item as Json });
          }
        }
        break;
      }
      case "response_item":
        items.push({ timestamp, item: record["payload"] as Json });
        break;
      default:
        break;
    }
  });

  const dump = new Dump();
  const calls = new Calls();
  const turn: CodexTurn = { timestamp: null, text: [], reasoning: [] };

  /** Assistant text + reasoning flush before each call/message boundary. */
  function flush(): void {
    if (turn.text.length === 0 && turn.reasoning.length === 0) {
      return;
    }
    dump.message(
      assistantMessage(turn.text.join("\n"), turn.reasoning, turn.timestamp),
    );
    turn.timestamp = null;
    turn.text = [];
    turn.reasoning = [];
  }

  for (const { timestamp, item } of items) {
    const ts = timestamp;
    switch (str(item["type"])) {
      case "message":
        switch (str(item["role"]) ?? "") {
          case "assistant": {
            turn.timestamp ??= ts;
            for (const block of arr(item["content"])) {
              const text = str(block["text"]);
              if (text !== null) {
                turn.text.push(text);
              }
            }
            break;
          }
          case "user": {
            flush();
            // The prompt boundary seals open calls — a later answer
            // for them is a late result and refuses.
            calls.seal();
            codexUser(item, ts, source, dump);
            break;
          }
          // developer messages carry the foreign runtime's own
          // instructions and environment context — not conversation.
          default:
            flush();
            break;
        }
        break;
      case "reasoning": {
        turn.timestamp ??= ts;
        turn.reasoning.push({
          provider: "openai",
          payload: JSON.stringify({
            id: item["id"],
            encrypted_content: item["encrypted_content"],
          }),
        });
        break;
      }
      case "function_call":
      case "custom_tool_call": {
        // A call is a boundary: pending text/reasoning flush first.
        flush();
        const name = str(item["name"]) ?? "tool";
        const callId = str(item["call_id"]) ?? str(item["id"]) ?? "";
        const inputArg = str(item["arguments"]) ?? str(item["input"]) ?? "";
        const args = parseArgs(inputArg);
        const call = codexCall(callId, name, inputArg);
        calls.start(
          dump,
          callId,
          isPrivateCall(name, args),
          toolStart(call.id, call.description, call.script, ts),
        );
        break;
      }
      case "function_call_output":
      case "custom_tool_call_output": {
        const callId = str(item["call_id"]) ?? "";
        const output = item["output"] !== undefined ? codexOutputText(item["output"]) : "";
        calls.result(
          dump,
          callId,
          toolEnd(callId, { kind: "text", text: output }, ts),
        );
        break;
      }
      default:
        break;
    }
  }
  flush();
  calls.finish();
  if (dump.prompts === 0) {
    throw fail(`the ${sourceLabel(source)} transcript has no conversation to import`);
  }
  return dump.finish(source);
}

// --- Claude ------------------------------------------------------------------

function editScript(path: string, edits: { old: string; new: string; all: boolean }[]): string {
  let body =
    `python3 - <<'MAY_EDIT_EOF'\nfrom pathlib import Path\np = Path(${JSON.stringify(path)})\ns = p.read_text()\n`;
  for (const edit of edits) {
    const count = edit.all ? "-1" : "1";
    body += `s = s.replace(${JSON.stringify(edit.old)}, ${JSON.stringify(edit.new)}, ${count})\n`;
  }
  return body + "p.write_text(s)\nMAY_EDIT_EOF";
}

function claudeCall(id: string, name: string, input: unknown): {
  id: string;
  description: string;
  script: string;
} {
  const input_ = (typeof input === "object" && input !== null ? input : {}) as Json;
  const s = (key: string): string =>
    typeof input_[key] === "string" ? (input_[key] as string) : "";
  switch (name) {
    case "Bash":
      return {
        id,
        description:
          typeof input_["description"] === "string"
            ? (input_["description"] as string)
            : "shell command",
        script: s("command"),
      };
    case "Read": {
      const path = s("file_path");
      const offset = typeof input_["offset"] === "number" ? input_["offset"] : undefined;
      const limit = typeof input_["limit"] === "number" ? input_["limit"] : undefined;
      const script =
        offset !== undefined && limit !== undefined
          ? `sed -n '${offset + 1},${offset + limit}p' ${shq(path)}`
          : offset !== undefined
            ? `sed -n '${offset + 1},$p' ${shq(path)}`
            : `cat -n ${shq(path)}`;
      return { id, description: `read ${path}`, script };
    }
    case "Write":
      return {
        id,
        description: `write ${s("file_path")}`,
        script: `cat > ${shq(s("file_path"))} <<'MAY_IMPORT_EOF'\n${s("content")}\nMAY_IMPORT_EOF`,
      };
    case "Edit":
      return {
        id,
        description: `edit ${s("file_path")}`,
        script: editScript(s("file_path"), [
          {
            old: s("old_string"),
            new: s("new_string"),
            all: input_["replace_all"] === true,
          },
        ]),
      };
    case "MultiEdit": {
      const edits = Array.isArray(input_["edits"])
        ? (input_["edits"] as Json[]).map((e) => ({
            old: typeof e["old_string"] === "string" ? e["old_string"] : "",
            new: typeof e["new_string"] === "string" ? e["new_string"] : "",
            all: e["replace_all"] === true,
          }))
        : [];
      return {
        id,
        description: `edit ${s("file_path")}`,
        script: editScript(s("file_path"), edits),
      };
    }
    case "Grep": {
      let script = `rg --line-number ${shq(s("pattern"))}`;
      if (s("glob") !== "") {
        script += ` --glob ${shq(s("glob"))}`;
      }
      if (input_["-i"] === true) {
        script += " -i";
      }
      if (s("path") !== "") {
        script += ` ${shq(s("path"))}`;
      }
      return { id, description: `grep ${s("pattern")}`, script };
    }
    case "Glob":
      return {
        id,
        description: `glob ${s("pattern")}`,
        script: `rg --files ${shq(s("path"))} --glob ${shq(s("pattern"))}`,
      };
    case "WebFetch":
      return { id, description: "webfetch", script: `webfetch ${shq(s("url"))}` };
    default:
      return {
        id,
        description: `${name} (imported, not re-runnable)`,
        script: commentScript(name, input),
      };
  }
}

function claudeResultText(content: unknown): string {
  if (typeof content === "string") {
    return content;
  }
  if (Array.isArray(content)) {
    return content
      .map((block) => {
        const b = block as Json;
        if (b["type"] === "text") {
          return typeof b["text"] === "string" ? (b["text"] as string) : "";
        }
        if (b["type"] === "image") {
          return "[image]";
        }
        return JSON.stringify(b);
      })
      .filter((s) => s !== "")
      .join("\n");
  }
  // A scalar/object answer is real output — serialize it rather than
  // losing it for not being a block list.
  return content === null || content === undefined ? "" : JSON.stringify(content);
}

function claudeIsConversation(record: Json): boolean {
  const type = record["type"];
  return (
    (type === "user" || type === "assistant") &&
    record["isSidechain"] !== true &&
    record["isMeta"] !== true
  );
}

async function claudeDump(source: MayImportSource, input: string): Promise<Blob> {
  const records: Json[] = [];
  input.split("\n").forEach((raw, index) => {
    const line = raw.trim();
    if (line === "") {
      return;
    }
    try {
      records.push(JSON.parse(line) as Json);
    } catch {
      throw fail(`the Claude Code transcript did not parse at line ${index + 1}`);
    }
  });

  const byId = new Map<string, Json>();
  const sessionIds = new Set<string>();
  let leaf: Json | null = null;
  for (const record of records) {
    const uuid = record["uuid"];
    if (typeof uuid === "string") {
      if (byId.has(uuid)) {
        throw fail("the transcript repeats a record uuid");
      }
      byId.set(uuid, record);
    }
    const sessionId = record["sessionId"];
    if (typeof sessionId === "string") {
      sessionIds.add(sessionId);
    }
    if (claudeIsConversation(record)) {
      leaf = record;
    }
  }
  if (sessionIds.size > 1) {
    throw fail("the transcript mixes more than one session");
  }
  const chain: Json[] = [];
  const seen = new Set<string>();
  let cursor: Json | null = leaf;
  while (cursor !== null) {
    const uuid = typeof cursor["uuid"] === "string" ? cursor["uuid"] : "";
    if (seen.has(uuid)) {
      throw fail("the transcript's parent chain loops on itself");
    }
    seen.add(uuid);
    chain.push(cursor);
    const parent = cursor["parentUuid"];
    if (typeof parent === "string") {
      const next = byId.get(parent);
      if (next === undefined) {
        throw fail("the transcript's parent chain is broken");
      }
      cursor = next;
    } else {
      cursor = null;
    }
  }
  chain.reverse();

  const dump = new Dump();
  const calls = new Calls();

  for (const record of chain) {
    if (!claudeIsConversation(record)) {
      continue;
    }
    const ts = typeof record["timestamp"] === "string" ? (record["timestamp"] as string) : null;
    const message = (record["message"] ?? {}) as Json;
    if (record["type"] === "assistant") {
      const text: string[] = [];
      const reasoning: Json[] = [];
      const uses: [string, string, Json][] = [];
      for (const block of Array.isArray(message["content"]) ? message["content"] : []) {
        const b = block as Json;
        if (b["type"] === "text") {
          if (typeof b["text"] === "string") {
            text.push(b["text"]);
          }
        } else if (b["type"] === "thinking" || b["type"] === "redacted_thinking") {
          reasoning.push({ provider: "anthropic", payload: JSON.stringify(b) });
        } else if (b["type"] === "tool_use") {
          const id = typeof b["id"] === "string" ? b["id"] : "";
          const name = typeof b["name"] === "string" ? b["name"] : "tool";
          uses.push([id, name, (b["input"] ?? null) as Json]);
        }
      }
      if (text.length > 0 || reasoning.length > 0) {
        dump.message(assistantMessage(text.join("\n"), reasoning, ts));
      }
      // Each tool_use claims its id — empty and repeated ids refuse,
      // private ones included — then public calls emit their starts.
      for (const [id, name, input] of uses) {
        const call = claudeCall(id, name, input);
        calls.start(
          dump,
          id,
          isPrivateCall(name, input),
          toolStart(call.id, call.description, call.script, ts),
        );
      }
    } else if (record["type"] === "user") {
      const content = message["content"];
      const text: string[] = [];
      const images: Json[] = [];
      if (typeof content === "string") {
        // A whole-string record is filtered as one unit.
        if (!isMetaUserText(content.trimStart())) {
          text.push(content);
        }
      } else if (Array.isArray(content)) {
        for (const block of content) {
          const b = block as Json;
          if (b["type"] === "text") {
            if (
              typeof b["text"] === "string" &&
              !isMetaUserText(b["text"].trimStart())
            ) {
              text.push(b["text"]);
            }
          } else if (b["type"] === "image") {
            // A claimed image must carry its bytes — a URL or a
            // missing source refuses, never skips.
            const src = (b["source"] ?? {}) as Json;
            if (src["type"] !== "base64") {
              throw fail(
                "the transcript's image is not embedded data — remote images are not imported",
              );
            }
            const mime = typeof src["media_type"] === "string" ? src["media_type"] : "image/png";
            const data = src["data"];
            if (typeof data !== "string") {
              throw fail("the transcript's image carries no data");
            }
            images.push(dump.imageAttachment(`data:${mime};base64,${data}`, source));
          } else if (b["type"] === "tool_result") {
            const id = typeof b["tool_use_id"] === "string" ? b["tool_use_id"] : "";
            const body = claudeResultText(b["content"]);
            const result =
              b["is_error"] === true
                ? { kind: "error", message: body }
                : { kind: "text", text: body };
            calls.result(dump, id, toolEnd(id, result, ts));
          }
        }
      }
      const joined = text.join("\n").trim();
      if (joined !== "" || images.length > 0) {
        dump.message(userMessage(joined, images, ts));
        // A real prompt seals the open calls — anything answered
        // after it is a late result and refuses.
        calls.seal();
      }
    }
  }
  calls.finish();
  if (dump.prompts === 0) {
    throw fail(`the ${sourceLabel(source)} transcript has no conversation to import`);
  }
  return dump.finish(source);
}


/**
 * `input` — the transcript's own text — becomes the portable dump a
 * handoff upload carries. Never executes, fetches, or touches storage.
 */
export async function translate(source: MayImportSource, input: string): Promise<Blob> {
  if (new TextEncoder().encode(input).length > MAY_TRANSCRIPT_BYTES_MAX) {
    throw fail("the transcript is over the handoff ceiling");
  }
  const blob = source === "codex" ? await codexDump(source, input) : await claudeDump(source, input);
  if (blob.size > MAY_TRANSCRIPT_BYTES_MAX) {
    throw fail("the imported transcript is over the handoff ceiling");
  }
  return blob;
}
