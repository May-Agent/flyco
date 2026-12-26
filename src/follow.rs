//! Following a session's events.
//!
//! One mechanism for the three commands that watch a session: the catch-up
//! side reads `GET /v1/sessions/{id}/events?after=` pages, the live side is
//! `GET /v1/events?session={id}` — the one per-user SSE stream filtered to
//! this session. A reconnect resumes the stream at the `Last-Event-ID` it
//! last saw; a gap in the session's own `seq` — which the reconnect buffer
//! can drop — is filled from the session's recorded history before the
//! consumer sees the newer event.
//!
//! The two sides produce different documents and the difference is kept:
//! a live item is a [`SessionEvent`] envelope, a replayed one is the
//! [`StoredEvent`] row itself, because the room replays variants this build
//! may not know and only the raw value preserves them.

use core::pin::Pin;

use flyco_core::SessionId;
use flyco_core::wire::{ClientEvent, EventPage, SessionEvent, StoredEvent};
use futures_util::StreamExt as _;

use crate::client::Api;
use crate::{Failure, Outcome};

/// How long the SSE may go without a byte before the follower assumes the
/// connection died silently and reconnects.
///
/// The stream heartbeats a comment line (`: ping`) well inside this; a whole
/// window of quiet means the bytes stopped, not that nothing happened.
const SILENCE: core::time::Duration = core::time::Duration::from_secs(60);

/// Shortest wait before a reconnect attempt.
const BACKOFF_MIN: core::time::Duration = core::time::Duration::from_secs(1);

/// Longest wait between reconnect attempts.
const BACKOFF_MAX: core::time::Duration = core::time::Duration::from_secs(60);

/// How long a stream must hold before its drop resets the reconnect
/// ladder.
///
/// A stream that dies moments after opening was never really established —
/// most often the route accepts `GET /v1/events` and closes the body — and
/// its reconnect climbs the ladder rather than re-arming at the floor;
/// without that, a server that hangs up on every attach is re-requested at
/// line rate forever. One that outlived this was a real drop, and a real
/// drop deserves a prompt reconnect. The daemon's `ATTACH_STABLE` rule,
/// `daemon/src/control/wire.rs`.
const STABLE: core::time::Duration = core::time::Duration::from_secs(10);

/// How many `429`s or transient connect failures one connect waits out before
/// the refusal is the caller's to report.
const REFUSALS: u32 = 3;

/// The most pages one walk fetches before it calls the walk stuck.
///
/// A server that answers `more` forever — or hands back a cursor that
/// never moves — must cost a bounded number of requests, never an
/// unbounded walk at line rate.
pub const MAX_PAGES: u32 = 200;

/// Raw SSE stream parsed from byte chunks with a per-chunk silence timeout.
type SseStream =
    Pin<Box<dyn futures_core::Stream<Item = Result<eventsource_stream::Event, Failure>> + Send>>;

/// The wait before the `attempt`-th reconnect.
///
/// Capped exponential with full jitter (`daemon/src/control/wire.rs`).
fn backoff(attempt: u32) -> core::time::Duration {
    crate::client::backoff(BACKOFF_MIN, BACKOFF_MAX, attempt)
}

/// Wraps a raw HTTP response body in a chunk-level silence timeout ahead of
/// `eventsource-stream` so server `: ping` comments reset liveness.
fn sse_stream(body: zenwave::Body, silence: core::time::Duration) -> SseStream {
    use eventsource_stream::Eventsource as _;

    let chunks = futures_util::stream::try_unfold(Box::pin(body), move |mut body| async move {
        loop {
            match tokio::time::timeout(silence, body.next()).await {
                Ok(Some(Ok(frame))) => {
                    if let Some(bytes) = frame.as_data() {
                        return Ok(Some((bytes.clone(), body)));
                    }
                }
                Ok(Some(Err(error))) => {
                    return Err(Failure::transport(format!(
                        "the event stream errored: {error}"
                    )));
                }
                Ok(None) => return Ok(None),
                Err(_elapsed) => {
                    return Err(Failure::transport(format!(
                        "the event stream went silent for {silence:?}"
                    )));
                }
            }
        }
    });
    let stream = chunks.eventsource().map(|event| match event {
        Ok(event) => Ok(event),
        Err(error) => Err(Failure::transport(format!(
            "the event stream failed to decode: {error}"
        ))),
    });
    Box::pin(stream)
}

/// The refusal every bounded page walk ends in: the cap was reached, or a
/// page answered `more` without advancing the cursor.
#[must_use]
pub fn paging_stalled() -> Failure {
    Failure::transport("the control plane kept paging without advancing")
}

/// One item off a session's event flow.
///
/// A consumer reading `.event()` gets a typed [`ClientEvent`] in both
/// cases; a consumer serializing the item gets the API's own document —
/// the envelope live, the stored row on replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A live event off the SSE stream.
    Live(SessionEvent),
    /// A row of recorded history, filling a gap the stream left.
    Replayed(StoredEvent),
}

impl Item {
    /// The event, typed.
    ///
    /// `None` on a replayed row carrying a variant this build does not
    /// know — the room stores the JSON verbatim for exactly that case, and
    /// the raw document is still in the item for any consumer that prints.
    #[must_use]
    pub fn event(&self) -> Option<ClientEvent> {
        match self {
            Self::Live(envelope) => Some(envelope.event.clone()),
            Self::Replayed(stored) => {
                serde_json::from_value::<ClientEvent>(stored.event.clone()).ok()
            }
        }
    }

    /// The session-side sequence position, when the event has one.
    #[must_use]
    pub const fn session_seq(&self) -> Option<u64> {
        match self {
            Self::Live(envelope) => envelope.seq,
            Self::Replayed(stored) => Some(stored.seq),
        }
    }
}

/// A live tail of one session's events.
///
/// `next()` yields items in session order, catching up through the
/// recorded history whenever a gap appears — whether from a reconnect or
/// a sequence the buffer dropped. The stream only ends on error: a
/// session's events are infinite by definition.
pub struct Follow<'a> {
    api: &'a Api,
    /// The session being followed; filters the user stream and names the
    /// catch-up route.
    session: SessionId,
    /// The open SSE connection, between connects.
    stream: Option<SseStream>,
    /// Position in the *user-events buffer* — the SSE `id:` — handed back
    /// as `?after=` on reconnect. `None` omits `after` so the server opens
    /// live from the current tail.
    buffer_cursor: Option<u64>,
    /// The last session-`seq` handed over. `0` is "none yet": session seqs
    /// are 1-based and live-only events have none.
    delivered_seq: u64,
    /// True until the first live sequenced event arrives on a `Follow::live`
    /// stream, so `delivered_seq` seeds from the live position instead of
    /// backfilling historical events from `seq = 0`.
    seed_live: bool,
    /// Items a gap-fill produced, delivered before the live stream resumes.
    pending: std::collections::VecDeque<Item>,
    /// Where the reconnect ladder stands: how many drops have been backed
    /// off in a row. A stream that held [`STABLE`] resets it.
    attempt: u32,
    /// The ladder itself, indirect so a test can take the jitter out: the
    /// waits it asserts must be exact in the paused clock, and a random
    /// draw is only ever noise underneath them.
    backoff: fn(u32) -> core::time::Duration,
    /// When the current stream opened, for the [`STABLE`] test.
    opened_at: Option<tokio::time::Instant>,
}

impl core::fmt::Debug for Follow<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Follow")
            .field("session", &self.session)
            .field("buffer_cursor", &self.buffer_cursor)
            .field("delivered_seq", &self.delivered_seq)
            .finish_non_exhaustive()
    }
}

impl<'a> Follow<'a> {
    /// A follower that starts at the buffer's head.
    ///
    /// `after=0` replays the whole retained buffer, not just what comes
    /// next: anything published between the caller's last request and the
    /// stream opening lands in the replay rather than racing past it.
    /// Recorded events the caller already paged are dropped on their `seq`,
    /// so replaying what was already seen is free.
    #[must_use]
    pub const fn new(api: &'a Api, session: SessionId) -> Self {
        Self {
            api,
            session,
            stream: None,
            buffer_cursor: Some(0),
            delivered_seq: 0,
            seed_live: false,
            pending: std::collections::VecDeque::new(),
            attempt: 0,
            backoff,
            opened_at: None,
        }
    }

    /// A follower that opens live at the current buffer tail without replaying
    /// prior events, seeding `delivered_seq` from the first live sequenced
    /// event it observes.
    #[must_use]
    pub const fn live(api: &'a Api, session: SessionId) -> Self {
        Self {
            api,
            session,
            stream: None,
            buffer_cursor: None,
            delivered_seq: 0,
            seed_live: true,
            pending: std::collections::VecDeque::new(),
            attempt: 0,
            backoff,
            opened_at: None,
        }
    }

    /// A follower whose gap detection starts after `seq`, for a caller
    /// that already paged the earlier events itself.
    #[must_use]
    pub const fn after(mut self, seq: u64) -> Self {
        self.delivered_seq = seq;
        self.seed_live = false;
        self
    }

    /// The next item, forever.
    ///
    /// Reconnects silently: the only errors a caller sees are the ones no
    /// reconnect can fix.
    ///
    /// # Errors
    ///
    /// Returns [`Failure`](crate::Failure) when the stream cannot be re-established,
    /// a catch-up page fails, or an event cannot be parsed.
    ///
    /// # Panics
    ///
    /// Never: `self.stream` is `Some` past `connect`, by construction.
    pub async fn next(&mut self) -> Outcome<Item> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Ok(item);
            }
            if self.stream.is_none() {
                self.connect().await?;
            }
            let incoming = {
                let stream = self.stream.as_mut().expect("just connected");
                stream.next().await
            };
            if let Some(Ok(event)) = incoming {
                if !event.id.is_empty()
                    && let Ok(id) = event.id.parse()
                {
                    self.buffer_cursor = Some(id);
                }
                let envelope: SessionEvent =
                    serde_json::from_str(&event.data).map_err(|error| {
                        Failure::transport(format!("an event failed to parse: {error}"))
                            .with_transient(false)
                    })?;
                self.deliver(envelope).await?;
            } else {
                // The stream ended, errored, or went quiet: drop it, climb
                // the reconnect ladder, and open again — the buffer cursor
                // carries the position.
                self.stream = None;
                if self
                    .opened_at
                    .take()
                    .is_some_and(|at| at.elapsed() >= STABLE)
                {
                    self.attempt = 0;
                }
                let wait = (self.backoff)(self.attempt);
                self.attempt = self.attempt.saturating_add(1);
                tokio::time::sleep(wait).await;
            }
        }
    }

    /// Opens the stream at the buffer cursor.
    ///
    /// A `429` names its wait: a `Retry-After` inside
    /// [`crate::client::MAX_RETRY_AFTER`] is slept out and retried, at most
    /// [`REFUSALS`] times in a row — unless the problem is budget exhaustion,
    /// which stops immediately. Transient `5xx` and transport errors retry
    /// on the capped exponential full-jitter ladder up to [`REFUSALS`] times.
    ///
    /// # Errors
    /// Returns [`Failure`](crate::Failure) when the stream cannot be opened.
    pub(crate) async fn connect(&mut self) -> Outcome<()> {
        use core::fmt::Write as _;
        let mut path = format!("/v1/events?session={}", self.session);
        if let Some(after) = self.buffer_cursor {
            write!(path, "&after={after}").expect("a String cannot refuse a write");
        }
        let mut refused = 0_u32;
        let mut transient_retries = 0_u32;
        let body = loop {
            match self.api.sse(&path).await {
                Ok(body) => break body,
                Err(failure) => {
                    if failure.is_budget_exhausted() {
                        return Err(failure);
                    }
                    if let Some(wait) = failure.retry_after {
                        if wait <= crate::client::MAX_RETRY_AFTER && refused < REFUSALS {
                            refused += 1;
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        return Err(failure);
                    }
                    if failure.is_transient() && transient_retries < REFUSALS {
                        transient_retries += 1;
                        let wait = (self.backoff)(self.attempt);
                        self.attempt = self.attempt.saturating_add(1);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    return Err(failure);
                }
            }
        };
        self.opened_at = Some(tokio::time::Instant::now());
        self.stream = Some(sse_stream(body, SILENCE));
        Ok(())
    }

    /// Queues an envelope for delivery, filling any gap in the session's
    /// `seq` from recorded history first.
    ///
    /// The buffer replays from the head on every connect, so an envelope
    /// at or below `delivered_seq` is one the caller already has — its own
    /// catch-up page, or a replayed row the gap-fill just delivered — and
    /// is dropped.
    async fn deliver(&mut self, envelope: SessionEvent) -> Outcome<()> {
        let Some(seq) = envelope.seq else {
            // Live-only: no position to gap against.
            self.pending.push_back(Item::Live(envelope));
            return Ok(());
        };
        if self.seed_live {
            self.seed_live = false;
            self.delivered_seq = seq;
            self.pending.push_back(Item::Live(envelope));
            return Ok(());
        }
        if seq <= self.delivered_seq {
            return Ok(());
        }
        if seq > self.delivered_seq + 1 {
            let mut page = events(self.api, self.session, self.delivered_seq).await?;
            // The walk ends at the live envelope's own position — events at
            // or past it are already on the wire — not at the tail of the
            // recorded history, which on a long session never arrives inside
            // the gap and would otherwise page the same window forever.
            let mut paged = 0_u32;
            'pages: loop {
                let before = self.delivered_seq;
                for stored in page.events {
                    if stored.seq <= self.delivered_seq {
                        continue;
                    }
                    if stored.seq >= seq {
                        break 'pages;
                    }
                    self.delivered_seq = stored.seq;
                    self.pending.push_back(Item::Replayed(stored));
                }
                if !page.more {
                    break;
                }
                // A `more` page that moved nothing — and a walk past the
                // page cap — is a server paging forever, not a gap.
                if self.delivered_seq == before {
                    return Err(paging_stalled());
                }
                paged += 1;
                if paged >= MAX_PAGES {
                    return Err(paging_stalled());
                }
                page = events(self.api, self.session, self.delivered_seq).await?;
            }
        }
        self.delivered_seq = seq;
        self.pending.push_back(Item::Live(envelope));
        Ok(())
    }
}

/// One page of a session's recorded events, strictly after `seq`.
///
/// # Errors
/// Returns [`Failure`](crate::Failure) when the stream cannot be re-established,
/// a catch-up page fails, or an event cannot be parsed.
pub async fn events(api: &Api, session: SessionId, after: u64) -> Outcome<EventPage> {
    api.get(&format!("/v1/sessions/{session}/events?after={after}"))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::time::Instant;

    /// The request log every stub writes: the instant each request
    /// arrived — the paused clock's instant under `start_paused`, so a
    /// test measures the waits between requests rather than guessing them.
    type Requests = Arc<Mutex<Vec<(Instant, String)>>>;

    /// Answers the n-th request with `respond(n)`, a raw HTTP response.
    async fn serve_raw(
        respond: impl Fn(usize) -> String + Send + Sync + 'static,
    ) -> (url::Url, Requests) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a stub server");
        let port = listener.local_addr().expect("a bound port").port();
        let requests: Requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut n = 0_usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                let answer = respond(n);
                n += 1;
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let line = String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    log.lock()
                        .expect("the request log")
                        .push((Instant::now(), line));
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (
            url::Url::parse(&format!("http://127.0.0.1:{port}")).expect("a URL"),
            requests,
        )
    }

    /// Answers every `GET` with the same canned page.
    async fn serve(page: EventPage) -> (url::Url, Requests) {
        let body = serde_json::to_string(&page).expect("a page serializes");
        serve_raw(move |_| {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        })
        .await
    }

    /// A `200 text/event-stream` answer carrying `body` — an empty one
    /// opens the stream and closes it at once.
    fn sse_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A `429` naming `retry_after` seconds, with a problem document.
    fn refused_response(retry_after: u64, kind: &str) -> String {
        let body = serde_json::json!({
            "type": format!("https://flyco.dev/problems/{kind}"),
            "title": kind,
            "status": 429,
            "detail": kind,
        })
        .to_string();
        format!(
            "HTTP/1.1 429 Too Many Requests\r\n\
             content-type: application/problem+json\r\n\
             retry-after: {retry_after}\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Follows `session` forever, answering the first failure `next()`
    /// sees — which lets a test tell "reconnecting" from "gave up".
    fn drive(api: Api, session: SessionId) -> tokio::task::JoinHandle<Failure> {
        drive_with(api, session, super::backoff)
    }

    fn drive_with(
        api: Api,
        session: SessionId,
        ladder: fn(u32) -> core::time::Duration,
    ) -> tokio::task::JoinHandle<Failure> {
        tokio::spawn(async move {
            let mut follow = Follow::new(&api, session);
            follow.backoff = ladder;
            loop {
                if let Err(failure) = follow.next().await {
                    return failure;
                }
            }
        })
    }

    /// Advances the paused clock in small steps until `requests` logs its
    /// n-th arrival — the follower sleeps, wakes, and asks; the stub
    /// answers — giving each task its scheduler turns between steps.
    async fn until(requests: &Requests, n: usize) {
        for _ in 0..400 {
            if requests.lock().expect("the request log").len() >= n {
                return;
            }
            tokio::time::advance(core::time::Duration::from_millis(50)).await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
        }
        panic!("request {n} never arrived");
    }

    /// A live envelope whose `seq` lands inside the page the gap-fill
    /// fetched used to loop forever: every row at or past the live
    /// position was skipped without moving the cursor, so `more` staying
    /// true re-fetched the same window. The fill must stop where the live
    /// stream takes over — one page, three replays, then the envelope.
    #[tokio::test]
    async fn gap_fill_stops_at_the_live_position() {
        let session = SessionId::generate();
        let page = EventPage {
            events: (5..=10)
                .map(|seq| StoredEvent {
                    seq,
                    event: serde_json::json!({"kind": "anything"}),
                    at_unix: 0,
                })
                .collect(),
            more: true,
        };
        let (base, asked) = serve(page).await;
        let api = Api::new(base, None);
        let mut follow = Follow::new(&api, session).after(4);
        tokio::time::timeout(
            core::time::Duration::from_secs(10),
            follow.deliver(SessionEvent {
                session,
                seq: Some(8),
                at_unix: 0,
                event: ClientEvent::Started {
                    harness_session_id: "h".to_owned(),
                },
            }),
        )
        .await
        .expect("the gap-fill must end")
        .expect("the page is well-formed");
        assert_eq!(follow.delivered_seq, 8);
        assert_eq!(asked.lock().expect("the request log").len(), 1);
        let seqs: Vec<Option<u64>> = follow
            .pending
            .iter()
            .map(super::Item::session_seq)
            .collect();
        assert_eq!(seqs, [Some(5), Some(6), Some(7), Some(8)]);
    }

    /// The jitter-free ladder a paused-clock test can assert exactly: the
    /// rung ceilings with no random draw, because full jitter is itself
    /// verified in `client::tests` and a random wait is only ever noise
    /// underneath a measurement.
    fn ladder(attempt: u32) -> core::time::Duration {
        crate::client::backoff_ceiling(super::BACKOFF_MIN, super::BACKOFF_MAX, attempt)
    }

    /// A server that accepts `GET /v1/events` and closes the body at once
    /// must not be re-requested at line rate: every dead stream climbs the
    /// backoff ladder, never resetting without holding `STABLE`.
    ///
    /// The assertions are lower bounds only. The paused clock is stepped
    /// by `until` while real network I/O is in flight, so a gap is the
    /// rung's wait plus however much virtual time the round trip happened
    /// to consume — noise inflates, never shrinks, which makes a ceiling
    /// assertion on the same measurement a lottery the rung knows nothing
    /// about.
    #[tokio::test(start_paused = true)]
    async fn reconnects_climb_the_backoff_ladder() {
        let (base, requests) = serve_raw(|_| sse_response("")).await;
        let api = Api::new(base, None);
        let driver = drive_with(api, SessionId::generate(), ladder);
        until(&requests, 4).await;
        assert!(!driver.is_finished(), "a dead stream is not a failure");
        driver.abort();

        let times: Vec<Instant> = requests
            .lock()
            .expect("the request log")
            .iter()
            .map(|(t, _)| *t)
            .collect();
        assert!(times.len() >= 4);
        let gaps: Vec<core::time::Duration> = times
            .windows(2)
            .map(|pair| pair[1].duration_since(pair[0]))
            .collect();
        for (rung, gap) in [1_u64, 2, 4].iter().zip(&gaps) {
            let wait = core::time::Duration::from_secs(*rung);
            assert!(
                *gap >= wait,
                "gap {gap:?} never reached its {wait:?} rung — the ladder fell behind",
            );
        }
    }

    /// A `429` (`rate-limited`) carrying `Retry-After` is a wait, not a
    /// failure: the reconnect lands after the named seconds and the caller
    /// sees no error. The stream that then opens and dies climbs the jittered
    /// ladder on its own terms.
    #[tokio::test(start_paused = true)]
    async fn retry_after_is_slept_out() {
        let (base, requests) = serve_raw(|n| {
            if n == 0 {
                refused_response(2, "rate-limited")
            } else {
                sse_response("")
            }
        })
        .await;
        let api = Api::new(base, None);
        let driver = drive(api, SessionId::generate());
        until(&requests, 3).await;
        assert!(!driver.is_finished(), "the 429 must not surface");
        driver.abort();

        let times: Vec<Instant> = requests
            .lock()
            .expect("the request log")
            .iter()
            .map(|(t, _)| *t)
            .collect();
        let retry = times[1].duration_since(times[0]);
        assert!(
            retry >= core::time::Duration::from_secs(2)
                && retry < core::time::Duration::from_secs(4),
            "the 429's wait was {retry:?}",
        );
        let gap = times[2].duration_since(times[1]);
        assert!(
            gap >= core::time::Duration::from_millis(1)
                && gap <= BACKOFF_MIN + core::time::Duration::from_secs(1),
            "the dead stream's wait was {gap:?}",
        );
    }

    /// `request-budget-exhausted` and `row-budget-exhausted` stop immediately
    /// without sleeping even when `Retry-After` is inside `MAX_RETRY_AFTER`,
    /// and a `Retry-After` past `MAX_RETRY_AFTER` also propagates immediately.
    #[tokio::test]
    async fn budget_exhausted_propagates() {
        for (wait, kind) in [
            (3600, "rate-limited"),
            (15, "request-budget-exhausted"),
            (15, "row-budget-exhausted"),
        ] {
            let (base, requests) = serve_raw(move |_| refused_response(wait, kind)).await;
            let api = Api::new(base, None);
            let mut follow = Follow::new(&api, SessionId::generate());
            let failure = follow
                .next()
                .await
                .expect_err("budget exhaustion or over-cap wait is not slept out");
            assert_eq!(failure.code, crate::Exit::Problem, "{}", failure.text);
            assert_eq!(
                failure.retry_after,
                Some(core::time::Duration::from_secs(wait))
            );
            assert_eq!(requests.lock().expect("the request log").len(), 1);
        }
    }

    /// A stream emitting `: ping` comments every 15s stays alive past `SILENCE`
    /// without reconnecting, and delivers the event that follows.
    #[tokio::test(start_paused = true)]
    async fn ping_comments_keep_quiet_stream_alive_past_silence() {
        let session = SessionId::generate();
        let event = SessionEvent {
            session,
            seq: Some(1),
            at_unix: 0,
            event: ClientEvent::Started {
                harness_session_id: "h".to_owned(),
            },
        };
        let payload = format!(
            "id: 1\ndata: {}\n\n",
            serde_json::to_string(&event).expect("event serializes")
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("port").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let payload = payload.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0_u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let headers = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n\r\n";
                    socket.write_all(headers.as_bytes()).await.expect("headers");
                    for _ in 0..5 {
                        tokio::time::sleep(core::time::Duration::from_secs(15)).await;
                        if socket.write_all(b": ping\n\n").await.is_err() {
                            return;
                        }
                    }
                    tokio::time::sleep(core::time::Duration::from_secs(5)).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                });
            }
        });

        let base = url::Url::parse(&format!("http://127.0.0.1:{port}")).expect("url");
        let task = tokio::spawn(async move {
            let api = Api::new(base, None);
            let mut follow = Follow::live(&api, session);
            follow.next().await
        });
        for _ in 0..2000 {
            if task.is_finished() {
                break;
            }
            tokio::time::advance(core::time::Duration::from_millis(50)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        }
        let item = task
            .await
            .expect("join")
            .expect("stream stayed alive across 80s of pings");
        assert_eq!(item.session_seq(), Some(1));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    /// `Follow::live` omits `&after=` on initial connect, seeds `delivered_seq`
    /// from the first sequenced live event without backfilling history, and still
    /// fills later gaps from that live baseline.
    #[tokio::test]
    async fn live_follow_omits_after_and_seeds_from_first_seq() {
        let session = SessionId::generate();
        let e50 = SessionEvent {
            session,
            seq: Some(50),
            at_unix: 0,
            event: ClientEvent::Started {
                harness_session_id: "h".to_owned(),
            },
        };
        let e52 = SessionEvent {
            session,
            seq: Some(52),
            at_unix: 0,
            event: ClientEvent::MachineConnection { connected: true },
        };
        let sse = format!(
            "id: 100\ndata: {}\n\nid: 102\ndata: {}\n\n",
            serde_json::to_string(&e50).expect("json"),
            serde_json::to_string(&e52).expect("json"),
        );
        let page = EventPage {
            events: vec![StoredEvent {
                seq: 51,
                event: serde_json::json!({"kind": "anything"}),
                at_unix: 0,
            }],
            more: false,
        };
        let page_json = serde_json::to_string(&page).expect("json");
        let (base, requests) = serve_raw(move |n| {
            if n == 0 {
                sse_response(&sse)
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page_json}",
                    page_json.len()
                )
            }
        })
        .await;

        let api = Api::new(base, None);
        let mut follow = Follow::live(&api, session);
        let first = follow.next().await.expect("first live item");
        assert_eq!(first.session_seq(), Some(50));
        // Only the SSE request was made; no history backfill for 1..50!
        assert_eq!(requests.lock().expect("log").len(), 1);
        assert!(
            !requests.lock().expect("log")[0].1.contains("after="),
            "initial live request must omit after="
        );

        let gap = follow.next().await.expect("gap-filled item");
        assert_eq!(gap.session_seq(), Some(51));
        let third = follow.next().await.expect("live item 52");
        assert_eq!(third.session_seq(), Some(52));
        assert!(requests.lock().expect("log")[1].1.contains("after=50"));
    }

    /// `Follow::connect` retries transient 5xx responses and succeeds when the
    /// stream recovers.
    #[tokio::test(start_paused = true)]
    async fn connect_retries_transient_5xx() {
        let session = SessionId::generate();
        let e1 = SessionEvent {
            session,
            seq: Some(1),
            at_unix: 0,
            event: ClientEvent::Started {
                harness_session_id: "h".to_owned(),
            },
        };
        let sse = format!(
            "id: 1\ndata: {}\n\n",
            serde_json::to_string(&e1).expect("json")
        );
        let (base, requests) = serve_raw(move |n| {
            if n == 0 {
                "HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_owned()
            } else {
                sse_response(&sse)
            }
        })
        .await;
        let task = tokio::spawn(async move {
            let api = Api::new(base, None);
            let mut follow = Follow::live(&api, session);
            follow.next().await
        });
        for _ in 0..400 {
            if task.is_finished() {
                break;
            }
            tokio::time::advance(core::time::Duration::from_millis(50)).await;
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }
        let item = task.await.expect("join").expect("recovers after 502");
        assert_eq!(item.session_seq(), Some(1));
        assert_eq!(requests.lock().expect("log").len(), 2);
    }

    /// A page that keeps answering `more` while repeating the same window
    /// is a server paging forever: the gap-fill fails with a transport
    /// failure inside `MAX_PAGES` requests — here on the second, the one
    /// that moved nothing.
    #[tokio::test]
    async fn gap_fill_fails_when_pages_stop_advancing() {
        let session = SessionId::generate();
        let page = EventPage {
            events: (5..=10)
                .map(|seq| StoredEvent {
                    seq,
                    event: serde_json::json!({"kind": "anything"}),
                    at_unix: 0,
                })
                .collect(),
            more: true,
        };
        let (base, requests) = serve(page).await;
        let api = Api::new(base, None);
        let mut follow = Follow::new(&api, session).after(4);
        let failure = follow
            .deliver(SessionEvent {
                session,
                seq: Some(100),
                at_unix: 0,
                event: ClientEvent::Started {
                    harness_session_id: "h".to_owned(),
                },
            })
            .await
            .expect_err("a window that never advances is a stall");
        assert_eq!(failure.code, crate::Exit::Transport);
        assert_eq!(requests.lock().expect("the request log").len(), 2);
    }
}
