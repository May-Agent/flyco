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
/// visible messages of one session id out of `history.db` — plus the
/// stored files committed user attachments name. The shared module is
/// prepended, not imported: `python3 -I -c` sees one script.
const READ_CHECKPOINT: &str = concat!(
    include_str!("scripts/checkpoint_files.py"),
    include_str!("scripts/read_checkpoint.py")
);

/// `python3 -I`, writing that same JSONL into `history.db` under a new
/// session id, in one transaction — and installing the dump's files.
const RESTORE_CHECKPOINT: &str = concat!(
    include_str!("scripts/checkpoint_files.py"),
    include_str!("scripts/restore_checkpoint.py")
);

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
pub(super) async fn run_helper(
    script: &str,
    args: &[String],
    stdin: Vec<u8>,
    home: &Path,
    agent: Option<&AgentUser>,
) -> Result<Vec<u8>, MayError> {
    let mut command = tokio::process::Command::new("python3");
    command.arg("-I").arg("-c").arg(script);
    command.args(args);
    run_private(command, stdin, home, agent).await
}

/// One bounded helper under the same uid and home as May. Private input
/// travels only on stdin; the caller decodes an allowlisted response.
pub(super) async fn run_private(
    mut command: tokio::process::Command,
    stdin: Vec<u8>,
    home: &Path,
    agent: Option<&AgentUser>,
) -> Result<Vec<u8>, MayError> {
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
        context: "could not run the May home helper",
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
                context: "the May home helper never reported",
                source,
            })?
        } else {
            feeding.abort();
            return Err(MayError::Daemon {
                context: "the May home helper took too long",
                source: std::io::Error::from(std::io::ErrorKind::TimedOut),
            });
        };
    let _ = feeding.await;
    if !output.status.success() {
        return Err(MayError::Internal(format!(
            "the May home helper failed with status {}",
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
        &[
            db.to_string_lossy().into_owned(),
            session_id.to_owned(),
            super::turns::MAX_UPLOAD_BYTES.to_string(),
        ],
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
        &[
            db.to_string_lossy().into_owned(),
            session_id.to_owned(),
            super::turns::MAX_UPLOAD_BYTES.to_string(),
        ],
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

/// Each COMPLETE snapshot in the stored stream, visited in order —
/// every line a typed [`Chunk`], every part of each snapshot present,
/// contiguous and unique. A torn tail is real rows in the stream and
/// contributes nothing: its bytes never index, and the snapshot before
/// it is what wins. A line that is not a well-formed chunk, a repeated
/// part or a second `last` inside one snapshot rejects the stream
/// rather than guess at the framing.
///
/// # Errors
///
/// Returns [`MayError::Malformed`] when a stored line does not parse as
/// a checkpoint chunk or one snapshot's framing is corrupt.
fn visit_complete(
    batches: &[u8],
    mut visit: impl FnMut(Vec<u8>) -> Result<(), MayError>,
) -> Result<(), MayError> {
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
                if parts.insert(chunk.part, chunk.data).is_some()
                    || (chunk.last && *last_part != usize::MAX)
                {
                    return Err(MayError::Protocol(
                        "a stored checkpoint snapshot repeated a part".to_owned(),
                    ));
                }
                if chunk.last {
                    *last_part = chunk.part;
                }
            }
            slot => {
                if let Some((_, parts, last_part)) = slot.take()
                    && let Some(dump) = finish_snapshot(parts, last_part)?
                {
                    visit(dump)?;
                }
                let mut parts = std::collections::BTreeMap::new();
                let last_part = if chunk.last { chunk.part } else { usize::MAX };
                parts.insert(chunk.part, chunk.data);
                *slot = Some((chunk.snapshot, parts, last_part));
            }
        }
    }
    if let Some((_, parts, last_part)) = current
        && let Some(dump) = finish_snapshot(parts, last_part)?
    {
        visit(dump)?;
    }
    Ok(())
}

/// The stored stream's latest COMPLETE snapshot as its restore-ready
/// dump — `flyco_file` references (data stripped by the wire dedup)
/// re-materialized from the data the stream's earlier complete
/// snapshots carried. A reference whose bytes the stream never durably
/// held is an error, never a guessed file; a torn snapshot's bytes
/// never donate.
///
/// # Errors
///
/// Returns [`MayError::Malformed`] when a stored line does not parse as
/// a checkpoint chunk, and [`MayError::Protocol`] when a `flyco_file`
/// reference cannot be resolved or a record is malformed.
pub fn decode(batches: &[u8]) -> Result<Option<Vec<u8>>, MayError> {
    let mut durable = DurableFiles::new();
    let mut winner: Option<Vec<u8>> = None;
    let mut have = std::collections::HashSet::new();
    visit_complete(batches, |dump| {
        // Every complete snapshot's own data lands in the durable map
        // BEFORE it is counted: references inside the winning dump may
        // name data from ANY earlier complete snapshot, including its
        // own full-data records. `have` carries the digests already
        // seen across snapshots, so a reference can never reach
        // forward.
        visit_file_records(&dump, &mut have, |sha256, data| {
            durable.data.insert(sha256, data);
            Ok(())
        })?;
        winner = Some(dump);
        Ok(())
    })?;
    winner.map(|dump| durable.expand(dump)).transpose()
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

/// The `type` tag a `flyco_file` dump line carries.
const FILE_RECORD: &str = "flyco_file";

/// The compact prefix the read helper emits — the record's `type` is
/// its first field, so a byte-prefix check gates the real parse. A
/// message line is never substring-matched for content.
const FILE_PREFIX: &[u8] = b"{\"type\":\"flyco_file\"";

/// One `flyco_file` dump record — the stored leaf, its digest, and the
/// bytes when the record carries them (the wire dedup's references
/// carry none). No `Debug`: the record names file contents.
#[derive(serde::Serialize, serde::Deserialize)]
struct FileRecord {
    /// Always `"flyco_file"`.
    #[serde(rename = "type")]
    kind: String,
    /// The stored name under the session's `files` directory.
    leaf: String,
    /// The lowercase hex digest the references resolve on.
    sha256: String,
    /// The base64 bytes — absent on a dedup reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
}

/// The largest base64 a `flyco_file` may carry — checked before any
/// decode: one stored upload, never more.
const FILE_DATA_B64_LIMIT: usize = 4 * super::turns::MAX_UPLOAD_BYTES.div_ceil(3);

/// Every `flyco_file` line one complete snapshot carries, visited in
/// order — `have` is the digests with data seen so far (within this
/// snapshot and all earlier durable ones). A data record's bytes are
/// length-checked, decoded and digest-verified before `have` and
/// `on_data` see them; a reference must name a digest already seen —
/// a forward reference is an error, never a guess.
fn visit_file_records(
    dump: &[u8],
    have: &mut std::collections::HashSet<String>,
    mut on_data: impl FnMut(String, String) -> Result<(), MayError>,
) -> Result<(), MayError> {
    use base64::Engine as _;
    use sha2::Digest as _;
    for line in dump.split(|byte| *byte == b'\n') {
        if !line.starts_with(FILE_PREFIX) {
            continue;
        }
        let record: FileRecord =
            serde_json::from_slice(line).map_err(|source| MayError::Malformed {
                context: "a stored file record did not parse",
                source,
            })?;
        if record.kind != FILE_RECORD {
            return Err(MayError::Protocol(
                "a file record's type tag did not match".to_owned(),
            ));
        }
        match record.data {
            Some(data) => {
                if data.len() > FILE_DATA_B64_LIMIT {
                    return Err(MayError::Protocol(
                        "a stored file exceeded the upload limit".to_owned(),
                    ));
                }
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(&data)
                    .map_err(|_| {
                        MayError::Protocol("a stored file's bytes were not base64".to_owned())
                    })?;
                if decoded.len() > super::turns::MAX_UPLOAD_BYTES {
                    return Err(MayError::Protocol(
                        "a stored file exceeded the upload limit".to_owned(),
                    ));
                }
                let digest = sha2::Sha256::digest(&decoded);
                if record.sha256 != format!("{digest:x}") {
                    return Err(MayError::Protocol(
                        "a stored file's digest did not match".to_owned(),
                    ));
                }
                have.insert(record.sha256.clone());
                on_data(record.sha256, data)?;
            }
            None => {
                if !have.contains(&record.sha256) {
                    return Err(MayError::Protocol(
                        "a file reference names bytes no earlier line carried".to_owned(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The digests of stored-file contents that already crossed the stream
/// durably — scoped to one Driver; the bytes themselves never linger.
#[derive(Default)]
pub(super) struct FileIndex {
    /// Lowercase hex digests confirmed present in complete snapshots.
    known: std::collections::HashSet<String>,
}

impl FileIndex {
    /// The index's empty state — a fresh driver knows nothing durable.
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Digests the stored stream already holds — folded over every
    /// COMPLETE snapshot in order; a torn tail's bytes never donate,
    /// and only digests are kept — the stream's bytes never linger in
    /// the driver. The index is replaced only once the whole stream
    /// folded cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when a stored chunk or a file record is
    /// corrupt — the index is left untouched.
    pub(super) fn seed(&mut self, batches: &[u8]) -> Result<(), MayError> {
        let mut known = std::collections::HashSet::new();
        visit_complete(batches, |dump| {
            visit_file_records(&dump, &mut known, |_, _| Ok(()))
        })?;
        self.known = known;
        Ok(())
    }

    /// `jsonl` minus the file bytes the stream already has — a record
    /// whose digest is known (or already sent once inside this same
    /// dump) is rewritten to its reference form; everything else is
    /// copied byte-for-byte. `included` is the digests this upload's
    /// bytes carry — confirmed only after every chunk lands.
    ///
    /// # Errors
    ///
    /// Returns [`MayError::Malformed`] when a `flyco_file` line does
    /// not parse — a corrupt record is never silently passed through.
    pub(super) fn prepare<'a>(
        &self,
        jsonl: &'a [u8],
    ) -> Result<(std::borrow::Cow<'a, [u8]>, Vec<String>), MayError> {
        let mut compact: Option<Vec<u8>> = None;
        let mut included = Vec::new();
        let mut sent = std::collections::HashSet::new();
        let mut offset = 0usize;
        for chunk in jsonl.split_inclusive(|byte| *byte == b'\n') {
            let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
            let mut written: Option<Vec<u8>> = None;
            if line.starts_with(FILE_PREFIX) {
                let record: FileRecord =
                    serde_json::from_slice(line).map_err(|source| MayError::Malformed {
                        context: "a file record in the dump did not parse",
                        source,
                    })?;
                if record.data.is_some()
                    && (self.known.contains(&record.sha256) || !sent.insert(record.sha256.clone()))
                {
                    // Durable already, or sent once in this dump —
                    // the reference stands in for the bytes.
                    let stripped = FileRecord {
                        data: None,
                        ..record
                    };
                    let mut line_out =
                        serde_json::to_string(&stripped).expect("a file record serializes");
                    if chunk.ends_with(b"\n") {
                        line_out.push('\n');
                    }
                    written = Some(line_out.into_bytes());
                } else if record.data.is_some() {
                    included.push(record.sha256);
                }
            }
            if let Some(buffer) = &mut compact {
                buffer.extend_from_slice(written.as_deref().unwrap_or(chunk));
            } else if let Some(bytes) = written {
                compact = Some([&jsonl[..offset], &bytes].concat());
            }
            offset += chunk.len();
        }
        Ok((
            compact.map_or(std::borrow::Cow::Borrowed(jsonl), std::borrow::Cow::Owned),
            included,
        ))
    }

    /// Digests confirmed durable — called only after every chunk of the
    /// upload landed; a refused put never marks bytes durable.
    pub(super) fn confirm(&mut self, digests: Vec<String>) {
        self.known.extend(digests);
    }
}

/// The file contents a stored stream's complete snapshots carry —
/// `sha256` → base64 data, validated on the way in.
struct DurableFiles {
    /// One digest's confirmed bytes.
    data: std::collections::HashMap<String, String>,
}

impl DurableFiles {
    fn new() -> Self {
        Self {
            data: std::collections::HashMap::new(),
        }
    }

    /// The dump with its `flyco_file` references materialized — a
    /// reference's bytes come from the stream's durable data, never
    /// from thin air. The dump passes through untouched when nothing
    /// references.
    fn expand(&self, dump: Vec<u8>) -> Result<Vec<u8>, MayError> {
        let mut out: Option<Vec<u8>> = None;
        let mut offset = 0usize;
        for chunk in dump.split_inclusive(|byte| *byte == b'\n') {
            let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
            if line.starts_with(FILE_PREFIX) {
                let record: FileRecord =
                    serde_json::from_slice(line).map_err(|source| MayError::Malformed {
                        context: "a stored file reference did not parse",
                        source,
                    })?;
                if record.data.is_none() {
                    let data = self.data.get(&record.sha256).ok_or_else(|| {
                        MayError::Protocol(
                            "a stored file reference named bytes the stream never carried"
                                .to_owned(),
                        )
                    })?;
                    let mut materialized = serde_json::to_string(&FileRecord {
                        data: Some(data.clone()),
                        ..record
                    })
                    .expect("a file record serializes");
                    if chunk.ends_with(b"\n") {
                        materialized.push('\n');
                    }
                    let buffer = out.get_or_insert_with(|| dump[..offset].to_vec());
                    buffer.extend_from_slice(materialized.as_bytes());
                    offset += chunk.len();
                    continue;
                }
            }
            if let Some(buffer) = &mut out {
                buffer.extend_from_slice(chunk);
            }
            offset += chunk.len();
        }
        Ok(out.unwrap_or(dump))
    }
}

/// A `flyco_file` dump line the tests build — the compact serializer's
/// exact field order, so the byte-prefix check sees the real shape.
#[cfg(test)]
pub(super) fn file_record_line(leaf: &str, sha256: &str, data: Option<&str>) -> String {
    let mut line = serde_json::to_string(&FileRecord {
        kind: FILE_RECORD.to_owned(),
        leaf: leaf.to_owned(),
        sha256: sha256.to_owned(),
        data: data.map(str::to_owned),
    })
    .expect("a file record serializes");
    line.push('\n');
    line
}
