//! HTTP over the session-local May daemon's unix socket.
//!
//! Every call is one fresh `http1` handshake — the socket is local, a
//! pooled connection buys nothing, and a client that holds no long-lived
//! connection cannot leak one across a daemon restart. Answers are
//! bounded JSON; a non-success returns the status only — the body of an
//! error page is free-form and is the one thing this surface never logs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use eventsource_stream::Eventsource as _;
use futures_util::StreamExt as _;
use futures_util::stream::{Stream, TryStreamExt as _};
use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use super::MayError;

/// The largest answer any endpoint here is allowed to give — session and
/// report bodies are kilobytes; the bound exists so a broken peer cannot
/// hold an unbounded buffer.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// One request's whole budget, connect included.
const REQUEST_BUDGET: Duration = Duration::from_secs(15);

/// The host header the unix-socket router answers — it serves a loopback
/// `Host` only.
const DAEMON_HOST: &str = "may-daemon";

/// The session's May daemon: the socket under its own home, plus the
/// request vocabulary the driver speaks.
#[derive(Debug, Clone)]
pub struct MayClient {
    socket: PathBuf,
}

impl MayClient {
    /// `socket` is `~/.may/daemon.sock` of the home the daemon was spawned
    /// with.
    #[must_use]
    pub const fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    /// The default socket under a May home.
    #[must_use]
    pub fn socket_in(home: &Path) -> PathBuf {
        home.join(".may").join("daemon.sock")
    }

    /// One request/response pair: a fresh unix connection and `http1`
    /// handshake per call.
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<Response<hyper::body::Incoming>, MayError> {
        let call = async {
            let stream =
                UnixStream::connect(&self.socket)
                    .await
                    .map_err(|source| MayError::Daemon {
                        context: "could not reach the session's daemon",
                        source,
                    })?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(|source| MayError::Daemon {
                        context: "the session's daemon refused the handshake",
                        source: std::io::Error::other(source),
                    })?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header("host", DAEMON_HOST);
            if body.is_some() {
                builder = builder.header("content-type", "application/json");
            }
            let request = builder
                .body(http_body_util::Full::new(body.unwrap_or_default()))
                .map_err(|_| MayError::Upstream {
                    context: "the request could not be built",
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                })?;
            sender
                .send_request(request)
                .await
                .map_err(|source| MayError::Daemon {
                    context: "the session's daemon dropped the request",
                    source: std::io::Error::other(source),
                })
        };
        tokio::time::timeout(REQUEST_BUDGET, call)
            .await
            .map_err(|_| MayError::Daemon {
                context: "the session's daemon took too long to answer",
                source: std::io::Error::from(std::io::ErrorKind::TimedOut),
            })?
    }

    /// `response` must be a success; the body is never read otherwise —
    /// an error page's text is free-form, and nothing here may log it.
    async fn json<T: DeserializeOwned>(
        &self,
        response: Response<hyper::body::Incoming>,
        context: &'static str,
    ) -> Result<T, MayError> {
        let body = bounded_body(response, context).await?;
        serde_json::from_slice(&body).map_err(|source| MayError::Malformed {
            context: "the daemon's answer did not parse",
            source,
        })
    }

    /// `GET /api/sessions` — the readiness probe: a success means the
    /// socket is bound and answering; the body is never read.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon does not answer or refuses.
    pub async fn probe(&self) -> Result<(), MayError> {
        let response = self.request("GET", "/api/sessions", None).await?;
        if response.status().is_success() {
            let _ = bounded_body(response, "probe").await;
            Ok(())
        } else {
            Err(MayError::Upstream {
                context: "probe",
                status: response.status(),
            })
        }
    }

    /// `POST /api/sessions` — the session's model is already provider-
    /// qualified (`flyco::<id>`).
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn create_session(&self, model: &str, cwd: &Path) -> Result<String, MayError> {
        #[derive(Serialize)]
        struct Body<'a> {
            model: &'a str,
            cwd: String,
        }
        let body = serde_json::to_vec(&Body {
            model,
            cwd: cwd.to_string_lossy().into_owned(),
        })
        .map_err(|error| MayError::Internal(error.to_string()))?;
        let response = self
            .request("POST", "/api/sessions", Some(body.into()))
            .await?;
        let created: CreatedSession = self
            .json(required(response, "/api/sessions")?, "create session")
            .await?;
        Ok(created.id)
    }

    /// `GET /api/sessions/{id}` — the session and the `?after=` cursor its
    /// event stream continues from. `None` when the daemon never knew it
    /// (the machine is new to this session).
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon fails or answers
    /// unparseably.
    pub async fn get_session(&self, id: &str) -> Result<Option<ApiSession>, MayError> {
        let path = format!("/api/sessions/{id}");
        let response = self.request("GET", &path, None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            // Drain politely — a pooled connection it is not, but the
            // socket still deserves a closed body.
            let _ = bounded_body(response, "get session").await;
            return Ok(None);
        }
        self.json(required(response, "get session")?, "get session")
            .await
            .map(Some)
    }

    /// `POST /api/sessions/{id}/turns` — `steer` interrupts the running
    /// turn, `start` runs the message now.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the turn.
    pub async fn post_turn(&self, id: &str, content: &str, steer: bool) -> Result<(), MayError> {
        #[derive(Serialize)]
        struct Body<'a> {
            content: &'a str,
            mode: &'a str,
        }
        let body = serde_json::to_vec(&Body {
            content,
            mode: if steer { "steer" } else { "start" },
        })
        .map_err(|error| MayError::Internal(error.to_string()))?;
        let path = format!("/api/sessions/{id}/turns");
        let response = self.request("POST", &path, Some(body.into())).await?;
        let _ = bounded_body(required(response, "post turn")?, "post turn").await?;
        Ok(())
    }

    /// `DELETE /api/sessions/{id}/turns/current`.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the interrupt.
    pub async fn interrupt(&self, id: &str) -> Result<(), MayError> {
        let path = format!("/api/sessions/{id}/turns/current");
        let response = self.request("DELETE", &path, None).await?;
        let _ = bounded_body(required(response, "interrupt")?, "interrupt").await?;
        Ok(())
    }

    /// `POST /api/sessions/{id}/actions/compact`.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the compact.
    pub async fn compact(&self, id: &str) -> Result<(), MayError> {
        let path = format!("/api/sessions/{id}/actions/compact");
        let response = self
            .request("POST", &path, Some(Bytes::from_static(b"{}")))
            .await?;
        let _ = bounded_body(required(response, "compact")?, "compact").await?;
        Ok(())
    }

    /// `GET /api/sessions/{id}/context-report`.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn context_report(&self, id: &str) -> Result<ContextReport, MayError> {
        let path = format!("/api/sessions/{id}/context-report");
        let response = self.request("GET", &path, None).await?;
        self.json(required(response, "context report")?, "context report")
            .await
    }

    /// `POST /api/interactions/{id}` — the pending request's id and its
    /// answer.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the answer.
    pub async fn respond_interaction(
        &self,
        interaction_id: &str,
        answer: &serde_json::Value,
    ) -> Result<(), MayError> {
        let body =
            serde_json::to_vec(answer).map_err(|error| MayError::Internal(error.to_string()))?;
        let path = format!("/api/interactions/{interaction_id}");
        let response = self.request("POST", &path, Some(body.into())).await?;
        let _ = bounded_body(
            required(response, "answer interaction")?,
            "answer interaction",
        )
        .await?;
        Ok(())
    }

    /// `GET /api/sessions/{id}/events?after=..&ownsTurn=true` — one SSE
    /// frame per daemon event, its `id` kept as the resume cursor.
    ///
    /// `ownsTurn=true` makes the disconnect close the running turn, which
    /// is what a daemon still up but a flycod gone away should do.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the subscribe.
    pub async fn events(&self, id: &str, after: Option<&str>) -> Result<EventStream, MayError> {
        let mut path = format!("/api/sessions/{id}/events?ownsTurn=true");
        if let Some(cursor) = after {
            path.push_str("&after=");
            path.push_str(
                &url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>(),
            );
        }
        let response = self.request("GET", &path, None).await?;
        let response = required(response, "subscribe events")?;
        let stream = response
            .into_body()
            .into_data_stream()
            .map_err(|error| MayError::Stream(format!("the event stream broke: {error}")))
            .eventsource();
        Ok(Box::pin(stream.filter_map(|event| async move {
            match event {
                Ok(event) => Some(Ok(Event {
                    kind: event.event,
                    data: event.data,
                    id: event.id,
                })),
                Err(eventsource_stream::EventStreamError::Transport(_)) => {
                    // Transport errors are surfaced by the byte stream
                    // above; a malformed block is the one parser failure
                    // worth a name.
                    None
                }
                Err(error) => Some(Err(MayError::Stream(format!(
                    "the event stream was malformed: {error}"
                )))),
            }
        })))
    }
}

/// The event stream's type at rest — boxed so the driver's struct does
/// not name the adapter stack.
pub type EventStream = std::pin::Pin<Box<dyn Stream<Item = Result<Event, MayError>> + Send>>;

/// One complete SSE block off the daemon's session stream.
#[derive(Debug)]
pub struct Event {
    /// The `event:` field — `session_turn`, `runtime.changed`, `reset`,
    /// and the session's other kinds.
    pub kind: String,
    /// The joined `data:` lines — a JSON object.
    pub data: String,
    /// The `id:` field — the `?after=` cursor this frame continues from.
    pub id: String,
}

/// `POST /api/sessions`' answer — the id the daemon gave the session.
#[derive(Debug, serde::Deserialize)]
pub struct CreatedSession {
    /// The session id the daemon issued.
    pub id: String,
}

/// `GET /api/sessions/{id}` — the pieces the driver reads: the `?after=`
/// cursor, the model for a sanity check, and the flat runtime snapshot
/// pending waits live in.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiSession {
    /// The session id, echoed back.
    pub id: String,
    /// The model the session runs, provider-qualified (`flyco::<id>`) —
    /// required on May v0.1.1: a session doc without one is not an
    /// `ApiSession` this driver can resume.
    pub model: String,
    /// The cursor `/api/sessions/{id}/events` resumes after.
    #[serde(default)]
    pub cursor: Option<String>,
    /// The runtime snapshot — `waitingPermission`/`waitingWorkspace`/
    /// `waitingAskUser` and the coarse state, exactly as
    /// `runtime.changed` carries them.
    #[serde(default)]
    pub runtime: Option<super::events::RuntimeSnapshot>,
}

/// `GET /api/sessions/{id}/context-report` — the pieces that map to a
/// [`flyco_core::ContextUsage`].
#[derive(Debug, serde::Deserialize)]
pub struct ContextReport {
    /// The model the window belongs to.
    pub model_id: String,
    /// The window's size.
    pub window_tokens: usize,
    /// How full it is.
    pub used_tokens: usize,
    /// The fill at which the loop compacts on its own.
    pub compact_start_tokens: usize,
    /// The harness's own grouping of what fills it.
    #[serde(default)]
    pub categories: Vec<ContextCategoryRow>,
}

/// One row of the report's `categories`.
#[derive(Debug, serde::Deserialize)]
pub struct ContextCategoryRow {
    /// The group's name.
    pub kind: String,
    /// Tokens it occupies.
    pub tokens: usize,
}

/// A non-success status as the error — status only, no body.
fn required(
    response: Response<hyper::body::Incoming>,
    context: &'static str,
) -> Result<Response<hyper::body::Incoming>, MayError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(MayError::Upstream {
            context,
            status: response.status(),
        })
    }
}

/// Reads `response`'s body with [`MAX_RESPONSE_BYTES`] the whole way —
/// a stream that outgrows it is a malformed answer, not a reason to hold
/// an unbounded buffer.
async fn bounded_body(
    response: Response<hyper::body::Incoming>,
    context: &'static str,
) -> Result<Bytes, MayError> {
    let limited = http_body_util::Limited::new(response.into_body(), MAX_RESPONSE_BYTES);
    match tokio::time::timeout(REQUEST_BUDGET, limited.collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(error)) => Err(MayError::Stream(format!(
            "{context}: the daemon's answer could not be read ({error})"
        ))),
        Err(_) => Err(MayError::Stream(format!(
            "{context}: the daemon's answer took too long to read"
        ))),
    }
}
