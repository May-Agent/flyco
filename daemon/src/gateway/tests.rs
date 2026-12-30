//! The gateway's tests run against the real thing: a `Gateway` bound on
//! loopback, a fake control plane answering `model-access`, and a fake
//! upstream — both loopback listeners, both torn down with the test.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex as StdMutex};

use base64::Engine as _;
use flyco_core::SessionId;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use url::Url;
use zenwave::{Client as _, ResponseExt as _};

use super::Gateway;
use crate::control::rest::HttpControlApi;

const MODEL: &str = "gpt-5.2";

/// One request a fake server recorded.
struct Recorded {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A fake server's answer.
struct Answer {
    status: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: Bytes,
    /// Held until this many answers are in flight — synchronizes
    /// overlapping requests before the route replies.
    wait_for: Option<Arc<tokio::sync::Barrier>>,
}

impl Answer {
    fn json(status: u16, body: Bytes) -> Self {
        Self {
            status,
            content_type: "application/json",
            headers: Vec::new(),
            body,
            wait_for: None,
        }
    }

    fn retry_after(mut self, seconds: &'static str) -> Self {
        self.headers.push(("retry-after", seconds));
        self
    }
}

/// A loopback HTTP fake — upstream or control plane.
struct Fake {
    address: std::net::SocketAddr,
    requests: Arc<StdMutex<Vec<Recorded>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn recorded(&self) -> Vec<(String, String, Vec<u8>)> {
        self.requests
            .lock()
            .expect("recorded")
            .iter()
            .map(|r| (r.method.clone(), r.path.clone(), r.body.clone()))
            .collect()
    }

    fn all(&self) -> Vec<Recorded> {
        self.requests
            .lock()
            .expect("recorded")
            .iter()
            .map(|r| Recorded {
                method: r.method.clone(),
                path: r.path.clone(),
                headers: r.headers.clone(),
                body: r.body.clone(),
            })
            .collect()
    }
}

async fn fake(route: impl Fn(&Recorded) -> Answer + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("fake binds");
    let address = listener.local_addr().expect("fake address");
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let route = Arc::new(route);
    let task = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let requests = requests.clone();
                let route = route.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(socket);
                    let service = service_fn(move |request: Request<Incoming>| {
                        let requests = requests.clone();
                        let route = route.clone();
                        async move {
                            let (parts, body) = request.into_parts();
                            let body = body
                                .collect()
                                .await
                                .map_or_default(http_body_util::Collected::to_bytes);
                            let recorded = Recorded {
                                method: parts.method.to_string(),
                                path: parts.uri.to_string(),
                                headers: parts
                                    .headers
                                    .iter()
                                    .map(|(key, value)| {
                                        (
                                            key.to_string(),
                                            value.to_str().unwrap_or_default().to_owned(),
                                        )
                                    })
                                    .collect(),
                                body: body.to_vec(),
                            };
                            let answer = route(&recorded);
                            requests.lock().expect("recorded").push(recorded);
                            if let Some(barrier) = answer.wait_for {
                                tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    barrier.wait(),
                                )
                                .await
                                .expect("both stale requests must reach the provider");
                            }
                            let mut response = Response::builder()
                                .status(answer.status)
                                .header("content-type", answer.content_type);
                            for (name, value) in &answer.headers {
                                response = response.header(*name, *value);
                            }
                            Ok::<_, core::convert::Infallible>(
                                response
                                    .body(
                                        Full::new(answer.body)
                                            .map_err(|never| match never {})
                                            .boxed_unsync(),
                                    )
                                    .expect("fake response"),
                            )
                        }
                    });
                    drop(
                        hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, service)
                            .await,
                    );
                });
            }
        })
    };
    Fake {
        address,
        requests,
        task,
    }
}

/// A `model-access` answer's JSON.
fn grant(version: &str, expires_at_unix: u64) -> Bytes {
    Bytes::from(
        serde_json::json!({
            "provider": "openai",
            "model": MODEL,
            "access_token": format!("access-{version}"),
            "account_id": "acct-1",
            "expires_at_unix": expires_at_unix,
            "version": version,
        })
        .to_string(),
    )
}

fn future_expiry() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        + 3600
}

/// A scripted control plane: `model-access` answers come off the queue,
/// then `fallback`.
struct ControlAnswers {
    queue: StdMutex<VecDeque<Answer>>,
}

impl ControlAnswers {
    fn of(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            queue: StdMutex::new(answers.into()),
        })
    }

    fn single() -> Arc<Self> {
        Self::of(vec![Answer::json(200, grant("v1", future_expiry()))])
    }
}

/// Starts gateway + control + upstream on loopback for a `ChatGPT`
/// session.
async fn start(
    control: Arc<ControlAnswers>,
    upstream_answer: impl Fn(&Recorded) -> Answer + Send + Sync + 'static,
) -> (Gateway, Fake, Fake) {
    start_with(
        flyco_core::ModelProvider::OpenAi,
        flyco_core::ModelChoice {
            model: MODEL.to_owned(),
            effort: None,
        },
        control,
        upstream_answer,
    )
    .await
}

/// Starts the trio for any provider and model; the control answers the
/// matching grant.
async fn start_with(
    provider: flyco_core::ModelProvider,
    model: flyco_core::ModelChoice,
    control: Arc<ControlAnswers>,
    upstream_answer: impl Fn(&Recorded) -> Answer + Send + Sync + 'static,
) -> (Gateway, Fake, Fake) {
    let control_answers = control.clone();
    let control_fake = fake(move |recorded| {
        if recorded.method == "POST" && recorded.path.ends_with("/model-access") {
            control_answers
                .queue
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or_else(|| Answer::json(200, grant("v1", future_expiry())))
        } else {
            Answer::json(404, Bytes::from_static(b"{}"))
        }
    })
    .await;
    let upstream = fake(upstream_answer).await;
    let session = SessionId::generate();
    let api = HttpControlApi::new(
        Url::parse(&control_fake.url()).expect("control url"),
        session,
        "fd_test".to_owned(),
    );
    let gateway = Gateway::with_upstream(api, session, provider, model, None, upstream.url())
        .await
        .expect("gateway starts");
    (gateway, control_fake, upstream)
}

/// A gateway launched the way a May session's is: the bound account's
/// catalog as its `may_models` scope — the only gateway whose `models`
/// offer and `model` field accept more than the launch selection.
async fn start_may(
    catalog: Vec<flyco_core::harness::ModelOption>,
    control: Arc<ControlAnswers>,
    upstream_answer: impl Fn(&Recorded) -> Answer + Send + Sync + 'static,
) -> (Gateway, Fake, Fake) {
    let control_answers = control.clone();
    let control_fake = fake(move |recorded| {
        if recorded.method == "POST" && recorded.path.ends_with("/model-access") {
            control_answers
                .queue
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or_else(|| Answer::json(200, grant("v1", future_expiry())))
        } else {
            Answer::json(404, Bytes::from_static(b"{}"))
        }
    })
    .await;
    let upstream = fake(upstream_answer).await;
    let session = SessionId::generate();
    let api = HttpControlApi::new(
        Url::parse(&control_fake.url()).expect("control url"),
        session,
        "fd_test".to_owned(),
    );
    let gateway = Gateway::with_upstream(
        api,
        session,
        flyco_core::ModelProvider::OpenAi,
        flyco_core::ModelChoice {
            model: catalog[0].id.clone(),
            effort: None,
        },
        Some(catalog),
        upstream.url(),
    )
    .await
    .expect("gateway starts");
    (gateway, control_fake, upstream)
}

/// One catalog row for [`start_may`].
fn may_model(id: &str, efforts: &[&str]) -> flyco_core::harness::ModelOption {
    flyco_core::harness::ModelOption {
        id: id.to_owned(),
        label: id.to_owned(),
        description: String::new(),
        is_default: false,
        efforts: efforts.iter().map(|e| (*e).to_owned()).collect(),
        default_effort: None,
    }
}

/// POSTs JSON to the gateway and returns (status, headers, body).
async fn post(
    gateway: &Gateway,
    path: &str,
    body: impl AsRef<[u8]>,
) -> (u16, Vec<(String, String)>, Bytes) {
    let response = zenwave::client()
        .post(format!("{}{}", gateway.origin(), path))
        .expect("post")
        .bearer_auth(gateway.key())
        .header("content-type", "application/json")
        .expect("content-type")
        .bytes_body(body.as_ref().to_vec())
        .await
        .expect("response");
    let status = response.status().as_u16();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(key, value)| {
            (
                key.to_string(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let body = response.into_bytes().await.expect("body");
    (status, headers, body)
}

/// A raw HTTP/1.1 exchange — for the headers a real client cannot lie
/// about.
async fn raw(gateway: &Gateway, request: String) -> String {
    let mut socket =
        tokio::net::TcpStream::connect(gateway.origin().strip_prefix("http://").expect("origin"))
            .await
            .expect("connect");
    socket.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    socket.read_to_string(&mut response).await.expect("read");
    response
}

/// A canned upstream SSE answer: the events, then nothing else.
fn sse(events: &str) -> Answer {
    Answer {
        status: 200,
        content_type: "text/event-stream",
        headers: Vec::new(),
        body: Bytes::from(events.to_owned()),
        wait_for: None,
    }
}

fn plain(status: u16, body: &'static [u8]) -> Answer {
    Answer {
        status,
        content_type: "application/json",
        headers: Vec::new(),
        body: Bytes::from_static(body),
        wait_for: None,
    }
}

const COMPLETED: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n";

#[tokio::test]
async fn guards_refuse_foreign_callers() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;
    let origin = gateway.origin();
    let host = origin.strip_prefix("http://").expect("origin").to_owned();
    let key = gateway.key().to_owned();

    // No key.
    let response = zenwave::client()
        .get(format!("{origin}/v1/models"))
        .expect("get")
        .await
        .expect("response");
    assert_eq!(response.status().as_u16(), 401);

    // A wrong key.
    let response = zenwave::client()
        .get(format!("{origin}/v1/models"))
        .expect("get")
        .bearer_auth("not-the-key")
        .await
        .expect("response");
    assert_eq!(response.status().as_u16(), 401);

    // `x-api-key` is accepted.
    let response = zenwave::client()
        .get(format!("{origin}/v1/models"))
        .expect("get")
        .header("x-api-key", &key)
        .expect("key")
        .await
        .expect("response");
    assert_eq!(response.status().as_u16(), 200);

    // A browser-shaped request is refused regardless of the key.
    let response = zenwave::client()
        .get(format!("{origin}/v1/models"))
        .expect("get")
        .bearer_auth(&key)
        .header("origin", "https://evil.example")
        .expect("origin")
        .await
        .expect("response");
    assert_eq!(response.status().as_u16(), 403);

    // A Host that does not name the bound address is refused.
    let answer = raw(
        &gateway,
        format!(
            "GET /v1/models HTTP/1.1\r\nHost: 10.9.9.9:1\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");

    // The honest Host works.
    let answer = raw(
        &gateway,
        format!(
            "GET /v1/models HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

#[tokio::test]
async fn models_lists_only_the_selected() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;
    let response = zenwave::client()
        .get(format!("{}/v1/models", gateway.origin()))
        .expect("get")
        .bearer_auth(gateway.key())
        .await
        .expect("response");
    let body: serde_json::Value =
        serde_json::from_slice(&response.into_bytes().await.expect("body")).expect("json");
    assert_eq!(body["data"][0]["id"], MODEL);
    assert_eq!(body["data"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn may_models_scope_lists_and_moves_within_the_catalog() {
    let catalog = vec![
        may_model("may-a", &["low", "high"]),
        may_model("may-b", &["medium"]),
    ];
    let (gateway, _control, upstream) =
        start_may(catalog, ControlAnswers::single(), |_| sse(COMPLETED)).await;

    // The catalog is the offer — both models, not only the launch pick.
    let response = zenwave::client()
        .get(format!("{}/v1/models", gateway.origin()))
        .expect("get")
        .bearer_auth(gateway.key())
        .await
        .expect("response");
    let body: serde_json::Value =
        serde_json::from_slice(&response.into_bytes().await.expect("body")).expect("json");
    let ids: Vec<&str> = body["data"]
        .as_array()
        .expect("models array")
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, ["may-a", "may-b"]);

    // The other catalog model at its own effort goes upstream — the
    // selected effort rides `reasoning.effort` through.
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({
            "model": "may-b",
            "stream": false,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}],
            "reasoning": {"effort": "medium"},
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    let requests = upstream.all();
    assert_eq!(requests.len(), 1);
    let sent: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("upstream body");
    assert_eq!(sent["model"], "may-b");
    assert_eq!(sent["reasoning"]["effort"], "medium");

    // A model outside the catalog is refused like any other gateway's.
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": "foreign-model", "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 400);

    // An effort the model does not take is refused before it can
    // reach the provider.
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({
            "model": "may-a",
            "input": "hi",
            "reasoning": {"effort": "ultra"},
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        upstream.all().len(),
        1,
        "the refused calls never reached upstream"
    );

    // Compaction is a generation route too — the catalog's effort rule
    // binds it exactly like `/v1/responses`.
    let (status, _, _) = post(
        &gateway,
        "/v1/responses/compact",
        serde_json::json!({
            "model": "may-a",
            "input": "hi",
            "reasoning": {"effort": "ultra"},
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 400, "an effort may-a does not take is refused");
    let (status, _, _) = post(
        &gateway,
        "/v1/responses/compact",
        serde_json::json!({
            "model": "may-a",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}],
            "reasoning": {"effort": "high"},
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "a catalog effort compacts");
    assert_eq!(
        upstream.all().len(),
        2,
        "only the accepted compact reached upstream"
    );
}

#[tokio::test]
async fn another_model_and_bad_routes_are_refused() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;

    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": "other-model", "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 400);

    let (status, _, _) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": "other-model",
            "max_tokens": 10,
            "messages": [{"role": "user", "content": "hi"}],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 400);

    let (status, _, _) = post(&gateway, "/v1/chat/completions", b"{}").await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn malformed_messages_are_400() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;

    for body in [
        Bytes::from_static(b"not json"),
        serde_json::json!({"model": MODEL, "max_tokens": 10})
            .to_string()
            .into(),
        serde_json::json!({
            "model": MODEL, "max_tokens": 10,
            "messages": [{"role": "user", "content": [{"type": "server_tool_use", "id": "x"}]}],
        })
        .to_string()
        .into(),
        serde_json::json!({
            "model": MODEL, "max_tokens": 0,
            "messages": [{"role": "user", "content": "hi"}],
        })
        .to_string()
        .into(),
    ] {
        let (status, _, _) = post(&gateway, "/v1/messages", body).await;
        assert_eq!(status, 400);
    }
}

#[tokio::test]
async fn responses_passes_opaque_items_byte_for_byte() {
    let (gateway, _control, upstream) = start(ControlAnswers::single(), |_| sse(COMPLETED)).await;

    // Odd whitespace and escapes inside the opaque reasoning item must
    // reach upstream untouched.
    let body = concat!(
        "{\n  \"model\" : \"gpt-5.2\",\n  \"stream\" : false,\n  \"input\" : [ ",
        "{\"type\":\"reasoning\", \"id\" :\"rs_1\", \"summary\" : [ ] , ",
        "\"encrypted_content\":\"a\\u0041bc \\\\d\" }",
        ", {\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"go\"}]}",
        " ]\n}",
    );
    let (status, _, answer) = post(&gateway, "/v1/responses", body).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));

    let requests = upstream.all();
    assert_eq!(requests.len(), 1);
    let sent = String::from_utf8(requests[0].body.clone()).expect("utf8");
    let item = "{\"type\":\"reasoning\", \"id\" :\"rs_1\", \"summary\" : [ ] , \"encrypted_content\":\"a\\u0041bc \\\\d\" }";
    assert!(sent.contains(item), "upstream body lost item bytes: {sent}");
    assert!(sent.contains("\"store\":false"), "{sent}");
    assert!(sent.contains("reasoning.encrypted_content"), "{sent}");
    // The terminal event's response object, verbatim.
    assert!(
        String::from_utf8(answer.to_vec())
            .expect("utf8")
            .contains("\"id\":\"resp_1\"")
    );
}

#[tokio::test]
async fn compact_moves_request_and_answer_unchanged() {
    let (gateway, _control, upstream) = start(ControlAnswers::single(), |_| {
        Answer::json(
            200,
            Bytes::from_static(
                b"{\"output\":[{ \"type\":\"compaction\" , \"encrypted_content\":\"E\" }]}",
            ),
        )
    })
    .await;

    let body = concat!(
        "{  \"model\":\"gpt-5.2\", \"input\":[{ \"type\":\"message\" ,\"role\":\"user\",",
        "\"content\":\"dense  text\" }] , \"instructions\":\" keep \" }",
    );
    let (status, _, answer) = post(&gateway, "/v1/responses/compact", body).await;
    assert_eq!(status, 200);

    let requests = upstream.all();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/responses/compact");
    assert_eq!(requests[0].body, body.as_bytes());
    assert_eq!(
        answer,
        Bytes::from_static(
            b"{\"output\":[{ \"type\":\"compaction\" , \"encrypted_content\":\"E\" }]}"
        )
    );
}

#[tokio::test]
async fn responses_streams_bytes_verbatim() {
    let upstream_sse = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hel\",\"output_index\":0}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\",\"output_index\":0}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"output\":[]}}\n\n",
    );
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(upstream_sse)).await;

    let response = zenwave::client()
        .post(format!("{}/v1/responses", gateway.origin()))
        .expect("post")
        .bearer_auth(gateway.key())
        .header("content-type", "application/json")
        .expect("ct")
        .bytes_body(
            serde_json::json!({"model": MODEL, "input": "hi", "stream": true})
                .to_string()
                .into_bytes(),
        )
        .await
        .expect("response");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let body = response.into_bytes().await.expect("body");
    assert_eq!(body, Bytes::from(upstream_sse.to_owned()));
}

#[tokio::test]
async fn a_short_upstream_stream_signals_error() {
    let (gateway, _control, _upstream) = start(ControlAnswers::single(), |_| {
        sse("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"x\",\"output_index\":0}\n\n")
    })
    .await;

    let response = zenwave::client()
        .post(format!("{}/v1/responses", gateway.origin()))
        .expect("post")
        .bearer_auth(gateway.key())
        .header("content-type", "application/json")
        .expect("ct")
        .bytes_body(
            serde_json::json!({"model": MODEL, "input": "hi", "stream": true})
                .to_string()
                .into_bytes(),
        )
        .await
        .expect("response");
    let body =
        String::from_utf8(response.into_bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(body.contains("event: error"), "{body}");
    assert!(body.contains("stream_truncated"), "{body}");
}

const MESSAGES_STREAM: &str = concat!(
    "event: response.created\n",
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_3\"}}\n\n",
    "event: response.output_item.added\n",
    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_x\"}}\n\n",
    "event: response.output_text.delta\n",
    "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hello\"}\n\n",
    "event: response.output_text.delta\n",
    "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\" world\"}\n\n",
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_x\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\"}]}}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_3\",\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":30}}}}\n\n",
);

#[tokio::test]
async fn messages_aggregates_text_and_usage() {
    let (gateway, _control, upstream) =
        start(ControlAnswers::single(), move |_| sse(MESSAGES_STREAM)).await;

    let (status, _, answer) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let message: serde_json::Value = serde_json::from_slice(&answer).expect("json");
    assert_eq!(message["type"], "message");
    assert_eq!(message["content"][0]["type"], "text");
    assert_eq!(message["content"][0]["text"], "Hello world");
    assert_eq!(message["stop_reason"], "end_turn");
    // Cached input is subtracted and reported.
    assert_eq!(message["usage"]["input_tokens"], 70);
    assert_eq!(message["usage"]["output_tokens"], 20);
    assert_eq!(message["usage"]["cache_read_input_tokens"], 30);

    // The upstream request is a stateless Responses request.
    let sent = String::from_utf8(upstream.all()[0].body.clone()).expect("utf8");
    assert!(sent.contains("\"store\":false"), "{sent}");
    assert!(sent.contains("\"stream\":true"), "{sent}");
}

#[tokio::test]
async fn messages_stream_orders_anthropic_events() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(MESSAGES_STREAM)).await;

    let response = zenwave::client()
        .post(format!("{}/v1/messages", gateway.origin()))
        .expect("post")
        .bearer_auth(gateway.key())
        .header("content-type", "application/json")
        .expect("ct")
        .bytes_body(
            serde_json::json!({
                "model": MODEL, "max_tokens": 64, "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string()
            .into_bytes(),
        )
        .await
        .expect("response");
    let body =
        String::from_utf8(response.into_bytes().await.expect("body").to_vec()).expect("utf8");

    let order: Vec<&str> = body
        .lines()
        .filter_map(|line| line.strip_prefix("event: "))
        .collect();
    assert_eq!(
        order,
        vec![
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ],
        "{body}"
    );
    let stop = order
        .iter()
        .position(|event| *event == "message_stop")
        .expect("message_stop");
    assert!(body.contains("\"stop_reason\":\"end_turn\""));
    assert!(stop > 0);
}

#[tokio::test]
async fn a_truncated_messages_stream_ends_in_error() {
    let short = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_4\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m\"}}\n\n",
    );
    let (gateway, _control, _upstream) = start(ControlAnswers::single(), move |_| sse(short)).await;

    let response = zenwave::client()
        .post(format!("{}/v1/messages", gateway.origin()))
        .expect("post")
        .bearer_auth(gateway.key())
        .header("content-type", "application/json")
        .expect("ct")
        .bytes_body(
            serde_json::json!({
                "model": MODEL, "max_tokens": 64, "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string()
            .into_bytes(),
        )
        .await
        .expect("response");
    let body =
        String::from_utf8(response.into_bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(body.contains("event: error"), "{body}");
    assert!(!body.contains("message_stop"), "{body}");
}

#[tokio::test]
async fn messages_two_tool_calls_then_replay_with_image_result() {
    const TOOL_STREAM: &str = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"first\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"a\\\":1}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"first\",\"arguments\":\"{\\\"a\\\":1}\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"second\"}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"second\",\"arguments\":\"{}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\n",
    );
    let (gateway, _control, upstream) =
        start(ControlAnswers::single(), move |_| sse(TOOL_STREAM)).await;

    let (status, _, answer) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [{"role": "user", "content": "call both"}],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let message: serde_json::Value = serde_json::from_slice(&answer).expect("json");
    let content = message["content"].as_array().expect("content");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "tool_use");
    assert_eq!(content[0]["name"], "first");
    assert_eq!(content[0]["input"], serde_json::json!({"a": 1}));
    assert_eq!(content[1]["name"], "second");
    assert_eq!(message["stop_reason"], "tool_use");

    // Turn two: the assistant's calls plus a tool_result carrying an
    // image replay into function_call_output with an input_image part.
    let (status2, _, answer2) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [
                {"role": "user", "content": "call both"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "first", "input": {"a": 1}},
                    {"type": "tool_use", "id": "call_2", "name": "second", "input": {}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": [
                        {"type": "text", "text": "done"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGk="}},
                    ]},
                    {"type": "tool_result", "tool_use_id": "call_2", "content": "ok"},
                ]},
            ],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status2, 200, "{}", String::from_utf8_lossy(&answer2));

    let requests = upstream.all();
    let sent = String::from_utf8(requests[1].body.clone()).expect("utf8");
    let parsed: serde_json::Value = serde_json::from_str(&sent).expect("json");
    let input = parsed["input"].as_array().expect("input");
    let calls: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect();
    assert_eq!(calls.len(), 2, "{sent}");
    assert_eq!(calls[0]["call_id"], "call_1");
    assert_eq!(calls[0]["arguments"], "{\"a\":1}");
    let outputs: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    assert_eq!(outputs.len(), 2, "{sent}");
    let output = outputs[0]["output"].as_array().expect("parts");
    assert_eq!(output[0]["type"], "input_text");
    assert_eq!(output[1]["type"], "input_image");
    assert_eq!(output[1]["image_url"], "data:image/png;base64,aGk=");
}

#[tokio::test]
async fn thinking_signatures_roundtrip_and_foreign_ones_fail() {
    const REASONING_STREAM: &str = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[],\"encrypted_content\":\"ZZZ\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\n",
    );
    let (gateway, _control, upstream) =
        start(ControlAnswers::single(), move |_| sse(REASONING_STREAM)).await;

    let (status, _, answer) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [{"role": "user", "content": "think"}],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let message: serde_json::Value = serde_json::from_slice(&answer).expect("json");
    let signature = message["content"][0]["signature"]
        .as_str()
        .expect("signature");
    assert_eq!(message["content"][0]["type"], "thinking");

    // Replay: the signature opens to the raw reasoning item.
    let (status2, _, _) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [
                {"role": "user", "content": "think"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "", "signature": signature},
                    {"type": "text", "text": "done"},
                ]},
                {"role": "user", "content": "again"},
            ],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status2, 200);
    let requests = upstream.all();
    let sent = String::from_utf8(requests[1].body.clone()).expect("utf8");
    assert!(sent.contains("\"encrypted_content\":\"ZZZ\""), "{sent}");
    assert!(sent.contains("\"type\":\"reasoning\""), "{sent}");

    // A signature minted for another provider/model is refused.
    let foreign = base64::engine::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        br#"{"tag":"flyco.reasoning.v1","provider":"xai","model":"grok-4","kind":"reasoning","payload":"{}"}"#,
    );
    let (status3, _, _) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "", "signature": foreign},
                ]},
                {"role": "user", "content": "again"},
            ],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status3, 400);
}

#[tokio::test]
async fn count_tokens_counts_the_request() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;

    let (status, _, answer) = post(
        &gateway,
        "/v1/messages/count_tokens",
        serde_json::json!({
            "model": MODEL, "max_tokens": 64,
            "messages": [{"role": "user", "content": "count me"}],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let parsed: serde_json::Value = serde_json::from_slice(&answer).expect("json");
    assert!(parsed["input_tokens"].as_u64().expect("count") > 0);
}

#[tokio::test]
async fn cold_calls_fetch_the_grant_once() {
    let (gateway, control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(MESSAGES_STREAM)).await;

    let body = serde_json::json!({
        "model": MODEL, "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string()
    .into_bytes();
    let mut tasks = tokio::task::JoinSet::new();
    let gateway = Arc::new(gateway);
    for _ in 0..5 {
        let gateway = gateway.clone();
        let body = body.clone();
        tasks.spawn(async move { post(&gateway, "/v1/messages", body).await.0 });
    }
    while let Some(status) = tasks.join_next().await {
        assert_eq!(status.expect("join"), 200);
    }
    // One grant fetch served all five cold callers.
    assert_eq!(control.recorded().len(), 1);
}

#[tokio::test]
async fn a_401_reissues_the_grant_once_and_stops() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_route = calls.clone();
    let (gateway, control, _upstream) = start(
        ControlAnswers::of(vec![
            Answer::json(200, grant("v1", future_expiry())),
            Answer::json(200, grant("v2", future_expiry())),
        ]),
        move |recorded| {
            calls_in_route.fetch_add(1, Ordering::SeqCst);
            if recorded.header("authorization") == Some("Bearer access-v1") {
                plain(401, b"{}")
            } else {
                sse(COMPLETED)
            }
        },
    )
    .await;

    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    // One rejected_version ask, one replay: upstream saw two calls.
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let control_calls = control.all();
    assert_eq!(control_calls.len(), 2);
    assert!(
        String::from_utf8(control_calls[1].body.clone())
            .expect("utf8")
            .contains("\"rejected_version\":\"v1\"")
    );
}

#[tokio::test]
async fn a_still_current_grant_is_not_replayed_past_one() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_route = calls.clone();
    let (gateway, control, _upstream) = start(
        ControlAnswers::of(vec![
            Answer::json(200, grant("v1", future_expiry())),
            // The control plane returns the same version — the credential
            // is still current; its 401 is real.
            Answer::json(200, grant("v1", future_expiry())),
        ]),
        move |_recorded| {
            calls_in_route.fetch_add(1, Ordering::SeqCst);
            plain(401, b"{}")
        },
    )
    .await;

    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_ne!(status, 200);
    // The one replay never happened: the version did not change.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(control.recorded().len(), 2);
}

#[tokio::test]
async fn retry_after_holds_across_requests() {
    let (gateway, control, _upstream) = start(
        ControlAnswers::of(vec![
            Answer::json(503, Bytes::from_static(b"{}")).retry_after("30"),
        ]),
        |_| plain(200, b"{}"),
    )
    .await;

    let body = serde_json::json!({"model": MODEL, "input": "hi"})
        .to_string()
        .into_bytes();
    let (status, headers, _) = post(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, 503);
    assert_eq!(
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
            .map(|(_, value)| value.as_str()),
        Some("30")
    );

    // The named wait holds: the second ask is refused without another
    // control-plane call.
    let (status, _, _) = post(&gateway, "/v1/responses", body).await;
    assert_eq!(status, 503);
    assert_eq!(control.recorded().len(), 1);
}

/// A `model-access` answer for a Grok session.
fn grok_grant(version: &str, expires_at_unix: u64) -> Bytes {
    Bytes::from(
        serde_json::json!({
            "provider": "xai",
            "model": "grok-4",
            "access_token": format!("access-{version}"),
            "account_id": null,
            "expires_at_unix": expires_at_unix,
            "version": version,
        })
        .to_string(),
    )
}

#[tokio::test]
async fn grok_count_tokens_asks_tokenize_text() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_route = calls.clone();
    let control = ControlAnswers::of(vec![Answer::json(200, grok_grant("v1", future_expiry()))]);
    let (gateway, _control, upstream) = start_with(
        flyco_core::ModelProvider::Xai,
        flyco_core::ModelChoice {
            model: "grok-4".to_owned(),
            effort: None,
        },
        control,
        move |recorded| {
            assert_eq!(recorded.path, "/tokenize-text", "{}", recorded.path);
            calls_in_route.fetch_add(1, Ordering::SeqCst);
            Answer::json(200, Bytes::from_static(b"{\"token_ids\":[1,2,3,4,5,6,7]}"))
        },
    )
    .await;

    let (status, headers, answer) = post(
        &gateway,
        "/v1/messages/count_tokens",
        serde_json::json!({
            "model": "grok-4", "max_tokens": 64,
            "tools": [{"name": "lookup", "description": "look up", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "count me"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGk="}},
            ]}],
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let parsed: serde_json::Value = serde_json::from_slice(&answer).expect("json");
    assert_eq!(parsed["input_tokens"], 7);
    // The estimate is marked as one — not billing usage.
    assert!(headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-flyco-token-count") && value == "estimate"
    }));
    // The tokenize body carries text, never the base64 payload.
    let sent = String::from_utf8(upstream.all()[0].body.clone()).expect("utf8");
    let parsed: serde_json::Value = serde_json::from_str(&sent).expect("json");
    assert_eq!(parsed["model"], "grok-4");
    assert!(
        parsed["text"].as_str().expect("text").contains("count me"),
        "{sent}"
    );
    assert!(!sent.contains("aGk="), "{sent}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// SSE surfaces, byte fidelity, and credential cooldowns — the rework
// coverage.
// ---------------------------------------------------------------------------

/// A stream that names its events only in each `data` JSON's `type` —
/// no `event:` lines — must still complete: `kind` derives from the
/// data, not just the field.
const DATA_ONLY: &str = concat!(
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\",\"output_index\":0}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n",
);

/// A text delta quoting `event: response.completed` is not a terminal
/// event — the relay inspects SSE fields, never the text body.
const EVENT_NAME_IN_TEXT: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"see event: response.completed docs\",\"output_index\":0}\n\n";

/// Two overlapping function calls — index 0 done-only arguments, index
/// 1 split across fragments with a done that carries none — plus a
/// message item that only the terminal `response.output` completes.
const PARALLEL_TOOLS: &str = concat!(
    "event: response.output_item.added\n",
    "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"second\"}}\n\n",
    "event: response.function_call_arguments.delta\n",
    "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"b\\\":\"}\n\n",
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"first\",\"arguments\":\"{\\\"a\\\":1}\"}}\n\n",
    "event: response.function_call_arguments.delta\n",
    "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"2}\"}\n\n",
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"second\"}}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"first\",\"arguments\":\"{\\\"a\\\":1}\"},{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"second\"},{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"tail\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":9}}}\n\n",
);

/// A `function_call` whose done arguments are not a JSON object.
const BAD_TOOL_ARGS: &str = concat!(
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"first\",\"arguments\":\"[\\\"not\",\"an\",\"object\\\"]\"}}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
);

/// Reasoning and compaction items with hostile formatting — extra
/// whitespace, `A` escapes — plus a message between them.
const STATE_ITEMS: &str = concat!(
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{ \"type\" : \"reasoning\" ,  \"summary\": [ { \"type\": \"summary_text\" , \"text\": \"thought\" } ], \"encrypted_content\" : \"ZZA\" }}\n\n",
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"between\"}]}}\n\n",
    "event: response.output_item.done\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{ \"type\": \"compaction\", \"encrypted_content\" : \"C\\u0041T\" }}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":7}}}\n\n",
);

/// The reasoning item's bytes as the fixture wrote them — the replay
/// must contain them verbatim.
const RAW_REASONING: &str = "{ \"type\" : \"reasoning\" ,  \"summary\": [ { \"type\": \"summary_text\" , \"text\": \"thought\" } ], \"encrypted_content\" : \"ZZA\" }";
const RAW_COMPACTION: &str = "{ \"type\": \"compaction\", \"encrypted_content\" : \"C\\u0041T\" }";

/// A `POST /v1/messages` request body; `signature` slots replay
/// `thinking` blocks.
fn messages_body(extra: &serde_json::Value) -> Vec<u8> {
    let mut body = serde_json::json!({
        "model": MODEL,
        "max_tokens": 10,
        "messages": [{"role": "user", "content": "hi"}],
    });
    body.as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    body.to_string().into_bytes()
}

#[tokio::test]
async fn data_only_events_complete_in_every_mode() {
    // Responses, streaming.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(DATA_ONLY)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi", "stream": true})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("response.completed"), "{text}");
    assert!(!text.contains("stream_truncated"), "{text}");

    // Responses, buffered — the data-only terminal event answers it.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(DATA_ONLY)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed["id"], "resp_1");

    // Messages, buffered — the same stream aggregates to a message.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(DATA_ONLY)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed["content"][0]["text"], "hi");
}

#[tokio::test]
async fn an_event_name_inside_text_is_not_terminal() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(EVENT_NAME_IN_TEXT)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi", "stream": true})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&body);
    // The delta passed through, then the real stream's truncation
    // surfaced — not the quoted name.
    assert!(
        text.contains("see event: response.completed docs"),
        "{text}"
    );
    assert!(text.contains("stream_truncated"), "{text}");
}

#[tokio::test]
async fn parallel_tool_calls_emit_contiguous_blocks() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(PARALLEL_TOOLS)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({"stream": true})),
    )
    .await;
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&body);

    // Each `tool_use` emits whole: exactly one `input_json_delta` per
    // call carrying the complete arguments, and call_1's stop precedes
    // call_2's start — blocks never interleave.
    assert_eq!(text.matches("input_json_delta").count(), 2, "{text}");
    assert!(text.contains("{\\\"a\\\":1}"), "{text}");
    assert!(text.contains("{\\\"b\\\":2}"), "{text}");
    let first_stop = text
        .find("\"index\":0,\"type\":\"content_block_stop\"")
        .expect("stop 0");
    let second_start = text
        .find("\"index\":1,\"type\":\"content_block_start\"")
        .expect("start 1");
    assert!(first_stop < second_start, "{text}");
    // The terminal output completed the message item: "tail" lands as
    // the third block and the stream ends normally.
    assert!(text.contains("tail"), "{text}");
    assert!(text.contains("message_stop"), "{text}");

    // Buffered, the same stream aggregates all three blocks in order.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(PARALLEL_TOOLS)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let content = parsed["content"].as_array().expect("blocks");
    assert_eq!(content.len(), 3);
    assert_eq!(content[0]["id"], "call_1");
    assert_eq!(content[0]["input"], serde_json::json!({"a": 1}));
    assert_eq!(content[1]["id"], "call_2");
    assert_eq!(content[1]["input"], serde_json::json!({"b": 2}));
    assert_eq!(content[2]["text"], "tail");
    assert_eq!(parsed["stop_reason"], "tool_use");
}

#[tokio::test]
async fn nonobject_tool_arguments_fail_the_stream() {
    // Streaming: an error event, never a manufactured message_stop.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(BAD_TOOL_ARGS)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({"stream": true})),
    )
    .await;
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("\"type\":\"error\""), "{text}");
    assert!(!text.contains("message_stop"), "{text}");

    // Buffered: the failure is a 502, not an empty answer.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(BAD_TOOL_ARGS)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 502, "{}", String::from_utf8_lossy(&body));
}

#[tokio::test]
async fn reasoning_and_compaction_signatures_replay_raw_bytes() {
    // First turn: state items with odd whitespace and `A` escapes.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(STATE_ITEMS)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let content = parsed["content"].as_array().expect("blocks");
    assert_eq!(content.len(), 3);
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[2]["type"], "thinking");
    let signature_r = content[0]["signature"]
        .as_str()
        .expect("signature")
        .to_owned();
    let signature_c = content[2]["signature"]
        .as_str()
        .expect("signature")
        .to_owned();

    // Second turn: replay the signatures in order — the upstream input
    // must carry both items byte-identically, the message between them.
    let (gateway2, _control2, upstream2) =
        start(ControlAnswers::single(), move |_| sse(COMPLETED)).await;
    let body = serde_json::json!({
        "model": MODEL,
        "max_tokens": 10,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "thought", "signature": signature_r},
                {"type": "text", "text": "between"},
                {"type": "thinking", "thinking": "packed", "signature": signature_c},
            ]},
            {"role": "user", "content": "again"},
        ],
    });
    let (status, _, _) = post(&gateway2, "/v1/messages", body.to_string().into_bytes()).await;
    assert_eq!(status, 200);

    let sent = upstream2.all();
    let wire = String::from_utf8_lossy(&sent.last().expect("request").body);
    let reasoning_at = wire.find(RAW_REASONING).expect("raw reasoning item");
    let between_at = wire.find("\"between\"").expect("assistant text");
    let compaction_at = wire.find(RAW_COMPACTION).expect("raw compaction item");
    assert!(
        reasoning_at < between_at && between_at < compaction_at,
        "{wire}"
    );
}

#[tokio::test]
async fn a_signature_wrapping_the_wrong_item_kind_is_rejected() {
    let envelope = serde_json::json!({
        "tag": "flyco.reasoning.v1",
        "provider": "openai",
        "model": MODEL,
        "kind": "reasoning",
        "payload": "{\"type\":\"compaction\",\"encrypted_content\":\"x\"}",
    });
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&envelope).expect("envelope"));
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(COMPLETED)).await;
    let body = serde_json::json!({
        "model": MODEL,
        "max_tokens": 10,
        "messages": [{
            "role": "assistant",
            "content": [{"type": "thinking", "thinking": "x", "signature": signature}],
        }],
    });
    let (status, _, _) = post(&gateway, "/v1/messages", body.to_string().into_bytes()).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn an_absent_instructions_field_goes_upstream_empty() {
    let (gateway, _control, upstream) =
        start(ControlAnswers::single(), move |_| sse(COMPLETED)).await;
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    let sent = upstream.all();
    let wire = String::from_utf8_lossy(&sent.last().expect("request").body);
    assert!(wire.contains("\"instructions\":\"\""), "{wire}");
}

#[tokio::test]
async fn count_tokens_needs_no_max_tokens_but_create_does() {
    // GPT path — no `max_tokens` at all.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;
    let body = serde_json::json!({
        "model": MODEL,
        "messages": [{"role": "user", "content": "hello"}],
    });
    let (status, headers, answer) = post(
        &gateway,
        "/v1/messages/count_tokens",
        body.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let parsed: serde_json::Value = serde_json::from_slice(&answer).expect("json");
    assert!(parsed["input_tokens"].as_u64().is_some_and(|n| n > 0));
    assert!(headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-flyco-token-count") && value == "estimate"
    }));

    // Grok path — the same allowance, same marker.
    let (gateway, _control, _upstream) = start_with(
        flyco_core::ModelProvider::Xai,
        flyco_core::ModelChoice {
            model: "grok-4".to_owned(),
            effort: None,
        },
        ControlAnswers::of(vec![Answer::json(200, grok_grant("v1", future_expiry()))]),
        |_| Answer::json(200, Bytes::from_static(b"{\"token_ids\":[1,2,3]}")),
    )
    .await;
    let body = serde_json::json!({
        "model": "grok-4",
        "messages": [{"role": "user", "content": "hello"}],
    });
    let (status, headers, answer) = post(
        &gateway,
        "/v1/messages/count_tokens",
        body.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    assert!(headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-flyco-token-count") && value == "estimate"
    }));

    // `create` without it stays a 400.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), |_| plain(200, b"{}")).await;
    let body = serde_json::json!({
        "model": MODEL,
        "messages": [{"role": "user", "content": "hello"}],
    });
    let (status, _, _) = post(&gateway, "/v1/messages", body.to_string().into_bytes()).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn adaptive_thinking_and_typed_stream_are_handled() {
    // `adaptive` reasons like `enabled`.
    let (gateway, _control, upstream) =
        start(ControlAnswers::single(), move |_| sse(COMPLETED)).await;
    let (status, _, _) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({"thinking": {"type": "adaptive"}})),
    )
    .await;
    assert_eq!(status, 200);
    let sent = upstream.all();
    let wire = String::from_utf8_lossy(&sent.last().expect("request").body);
    assert!(wire.contains("\"reasoning\""), "{wire}");

    // A non-boolean `stream` is a `400`, not a surprise.
    let (status, _, _) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({"stream": "yes"})),
    )
    .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn a_grok_token_answer_without_token_ids_is_502() {
    let (gateway, _control, _upstream) = start_with(
        flyco_core::ModelProvider::Xai,
        flyco_core::ModelChoice {
            model: "grok-4".to_owned(),
            effort: None,
        },
        ControlAnswers::of(vec![Answer::json(200, grok_grant("v1", future_expiry()))]),
        |_| Answer::json(200, Bytes::from_static(b"{\"result\":\"nope\"}")),
    )
    .await;
    let body = serde_json::json!({
        "model": "grok-4",
        "messages": [{"role": "user", "content": "hello"}],
    });
    let (status, _, _) = post(
        &gateway,
        "/v1/messages/count_tokens",
        body.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 502);
}

#[tokio::test]
async fn overlapping_stale_401s_rotate_once() {
    // Both calls leave before either rotates: two 401s on the same
    // version, one control-plane renewal, both replay on the winner.
    // The barrier holds the two v1 401s until both arrive, so a replay
    // can never consume a scripted stale answer.
    let both = Arc::new(tokio::sync::Barrier::new(2));
    let (gateway, control, upstream) = start(
        ControlAnswers::of(vec![
            Answer::json(200, grant("v1", future_expiry())),
            Answer::json(200, grant("v2", future_expiry())),
        ]),
        move |r| match r.header("authorization") {
            Some("Bearer access-v1") => {
                let mut answer = Answer::json(
                    401,
                    Bytes::from_static(br#"{"error":{"message":"expired"}}"#),
                );
                answer.wait_for = Some(both.clone());
                answer
            }
            Some("Bearer access-v2") => sse(COMPLETED),
            _ => panic!("unexpected provider credential"),
        },
    )
    .await;

    let request = serde_json::json!({"model": MODEL, "input": "hi"})
        .to_string()
        .into_bytes();
    let (one, two) = {
        let one = post(&gateway, "/v1/responses", request.clone());
        let two = post(&gateway, "/v1/responses", request.clone());
        futures_util::future::join(one, two).await
    };
    assert_eq!(one.0, 200, "{}", String::from_utf8_lossy(&one.2));
    assert_eq!(two.0, 200, "{}", String::from_utf8_lossy(&two.2));

    // One cold fetch plus one renewal — the second 401 read the winner
    // instead of renewing again.
    assert_eq!(control.all().len(), 2);
    // The replays carried the new bearer and the provider headers.
    let upstream_requests = upstream.all();
    assert_eq!(upstream_requests.len(), 4);
    assert_eq!(
        upstream_requests
            .iter()
            .filter(|r| r.header("authorization") == Some("Bearer access-v2"))
            .count(),
        2
    );
    let replay = upstream_requests
        .iter()
        .find(|r| r.header("authorization") == Some("Bearer access-v2"))
        .expect("rotated replay");
    assert_eq!(replay.header("originator"), Some("flyco"));
    assert!(
        replay
            .header("session-id")
            .is_some_and(|value| !value.is_empty())
    );
}

#[tokio::test]
async fn a_daily_budget_wait_repeats_without_reasking() {
    // The control plane says the account's day is spent; the cooldown
    // repeats the same 429 to the next caller without re-asking.
    let (gateway, control, _upstream) = start(
        ControlAnswers::of(vec![
            Answer::json(
                429,
                Bytes::from_static(
                    b"{\"type\":\"request-budget-exhausted\",\"title\":\"Daily budget\",\"status\":429,\"detail\":\"daily budget spent\"}",
                ),
            )
            .retry_after("3600"),
        ]),
        move |_| sse(COMPLETED),
    )
    .await;

    let request = serde_json::json!({"model": MODEL, "input": "hi"})
        .to_string()
        .into_bytes();
    let (status, headers, body) = post(&gateway, "/v1/responses", request.clone()).await;
    assert_eq!(status, 429, "{}", String::from_utf8_lossy(&body));
    assert!(
        String::from_utf8_lossy(&body).contains("daily request budget"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    let first_after = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| value.parse::<u32>().ok());
    assert_eq!(first_after, Some(3600));

    let (status, headers, body) = post(&gateway, "/v1/responses", request).await;
    assert_eq!(status, 429, "{}", String::from_utf8_lossy(&body));
    assert!(
        String::from_utf8_lossy(&body).contains("daily request budget"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    let second_after = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| value.parse::<u32>().ok());
    assert_eq!(second_after, Some(3600));

    // One control call total — the cooldown held the second.
    let recorded = control.all();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].header("authorization"), Some("Bearer fd_test"),);
    assert!(recorded[0].path.ends_with("/model-access"));
}

/// A terminal `response` that only exists as JSON inside the event —
/// the buffered answer must be its bytes, not a reserialization.
#[tokio::test]
async fn the_buffered_response_is_the_raw_response_member() {
    let raw = format!(r#"{{ "id" : "r", "output": [ {RAW_COMPACTION}, {RAW_REASONING} ] }}"#);
    let events = format!("data: {{\"type\":\"response.completed\",\"response\":{raw}}}\n\n");
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(&events)).await;
    let (status, _, answer) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(answer.as_ref(), raw.as_bytes());
}

/// A message item completing only at the terminal can carry several
/// `output_text` parts — all of them land in the block.
const TWO_PARTS: &str = concat!(
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"first \"},{\"type\":\"output_text\",\"text\":\"second\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n",
);

/// One malformed event — valid JSON framing, invalid JSON payload —
/// interrupts the stream rather than being dropped.
const MALFORMED_EVENT: &str = concat!(
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\",\"output_index\":0}\n\n",
    "data: {not json at all\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
);

#[tokio::test]
async fn every_terminal_output_text_part_is_visible() {
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(TWO_PARTS)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed["content"][0]["text"], "first second");
}

#[tokio::test]
async fn a_malformed_event_interrupts_instead_of_completing() {
    // Buffered: the malformed event fails the request — no message.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(MALFORMED_EVENT)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 502, "{}", String::from_utf8_lossy(&body));

    // Streaming: an error event, never a fabricated message_stop.
    let (gateway, _control, _upstream) =
        start(ControlAnswers::single(), move |_| sse(MALFORMED_EVENT)).await;
    let (status, _, body) = post(
        &gateway,
        "/v1/messages",
        messages_body(&serde_json::json!({"stream": true})),
    )
    .await;
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("\"type\":\"error\""), "{text}");
    assert!(!text.contains("message_stop"), "{text}");
}

/// The rotated bearer 401s too: the grant is invalidated and cooled
/// down — the very next request fails without asking either side again.
#[tokio::test]
async fn a_second_401_on_the_rotated_grant_cools_down() {
    let (gateway, control, upstream) = start(
        ControlAnswers::of(vec![
            Answer::json(200, grant("v1", future_expiry())),
            Answer::json(200, grant("v2", future_expiry())),
        ]),
        move |_| {
            Answer::json(
                401,
                Bytes::from_static(b"{\"error\":{\"message\":\"expired\"}}"),
            )
        },
    )
    .await;

    let request = serde_json::json!({"model": MODEL, "input": "hi"})
        .to_string()
        .into_bytes();
    // v1 -> 401, rotate, v2 -> 401, stop: the vendor's own 401 surfaces.
    let (status, _, body) = post(&gateway, "/v1/responses", request.clone()).await;
    assert_eq!(status, 400, "{}", String::from_utf8_lossy(&body));

    // The cooldown answers the next call itself — no control-plane ask,
    // no vendor call.
    let (status, headers, body) = post(&gateway, "/v1/responses", request).await;
    assert_eq!(status, 503, "{}", String::from_utf8_lossy(&body));
    assert!(
        headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
    );
    assert_eq!(control.all().len(), 2);
    assert_eq!(upstream.all().len(), 2);
}

// ── Launch: provider render → daemon config → live listener ──
//
// The seam `GatewayConfig::upstream` (serde-skipped — a config file can
// never name it) points `start_for` at the loopback fake, so the whole
// path a provisioned machine would take is exercised except the vendor's
// address.

use crate::config::{ClaudeAuth, DaemonConfig, GatewayConfig, InProcessAgent};
use flyco_provider::flycod;

fn bootstrap(auth: flyco_provider::HarnessCredential) -> flyco_provider::DaemonBootstrap {
    flyco_provider::DaemonBootstrap {
        session: SessionId::generate(),
        provider: flyco_core::CloudProviderKind::Azure,
        runtime: flyco_core::Runtime::Vm,
        control_plane_url: "https://flyco.test/".to_owned(),
        daemon_token: "fd_test".to_owned(),
        permission_mode: flyco_core::PermissionMode::Default,
        auth,
        repos: Vec::new(),
        github: flyco_provider::GitAccess {
            token: "gho_test".to_owned(),
            identity: flyco_provider::GitIdentity {
                name: "Test".to_owned(),
                email: "test@example.com".to_owned(),
            },
        },
        machine_origin: flyco_core::MachineOrigin::Auto,
        machine: flyco_provider::testing::session_machine(),
        resume_session_id: None,
        model: flyco_core::ModelChoice {
            model: MODEL.to_owned(),
            effort: None,
        },
        computer_use: false,
        mcp_servers: Vec::new(),
    }
}

fn gateway_bootstrap(harness: flyco_core::GatewayHarness) -> flyco_provider::DaemonBootstrap {
    bootstrap(flyco_provider::HarnessCredential::Gateway(
        flyco_core::ModelGateway {
            provider: flyco_core::ModelProvider::OpenAi,
            harness,
        },
    ))
}

/// The rendered bootstrap as a `DaemonConfig` whose `[gateway].upstream`
/// points at `upstream` — what `start_for` runs against a loopback fake.
fn launch_ready(bootstrap: &flyco_provider::DaemonBootstrap, upstream: &Fake) -> DaemonConfig {
    let rendered = flycod::render(bootstrap).expect("the provisioner renders");
    assert!(
        !rendered.contains("FLYCO_MODEL_KEY") || !rendered.contains("access-"),
        "the rendered configuration carries no key material"
    );
    let mut config: DaemonConfig =
        toml::from_str(&rendered).expect("the daemon's own loader accepts the render");
    config
        .gateway
        .as_mut()
        .expect("a gateway session has a [gateway] table")
        .upstream = Some(upstream.url());
    config
}

/// The upstream fake answers one terminal SSE event — the buffered path
/// reads `response.completed` out of the event stream, so a bare JSON
/// body would be the malformed answer it is.
fn canned(_: &Recorded) -> Answer {
    Answer {
        status: 200,
        content_type: "text/event-stream",
        headers: Vec::new(),
        body: Bytes::from_static(
            b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"output\":[]}}\n\n",
        ),
        wait_for: None,
    }
}

#[tokio::test]
async fn a_rendered_claude_gateway_session_opens_a_real_listener() {
    let upstream = fake(canned).await;
    let mut config = launch_ready(
        &gateway_bootstrap(flyco_core::GatewayHarness::ClaudeCode),
        &upstream,
    );
    let api_control = ControlAnswers::single();
    let control = fake(move |recorded| {
        if recorded.method == "POST" && recorded.path.ends_with("/model-access") {
            api_control
                .queue
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or_else(|| Answer::json(200, grant("v1", future_expiry())))
        } else {
            Answer::json(404, Bytes::from_static(b"{}"))
        }
    })
    .await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("the gateway launches")
        .expect("a gateway session gets a listener");

    // The agent-side binding: an isolated auth pointing at the listener.
    let claude = config.claude.as_ref().expect("claude");
    match &claude.auth {
        ClaudeAuth::Gateway {
            origin, isolation, ..
        } => {
            assert_eq!(origin.as_str(), gateway.origin());
            assert_eq!(
                isolation.config_dir,
                std::path::PathBuf::from(flycod::CLAUDE_CONFIG_DIR)
            );
        }
        other => panic!("the gateway wiring replaced the auth: {other:?}"),
    }
    // The key reaches neither the config's Debug nor the render.
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(gateway.key()),
        "Debug carries the local key"
    );

    // And the listener really answers /v1 — the local key is the bearer,
    // and the vendor grant goes upstream.
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"}).to_string(),
    )
    .await;
    assert_eq!(status, 200);
    let sent = upstream.all();
    assert_eq!(
        sent[0].header("authorization"),
        Some("Bearer access-v1"),
        "the vendor grant reached upstream"
    );
}

#[tokio::test]
async fn a_rendered_codex_gateway_session_merges_the_provider_table() {
    let upstream = fake(canned).await;
    let mut config = launch_ready(
        &gateway_bootstrap(flyco_core::GatewayHarness::Codex),
        &upstream,
    );
    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("the gateway launches")
        .expect("a listener");

    let acp = config.acp.as_ref().expect("acp");
    assert_eq!(acp.in_process, Some(InProcessAgent::Codex));
    assert_eq!(
        acp.env.get("FLYCO_MODEL_KEY").map(String::as_str),
        Some(gateway.key())
    );
    let config_toml = acp
        .files
        .iter()
        .find(|file| file.path.file_name().is_some_and(|n| n == "config.toml"))
        .expect("the provisioned config.toml is still there");
    let table: toml::Table = config_toml.contents.parse().expect("merged toml parses");
    assert_eq!(table["model_provider"].as_str(), Some("flyco"));
    assert_eq!(table["model"].as_str(), Some(MODEL));
    let provider = &table["model_providers"]["flyco"];
    assert_eq!(
        provider["base_url"].as_str(),
        Some(format!("{}/v1", gateway.origin()).as_str())
    );
    assert_eq!(provider["wire_api"].as_str(), Some("responses"));
    assert_eq!(provider["env_key"].as_str(), Some("FLYCO_MODEL_KEY"));
    assert_eq!(provider["requires_openai_auth"].as_bool(), Some(false));

    // The key is in `acp.env` by design — and nowhere else it could leak:
    // not argv, not the merged file, not Debug.
    assert!(
        !acp.args.iter().any(|arg| arg.contains(gateway.key())),
        "the key reached argv"
    );
    assert!(
        !acp.files
            .iter()
            .any(|file| file.contents.contains(gateway.key())),
        "the key reached a config file"
    );
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(gateway.key()),
        "Debug carries the local key"
    );
}

#[tokio::test]
async fn a_rendered_pi_gateway_session_writes_the_private_provider() {
    let upstream = fake(canned).await;
    let mut config = launch_ready(
        &gateway_bootstrap(flyco_core::GatewayHarness::Pi),
        &upstream,
    );
    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("the gateway launches")
        .expect("a listener");

    let acp = config.acp.as_ref().expect("acp");
    assert_eq!(acp.agent, "pi");
    assert_eq!(
        acp.model.as_deref(),
        Some(format!("flyco/{MODEL}").as_str())
    );
    for (name, value) in [
        ("FLYCO_MODEL_KEY", gateway.key()),
        ("PI_SKIP_VERSION_CHECK", "1"),
        ("PI_ACP_PI_COMMAND", flycod::PI_BIN),
        ("PI_CODING_AGENT_DIR", flycod::PI_AGENT_DIR),
    ] {
        assert_eq!(acp.env.get(name).map(String::as_str), Some(value), "{name}");
    }
    // The Default-only mode mapping the selection is pinned to.
    assert!(
        acp.modes.contains_key(&flyco_core::PermissionMode::Default),
        "pi's mode table holds the default mode"
    );

    // models.json names the gateway provider — `apiKey` stays the
    // environment *reference*, never the key itself.
    let models_json = acp
        .files
        .iter()
        .find(|file| file.path.ends_with("models.json"))
        .expect("models.json");
    let models: serde_json::Value =
        serde_json::from_str(&models_json.contents).expect("models.json parses");
    assert_eq!(
        models["providers"]["flyco"]["baseUrl"],
        serde_json::json!(format!("{}/v1", gateway.origin()))
    );
    assert_eq!(
        models["providers"]["flyco"]["api"],
        serde_json::json!("openai-responses")
    );
    assert_eq!(
        models["providers"]["flyco"]["apiKey"],
        serde_json::json!("$FLYCO_MODEL_KEY")
    );
    assert_eq!(
        models["providers"]["flyco"]["models"][0]["id"],
        serde_json::json!(MODEL)
    );
    assert!(
        !models_json.contents.contains(gateway.key()),
        "the key reached models.json"
    );
    let settings = acp
        .files
        .iter()
        .find(|file| file.path.ends_with("settings.json"))
        .expect("settings.json");
    let settings: serde_json::Value =
        serde_json::from_str(&settings.contents).expect("settings.json parses");
    assert_eq!(settings["defaultProvider"], serde_json::json!("flyco"));
    assert_eq!(settings["defaultModel"], serde_json::json!(MODEL));
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(gateway.key()),
        "Debug carries the local key"
    );
}

#[tokio::test]
async fn a_rendered_may_gateway_session_binds_the_agent_home() {
    let upstream = fake(canned).await;
    let mut config = launch_ready(
        &gateway_bootstrap(flyco_core::GatewayHarness::May),
        &upstream,
    );
    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    config.may.as_mut().expect("may").budget_paused = true;
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("the gateway launches")
        .expect("a listener");

    let may = config.may.as_ref().expect("may");
    let binding = may.gateway.as_ref().expect("the gateway binding");
    assert_eq!(binding.origin, gateway.origin());
    assert_eq!(binding.key, gateway.key());
    assert_eq!(binding.home, std::path::PathBuf::from(flycod::MAY_HOME));
    assert_eq!(config.harness, flyco_core::DriverKind::May);
    // The session's recorded pause arms the gate before anything connects.
    assert!(
        *binding.paused.borrow(),
        "a budget-paused session's binding carries the shut gate"
    );
    assert!(
        *gateway.paused.borrow(),
        "the listener itself opened paused"
    );
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(gateway.key()),
        "Debug carries the local key"
    );
}

#[tokio::test]
async fn an_external_acp_gateway_session_gets_the_standard_env_pairs() {
    // The operator's generic `[acp]` — not rendered by the provider, so
    // the [gateway] table names a provider and no harness.
    let upstream = fake(canned).await;
    let mut bootstrap = bootstrap(flyco_provider::HarnessCredential::Codex(
        flyco_provider::CodexCredential::Inherit,
    ));
    bootstrap.model.effort = Some("high".to_owned());
    // An external agent: same table shape, no in-process driver and no
    // auth method — an operator-written [acp] for the launcher's
    // validation.
    let mut config: DaemonConfig =
        toml::from_str(&flycod::render(&bootstrap).expect("renders")).expect("loads");
    let rendered_acp = config.acp.as_mut().expect("the render wrote [acp]");
    rendered_acp.agent = "external-agent".to_owned();
    rendered_acp.in_process = None;
    rendered_acp.auth_method = None;
    config.gateway = Some(GatewayConfig {
        provider: flyco_core::ModelProvider::OpenAi,
        harness: None,
        upstream: Some(upstream.url()),
    });
    bootstrap.machine = flyco_provider::testing::session_machine();

    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("the gateway launches")
        .expect("a listener");

    let acp = config.acp.as_ref().expect("acp");
    for (name, value) in [
        ("OPENAI_BASE_URL", format!("{}/v1", gateway.origin())),
        ("OPENAI_API_KEY", gateway.key().to_owned()),
        ("OPENAI_MODEL", MODEL.to_owned()),
        ("ANTHROPIC_BASE_URL", gateway.origin()),
        ("ANTHROPIC_API_KEY", gateway.key().to_owned()),
        ("ANTHROPIC_MODEL", MODEL.to_owned()),
    ] {
        assert_eq!(
            acp.env.get(name).map(String::as_str),
            Some(value.as_str()),
            "{name}"
        );
    }
    // The external agent's effort stays its own config — `harness: None`
    // never clears it, because there is no launcher-level reason to.
    assert_eq!(acp.effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn a_native_configuration_opens_no_gateway() {
    let upstream = fake(canned).await;
    let bootstrap = bootstrap(flyco_provider::HarnessCredential::ClaudeCode(
        flyco_provider::ClaudeCredential::ApiKey {
            key: "sk-ant-native".to_owned(),
        },
    ));
    let rendered = flycod::render(&bootstrap).expect("renders");
    assert!(
        !rendered.contains("[gateway]"),
        "a native session renders no [gateway] table:\n{rendered}"
    );
    let mut config: DaemonConfig = toml::from_str(&rendered).expect("loads");
    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("native is not an error");
    assert!(gateway.is_none(), "no listener starts without [gateway]");
    // And the Claude table kept its real credential — nothing was
    // rewritten to the listener.
    assert!(matches!(
        config.claude.as_ref().expect("claude").auth,
        ClaudeAuth::ApiKey { .. }
    ));
    drop(upstream);
}

#[tokio::test]
async fn a_gateway_session_with_a_native_credential_is_refused() {
    // A [claude] table still holding an API key while the [gateway]
    // names it: the two disagree, and disagreement is a failed launch —
    // never a login.
    let upstream = fake(canned).await;
    let bootstrap = bootstrap(flyco_provider::HarnessCredential::ClaudeCode(
        flyco_provider::ClaudeCredential::ApiKey {
            key: "sk-ant-native".to_owned(),
        },
    ));
    let mut config: DaemonConfig =
        toml::from_str(&flycod::render(&bootstrap).expect("renders")).expect("loads");
    config.gateway = Some(GatewayConfig {
        provider: flyco_core::ModelProvider::OpenAi,
        harness: Some(flyco_core::GatewayHarness::ClaudeCode),
        upstream: Some(upstream.url()),
    });
    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let error = super::start_for(&mut config, Some(&api))
        .await
        .expect_err("a credential under a gateway selection is refused");
    assert!(error.to_string().contains("credential"), "{error}");
}

#[tokio::test]
async fn a_gateway_harness_that_does_not_match_the_driver_is_refused() {
    // `[gateway] harness = "codex"` on a `[claude]` config — the two were
    // rendered from different selections, so the launch stops.
    let upstream = fake(canned).await;
    let mut config = launch_ready(
        &gateway_bootstrap(flyco_core::GatewayHarness::ClaudeCode),
        &upstream,
    );
    config.gateway.as_mut().expect("gateway").harness = Some(flyco_core::GatewayHarness::Codex);
    let control = fake(|_| Answer::json(404, Bytes::from_static(b"{}"))).await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let error = super::start_for(&mut config, Some(&api))
        .await
        .expect_err("a mismatched selection is refused");
    assert!(error.to_string().contains("codex"), "{error}");
}

// ── Effort, centrally applied ──

/// The request's recorded body as parsed JSON.
fn sent_body(sent: &Recorded) -> serde_json::Value {
    serde_json::from_slice(&sent.body).expect("upstream body parses")
}

#[tokio::test]
async fn the_selected_effort_reaches_the_responses_upstream() {
    let (gateway, _control, upstream) = start_with(
        flyco_core::ModelProvider::OpenAi,
        flyco_core::ModelChoice {
            model: MODEL.to_owned(),
            effort: Some("high".to_owned()),
        },
        ControlAnswers::single(),
        canned,
    )
    .await;
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"}).to_string(),
    )
    .await;
    assert_eq!(status, 200);
    let sent = sent_body(&upstream.all()[0]);
    assert_eq!(sent["reasoning"]["effort"], serde_json::json!("high"));
}

#[tokio::test]
async fn the_selected_effort_reaches_the_messages_upstream_with_summary_intact() {
    let (gateway, _control, upstream) = start_with(
        flyco_core::ModelProvider::OpenAi,
        flyco_core::ModelChoice {
            model: MODEL.to_owned(),
            effort: Some("low".to_owned()),
        },
        ControlAnswers::single(),
        |_| {
            Answer {
                status: 200,
                content_type: "text/event-stream",
                headers: Vec::new(),
                body: Bytes::from_static(
                    b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"output\":[]}}\n\n",
                ),
                wait_for: None,
            }
        },
    )
    .await;
    // A Messages request with thinking enabled — `to_wire` puts
    // `summary: "auto"` beside the effort, and both must survive.
    let (status, _, _) = post(
        &gateway,
        "/v1/messages",
        serde_json::json!({
            "model": MODEL,
            "max_tokens": 64,
            "thinking": {"type": "enabled", "budget_tokens": 32},
            "messages": [{"role": "user", "content": "hi"}],
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, 200);
    let sent = sent_body(&upstream.all()[0]);
    assert_eq!(sent["reasoning"]["effort"], serde_json::json!("low"));
    assert_eq!(sent["reasoning"]["summary"], serde_json::json!("auto"));
}

#[tokio::test]
async fn no_selected_effort_adds_no_reasoning_on_the_responses_path() {
    let (gateway, _control, upstream) = start(ControlAnswers::single(), canned).await;
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"}).to_string(),
    )
    .await;
    assert_eq!(status, 200);
    let sent = sent_body(&upstream.all()[0]);
    assert!(
        sent.get("reasoning").is_none(),
        "no effort was chosen, so no reasoning field appears: {sent}"
    );
}

// ── Managed refresh: the one route a ChatGPT session's listener serves ──
//
// Codex's own renewer POSTs `{grant_type, refresh_token}` to
// `CODEX_REFRESH_TOKEN_URL_OVERRIDE`; the listener's credential is the
// capability `auth.json` carries, and its answer is the grant's next
// bearer — never a vendor refresh token, never an inference route.

use crate::config::ManagedChatGpt;

fn managed_material() -> ManagedChatGpt {
    ManagedChatGpt {
        id_token: "id-token".to_owned(),
        access_token: "access-v0".to_owned(),
        account_id: "acct-1".to_owned(),
        version: "v0".to_owned(),
    }
}

/// Starts a refresh listener + control fake on loopback; the returned
/// capability is the secret the session's `auth.json` would carry.
async fn refresh_start(control: Arc<ControlAnswers>) -> (Gateway, Fake, String) {
    let control_answers = control.clone();
    let control_fake = fake(move |recorded| {
        if recorded.method == "POST" && recorded.path.ends_with("/model-access") {
            control_answers
                .queue
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or_else(|| Answer::json(200, grant("v1", future_expiry())))
        } else {
            Answer::json(404, Bytes::from_static(b"{}"))
        }
    })
    .await;
    let session = SessionId::generate();
    let api = HttpControlApi::new(
        Url::parse(&control_fake.url()).expect("control url"),
        session,
        "fd_test".to_owned(),
    );
    let capability = uuid::Uuid::new_v4().to_string();
    let gateway = Gateway::managed(api, managed_material(), capability.clone())
        .await
        .expect("the refresh listener binds");
    (gateway, control_fake, capability)
}

/// POSTs a Codex renewer's body — it presents no gateway key: the
/// capability in the body is the credential.
async fn post_refresh(
    gateway: &Gateway,
    body: serde_json::Value,
) -> (u16, Vec<(String, String)>, Bytes) {
    let response = zenwave::client()
        .post(format!("{}/oauth/token", gateway.origin()))
        .expect("post")
        .header("content-type", "application/json")
        .expect("content-type")
        .bytes_body(body.to_string().into_bytes())
        .await
        .expect("response");
    let status = response.status().as_u16();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(key, value)| {
            (
                key.to_string(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let body = response.into_bytes().await.expect("body");
    (status, headers, body)
}

fn refresh_body(capability: &str) -> serde_json::Value {
    serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": capability,
        "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
        "refresh_reason": "interval",
    })
}

#[tokio::test]
async fn the_refresh_route_rejects_anything_but_the_capability() {
    let (gateway, control, capability) = refresh_start(ControlAnswers::single()).await;

    let (status, _, _) = post_refresh(&gateway, refresh_body("not-the-capability")).await;
    assert_eq!(status, 401);

    let (status, _, _) = post_refresh(
        &gateway,
        serde_json::json!({
            "grant_type": "authorization_code",
            "refresh_token": capability,
        }),
    )
    .await;
    assert_eq!(status, 401);

    let (status, _, _) = post_refresh(&gateway, serde_json::json!("junk")).await;
    assert_eq!(status, 400);

    // None of it reached the control plane.
    assert_eq!(control.recorded().len(), 0);
}

#[tokio::test]
async fn the_refresh_route_issues_the_rotated_bearer_and_nothing_else() {
    let (gateway, control, capability) = refresh_start(ControlAnswers::single()).await;

    let (status, headers, body) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "cache-control" && v == "no-store"),
        "the answer is marked no-store"
    );
    let answer: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(answer["access_token"], "access-v1");
    // The refresh token handed back is the session-local capability —
    // the vendor's is never anywhere on the machine.
    assert_eq!(answer["refresh_token"], serde_json::json!(capability));
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("chatgpt-refresh"), "{text}");

    // Exactly one control-plane call, and it named no vendor token.
    let sent = control.recorded();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].1.ends_with("/model-access"), "{}", sent[0].1);
    let sent_body = String::from_utf8_lossy(&sent[0].2);
    assert!(!sent_body.contains("refresh_token"), "{sent_body}");
}

#[tokio::test]
async fn a_forced_re_ask_is_the_same_rotation_not_a_second_redemption() {
    let (gateway, control, capability) = refresh_start(ControlAnswers::single()).await;

    let (status, _, first) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 200);
    let (status, _, second) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 200);
    assert_eq!(first, second, "the same rotation is answered again");

    // One upstream call for both asks.
    assert_eq!(control.recorded().len(), 1);
}

#[tokio::test]
async fn every_renewal_names_the_grant_it_was_issued_from() {
    let answers = ControlAnswers::of(vec![
        Answer::json(200, grant("v1", future_expiry())),
        Answer::json(200, grant("v2", future_expiry())),
        // The control plane answering the version it was just told about
        // is a refusal, not a rotation.
        Answer::json(200, grant("v2", future_expiry())),
    ]);
    let (gateway, control, capability) = refresh_start(answers).await;

    // The first renewal names the version the session was provisioned at.
    let (status, _, _) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 200);
    let sent = control.recorded();
    assert_eq!(sent.len(), 1);
    let request: serde_json::Value = serde_json::from_slice(&sent[0].2).expect("JSON");
    assert_eq!(request["rejected_version"], "v0");

    // Past the dedup window the next renewal names the grant it just
    // issued — never the stale bearer.
    gateway.force_refresh_renewal().await;
    let (status, _, body) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 200);
    let answer: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(answer["access_token"], "access-v2");
    let sent = control.recorded();
    assert_eq!(sent.len(), 2);
    let request: serde_json::Value = serde_json::from_slice(&sent[1].2).expect("JSON");
    assert_eq!(request["rejected_version"], "v1");

    // The version it already issued coming back is a refusal: nothing
    // gets re-served, and the bearer the renewer holds stays dead.
    gateway.force_refresh_renewal().await;
    let (status, _, _) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 503);
}

#[tokio::test]
async fn a_grant_that_moved_workspaces_is_not_renewed() {
    let answers = ControlAnswers::of(vec![Answer::json(
        200,
        Bytes::from(
            serde_json::json!({
                "provider": "openai",
                "model": MODEL,
                "access_token": "access-other",
                "account_id": "acct-2",
                "expires_at_unix": future_expiry(),
                "version": "v2",
            })
            .to_string(),
        ),
    )]);
    let (gateway, _control, capability) = refresh_start(answers).await;

    let (status, _, _) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn the_refresh_listener_serves_no_inference_route() {
    let (gateway, control, _capability) = refresh_start(ControlAnswers::single()).await;

    // Inference routes do not exist here — not even with the local key.
    let (status, _, _) = post(
        &gateway,
        "/v1/responses",
        serde_json::json!({"model": MODEL, "input": "hi"}).to_string(),
    )
    .await;
    assert_eq!(status, 404);
    let response = zenwave::client()
        .get(format!("{}/v1/models", gateway.origin()))
        .expect("get")
        .bearer_auth(gateway.key())
        .await
        .expect("response");
    assert_eq!(response.status().as_u16(), 404);
    // Nor did anything reach the control plane.
    assert_eq!(control.recorded().len(), 0);
}

/// A managed `ChatGPT` render: `[acp.managed_chatgpt]` and no `[gateway]`.
fn managed_ready() -> DaemonConfig {
    let bootstrap = bootstrap(flyco_provider::HarnessCredential::Codex(
        flyco_provider::CodexCredential::ChatGpt {
            id_token: "header.payload.signature".to_owned(),
            access_token: "chatgpt-access".to_owned(),
            account_id: "acc_01JD".to_owned(),
            version: "ver_01JD".to_owned(),
        },
    ));
    let rendered = flycod::render(&bootstrap).expect("the provisioner renders");
    let config: DaemonConfig =
        toml::from_str(&rendered).expect("the daemon's own loader accepts the render");
    assert!(
        config.gateway.is_none(),
        "a managed session has no [gateway]"
    );
    // The managed table is the whole point — and it holds no refresh
    // token: the vendor's never leaves the control plane.
    assert!(rendered.contains("managed_chatgpt"));
    assert!(
        !rendered.contains("refresh_token"),
        "the provisioned config carries no vendor refresh token"
    );
    config
}

#[tokio::test]
async fn a_managed_chatgpt_session_opens_a_refresh_listener() {
    let mut config = managed_ready();
    let control_answers = ControlAnswers::of(vec![Answer::json(
        200,
        Bytes::from(
            serde_json::json!({
                "provider": "openai",
                "model": MODEL,
                "access_token": "access-v1",
                "account_id": "acc_01JD",
                "expires_at_unix": future_expiry(),
                "version": "v1",
            })
            .to_string(),
        ),
    )]);
    let answers = control_answers.clone();
    let control = fake(move |recorded| {
        if recorded.method == "POST" && recorded.path.ends_with("/model-access") {
            answers
                .queue
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or_else(|| Answer::json(500, Bytes::from_static(b"{}")))
        } else {
            Answer::json(404, Bytes::from_static(b"{}"))
        }
    })
    .await;
    let api = HttpControlApi::new(
        Url::parse(&control.url()).expect("control url"),
        config.session,
        "fd_test".to_owned(),
    );
    let gateway = super::start_for(&mut config, Some(&api))
        .await
        .expect("the listener launches")
        .expect("a managed session gets a refresh listener");

    // The agent-side binding: the renewer override on the agent's env and
    // its TUI's alike, naming only this listener.
    let acp = config.acp.as_ref().expect("acp");
    let override_url = format!("{}/oauth/token", gateway.origin());
    for env in [&acp.env, &acp.tui.as_ref().expect("a tui").env] {
        assert_eq!(
            env.get("CODEX_REFRESH_TOKEN_URL_OVERRIDE")
                .map(String::as_str),
            Some(override_url.as_str()),
        );
    }

    // The auth.json carries the identity set and the session-local
    // capability — and no vendor refresh token.
    let auth = acp
        .files
        .iter()
        .find(|file| file.path.ends_with("auth.json"))
        .expect("a managed session writes auth.json");
    let auth: serde_json::Value = serde_json::from_str(&auth.contents).expect("auth.json is JSON");
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["tokens"]["id_token"], "header.payload.signature");
    assert_eq!(auth["tokens"]["access_token"], "chatgpt-access");
    assert_eq!(auth["tokens"]["account_id"], "acc_01JD");
    let capability = auth["tokens"]["refresh_token"]
        .as_str()
        .expect("a session-local capability")
        .to_owned();
    assert!(!capability.contains("chatgpt-refresh"));
    assert!(
        !format!("{config:?}").contains("chatgpt-access"),
        "Debug carries no bearer material"
    );
    assert!(
        !format!("{config:?}").contains("acc_01JD"),
        "Debug carries no account identity"
    );

    // And the listener redeems the capability — a real rotation served to
    // the renewer's own request shape.
    let (status, _, body) = post_refresh(&gateway, refresh_body(&capability)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let answer: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(answer["access_token"], "access-v1");
}

/// The budget gate is not a polite refusal — a pause drops a connection
/// already serving, and while it stands nothing new reaches the upstream
/// or the control plane, even a request carrying a valid key.
#[tokio::test]
async fn a_budget_pause_shuts_the_gate_mid_connection() {
    let (gateway, control, upstream) = start_may(
        vec![may_model("may-a", &[])],
        ControlAnswers::single(),
        |_| sse(COMPLETED),
    )
    .await;

    let responses = || {
        serde_json::json!({
            "model": "may-a",
            "stream": false,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}],
        })
        .to_string()
        .into_bytes()
    };

    let (status, _, _) = post(&gateway, "/v1/responses", responses()).await;
    assert_eq!(status, 200);
    let calls = |fake: &Fake| fake.all().len();
    let upstream_calls = calls(&upstream);
    let control_calls = calls(&control);

    let address = gateway.address;
    let mut held = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    held.write_all(
        format!(
            "POST /v1/responses HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\nexpect: 100-continue\r\ncontent-length: 10000\r\n\r\n",
            gateway.key()
        )
        .as_bytes(),
    )
    .await
    .expect("headers");
    let mut continued = [0_u8; b"HTTP/1.1 100 Continue\r\n\r\n".len()];
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        held.read_exact(&mut continued),
    )
    .await
    .expect("continue deadline")
    .expect("continue headers");
    assert_eq!(&continued, b"HTTP/1.1 100 Continue\r\n\r\n");

    gateway.paused.send_replace(true);
    assert_closed(&mut held).await;

    let mut refused = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect while paused");
    match refused
        .write_all(
            format!(
                "POST /v1/responses HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{{}}",
                gateway.key()
            )
            .as_bytes(),
        )
        .await
    {
        Ok(()) => assert_closed(&mut refused).await,
        Err(error) => assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::NotConnected
            ),
            "unexpected write failure: {error}"
        ),
    }
    assert_eq!(
        calls(&upstream),
        upstream_calls,
        "no upstream call under the pause"
    );
    assert_eq!(
        calls(&control),
        control_calls,
        "no control-plane call under the pause either"
    );

    gateway.paused.send_replace(false);
    let (status, _, _) = post(&gateway, "/v1/responses", responses()).await;
    assert_eq!(status, 200);
    assert_eq!(
        calls(&upstream),
        upstream_calls + 1,
        "the resumed gateway serves again"
    );
}

/// A closed socket — only a clean EOF or a reset is a close; anything
/// else read is the peer still answering.
async fn assert_closed(socket: &mut tokio::net::TcpStream) {
    let mut buf = [0_u8; 64];
    match tokio::time::timeout(std::time::Duration::from_secs(2), socket.read(&mut buf)).await {
        Err(elapsed) => panic!("the socket did not close within {elapsed}"),
        Ok(Err(error)) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset),
        Ok(Ok(0)) => {}
        Ok(Ok(n)) => panic!("the closed socket still answers: {n} bytes"),
    }
}
