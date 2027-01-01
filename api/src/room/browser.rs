//! The session's May browser — a private, in-memory relay.
//!
//! Where [`super::DesktopInputs`] keeps keystrokes, this book keeps the
//! whole browser: the watchers looking at it, the single driver owning
//! it, the newest screenshot, and the commands the daemon is owed.
//! None of it is stored — an attach mints a new epoch and starts the
//! book over, a stale feed's drop is the lease ending, and every
//! lifecycle edge is a fresh random revision that makes everything
//! named under the old one dead on arrival.
//!
//! The daemon reads it through the command feed's tail drain — the
//! pending queue emits as unsequenced commands after every durable row,
//! so a browser command never lands in `daemon_commands` where it could
//! outlive the activation. Watchers read it through their own SSE
//! stream: a hello, state edges, and the newest picture.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use flyco_core::may::{
    BROWSER_INPUT_EVENTS_MAX, BROWSER_JPEG_BYTES_MAX, BrowserAction, BrowserCommand, BrowserPhase,
    BrowserReport, BrowserRequest,
};
use flyco_core::{ControlToDaemon, Problem, WorkdirRequestId};
use skyzen::responder::Sse;
use skyzen::responder::sse::Event;
use skyzen::utils::{Json, State};
use skyzen_services::durable::DurableDb;

use crate::ApiError;
use crate::clock::now_unix;
use crate::extract::Headers;
use crate::problem::Outcome;
use crate::respond::NoContent;
use crate::schema_version::Cache;
use crate::sse::Signal;

use super::{
    RoomSignals, WATCHER_REFRESH_SECONDS, WATCHER_TTL_SECONDS, command_event, command_value,
    ensure_schema, internal, read_presence, room_failed,
};

/// Most commands the browser's queue holds for the daemon — far past
/// what one drain carries.
const PENDING_COMMANDS_MAX: usize = 64;

/// Most bytes the queue's serialized commands may total — a relay
/// frame's worth of backlog, never more.
const PENDING_BYTES_MAX: usize = 1024 * 1024;

/// The pinned May screencast's widest and tallest — a viewport ask
/// bigger than the real surface would map input wrong.
const VIEWPORT_WIDTH_MAX: u16 = 1920;
const VIEWPORT_HEIGHT_MAX: u16 = 1200;

/// One queued browser command — the already-encoded wire value, its
/// size, and the deadline the enqueuer's lease gave it.
struct PendingBrowser {
    /// `ControlToDaemon::MayBrowser` as a serialized value.
    value: serde_json::Value,
    /// The value's byte size, charged against [`PENDING_BYTES_MAX`].
    bytes: usize,
    /// Input events inside it, charged against
    /// [`BROWSER_INPUT_EVENTS_MAX`] across the queue.
    events: usize,
    /// The unix second after which delivering it is pointless —
    /// `None` for the moves a dead watcher still owes the daemon (a
    /// release frees the drive even once its author is gone).
    expires: Option<u64>,
}

/// The volatile book — every fact the relay knows about the session's
/// browser, behind one synchronous lock. No lock is ever held across an
/// await: every transition is a single in-memory move.
struct BrowserBook {
    /// The attach this book belongs to. Reports and drains under any
    /// other epoch are dropped — a dead daemon's frames reach nothing,
    /// and zero is a book nobody has bound yet.
    epoch: u64,
    /// The move the whole book is keyed on. Every lifecycle edge —
    /// start, stop, take, release, transfer, owner loss, first watcher,
    /// last watcher, hard failure — mints a fresh random id, so a
    /// command or report naming any other revision is stale by
    /// construction.
    revision: WorkdirRequestId,
    /// The announced phase — pending halves until a `State` report
    /// confirms the settled one.
    phase: BrowserPhase,
    /// The watcher that owns the drive or a take still being confirmed.
    owner: Option<WorkdirRequestId>,
    /// Open watcher leases: id → the unix second it dies at.
    watchers: HashMap<WorkdirRequestId, u64>,
    /// The frame stamp — one up per accepted picture, so two frames
    /// under one revision never look alike to a feed.
    frame: u64,
    /// The newest valid picture, stored once: every feed reads the same
    /// `Arc` — there is no per-viewer copy in storage.
    picture: Option<(u64, Arc<str>)>,
    /// Commands owed to the daemon — volatile, drained unsequenced by
    /// whichever command feed serves `epoch`.
    pending: VecDeque<PendingBrowser>,
    /// Serialized size of `pending`.
    pending_bytes: usize,
    /// Input events inside `pending`.
    pending_events: usize,
    /// Wakes watcher feeds on a state or picture change.
    view: Signal,
}

impl BrowserBook {
    fn new() -> Self {
        Self {
            epoch: 0,
            revision: WorkdirRequestId::generate(),
            phase: BrowserPhase::Off,
            owner: None,
            watchers: HashMap::new(),
            frame: 0,
            picture: None,
            pending: VecDeque::new(),
            pending_bytes: 0,
            pending_events: 0,
            view: Signal::default(),
        }
    }

    /// A fresh revision — every edge's first act: the backlog and the
    /// picture died with the old one.
    fn advance(&mut self) {
        self.revision = WorkdirRequestId::generate();
        self.clear_queue();
        self.picture = None;
    }

    /// The whole pending queue goes — a dead or transferred drive owes
    /// the daemon no more than the lifecycle word already sent.
    fn clear_queue(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
        self.pending_events = 0;
    }

    /// The attach's empty book — the reset `attach` and `bind` share.
    fn reset(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.revision = WorkdirRequestId::generate();
        self.phase = BrowserPhase::Off;
        self.owner = None;
        self.watchers.clear();
        self.picture = None;
        self.clear_queue();
        self.view.notify();
    }

    /// Pushes one command onto the daemon's queue — `false` when the
    /// queue's bounds would not admit it. `expires` is `Some` only for
    /// a take or an in-drive command: what a dead watcher cannot finish
    /// it cannot hold open.
    fn enqueue(&mut self, command: &BrowserCommand, events: usize, expires: Option<u64>) -> bool {
        let value = match command_value(&ControlToDaemon::MayBrowser {
            command: command.clone(),
        }) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "a browser command would not encode");
                return false;
            }
        };
        let bytes = value.to_string().len();
        if self.pending.len() >= PENDING_COMMANDS_MAX
            || self.pending_bytes.saturating_add(bytes) > PENDING_BYTES_MAX
            || self.pending_events.saturating_add(events) > BROWSER_INPUT_EVENTS_MAX
        {
            return false;
        }
        self.pending.push_back(PendingBrowser {
            value,
            bytes,
            events,
            expires,
        });
        self.pending_bytes += bytes;
        self.pending_events += events;
        true
    }

    /// One membership edge's Sync, under a fresh revision. `advance`
    /// emptied the queue, so nothing else is ever superseded — a Sync
    /// is always the newest membership word, and it never expires.
    fn sync(&mut self, watching: bool, driving: bool) {
        self.advance();
        let revision = self.revision;
        self.enqueue(
            &BrowserCommand::Sync {
                revision,
                watching,
                driving,
            },
            0,
            None,
        );
    }
}

/// The session's browser book, shared across this activation's
/// concurrent `fetch` calls — one `Arc<Mutex>` cloned into every feed
/// and route, never a global.
#[derive(Clone)]
pub(super) struct BrowserRoom(Arc<Mutex<BrowserBook>>);

impl Default for BrowserRoom {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(BrowserBook::new())))
    }
}

impl std::fmt::Debug for BrowserRoom {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (watchers, pending) = self
            .0
            .lock()
            .map_or((0, 0), |book| (book.watchers.len(), book.pending.len()));
        write!(
            formatter,
            "BrowserRoom({watchers} watching, {pending} held)"
        )
    }
}

/// What a watcher feed's snapshot answers: the announced state and the
/// newest picture, taken under one lock so the pair always agrees.
struct WatcherView {
    revision: WorkdirRequestId,
    phase: BrowserPhase,
    /// `true` only for the drive's owner while `Driving` is confirmed.
    mine: bool,
    /// The newest frame and its stamp, if the revision has one.
    picture: Option<(u64, Arc<str>)>,
}

impl BrowserRoom {
    /// The attach this book is bound to — zero until a command stream
    /// for a live attach has bound it.
    pub(super) fn epoch(&self) -> u64 {
        self.0.lock().expect("browser book lock").epoch
    }

    /// Binds the book to an attach — the same reset a fresh attach
    /// performs, under one lock, and never backwards: a stale stream's
    /// epoch cannot unbind a newer attach.
    pub(super) fn bind(&self, epoch: u64) {
        let mut book = self.0.lock().expect("browser book lock");
        if book.epoch < epoch {
            book.reset(epoch);
        }
    }

    /// A new attach owns the room: every watcher, input, picture, owner
    /// and revision from the dead daemon's book ends here — and every
    /// stale feed ends with it.
    pub(super) fn attach(&self, epoch: u64) {
        self.0.lock().expect("browser book lock").reset(epoch);
    }

    /// The daemon's command feed expired the watcher leases it serves.
    ///
    /// Called on every command-feed wake — the heartbeat tick included —
    /// because a watch stream stalled on a dead client is the only other
    /// way a lapsed lease gets noticed.
    pub(super) fn sweep(&self, commands: &Signal, now: u64) {
        let mut book = self.0.lock().expect("browser book lock");
        let expired: Vec<WorkdirRequestId> = book
            .watchers
            .iter()
            .filter(|(_, live_until)| **live_until < now)
            .map(|(watcher, _)| *watcher)
            .collect();
        if expired.is_empty() {
            return;
        }
        for watcher in &expired {
            if book.owner == Some(*watcher) {
                book.owner = None;
                book.phase = BrowserPhase::Releasing;
                book.watchers.remove(watcher);
                let watching = !book.watchers.is_empty();
                book.sync(watching, false);
            } else {
                book.watchers.remove(watcher);
            }
        }
        if book.watchers.is_empty() {
            book.sync(false, false);
        }
        book.view.notify();
        drop(book);
        commands.notify();
    }

    /// A feed's lease renewal — `false` when the watcher is dead.
    fn touch(&self, watcher: WorkdirRequestId, now: u64) -> bool {
        let mut book = self.0.lock().expect("browser book lock");
        book.watchers.get_mut(&watcher).is_some_and(|live_until| {
            *live_until = now.saturating_add(WATCHER_TTL_SECONDS);
            true
        })
    }

    /// Registers a stream's watcher. The first viewer is a membership
    /// edge — a fresh revision and a `Sync` that asks the daemon what
    /// the browser is, never a start: opening a stream cannot boot a
    /// browser nobody asked for.
    pub(super) fn join(&self, commands: &Signal, now: u64) -> (WorkdirRequestId, Signal) {
        let mut book = self.0.lock().expect("browser book lock");
        let watcher = WorkdirRequestId::generate();
        let first = book.watchers.is_empty();
        book.watchers
            .insert(watcher, now.saturating_add(WATCHER_TTL_SECONDS));
        if first {
            let driving = book.owner.is_some();
            book.sync(true, driving);
        }
        let view = book.view.clone();
        drop(book);
        if first {
            commands.notify();
        }
        (watcher, view)
    }

    /// A feed's end: the watcher it served leaves — and an owner leaving
    /// is a loss edge: the drive is released, announced `Releasing`, and
    /// a `Sync` tells the daemon.
    fn leave(&self, watcher: WorkdirRequestId, commands: &Signal) {
        let mut book = self.0.lock().expect("browser book lock");
        if book.watchers.remove(&watcher).is_none() {
            return;
        }
        let mut edge = if book.owner == Some(watcher) {
            book.owner = None;
            book.phase = BrowserPhase::Releasing;
            true
        } else {
            false
        };
        if book.watchers.is_empty() || edge {
            let watching = !book.watchers.is_empty();
            book.sync(watching, false);
            edge = true;
        }
        book.view.notify();
        drop(book);
        if edge {
            commands.notify();
        }
    }

    /// One watcher's read of the book — the announced state and the
    /// newest frame, atomically.
    fn snapshot(&self, watcher: WorkdirRequestId) -> Option<WatcherView> {
        let book = self.0.lock().expect("browser book lock");
        book.watchers.contains_key(&watcher).then(|| WatcherView {
            revision: book.revision,
            phase: book.phase,
            mine: book.phase == BrowserPhase::Driving && book.owner == Some(watcher),
            picture: book.picture.clone(),
        })
    }

    /// The revision the book currently accepts actions against — the
    /// room tests read it directly rather than timing a stream.
    #[cfg(test)]
    pub(super) fn revision(&self) -> WorkdirRequestId {
        self.0.lock().expect("browser book lock").revision
    }

    /// The commands this epoch's command feed is owed — all of them,
    /// expired ones dropped. Only the attach the book belongs to drains:
    /// a superseded feed reads nothing.
    pub(super) fn drain(&self, epoch: u64, now: u64) -> Vec<serde_json::Value> {
        let mut book = self.0.lock().expect("browser book lock");
        if book.epoch != epoch {
            return Vec::new();
        }
        let mut drained = Vec::new();
        while let Some(pending) = book.pending.pop_front() {
            if pending.expires.is_none_or(|expires| expires > now) {
                drained.push(pending.value);
            }
            book.pending_bytes = book.pending_bytes.saturating_sub(pending.bytes);
            book.pending_events = book.pending_events.saturating_sub(pending.events);
        }
        drop(book);
        drained
    }

    /// One watcher's POST — validate, transition, queue.
    ///
    /// Every refusal is a typed problem: `410` the watcher's lease is
    /// dead, `409` the revision or the move does not fit the announced
    /// state, `400` the action itself is malformed, `413` the queue will
    /// not hold it. Nothing private ever leaves in the detail.
    pub(super) fn act(
        &self,
        request: &BrowserRequest,
        commands: &Signal,
        now: u64,
    ) -> Result<(), ApiError> {
        let mut book = self.0.lock().expect("browser book lock");
        let Some(live_until) = book.watchers.get(&request.watcher).copied() else {
            return Err(gone());
        };
        if live_until < now {
            return Err(gone());
        }
        if request.revision != book.revision {
            return Err(conflict(
                "browser-revision-stale",
                "the screen moved on — read the stream's state before acting",
            ));
        }
        let (events, expires, edge) = transition(&mut book, request, live_until)?;
        let command = BrowserCommand::Action {
            revision: book.revision,
            action: request.action.clone(),
        };
        if !book.enqueue(&command, events, expires) {
            return Err(too_large(
                "browser-queue-full",
                "the session's browser queue is full — the daemon is behind",
            ));
        }
        // Only a lifecycle edge is news to a watcher — input wakes the
        // daemon's feed, never every viewer's.
        if edge {
            book.view.notify();
        }
        drop(book);
        commands.notify();
        Ok(())
    }

    /// One daemon report — `State` settles the pending phase, `Picture`
    /// replaces the current revision's frame. Anything naming another
    /// epoch or revision is stale and lands nowhere.
    pub(super) fn report(&self, epoch: u64, report: &BrowserReport) {
        let mut book = self.0.lock().expect("browser book lock");
        if book.epoch != epoch {
            return;
        }
        match report {
            BrowserReport::State { revision, phase } => {
                if *revision != book.revision {
                    return;
                }
                // Pending halves are the room's announcements, not the
                // daemon's — a report naming one is dropped; so is a
                // `Driving` while nobody owns the drive or no take is
                // pending: the daemon answers takes, it never invents
                // them.
                match phase {
                    BrowserPhase::Starting
                    | BrowserPhase::Taking
                    | BrowserPhase::Releasing
                    | BrowserPhase::Stopping => return,
                    BrowserPhase::Driving
                        if !(book.owner.is_some()
                            && matches!(
                                book.phase,
                                BrowserPhase::Taking | BrowserPhase::Driving
                            )) =>
                    {
                        return;
                    }
                    _ => {}
                }
                let drive_held = book.owner.is_some();
                book.phase = *phase;
                match phase {
                    BrowserPhase::Failed => {
                        // A hard failure is its own edge — a fresh
                        // revision, nobody driving, nothing left over.
                        book.owner = None;
                        book.advance();
                        book.phase = BrowserPhase::Failed;
                    }
                    _ if *phase == BrowserPhase::Off
                        || (drive_held && *phase != BrowserPhase::Driving) =>
                    {
                        // The drive is gone — `Off`, or `Watching` under
                        // a held or pending drive. `Off` clears the
                        // queue and picture whether or not a drive was
                        // held: nothing that ran under a dead browser
                        // may linger.
                        book.owner = None;
                        book.clear_queue();
                        book.picture = None;
                    }
                    _ => {}
                }
                book.view.notify();
            }
            BrowserReport::Picture { revision, jpeg } => {
                // No viewers, or nobody driving or watching: a picture
                // belongs to a live screen, everything else is dropped.
                if *revision != book.revision
                    || !matches!(book.phase, BrowserPhase::Watching | BrowserPhase::Driving)
                    || book.watchers.is_empty()
                    || !valid_jpeg(jpeg)
                {
                    return;
                }
                book.frame += 1;
                book.picture = Some((book.frame, Arc::from(jpeg.as_str())));
                book.view.notify();
            }
        }
    }
}

/// One accepted action's transition under the lock — the gates, the
/// bookkeeping, and nothing else: `act` builds the command itself.
///
/// Returns `(input events, expiry, lifecycle edge)`: a take and the
/// in-drive commands die with the watcher's lease (`Some`), a start or
/// stop or release never expires because a dead watcher still owes the
/// daemon its last word; only an `edge` wakes the watcher streams.
fn transition(
    book: &mut BrowserBook,
    request: &BrowserRequest,
    live_until: u64,
) -> Result<(usize, Option<u64>, bool), ApiError> {
    match &request.action {
        BrowserAction::Start => {
            if !matches!(book.phase, BrowserPhase::Off | BrowserPhase::Failed)
                || book.owner.is_some()
            {
                return Err(conflict(
                    "browser-not-off",
                    "the browser is not off — only an off or failed browser starts",
                ));
            }
            book.advance();
            book.phase = BrowserPhase::Starting;
        }
        BrowserAction::Stop => {
            if !matches!(book.phase, BrowserPhase::Watching | BrowserPhase::Failed) {
                return Err(conflict(
                    "browser-not-watching",
                    "the browser is not watching — only a watching or failed one stops",
                ));
            }
            book.advance();
            book.owner = None;
            book.phase = BrowserPhase::Stopping;
        }
        BrowserAction::Take => {
            if book.owner == Some(request.watcher) {
                return Err(conflict(
                    "browser-already-driven",
                    "the watcher already holds the drive — a re-take is a duplicate",
                ));
            }
            if !matches!(book.phase, BrowserPhase::Watching | BrowserPhase::Driving) {
                return Err(conflict(
                    "browser-not-takeable",
                    "the browser is not watching — a take needs a live screen",
                ));
            }
            book.advance();
            book.owner = Some(request.watcher);
            book.phase = BrowserPhase::Taking;
            return Ok((0, Some(live_until), true));
        }
        BrowserAction::Release => {
            if book.owner != Some(request.watcher)
                || !matches!(book.phase, BrowserPhase::Taking | BrowserPhase::Driving)
            {
                return Err(conflict(
                    "browser-not-driven",
                    "only the watcher holding the drive — or a pending take — releases",
                ));
            }
            book.advance();
            book.owner = None;
            book.phase = BrowserPhase::Releasing;
        }
        // The in-drive half — one gate for all four kinds: only the
        // confirmed owner ever steers.
        BrowserAction::Input { .. }
        | BrowserAction::Navigate { .. }
        | BrowserAction::Viewport { .. }
        | BrowserAction::Tunnel { .. } => {
            let driving =
                book.owner == Some(request.watcher) && book.phase == BrowserPhase::Driving;
            if !driving {
                return Err(conflict(
                    "browser-not-driving",
                    "input goes only to the screen the watcher is confirmed to drive",
                ));
            }
            return Ok((drive_payload(&request.action)?, Some(live_until), false));
        }
    }
    Ok((0, None, true))
}

/// An in-drive action's payload check — the count of events it carries
/// for the queue's bound.
fn drive_payload(action: &BrowserAction) -> Result<usize, ApiError> {
    match action {
        BrowserAction::Input { events } => {
            if events.is_empty() {
                return Err(invalid("browser-input-empty", "no events"));
            }
            if events.len() > BROWSER_INPUT_EVENTS_MAX {
                return Err(too_large(
                    "browser-input-too-many-events",
                    "the batch is over the relay's event bound",
                ));
            }
            Ok(events.len())
        }
        BrowserAction::Navigate { url } => {
            if !valid_url(url) {
                return Err(invalid(
                    "browser-navigate-invalid",
                    "only an http or https address without credentials",
                ));
            }
            Ok(0)
        }
        BrowserAction::Viewport { width, height } => {
            if *width == 0
                || *height == 0
                || *width > VIEWPORT_WIDTH_MAX
                || *height > VIEWPORT_HEIGHT_MAX
            {
                return Err(invalid(
                    "browser-viewport-invalid",
                    "a viewport is nonzero and bounded",
                ));
            }
            Ok(0)
        }
        BrowserAction::Tunnel { port } => {
            if *port == 0 {
                return Err(invalid("browser-tunnel-invalid", "a real port"));
            }
            Ok(0)
        }
        _ => unreachable!("the four in-drive kinds are all here"),
    }
}

/// A `410 Gone`: the watcher's lease expired or never was.
fn gone() -> ApiError {
    ApiError::RoomRefused(Box::new(Problem::of_type(
        "browser-watcher-gone",
        410,
        "Gone",
        "the watcher is gone — open the stream again for a fresh id",
    )))
}

/// A `409 Conflict`: the announced state refuses the move.
fn conflict(kind: &'static str, detail: &'static str) -> ApiError {
    ApiError::RoomRefused(Box::new(Problem::of_type(kind, 409, "Conflict", detail)))
}

/// A `400 Bad Request`: the action itself is malformed.
fn invalid(kind: &'static str, detail: &'static str) -> ApiError {
    ApiError::RoomRefused(Box::new(Problem::of_type(kind, 400, "Bad Request", detail)))
}

/// A `413 Content Too Large`: the request or the queue overran a bound.
fn too_large(kind: &'static str, detail: &'static str) -> ApiError {
    ApiError::RoomRefused(Box::new(Problem::of_type(
        kind,
        413,
        "Content Too Large",
        detail,
    )))
}

/// The address a navigate may name: `http`/`https`, a real host, no
/// userinfo — a `user:pass@host` URL leaks credentials into logs, and a
/// malformed or control-laden string never reaches the browser at all.
fn valid_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none()
    })
}

/// A picture is a real bounded JPEG: base64 that decodes inside the
/// frame bound, with SOI and EOI markers — a truncated or padded blob
/// never reaches a viewer.
fn valid_jpeg(jpeg: &str) -> bool {
    // The base64 bound first — an oversized blob is refused before the
    // decode ever allocates for it.
    if jpeg.len() > BROWSER_JPEG_BYTES_MAX.div_ceil(3) * 4 {
        return false;
    }
    let Ok(bytes) = BASE64.decode(jpeg) else {
        return false;
    };
    bytes.len() >= 4
        && bytes.len() <= BROWSER_JPEG_BYTES_MAX
        && bytes.starts_with(&[0xFF, 0xD8])
        && bytes.ends_with(&[0xFF, 0xD9])
}

// ── The room's two internal routes ──

/// `GET /internal/browser/watch` — opens the watcher's stream.
pub(super) async fn watch_browser(
    headers: Headers,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<Sse> {
    open_browser_stream(&headers, &db, &cache, &signals)
        .await
        .into()
}

async fn open_browser_stream(
    headers: &Headers,
    db: &DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<Sse, ApiError> {
    internal(headers)?;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let presence = live_browser_presence(db).await?;
    // A book bound to nobody — a recreated object before its daemon's
    // command stream opened — holds nothing a stream could watch.
    if signals.browser.epoch() != presence {
        return Err(ApiError::SessionDaemonOffline);
    }
    let (watcher, view) = signals.browser.join(&signals.commands, now_unix());
    let feed = BrowserFeed {
        book: signals.browser.clone(),
        commands: signals.commands.clone(),
        view,
        watcher,
        greeted: false,
        announced: None,
        pictured: None,
    };
    Ok(crate::sse::serve(
        feed,
        poll_browser_feed,
        crate::sse::HEARTBEAT,
    ))
}

/// `POST /internal/browser/action` — one watcher's request.
///
/// Accepted means *queued*: the 202 says the room took the action, not
/// that the daemon applied it — the stream's `state` events carry what
/// actually happened.
pub(super) async fn browser_action(
    headers: Headers,
    Json(request): Json<BrowserRequest>,
    State(cache): State<Cache>,
    State(signals): State<RoomSignals>,
    db: DurableDb,
) -> Outcome<NoContent> {
    drive_browser_action(&headers, &request, &db, &cache, &signals)
        .await
        .into()
}

async fn drive_browser_action(
    headers: &Headers,
    request: &BrowserRequest,
    db: &DurableDb,
    cache: &Cache,
    signals: &RoomSignals,
) -> Result<NoContent, ApiError> {
    internal(headers)?;
    ensure_schema(db, cache)
        .await
        .map_err(|error| room_failed(&error))?;
    let presence = live_browser_presence(db).await?;
    if signals.browser.epoch() != presence {
        return Err(ApiError::SessionDaemonOffline);
    }
    signals
        .browser
        .act(request, &signals.commands, now_unix())?;
    Ok(NoContent)
}

/// The live daemon's epoch — or the `503` a browser route answers when
/// the machine that would run the browser is not attached.
async fn live_browser_presence(db: &DurableDb) -> Result<u64, ApiError> {
    let presence = read_presence(db)
        .await
        .map_err(|error| room_failed(&error))?;
    presence
        .filter(|row| row.live_until >= now_unix())
        .map(|row| row.epoch)
        .ok_or(ApiError::SessionDaemonOffline)
}

// ── The watcher feed ──

/// The stream one watcher holds: hello, state edges, the newest picture.
struct BrowserFeed {
    /// The book it reads.
    book: BrowserRoom,
    /// The daemon's command signal — `leave` may schedule a `Sync`.
    commands: Signal,
    /// The watcher-side wakeup — state and picture changes.
    view: Signal,
    /// This stream's lease.
    watcher: WorkdirRequestId,
    /// Whether the hello went out.
    greeted: bool,
    /// The `(revision, phase, mine)` last announced to this viewer.
    announced: Option<(WorkdirRequestId, BrowserPhase, bool)>,
    /// The `(revision, frame)` pair last sent — the same revision's next
    /// frame is owed; a stale or repeated one is not.
    pictured: Option<(WorkdirRequestId, u64)>,
}

impl Drop for BrowserFeed {
    /// The stream's end is the watcher's leave — expiry and an ordinary
    /// close take the same path.
    fn drop(&mut self) {
        self.book.leave(self.watcher, &self.commands);
    }
}

fn poll_browser_feed(feed: &mut BrowserFeed) -> crate::sse::PollFn<'_> {
    Box::pin(async move { browser_feed_step(feed) })
}

/// One step of a browser watch stream: hello once, lease renewed on
/// schedule, then the state and picture the feed still owes — all
/// in-memory, so it never awaits.
fn browser_feed_step(feed: &mut BrowserFeed) -> crate::sse::Poll {
    let seen = feed.view.version();
    let now = now_unix();
    // The expiry sweep also covers siblings — a stalled stream's lease
    // dies on any feed's wake, not just the daemon's.
    feed.book.sweep(&feed.commands, now);
    let mut events = Vec::new();
    if !feed.book.touch(feed.watcher, now) {
        // The lease died — swept, invalidated, or never was. Nothing
        // left to say: the stream ends.
        return crate::sse::Poll::End;
    }
    if !feed.greeted {
        feed.greeted = true;
        events.push(
            Event::data(serde_json::json!({ "watcher": feed.watcher.to_string() }).to_string())
                .event("hello"),
        );
    }
    let Some(view) = feed.book.snapshot(feed.watcher) else {
        return crate::sse::Poll::Emit(events);
    };
    let state = (view.revision, view.phase, view.mine);
    if feed.announced != Some(state) {
        feed.announced = Some(state);
        events.push(
            Event::data(
                serde_json::json!({
                    "revision": view.revision.to_string(),
                    "phase": view.phase,
                    "mine": view.mine,
                })
                .to_string(),
            )
            .event("state"),
        );
    }
    // Latest-only per (revision, frame): a burst coalesces to the newest
    // picture; a new frame under an old revision never resends.
    if let Some((frame, jpeg)) = view.picture
        && feed.pictured != Some((view.revision, frame))
    {
        feed.pictured = Some((view.revision, frame));
        events.push(
            Event::data(
                serde_json::json!({
                    "revision": view.revision.to_string(),
                    "jpeg": jpeg.as_ref(),
                })
                .to_string(),
            )
            .event("picture"),
        );
    }
    if events.is_empty() {
        return crate::sse::Poll::Wait {
            signal: Some((feed.view.clone(), seen)),
            after: Some(Duration::from_secs(WATCHER_REFRESH_SECONDS)),
        };
    }
    crate::sse::Poll::Emit(events)
}

/// The drain a command-feed step performs as its last synchronous act:
/// timed with a fresh clock after every SQL await of the step — sweep
/// expired owners first, then the pending commands emit unsequenced.
pub(super) fn drain_browser_commands(
    book: &BrowserRoom,
    epoch: u64,
    commands: &Signal,
    emitted: &mut Vec<Event>,
) {
    let now = now_unix();
    book.sweep(commands, now);
    for value in book.drain(epoch, now) {
        emitted.push(command_event(None, &value));
    }
}
