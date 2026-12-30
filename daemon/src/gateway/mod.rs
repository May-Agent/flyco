//! The session-local model gateway.
//!
//! One loopback HTTP endpoint per session, binding the harness's model
//! traffic to the credential this session was actually granted. The harness
//! talks `OpenAI` Responses (`/v1/responses`, including the encrypted
//! `compact` pass-through) or Anthropic Messages (`/v1/messages`) against
//! it; the gateway answers from the upstream vendor behind the grant the
//! control plane issued for *this* session, and nowhere else.
//!
//! Centralized renewal is what makes the daemon side small: the single-use
//! refresh token never leaves the control plane. The gateway holds only an
//! access token, fetched lazily through
//! [`HttpControlApi::model_access`](crate::control::rest::HttpControlApi::model_access),
//! renewed there when the vendor refuses it, and never written to disk or
//! a log.
//!
//! What the listener refuses is as important as what it serves:
//!
//! * **Loopback only** — the socket binds `127.0.0.1` and any peer that is
//!   not loopback is refused before a request is even parsed.
//! * **A fresh key per gateway** — every request carries
//!   `Authorization: Bearer <key>` or `x-api-key: <key>`, where the key is a
//!   fresh UUID minted at start. It is *not* the vendor credential and
//!   *not* the `fd_` daemon token, so a harness that leaks it leaks a
//!   localhost-only secret that dies with the session.
//! * **No browser-shaped traffic** — a request carrying an `Origin` header
//!   is refused outright, so a web page on the session's machine cannot
//!   drive the vendor account even if it could guess the port.
//! * **A fixed route table** — `GET /v1/models`, `POST /v1/responses`,
//!   `POST /v1/responses/compact`, `POST /v1/messages`, and
//!   `POST /v1/messages/count_tokens`. Nothing else, on any method.
//! * **A fixed upstream** — requests go only to the provider's own
//!   endpoint (`chatgpt.com` or `api.x.ai`), with an allowlist of headers
//!   the gateway itself sets; incoming headers are never forwarded, no
//!   redirects are followed, and no URL from a request body is fetched.
//!
//! Bodies are capped at Anthropic's documented 32 MiB request ceiling —
//! the tightest limit among the APIs proxied here — so a runaway harness
//! exhausts its own request, not the machine.

mod access;
mod launch;
mod messages;
mod refresh;
mod responses;
mod stream;

use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use flyco_core::{ModelChoice, ModelProvider, SessionId};
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::value::RawValue;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::config::ManagedChatGpt;
use crate::control::rest::HttpControlApi;

/// The fixed upstream for a ChatGPT-backed session.
const UPSTREAM_CHATGPT: &str = "https://chatgpt.com/backend-api/codex";
/// The fixed upstream for a Grok-backed session.
const UPSTREAM_XAI: &str = "https://api.x.ai/v1";

/// Anthropic's documented maximum request size; requests over it are
/// refused with `413` before a byte is parsed.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// The response body every route speaks: either a `Full` body for buffered
/// answers or a `StreamBody` for SSE, unified so `serve` stays a plain
/// `service_fn`.
type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, io::Error>;

pub use launch::start_for;

/// A running session-local model gateway.
///
/// `Drop` aborts the accept task; the connections it accepted are joined
/// on it, so they die with it.
pub struct Gateway {
    task: tokio::task::JoinHandle<()>,
    address: SocketAddr,
    key: String,
    /// The budget gate — only a May session flips it: `true` drops
    /// every accepted connection and refuses new ones until it clears.
    /// Other gateways never change it.
    pub(crate) paused: tokio::sync::watch::Sender<bool>,
    /// The listener's state — held only for tests, which reach the
    /// refresh guards through it; the accept task's own `Arc` is what
    /// keeps the state alive otherwise.
    #[cfg(test)]
    service: Arc<Service>,
}

#[cfg(test)]
impl Gateway {
    /// Ends the refresh listener's rotation dedup window, so a test's
    /// next renewal redeems rather than replaying the last grant.
    pub(crate) async fn force_refresh_renewal(&self) {
        if let Service::Refresh(refresh) = &*self.service {
            refresh.force_renewal().await;
        }
    }
}

impl core::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Gateway")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

/// Starting a gateway can only fail before it starts.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The loopback listener could not be bound.
    #[error("the model gateway could not bind 127.0.0.1: {0}")]
    Bind(#[source] io::Error),
    /// The bound listener did not report its own address.
    #[error("the model gateway could not learn its address: {0}")]
    Address(#[source] io::Error),
    /// The `[gateway]` selection disagrees with the driver's own tables —
    /// a provisioning bug, or a hand-written config that names a gateway
    /// without the settings the selection needs. Never a reason to reach
    /// for a native login.
    #[error("{0}")]
    Config(String),
}

impl Gateway {
    /// Binds the session's model gateway on loopback and starts serving.
    ///
    /// `api` is the daemon's control-plane client, already scoped to this
    /// session; `model` is the model the session selected — the only model
    /// this gateway will ever answer for — and the effort the selection
    /// named, applied centrally on every request rather than left to the
    /// harness's own levels.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError`] if the loopback listener cannot be bound.
    pub async fn start(
        api: HttpControlApi,
        session: SessionId,
        provider: ModelProvider,
        model: ModelChoice,
        may_models: Option<Vec<flyco_core::harness::ModelOption>>,
    ) -> Result<Self, GatewayError> {
        let upstream = match provider {
            ModelProvider::OpenAi => UPSTREAM_CHATGPT.to_owned(),
            ModelProvider::Xai => UPSTREAM_XAI.to_owned(),
        };
        Self::listen(api, session, provider, model, may_models, upstream).await
    }

    /// The constructor [`start`](Self::start) delegates to, with the
    /// upstream base URL overridable — only ever to a loopback fake, and
    /// only from tests.
    #[cfg(test)]
    pub(crate) async fn with_upstream(
        api: HttpControlApi,
        session: SessionId,
        provider: ModelProvider,
        model: ModelChoice,
        may_models: Option<Vec<flyco_core::harness::ModelOption>>,
        upstream: String,
    ) -> Result<Self, GatewayError> {
        Self::listen(api, session, provider, model, may_models, upstream).await
    }

    async fn listen(
        api: HttpControlApi,
        session: SessionId,
        provider: ModelProvider,
        model: ModelChoice,
        may_models: Option<Vec<flyco_core::harness::ModelOption>>,
        upstream: String,
    ) -> Result<Self, GatewayError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(GatewayError::Bind)?;
        let address = listener.local_addr().map_err(GatewayError::Address)?;
        let key = uuid::Uuid::new_v4().to_string();
        // A May session's model moves over its life — its grant is
        // authorized for the provider, like the managed listener's;
        // every other gateway's grant stays pinned to the one model it
        // opened with.
        let access = if may_models.is_some() {
            access::Access::managed_for(api, provider)
        } else {
            access::Access::new(api, provider, model.model.clone())
        };
        let service = Arc::new(Service::Inference(Core {
            access,
            session,
            provider,
            model,
            may_models,
            upstream,
            key: key.clone(),
        }));
        let (paused, pause_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(accept_loop(
            listener,
            address,
            Arc::clone(&service),
            pause_rx,
        ));
        Ok(Self {
            task,
            address,
            key,
            paused,
            #[cfg(test)]
            service,
        })
    }

    /// Binds a managed `ChatGPT` session's refresh listener on loopback:
    /// `POST /oauth/token` alone — the one route Codex's built-in renewer
    /// calls — and no inference surface at all. `capability` is the
    /// per-session secret `auth.json` presents as its refresh token; it
    /// is generated at launch, never leaves the machine, and is the only
    /// credential the listener accepts.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError`] if the loopback listener cannot be bound.
    pub async fn managed(
        api: HttpControlApi,
        managed: ManagedChatGpt,
        capability: String,
    ) -> Result<Self, GatewayError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(GatewayError::Bind)?;
        let address = listener.local_addr().map_err(GatewayError::Address)?;
        let service = Arc::new(Service::Refresh(refresh::Refresh::new(
            access::Access::managed(api),
            capability.clone(),
            managed.account_id.clone(),
            managed.version.clone(),
        )));
        let (paused, pause_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(accept_loop(
            listener,
            address,
            Arc::clone(&service),
            pause_rx,
        ));
        Ok(Self {
            task,
            address,
            key: capability,
            paused,
            #[cfg(test)]
            service,
        })
    }

    /// The `http://127.0.0.1:<port>` a harness is pointed at.
    #[must_use]
    pub fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The bearer a harness must present to this gateway — a fresh
    /// localhost key, never a vendor or control-plane credential.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Everything a connection task needs, shared by `Arc`: nothing inside
/// outlives the gateway, and the one mutable memo — the access grant —
/// owns its own single-flight.
struct Core {
    access: access::Access,
    session: SessionId,
    provider: ModelProvider,
    model: ModelChoice,
    /// The models a May session may run besides `model.model` — the
    /// bound account's catalog, frozen at launch. `None` on every other
    /// gateway, where `model.model` is the only model served.
    may_models: Option<Vec<flyco_core::harness::ModelOption>>,
    upstream: String,
    key: String,
}

/// What a listener serves. A plain gateway is inference alone — the
/// harness proxies through it — while a managed `ChatGPT` session's
/// listener is renewal alone: no model, no upstream, and no gateway key,
/// the session-local capability standing in for all three.
enum Service {
    Inference(Core),
    Refresh(refresh::Refresh),
}

/// Accepts connections until the accept task is aborted; each is served
/// in the `JoinSet`, whose drop aborts them all. A paused budget drops
/// the socket before it is served — nothing upstream while it stands.
async fn accept_loop(
    listener: TcpListener,
    address: SocketAddr,
    service: Arc<Service>,
    mut pause_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((socket, peer)) => {
                        if !peer.ip().is_loopback() {
                            continue;
                        }
                        // The latest gate the listener has seen — a pause
                        // wins over an accept already in flight.
                        if *pause_rx.borrow_and_update() {
                            continue;
                        }
                        let mut budget = pause_rx.clone();
                        let service = Arc::clone(&service);
                        connections.spawn(async move {
                            let io = TokioIo::new(socket);
                            let handler = service_fn(move |request| {
                                let service = Arc::clone(&service);
                                async move {
                                    Ok::<_, core::convert::Infallible>(
                                        respond(service, address, request).await,
                                    )
                                }
                            });
                            let builder = hyper::server::conn::http1::Builder::new();
                            // A pause mid-connection drops it — response
                            // bodies in flight die with the socket, and no
                            // stale keepalive survives a quick toggle.
                            tokio::select! {
                                biased;
                                _ = budget.changed() => {}
                                // A connection-level error (dropped client,
                                // bad HTTP) is between this daemon and its
                                // harness; nothing worth a log line
                                // carries a token.
                                _ = builder.serve_connection(io, handler) => {}
                            }
                        });
                    }
                    // A listener that cannot accept has nothing left to do.
                    Err(_) => break,
                }
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.abort_all();
}

/// The request entry point: guards first, routes second, bodies last.
async fn respond(
    service: Arc<Service>,
    address: SocketAddr,
    request: Request<Incoming>,
) -> Response<Body> {
    let path = request.uri().path().to_owned();
    let method = request.method().clone();
    let family = if path.starts_with("/v1/messages") {
        Family::Messages
    } else {
        Family::Responses
    };

    // A browser page can reach loopback; an `Origin` header is how a
    // browser-shaped caller announces itself, and none is ever welcome.
    if request.headers().contains_key(hyper::header::ORIGIN) {
        return failure_response(
            family,
            &Failure::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "browser requests are not served",
            ),
        );
    }
    let host_matches = request
        .headers()
        .get(hyper::header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| host == address.to_string());
    if !host_matches {
        return failure_response(
            family,
            &Failure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "the Host header does not name this gateway",
            ),
        );
    }
    // A managed session's listener answers exactly one route, and the
    // Codex renewer that calls it presents no gateway key — the
    // capability in the request body is its credential.
    let core = match &*service {
        Service::Inference(core) => core,
        Service::Refresh(refresh) => {
            return refresh::route(refresh, family, method, path, request).await;
        }
    };
    let keyed = request
        .headers()
        .get(hyper::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {}", core.key))
        || request
            .headers()
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == core.key);
    if !keyed {
        return failure_response(
            family,
            &Failure::new(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "missing or wrong gateway key",
            ),
        );
    }

    let handler = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/models") => Handler::Models,
        ("POST", "/v1/responses") => Handler::Responses,
        ("POST", "/v1/responses/compact") => Handler::Compact,
        ("POST", "/v1/messages") => Handler::Messages,
        ("POST", "/v1/messages/count_tokens") => Handler::CountTokens,
        _ => {
            return failure_response(
                family,
                &Failure::new(StatusCode::NOT_FOUND, "not_found_error", "no such route"),
            );
        }
    };

    let body = match Limited::new(request.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return failure_response(
                family,
                &Failure::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request_too_large",
                    "the request body is larger than 32 MiB",
                ),
            );
        }
    };

    let result = match handler {
        Handler::Models => Ok(models(core)),
        Handler::Responses => responses::create(core, body).await,
        Handler::Compact => responses::compact(core, body).await,
        Handler::Messages => messages::create(core, body).await,
        Handler::CountTokens => messages::count_tokens(core, body).await,
    };
    result.unwrap_or_else(|failure| failure_response(family, &failure))
}

/// Which route family an error body is shaped for — `OpenAI`'s `error`
/// object or Anthropic's.
#[derive(Clone, Copy)]
pub(crate) enum Family {
    /// `{"error":{"message","type","code":null}}` — OpenAI/Responses.
    Responses,
    /// `{"type":"error","error":{"type","message"}}` — Anthropic Messages.
    Messages,
}

/// One route's name in the match above.
enum Handler {
    Models,
    Responses,
    Compact,
    Messages,
    CountTokens,
}

/// A client error worth a `400` — wrong shape, wrong model, wrong scope.
fn bad(message: impl Into<String>) -> Failure {
    Failure::new(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        message.into(),
    )
}

/// A refusal the gateway shapes for the caller — never an upstream error
/// verbatim, always a status and a family-correct body, with a
/// `Retry-After` when a cooldown applies.
#[derive(Debug, Clone)]
pub(crate) struct Failure {
    status: StatusCode,
    kind: &'static str,
    message: String,
    retry_after: Option<u32>,
}

impl Failure {
    fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
            retry_after: None,
        }
    }
}

/// Serializes a [`Failure`] for the route family.
fn failure_response(family: Family, failure: &Failure) -> Response<Body> {
    let body = match family {
        Family::Responses => serde_json::json!({
            "error": {
                "message": failure.message,
                "type": failure.kind,
                "code": null,
            }
        }),
        Family::Messages => serde_json::json!({
            "type": "error",
            "error": {
                "type": failure.kind,
                "message": failure.message,
            }
        }),
    };
    let mut response = Response::new(full(Bytes::from(body.to_string())));
    *response.status_mut() = failure.status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    if let Some(seconds) = failure.retry_after
        && let Ok(value) = hyper::header::HeaderValue::from_str(&seconds.to_string())
    {
        response
            .headers_mut()
            .insert(hyper::header::RETRY_AFTER, value);
    }
    response
}

/// A buffered response body.
fn full(bytes: Bytes) -> Body {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

/// A streaming response body over an inner byte stream.
fn stream_body(
    inner: impl futures_util::Stream<Item = Result<Bytes, io::Error>> + Send + 'static,
) -> Body {
    StreamBody::new(inner.map_ok(Frame::data)).boxed_unsync()
}

/// A finished `200` JSON response.
fn json(bytes: Vec<u8>) -> Response<Body> {
    let mut response = Response::new(full(Bytes::from(bytes)));
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}

/// `GET /v1/models` — the models this gateway will serve: the fixed one
/// on an ordinary gateway, the bound account's whole catalog on May's.
fn models(core: &Core) -> Response<Body> {
    let ids: Vec<&str> = core.may_models.as_ref().map_or_else(
        || vec![core.model.model.as_str()],
        |models| models.iter().map(|option| option.id.as_str()).collect(),
    );
    let data: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| serde_json::json!({ "id": id, "object": "model" }))
        .collect();
    json(
        serde_json::json!({
            "object": "list",
            "data": data,
        })
        .to_string()
        .into_bytes(),
    )
}

/// Whether `model` is one this gateway serves — the fixed model alone,
/// or any of the bound catalog when the gateway is May's.
fn check_model(core: &Core, model: &str) -> Result<(), Failure> {
    let allowed = core.may_models.as_ref().map_or_else(
        || model == core.model.model,
        |models| models.iter().any(|option| option.id == model),
    );
    if allowed {
        Ok(())
    } else {
        Err(Failure::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("unknown model `{model}`"),
        ))
    }
}

/// The `reasoning` member of a request body — only `effort` is read.
#[derive(serde::Deserialize)]
struct Reasoning<'a> {
    /// The effort level asked for.
    effort: Option<&'a str>,
}

/// The effort a request's `reasoning` member asks for, checked for a May
/// gateway: per-request effort is what May sends and the bound catalog
/// is what it may say. Any other gateway injects the session's effort
/// centrally and is never asked one.
fn check_may_effort(
    core: &Core,
    fields: &BTreeMap<String, Box<RawValue>>,
    model: &str,
) -> Result<(), Failure> {
    let Some(models) = &core.may_models else {
        return Ok(());
    };
    let effort = fields
        .get("reasoning")
        .map(|raw| serde_json::from_str::<Reasoning>(raw.get()))
        .transpose()
        .map_err(|_| bad("`reasoning` must be an object"))?
        .and_then(|reasoning| reasoning.effort);
    let Some(effort) = effort else {
        return Ok(());
    };
    let offered = models
        .iter()
        .find(|option| option.id == model)
        .expect("the model was checked first");
    if offered.efforts.iter().any(|level| level == effort) {
        Ok(())
    } else {
        Err(Failure::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("`{effort}` is not an effort `{model}` accepts"),
        ))
    }
}

/// An SSE response over upstream bytes that are forwarded verbatim.
fn sse(
    inner: impl futures_util::Stream<Item = Result<Bytes, io::Error>> + Send + 'static,
) -> Response<Body> {
    let mut response = Response::new(stream_body(inner));
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/event-stream"),
    );
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

/// Sets `reasoning.effort` on an outgoing request, keeping every other
/// member — `summary` included — exactly as it arrived.
///
/// The effort is the session's selection applied centrally: the harness's
/// own effort levels are cleared at launch, so this is the one place a
/// request learns it.
pub(crate) fn set_reasoning_effort(
    fields: &mut BTreeMap<String, Box<RawValue>>,
    effort: &str,
) -> Result<(), Failure> {
    let mut reasoning: BTreeMap<String, Box<RawValue>> = match fields.get("reasoning") {
        None => BTreeMap::new(),
        Some(raw) => serde_json::from_str(raw.get()).map_err(|_| {
            Failure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "`reasoning` is not a JSON object".to_owned(),
            )
        })?,
    };
    reasoning.insert("effort".to_owned(), raw_member(&effort));
    fields.insert(
        "reasoning".to_owned(),
        RawValue::from_string(
            serde_json::to_string(&reasoning).expect("a map of raw JSON values serializes"),
        )
        .expect("serialized JSON is raw JSON"),
    );
    Ok(())
}

/// Parses only the top level of a request body — opaque members stay raw
/// bytes, so a request's inner items are never reserialized.
pub(crate) fn top_level(body: &Bytes) -> Result<BTreeMap<String, Box<RawValue>>, Failure> {
    serde_json::from_slice::<BTreeMap<String, Box<RawValue>>>(body).map_err(|_| {
        Failure::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "the request body is not a JSON object".to_owned(),
        )
    })
}

/// Reads one string field out of a top-level map.
pub(crate) fn field_str(
    fields: &BTreeMap<String, Box<RawValue>>,
    name: &str,
) -> Result<Option<String>, Failure> {
    fields.get(name).map_or(Ok(None), |raw| {
        serde_json::from_str::<String>(raw.get())
            .map(Some)
            .map_err(|_| {
                Failure::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    format!("`{name}` is not a JSON string"),
                )
            })
    })
}

/// A `Field`s path through `serde_json::RawValue` is lossless, so the
/// outgoing object is assembled the same way it arrived: each field a raw
/// member, item bytes verbatim.
pub(crate) fn assemble(fields: &BTreeMap<String, Box<RawValue>>) -> Vec<u8> {
    serde_json::to_vec(fields).expect("a map of raw JSON values serializes")
}

/// Encodes one JSON value into a raw member for [`assemble`].
pub(crate) fn raw_member<T: serde::Serialize>(value: &T) -> Box<RawValue> {
    RawValue::from_string(
        serde_json::to_string(value).expect("a primitive request field serializes"),
    )
    .expect("serialized JSON is raw JSON")
}

#[cfg(test)]
mod tests;
