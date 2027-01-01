//! The session's private May-browser relay (issue #462).
//!
//! A `BrowserRelay` is one room's `MayBrowser` command stream bound to
//! the session daemon's typed API: the room serializes `Sync` and
//! `Action`, this lane serializes the calls that answer them, and the
//! `state`/`picture` reports travel back over the control plane's
//! existing attachment — never a second listener, never a websocket the
//! browser's own viewer could stumble into.
//!
//! Everything is private to this session: the daemon route only answers
//! the supervising process's peer credential, the relay only speaks to
//! the session daemon's own socket, and a base64 frame is carried —
//! never logged, never stored, never returned in an error.

use std::sync::Arc;
use std::time::Duration;

use flyco_core::WorkdirRequestId;
use flyco_core::may::{
    BROWSER_INPUT_EVENTS_MAX, BROWSER_JPEG_BYTES_MAX, BrowserAction, BrowserCommand, BrowserPhase,
    BrowserReport,
};
use flyco_core::wire::DesktopInputEvent;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use super::MayActions;
use super::client::MayClient;

/// The relay's command lane: a room burst bigger than this means the
/// lane is already wedged — fail closed rather than let a queue grow.
const COMMANDS_MAX: usize = 32;
/// Lifecycle reports the pump may lag on before the lane is wedged.
const REPORTS_MAX: usize = 32;
/// Lane-internal events (a dead feed): bounded — a full one only ever
/// means the lane is already dead.
const EVENTS_MAX: usize = 8;
/// The longest a single daemon call may take — Chrome's first
/// provisioning under it, ordinary calls far under it.
const OPERATION_BUDGET: Duration = Duration::from_secs(120);
/// `shutdown` gives the worker this long to hand its takeover back and
/// close its feed before the task is aborted outright.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);
/// A `Take` fits inside the shutdown bound — the daemon's takeover call
/// plus the status verify, never longer.
const TAKE_BUDGET: Duration = Duration::from_secs(15);
/// The longest base64 payload a picture event may carry before the
/// frame is dropped rather than allocated into a report.
const JPEG_BASE64_MAX: usize = BROWSER_JPEG_BYTES_MAX.div_ceil(3) * 4;
/// The held-key map never grows past this — a wedged viewer cannot
/// fill it by pressing forever.
const HELD_KEYS_MAX: usize = 32;
/// Modifier bits in the `DataChannel` wire format: Alt=1, Ctrl=2,
/// Meta=4, Shift=8.
const MOD_ALT: i32 = 1;
const MOD_CTRL: i32 = 2;
const MOD_META: i32 = 4;
const MOD_SHIFT: i32 = 8;

/// One lane per attachment: commands in through [`Self::submit`],
/// reports out through [`Self::next`].
///
/// `cancel` is shutdown's own channel — never the order queue, so a full
/// lane or a dropped order can still end the worker.
pub struct BrowserRelay {
    orders: mpsc::Sender<BrowserCommand>,
    /// The newest lifecycle revision `submit` has seen — the lane's
    /// authoritative word on which in-drive commands are still alive,
    /// read wherever a mutation can outlast its epoch.
    latest: watch::Sender<Option<WorkdirRequestId>>,
    reports: mpsc::Receiver<BrowserReport>,
    frames: watch::Receiver<Option<Frame>>,
    cancel: watch::Sender<bool>,
    worker: tokio::task::JoinHandle<()>,
    /// A report `submit` minted when the lane refused a command —
    /// overtake everything queued on `next`.
    fault: Option<BrowserReport>,
    /// Once `next` observes the worker is gone the lane is over.
    open: bool,
}

/// A picture on its way to the room — the revision it was taken under.
type Frame = (WorkdirRequestId, Arc<str>);

/// What the feed task reports back to the lane that owns it.
enum LaneEvent {
    /// The `/api/browser/flyco-watch` stream opened under `revision`
    /// ended or failed — a death pinned to its edge so a feed a newer
    /// revision already replaced cannot fail the lane twice.
    FeedEnded { revision: WorkdirRequestId },
}

/// The whole local view of the managed browser.
struct Lane {
    actions: MayActions,
    orders: mpsc::Receiver<BrowserCommand>,
    cancel: watch::Receiver<bool>,
    reports: mpsc::Sender<BrowserReport>,
    frames: watch::Sender<Option<Frame>>,
    /// The feed's own report lane — a dead feed is a lane event, so the
    /// takeover hand-back runs on the lane that owns it.
    events: mpsc::Receiver<LaneEvent>,
    event_out: mpsc::Sender<LaneEvent>,
    /// The newest lifecycle revision — a command under any other epoch
    /// is dead wherever it is found, queued or mid-await.
    latest: watch::Receiver<Option<WorkdirRequestId>>,
    /// The revision the latest accepted edge carried — a feed is pinned
    /// to it, and a dead feed is reported under it.
    revision: WorkdirRequestId,
    /// Whether we hold the takeover (`takeoverSessionId` == session).
    driving: bool,
    /// Whether a `/api/browser/flyco-watch` feed is open.
    feed: Option<tokio::task::JoinHandle<()>>,
    /// Keys currently held — `code` to the `key` they were pressed
    /// with, so a release names the same key — released before any
    /// takeover hand-back.
    held: std::collections::BTreeMap<String, String>,
    /// Pointer buttons currently held — each at the coordinates it was
    /// last moved to, so its release lands where the pointer is.
    held_buttons: std::collections::BTreeMap<&'static str, (u16, u16)>,
    /// The modifier bitset the held keys imply.
    modifiers: i32,
    /// Ports no tunnel or navigation may ever point at — the daemon's
    /// own listener, the browser's CDP port, the model gateway.
    reserved_ports: std::collections::BTreeSet<u16>,
}

impl Drop for Lane {
    fn drop(&mut self) {
        // A lane torn down mid-await — a cancelled apply, an aborted
        // worker — must not leave a detached feed streaming into a
        // watch channel nobody reads.
        if let Some(feed) = self.feed.take() {
            feed.abort();
        }
    }
}

// ── daemon wire shapes ─────────────────────────────────────────────────

/// `GET /api/browser/status` — only what the relay reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    enabled: bool,
    running: bool,
    /// The browser's CDP endpoint — parsed for its port alone so no
    /// tunnel or navigation may be pointed back at it; never logged.
    #[serde(default)]
    cdp_endpoint: Option<String>,
    owner_session_id: Option<String>,
    takeover_session_id: Option<String>,
}

/// `{sessionId}` — the body every session-scoped call shares.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionBody<'a> {
    session_id: &'a str,
}

/// `{sessionId, events}` for `/api/browser/flyco-input`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InputBody<'a> {
    session_id: &'a str,
    events: Vec<String>,
}

/// `{ok, sessionId}` — takeover and input calls share the ack shape.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionAck {
    ok: bool,
    session_id: String,
}

/// `{ok}` for `/api/browser/viewport`.
#[derive(Deserialize)]
struct OkAnswer {
    ok: bool,
}

/// `{width, height, deviceScaleFactor}` for `/api/browser/viewport`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ViewportBody {
    width: u32,
    height: u32,
    device_scale_factor: u32,
}

/// `{}` for `/api/daemon/local-listener` — an empty body.
#[derive(Serialize)]
struct Empty {}

/// `{port}` — the local listener's answer.
#[derive(Deserialize)]
struct ListenerAnswer {
    port: u16,
}

/// `{session_id, url}` for `/api/tunnels` — the daemon's tunnel types
/// carry no `rename_all`.
#[derive(Serialize)]
struct TunnelBody<'a> {
    session_id: &'a str,
    url: String,
}

/// `{id, url, path, local_url}` — the tunnel's answer, `snake_case` like
/// the request.
#[derive(Deserialize)]
struct TunnelAnswer {
    id: String,
    url: String,
    path: String,
    local_url: String,
}

/// The managed browser's serialized `DataChannel` messages.
///
/// `type` is `mouse`/`keyboard`/`navigate`; the fields are the peer
/// viewer's shape, mirrored: a `mouseMoved` carries `x`/`y`, a wheel
/// carries `deltaX`/`deltaY`, a `keyDown` carries `key`/`code`/`text`.
#[derive(Serialize)]
#[serde(tag = "type")]
enum InputEvent {
    #[serde(rename = "mouse", rename_all = "camelCase")]
    Mouse {
        #[serde(rename = "eventType")]
        event_type: &'static str,
        x: i32,
        y: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        button: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        click_count: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        delta_x: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        delta_y: Option<i32>,
        modifiers: i32,
    },
    #[serde(rename = "keyboard", rename_all = "camelCase")]
    Keyboard {
        #[serde(rename = "eventType")]
        event_type: &'static str,
        key: String,
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        modifiers: i32,
    },
    #[serde(rename = "navigate")]
    Navigate { url: String },
}

impl BrowserRelay {
    /// Spawns the command worker for this attachment's room traffic.
    ///
    /// The `actions` clone binds the lane to this open's session and
    /// budget gate; the worker lives until [`Self::shutdown`] or the
    /// attachment drops the relay.
    pub(crate) fn launch(actions: MayActions) -> Self {
        let (orders_tx, orders) = mpsc::channel(COMMANDS_MAX);
        let (reports, reports_rx) = mpsc::channel(REPORTS_MAX);
        let (frames, frames_rx) = watch::channel(None::<Frame>);
        let (cancel, cancel_rx) = watch::channel(false);
        let (latest, latest_rx) = watch::channel(None::<WorkdirRequestId>);
        let (event_out, events) = mpsc::channel(EVENTS_MAX);
        let reserved_ports: std::collections::BTreeSet<u16> =
            actions.gateway_port().into_iter().collect();
        let lane = Lane {
            actions,
            orders,
            cancel: cancel_rx,
            reports,
            frames,
            events,
            event_out,
            latest: latest_rx,
            revision: WorkdirRequestId::generate(),
            driving: false,
            feed: None,
            held: std::collections::BTreeMap::new(),
            held_buttons: std::collections::BTreeMap::new(),
            modifiers: 0,
            reserved_ports,
        };
        Self {
            orders: orders_tx,
            latest,
            reports: reports_rx,
            frames: frames_rx,
            cancel,
            worker: tokio::spawn(lane.run()),
            fault: None,
            open: true,
        }
    }

    /// Hands the room's command to the worker — never blocking.
    ///
    /// A full lane is a wedged lane: `submit` fails closed — the worker
    /// is cancelled outright, the caller sees the command dropped, and
    /// the next [`Self::next`] tells the room the browser failed, so a
    /// stuck browser cannot hold a queue of instructions it will never
    /// run.
    pub(crate) fn submit(&mut self, command: BrowserCommand) {
        if self.fault.is_some() {
            return;
        }
        let revision = command_revision(&command);
        // A lifecycle edge is authoritative the moment it arrives — the
        // lane reads `latest`, never the queue's order, to decide which
        // in-drive commands are still alive.
        if is_lifecycle(&command) {
            self.latest.send_replace(Some(revision));
        }
        if self.orders.try_send(command).is_err() {
            tracing::warn!("the browser relay lane is full; failing the drive closed");
            self.cancel.send_replace(true);
            self.fault = Some(BrowserReport::State {
                revision,
                phase: BrowserPhase::Failed,
            });
        }
    }

    /// The next report the room is owed — lifecycle first, then the
    /// newest frame. `None` once the worker is gone for good.
    pub(crate) async fn next(&mut self) -> Option<BrowserReport> {
        if !self.open {
            return None;
        }
        if let Some(fault) = self.fault.take() {
            return Some(fault);
        }
        loop {
            tokio::select! {
                biased;
                report = self.reports.recv() => {
                    let Some(report) = report else {
                        self.open = false;
                        return None;
                    };
                    return Some(report);
                }
                changed = self.frames.changed() => {
                    if changed.is_err() {
                        // The worker went away; drain what is left in
                        // the lifecycle channel before going quiet.
                        let Some(report) = self.reports.recv().await else {
                            self.open = false;
                            return None;
                        };
                        return Some(report);
                    }
                    let latest = self.frames.borrow_and_update().clone();
                    if let Some((revision, jpeg)) = latest {
                        return Some(BrowserReport::Picture {
                            revision,
                            jpeg: jpeg.to_string(),
                        });
                    }
                }
            }
        }
    }

    /// Ends the lane inside [`SHUTDOWN_BUDGET`]: `cancel` is the
    /// worker's own signal — never an order the queue could lose — so a
    /// full lane shuts down as surely as an idle one. The worker closes
    /// its feed, hands back a takeover only it holds, and exits; a
    /// worker that outlives the bound is aborted — `shutdown` never
    /// drains the order queue: the room this attach answered is being
    /// re-created, and a new book syncs what it needs.
    pub(crate) async fn shutdown(mut self) {
        self.cancel.send_replace(true);
        match tokio::time::timeout(SHUTDOWN_BUDGET, &mut self.worker).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "the browser relay worker panicked on shutdown");
            }
            Err(_) => {
                tracing::warn!("the browser relay shutdown outlasted its bound; aborting");
                self.worker.abort();
            }
        }
    }
}

impl Drop for BrowserRelay {
    fn drop(&mut self) {
        // A relay dropped without `shutdown` must not leave the worker —
        // and through it a feed — running detached.
        self.cancel.send_replace(true);
        self.worker.abort();
    }
}

/// The revision a command names — `Sync` and `Action` carry it alike.
const fn command_revision(command: &BrowserCommand) -> WorkdirRequestId {
    match command {
        BrowserCommand::Sync { revision, .. } | BrowserCommand::Action { revision, .. } => {
            *revision
        }
    }
}

/// Whether the command changes browser state rather than driving it —
/// a lifecycle edge retires every in-drive command queued before it.
const fn is_lifecycle(command: &BrowserCommand) -> bool {
    match command {
        BrowserCommand::Sync { .. } => true,
        BrowserCommand::Action { action, .. } => matches!(
            action,
            BrowserAction::Start
                | BrowserAction::Stop
                | BrowserAction::Take
                | BrowserAction::Release
        ),
    }
}

/// `true` while `cancel` is quiet — the check at each loop head so a
/// shutdown lands between commands, and inside `apply` so it cannot be
/// spent on a cancelled lane.
fn cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow()
}

impl Lane {
    /// The one loop: orders run one at a time so May sees the order the
    /// room wrote. `cancel` outranks queue position — checked between
    /// commands, never against one: a started mutation completes before
    /// shutdown reads the daemon's status for it.
    async fn run(mut self) {
        let mut cancel = self.cancel.clone();
        loop {
            if cancelled(&cancel) {
                break;
            }
            let command = tokio::select! {
                biased;
                _ = cancel.changed() => break,
                event = self.events.recv() => match event {
                    Some(LaneEvent::FeedEnded { revision }) => {
                        if revision == self.revision && self.feed.is_some() {
                            self.on_feed_ended().await;
                        }
                        continue;
                    }
                    None => continue,
                },
                order = self.orders.recv() => match order {
                    Some(command) => command,
                    None => break,
                },
            };
            // An in-drive command is alive only under the latest
            // lifecycle's epoch — `latest` moved the moment that edge
            // was submitted, so a stale order dies queued, not mid-call.
            if !is_lifecycle(&command) && !self.current(command_revision(&command)) {
                continue;
            }
            self.apply(command).await;
        }
        self.release().await;
    }

    /// Whether `revision` is the current epoch — the test every
    /// in-drive step runs before touching the daemon.
    fn current(&self, revision: WorkdirRequestId) -> bool {
        *self.latest.borrow() == Some(revision)
    }

    /// One room command — a terminal failure reports `Failed` and
    /// leaves the room to recover.
    async fn apply(&mut self, command: BrowserCommand) {
        match command {
            BrowserCommand::Sync {
                revision,
                watching,
                driving,
            } => {
                self.sync(revision, watching, driving).await;
            }
            BrowserCommand::Action { revision, action } => match action {
                BrowserAction::Start => self.start(revision).await,
                BrowserAction::Stop => self.stop(revision).await,
                BrowserAction::Take => {
                    // A takeover must fit inside shutdown's bound — a
                    // started mutation is never cancelled mid-call (the
                    // status read after it must see its answer), so it
                    // carries its own deadline.
                    if tokio::time::timeout(TAKE_BUDGET, self.take(revision))
                        .await
                        .is_err()
                    {
                        self.fail(revision).await;
                    }
                }
                BrowserAction::Release => self.release_watch(revision).await,
                BrowserAction::Input { events } => self.input(revision, events).await,
                BrowserAction::Navigate { url } => self.navigate(revision, &url).await,
                BrowserAction::Viewport { width, height } => {
                    self.viewport(revision, width, height).await;
                }
                BrowserAction::Tunnel { port } => self.tunnel(revision, port).await,
            },
        }
    }

    /// The daemon's picture of the browser, verified as ours to touch:
    /// a foreign owner or driver is a refusal, not a status. The CDP
    /// port it names joins the reserved set — a tunnel may never be
    /// pointed back at the browser's own control port.
    async fn status(&self) -> Result<Status, ()> {
        let status: Status = self
            .client()
            .call(
                "GET",
                "/api/browser/status",
                None,
                OPERATION_BUDGET,
                "browser status",
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the browser status call failed"
                );
            })?;
        if !status.enabled {
            tracing::warn!("the session daemon reports browser automation disabled");
            return Err(());
        }
        let session = self.actions.session();
        if status
            .owner_session_id
            .as_deref()
            .is_some_and(|owner| owner != session)
            || status
                .takeover_session_id
                .as_deref()
                .is_some_and(|driver| driver != session)
        {
            tracing::warn!("the browser belongs to another session; refusing to touch it");
            return Err(());
        }
        Ok(status)
    }

    /// The CDP port the status named, reserved from tunnels and
    /// navigations.
    fn note_cdp_port(&mut self, status: &Status) {
        if let Some(port) = status
            .cdp_endpoint
            .as_deref()
            .and_then(|endpoint| url::Url::parse(endpoint).ok())
            .and_then(|parsed| parsed.port_or_known_default())
        {
            self.reserved_ports.insert(port);
        }
    }

    const fn client(&self) -> &MayClient {
        self.actions.client()
    }

    /// The session's budget gate — every call passes it first.
    fn spendable(&self) -> bool {
        !self.actions.budget_paused()
    }

    /// `state` with the command's revision, delivered.
    async fn tell(&self, revision: WorkdirRequestId, phase: BrowserPhase) {
        let _ = self
            .reports
            .send(BrowserReport::State { revision, phase })
            .await;
    }

    /// A failure the room surfaces — fixed, never the raw error, and
    /// terminal for this lane's work: the feed closes, held keys drop
    /// (released locally — a key-up POST on the failing path would only
    /// recurse through the same failure), and a takeover this session
    /// still holds is handed back.
    async fn fail(&mut self, revision: WorkdirRequestId) {
        self.close_feed();
        self.frames.send_replace(None);
        self.driving = false;
        self.release_takeover().await;
        self.held.clear();
        self.held_buttons.clear();
        self.modifiers = 0;
        self.tell(revision, BrowserPhase::Failed).await;
    }

    /// The `Sync` edge: a first watcher asks what the browser is, a last
    /// watcher leaving puts the feed and our takeover back, and an
    /// owner-loss `driving:false` releases the drive we held.
    async fn sync(&mut self, revision: WorkdirRequestId, watching: bool, driving: bool) {
        self.revision = revision;
        if !driving && self.driving {
            // The room's owner left without a Release — hand it back,
            // and report nothing until the hand-back lands.
            self.release_held().await;
            if !self.release_takeover().await {
                self.fail(revision).await;
                return;
            }
        }
        match self.status().await {
            Ok(status) => {
                self.note_cdp_port(&status);
                // A takeover this session still owns but the lane forgot
                // — a former attach's lease after a reconnect — goes
                // back whatever the local flag says, and failing to let
                // it go is a failure, never a quiet `Watching`.
                if !self.driving
                    && status
                        .takeover_session_id
                        .as_deref()
                        .is_some_and(|driver| driver == self.actions.session())
                    && !self.release_takeover().await
                {
                    self.fail(revision).await;
                    return;
                }
                if !watching {
                    // Nobody is looking: the feed is dead weight, but
                    // the report is the browser's truth, not `Off` for
                    // a browser still running.
                    self.close_feed();
                    self.frames.send_replace(None);
                    if status.running {
                        self.tell(revision, BrowserPhase::Watching).await;
                    } else {
                        self.tell(revision, BrowserPhase::Off).await;
                    }
                    return;
                }
                if status.running {
                    self.tell(
                        revision,
                        if self.driving {
                            BrowserPhase::Driving
                        } else {
                            BrowserPhase::Watching
                        },
                    )
                    .await;
                    self.open_feed(revision).await;
                } else {
                    self.tell(revision, BrowserPhase::Off).await;
                }
            }
            Err(()) => self.fail(revision).await,
        }
    }

    /// `Start`: the daemon provisions Chrome on this call — explicit,
    /// never lazy on a watch. The status check first is what makes a
    /// foreign owner refuse before a mutation is attempted.
    async fn start(&mut self, revision: WorkdirRequestId) {
        self.revision = revision;
        if !self.spendable() {
            self.fail(revision).await;
            return;
        }
        if matches!(self.status().await, Err(())) {
            self.fail(revision).await;
            return;
        }
        match self
            .client()
            .call::<Status>(
                "POST",
                "/api/browser/start",
                Some(serde_json::to_vec(&Empty {}).unwrap_or_default().into()),
                OPERATION_BUDGET,
                "browser start",
            )
            .await
        {
            Ok(status) if status.running => {
                self.note_cdp_port(&status);
                self.tell(revision, BrowserPhase::Watching).await;
                self.open_feed(revision).await;
            }
            Ok(_) => {
                tracing::warn!("the daemon answered start but reports the browser not running");
                self.fail(revision).await;
            }
            Err(error) => {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the browser start call failed"
                );
                self.fail(revision).await;
            }
        }
    }

    /// `Stop`: the daemon stops it; our feed and takeover go with it.
    /// The answer is the browser's status — verified, not trusted.
    async fn stop(&mut self, revision: WorkdirRequestId) {
        self.revision = revision;
        if matches!(self.status().await, Err(())) {
            self.fail(revision).await;
            return;
        }
        self.close_feed();
        self.frames.send_replace(None);
        self.release_takeover().await;
        match self
            .client()
            .call::<Status>(
                "POST",
                "/api/browser/stop",
                Some(serde_json::to_vec(&Empty {}).unwrap_or_default().into()),
                OPERATION_BUDGET,
                "browser stop",
            )
            .await
        {
            Ok(status) if !status.running => self.tell(revision, BrowserPhase::Off).await,
            Ok(_) => {
                tracing::warn!("the daemon answered stop but reports the browser still running");
                self.fail(revision).await;
            }
            Err(error) => {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the browser stop call failed"
                );
                self.fail(revision).await;
            }
        }
    }

    /// `Take`: the daemon records our session as the takeover owner and
    /// pauses the run it was mid-. An already-owned takeover is kept —
    /// no stop/start cycle for a transfer between our own watchers —
    /// but the daemon's status must still record the lease as ours: an
    /// ownership we believe we hold but the daemon does not is a
    /// failure, not a drive.
    async fn take(&mut self, revision: WorkdirRequestId) {
        self.revision = revision;
        if !self.spendable() {
            self.fail(revision).await;
            return;
        }
        // A transfer between our own watchers: the former driver's held
        // keys, buttons and modifiers go up before the drive changes
        // hands.
        if self.driving {
            self.release_held().await;
        }
        let Ok(status) = self.status().await else {
            self.fail(revision).await;
            return;
        };
        self.note_cdp_port(&status);
        if !status.running {
            tracing::warn!("the takeover ask reached a browser that is not running");
            self.fail(revision).await;
            return;
        }
        let ours = status
            .takeover_session_id
            .as_deref()
            .is_some_and(|driver| driver == self.actions.session());
        if self.driving {
            // A transfer on an ownership the daemon no longer records
            // for us is lost, not driven.
            if !ours {
                tracing::warn!("the daemon no longer records our takeover");
                self.fail(revision).await;
                return;
            }
        } else if !ours {
            let body = serde_json::to_vec(&SessionBody {
                session_id: self.actions.session(),
            })
            .unwrap_or_default();
            match self
                .client()
                .call::<SessionAck>(
                    "POST",
                    "/api/browser/takeover/start",
                    Some(body.into()),
                    OPERATION_BUDGET,
                    "browser takeover",
                )
                .await
            {
                Ok(ack) if ack.ok && ack.session_id == self.actions.session() => {}
                _ => {
                    self.fail(revision).await;
                    return;
                }
            }
            match self.status().await {
                Ok(status)
                    if status
                        .takeover_session_id
                        .as_deref()
                        .is_some_and(|driver| driver == self.actions.session()) => {}
                _ => {
                    tracing::warn!("the daemon did not confirm our takeover");
                    self.fail(revision).await;
                    return;
                }
            }
        }
        self.driving = true;
        self.tell(revision, BrowserPhase::Driving).await;
        // Every watching edge reopens the feed under its own revision —
        // frames under the old one are dead the moment it lands.
        self.open_feed(revision).await;
    }

    /// `Release`: held keys go up first, then the takeover — in that
    /// order, so no key is left down under a page we no longer own —
    /// and the hand-back is verified against the daemon's own status.
    async fn release_watch(&mut self, revision: WorkdirRequestId) {
        self.revision = revision;
        self.release_held().await;
        if !self.release_takeover().await {
            self.fail(revision).await;
            return;
        }
        self.tell(revision, BrowserPhase::Watching).await;
        self.open_feed(revision).await;
    }

    /// Hands the takeover back — only ever our own, and only after the
    /// daemon itself confirms we hold it: `takeover/stop` clears the
    /// native actor's takeover unconditionally, so posting it under a
    /// foreign owner would steal another session's drive. `false` means
    /// the release could not be confirmed — the caller fails closed.
    /// Never calls `fail`: this runs on the failure path.
    async fn release_takeover(&mut self) -> bool {
        let held = match self.status().await {
            Ok(status) => status
                .takeover_session_id
                .as_deref()
                .is_some_and(|driver| driver == self.actions.session()),
            Err(()) => return false,
        };
        if held {
            let body = serde_json::to_vec(&SessionBody {
                session_id: self.actions.session(),
            })
            .unwrap_or_default();
            match self
                .client()
                .call::<SessionAck>(
                    "POST",
                    "/api/browser/takeover/stop",
                    Some(body.into()),
                    OPERATION_BUDGET,
                    "release the takeover",
                )
                .await
            {
                Ok(ack) if ack.ok && ack.session_id == self.actions.session() => {}
                _ => {
                    tracing::warn!("the takeover release was not confirmed");
                    return false;
                }
            }
            // The daemon's status is the word on a cleared lease.
            match self.status().await {
                Ok(status)
                    if status
                        .takeover_session_id
                        .as_deref()
                        .is_none_or(|driver| driver != self.actions.session()) => {}
                _ => {
                    tracing::warn!("the daemon still records our takeover");
                    return false;
                }
            }
        }
        self.driving = false;
        self.held.clear();
        self.held_buttons.clear();
        self.modifiers = 0;
        true
    }

    /// One `Input` batch — every event is mapped first; a batch with one
    /// unsupported event is refused whole, so the page never sees a
    /// half-applied press.
    async fn input(&mut self, revision: WorkdirRequestId, events: Vec<DesktopInputEvent>) {
        if !self.driving || !self.current(revision) || !self.spendable() {
            return;
        }
        if events.is_empty() || events.len() > BROWSER_INPUT_EVENTS_MAX {
            return;
        }
        let mut mapped = Vec::with_capacity(events.len());
        for event in events {
            let Ok(mapped_event) = self.map_event(&event) else {
                tracing::warn!("an input batch carried an event this bridge cannot express");
                self.fail(revision).await;
                return;
            };
            mapped.push(mapped_event);
        }
        self.post_input(revision, mapped).await;
    }

    /// `Navigate` — the `DataChannel` shape's own kind, and only an
    /// http(s) address with no credentials on the open network — local
    /// hosts are the daemon's own machinery, reached through `Tunnel`.
    async fn navigate(&mut self, revision: WorkdirRequestId, url: &str) {
        if !self.driving || !self.current(revision) || !self.spendable() {
            return;
        }
        if Self::navigate_target_ok(url) {
            self.post_input(
                revision,
                vec![InputEvent::Navigate {
                    url: url.to_owned(),
                }],
            )
            .await;
        } else {
            tracing::warn!("a navigate aimed at an address this bridge refuses");
            self.fail(revision).await;
        }
    }

    /// Whether `url` is a sane http(s) page address on the open
    /// network. Any local host — loopback IPv4 (the whole 127/8), a
    /// mapped loopback IPv6, `localhost` or a `*.localhost` name, a
    /// wildcard `0.0.0.0`/`::` — is the daemon's own machinery, not a
    /// page; the browser reaches one only through `Tunnel`.
    fn navigate_target_ok(url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        if !(matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none())
        {
            return false;
        }
        match parsed.host() {
            Some(url::Host::Domain(name)) => name != "localhost" && !name.ends_with(".localhost"),
            Some(url::Host::Ipv4(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
            Some(url::Host::Ipv6(ip)) => {
                !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip
                        .to_ipv4_mapped()
                        .is_some_and(|mapped| mapped.is_loopback() || mapped.is_unspecified())
            }
            None => false,
        }
    }

    async fn viewport(&mut self, revision: WorkdirRequestId, width: u16, height: u16) {
        if !self.driving || !self.current(revision) || !self.spendable() {
            return;
        }
        let Ok(body) = serde_json::to_vec(&ViewportBody {
            width: u32::from(width),
            height: u32::from(height),
            device_scale_factor: 1,
        }) else {
            return;
        };
        match self
            .client()
            .call::<OkAnswer>(
                "POST",
                "/api/browser/viewport",
                Some(body.into()),
                OPERATION_BUDGET,
                "resize the viewport",
            )
            .await
        {
            Ok(answer) if answer.ok => {}
            _ => self.fail(revision).await,
        }
    }

    /// `Tunnel` — the agent's loopback service becomes a URL the managed
    /// browser can load, and the page is navigated to it. The epoch is
    /// re-read after every await: a tunnel resolved under a dead
    /// revision never reaches the daemon.
    async fn tunnel(&mut self, revision: WorkdirRequestId, port: u16) {
        if !self.driving || !self.current(revision) || !self.spendable() {
            return;
        }
        // The daemon's own listener must exist before the tunnel's
        // `local_url` can be answered; `PUT` binds it and names its port.
        let listener: ListenerAnswer = match self
            .client()
            .call(
                "PUT",
                "/api/daemon/local-listener",
                Some(serde_json::to_vec(&Empty {}).unwrap_or_default().into()),
                OPERATION_BUDGET,
                "bind the local listener",
            )
            .await
        {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the local listener did not bind"
                );
                self.fail(revision).await;
                return;
            }
        };
        self.reserved_ports.insert(listener.port);
        // The target is the agent's service — never a port the daemon or
        // its own machinery serves: the listener, the browser's CDP
        // port, and the session's model gateway are refused outright.
        if port == 0 || self.reserved_ports.contains(&port) {
            tracing::warn!("the tunnel ask named an internal port; refused");
            self.fail(revision).await;
            return;
        }
        let Ok(target) = url::Url::parse(&format!("http://127.0.0.1:{port}/")) else {
            self.fail(revision).await;
            return;
        };
        if !self.current(revision) {
            return;
        }
        let Ok(body) = serde_json::to_vec(&TunnelBody {
            session_id: self.actions.session(),
            url: target.to_string(),
        }) else {
            self.fail(revision).await;
            return;
        };
        let answer: TunnelAnswer = match self
            .client()
            .call(
                "POST",
                "/api/tunnels",
                Some(body.into()),
                OPERATION_BUDGET,
                "register the tunnel",
            )
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the tunnel was not registered"
                );
                self.fail(revision).await;
                return;
            }
        };
        if self.verify_tunnel(&answer, &target, listener.port).is_err() {
            self.fail(revision).await;
            return;
        }
        if !self.current(revision) {
            return;
        }
        self.post_input(
            revision,
            vec![InputEvent::Navigate {
                url: answer.local_url,
            }],
        )
        .await;
    }

    /// The tunnel answer must round-trip the service it was asked for:
    /// the exact target, a `/tunnel/<session>/<id>/` path on the local
    /// listener's own port, and a `local_url` with no credentials, query
    /// or fragment. Anything else is another session's answer and the
    /// browser is never navigated to it.
    fn verify_tunnel(
        &self,
        answer: &TunnelAnswer,
        target: &url::Url,
        listener_port: u16,
    ) -> Result<(), ()> {
        if answer.url != target.as_str() || answer.id.trim().is_empty() {
            tracing::warn!("the tunnel answer did not round-trip the asked target");
            return Err(());
        }
        let expected = format!("/tunnel/{}/{}/", self.actions.session(), answer.id);
        if answer.path != expected {
            tracing::warn!("the tunnel answer's path is not this session's prefix");
            return Err(());
        }
        let Ok(local) = url::Url::parse(&answer.local_url) else {
            tracing::warn!("the tunnel's local url did not parse");
            return Err(());
        };
        let sane = matches!(local.scheme(), "http" | "https")
            && local.has_host()
            && matches!(local.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            && local.port() == Some(listener_port)
            && local.username().is_empty()
            && local.password().is_none()
            && local.query().is_none()
            && local.fragment().is_none()
            && local.path() == answer.path;
        if !sane {
            tracing::warn!("the tunnel's local url is not on the local listener");
            return Err(());
        }
        Ok(())
    }

    /// Opens the `/api/browser/flyco-watch` feed under `revision`. The
    /// previous frame is cleared first — a picture under an older edge
    /// is dead the moment the edge lands — and the state report for the
    /// edge is already on its way, so the first picture can never
    /// overtake the state that explains it.
    async fn open_feed(&mut self, revision: WorkdirRequestId) {
        self.close_feed();
        self.frames.send_replace(None);
        if !self.spendable() {
            return;
        }
        let body = serde_json::to_vec(&SessionBody {
            session_id: self.actions.session(),
        })
        .unwrap_or_default();
        let response = self
            .client()
            .request("POST", "/api/browser/flyco-watch", Some(body.into()))
            .await;
        let response = match response
            .and_then(|response| super::client::required(response, "the flyco watch"))
        {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the flyco watch was refused"
                );
                self.fail(revision).await;
                return;
            }
        };
        let mut stream = super::client::eventsource_stream(response);
        let event_out = self.event_out.clone();
        let frames = self.frames.clone();
        self.feed = Some(tokio::spawn(async move {
            use futures_util::StreamExt as _;
            while let Some(event) = stream.next().await {
                let Ok(event) = event else {
                    break;
                };
                if event.kind != "picture" {
                    continue;
                }
                let data = event.data.as_str();
                // The bound is checked before the frame is kept — a
                // payload over it is dropped, never carried.
                if data.len() > JPEG_BASE64_MAX {
                    continue;
                }
                let _ = frames.send_replace(Some((revision, Arc::from(data))));
            }
            // EOF or a transport failure: the feed is dead — the lane
            // releases what it held and tells the room `Failed`, pinned
            // to the revision the feed was opened under so a replaced
            // feed's death cannot fail a newer edge. The frame slot is
            // NOT touched: a stale feed has no right to clear a newer
            // feed's picture. The report is awaited, never dropped —
            // the lane must hear the feed it owns is gone.
            let _ = event_out.send(LaneEvent::FeedEnded { revision }).await;
        }));
    }

    /// Closes the open feed, if any.
    fn close_feed(&mut self) {
        if let Some(feed) = self.feed.take() {
            feed.abort();
        }
    }

    /// The feed died mid-drive or mid-watch: fixed `Failed` for the
    /// room, and our takeover and feed are put back — manual recovery,
    /// not a hidden reconnect.
    async fn on_feed_ended(&mut self) {
        self.feed = None;
        let revision = self.revision;
        self.fail(revision).await;
    }

    /// Maps one `DesktopInputEvent` to its serialized `DataChannel`
    /// message, tracking held keys so a batch's later events carry the
    /// modifier bitset the earlier ones imply.
    fn map_event(&mut self, event: &DesktopInputEvent) -> Result<InputEvent, ()> {
        match event {
            DesktopInputEvent::Move { x, y } => {
                // A drag's release lands where the pointer moved to.
                for position in self.held_buttons.values_mut() {
                    *position = (*x, *y);
                }
                Ok(InputEvent::Mouse {
                    event_type: "mouseMoved",
                    x: i32::from(*x),
                    y: i32::from(*y),
                    button: None,
                    click_count: None,
                    delta_x: None,
                    delta_y: None,
                    modifiers: self.modifiers,
                })
            }
            DesktopInputEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                let name = match button {
                    flyco_core::wire::DesktopButton::Left => "left",
                    flyco_core::wire::DesktopButton::Right => "right",
                    flyco_core::wire::DesktopButton::Middle => "middle",
                    // Back/forward have no `DataChannel` name — the whole
                    // batch is refused rather than half-applied.
                    _ => return Err(()),
                };
                if *pressed {
                    self.held_buttons.insert(name, (*x, *y));
                } else {
                    self.held_buttons.remove(name);
                }
                Ok(InputEvent::Mouse {
                    event_type: if *pressed {
                        "mousePressed"
                    } else {
                        "mouseReleased"
                    },
                    x: i32::from(*x),
                    y: i32::from(*y),
                    button: Some(name),
                    click_count: Some(1),
                    delta_x: None,
                    delta_y: None,
                    modifiers: self.modifiers,
                })
            }
            DesktopInputEvent::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => Ok(InputEvent::Mouse {
                event_type: "mouseWheel",
                x: i32::from(*x),
                y: i32::from(*y),
                button: None,
                click_count: None,
                delta_x: Some(*delta_x),
                delta_y: Some(*delta_y),
                modifiers: self.modifiers,
            }),
            DesktopInputEvent::Key { code, key, pressed } => {
                let bit = modifier_bit(code);
                if *pressed {
                    // Track the exact `key` the press carried — a
                    // released `keyUp` names the key, never the code.
                    // The map is capped: a press past it is refused,
                    // never left untracked down.
                    if self.held.len() >= HELD_KEYS_MAX && !self.held.contains_key(code) {
                        return Err(());
                    }
                    self.held.insert(code.clone(), key.clone());
                    self.modifiers |= bit;
                } else {
                    self.held.remove(code.as_str());
                    self.modifiers &= !bit;
                }
                Ok(InputEvent::Keyboard {
                    event_type: if *pressed { "keyDown" } else { "keyUp" },
                    key: key.clone(),
                    code: code.clone(),
                    text: if *pressed {
                        key_text(key, self.modifiers)
                    } else {
                        None
                    },
                    modifiers: self.modifiers,
                })
            }
        }
    }

    /// Sends the serialized batch through `/api/browser/flyco-input`.
    /// The returned `sessionId` must round-trip ours — an ack for
    /// somebody else is a failure, not a confirmation.
    async fn post_input(&mut self, revision: WorkdirRequestId, events: Vec<InputEvent>) {
        // The epoch is re-read at the post itself — a command that
        // awaited the tunnel broker or a prior call posts nothing once
        // a newer lifecycle has landed.
        if !self.current(revision) {
            return;
        }
        if !self.send_input(events).await {
            self.fail(revision).await;
        }
    }

    /// The POST itself — `false` means the daemon did not take it. Used
    /// by [`Self::post_input`], which fails on it, and by
    /// [`Self::release_held`], which must not.
    async fn send_input(&self, events: Vec<InputEvent>) -> bool {
        if events.is_empty() {
            return true;
        }
        let Ok(serialized) = events
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<String>, _>>()
        else {
            return false;
        };
        let Ok(body) = serde_json::to_vec(&InputBody {
            session_id: self.actions.session(),
            events: serialized,
        }) else {
            return false;
        };
        match self
            .client()
            .call::<SessionAck>(
                "POST",
                "/api/browser/flyco-input",
                Some(body.into()),
                OPERATION_BUDGET,
                "post browser input",
            )
            .await
        {
            Ok(ack) => ack.ok && ack.session_id == self.actions.session(),
            Err(error) => {
                tracing::warn!(
                    kind = crate::control::wire::may_error_kind(&error),
                    "the flyco input call failed"
                );
                false
            }
        }
    }

    /// Key-up and button-release for everything still held — before a
    /// transfer or release leaves a press down on a page that is no
    /// longer ours. Quiet on purpose: a failed release never fails the
    /// drive it is part of.
    async fn release_held(&mut self) {
        if self.held.is_empty() && self.held_buttons.is_empty() {
            return;
        }
        let mut ups = Vec::new();
        for (button, (x, y)) in std::mem::take(&mut self.held_buttons) {
            ups.push(InputEvent::Mouse {
                event_type: "mouseReleased",
                x: i32::from(x),
                y: i32::from(y),
                button: Some(button),
                click_count: Some(1),
                delta_x: None,
                delta_y: None,
                modifiers: 0,
            });
        }
        for (code, key) in std::mem::take(&mut self.held) {
            ups.push(InputEvent::Keyboard {
                event_type: "keyUp",
                key,
                code,
                text: None,
                modifiers: 0,
            });
        }
        self.modifiers = 0;
        self.send_input(ups).await;
    }

    /// Every release path — local stream gone, held keys and buttons
    /// up, own takeover back. Runs on worker exit, including the
    /// cancellation the shutdown sends, so a lease this lane holds is
    /// handed back however the lane ended — the daemon's status, not
    /// the local flag, decides whether a lease exists.
    async fn release(&mut self) {
        self.close_feed();
        self.frames.send_replace(None);
        self.release_held().await;
        self.release_takeover().await;
    }
}

/// The `DataChannel` modifier bit a `KeyboardEvent.code` implies — zero
/// for anything that is not a modifier.
fn modifier_bit(code: &str) -> i32 {
    match code {
        "AltLeft" | "AltRight" => MOD_ALT,
        "ControlLeft" | "ControlRight" => MOD_CTRL,
        "MetaLeft" | "MetaRight" => MOD_META,
        "ShiftLeft" | "ShiftRight" => MOD_SHIFT,
        _ => 0,
    }
}

/// The `text` a `keyDown` carries: a printable key's character unless
/// Ctrl or Meta is held (then it is a command, not text), and `\r` for
/// Enter — the `DataChannel` convention, not the key name.
fn key_text(key: &str, modifiers: i32) -> Option<String> {
    if modifiers & (MOD_CTRL | MOD_META) != 0 {
        return None;
    }
    if key == "Enter" {
        return Some("\r".to_owned());
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(only), None) if !only.is_control() => Some(only.to_string()),
        _ => None,
    }
}
