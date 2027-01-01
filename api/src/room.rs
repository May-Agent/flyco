//! The session room: one Durable Object per live session.
//!
//! A session's daemon attaches over REST, holds one SSE stream for the
//! room's [`ControlToDaemon`] commands, and posts its own
//! [`DaemonToControl`] frames back in sequenced batches. Everything a
//! person sees lands in the room's `events` table; the Worker forwards
//! each emitted event to the owner's global stream, so a browser never
//! talks to the room at all.
//!
//! # What the room is, and is not, allowed to touch
//!
//! A Durable Object cannot reach D1 or the Worker's KV. Every check that
//! needs them — does this credential exist, does this user own this
//! session, is this approval already decided — therefore happens in the
//! *Worker* before it forwards anything here. What arrives at the room is
//! already authenticated, and says so in internal headers
//! ([`HEADER_SESSION`], [`HEADER_INTERNAL`]) that only a same-Worker call
//! can set. The room refuses a request without them rather than guessing.
//!
//! # How a command reaches the daemon
//!
//! There is no socket to write to: a deliverable command is a row in
//! `daemon_commands`, and the daemon's SSE stream is a cursor over that
//! table — the stream polls it, hands over every row newer than its
//! cursor, and a daemon acknowledges what it applied with `ack_through`
//! on its next frames POST, which deletes the rows. Delivery is therefore
//! at-least-once by construction: a stream that dies mid-poll leaves the
//! unacknowledged rows for the next attach, and the daemon skips what it
//! already applied.
//!
//! Whether a command becomes a row at all depends on whether a daemon is
//! attached — the presence marker — and on what it is. A user message is
//! *conversation*: it is queued whether or not a daemon is there, exactly
//! as the old mailbox did, and the prompt `POST /v1/sessions` carries
//! reaches the agent minutes before the machine exists by this path. A
//! `!` shell command queued for nobody is answered at once with
//! [`ShellOutcome::Offline`](flyco_core::ShellOutcome::Offline) rather
//! than left waiting. An interrupt, a keystroke, a compaction held for a
//! daemon that reconnects an hour later would arrive as an instruction
//! about a turn that no longer exists, so those are dropped when the
//! marker says nobody is listening.
//!
//! # Presence is a deadline, not a socket
//!
//! `daemon_presence` holds the current attach's epoch and the moment its
//! claim expires. Attach and every frames POST renew it; so does the
//! command stream itself on every poll. A daemon that falls silent stops
//! being renewed, and the next room call that finds the marker stale
//! announces `MachineConnection{connected:false}` once. That is lazier
//! than a close event — a daemon that dies while nobody asks the
//! room anything is announced on the next call rather than at once — and
//! it is the trade a long-lived connection never really offered either:
//! silence is only ever noticed when something tries to use it.
//!
//! # Why the state lives outside the struct
//!
//! [`SessionRoom`] holds exactly one field, and it is not state: the
//! schema version this object's storage was already verified at, a memo
//! of a fact the `schema_meta` table owns. Everything else about the room
//! is its tables, all of which survive the object being rebuilt around
//! every event. A field holding any other fact would be a second copy of
//! it, re-serialized on every call, and the first one to drift — the memo
//! cannot drift, only trail: a stale answer costs one storage read and is
//! then true again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flyco_core::wire::{DaemonAttach, DaemonFrames, DesktopInputEvent, EventPage, StoredEvent};
use flyco_core::workdir::WorkdirReply;
use flyco_core::{
    CheckoutStatus, ClientEvent, ControlToDaemon, DaemonToControl, DesktopInputRequest,
    DesktopTakeoverRequest, HarnessEvent, MessageOrigin, PROMPT_EXCERPT_CHARS, Problem, RepoStatus,
    ShellRunId, TurnPage, TurnSummary, UsageReport, WorkdirRequestId, excerpt,
};
use serde::{Deserialize, Serialize};
use skyzen::durable::{DurableObject, DurableObjectError};
use skyzen::extract::Query;
use skyzen::responder::Sse;
use skyzen::responder::sse::Event;
use skyzen::routing::{CreateRouteNode, Route, Router};
use skyzen::sql;
use skyzen::utils::{Json, State};
use skyzen_services::durable::{DurableDb, DurableKv};

use crate::ApiError;
use crate::clock::now_unix;
use crate::extract::Headers;
use crate::problem::Outcome;
use crate::respond::NoContent;
use crate::schema_version::Cache;
use crate::sse::Signal;

mod browser;

/// Names the session a Worker→room call belongs to.
pub const HEADER_SESSION: &str = "x-flyco-session";

/// Marks a Worker→room call as internal rather than relayed.
pub const HEADER_INTERNAL: &str = "x-flyco-internal";

/// Value [`HEADER_INTERNAL`] carries.
pub const INTERNAL: &str = "1";

/// Most events one catch-up page returns.
pub const EVENT_PAGE_LIMIT: u32 = 500;

/// Most queued commands one SSE step reads at a time.
const COMMAND_BATCH_LIMIT: u64 = 256;

/// The most pending desktop input one activation holds — the relay's
/// own 1 MiB frame is the largest payload the wire carries, so the
/// whole book is bounded by it.
const INPUT_BYTES_MAX: usize = 1024 * 1024;

/// Most frame rows written in one atomic multi-row `INSERT` statement.
///
/// Seven bound parameters per row keeps each statement at 84 bindings, safely
/// inside Cloudflare Durable Object SQLite's 100-parameter limit.
const MAX_FRAME_ROWS_PER_STATEMENT: usize = 12;

/// How long a daemon's presence marker survives its last contact.
///
/// Attach, every frames POST, and every poll of its command stream renew
/// it, so expiry means a daemon that has said *nothing* for this long —
/// the only shape a dead or partitioned daemon can take. The command
/// stream refreshes well inside it, so a live daemon never expires.
const PRESENCE_TTL_SECONDS: u64 = 30;

/// How often the command stream renews the presence marker.
///
/// Every poll would write the same row a hundred times inside one TTL;
/// the marker only needs to stay ahead of expiry.
const PRESENCE_REFRESH_SECONDS: u64 = 10;

/// How long a desktop watcher's lease survives its last contact.
///
/// Same shape as [`PRESENCE_TTL_SECONDS`]: the watch stream renews it,
/// and its takeover and input calls count as contact. Expiry is what
/// hands the screen back when a browser dies mid-takeover — the
/// reconcile in the command feed sees the row lapse and tells the
/// daemon the audience is gone.
const WATCHER_TTL_SECONDS: u64 = 30;

/// How often the watch stream renews its watcher lease.
const WATCHER_REFRESH_SECONDS: u64 = 10;

/// How many encoded chunks the desktop tail keeps.
///
/// The stream's store is one GOP tail: a keyframe's insert drops
/// everything before it, so the cap only ever binds a runaway GOP — a
/// screen the encoder cannot cut into keyframes fast enough. At the
/// stream's 5fps cadence it is about a minute of video.
const DESKTOP_CHUNKS_KEPT: u64 = 300;

/// How many chunks one watch-stream poll hands over.
const DESKTOP_CHUNK_BATCH: u64 = 64;

/// One event a room made, as an internal route reports it for fan-out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EmittedEvent {
    /// Position the event took in the room's replayable stream, when it
    /// was recorded there. Live-only facts — the daemon's presence, an
    /// approval's decision — have no position and never will.
    pub seq: Option<u64>,
    /// The event.
    pub event: ClientEvent,
}

/// What an internal route answers with: the events the call produced, in
/// order, for the Worker to publish onto the session owner's stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Emitted {
    /// The events, in the order the room made them.
    pub events: Vec<EmittedEvent>,
}

/// What an attach answers with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AttachResponse {
    /// Generation of this attachment; increments per attach.
    pub epoch: u64,
    /// The events the attach produced.
    pub events: Vec<EmittedEvent>,
}

/// Query of the room's catch-up route.
#[derive(Debug, Default, Deserialize, skyzen::ToSchema)]
pub struct EventCursor {
    /// Return events strictly after this position. Omitted starts at the
    /// beginning of the room's history.
    pub after: Option<u64>,
}

/// Query of the room's projected turns route.
#[derive(Debug, Default, Deserialize, skyzen::ToSchema)]
pub struct TurnCursor {
    /// Return turns strictly after this turn `seq`. Omitted starts at zero.
    pub after: Option<u64>,
    /// Maximum number of turns to return (clamped to [`crate::turns::MAX_TURNS_PER_PAGE`]).
    pub limit: Option<u32>,
}

/// One projected turn row from the `turns` table.
#[derive(Debug, skyzen::FromRow)]
struct TurnRow {
    seq: u64,
    turn_id: String,
    started_at_unix: u64,
    completed_at_unix: Option<u64>,
    prompt_excerpt: String,
    usage_json: Option<String>,
}

/// The `turn_backfill` progress row for rooms upgraded from schema v3.
#[derive(Debug, skyzen::FromRow)]
struct TurnBackfillRow {
    next_seq: u64,
    end_seq: u64,
}

/// One `(frame_seq, event_seq)` pair read back after an atomic batch insert.
#[derive(Debug, skyzen::FromRow)]
struct FrameSeqRow {
    frame_seq: u64,
    event_seq: Option<u64>,
}

/// An activation-scoped async mutual exclusion gate shared by concurrent
/// `fetch(&self)` requests under `skyzen 0.6`.
///
/// Serializes `accept_batch` calls so two overlapping frame retries on the
/// same Durable Object activation never race across async storage awaits and
/// read the same `through` cursor. Drop-safe: cancellation releases the gate
/// and wakes the next waiter.
#[derive(Debug, Clone, Default)]
pub(crate) struct BatchGate {
    held: Arc<AtomicBool>,
    released: Signal,
}

impl BatchGate {
    pub(crate) async fn lock(&self) -> BatchGuard {
        loop {
            let seen = self.released.version();
            if self
                .held
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return BatchGuard { gate: self.clone() };
            }
            self.released.changed(seen).await;
        }
    }
}

pub(crate) struct BatchGuard {
    gate: BatchGate,
}

impl Drop for BatchGuard {
    fn drop(&mut self) {
        self.gate.held.store(false, Ordering::Release);
        self.gate.released.notify();
    }
}

/// Query of the room's command stream.
#[derive(Debug, Deserialize, skyzen::ToSchema)]
pub struct CommandCursor {
    /// The attach this stream serves. A stream opened under an epoch that
    /// a later attach superseded is refused rather than fed commands it
    /// would acknowledge against the wrong generation.
    pub epoch: u64,
}

/// The columns the `events` table stores.
#[derive(Debug, skyzen::FromRow)]
struct EventRow {
    seq: u64,
    /// The event, kept as a JSON document in a text column. Untyped for the
    /// same reason [`StoredEvent::event`] is: the room replays what the
    /// daemon sent, including a variant this build does not know.
    #[row(json)]
    json: serde_json::Value,
    at_unix: u64,
}

impl From<EventRow> for StoredEvent {
    fn from(row: EventRow) -> Self {
        Self {
            seq: row.seq,
            event: row.json,
            at_unix: row.at_unix,
        }
    }
}

/// The columns the `daemon_commands` table stores.
#[derive(Debug, skyzen::FromRow)]
struct CommandRow {
    seq: u64,
    /// The command, as a JSON document. Untyped on the way out for the
    /// same reason an event is: the room hands the daemon what it was
    /// given, including a variant this build of the room does not know.
    /// A May action carries a `may_epoch` key inside the document — the
    /// attach it is live for, an at-rest mark never sent on the wire.
    #[row(json)]
    json: serde_json::Value,
}

/// The `daemon_presence` row.
#[derive(Debug, skyzen::FromRow)]
struct PresenceRow {
    epoch: u64,
    live_until: u64,
    gone_reported: u8,
}

/// Private May commands held in memory only — a typed question
/// (`AnswerQuestions`, `Btw`) may carry a secret, so the command's
/// payload lives here, keyed by its request id, and the persisted queue
/// holds only the marker naming it. Never logged, never Debug'd.
#[derive(Clone, Default)]
struct PrivateCommands(Arc<Mutex<HashMap<WorkdirRequestId, MayExchange>>>);

/// The request owns the reply slot even after delivery took the command.
/// A late frame cannot recreate a dropped slot.
struct MayExchange {
    command: Option<ControlToDaemon>,
    reply: Option<String>,
    signal: Signal,
}

impl std::fmt::Debug for PrivateCommands {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.0.lock().map_or(0, |map| map.len());
        write!(formatter, "PrivateCommands({count} held)")
    }
}

impl PrivateCommands {
    /// Registers `command` under `id` — a duplicate request is refused,
    /// never overwritten.
    fn register(
        &self,
        id: WorkdirRequestId,
        command: Option<ControlToDaemon>,
        signal: Signal,
    ) -> bool {
        use std::collections::hash_map::Entry;
        match self.0.lock().expect("private commands lock").entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(MayExchange {
                    command,
                    reply: None,
                    signal,
                });
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    /// The command the stream claimed, taken out — delivered once.
    fn take(&self, id: WorkdirRequestId) -> Option<ControlToDaemon> {
        self.0
            .lock()
            .expect("private commands lock")
            .get_mut(&id)?
            .command
            .take()
    }

    fn answer(&self, id: WorkdirRequestId, json: String) {
        let mut pending = self.0.lock().expect("private commands lock");
        let Some(slot) = pending.get_mut(&id) else {
            return;
        };
        if slot.reply.is_some() {
            return;
        }
        slot.reply = Some(json);
        let signal = slot.signal.clone();
        drop(pending);
        signal.notify();
    }

    fn take_reply(&self, id: WorkdirRequestId) -> Option<String> {
        self.0
            .lock()
            .expect("private commands lock")
            .get_mut(&id)?
            .reply
            .take()
    }

    /// Forget a pending command — the guard's drop when its wait ends.
    fn drop_id(&self, id: WorkdirRequestId) {
        self.0.lock().expect("private commands lock").remove(&id);
    }
}

/// Cancelling the wait drops both halves of the exchange.
struct PendingPrivate {
    commands: PrivateCommands,
    id: WorkdirRequestId,
}

impl Drop for PendingPrivate {
    fn drop(&mut self) {
        self.commands.drop_id(self.id);
    }
}

/// Pending desktop input held in memory only — keystrokes and clicks
/// are private, so a batch's payload lives here, keyed by a minted
/// request id, and the persisted queue holds only the marker naming the
/// watcher and the attach. Never logged, never Debug'd with contents.
#[derive(Clone, Default)]
struct DesktopInputs(Arc<Mutex<InputQueue>>);

/// The volatile input book: pending batches, their byte total, and a
/// generation that retires the whole book on attach or ownership flip.
#[derive(Default)]
struct InputQueue {
    /// Bumped on attach and on a takeover acquire or release by the
    /// current owner — input reserved under an older owner is dead on
    /// arrival at the reserved slot's reader.
    generation: u64,
    batches: HashMap<WorkdirRequestId, PendingInput>,
    bytes: usize,
}

/// One reserved input batch — the payload a `desktop_private` marker
/// names. `expires` is the watcher lease's own deadline: input older
/// than it could only reach a screen nobody drives.
struct PendingInput {
    watcher: u64,
    epoch: u64,
    events: Vec<DesktopInputEvent>,
    bytes: usize,
    expires: u64,
}

impl std::fmt::Debug for DesktopInputs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.0.lock().map_or(0, |queue| queue.batches.len());
        write!(formatter, "DesktopInputs({count} held)")
    }
}

impl DesktopInputs {
    /// The generation a request captured — compared before insert.
    fn generation(&self) -> u64 {
        self.0.lock().expect("desktop inputs lock").generation
    }

    /// An attach or an ownership flip retires everything reserved: the
    /// bump makes a read still in flight insert nothing, and the clear
    /// drops what already sat.
    fn invalidate(&self) {
        let mut queue = self.0.lock().expect("desktop inputs lock");
        queue.generation = queue.generation.wrapping_add(1);
        queue.batches.clear();
        queue.bytes = 0;
    }

    /// Drops expired reservations — called before the bound check.
    fn drop_expired(&self, now: u64) {
        let mut queue = self.0.lock().expect("desktop inputs lock");
        let dead: Vec<WorkdirRequestId> = queue
            .batches
            .iter()
            .filter(|(_, pending)| pending.expires <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            if let Some(pending) = queue.batches.remove(&id) {
                queue.bytes = queue.bytes.saturating_sub(pending.bytes);
            }
        }
    }

    /// Reserves `pending` under `id` iff the captured generation still
    /// holds and the caps admit it — `None` when the book moved on or
    /// is full.
    fn reserve(&self, id: WorkdirRequestId, pending: PendingInput, generation: u64) -> bool {
        let mut queue = self.0.lock().expect("desktop inputs lock");
        if queue.generation != generation
            || queue.batches.len() as u64 >= COMMAND_BATCH_LIMIT
            || queue.bytes.saturating_add(pending.bytes) > INPUT_BYTES_MAX
        {
            return false;
        }
        queue.bytes += pending.bytes;
        queue.batches.insert(id, pending);
        true
    }

    /// The watcher and deadline a marker's reader needs before it may
    /// await — peeking leaves the reservation for the remove that
    /// accepts it.
    fn watcher(&self, id: WorkdirRequestId) -> Option<u64> {
        let queue = self.0.lock().expect("desktop inputs lock");
        queue.batches.get(&id).map(|pending| pending.watcher)
    }

    /// Takes a reservation out — the stream that claimed the marker.
    fn take(&self, id: WorkdirRequestId) -> Option<(u64, PendingInput)> {
        let mut queue = self.0.lock().expect("desktop inputs lock");
        let pending = queue.batches.remove(&id)?;
        queue.bytes = queue.bytes.saturating_sub(pending.bytes);
        Some((queue.generation, pending))
    }

    /// Forget a reservation — an enqueueing failure's rollback.
    fn drop_id(&self, id: WorkdirRequestId) {
        let _ = self.take(id);
    }
}

/// Shared in-memory wakeup signals owned by one [`SessionRoom`] activation.
///
/// Every durable fact still lands in storage first (so eviction is lossless);
/// pulsing the matching signal wakes any held stream immediately instead of
/// waiting on a storage poll timer.
#[derive(Debug, Clone, Default)]
struct RoomSignals {
    /// Wakes `stream_commands` when commands are queued or an attach supersedes.
    commands: Signal,
    /// Wakes `ask_workdir` when a `WorkdirReply` frame lands.
    workdir: Signal,
    /// Wakes `watch_desktop` when a `DesktopChunk` frame lands.
    chunks: Signal,
    /// Private May commands held only in memory — the persisted queue
    /// carries their marker, never their payload.
    private: PrivateCommands,
    /// Pending desktop input held only in memory — the persisted queue
    /// carries its marker, never the keystrokes it names.
    inputs: DesktopInputs,
    /// The session's May browser — watchers, driver, picture and the
    /// command backlog, all volatile, all activation-local.
    browser: browser::BrowserRoom,
}

/// The relay room for one session.
#[derive(Debug, Default, Serialize, Deserialize)]
#[skyzen::durable_object]
pub struct SessionRoom {
    /// The schema version this activation already verified — a memo shared
    /// across every request on this activation, never part of the state
    /// blob.
    #[serde(skip)]
    schema: Cache,
    /// In-memory wakeup handles shared across concurrent `fetch(&self)` calls.
    #[serde(skip)]
    signals: RoomSignals,
    /// Serializes concurrent `accept_frames` batches on this activation so
    /// overlapping retries never read the same `through` cursor.
    #[serde(skip)]
    batch_gate: BatchGate,
}

#[cfg(test)]
impl SessionRoom {
    /// Pulses the command stream's wakeup signal, used by tests that mutate
    /// watcher expiry rows directly in SQLite to trigger reconciliation
    /// deterministically.
    pub(crate) fn notify_commands(&self) {
        self.signals.commands.notify();
    }

    /// Runs the browser book's watcher expiry sweep against `now` — the
    /// deterministic driver for lease-expiry tests (the book is in
    /// memory, so no SQL fixture can lapse it).
    pub(crate) fn browser_sweep(&self, now: u64) {
        self.signals.browser.sweep(&self.signals.commands, now);
    }

    /// Direct handles onto the browser book — the room tests drive the
    /// synchronous half of the relay without a stream's timing.
    #[cfg(test)]
    pub(crate) fn browser_book(&self) -> BrowserBookHandle<'_> {
        BrowserBookHandle(self)
    }
}

/// The synchronous half of the browser relay, exposed to the room tests.
#[cfg(test)]
pub(crate) struct BrowserBookHandle<'a>(&'a SessionRoom);

#[cfg(test)]
impl BrowserBookHandle<'_> {
    /// Registers a watcher as a stream would.
    pub(crate) fn join(&self) -> flyco_core::WorkdirRequestId {
        self.0
            .signals
            .browser
            .join(&self.0.signals.commands, crate::clock::now_unix())
            .0
    }

    /// The revision the book currently answers actions against.
    pub(crate) fn revision(&self) -> flyco_core::WorkdirRequestId {
        self.0.signals.browser.revision()
    }

    /// One watcher's action — the same path the action route takes.
    pub(crate) fn act(&self, request: &flyco_core::may::BrowserRequest) -> Result<(), ApiError> {
        self.0
            .signals
            .browser
            .act(request, &self.0.signals.commands, crate::clock::now_unix())
    }

    /// One daemon report, addressed to the bound attach.
    pub(crate) fn report(&self, report: &flyco_core::may::BrowserReport) {
        let epoch = self.0.signals.browser.epoch();
        self.0.signals.browser.report(epoch, report);
    }

    /// Everything this attach's feed would be owed right now.
    pub(crate) fn drain(&self) -> Vec<serde_json::Value> {
        let epoch = self.0.signals.browser.epoch();
        self.0
            .signals
            .browser
            .drain(epoch, crate::clock::now_unix())
    }
}

impl DurableObject for SessionRoom {
    /// Every durable fact lives in the object's storage; there is no
    /// blob to load and save around an event.
    const PERSIST: bool = false;

    fn fetch(&self) -> Router {
        Route::new((
            "/internal/daemon-attach".post(attach_daemon),
            "/internal/commands".at(stream_commands),
            "/internal/frames".post(accept_frames),
            "/internal/command".post(run_command),
            "/internal/broadcast".post(run_broadcast),
            "/internal/events".at(read_events),
            "/internal/turns".at(read_turns),
            "/internal/repo-status".at(read_repo_status),
            "/internal/workdir".post(ask_workdir),
            "/internal/desktop/watch".at(watch_desktop),
            "/internal/desktop/takeover".post(desktop_takeover),
            "/internal/desktop/input".post(desktop_input),
            "/internal/browser/watch".at(browser::watch_browser),
            "/internal/browser/action".post(browser::browser_action),
        ))
        .with(State(self.schema.clone()))
        .with(State(self.signals.clone()))
        .with(State(self.batch_gate.clone()))
        .build()
    }
}

// ── The daemon's three routes ──

/// Attaches a daemon to the room.
///
/// The attach is the handshake: the version check happens here, the epoch
/// minted here names every later frame batch and command stream, and the
/// presence marker the rest of the room reads is written here. A daemon
/// that attached twice — a retry that raced the first attempt's response
/// — supersedes itself: the older epoch's stream ends and its frames are
/// refused.
async fn attach_daemon(
    headers: Headers,
    Json(attach): Json<DaemonAttach>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Json<AttachResponse>> {
    attach_inner(&headers, &attach, &db, &cache, &signals)
        .await
        .into()
}

async fn attach_inner(
    headers: &Headers,
    attach: &DaemonAttach,
    db: &DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<Json<AttachResponse>, ApiError> {
    internal(headers)?;
    if attach.protocol_version != flyco_core::WIRE_PROTOCOL_VERSION {
        return Err(ApiError::ProtocolMismatch {
            daemon: attach.protocol_version,
            control: flyco_core::WIRE_PROTOCOL_VERSION,
        });
    }
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;

    let live_until = now_unix().saturating_add(PRESENCE_TTL_SECONDS);
    sql!(
        db,
        "INSERT INTO daemon_presence (id, epoch, live_until, gone_reported) \
         VALUES (0, 1, {live_until}, 0) \
         ON CONFLICT (id) DO UPDATE SET \
             epoch = daemon_presence.epoch + 1, \
             live_until = excluded.live_until, \
             gone_reported = 0"
    )
    .execute()
    .await
    .map_err(|error| room_failed(&error))?;
    let epoch: u64 = sql!(db, "SELECT epoch FROM daemon_presence WHERE id = 0")
        .fetch_scalar()
        .await
        .map_err(|error| room_failed(&error))?;
    // Frame bookkeeping from a superseded attach can never become valid
    // again — the epoch check refuses it — so it is swept rather than
    // kept.
    sql!(db, "DELETE FROM daemon_frames WHERE epoch != {epoch}")
        .execute()
        .await
        .map_err(|error| room_failed(&error))?;
    sql!(db, "DELETE FROM daemon_frame_events WHERE epoch != {epoch}")
        .execute()
        .await
        .map_err(|error| room_failed(&error))?;

    // A fresh attach inherits nobody's input — the watchers it was
    // reserved under are dead leases now. The browser's whole book —
    // watchers, drive, picture, backlog — is equally volatile.
    signals.inputs.invalidate();
    signals.browser.attach(epoch);
    signals.commands.notify();
    tracing::info!(epoch, "a daemon attached to its session room");
    let events = vec![EmittedEvent {
        seq: None,
        event: ClientEvent::MachineConnection { connected: true },
    }];
    Ok(Json(AttachResponse { epoch, events }))
}

/// Holds a daemon's command stream open.
///
/// The stream is a cursor over `daemon_commands`: it emits every row past
/// its cursor, then waits on the room's in-memory command signal (with a
/// periodic wake for presence renewal and desktop-lease reconciliation)
/// until the attach it serves is superseded.
async fn stream_commands(
    headers: Headers,
    Query(cursor): Query<CommandCursor>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Sse> {
    open_command_stream(&headers, cursor.epoch, db, &cache, &signals)
        .await
        .into()
}

async fn open_command_stream(
    headers: &Headers,
    epoch: u64,
    db: DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<Sse, ApiError> {
    internal(headers)?;
    ensure_schema(&db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let presence = read_presence(&db)
        .await
        .map_err(|error| room_failed(&error))?;
    let Some(presence) = presence else {
        return Err(ApiError::Room(
            "a command stream was opened before any daemon attached".to_owned(),
        ));
    };
    if presence.epoch != epoch {
        return Err(ApiError::RelayEpochStale {
            current: presence.epoch,
            opened: epoch,
        });
    }
    // A command stream opened against the live attach is the binding
    // the browser book needs — a recreated object binds its book here,
    // the moment a real daemon proves it owns this epoch.
    signals.browser.bind(epoch);

    let feed = CommandFeed {
        db,
        cache: cache.clone(),
        signal: signals.commands.clone(),
        private: signals.private.clone(),
        inputs: signals.inputs.clone(),
        browser: signals.browser.clone(),
        epoch,
        cursor: 0,
        sent_resize: false,
        desktop_fresh: true,
        superseded_announced: false,
        last_touch: 0,
    };
    Ok(crate::sse::serve(
        feed,
        poll_command_feed,
        crate::sse::HEARTBEAT,
    ))
}

/// One step of the command stream.
///
/// The remembered pane size goes first — before anything queued — because
/// the daemon's PTY should be born fitted rather than refitted a message
/// in. Then every `daemon_commands` row past the cursor, oldest first.
/// The stream ends when the attach it serves has been superseded or when
/// the room's daily row-read budget is exhausted.
fn poll_command_feed(feed: &mut CommandFeed) -> crate::sse::PollFn<'_> {
    Box::pin(command_feed_step(feed))
}

/// Helper to park a feed briefly after a transient storage failure, or
/// emit any events already gathered in the step.
fn retry_or_emit(signal: &Signal, seen: u64, emitted: Vec<Event>) -> crate::sse::Poll {
    if !emitted.is_empty() {
        return crate::sse::Poll::Emit(emitted);
    }
    crate::sse::Poll::Wait {
        signal: Some((signal.clone(), seen)),
        after: Some(crate::sse::RETRY_WAIT),
    }
}

/// Handles initial terminal-size replay, attach supersession, and presence
/// renewal for a daemon command stream step.
async fn step_daemon_presence(
    feed: &mut CommandFeed,
    seen: u64,
    now: u64,
) -> Option<crate::sse::Poll> {
    let db = &feed.db;
    if !feed.sent_resize {
        feed.sent_resize = true;
        let size: Option<TerminalSizeRow> =
            match sql!(db, "SELECT cols, rows FROM terminal_size WHERE id = 0")
                .fetch_optional()
                .await
            {
                Ok(size) => size,
                Err(error) => {
                    tracing::warn!(%error, "a command stream could not read the terminal size");
                    return Some(retry_or_emit(&feed.signal, seen, Vec::new()));
                }
            };
        if let Some(TerminalSizeRow { cols, rows }) = size {
            return Some(crate::sse::Poll::Emit(vec![command_event(
                None,
                &serde_json::json!({
                    "type": "terminal_resize",
                    "cols": cols,
                    "rows": rows,
                }),
            )]));
        }
    }

    let presence = match read_presence(&feed.db).await {
        Ok(presence) => presence,
        Err(error) => {
            tracing::warn!(%error, "a command stream could not read daemon presence");
            return Some(retry_or_emit(&feed.signal, seen, Vec::new()));
        }
    };
    if let Some(row) = presence
        && row.epoch != feed.epoch
    {
        if feed.superseded_announced {
            return Some(crate::sse::Poll::End);
        }
        feed.superseded_announced = true;
        let command = match command_value(&ControlToDaemon::Superseded) {
            Ok(command) => command,
            Err(error) => {
                tracing::warn!(%error, "a command stream could not encode its supersession");
                return Some(crate::sse::Poll::End);
            }
        };
        return Some(crate::sse::Poll::Emit(vec![command_event(None, &command)]));
    }
    if now.saturating_sub(feed.last_touch) >= PRESENCE_REFRESH_SECONDS {
        let live_until = now.saturating_add(PRESENCE_TTL_SECONDS);
        let epoch = feed.epoch;
        if let Err(error) = sql!(
            db,
            "UPDATE daemon_presence SET live_until = {live_until} \
             WHERE id = 0 AND epoch = {epoch}"
        )
        .execute()
        .await
        {
            tracing::warn!(%error, "a command stream could not renew daemon presence");
            return Some(retry_or_emit(&feed.signal, seen, Vec::new()));
        }
        feed.last_touch = now;
    }
    None
}

/// One step of the command stream: checks the row budget before reading
/// `daemon_commands`, debits rows read, and closes cleanly on
/// [`ApiError::RowBudgetExceeded`].
#[expect(
    clippy::too_many_lines,
    reason = "one polling step's whole claim-and-emit table"
)]
async fn command_feed_step(feed: &mut CommandFeed) -> crate::sse::Poll {
    let seen = feed.signal.version();
    let now = now_unix();
    if let Some(poll) = step_daemon_presence(feed, seen, now).await {
        return poll;
    }
    // The browser's leases expire on every wake — a stalled watch
    // stream's lease dies here even when the daemon is silent.
    feed.browser.sweep(&feed.signal, now);

    let db = &feed.db;
    let mut emitted = Vec::new();
    if feed.desktop_fresh {
        feed.desktop_fresh = false;
        emitted.extend(fresh_desktop_announce(db, &feed.cache, now, feed.epoch).await);
    }

    emitted.extend(
        reconcile_desktop(db, &feed.cache, now)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "a command stream could not reconcile the desktop audience");
                Vec::new()
            }),
    );

    if let Err(error) = crate::row_budget::check_budget(db).await {
        if matches!(error, ApiError::RowBudgetExceeded) {
            tracing::warn!("a command stream closed: row budget exhausted");
            return crate::sse::Poll::End;
        }
        tracing::warn!(%error, "a command stream could not check the row budget");
        return retry_or_emit(&feed.signal, seen, emitted);
    }

    let cursor = feed.cursor;
    let limit = COMMAND_BATCH_LIMIT;
    let rows: Vec<CommandRow> = match sql!(
        db,
        "SELECT seq, json FROM daemon_commands WHERE seq > {cursor} ORDER BY seq LIMIT {limit}"
    )
    .fetch_all()
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "a command stream could not poll its commands");
            return retry_or_emit(&feed.signal, seen, emitted);
        }
    };
    if !rows.is_empty()
        && let Err(error) = crate::row_budget::debit_reads(db, rows.len() as u64).await
    {
        tracing::warn!(%error, "a command stream could not debit the row budget");
        return retry_or_emit(&feed.signal, seen, emitted);
    }
    let page_full = rows.len() as u64 >= COMMAND_BATCH_LIMIT;
    if rows.is_empty() {
        // The browser's queue drains last and synchronously — after
        // every SQL await, and even on a page that came back empty.
        browser::drain_browser_commands(&feed.browser, feed.epoch, &feed.signal, &mut emitted);
        if emitted.is_empty() {
            let refresh_in = PRESENCE_REFRESH_SECONDS
                .saturating_sub(now.saturating_sub(feed.last_touch))
                .max(1);
            return crate::sse::Poll::Wait {
                signal: Some((feed.signal.clone(), seen)),
                after: Some(Duration::from_secs(refresh_in)),
            };
        }
        return crate::sse::Poll::Emit(emitted);
    }
    // Claims later in the same page can yield to a transfer. Check the
    // generation once more before handing the ordered page to SSE.
    let mut inputs = Vec::new();
    let mut retry = false;
    for row in rows {
        // A May action is claimed — atomically — before it is emitted:
        // the delete is the whole delivery guarantee, so a stream
        // reopened on the same epoch or a re-attach's replay can never
        // hand the command over twice. The claim runs only while this
        // feed's attach still owns the room, so a stale stream eats
        // nothing; a claimed row is emitted only while its tag names
        // this attach and its deadline has not passed — expiry is a
        // feed-side decision, so it works even for a closed browser.
        if let Some(tag) = row
            .json
            .get("may_epoch")
            .and_then(serde_json::Value::as_u64)
        {
            match claim_may_command(db, feed.epoch, row.seq).await {
                Ok(Some(at_unix)) if tag == feed.epoch && at_unix + MAY_DEADLINE_SECONDS > now => {
                    if let Some(request) =
                        row.json.get("desktop_private").and_then(|id| id.as_str())
                    {
                        // A desktop marker's payload lives in the
                        // volatile book, never the row: claimed, it is
                        // taken out and delivered once — absent or
                        // already evicted, the row emits nothing, not
                        // even a placeholder. The watcher is re-read
                        // after the peek: the lease may have moved or
                        // died while the marker waited, and only a
                        // still-driving watcher may put input on the
                        // wire.
                        if let Ok(id) = request.parse::<WorkdirRequestId>()
                            && let Some(watcher) = feed.inputs.watcher(id)
                        {
                            let driving: Option<u8> = match sql!(
                                db,
                                "SELECT takeover FROM desktop_watchers \
                                 WHERE id = {watcher} AND live_until >= {now}"
                            )
                            .fetch_scalar_optional()
                            .await
                            {
                                Ok(driving) => driving,
                                Err(error) => {
                                    tracing::warn!(
                                        %error,
                                        seq = row.seq,
                                        "a desktop input's watcher could not be read"
                                    );
                                    // The reservation dies with the row —
                                    // an orphan in the book would hold a
                                    // keystroke nobody can ever claim.
                                    feed.inputs.drop_id(id);
                                    retry = true;
                                    break;
                                }
                            };
                            if let Some((generation, pending)) = feed.inputs.take(id)
                                && pending.epoch == feed.epoch
                                && pending.expires > now
                                && driving == Some(1)
                                && let Ok(value) = command_value(&ControlToDaemon::DesktopInput {
                                    events: pending.events,
                                })
                            {
                                inputs.push((emitted.len(), generation, pending.expires));
                                emitted.push(command_event(Some(row.seq), &value));
                            }
                        }
                    } else if let Some(request) =
                        row.json.get("may_private").and_then(|id| id.as_str())
                    {
                        // A private marker's payload lives in the volatile
                        // map, never the row: claimed, it is taken out and
                        // delivered once — absent or already evicted, the
                        // row emits nothing, not even a placeholder.
                        if let Some(command) = request
                            .parse::<WorkdirRequestId>()
                            .ok()
                            .and_then(|id| feed.private.take(id))
                            && let Ok(value) = command_value(&command)
                        {
                            emitted.push(command_event(Some(row.seq), &value));
                        }
                    } else {
                        let mut json = row.json;
                        if let Some(object) = json.as_object_mut() {
                            object.remove("may_epoch");
                        }
                        emitted.push(command_event(Some(row.seq), &json));
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, seq = row.seq, "a May command could not be claimed");
                    retry = true;
                    break;
                }
            }
        } else {
            emitted.push(command_event(Some(row.seq), &row.json));
        }
        feed.cursor = row.seq;
    }
    if !inputs.is_empty() {
        let current = feed.inputs.generation();
        let at = now_unix();
        let mut inputs = inputs.into_iter().peekable();
        let mut index = 0;
        emitted.retain(|_| {
            let input = inputs.next_if(|(position, ..)| *position == index);
            index += 1;
            input.is_none_or(|(_, generation, expires)| generation == current && expires > at)
        });
    }
    if retry {
        return retry_or_emit(&feed.signal, seen, emitted);
    }
    // Last and synchronous: the browser's pending commands emit
    // unsequenced, after every await this step already survived.
    browser::drain_browser_commands(&feed.browser, feed.epoch, &feed.signal, &mut emitted);
    if emitted.is_empty() {
        // Rows were consumed — claimed-and-dropped May actions, stale
        // markers — but nothing is owed to the wire. A page that was
        // full means the queue continues past it: poll again at once
        // rather than sleep on a signal that already fired.
        let after = if page_full {
            Duration::ZERO
        } else {
            Duration::from_secs(
                PRESENCE_REFRESH_SECONDS
                    .saturating_sub(now.saturating_sub(feed.last_touch))
                    .max(1),
            )
        };
        return crate::sse::Poll::Wait {
            signal: Some((feed.signal.clone(), seen)),
            after: Some(after),
        };
    }
    crate::sse::Poll::Emit(emitted)
}

/// Claims a queued May action for the feed's attach, deleting its row.
///
/// The `EXISTS` half is what stops a stream that outlived its attach —
/// presence has already moved to a newer epoch, so the delete affects
/// no row and the command survives for the stream that is live. The
/// `RETURNING` half hands back the queue instant for the deadline the
/// caller checks.
async fn claim_may_command(
    db: &DurableDb,
    epoch: u64,
    seq: u64,
) -> Result<Option<u64>, skyzen_services::DurableDbError> {
    sql!(
        db,
        "DELETE FROM daemon_commands WHERE seq = {seq} \
         AND EXISTS (SELECT 1 FROM daemon_presence WHERE id = 0 AND epoch = {epoch}) \
         RETURNING at_unix"
    )
    .fetch_scalar_optional()
    .await
}

/// Reads the desktop lease table against what the daemon was last told,
/// emitting the command each change calls for.
///
/// The aggregate — is anyone watching, is anyone driving — lives in
/// `desktop_watchers`, and the last-announced reading of it in
/// `desktop_state`. This is the only writer that fires without a
/// request behind it: a watch stream ending is not an event anyone
/// sends, so expiry is noticed here, on the daemon's own heartbeat.
/// What a *fresh* attach is owed it does not cover — `desktop_state`
/// says what the previous daemon heard, which is replayed by the feed's
/// `desktop_fresh` emit instead, unconditionally.
async fn reconcile_desktop(
    db: &DurableDb,
    cache: &Cache,
    now: u64,
) -> Result<Vec<Event>, DurableObjectError> {
    let (watching, takeover) = desktop_aggregate(db, now).await?;

    let mut events = Vec::new();
    if note_audience(db, watching).await? {
        events.push(command_event(
            None,
            &command_value(&ControlToDaemon::DesktopAudience { watching })?,
        ));
    }
    if note_takeover(db, takeover).await? {
        events.push(command_event(
            None,
            &command_value(&ControlToDaemon::DesktopTakeover { active: takeover })?,
        ));
        // The seam between drivers is transcript whichever way it moved —
        // an expiry release is recorded exactly as an explicit one is.
        append(
            db,
            cache,
            &ClientEvent::DesktopTakeover { active: takeover },
        )
        .await?;
    }
    Ok(events)
}

/// The desktop aggregate a stream serving a fresh attach owes its
/// daemon, told outright.
///
/// A restarted daemon powers its supervisor on clear, and a watcher
/// still holding the screen across the gap is a fact nothing else
/// re-sends — `reconcile_desktop` only fires on a change from
/// `desktop_state`. Only the set halves need saying: a daemon boots
/// assuming no audience and no takeover, so a false announces nothing
/// it does not already believe — and emitting it would replay a phantom
/// release into a live watcher's stream.
///
/// The aggregate is then landed on `desktop_state` through the same
/// CAS the routes and the reconcile claim, so a flip nobody announced
/// is still recorded once, and the poll's own reconcile does not
/// announce the same state a second time. Rows still queued from the
/// daemon this attach replaces are stale in its hands and swept.
async fn fresh_desktop_announce(db: &DurableDb, cache: &Cache, now: u64, epoch: u64) -> Vec<Event> {
    let mut emitted = Vec::new();
    let (watching, takeover) = match desktop_aggregate(db, now).await {
        Ok(aggregate) => aggregate,
        Err(error) => {
            tracing::warn!(%error, "a command stream could not read the desktop leases");
            return emitted;
        }
    };
    for command in [
        watching.then_some(ControlToDaemon::DesktopAudience { watching }),
        takeover.then_some(ControlToDaemon::DesktopTakeover { active: takeover }),
    ]
    .into_iter()
    .flatten()
    {
        match command_value(&command) {
            Ok(value) => emitted.push(command_event(None, &value)),
            Err(error) => {
                tracing::warn!(%error, "a desktop state would not encode");
            }
        }
    }
    if let Err(error) = note_desktop_state(db, cache, watching, takeover).await {
        tracing::warn!(%error, "a command stream could not note the desktop state");
    }
    if let Err(error) = sweep_stale_desktop_commands(db, epoch).await {
        tracing::warn!(%error, "a command stream could not sweep stale desktop commands");
    }
    emitted
}

/// Lands the desktop aggregate on `desktop_state` without emitting —
/// the fresh attach that runs this was already told outright. Landing
/// the takeover half is still the announce: a flip that reached the
/// lease table but never a daemon (the caller that made it was cut off
/// mid-write) is recorded here, under the same CAS the routes and the
/// reconcile claim.
async fn note_desktop_state(
    db: &DurableDb,
    cache: &Cache,
    watching: bool,
    takeover: bool,
) -> Result<(), DurableObjectError> {
    note_audience(db, watching).await?;
    if note_takeover(db, takeover).await? {
        append(
            db,
            cache,
            &ClientEvent::DesktopTakeover { active: takeover },
        )
        .await?;
    }
    Ok(())
}

/// Drops the `daemon_commands` rows a fresh attach must not inherit.
///
/// State rows — an audience flip, a takeover — are covered by the
/// aggregate the attach was just told; replaying the queue's copy after
/// it would hand the daemon a state older than the announce. An input
/// batch is staler still: it was only ever live for the daemon holding
/// the screen when it was sent, and `survives_a_disconnect` names it
/// ephemeral. Everything else keeps its place in the queue.
async fn sweep_stale_desktop_commands(
    db: &DurableDb,
    epoch: u64,
) -> Result<(), DurableObjectError> {
    sql!(
        db,
        "DELETE FROM daemon_commands \
         WHERE (json_extract(json, '$.type') IN ('desktop_audience', 'desktop_takeover', 'desktop_input') \
                OR (json_extract(json, '$.desktop_private') IS NOT NULL \
                    AND json_extract(json, '$.may_epoch') <> {epoch})) \
         AND EXISTS (SELECT 1 FROM daemon_presence WHERE id = 0 AND epoch = {epoch})"
    )
    .execute()
    .await?;
    Ok(())
}

/// Who is on the session's screen right now: (anyone watching, anyone
/// driving).
///
/// The sweep is part of the answer: a lapsed lease is already nobody, so
/// expired rows are deleted before either count runs — a dead tab holds
/// neither the encoder nor the screen past its deadline.
async fn desktop_aggregate(db: &DurableDb, now: u64) -> Result<(bool, bool), DurableObjectError> {
    sql!(db, "DELETE FROM desktop_watchers WHERE live_until < {now}")
        .execute()
        .await?;
    let watchers: u64 = sql!(
        db,
        "SELECT count(*) FROM desktop_watchers WHERE live_until >= {now}"
    )
    .fetch_scalar()
    .await?;
    let taken: u64 = sql!(
        db,
        "SELECT count(*) FROM desktop_watchers \
         WHERE takeover != 0 AND live_until >= {now}"
    )
    .fetch_scalar()
    .await?;
    Ok((watchers > 0, taken > 0))
}

/// The attach's replay of the desktop aggregate, and the live
/// corrections after it.
///
/// `note_audience`/`note_takeover` are conditional updates on the one
/// `desktop_state` row: landing the write is what names the caller the
/// flip's announcer, so the takeover route, the watch route, and this
/// reconcile can never emit the same transition twice.
async fn note_audience(db: &DurableDb, watching: bool) -> Result<bool, DurableObjectError> {
    Ok(sql!(
        db,
        "UPDATE desktop_state SET watching = {watching} \
         WHERE id = 0 AND watching != {watching}"
    )
    .execute()
    .await?
    .rows_written
        > 0)
}

/// See [`note_audience`].
async fn note_takeover(db: &DurableDb, takeover: bool) -> Result<bool, DurableObjectError> {
    Ok(sql!(
        db,
        "UPDATE desktop_state SET takeover = {takeover} \
         WHERE id = 0 AND takeover != {takeover}"
    )
    .execute()
    .await?
    .rows_written
        > 0)
}

/// A command as the `daemon_commands` row would store it.
///
/// The desktop announcements the feed emits are not rows — they carry
/// no ordering obligation and are acknowledged for nothing — but they
/// encode through the real variant rather than a literal, so a tag or
/// field rename fails to compile instead of silently emitting a command
/// the daemon does not know.
fn command_value(command: &ControlToDaemon) -> Result<serde_json::Value, DurableObjectError> {
    serde_json::to_value(command)
        .map_err(|error| DurableObjectError::Serialization(error.to_string()))
}

/// Encodes one command for the wire.
///
/// The envelope's `command` field carries the row's JSON verbatim rather
/// than a re-serialized [`ControlToDaemon`], so a command written by a
/// newer control plane reaches the daemon exactly as stored. A `seq` of
/// `None` marks a state replay — the remembered pane size — which carries
/// no ordering obligation and is acknowledged for nothing.
fn command_event(seq: Option<u64>, command: &serde_json::Value) -> Event {
    let envelope = serde_json::json!({
        "seq": seq,
        "command": command,
    });
    let event = Event::data(envelope.to_string()).event("command");
    match seq {
        Some(seq) => event.id(seq.to_string()),
        None => event,
    }
}

/// The command stream's working state.
struct CommandFeed {
    db: DurableDb,
    /// The object's remembered schema version — the step's `append`
    /// reaches it through `reconcile_desktop`/`note_desktop_state`.
    cache: Cache,
    /// Shared wakeup signal notified on new commands or a superseding attach.
    signal: Signal,
    /// The activation's private commands — a `may_private` marker's
    /// payload lives here, never in the persisted row.
    private: PrivateCommands,
    /// The activation's pending desktop input — a `desktop_private`
    /// marker's payload lives here, never in the persisted row.
    inputs: DesktopInputs,
    /// The session's browser book — this stream drains its command
    /// backlog at the end of every step.
    browser: browser::BrowserRoom,
    /// The attach this stream serves; a newer one ends it.
    epoch: u64,
    /// How far down `daemon_commands` this stream has handed over.
    cursor: u64,
    /// Whether the remembered pane size has been replayed yet.
    sent_resize: bool,
    /// Whether this stream still owes its daemon the desktop aggregate —
    /// set only for the attach it opens on, cleared by the first step.
    desktop_fresh: bool,
    /// Whether the supersession notice has already been emitted — the next
    /// step ends the body.
    superseded_announced: bool,
    /// When presence was last renewed, seconds.
    last_touch: u64,
}

/// Accepts one batch of a daemon's outbound frames.
///
/// Ordering is the caller's job and the room enforces it: a batch resumes
/// where the last stored one ended, so a retransmission is answered
/// without reapplying anything and a gap is refused — the daemon's
/// in-flight queue already holds the missing frames, so refusing costs a
/// resend rather than a loss.
async fn accept_frames(
    headers: Headers,
    Json(batch): Json<DaemonFrames>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    State(batch_gate): State<BatchGate>,
    db: DurableDb,
    kv: DurableKv,
) -> Outcome<Json<Emitted>> {
    accept_batch(&headers, batch, &db, &kv, &cache, &signals, &batch_gate)
        .await
        .into()
}

/// Side effect a prepared daemon frame performs beside the atomic SQLite log.
enum FrameSideEffect<'a> {
    None,
    WorkdirReply {
        id: WorkdirRequestId,
        reply: &'a WorkdirReply,
    },
    MayReply {
        id: WorkdirRequestId,
        reply: &'a flyco_core::may::MayReply,
    },
    DesktopChunk {
        keyframe: bool,
        data: &'a [u8],
    },
    MayBrowser {
        report: &'a flyco_core::may::BrowserReport,
    },
    Started(&'a str),
    Capabilities(&'a [String]),
    RepoDirty {
        dir: Option<&'a String>,
        summary: &'a str,
    },
}

/// Pre-validated, pre-serialized form of one daemon frame ready to commit.
#[derive(Default)]
struct TurnOp {
    op: Option<&'static str>,
    turn_id: Option<String>,
    payload: Option<String>,
}

struct PreparedFrame<'a> {
    frame_seq: u64,
    event_json: Option<String>,
    turn: TurnOp,
    side_effect: FrameSideEffect<'a>,
    emitted: Option<ClientEvent>,
}

/// Extracts the turn projection operation for a `ClientEvent`, if any.
fn turn_op_of(event: &ClientEvent) -> Result<TurnOp, ApiError> {
    match event {
        ClientEvent::Harness {
            event: HarnessEvent::TurnStarted { turn_id },
        } => Ok(TurnOp {
            op: Some("start"),
            turn_id: Some(turn_id.clone()),
            payload: None,
        }),
        ClientEvent::Harness {
            event: HarnessEvent::TurnCompleted { turn_id, usage },
        } => {
            let usage_json = serde_json::to_string(usage)
                .map_err(|error| ApiError::Room(format!("usage did not serialize: {error}")))?;
            Ok(TurnOp {
                op: Some("complete"),
                turn_id: Some(turn_id.clone()),
                payload: Some(usage_json),
            })
        }
        ClientEvent::Harness {
            event: HarnessEvent::TurnFailed { turn_id, .. },
        } => Ok(TurnOp {
            op: Some("fail"),
            turn_id: Some(turn_id.clone()),
            payload: None,
        }),
        _ => Ok(TurnOp::default()),
    }
}

/// Validates and encodes one daemon frame in memory before touching storage.
fn prepare_daemon_frame(
    frame_seq: u64,
    frame: &DaemonToControl,
) -> Result<PreparedFrame<'_>, ApiError> {
    if let DaemonToControl::WorkdirReply { id, reply } = frame {
        return Ok(PreparedFrame {
            frame_seq,
            event_json: None,
            turn: TurnOp::default(),
            side_effect: FrameSideEffect::WorkdirReply { id: *id, reply },
            emitted: None,
        });
    }
    if let DaemonToControl::MayReply { id, reply } = frame {
        // The held request's volatile slot only, never a history event.
        return Ok(PreparedFrame {
            frame_seq,
            event_json: None,
            turn: TurnOp::default(),
            side_effect: FrameSideEffect::MayReply { id: *id, reply },
            emitted: None,
        });
    }
    if let DaemonToControl::MayBrowser { report } = frame {
        // The browser book's volatile answer — the epoch is checked
        // against the book's own, the revision inside the report.
        return Ok(PreparedFrame {
            frame_seq,
            event_json: None,
            turn: TurnOp::default(),
            side_effect: FrameSideEffect::MayBrowser { report },
            emitted: None,
        });
    }
    if let DaemonToControl::DesktopChunk { keyframe, data } = frame {
        return Ok(PreparedFrame {
            frame_seq,
            event_json: None,
            turn: TurnOp::default(),
            side_effect: FrameSideEffect::DesktopChunk {
                keyframe: *keyframe,
                data,
            },
            emitted: None,
        });
    }

    let Some(event) = ClientEvent::from_daemon(frame.clone()) else {
        // Every post-attach frame has a client form; reaching this means
        // the mapping grew a hole.
        return Err(ApiError::Room(
            "a daemon frame had no client form".to_owned(),
        ));
    };

    let (recorded, side_effect) = match frame {
        DaemonToControl::Started { harness_session_id } => {
            (false, FrameSideEffect::Started(harness_session_id))
        }
        DaemonToControl::Capabilities { capabilities } => {
            (false, FrameSideEffect::Capabilities(capabilities))
        }
        DaemonToControl::RepoDirty { dir, summary } => (
            false,
            FrameSideEffect::RepoDirty {
                dir: dir.as_ref(),
                summary,
            },
        ),
        DaemonToControl::Harness { .. }
        | DaemonToControl::Commands { .. }
        | DaemonToControl::ShellOutput { .. }
        | DaemonToControl::ShellExited { .. }
        | DaemonToControl::ProvisioningStage { .. }
        | DaemonToControl::DesktopState { .. }
        | DaemonToControl::DesktopActive
        | DaemonToControl::SpotNotice { .. }
        | DaemonToControl::RepoAdded { .. }
        | DaemonToControl::SwarmUpdated { .. } => (true, FrameSideEffect::None),
        _ => (false, FrameSideEffect::None),
    };

    let (event_json, turn) = if recorded {
        let json = serde_json::to_string(&event)
            .map_err(|error| ApiError::Room(format!("an event did not serialize: {error}")))?;
        (Some(json), turn_op_of(&event)?)
    } else {
        (None, TurnOp::default())
    };

    Ok(PreparedFrame {
        frame_seq,
        event_json,
        turn,
        side_effect,
        emitted: Some(event),
    })
}

/// Applies non-event side effects (KV latest values, workdir replies, desktop
/// chunks) for a chunk of daemon frames before committing its receipt rows.
async fn apply_frame_side_effects(
    db: &DurableDb,
    kv: &DurableKv,
    cache: &Cache,
    signals: &RoomSignals,
    epoch: u64,
    chunk: &[PreparedFrame<'_>],
) -> Result<(), ApiError> {
    for item in chunk {
        match &item.side_effect {
            FrameSideEffect::None => {}
            FrameSideEffect::WorkdirReply { id, reply } => {
                store_workdir_reply(db, cache, *id, reply, &signals.workdir)
                    .await
                    .map_err(|error| room_failed(&error))?;
            }
            FrameSideEffect::MayReply { id, reply } => {
                // Apply the same frame limit as the daemon.
                let mut json = serde_json::to_string(reply)
                    .map_err(|error| ApiError::Room(error.to_string()))?;
                if json.len() > MAY_REPLY_BYTES_MAX {
                    tracing::warn!(%id, "a May reply outgrew the relay frame");
                    json = serde_json::to_string(&flyco_core::may::MayReply::refused(
                        "the session's answer was too large to carry back",
                    ))
                    .map_err(|error| ApiError::Room(error.to_string()))?;
                }
                signals.private.answer(*id, json);
            }
            FrameSideEffect::DesktopChunk { keyframe, data } => {
                store_desktop_chunk(db, *keyframe, data, &signals.chunks)
                    .await
                    .map_err(|error| room_failed(&error))?;
            }
            FrameSideEffect::MayBrowser { report } => {
                signals.browser.report(epoch, report);
            }
            FrameSideEffect::Started(harness_session_id) => {
                put_latest(kv, KEY_HARNESS_SESSION, harness_session_id)
                    .await
                    .map_err(|error| room_failed(&error))?;
            }
            FrameSideEffect::Capabilities(capabilities) => {
                put_latest(kv, KEY_CAPABILITIES, capabilities)
                    .await
                    .map_err(|error| room_failed(&error))?;
            }
            FrameSideEffect::RepoDirty { dir, summary } => {
                note_checkout(kv, *dir, summary)
                    .await
                    .map_err(|error| room_failed(&error))?;
            }
        }
    }
    Ok(())
}

/// Atomically records one chunk of daemon frames via `daemon_frame_events` and
/// appends their emitted events (with assigned sequence numbers) to `emitted`.
async fn commit_frame_chunk(
    db: &DurableDb,
    epoch: u64,
    at_unix: u64,
    chunk: &mut [PreparedFrame<'_>],
    emitted: &mut Vec<EmittedEvent>,
) -> Result<(), ApiError> {
    let placeholders = vec!["(?, ?, ?, ?, ?, ?, ?)"; chunk.len()].join(", ");
    let statement = format!(
        "INSERT OR IGNORE INTO daemon_frame_events \
         (epoch, frame_seq, json, at_unix, turn_op, turn_id, turn_payload) \
         VALUES {placeholders}"
    );
    let mut query = db.query(&statement);
    for item in chunk.iter() {
        query = query
            .bind(epoch)
            .bind(item.frame_seq)
            .bind(item.event_json.clone())
            .bind(at_unix)
            .bind(item.turn.op.map(str::to_owned))
            .bind(item.turn.turn_id.clone())
            .bind(item.turn.payload.clone());
    }
    query.execute().await.map_err(|error| room_failed(&error))?;

    let first_seq = chunk[0].frame_seq;
    let last_seq = chunk[chunk.len() - 1].frame_seq;
    let seqs: Vec<FrameSeqRow> = sql!(
        db,
        "SELECT frame_seq, event_seq FROM daemon_frame_events \
         WHERE epoch = {epoch} AND frame_seq >= {first_seq} AND frame_seq <= {last_seq} \
         ORDER BY frame_seq"
    )
    .fetch_all()
    .await
    .map_err(|error| room_failed(&error))?;

    for item in chunk.iter_mut() {
        let Some(event) = item.emitted.take() else {
            continue;
        };
        let seq = seqs
            .iter()
            .find(|row| row.frame_seq == item.frame_seq)
            .and_then(|row| row.event_seq);
        emitted.push(EmittedEvent { seq, event });
    }
    Ok(())
}

async fn accept_batch(
    headers: &Headers,
    batch: DaemonFrames,
    db: &DurableDb,
    kv: &DurableKv,
    cache: &Cache,
    signals: &RoomSignals,
    batch_gate: &BatchGate,
) -> Result<Json<Emitted>, ApiError> {
    internal(headers)?;
    let _guard = batch_gate.lock().await;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let Some(presence) = read_presence(db)
        .await
        .map_err(|error| room_failed(&error))?
    else {
        return Err(ApiError::Room(
            "a daemon posted frames before it attached".to_owned(),
        ));
    };
    if presence.epoch != batch.epoch {
        return Err(ApiError::RelayEpochStale {
            current: presence.epoch,
            opened: batch.epoch,
        });
    }

    let epoch = batch.epoch;
    let through: u64 = sql!(
        db,
        "SELECT through FROM daemon_frames WHERE epoch = {epoch}"
    )
    .fetch_scalar_optional()
    .await
    .map_err(|error| room_failed(&error))?
    .unwrap_or(0);
    let next = through.saturating_add(1);
    if batch.from_seq > next {
        return Err(ApiError::RelayFramesGap {
            next,
            got: batch.from_seq,
        });
    }
    // A batch may overlap the stored tail — the POST that carried its head
    // may have been answered and lost on the wire. Frames at or below
    // `through` are already applied; only the rest is new.
    let skip = usize::try_from(next.saturating_sub(batch.from_seq)).unwrap_or(usize::MAX);
    let fresh = batch.frames.get(skip..).unwrap_or(&[]);
    let first_fresh_seq = batch
        .from_seq
        .saturating_add(u64::try_from(skip).unwrap_or(0));

    // Validate and encode every fresh frame up front so a bad frame fails
    // before anything touches storage.
    let mut prepared = Vec::with_capacity(fresh.len());
    for (offset, frame) in fresh.iter().enumerate() {
        let frame_seq = first_fresh_seq.saturating_add(u64::try_from(offset).unwrap_or(0));
        prepared.push(prepare_daemon_frame(frame_seq, frame)?);
    }

    let mut emitted = Vec::with_capacity(prepared.len());
    let at_unix = now_unix();

    // Commit each chunk atomically: `daemon_frame_events_apply` inserts
    // recorded rows into `events`, projects `turns`, and advances
    // `daemon_frames.through` inside one SQLite statement so a mid-batch
    // storage failure can never duplicate events on retry.
    for chunk in prepared.chunks_mut(MAX_FRAME_ROWS_PER_STATEMENT) {
        apply_frame_side_effects(db, kv, cache, signals, epoch, chunk).await?;
        commit_frame_chunk(db, epoch, at_unix, chunk, &mut emitted).await?;
    }

    let ack_through = batch.ack_through;
    if ack_through > 0 {
        sql!(db, "DELETE FROM daemon_commands WHERE seq <= {ack_through}")
            .execute()
            .await
            .map_err(|error| room_failed(&error))?;
    }

    // A POST is contact: a daemon whose command stream died but which is
    // still talking is alive, and the marker should say so until the
    // stream catches up again.
    let live_until = now_unix().saturating_add(PRESENCE_TTL_SECONDS);
    sql!(
        db,
        "UPDATE daemon_presence SET live_until = {live_until} \
         WHERE id = 0 AND epoch = {epoch}"
    )
    .execute()
    .await
    .map_err(|error| room_failed(&error))?;

    Ok(Json(Emitted { events: emitted }))
}

// ── The room's command surface ──

/// Runs a control-plane command against the room.
///
/// The Worker calls this after it has done the durable half of the work —
/// recording an approval decision in D1, applying a budget signal — so the
/// live half can never disagree with what was persisted. The answer names
/// every event the command produced, for the Worker to fan out.
async fn run_command(
    headers: Headers,
    Json(command): Json<ControlToDaemon>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Json<Emitted>> {
    dispatch_command(&headers, &command, &db, &cache, &signals.commands)
        .await
        .into()
}

async fn dispatch_command(
    headers: &Headers,
    command: &ControlToDaemon,
    db: &DurableDb,
    cache: &Cache,
    commands: &Signal,
) -> Result<Json<Emitted>, ApiError> {
    internal(headers)?;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;

    // A stale presence marker gets announced once, before anything else
    // the command produces, so a watcher learns the daemon is gone ahead
    // of whatever the command itself has to say. The flag keeps the
    // offline paths below from saying it a second time in the same call.
    let mut events = Vec::new();
    let gone_announced = announce_stale_presence(db, &mut events)
        .await
        .map_err(|error| room_failed(&error))?;
    let live = daemon_live(db).await.map_err(|error| room_failed(&error))?;

    match command {
        ControlToDaemon::UserMessage { text, origin } => {
            deliver_user_message(db, cache, commands, live, text, *origin, &mut events).await?;
        }
        ControlToDaemon::ShellCommand { command } => {
            deliver_shell_command(
                db,
                cache,
                commands,
                live,
                gone_announced,
                command,
                &mut events,
            )
            .await?;
        }
        // A pane size is a state, not an instant: it is kept for whichever
        // daemon attaches next, and one that is here now is told at once.
        // A daemon not being here is not news worth announcing for it —
        // the pane was fitted while the machine was still being built,
        // which is the ordinary case.
        ControlToDaemon::TerminalResize { cols, rows } => {
            remember_terminal_size(db, cache, *cols, *rows)
                .await
                .map_err(|error| room_failed(&error))?;
            if live {
                queue_command(db, command, commands)
                    .await
                    .map_err(|error| room_failed(&error))?;
            }
        }
        // Composed by the room itself as it ends a superseded stream —
        // the one command nobody may send it.
        ControlToDaemon::Superseded => {
            return Err(ApiError::RoomRefused(Box::new(Problem::of_type(
                "superseded-is-room-composed",
                400,
                "Bad Request",
                "superseded is the room's own last word on a superseded stream, not a command it accepts",
            ))));
        }
        // Desktop input never queues through the generic path either:
        // `drive_desktop_input` keeps keystrokes volatile, and a row
        // here would rest them in the persisted queue.
        ControlToDaemon::DesktopInput { .. } => {
            return Err(ApiError::RoomRefused(Box::new(Problem::of_type(
                "desktop-input-private",
                400,
                "Bad Request",
                "desktop input rides its own route — the open queue never sees keystrokes",
            ))));
        }
        // A browser command is the room's own word on the browser —
        // composed by the book and drained by the command feed, never
        // accepted here and never persisted.
        ControlToDaemon::MayBrowser { .. } => {
            return Err(ApiError::RoomRefused(Box::new(Problem::of_type(
                "may-browser-room-composed",
                400,
                "Bad Request",
                "a May browser command rides the room's own queue, not the open one",
            ))));
        }
        // A private May action never queues through the generic path:
        // `ask` keeps its payload volatile, and a command here would
        // rest it in the persisted queue.
        ControlToDaemon::MayAction { action, .. } if action.is_private() => {
            return Err(ApiError::RoomRefused(Box::new(Problem::of_type(
                "may-command-private",
                400,
                "Bad Request",
                "a private May action rides the asked route, not the open queue",
            ))));
        }
        _ => {
            // Everything else queues only while a daemon is attached. The
            // commands that must not be lost are exactly the ones
            // `survives_a_disconnect` names, plus user messages and shell
            // commands handled above; an interrupt or keystroke held for a
            // daemon that reconnects an hour later would arrive as an
            // instruction about a turn that no longer exists. Whoever sent
            // one, and everyone else watching, is told the machine is off
            // the room instead — a client that pressed Stop and was told
            // nothing waits on a turn no longer being run.
            if live || command.survives_a_disconnect() {
                queue_command(db, command, commands)
                    .await
                    .map_err(|error| room_failed(&error))?;
            } else {
                tracing::warn!(
                    ?command,
                    "dropped a command: this session has no daemon attached"
                );
                if !gone_announced {
                    events.push(EmittedEvent {
                        seq: None,
                        event: ClientEvent::MachineConnection { connected: false },
                    });
                }
            }
            events.extend(echo_of(db, cache, command).await?);
        }
    }
    Ok(Json(Emitted { events }))
}

/// Whether the daemon's presence marker is still inside its deadline.
async fn daemon_live(db: &DurableDb) -> Result<bool, DurableObjectError> {
    let Some(presence) = read_presence(db).await? else {
        return Ok(false);
    };
    Ok(presence.live_until >= now_unix())
}

/// Reads the presence row, if an attach has ever written one.
async fn read_presence(db: &DurableDb) -> Result<Option<PresenceRow>, DurableObjectError> {
    sql!(
        db,
        "SELECT epoch, live_until, gone_reported FROM daemon_presence WHERE id = 0"
    )
    .fetch_optional()
    .await
    .map_err(|error| stored(&error))
}

/// Emits `MachineConnection{false}` once for an attach that has expired.
///
/// The flag on the presence row is what makes this once *ever*: every
/// room call checks the marker, and only the first to find it stale says
/// so. The returned bool is what makes it once *per call*: the offline
/// paths announce it themselves for a daemon that was already known gone.
async fn announce_stale_presence(
    db: &DurableDb,
    events: &mut Vec<EmittedEvent>,
) -> Result<bool, DurableObjectError> {
    let Some(presence) = read_presence(db).await? else {
        return Ok(false);
    };
    if presence.live_until >= now_unix() || presence.gone_reported != 0 {
        return Ok(false);
    }
    sql!(
        db,
        "UPDATE daemon_presence SET gone_reported = 1 WHERE id = 0"
    )
    .execute()
    .await
    .map_err(|error| stored(&error))?;
    events.push(EmittedEvent {
        seq: None,
        event: ClientEvent::MachineConnection { connected: false },
    });
    Ok(true)
}

/// Records a command for the daemon's stream to hand over.
///
/// Every deliverable command is a row — the stream is a cursor over the
/// table and an acknowledgement deletes from it, so queued-but-live and
/// queued-while-away are the same mechanism at different lengths of wait.
async fn queue_command(
    db: &DurableDb,
    command: &ControlToDaemon,
    commands: &Signal,
) -> Result<u64, DurableObjectError> {
    queue_command_tagged(db, command, commands, None).await
}

/// [`queue_command`] with `may_epoch` naming the attach a May action is
/// live for — `None` on every ordinary command. The tag lives inside
/// the stored JSON document, an at-rest mark the claim strips before
/// the command goes on the wire.
async fn queue_command_tagged(
    db: &DurableDb,
    command: &ControlToDaemon,
    commands: &Signal,
    may_epoch: Option<u64>,
) -> Result<u64, DurableObjectError> {
    let mut value = command_value(command)?;
    if let Some(epoch) = may_epoch
        && let Some(object) = value.as_object_mut()
    {
        object.insert("may_epoch".to_owned(), epoch.into());
    }
    insert_command_value(db, &value, commands).await
}

/// Queues a private command's marker — the row names the request and
/// the attach it is live for, nothing else: the payload lives in the
/// activation's [`PrivateCommands`] until the addressed daemon claims it,
/// so an answer carrying a secret never rests in the persisted queue.
async fn queue_private_marker(
    db: &DurableDb,
    id: WorkdirRequestId,
    commands: &Signal,
    epoch: u64,
) -> Result<u64, DurableObjectError> {
    let marker = serde_json::json!({
        "may_private": id.to_string(),
        "may_epoch": epoch,
    });
    insert_command_value(db, &marker, commands).await
}

/// The queue's single insert — a serialized document, its `seq`, and
/// the signal that wakes the daemon's command stream.
async fn insert_command_value(
    db: &DurableDb,
    value: &serde_json::Value,
    commands: &Signal,
) -> Result<u64, DurableObjectError> {
    let json = serde_json::to_string(value)
        .map_err(|error| DurableObjectError::Serialization(error.to_string()))?;
    let seq = sql!(
        db,
        "INSERT INTO daemon_commands (json, at_unix) VALUES ({json}, {now_unix()}) RETURNING seq"
    )
    .fetch_scalar()
    .await
    .map_err(|error| stored(&error))?;
    commands.notify();
    Ok(seq)
}

/// Records a user message, echoes it, and queues it for the daemon.
///
/// The one path a user message takes, whichever door it came in by. The
/// recorded event comes first — the message is conversation, and a replay
/// without it would show answers to questions nobody asked — and the
/// command row follows, because a daemon that is away is still owed the
/// message: it is the whole point of the session, and the user has no way
/// to know it was thrown away.
async fn deliver_user_message(
    db: &DurableDb,
    cache: &Cache,
    commands: &Signal,
    live: bool,
    text: &str,
    origin: MessageOrigin,
    events: &mut Vec<EmittedEvent>,
) -> Result<(), ApiError> {
    let seq = append(
        db,
        cache,
        &ClientEvent::UserMessage {
            text: text.to_owned(),
            origin,
        },
    )
    .await
    .map_err(|error| room_failed(&error))?;
    events.push(EmittedEvent {
        seq: Some(seq),
        event: ClientEvent::UserMessage {
            text: text.to_owned(),
            origin,
        },
    });

    // The origin travels no further. What reaches the harness is the
    // text: a model told that its next instruction was written by a
    // program would reason about the framing instead of the work.
    let command = ControlToDaemon::UserMessage {
        text: text.to_owned(),
        origin: MessageOrigin::User,
    };
    queue_command(db, &command, commands)
        .await
        .map_err(|error| room_failed(&error))?;
    if !live {
        tracing::info!("queued a user message for a daemon that is not attached yet");
    }
    Ok(())
}

/// Records a `!` shell command, echoes it, and queues it for the daemon
/// (docs/ux.md §9.3).
///
/// The room is where a run gets its identity. The client sends a bare
/// [`ControlToDaemon::ShellCommand`]; this mints the [`ShellRunId`] that
/// the recorded row, every output chunk and the exit status are keyed by,
/// and reissues the command to the daemon as [`ControlToDaemon::RunShell`].
/// One writer assigning one identity is what keeps two clients running
/// `!` commands at the same moment from having their output attached to
/// each other's row.
///
/// Recorded before it is queued, like a user message, because a `!`
/// command is something a person did to this session: a replay without it
/// would show a build's output with nothing saying what was built.
///
/// Nothing waits for a daemon that is away. A command held for one that
/// turns up an hour later would run against a working tree the user is no
/// longer looking at — so a session with no daemon attached gets an
/// immediate [`ShellOutcome::Offline`](flyco_core::ShellOutcome::Offline)
/// instead of silence.
async fn deliver_shell_command(
    db: &DurableDb,
    cache: &Cache,
    commands: &Signal,
    live: bool,
    gone_announced: bool,
    command: &str,
    events: &mut Vec<EmittedEvent>,
) -> Result<(), ApiError> {
    let run = ShellRunId::generate();
    let asked = ClientEvent::ShellCommand {
        run,
        command: command.to_owned(),
    };
    let seq = append(db, cache, &asked)
        .await
        .map_err(|error| room_failed(&error))?;
    events.push(EmittedEvent {
        seq: Some(seq),
        event: asked,
    });

    if live {
        let instruction = ControlToDaemon::RunShell {
            run,
            command: command.to_owned(),
        };
        queue_command(db, &instruction, commands)
            .await
            .map_err(|error| room_failed(&error))?;
        return Ok(());
    }

    tracing::warn!(%run, "a shell command arrived while this session had no daemon attached");
    // Both halves of the truth: this run is over before it started, and
    // the reason is that the machine is not on the room.
    if !gone_announced {
        events.push(EmittedEvent {
            seq: None,
            event: ClientEvent::MachineConnection { connected: false },
        });
    }
    let offline = ClientEvent::ShellExited {
        run,
        outcome: flyco_core::ShellOutcome::Offline,
        truncated: false,
    };
    let seq = append(db, cache, &offline)
        .await
        .map_err(|error| room_failed(&error))?;
    events.push(EmittedEvent {
        seq: Some(seq),
        event: offline,
    });
    Ok(())
}

/// The event a command echoes to watchers, when it has one.
///
/// A model or permission-mode change is echoed whether the daemon took
/// the command or the room queued it: the change is already recorded, so
/// a browser watching a session between machines still sees the line —
/// the model is what the next machine comes up on.
async fn echo_of(
    db: &DurableDb,
    cache: &Cache,
    command: &ControlToDaemon,
) -> Result<Vec<EmittedEvent>, ApiError> {
    let (event, recorded) = match command {
        ControlToDaemon::ApprovalDecision { id, decision, .. } => (
            ClientEvent::ApprovalDecided {
                id: *id,
                decision: *decision,
            },
            false,
        ),
        ControlToDaemon::Archive { .. } => (
            ClientEvent::SessionStateChanged {
                state: flyco_core::SessionState::Archived,
            },
            false,
        ),
        ControlToDaemon::SetModel { model } => (
            ClientEvent::ModelChanged {
                model: model.clone(),
            },
            true,
        ),
        ControlToDaemon::SetPermissionMode { mode } => {
            (ClientEvent::PermissionModeChanged { mode: *mode }, true)
        }
        ControlToDaemon::SetComputerUse { enabled } => {
            (ClientEvent::ComputerUseChanged { enabled: *enabled }, true)
        }
        _ => return Ok(Vec::new()),
    };

    // Recorded for an event that is *transcript* — a model change is a
    // line in the conversation, because what answers from here on is a
    // different model and a replay with no seam in it would misrepresent
    // itself. Live-only for the ones a browser re-reads from the control
    // plane anyway: an approval's decision and a lifecycle move would be
    // a second answer free to disagree with the first.
    let seq = if recorded {
        Some(
            append(db, cache, &event)
                .await
                .map_err(|error| room_failed(&error))?,
        )
    } else {
        None
    };
    Ok(vec![EmittedEvent { seq, event }])
}

/// Records one checkout's last-reported `git status` in the room's KV.
///
/// The daemon is the only thing that can see the working trees, and it
/// reports each checkout's whole `git status --short` output rather than a
/// flag, so an empty summary is the clean tree and the absence of any
/// report is "nobody has looked" — which is what
/// `GET /v1/sessions/{id}/repo-status` refuses to answer.
async fn note_checkout(
    kv: &DurableKv,
    dir: Option<&String>,
    summary: &str,
) -> Result<(), DurableObjectError> {
    let mut status: RepoStatus = kv
        .get_json(KEY_REPO_STATUS)
        .await
        .map_err(|error| DurableObjectError::Runtime(error.to_string()))?
        .unwrap_or_default();
    let checkout = CheckoutStatus {
        dir: dir.cloned(),
        dirty: !summary.trim().is_empty(),
        summary: summary.to_owned(),
    };
    match status
        .checkouts
        .iter_mut()
        .find(|entry| entry.dir == checkout.dir)
    {
        Some(entry) => *entry = checkout,
        None => status.checkouts.push(checkout),
    }
    put_latest(kv, KEY_REPO_STATUS, &status).await
}

/// Appends one event to the room's replayable stream, and answers with
/// the position it took.
///
/// The position is read back rather than counted in the struct: the room
/// is rebuilt around every event, and `AUTOINCREMENT` is the only thing
/// here that stays monotonic across that and across two writes racing in
/// one wake-up.
async fn append(
    db: &DurableDb,
    cache: &Cache,
    event: &ClientEvent,
) -> Result<u64, DurableObjectError> {
    let json = serde_json::to_string(event)
        .map_err(|error| DurableObjectError::Serialization(error.to_string()))?;
    let at_unix = now_unix();

    ensure_schema(db, cache).await?;
    sql!(
        db,
        "INSERT INTO events (json, at_unix) VALUES ({json}, {at_unix})"
    )
    .execute()
    .await
    .map_err(|error| stored(&error))?;

    // Single-threaded per room: nothing else can have appended between
    // the insert above and this read.
    let seq: u64 = sql!(db, "SELECT seq FROM events ORDER BY seq DESC LIMIT 1")
        .fetch_scalar_optional()
        .await
        .map_err(|error| stored(&error))?
        .ok_or_else(|| {
            DurableObjectError::Runtime("an appended event had no position".to_owned())
        })?;
    project_turn_event(db, seq, at_unix, event).await?;
    Ok(seq)
}

/// Projects one event into `turns` / `turn_pending_prompt` when it is a
/// turn boundary or user prompt. Non-turn events cost zero SQL statements.
async fn project_turn_event(
    db: &DurableDb,
    seq: u64,
    at_unix: u64,
    event: &ClientEvent,
) -> Result<(), DurableObjectError> {
    match event {
        ClientEvent::UserMessage { text, .. } => {
            let prompt = excerpt(text, PROMPT_EXCERPT_CHARS);
            sql!(
                db,
                "INSERT INTO turn_pending_prompt (id, excerpt) VALUES (0, {prompt}) \
                 ON CONFLICT (id) DO UPDATE SET excerpt = excluded.excerpt"
            )
            .execute()
            .await
            .map_err(|error| stored(&error))?;
        }
        ClientEvent::Harness {
            event: HarnessEvent::TurnStarted { turn_id },
        } => {
            let turn_id = turn_id.as_str();
            let prompt: String = sql!(db, "SELECT excerpt FROM turn_pending_prompt WHERE id = 0")
                .fetch_scalar_optional()
                .await
                .map_err(|error| stored(&error))?
                .unwrap_or_default();
            sql!(
                db,
                "INSERT OR IGNORE INTO turns \
                 (seq, turn_id, started_at_unix, completed_at_unix, prompt_excerpt, usage_json) \
                 VALUES ({seq}, {turn_id}, {at_unix}, NULL, {prompt}, NULL)"
            )
            .execute()
            .await
            .map_err(|error| stored(&error))?;
            sql!(db, "DELETE FROM turn_pending_prompt WHERE id = 0")
                .execute()
                .await
                .map_err(|error| stored(&error))?;
        }
        ClientEvent::Harness {
            event: HarnessEvent::TurnCompleted { turn_id, usage },
        } => {
            let turn_id = turn_id.as_str();
            let usage_json = serde_json::to_string(usage)
                .map_err(|error| DurableObjectError::Serialization(error.to_string()))?;
            sql!(
                db,
                "UPDATE turns SET completed_at_unix = {at_unix}, usage_json = {usage_json} \
                 WHERE seq = (SELECT seq FROM turns ORDER BY seq DESC LIMIT 1) \
                 AND turn_id = {turn_id} AND completed_at_unix IS NULL"
            )
            .execute()
            .await
            .map_err(|error| stored(&error))?;
        }
        ClientEvent::Harness {
            event: HarnessEvent::TurnFailed { turn_id, .. },
        } => {
            let turn_id = turn_id.as_str();
            sql!(
                db,
                "UPDATE turns SET completed_at_unix = {at_unix} \
                 WHERE seq = (SELECT seq FROM turns ORDER BY seq DESC LIMIT 1) \
                 AND turn_id = {turn_id} AND completed_at_unix IS NULL"
            )
            .execute()
            .await
            .map_err(|error| stored(&error))?;
        }
        _ => {}
    }
    Ok(())
}

/// The browser's terminal pane, as it was last fitted.
#[derive(Debug, skyzen::FromRow)]
struct TerminalSizeRow {
    cols: u16,
    rows: u16,
}

/// Records the size of the client's terminal pane.
async fn remember_terminal_size(
    db: &DurableDb,
    cache: &Cache,
    cols: u16,
    rows: u16,
) -> Result<(), DurableObjectError> {
    ensure_schema(db, cache).await?;
    sql!(
        db,
        "INSERT INTO terminal_size (id, cols, rows) VALUES (0, {cols}, {rows}) \
         ON CONFLICT (id) DO UPDATE SET cols = excluded.cols, rows = excluded.rows"
    )
    .execute()
    .await
    .map_err(|error| stored(&error))?;
    Ok(())
}

/// KV key holding the harness-native session id a resume needs.
const KEY_HARNESS_SESSION: &str = "room:harness_session_id";

/// KV key holding the newest capability set the harness advertised.
const KEY_CAPABILITIES: &str = "room:capabilities";

/// KV key holding the working tree the daemon last reported.
const KEY_REPO_STATUS: &str = "room:repo_status";

async fn put_latest<T: Serialize + Sync>(
    kv: &DurableKv,
    key: &str,
    value: &T,
) -> Result<(), DurableObjectError> {
    kv.put_json(key, value)
        .await
        .map_err(|error| DurableObjectError::Runtime(error.to_string()))
}

/// The schema this build expects.
///
/// The durable answer to "is the schema already there" lives in the
/// `schema_meta` table [`crate::schema_version`] keeps, and the object
/// itself remembers having read it: checking an answer the object already
/// holds costs nothing at all, which is what the hot paths — each event
/// append, each page read, each attach — need the answer to cost. Bump it
/// when the DDL below changes so a room built by an older build upgrades
/// once, on its next call.
const SCHEMA_VERSION: i64 = 4;

/// DDL statements applied once per room when upgrading to [`SCHEMA_VERSION`].
const SCHEMA_STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS events (\
     seq     INTEGER PRIMARY KEY AUTOINCREMENT, \
     json    TEXT    NOT NULL, \
     at_unix INTEGER NOT NULL)",
    // Every command owed to the daemon, whether it is attached or
    // not. The command stream is a cursor over this table; a row is
    // deleted the moment the daemon acknowledges past it, so the
    // table is a delivery log rather than a transcript — what a
    // command *was* is in `events` where it matters.
    "CREATE TABLE IF NOT EXISTS daemon_commands (\
     seq     INTEGER PRIMARY KEY AUTOINCREMENT, \
     json    TEXT    NOT NULL, \
     at_unix INTEGER NOT NULL)",
    // Exactly one row, because a room has exactly one daemon. The
    // epoch names the current attach; `live_until` is the deadline its
    // contact renews; `gone_reported` is what makes the first caller
    // past that deadline the only one to announce it. The CHECK is
    // what makes one row structural rather than a convention.
    "CREATE TABLE IF NOT EXISTS daemon_presence (\
     id            INTEGER PRIMARY KEY CHECK (id = 0), \
     epoch         INTEGER NOT NULL, \
     live_until    INTEGER NOT NULL, \
     gone_reported INTEGER NOT NULL)",
    // One row per attach, recording how far into that epoch's frame
    // numbering the room has stored. A retransmitted batch is answered
    // from this without reapplying a frame of it; a gap is refused.
    "CREATE TABLE IF NOT EXISTS daemon_frames (\
     epoch   INTEGER PRIMARY KEY, \
     through INTEGER NOT NULL)",
    // The size the client's terminal pane last reported, handed to
    // every daemon's fresh command stream: a daemon that was still
    // booting when the pane opened, or one restarted by a resize, has
    // a PTY at its default size and no other way to learn the real
    // one (issue #258). One row, because a session has one pane
    // size — the last client to fit its pane wins.
    "CREATE TABLE IF NOT EXISTS terminal_size (\
     id   INTEGER PRIMARY KEY CHECK (id = 0), \
     cols INTEGER NOT NULL, \
     rows INTEGER NOT NULL)",
    // One row per answered question about the checkout, keyed by the
    // id the Worker minted for it and deleted the moment the held
    // question serves it. A table rather than KV because these expire: the
    // sweep in `store_workdir_reply` needs to find rows by age, which
    // is a query and not a key.
    "CREATE TABLE IF NOT EXISTS workdir_replies (\
     id      TEXT    PRIMARY KEY, \
     json    TEXT    NOT NULL, \
     at_unix INTEGER NOT NULL)",
    // The TTL sweep in `store_workdir_reply` deletes by `at_unix`;
    // without this index every store scans the whole table.
    "CREATE INDEX IF NOT EXISTS workdir_replies_at ON workdir_replies (at_unix)",
    // The room's row-read ledger — one row per UTC day, debited by
    // `row_budget::charge_reads`, and the circuit breaker that keeps a
    // runaway reader here from spending the account's quota.
    crate::row_budget::SCHEMA,
    // The desktop stream's GOP tail: the newest keyframe plus
    // everything encoded since. Not `events` — a replayed transcript
    // is not a screen recording — and bounded, so a live session
    // cannot grow it without limit.
    "CREATE TABLE IF NOT EXISTS desktop_chunks (\
     seq      INTEGER PRIMARY KEY AUTOINCREMENT, \
     keyframe INTEGER NOT NULL, \
     data     TEXT    NOT NULL, \
     at_unix  INTEGER NOT NULL)",
    // One lease per browser watching the desktop stream. A row is a
    // heartbeat — the stream and its takeover and input calls renew
    // `live_until` — so a tab that dies stops counting, and a
    // takeover it held lapses, on the deadline rather than on a close
    // event nothing sends. `takeover` marks the one row allowed to
    // drive the screen.
    "CREATE TABLE IF NOT EXISTS desktop_watchers (\
     id         INTEGER PRIMARY KEY AUTOINCREMENT, \
     takeover   INTEGER NOT NULL, \
     live_until INTEGER NOT NULL)",
    // What the daemon was last told about its desktop audience. The
    // conditional updates in `note_audience`/`note_takeover` make a
    // flip atomic — whichever room call lands it is the one that
    // emits the command, so a join racing an expiry can never emit
    // the same transition twice. One row, like the pane size.
    "CREATE TABLE IF NOT EXISTS desktop_state (\
     id       INTEGER PRIMARY KEY CHECK (id = 0), \
     watching INTEGER NOT NULL, \
     takeover INTEGER NOT NULL)",
    // The row the conditional updates CAS against; absent it, a
    // first flip would have nothing to flip from.
    "INSERT OR IGNORE INTO desktop_state (id, watching, takeover) VALUES (0, 0, 0)",
    // Lightweight turn projection maintained beside `events` so
    // `GET /v1/sessions/{id}/turns` reads O(turns) rows instead of
    // scanning thousands of streaming deltas, and never stalls when
    // one turn spans >500 events.
    "CREATE TABLE IF NOT EXISTS turns (\
     seq               INTEGER PRIMARY KEY, \
     turn_id           TEXT    NOT NULL, \
     started_at_unix   INTEGER NOT NULL, \
     completed_at_unix INTEGER, \
     prompt_excerpt    TEXT    NOT NULL, \
     usage_json        TEXT)",
    // Pending user prompt waiting for the next `TurnStarted` event.
    "CREATE TABLE IF NOT EXISTS turn_pending_prompt (\
     id      INTEGER PRIMARY KEY CHECK (id = 0), \
     excerpt TEXT    NOT NULL)",
    // One-shot backfill cursor for rooms upgraded from schema v3 that
    // already hold pre-projection rows in `events`. Brand-new rooms
    // start with `end_seq = 0` and never scan `events`.
    "CREATE TABLE IF NOT EXISTS turn_backfill (\
     id       INTEGER PRIMARY KEY CHECK (id = 0), \
     next_seq INTEGER NOT NULL, \
     end_seq  INTEGER NOT NULL)",
    "INSERT OR IGNORE INTO turn_backfill (id, next_seq, end_seq) \
     VALUES (0, 0, COALESCE((SELECT MAX(seq) FROM events), 0))",
    // Per-frame receipt log for atomic, idempotent `accept_batch`
    // writes. Inserting rows here fires `daemon_frame_events_apply`
    // in the same implicit SQLite transaction, appending recorded
    // events, projecting turn boundaries, and advancing
    // `daemon_frames.through` atomically without BEGIN/COMMIT.
    "CREATE TABLE IF NOT EXISTS daemon_frame_events (\
     epoch        INTEGER NOT NULL, \
     frame_seq    INTEGER NOT NULL, \
     json         TEXT, \
     at_unix      INTEGER NOT NULL, \
     turn_op      TEXT, \
     turn_id      TEXT, \
     turn_payload TEXT, \
     event_seq    INTEGER, \
     PRIMARY KEY (epoch, frame_seq))",
    "CREATE TRIGGER IF NOT EXISTS daemon_frame_events_apply \
     AFTER INSERT ON daemon_frame_events \
     BEGIN \
         INSERT INTO events (json, at_unix) \
         SELECT NEW.json, NEW.at_unix WHERE NEW.json IS NOT NULL; \
         UPDATE daemon_frame_events \
         SET event_seq = last_insert_rowid() \
         WHERE epoch = NEW.epoch AND frame_seq = NEW.frame_seq AND NEW.json IS NOT NULL; \
         INSERT OR IGNORE INTO turns \
             (seq, turn_id, started_at_unix, completed_at_unix, prompt_excerpt, usage_json) \
         SELECT (SELECT event_seq FROM daemon_frame_events \
                 WHERE epoch = NEW.epoch AND frame_seq = NEW.frame_seq), \
                NEW.turn_id, \
                NEW.at_unix, \
                NULL, \
                COALESCE((SELECT excerpt FROM turn_pending_prompt WHERE id = 0), ''), \
                NULL \
         WHERE NEW.turn_op = 'start'; \
         DELETE FROM turn_pending_prompt WHERE id = 0 AND NEW.turn_op = 'start'; \
         UPDATE turns \
         SET completed_at_unix = NEW.at_unix, usage_json = NEW.turn_payload \
         WHERE NEW.turn_op = 'complete' \
           AND seq = (SELECT seq FROM turns ORDER BY seq DESC LIMIT 1) \
           AND turn_id = NEW.turn_id \
           AND completed_at_unix IS NULL; \
         UPDATE turns \
         SET completed_at_unix = NEW.at_unix \
         WHERE NEW.turn_op = 'fail' \
           AND seq = (SELECT seq FROM turns ORDER BY seq DESC LIMIT 1) \
           AND turn_id = NEW.turn_id \
           AND completed_at_unix IS NULL; \
         INSERT INTO daemon_frames (epoch, through) VALUES (NEW.epoch, NEW.frame_seq) \
         ON CONFLICT (epoch) DO UPDATE SET \
             through = max(excluded.through, daemon_frames.through); \
     END",
];

/// Creates the room's tables if this is its first write.
///
/// `AUTOINCREMENT` rather than a counter in the struct: the sequences
/// have to be monotonic across the object being rebuilt around every
/// event, and the database is the only thing here that guarantees it.
async fn ensure_schema(db: &DurableDb, cache: &Cache) -> Result<(), DurableObjectError> {
    crate::schema_version::ensure(db, cache, SCHEMA_VERSION, SCHEMA_STATEMENTS).await
}

/// The room's own database failed, which is a runtime fault rather than
/// anything a caller did.
fn stored(error: &skyzen_services::DurableDbError) -> DurableObjectError {
    DurableObjectError::Runtime(error.to_string())
}

// ── The room's own HTTP surface ──

/// Reads the internal headers a Worker→room call must carry.
fn internal(headers: &Headers) -> Result<(), ApiError> {
    if headers.get(HEADER_INTERNAL) == Some(INTERNAL) {
        Ok(())
    } else {
        Err(ApiError::Room(
            "a room route was reached without the internal marker".to_owned(),
        ))
    }
}

/// Appends a control-plane event to the room's stream and reports it for
/// fan-out.
///
/// The other half of [`run_command`]: a command is something the *daemon*
/// must act on, and this is something only the user needs to see. The
/// provisioning timeline is the case that needs it — the queue knows the
/// machine was reserved minutes before any daemon exists to say so — and
/// it is appended rather than only emitted, because a browser opened
/// after provisioning finished must still be able to replay how long each
/// stage took.
async fn run_broadcast(
    headers: Headers,
    Json(event): Json<ClientEvent>,
    State(cache): State<Cache>,
    db: DurableDb,
) -> Outcome<Json<Emitted>> {
    dispatch_broadcast(&headers, &event, &db, &cache)
        .await
        .into()
}

async fn dispatch_broadcast(
    headers: &Headers,
    event: &ClientEvent,
    db: &DurableDb,
    cache: &Cache,
) -> Result<Json<Emitted>, ApiError> {
    internal(headers)?;
    let seq = append(db, cache, event)
        .await
        .map_err(|error| room_failed(&error))?;
    Ok(Json(Emitted {
        events: vec![EmittedEvent {
            seq: Some(seq),
            event: event.clone(),
        }],
    }))
}

/// Serves a page of the room's event tail.
async fn read_events(
    headers: Headers,
    Query(cursor): Query<EventCursor>,
    State(cache): State<Cache>,
    db: DurableDb,
) -> Outcome<Json<EventPage>> {
    page(&headers, cursor.after.unwrap_or(0), &db, &cache)
        .await
        .into()
}

async fn page(
    headers: &Headers,
    after: u64,
    db: &DurableDb,
    cache: &Cache,
) -> Result<Json<EventPage>, ApiError> {
    internal(headers)?;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;

    // One row past the page tells the caller whether to come back,
    // without a second `COUNT(*)` over a table that only grows.
    let limit = EVENT_PAGE_LIMIT + 1;
    // The refusal check runs before the select: a room whose day is spent
    // is turned away for the ledger's one row rather than the `limit` it
    // asked for — the case a runaway follower makes hot.
    crate::row_budget::check_budget(db).await?;
    let rows: Vec<EventRow> = sql!(
        db,
        "SELECT seq, json, at_unix FROM events WHERE seq > {after} ORDER BY seq LIMIT {limit}"
    )
    .fetch_all()
    .await
    .map_err(|error| ApiError::Room(error.to_string()))?;
    // The debit is the rows the select read, not the bound it was asked
    // for: an empty page costs the check's ledger read and no write.
    crate::row_budget::debit_reads(db, rows.len() as u64).await?;

    let more = rows.len() > EVENT_PAGE_LIMIT as usize;
    let events = rows
        .into_iter()
        .take(EVENT_PAGE_LIMIT as usize)
        .map(Into::into)
        .collect();

    Ok(Json(EventPage { events, more }))
}

/// Serves one page of the room's projected turn summaries.
async fn read_turns(
    headers: Headers,
    Query(cursor): Query<TurnCursor>,
    State(cache): State<Cache>,
    db: DurableDb,
) -> Outcome<Json<TurnPage>> {
    turns_page(
        &headers,
        cursor.after.unwrap_or(0),
        cursor.limit.unwrap_or(crate::turns::MAX_TURNS_PER_PAGE),
        &db,
        &cache,
    )
    .await
    .into()
}

/// Backfills `turns` from pre-schema-v4 `events` rows, bounded by `row_budget`.
///
/// Brand-new rooms start with `end_seq = 0`, so this is a single keyed lookup
/// and zero event scans. Upgraded rooms catch up once in `EVENT_PAGE_LIMIT`
/// chunks under the daily row-read budget.
async fn backfill_turns(db: &DurableDb) -> Result<(), ApiError> {
    let Some(mut progress): Option<TurnBackfillRow> = sql!(
        db,
        "SELECT next_seq, end_seq FROM turn_backfill WHERE id = 0"
    )
    .fetch_optional()
    .await
    .map_err(|error| ApiError::Room(error.to_string()))?
    else {
        return Ok(());
    };
    while progress.next_seq < progress.end_seq {
        crate::row_budget::check_budget(db).await?;
        let next_seq = progress.next_seq;
        let end_seq = progress.end_seq;
        let limit = EVENT_PAGE_LIMIT;
        let rows: Vec<EventRow> = sql!(
            db,
            "SELECT seq, json, at_unix FROM events \
             WHERE seq > {next_seq} AND seq <= {end_seq} ORDER BY seq LIMIT {limit}"
        )
        .fetch_all()
        .await
        .map_err(|error| ApiError::Room(error.to_string()))?;
        crate::row_budget::debit_reads(db, rows.len() as u64).await?;
        if rows.is_empty() {
            sql!(
                db,
                "UPDATE turn_backfill SET next_seq = {end_seq} WHERE id = 0"
            )
            .execute()
            .await
            .map_err(|error| ApiError::Room(error.to_string()))?;
            break;
        }
        let mut last_seq = next_seq;
        for row in rows {
            last_seq = row.seq;
            let event: ClientEvent = serde_json::from_value(row.json)
                .map_err(|_| ApiError::CorruptRecord("a room recorded a non-client event"))?;
            project_turn_event(db, row.seq, row.at_unix, &event)
                .await
                .map_err(|error| room_failed(&error))?;
        }
        progress.next_seq = last_seq;
        sql!(
            db,
            "UPDATE turn_backfill SET next_seq = {last_seq} WHERE id = 0"
        )
        .execute()
        .await
        .map_err(|error| ApiError::Room(error.to_string()))?;
    }
    Ok(())
}

async fn turns_page(
    headers: &Headers,
    after: u64,
    limit: u32,
    db: &DurableDb,
    cache: &Cache,
) -> Result<Json<TurnPage>, ApiError> {
    internal(headers)?;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    backfill_turns(db).await?;

    let page_limit = limit.clamp(1, crate::turns::MAX_TURNS_PER_PAGE);
    let fetch_limit = page_limit + 1;
    crate::row_budget::check_budget(db).await?;
    let rows: Vec<TurnRow> = sql!(
        db,
        "SELECT seq, turn_id, started_at_unix, completed_at_unix, prompt_excerpt, usage_json \
         FROM turns WHERE seq > {after} ORDER BY seq LIMIT {fetch_limit}"
    )
    .fetch_all()
    .await
    .map_err(|error| ApiError::Room(error.to_string()))?;
    crate::row_budget::debit_reads(db, rows.len() as u64).await?;

    let more = rows.len() > page_limit as usize;
    let mut turns = Vec::with_capacity(rows.len().min(page_limit as usize));
    let mut last_seq = after;
    for row in rows.into_iter().take(page_limit as usize) {
        last_seq = row.seq;
        let usage: Option<UsageReport> = match row.usage_json {
            Some(json) => Some(serde_json::from_str(&json).map_err(|_| {
                ApiError::CorruptRecord("a room recorded an unreadable turn usage report")
            })?),
            None => None,
        };
        turns.push(TurnSummary {
            turn_id: row.turn_id,
            started_at_unix: row.started_at_unix,
            completed_at_unix: row.completed_at_unix,
            prompt_excerpt: row.prompt_excerpt,
            usage,
        });
    }

    Ok(Json(TurnPage {
        turns,
        next_cursor: more.then(|| last_seq.to_string()),
    }))
}

/// Serves the working tree the daemon last reported.
async fn read_repo_status(headers: Headers, kv: DurableKv) -> Outcome<Json<RepoStatus>> {
    repo_status(&headers, &kv).await.into()
}

async fn repo_status(headers: &Headers, kv: &DurableKv) -> Result<Json<RepoStatus>, ApiError> {
    internal(headers)?;
    kv.get_json::<RepoStatus>(KEY_REPO_STATUS)
        .await
        .map_err(|error| ApiError::Room(error.to_string()))?
        .map(Json)
        .ok_or(ApiError::RepoStatusUnknown)
}

/// How long an answered workdir question is kept for its asker.
///
/// The Worker that asked holds its request open for a few seconds and
/// then gives up, so anything older than this is an answer nobody came
/// back for — a browser that closed the tab, or a request that timed
/// out. Swept on the next write rather than on a timer: a room that is
/// answering questions is exactly the room that has rows to sweep.
const WORKDIR_REPLY_TTL_SECONDS: u64 = 120;

/// How long a held workdir question waits for its answer.
///
/// A diff of a large tree runs git twice on the session VM, so this is
/// generous by the standards of a REST call — and it is still bounded,
/// because the browser is holding a request open behind it.
const WORKDIR_DEADLINE_SECONDS: u64 = 12;

/// How long a held May action waits for its answer.
///
/// `/progress` and `/btw` run a generation on the session's model — May
/// itself bounds that work at 60s — so the room's deadline covers the
/// generation plus the transport there and back.
const MAY_DEADLINE_SECONDS: u64 = 70;

/// The largest `MayReply` body the room forwards — shared with the
/// daemon, which refuses past the same bound before the wire ever sees
/// the reply. A body that still outgrows it is replaced by a refusal
/// that always fits.
const MAY_REPLY_BYTES_MAX: usize = flyco_core::may::MAY_REPLY_BYTES_MAX;

/// The terminal event of a held workdir question that carries the answer.
pub(crate) const WORKDIR_REPLY_EVENT: &str = "reply";

/// The terminal event of a held workdir question the deadline ended.
pub(crate) const WORKDIR_TIMEOUT_EVENT: &str = "timeout";

/// Keeps a checkout answer until the Worker that asked comes back for it.
async fn store_workdir_reply(
    db: &DurableDb,
    cache: &Cache,
    id: WorkdirRequestId,
    reply: &impl serde::Serialize,
    workdir_signal: &Signal,
) -> Result<(), DurableObjectError> {
    let json = serde_json::to_string(reply)
        .map_err(|error| DurableObjectError::Serialization(error.to_string()))?;
    let key = id.to_string();
    let now = now_unix();
    ensure_schema(db, cache).await?;
    sql!(
        db,
        "INSERT INTO workdir_replies (id, json, at_unix) VALUES ({key}, {json}, {now}) \
         ON CONFLICT (id) DO UPDATE SET json = excluded.json, at_unix = excluded.at_unix"
    )
    .execute()
    .await
    .map_err(|error| stored(&error))?;

    let oldest = now.saturating_sub(WORKDIR_REPLY_TTL_SECONDS);
    sql!(db, "DELETE FROM workdir_replies WHERE at_unix < {oldest}")
        .execute()
        .await
        .map_err(|error| stored(&error))?;
    workdir_signal.notify();
    Ok(())
}

/// Puts one question about the checkout to the session's daemon and holds
/// the request open for the answer.
///
/// Answers `503` when no daemon is attached, which is the whole reason
/// this is not [`run_command`]: a browser waiting for a listing has to be
/// told at once that there is nothing to read it, rather than waiting out
/// the deadline for an answer that is never coming. When there is one,
/// the response is a stream that ends with one event — `reply` carrying
/// the daemon's answer, or `timeout` when [`WORKDIR_DEADLINE_SECONDS`]
/// passes first — so the Worker makes one call per question instead of
/// polling a collect route.
async fn ask_workdir(
    headers: Headers,
    Json(command): Json<ControlToDaemon>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Sse> {
    ask(&headers, &command, &db, &cache, &signals).await.into()
}

async fn ask(
    headers: &Headers,
    command: &ControlToDaemon,
    db: &DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<Sse, ApiError> {
    internal(headers)?;
    // The two addressed questions a Worker may hold open — a workdir
    // read and a May action — and the deadline each deserves.
    let (id, deadline_seconds) = match command {
        ControlToDaemon::InspectWorkdir { id, .. } => (*id, WORKDIR_DEADLINE_SECONDS),
        // A connection adds a 10s probe, a preflight and a discovery
        // readback to May's 60s trial. Other actions keep their own deadline.
        ControlToDaemon::MayAction {
            id,
            action:
                flyco_core::may::MayAction::Workspace {
                    request: flyco_core::may::MayWorkspaceRequest::ConnectAcp { .. },
                },
        } => (*id, MAY_DEADLINE_SECONDS + 40),
        ControlToDaemon::MayAction { id, .. } => (*id, MAY_DEADLINE_SECONDS),
        _ => {
            return Err(ApiError::Room(
                "the ask route was given something other than an addressed question".to_owned(),
            ));
        }
    };
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let presence = read_presence(db)
        .await
        .map_err(|error| room_failed(&error))?;
    let live = presence
        .as_ref()
        .is_some_and(|row| row.live_until >= now_unix());
    if !live {
        return Err(ApiError::SessionDaemonOffline);
    }
    // A May action binds to the attach it is queued under: `may_epoch`
    // marks the row so delivery is a one-time claim — a re-attached
    // daemon inherits nothing, and the deadline below deletes a row the
    // daemon never picked up.
    let may_epoch = if matches!(command, ControlToDaemon::MayAction { .. }) {
        presence.map(|row| row.epoch)
    } else {
        None
    };
    // A typed answer or a side question is private: its payload lives in
    // the activation's volatile map, registered BEFORE the marker is
    // queued, so the stream that reads the marker always finds it — and
    // the queue row carries `may_private` alone, never the command.
    let signal = if may_epoch.is_some() {
        Signal::default()
    } else {
        signals.workdir.clone()
    };
    let private =
        matches!(command, ControlToDaemon::MayAction { action, .. } if action.is_private());
    let exchange = match command {
        ControlToDaemon::MayAction { .. } => {
            if !signals
                .private
                .register(id, private.then(|| command.clone()), signal.clone())
            {
                return Err(ApiError::Room(
                    "a private command is already pending for this request".to_owned(),
                ));
            }
            Some(PendingPrivate {
                commands: signals.private.clone(),
                id,
            })
        }
        _ => None,
    };
    let seq = match may_epoch {
        Some(epoch) if private => queue_private_marker(db, id, &signals.commands, epoch).await,
        _ => queue_command_tagged(db, command, &signals.commands, may_epoch).await,
    };
    // The pending entry dies with its guard — an enqueuing failure
    // leaves nothing half-registered.
    let seq = seq.map_err(|error| room_failed(&error))?;
    Ok(crate::sse::serve(
        WorkdirFeed {
            db: db.clone(),
            signal,
            request: id,
            may_seq: may_epoch.map(|_| seq),
            exchange,
            deadline: now_unix().saturating_add(deadline_seconds),
            terminal_sent: false,
        },
        poll_workdir_reply,
        crate::sse::HEARTBEAT,
    ))
}

/// The wait a held workdir question runs.
struct WorkdirFeed {
    db: DurableDb,
    /// Request-specific for May; shared by checkout reads.
    signal: Signal,
    /// The question this wait is for.
    request: WorkdirRequestId,
    /// The queued May command's row, when the question was one — removed
    /// when the wait expires so a daemon re-attaching after the deadline
    /// never runs it.
    may_seq: Option<u64>,
    /// All May replies, and commands carrying private input, stay volatile.
    exchange: Option<PendingPrivate>,
    /// The unix second the wait gives up at.
    deadline: u64,
    /// Whether the terminal event has been emitted — the next step ends
    /// the body.
    terminal_sent: bool,
}

/// One step of a held workdir question.
///
/// Check the May reply slot or checkout table before parking on `signal`:
/// the answer may have arrived between queueing and opening the wait.
///
/// The deadline is read before storage is, so a read that keeps failing
/// still ends the wait with [`WORKDIR_TIMEOUT_EVENT`] on time: the Worker
/// holds the browser's request open on this stream's word alone.
fn poll_workdir_reply(feed: &mut WorkdirFeed) -> crate::sse::PollFn<'_> {
    Box::pin(async move {
        if feed.terminal_sent {
            return crate::sse::Poll::End;
        }
        let seen = feed.signal.version();
        let now = now_unix();
        let expired = now >= feed.deadline;
        let remaining = Duration::from_secs(feed.deadline.saturating_sub(now).max(1));
        let answer = match &feed.exchange {
            Some(exchange) => Ok(exchange.commands.take_reply(feed.request)),
            None => take_workdir_reply(&feed.db, feed.request).await,
        };
        let terminal = match answer {
            Ok(Some(json)) => Event::data(json).event(WORKDIR_REPLY_EVENT),
            Ok(None) if expired => {
                // An undelivered May command expires with its wait —
                // the deadline is the action's whole chance to run.
                if let Some(seq) = feed.may_seq
                    && let Err(error) = sweep_may_command(&feed.db, seq).await
                {
                    tracing::warn!(%error, seq, "an expired May command could not be swept");
                }
                Event::data("timed out").event(WORKDIR_TIMEOUT_EVENT)
            }
            Ok(None) => {
                return crate::sse::Poll::Wait {
                    signal: Some((feed.signal.clone(), seen)),
                    after: Some(remaining),
                };
            }
            Err(error) => {
                tracing::warn!(%error, request = %feed.request, "a workdir wait could not read its reply");
                if !expired {
                    return crate::sse::Poll::Wait {
                        signal: Some((feed.signal.clone(), seen)),
                        after: Some(remaining.min(crate::sse::RETRY_WAIT)),
                    };
                }
                Event::data("timed out").event(WORKDIR_TIMEOUT_EVENT)
            }
        };
        feed.terminal_sent = true;
        crate::sse::Poll::Emit(vec![terminal])
    })
}

/// Removes one May action row — the sweep after its epoch ends or its
/// deadline fires, scoped to May rows so no ordinary command is ever
/// caught by a caller's `seq`.
async fn sweep_may_command(db: &DurableDb, seq: u64) -> Result<(), DurableObjectError> {
    sql!(
        db,
        "DELETE FROM daemon_commands WHERE seq = {seq} \
         AND json_extract(json, '$.may_epoch') IS NOT NULL"
    )
    .execute()
    .await
    .map_err(|error| stored(&error))?;
    Ok(())
}

/// Takes the stored answer to one question, if it has landed.
///
/// Single use: the row goes with the answer, and the reply is checked
/// ahead of the deadline so an answer that lands on the last tick is
/// still served.
async fn take_workdir_reply(
    db: &DurableDb,
    request: WorkdirRequestId,
) -> Result<Option<String>, skyzen_services::DurableDbError> {
    let id = request.to_string();
    let json: Option<String> = sql!(
        db,
        "SELECT json FROM workdir_replies WHERE id = {id.as_str()}"
    )
    .fetch_scalar_optional()
    .await?;
    if json.is_some() {
        sql!(db, "DELETE FROM workdir_replies WHERE id = {id.as_str()}")
            .execute()
            .await?;
    }
    Ok(json)
}

// ── The desktop stream ──

/// Opens a browser's desktop stream: the encoded tail, then live chunks.
///
/// The lease is the request's first act: `desktop_watchers` is the
/// audience the daemon encodes for and the identity takeover and input
/// calls name, and the stream that serves the watcher is also what keeps
/// it alive. The join cursor is the newest keyframe — a decoder starts
/// from nothing else — and the GOP trim keeps that the table's head.
async fn watch_desktop(
    headers: Headers,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Sse> {
    open_desktop_stream(&headers, db, &cache, &signals)
        .await
        .into()
}

async fn open_desktop_stream(
    headers: &Headers,
    db: DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<Sse, ApiError> {
    internal(headers)?;
    ensure_schema(&db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let now = now_unix();
    let live_until = now.saturating_add(WATCHER_TTL_SECONDS);
    let watcher: u64 = sql!(
        db,
        "INSERT INTO desktop_watchers (takeover, live_until) \
         VALUES (0, {live_until}) RETURNING id"
    )
    .fetch_scalar()
    .await
    .map_err(|error| room_failed(&error))?;
    let cursor: u64 = sql!(
        db,
        "SELECT seq FROM desktop_chunks WHERE keyframe != 0 ORDER BY seq DESC LIMIT 1"
    )
    .fetch_scalar_optional::<u64>()
    .await
    .map_err(|error| room_failed(&error))?
    .map_or(0, |seq| seq.saturating_sub(1));

    // A join is already an audience flip: land it now rather than on the
    // command feed's next reconcile, so the encoder starts at once.
    // The CAS keeps a second watcher's stream from re-announcing.
    if note_audience(&db, true)
        .await
        .map_err(|error| room_failed(&error))?
        && daemon_live(&db)
            .await
            .map_err(|error| room_failed(&error))?
    {
        queue_command(
            &db,
            &ControlToDaemon::DesktopAudience { watching: true },
            &signals.commands,
        )
        .await
        .map_err(|error| room_failed(&error))?;
    }

    let feed = ChunkFeed {
        db,
        signal: signals.chunks.clone(),
        watcher,
        cursor,
        greeted: false,
        last_touch: 0,
    };
    Ok(crate::sse::serve(
        feed,
        poll_chunk_feed,
        crate::sse::HEARTBEAT,
    ))
}

/// Takes the screen, or hands it back, on behalf of one watcher.
///
/// The watcher must be a live lease — a takeover from a stream that has
/// already ended would lock the agent behind a screen nobody holds. The
/// flip is decided by the CAS on `desktop_state`: whoever lands it is
/// the one that records the seam and tells the daemon, so an explicit
/// release racing a lease expiry emits exactly one transition.
async fn desktop_takeover(
    headers: Headers,
    Json(request): Json<DesktopTakeoverRequest>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Json<Emitted>> {
    take_desktop(&headers, &request, &db, &cache, &signals)
        .await
        .into()
}

async fn take_desktop(
    headers: &Headers,
    request: &DesktopTakeoverRequest,
    db: &DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<Json<Emitted>, ApiError> {
    internal(headers)?;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let now = now_unix();
    let watcher = request.watcher;
    let held: Option<u8> = sql!(
        db,
        "SELECT takeover FROM desktop_watchers \
         WHERE id = {watcher} AND live_until >= {now}"
    )
    .fetch_scalar_optional()
    .await
    .map_err(|error| room_failed(&error))?;
    if held.is_none() {
        return Err(ApiError::DesktopWatcherGone);
    }
    // One statement lands the whole flip: the named watcher takes or
    // hands back and its lease renews, while an acquire also clears
    // every other driver's flag — a second tab taking over steals the
    // lease outright, and the tab it displaced learns of it as a
    // refusal on its next input rather than co-driving silently. The
    // EXISTS keeps a dead watcher's call a no-op it is told about.
    let active = request.active;
    let live_until = now.saturating_add(WATCHER_TTL_SECONDS);
    let flipped = sql!(
        db,
        "UPDATE desktop_watchers SET \
         takeover = CASE WHEN id = {watcher} THEN {active} ELSE 0 END, \
         live_until = CASE WHEN id = {watcher} THEN {live_until} ELSE live_until END \
         WHERE (id = {watcher} OR ({active} AND takeover != 0)) \
           AND EXISTS (SELECT 1 FROM desktop_watchers \
                       WHERE id = {watcher} AND live_until >= {now})"
    )
    .execute()
    .await
    .map_err(|error| room_failed(&error))?;
    if flipped.rows_written == 0 {
        return Err(ApiError::DesktopWatcherGone);
    }
    // An acquire, or a release by the watcher that held the wheel,
    // retires every input the old owner reserved — a release posted by
    // a watcher that never drove touches nothing.
    if active || held != Some(0) {
        signals.inputs.invalidate();
    }

    let taken: u64 = sql!(
        db,
        "SELECT count(*) FROM desktop_watchers \
         WHERE takeover != 0 AND live_until >= {now}"
    )
    .fetch_scalar()
    .await
    .map_err(|error| room_failed(&error))?;
    let takeover = taken > 0;

    let mut events = Vec::new();
    if note_takeover(db, takeover)
        .await
        .map_err(|error| room_failed(&error))?
    {
        let event = ClientEvent::DesktopTakeover { active: takeover };
        let seq = append(db, cache, &event)
            .await
            .map_err(|error| room_failed(&error))?;
        events.push(EmittedEvent {
            seq: Some(seq),
            event,
        });
        if daemon_live(db).await.map_err(|error| room_failed(&error))? {
            queue_command(
                db,
                &ControlToDaemon::DesktopTakeover { active: takeover },
                &signals.commands,
            )
            .await
            .map_err(|error| room_failed(&error))?;
        }
    }
    Ok(Json(Emitted { events }))
}

/// Forwards one batch of a driving watcher's input to the daemon.
///
/// Refused rather than dropped when the watcher does not hold the
/// screen: a click silently ignored looks exactly like a display that
/// did not respond, and the refusal is what tells the panel its
/// takeover lapsed.
async fn desktop_input(
    headers: Headers,
    Json(request): Json<DesktopInputRequest>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<NoContent> {
    drive_desktop_input(&headers, request, &db, &cache, &signals)
        .await
        .into()
}

async fn drive_desktop_input(
    headers: &Headers,
    request: DesktopInputRequest,
    db: &DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<NoContent, ApiError> {
    internal(headers)?;
    // The book's generation is captured before the first await: an
    // attach or a takeover flip landing while this reads its leases
    // makes the reserve below refuse, so input queued under an owner
    // the screen already lost can never slip in after it.
    let generation = signals.inputs.generation();
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let now = now_unix();
    let watcher = request.watcher;
    let presence = read_presence(db)
        .await
        .map_err(|error| room_failed(&error))?;
    let Some(presence) = presence.filter(|row| row.live_until >= now) else {
        return Err(ApiError::SessionDaemonOffline);
    };

    // The call is contact — but only a live driver earns the lease
    // extension: the update's own row count is the hold check, so an
    // input posted by a watcher that just lost takeover extends
    // nothing and is told so.
    let live_until = now.saturating_add(WATCHER_TTL_SECONDS);
    let extended = sql!(
        db,
        "UPDATE desktop_watchers SET live_until = {live_until} \
         WHERE id = {watcher} AND takeover != 0 AND live_until >= {now}"
    )
    .execute()
    .await
    .map_err(|error| room_failed(&error))?;
    if extended.rows_written == 0 {
        let held: Option<u8> = sql!(
            db,
            "SELECT takeover FROM desktop_watchers \
             WHERE id = {watcher} AND live_until >= {now}"
        )
        .fetch_scalar_optional()
        .await
        .map_err(|error| room_failed(&error))?;
        return Err(match held {
            Some(_) => ApiError::DesktopTakeoverRequired,
            None => ApiError::DesktopWatcherGone,
        });
    }

    // The generation must not have moved during the reads — an attach
    // or a flip since the capture retires everything the old owner
    // reserved.
    if signals.inputs.generation() != generation {
        return Err(ApiError::DesktopWatcherGone);
    }
    let command = ControlToDaemon::DesktopInput {
        events: request.events,
    };
    let bytes = serde_json::to_string(&command)
        .map_err(|error| ApiError::Room(error.to_string()))?
        .len();
    if bytes > INPUT_BYTES_MAX {
        return Err(ApiError::RoomRefused(Box::new(Problem::of_type(
            "desktop-input-too-large",
            400,
            "Bad Request",
            "the input batch is larger than a relay frame",
        ))));
    }
    // The events are moved, not cloned — the reservation IS the
    // command's payload, serialized once already for the byte check.
    let ControlToDaemon::DesktopInput { events } = command else {
        unreachable!("the command just built is a DesktopInput")
    };
    let id = WorkdirRequestId::generate();
    signals.inputs.drop_expired(now);
    if !signals.inputs.reserve(
        id,
        PendingInput {
            watcher,
            epoch: presence.epoch,
            events,
            bytes,
            expires: live_until,
        },
        generation,
    ) {
        return Err(ApiError::RoomRefused(Box::new(Problem::of_type(
            "desktop-input-full",
            400,
            "Bad Request",
            "too much desktop input is queued for the session's daemon",
        ))));
    }
    // The marker is all the queue ever holds — the keystrokes stay in
    // the activation's volatile book until the daemon claims them.
    let marker = serde_json::json!({
        "desktop_private": id.to_string(),
        "may_epoch": presence.epoch,
    });
    if let Err(error) = insert_command_value(db, &marker, &signals.commands).await {
        signals.inputs.drop_id(id);
        return Err(room_failed(&error));
    }
    Ok(NoContent)
}

/// One step of a desktop watch stream.
fn poll_chunk_feed(feed: &mut ChunkFeed) -> crate::sse::PollFn<'_> {
    Box::pin(chunk_feed_step(feed))
}

/// Greets a newly opened desktop watch stream and renews its watcher lease
/// when due.
async fn step_desktop_watcher(
    feed: &mut ChunkFeed,
    now: u64,
    events: &mut Vec<Event>,
) -> Result<(), ()> {
    let db = &feed.db;
    if !feed.greeted {
        feed.greeted = true;
        let taken: u64 = sql!(
            db,
            "SELECT count(*) FROM desktop_watchers \
             WHERE takeover != 0 AND live_until >= {now}"
        )
        .fetch_scalar()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "a desktop stream could not read the watchers");
        })?;
        let watcher = feed.watcher;
        events.push(
            Event::data(
                serde_json::json!({
                    "watcher": watcher,
                    "takeover": taken > 0,
                })
                .to_string(),
            )
            .event("hello"),
        );
    }

    if now.saturating_sub(feed.last_touch) >= WATCHER_REFRESH_SECONDS {
        let live_until = now.saturating_add(WATCHER_TTL_SECONDS);
        let watcher = feed.watcher;
        sql!(
            db,
            "UPDATE desktop_watchers SET live_until = {live_until} WHERE id = {watcher}"
        )
        .execute()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "a desktop stream could not renew its watcher");
        })?;
        feed.last_touch = now;
    }
    Ok(())
}

/// Resyncs `feed.cursor` to the newest keyframe if a GOP trim passed it.
async fn resync_desktop_cursor(feed: &mut ChunkFeed, events: &mut Vec<Event>) -> Result<(), ()> {
    let db = &feed.db;
    let oldest: Option<u64> = sql!(db, "SELECT seq FROM desktop_chunks ORDER BY seq LIMIT 1")
        .fetch_scalar_optional()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "a desktop stream could not read the chunk tail");
        })?;
    if oldest.is_some_and(|oldest| feed.cursor.saturating_add(1) < oldest) {
        let head: Option<u64> = sql!(
            db,
            "SELECT seq FROM desktop_chunks WHERE keyframe != 0 ORDER BY seq DESC LIMIT 1"
        )
        .fetch_scalar_optional()
        .await
        .map_err(|error| {
            tracing::warn!(%error, "a desktop stream could not find the newest keyframe");
        })?;
        feed.cursor = head.map_or(0, |seq| seq.saturating_sub(1));
        events.push(Event::data("{}").event("resync"));
    }
    Ok(())
}

/// One step of a desktop watch stream: checks the row budget before
/// reading `desktop_chunks`, debits rows read, and closes cleanly on
/// [`ApiError::RowBudgetExceeded`].
async fn chunk_feed_step(feed: &mut ChunkFeed) -> crate::sse::Poll {
    let seen = feed.signal.version();
    let now = now_unix();
    let mut events = Vec::new();
    if step_desktop_watcher(feed, now, &mut events).await.is_err() {
        return retry_or_emit(&feed.signal, seen, events);
    }

    let db = &feed.db;
    if let Err(error) = crate::row_budget::check_budget(db).await {
        if matches!(error, ApiError::RowBudgetExceeded) {
            tracing::warn!("a desktop stream closed: row budget exhausted");
            return crate::sse::Poll::End;
        }
        tracing::warn!(%error, "a desktop stream could not check the row budget");
        return retry_or_emit(&feed.signal, seen, events);
    }

    if resync_desktop_cursor(feed, &mut events).await.is_err() {
        return retry_or_emit(&feed.signal, seen, events);
    }

    let db = &feed.db;
    let cursor = feed.cursor;
    let limit = DESKTOP_CHUNK_BATCH;
    let rows: Vec<ChunkRow> = match sql!(
        db,
        "SELECT seq, keyframe, data FROM desktop_chunks \
         WHERE seq > {cursor} ORDER BY seq LIMIT {limit}"
    )
    .fetch_all()
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "a desktop stream could not poll its chunks");
            return retry_or_emit(&feed.signal, seen, events);
        }
    };
    if !rows.is_empty()
        && let Err(error) = crate::row_budget::debit_reads(db, rows.len() as u64).await
    {
        tracing::warn!(%error, "a desktop stream could not debit the row budget");
        return retry_or_emit(&feed.signal, seen, events);
    }
    feed.cursor = rows.last().map_or(feed.cursor, |row| row.seq);
    events.extend(rows.iter().map(|row| {
        Event::data(
            serde_json::json!({
                "keyframe": row.keyframe != 0,
                "data": row.data,
            })
            .to_string(),
        )
        .event("chunk")
        .id(row.seq.to_string())
    }));
    if events.is_empty() {
        let refresh_in = WATCHER_REFRESH_SECONDS
            .saturating_sub(now.saturating_sub(feed.last_touch))
            .max(1);
        return crate::sse::Poll::Wait {
            signal: Some((feed.signal.clone(), seen)),
            after: Some(Duration::from_secs(refresh_in)),
        };
    }
    crate::sse::Poll::Emit(events)
}

/// The watch stream's working state.
struct ChunkFeed {
    db: DurableDb,
    /// Shared wakeup signal notified whenever a desktop chunk is stored.
    signal: Signal,
    /// The lease this stream minted and renews.
    watcher: u64,
    /// How far down `desktop_chunks` it has handed over.
    cursor: u64,
    /// Whether the hello has gone out yet.
    greeted: bool,
    /// When the lease was last renewed, seconds.
    last_touch: u64,
}

/// The columns the `desktop_chunks` table stores.
#[derive(Debug, skyzen::FromRow)]
struct ChunkRow {
    seq: u64,
    keyframe: u8,
    /// The encoded bytes, base64 — the wire form the room stores verbatim.
    data: String,
}

/// Stores one encoded chunk and keeps the tail to one GOP.
///
/// The bytes land as base64 text: it is the wire form the daemon already
/// speaks and the watch stream re-emits, so the room never transcodes.
/// The trims are the two bounds — a keyframe makes everything before it
/// unreachable (the join and the resync both read forward from the
/// newest one), and the row cap is the hard bound a runaway GOP cannot
/// grow past.
async fn store_desktop_chunk(
    db: &DurableDb,
    keyframe: bool,
    data: &[u8],
    chunks_signal: &Signal,
) -> Result<(), DurableObjectError> {
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(data);
    let at = now_unix();
    let seq: u64 = sql!(
        db,
        "INSERT INTO desktop_chunks (keyframe, data, at_unix) \
         VALUES ({keyframe}, {data}, {at}) RETURNING seq"
    )
    .fetch_scalar()
    .await
    .map_err(|error| stored(&error))?;
    if keyframe {
        sql!(db, "DELETE FROM desktop_chunks WHERE seq < {seq}")
            .execute()
            .await
            .map_err(|error| stored(&error))?;
    }
    let keep = DESKTOP_CHUNKS_KEPT;
    sql!(
        db,
        "DELETE FROM desktop_chunks WHERE seq < \
         (SELECT seq FROM desktop_chunks ORDER BY seq DESC LIMIT 1 OFFSET {keep})"
    )
    .execute()
    .await
    .map_err(|error| stored(&error))?;
    chunks_signal.notify();
    Ok(())
}

fn room_failed(error: &impl core::fmt::Display) -> ApiError {
    // The problem document reports a generic `session-room-unavailable`
    // for good reason — the inner text can name storage internals — but a
    // refusal nobody can see is a refusal nobody can fix, so the error is
    // logged here rather than only carried to the caller.
    tracing::warn!(%error, "a room call failed");
    ApiError::Room(error.to_string())
}

#[cfg(test)]
mod tests {
    //! The private map's own contract — the drop guard and the redacted
    //! `Debug`, exercised directly on the type.

    use super::*;

    /// A held `PendingPrivate` owns its map entry — dropped, the entry
    /// is gone and the map stays empty, so no stale payload can ever be
    /// claimed by a later stream.
    #[test]
    fn a_pending_private_drops_its_map_entry() {
        let commands = PrivateCommands::default();
        let id = WorkdirRequestId::generate();
        assert!(commands.register(
            id,
            Some(ControlToDaemon::MayAction {
                id,
                action: flyco_core::may::MayAction::Btw {
                    question: "a question".to_owned(),
                },
            }),
            Signal::default()
        ));
        // A duplicate request is refused — the first payload is never
        // overwritten.
        assert!(!commands.register(
            id,
            Some(ControlToDaemon::MayAction {
                id,
                action: flyco_core::may::MayAction::Btw {
                    question: "another question".to_owned(),
                },
            }),
            Signal::default()
        ));
        assert!(format!("{commands:?}").contains("1 held"));
        let guard = PendingPrivate {
            commands: commands.clone(),
            id,
        };
        drop(guard);
        assert!(format!("{commands:?}").contains("0 held"));
        assert!(commands.take(id).is_none());
    }

    /// The map's `Debug` names a count only — the held commands' bodies
    /// never appear.
    #[test]
    fn the_private_map_debug_is_redacted() {
        let commands = PrivateCommands::default();
        let id = WorkdirRequestId::generate();
        assert!(commands.register(
            id,
            Some(ControlToDaemon::MayAction {
                id,
                action: flyco_core::may::MayAction::Btw {
                    question: "a secret body".to_owned(),
                },
            }),
            Signal::default()
        ));
        let shown = format!("{commands:?}");
        assert!(!shown.contains("a secret body"), "{shown}");
        assert!(!shown.contains("MayAction"), "{shown}");
    }
}
