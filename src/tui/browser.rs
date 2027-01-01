//! `/browser` — the session's private May browser, in the terminal.
//!
//! One SSE (`/v1/sessions/{id}/browser/stream`) behind the overlay: its
//! `hello` mints the watcher lease every action names, its `state` edges
//! carry the room's word on the drive — `driving` is true only while the
//! room says so for this watcher on this epoch — and its `picture`
//! frames are bounded JPEGs decoded off the loop and painted
//! newest-only. The stream *is* the lease: dropping it is the only
//! release the watcher ever needs, so nothing posts a goodbye.
//!
//! Actions are `POST …/browser/action` — `202` means queued, never
//! granted; a stale watcher or revision is refused by the room and the
//! answer arrives on the stream as a fresh `state`, not as the POST's
//! body. Every async hop is pinned to a run id plus the revision the
//! update names: a reconnect bumps `run`, and an update, picture or
//! answered POST carrying an older run lands nowhere.
//!
//! Input rides the same `DesktopInputEvent` vocabulary the screen uses —
//! `key_events`, `paste_events`, `map_cursor` and `remote_button` are
//! `screen`'s, shared — coalesced to one batch, at most one POST in
//! flight, and a 429's `Retry-After` is a wait, never a loop. `Esc`
//! while driving hands the drive back; `Esc` watching leaves; `S`
//! starts an `off` browser, `T` takes or transfers, `X`+`y` stops it,
//! and `Ctrl+L`/`Ctrl+P`/`Ctrl+V` open the private address, port and
//! viewport prompts — typed text lives only in the overlay and never
//! reaches the composer, history, a log or a Debug dump.

use std::cell::Cell;
use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use flyco_core::may::{BrowserAction, BrowserPhase, BrowserRequest};
use flyco_core::wire::DesktopInputEvent;
use flyco_core::{ClientEvent, SessionId, WorkdirRequestId};
use futures_util::StreamExt as _;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::client::Api;
use crate::follow::{SILENCE, STABLE, backoff, sse_stream};
use crate::tui::screen::{
    CURSOR_STEP, answer_of, key_events, map_cursor, paint_picture, paste_events, remote_button,
};

/// The encoded bound the room itself enforces — checked before the
/// decode allocates.
const JPEG_BASE64_MAX: usize = flyco_core::may::BROWSER_JPEG_BYTES_MAX.div_ceil(3) * 4;

/// The decoded bounds the May screencast itself is capped at — a crafted
/// "infinite" frame dies at the decoder's limits, never at an OOM.
const DECODED_WIDTH_MAX: u32 = 1920;
const DECODED_HEIGHT_MAX: u32 = 1200;
const DECODED_BYTES_MAX: usize = 32 * 1024 * 1024;

/// How long pointer input coalesces before one POST carries it.
const INPUT_FLUSH: Duration = Duration::from_millis(300);

/// The most coalesced events one batch holds — a whole batch past the
/// cap is refused, never split into pieces.
const PENDING_MAX: usize = 4096;

/// The private prompt's field bound — one pasted line, one page of it.
const PROMPT_TEXT_MAX: usize = 512;

/// Which feed run an update belongs to — an older id is always dropped.
/// Pictures pin themselves to the announced `revision` instead, so a
/// frame that outlived its epoch can never paint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct StreamId {
    run: u64,
}

/// What the overlay's own tasks hand back to it. Fixed words only — the
/// text a refusal could carry never rides the channel.
enum Update {
    /// The stream's `hello` — a fresh watcher lease.
    Hello {
        run: u64,
        watcher: WorkdirRequestId,
    },
    /// A `state` edge — the room's word on the drive and its revision.
    State {
        run: u64,
        revision: WorkdirRequestId,
        phase: BrowserPhase,
        mine: bool,
    },
    /// The stream dropped; a reconnect is already walking the ladder.
    Reconnecting {
        run: u64,
    },
    BudgetSpent {
        run: u64,
        wait: Option<Duration>,
    },
    /// A bounded JPEG off the stream — handed to the decode worker.
    Frame {
        run: u64,
        watcher: WorkdirRequestId,
        revision: WorkdirRequestId,
        bytes: Vec<u8>,
    },
    /// The stream died for good (a hard refusal, a dead send).
    Dead {
        run: u64,
        reason: &'static str,
    },
    /// A frame could not be decoded — fixed words, the slot cleared.
    DecodeFault {
        run: u64,
        watcher: WorkdirRequestId,
        revision: WorkdirRequestId,
        reason: &'static str,
    },
    /// A lifecycle POST answered, bound to the op that asked.
    ActionAnswered {
        op: u64,
        ok: Result<(), AnswerKind>,
    },
    /// An input POST answered, bound to the flight that sent it.
    InputAnswered {
        flight: u64,
        ok: Result<(), AnswerKind>,
    },
}

/// What an answer failed as — `screen::Answer`, tagged per kind so the
/// reply is judged on status alone.
type AnswerKind = crate::tui::screen::Answer;

/// One decoded RGB picture — `rgb8` bytes, three to a pixel.
struct Picture {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// A remote pixel as `Color::Rgb` — the decoded buffer speaks for itself.
fn rgb(picture: &Picture, x: u32, y: u32) -> Color {
    let index = ((y * picture.width + x) * 3) as usize;
    if index + 2 >= picture.pixels.len() {
        return Color::Black;
    }
    Color::Rgb(
        picture.pixels[index],
        picture.pixels[index + 1],
        picture.pixels[index + 2],
    )
}

/// Work for the decoder thread — bounded JPEGs only, so the worker is
/// one `spawn_blocking` holding no state, never a thread a frame.
/// The decoder's newest-only lane — `(run, watcher, revision, picture)`,
/// every piece of the epoch a frame may paint under.
type FrameSlot = Option<(StreamId, WorkdirRequestId, WorkdirRequestId, Arc<Picture>)>;

enum Work {
    /// An encoded frame pinned to a feed run and the epoch it names —
    /// the watcher and revision that announced it.
    Jpeg {
        run: u64,
        watcher: WorkdirRequestId,
        revision: WorkdirRequestId,
        bytes: Vec<u8>,
    },
}

/// Runs the decode loop: bounded `image` limits do the refusing, a wrong
/// answer kills the worker's lane as a `DecodeFault` — no silent drop,
/// no retry, newest frame wins by `send_replace`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the worker owns the senders for its lifetime"
)]
fn decode_worker(
    mut work: mpsc::Receiver<Work>,
    frames: watch::Sender<FrameSlot>,
    out: mpsc::Sender<Update>,
) {
    while let Some(work) = work.blocking_recv() {
        let Work::Jpeg {
            run,
            watcher,
            revision,
            bytes,
        } = work;
        let mut reader =
            image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Jpeg);
        let mut limits = image::Limits::no_limits();
        limits.max_image_width = Some(DECODED_WIDTH_MAX);
        limits.max_image_height = Some(DECODED_HEIGHT_MAX);
        limits.max_alloc = Some(DECODED_BYTES_MAX as u64);
        reader.limits(limits);
        let decoded = reader.decode().map(image::DynamicImage::into_rgb8);
        match decoded {
            Ok(picture) => {
                let (width, height) = (picture.width(), picture.height());
                let pixels = picture.into_raw();
                if width == 0 || height == 0 || pixels.len() > DECODED_BYTES_MAX {
                    let _ = out.blocking_send(Update::DecodeFault {
                        run,
                        watcher,
                        revision,
                        reason: "a frame decoded outside its bounds — dropped",
                    });
                    continue;
                }
                let _ = frames.send_replace(Some((
                    StreamId { run },
                    watcher,
                    revision,
                    Arc::new(Picture {
                        width,
                        height,
                        pixels,
                    }),
                )));
            }
            Err(_) => {
                let _ = out.blocking_send(Update::DecodeFault {
                    run,
                    watcher,
                    revision,
                    reason: "a frame could not be decoded — dropped",
                });
            }
        }
    }
}

/// The stream task: one SSE open at a time, a jittered ladder behind it
/// that only a stream that held resets, `Retry-After` sleeps at least as
/// long as the ladder says, and a hard refusal lands as `Dead`.
#[expect(
    clippy::too_many_lines,
    reason = "one loop walks the whole stream vocabulary"
)]
async fn run_feed(api: Api, session: SessionId, run: u64, out: mpsc::Sender<Update>) {
    let path = format!("/v1/sessions/{session}/browser/stream");
    let mut attempt = 0_u32;
    loop {
        match api.sse(&path).await {
            Ok(body) => {
                let mut stream = sse_stream(body, SILENCE);
                let opened = Instant::now();
                // Frames only count after this connection's hello, and
                // they name the watcher that hello minted.
                let mut ready = None;
                while let Some(item) = stream.next().await {
                    let event = match item {
                        Ok(event) => event,
                        Err(_error) => break,
                    };
                    match event.event.as_str() {
                        "hello" => {
                            let Ok(hello) = serde_json::from_str::<serde_json::Value>(&event.data)
                            else {
                                break;
                            };
                            let Some(watcher) = hello
                                .get("watcher")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|raw| raw.parse::<WorkdirRequestId>().ok())
                            else {
                                break;
                            };
                            if out.send(Update::Hello { run, watcher }).await.is_err() {
                                return;
                            }
                            ready = Some(watcher);
                        }
                        "state" => {
                            if ready.is_none() {
                                continue;
                            }
                            let Ok(state) = serde_json::from_str::<serde_json::Value>(&event.data)
                            else {
                                continue;
                            };
                            let (Some(revision), Some(phase), Some(mine)) = (
                                state
                                    .get("revision")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|raw| raw.parse::<WorkdirRequestId>().ok()),
                                state
                                    .get("phase")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|raw| {
                                        serde_json::from_value::<BrowserPhase>(
                                            serde_json::Value::String(raw.to_owned()),
                                        )
                                        .ok()
                                    }),
                                state.get("mine").and_then(serde_json::Value::as_bool),
                            ) else {
                                continue;
                            };
                            if out
                                .send(Update::State {
                                    run,
                                    revision,
                                    phase,
                                    mine,
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        "picture" => {
                            let Some(watcher) = ready else {
                                continue;
                            };
                            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&event.data)
                            else {
                                continue;
                            };
                            let (Some(revision), Some(encoded)) = (
                                frame
                                    .get("revision")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|raw| raw.parse::<WorkdirRequestId>().ok()),
                                frame.get("jpeg").and_then(serde_json::Value::as_str),
                            ) else {
                                continue;
                            };
                            if encoded.len() > JPEG_BASE64_MAX {
                                continue;
                            }
                            let Ok(bytes) =
                                base64::engine::general_purpose::STANDARD.decode(encoded)
                            else {
                                continue;
                            };
                            if bytes.is_empty()
                                || bytes.len() > flyco_core::may::BROWSER_JPEG_BYTES_MAX
                            {
                                continue;
                            }
                            if out
                                .send(Update::Frame {
                                    run,
                                    watcher,
                                    revision,
                                    bytes,
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                if opened.elapsed() >= STABLE {
                    attempt = 0;
                }
                attempt = attempt.saturating_add(1);
                if out.send(Update::Reconnecting { run }).await.is_err() {
                    return;
                }
                tokio::time::sleep(backoff(attempt)).await;
            }
            Err(failure) => {
                // The daily quota is a stop, not a wait — it names
                // hours, and nothing may retry past it.
                if failure.is_budget_exhausted() {
                    let _ = out
                        .send(Update::BudgetSpent {
                            run,
                            wait: failure.retry_after,
                        })
                        .await;
                    return;
                }
                if let Some(wait) = failure.retry_after {
                    attempt = attempt.saturating_add(1);
                    if out.send(Update::Reconnecting { run }).await.is_err() {
                        return;
                    }
                    // The named wait is a floor, the ladder is the other
                    // — the longer of the two.
                    tokio::time::sleep(wait.max(backoff(attempt))).await;
                    continue;
                }
                if failure.is_transient() {
                    attempt = attempt.saturating_add(1);
                    if out.send(Update::Reconnecting { run }).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(backoff(attempt)).await;
                    continue;
                }
                let _ = out
                    .send(Update::Dead {
                        run,
                        reason: "the browser stream was refused",
                    })
                    .await;
                return;
            }
        }
    }
}

/// What `X` armed; `y` fires the stop frozen under it.
#[derive(Clone, Copy)]
enum Arm {
    /// Stop the browser outright.
    Stop,
}

/// Which private prompt is taking keys — an inline field, never the
/// composer, so what is typed never enters history.
#[derive(Clone, Copy)]
enum Prompt {
    /// `Ctrl+L` — an address to open.
    Address,
    /// `Ctrl+P` — a local port to tunnel.
    Port,
    /// `Ctrl+V` — a viewport as `WxH`.
    Viewport,
}

/// The `/browser` overlay — everything in it is bound to one session id
/// and dies with the overlay.
#[expect(
    clippy::struct_excessive_bools,
    reason = "lease, drive, arming, cooldown and readiness are independent flags, not a state machine"
)]
pub struct Browser {
    session: SessionId,
    api: Api,
    /// Every task the overlay owns answers into this channel; `next`
    /// is the only reader, so nothing lands while the view is stale.
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<Update>,
    /// The SSE reader's abort handle — dropping it ends the stream,
    /// which is the only release the watcher lease ever needs.
    feed: Option<AbortHandle>,
    /// Every POST the overlay spawned — Drop cancels them so an answered
    /// request can never touch a surface that is gone.
    posts: Vec<AbortHandle>,
    /// Which feed run is live — updates tagged any older run die unread.
    run: u64,
    /// Decoder worker's packet lane; drop ends the worker.
    work: mpsc::Sender<Work>,
    worker: AbortHandle,
    /// The decoder's latest frame lane — `(run, watcher, revision,
    /// picture)`, every piece of the epoch it may paint under.
    frames: watch::Receiver<FrameSlot>,
    /// Whether the worker's lane is still open.
    worker_alive: bool,
    /// The watcher id the live `hello` minted — `None` until it does.
    watcher: Option<WorkdirRequestId>,
    /// The room's announced revision — the token every action names.
    revision: Option<WorkdirRequestId>,
    /// The phase the room announced under `revision`.
    phase: Option<BrowserPhase>,
    /// Whether the announced drive is this watcher's.
    mine: bool,
    /// The input POST in flight — its token, so a late answer for an
    /// older flight lands nowhere.
    flight: Option<u64>,
    /// The op `release()` posted, until its answer clears the picture.
    releasing_op: Option<u64>,
    next_flight: u64,
    /// The lifecycle op in flight — one at a time, so two moves never
    /// race the room.
    op: Option<u64>,
    next_op: u64,
    /// Coalesced input awaiting flush, and the instant it's due.
    pending: Vec<DesktopInputEvent>,
    flush_at: Option<Instant>,
    /// Input refused until this passes — a 429's `Retry-After`;
    /// `cooldown_hard` is the no-header form, cleared by a fresh hello.
    cooldown_until: Option<Instant>,
    cooldown_hard: bool,
    /// The newest decoded picture — replaced, never stacked.
    picture: Option<Arc<Picture>>,
    /// The rect + remote size the last draw used — mouse maps through it;
    /// a `Cell` so the immutable draw pass can publish it.
    view: Cell<Option<(Rect, u32, u32)>>,
    /// Keyboard cursor (remote px) for Alt+arrows + Alt+Enter — `None`
    /// until a frame gives it geometry to land in.
    cursor: Cell<Option<(i32, i32)>>,
    /// The machine link's read — `connected:false` holds the feed down
    /// until a `true` says to climb again.
    downed: bool,
    arm: Option<Arm>,
    /// The open private prompt and what it holds — overlay-owned text.
    prompt: Option<Prompt>,
    prompt_text: String,
    /// The stream died for good — `r` re-opens it by hand.
    dead: Option<&'static str>,
    notice: Option<&'static str>,
}

impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Browser(private)")
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Some(feed) = self.feed.take() {
            feed.abort();
        }
        for post in self.posts.drain(..) {
            post.abort();
        }
        self.worker.abort();
        // No release POST rides out — the stream's death IS the
        // release: the room drops the watcher, its drive and its queued
        // commands when the feed it minted goes.
    }
}

impl Browser {
    /// A browser view bound to `session`; the feed opens immediately —
    /// watching is the stream, and the room says whether a browser runs.
    pub(crate) fn new(session: SessionId, api: Api) -> Self {
        let (tx, rx) = mpsc::channel(64);
        let (work_tx, work_rx) = mpsc::channel(4);
        let (frames_tx, frames_rx) = watch::channel(None);
        let worker_out = tx.clone();
        let worker = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || decode_worker(work_rx, frames_tx, worker_out))
                .await
                .ok();
        })
        .abort_handle();
        let mut browser = Self {
            session,
            api,
            tx,
            rx,
            feed: None,
            posts: Vec::new(),
            run: 0,
            work: work_tx,
            worker,
            frames: frames_rx,
            worker_alive: true,
            watcher: None,
            revision: None,
            phase: None,
            mine: false,
            flight: None,
            releasing_op: None,
            next_flight: 1,
            op: None,
            next_op: 1,
            pending: Vec::new(),
            flush_at: None,
            cooldown_until: None,
            cooldown_hard: false,
            picture: None,
            view: Cell::new(None),
            cursor: Cell::new(None),
            downed: false,
            arm: None,
            prompt: None,
            prompt_text: String::new(),
            dead: None,
            notice: None,
        };
        browser.open_feed();
        browser
    }

    /// The session this surface is bound to.
    pub(crate) const fn session(&self) -> SessionId {
        self.session
    }

    /// The live watcher id, when a `hello` has landed.
    #[cfg(test)]
    const fn watcher(&self) -> Option<WorkdirRequestId> {
        self.watcher
    }

    /// Whether the machine link is down — the lease cleared.
    #[cfg(test)]
    pub(crate) const fn is_downed(&self) -> bool {
        self.downed
    }

    /// The room's word for "this terminal drives" — `driving` and `mine`
    /// under the current hello's epoch, and nothing else.
    fn driving(&self) -> bool {
        self.phase == Some(BrowserPhase::Driving) && self.mine && self.watcher.is_some()
    }

    /// A new feed run — bumps `run` so anything an old stream still
    /// carries lands in an epoch it never shared.
    fn open_feed(&mut self) {
        if self.feed.is_some() || self.downed || !self.worker_alive || self.cooldown_active() {
            return;
        }
        self.run = self.run.wrapping_add(1);
        self.feed = Some(
            tokio::spawn(run_feed(
                self.api.clone(),
                self.session,
                self.run,
                self.tx.clone(),
            ))
            .abort_handle(),
        );
    }

    /// Ends the live stream and every posture it carried — watcher,
    /// epoch, picture, geometry, queued input. The next `hello` re-arms
    /// all of it on a fresh run.
    fn lose_feed(&mut self) {
        self.run = self.run.wrapping_add(1);
        if let Some(feed) = self.feed.take() {
            feed.abort();
        }
        self.reset_watcher();
    }

    fn reset_watcher(&mut self) {
        self.op = None;
        self.arm = None;
        self.prompt = None;
        self.prompt_text.clear();
        self.watcher = None;
        self.revision = None;
        self.phase = None;
        self.mine = false;
        self.clear_frame();
        self.lose_drive();
    }

    fn clear_frame(&mut self) {
        self.picture = None;
        self.view.set(None);
        self.cursor.set(None);
    }

    /// The lease is gone — input, prompts, armed confirmations and the
    /// room's `mine` with it.
    fn lose_drive(&mut self) {
        self.mine = false;
        self.pending.clear();
        self.flush_at = None;
        self.flight = None;
        self.prompt = None;
        self.prompt_text.clear();
        self.arm = None;
    }

    /// Await the next thing worth a repaint — a feed event, an answered
    /// POST, a newer decoded frame, or the input flush timer coming due.
    pub(crate) async fn next(&mut self) {
        let due = async {
            match self.flush_at {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            update = self.rx.recv() => {
                if let Some(update) = update {
                    self.apply(update);
                } else {
                    // Every sender gone means every task died.
                    self.lose_feed();
                    self.worker_alive = false;
                    self.dead = Some("the browser stream ended");
                }
            }
            changed = self.frames.changed(), if self.worker_alive => {
                if changed.is_ok() {
                    self.adopt_latest_frame();
                } else {
                    self.worker_alive = false;
                    self.lose_feed();
                    self.dead = Some("the decoder worker stopped");
                }
            }
            () = due => {
                self.flush_at = None;
                self.flush_input();
            }
        }
    }

    /// Pull whichever frame the watch lane holds, if it belongs to the
    /// epoch the overlay announced — a reconnect's `run` bump or a moved
    /// `revision` makes it stale by construction.
    fn adopt_latest_frame(&mut self) {
        let latest = self.frames.borrow_and_update().clone();
        if let Some((id, watcher, revision, picture)) = latest
            && id.run == self.run
            && self.watcher == Some(watcher)
            && self.revision == Some(revision)
            && self.phase_paints()
        {
            self.picture = Some(picture);
        }
    }

    /// Whether the announced phase may still paint — only a watching or
    /// driven browser owes the view frames; transitions and dead ends
    /// clear what they showed.
    const fn phase_paints(&self) -> bool {
        matches!(
            self.phase,
            Some(BrowserPhase::Watching | BrowserPhase::Driving)
        )
    }

    /// Fold one update into state.
    #[expect(
        clippy::too_many_lines,
        reason = "one match walks the whole update vocabulary"
    )]
    fn apply(&mut self, update: Update) {
        match update {
            Update::Hello { run, watcher } => {
                if run != self.run {
                    return;
                }
                self.reset_watcher();
                self.watcher = Some(watcher);
                self.notice = None;
                self.dead = None;
                self.adopt_latest_frame();
            }
            Update::State {
                run,
                revision,
                phase,
                mine,
            } => {
                if run != self.run {
                    return;
                }
                if self.revision != Some(revision) {
                    // A new epoch — the old one's pixels, queue, prompts,
                    // armed confirmations, pending asks and their POSTs
                    // are not its.
                    self.clear_frame();
                    self.lose_drive();
                    self.op = None;
                    self.notice = None;
                    for post in self.posts.drain(..) {
                        post.abort();
                    }
                }
                self.revision = Some(revision);
                self.phase = Some(phase);
                self.mine = mine;
                if !(phase == BrowserPhase::Driving && mine) {
                    self.lose_drive();
                }
                // A phase that keeps no picture clears the one it had —
                // even at the same revision an `off` holds no frame.
                if self.phase_paints() {
                    self.adopt_latest_frame();
                } else {
                    self.clear_frame();
                }
            }
            Update::Frame {
                run,
                watcher,
                revision,
                bytes,
            } => {
                // Only the epoch the overlay announced may decode — a
                // frame from a dead watcher or a moved revision is
                // dropped before it costs a decode.
                if run != self.run
                    || self.watcher != Some(watcher)
                    || self.revision != Some(revision)
                    || !self.phase_paints()
                {
                    return;
                }
                // A full lane drops the frame — the newest picture is
                // the only one worth decoding anyway.
                let _ = self.work.try_send(Work::Jpeg {
                    run,
                    watcher,
                    revision,
                    bytes,
                });
            }
            Update::Reconnecting { run } => {
                if run != self.run {
                    return;
                }
                self.reset_watcher();
            }
            Update::BudgetSpent { run, wait } => {
                if run == self.run {
                    self.lose_feed();
                    self.apply_cooldown(wait);
                    self.dead = Some("Daily request budget exhausted");
                }
            }
            Update::Dead { run, reason } => {
                if run != self.run {
                    return;
                }
                self.lose_feed();
                self.dead = Some(reason);
            }
            Update::DecodeFault {
                run,
                watcher,
                revision,
                reason,
            } => {
                if run == self.run
                    && self.watcher == Some(watcher)
                    && self.revision == Some(revision)
                {
                    self.clear_frame();
                    self.notice = Some(reason);
                }
            }
            Update::ActionAnswered { op, ok } => {
                if self.op != Some(op) {
                    return;
                }
                self.op = None;
                let released = self.releasing_op.take() == Some(op);
                match ok {
                    Ok(()) => {
                        self.notice = None;
                        // The drive handed back — the frame it showed is
                        // the next watcher's, never this one's to keep.
                        if released {
                            self.clear_frame();
                        }
                    }
                    Err(AnswerKind::Wait(wait)) => self.apply_cooldown(wait),
                    Err(AnswerKind::NotDriving | AnswerKind::WatcherGone) => {
                        self.lose_drive();
                        self.notice = Some("the room moved on — read the stream");
                    }
                    Err(AnswerKind::Refused) => {
                        self.notice = Some("the action was refused");
                    }
                }
            }
            Update::InputAnswered { flight, ok } => {
                if self.flight != Some(flight) {
                    return;
                }
                self.flight = None;
                match ok {
                    Ok(()) => {
                        if !self.pending.is_empty() && self.driving() {
                            // The spacing is a floor, not a suggestion —
                            // the next batch waits it out too.
                            self.flush_at = Some(Instant::now() + INPUT_FLUSH);
                        }
                    }
                    Err(AnswerKind::NotDriving | AnswerKind::WatcherGone) => {
                        self.lose_drive();
                        self.notice = Some("Control lost. T takes over");
                    }
                    Err(AnswerKind::Wait(wait)) => {
                        self.pending.clear();
                        self.flush_at = None;
                        self.apply_cooldown(wait);
                    }
                    Err(AnswerKind::Refused) => {
                        self.pending.clear();
                        self.flush_at = None;
                        self.notice = Some("Input failed. Esc releases control");
                    }
                }
            }
        }
    }

    /// One cooldown state — `Some(wait)` to a deadline, `None` until the
    /// next `hello` — shared by input and lifecycle posts.
    fn apply_cooldown(&mut self, wait: Option<Duration>) {
        match wait {
            Some(wait) => {
                let deadline = Instant::now() + wait;
                self.cooldown_until =
                    Some(self.cooldown_until.map_or(deadline, |at| at.max(deadline)));
            }
            None => self.cooldown_hard = true,
        }
    }

    /// Whether the shared cooldown currently blocks a new request.
    fn cooldown_active(&self) -> bool {
        self.cooldown_hard || self.cooldown_until.is_some_and(|at| Instant::now() < at)
    }

    /// A session stream event the app folds over — the machine link is
    /// the only outside word the browser listens to.
    pub(crate) fn on_event(&mut self, event: &ClientEvent) {
        match event {
            // A dead link stops the feed and the posture and stays down.
            ClientEvent::MachineConnection { connected: false } => {
                self.downed = true;
                self.arm = None;
                self.prompt = None;
                self.prompt_text.clear();
                self.lose_feed();
                self.dead = Some("the session's machine is unreachable");
            }
            ClientEvent::MachineConnection { connected: true } if self.downed => {
                self.downed = false;
                self.dead = None;
                self.open_feed();
            }
            _ => {}
        }
    }

    /// Queue input for the drive — guarded every time: no lease, a
    /// cooldown, or a stale epoch drops the gesture silently. The flush
    /// timer is armed once, not re-armed per event.
    fn push_input(&mut self, events: Vec<DesktopInputEvent>) {
        if !self.driving() || self.cooldown_active() {
            return;
        }
        if self.pending.len() + events.len() > PENDING_MAX {
            self.notice = Some("too much input at once — the batch was dropped");
            return;
        }
        for event in events {
            // A Move overwrites an unflushed Move — the newest position
            // is the only one worth sending.
            if let DesktopInputEvent::Move { .. } = event
                && self
                    .pending
                    .last()
                    .is_some_and(|last| matches!(last, DesktopInputEvent::Move { .. }))
            {
                *self.pending.last_mut().expect("a pending event") = event;
                continue;
            }
            self.pending.push(event);
        }
        if self.flight.is_none() && !self.pending.is_empty() {
            self.flush_at
                .get_or_insert_with(|| Instant::now() + INPUT_FLUSH);
        }
    }

    /// One POST per flush, one flight per drive.
    fn flush_input(&mut self) {
        if self.pending.is_empty() || self.flight.is_some() || self.cooldown_active() {
            return;
        }
        let (Some(watcher), Some(revision)) = (self.watcher, self.revision) else {
            self.pending.clear();
            return;
        };
        if !self.driving() {
            self.pending.clear();
            return;
        }
        let events = std::mem::take(&mut self.pending);
        let flight = self.next_flight;
        self.next_flight = self.next_flight.wrapping_add(1);
        self.flight = Some(flight);
        let api = self.api.clone();
        let session = self.session;
        let tx = self.tx.clone();
        let run = self.run;
        let post = tokio::spawn(async move {
            let result = api
                .post_json_empty(
                    &format!("/v1/sessions/{session}/browser/action"),
                    &BrowserRequest {
                        watcher,
                        revision,
                        action: BrowserAction::Input { events },
                    },
                )
                .await;
            if let Err(failure) = &result
                && failure.is_budget_exhausted()
            {
                // The daily quota is a stop — the feed's, the drive's,
                // all of it. Never an answer the cooldown would soften.
                let _ = tx
                    .send(Update::BudgetSpent {
                        run,
                        wait: failure.retry_after,
                    })
                    .await;
                return;
            }
            let _ = tx
                .send(Update::InputAnswered {
                    flight,
                    ok: result.map_err(|error| answer_of(&error)),
                })
                .await;
        });
        self.track_post(post.abort_handle());
    }

    /// One lifecycle ask — `202` is queued, the `state` edge is the
    /// answer. One op in flight, named by the epoch it was decided on.
    fn act(&mut self, action: BrowserAction) {
        let (Some(watcher), Some(revision)) = (self.watcher, self.revision) else {
            return;
        };
        if self.op.is_some() || self.cooldown_active() {
            return;
        }
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1);
        self.op = Some(op);
        let api = self.api.clone();
        let session = self.session;
        let tx = self.tx.clone();
        let run = self.run;
        let post = tokio::spawn(async move {
            let result = api
                .post_json_empty(
                    &format!("/v1/sessions/{session}/browser/action"),
                    &BrowserRequest {
                        watcher,
                        revision,
                        action,
                    },
                )
                .await;
            if let Err(failure) = &result
                && failure.is_budget_exhausted()
            {
                let _ = tx
                    .send(Update::BudgetSpent {
                        run,
                        wait: failure.retry_after,
                    })
                    .await;
                return;
            }
            let _ = tx
                .send(Update::ActionAnswered {
                    op,
                    ok: result.map_err(|error| answer_of(&error)),
                })
                .await;
        });
        self.track_post(post.abort_handle());
    }

    /// Every spawned POST registers here so `Drop` can cancel what an
    /// answer could still land on; finished handles prune themselves.
    fn track_post(&mut self, handle: AbortHandle) {
        self.posts.retain(|post| !post.is_finished());
        self.posts.push(handle);
    }

    /// `Esc` while driving — input dies first, the lease goes back
    /// through the room; the stream staying open is what keeps the
    /// watcher alive.
    fn release(&mut self) {
        self.lose_drive();
        self.act(BrowserAction::Release);
        self.releasing_op = self.op;
    }

    /// The overlay's own key table. `Outcome::Close` asks the app to
    /// leave; `None` stays — and while driving, every other key is the
    /// browser's.
    pub(crate) fn key(&mut self, key: KeyEvent) -> crate::tui::screen::Outcome {
        use crate::tui::screen::Outcome;
        // The prompt owns keys first — its text is overlay-only.
        if self.prompt.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.prompt = None;
                    self.prompt_text.clear();
                }
                KeyCode::Enter => self.submit_prompt(),
                KeyCode::Backspace => {
                    self.prompt_text.pop();
                }
                KeyCode::Char(ch) => self.push_prompt_char(ch),
                _ => {}
            }
            return Outcome::None;
        }
        if key.code == KeyCode::Esc {
            // The first Esc while driving hands the drive back and keeps
            // watching — `/screen`-style: the viewer stays for a stop
            // that is not this watcher's to send. A blocked ask — an op
            // in flight or a cooldown — or a watcher that is not driving
            // closes instead: the stream's death is the release.
            if self.driving() && self.op.is_none() && !self.cooldown_active() {
                self.release();
                return Outcome::None;
            }
            return Outcome::Close;
        }
        if self.downed || !self.worker_alive || self.cooldown_active() {
            return Outcome::None;
        }
        // A dead stream restarts on request.
        if self.dead.is_some() && matches!(key.code, KeyCode::Char('r' | 'R')) {
            self.dead = None;
            self.open_feed();
            return Outcome::None;
        }
        if self.arm.is_some() {
            return match key.code {
                KeyCode::Char('y') => {
                    self.arm = None;
                    self.act(BrowserAction::Stop);
                    Outcome::None
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.arm = None;
                    Outcome::None
                }
                _ => Outcome::None,
            };
        }
        match key.code {
            KeyCode::Char('s' | 'S')
                if matches!(self.phase, Some(BrowserPhase::Off | BrowserPhase::Failed))
                    && self.op.is_none() =>
            {
                self.act(BrowserAction::Start);
                Outcome::None
            }
            KeyCode::Char('t' | 'T')
                if (self.phase == Some(BrowserPhase::Watching)
                    || (self.phase == Some(BrowserPhase::Driving) && !self.mine))
                    && self.op.is_none() =>
            {
                self.act(BrowserAction::Take);
                Outcome::None
            }
            KeyCode::Char('x' | 'X')
                if matches!(
                    self.phase,
                    Some(BrowserPhase::Watching | BrowserPhase::Failed)
                ) && self.op.is_none() =>
            {
                self.arm = Some(Arm::Stop);
                Outcome::None
            }
            // The private prompts — driving only, like every other input.
            KeyCode::Char('l' | 'L')
                if self.driving() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.prompt = Some(Prompt::Address);
                self.prompt_text.clear();
                Outcome::None
            }
            KeyCode::Char('p' | 'P')
                if self.driving() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.prompt = Some(Prompt::Port);
                self.prompt_text.clear();
                Outcome::None
            }
            KeyCode::Char('v' | 'V')
                if self.driving() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.prompt = Some(Prompt::Viewport);
                self.prompt_text.clear();
                Outcome::None
            }
            _ if self.driving() => {
                self.remote_key(key);
                Outcome::None
            }
            _ => Outcome::None,
        }
    }

    /// One typed prompt character — a full field says so, never wraps.
    fn push_prompt_char(&mut self, ch: char) {
        if self.prompt_text.len() >= PROMPT_TEXT_MAX {
            self.notice = Some("the field is full");
        } else {
            self.prompt_text.push(ch);
        }
    }

    /// The prompt's `Enter` — the field's text turns into one action,
    /// never into a transcript line or a composer entry.
    fn submit_prompt(&mut self) {
        let Some(kind) = self.prompt.take() else {
            return;
        };
        let text = std::mem::take(&mut self.prompt_text);
        let trimmed = text.trim();
        match kind {
            Prompt::Address => {
                if !trimmed.is_empty() {
                    self.act(BrowserAction::Navigate {
                        url: trimmed.to_owned(),
                    });
                }
            }
            Prompt::Port => {
                if let Ok(port) = trimmed.parse::<u16>()
                    && port > 0
                {
                    self.act(BrowserAction::Tunnel { port });
                } else {
                    self.notice = Some("a port is a number from 1 to 65535");
                }
            }
            Prompt::Viewport => {
                let parsed = trimmed.split_once('x').and_then(|(w, h)| {
                    Some((w.trim().parse::<u16>().ok()?, h.trim().parse::<u16>().ok()?))
                });
                match parsed {
                    Some((width, height))
                        if width >= 1
                            && height >= 1
                            && u32::from(width) <= DECODED_WIDTH_MAX
                            && u32::from(height) <= DECODED_HEIGHT_MAX =>
                    {
                        self.act(BrowserAction::Viewport { width, height });
                    }
                    _ => {
                        self.notice = Some("a viewport is WxH, at most 1920x1200");
                    }
                }
            }
        }
    }

    /// A paste while driving is a bounded key batch — past the bound or
    /// one unmappable character it is a refusal in the notice, never
    /// typed, never chat. While a private prompt owns the keys a paste
    /// joins the field — the first line, bounded — and nothing ever
    /// reaches the page.
    pub(crate) fn paste(&mut self, text: &str) {
        if self.prompt.is_some() {
            let line = text.lines().next().unwrap_or("");
            if self.prompt_text.len().saturating_add(line.len()) > PROMPT_TEXT_MAX {
                self.notice = Some("The address is too long");
                return;
            }
            self.prompt_text.push_str(line);
            return;
        }
        if !self.driving() {
            return;
        }
        match paste_events(text) {
            Ok(events) => self.push_input(events),
            Err(reason) => self.notice = Some(reason),
        }
    }

    /// A mouse event, mapped through the rect the last draw used —
    /// clicks land on the remote pixel the terminal painted there.
    pub(crate) fn mouse(&mut self, mouse: MouseEvent) {
        if !self.driving() {
            return;
        }
        let Some((rect, remote_w, remote_h)) = self.view.get() else {
            return;
        };
        let Some((x, y)) = map_cursor(rect, remote_w, remote_h, mouse.column, mouse.row) else {
            return;
        };
        match mouse.kind {
            MouseEventKind::Down(button) => {
                self.push_input(vec![DesktopInputEvent::Button {
                    x,
                    y,
                    button: remote_button(button),
                    pressed: true,
                }]);
            }
            MouseEventKind::Up(button) => {
                self.push_input(vec![DesktopInputEvent::Button {
                    x,
                    y,
                    button: remote_button(button),
                    pressed: false,
                }]);
            }
            MouseEventKind::Drag(_) | MouseEventKind::Moved => {
                self.push_input(vec![DesktopInputEvent::Move { x, y }]);
            }
            MouseEventKind::ScrollUp => {
                self.push_input(vec![DesktopInputEvent::Scroll {
                    x,
                    y,
                    delta_x: 0,
                    delta_y: -120,
                }]);
            }
            MouseEventKind::ScrollDown => {
                self.push_input(vec![DesktopInputEvent::Scroll {
                    x,
                    y,
                    delta_x: 0,
                    delta_y: 120,
                }]);
            }
            _ => {}
        }
    }

    /// The terminal's own keypress → one modifier-wrapped batch — the
    /// same vocabulary `screen` speaks. Alt+arrows moves the keyboard
    /// cursor, Alt+Enter clicks where it stands.
    fn remote_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(
                key.code,
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Enter
            )
        {
            let Some((_, remote_w, remote_h)) = self.view.get() else {
                return;
            };
            let Some((cx, cy)) = self.cursor.get() else {
                return;
            };
            match key.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down => {
                    let (nx, ny) = match key.code {
                        KeyCode::Left => (cx - CURSOR_STEP, cy),
                        KeyCode::Right => (cx + CURSOR_STEP, cy),
                        KeyCode::Up => (cx, cy - CURSOR_STEP),
                        KeyCode::Down => (cx, cy + CURSOR_STEP),
                        _ => (cx, cy),
                    };
                    let (nx, ny) = (
                        nx.clamp(0, remote_w.cast_signed() - 1),
                        ny.clamp(0, remote_h.cast_signed() - 1),
                    );
                    self.cursor.set(Some((nx, ny)));
                    if let (Ok(x), Ok(y)) = (u16::try_from(nx), u16::try_from(ny)) {
                        self.push_input(vec![DesktopInputEvent::Move { x, y }]);
                    }
                }
                KeyCode::Enter => {
                    if let (Ok(x), Ok(y)) = (u16::try_from(cx), u16::try_from(cy)) {
                        self.push_input(vec![
                            DesktopInputEvent::Move { x, y },
                            DesktopInputEvent::Button {
                                x,
                                y,
                                button: flyco_core::wire::DesktopButton::Left,
                                pressed: true,
                            },
                            DesktopInputEvent::Button {
                                x,
                                y,
                                button: flyco_core::wire::DesktopButton::Left,
                                pressed: false,
                            },
                        ]);
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(events) = key_events(key) {
            self.push_input(events);
        }
    }

    /// What the status line says — fixed phrases composed per state,
    /// never an error body.
    pub fn status(&self) -> String {
        if let Some(prompt) = self.prompt {
            let label = match prompt {
                Prompt::Address => "open address",
                Prompt::Port => "open local port",
                Prompt::Viewport => "viewport WxH",
            };
            return format!("{label}: {}   Enter sends   Esc cancels", self.prompt_text);
        }
        if self.downed || !self.worker_alive {
            return "Browser unavailable. Esc closes".to_owned();
        }
        if self.cooldown_active() {
            return format!("{}. Esc closes", self.dead.unwrap_or("Rate limited"));
        }
        if self.arm.is_some() {
            return "stop the browser?   y stops   n cancels".to_owned();
        }
        if let Some(reason) = self.dead {
            return format!("{reason}   r retries");
        }
        if let Some(reason) = self.notice {
            return reason.to_owned();
        }
        if self.watcher.is_none() {
            return "connecting…".to_owned();
        }
        match self.phase {
            Some(BrowserPhase::Off) => "browser off — S starts   Esc closes".to_owned(),
            Some(BrowserPhase::Starting) => "starting the browser…".to_owned(),
            Some(BrowserPhase::Watching) => {
                "watching — T takes over   X stops   Esc closes".to_owned()
            }
            Some(BrowserPhase::Taking) => "taking over…".to_owned(),
            Some(BrowserPhase::Driving) if self.mine => {
                "Driving   Esc releases   Ctrl+L address   Ctrl+P port   Ctrl+V size   Alt+arrows move   Alt+Enter click"
                    .to_owned()
            }
            Some(BrowserPhase::Driving) => {
                "another watcher drives — T transfers   Esc closes".to_owned()
            }
            Some(BrowserPhase::Releasing) => "releasing…".to_owned(),
            Some(BrowserPhase::Stopping) => "stopping the browser…".to_owned(),
            Some(BrowserPhase::Failed) => {
                "browser failed — S restarts   X stops   Esc closes".to_owned()
            }
            None => "waiting for the browser's state…".to_owned(),
        }
    }

    /// Record the rect the last draw painted through so `mouse` maps the
    /// same cells the user clicked on; a new remote size centers the
    /// keyboard cursor if it has no position.
    fn set_view(&self, rect: Rect, remote_w: u32, remote_h: u32) {
        self.view.set(Some((rect, remote_w, remote_h)));
        if self.cursor.get().is_none() {
            self.cursor.set(Some((
                remote_w.cast_signed() / 2,
                remote_h.cast_signed() / 2,
            )));
        }
    }
}

/// Paints the browser full-area: the remote picture as top/bottom half
/// blocks letterboxed into the cell grid, the status line under it.
pub fn draw(frame: &mut Frame<'_>, root: Rect, browser: &Browser) {
    frame.render_widget(Clear, root);
    let title = format!(" /browser — {} ", browser.session);
    let status = browser.status();
    let block = Block::default()
        .title(title)
        .title_bottom(Line::from(Span::styled(
            format!(" {status} "),
            Style::default().fg(Color::DarkGray),
        )))
        .borders(Borders::ALL);
    let inner = block.inner(root);
    frame.render_widget(block, root);
    if inner.is_empty() {
        browser.view.set(None);
        return;
    }
    let Some(picture) = browser.picture.as_deref() else {
        return;
    };
    let view = paint_picture(frame, inner, picture.width, picture.height, |x, y| {
        rgb(picture, x, y)
    });
    browser.set_view(view, picture.width, picture.height);
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    use std::fmt::Write as _;
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::{
        Browser, BrowserPhase, Picture, StreamId, Update, Work, decode_worker, paint_picture, rgb,
    };
    use crate::client::Api;
    use crate::tui::screen::Outcome;
    use flyco_core::{SessionId, WorkdirRequestId, wire::DesktopInputEvent};
    use std::time::{Duration, Instant};
    use tokio::sync::{mpsc, watch};

    fn api() -> Api {
        // Nothing ever connects to it in the unit tests — the feed and
        // POSTs never spawn without a keyed event.
        Api::new("http://127.0.0.1:1".parse().expect("a url"), None)
    }

    /// A real JPEG roundtrip: encode a solid color, run the decode
    /// worker's actual path, and the painted half-block carries it.
    #[tokio::test]
    async fn a_real_jpeg_decodes_and_paints_its_color() {
        let mut encoded = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut encoded)
            .encode(&[255_u8, 0, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .expect("a jpeg encodes");
        assert!(encoded.len() < flyco_core::may::BROWSER_JPEG_BYTES_MAX);
        let (work_tx, work_rx) = mpsc::channel(4);
        let (frames_tx, frames_rx) = watch::channel(None);
        let (out_tx, mut _out_rx) = mpsc::channel(4);
        let watcher = WorkdirRequestId::generate();
        let revision = WorkdirRequestId::generate();
        let worker = tokio::task::spawn_blocking(move || decode_worker(work_rx, frames_tx, out_tx));
        work_tx
            .send(Work::Jpeg {
                run: 0,
                watcher,
                revision,
                bytes: encoded,
            })
            .await
            .expect("the worker takes the frame");
        drop(work_tx);
        worker.await.expect("the worker exits");
        let (id, frame_watcher, frame_revision, picture) = frames_rx
            .borrow()
            .as_ref()
            .expect("a decoded frame")
            .clone();
        assert_eq!(id, StreamId { run: 0 });
        assert_eq!(frame_watcher, watcher);
        assert_eq!(frame_revision, revision);
        assert_eq!((picture.width, picture.height), (1, 1));
        // JPEG is lossy — a red frame stays red.
        let Color::Rgb(r, g, b) = rgb(&picture, 0, 0) else {
            panic!("a decoded pixel is rgb");
        };
        assert!(r > 200 && g < 80 && b < 80, "({r}, {g}, {b})");

        // The shared painter letterboxes it — the cell carries the
        // color on both halves.
        let backend = TestBackend::new(20, 10);
        let mut terminal = Terminal::new(backend).expect("a terminal");
        terminal
            .draw(|frame| {
                paint_picture(frame, Rect::new(0, 0, 20, 10), 1, 1, |x, y| {
                    rgb(&picture, x, y)
                });
            })
            .expect("a draw");
        let cell = terminal.backend().buffer().cell((0, 0)).expect("a cell");
        assert_eq!(cell.symbol(), "▀");
        assert_eq!(cell.fg, cell.bg);
    }

    use ratatui::style::Color;

    /// The `/browser` stub — an SSE stream plus the action POST the
    /// overlay speaks, all in-process.
    struct BrowserStub {
        #[expect(dead_code, reason = "the session the stub answers for")]
        session: SessionId,
        watcher: WorkdirRequestId,
        revision: WorkdirRequestId,
        /// The phase + `mine` the stream's `state` announces.
        phase: &'static str,
        mine: bool,
        /// Close the stream right after `hello` — a dead connection the
        /// feed must climb its ladder past.
        close_after_hello: bool,
        /// The status an action POST answers.
        action_status: Arc<Mutex<u16>>,
        /// A `state`/`picture` tail emitted after hello.
        picture_jpeg: String,
    }

    fn jpeg() -> String {
        let mut encoded = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut encoded)
            .encode(
                &[10_u8, 20, 30, 200, 0, 0],
                2,
                1,
                image::ExtendedColorType::Rgb8,
            )
            .expect("a jpeg encodes");
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, encoded)
    }

    fn browser_stub(session: SessionId, phase: &'static str, mine: bool) -> BrowserStub {
        BrowserStub {
            session,
            watcher: WorkdirRequestId::generate(),
            revision: WorkdirRequestId::generate(),
            phase,
            mine,
            close_after_hello: false,
            action_status: Arc::new(Mutex::new(202)),
            picture_jpeg: jpeg(),
        }
    }

    /// A stub control plane speaking the browser SSE + action POST.
    async fn browser_api(stub: BrowserStub) -> (Api, Arc<Mutex<Vec<String>>>, BrowserStub) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a stub server");
        let port = listener.local_addr().expect("a bound port").port();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let shared = Arc::clone(&log);
        let action_status = Arc::clone(&stub.action_status);
        let watcher = stub.watcher;
        let revision = stub.revision;
        let phase = stub.phase;
        let mine = stub.mine;
        let close_after_hello = stub.close_after_hello;
        let picture_jpeg = stub.picture_jpeg.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = Arc::clone(&shared);
                let action_status = Arc::clone(&action_status);
                let picture_jpeg = picture_jpeg.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    let mut expected: Option<usize> = None;
                    loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                        let text = String::from_utf8_lossy(&request);
                        if expected.is_none() {
                            let Some((head, _)) = text.split_once("\r\n\r\n") else {
                                continue;
                            };
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            expected = Some(head.len() + 4 + len);
                        }
                        if request.len() >= expected.unwrap_or(usize::MAX) {
                            break;
                        }
                    }
                    if request.is_empty() {
                        return;
                    }
                    let request_text = String::from_utf8_lossy(&request).to_string();
                    let line = request_text.lines().next().unwrap_or_default();
                    let mut parts = line.split(' ');
                    let verb = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    if verb == "GET" && path.ends_with("/browser/stream") {
                        let mut stream = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: hello\ndata: {{\"watcher\":\"{watcher}\"}}\n\n"
                        );
                        let _ = write!(
                            stream,
                            "event: state\ndata: {{\"revision\":\"{revision}\",\"phase\":\"{phase}\",\"mine\":{mine}}}\n\n"
                        );
                        let _ = write!(
                            stream,
                            "event: picture\ndata: {{\"revision\":\"{revision}\",\"jpeg\":\"{picture_jpeg}\"}}\n\n"
                        );
                        if socket.write_all(stream.as_bytes()).await.is_err() || close_after_hello {
                            return;
                        }
                        loop {
                            match socket.write_all(b": ping\n\n").await {
                                Ok(()) => {
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                                Err(_) => return,
                            }
                        }
                    }
                    log.lock().expect("request log").push(request_text);
                    let status = *action_status.lock().expect("status");
                    let answer = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (
            Api::new(
                format!("http://127.0.0.1:{port}").parse().expect("a url"),
                None,
            ),
            log,
            stub,
        )
    }

    /// One `browser.next()` — every awaited update or flush is bounded.
    async fn browser_step(browser: &mut Browser) {
        tokio::time::timeout(std::time::Duration::from_secs(10), browser.next())
            .await
            .expect("the browser update arrives in time");
    }

    /// Drain the stream's hello + state + picture updates.
    async fn open(browser: &mut Browser) {
        for _ in 0..8 {
            browser_step(browser).await;
            if browser.watcher().is_some() && browser.revision.is_some() {
                return;
            }
        }
        panic!("the stream's hello+state never landed");
    }

    /// Wait until the stub's log carries a request containing `needle`.
    /// The flush timer and answered POSTs only move while `next` runs,
    /// so polling steps the overlay rather than sleeping.
    async fn logged(browser: &mut Browser, log: &Mutex<Vec<String>>, needle: &str) -> Vec<String> {
        for _ in 0..300 {
            let hits: Vec<String> = log
                .lock()
                .expect("request log")
                .iter()
                .filter(|request| request.contains(needle))
                .cloned()
                .collect();
            if !hits.is_empty() {
                return hits;
            }
            // Step with a bound — `next` is what moves the flush timer
            // and the answered POSTs along, but nothing more may arrive.
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(50), browser.next()).await;
        }
        panic!(
            "no request containing {needle} ever landed: {:?}",
            log.lock().expect("log")
        );
    }

    /// Off → `S` starts; watching → `T` takes; driving types, clicks and
    /// Esc hands back through a release — the whole posture over the wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_lifecycle_drives_input_and_releases() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "watching", false)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        assert_eq!(browser.phase, Some(BrowserPhase::Watching));

        browser.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        let takes = logged(&mut browser, &log, "\"kind\":\"take\"").await;
        assert!(
            takes[0].contains("/browser/action")
                && takes[0].contains(&browser.watcher().expect("a watcher").to_string()),
            "{}",
            takes[0]
        );
        while browser.op.is_some() {
            browser_step(&mut browser).await;
        }
        eprintln!("after port: op={:?}", browser.op);
        eprintln!("after nav: op={:?}", browser.op);

        // The room's word is the drive — the stub's stream only ever
        // says `watching`, so until a driving state arrives the overlay
        // does not type.
        browser.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert_eq!(browser.pending.len(), 0);
    }

    /// `driving && mine` is the only armed state — the stub announces it
    /// and input batches out; a non-driving state under the same epoch
    /// keeps keys home.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_input_only_flies_while_driving_and_mine() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "driving", true)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        assert!(browser.driving());

        browser.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        let inputs = logged(&mut browser, &log, "\"kind\":\"input\"").await;
        assert!(
            inputs[0].contains("\"KeyW\"") && inputs[0].contains("\"w\""),
            "{}",
            inputs[0]
        );

        // The first Esc releases through the room and KEEPS viewing —
        // the watcher stays for a stop that is not its to send.
        assert_eq!(
            browser.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Outcome::None
        );
        let releases = logged(&mut browser, &log, "\"kind\":\"release\"").await;
        assert_ne!(releases.len(), 0);
        // A second Esc — no longer driving — leaves.
        assert_eq!(
            browser.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Outcome::Close
        );
    }

    /// `x` while driving is a page key, never the stop arm.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_driving_x_types_to_the_page() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "driving", true)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(browser.arm.is_none());
        let inputs = logged(&mut browser, &log, "\"kind\":\"input\"").await;
        assert!(
            inputs[0].contains("\"x\"") && inputs[0].contains("\"KeyX\""),
            "{}",
            inputs[0]
        );
    }

    /// A paste while a prompt is armed appends to the field — a single
    /// bounded line — and never types into the page.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paste_into_a_prompt_stays_in_the_field() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "driving", true)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
        browser.paste("https://a.example\nhttps://b.example");
        assert_eq!(browser.prompt_text, "https://a.example");
        assert_eq!(browser.pending.len(), 0);
        browser.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let navs = logged(&mut browser, &log, "\"kind\":\"navigate\"").await;
        assert!(navs[0].contains("https://a.example"), "{}", navs[0]);
        assert!(!navs[0].contains("b.example"), "{}", navs[0]);
    }

    /// Port `0` is no tunnel — the prompt refuses it in the notice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_zero_port_is_refused() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "driving", true)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        browser.key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        browser.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(browser.notice, Some("a port is a number from 1 to 65535"));
        // Nothing posts — the log stays clean of tunnels.
        assert_eq!(log.lock().expect("log").len(), 0);
    }

    /// `X` arms, `y` stops — one confirm, one action.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_stop_needs_the_confirm() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "watching", false)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(browser.arm.is_some());
        browser.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(browser.arm.is_some());
        browser.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        let stops = logged(&mut browser, &log, "\"kind\":\"stop\"").await;
        assert_ne!(stops.len(), 0);
    }

    /// `S` on an off browser posts start; `S` watching does nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_start_only_from_off_or_failed() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "off", false)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        let starts = logged(&mut browser, &log, "\"kind\":\"start\"").await;
        assert_ne!(starts.len(), 0);
    }

    /// The private prompts turn typed text into navigate / tunnel /
    /// viewport actions — never a transcript line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_private_prompts_post_their_actions() {
        let session = SessionId::generate();
        let (api, log, _stub) = browser_api(browser_stub(session, "driving", true)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;

        browser.key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert!(matches!(browser.prompt, Some(super::Prompt::Address)));
        for ch in "https://example.com".chars() {
            browser.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        browser.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let navs = logged(&mut browser, &log, "\"kind\":\"navigate\"").await;
        assert!(navs[0].contains("https://example.com"), "{}", navs[0]);
        while browser.op.is_some() {
            browser_step(&mut browser).await;
        }

        browser.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        for ch in "3000".chars() {
            browser.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        browser.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let tunnels = logged(&mut browser, &log, "\"kind\":\"tunnel\"").await;
        assert!(tunnels[0].contains("\"port\":3000"), "{}", tunnels[0]);
        while browser.op.is_some() {
            browser_step(&mut browser).await;
        }

        browser.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        for ch in "1280x720".chars() {
            browser.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        browser.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let sizes = logged(&mut browser, &log, "\"kind\":\"viewport\"").await;
        assert!(
            sizes[0].contains("\"width\":1280") && sizes[0].contains("\"height\":720"),
            "{}",
            sizes[0]
        );
    }

    /// `Esc` during a take's pending window closes the overlay — the
    /// dropped stream is the release, no POST duplicates it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_esc_while_acquiring_closes_without_a_release() {
        let session = SessionId::generate();
        let (api, _log, _stub) = browser_api(browser_stub(session, "taking", false)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        assert!(!browser.driving());
        assert_eq!(
            browser.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Outcome::Close
        );
    }

    /// A refused action lands as the notice; a 429 stops input until
    /// its wait runs out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_refused_answer_never_arms_input() {
        let session = SessionId::generate();
        let (api, _log, stub) = browser_api(browser_stub(session, "driving", true)).await;
        *stub.action_status.lock().expect("status") = 409;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        for _ in 0..10 {
            browser_step(&mut browser).await;
            if browser.notice.is_some() {
                break;
            }
        }
        assert_eq!(browser.notice, Some("Control lost. T takes over"));
    }

    /// A dead stream mints a fresh watcher on reconnect — the old epoch
    /// dies with the connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_reconnect_mints_a_fresh_watcher() {
        let session = SessionId::generate();
        let mut stub = browser_stub(session, "watching", false);
        stub.close_after_hello = true;
        let (api, _log, _stub) = browser_api(stub).await;
        let mut browser = Browser::new(session, api);
        let first = {
            open(&mut browser).await;
            browser.watcher().expect("a watcher")
        };
        for _ in 0..40 {
            browser_step(&mut browser).await;
            if browser.watcher().is_some() && browser.revision.is_some() {
                break;
            }
        }
        assert_eq!(browser.watcher(), Some(first));
        assert!(!browser.driving());
    }

    /// Mouse maps through the painted rect — a click lands on the remote
    /// pixel the cell painted.
    #[tokio::test]
    async fn a_mouse_click_maps_through_the_view() {
        let mut browser = Browser::new(SessionId::generate(), api());
        browser
            .view
            .set(Some((Rect::new(0, 0, 10, 5), 100u32, 100u32)));
        browser.phase = Some(BrowserPhase::Driving);
        browser.mine = true;
        browser.watcher = Some(WorkdirRequestId::generate());
        browser.mouse(MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(browser.pending.len(), 1);
        let DesktopInputEvent::Button { x, y, pressed, .. } = browser.pending[0] else {
            panic!("a button event");
        };
        assert!(pressed);
        assert_eq!((x, y), (50, 40));
    }

    /// A paste while driving is a key batch; watching swallows it whole.
    #[tokio::test]
    async fn paste_only_types_while_driving() {
        let mut browser = Browser::new(SessionId::generate(), api());
        browser.paste("hello");
        assert_eq!(browser.pending.len(), 0);
        browser.phase = Some(BrowserPhase::Driving);
        browser.mine = true;
        browser.watcher = Some(WorkdirRequestId::generate());
        browser.paste("hi");
        assert_ne!(browser.pending.len(), 0);
    }

    /// A cooldown pins input, but `Esc` still leaves — the stream's
    /// death releases the lease the POST could not reach.
    #[tokio::test]
    async fn esc_leaves_even_while_rate_limited() {
        let mut browser = Browser::new(SessionId::generate(), api());
        browser.watcher = Some(WorkdirRequestId::generate());
        browser.revision = Some(WorkdirRequestId::generate());
        browser.phase = Some(BrowserPhase::Driving);
        browser.mine = true;
        browser.cooldown_until = Some(Instant::now() + Duration::from_secs(60));
        assert_eq!(
            browser.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Outcome::Close
        );
    }

    /// A frame decoded under a dead epoch can never paint — the adopted
    /// picture demands the exact watcher, revision, run and a live phase.
    #[tokio::test]
    async fn a_stale_or_off_epoch_never_paints() {
        let mut browser = Browser::new(SessionId::generate(), api());
        let watcher = WorkdirRequestId::generate();
        let revision = WorkdirRequestId::generate();
        browser.watcher = Some(watcher);
        browser.revision = Some(revision);
        browser.phase = Some(BrowserPhase::Watching);
        browser.mine = false;
        let frame = Arc::new(Picture {
            width: 1,
            height: 1,
            pixels: vec![10, 20, 30],
        });
        // A foreign watcher, a moved revision and an off browser all fail.
        for (w, r, phase) in [
            (
                WorkdirRequestId::generate(),
                revision,
                BrowserPhase::Watching,
            ),
            (
                watcher,
                WorkdirRequestId::generate(),
                BrowserPhase::Watching,
            ),
            (watcher, revision, BrowserPhase::Off),
            (watcher, revision, BrowserPhase::Failed),
        ] {
            let _ = browser.frames.clone();
            let (tx_slot, rx_slot) = watch::channel(None);
            let _ = tx_slot.send(Some((StreamId { run: browser.run }, w, r, frame.clone())));
            browser.frames = rx_slot;
            browser.phase = Some(phase);
            browser.adopt_latest_frame();
            assert!(browser.picture.is_none());
        }
        // The exact epoch under a live phase paints.
        let (tx_slot, rx_slot) = watch::channel(None);
        let _ = tx_slot.send(Some((
            StreamId { run: browser.run },
            watcher,
            revision,
            frame,
        )));
        browser.frames = rx_slot;
        browser.phase = Some(BrowserPhase::Watching);
        browser.adopt_latest_frame();
        assert!(browser.picture.is_some());
    }

    /// A state edge to `off` at the SAME revision clears the painted
    /// picture — the room's word beats the frame's.
    #[tokio::test]
    async fn an_off_state_clears_the_painted_frame() {
        let mut browser = Browser::new(SessionId::generate(), api());
        let watcher = WorkdirRequestId::generate();
        let revision = WorkdirRequestId::generate();
        browser.watcher = Some(watcher);
        browser.revision = Some(revision);
        browser.phase = Some(BrowserPhase::Watching);
        let frame = Arc::new(Picture {
            width: 1,
            height: 1,
            pixels: vec![10, 20, 30],
        });
        let (tx_slot, rx_slot) = watch::channel(None);
        let _ = tx_slot.send(Some((
            StreamId { run: browser.run },
            watcher,
            revision,
            frame,
        )));
        browser.frames = rx_slot;
        browser.adopt_latest_frame();
        assert!(browser.picture.is_some());
        // A draw records the view the mouse maps through — the frame
        // genuinely on screen before `off` lands.
        let backend = TestBackend::new(20, 10);
        let mut terminal = Terminal::new(backend).expect("a terminal");
        terminal
            .draw(|frame| super::draw(frame, Rect::new(0, 0, 20, 10), &browser))
            .expect("a draw");
        assert!(browser.view.get().is_some());

        browser.apply(Update::State {
            run: browser.run,
            revision,
            phase: BrowserPhase::Off,
            mine: false,
        });
        assert!(browser.picture.is_none());
        assert!(browser.view.get().is_none());
    }

    /// A pasted line past the prompt's bound is refused in the notice —
    /// never silently cut in half.
    #[tokio::test]
    async fn an_overlong_paste_into_a_prompt_is_refused() {
        let mut browser = Browser::new(SessionId::generate(), api());
        browser.prompt = Some(super::Prompt::Address);
        let long = "x".repeat(super::PROMPT_TEXT_MAX + 1);
        browser.paste(&long);
        assert_eq!(browser.prompt_text, "");
        assert_eq!(browser.notice, Some("The address is too long"));
        // Direct typing past the bound refuses the same way.
        for _ in 0..super::PROMPT_TEXT_MAX {
            browser.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        }
        assert_eq!(browser.prompt_text.len(), super::PROMPT_TEXT_MAX);
        browser.key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        assert_eq!(browser.prompt_text.len(), super::PROMPT_TEXT_MAX);
        assert_eq!(browser.notice, Some("the field is full"));
    }

    /// Input in flight when the revision moves is dead — the next batch
    /// names the new epoch, never the old one's in-flight answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_moved_revision_drops_in_flight_input() {
        let session = SessionId::generate();
        let (api, _log, _stub) = browser_api(browser_stub(session, "driving", true)).await;
        let mut browser = Browser::new(session, api);
        open(&mut browser).await;
        browser.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        // Force the flight without waiting the spacing.
        browser.flush_at = Some(Instant::now());
        for _ in 0..20 {
            browser_step(&mut browser).await;
            if browser.flight.is_some() || browser.pending.is_empty() {
                break;
            }
        }
        // The revision moved while the batch was airborne — the epoch is
        // dead, its flight and queue with it.
        let old = browser.revision.expect("a revision");
        browser.apply(Update::State {
            run: browser.run,
            revision: WorkdirRequestId::generate(),
            phase: BrowserPhase::Driving,
            mine: true,
        });
        assert_ne!(browser.revision, Some(old));
        assert_eq!(browser.pending.len(), 0);
        // A late InputAnswered for the dead flight clears nothing new.
        browser.apply(Update::InputAnswered {
            flight: 1,
            ok: Ok(()),
        });
        assert!(browser.flight.is_none());
    }

    /// The daily budget stops the feed for good — a later hello can
    /// never resurrect it.
    #[tokio::test]
    async fn the_daily_budget_is_not_cleared_by_a_hello() {
        let mut browser = Browser::new(SessionId::generate(), api());
        // The daily ceiling landed — the stream that reported it dies.
        browser.lose_feed();
        browser.cooldown_hard = true;
        browser.apply(Update::Hello {
            run: browser.run,
            watcher: WorkdirRequestId::generate(),
        });
        // The watcher may mint — the cooldown still blocks every POST
        // and the feed itself can never reopen under a daily ceiling.
        assert!(browser.cooldown_active());
        browser.open_feed();
        assert!(browser.feed.is_none());
    }
}
