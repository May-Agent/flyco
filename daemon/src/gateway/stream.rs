//! The upstream leg of every route: the credential's header contract,
//! the single `401` reissue, and the SSE plumbing both surfaces build
//! on.

use std::io;
use std::time::Duration;

use eventsource_stream::Eventsource as _;
use futures_util::TryStreamExt as _;
use futures_util::stream::{Stream, StreamExt as _, try_unfold};
use hyper::StatusCode;
use hyper::body::Bytes;
use zenwave::Client as _;

use super::{Core, Failure, MAX_BODY_BYTES, ModelProvider};

/// The longest an upstream stream may stay silent or take answering
/// before it counts as broken.
const UPSTREAM_IDLE: Duration = Duration::from_secs(300);

/// The event upstream sends instead of an answer when the stream goes
/// away mid-flight — surfaced to the harness rather than a silent EOF.
const TRUNCATED_EVENT: &str = "event: error\ndata: {\"type\":\"error\",\"code\":\"stream_truncated\",\"message\":\"the model provider's stream ended without completing\"}\n\n";

/// The names that end a well-formed Responses stream — one terminal
/// event, or an upstream-side failure.
const TERMINAL_MARKERS: &[&str] = &[
    "response.completed",
    "response.incomplete",
    "response.failed",
    "error",
];

/// One SSE event upstream yielded.
pub(super) struct SseEvent {
    /// The `event:` field — empty when the event arrived data-only.
    pub(super) event: String,
    /// The complete `data:` payload.
    pub(super) data: String,
}

impl SseEvent {
    /// The dispatch name: the `event:` field, or the data JSON's `type`
    /// when the stream did not send one — SSE clients accept both
    /// spellings, so both surfaces do.
    pub(super) fn kind(&self) -> &str {
        if self.event.is_empty() || self.event == "message" {
            data_type(&self.data)
        } else {
            &self.event
        }
    }
}

/// The `type` member of a data JSON — empty for anything else.
fn data_type(data: &str) -> &str {
    #[derive(serde::Deserialize)]
    struct Typed<'a> {
        #[serde(borrow, rename = "type")]
        kind: &'a str,
    }
    serde_json::from_str::<Typed>(data).map_or("", |typed| typed.kind)
}

/// The upstream call's failure, already family-neutral.
#[derive(Debug, thiserror::Error)]
pub(super) enum UpstreamFailure {
    /// A body read or connect error, stripped of detail.
    #[error("the model provider could not be reached")]
    Transport,
    /// The stream went quiet past the idle allowance.
    #[error("the model provider's stream went idle")]
    Idle,
    /// The stream was not well-formed SSE.
    #[error("the model provider's stream was malformed")]
    Malformed,
    /// A buffered answer grew past the body's 32 MiB ceiling.
    #[error("the model provider's answer exceeded 32 MiB")]
    TooLarge,
    /// The vendor answered a non-success status; `retry_after` is the wait
    /// its `Retry-After` named, when it did.
    #[error("the model provider answered HTTP {status}")]
    Status {
        status: u16,
        retry_after: Option<u32>,
    },
}

impl UpstreamFailure {
    /// The family-neutral failure this surfaces as.
    pub(super) fn into_failure(self) -> Failure {
        match self {
            Self::Status {
                status: 429,
                retry_after,
            } => {
                let mut failure = Failure::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    "the model provider is rate limiting this account".to_owned(),
                );
                failure.retry_after = retry_after;
                failure
            }
            Self::Status { status, .. } => {
                let safe = match StatusCode::from_u16(status) {
                    Ok(code) if code.is_client_error() => StatusCode::BAD_REQUEST,
                    _ => StatusCode::BAD_GATEWAY,
                };
                Failure::new(
                    safe,
                    "api_error",
                    "the model provider refused the request".to_owned(),
                )
            }
            Self::Idle => Failure::new(
                StatusCode::GATEWAY_TIMEOUT,
                "api_error",
                "the model provider's stream went silent".to_owned(),
            ),
            Self::TooLarge => Failure::new(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "the model provider's answer exceeded 32 MiB".to_owned(),
            ),
            Self::Transport | Self::Malformed => Failure::new(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "the model provider could not be reached or answered badly".to_owned(),
            ),
        }
    }
}

fn transport(_error: impl core::fmt::Display) -> Failure {
    Failure::new(
        StatusCode::BAD_GATEWAY,
        "api_error",
        "the model provider could not be reached or answered badly".to_owned(),
    )
}

/// One upstream call with the credential's `401` affordance: post the
/// body, and on a `401` report the rejected version once — a rotation
/// may replay the request, a still-current bearer may not. The answer's
/// status arrives inside the same idle window as a stream's events.
pub(super) async fn post(
    core: &Core,
    path: &str,
    body: Bytes,
    sse: bool,
) -> Result<zenwave::Response, Failure> {
    // The base is fixed at construction — production names the vendor
    // origin; tests name a loopback fake. Either way it is this
    // session's, never a request's.
    let url = format!("{}{}", core.upstream, path);
    let mut replays = 0;
    loop {
        let grant = core.access.credential().await?;
        let mut client = zenwave::client().disable_redirect();
        let mut request = client
            .post(&url)
            .map_err(transport)?
            .bearer_auth(grant.access_token.clone())
            .header("content-type", "application/json")
            .map_err(transport)?;
        if sse {
            request = request
                .header("accept", "text/event-stream")
                .map_err(transport)?;
        }
        if core.provider == ModelProvider::OpenAi {
            if let Some(account_id) = grant.account_id.as_deref() {
                request = request
                    .header("ChatGPT-Account-Id", account_id)
                    .map_err(transport)?;
            }
            request = request
                .header("originator", "flyco")
                .and_then(|r| r.header("session-id", core.session.to_string()))
                .map_err(transport)?;
        }
        let response =
            match tokio::time::timeout(UPSTREAM_IDLE, request.bytes_body(body.to_vec())).await {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => return Err(transport(error)),
                Err(_) => {
                    return Err(Failure::new(
                        StatusCode::GATEWAY_TIMEOUT,
                        "api_error",
                        "the model provider took too long to answer".to_owned(),
                    ));
                }
            };
        if response.status().as_u16() != 401 {
            return Ok(response);
        }
        if replays > 0 {
            // A second 401 on the rotated bearer stops here — the grant
            // is invalidated and cooled down, never a control-plane
            // loop.
            core.access.refused_again(&grant.version).await;
            return Ok(response);
        }
        replays += 1;
        match core.access.rejected(&grant.version).await {
            Ok(Some(_rotated)) => {}
            Ok(None) => return Ok(response),
            Err(failure) => return Err(failure),
        }
    }
}

/// A non-success upstream status, as a refusal the harness can read.
pub(super) fn status_failure(response: &zenwave::Response) -> Failure {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok());
    UpstreamFailure::Status {
        status,
        retry_after,
    }
    .into_failure()
}

/// `body` as a stream of `Bytes` — the server's outbound body frames.
fn frames(body: zenwave::Body) -> impl Stream<Item = Result<Bytes, UpstreamFailure>> + 'static {
    futures_util::stream::try_unfold(Box::pin(body), |mut stream| async move {
        let frame = match tokio::time::timeout(UPSTREAM_IDLE, stream.next()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(_error))) => return Err(UpstreamFailure::Transport),
            Ok(None) => return Ok(None),
            Err(_) => return Err(UpstreamFailure::Idle),
        };
        Ok(Some((frame.as_data().cloned().unwrap_or_default(), stream)))
    })
}

/// All of a non-streaming body's bytes, bound to the request body's own
/// 32 MiB ceiling — compact and `/tokenize-text` answers are buffered.
pub(super) async fn bounded(body: zenwave::Body) -> Result<Vec<u8>, UpstreamFailure> {
    let mut out = Vec::new();
    let mut stream = Box::pin(frames(body));
    while let Some(frame) = stream.next().await {
        out.extend_from_slice(&frame?);
        if out.len() > MAX_BODY_BYTES {
            return Err(UpstreamFailure::TooLarge);
        }
    }
    Ok(out)
}

/// `body` as parsed SSE events — comments and non-data lines are the
/// parser's, a malformed stream is a failure, and an idle stream times
/// out. End-of-stream without a terminal event is not malformed at this
/// layer; the caller decides whether truncation is an answer.
pub(super) fn sse_events(
    body: zenwave::Body,
) -> impl Stream<Item = Result<SseEvent, UpstreamFailure>> + 'static {
    let bytes = frames(body).map_err(|failure| match failure {
        UpstreamFailure::Idle => io::Error::from(io::ErrorKind::TimedOut),
        _ => io::Error::other("upstream read failed"),
    });
    let events = bytes.eventsource();
    futures_util::stream::try_unfold(Box::pin(events), |mut stream| async move {
        match stream.next().await {
            Some(Ok(event)) => Ok(Some((
                SseEvent {
                    event: event.event,
                    data: event.data,
                },
                stream,
            ))),
            Some(Err(eventsource_stream::EventStreamError::Transport(error))) => {
                match error.kind() {
                    io::ErrorKind::TimedOut => Err(UpstreamFailure::Idle),
                    _ => Err(UpstreamFailure::Transport),
                }
            }
            Some(Err(_error)) => Err(UpstreamFailure::Malformed),
            None => Ok(None),
        }
    })
}

/// One complete SSE block's `event` name and joined `data`.
fn block_fields(block: &str) -> (&str, String) {
    let mut event = "";
    let mut data = String::new();
    for line in block.lines() {
        if let Some(name) = line.strip_prefix("event:") {
            event = name.trim();
        } else if let Some(chunk) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(chunk.strip_prefix(' ').unwrap_or(chunk));
        }
        // Comments (`: ping`), `id:` and `retry:` are ignored.
    }
    (event, data)
}

/// The dispatch kind of one complete block — like [`SseEvent::kind`].
fn block_kind<'a>(event: &'a str, data: &'a str) -> &'a str {
    if event.is_empty() || event == "message" {
        data_type(data)
    } else {
        event
    }
}

/// The boundary at or after `from` — `"\n\n"` under LF framing or the
/// `"\n\r\n"` a CRLF-framed separator leaves behind — as a (start, end)
/// pair indexing `buffer`.
const fn event_boundary(buffer: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index + 1 < buffer.len() {
        if buffer[index] == b'\n' && buffer[index + 1] == b'\n' {
            return Some((index, index + 2));
        }
        if index + 2 < buffer.len()
            && buffer[index] == b'\n'
            && buffer[index + 1] == b'\r'
            && buffer[index + 2] == b'\n'
        {
            return Some((index, index + 3));
        }
        index += 1;
    }
    None
}

/// Upstream bytes, forwarded chunk by chunk, with the synthetic error
/// event appended when the stream ends before its terminal event. The
/// terminal scan inspects complete SSE blocks — `event:` fields or a
/// data-only `type` — so a text delta quoting `response.completed` is
/// not an answer. A `data: [DONE]` sentinel ends the stream only after
/// a completed/incomplete event already did the naming.
pub(super) fn relay_sse(
    body: zenwave::Body,
) -> impl Stream<Item = Result<Bytes, io::Error>> + 'static {
    struct Relay {
        frames: std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, UpstreamFailure>> + Send>>,
        /// The unscanned tail — at most one partial event block.
        partial: Vec<u8>,
        /// Where the boundary search resumes inside `partial`.
        scan_at: usize,
        /// A completed/incomplete event named the end already.
        saw_completion: bool,
        /// The terminal event passed through; the relay may stop reading.
        finished: bool,
    }

    let state = Relay {
        frames: Box::pin(frames(body)),
        partial: Vec::new(),
        scan_at: 0,
        saw_completion: false,
        finished: false,
    };

    try_unfold(state, |mut state| async move {
        if state.finished {
            // The terminal event passed through; whatever frames were
            // already queued went first — upstream is done talking.
            return Ok(None);
        }
        if let Some(Ok(frame)) = state.frames.next().await {
            state.partial.extend_from_slice(&frame);
            if state.partial.len() > MAX_BODY_BYTES {
                // One event cannot be 32 MiB of preamble; the relay
                // answers the truncation rather than keep buffering.
                state.finished = true;
                let mut marker = TRUNCATED_EVENT.as_bytes().to_vec();
                marker.splice(0..0, frame.iter().copied().chain(b"\n\n".iter().copied()));
                return Ok(Some((Bytes::from(marker), state)));
            }
            // Scan complete blocks only, resuming where the last scan
            // stopped so a giant fragmented event does not rescan.
            let mut consumed = 0usize;
            let mut from = state.scan_at;
            while let Some((start, end)) = event_boundary(&state.partial, from) {
                let block = String::from_utf8_lossy(&state.partial[consumed..start]);
                let (event, data) = block_fields(&block);
                if data.trim() == "[DONE]" {
                    state.finished = state.saw_completion;
                } else {
                    let kind = block_kind(event, &data);
                    if kind == "response.completed" || kind == "response.incomplete" {
                        state.saw_completion = true;
                    }
                    if TERMINAL_MARKERS.contains(&kind) {
                        state.finished = true;
                    }
                }
                consumed = end;
                from = end;
            }
            state.partial.drain(..consumed);
            // No boundary found: resume near where the search stopped.
            state.scan_at = state.partial.len().saturating_sub(3);
            Ok(Some((frame, state)))
        } else {
            // Reached only while unfinished: EOF or a broken read
            // without a terminal event is a truncation, never a
            // clean end. A mid-event cut needs the boundary so the
            // marker reads as its own block.
            let mut marker = TRUNCATED_EVENT.to_owned();
            if !state.partial.is_empty() {
                marker.insert_str(0, "\n\n");
            }
            state.finished = true;
            Ok(Some((Bytes::from(marker), state)))
        }
    })
}
