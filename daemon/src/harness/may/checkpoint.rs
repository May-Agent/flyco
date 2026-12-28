//! The May session's own durable history — `session_context_snapshots`
//! plus every `session_transcript_entries` row (the seqs the snapshot
//! already folded in too: May needs them to rewind past a stale
//! checkpoint) and the visible `messages` records, all read in one
//! consistent transaction.
//!
//! Read and restored session-scoped through tiny `python3 -I` helpers
//! running as the session's agent user. The JSONL the helpers speak is
//! the dump itself; what rides the control plane is a chunked form of
//! it — base64 slices under one snapshot id per upload — so a torn tail
//! never lands as a partial dump and the byte ceiling each batch keeps
//! is honored.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use flyco_core::may::MayModes;

use crate::control::rest::{ControlApi, ControlApiError, HttpControlApi};
use crate::privilege::AgentUser;

use super::MayError;

/// `python3 -I`, reading the checkpoint, every transcript entry and the
/// visible messages of one session id out of `history.db`.
const READ_CHECKPOINT: &str = include_str!("scripts/read_checkpoint.py");

/// `python3 -I`, writing that same JSONL into `history.db` under a new
/// session id, in one transaction.
const RESTORE_CHECKPOINT: &str = include_str!("scripts/restore_checkpoint.py");

/// `python3 -I`, reading one session's archive-relevant row out of
/// `history.db` — the flag itself, its freshness marker and the message
/// head.
const HISTORY_STATE: &str = include_str!("scripts/history_state.py");

/// The transcript stream a session's May checkpoint rides under.
const CHECKPOINT_STREAM: &str = "may-checkpoint";

/// The mark "skip unchanged" compares — the first line of a
/// `read_checkpoint.py` dump: a `checkpoint` header's own values or a
/// `history` header's `applied_seq: -1` + the session's `updated_at`.
#[derive(serde::Deserialize)]
struct CheckpointMark {
    /// May's own `-1` means "no transcript entries yet" — signed like
    /// the column it comes from.
    applied_seq: i64,
    updated_at: String,
}

/// A python3 child that cannot answer in time.
const HELPER_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// A checkpoint dump read from `history.db`: the raw JSONL and the mark
/// "skip unchanged" compares against.
pub struct CheckpointDump {
    /// The checkpoint's `applied_seq` — which transcript entries it
    /// already folded in; `-1` is May's own "none yet".
    pub applied_seq: i64,
    /// Its `updated_at` — the timestamp the next dump is compared on.
    pub updated_at: String,
    /// The JSONL verbatim — what the stream stores and the restore
    /// helper reads back.
    pub jsonl: Vec<u8>,
}

impl core::fmt::Debug for CheckpointDump {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The blob is opaque session state — Debug names the mark only.
        f.debug_struct("CheckpointDump")
            .field("applied_seq", &self.applied_seq)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

/// The path May keeps `history.db` at under its home.
#[must_use]
pub fn history_db(home: &Path) -> PathBuf {
    home.join(".may").join("history.db")
}

/// An attachment a rewound prompt held, as the native record reads it —
/// the client only ever names it through the handle a rewind minted;
/// contents are never copied off the daemon's own record.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct RestoredRecord {
    /// May's attachment id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The attachment kind — `text` inline or a stored upload.
    #[serde(rename = "type")]
    pub kind: String,
    /// The daemon-served URL — empty on an inline mention.
    #[serde(default)]
    pub url: String,
    /// An inline mention's content.
    #[serde(default)]
    pub text_content: Option<String>,
}

// The record's `Debug` never shows the record it stands for — a URL
// is a served path into the session's files, a mention's content is
// the prompt's own text.
impl std::fmt::Debug for RestoredRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestoredRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("url", &"[redacted]")
            .field("text_content", &"[redacted]")
            .finish()
    }
}

/// What a matched user row holds — its attachment records and the
/// prompt count a successful rewind should leave behind.
#[derive(Debug, Clone, serde::Deserialize)]
pub(super) struct RestoredTarget {
    /// How many user rows sit strictly before the target — the count a
    /// real cut leaves.
    #[serde(default)]
    pub prompts: u64,
    /// The row's own attachment records.
    #[serde(default)]
    pub attachments: Vec<RestoredRecord>,
}

/// The session row pieces the History view's identity rides on — what
/// `scripts/history_state.py` prints: the flag, the row's freshness
/// marker and the newest message id.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct HistoryState {
    /// Whether the session sits archived.
    pub archived: bool,
    /// The row's own `updated_at` — every write the daemon makes moves it.
    pub updated_at: String,
    /// The newest message row — `None` on a session with no visible rows.
    pub head: Option<i64>,
    /// Whether the session is pinned.
    pub pinned: bool,
    /// The folder the session sits in, when any.
    pub folder: Option<String>,
    /// The uncommitted queue — `(id, state)` rows, never content: a
    /// confirmation minted on another queue refuses.
    #[serde(default)]
    pub queue: Vec<(i64, String)>,
    /// How many user prompts the session holds.
    #[serde(default)]
    pub prompts: u64,
    /// The attachments a named user row holds — present only when the
    /// lookup named a real user row. Kept out of the serialized state
    /// so a revision or hash never fingerprints contents.
    #[serde(skip_serializing, default)]
    pub target: Option<RestoredTarget>,
}

// Same rule as `RestoredRecord` — a log line may carry the view's
// shape, never what the target row held.
impl std::fmt::Debug for HistoryState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryState")
            .field("archived", &self.archived)
            .field("updated_at", &self.updated_at)
            .field("head", &self.head)
            .field("pinned", &self.pinned)
            .field("folder", &self.folder)
            .field("queue", &self.queue.len())
            .field("prompts", &self.prompts)
            .field("target", &self.target.is_some())
            .finish()
    }
}

impl HistoryState {
    /// The view's opaque identity — this open, this session and the
    /// state the read saw; a panel quoting anything else is stale.
    pub(super) fn revision(&self, instance: &str, session: &str) -> String {
        super::work::identity_of(&serde_json::json!([instance, session, self]))
    }
}

/// `session_id`'s archive-relevant state — a session `history.db` never
/// heard of is an error, never a guessed row.
///
/// # Errors
///
/// Returns [`MayError`] when the helper fails or the session is unknown.
pub(super) async fn history_state(
    home: &Path,
    session_id: &str,
    target: Option<i64>,
    agent: Option<&AgentUser>,
) -> Result<HistoryState, MayError> {
    let mut args = vec![
        history_db(home).to_string_lossy().into_owned(),
        session_id.to_owned(),
    ];
    if let Some(row) = target {
        args.push(row.to_string());
    }
    let stdout = run_helper(HISTORY_STATE, &args, Vec::new(), home, agent).await?;
    serde_json::from_slice(&stdout).map_err(|source| MayError::Malformed {
        context: "the history-state helper printed no state",
        source,
    })
}

/// The header's flag, typed — an `archived` that is not a bool is a
/// malformed dump, never silently `false`.
#[derive(serde::Deserialize)]
struct ArchiveHeader {
    /// The flag; absent on dumps predating the field.
    #[serde(default)]
    archived: bool,
}

/// The `archived` flag a dump's header carried — absent on dumps
/// predating the field, so they default to `false`.
///
/// # Errors
///
/// Returns [`MayError`] when the first line is not a header or its flag
/// is malformed — checked before any restore writes.
pub fn dump_archived(dump: &[u8]) -> Result<bool, MayError> {
    let line = dump
        .split(|byte| *byte == b'\n')
        .next()
        .filter(|line| !line.is_empty())
        .ok_or_else(|| MayError::Protocol("the dump carried no header".to_owned()))?;
    let header: ArchiveHeader =
        serde_json::from_slice(line).map_err(|source| MayError::Malformed {
            context: "the dump's header did not parse",
            source,
        })?;
    Ok(header.archived)
}

/// One `python3 -I` helper run — as the agent user when the session runs
/// unprivileged, so a file inside the agent's own home is never written
/// by a root that follows its links.
async fn run_helper(
    script: &str,
    args: &[String],
    stdin: Vec<u8>,
    home: &Path,
    agent: Option<&AgentUser>,
) -> Result<Vec<u8>, MayError> {
    let mut command = tokio::process::Command::new("python3");
    command.arg("-I").arg("-c").arg(script);
    command.args(args);
    // No stderr capture — the helper's error text would carry whatever
    // it ran against, and nothing here needs it.
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match agent {
        Some(user) => user.apply_tokio_command(
            &mut command,
            [
                ("HOME".to_owned(), home.to_string_lossy().into_owned()),
                ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
            ],
        ),
        None => {
            command.env("HOME", home);
        }
    }
    let mut child = command.spawn().map_err(|source| MayError::Daemon {
        context: "python3 could not run the checkpoint helper",
        source,
    })?;
    let mut feed = child.stdin.take().expect("stdin piped");
    let feeding = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt as _;
        let _ = feed.write_all(&stdin).await;
        let _ = feed.shutdown().await;
    });
    let output =
        if let Ok(output) = tokio::time::timeout(HELPER_BUDGET, child.wait_with_output()).await {
            output.map_err(|source| MayError::Daemon {
                context: "the checkpoint helper never reported",
                source,
            })?
        } else {
            feeding.abort();
            return Err(MayError::Daemon {
                context: "the checkpoint helper took too long",
                source: std::io::Error::from(std::io::ErrorKind::TimedOut),
            });
        };
    let _ = feeding.await;
    if !output.status.success() {
        return Err(MayError::Internal(format!(
            "the checkpoint helper failed with status {}",
            output.status
        )));
    }
    Ok(output.stdout)
}

/// `session_id`'s checkpoint dump — a snapshot or a `history` header
/// when only transcript rows remain — or `None` when the db never heard
/// of the id at all.
///
/// # Errors
///
/// Returns [`MayError`] when the helper cannot run or its dump does not
/// parse.
pub async fn read(
    home: &Path,
    session_id: &str,
    agent: Option<&AgentUser>,
) -> Result<Option<CheckpointDump>, MayError> {
    let db = history_db(home);
    if !db.exists() {
        return Ok(None);
    }
    let stdout = run_helper(
        READ_CHECKPOINT,
        &[db.to_string_lossy().into_owned(), session_id.to_owned()],
        Vec::new(),
        home,
        agent,
    )
    .await?;
    if stdout.is_empty() {
        return Ok(None);
    }
    let first = stdout
        .split(|byte| *byte == b'\n')
        .find(|line| !line.is_empty())
        .ok_or_else(|| MayError::Internal("the checkpoint dump was empty".to_owned()))?;
    let mark: CheckpointMark =
        serde_json::from_slice(first).map_err(|source| MayError::Malformed {
            context: "the checkpoint helper's first line did not parse",
            source,
        })?;
    Ok(Some(CheckpointDump {
        applied_seq: mark.applied_seq,
        updated_at: mark.updated_at,
        jsonl: stdout,
    }))
}

/// Writes `dump`'s lines into `history.db` under `session_id` — the NEW
/// id the local daemon issued — in one transaction.
///
/// # Errors
///
/// Returns [`MayError`] when the helper cannot run or reports a failure.
pub async fn restore(
    home: &Path,
    session_id: &str,
    dump: &[u8],
    agent: Option<&AgentUser>,
) -> Result<(), MayError> {
    let db = history_db(home);
    run_helper(
        RESTORE_CHECKPOINT,
        &[db.to_string_lossy().into_owned(), session_id.to_owned()],
        dump.to_vec(),
        home,
        agent,
    )
    .await?;
    Ok(())
}

/// The checkpoint stream's name — one per flyco session, so a
/// provisioning on another machine reads exactly this session's dump.
#[must_use]
pub const fn stream() -> &'static str {
    CHECKPOINT_STREAM
}

/// One chunk's slice of the dump — the part ceiling keeps every batch
/// under the 512KiB the control plane accepts per append.
const CHUNK_DATA_BYTES: usize = 360 * 1024;

/// One transcript batch's body: a base64 slice of the dump, addressed to
/// the snapshot it belongs to so a torn tail is detectable.
#[derive(serde::Serialize, serde::Deserialize)]
struct Chunk {
    snapshot: uuid::Uuid,
    part: usize,
    last: bool,
    data: String,
}

/// `dump` as the JSONL chunk lines one upload appends — a fresh snapshot
/// id, base64 parts of the raw dump, the last chunk flagged.
#[must_use]
pub fn chunk_lines(dump: &[u8]) -> Vec<String> {
    use base64::Engine as _;
    let snapshot = uuid::Uuid::new_v4();
    let parts: Vec<&[u8]> = dump.chunks(CHUNK_DATA_BYTES).collect();
    let last = parts.len().saturating_sub(1);
    parts
        .iter()
        .enumerate()
        .map(|(part, slice)| {
            let line = serde_json::to_string(&Chunk {
                snapshot,
                part,
                last: part == last,
                data: base64::engine::general_purpose::STANDARD.encode(slice),
            })
            .expect("a chunk serializes");
            format!("{line}\n")
        })
        .collect()
}

/// The stored stream's latest COMPLETE snapshot — every line a typed
/// [`Chunk`], every part of the winning snapshot present and contiguous.
/// A torn tail falls back to the snapshot before it; a line that is not
/// a well-formed chunk rejects the whole stream rather than guess at
/// which snapshot it belonged to.
///
/// # Errors
///
/// Returns [`MayError::Malformed`] when a stored line does not parse as
/// a checkpoint chunk.
pub fn decode(batches: &[u8]) -> Result<Option<Vec<u8>>, MayError> {
    let mut last_complete: Option<Vec<u8>> = None;
    let mut current: Option<(uuid::Uuid, std::collections::BTreeMap<usize, String>, usize)> = None;
    for line in batches.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let chunk: Chunk = serde_json::from_slice(line).map_err(|source| MayError::Malformed {
            context: "a stored checkpoint batch did not parse",
            source,
        })?;
        match &mut current {
            Some((snapshot, parts, last_part)) if *snapshot == chunk.snapshot => {
                parts.insert(chunk.part, chunk.data);
                if chunk.last {
                    *last_part = chunk.part;
                }
            }
            slot => {
                if let Some((_, parts, last_part)) = slot.take()
                    && let Some(dump) = finish_snapshot(parts, last_part)?
                {
                    last_complete = Some(dump);
                }
                let mut parts = std::collections::BTreeMap::new();
                let mut last_part = usize::MAX;
                parts.insert(chunk.part, chunk.data.clone());
                if chunk.last {
                    last_part = chunk.part;
                }
                *slot = Some((chunk.snapshot, parts, last_part));
            }
        }
    }
    if let Some((_, parts, last_part)) = current
        && let Some(dump) = finish_snapshot(parts, last_part)?
    {
        last_complete = Some(dump);
    }
    Ok(last_complete)
}

/// One snapshot's parts joined — `None` when the snapshot is not whole:
/// a missing part or no `last` marker means the upload was torn.
fn finish_snapshot(
    parts: std::collections::BTreeMap<usize, String>,
    last_part: usize,
) -> Result<Option<Vec<u8>>, MayError> {
    use base64::Engine as _;
    if last_part == usize::MAX
        || parts.len() != last_part + 1
        || !parts.keys().copied().eq(0..=last_part)
    {
        return Ok(None);
    }
    let mut dump = Vec::new();
    for (part, data) in parts {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| MayError::Internal(format!("checkpoint part {part} was not base64")))?;
        dump.extend_from_slice(&decoded);
    }
    Ok(Some(dump))
}

/// The flyco record a dump carries the session's modes under — unknown
/// to May's restore (which writes only `checkpoint`/`entry` rows), so it
/// survives the dump's journey without ever confusing `history.db`.
#[derive(serde::Serialize, serde::Deserialize)]
struct ModesRecord {
    /// Always `"flyco_modes"`.
    #[serde(rename = "type")]
    kind: std::borrow::Cow<'static, str>,
    /// The modes in effect when the dump was captured.
    modes: MayModes,
}

/// The modes record type tag.
const MODES_RECORD: &str = "flyco_modes";

/// The flyco record a dump carries the session's task list under —
/// `flyco_tasks`, the same envelope the modes record uses.
#[derive(serde::Serialize, serde::Deserialize)]
struct TasksRecord {
    /// Always `"flyco_tasks"`.
    #[serde(rename = "type")]
    kind: std::borrow::Cow<'static, str>,
    /// The task list's content when the dump was captured.
    content: String,
}

/// The tasks record type tag.
const TASKS_RECORD: &str = "flyco_tasks";

/// Appends `modes` to `dump` as a trailing `flyco_modes` record — the
/// modes a restore reapplies on another machine, since May's own
/// checkpoint does not carry them.
///
/// # Panics
///
/// Never — serialization of a `MayModes` is infallible.
pub fn append_modes(dump: &mut Vec<u8>, modes: &MayModes) {
    if !dump.ends_with(b"\n") {
        dump.push(b'\n');
    }
    dump.extend_from_slice(
        serde_json::to_string(&ModesRecord {
            kind: std::borrow::Cow::Borrowed(MODES_RECORD),
            modes: modes.clone(),
        })
        .expect("a modes record serializes")
        .as_bytes(),
    );
    dump.push(b'\n');
}

/// The last `flyco_modes` record in `dump` — the modes a restore
/// reapplies. `None` when the dump predates mode persistence.
///
/// # Errors
///
/// A line tagged `flyco_modes` that does not parse is a corrupt record —
/// an error, never silently dropped: replaying nothing when a record
/// exists would quietly lose the session's modes.
pub fn modes_record(dump: &[u8]) -> Result<Option<MayModes>, MayError> {
    let mut modes = None;
    for line in dump
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            // Rows that are not flyco's are May's own records — parsed
            // only far enough to ask whether they tag as ours.
            continue;
        };
        if value.get("type").and_then(|kind| kind.as_str()) != Some(MODES_RECORD) {
            continue;
        }
        let record: ModesRecord = serde_json::from_value(value)
            .map_err(|error| MayError::Protocol(format!("a corrupt modes record: {error}")))?;
        // The newest record wins — it describes the modes the dump's
        // tail ran under.
        modes = Some(record.modes);
    }
    Ok(modes)
}

/// Appends the session's task list to `dump` as a trailing
/// `flyco_tasks` record — the list a restore rewrites on another
/// machine through the native PUT.
///
/// # Panics
///
/// Never — serialization of a `TasksRecord` is infallible.
pub fn append_tasks(dump: &mut Vec<u8>, content: &str) {
    if !dump.ends_with(b"\n") {
        dump.push(b'\n');
    }
    dump.extend_from_slice(
        serde_json::to_string(&TasksRecord {
            kind: std::borrow::Cow::Borrowed(TASKS_RECORD),
            content: content.to_owned(),
        })
        .expect("a tasks record serializes")
        .as_bytes(),
    );
    dump.push(b'\n');
}

/// The last `flyco_tasks` record in `dump` — the task list a restore
/// rewrites. `None` when the dump predates task persistence.
///
/// # Errors
///
/// A line tagged `flyco_tasks` that does not parse is a corrupt record —
/// an error, never silently dropped.
pub fn tasks_record(dump: &[u8]) -> Result<Option<String>, MayError> {
    let mut content = None;
    for line in dump
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("type").and_then(|kind| kind.as_str()) != Some(TASKS_RECORD) {
            continue;
        }
        let record: TasksRecord = serde_json::from_value(value)
            .map_err(|error| MayError::Protocol(format!("a corrupt tasks record: {error}")))?;
        content = Some(record.content);
    }
    Ok(content)
}

/// The sha2 digest an unchanged dump's upload is skipped on — entries
/// appended after the mark change it too, which the old `(applied_seq,
/// updated_at)` compare could miss.
#[must_use]
pub fn digest(dump: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(dump).into()
}

/// Appends `dump`'s chunks as the stream's next batches — `next`
/// advances one per accepted put, so a refusal mid-upload still leaves
/// the caller holding the batch the next append must number from: the
/// torn tail is real rows in the stream, and [`decode`] reads it as
/// incomplete rather than as a partial dump.
///
/// # Errors
///
/// Returns [`ControlApiError`] when the control plane refuses a batch;
/// `next` then counts the puts that landed — the caller cannot tell a
/// failed put from one that landed unacknowledged, so it must not reuse
/// the number.
pub async fn upload(
    api: &HttpControlApi,
    next: &mut u64,
    dump: &[u8],
) -> Result<(), ControlApiError> {
    for line in chunk_lines(dump) {
        api.put_transcript_batch(CHECKPOINT_STREAM, *next, line.into_bytes())
            .await?;
        *next += 1;
    }
    Ok(())
}

/// The stored stream — the batch count a resuming daemon numbers its
/// next append from, and the body [`decode`] picks the latest complete
/// snapshot out of.
///
/// # Errors
///
/// Returns [`ControlApiError`] when the control plane refuses the read.
pub async fn download(api: &HttpControlApi) -> Result<Option<(u64, Vec<u8>)>, ControlApiError> {
    let read = api.get_transcript(CHECKPOINT_STREAM).await?;
    if read.batches == 0 || read.body.is_empty() {
        return Ok(None);
    }
    Ok(Some((read.batches, read.body)))
}
