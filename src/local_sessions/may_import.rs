//! Foreign transcripts → May's portable `history` dump.
//!
//! Codex rollouts and Claude Code sessions translate into the same
//! JSONL a native `read_checkpoint.py` handoff carries — the wire path
//! is the already-verified one and the raw transcript never uploads.
//!
//! The parsers are pure and offline: bytes in, dump bytes out — nothing
//! is executed, fetched, or written. The output shape follows May's own
//! importer (`client/src/session/import/`, pinned `09276ebb`): the live
//! conversation only, assistant text plus reasoning, tool starts and
//! ends as separate `tool` rows, private interactions and foreign
//! metadata dropped.
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use flyco_core::HarnessKind;
use serde_json::{Value, json};

use super::LocalSession;
use crate::{Exit, Failure, Outcome};

/// A foreign transcript source this module imports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MayImportSource {
    /// A Codex `rollout-*.jsonl`.
    Codex,
    /// A Claude Code `<project>/<id>.jsonl`.
    Claude,
}

impl MayImportSource {
    /// The synthetic source-session id the handoff and the dump header
    /// share — provenance only, never a lookup into a foreign store.
    #[must_use]
    pub const fn synthetic_id(self) -> &'static str {
        match self {
            Self::Codex => "import-codex",
            Self::Claude => "import-claude",
        }
    }

    /// The picker title's own name for the source.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
        }
    }
}

/// Private interaction tools — their calls and paired results never
/// enter the imported history.
const PRIVATE_TOOLS: &[&str] = &[
    "AskUserQuestion",
    "ask_user",
    "askUser",
    "request_user_input",
];

/// User text a human never typed: the foreign runtime's injected
/// context and the local-command XML Claude wraps around its own
/// bookkeeping.
fn is_meta_user_text(text: &str) -> bool {
    const SKIP: &[&str] = &[
        "<environment_context",
        "# AGENTS.md instructions",
        "<task-notification",
        "<local-command",
        "<command-name",
        "<command-message",
        "<command-args",
    ];
    SKIP.iter().any(|prefix| text.starts_with(prefix))
}

// --- dump assembly -----------------------------------------------------------

/// A buffer of dump lines plus the stored files they reference.
struct Dump {
    lines: Vec<String>,
    files: Vec<(String, Vec<u8>)>,
    /// Real user prompts emitted — the dump refuses with none.
    prompts: u64,
    /// The last emitted record's timestamp feeds `updated_at`.
    last_timestamp: Option<String>,
}

impl Dump {
    const fn new() -> Self {
        Self {
            lines: Vec::new(),
            files: Vec::new(),
            prompts: 0,
            last_timestamp: None,
        }
    }

    fn message(&mut self, record: &Value) {
        if let Some(ts) = record.get("timestamp").and_then(Value::as_str) {
            self.last_timestamp = Some(ts.to_owned());
        }
        if record.get("role").and_then(Value::as_str) == Some("user") {
            self.prompts += 1;
        }
        self.lines.push(record.to_string());
    }

    /// A `data:` URL decoded into a `flyco_file` plus the attachment
    /// record pointing at it. Anything else — remote, `file:`, a
    /// non-image MIME, bad base64, over the 1 MiB file ceiling — is an
    /// explicit refusal: an image the transcript claims is imported or
    /// refused, never silently dropped or fetched.
    fn image_attachment(&mut self, url: &str, source: MayImportSource) -> Result<Value, Failure> {
        let Some((mime, data)) = url
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"))
        else {
            return Err(Failure::usage(
                "the transcript's image is not a data URL — remote and file: images are not imported",
            ));
        };
        if !mime.starts_with("image/") {
            return Err(Failure::usage(
                "the transcript's image is not an image type",
            ));
        }
        if data.is_empty() {
            return Err(Failure::usage("the transcript's image carries no data"));
        }
        // The encoded form is bounded before a byte decodes.
        if data.len() > flyco_core::may::MAY_UPLOAD_BYTES_MAX / 3 * 4 + 4 {
            return Err(Failure::problem(
                Exit::Problem,
                "an image attachment exceeds the upload limit",
            ));
        }
        let bytes = decode_base64(data)
            .ok_or_else(|| Failure::usage("the transcript's image did not decode"))?;
        if bytes.len() > flyco_core::may::MAY_UPLOAD_BYTES_MAX {
            return Err(Failure::problem(
                Exit::Problem,
                "an image attachment exceeds the upload limit",
            ));
        }
        let leaf = format!("imported-image-{}", self.files.len());
        self.files.push((leaf.clone(), bytes));
        Ok(json!({
            "id": leaf,
            "name": leaf,
            "type": "image",
            "url": format!("/api/sessions/{}/files/{leaf}", source.synthetic_id()),
            "textContent": null,
        }))
    }

    /// The finished dump: header, message lines in order, one
    /// `flyco_file` per stored leaf.
    fn finish(self, source: MayImportSource) -> Vec<u8> {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{}",
            json!({
                "type": "history",
                "source_session": source.synthetic_id(),
                "applied_seq": -1,
                "updated_at": self.last_timestamp.as_deref().unwrap_or("1970-01-01T00:00:00Z"),
            })
        );
        for line in &self.lines {
            let _ = writeln!(out, "{line}");
        }
        for (leaf, bytes) in self.files {
            let _ = writeln!(
                out,
                "{}",
                json!({
                    "type": "flyco_file",
                    "leaf": leaf,
                    "sha256": sha256_hex(&bytes),
                    "data": encode_base64(&bytes),
                })
            );
        }
        out.into_bytes()
    }
}

/// The pairing state between `tool` starts and their results. Every
/// start reserves the slot right behind itself; a result lands there
/// so the pair stays consecutive in call order. A real user prompt
/// seals the open calls — anything answered after it is a late result
/// from a rewound or mixed transcript and refuses, while a call never
/// answered earns the explicit missing-result error.
#[derive(Default)]
struct Calls {
    /// Live calls: call id → the line index of the missing-result row
    /// emitted eagerly behind its start; the real answer replaces it.
    pending: HashMap<String, usize>,
    /// Every call id the transcript claimed — repeats refuse.
    seen: HashSet<String>,
    /// Ids whose results already landed.
    closed: HashSet<String>,
    /// Ids sealed by a prompt boundary — results arriving later refuse.
    sealed: HashSet<String>,
    /// Private call ids — their outputs are dropped with them.
    suppressed: HashSet<String>,
}

impl Calls {
    /// One emitted call's start row. Empty or repeated ids refuse —
    /// private calls count (their ids stay claimed so their outputs
    /// can never pair with a later call).
    fn start(
        &mut self,
        dump: &mut Dump,
        id: &str,
        private: bool,
        record: &Value,
    ) -> Result<(), Failure> {
        if id.is_empty() {
            return Err(Failure::usage("the transcript's call carries no id"));
        }
        if !self.seen.insert(id.to_owned()) {
            return Err(Failure::usage("the transcript repeats a call id"));
        }
        if private {
            self.suppressed.insert(id.to_owned());
            return Ok(());
        }
        dump.message(record);
        // The missing-result error sits behind the start immediately;
        // a real answer replaces this line, a seal leaves it.
        dump.message(&missing_end(
            id,
            record.get("timestamp").and_then(Value::as_str),
        ));
        self.pending.insert(id.to_owned(), dump.lines.len() - 1);
        Ok(())
    }

    /// One output closing its own call — paired, refused when the call
    /// is missing, answered, sealed or the output repeats; a private
    /// call's output is dropped with it, and an unknown id is the
    /// foreign transcript's discarded branch (ignored, never counted
    /// toward a later call).
    fn result(&mut self, dump: &mut Dump, id: &str, record: &Value) -> Result<(), Failure> {
        if self.suppressed.contains(id) {
            return Ok(());
        }
        if self.closed.contains(id) {
            return Err(Failure::usage("the transcript repeats a tool result"));
        }
        if self.sealed.contains(id) {
            return Err(Failure::usage(
                "a tool result arrives after the next prompt",
            ));
        }
        let Some(index) = self.pending.remove(id) else {
            return Ok(());
        };
        self.closed.insert(id.to_owned());
        dump.lines[index] = record.to_string();
        Ok(())
    }

    /// The prompt boundary marks every open call — its missing-result
    /// row already sits behind its start, so nothing moves here.
    fn seal(&mut self) {
        self.sealed.extend(self.pending.drain().map(|(id, _)| id));
    }

    /// The tail's open calls seal the same way — their missing rows
    /// already sit in place.
    fn finish(&mut self) {
        self.seal();
    }
}

/// The explicit error for a call whose output the transcript lost —
/// stamped with the call's own time.
fn missing_end(id: &str, ts: Option<&str>) -> Value {
    tool_end(
        id,
        &json!({"kind": "error", "message": "[tool result missing in transcript]"}),
        ts,
    )
}

fn message(role: &str, content: &str, timestamp: Option<&str>) -> Value {
    json!({
        "type": "message",
        "role": role,
        "content": content,
        "timestamp": timestamp,
        "tool_call_id": null,
    })
}

fn user_message(content: &str, attachments: &[Value], timestamp: Option<&str>) -> Value {
    let mut record = message("user", content, timestamp);
    if !attachments.is_empty() {
        record["attachments"] = Value::String(Value::Array(attachments.to_vec()).to_string());
    }
    record
}

fn assistant_message(content: &str, reasoning: &[Value], timestamp: Option<&str>) -> Value {
    let mut record = message("assistant", content, timestamp);
    if !reasoning.is_empty() {
        record["reasoning"] = Value::String(Value::Array(reasoning.to_vec()).to_string());
    }
    record
}

/// A `tool` start row — May replays it as the assistant's call.
fn tool_start(id: &str, description: &str, script: &str, timestamp: Option<&str>) -> Value {
    json!({
        "type": "message",
        "role": "tool",
        "content": json!({
            "stage": "start",
            "id": id,
            "name": "terminal",
            "arguments": json!({
                "description": description,
                "script": script,
                "timeout": 600,
            }).to_string(),
        })
        .to_string(),
        "timestamp": timestamp,
        "tool_call_id": id,
    })
}

fn tool_end(id: &str, result: &Value, timestamp: Option<&str>) -> Value {
    json!({
        "type": "message",
        "role": "tool",
        "content": json!({
            "stage": "end",
            "id": id,
            "name": "terminal",
            "result": result,
            "refused": false,
        })
        .to_string(),
        "timestamp": timestamp,
        "tool_call_id": id,
    })
}

/// A call whose name or arguments name a private interaction is
/// suppressed — and its id remembered so the paired output is too.
fn is_private_call(name: &str, arguments: &Value) -> bool {
    PRIVATE_TOOLS.contains(&name)
        || PRIVATE_TOOLS
            .iter()
            .any(|private| arguments.to_string().contains(private))
}

// --- shared shell mapping ------------------------------------------------------

fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// An inert comment carrying the foreign call's name and arguments —
/// every line prefixed so a replay can never run it.
fn comment_script(name: &str, arguments: &Value) -> String {
    let body = format!("{name} {arguments}");
    body.lines()
        .map(|line| format!("# {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// --- Codex -----------------------------------------------------------------

#[derive(Default)]
struct CodexTurn {
    timestamp: Option<String>,
    text: Vec<String>,
    reasoning: Vec<Value>,
}

impl CodexTurn {
    const fn is_empty(&self) -> bool {
        self.text.is_empty() && self.reasoning.is_empty()
    }
}

fn codex_call(call_id: &str, name: &str, input: &str) -> (String, String, String) {
    let args: Value = serde_json::from_str(input).unwrap_or(Value::Null);
    let arg = |key: &str| args.get(key).and_then(Value::as_str);
    match name {
        "exec_command" | "shell" | "local_shell" | "container.exec" => {
            let command = arg("cmd").or_else(|| arg("command")).unwrap_or(input);
            (call_id.to_owned(), name.to_owned(), command.to_owned())
        }
        "write_stdin" => (
            call_id.to_owned(),
            "write to a running terminal session".to_owned(),
            arg("chars").unwrap_or(input).to_owned(),
        ),
        "apply_patch" => (
            call_id.to_owned(),
            "apply_patch".to_owned(),
            format!(
                "apply_patch <<'PATCH'\n{}\nPATCH",
                arg("input").unwrap_or(input)
            ),
        ),
        "exec" => (
            call_id.to_owned(),
            "exec orchestration script".to_owned(),
            input.to_owned(),
        ),
        _ => (
            call_id.to_owned(),
            format!("{name} (imported, not re-runnable)"),
            comment_script(name, &args),
        ),
    }
}

fn codex_output_text(value: &Value) -> String {
    match value {
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .map_or_else(|| s.clone(), |v| codex_blocks_text(&v)),
        other => codex_blocks_text(other),
    }
}

fn codex_blocks_text(value: &Value) -> String {
    if let Some(blocks) = value.as_array() {
        let parts: Vec<&str> = blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        // A scalar or an object answer is real output — serialize it
        // rather than losing it for not being a block list.
        other => other.to_string(),
    }
}

/// Translate a Codex `rollout-*.jsonl` into the portable dump.
/// The effective `response_item` context — the last `compacted`
/// record's replacement list plus everything appended after it.
/// `event_msg` echoes and every other record kind are ignored; a second
/// distinct `session_meta` id refuses.
fn codex_items(input: &str) -> Result<Vec<(Option<String>, Value)>, Failure> {
    let mut items: Vec<(Option<String>, Value)> = Vec::new();
    let mut session_id: Option<String> = None;
    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line).map_err(|_| {
            Failure::usage(format!(
                "the Codex transcript did not parse at line {}",
                index + 1
            ))
        })?;
        let timestamp = record
            .get("timestamp")
            .and_then(Value::as_str)
            .map(String::from);
        match record.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(id) = record["payload"].get("id").and_then(Value::as_str) {
                    if let Some(known) = &session_id
                        && known != id
                    {
                        return Err(Failure::usage("the transcript mixes more than one session"));
                    }
                    session_id = Some(id.to_owned());
                }
            }
            Some("compacted") => {
                items = record["payload"]["replacement_history"]
                    .as_array()
                    .map_or_default(|list| {
                        list.iter()
                            .cloned()
                            .map(|item| (timestamp.clone(), item))
                            .collect()
                    });
            }
            Some("response_item") => {
                items.push((timestamp, record["payload"].clone()));
            }
            _ => {}
        }
    }
    Ok(items)
}

fn codex_dump(source: MayImportSource, input: &str) -> Result<Vec<u8>, Failure> {
    let items = codex_items(input)?;

    let mut dump = Dump::new();
    let mut calls = Calls::default();
    let mut turn = CodexTurn::default();
    let mut prompts = 0_u64;

    for (timestamp, item) in items {
        let ts = timestamp.as_deref();
        match item.get("type").and_then(Value::as_str) {
            Some("message") => match item.get("role").and_then(Value::as_str).unwrap_or("") {
                "assistant" => {
                    if turn.timestamp.is_none() {
                        turn.timestamp.clone_from(&timestamp);
                    }
                    for block in item["content"].as_array().into_iter().flatten() {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            turn.text.push(text.to_owned());
                        }
                    }
                }
                "user" => {
                    codex_flush(&mut turn, &mut dump);
                    codex_user(&item, ts, source, &mut dump)?;
                    // Only a real prompt seals open calls — an
                    // env/AGENTS row emits nothing and seals nothing.
                    if dump.prompts > prompts {
                        calls.seal();
                    }
                    prompts = dump.prompts;
                }
                // developer messages carry instructions and environment
                // context of the foreign runtime — not conversation.
                _ => codex_flush(&mut turn, &mut dump),
            },
            Some("reasoning") => {
                if turn.timestamp.is_none() {
                    turn.timestamp.clone_from(&timestamp);
                }
                turn.reasoning.push(json!({
                    "provider": "openai",
                    "payload": json!({
                        "id": item.get("id"),
                        "encrypted_content": item.get("encrypted_content"),
                    })
                    .to_string(),
                }));
            }
            Some("function_call" | "custom_tool_call") => {
                // A call is a boundary: pending text/reasoning flush
                // before its start.
                codex_flush(&mut turn, &mut dump);
                let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let input = item
                    .get("arguments")
                    .or_else(|| item.get("input"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args: Value =
                    serde_json::from_str(input).unwrap_or_else(|_| Value::String(input.to_owned()));
                let (id, description, script) = codex_call(&call_id, name, input);
                calls.start(
                    &mut dump,
                    &call_id,
                    is_private_call(name, &args),
                    &tool_start(&id, &description, &script, ts),
                )?;
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let output = item.get("output").map_or_default(codex_output_text);
                calls.result(
                    &mut dump,
                    &call_id,
                    &tool_end(&call_id, &json!({"kind":"text","text":output}), ts),
                )?;
            }
            _ => {}
        }
    }
    codex_flush(&mut turn, &mut dump);
    calls.finish();
    if dump.prompts == 0 {
        return Err(Failure::usage(format!(
            "the {} transcript has no conversation to import",
            source.label()
        )));
    }
    Ok(dump.finish(source))
}

/// One user item emits a user row — text blocks minus the foreign
/// runtime's own context, images as stored attachments.
fn codex_user(
    item: &Value,
    ts: Option<&str>,
    source: MayImportSource,
    dump: &mut Dump,
) -> Result<(), Failure> {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for block in item["content"].as_array().into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("input_text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim_start();
                    if !is_meta_user_text(trimmed) {
                        text.push(t.to_owned());
                    }
                }
            }
            Some("input_image") => {
                let url = block
                    .get("image_url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Failure::usage("the transcript's image carries no URL"))?;
                images.push(dump.image_attachment(url, source)?);
            }
            _ => {}
        }
    }
    if !text.is_empty() || !images.is_empty() {
        dump.message(&user_message(&text.join("\n"), &images, ts));
    }
    Ok(())
}

fn codex_flush(turn: &mut CodexTurn, dump: &mut Dump) {
    if turn.is_empty() {
        return;
    }
    let buffered = std::mem::take(turn);
    dump.message(&assistant_message(
        &buffered.text.join("\n"),
        &buffered.reasoning,
        buffered.timestamp.as_deref(),
    ));
}

// --- Claude -----------------------------------------------------------------

fn claude_call(id: &str, name: &str, input: &Value) -> (String, String, String) {
    let s = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("");
    let (description, script) = match name {
        "Bash" => (
            input
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("shell command")
                .to_owned(),
            s("command").to_owned(),
        ),
        "Read" => {
            let path = s("file_path");
            let script = match (
                input.get("offset").and_then(Value::as_u64),
                input.get("limit").and_then(Value::as_u64),
            ) {
                (Some(offset), Some(limit)) => format!(
                    "sed -n '{},{}p' {}",
                    offset.saturating_add(1),
                    offset.saturating_add(limit),
                    shq(path)
                ),
                (Some(offset), None) => {
                    format!("sed -n '{},$p' {}", offset.saturating_add(1), shq(path))
                }
                _ => format!("cat -n {}", shq(path)),
            };
            (format!("read {path}"), script)
        }
        "Write" => (
            format!("write {}", s("file_path")),
            format!(
                "cat > {} <<'MAY_IMPORT_EOF'\n{}\nMAY_IMPORT_EOF",
                shq(s("file_path")),
                s("content")
            ),
        ),
        "Edit" => (
            format!("edit {}", s("file_path")),
            edit_script(
                s("file_path"),
                &[Edit {
                    old: s("old_string"),
                    new: s("new_string"),
                    all: input
                        .get("replace_all")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }],
            ),
        ),
        "MultiEdit" => {
            let edits: Vec<Edit> = input["edits"].as_array().map_or_default(|list| {
                list.iter()
                    .map(|e| Edit {
                        old: e.get("old_string").and_then(Value::as_str).unwrap_or(""),
                        new: e.get("new_string").and_then(Value::as_str).unwrap_or(""),
                        all: e
                            .get("replace_all")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                    .collect()
            });
            (
                format!("edit {}", s("file_path")),
                edit_script(s("file_path"), &edits),
            )
        }
        "Grep" => {
            let mut script = format!("rg --line-number {}", shq(s("pattern")));
            if !s("glob").is_empty() {
                script.push_str(" --glob ");
                script.push_str(&shq(s("glob")));
            }
            if input.get("-i").and_then(Value::as_bool).unwrap_or(false) {
                script.push_str(" -i");
            }
            if !s("path").is_empty() {
                script.push(' ');
                script.push_str(&shq(s("path")));
            }
            (format!("grep {}", s("pattern")), script)
        }
        "Glob" => (
            format!("glob {}", s("pattern")),
            format!("rg --files {} --glob {}", shq(s("path")), shq(s("pattern"))),
        ),
        "WebFetch" => ("webfetch".to_owned(), format!("webfetch {}", shq(s("url")))),
        _ => (
            format!("{name} (imported, not re-runnable)"),
            comment_script(name, input),
        ),
    };
    (id.to_owned(), description, script)
}

/// One Edit replacement: old → new text, `replace_all` widening the
/// count, exactly as May's pinned importer renders it.
struct Edit<'a> {
    old: &'a str,
    new: &'a str,
    all: bool,
}

/// Render an Edit/MultiEdit as a python heredoc performing the exact
/// replacements — a real shell-runnable equivalent, never executed.
fn edit_script(path: &str, edits: &[Edit]) -> String {
    let mut body = format!(
        "python3 - <<'MAY_EDIT_EOF'\nfrom pathlib import Path\np = Path({})\ns = p.read_text()\n",
        serde_json::to_string(path).unwrap_or_default()
    );
    for edit in edits {
        let count = if edit.all { "-1" } else { "1" };
        let _ = writeln!(
            body,
            "s = s.replace({}, {}, {count})",
            serde_json::to_string(edit.old).unwrap_or_default(),
            serde_json::to_string(edit.new).unwrap_or_default(),
        );
    }
    body.push_str("p.write_text(s)\nMAY_EDIT_EOF");
    body
}

/// Every parsed record — the parent chain can run through meta and
/// sidechain rows even though only conversation records emit.
fn claude_records(input: &str) -> Result<Vec<Value>, Failure> {
    let mut records = Vec::new();
    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line).map_err(|_| {
            Failure::usage(format!(
                "the Claude Code transcript did not parse at line {}",
                index + 1
            ))
        })?;
        records.push(record);
    }
    Ok(records)
}

/// The live branch: walk `parentUuid` from the last conversation record
/// — discarded forks never reach the dump. A repeated uuid, a mixed
/// `sessionId`, a cycle, or a missing parent all refuse.
fn claude_chain(records: &[Value]) -> Result<Vec<&Value>, Failure> {
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    let mut session_ids: HashSet<&str> = HashSet::new();
    let mut leaf = None;
    for record in records {
        if let Some(uuid) = record.get("uuid").and_then(Value::as_str)
            && by_id.insert(uuid, record).is_some()
        {
            return Err(Failure::usage("the transcript repeats a record uuid"));
        }
        if let Some(id) = record.get("sessionId").and_then(Value::as_str) {
            session_ids.insert(id);
        }
        if claude_is_conversation(record) {
            leaf = Some(record);
        }
    }
    if session_ids.len() > 1 {
        return Err(Failure::usage("the transcript mixes more than one session"));
    }
    let mut chain: Vec<&Value> = Vec::new();
    let mut cursor = leaf;
    let mut seen = HashSet::new();
    while let Some(record) = cursor {
        let uuid = record.get("uuid").and_then(Value::as_str).unwrap_or("");
        if !seen.insert(uuid.to_string()) {
            return Err(Failure::usage(
                "the transcript's parent chain loops on itself",
            ));
        }
        chain.push(record);
        if let Some(parent) = record.get("parentUuid").and_then(Value::as_str) {
            cursor = Some(
                by_id
                    .get(parent)
                    .copied()
                    .ok_or_else(|| Failure::usage("the transcript's parent chain is broken"))?,
            );
        } else {
            cursor = None;
        }
    }
    chain.reverse();
    Ok(chain)
}

/// One assistant record emits a text+reasoning row plus a `tool`
/// start per call; private calls mark their ids so the paired output
/// is suppressed too.
fn claude_emit_assistant(
    message: &Value,
    ts: Option<&str>,
    dump: &mut Dump,
    calls: &mut Calls,
) -> Result<(), Failure> {
    let mut text = Vec::new();
    let mut reasoning = Vec::new();
    let mut uses: Vec<(String, String, Value)> = Vec::new();
    for block in message["content"].as_array().into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text.push(t.to_owned());
                }
            }
            // thinking replays verbatim as anthropic-tagged reasoning.
            Some("thinking" | "redacted_thinking") => {
                reasoning.push(json!({
                    "provider": "anthropic",
                    "payload": block.to_string(),
                }));
            }
            Some("tool_use") => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                uses.push((id.to_owned(), name.to_owned(), block["input"].clone()));
            }
            _ => {}
        }
    }
    if !text.is_empty() || !reasoning.is_empty() {
        dump.message(&assistant_message(&text.join("\n"), &reasoning, ts));
    }
    // Each tool_use claims its id — empty and repeated ids refuse,
    // private ones included — then public calls emit their starts.
    for (id, name, input) in uses {
        let (id, description, script) = claude_call(&id, &name, &input);
        calls.start(
            dump,
            &id,
            is_private_call(&name, &input),
            &tool_start(&id, &description, &script, ts),
        )?;
    }
    Ok(())
}

/// One user record emits text plus stored-image attachments, and its
/// `tool_result` blocks close the calls that actually emitted — orphan
/// and private outputs are dropped.
fn claude_emit_user(
    message: &Value,
    ts: Option<&str>,
    source: MayImportSource,
    dump: &mut Dump,
    calls: &mut Calls,
) -> Result<(), Failure> {
    let content = &message["content"];
    let mut text = Vec::new();
    let mut images = Vec::new();
    match content {
        Value::String(s) => {
            // A whole-string record is filtered as one unit.
            if !is_meta_user_text(s.trim_start()) {
                text.push(s.clone());
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !is_meta_user_text(t.trim_start())
                        {
                            text.push(t.to_owned());
                        }
                    }
                    Some("image") => {
                        // A claimed image must carry its bytes — a URL
                        // or a missing source refuses, never skips.
                        let source_ = &block["source"];
                        if source_.get("type").and_then(Value::as_str) != Some("base64") {
                            return Err(Failure::usage(
                                "the transcript's image is not embedded data — remote images are not imported",
                            ));
                        }
                        let mime = source_
                            .get("media_type")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png");
                        let data =
                            source_.get("data").and_then(Value::as_str).ok_or_else(|| {
                                Failure::usage("the transcript's image carries no data")
                            })?;
                        images.push(
                            dump.image_attachment(&format!("data:{mime};base64,{data}"), source)?,
                        );
                    }
                    Some("tool_result") => {
                        let id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let body = claude_result_text(&block["content"]);
                        let result = if block
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            json!({"kind":"error","message":body})
                        } else {
                            json!({"kind":"text","text":body})
                        };
                        calls.result(dump, id, &tool_end(id, &result, ts))?;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let text = text.join("\n");
    let text = text.trim();
    if !text.is_empty() || !images.is_empty() {
        dump.message(&user_message(text, &images, ts));
        // A real prompt seals the open calls — anything answered after
        // it is a late result and refuses.
        calls.seal();
    }
    Ok(())
}

/// Translate a Claude Code `<id>.jsonl` into the portable dump.
fn claude_dump(source: MayImportSource, input: &str) -> Result<Vec<u8>, Failure> {
    let records = claude_records(input)?;
    let chain = claude_chain(&records)?;

    let mut dump = Dump::new();
    let mut calls = Calls::default();

    for record in chain {
        if !claude_is_conversation(record) {
            continue;
        }
        let ts = record.get("timestamp").and_then(Value::as_str);
        let message = &record["message"];
        match record.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                claude_emit_assistant(message, ts, &mut dump, &mut calls)?;
            }
            Some("user") => {
                claude_emit_user(message, ts, source, &mut dump, &mut calls)?;
            }
            _ => {}
        }
    }
    calls.finish();
    if dump.prompts == 0 {
        return Err(Failure::usage(format!(
            "the {} transcript has no conversation to import",
            source.label()
        )));
    }
    Ok(dump.finish(source))
}

/// A Claude `tool_result`'s content into flat text — blocks keep their
/// own text, scalars and objects serialize rather than disappear.
fn claude_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => b
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                Some("image") => "[image]".to_owned(),
                _ => b.to_string(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        // A scalar/object answer is real output — serialize it rather
        // than losing it for not being a block list.
        other => other.to_string(),
    }
}

/// Conversation rows are `user`/`assistant` records on the live
/// (non-sidechain, non-meta) branch.
fn claude_is_conversation(record: &Value) -> bool {
    matches!(
        record.get("type").and_then(Value::as_str),
        Some("user" | "assistant")
    ) && !record
        .get("isSidechain")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && !record
            .get("isMeta")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// Translate a whole foreign transcript's bytes into the portable
/// `history` dump — local, offline, `outcome`-typed errors only.
///
/// # Errors
/// Returns [`Failure`] for malformed input, a mixed or torn session,
/// unimportable images, or a transcript with no conversation.
pub fn translate(source: MayImportSource, input: &str) -> Outcome<Vec<u8>> {
    if input.len() as u64 > flyco_core::HANDOFF_TRANSCRIPT_BYTES_MAX {
        return Err(Failure::problem(
            Exit::Problem,
            "the transcript is over the handoff ceiling",
        ));
    }
    let bytes = match source {
        MayImportSource::Codex => codex_dump(source, input),
        MayImportSource::Claude => claude_dump(source, input),
    }?;
    if bytes.len() as u64 > flyco_core::HANDOFF_TRANSCRIPT_BYTES_MAX {
        return Err(Failure::problem(
            Exit::Problem,
            "the imported transcript is over the handoff ceiling",
        ));
    }
    Ok(bytes)
}

// --- discovery & resolution --------------------------------------------------

const PEEK_BYTES: u64 = 64 * 1024;

/// The first real user prompt in the transcript's first bytes.
fn peek_title(source: MayImportSource, path: &Path) -> Option<String> {
    use std::io::Read;
    let mut buf = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(PEEK_BYTES)
        .read_to_string(&mut buf)
        .ok()?;
    match source {
        MayImportSource::Codex => peek_codex_title(&buf),
        MayImportSource::Claude => peek_claude_title(&buf),
    }
}

fn peek_codex_title(buf: &str) -> Option<String> {
    for line in buf.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let payload = &record["payload"];
        if payload.get("type").and_then(Value::as_str) != Some("message")
            || payload.get("role").and_then(Value::as_str) != Some("user")
        {
            continue;
        }
        for block in payload["content"].as_array().into_iter().flatten() {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                let trimmed = text.trim_start();
                if !trimmed.starts_with("<environment_context")
                    && !trimmed.starts_with("# AGENTS.md instructions")
                {
                    return text.lines().next().map(str::to_owned);
                }
            }
        }
    }
    None
}

fn peek_claude_title(buf: &str) -> Option<String> {
    for line in buf.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !claude_is_conversation(&record)
            || record.get("type").and_then(Value::as_str) != Some("user")
        {
            continue;
        }
        let content = &record["message"]["content"];
        let text = match content {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .filter_map(|b| {
                    (b.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| b.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let text = text.trim();
        if !text.is_empty() && !is_meta_user_text(text) {
            return text.lines().next().map(str::to_owned);
        }
    }
    None
}

/// One transcript candidate for the picker row.
fn candidate(source: MayImportSource, path: PathBuf) -> LocalSession {
    let modified = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("transcript")
        .to_owned();
    LocalSession {
        harness: HarnessKind::May,
        session_id: id,
        title: peek_title(source, &path).unwrap_or_else(|| "untitled".to_owned()),
        source_path: path,
        cwd: None,
        modified,
        may_import: Some(source),
    }
}

/// The standard store layouts, bounded depth, no link ever followed:
/// Codex rolls up under `~/.codex/sessions/<year>/<month>/<day>/` and
/// Claude under `~/.claude/projects/<project>/` — nested subagent
/// trees, symlinked dirs, sockets and FIFOs are never opened.
fn discover_in(root: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, level)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                if level < depth {
                    stack.push((path, level + 1));
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            if level == depth && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn discover(source: MayImportSource, home: &Path) -> Vec<LocalSession> {
    let (root, depth) = match source {
        // <year>/<month>/<day>/<rollout>.jsonl
        MayImportSource::Codex => (home.join(".codex/sessions"), 3),
        // <project>/<id>.jsonl — subagents/ never descends.
        MayImportSource::Claude => (home.join(".claude/projects"), 1),
    };
    let mut found: Vec<LocalSession> = discover_in(&root, depth)
        .into_iter()
        .map(|path| candidate(source, path))
        .collect();
    found.sort_by_key(|session| std::cmp::Reverse(session.modified));
    found
}

/// The picker's inputs: `(filter_query, sessions)` for the verbs.
///
/// A file path resolves to itself — the filter clears so the row
/// shows; a missing or non-file path is an error, never a fallback
/// into scanning. Anything else scans the store and returns the
/// filter unchanged. All of it runs off the reactor.
///
/// # Errors
/// Returns [`Failure`] when the blocking task cannot spawn.
pub async fn candidates(
    source: MayImportSource,
    query: String,
) -> Outcome<(String, Vec<LocalSession>)> {
    tokio::task::spawn_blocking(move || {
        let query = query.trim().to_owned();
        let as_path = Path::new(&query);
        if !query.is_empty() && as_path.exists() {
            return as_path
                .canonicalize()
                .ok()
                .filter(|real| real.metadata().is_ok_and(|m| m.is_file()))
                .map(|real| (String::new(), vec![candidate(source, real)]))
                .ok_or_else(|| Failure::usage(format!("`{query}` is not a transcript file")));
        }
        // A path-shaped query that names nothing refuses rather than
        // silently scanning the store.
        if query.contains('/')
            || Path::new(&query).extension().and_then(|e| e.to_str()) == Some("jsonl")
        {
            return Err(Failure::usage(format!(
                "no {} transcript at `{query}`",
                source.label()
            )));
        }
        Ok((query, discover(source, &super::home())))
    })
    .await
    .map_err(|error| Failure::transport(format!("the transcript scan failed: {error}")))?
}

/// The dump bytes a foreign pick produces — the file is bound-read
/// (`HANDOFF_TRANSCRIPT_BYTES_MAX + 1`) on a blocking task, regular
/// files only, translated locally, bounded again on the way out.
///
/// # Errors
/// Returns [`Failure`] when the file fails to read, is not a regular
/// file, or the translation refuses — all before anything provisions.
pub async fn import_payload(session: &LocalSession) -> Outcome<Vec<u8>> {
    let Some(source) = session.may_import else {
        return Err(Failure::usage("not a foreign transcript pick"));
    };
    let path = session.source_path.clone();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path)
            .map_err(|error| Failure::transport(format!("{}: {error}", path.display())))?;
        if !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err(Failure::usage(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        file.take(flyco_core::HANDOFF_TRANSCRIPT_BYTES_MAX + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| Failure::transport(format!("{}: {error}", path.display())))?;
        if bytes.len() as u64 > flyco_core::HANDOFF_TRANSCRIPT_BYTES_MAX {
            return Err(Failure::problem(
                Exit::Problem,
                "the transcript is over the handoff ceiling",
            ));
        }
        let text = String::from_utf8(bytes).map_err(|_| {
            Failure::usage(format!("the {} transcript is not UTF-8", source.label()))
        })?;
        translate(source, &text)
    })
    .await
    .map_err(|error| Failure::transport(format!("the transcript read failed: {error}")))?
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(input).ok()
}

fn encode_base64(input: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(input)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_sessions::LocalSession;
    use flyco_core::HarnessKind;
    use std::path::PathBuf;
    use std::time::SystemTime;

    const FOREIGN_CODEX: &str =
        include_str!("../../daemon/src/harness/may/testdata/foreign_codex.jsonl");
    const FOREIGN_CLAUDE: &str =
        include_str!("../../daemon/src/harness/may/testdata/foreign_claude.jsonl");
    const EXPECTED_CODEX: &str =
        include_str!("../../daemon/src/harness/may/testdata/foreign_codex.expected.jsonl");
    const EXPECTED_CLAUDE: &str =
        include_str!("../../daemon/src/harness/may/testdata/foreign_claude.expected.jsonl");

    /// Two dump lines are equal semantically: `content`, `attachments`
    /// and `reasoning` payloads are parsed JSON, not compared as strings.
    fn assert_dump_semantic(actual: &str, expected: &str) {
        let parse = |line: &str| serde_json::from_str::<Value>(line).expect("dump line parses");
        let mut actual_lines: Vec<Value> = actual.lines().map(parse).collect();
        let mut expected_lines: Vec<Value> = expected.lines().map(parse).collect();
        assert_eq!(
            actual_lines.len(),
            expected_lines.len(),
            "\nactual:\n{actual}\nexpected:\n{expected}"
        );
        let unnest = |record: &mut Value| {
            for key in ["content", "attachments", "reasoning"] {
                if let Some(raw) = record.get(key).and_then(Value::as_str)
                    && let Ok(parsed) = serde_json::from_str::<Value>(raw)
                {
                    record[key] = parsed;
                }
            }
            if let Some(raw) = record
                .get("content")
                .and_then(Value::as_object)
                .and_then(|c| c.get("arguments"))
                .and_then(Value::as_str)
                && let Ok(parsed) = serde_json::from_str::<Value>(raw)
            {
                record["content"]["arguments"] = parsed;
            }
            if let Some(list) = record.get("reasoning").and_then(Value::as_array) {
                let list = list.clone();
                for (i, state) in list.iter().enumerate() {
                    if let Some(payload) = state.get("payload").and_then(Value::as_str)
                        && let Ok(parsed) = serde_json::from_str::<Value>(payload)
                    {
                        record["reasoning"][i]["payload"] = parsed;
                    }
                }
            }
        };
        for record in actual_lines.iter_mut().chain(expected_lines.iter_mut()) {
            unnest(record);
        }
        assert_eq!(actual_lines, expected_lines);
    }

    #[test]
    fn codex_fixture_matches_the_expected_dump() {
        let dump = translate(MayImportSource::Codex, FOREIGN_CODEX).expect("translates");
        assert_dump_semantic(std::str::from_utf8(&dump).expect("utf8"), EXPECTED_CODEX);
    }

    #[test]
    fn claude_fixture_matches_the_expected_dump() {
        let dump = translate(MayImportSource::Claude, FOREIGN_CLAUDE).expect("translates");
        assert_dump_semantic(std::str::from_utf8(&dump).expect("utf8"), EXPECTED_CLAUDE);
    }

    #[test]
    fn codex_refusals_are_local() {
        // Malformed line.
        let err = translate(MayImportSource::Codex, "{\"type\":\"x\n").expect_err("refuses");
        assert!(err.text.contains("did not parse"), "{err:?}");
        // Agent-only: no user prompt.
        let agent_only = r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"talking to myself"}]}}"#;
        let err = translate(MayImportSource::Codex, agent_only).expect_err("refuses");
        assert!(err.text.contains("no conversation"), "{err:?}");
        // Mixed session ids.
        let mixed = r#"{"type":"session_meta","payload":{"id":"one"}}
{"type":"session_meta","payload":{"id":"two"}}"#;
        let err = translate(MayImportSource::Codex, mixed).expect_err("refuses");
        assert!(err.text.contains("more than one session"), "{err:?}");
        // A remote image refuses — nothing is fetched.
        let remote = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"},{"type":"input_image","image_url":"https://x/y.png"}]}}"#;
        let err = translate(MayImportSource::Codex, remote).expect_err("refuses");
        assert!(err.text.contains("not a data URL"), "{err:?}");
        // A Claude record fed to the codex importer parses but commits
        // nothing — refused, never merged.
        let err = translate(MayImportSource::Codex, FOREIGN_CLAUDE).expect_err("refuses");
        assert!(err.text.contains("no conversation"), "{err:?}");
    }

    #[test]
    fn claude_refusals_are_local() {
        // Torn parent.
        let torn = r#"{"uuid":"a","parentUuid":"missing","type":"user","timestamp":"t","message":{"role":"user","content":"hi"}}"#;
        let err = translate(MayImportSource::Claude, torn).expect_err("refuses");
        assert!(err.text.contains("parent chain is broken"), "{err:?}");
        // A cycle.
        let cycle = r#"{"uuid":"a","parentUuid":"b","type":"user","message":{"role":"user","content":"x"}}
{"uuid":"b","parentUuid":"a","type":"assistant","message":{"role":"assistant","content":[]}}"#;
        let err = translate(MayImportSource::Claude, cycle).expect_err("refuses");
        assert!(err.text.contains("loops"), "{err:?}");
        // Duplicate uuid.
        let dup = r#"{"uuid":"a","type":"user","message":{"role":"user","content":"x"}}
{"uuid":"a","type":"user","message":{"role":"user","content":"y"}}"#;
        let err = translate(MayImportSource::Claude, dup).expect_err("refuses");
        assert!(err.text.contains("repeats a record uuid"), "{err:?}");
        // Mixed session ids.
        let mixed = r#"{"uuid":"a","sessionId":"one","type":"user","message":{"role":"user","content":"x"}}
{"uuid":"b","sessionId":"two","parentUuid":"a","type":"assistant","message":{"role":"assistant","content":[]}}"#;
        let err = translate(MayImportSource::Claude, mixed).expect_err("refuses");
        assert!(err.text.contains("more than one session"), "{err:?}");
        // Agent-only.
        let agent_only = r#"{"uuid":"a","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"x"}]}}"#;
        let err = translate(MayImportSource::Claude, agent_only).expect_err("refuses");
        assert!(err.text.contains("no conversation"), "{err:?}");
    }

    /// The line ids+roles+stages a dump carries, in order.
    fn dump_shape(dump: &[u8]) -> Vec<String> {
        std::str::from_utf8(dump)
            .expect("utf8")
            .lines()
            .map(|line| {
                let record: Value = serde_json::from_str(line).expect("line parses");
                let role = record.get("role").and_then(Value::as_str).unwrap_or("-");
                let stage = record["content"]
                    .as_str()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|c| {
                        format!(
                            "{}{}",
                            c.get("stage").and_then(Value::as_str).unwrap_or(""),
                            c.get("id").and_then(Value::as_str).unwrap_or("")
                        )
                        .into()
                    })
                    .unwrap_or_default();
                format!("{role}:{stage}")
            })
            .collect()
    }

    /// codex: call a, call b, output b, private pair, call c, output c,
    /// then a prompt — start/end pairs stay consecutive in call order
    /// and the unanswered call seals as missing right behind its start.
    #[test]
    fn codex_results_pair_with_their_own_calls() {
        let input = r#"{"type":"session_meta","payload":{"id":"s"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"a","arguments":"{\"cmd\":\"one\"}"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"b","arguments":"{\"cmd\":\"two\"}"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"b","output":"two-out"}}
{"type":"response_item","payload":{"type":"function_call","name":"AskUserQuestion","call_id":"p","arguments":"{\"q\":\"shh\"}"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"p","output":"the answer"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c","arguments":"{\"cmd\":\"three\"}"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"three-out"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}}"#;
        let dump = translate(MayImportSource::Codex, input).expect("translates");
        let shape = dump_shape(&dump);
        assert_eq!(
            shape,
            [
                "-:",    // header
                "user:", // go
                "tool:starta",
                "tool:enda", // missing — sealed by the prompt
                "tool:startb",
                "tool:endb",
                "tool:startc",
                "tool:endc",
                "user:", // next
            ]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
            "
{}",
            std::str::from_utf8(&dump).unwrap_or("")
        );
        assert!(!String::from_utf8_lossy(&dump).contains("the answer"));
    }

    /// codex ordering when answers arrive before later calls — the
    /// end still lands directly behind its own start.
    #[test]
    fn codex_out_of_order_results_stay_consecutive() {
        let input = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"a","arguments":"{\"cmd\":\"one\"}"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"b","arguments":"{\"cmd\":\"two\"}"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c","arguments":"{\"cmd\":\"three\"}"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"b","output":"bee"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"a","output":"ay"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"cee"}}"#;
        let dump = translate(MayImportSource::Codex, input).expect("translates");
        let shape = dump_shape(&dump);
        assert_eq!(
            shape,
            [
                "-:",
                "user:",
                "tool:starta",
                "tool:enda",
                "tool:startb",
                "tool:endb",
                "tool:startc",
                "tool:endc",
            ]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
            "
{}",
            std::str::from_utf8(&dump).unwrap_or("")
        );
    }

    #[test]
    fn codex_call_lifecycle_refusals() {
        let user = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let call = |id: &str| {
            format!(
                r#"{{"type":"response_item","payload":{{"type":"function_call","name":"exec_command","call_id":"{id}","arguments":"{{}}"}}}}"#
            )
        };
        let out = |id: &str| {
            format!(
                r#"{{"type":"response_item","payload":{{"type":"function_call_output","call_id":"{id}","output":"x"}}}}"#
            )
        };

        // A repeated call id refuses.
        let err = translate(
            MayImportSource::Codex,
            &format!(
                "{user}
{}
{}",
                call("a"),
                call("a")
            ),
        )
        .expect_err("refuses");
        assert!(err.to_string().contains("repeats a call id"), "{err}");

        // An empty call id refuses — private calls included.
        let private_empty = r#"{"type":"response_item","payload":{"type":"function_call","name":"ask_user","arguments":"{}"}}"#;
        let err = translate(
            MayImportSource::Codex,
            &format!(
                "{user}
{private_empty}"
            ),
        )
        .expect_err("refuses");
        assert!(err.to_string().contains("no id"), "{err}");

        // A second output for the same call refuses.
        let err = translate(
            MayImportSource::Codex,
            &format!(
                "{user}
{}
{}
{}",
                call("a"),
                out("a"),
                out("a")
            ),
        )
        .expect_err("refuses");
        assert!(err.to_string().contains("repeats a tool result"), "{err}");

        // A result arriving after the next prompt is late — refuse.
        let prompt2 = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"two"}]}}"#;
        let err = translate(
            MayImportSource::Codex,
            &format!(
                "{user}
{}
{prompt2}
{}",
                call("a"),
                out("a")
            ),
        )
        .expect_err("refuses");
        assert!(err.to_string().contains("after the next prompt"), "{err}");

        // An orphan output — an id never called — is dropped, not counted.
        let dump = translate(
            MayImportSource::Codex,
            &format!(
                "{user}
{}
{}",
                call("a"),
                out("orphan")
            ),
        )
        .expect("translates");
        assert!(!String::from_utf8_lossy(&dump).contains("orphan"));
    }

    /// claude: parallel calls answer out of order; a private pair and
    /// a discarded orphan never reach the dump.
    #[test]
    fn claude_results_pair_with_their_own_calls() {
        let user = |u: &str, parent: Option<&str>, content: &str| {
            format!(
                r#"{{"uuid":"{u}","parentUuid":{},"type":"user","timestamp":"t-{u}","message":{{"role":"user","content":{content}}}}}"#,
                parent.map_or_else(|| "null".to_owned(), |p| format!("\"{p}\""))
            )
        };
        let assistant = |u: &str, parent: &str, uses: &[(&str, &str)]| {
            let blocks: Vec<String> = uses
                .iter()
                .map(|(id, name)| {
                    format!(r#"{{"type":"tool_use","id":"{id}","name":"{name}","input":{{}}}}"#)
                })
                .collect();
            format!(
                r#"{{"uuid":"{u}","parentUuid":"{parent}","type":"assistant","timestamp":"t-{u}","message":{{"role":"assistant","content":[{}]}}}}"#,
                blocks.join(",")
            )
        };
        let results = |u: &str, parent: &str, ids: &[&str]| {
            let blocks: Vec<String> = ids
                .iter()
                .map(|id| {
                    format!(r#"{{"type":"tool_result","tool_use_id":"{id}","content":"{id}-out"}}"#)
                })
                .collect();
            user(u, Some(parent), &format!("[{}]", blocks.join(",")))
        };
        let input = [
            user("u1", None, "\"go\""),
            assistant("a1", "u1", &[("t1", "Bash"), ("t2", "Bash")]),
            results("u2", "a1", &["t2", "t1", "orphan"]),
            assistant("a2", "u2", &[("t3", "AskUserQuestion")]),
            results("u3", "a2", &["t3"]),
            user("u4", Some("u3"), "\"again\""),
        ]
        .join(
            "
",
        );
        let dump = translate(MayImportSource::Claude, &input).expect("translates");
        let shape = dump_shape(&dump);
        assert_eq!(
            shape,
            [
                "-:",
                "user:",
                "tool:startt1",
                "tool:endt1",
                "tool:startt2",
                "tool:endt2",
                "user:", // again — private pair and orphan dropped
            ]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
            "
{}",
            std::str::from_utf8(&dump).unwrap_or("")
        );
    }

    #[test]
    fn claude_call_lifecycle_refusals() {
        let user = |u: &str, parent: Option<&str>| {
            format!(
                r#"{{"uuid":"{u}","parentUuid":{},"type":"user","message":{{"role":"user","content":"hi"}}}}"#,
                parent.map_or_else(|| "null".to_owned(), |p| format!("\"{p}\""))
            )
        };
        // A repeated call id refuses.
        let dup = [
            user("u1", None),
            r#"{"uuid":"a","parentUuid":"u1","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Bash","input":{}},{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#.to_owned(),
        ]
        .join("
");
        let err = translate(MayImportSource::Claude, &dup).expect_err("refuses");
        assert!(err.to_string().contains("repeats a call id"), "{err}");

        // A second result for one call refuses.
        let dup = [
            user("u1", None),
            r#"{"uuid":"a","parentUuid":"u1","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#.to_owned(),
            r#"{"uuid":"u2","parentUuid":"a","type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"},{"type":"tool_result","tool_use_id":"t","content":"y"}]}}"#.to_owned(),
        ]
        .join("
");
        let err = translate(MayImportSource::Claude, &dup).expect_err("refuses");
        assert!(err.to_string().contains("repeats a tool result"), "{err}");

        // A result answering after a real prompt has crossed is late.
        let late = [
            user("u1", None),
            r#"{"uuid":"a","parentUuid":"u1","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#.to_owned(),
            user("u2", Some("a")),
            r#"{"uuid":"u3","parentUuid":"u2","type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"}]}}"#.to_owned(),
        ]
        .join("
");
        let err = translate(MayImportSource::Claude, &late).expect_err("refuses");
        assert!(err.to_string().contains("after the next prompt"), "{err}");

        // An empty image source refuses — nothing silently skips.
        let bad = [
            user("u1", None),
            r#"{"uuid":"u2","parentUuid":"u1","type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"url","url":"https://x/y.png"}}]}}"#.to_owned(),
        ]
        .join("
");
        let err = translate(MayImportSource::Claude, &bad).expect_err("refuses");
        assert!(err.to_string().contains("not embedded data"), "{err}");
    }

    /// A scratch dir under the shared temp root — never the real HOME.
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("flyco-import-{tag}-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).expect("scratch");
        dir
    }

    /// Claude `tool_use` → inert terminal scripts, matching May's pinned
    /// importer — asserted here so both ports stay in step.
    #[test]
    fn claude_calls_map_to_pinned_scripts() {
        let call = |name: &str, input: Value| {
            let (_id, description, script) = claude_call("x", name, &input);
            (description, script)
        };

        let (description, script) = call(
            "Bash",
            json!({"command": "ls -la", "description": "list files"}),
        );
        assert_eq!(description, "list files");
        assert_eq!(script, "ls -la");

        let (description, _script) = call("Bash", json!({"command": "pwd"}));
        assert_eq!(description, "shell command");

        let (description, script) = call(
            "Read",
            json!({"file_path": "/tmp/a.txt", "offset": 10, "limit": 5}),
        );
        assert_eq!(description, "read /tmp/a.txt");
        assert_eq!(script, "sed -n '11,15p' '/tmp/a.txt'");

        // A limit without an offset is not a range — plain cat -n.
        let (_description, script) = call("Read", json!({"file_path": "/tmp/a.txt", "limit": 5}));
        assert_eq!(script, "cat -n '/tmp/a.txt'");

        let (description, script) = call(
            "Write",
            json!({"file_path": "/tmp/b.txt", "content": "body"}),
        );
        assert_eq!(description, "write /tmp/b.txt");
        assert!(script.contains("<<'MAY_IMPORT_EOF'"), "{script}");
        assert!(script.contains("\nbody\n"), "{script}");

        // Two sequential MultiEdit replacements, replace_all widening.
        let (description, script) = call(
            "MultiEdit",
            json!({"file_path": "/tmp/c.txt", "edits": [
                {"old_string": "a", "new_string": "b"},
                {"old_string": "c", "new_string": "d", "replace_all": true},
            ]}),
        );
        assert_eq!(description, "edit /tmp/c.txt");
        assert!(
            script.contains("s = s.replace(\"a\", \"b\", 1)"),
            "{script}"
        );
        assert!(
            script.contains("s = s.replace(\"c\", \"d\", -1)"),
            "{script}"
        );

        let (description, script) = call(
            "Grep",
            json!({"pattern": "needle", "glob": "*.rs", "-i": true, "path": "src"}),
        );
        assert_eq!(description, "grep needle");
        assert_eq!(script, "rg --line-number 'needle' --glob '*.rs' -i 'src'");

        let (description, script) = call("Glob", json!({"pattern": "*.toml", "path": "crates"}));
        assert_eq!(description, "glob *.toml");
        assert_eq!(script, "rg --files 'crates' --glob '*.toml'");

        let (description, script) = call("WebFetch", json!({"url": "https://x.test/y"}));
        assert_eq!(description, "webfetch");
        assert_eq!(script, "webfetch 'https://x.test/y'");

        let (description, script) = call("Task", json!({"prompt": "find things"}));
        assert_eq!(description, "Task (imported, not re-runnable)");
        assert!(script.starts_with("# Task"), "{script}");
    }

    #[test]
    fn discovery_scans_only_the_store_layout() {
        let scratch = scratch("discovery");
        let home = &scratch;

        // Claude: <project>/<id>.jsonl only — subagents/ is a directory,
        // a sibling depth-2 file outside projects/ never scans.
        let project = home.join(".claude/projects/proj-a");
        std::fs::create_dir_all(&project).expect("dir");
        std::fs::write(
            project.join("sess-one.jsonl"),
            r#"{"uuid":"u1","type":"user","message":{"role":"user","content":"real prompt"}}"#,
        )
        .expect("write");
        let nested = project.join("subagents");
        std::fs::create_dir_all(&nested).expect("dir");
        std::fs::write(
            nested.join("nested.jsonl"),
            r#"{"uuid":"x","type":"user","message":{"role":"user","content":"nested"}}"#,
        )
        .expect("write");
        #[cfg(unix)]
        {
            // A symlinked project directory loops forever if followed.
            std::os::unix::fs::symlink(&project, project.join("loop")).expect("link");
        }
        let found = discover(MayImportSource::Claude, home);
        let ids: Vec<&str> = found.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, ["sess-one"]);
        assert_eq!(found[0].title, "real prompt");

        // Codex: sessions/<y>/<m>/<d>/rollout-*.jsonl only.
        let day = home.join(".codex/sessions/2026/10/26");
        std::fs::create_dir_all(&day).expect("dir");
        std::fs::write(
            day.join("rollout-x.jsonl"),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"codex prompt"}]}}"#,
        )
        .expect("write");
        std::fs::write(
            home.join(".codex/stray.jsonl"),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"stray"}]}}"#,
        )
        .expect("write");
        let found = discover(MayImportSource::Codex, home);
        let ids: Vec<&str> = found.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, ["rollout-x"]);
        assert_eq!(found[0].title, "codex prompt");
        std::fs::remove_dir_all(&scratch).ok();
    }

    #[tokio::test]
    async fn candidates_resolve_paths_and_queries() {
        let scratch = scratch("candidates");
        let file = scratch.join("rollout-t.jsonl");
        std::fs::write(
            &file,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
        )
        .expect("write");

        // A real file resolves to itself — the picker filter clears.
        let (query, picks) = candidates(
            MayImportSource::Codex,
            file.to_str().expect("path").to_owned(),
        )
        .await
        .expect("resolves");
        assert_eq!(query.len(), 0);
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].may_import, Some(MayImportSource::Codex));

        // A missing or non-file path-shaped query is an error, never a
        // scan fallback.
        let err = candidates(
            MayImportSource::Claude,
            scratch
                .join("nope.jsonl")
                .to_str()
                .expect("path")
                .to_owned(),
        )
        .await
        .expect_err("refuses");
        assert!(
            err.to_string().contains("no Claude Code transcript"),
            "{err}"
        );
        let err = candidates(MayImportSource::Claude, "missing/some".to_owned())
            .await
            .expect_err("refuses");
        assert!(
            err.to_string().contains("no Claude Code transcript"),
            "{err}"
        );
        std::fs::remove_dir_all(&scratch).ok();
    }

    #[tokio::test]
    async fn a_non_regular_file_never_imports() {
        // A directory as the chosen transcript is a hard refusal before
        // any upload.
        let scratch = scratch("nonregular");
        let session = LocalSession {
            harness: HarnessKind::May,
            session_id: "dir".to_owned(),
            source_path: scratch.clone(),
            cwd: None,
            modified: SystemTime::UNIX_EPOCH,
            title: "x".to_owned(),
            may_import: Some(MayImportSource::Codex),
        };
        let err = import_payload(&session).await.expect_err("refuses");
        assert!(err.to_string().contains("not a regular file"), "{err}");
        std::fs::remove_dir_all(&scratch).ok();
    }

    #[test]
    fn an_import_pick_carries_the_synthetic_source() {
        // resume_to_cloud names import-* — never a foreign session id.
        assert_eq!(MayImportSource::Codex.synthetic_id(), "import-codex");
        assert_eq!(MayImportSource::Claude.synthetic_id(), "import-claude");
    }
}
