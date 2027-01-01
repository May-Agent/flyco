//! `/screen` — the session's remote desktop, in the terminal.
//!
//! One SSE (`/v1/sessions/{id}/desktop/stream`) behind the overlay — the
//! session's own `Follow` already carries its state events; this is a
//! second, overlay-owned stream for pixels only, closed the moment the
//! view leaves. The reader task parses `hello`/`chunk`/`resync`, a
//! `spawn_blocking` worker owns one `mediax_codec::Decoder`, and the
//! painted frame is whichever decode finished last — never a queue of
//! stale pictures.
//!
//! Every async hop is pinned to a [`StreamId`]: a reconnect bumps `run`,
//! a `hello` or `resync` bumps `generation`, and an update, packet or
//! decoded picture carrying an older id is dropped instead of painted —
//! nothing from a dead stream can repopulate the view.
//!
//! Input is the private wire the PWA uses: `POST …/desktop/takeover`
//! flips the lease, `POST …/desktop/input` ships one batched
//! [`DesktopInputRequest`], and a 429's `Retry-After` is a wait, never a
//! loop. Nothing typed here reaches the composer, a log line or a Debug
//! dump — `Esc` while driving hands the screen back, `Esc` watching
//! leaves.
//!
//! A session whose `computer_use` is off opens onto a disabled notice:
//! `E` asks once, `y` applies the session patch, and the feed only exists
//! while the screen does.

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use flyco_core::wire::{DesktopButton, DesktopInputEvent};
use flyco_core::{ClientEvent, DesktopInputRequest, DesktopTakeoverRequest, SessionId};
use futures_util::StreamExt as _;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::client::Api;
use crate::follow::{SILENCE, STABLE, backoff, sse_stream};

/// The longest a compressed chunk the feed accepts — the daemon's own
/// frame cap.
const FRAME_BYTES_MAX: usize = 1024 * 1024;

/// The most base64 a capped payload can encode to — checked before the
/// decode allocates.
const FRAME_BASE64_MAX: usize = FRAME_BYTES_MAX * 4 / 3 + 16;

/// The most a decoded NV12 frame may hold — 8K 4:2:0 fits, a crafted
/// "infinite" frame does not.
const DECODED_BYTES_MAX: usize = 64 * 1024 * 1024;

/// How long key and pointer input coalesces before one POST carries it.
const INPUT_FLUSH: Duration = Duration::from_millis(50);

/// The most coalesced events one batch holds — a whole batch past the
/// cap is refused, never split into pieces.
const PENDING_MAX: usize = 4096;

/// The most text a paste turns into keystrokes — past that it is a
/// refusal the user reads, never a truncated secret typed silently.
pub(super) const PASTE_MAX: usize = 512;

/// Keyboard-cursor step in remote pixels for Alt+arrows.
pub(super) const CURSOR_STEP: i32 = 24;

/// Which stream run and which `hello`/`resync` epoch inside it an update
/// or picture belongs to — an older id is always dropped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct StreamId {
    /// Which feed task spoke — bumped on every spawn and invalidation.
    run: u64,
    /// Which `hello`/`resync` boundary inside the run.
    generation: u64,
}

/// What the overlay's own tasks hand back to it. Fixed words only — the
/// text a refusal could carry never rides the channel.
enum Update {
    /// The stream's `hello` — a fresh watcher id and the lease's read.
    Hello {
        id: StreamId,
        watcher: u64,
        takeover: bool,
    },
    /// The daemon asked for a resync — decoder and painted frame reset.
    Resync {
        id: StreamId,
    },
    /// The stream dropped; a reconnect is already walking the ladder.
    Reconnecting {
        run: u64,
    },
    BudgetSpent {
        run: u64,
        wait: Option<Duration>,
    },
    /// The stream died for good (a hard refusal, a dead send).
    Dead {
        run: u64,
        reason: &'static str,
    },
    /// The decoder reported a fault — fixed words, the chain was reset.
    DecodeFault {
        id: StreamId,
        reason: &'static str,
    },
    /// The takeover POST answered — `watcher` binds it to one lease, and
    /// an `Acquired` the screen doesn't adopt releases itself.
    TakeoverAnswered {
        op: u64,
        watcher: u64,
        ok: Result<Option<Acquired>, Answer>,
    },
    /// An input POST answered, bound to the lease it named.
    InputAnswered {
        flight: u64,
        watcher: u64,
        ok: Result<(), Answer>,
    },
    /// The `computer_use` PATCH answered with its session detail; the
    /// named `Retry-After` is preserved into the shared cooldown.
    PatchAnswered {
        op: u64,
        enabled: bool,
        ok: Result<(), Answer>,
    },
}

/// What an answer failed as — the status decides, the body never rides.
pub(super) enum Answer {
    /// 409 — the watcher it names is not driving.
    NotDriving,
    /// 410 — the watcher itself is gone.
    WatcherGone,
    /// 429 — `Some(wait)` honors `Retry-After`, `None` blocks until a
    /// fresh hello.
    Wait(Option<Duration>),
    /// Anything else — the backlog dies either way.
    Refused,
}

/// A request failure → which refusal it was, by status only.
pub(super) const fn answer_of(error: &crate::Failure) -> Answer {
    if error.is_budget_exhausted() {
        return Answer::Wait(error.retry_after);
    }
    match error.status {
        Some(409) => Answer::NotDriving,
        Some(410) => Answer::WatcherGone,
        Some(429) => Answer::Wait(error.retry_after),
        _ => Answer::Refused,
    }
}

/// A held takeover lease. Dropped unadopted — a stale acquire, an
/// overlay closed mid-flight, a channel that died — it releases itself
/// once, to the exact session and watcher it named.
struct Acquired {
    api: Api,
    session: SessionId,
    watcher: u64,
    released: Cell<bool>,
}

impl Acquired {
    /// Consume the lease without releasing — the caller just posted the
    /// release itself, or the lease already died server-side.
    fn disarm(self) {
        self.released.set(true);
    }
}

impl Drop for Acquired {
    fn drop(&mut self) {
        if self.released.get() {
            return;
        }
        let api = self.api.clone();
        let session = self.session;
        let watcher = self.watcher;
        tokio::spawn(async move {
            let _ = api
                .post_json_empty(
                    &format!("/v1/sessions/{session}/desktop/takeover"),
                    &DesktopTakeoverRequest {
                        watcher,
                        active: false,
                    },
                )
                .await;
        });
    }
}

/// The lease this terminal drives under — the watcher plus its release.
struct Drive {
    watcher: u64,
    lease: Acquired,
}

/// One decoded NV12 picture, packed `copy_to_buffer` layout: Y then
/// interleaved UV.
struct Picture {
    /// Frame width.
    width: u32,
    /// Frame height.
    height: u32,
    /// `Nv12::packed_len(width, height)` bytes.
    pixels: Vec<u8>,
}

/// A remote pixel as `Color::Rgb` — integer BT.601 full range, matching
/// the daemon's `fill_i420`.
fn rgb(picture: &Picture, x: u32, y: u32) -> Color {
    let (width, height) = (picture.width as usize, picture.height as usize);
    let (col, row) = (x as usize, y as usize);
    if col >= width || row >= height {
        return Color::Black;
    }
    let luma = i32::from(picture.pixels[row * width + col]);
    let uv = &picture.pixels[width * height..];
    let chroma_w = width.div_ceil(2) * 2;
    let off = (row / 2) * chroma_w + (col / 2) * 2;
    let (u, v) = (i32::from(uv[off]) - 128, i32::from(uv[off + 1]) - 128);
    let byte = |value: i32| -> u8 { u8::try_from(value.clamp(0, 255)).unwrap_or(255) };
    Color::Rgb(
        byte(luma + (1402 * v) / 1000),
        byte(luma - (344 * u) / 1000 - (714 * v) / 1000),
        byte(luma + (1772 * u) / 1000),
    )
}

/// Work for the decoder thread — packets and resets only, so the worker
/// is one `spawn_blocking` holding one `Decoder`, never a thread a frame.
enum Work {
    /// An encoded chunk pinned to a stream epoch; `keyframe` gates
    /// deltas after a reset.
    Packet {
        id: StreamId,
        keyframe: bool,
        bytes: Vec<u8>,
    },
    /// Rebuild the decoder — resync, reconnect, a fresh hello.
    Reset(StreamId),
}

/// Runs the decode loop: resets pin the epoch, wrong-epoch packets and
/// deltas before a keyframe are dropped, a decoder error resets the
/// chain and reports once — no silent `.ok()` swallowing, no hot retry.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the worker owns the sender for its lifetime"
)]
fn decode_worker(
    mut work: mpsc::Receiver<Work>,
    frames: watch::Sender<Option<(StreamId, Arc<Picture>)>>,
    out: mpsc::Sender<Update>,
) {
    let mut decoder = None;
    let mut current: Option<StreamId> = None;
    while let Some(work) = work.blocking_recv() {
        match work {
            Work::Reset(id) => {
                decoder = None;
                current = Some(id);
            }
            Work::Packet {
                id,
                keyframe,
                bytes,
            } => {
                if current != Some(id) {
                    continue;
                }
                if decoder.is_none() && keyframe {
                    let Ok(new) =
                        mediax_codec::Decoder::new(mediax_codec::CodecType::Av1, None, 0, 0)
                    else {
                        let _ = out.blocking_send(Update::Dead {
                            run: id.run,
                            reason: "AV1 decoder unavailable",
                        });
                        continue;
                    };
                    decoder = Some(new);
                }
                let Some(active) = decoder.as_mut() else {
                    continue;
                };
                // `decode` yields every frame the packet completes —
                // delayed output drains here too.
                for result in active.decode(mediax_codec::DecodePacket::new(&bytes, Duration::ZERO))
                {
                    let Ok(frame) = result else {
                        // A corrupt chain is reset, not played: deltas
                        // wait for the next keyframe, the fault surfaces
                        // as fixed words.
                        decoder = None;
                        let _ = out.blocking_send(Update::DecodeFault {
                            id,
                            reason: "the decoder dropped a corrupt frame — waiting for a keyframe",
                        });
                        break;
                    };
                    let (w, h) = (frame.width(), frame.height());
                    let oversized = w == 0
                        || h == 0
                        || w > u16::MAX.into()
                        || h > u16::MAX.into()
                        || frame.pixel_layout() != mediax_codec::DecodedPixelLayout::Nv12
                        || mediax_codec::DecodedPixelLayout::Nv12.packed_len(w, h)
                            > DECODED_BYTES_MAX;
                    if oversized {
                        decoder = None;
                        let _ = out.blocking_send(Update::DecodeFault {
                            id,
                            reason: "the decoder produced an oversized frame — stream reset",
                        });
                        break;
                    }
                    let mut pixels =
                        vec![0_u8; mediax_codec::DecodedPixelLayout::Nv12.packed_len(w, h)];
                    if frame.copy_to_buffer(&mut pixels) != pixels.len() {
                        continue;
                    }
                    // `send_replace` is newest-wins by construction: an
                    // unclaimed frame is replaced, never queued behind.
                    let _ = frames.send_replace(Some((
                        id,
                        Arc::new(Picture {
                            width: w,
                            height: h,
                            pixels,
                        }),
                    )));
                }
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
async fn run_feed(
    api: Api,
    session: SessionId,
    run: u64,
    out: mpsc::Sender<Update>,
    work: mpsc::Sender<Work>,
) {
    let path = format!("/v1/sessions/{session}/desktop/stream");
    let mut attempt = 0_u32;
    let mut generation = 0_u64;
    loop {
        match api.sse(&path).await {
            Ok(body) => {
                let mut stream = sse_stream(body, SILENCE);
                let opened = Instant::now();
                // Chunks only count after this connection's hello.
                let mut ready = false;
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
                            let Some(watcher) =
                                hello.get("watcher").and_then(serde_json::Value::as_u64)
                            else {
                                break;
                            };
                            let takeover = hello
                                .get("takeover")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            generation += 1;
                            let id = StreamId { run, generation };
                            let _ = work.send(Work::Reset(id)).await;
                            if out
                                .send(Update::Hello {
                                    id,
                                    watcher,
                                    takeover,
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                            ready = true;
                        }
                        "chunk" => {
                            if !ready {
                                continue;
                            }
                            let Ok(chunk) = serde_json::from_str::<serde_json::Value>(&event.data)
                            else {
                                continue;
                            };
                            let Some(encoded) =
                                chunk.get("data").and_then(serde_json::Value::as_str)
                            else {
                                continue;
                            };
                            if encoded.len() > FRAME_BASE64_MAX {
                                continue;
                            }
                            let Ok(bytes) =
                                base64::engine::general_purpose::STANDARD.decode(encoded)
                            else {
                                continue;
                            };
                            if bytes.is_empty() || bytes.len() > FRAME_BYTES_MAX {
                                continue;
                            }
                            let keyframe = chunk
                                .get("keyframe")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            let id = StreamId { run, generation };
                            if work
                                .send(Work::Packet {
                                    id,
                                    keyframe,
                                    bytes,
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        "resync" => {
                            if !ready {
                                continue;
                            }
                            generation += 1;
                            let id = StreamId { run, generation };
                            let _ = work.send(Work::Reset(id)).await;
                            if out.send(Update::Resync { id }).await.is_err() {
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
                // The daily quota is a stop, not a wait — it names hours,
                // and nothing may retry past it.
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
                    // The named wait is a floor, the ladder is the other —
                    // the longer of the two.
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
                        reason: "the screen stream was refused",
                    })
                    .await;
                return;
            }
        }
    }
}

/// What `E` or `D` armed; `y` fires the PATCH frozen under it.
#[derive(Clone, Copy)]
enum Arm {
    /// Turn `computer_use` on.
    Enable,
    /// Turn it off — while watching only.
    Disable,
}

/// The `/screen` overlay — everything in it is bound to one session id
/// and dies with the overlay.
#[expect(
    clippy::struct_excessive_bools,
    reason = "lease, drive, arming, cooldown and readiness are independent flags, not a state machine"
)]
pub struct Screen {
    session: SessionId,
    api: Api,
    /// Every task the overlay owns answers into this channel; `next`
    /// is the only reader, so nothing lands while the view is stale.
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<Update>,
    /// The SSE reader's abort handle — dropping it ends the stream.
    feed: Option<AbortHandle>,
    /// Which feed run is live — updates tagged any older run die unread.
    run: u64,
    /// The epoch a frame must carry to paint — set on `hello`/`resync`,
    /// cleared with the feed.
    expected: Option<StreamId>,
    /// Decoder worker's packet lane; drop ends the worker.
    work: mpsc::Sender<Work>,
    worker: AbortHandle,
    /// The decoder's latest frame lane — `Arc` so the borrow on the wire
    /// and the painted copy share one buffer.
    frames: watch::Receiver<Option<(StreamId, Arc<Picture>)>>,
    /// Whether the worker's lane is still open — a dead worker stops the
    /// `changed` wait rather than spinning on a closed channel.
    worker_alive: bool,
    /// The watcher id the live `hello` minted — `None` until it does.
    watcher: Option<u64>,
    /// The lease the stream reports — true while anyone drives.
    held: bool,
    /// The lease this terminal holds — watcher plus RAII release.
    drive: Option<Drive>,
    /// The input POST in flight — its token, so a late answer for an
    /// older flight lands nowhere.
    flight: Option<u64>,
    next_flight: u64,
    /// The takeover/release op in flight and whether it was a release —
    /// a failed release retries `r`, a failed acquire just notices. The
    /// id stays busy until answered even across a feed invalidation, so
    /// a stale acquire can't race a new one for the same watcher.
    op: Option<u64>,
    releasing: bool,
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
    /// `enabled` from the open-time `computer_use` flag plus events.
    enabled: bool,
    /// The machine link's read — `connected:false` holds the feed down
    /// until a `true` says to climb again.
    downed: bool,
    arm: Option<Arm>,
    /// A retry-able release failure's notice (fixed words only).
    release_failed: bool,
    patch_op: Option<u64>,
    /// The stream died for good — `r` re-opens it by hand.
    dead: Option<&'static str>,
    notice: Option<&'static str>,
}

impl std::fmt::Debug for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Screen(private)")
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(feed) = self.feed.take() {
            feed.abort();
        }
        self.worker.abort();
        // A held lease drops its `Acquired`, whose own Drop posts the
        // release — one flight, the exact session and watcher.
        if let Some(drive) = self.drive.take() {
            drop(drive.lease);
        }
    }
}

impl Screen {
    /// A screen bound to `session`; `enabled` is the session's
    /// `computer_use` at open. The feed only starts if the screen is on.
    pub(crate) fn new(session: SessionId, enabled: bool, api: Api) -> Self {
        let (tx, rx) = mpsc::channel(64);
        let (work_tx, work_rx) = mpsc::channel(8);
        let (frames_tx, frames_rx) = watch::channel(None);
        let worker_out = tx.clone();
        let worker = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || decode_worker(work_rx, frames_tx, worker_out))
                .await
                .ok();
        })
        .abort_handle();
        let mut screen = Self {
            session,
            api,
            tx,
            rx,
            feed: None,
            run: 0,
            expected: None,
            work: work_tx,
            worker,
            frames: frames_rx,
            worker_alive: true,
            watcher: None,
            held: false,
            drive: None,
            flight: None,
            next_flight: 1,
            op: None,
            releasing: false,
            next_op: 1,
            pending: Vec::new(),
            flush_at: None,
            cooldown_until: None,
            cooldown_hard: false,
            picture: None,
            view: Cell::new(None),
            cursor: Cell::new(None),
            enabled,
            downed: false,
            arm: None,
            release_failed: false,
            patch_op: None,
            dead: None,
            notice: None,
        };
        if enabled {
            screen.open_feed();
        }
        screen
    }

    /// The session this surface is bound to.
    pub(crate) const fn session(&self) -> SessionId {
        self.session
    }

    /// The live watcher id, when a `hello` has landed.
    #[cfg(test)]
    pub(crate) const fn watcher(&self) -> Option<u64> {
        self.watcher
    }

    /// The watcher this terminal drives as, when the lease is ours.
    #[cfg(test)]
    pub(crate) fn driving(&self) -> Option<u64> {
        self.drive_watcher()
    }

    /// Whether the session's `computer_use` is on, for tests.
    #[cfg(test)]
    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// A new feed run — bumps `run` so anything an old stream still
    /// carries lands in a generation it never shared.
    fn open_feed(&mut self) {
        if self.feed.is_some()
            || self.downed
            || !self.enabled
            || !self.worker_alive
            || self.cooldown_active()
        {
            return;
        }
        self.run = self.run.wrapping_add(1);
        self.feed = Some(
            tokio::spawn(run_feed(
                self.api.clone(),
                self.session,
                self.run,
                self.tx.clone(),
                self.work.clone(),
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
        self.releasing = false;
        self.release_failed = false;
        self.arm = None;
        self.watcher = None;
        self.held = false;
        self.expected = None;
        self.clear_frame();
        // The room can still hold the old watcher until its lease expires.
        drop(self.drive.take());
        self.lose_drive();
    }

    fn clear_frame(&mut self) {
        self.picture = None;
        self.view.set(None);
        self.cursor.set(None);
    }

    /// The lease is gone — input, flight and drive with it. The RAII
    /// lease disarms: an already-dead lease never triggers its release.
    fn lose_drive(&mut self) {
        self.pending.clear();
        self.flush_at = None;
        self.flight = None;
        if let Some(drive) = self.drive.take() {
            drive.lease.disarm();
        }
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
                    // Every sender gone means every task died — nothing
                    // is coming back on its own.
                    self.lose_feed();
                    self.worker_alive = false;
                    self.dead = Some("the screen stream ended");
                }
            }
            changed = self.frames.changed(), if self.worker_alive => {
                if changed.is_ok() {
                    self.adopt_latest_frame();
                } else {
                    // A closed lane is a dead worker — say it once, never
                    // spin on the change that never comes.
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
    /// epoch the screen expects — `hello`/`resync` also adopts a picture
    /// the watch delivered before the update landed.
    fn adopt_latest_frame(&mut self) {
        if let Some((id, picture)) = self.frames.borrow_and_update().clone()
            && self.enabled
            && Some(id) == self.expected
        {
            if self.picture.is_none() {
                self.notice = None;
            }
            self.picture = Some(picture);
        }
    }

    /// Fold one update into state.
    #[expect(
        clippy::too_many_lines,
        reason = "one match walks the whole update vocabulary"
    )]
    fn apply(&mut self, update: Update) {
        match update {
            Update::Hello {
                id,
                watcher,
                takeover,
            } => {
                if id.run != self.run {
                    return;
                }
                self.reset_watcher();
                self.expected = Some(id);
                self.watcher = Some(watcher);
                self.held = takeover;
                self.cooldown_hard = false;
                self.notice = None;
                self.dead = None;
                self.adopt_latest_frame();
            }
            Update::Resync { id } => {
                if id.run != self.run {
                    return;
                }
                // A new epoch: pictures older than it can never paint.
                self.expected = Some(id);
                self.clear_frame();
                self.adopt_latest_frame();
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
            Update::DecodeFault { id, reason } => {
                if Some(id) == self.expected {
                    self.clear_frame();
                    self.notice = Some(reason);
                }
            }
            Update::TakeoverAnswered { op, watcher, ok } => {
                if self.op != Some(op) || self.watcher != Some(watcher) {
                    // A reply for an op this surface no longer owns — the
                    // lease it carries releases itself on drop.
                    return;
                }
                self.op = None;
                let releasing = self.releasing;
                self.releasing = false;
                match ok {
                    Ok(Some(acquired)) => {
                        self.notice = None;
                        self.release_failed = false;
                        // Only a live watcher on the same hello adopts —
                        // anything else drops the lease and lets it
                        // release itself.
                        if self.watcher == Some(watcher) && self.expected.is_some() {
                            self.held = true;
                            self.drive = Some(Drive {
                                watcher,
                                lease: acquired,
                            });
                        }
                    }
                    Ok(None) => {
                        self.notice = None;
                        self.release_failed = false;
                        if self.watcher == Some(watcher) {
                            self.held = false;
                        }
                    }
                    Err(Answer::NotDriving | Answer::WatcherGone) => {
                        if !releasing {
                            self.notice = Some("another watcher owns the screen");
                        }
                    }
                    Err(Answer::Wait(wait)) => {
                        self.apply_cooldown(wait);
                        if releasing {
                            self.release_failed = true;
                        }
                    }
                    Err(Answer::Refused) => {
                        if releasing {
                            self.release_failed = true;
                        } else {
                            self.notice = Some("the takeover was refused");
                        }
                    }
                }
            }
            Update::InputAnswered {
                flight,
                watcher,
                ok,
            } => {
                if self.flight != Some(flight) {
                    return;
                }
                self.flight = None;
                match ok {
                    // More input coalesced — flush only if the lease the
                    // batch named is still the live one.
                    Ok(()) => {
                        if !self.pending.is_empty() && self.drive_watcher() == Some(watcher) {
                            self.flush_at = Some(Instant::now());
                        }
                    }
                    Err(Answer::NotDriving | Answer::WatcherGone) => {
                        self.lose_drive();
                        self.notice = Some("Control lost. T takes over");
                    }
                    Err(Answer::Wait(wait)) => {
                        // The batch names a screen state the wait moved
                        // past — drop it and honor the deadline.
                        self.pending.clear();
                        self.flush_at = None;
                        self.apply_cooldown(wait);
                    }
                    Err(Answer::Refused) => {
                        self.pending.clear();
                        self.flush_at = None;
                        self.notice = Some("Input failed. Esc releases control");
                    }
                }
            }
            Update::PatchAnswered { op, enabled, ok } => {
                if self.patch_op != Some(op) {
                    return;
                }
                self.patch_op = None;
                self.arm = None;
                match ok {
                    Ok(()) => {
                        self.enabled = enabled;
                        if enabled {
                            self.notice = None;
                            self.open_feed();
                        } else {
                            self.lose_feed();
                        }
                    }
                    Err(reason) => {
                        if let Answer::Wait(wait) = reason {
                            self.apply_cooldown(wait);
                        }
                        self.notice = Some("the screen flag was refused");
                    }
                }
            }
        }
    }

    /// One cooldown state — `Some(wait)` to a deadline, `None` until the
    /// next `hello` — shared by input, takeover, release and PATCH.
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

    /// The watcher the live lease is bound to.
    fn drive_watcher(&self) -> Option<u64> {
        self.drive.as_ref().map(|drive| drive.watcher)
    }

    /// A session stream event the app folds over — the lease, the flag
    /// and the machine link reach the screen this way, bound to its own
    /// session.
    pub(crate) fn on_event(&mut self, event: &ClientEvent) {
        match event {
            ClientEvent::DesktopState { status, .. } => self.desktop_state(*status),
            // The lease reads as "nobody drives" — our own drive ended
            // with it whether or not we released.
            ClientEvent::DesktopTakeover { active: false } => {
                if !self.releasing && self.op.is_some() {
                    // Never let a cancelled take's late release name a new drive.
                    self.lose_feed();
                    self.open_feed();
                }
                self.lose_drive();
                self.held = false;
                self.release_failed = false;
            }
            ClientEvent::DesktopTakeover { active: true } => {
                self.held = true;
                self.arm = None;
            }
            ClientEvent::ComputerUseChanged { enabled } => {
                self.patch_op = None;
                self.arm = None;
                self.notice = None;
                self.dead = None;
                self.enabled = *enabled;
                if *enabled {
                    self.open_feed();
                } else {
                    self.lose_feed();
                    self.arm = None;
                }
            }
            // A dead link stops the feed and the posture and stays down —
            // the stream does not respawn until the link says `true`.
            ClientEvent::MachineConnection { connected: false } => {
                self.downed = true;
                self.arm = None;
                self.patch_op = None;
                self.release_failed = false;
                self.lose_feed();
                self.dead = Some("the session's machine is unreachable");
            }
            ClientEvent::MachineConnection { connected: true } if self.downed => {
                self.downed = false;
                self.dead = None;
                if self.enabled {
                    self.open_feed();
                }
            }
            _ => {}
        }
    }

    pub(crate) fn desktop_state(&mut self, status: flyco_core::wire::DesktopStatus) {
        use flyco_core::wire::DesktopStatus;
        if !self.enabled || self.downed {
            return;
        }
        match status {
            DesktopStatus::Failed => {
                self.lose_feed();
                self.dead = Some("Desktop failed to start. D disables");
            }
            DesktopStatus::Starting | DesktopStatus::Ready | DesktopStatus::Active => {
                if self.dead.is_some() && !self.cooldown_active() {
                    self.dead = None;
                    self.open_feed();
                }
            }
        }
    }

    /// Queue input for the drive — guarded every time: no lease, a
    /// cooldown, or an already dead stream drops the gesture silently.
    /// The flush timer is armed once, not re-armed per event.
    fn push_input(&mut self, events: Vec<DesktopInputEvent>) {
        if self.drive.is_none() || self.cooldown_active() {
            return;
        }
        // A batch that would cross the cap is refused whole — input is
        // never split into pieces.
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
        let Some(watcher) = self.drive_watcher() else {
            self.pending.clear();
            return;
        };
        if self.pending.is_empty() || self.flight.is_some() {
            return;
        }
        let events = std::mem::take(&mut self.pending);
        let flight = self.next_flight;
        self.next_flight = self.next_flight.wrapping_add(1);
        self.flight = Some(flight);
        let api = self.api.clone();
        let session = self.session;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = api
                .post_json_empty(
                    &format!("/v1/sessions/{session}/desktop/input"),
                    &DesktopInputRequest { watcher, events },
                )
                .await;
            let _ = tx
                .send(Update::InputAnswered {
                    flight,
                    watcher,
                    ok: result.map_err(|error| answer_of(&error)),
                })
                .await;
        });
    }

    /// `t`/`T` asks for the wheel — only a confirmed POST starts the
    /// drive, and only while no op or PATCH is busy.
    fn take_over(&mut self) {
        let Some(watcher) = self.watcher else { return };
        if self.op.is_some() || self.drive.is_some() || self.patch_op.is_some() {
            return;
        }
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1);
        self.op = Some(op);
        self.releasing = false;
        let api = self.api.clone();
        let session = self.session;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = api
                .post_json_empty(
                    &format!("/v1/sessions/{session}/desktop/takeover"),
                    &DesktopTakeoverRequest {
                        watcher,
                        active: true,
                    },
                )
                .await;
            let acquired = match &result {
                Ok(()) => Some(Acquired {
                    api: api.clone(),
                    session,
                    watcher,
                    released: Cell::new(false),
                }),
                Err(_) => None,
            };
            let _ = tx
                .send(Update::TakeoverAnswered {
                    op,
                    watcher,
                    ok: match result {
                        Ok(()) => Ok(acquired),
                        Err(error) => Err(answer_of(&error)),
                    },
                })
                .await;
        });
    }

    /// `Esc` while driving — input dies first, the lease releases
    /// explicitly; a failed release leaves the drive held and retryable
    /// (`r`), never a silent resend. The RAII lease disarms: this POST
    /// is the release it would have fired.
    fn release(&mut self) {
        self.pending.clear();
        self.flush_at = None;
        self.flight = None;
        // A retry after a failed release has no lease to take — the
        // watcher the last hello minted still names the held lease.
        let watcher = match self.drive.take() {
            Some(drive) => {
                drive.lease.disarm();
                drive.watcher
            }
            None => match self.watcher {
                Some(watcher) => watcher,
                None => return,
            },
        };
        self.release_failed = false;
        let api = self.api.clone();
        let session = self.session;
        let tx = self.tx.clone();
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1);
        self.op = Some(op);
        self.releasing = true;
        tokio::spawn(async move {
            let result = api
                .post_json_empty(
                    &format!("/v1/sessions/{session}/desktop/takeover"),
                    &DesktopTakeoverRequest {
                        watcher,
                        active: false,
                    },
                )
                .await;
            let _ = tx
                .send(Update::TakeoverAnswered {
                    op,
                    watcher,
                    ok: result.map(|()| None).map_err(|error| answer_of(&error)),
                })
                .await;
        });
    }

    /// Fire the armed `computer_use` PATCH — one in flight, verified on
    /// return by `PatchAnswered`.
    fn fire_patch(&mut self, arm: Arm) {
        if self.patch_op.is_some() || self.op.is_some() {
            return;
        }
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1);
        self.patch_op = Some(op);
        let enabled = matches!(arm, Arm::Enable);
        let api = self.api.clone();
        let session = self.session;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = api
                .patch::<flyco_core::UpdateSession, flyco_core::SessionDetail>(
                    &format!("/v1/sessions/{session}"),
                    &flyco_core::UpdateSession {
                        computer_use: Some(enabled),
                        ..Default::default()
                    },
                )
                .await;
            let ok = match result {
                Ok(detail)
                    if detail.summary.id == session && detail.summary.computer_use == enabled =>
                {
                    Ok(())
                }
                Ok(_) => Err(Answer::Refused),
                Err(error) => Err(answer_of(&error)),
            };
            let _ = tx.send(Update::PatchAnswered { op, enabled, ok }).await;
        });
    }

    /// The screen's own key table. `Outcome::Close` asks the app to
    /// leave; `None` stays — and while driving, every other key is the
    /// machine's.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Outcome {
        if key.code == KeyCode::Esc {
            return if self.drive.is_some() {
                self.release();
                Outcome::None
            } else {
                Outcome::Close
            };
        }
        if self.downed || !self.worker_alive || self.cooldown_active() || self.patch_op.is_some() {
            return Outcome::None;
        }
        if self.release_failed && matches!(key.code, KeyCode::Char('r')) && self.drive.is_none() {
            self.release();
            return Outcome::None;
        }
        // A dead stream restarts on request — the retry is manual, so it
        // carries the shared cooldown but nothing else.
        if self.dead.is_some() && matches!(key.code, KeyCode::Char('r' | 'R')) {
            self.dead = None;
            self.open_feed();
            return Outcome::None;
        }
        if let Some(arm) = self.arm {
            return match key.code {
                KeyCode::Char('y') => {
                    if !self.cooldown_active() {
                        self.fire_patch(arm);
                    }
                    Outcome::None
                }
                KeyCode::Char('n') => {
                    self.arm = None;
                    Outcome::None
                }
                _ => Outcome::None,
            };
        }
        if !self.enabled {
            if matches!(key.code, KeyCode::Char('e' | 'E'))
                && self.op.is_none()
                && self.flight.is_none()
            {
                self.arm = Some(Arm::Enable);
            }
            return Outcome::None;
        }
        // `D` while another watcher drives the screen is a transfer
        // refusal, not a disable.
        if self.enabled
            && self.drive.is_none()
            && !self.held
            && self.op.is_none()
            && self.flight.is_none()
            && matches!(key.code, KeyCode::Char('d' | 'D'))
        {
            self.arm = Some(Arm::Disable);
            return Outcome::None;
        }
        match key.code {
            KeyCode::Char('t' | 'T') if self.drive.is_none() && self.patch_op.is_none() => {
                self.take_over();
                Outcome::None
            }
            _ if self.drive.is_some() => {
                self.remote_key(key);
                Outcome::None
            }
            _ => Outcome::None,
        }
    }

    /// A paste while driving is a bounded key batch — past the bound or
    /// one unmappable character it is a refusal in the notice, never
    /// typed, never chat.
    pub(crate) fn paste(&mut self, text: &str) {
        if self.drive.is_none() {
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

    /// The terminal's own keypress → one modifier-wrapped batch, per the
    /// wire's DOM vocabulary (`daemon/src/desktop/keys.rs` names the
    /// other direction). `Ctrl+E` is the remote Escape, because `Esc`
    /// itself is the hand-back here. Alt+arrows moves the keyboard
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
                                button: DesktopButton::Left,
                                pressed: true,
                            },
                            DesktopInputEvent::Button {
                                x,
                                y,
                                button: DesktopButton::Left,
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
        if self.downed || !self.worker_alive {
            return "Screen unavailable. Esc closes".to_owned();
        }
        if self.cooldown_active() {
            return format!("{}. Esc closes", self.dead.unwrap_or("Rate limited"));
        }
        if self.patch_op.is_some() {
            return "Updating screen…".to_owned();
        }
        match self.arm {
            Some(Arm::Enable) => {
                return "enable the screen for this session?   y enables   n cancels".to_owned();
            }
            Some(Arm::Disable) => {
                return "disable the screen for this session?   y disables   n cancels".to_owned();
            }
            None => {}
        }
        if let Some(reason) = self.dead {
            return format!("{reason}   r retries");
        }
        if let Some(reason) = self.notice {
            return reason.to_owned();
        }
        if !self.enabled {
            return "disabled — E enables the screen".to_owned();
        }
        if self.op.is_some() && self.releasing {
            return "releasing…   r retries if refused".to_owned();
        }
        if self.op.is_some() {
            return "taking over…".to_owned();
        }
        if self.watcher.is_none() {
            return "connecting…".to_owned();
        }
        if self.release_failed {
            return "the release failed — r retries".to_owned();
        }
        if self.drive.is_some() {
            return "Driving   Esc release   Ctrl+E remote Esc   Alt+arrows move   Alt+Enter click"
                .to_owned();
        }
        if self.picture.is_none() {
            return "waiting for the first picture…".to_owned();
        }
        if self.held {
            return "watching — another watcher drives   T transfers   Esc closes".to_owned();
        }
        "watching — t takes over   D disables   Esc closes".to_owned()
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

/// What `key` may ask of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Handled.
    None,
    /// `Esc` while watching — leave.
    Close,
}

/// Held modifiers → their DOM `(code, key)` pairs, in press order.
fn modifier_dom(modifiers: KeyModifiers) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    if modifiers.contains(KeyModifiers::CONTROL) {
        out.push(("ControlLeft", "Control"));
    }
    if modifiers.contains(KeyModifiers::ALT) {
        out.push(("AltLeft", "Alt"));
    }
    if modifiers.contains(KeyModifiers::SHIFT) {
        out.push(("ShiftLeft", "Shift"));
    }
    out
}

/// A single character → its DOM `(code, produced key, needs Shift)` on a
/// US layout — X11 resolves the physical `code` before the character,
/// and the produced `key` carries the character itself.
fn char_dom(ch: char) -> Option<(String, String, bool)> {
    let shift = ch.is_ascii_uppercase()
        || matches!(
            ch,
            '~' | '!'
                | '@'
                | '#'
                | '$'
                | '%'
                | '^'
                | '&'
                | '*'
                | '('
                | ')'
                | '_'
                | '+'
                | '{'
                | '}'
                | '|'
                | ':'
                | '"'
                | '<'
                | '>'
                | '?'
        );
    let code: String = match ch.to_ascii_lowercase() {
        letter if letter.is_ascii_alphabetic() => {
            format!("Key{}", letter.to_ascii_uppercase())
        }
        digit if digit.is_ascii_digit() => format!("Digit{digit}"),
        '-' | '_' => "Minus".to_owned(),
        '=' | '+' => "Equal".to_owned(),
        '[' | '{' => "BracketLeft".to_owned(),
        ']' | '}' => "BracketRight".to_owned(),
        '\\' | '|' => "Backslash".to_owned(),
        ';' | ':' => "Semicolon".to_owned(),
        '\'' | '"' => "Quote".to_owned(),
        '`' | '~' => "Backquote".to_owned(),
        ',' | '<' => "Comma".to_owned(),
        '.' | '>' => "Period".to_owned(),
        '/' | '?' => "Slash".to_owned(),
        ' ' => "Space".to_owned(),
        '!' => "Digit1".to_owned(),
        '@' => "Digit2".to_owned(),
        '#' => "Digit3".to_owned(),
        '$' => "Digit4".to_owned(),
        '%' => "Digit5".to_owned(),
        '^' => "Digit6".to_owned(),
        '&' => "Digit7".to_owned(),
        '*' => "Digit8".to_owned(),
        '(' => "Digit9".to_owned(),
        ')' => "Digit0".to_owned(),
        _ => return None,
    };
    Some((code, ch.to_string(), shift))
}

/// A crossterm key → its DOM `(code, key)` — `daemon/src/desktop/keys.rs`
/// is the inverse map, so the families line up by name.
fn dom_key(code: KeyCode) -> Option<(String, String, bool)> {
    Some(match code {
        KeyCode::Char(ch) => char_dom(ch)?,
        KeyCode::Enter => ("Enter".to_owned(), "Enter".to_owned(), false),
        KeyCode::Tab => ("Tab".to_owned(), "Tab".to_owned(), false),
        KeyCode::Backspace => ("Backspace".to_owned(), "Backspace".to_owned(), false),
        KeyCode::Delete => ("Delete".to_owned(), "Delete".to_owned(), false),
        KeyCode::Home => ("Home".to_owned(), "Home".to_owned(), false),
        KeyCode::End => ("End".to_owned(), "End".to_owned(), false),
        KeyCode::PageUp => ("PageUp".to_owned(), "PageUp".to_owned(), false),
        KeyCode::PageDown => ("PageDown".to_owned(), "PageDown".to_owned(), false),
        KeyCode::Insert => ("Insert".to_owned(), "Insert".to_owned(), false),
        KeyCode::Up => ("ArrowUp".to_owned(), "ArrowUp".to_owned(), false),
        KeyCode::Down => ("ArrowDown".to_owned(), "ArrowDown".to_owned(), false),
        KeyCode::Left => ("ArrowLeft".to_owned(), "ArrowLeft".to_owned(), false),
        KeyCode::Right => ("ArrowRight".to_owned(), "ArrowRight".to_owned(), false),
        KeyCode::F(n) => (format!("F{n}"), format!("F{n}"), false),
        _ => return None,
    })
}

/// One keypress → one complete batch: held modifiers down, the key down
/// and up, the modifiers back up in reverse — the remote side sees a
/// real chord, never a stray modifier left down. `Ctrl+E` is the remote
/// Escape and carries no Ctrl.
pub(super) fn key_events(key: KeyEvent) -> Option<Vec<DesktopInputEvent>> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('e') {
        return Some(vec![
            DesktopInputEvent::Key {
                code: "Escape".to_owned(),
                key: "Escape".to_owned(),
                pressed: true,
            },
            DesktopInputEvent::Key {
                code: "Escape".to_owned(),
                key: "Escape".to_owned(),
                pressed: false,
            },
        ]);
    }
    let (code, produced, shifted) = dom_key(key.code)?;
    let mut modifiers = key.modifiers;
    if shifted {
        modifiers.insert(KeyModifiers::SHIFT);
    }
    let mods = modifier_dom(modifiers);
    let mut events = Vec::with_capacity(mods.len() * 2 + 2);
    for (mod_code, mod_key) in &mods {
        events.push(DesktopInputEvent::Key {
            code: (*mod_code).to_owned(),
            key: (*mod_key).to_owned(),
            pressed: true,
        });
    }
    events.push(DesktopInputEvent::Key {
        code: code.clone(),
        key: produced.clone(),
        pressed: true,
    });
    events.push(DesktopInputEvent::Key {
        code,
        key: produced,
        pressed: false,
    });
    for (mod_code, mod_key) in mods.iter().rev() {
        events.push(DesktopInputEvent::Key {
            code: (*mod_code).to_owned(),
            key: (*mod_key).to_owned(),
            pressed: false,
        });
    }
    Some(events)
}

/// A paste → a whole key batch or a refusal: CRLF normalized to one
/// Enter per line, every character mapped before any is queued — one
/// unmappable character refuses the paste whole.
pub(super) fn paste_events(text: &str) -> Result<Vec<DesktopInputEvent>, &'static str> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.chars().count() > PASTE_MAX {
        return Err("the paste is too long to type");
    }
    let mut events = Vec::new();
    for ch in normalized.chars() {
        let dom = match ch {
            '\n' => Some(("Enter".to_owned(), "Enter".to_owned(), false)),
            '\t' => Some(("Tab".to_owned(), "Tab".to_owned(), false)),
            ch => char_dom(ch),
        };
        let Some((code, key, shift)) = dom else {
            return Err("the paste holds a character the screen cannot type");
        };
        if shift {
            events.push(DesktopInputEvent::Key {
                code: "ShiftLeft".to_owned(),
                key: "Shift".to_owned(),
                pressed: true,
            });
        }
        events.push(DesktopInputEvent::Key {
            code: code.clone(),
            key: key.clone(),
            pressed: true,
        });
        events.push(DesktopInputEvent::Key {
            code,
            key,
            pressed: false,
        });
        if shift {
            events.push(DesktopInputEvent::Key {
                code: "ShiftLeft".to_owned(),
                key: "Shift".to_owned(),
                pressed: false,
            });
        }
    }
    Ok(events)
}

/// Terminal button → the wire's button — the terminal only names the
/// three the wire already has.
pub(super) const fn remote_button(button: MouseButton) -> DesktopButton {
    match button {
        MouseButton::Left => DesktopButton::Left,
        MouseButton::Middle => DesktopButton::Middle,
        MouseButton::Right => DesktopButton::Right,
    }
}

/// A terminal cell coordinate inside `rect` → remote display pixels,
/// through the same fit `draw` used.
pub(super) fn map_cursor(
    rect: Rect,
    remote_w: u32,
    remote_h: u32,
    cx: u16,
    cy: u16,
) -> Option<(u16, u16)> {
    if !rect.contains(Position { x: cx, y: cy }) || rect.width == 0 || rect.height == 0 {
        return None;
    }
    let (w, h) = (remote_w.max(1), remote_h.max(1));
    let x = (u32::from(cx - rect.x) * w) / u32::from(rect.width);
    let y = (u32::from(cy - rect.y) * h) / u32::from(rect.height);
    Some((
        u16::try_from(x.min(w - 1)).ok()?,
        u16::try_from(y.min(h - 1)).ok()?,
    ))
}

/// Paints the screen full-area: the remote picture as top/bottom half
/// blocks letterboxed into the cell grid, the status line under it.
pub fn draw(frame: &mut Frame<'_>, root: Rect, screen: &Screen) {
    frame.render_widget(Clear, root);
    let title = format!(" /screen — {} ", screen.session);
    let status = screen.status();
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
        screen.view.set(None);
        return;
    }
    let Some(picture) = screen.picture.as_deref() else {
        return;
    };
    let view = paint_picture(frame, inner, picture.width, picture.height, |x, y| {
        rgb(picture, x, y)
    });
    screen.set_view(view, picture.width, picture.height);
}

/// Letterboxes a remote picture into `inner`: each cell is one remote
/// column wide and two remote rows high — the `▀` glyph paints both
/// halves of the same column, `rgb` answering a remote pixel's color.
/// Returns the view rect it painted into, so a caller can map terminal
/// coordinates back through the same fit.
pub(super) fn paint_picture(
    frame: &mut Frame<'_>,
    inner: Rect,
    remote_w: u32,
    remote_h: u32,
    rgb: impl Fn(u32, u32) -> Color,
) -> Rect {
    let (remote_w, remote_h) = (remote_w.max(1), remote_h.max(1));
    let (cell_w, cell_h) = (
        u32::from(inner.width.max(1)),
        u32::from(inner.height.max(1)),
    );
    // Compare remote_w/remote_h against cell_w/(2*cell_h) without floats:
    // remote_w * 2*cell_h > cell_w * remote_h means the remote is wider.
    let (cols, rows2) = if remote_w * 2 * cell_h > cell_w * remote_h {
        // Width pins — height letterboxes.
        (
            cell_w,
            (cell_w * remote_h / remote_w / 2).min(cell_h).max(1),
        )
    } else {
        // Height pins — width letterboxes.
        (
            (remote_w * 2 * cell_h / remote_h).min(cell_w).max(1),
            cell_h,
        )
    };
    if cols == 0 || rows2 == 0 {
        return Rect::default();
    }
    let view = Rect::new(
        inner.x + (inner.width - u16::try_from(cols).unwrap_or(inner.width)) / 2,
        inner.y + (inner.height - u16::try_from(rows2).unwrap_or(inner.height)) / 2,
        u16::try_from(cols).expect("columns fit a cell width"),
        u16::try_from(rows2).expect("rows fit a cell height"),
    );
    for row in 0..view.height {
        for col in 0..view.width {
            let rx = (u32::from(col) * remote_w) / cols;
            let ry_top = (u32::from(row) * 2 * remote_h) / (rows2 * 2);
            let ry_bottom = ((u32::from(row) * 2 + 1) * remote_h) / (rows2 * 2);
            let cell = frame.buffer_mut().cell_mut((view.x + col, view.y + row));
            if let Some(cell) = cell {
                cell.set_symbol("▀");
                cell.set_fg(rgb(rx, ry_top.min(remote_h - 1)));
                cell.set_bg(rgb(rx, ry_bottom.min(remote_h - 1)));
            }
        }
    }
    view
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    use std::cell::Cell;
    use std::sync::Arc;

    use super::{Screen, StreamId, answer_of, char_dom, key_events, map_cursor, paste_events};
    use crate::Failure;
    use crate::client::Api;
    use flyco_core::{ClientEvent, SessionId, wire::DesktopInputEvent};
    use tokio::sync::watch;

    fn api() -> Api {
        // Nothing ever connects to it in these tests — the disabled
        // screen opens no feed and its POSTs never spawn.
        Api::new("http://127.0.0.1:1".parse().expect("a url"), None)
    }

    fn screen(enabled: bool) -> Screen {
        Screen::new(SessionId::generate(), enabled, api())
    }

    fn failure(status: u16, body: &str) -> Failure {
        let mut failure = Failure::problem(crate::Exit::Problem, body.to_owned());
        failure.status = Some(status);
        failure
    }

    #[test]
    fn answers_are_judged_by_status_not_text() {
        // A deceptive body — the status alone decides.
        assert!(matches!(
            answer_of(&failure(409, "watcher gone forever")),
            super::Answer::NotDriving
        ));
        assert!(matches!(
            answer_of(&failure(410, "input not held")),
            super::Answer::WatcherGone
        ));
        assert!(matches!(
            answer_of(&failure(429, "watcher gone")),
            super::Answer::Wait(None)
        ));
        assert!(matches!(
            answer_of(&failure(500, "watcher gone")),
            super::Answer::Refused
        ));
    }

    #[test]
    fn the_terminal_speaks_dom_codes() {
        assert_eq!(
            char_dom('w'),
            Some(("KeyW".to_owned(), "w".to_owned(), false))
        );
        assert_eq!(
            char_dom('W'),
            Some(("KeyW".to_owned(), "W".to_owned(), true))
        );
        assert_eq!(
            char_dom('!'),
            Some(("Digit1".to_owned(), "!".to_owned(), true))
        );
        assert_eq!(
            char_dom('-'),
            Some(("Minus".to_owned(), "-".to_owned(), false))
        );
        assert_eq!(
            char_dom('~'),
            Some(("Backquote".to_owned(), "~".to_owned(), true))
        );
        assert_eq!(char_dom('\u{4e2d}'), None);
    }

    #[test]
    fn ctrl_e_is_the_remote_escape_with_no_ctrl() {
        let events =
            key_events(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL)).expect("a batch");
        assert_eq!(
            events,
            vec![
                DesktopInputEvent::Key {
                    code: "Escape".to_owned(),
                    key: "Escape".to_owned(),
                    pressed: true
                },
                DesktopInputEvent::Key {
                    code: "Escape".to_owned(),
                    key: "Escape".to_owned(),
                    pressed: false
                },
            ]
        );
        assert!(events.iter().all(|event| !matches!(
            event,
            DesktopInputEvent::Key { code, .. } if code.contains("Control")
        )));
    }

    #[tokio::test]
    async fn a_keypress_is_one_modifier_wrapped_batch() {
        let mut screen = screen(false);
        screen.drive = Some(super::Drive {
            watcher: 7,
            lease: super::Acquired {
                api: api(),
                session: SessionId::generate(),
                watcher: 7,
                released: Cell::new(true),
            },
        });
        screen.remote_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            screen.pending,
            vec![
                DesktopInputEvent::Key {
                    code: "ControlLeft".to_owned(),
                    key: "Control".to_owned(),
                    pressed: true
                },
                DesktopInputEvent::Key {
                    code: "KeyC".to_owned(),
                    key: "c".to_owned(),
                    pressed: true
                },
                DesktopInputEvent::Key {
                    code: "KeyC".to_owned(),
                    key: "c".to_owned(),
                    pressed: false
                },
                DesktopInputEvent::Key {
                    code: "ControlLeft".to_owned(),
                    key: "Control".to_owned(),
                    pressed: false
                },
            ]
        );
    }

    #[tokio::test]
    async fn input_without_a_drive_goes_nowhere() {
        let mut screen = screen(false);
        screen.remote_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        screen.paste("typed");
        assert_eq!(screen.pending, []);
        assert!(screen.flush_at.is_none());
    }

    #[test]
    fn a_paste_types_shifted_characters_as_the_shifted_key() {
        let events = paste_events("A!").expect("a batch");
        // A: shift down, KeyA down/up, shift up — then Digit1 the same way.
        let codes: Vec<&str> = events
            .iter()
            .map(|event| match event {
                DesktopInputEvent::Key { code, .. } => code.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            codes,
            [
                "ShiftLeft",
                "KeyA",
                "KeyA",
                "ShiftLeft",
                "ShiftLeft",
                "Digit1",
                "Digit1",
                "ShiftLeft"
            ]
        );
        let produced: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                DesktopInputEvent::Key { key, .. } if key.len() == 1 => Some(key.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(produced, ["A", "A", "!", "!"]);
    }

    #[test]
    fn a_paste_with_an_unmappable_character_is_refused_whole() {
        assert!(paste_events("type \u{4e2d} text").is_err());
        assert!(paste_events(&"x".repeat(513)).is_err());
        // CRLF collapses to one Enter.
        assert_eq!(paste_events("a\r\nb").expect("a batch").len(), 6);
    }

    #[tokio::test]
    async fn a_paste_past_the_bound_is_a_refusal_not_a_typing() {
        let mut screen = screen(false);
        screen.drive = Some(super::Drive {
            watcher: 7,
            lease: super::Acquired {
                api: api(),
                session: SessionId::generate(),
                watcher: 7,
                released: Cell::new(true),
            },
        });
        screen.paste(&"x".repeat(513));
        assert_eq!(screen.pending, []);
        assert!(screen.notice.is_some());
    }

    #[tokio::test]
    async fn a_move_collapses_an_unflushed_move_and_the_timer_is_armed_once() {
        let mut screen = screen(false);
        screen.drive = Some(super::Drive {
            watcher: 7,
            lease: super::Acquired {
                api: api(),
                session: SessionId::generate(),
                watcher: 7,
                released: Cell::new(true),
            },
        });
        screen.push_input(vec![DesktopInputEvent::Move { x: 1, y: 2 }]);
        let armed = screen.flush_at;
        screen.push_input(vec![DesktopInputEvent::Move { x: 3, y: 4 }]);
        assert_eq!(screen.pending.len(), 1);
        assert!(matches!(
            screen.pending[0],
            DesktopInputEvent::Move { x: 3, y: 4 }
        ));
        assert_eq!(screen.flush_at, armed);
    }

    #[tokio::test]
    async fn a_frame_from_an_old_epoch_never_paints() {
        let mut screen = screen(true);
        let id = StreamId {
            run: screen.run,
            generation: 1,
        };
        screen.expected = Some(id);
        // The watch lane delivers a frame tagged to the current epoch.
        let (w, h) = (4_usize, 4_usize);
        let picture = |w, h| {
            Arc::new(super::Picture {
                width: u32::try_from(w).expect("a width"),
                height: u32::try_from(h).expect("a height"),
                pixels: vec![76_u8; w * h + (w / 2 * h / 2) * 2],
            })
        };
        // Plant a frame under the current epoch — it paints. (frames is
        // the receiver half; the test writes through a sender it makes,
        // tagged the same way.)
        let (tx, mut rx) = watch::channel(None);
        std::mem::swap(&mut screen.frames, &mut rx);
        let _ = tx.send(Some((id, picture(w, h))));
        screen.adopt_latest_frame();
        assert!(screen.picture.is_some());
        // A resync moves the epoch — a frame tagged to the old one is
        // dropped, not painted.
        screen.apply(super::Update::Resync {
            id: StreamId {
                run: screen.run,
                generation: 2,
            },
        });
        assert!(screen.picture.is_none());
        let stale = StreamId {
            run: screen.run,
            generation: 1,
        };
        let _ = tx.send(Some((stale, picture(w, h))));
        screen.adopt_latest_frame();
        assert!(screen.picture.is_none());
        // A stale hello/reconnect/dead on an old run lands nowhere.
        screen.apply(super::Update::Dead {
            run: screen.run + 99,
            reason: "old",
        });
        assert!(screen.dead.is_none());
        std::mem::swap(&mut screen.frames, &mut rx);
    }

    #[test]
    fn the_mouse_maps_through_the_paint_rect() {
        let rect = Rect::new(10, 5, 40, 10);
        assert_eq!(map_cursor(rect, 400, 200, 30, 10), Some((200, 100)));
        assert_eq!(map_cursor(rect, 400, 200, 5, 10), None);
        assert_eq!(map_cursor(rect, 400, 200, 50, 10), None);
        assert_eq!(map_cursor(rect, 400, 200, 49, 14), Some((390, 180)));
    }

    #[tokio::test]
    async fn a_disable_or_machine_loss_clears_the_frame_and_geometry() {
        let mut screen = screen(true);
        screen.expected = Some(StreamId {
            run: screen.run,
            generation: 1,
        });
        screen.picture = Some(Arc::new(super::Picture {
            width: 4,
            height: 4,
            pixels: vec![0_u8; 24],
        }));
        screen.view.set(Some((Rect::new(0, 0, 10, 5), 4, 4)));
        screen.cursor.set(Some((2, 2)));
        screen.on_event(&ClientEvent::ComputerUseChanged { enabled: false });
        assert!(screen.picture.is_none());
        assert!(screen.view.get().is_none());
        assert!(screen.cursor.get().is_none());
        assert!(screen.expected.is_none());
        assert!(screen.watcher.is_none());
    }

    #[tokio::test]
    async fn the_arm_text_asks_y_or_n_on_the_screen() {
        let mut screen = screen(false);
        screen.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let status = screen.status();
        assert!(
            status.contains("y enables") && status.contains("n cancels"),
            "{status}"
        );
        screen.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(screen.status(), "disabled — E enables the screen");
    }

    #[tokio::test]
    async fn an_solid_frame_paints_colored_cells() {
        let mut screen = screen(false);
        // NV12 for saturated red: Y 76 (BT.601 full), U 85, V 255.
        let (width, height) = (4_usize, 4_usize);
        let mut pixels = vec![76_u8; width * height];
        for _ in 0..(width / 2 * height / 2) {
            pixels.push(85);
            pixels.push(255);
        }
        let picture = Arc::new(super::Picture {
            width: u32::try_from(width).expect("a width"),
            height: u32::try_from(height).expect("a height"),
            pixels,
        });
        screen.picture = Some(picture);

        let backend = TestBackend::new(12, 8);
        let mut terminal = Terminal::new(backend).expect("a terminal");
        terminal
            .draw(|frame| super::draw(frame, Rect::new(0, 0, 12, 8), &screen))
            .expect("it draws");
        let cell = terminal.backend().buffer().cell((4, 3)).expect("a cell");
        assert_eq!(cell.symbol(), "▀");
        // fg is the top half — saturated red.
        let ratatui::style::Color::Rgb(red, green, blue) = cell.fg else {
            panic!("the cell paints RGB: {cell:?}");
        };
        assert!(red > 180 && green < 90 && blue < 90, "{red} {green} {blue}");
    }

    /// One gray 64×64 AV1 keyframe, encoded by the same rav1e the daemon
    /// ships — the packet a `chunk` event would carry, no fixture file.
    fn gray_keyframe() -> Vec<u8> {
        let mut cfg = rav1e::prelude::EncoderConfig::with_speed_preset(10);
        cfg.width = 64;
        cfg.height = 64;
        cfg.low_latency = true;
        let mut ctx: rav1e::prelude::Context<u8> = rav1e::prelude::Config::new()
            .with_encoder_config(cfg)
            .new_context()
            .expect("encoder");
        for _ in 0..32 {
            let mut frame = ctx.new_frame();
            for (plane, value) in frame.planes.iter_mut().zip([192_u8, 128, 128]) {
                for row in plane.rows_iter_mut() {
                    row.fill(value);
                }
            }
            ctx.send_frame(frame).expect("frame");
            if let Ok(packet) = ctx.receive_packet() {
                assert_eq!(packet.frame_type, rav1e::prelude::FrameType::KEY);
                return packet.data;
            }
        }
        panic!("missing keyframe");
    }

    /// A real keyframe round-trips the whole wire — worker decode, watch
    /// lane, `next`, painted cell — and a resync's epoch gate holds a
    /// pre-key delta without ever painting it.
    #[tokio::test]
    async fn screen_keyframe_reaches_the_event_loop_and_paints() {
        let packet = gray_keyframe();
        let mut screen = screen(false);
        screen.enabled = true;
        for generation in 1..=2_u64 {
            let id = StreamId {
                run: screen.run,
                generation,
            };
            if generation == 1 {
                screen.apply(super::Update::Hello {
                    id,
                    watcher: 7,
                    takeover: false,
                });
            } else {
                screen.apply(super::Update::Resync { id });
            }
            screen
                .work
                .send(super::Work::Reset(id))
                .await
                .expect("the worker is listening");
            // A packet marked as a delta can never paint — the worker
            // holds it until a keyframe opens the chain.
            screen
                .work
                .send(super::Work::Packet {
                    id,
                    keyframe: false,
                    bytes: packet.clone(),
                })
                .await
                .expect("packet lane open");
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), screen.next())
                    .await
                    .is_err(),
                "a pre-key delta never paints"
            );
            screen
                .work
                .send(super::Work::Packet {
                    id,
                    keyframe: true,
                    bytes: packet.clone(),
                })
                .await
                .expect("packet lane open");
            tokio::time::timeout(std::time::Duration::from_secs(5), screen.next())
                .await
                .expect("the worker delivered the frame");
            let picture = screen.picture.as_ref().expect("a painted picture");
            assert_eq!((picture.width, picture.height), (64, 64));
            assert!(screen.worker_alive && screen.dead.is_none());
        }
        // The picture actually paints: the middle cell is the gray the
        // frame encoded.
        let mut term = Terminal::new(TestBackend::new(16, 10)).expect("terminal");
        term.draw(|frame| super::draw(frame, frame.area(), &screen))
            .expect("draw");
        let cell = term.backend().buffer().cell((8, 5)).expect("center");
        assert_eq!(cell.symbol(), "\u{2580}");
        assert!(matches!(
            cell.fg,
            ratatui::style::Color::Rgb(170..=210, 170..=210, 170..=210)
        ));
    }

    #[test]
    fn a_shifted_punctuation_keypress_wraps_shift() {
        let events =
            key_events(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)).expect("a batch");
        let codes: Vec<&str> = events
            .iter()
            .map(|event| match event {
                DesktopInputEvent::Key { code, .. } => code.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(codes, ["ShiftLeft", "Digit1", "Digit1", "ShiftLeft"]);
    }

    #[test]
    fn paste_rejects_cjk_scripts_whole() {
        assert!(paste_events("中").is_err());
        assert!(paste_events("日").is_err());
        assert!(paste_events("한").is_err());
    }

    #[tokio::test]
    async fn a_stale_hello_from_a_dead_run_is_dropped() {
        let mut screen = screen(true);
        // The run a disabled feed was on — every update still carrying
        // it dies.
        let old_run = screen.run;
        screen.on_event(&ClientEvent::ComputerUseChanged { enabled: false });
        let old = StreamId {
            run: old_run,
            generation: 1,
        };
        screen.apply(super::Update::Hello {
            id: old,
            watcher: 9,
            takeover: false,
        });
        assert!(screen.watcher.is_none());
        assert!(screen.expected.is_none());
        assert!(!screen.enabled);
    }

    #[tokio::test]
    async fn a_stale_acquire_after_the_lease_ends_cannot_rearm() {
        let mut screen = screen(true);
        let id = StreamId {
            run: screen.run,
            generation: 1,
        };
        screen.apply(super::Update::Hello {
            id,
            watcher: 7,
            takeover: false,
        });
        // A takeover op is in flight; the stream says nobody drives.
        let op = screen.next_op;
        screen.op = Some(op);
        screen.releasing = false;
        screen.on_event(&ClientEvent::DesktopTakeover { active: false });
        // The stale acquire answers — the adopt needs the watcher AND the
        // epoch, and the op no longer owns anything to set.
        screen.apply(super::Update::TakeoverAnswered {
            op,
            watcher: 7,
            ok: Ok(Some(super::Acquired {
                api: api(),
                session: screen.session(),
                watcher: 7,
                released: std::cell::Cell::new(true),
            })),
        });
        assert_eq!(screen.drive_watcher(), None);
    }
}
