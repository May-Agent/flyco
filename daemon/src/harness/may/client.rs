//! HTTP over the session-local May daemon's unix socket.
//!
//! Every call is one fresh `http1` handshake — the socket is local, a
//! pooled connection buys nothing, and a client that holds no long-lived
//! connection cannot leak one across a daemon restart. Answers are
//! bounded JSON; except for typed ACP choices, a non-success returns the status only — the body of an
//! error page is free-form and is the one thing this surface never logs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use eventsource_stream::Eventsource as _;
use flyco_core::may::{
    MayAcpChoice, MayAcpDraft, MayCacheMiss, MayCacheMissCause, MayExecution, MayMissCause,
    MayModelUsage, MayModes, MayPlan, MayRoleUsage, MayTruman, MayUsage, MayWallSplit,
};
use flyco_core::money::Usd;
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
use super::profiles::ApiOk;

/// The largest answer any endpoint here is allowed to give — session and
/// report bodies are kilobytes; the bound exists so a broken peer cannot
/// hold an unbounded buffer.
pub(super) const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// The bound on a context dump's text — the reply carrying it must fit
/// the relay's 1 MiB frame, so the read stops well short of it.
const MAX_DUMP_TEXT_BYTES: usize = 768 * 1024;

/// One request's whole budget, connect included.
pub(super) const REQUEST_BUDGET: Duration = Duration::from_secs(15);

/// The budget of a call that runs a generation on the session's model —
/// `btw`, `progress`, `compact`. May bounds that work at 60s; the call
/// gets the generation plus transport, and the room holding the user's
/// request gives up first if this runs any longer.
pub(super) const GENERATION_BUDGET: Duration = Duration::from_secs(65);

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
    /// handshake per call, under [`REQUEST_BUDGET`].
    pub(super) async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<Response<hyper::body::Incoming>, MayError> {
        tokio::time::timeout(REQUEST_BUDGET, self.request_open(method, path, body))
            .await
            .map_err(|_| MayError::TimedOut {
                context: "the request",
            })?
    }

    /// The request half of a call, with no deadline of its own — callers
    /// set the clock (`request` for the default, `call` for the actions).
    async fn request_open(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<Response<hyper::body::Incoming>, MayError> {
        self.request_open_typed(method, path, body, None).await
    }

    /// [`request_open`](Self::request_open) with a body content type —
    /// a raw upload is not JSON; every other caller keeps `None`.
    async fn request_open_typed(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
        content_type: Option<hyper::header::HeaderValue>,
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
            match (body.is_some(), content_type) {
                (true, Some(mime)) => {
                    builder = builder.header("content-type", mime);
                }
                (true, None) => {
                    builder = builder.header("content-type", "application/json");
                }
                (false, _) => {}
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
        call.await
    }

    /// One typed call under a single absolute deadline: connect, headers
    /// and body share `budget`, so the room's own wait is the only clock
    /// that bounds a generation.
    pub(super) async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<Bytes>,
        budget: Duration,
        context: &'static str,
    ) -> Result<T, MayError> {
        tokio::time::timeout(budget, async {
            let response = self.request_open(method, path, body).await?;
            let body =
                bounded_body_inner(required(response, context)?, context, MAX_RESPONSE_BYTES)
                    .await?;
            serde_json::from_slice(&body).map_err(|source| MayError::Malformed {
                context: "the daemon's answer did not parse",
                source,
            })
        })
        .await
        .map_err(|_| MayError::TimedOut { context })?
    }

    /// May uses 422 as a typed request for a model or mode. Decode just
    /// those fields; its free-form `error` never leaves the socket client.
    pub(super) async fn connect_acp(
        &self,
        draft: &MayAcpDraft,
    ) -> Result<Option<MayAcpChoice>, MayError> {
        let context = "connect ACP agent";
        let body = serde_json::to_vec(draft).map_err(|_| MayError::Config("invalid ACP draft"))?;
        // May probes the executable for 10s before its 60s trial.
        let budget = GENERATION_BUDGET + Duration::from_secs(10);
        tokio::time::timeout(budget, async {
            let response = self
                .request_open("POST", "/api/acp-agents", Some(body.into()))
                .await?;
            if response.status() == StatusCode::UNPROCESSABLE_ENTITY {
                let choice: MayAcpChoice = self.json(response, context).await?;
                if choice.valid.is_empty() || choice.valid.iter().any(|id| id.trim().is_empty()) {
                    return Err(MayError::Protocol(
                        "The agent offered no usable choices.".to_owned(),
                    ));
                }
                return Ok(Some(choice));
            }
            let ack: ApiOk = self.json(required(response, context)?, context).await?;
            if !ack.ok {
                return Err(MayError::Protocol(
                    "May refused the ACP connection.".to_owned(),
                ));
            }
            Ok(None)
        })
        .await
        .map_err(|_| MayError::TimedOut { context })?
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
        let session: ApiSession = self
            .json(required(response, "get session")?, "get session")
            .await?;
        if session.id != id {
            return Err(MayError::Protocol(format!(
                "the session read answered `{}`, not `{id}`",
                session.id
            )));
        }
        Ok(Some(session))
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

    /// `POST /api/sessions/{id}/actions/compact` — no focus: the
    /// focused call with `None` steers nothing.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the compact.
    pub async fn compact(&self, id: &str) -> Result<(), MayError> {
        self.compact_with_focus(id, None).await?;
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
        self.call("GET", &path, None, REQUEST_BUDGET, "context report")
            .await
    }

    /// `GET /api/sessions/{id}/outputs/preview?path=…` — the session's
    /// `outputs/` file as text. The dump is a Markdown transcript, so the
    /// answer is raw bytes rather than JSON; the bound keeps the relay
    /// frame the reply must fit.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses, the file is not
    /// text, or it outgrows [`MAX_DUMP_TEXT_BYTES`].
    pub async fn output_preview(&self, id: &str, path: &str) -> Result<String, MayError> {
        let encoded: String = url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
        let path = format!("/api/sessions/{id}/outputs/preview?path={encoded}");
        tokio::time::timeout(REQUEST_BUDGET, async {
            let response = self.request_open("GET", &path, None).await?;
            let bytes = bounded_body_inner(
                required(response, "output preview")?,
                "output preview",
                MAX_DUMP_TEXT_BYTES,
            )
            .await?;
            String::from_utf8(bytes.to_vec())
                .map_err(|_| MayError::Protocol("the context dump was not UTF-8 text".to_owned()))
        })
        .await
        .map_err(|_| MayError::TimedOut {
            context: "output preview",
        })?
    }

    /// `GET /api/sessions/{id}/usage` — the provider-usage report, no
    /// agent needed so it answers fast.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn usage(&self, id: &str) -> Result<UsageReportResponse, MayError> {
        let path = format!("/api/sessions/{id}/usage");
        self.call("GET", &path, None, REQUEST_BUDGET, "usage").await
    }

    /// `GET /api/sessions/{id}/runtime` — the modes readback: the state
    /// the session actually runs under, never what a patch asked for.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn runtime(&self, id: &str) -> Result<super::events::RuntimeSnapshot, MayError> {
        let path = format!("/api/sessions/{id}/runtime");
        self.call("GET", &path, None, REQUEST_BUDGET, "runtime")
            .await
    }

    /// The native rewind — `POST /api/sessions/{id}/actions/rewind`;
    /// answers the id of the first row the cut removed, which may sit
    /// above the requested prompt when hidden context precedes it.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] on any non-2xx — a `409` is May's own busy
    /// or unknown-entry refusal and stays authoritative.
    pub async fn rewind(&self, id: &str, entry_id: &str) -> Result<i64, MayError> {
        let body = serde_json::to_vec(&serde_json::json!({ "entryId": entry_id }))
            .map_err(|error| MayError::Internal(error.to_string()))?;
        self.call(
            "POST",
            &format!("/api/sessions/{id}/actions/rewind"),
            Some(body.into()),
            REQUEST_BUDGET,
            "rewind",
        )
        .await
    }

    /// `GET /api/sessions/{id}/queue` — the session's pending user
    /// messages, immediate first then queued.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn queue(&self, id: &str) -> Result<super::turns::WireQueuePage, MayError> {
        let path = format!("/api/sessions/{id}/queue");
        self.call("GET", &path, None, REQUEST_BUDGET, "queue").await
    }

    /// `PUT /api/flyco/budget` — the daemon's shared gate. The ack must
    /// echo the asked state; anything else is a protocol fault.
    pub(super) async fn set_budget_paused(&self, paused: bool) -> Result<(), MayError> {
        #[derive(serde::Deserialize)]
        struct Ack {
            paused: bool,
        }
        let body = serde_json::to_vec(&serde_json::json!({ "paused": paused }))
            .map_err(|error| MayError::Internal(error.to_string()))?;
        let ack: Ack = self
            .call(
                "PUT",
                "/api/flyco/budget",
                Some(Bytes::from(body)),
                REQUEST_BUDGET,
                "budget",
            )
            .await?;
        if ack.paused == paused {
            Ok(())
        } else {
            Err(MayError::Protocol(
                "the daemon's budget answer disagreed with the gate".to_owned(),
            ))
        }
    }

    /// `POST /api/sessions/{id}/turns` — one message, delivered the way
    /// `body.mode` says. The response's runtime carries the new queue.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn send_turn(
        &self,
        id: &str,
        body: &super::turns::WireTurnBody<'_>,
    ) -> Result<super::turns::WireRuntimeQueues, MayError> {
        let body =
            serde_json::to_vec(body).map_err(|error| MayError::Internal(error.to_string()))?;
        let path = format!("/api/sessions/{id}/turns");
        self.call(
            "POST",
            &path,
            Some(body.into()),
            REQUEST_BUDGET,
            "send turn",
        )
        .await
    }

    /// `DELETE /api/sessions/{id}/queue/{entry}` — drop one pending
    /// entry by its native id. The response's runtime is the authority
    /// the removal is verified against.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn remove_queue_entry(
        &self,
        id: &str,
        entry_id: i64,
    ) -> Result<super::turns::WireRuntimeQueues, MayError> {
        let path = format!("/api/sessions/{id}/queue/{entry_id}");
        self.call("DELETE", &path, None, REQUEST_BUDGET, "remove queued")
            .await
    }

    /// `POST /api/sessions/{id}/attachments` — the raw bytes under the
    /// declared MIME, never JSON. Returns the attachment record clients
    /// send with a message.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn upload_attachment(
        &self,
        id: &str,
        name: &str,
        media_type: &hyper::header::HeaderValue,
        bytes: Bytes,
    ) -> Result<super::turns::WireAttachment, MayError> {
        let name = url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>();
        let path = format!("/api/sessions/{id}/attachments?name={name}");
        let context = "upload attachment";
        tokio::time::timeout(REQUEST_BUDGET, async {
            let response = self
                .request_open_typed("POST", &path, Some(bytes), Some(media_type.clone()))
                .await?;
            let body =
                bounded_body_inner(required(response, context)?, context, MAX_RESPONSE_BYTES)
                    .await?;
            serde_json::from_slice(&body).map_err(|source| MayError::Malformed { context, source })
        })
        .await
        .map_err(|_| MayError::TimedOut { context })?
    }

    /// `GET /api/sessions/{id}/transcript` — one page of the stored
    /// conversation, optionally older than `before`.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn transcript(
        &self,
        id: &str,
        before: Option<i64>,
    ) -> Result<super::turns::WireTranscriptPage, MayError> {
        let before = before.map_or_else(String::new, |row| format!("&before={row}"));
        let path = format!("/api/sessions/{id}/transcript?limit=30{before}");
        self.call("GET", &path, None, REQUEST_BUDGET, "transcript")
            .await
    }

    /// The session's modes, as [`runtime`](Self::runtime) reports them.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn modes(&self, id: &str) -> Result<MayModes, MayError> {
        Ok(self.runtime(id).await?.modes())
    }

    /// `PATCH /api/sessions/{id}` — May answers the patched session
    /// itself, so the readback is the response, checked field-by-field
    /// by the caller rather than assumed. Returns `Upstream` on a
    /// refusal (`409` busy, `404` unknown).
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses, fails the call, or
    /// answers a session other than the one patched.
    pub async fn patch_session(
        &self,
        id: &str,
        update: &SessionPatch,
    ) -> Result<ApiSession, MayError> {
        let body =
            serde_json::to_vec(update).map_err(|error| MayError::Internal(error.to_string()))?;
        let path = format!("/api/sessions/{id}");
        let patched: ApiSession = self
            .call(
                "PATCH",
                &path,
                Some(body.into()),
                REQUEST_BUDGET,
                "patch session",
            )
            .await?;
        if patched.id != id {
            return Err(MayError::Protocol(format!(
                "the session PATCH answered `{}`, not `{id}`",
                patched.id
            )));
        }
        Ok(patched)
    }

    /// `POST /api/sessions/{id}/actions/btw` — the side question runs a
    /// generation, so it gets [`GENERATION_BUDGET`].
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn btw(&self, id: &str, question: &str) -> Result<BtwResponse, MayError> {
        let body = serde_json::to_vec(&serde_json::json!({
            "messages": [{"role": "user", "content": question}],
        }))
        .map_err(|error| MayError::Internal(error.to_string()))?;
        let path = format!("/api/sessions/{id}/actions/btw");
        self.call("POST", &path, Some(body.into()), GENERATION_BUDGET, "btw")
            .await
    }

    /// `POST /api/sessions/{id}/actions/progress` — a generation under
    /// [`GENERATION_BUDGET`].
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn progress(&self, id: &str) -> Result<ProgressResponse, MayError> {
        let path = format!("/api/sessions/{id}/actions/progress");
        self.call(
            "POST",
            &path,
            Some(Bytes::from_static(b"{}")),
            GENERATION_BUDGET,
            "progress",
        )
        .await
    }

    /// `POST /api/sessions/{id}/actions/recap` — only *starts* the
    /// generation; the card itself arrives as a `session_recap` frame
    /// on the event stream.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses (a turn is running)
    /// or answers unparseably.
    pub async fn recap(&self, id: &str) -> Result<RecapResponse, MayError> {
        let path = format!("/api/sessions/{id}/actions/recap");
        self.call(
            "POST",
            &path,
            Some(Bytes::from_static(b"{}")),
            REQUEST_BUDGET,
            "recap",
        )
        .await
    }

    /// `POST /api/sessions/{id}/actions/context-dump` — writes the
    /// assembled context to the session's outputs dir.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn context_dump(&self, id: &str) -> Result<ContextDumpResponse, MayError> {
        let path = format!("/api/sessions/{id}/actions/context-dump");
        self.call(
            "POST",
            &path,
            Some(Bytes::from_static(b"{}")),
            REQUEST_BUDGET,
            "context dump",
        )
        .await
    }

    /// `POST /api/sessions/{id}/actions/compact` with an optional focus —
    /// waits on the agent's compaction, so [`GENERATION_BUDGET`].
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses (busy agent) or
    /// answers unparseably.
    pub async fn compact_with_focus(
        &self,
        id: &str,
        focus: Option<&str>,
    ) -> Result<CompactActionResponse, MayError> {
        let body = serde_json::to_vec(&serde_json::json!({ "focus": focus }))
            .map_err(|error| MayError::Internal(error.to_string()))?;
        let path = format!("/api/sessions/{id}/actions/compact");
        self.call(
            "POST",
            &path,
            Some(body.into()),
            GENERATION_BUDGET,
            "compact",
        )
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
        Ok(eventsource_stream(response))
    }
}

/// A verified SSE response → the typed frame stream both the session's
/// `events` and the daemon-wide `swarm` subscription consume.
pub(super) fn eventsource_stream(response: Response<hyper::body::Incoming>) -> EventStream {
    let stream = response
        .into_body()
        .into_data_stream()
        .map_err(|error| MayError::Stream(format!("the event stream broke: {error}")))
        .eventsource();
    Box::pin(stream.filter_map(|event| async move {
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
    }))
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

// ── The side-action answers (`/api/sessions/{id}/actions/*`, `usage`) ──
//
// camelCase, exactly as the May daemon serializes them; the wire form
// the control plane carries is the snake_case `flyco_core::may` type
// each maps to.

/// `POST .../actions/btw` — the side answer.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BtwResponse {
    /// The answer.
    pub answer: String,
}

/// `POST .../actions/progress` — May's `ProgressReport`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressResponse {
    /// Items finished.
    pub done: u32,
    /// Items in all.
    pub total: u32,
    /// Finished work waiting only to land.
    pub waiting_to_land: Vec<String>,
    /// Work blocked on something other than the user.
    pub waiting_on_other: Vec<String>,
    /// Work nobody has started.
    pub not_started: Vec<String>,
    /// Work blocked on the user.
    pub waiting_on_user: Vec<String>,
}

/// `POST .../actions/recap` — whether the generation started.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapResponse {
    /// `false` on an empty session — nothing to recap.
    pub started: bool,
}

/// `POST .../actions/context-dump` — where it was written.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextDumpResponse {
    /// The file the dump landed in.
    pub path: String,
    /// Messages it holds.
    pub message_count: u64,
}

/// `POST .../actions/compact` — the compaction's outcome.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactActionResponse {
    /// Whether anything was compacted.
    pub compacted: bool,
    /// Messages folded into the summary.
    pub messages_compacted: u64,
    /// Messages kept verbatim.
    pub messages_remaining: u64,
    /// The summary, when one was produced.
    pub summary: Option<String>,
}

/// `GET .../usage` — May's `SessionUsageReport`, floats and all; the wire
/// form converts costs to exact microdollars.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReportResponse {
    /// Session the report covers.
    pub session_id: String,
    /// Sum of provider request wall times, milliseconds.
    pub api_ms: u64,
    /// Session age, milliseconds.
    pub wall_ms: u64,
    /// Where the wall clock went.
    pub split: WallSplitResponse,
    /// Total known cost in USD.
    pub total_cost_usd: Option<f64>,
    /// Per-model breakdown.
    pub models: Vec<ModelUsageResponse>,
    /// Per-role breakdown (`lead`/`sidekick`) — Fusion sessions only.
    #[serde(default)]
    pub roles: Vec<RoleUsageResponse>,
    /// Cache misses by cause.
    pub cache_miss_causes: Vec<MissCauseResponse>,
    /// The newest misses.
    pub recent_cache_misses: Vec<MissRowResponse>,
}

/// May's `WallClockSplit`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_field_names,
    reason = "the fields' names are May's own — the unit suffix is the API's"
)]
pub struct WallSplitResponse {
    /// Provider requests in flight.
    pub api_ms: u64,
    /// Tool calls running.
    pub tools_ms: u64,
    /// Waiting on the user.
    pub user_wait_ms: u64,
    /// None of the above.
    pub idle_ms: u64,
}

/// May's `ModelUsageRow`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageResponse {
    /// Model id as the provider reported it.
    pub model: String,
    /// Requests made.
    pub requests: u64,
    /// Input tokens.
    pub prompt_tokens: u64,
    /// Completion tokens.
    pub completion_tokens: u64,
    /// Input served from the provider cache.
    pub cache_read_tokens: u64,
    /// Written to the provider cache.
    pub cache_write_tokens: u64,
    /// Provider wall time, milliseconds.
    pub api_ms: u64,
    /// Requests that read less cache than the previous left.
    pub cache_misses: u64,
    /// Cached tokens those requests did not read.
    pub cache_miss_tokens: u64,
    /// Cost when the model's pricing is known.
    pub cost_usd: Option<f64>,
    /// Cache-refresh requests.
    #[serde(default)]
    pub keep_warm_requests: u64,
}

/// May's `CacheMissCauseRow`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissCauseResponse {
    /// The cause — the wire's own vocabulary already matches May's.
    pub cause: MayCacheMissCause,
    /// How many requests missed for it.
    pub misses: u64,
    /// Cached tokens they did not read.
    pub missed_tokens: u64,
}

/// May's `CacheMissRow`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissRowResponse {
    /// When the request's usage arrived (ISO 8601).
    pub timestamp: String,
    /// Model targeted.
    pub model: String,
    /// The cause.
    pub cause: MayCacheMissCause,
    /// Cached tokens not read.
    pub missed_tokens: u64,
    /// Time since the previous request on its route, ms.
    pub gap_ms: u64,
    /// Kind of the first prefix block changed.
    pub diverged_kind: Option<String>,
    /// Its message index.
    pub diverged_index: Option<u64>,
}

/// May's `SessionPatch` — every field optional, so a body names only
/// what one action changes; `truman`/`reasoning_effort` are tri-state
/// (`Some(None)` serializes `null`, which clears).
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPatch {
    /// New model binding, `flyco::<id>` qualified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort — `Some(None)` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[expect(
        clippy::option_option,
        reason = "the wire needs all three: absent leaves it, null clears it, a value sets it"
    )]
    pub reasoning_effort: Option<Option<String>>,
    /// New plan-mode state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_state: Option<MayPlan>,
    /// New execution mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<MayExecution>,
    /// Truman tri-state — `Some(None)` disables, `Some(Some(_))` sets.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[expect(
        clippy::option_option,
        reason = "the wire needs all three: absent leaves it, null disables it, a config sets it"
    )]
    pub truman: Option<Option<MayTruman>>,
    /// One-way memory disable — only ever `Some(true)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_off: Option<bool>,
    /// Unattended approvals.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
    /// The session's archive flag — May's own, settled by the native
    /// route (unpinning and folder cleanup are its side effects).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// The session's display title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Pinned in its profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    /// Folder placement — `Some(None)` clears to top level,
    /// `Some(Some(_))` places.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[expect(
        clippy::option_option,
        reason = "the wire needs all three: absent leaves it, null clears it, an id places"
    )]
    pub folder_id: Option<Option<String>>,
}

impl SessionPatch {
    /// The patch a checkpoint-restore reapplies: every mode field at
    /// once — model and effort are the config's, never the dump's.
    #[must_use]
    pub fn of_modes(modes: &MayModes) -> Self {
        Self {
            plan_state: Some(modes.plan),
            execution_mode: Some(modes.execution.clone()),
            truman: Some(modes.truman.clone()),
            // One-way on May's side too: the record is only ever `true`.
            memory_off: modes.memory_off.then_some(true),
            // Unattended approvals are flyco's policy boundary, never
            // state a checkpoint migrates: a recorded `true` is replayed
            // as `false`, always.
            yolo: Some(false),
            ..Self::default()
        }
    }
}

/// May's `RoleUsageSummary` — one Fusion role's usage inside the report.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleUsageResponse {
    /// The role label (`lead`/`sidekick`).
    pub role: String,
    /// Requests the role made, keep-warm refreshes included.
    pub requests: u64,
    /// Input tokens.
    pub prompt_tokens: u64,
    /// Completion tokens.
    pub completion_tokens: u64,
    /// Input served from the provider cache.
    pub cache_read_tokens: u64,
    /// Written to the provider cache.
    pub cache_write_tokens: u64,
    /// Provider wall time, milliseconds.
    pub api_ms: u64,
    /// Cost when the role's models' pricing is known.
    pub cost_usd: Option<f64>,
    /// Cache-refresh requests.
    #[serde(default)]
    pub keep_warm_requests: u64,
    /// Per-model breakdown within the role.
    pub models: Vec<ModelUsageResponse>,
}

// ── The daemon's answers → the wire's core types ──

/// float dollars → exact microdollars. A negative or NaN cost is a
/// protocol fault — reported, never silently dropped.
#[expect(
    clippy::cast_possible_truncation,
    reason = "guarded: only finite non-negative costs reach the saturating cast"
)]
#[expect(
    clippy::cast_sign_loss,
    reason = "guarded: only finite non-negative costs reach the cast"
)]
fn usd_of(usd: Option<f64>) -> Result<Option<Usd>, MayError> {
    match usd {
        None => Ok(None),
        Some(value) if value.is_finite() && value >= 0.0 => {
            Ok(Some(Usd::from_micros((value * 1_000_000.0).round() as u64)))
        }
        Some(_) => Err(MayError::Protocol(
            "the session's daemon reported an invalid cost".to_owned(),
        )),
    }
}

/// One `ModelUsageRow` → the wire's exact-integer form.
fn model_usage(m: ModelUsageResponse) -> Result<MayModelUsage, MayError> {
    Ok(MayModelUsage {
        model: m.model,
        requests: m.requests,
        prompt_tokens: m.prompt_tokens,
        completion_tokens: m.completion_tokens,
        cache_read_tokens: m.cache_read_tokens,
        cache_write_tokens: m.cache_write_tokens,
        api_ms: m.api_ms,
        cache_misses: m.cache_misses,
        cache_miss_tokens: m.cache_miss_tokens,
        cost: usd_of(m.cost_usd)?,
        keep_warm_requests: m.keep_warm_requests,
    })
}

impl TryFrom<UsageReportResponse> for MayUsage {
    type Error = MayError;

    fn try_from(r: UsageReportResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            session_id: r.session_id,
            api_ms: r.api_ms,
            wall_ms: r.wall_ms,
            split: MayWallSplit {
                api_ms: r.split.api_ms,
                tools_ms: r.split.tools_ms,
                user_wait_ms: r.split.user_wait_ms,
                idle_ms: r.split.idle_ms,
            },
            total_cost: usd_of(r.total_cost_usd)?,
            models: r
                .models
                .into_iter()
                .map(model_usage)
                .collect::<Result<Vec<_>, MayError>>()?,
            roles: r
                .roles
                .into_iter()
                .map(|role| {
                    Ok(MayRoleUsage {
                        role: role.role,
                        requests: role.requests,
                        prompt_tokens: role.prompt_tokens,
                        completion_tokens: role.completion_tokens,
                        cache_read_tokens: role.cache_read_tokens,
                        cache_write_tokens: role.cache_write_tokens,
                        api_ms: role.api_ms,
                        cost: usd_of(role.cost_usd)?,
                        keep_warm_requests: role.keep_warm_requests,
                        models: role
                            .models
                            .into_iter()
                            .map(model_usage)
                            .collect::<Result<Vec<_>, MayError>>()?,
                    })
                })
                .collect::<Result<Vec<_>, MayError>>()?,
            cache_miss_causes: r
                .cache_miss_causes
                .into_iter()
                .map(|c| MayMissCause {
                    cause: c.cause,
                    misses: c.misses,
                    missed_tokens: c.missed_tokens,
                })
                .collect(),
            recent_cache_misses: r
                .recent_cache_misses
                .into_iter()
                .map(|m| MayCacheMiss {
                    timestamp: m.timestamp,
                    model: m.model,
                    cause: m.cause,
                    missed_tokens: m.missed_tokens,
                    gap_ms: m.gap_ms,
                    diverged_kind: m.diverged_kind,
                    diverged_index: m.diverged_index,
                })
                .collect(),
        })
    }
}

/// `GET /api/sessions/{id}` — the pieces the driver reads: the `?after=`
/// cursor, the model for a sanity check, and the flat runtime snapshot
/// pending waits live in.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiSession {
    /// The session id, echoed back.
    pub id: String,
    /// The model the session runs, provider-qualified (`flyco::<id>`) —
    /// required on May v0.1.1: a session doc without one is not an
    /// `ApiSession` this driver can resume.
    pub model: String,
    /// The per-session reasoning-effort override — absent when none is
    /// set, so a stale value the account does not select is visible,
    /// not guessed.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// The cursor `/api/sessions/{id}/events` resumes after.
    #[serde(default)]
    pub cursor: Option<String>,
    /// The profile the session belongs to — absent on a profile-less
    /// row.
    #[serde(default)]
    pub profile_id: Option<String>,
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
    /// Companion role breakdowns — a Fusion sidekick's own window —
    /// when the session runs paired.
    #[serde(default)]
    pub roles: Vec<RoleContextReport>,
}

/// May's `RoleContextReport` — one companion role's nested report.
#[derive(Debug, serde::Deserialize)]
pub struct RoleContextReport {
    /// Role label (`sidekick`).
    pub role: String,
    /// The role's own window breakdown.
    pub report: Box<ContextReport>,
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
pub(super) fn required(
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
/// an unbounded buffer. The read itself carries no clock: the caller's
/// own deadline bounds it (`request`/`call` for the callers that take a
/// full response, this wrapper's [`REQUEST_BUDGET`] for the rest).
async fn bounded_body(
    response: Response<hyper::body::Incoming>,
    context: &'static str,
) -> Result<Bytes, MayError> {
    tokio::time::timeout(
        REQUEST_BUDGET,
        bounded_body_inner(response, context, MAX_RESPONSE_BYTES),
    )
    .await
    .map_err(|_| {
        MayError::Stream(format!(
            "{context}: the daemon's answer took too long to read"
        ))
    })?
}

/// [`bounded_body`] without a clock — inside an outer deadline like
/// `call`'s, or bounded to `max` bytes rather than the full allowance.
async fn bounded_body_inner(
    response: Response<hyper::body::Incoming>,
    context: &'static str,
    max: usize,
) -> Result<Bytes, MayError> {
    let limited = http_body_util::Limited::new(response.into_body(), max);
    limited
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .map_err(|error| {
            MayError::Stream(format!(
                "{context}: the daemon's answer could not be read ({error})"
            ))
        })
}
