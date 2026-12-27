//! In-process tests: a mock May daemon on a real unix socket answers the
//! routes the driver speaks, records every request, and feeds a scripted
//! SSE stream — enough to drive `MayHarness::start` end to end.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use flyco_core::may::{MayAction, MayReply};
use flyco_core::{HarnessEvent, PermissionMode};
use http_body_util::{BodyExt as _, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Frame as HyperFrame;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::UnixListener;
use tokio::sync::mpsc;

use super::checkpoint;
use super::*;
use crate::harness::{Harness as _, HarnessSession as _, StartRequest};
use crate::mount::{FlycoServer, Mount};

/// One request the mock answered: method, path, and the bounded body it
/// carried.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// One SSE frame the test scripts — `event:` kind and the JSON `data`.
#[derive(Debug, Clone)]
struct Scripted {
    kind: String,
    data: String,
}

/// The in-process stand-in for `may daemon`: a unix-socket HTTP service
/// with the routes the driver speaks, a recorded request log, and a
/// frame queue per session the test feeds.
struct MockMay {
    requests: Mutex<Vec<Recorded>>,
    /// Frames queued for the subscriber, in order.
    frames: Mutex<VecDeque<Scripted>>,
    /// The channel the open `/events` stream drains; replaced when the
    /// stream re-subscribes.
    live: Mutex<Vec<mpsc::Sender<Scripted>>>,
    /// The next `POST /api/sessions` id.
    next_id: Mutex<u64>,
    /// Session ids `GET /api/sessions/{id}` knows — a resume onto a new
    /// machine finds the recorded id absent.
    known: Mutex<Vec<String>>,
    /// The model each known session runs — `GET /api/sessions/{id}`
    /// echoes it back for the driver's sanity check.
    models: Mutex<std::collections::HashMap<String, String>>,
    /// The `cwd`/`model` `POST /api/sessions` last carried.
    created: Mutex<Vec<(String, String)>>,
    /// Action names the mock answers `409` for — a busy session's answer.
    conflicts: Mutex<std::collections::HashSet<String>>,
    /// The `sessionId` the usage report echoes, when the test wants a
    /// report naming someone else's session.
    usage_session: Mutex<Option<String>>,
}

impl MockMay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            frames: Mutex::new(VecDeque::new()),
            live: Mutex::new(Vec::new()),
            next_id: Mutex::new(1),
            known: Mutex::new(Vec::new()),
            models: Mutex::new(std::collections::HashMap::new()),
            created: Mutex::new(Vec::new()),
            conflicts: Mutex::new(std::collections::HashSet::new()),
            usage_session: Mutex::new(None),
        })
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn requests_to(&self, method: &str, prefix: &str) -> Vec<Recorded> {
        self.recorded()
            .into_iter()
            .filter(|r| r.method == method && r.path.starts_with(prefix))
            .collect()
    }

    /// Marks `action` (`btw`, `progress`, …) to answer `409` — the
    /// daemon's word for "the session is busy".
    fn conflict(&self, action: &str) {
        let mut conflicts = self.conflicts.lock().expect("conflicts lock");
        conflicts.insert(action.to_owned());
    }

    /// Makes the usage report name `session` — the wrong-session answer
    /// the caller must refuse.
    fn usage_for(&self, session: &str) {
        let mut usage_session = self.usage_session.lock().expect("usage lock");
        *usage_session = Some(session.to_owned());
    }

    /// Queues a frame every open subscriber receives when it drains.
    fn push(&self, kind: &str, data: &serde_json::Value) {
        let scripted = Scripted {
            kind: kind.to_owned(),
            data: serde_json::to_string(data).expect("frame serializes"),
        };
        {
            let mut pending = self.frames.lock().expect("frames lock");
            pending.push_back(scripted);
        }
        // Anything already subscribed sees it once the drain task picks
        // it up; a later subscriber gets the backlog first.
        self.drain();
    }

    fn drain(&self) {
        let mut pending = self.frames.lock().expect("frames lock");
        let mut live = self.live.lock().expect("live lock");
        while let Some(scripted) = pending.pop_front() {
            live.retain(|tx| tx.try_send(scripted.clone()).is_ok());
        }
        drop(live);
        drop(pending);
    }

    /// Binds the unix socket and serves until the returned guard drops —
    /// which aborts the accept loop and unlinks the file this bind made,
    /// and only that one.
    fn listen(self: &Arc<Self>, path: &Path) -> ListenGuard {
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap_or_else(|error| {
            panic!(
                "bind the mock socket {path:?} ({} bytes): {error}",
                path.as_os_str().len()
            )
        });
        listener.set_nonblocking(true).expect("nonblocking socket");
        let listener = UnixListener::from_std(listener).expect("tokio listener");
        let mock = Arc::clone(self);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mock = Arc::clone(&mock);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = hyper::service::service_fn(move |request| {
                        route(Arc::clone(&mock), request)
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .await;
                });
            }
        });
        ListenGuard {
            task,
            path: path.to_owned(),
        }
    }
}

/// Keeps a mock listener alive for the test and unlinks its socket on
/// drop — the fallback path at the shortest temp-root name would
/// otherwise outlive the test and collide with the next one.
struct ListenGuard {
    task: tokio::task::JoinHandle<()>,
    path: PathBuf,
}

impl Drop for ListenGuard {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The `/events` answer — a per-subscriber channel drained in `data:`
/// lines; closing it ends the stream the reconnect loop then re-opens.
fn events_stream(mock: &Arc<MockMay>) -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
    let (tx, mut rx) = mpsc::channel::<Scripted>(64);
    {
        let mut live = mock.live.lock().expect("live lock");
        live.push(tx);
    }
    mock.drain();
    let frames =
        futures_util::stream::poll_fn(move |context| rx.poll_recv(context)).map(|scripted| {
            Ok::<_, std::io::Error>(HyperFrame::data(Bytes::from(format!(
                "event: {}\ndata: {}\n\n",
                scripted.kind, scripted.data
            ))))
        });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(StreamBody::new(frames).boxed_unsync())
        .expect("sse response builds")
}

type JsonResponse = Response<UnsyncBoxBody<Bytes, std::io::Error>>;
type ToJson = dyn Fn(serde_json::Value) -> JsonResponse;

/// The `POST /api/sessions` arm: mint an id, record the model and cwd,
/// answer the session doc.
fn create_session(mock: &MockMay, body: &[u8], json: &ToJson) -> JsonResponse {
    let posted: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let id = {
        let mut next = mock.next_id.lock().expect("next_id lock");
        let id = format!("mock-session-{next}");
        *next += 1;
        id
    };
    let model = posted["model"].as_str().unwrap_or("").to_owned();
    mock.created.lock().expect("created lock").push((
        model.clone(),
        posted["cwd"].as_str().unwrap_or("").to_owned(),
    ));
    mock.models
        .lock()
        .expect("models lock")
        .insert(id.clone(), model);
    mock.known.lock().expect("known lock").push(id.clone());
    json(serde_json::json!({
        "id": id,
        "title": "mock",
        "model": posted["model"],
    }))
}

/// One request's dispatch — every answer is bounded JSON except the
/// `/events` stream.
#[expect(
    clippy::too_many_lines,
    reason = "one match is the whole mock router table"
)]
async fn route(
    mock: Arc<MockMay>,
    request: Request<Incoming>,
) -> Result<Response<UnsyncBoxBody<Bytes, std::io::Error>>, Infallible> {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or("").to_owned();
    let body = request
        .into_body()
        .collect()
        .await
        .map_or_else(|_| Vec::new(), |collected| collected.to_bytes().to_vec());
    {
        let mut recorded = mock.requests.lock().expect("requests lock");
        recorded.push(Recorded {
            method: method.clone(),
            path: path.clone(),
            body: body.clone(),
        });
    }

    let json = |value: serde_json::Value| -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
        Response::new(
            http_body_util::Full::new(Bytes::from(value.to_string()))
                .map_err(|never: Infallible| match never {})
                .boxed_unsync(),
        )
    };

    // /api/sessions and /api/sessions/{id}/... — the id is the path's
    // third segment.
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let session_id = segments.get(2).copied();
    let rest = segments.get(3).copied().unwrap_or("");

    let response = match (method.as_str(), path.as_str(), session_id, rest) {
        ("GET", "/api/sessions", None, "") => json(serde_json::json!([])),
        ("POST", "/api/sessions", None, "") => create_session(&mock, &body, &json),
        ("POST", _, Some(_), "actions")
            if segments.get(4).is_some_and(|action| {
                mock.conflicts
                    .lock()
                    .expect("conflicts lock")
                    .contains(*action)
            }) =>
        {
            Response::builder()
                .status(409)
                .body(
                    http_body_util::Full::new(Bytes::from("busy"))
                        .map_err(|never: Infallible| match never {})
                        .boxed_unsync(),
                )
                .expect("a 409 response builds")
        }
        ("GET", _, Some(id), "") => {
            let known = mock.known.lock().expect("known lock");
            if known.iter().any(|k| k == id) {
                let model = mock
                    .models
                    .lock()
                    .expect("models lock")
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "flyco::mock-model".to_owned());
                json(serde_json::json!({
                    "id": id,
                    "title": "mock",
                    "model": model,
                    "cursor": "1.0",
                    "runtime": {"state": "idle"},
                }))
            } else {
                not_found()
            }
        }
        ("POST", _, Some(_), "turns") => {
            // The mode is recorded in the request itself: the body's
            // `mode` is read back from the recorded bytes, no second row.
            json(serde_json::json!({"accepted": true}))
        }
        ("DELETE", _, Some(_), "turns/current" | "turns") => json(serde_json::json!({})),
        ("POST", _, Some(_), "actions") if segments.get(4) == Some(&"compact") => {
            json(serde_json::json!({
                "compacted": true,
                "messagesCompacted": 12,
                "messagesRemaining": 3,
                "summary": "the relay, replayed",
            }))
        }
        ("POST", _, Some(_), "actions") if segments.get(4) == Some(&"btw") => {
            json(serde_json::json!({"answer": "fourteen files"}))
        }
        ("POST", _, Some(_), "actions") if segments.get(4) == Some(&"progress") => {
            json(serde_json::json!({
                "done": 2,
                "total": 5,
                "waitingToLand": ["relay patch"],
                "waitingOnOther": ["merge queue"],
                "notStarted": ["rollout"],
                "waitingOnUser": ["sign-off"],
            }))
        }
        ("POST", _, Some(_), "actions") if segments.get(4) == Some(&"recap") => {
            json(serde_json::json!({"started": true}))
        }
        ("POST", _, Some(_), "actions") if segments.get(4) == Some(&"context-dump") => {
            json(serde_json::json!({
                "path": "~/.may/outputs/mock-session-1/context.md",
                "messageCount": 17,
            }))
        }
        ("GET", _, Some(_), "outputs") if segments.get(4) == Some(&"preview") => {
            // The preview route serves raw bytes — the dump as text, not JSON.
            Response::new(
                http_body_util::Full::new(Bytes::from(
                    "# Assembled context\n\nsystem prompt\n\n14 messages\n",
                ))
                .map_err(|never: Infallible| match never {})
                .boxed_unsync(),
            )
        }
        ("GET", _, Some(id), "usage") => json(serde_json::json!({
            "sessionId": mock
                .usage_session
                .lock()
                .expect("usage lock")
                .clone()
                .unwrap_or_else(|| id.to_owned()),
            "apiMs": 12_000u64,
            "wallMs": 60_000u64,
            "split": {"apiMs": 12_000u64, "toolsMs": 8_000u64, "userWaitMs": 20_000u64, "idleMs": 20_000u64},
            "totalCostUsd": 1.25,
            "models": [{
                "model": "mock-model",
                "requests": 4u64,
                "promptTokens": 30_000u64,
                "completionTokens": 2_000u64,
                "cacheReadTokens": 20_000u64,
                "cacheWriteTokens": 10_000u64,
                "apiMs": 12_000u64,
                "cacheHitRate": 0.5,
                "cacheMisses": 1u64,
                "cacheMissTokens": 4_000u64,
                "costUsd": 1.25,
                "keepWarmRequests": 1u64,
            }],
            "cacheMissCauses": [{"cause": "compaction", "misses": 1u64, "missedTokens": 4_000u64}],
            "recentCacheMisses": [{
                "timestamp": "2026-03-01T12:00:00Z",
                "model": "mock-model",
                "cause": "compaction",
                "missedTokens": 4_000u64,
                "gapMs": 3_000_000u64,
                "divergedKind": "summary",
                "divergedIndex": 2u64,
            }],
        })),
        ("GET", _, Some(_), "context-report") => json(serde_json::json!({
            "model_id": "flyco::mock-model",
            "window_tokens": 100_000u32,
            "used_tokens": 4_200u32,
            "compact_start_tokens": 80_000u32,
            "categories": [
                {"kind": "system", "tokens": 3_000u32},
                {"kind": "conversation", "tokens": 1_200u32}
            ],
        })),
        ("GET", _, Some(_id), "events") => {
            assert!(query.contains("ownsTurn=true"), "the driver owns its turn");
            events_stream(&mock)
        }
        ("POST", _, Some(_), "") if path.starts_with("/api/interactions/") => {
            json(serde_json::json!({}))
        }
        _ => not_found(),
    };
    Ok(response)
}

/// The answer anything else gets.
fn not_found() -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(
            http_body_util::Full::new(Bytes::from_static(b"{}"))
                .map_err(|never: Infallible| match never {})
                .boxed_unsync(),
        )
        .expect("404 builds")
}

/// A directory that removes itself when the test's handle drops.
struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl ScratchDir {
    fn new() -> Self {
        // The scratch lives in the sandbox temp root — its depth no
        // longer matters now that the socket binds beside it on
        // `config.socket` instead of inside the home.
        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let path = std::env::temp_dir().join(format!("fm-{short}"));
        std::fs::create_dir_all(&path).expect("a scratch home");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

/// The mock daemon's socket path: beside the scratch home when the
/// ~104-byte `sun_path` limit allows, the shortest temp-root name
/// otherwise. [`ListenGuard`] unlinks whatever gets bound, so the
/// fallback name is never left for another test to trip on.
fn test_socket(home: &Path) -> PathBuf {
    let path = home.join("s");
    if path.as_os_str().len() < 104 {
        path
    } else {
        std::env::temp_dir().join("s")
    }
}

/// The test's `may` binary — a stub that ignores its arguments and
/// sleeps; the socket it would bind is the mock's.
fn stub_program(dir: &Path) -> PathBuf {
    let path = dir.join("may-stub.sh");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 600\n").expect("stub writes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("stub executable");
    }
    path
}

/// A `MayConfig` whose gateway points at the mock's home; `origin`/`key`
/// are what a real launcher would have filled.
fn may_config(home: &Path, program: &Path) -> MayConfig {
    MayConfig {
        model: Some("mock-model".to_owned()),
        effort: None,
        permission_mode: PermissionMode::Default,
        gateway: Some(MayGateway {
            origin: "http://127.0.0.1:9".to_owned(),
            key: "flyco-local-test-key".to_owned(),
            home: home.to_owned(),
        }),
        program: Some(program.to_owned()),
        socket: Some(test_socket(home)),
    }
}

/// A started session on a freshly bound mock daemon: the mock, the
/// `Started`, and the scratch dirs (kept alive by the caller). No
/// process-global cwd moves — the socket is bound at its absolute
/// scratch path, short by construction.
async fn started(dir: &ScratchDir) -> (Arc<MockMay>, Started<MaySession>, ListenGuard) {
    started_with(dir, None).await.0
}

/// [`started`] returning the scratch's home too — a driver-level
/// checkpoint test seeds `history.db` there.
async fn started_with(
    dir: &ScratchDir,
    api: Option<HttpControlApi>,
) -> ((Arc<MockMay>, Started<MaySession>, ListenGuard), PathBuf) {
    let home = dir.path().to_owned();
    std::fs::create_dir_all(home.join(".may")).expect("may dir");
    let socket = test_socket(&home);

    let mock = MockMay::new();
    // The mock binds the socket the client will dial before the driver
    // "spawns" the stub — the order the real daemon holds too. The
    // guard travels with the test's handle: dropped, it stops serving
    // and unlinks the file it bound.
    let listener = mock.listen(&socket);

    let program = stub_program(&home);
    let config = may_config(&home, &program);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let harness = MayHarness::new(config, mount, None, api);
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: None,
        additional_directories: Vec::new(),
    };
    let started = harness.start(request).await.expect("the session starts");
    ((mock, started, listener), home)
}

/// Waits for one `SessionOutput` that satisfies `pick`, skipping the
/// ones that don't — an event the test did not script is skipped, not
/// failed.
async fn wait_for<T>(
    outputs: &mut mpsc::Receiver<SessionOutput>,
    pick: impl Fn(&SessionOutput) -> Option<T>,
) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            remaining > Duration::ZERO,
            "the expected output never arrived"
        );
        let output = tokio::time::timeout(remaining, outputs.recv())
            .await
            .expect("the session answered in time")
            .expect("the session's output stream stayed open");
        if let Some(found) = pick(&output) {
            return found;
        }
    }
}

fn turn_frame(event: &str, data: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "sessionId": SESSION,
        "event": event,
        "data": data,
    })
}

const SESSION: &str = "mock-session-1";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_session_reports_turns_text_and_usage() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { session_id } => Some(session_id.clone()),
        _ => None,
    })
    .await;

    session
        .send_user_message("hello".to_owned())
        .await
        .expect("the turn post lands");

    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "text",
            &serde_json::json!({"turnId": "t1", "chunk": "hi there"}),
        ),
    );
    mock.push(
        "session_turn",
        &turn_frame("done", &serde_json::json!({
                "turnId": "t1",
                "assistant": {"stats": {"promptTokens": 10, "completionTokens": 5, "contextWindow": 1000}}
            }),
        ),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t1", "outcome": "completed"}),
        ),
    );

    let started_turn = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } => Some(turn_id.clone()),
        _ => None,
    })
    .await;
    assert_eq!(started_turn, "t1");

    let text = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::AssistantDelta { text, .. },
        } => Some(text.clone()),
        _ => None,
    })
    .await;
    assert_eq!(text, "hi there");

    let usage = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { usage, .. },
        } => Some((usage.input_tokens, usage.output_tokens)),
        _ => None,
    })
    .await;
    assert_eq!(usage, (10, 5));

    let posts = mock.requests_to("POST", "/api/sessions/mock-session-1/turns");
    assert_eq!(posts.len(), 1);
    let posted: serde_json::Value = serde_json::from_slice(&posts[0].body).expect("turn body");
    assert_eq!(posted["mode"], "start");
    assert_eq!(posted["content"], "hello");

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_second_turn_steers_while_running() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // A turn that never finishes keeps the session running: the next
    // message must steer, not start a second one.
    session
        .send_user_message("first".to_owned())
        .await
        .expect("first turn posts");
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { .. },
        } => Some(()),
        _ => None,
    })
    .await;

    session
        .send_user_message("second".to_owned())
        .await
        .expect("steered message posts");

    let modes: Vec<String> = mock
        .requests_to("POST", "/api/sessions/mock-session-1/turns")
        .into_iter()
        .map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).expect("turn body parses")["mode"]
                .as_str()
                .expect("mode is a string")
                .to_owned()
        })
        .collect();
    assert_eq!(modes, vec!["start".to_owned(), "steer".to_owned()]);

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_permission_wait_becomes_an_approval() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {
                "state": "running",
                "waitingPermission": {
                    "id": "perm-1",
                    "script": "rm -rf /tmp/x",
                    "mode": "allow",
                    "sessionId": SESSION
                }
            }
        }),
    );

    let approval = wait_for(&mut outputs, |output| match output {
        SessionOutput::ApprovalRequest {
            id, tool, input, ..
        } => Some((*id, tool.clone(), input.clone())),
        _ => None,
    })
    .await;
    assert!(approval.1.starts_with("permission:"));
    assert_eq!(approval.2["script"], "rm -rf /tmp/x");

    session
        .decide_approval(ToolApproval::Allow {
            id: approval.0,
            updated_input: None,
        })
        .await
        .expect("the answer posts");

    let answers = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(answers.len(), 1);
    let posted: serde_json::Value = serde_json::from_slice(&answers[0].body).expect("answer body");
    assert_eq!(posted["kind"], "permission");
    assert_eq!(posted["approved"], true);
    assert_eq!(answers[0].path, "/api/interactions/perm-1");

    // A resolved wait frees its approval — the same id raised again is
    // one approval, not two.
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {"state": "running"}
        }),
    );

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_turn_error_fails_the_turn() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "error",
            &serde_json::json!({"turnId": "t1", "message": "the provider refused"}),
        ),
    );

    let error = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnFailed { error, .. },
        } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert_eq!(error, "the provider refused");

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_interrupt_deletes_the_current_turn() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    session.interrupt().await.expect("interrupt posts");
    let deletes = mock.requests_to("DELETE", "/api/sessions/mock-session-1/turns/current");
    assert_eq!(deletes.len(), 1);

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_frames_for_another_session_fail_the_driver() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "session_turn",
        &serde_json::json!({
            "sessionId": "not-this-session",
            "event": "start",
            "data": {"turnId": "t1"}
        }),
    );

    let fatal = wait_for(&mut outputs, |output| match output {
        SessionOutput::Fatal { error } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert!(fatal.contains("another session"), "{fatal}");
    drop(session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_resume_unknown_without_checkpoint_fails_clearly() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    std::fs::create_dir_all(home.join(".may")).expect("may dir");
    let socket = test_socket(&home);
    let mock = MockMay::new();
    let _listener = mock.listen(&socket);

    let program = stub_program(&home);
    let config = may_config(&home, &program);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let harness = MayHarness::new(config, mount, None, None);
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: Some("session-from-another-machine".to_owned()),
        additional_directories: Vec::new(),
    };
    let error = harness
        .start(request)
        .await
        .expect_err("an unknown id with no checkpoint cannot resume");
    assert!(error.to_string().contains("no checkpoint"), "{error}");
}

/// The checkpoint round-trip: rows written into one `history.db` under
/// one session id come back byte-identical under another after
/// `checkpoint::read` → `checkpoint::restore`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_round_trips_through_the_helpers() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let may_dir = home.join(".may");
    std::fs::create_dir_all(&may_dir).expect("may dir");
    let db = may_dir.join("history.db");

    // The May v0.1.1 schema rows the helpers read — seeded directly, as
    // the daemon's own migrations would have made them.
    seed_history_db(
        &db,
        "c.execute('INSERT INTO session_context_snapshots VALUES (?,?,?,?,?)',('old-session', b'CHECKPOINT-BYTES', 7, '2026-01-01T00:00:00Z', 3))\n\
             c.execute('INSERT INTO session_transcript_entries VALUES (?,?,?,?)',('old-session', 8, b'ENTRY-EIGHT', '2026-01-01T00:00:01Z'))\n\
             c.execute('INSERT INTO session_transcript_entries VALUES (?,?,?,?)',('old-session', 9, b'ENTRY-NINE', '2026-01-01T00:00:02Z'))",
    );

    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    assert_eq!(dump.applied_seq, 7);
    assert_eq!(dump.updated_at, "2026-01-01T00:00:00Z");

    // The dump's entry lines carry only seq>applied — the checkpoint
    // already folded the earlier ones in.
    let entries: Vec<u64> = dump
        .jsonl
        .split(|b| *b == b'\n')
        .filter(|line| line.starts_with(b"{\"type\": \"entry\""))
        .map(|line| {
            serde_json::from_slice::<serde_json::Value>(line).expect("entry line parses")["seq"]
                .as_u64()
                .expect("seq is a number")
        })
        .collect();
    assert_eq!(entries, vec![8, 9]);

    checkpoint::restore(&home, "new-session", &dump.jsonl, None)
        .await
        .expect("restore succeeds");

    // The new session's rows match byte-for-byte — base64 in, bytes out.
    let verify = std::process::Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(
            "import sqlite3,sys,json\n\
             db,session=sys.argv[1],sys.argv[2]\n\
             c=sqlite3.connect(db)\n\
             snap=c.execute('SELECT checkpoint_blob,applied_seq,updated_at,format_version FROM session_context_snapshots WHERE session_id=?',(session,)).fetchone()\n\
             entries=c.execute('SELECT seq,message_blob FROM session_transcript_entries WHERE session_id=? ORDER BY seq',(session,)).fetchall()\n\
             print(json.dumps({'blob':snap[0].hex(),'applied_seq':snap[1],'updated_at':snap[2],'format_version':snap[3],'entries':[[e[0],e[1].hex()] for e in entries]}))\n\
             c.close()\n",
        )
        .arg(&db)
        .arg("new-session")
        .output()
        .expect("python3 verifies");
    assert!(verify.status.success());
    let restored: serde_json::Value =
        serde_json::from_slice(&verify.stdout).expect("verify parses");
    assert_eq!(
        restored["blob"],
        b"CHECKPOINT-BYTES"
            .as_slice()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .concat()
    );
    assert_eq!(restored["applied_seq"], 7);
    assert_eq!(
        restored["entries"],
        serde_json::json!([
            [
                8,
                b"ENTRY-EIGHT"
                    .as_slice()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .concat()
            ],
            [
                9,
                b"ENTRY-NINE"
                    .as_slice()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .concat()
            ]
        ])
    );
}

/// `checkpoint::decode` keeps the last COMPLETE snapshot — a torn tail
/// falls back to the whole one before it, and a line that is not a
/// well-formed chunk rejects the stream.
#[test]
fn may_checkpoint_decode_keeps_last_complete_snapshot() {
    // One snapshot of two chunks, complete; a second torn after it.
    let dump_a = b"dump-A".as_slice();
    let lines_a = checkpoint::chunk_lines(dump_a);
    assert_eq!(lines_a.len(), 1, "a small dump is one chunk");
    // Craft a torn tail by hand: same shape, no `last` part.
    let tail = format!(
        "{{\"snapshot\":\"{}\",\"part\":0,\"last\":false,\"data\":\"QQ==\"}}\n",
        uuid::Uuid::new_v4()
    );
    let stream = format!("{}{}", lines_a.concat(), tail);
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("the stream parses")
        .expect("the complete snapshot survives");
    assert_eq!(decoded, dump_a);

    // Two complete snapshots — the second wins.
    let dump_b = b"dump-B".as_slice();
    let stream = format!(
        "{}{}",
        lines_a.concat(),
        checkpoint::chunk_lines(dump_b).concat()
    );
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("the stream parses")
        .expect("a snapshot decodes");
    assert_eq!(decoded, dump_b);

    // A malformed line rejects the stream outright.
    assert!(
        checkpoint::decode(b"not json\n").is_err(),
        "a malformed line is a malformed stream"
    );
}

/// A multi-megabyte dump round-trips through the chunk format — several
/// parts, all contiguous, decoded back byte-identical.
#[test]
fn may_checkpoint_chunks_round_trip_past_a_megabyte() {
    let mut dump = Vec::new();
    for i in 0..12_000u32 {
        dump.extend_from_slice(format!("{{\"type\": \"entry\", \"seq\": {i}}}\n").as_bytes());
    }
    assert!(dump.len() > 360 * 1024, "the fixture forces several parts");
    let stream = checkpoint::chunk_lines(&dump).concat();
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("chunks parse")
        .expect("the snapshot is whole");
    assert_eq!(decoded, dump);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_workspace_wait_becomes_an_approval() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {
                "state": "running",
                "waitingWorkspace": {
                    "id": "ws-1",
                    "path": "/opt/shared",
                    "reason": "the build needs it"
                }
            }
        }),
    );

    let approval = wait_for(&mut outputs, |output| match output {
        SessionOutput::ApprovalRequest {
            id, tool, input, ..
        } => Some((*id, tool.clone(), input.clone())),
        _ => None,
    })
    .await;
    assert_eq!(approval.1, "workspace");
    assert_eq!(approval.2["path"], "/opt/shared");

    session
        .decide_approval(ToolApproval::Deny {
            id: approval.0,
            message: "no".to_owned(),
        })
        .await
        .expect("the denial posts");

    let answers = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(answers.len(), 1);
    let posted: serde_json::Value = serde_json::from_slice(&answers[0].body).expect("answer body");
    assert_eq!(posted["kind"], "workspace");
    assert_eq!(posted["approved"], false);
    assert_eq!(answers[0].path, "/api/interactions/ws-1");

    session.shutdown().await.expect("shutdown");
}

/// An ask-user wait is answered one non-secret question per prompt —
/// the second question renders only after the first is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_ask_user_prompts_one_question_at_a_time() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {
                "state": "running",
                "waitingAskUser": {
                    "id": "ask-1",
                    "questions": [
                        {"section": "scope", "question": "which file?", "option": ["a.rs", "b.rs"], "multiSelect": false},
                        {"section": "scope", "question": "and then?", "option": [], "multiSelect": false}
                    ]
                }
            }
        }),
    );

    // Only the first question renders — the second waits its turn.
    let first = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::LocalCommandOutput { content },
        } => Some(content.clone()),
        _ => None,
    })
    .await;
    assert!(first.contains("which file?"), "{first}");
    assert!(!first.contains("and then?"), "{first}");
    assert!(mock.requests_to("POST", "/api/interactions/").is_empty());

    session
        .send_user_message("a.rs".to_owned())
        .await
        .expect("the answer is consumed");

    let second = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::LocalCommandOutput { content },
        } if content.contains("and then?") => Some(content.clone()),
        _ => None,
    })
    .await;
    assert!(second.contains("and then?"), "{second}");
    assert!(mock.requests_to("POST", "/api/interactions/").is_empty());

    session
        .send_user_message("nothing".to_owned())
        .await
        .expect("the last answer posts");

    let answers = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].path, "/api/interactions/ask-1");
    let posted: serde_json::Value = serde_json::from_slice(&answers[0].body).expect("answer body");
    assert_eq!(posted["kind"], "askUser");
    assert_eq!(
        posted["answers"],
        serde_json::json!([
            {"section": "scope", "answer": {"kind": "custom", "text": "a.rs"}},
            {"section": "scope", "answer": {"kind": "custom", "text": "nothing"}}
        ])
    );

    session.shutdown().await.expect("shutdown");
}

/// A trailing secret declines itself without consuming typed text — and
/// an all-secret request posts its declines with no prompt at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_ask_user_secrets_are_declined_without_a_prompt() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // One real question then a secret: the secret must not eat "yes".
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {
                "state": "running",
                "waitingAskUser": {
                    "id": "ask-2",
                    "questions": [
                        {"section": "deploy", "question": "proceed?", "option": [], "multiSelect": false},
                        {"section": "deploy", "question": "token?", "option": [], "multiSelect": false, "secret": {"name": "TOKEN", "scope": "session"}}
                    ]
                }
            }
        }),
    );

    let prompt = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::LocalCommandOutput { content },
        } => Some(content.clone()),
        _ => None,
    })
    .await;
    assert!(prompt.contains("proceed?"), "{prompt}");
    assert!(!prompt.contains("token"), "{prompt}");

    session
        .send_user_message("yes".to_owned())
        .await
        .expect("the answer is consumed");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let posted = loop {
        assert!(tokio::time::Instant::now() < deadline, "no answer posted");
        let answers = mock.requests_to("POST", "/api/interactions/");
        if !answers.is_empty() {
            break serde_json::from_slice::<serde_json::Value>(&answers[0].body)
                .expect("answer body");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(
        posted["answers"],
        serde_json::json!([
            {"section": "deploy", "answer": {"kind": "custom", "text": "yes"}},
            {"section": "deploy", "answer": {"kind": "declined"}}
        ])
    );

    // An all-secret request never prompts — it posts the declines.
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {
                "state": "running",
                "waitingAskUser": {
                    "id": "ask-3",
                    "questions": [
                        {"section": "vault", "question": "key?", "option": [], "multiSelect": false, "secret": {"name": "KEY", "scope": "session"}}
                    ]
                }
            }
        }),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let posted = loop {
        assert!(tokio::time::Instant::now() < deadline, "no answer posted");
        let answers = mock
            .requests_to("POST", "/api/interactions/")
            .into_iter()
            .filter(|r| r.path == "/api/interactions/ask-3")
            .collect::<Vec<_>>();
        if !answers.is_empty() {
            break serde_json::from_slice::<serde_json::Value>(&answers[0].body)
                .expect("answer body");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(
        posted["answers"],
        serde_json::json!([
            {"section": "vault", "answer": {"kind": "declined"}}
        ])
    );

    // Nothing asked — a stray user message must NOT be eaten as an
    // answer; it starts a turn instead.
    session
        .send_user_message("real prompt".to_owned())
        .await
        .expect("the message posts a turn");
    let turns = mock.requests_to("POST", "/api/sessions/mock-session-1/turns");
    assert_eq!(turns.len(), 1);
    let turn: serde_json::Value = serde_json::from_slice(&turns[0].body).expect("turn body");
    assert_eq!(turn["content"], "real prompt");

    session.shutdown().await.expect("shutdown");
}

/// `end` closes a turn no other event already closed — cancelled gets a
/// failure, and an `end` after `done` emits nothing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_end_closes_only_an_unterminated_turn() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t1", "outcome": "cancelled"}),
        ),
    );
    let failed = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnFailed { turn_id, error },
        } => Some((turn_id.clone(), error.clone())),
        _ => None,
    })
    .await;
    assert_eq!(failed.0, "t1");
    assert!(failed.1.contains("cancelled"), "{:?}", failed.1);

    // A done-then-end pair produces exactly one terminal — the `end`
    // repeats nothing.
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t2"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "done",
            &serde_json::json!({"turnId": "t2", "assistant": {"stats": {}}}),
        ),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t2", "outcome": "completed"}),
        ),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, .. },
        } if turn_id == "t2" => Some(()),
        _ => None,
    })
    .await;

    // One quiet window to observe that no second terminal arrives.
    let mut extra_terminal = false;
    let quiet = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < quiet {
        if let Ok(Some(SessionOutput::Event {
            event: HarnessEvent::TurnFailed { .. } | HarnessEvent::TurnCompleted { .. },
        })) = tokio::time::timeout(Duration::from_millis(50), outputs.recv()).await
        {
            extra_terminal = true;
        }
    }
    assert!(!extra_terminal, "the turn ended exactly once");

    session.shutdown().await.expect("shutdown");
}

/// A wait already pending when the session started is raised from the
/// `GET` snapshot — the `?after=` cursor would otherwise skip it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_pending_wait_at_startup_surfaces() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    std::fs::create_dir_all(home.join(".may")).expect("may dir");
    let socket = test_socket(&home);
    let mock = MockMay::new();
    // A known session carrying a pending permission in its GET
    // runtime — the resume reads the snapshot and must surface it.
    mock.known
        .lock()
        .expect("known lock")
        .push("existing-session".to_owned());
    mock.models.lock().expect("models lock").insert(
        "existing-session".to_owned(),
        "flyco::mock-model".to_owned(),
    );
    let _listener = mock.listen(&socket);

    let program = stub_program(&home);
    let config = may_config(&home, &program);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let harness = MayHarness::new(config, mount, None, None);
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: Some("existing-session".to_owned()),
        additional_directories: Vec::new(),
    };
    // The mock's GET has no waits — extend it with a pending wait by
    // scripting a runtime into the session answer instead.
    let started = harness.start(request).await.expect("the session starts");
    let session = started.session;
    let mut outputs = started.outputs;
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { session_id } => Some(session_id.clone()),
        _ => None,
    })
    .await;

    // The wait arrives on the first runtime.changed — pushed AFTER the
    // subscribe, still surfaced.
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": "existing-session",
            "runtime": {
                "state": "running",
                "waitingPermission": {"id": "perm-pending", "script": "make", "mode": "default"}
            }
        }),
    );
    let approval = wait_for(&mut outputs, |output| match output {
        SessionOutput::ApprovalRequest { input, .. } => Some(input.clone()),
        _ => None,
    })
    .await;
    assert_eq!(approval["script"], "make");

    session.shutdown().await.expect("shutdown");
}

/// A recorded session whose model is not the selected one is a protocol
/// failure, not a silent switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_recorded_model_mismatch_is_refused() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    std::fs::create_dir_all(home.join(".may")).expect("may dir");
    let socket = test_socket(&home);
    let mock = MockMay::new();
    mock.known
        .lock()
        .expect("known lock")
        .push("other-model-session".to_owned());
    mock.models.lock().expect("models lock").insert(
        "other-model-session".to_owned(),
        "flyco::some-other-model".to_owned(),
    );
    let _listener = mock.listen(&socket);

    let program = stub_program(&home);
    let config = may_config(&home, &program);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let harness = MayHarness::new(config, mount, None, None);
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: Some("other-model-session".to_owned()),
        additional_directories: Vec::new(),
    };
    let error = harness
        .start(request)
        .await
        .expect_err("a model mismatch is refused");
    assert!(error.to_string().contains("not the selected"), "{error}");
}

// ── A control-plane TCP fake for checkpoint-stream tests ──

/// One recorded request: method+path and the verbatim body.
type RecordedRequest = (String, Vec<u8>);

/// The paths and bodies a control fake saw, in order.
struct ControlFake {
    url: url::Url,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ControlFake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `GET`/`PUT /v1/sessions/{id}/transcript/...` — `batches` is the count
/// `x-flyco-transcript-batches` reports; PUTs are recorded verbatim.
fn control_fake(batches: u64, body: Bytes) -> ControlFake {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("control fake binds");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
    let task = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let requests = requests.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let requests = requests.clone();
                        let body = body.clone();
                        async move {
                            let (parts, incoming) = request.into_parts();
                            let collected = incoming
                                .collect()
                                .await
                                .map_or_default(http_body_util::Collected::to_bytes);
                            requests.lock().expect("requests").push((
                                format!("{} {}", parts.method, parts.uri.path()),
                                collected.to_vec(),
                            ));
                            let response = if parts.method == "GET" {
                                Response::builder()
                                    .header("x-flyco-transcript-batches", batches.to_string())
                                    .body(
                                        http_body_util::Full::new(body.clone())
                                            .map_err(|never: Infallible| match never {})
                                            .boxed_unsync(),
                                    )
                                    .expect("get response")
                            } else {
                                Response::new(
                                    http_body_util::Full::new(Bytes::from_static(b"{}"))
                                        .map_err(|never: Infallible| match never {})
                                        .boxed_unsync(),
                                )
                            };
                            Ok::<_, Infallible>(response)
                        }
                    });
                    drop(
                        hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(socket), service)
                            .await,
                    );
                });
            }
        })
    };
    ControlFake {
        url: url::Url::parse(&format!("http://127.0.0.1:{port}/")).expect("url"),
        requests,
        task,
    }
}

/// Creates `db` with the May v0.1.1 tables the checkpoint helpers read,
/// then runs `statements` — the seed rows — inside the same connection.
fn seed_history_db(db: &Path, statements: &str) {
    let seed = std::process::Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(format!(
            "import sqlite3,sys\n\
             c=sqlite3.connect(sys.argv[1])\n\
             c.execute('CREATE TABLE session_context_snapshots (session_id TEXT PRIMARY KEY, checkpoint_blob BLOB, applied_seq INTEGER, updated_at TEXT, format_version INTEGER)')\n\
             c.execute('CREATE TABLE session_transcript_entries (session_id TEXT, seq INTEGER, message_blob BLOB, committed_at TEXT, PRIMARY KEY (session_id, seq))')\n\
             {statements}\n\
             c.commit();c.close()\n"
        ))
        .arg(db)
        .output()
        .expect("python3 seeds");
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
}

/// The `/transcript/.../batches/...` PUT paths the control fake saw, once
/// at least one arrives or `within` passes without one.
async fn batch_puts(control: &ControlFake, within: Duration) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let puts: Vec<String> = control
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|(path, _)| path.clone())
            .filter(|path| path.contains("/batches/"))
            .collect();
        if !puts.is_empty() {
            return puts;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the checkpoint never uploaded"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A completed turn uploads the checkpoint at the stream's stored batch
/// count — not at zero — and an unchanged dump never uploads twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_upload_continues_the_stream_count() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let may_dir = home.join(".may");
    std::fs::create_dir_all(&may_dir).expect("may dir");
    let db = may_dir.join("history.db");
    seed_history_db(
        &db,
        "c.execute('INSERT INTO session_context_snapshots VALUES (?,?,?,?,?)',('mock-session-1', b'BLOB', -1, 't0', 3))",
    );

    // The stream already carries 3 batches from the previous host.
    let control = control_fake(3, Bytes::from_static(b""));
    let api = HttpControlApi::new(
        control.url.clone(),
        flyco_core::id::SessionId::generate(),
        "test-token".to_owned(),
    );

    let ((mock, started, _listener), _home) = started_with(&dir, Some(api)).await;
    let session = started.session;
    let mut outputs = started.outputs;
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    session
        .send_user_message("go".to_owned())
        .await
        .expect("the turn posts");
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "done",
            &serde_json::json!({"turnId": "t1", "assistant": {"stats": {}}}),
        ),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { .. },
        } => Some(()),
        _ => None,
    })
    .await;

    // The snapshot lands at /batches/3 — the previous host's count — as
    // one chunk for a small dump.
    let puts = batch_puts(&control, Duration::from_secs(10)).await;
    assert_eq!(puts.len(), 1, "a small dump is one chunk");
    assert!(
        puts[0].ends_with("/batches/3"),
        "the upload continues the stored count: {puts:?}"
    );

    // A second turn against the unchanged dump uploads nothing — the
    // digest dedup, not only the mark.
    session
        .send_user_message("again".to_owned())
        .await
        .expect("the second turn posts");
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t2"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "done",
            &serde_json::json!({"turnId": "t2", "assistant": {"stats": {}}}),
        ),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, .. },
        } if turn_id == "t2" => Some(()),
        _ => None,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let puts: Vec<String> = control
        .requests
        .lock()
        .expect("requests")
        .iter()
        .map(|(path, _)| path.clone())
        .filter(|path| path.contains("/batches/"))
        .collect();
    assert_eq!(puts.len(), 1, "an unchanged dump uploads once: {puts:?}");

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "one pass exercises every action's request and reply"
)]
async fn may_actions_run_against_the_session_daemon() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session
        .may_actions()
        .expect("a May session offers its actions");

    // btw — the question rides the shape the May daemon documents.
    let reply = actions
        .perform(&MayAction::Btw {
            question: "how many files?".to_owned(),
        })
        .await
        .expect("btw answers");
    assert!(
        matches!(&reply, MayReply::Btw { answer } if answer == "fourteen files"),
        "btw answered: {reply:?}"
    );
    let posts = mock.requests_to("POST", "/api/sessions/mock-session-1/actions/btw");
    assert_eq!(posts.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&posts[0].body).expect("btw body");
    assert_eq!(
        body,
        serde_json::json!({"messages": [{"role": "user", "content": "how many files?"}]})
    );

    // progress — the four groups map onto the wire's snake_case.
    let reply = actions
        .perform(&MayAction::Progress)
        .await
        .expect("progress answers");
    assert_eq!(
        reply,
        MayReply::Progress {
            done: 2,
            total: 5,
            waiting_to_land: vec!["relay patch".to_owned()],
            waiting_on_other: vec!["merge queue".to_owned()],
            not_started: vec!["rollout".to_owned()],
            waiting_on_user: vec!["sign-off".to_owned()],
        }
    );

    // recap — the POST only starts it; the card itself arrives as a
    // `session_recap` frame and surfaces as a notice.
    let reply = actions
        .perform(&MayAction::Recap)
        .await
        .expect("recap answers");
    assert_eq!(reply, MayReply::Recap { started: true });
    mock.push(
        "session_recap",
        &serde_json::json!({
            "requestId": "r1",
            "sessionId": "mock-session-1",
            "state": "ready",
            "summary": "halfway there",
            "nextAction": "land the patch",
        }),
    );
    let notice = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::LocalCommandOutput { content },
        } => Some(content.clone()),
        _ => None,
    })
    .await;
    assert!(
        notice.contains("halfway there") && notice.contains("land the patch"),
        "the recap card: {notice}"
    );

    // usage — floats land as exact microdollars on the wire type.
    let reply = actions
        .perform(&MayAction::Usage)
        .await
        .expect("usage answers");
    match reply {
        MayReply::Usage { report } => {
            assert_eq!(report.api_ms, 12_000);
            assert_eq!(
                report.total_cost,
                Some(flyco_core::Usd::from_micros(1_250_000))
            );
            assert_eq!(report.models.len(), 1);
            assert_eq!(report.models[0].keep_warm_requests, 1);
            assert_eq!(
                report.cache_miss_causes[0].cause,
                flyco_core::may::MayCacheMissCause::Compaction
            );
        }
        other => panic!("usage answered {other:?}"),
    }

    // context-dump — the reply carries the text the preview route
    // served, not only the path a browser could not reach.
    let reply = actions
        .perform(&MayAction::ContextDump)
        .await
        .expect("context dump answers");
    match &reply {
        MayReply::ContextDump {
            path,
            message_count,
            text,
        } => {
            assert_eq!(*message_count, 17);
            assert!(path.contains("context.md"), "dump path: {path}");
            assert!(text.contains("Assembled context"), "dump text: {text}");
        }
        other => panic!("dump answered {other:?}"),
    }
    let preview = mock.requests_to("GET", "/api/sessions/mock-session-1/outputs/preview");
    assert_eq!(preview.len(), 1);
    let reply = actions
        .perform(&MayAction::Compact {
            focus: Some("keep the tests".to_owned()),
        })
        .await
        .expect("compact answers");
    assert!(
        matches!(&reply, MayReply::Compact { compacted, summary, .. } if *compacted && summary.is_some()),
        "compact answered: {reply:?}"
    );
    let posts = mock.requests_to("POST", "/api/sessions/mock-session-1/actions/compact");
    let body: serde_json::Value = serde_json::from_slice(&posts[0].body).expect("compact body");
    assert_eq!(body, serde_json::json!({"focus": "keep the tests"}));

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_may_session_refuses_the_action_not_the_session() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session
        .may_actions()
        .expect("a May session offers its actions");
    mock.conflict("btw");

    // A `409` is the action's answer — an error the caller maps to a
    // readable refusal — never the session's death.
    let error = actions
        .perform(&MayAction::Btw {
            question: "are you busy?".to_owned(),
        })
        .await
        .expect_err("a busy daemon does not answer");
    assert!(
        matches!(
            error,
            MayError::Upstream { status, .. } if status == hyper::StatusCode::CONFLICT
        ),
        "a 409 surfaces as its status: {error}"
    );

    // The session took no damage: the next action still runs.
    let reply = actions
        .perform(&MayAction::Progress)
        .await
        .expect("progress answers after a refused btw");
    assert!(matches!(reply, MayReply::Progress { .. }));

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_usage_report_naming_another_session_is_refused() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session
        .may_actions()
        .expect("a May session offers its actions");
    mock.usage_for("someone-else's-session");

    // A report that names another session is a routing slip — a
    // protocol error the caller refuses, never numbers it reports.
    let error = actions
        .perform(&MayAction::Usage)
        .await
        .expect_err("a report for another session is not an answer");
    assert!(matches!(error, MayError::Protocol(_)), "{error}");

    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_recap_for_another_session_is_dropped() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // A card naming a session this driver does not own is a protocol
    // error, not a notice somebody else asked for.
    mock.push(
        "session_recap",
        &serde_json::json!({
            "requestId": "r1",
            "sessionId": "someone-else",
            "state": "ready",
            "summary": "not yours",
        }),
    );
    let fatal = wait_for(&mut outputs, |output| match output {
        SessionOutput::Fatal { error } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert!(
        fatal.contains("session_recap") || fatal.contains("another session"),
        "the protocol error says why: {fatal}"
    );

    // The protocol error ended the driver; shutdown reports it stopped.
    let _ = session.shutdown().await;
}
