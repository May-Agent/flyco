//! In-process tests: a mock May daemon on a real unix socket answers the
//! routes the driver speaks, records every request, and feeds a scripted
//! SSE stream — enough to drive `MayHarness::start` end to end.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use flyco_core::may::library::{CHUNK_BYTES, LibraryEntry, LibraryPage, LibraryRead, LibraryRoot};
use flyco_core::may::{
    MayAcpChoiceKind, MayAcpDraft, MayAction, MayAnswer, MayAttachmentInput, MayDelivery,
    MayMcpStatus, MayProfileChange, MayReply, MaySecretScope, MayWorkSection,
    MayWorkspaceRequest as WorkspaceRequest, MayWorkspaceView,
};
use flyco_core::{HarnessEvent, PermissionMode};
use http_body_util::{BodyExt as _, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Frame as HyperFrame;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot, watch};

use super::checkpoint;
use super::*;
use crate::harness::{Harness as _, HarnessSession as _, StartRequest};
use crate::mount::{FlycoServer, Mount};

/// One request the mock answered: method, path with its query, and the
/// bounded body it carried.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    /// The request's `content-type`, when it carried a body — a raw
    /// upload rides its declared MIME, never JSON.
    content_type: Option<String>,
    body: Vec<u8>,
}

/// One SSE frame the test scripts — `event:` kind and the JSON `data`.
#[derive(Debug, Clone)]
struct Scripted {
    kind: String,
    data: String,
    /// The SSE `id:` line — only an indexed frame carries one.
    id: Option<String>,
}

/// The in-process stand-in for `may daemon`: a unix-socket HTTP service
/// with the routes the driver speaks, a recorded request log, and a
/// frame queue per session the test feeds.
struct MockMay {
    requests: Mutex<Vec<Recorded>>,
    diagnostics: Mutex<serde_json::Value>,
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
    /// The isolated `history.db` a `PATCH archived` settles on — the
    /// native route's side effect, simulated by the fixture script
    /// since the mock owns no database of its own.
    archive_db: Mutex<Option<PathBuf>>,
    /// The model each known session runs — `GET`/`PATCH` echo it back
    /// for the driver's sanity check.
    models: Mutex<std::collections::HashMap<String, String>>,
    /// The reasoning-effort override each known session carries — the
    /// tri-state `reasoningEffort` patch writes here (`null` clears).
    efforts: Mutex<std::collections::HashMap<String, Option<String>>>,
    /// The `cwd`/`model` `POST /api/sessions` last carried.
    created: Mutex<Vec<(String, String)>>,
    /// Action names the mock answers `409` for — a busy session's answer.
    conflicts: Mutex<std::collections::HashSet<String>>,
    /// The `sessionId` the usage report echoes, when the test wants a
    /// report naming someone else's session.
    usage_session: Mutex<Option<String>>,
    /// The runtime snapshot `GET /runtime` answers and `PATCH` mutates —
    /// the modes readback mirror.
    runtime: Mutex<serde_json::Value>,
    /// The `?after=` cursor `GET /api/sessions/{id}` echoes — a gap
    /// recovery's watermark.
    session_cursor: Mutex<String>,
    /// `true` makes `PATCH` answer a session that kept its old model —
    /// a daemon that says nothing changed is detected by the readback.
    freeze_model: Mutex<bool>,
    /// The `GET /background` snapshot — its `sessionId` is patched to
    /// the session the URL asked for, unless `foreign_session` is set.
    background: Mutex<serde_json::Value>,
    /// The `GET /queue` entries — `POST /turns` appends and `DELETE
    /// /queue/{id}` removes from this list.
    queues: Mutex<Vec<serde_json::Value>>,
    /// The `GET /transcript` rows — oldest first; `limit`/`before`
    /// page over them.
    transcript: Mutex<Vec<serde_json::Value>>,
    /// The next attachment id `POST /attachments` mints.
    next_attachment: Mutex<u64>,
    /// The raw request headers the upload route saw — MIME checks
    /// read these.
    upload_content_types: Mutex<Vec<String>>,
    /// Set to a literal `sessionId` the snapshot must echo — the
    /// wrong-session answer the caller must refuse.
    background_session: Mutex<Option<String>>,
    /// The `jobs/read` delta — canned bytes, cursor and status.
    delta: Mutex<serde_json::Value>,
    /// What `jobs/{pid}/kill` answers in `ok`.
    kill_ok: Mutex<bool>,
    /// What `DELETE /subagents/{run}` answers in `stopped`.
    stopped_n: Mutex<usize>,
    /// The task list `(content, planState)` — PUT mutates the content,
    /// and the echo is verified by the caller.
    tasks: Mutex<(String, String)>,
    /// `GET /issues` — its `sessionId` patched per request like
    /// `background`'s.
    issues: Mutex<serde_json::Value>,
    /// `GET /prs`.
    prs: Mutex<serde_json::Value>,
    /// `GET /repo-clones`.
    clones: Mutex<serde_json::Value>,
    /// `GET /api/profiles` — the profile rows, mutated by the write
    /// routes like May's own db.
    profiles: Mutex<Vec<serde_json::Value>>,
    memory: Mutex<String>,
    skills: Mutex<Vec<serde_json::Value>>,
    servers: Mutex<Vec<serde_json::Value>>,
    agents: Mutex<Vec<serde_json::Value>>,
    settings: Mutex<serde_json::Value>,
    /// `GET /api/profiles/{id}/sessions` — the listings, per profile
    /// id: `{pinned, regular, archived}` — rows the folder routes and
    /// the session PATCH move.
    listings: Mutex<serde_json::Value>,
    /// The `profileId` `GET /api/sessions/{id}` echoes.
    session_profiles: Mutex<std::collections::HashMap<String, String>>,
    /// When set, the profile/folder PUTs answer 200 but apply nothing —
    /// a write that never lands.
    hold_writes: Mutex<bool>,
    /// `GET /api/config`'s `sshServers` and the `/api/ssh` mutations.
    ssh_servers: Mutex<Vec<serde_json::Value>>,
    /// `/api/config` answers without `sshServers` — the field-absent
    /// response the read must refuse.
    missing_ssh_list: std::sync::atomic::AtomicBool,
    /// The mock's PUT remotes side effect rewrites the stored target —
    /// an attach that lands on a different destination.
    rewrite_ssh_targets: Mutex<bool>,
    /// `POST /api/peers/agents/{id}/messages|/btw` — recorded bodies
    /// and a scripted reply override.
    peer_bodies: Mutex<Vec<serde_json::Value>>,
    peer_reply: Mutex<Option<serde_json::Value>>,
    /// `POST /api/flyco/peers` — the private native-peer surface,
    /// recorded bodies and a scripted reply override.
    flyco_peer_reply: Mutex<Option<serde_json::Value>>,
    pr_review_bodies: Mutex<Vec<serde_json::Value>>,
    flyco_pr_review_reply: Mutex<Option<serde_json::Value>>,
    /// `GET|PUT /api/profiles/{id}/remotes` — attached names per
    /// profile id.
    profile_remotes: Mutex<std::collections::HashMap<String, Vec<String>>>,
    /// `GET|POST|DELETE /api/sleep` — the daemon-wide sleep state the
    /// routes echo after each mutation.
    sleep: Mutex<serde_json::Value>,
    /// `GET /api/tasks` — the scheduled-task rows the route lists
    /// verbatim; mutations append nothing, they are asserted by
    /// request.
    schedule_tasks: Mutex<serde_json::Value>,
    /// `GET /api/bots` — the native `BotSummary` rows the route lists
    /// verbatim; creates and edits apply like the real service.
    bots: Mutex<Vec<serde_json::Value>>,
    /// `GET /api/bots/{id}/{tab}` — subroute rows keyed `{id}/{tab}`.
    bot_panels: Mutex<std::collections::HashMap<String, serde_json::Value>>,
    /// `POST /api/flyco/rules` — per-source sheets the fixture scripts;
    /// `start` matching the served revision flips `started` and fills
    /// `imported`, like the native adapter's post-copy response.
    rules_sheets: Mutex<serde_json::Value>,
    /// `GET /api/peers/swarm/state` — `snake_case` as May sends it.
    swarm: Mutex<serde_json::Value>,
    /// `POST /api/peers/swarm/read`'s canned answer.
    swarm_read: Mutex<serde_json::Value>,
    /// The swarm SSE queue — separate from the session stream so a
    /// board frame can never be mistaken for a turn frame.
    swarm_live: Mutex<Vec<mpsc::Sender<Scripted>>>,
    swarm_frames: Mutex<VecDeque<Scripted>>,
}

impl MockMay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            diagnostics: Mutex::default(),
            frames: Mutex::new(VecDeque::new()),
            live: Mutex::new(Vec::new()),
            next_id: Mutex::new(1),
            archive_db: Mutex::new(None),
            known: Mutex::new(Vec::new()),
            models: Mutex::new(std::collections::HashMap::new()),
            efforts: Mutex::new(std::collections::HashMap::new()),
            created: Mutex::new(Vec::new()),
            conflicts: Mutex::new(std::collections::HashSet::new()),
            usage_session: Mutex::new(None),
            freeze_model: Mutex::new(false),
            session_cursor: Mutex::new("1.0".to_owned()),
            runtime: Mutex::new(serde_json::json!({
                "state": "idle",
                "planState": "disabled",
                "executionMode": {"mode": "standard"},
                "fusionActiveAgent": null,
                "yolo": false,
                "memoryOff": false,
                "truman": null,
            })),
            background: Mutex::new(serde_json::json!({
                "jobs": [], "subagents": [], "pipelines": [], "resuming": false,
            })),
            queues: Mutex::new(Vec::new()),
            transcript: Mutex::new(Vec::new()),
            next_attachment: Mutex::new(1),
            upload_content_types: Mutex::new(Vec::new()),
            background_session: Mutex::new(None),
            delta: Mutex::new(serde_json::json!({
                "cursor": 5,
                "bytes": "aGVsbG8=",
                "status": {"state": "running"},
            })),
            kill_ok: Mutex::new(true),
            stopped_n: Mutex::new(1),
            tasks: Mutex::new(("- [ ] write the tests\n".to_owned(), "disabled".to_owned())),
            issues: Mutex::new(serde_json::json!({"issues": []})),
            prs: Mutex::new(serde_json::json!([])),
            clones: Mutex::new(serde_json::json!([])),
            profiles: Mutex::new(Vec::new()),
            memory: Mutex::default(),
            skills: Mutex::default(),
            servers: Mutex::default(),
            agents: Mutex::default(),
            settings: Mutex::new(serde_json::json!({
                "providers":[{"id":"flyco","api":"responses","hasApiKey":true,"baseUrl":"http://127.0.0.1:9/v1"}],
                "models":{"advanced":["flyco::mock-model"],"fast":["flyco::mock-model"]},
                "remoteAccess":{"enabled":false,"allowedLogins":["private-login"]},
                "browser":{"enabled":false}, "stream":{"codec":"auto"},
                "maxIterations":0,
                "preferences":{"warnOnModelChange":true,"showTokenUsage":true,"showDecodeSpeed":false,
                    "toolDescriptionMode":"pattern_only","networkPolicyMode":"restricted","networkPolicyHosts":[]},
                "sandbox":{"commandPriority":"normal","jobPoolSize":null},
                "appearance":{"font":"Mono","theme":"system"},
                "suggestions":{"enabled":true}, "recap":{"auto":true,"idleMinutes":30},
                "sessions":{"recentHours":48}
            })),
            listings: Mutex::new(serde_json::json!({})),
            session_profiles: Mutex::new(std::collections::HashMap::new()),
            hold_writes: Mutex::new(false),
            sleep: Mutex::new(serde_json::json!({
                "asleep": false, "origin": null, "reminders": 0,
            })),
            schedule_tasks: Mutex::new(serde_json::json!([])),
            ssh_servers: Mutex::new(Vec::new()),
            peer_bodies: Mutex::new(Vec::new()),
            flyco_peer_reply: Mutex::new(None),
            pr_review_bodies: Mutex::new(Vec::new()),
            flyco_pr_review_reply: Mutex::new(None),
            peer_reply: Mutex::new(None),
            missing_ssh_list: std::sync::atomic::AtomicBool::new(false),
            rewrite_ssh_targets: Mutex::new(false),
            profile_remotes: Mutex::new(std::collections::HashMap::new()),
            bots: Mutex::new(Vec::new()),
            bot_panels: Mutex::new(std::collections::HashMap::new()),
            rules_sheets: Mutex::new(serde_json::json!({})),
            swarm: Mutex::new(serde_json::json!({
                "machine": "mock-machine",
                "sessions": [],
                "hosted_boards": [],
            })),
            swarm_read: Mutex::new(serde_json::json!({
                "board_epoch": 1,
                "messages": [],
                "next_seq": 1,
                "max_seq": 0,
                "cursor": 0,
            })),
            swarm_live: Mutex::new(Vec::new()),
            swarm_frames: Mutex::new(VecDeque::new()),
        })
    }

    /// Queues a frame every open `/api/events` (swarm) subscriber
    /// receives — board changes only; the session stream never sees it.
    fn push_swarm(&self, kind: &str, data: &serde_json::Value) {
        let scripted = Scripted {
            kind: kind.to_owned(),
            data: serde_json::to_string(data).expect("frame serializes"),
            id: None,
        };
        let mut pending = self.swarm_frames.lock().expect("swarm frames lock");
        pending.push_back(scripted);
        // Frames wait for a subscriber — a board change pushed before
        // the driver's subscribe is a backlog, not a loss.
        let mut live = self.swarm_live.lock().expect("swarm live lock");
        while !live.is_empty()
            && let Some(scripted) = pending.pop_front()
        {
            live.retain(|tx| tx.try_send(scripted.clone()).is_ok());
        }
        drop(live);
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
        self.push_indexed(kind, None, data);
    }

    /// Queues a frame with an SSE `id` — the `epoch.index` an indexed
    /// reset carries.
    fn push_indexed(&self, kind: &str, id: Option<&str>, data: &serde_json::Value) {
        let scripted = Scripted {
            kind: kind.to_owned(),
            data: serde_json::to_string(data).expect("frame serializes"),
            id: id.map(str::to_owned),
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
                "event: {}\n{}data: {}\n\n",
                scripted.kind,
                scripted
                    .id
                    .as_deref()
                    .map_or(String::new(), |id| format!("id: {id}\n")),
                scripted.data
            ))))
        });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(StreamBody::new(frames).boxed_unsync())
        .expect("sse response builds")
}

/// The `/api/events` answer — the swarm-only stream, its own channel so
/// a board frame can never leak into the session's turn stream.
fn swarm_events_stream(mock: &Arc<MockMay>) -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
    let (tx, mut rx) = mpsc::channel::<Scripted>(64);
    {
        let mut live = mock.swarm_live.lock().expect("swarm live lock");
        live.push(tx);
    }
    {
        let mut pending = mock.swarm_frames.lock().expect("swarm frames lock");
        let mut live = mock.swarm_live.lock().expect("swarm live lock");
        while let Some(scripted) = pending.pop_front() {
            live.retain(|tx| tx.try_send(scripted.clone()).is_ok());
        }
        drop(live);
    }
    let frames =
        futures_util::stream::poll_fn(move |context| rx.poll_recv(context)).map(|scripted| {
            Ok::<_, std::io::Error>(HyperFrame::data(Bytes::from(format!(
                "event: {}\n{}data: {}\n\n",
                scripted.kind,
                scripted
                    .id
                    .as_deref()
                    .map_or(String::new(), |id| format!("id: {id}\n")),
                scripted.data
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
///
/// The request body as JSON — an empty one is `{}`.
fn json_body(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).unwrap_or_else(|_| serde_json::json!({}))
}

/// The folder row `id` names, wherever it sits — mutable, for the
/// folder write routes.
fn find_folder<'a>(
    listings: &'a mut serde_json::Value,
    id: &str,
) -> Option<&'a mut serde_json::Value> {
    for listing in listings.as_object_mut()?.values_mut() {
        let pinned = listing["pinned"].as_array_mut()?;
        if let Some(folder) = pinned
            .iter_mut()
            .find(|item| item["type"] == "folder" && item["id"] == id)
        {
            return Some(folder);
        }
    }
    None
}

/// A session PATCH's placement effect on the listings — the row moves
/// between pinned, folder, regular and archived buckets like May's db
/// moves it. `folderId` is tri-state: absent leaves it, `null` clears.
fn apply_session_patch(listings: &mut serde_json::Value, id: &str, patch: &serde_json::Value) {
    let Some(map) = listings.as_object_mut() else {
        return;
    };
    // Pull the row out of wherever it sits.
    let mut row: Option<serde_json::Value> = None;
    for listing in map.values_mut() {
        let pinned = listing["pinned"].as_array_mut().expect("pinned array");
        pinned.retain(|item| {
            let owned = match item["type"].as_str() {
                Some("session") => item["id"] == id,
                _ => false,
            };
            if owned {
                row = Some(item.clone());
            }
            !owned
        });
        for item in pinned.iter_mut() {
            if item["type"] == "folder" {
                let sessions = item["sessions"].as_array_mut().expect("sessions array");
                sessions.retain(|session| {
                    if session["id"] == id {
                        row = Some(session.clone());
                        false
                    } else {
                        true
                    }
                });
            }
        }
        for key in ["regular", "archived"] {
            let bucket = listing[key].as_array_mut().expect("bucket array");
            bucket.retain(|session| {
                if session["id"] == id {
                    row = Some(session.clone());
                    false
                } else {
                    true
                }
            });
        }
    }
    let Some(mut session) = row else {
        return;
    };
    // Apply the patch and re-seat the row.
    if let Some(title) = patch.get("title") {
        session["title"] = title.clone();
    }
    let pinned_flag = patch
        .get("pinned")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_else(|| session["pinned"].as_bool().unwrap_or(false));
    let archived_flag = patch
        .get("archived")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_else(|| session["archived"].as_bool().unwrap_or(false));
    let folder = match patch.get("folderId") {
        Some(serde_json::Value::Null) => None,
        Some(value) => value.as_str().map(str::to_owned),
        None => session["folder_id"].as_str().map(str::to_owned),
    };
    session["pinned"] = serde_json::json!(pinned_flag);
    session["archived"] = serde_json::json!(archived_flag);
    session["folder_id"] = folder
        .as_ref()
        .map_or(serde_json::Value::Null, |folder| serde_json::json!(folder));
    let profile = session["profile_id"].as_str().unwrap_or("").to_owned();
    let Some(listing) = map.get_mut(&profile) else {
        return;
    };
    reseat(
        listing,
        session,
        pinned_flag,
        archived_flag,
        folder.as_deref(),
    );
}

/// The patched row lands in the bucket its flags name — a folder's own
/// array when one is set, the pinned items, regular or archived.
fn reseat(
    listing: &mut serde_json::Value,
    session: serde_json::Value,
    pinned: bool,
    archived: bool,
    folder: Option<&str>,
) {
    if archived {
        listing["archived"]
            .as_array_mut()
            .expect("archived array")
            .push(session);
    } else if pinned && let Some(folder_id) = folder {
        for item in listing["pinned"]
            .as_array_mut()
            .expect("pinned array")
            .iter_mut()
        {
            if item["type"] == "folder" && item["id"] == *folder_id {
                item["sessions"]
                    .as_array_mut()
                    .expect("sessions array")
                    .push(session.clone());
            }
        }
    } else if pinned {
        let mut item = serde_json::json!({"type": "session"});
        item.as_object_mut()
            .expect("item object")
            .extend(session.as_object().expect("session object").clone());
        listing["pinned"]
            .as_array_mut()
            .expect("pinned array")
            .push(item);
    } else {
        listing["regular"]
            .as_array_mut()
            .expect("regular array")
            .push(session);
    }
}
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

/// The `/api/tasks` tree — the schedules sheet's listing, create,
/// update, delete and the approve/run posts, all under `hold_writes`.
#[expect(
    clippy::too_many_lines,
    reason = "one match is the whole mock router table"
)]
fn task_route(
    mock: &Arc<MockMay>,
    method: &str,
    path: &str,
    body: &[u8],
    json: &dyn Fn(serde_json::Value) -> Response<UnsyncBoxBody<Bytes, std::io::Error>>,
) -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
    match (method, path) {
        ("GET", "/api/tasks") => json(mock.schedule_tasks.lock().expect("schedule tasks").clone()),
        ("POST", "/api/tasks") => {
            let Ok(mut row) = serde_json::from_slice::<serde_json::Value>(body) else {
                return not_found();
            };
            let count = {
                let tasks = mock.schedule_tasks.lock().expect("schedule tasks");
                tasks.as_array().map_or(0, Vec::len) + 1
            };
            row["id"] = serde_json::json!(format!("t-new-{count}"));
            // May normalizes what it stores — five-field cron gains a
            // seconds column, event names lowercase — the echo keeps
            // that shape so a readback sees a persisted row.
            if let Some(cron) = row["trigger"]["cronUtc"].as_str() {
                let fields: Vec<&str> = cron.split_whitespace().collect();
                if fields.len() == 5 {
                    row["trigger"]["cronUtc"] =
                        serde_json::json!(format!("0 {}", fields.join(" ")));
                }
            }
            if let Some(event) = row["trigger"]["eventName"].as_str() {
                row["trigger"]["eventName"] = serde_json::json!(event.trim().to_lowercase());
            }
            if let Some(header) = row["trigger"]["signature"]["header"].as_str() {
                row["trigger"]["signature"]["header"] =
                    serde_json::json!(header.trim().to_lowercase());
            }
            if row["trigger"]["kind"] == "webhook" {
                row["trigger"]["token"] = serde_json::json!(format!("tok-{count}"));
                row["trigger"]["webhookPath"] =
                    serde_json::json!(format!("/api/tasks/webhook/tok-{count}"));
            }
            row["approved"] = serde_json::json!(false);
            row["enabled"] = serde_json::json!(true);
            row["lastRunAt"] = serde_json::Value::Null;
            row["updatedAt"] = serde_json::json!("1");
            if !*mock.hold_writes.lock().expect("hold writes") {
                mock.schedule_tasks
                    .lock()
                    .expect("schedule tasks")
                    .as_array_mut()
                    .expect("schedule tasks array")
                    .push(row.clone());
            }
            json(row)
        }
        ("PUT", p) if p.starts_with("/api/tasks/") => {
            let id = p.trim_start_matches("/api/tasks/");
            let Ok(update) = serde_json::from_slice::<serde_json::Value>(body) else {
                return not_found();
            };
            let mut tasks = mock.schedule_tasks.lock().expect("schedule tasks");
            let Some(row) = tasks
                .as_array_mut()
                .expect("schedule tasks array")
                .iter_mut()
                .find(|row| row["id"] == id)
            else {
                drop(tasks);
                return not_found();
            };
            // `hold_writes` scripts a daemon that accepts but never
            // applies — the readback check is what catches it.
            if *mock.hold_writes.lock().expect("hold writes lock") {
                return json(row.clone());
            }
            if let Some(name) = update["name"].as_str() {
                row["name"] = serde_json::json!(name);
            }
            if let Some(enabled) = update["enabled"].as_bool() {
                row["enabled"] = serde_json::json!(enabled);
            }
            if let Some(timeout) = update["timeoutSecs"].as_i64() {
                row["timeoutSecs"] = serde_json::json!(timeout);
            }
            if let Some(inline) = update["scriptInline"].as_str() {
                row["scriptInline"] = serde_json::json!(inline);
                row["scriptPath"] = serde_json::Value::Null;
            }
            if let Some(path) = update["scriptPath"].as_str() {
                row["scriptPath"] = serde_json::json!(path);
                row["scriptInline"] = serde_json::Value::Null;
            }
            if let Some(at) = update["runAt"].as_str() {
                row["trigger"]["runAtUtc"] = serde_json::json!(at);
            }
            if let Some(cron) = update["cronExpression"].as_str() {
                row["trigger"]["cronUtc"] = serde_json::json!(cron);
            }
            row["updatedAt"] = serde_json::json!("2");
            let updated = row.clone();
            drop(tasks);
            json(updated)
        }
        ("DELETE", p) if p.starts_with("/api/tasks/") => {
            let id = p.trim_start_matches("/api/tasks/");
            let removed = {
                let mut tasks = mock.schedule_tasks.lock().expect("schedule tasks");
                let before = tasks.as_array().map_or(0, Vec::len);
                tasks
                    .as_array_mut()
                    .expect("schedule tasks array")
                    .retain(|row| row["id"] != id);
                tasks.as_array().map_or(0, Vec::len) != before
            };
            if !removed {
                return not_found();
            }
            json(serde_json::json!({"ok": true}))
        }
        ("POST", p) if p.starts_with("/api/tasks/") => {
            let rest = p.trim_start_matches("/api/tasks/");
            if let Some(id) = rest.strip_suffix("/approve") {
                {
                    let mut tasks = mock.schedule_tasks.lock().expect("schedule tasks");
                    let Some(row) = tasks
                        .as_array_mut()
                        .expect("schedule tasks array")
                        .iter_mut()
                        .find(|row| row["id"] == id)
                    else {
                        drop(tasks);
                        return not_found();
                    };
                    if *mock.hold_writes.lock().expect("hold writes lock") {
                        return json(serde_json::json!({"ok": true}));
                    }
                    row["approved"] = serde_json::json!(true);
                    row["updatedAt"] = serde_json::json!("2");
                }
                json(serde_json::json!({"ok": true}))
            } else if rest.ends_with("/run") {
                json(serde_json::json!({"ok": true, "triggered": 1}))
            } else {
                not_found()
            }
        }
        _ => not_found(),
    }
}

/// `/api/bots*` — May resolves `{id}` by id, name or agent id; the
/// mock applies creates, edits and deletes so the readback checks in
/// the handler exercise against the real shapes.
#[expect(
    clippy::too_many_lines,
    reason = "one match is the whole mock router table"
)]
fn bot_route(
    mock: &Arc<MockMay>,
    method: &str,
    path: &str,
    body: &[u8],
    json: &dyn Fn(serde_json::Value) -> Response<UnsyncBoxBody<Bytes, std::io::Error>>,
) -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() == 2 {
        return match method {
            "GET" => json(serde_json::json!(&**mock.bots.lock().expect("bots lock"))),
            "POST" => {
                let Ok(mut row) = serde_json::from_slice::<serde_json::Value>(body) else {
                    return json(serde_json::json!({"ok": false}));
                };
                if *mock.hold_writes.lock().expect("hold writes") {
                    row["id"] = serde_json::json!(format!(
                        "bot-{}",
                        mock.bots.lock().expect("bots lock").len() + 1
                    ));
                    row["runState"] = serde_json::json!("disabled");
                    row["createdAt"] = serde_json::json!("1");
                    row["updatedAt"] = serde_json::json!("1");
                    return json(row);
                }
                row["id"] = serde_json::json!(format!(
                    "bot-{}",
                    mock.bots.lock().expect("bots lock").len() + 1
                ));
                row["runState"] = serde_json::json!("disabled");
                row["agentId"] = serde_json::json!(format!("{}-agent", row["id"]));
                row["pendingInbox"] = serde_json::json!(0);
                row["pendingApprovals"] = serde_json::json!(0);
                row["activeDelegates"] = serde_json::json!(0);
                row["createdAt"] = serde_json::json!("1");
                row["updatedAt"] = serde_json::json!("1");
                mock.bots.lock().expect("bots lock").push(row.clone());
                json(row)
            }
            _ => not_found(),
        };
    }
    let Some(wanted) = segments.get(2) else {
        return not_found();
    };
    let bots = mock.bots.lock().expect("bots lock");
    let matched: Vec<usize> = bots
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row["id"].as_str() == Some(wanted)
                || row["name"].as_str() == Some(wanted)
                || row["agentId"].as_str() == Some(wanted)
        })
        .map(|(index, _)| index)
        .collect();
    let [index] = matched[..] else {
        drop(bots);
        return not_found();
    };
    let bot = bots[index].clone();
    let bot_id = bot["id"].as_str().unwrap_or_default().to_owned();
    let rest: Vec<&str> = segments[3..].to_vec();
    drop(bots);
    let panel = |key: &str| {
        mock.bot_panels
            .lock()
            .expect("bot panels lock")
            .get(&format!("{bot_id}/{key}"))
            .cloned()
            .unwrap_or(serde_json::json!([]))
    };
    match (method, rest.as_slice()) {
        ("GET", []) => json(bot),
        ("PATCH", []) => {
            if *mock.hold_writes.lock().expect("hold writes") {
                let mut ack = bot;
                let Ok(diff) = serde_json::from_slice::<serde_json::Value>(body) else {
                    return json(serde_json::json!({"ok": false}));
                };
                for (key, value) in diff.as_object().cloned().unwrap_or_default() {
                    if key != "approvalPolicy" && !value.is_null() {
                        ack[key] = value;
                    }
                }
                return json(ack);
            }
            let Ok(diff) = serde_json::from_slice::<serde_json::Value>(body) else {
                return json(serde_json::json!({"ok": false}));
            };
            let mut bots = mock.bots.lock().expect("bots lock");
            let row = &mut bots[index];
            for (key, value) in diff.as_object().cloned().unwrap_or_default() {
                if !value.is_null() {
                    row[key] = value;
                }
            }
            row["updatedAt"] = serde_json::json!("2");
            let patched = row.clone();
            drop(bots);
            json(patched)
        }
        ("DELETE", []) => {
            mock.bots.lock().expect("bots lock").remove(index);
            json(serde_json::json!({"ok": true}))
        }
        ("GET", ["messages"]) => json(panel("messages")),
        ("POST", ["messages"]) => {
            let Ok(req) = serde_json::from_slice::<serde_json::Value>(body) else {
                return json(serde_json::json!({"ok": false}));
            };
            json(serde_json::json!({
                "id": 1, "botId": bot_id, "role": "user",
                "content": req["content"],
                "tsMs": 1, "tsUtc": "1",
            }))
        }
        ("GET", ["trace"]) => json(panel("trace")),
        ("GET", ["inbox"]) => json(panel("inbox")),
        ("GET", ["delegates"]) => json(panel("delegates")),
        ("POST", ["delegates", agent_id, "stop"]) => {
            let rows = panel("delegates");
            let mut row = rows
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .find(|row| row["agentId"].as_str() == Some(agent_id))
                .unwrap_or_else(|| {
                    serde_json::json!({"agentId": agent_id, "botId": bot_id, "status": "stopped"})
                });
            row["status"] = serde_json::json!("stopped");
            json(row)
        }
        ("GET", ["approvals"]) => json(panel("approvals")),
        ("POST", ["approvals", request_id]) => {
            let Ok(req) = serde_json::from_slice::<serde_json::Value>(body) else {
                return json(serde_json::json!({"ok": false}));
            };
            let rows = panel("approvals");
            let mut row = rows
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .find(|row| row["requestId"].as_str() == Some(request_id))
                .unwrap_or_else(|| serde_json::json!({"requestId": request_id, "botId": bot_id}));
            row["status"] = serde_json::json!(if req["approved"].as_bool().unwrap_or(false) {
                "approved"
            } else {
                "denied"
            });
            row["requestId"] = serde_json::json!(request_id);
            row["botId"] = serde_json::json!(bot_id);
            if !*mock.hold_writes.lock().expect("hold writes") {
                let mut panels = mock.bot_panels.lock().expect("bot panels lock");
                let key = format!("{bot_id}/approvals");
                let mut list = panels.get(&key).cloned().unwrap_or(serde_json::json!([]));
                if let Some(items) = list.as_array_mut() {
                    if let Some(index) = items
                        .iter()
                        .position(|item| item["requestId"].as_str() == Some(request_id))
                    {
                        items[index] = row.clone();
                    } else {
                        items.push(row.clone());
                    }
                }
                panels.insert(key, list);
            }
            json(row)
        }
        ("GET", ["schedules"]) => json(panel("schedules")),
        ("DELETE", ["schedules", schedule_id]) => {
            if !*mock.hold_writes.lock().expect("hold writes") {
                let mut panels = mock.bot_panels.lock().expect("bot panels lock");
                let key = format!("{bot_id}/schedules");
                let mut list = panels.get(&key).cloned().unwrap_or(serde_json::json!([]));
                if let Some(items) = list.as_array_mut() {
                    items.retain(|item| item["id"].as_str() != Some(schedule_id));
                }
                panels.insert(key, list);
            }
            json(serde_json::json!({"ok": true}))
        }
        ("GET", ["memory"]) => json(if panel("memory").is_array() {
            serde_json::json!({"path": "", "name": "", "isDir": true, "content": null, "children": panel("memory")})
        } else {
            panel("memory")
        }),
        ("GET", ["memory", "history"]) => json(panel("memory/history")),
        _ => not_found(),
    }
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
    let mime = request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = request
        .into_body()
        .collect()
        .await
        .map_or_else(|_| Vec::new(), |collected| collected.to_bytes().to_vec());
    {
        let mut recorded = mock.requests.lock().expect("requests lock");
        recorded.push(Recorded {
            method: method.clone(),
            // The query rides the path — the read routes are
            // parameterized by it.
            path: if query.is_empty() {
                path.clone()
            } else {
                format!("{path}?{query}")
            },
            content_type: mime.clone(),
            body: body.clone(),
        });
        drop(recorded);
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
        (
            "GET",
            "/api/health"
            | "/api/logs/requests"
            | "/api/notifications/network-access"
            | "/api/notifications/mailbox",
            _,
            _,
        ) => {
            let value = mock.diagnostics.lock().expect("diagnostics")[path.as_str()].clone();
            if value.is_null() {
                not_found()
            } else {
                json(value)
            }
        }
        ("GET", "/api/mcp", _, _) => {
            json(serde_json::json!(*mock.servers.lock().expect("servers")))
        }
        ("POST", p, _, _) if p.starts_with("/api/peers/agents/") && p.ends_with("/messages") => {
            mock.peer_bodies
                .lock()
                .expect("peer bodies")
                .push(serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default());
            let scripted = mock.peer_reply.lock().expect("peer reply").clone();
            if let Some(reply) = scripted {
                return Ok(json(reply));
            }
            json(serde_json::json!({ "recipient_name": "peer-agent" }))
        }
        ("POST", p, _, _) if p.starts_with("/api/peers/agents/") && p.ends_with("/btw") => {
            mock.peer_bodies
                .lock()
                .expect("peer bodies")
                .push(serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default());
            let scripted = mock.peer_reply.lock().expect("peer reply").clone();
            if let Some(reply) = scripted {
                return Ok(json(reply));
            }
            let target = p
                .trim_start_matches("/api/peers/agents/")
                .trim_end_matches("/btw");
            json(serde_json::json!({
                "recipient": "peer-agent",
                "session_id": target,
                "answer": "the config lives in conf/settings.toml",
            }))
        }
        ("POST", "/api/mcp/flyco/reconnect", _, _) => {
            mock.servers.lock().expect("servers")[0]["status"] =
                serde_json::json!({"state":"connected","tool_count":3});
            json(serde_json::json!({"ok": true}))
        }
        ("GET", "/api/config", _, _) => {
            let mut config = serde_json::json!({
                "acpAgents": *mock.agents.lock().expect("agents"),
                "fullConfig": *mock.settings.lock().expect("settings"),
            });
            if !mock
                .missing_ssh_list
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                config["sshServers"] =
                    serde_json::json!(*mock.ssh_servers.lock().expect("ssh servers"));
            }
            json(config)
        }
        // `POST /api/ssh` probes, then upserts — the fixture answers
        // the platform the native probe would have found.
        ("POST", "/api/ssh", _, _) => {
            let draft = json_body(&body);
            let server = serde_json::json!({
                "name": draft["name"].as_str().unwrap_or_default(),
                "target": draft["target"].as_str().unwrap_or_default(),
                "platform": {"os": "Linux", "arch": "x86_64"},
            });
            let holding = *mock.hold_writes.lock().expect("hold writes lock");
            let mut servers = mock.ssh_servers.lock().expect("ssh servers");
            if !holding {
                servers.retain(|row| row["name"] != server["name"]);
                servers.push(server);
            }
            drop(servers);
            json(serde_json::json!({"ok": true}))
        }
        // Removing a server detaches it across every profile.
        ("DELETE", path, Some(name), _) if path.starts_with("/api/ssh/") => {
            if !*mock.hold_writes.lock().expect("hold writes lock") {
                mock.ssh_servers
                    .lock()
                    .expect("ssh servers")
                    .retain(|row| row["name"] != *name);
                for remotes in mock
                    .profile_remotes
                    .lock()
                    .expect("profile remotes")
                    .values_mut()
                {
                    remotes.retain(|attached| attached != name);
                }
            }
            json(serde_json::json!({"ok": true}))
        }
        // The profile's attachment list — GET returns names, PUT
        // replaces the whole list.
        ("GET", path, Some(id), "remotes") if path.starts_with("/api/profiles/") => {
            json(serde_json::json!(
                mock.profile_remotes
                    .lock()
                    .expect("profile remotes")
                    .get(id)
                    .cloned()
                    .unwrap_or_default()
            ))
        }
        ("PUT", path, Some(id), "remotes") if path.starts_with("/api/profiles/") => {
            if *mock.rewrite_ssh_targets.lock().expect("rewrite targets") {
                for row in mock.ssh_servers.lock().expect("ssh servers").iter_mut() {
                    row["target"] = serde_json::json!("ssh://moved.example:22");
                }
            }
            if !*mock.hold_writes.lock().expect("hold writes lock") {
                let names =
                    json_body(&body)["serverNames"]
                        .as_array()
                        .map_or_else(Vec::new, |rows| {
                            rows.iter()
                                .filter_map(|row| row.as_str().map(str::to_owned))
                                .collect::<Vec<_>>()
                        });
                mock.profile_remotes
                    .lock()
                    .expect("profile remotes")
                    .insert(id.to_owned(), names);
            }
            json(serde_json::json!({"ok": true}))
        }
        ("POST", "/api/flyco/pr-review", _, _) => {
            mock.pr_review_bodies
                .lock()
                .expect("pr review bodies")
                .push(serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default());
            let override_reply = mock
                .flyco_pr_review_reply
                .lock()
                .expect("flyco pr review reply")
                .clone();
            if let Some(reply) = override_reply {
                return Ok(json(reply));
            }
            let posted = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
            json(serde_json::json!({
                "sessionId": posted["sessionId"].clone(),
                "id": posted["id"].clone(),
                "decision": posted["decision"].clone(),
                "outcome": "merged",
            }))
        }
        ("POST", "/api/flyco/peers", _, _) => {
            mock.peer_bodies
                .lock()
                .expect("peer bodies")
                .push(serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default());
            let scripted = mock
                .flyco_peer_reply
                .lock()
                .expect("flyco peer reply")
                .clone();
            if let Some(reply) = scripted {
                return Ok(json(reply));
            }
            json(serde_json::json!({
                "kind": "directory",
                "peers": [{
                    "machine": "mac-mini", "session": "s-1", "title": "Build",
                    "running": false, "suspended": false,
                }],
                "unavailable": ["Tailscale"],
            }))
        }
        ("PUT", "/api/flyco/budget", _, _) => {
            let asked = json_body(&body)["paused"].as_bool().unwrap_or(false);
            // `hold_writes` scripts a daemon answering the wrong state.
            let paused = if *mock.hold_writes.lock().expect("hold writes lock") {
                !asked
            } else {
                asked
            };
            json(serde_json::json!({ "paused": paused }))
        }
        ("POST", "/api/config/full", _, _) => {
            if !*mock.hold_writes.lock().expect("hold writes lock") {
                *mock.settings.lock().expect("settings") = json_body(&body);
            }
            json(serde_json::json!({"ok":true}))
        }
        ("GET", "/api/acp-agents", _, _) => json(serde_json::json!({
            "connected": *mock.agents.lock().expect("agents"),
            "detected":[{"command":"agent","args":["acp"],"name":"Agent","version":"1","connectedAs":null}]
        })),
        ("POST", "/api/acp-agents", _, _) => {
            let mut draft = json_body(&body);
            if draft["model"].is_null() || draft["mode"].is_null() {
                let (code, valid) = if draft["model"].is_null() {
                    ("model_required", "small")
                } else {
                    ("mode_required", "review")
                };
                let mut choice =
                    json(serde_json::json!({"code":code,"error":"private-error","valid":[valid]}));
                *choice.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
                choice
            } else {
                draft["description"] = "private-description".into();
                mock.agents.lock().expect("agents").push(draft);
                json(serde_json::json!({"ok":true}))
            }
        }
        ("DELETE", "/api/acp-agents/reviewer", _, _) => {
            mock.agents.lock().expect("agents").clear();
            json(serde_json::json!({"ok":true}))
        }
        ("GET", "/api/memory", _, _) => {
            json(serde_json::json!({"content": *mock.memory.lock().expect("memory lock")}))
        }
        ("POST", "/api/memory", _, _) => {
            let payload = json_body(&body);
            if !*mock.hold_writes.lock().expect("hold writes lock") {
                *mock.memory.lock().expect("memory lock") = payload["content"]
                    .as_str()
                    .expect("memory content")
                    .to_owned();
            }
            json(serde_json::json!({"ok": true}))
        }
        ("GET", "/api/skills", _, _) if query == "profileId=prof-2" => {
            json(serde_json::json!(*mock.skills.lock().expect("skills lock")))
        }
        ("GET", "/api/skills", _, _) if query == "profileId=prof-1" => json(serde_json::json!([])),
        ("POST", "/api/skills/install", _, _) if query == "profileId=prof-2" => {
            let skill = serde_json::json!({"dirName": "git.review", "name":"Review",
                "description":"Review a patch", "source":"github:team/tools"});
            mock.skills.lock().expect("skills lock").push(skill.clone());
            json(serde_json::json!([skill]))
        }
        ("DELETE", "/api/skills/git.review", _, _) if query == "profileId=prof-2" => {
            mock.skills.lock().expect("skills lock").clear();
            json(serde_json::json!({"ok":true}))
        }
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
                let runtime = mock.runtime.lock().expect("runtime lock").clone();
                let effort = mock
                    .efforts
                    .lock()
                    .expect("efforts lock")
                    .get(id)
                    .cloned()
                    .unwrap_or(None);
                let cursor = mock.session_cursor.lock().expect("cursor lock").clone();
                let mut body = serde_json::json!({
                    "id": id,
                    "title": "mock",
                    "model": model,
                    "cursor": cursor,
                    "runtime": runtime,
                });
                if let Some(effort) = effort {
                    body["reasoningEffort"] = serde_json::json!(effort);
                }
                if let Some(profile) = mock
                    .session_profiles
                    .lock()
                    .expect("session profiles lock")
                    .get(id)
                {
                    body["profileId"] = serde_json::json!(profile);
                }
                json(body)
            } else {
                not_found()
            }
        }
        ("POST", _, Some(_), "turns") => {
            // The mode is recorded in the request itself: the body's
            // `mode` is read back from the recorded bytes, no second row.
            let turn: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}));
            let (first, rest) = {
                let mut queues = mock.queues.lock().expect("queues lock");
                let id = queues
                    .iter()
                    .filter_map(|e| e["id"].as_i64())
                    .max()
                    .unwrap_or(0)
                    + 1;
                queues.push(serde_json::json!({
                    "id": id,
                    "state": "pending",
                    "content": turn["content"],
                    "attachments": turn["attachments"],
                    "createdAt": "2026-03-08T12:00:00Z",
                    "deliveryMode": turn["mode"],
                }));
                queues
                    .split_first()
                    .map_or((serde_json::Value::Null, Vec::new()), |(first, rest)| {
                        (first.clone(), rest.to_vec())
                    })
            };
            json(serde_json::json!({
                "pendingImmediate": first,
                "queuedMessages": rest,
            }))
        }
        ("GET", _, Some(_), "queue") => {
            let entries = mock.queues.lock().expect("queues lock").clone();
            json(serde_json::json!({"entries": entries}))
        }
        ("DELETE", _, Some(_), "queue") => {
            let entry = segments.get(4).and_then(|raw| raw.parse::<i64>().ok());
            let (first, rest) = {
                let mut queues = mock.queues.lock().expect("queues lock");
                if let Some(entry) = entry {
                    queues.retain(|queued| queued["id"].as_i64() != Some(entry));
                }
                queues
                    .split_first()
                    .map_or((serde_json::Value::Null, Vec::new()), |(first, rest)| {
                        (first.clone(), rest.to_vec())
                    })
            };
            json(serde_json::json!({
                "pendingImmediate": first,
                "queuedMessages": rest,
            }))
        }
        ("POST", _, Some(id), "attachments") => {
            let n = {
                let mut next = mock.next_attachment.lock().expect("attachment lock");
                let n = *next;
                *next += 1;
                n
            };
            let name = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("name="))
                .unwrap_or_default();
            let name = url::form_urlencoded::parse(name.as_bytes())
                .next()
                .map_or_else(String::new, |(key, _)| key.into_owned());
            mock.upload_content_types
                .lock()
                .expect("upload types lock")
                .push(mime.clone().unwrap_or_default());
            json(serde_json::json!({
                "id": format!("a-{n}"),
                "name": name,
                "type": "file",
                "url": format!("/api/sessions/{id}/files/{name}"),
            }))
        }
        ("GET", _, Some(_), "transcript") => {
            let rows = mock.transcript.lock().expect("transcript lock").clone();
            let limit = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("limit="))
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(30);
            let before = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("before="))
                .and_then(|raw| raw.parse::<i64>().ok());
            // The newest `limit` rows under `before`, in row order.
            let mut page: Vec<serde_json::Value> = rows
                .iter()
                .filter(|row| {
                    let id = row["id"].as_str().and_then(|id| id.parse::<i64>().ok());
                    before.is_none_or(|b| id.is_some_and(|i| i < b))
                })
                .cloned()
                .collect();
            let has_more = page.len() > limit;
            page = page.split_off(page.len().saturating_sub(limit));
            json(serde_json::json!({
                "entries": page,
                "hasMore": has_more,
            }))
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
            "roles": [{
                "role": "sidekick",
                "requests": 2u64,
                "promptTokens": 9_000u64,
                "completionTokens": 500u64,
                "cacheReadTokens": 6_000u64,
                "cacheWriteTokens": 2_500u64,
                "apiMs": 3_000u64,
                "costUsd": 0.20,
                "keepWarmRequests": 0u64,
                "models": [{
                    "model": "mock-sidekick",
                    "requests": 2u64,
                    "promptTokens": 9_000u64,
                    "completionTokens": 500u64,
                    "cacheReadTokens": 6_000u64,
                    "cacheWriteTokens": 2_500u64,
                    "apiMs": 3_000u64,
                    "cacheMisses": 0u64,
                    "cacheMissTokens": 0u64,
                    "costUsd": 0.20,
                    "keepWarmRequests": 0u64,
                }],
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
        ("POST", _, Some(id), "actions") if segments.get(4) == Some(&"rewind") => {
            let payload: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}));
            let Some(entry) = payload["entryId"]
                .as_str()
                .and_then(|raw| raw.parse::<i64>().ok())
            else {
                return Ok(not_found());
            };
            // May's route runs its own transaction — the fixture's
            // isolated copy of it: rows at/after the prompt and the
            // queue go, the one-shot reminder lands.
            let db = mock.archive_db.lock().expect("archive db lock").clone();
            let cut = if let Some(db) = db {
                let out = std::process::Command::new("python3")
                    .arg("-I")
                    .arg("-c")
                    .arg(include_str!("scripts/rewind_session.py"))
                    .arg(&db)
                    .arg(id)
                    .arg(entry.to_string())
                    .arg("2026-03-08T12:00:00Z")
                    .output()
                    .expect("the rewind fixture runs");
                if !out.status.success() {
                    return Ok(Response::builder()
                        .status(409)
                        .body(
                            http_body_util::Full::new(Bytes::from("not a prompt"))
                                .map_err(|never: Infallible| match never {})
                                .boxed_unsync(),
                        )
                        .expect("a 409 response builds"));
                }
                // The fixture's own answer — the first removed row —
                // may sit below the request when hidden context
                // precedes it.
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse::<i64>()
                    .expect("the fixture prints its cut")
            } else {
                entry
            };
            // The mock's own transcript and queue follow the native
            // transaction — the reset publishes before the answer.
            mock.transcript
                .lock()
                .expect("transcript lock")
                .retain(|row| {
                    row["id"]
                        .as_str()
                        .and_then(|raw| raw.parse::<i64>().ok())
                        .is_none_or(|row_id| row_id < entry)
                });
            mock.queues.lock().expect("queues lock").clear();
            let index = {
                let mut next = mock.next_id.lock().expect("next id lock");
                *next += 1;
                *next
            };
            mock.push_indexed(
                "reset",
                Some(&format!("1.{index}")),
                &serde_json::json!({"sessionId": id}),
            );
            json(serde_json::json!(cut))
        }
        ("GET", _, Some(_id), "runtime") => {
            json(mock.runtime.lock().expect("runtime lock").clone())
        }
        ("PATCH", _, Some(id), "") => {
            if mock
                .conflicts
                .lock()
                .expect("conflicts lock")
                .contains("patch")
            {
                return Ok(Response::builder()
                    .status(409)
                    .body(
                        http_body_util::Full::new(Bytes::from("busy"))
                            .map_err(|never: Infallible| match never {})
                            .boxed_unsync(),
                    )
                    .expect("a 409 response builds"));
            }
            let update: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(flag) = update.get("archived").and_then(serde_json::Value::as_bool)
                && let Some(db) = mock.archive_db.lock().expect("archive db lock").clone()
            {
                // May's route writes its own db — the fixture's isolated
                // copy of that write: flag, unpin, unfolder.
                let status = std::process::Command::new("python3")
                    .arg("-I")
                    .arg("-c")
                    .arg(include_str!("scripts/archive_session.py"))
                    .arg(&db)
                    .arg(id)
                    .arg(if flag { "1" } else { "0" })
                    .status()
                    .expect("the archive fixture runs");
                assert!(status.success(), "the archive fixture settled");
            }
            {
                let mut runtime = mock.runtime.lock().expect("runtime lock");
                if let (Some(rt), Some(p)) = (runtime.as_object_mut(), update.as_object()) {
                    for (key, value) in p {
                        // The runtime names only what it knows: model and
                        // effort live on the session, not the snapshot.
                        if !matches!(key.as_str(), "model" | "reasoningEffort") {
                            rt.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            if let Some(model) = update.get("model").and_then(|v| v.as_str())
                && !*mock.freeze_model.lock().expect("freeze lock")
            {
                mock.models
                    .lock()
                    .expect("models lock")
                    .insert(id.to_owned(), model.to_owned());
            }
            if let Some(effort) = update.get("reasoningEffort") {
                // Tri-state: explicit null clears the override.
                mock.efforts
                    .lock()
                    .expect("efforts lock")
                    .insert(id.to_owned(), effort.as_str().map(str::to_owned));
            }
            // A placement write — title, pin, folder, archive — moves
            // the row through the listing it belongs to, like May's db.
            if update.get("title").is_some()
                || update.get("pinned").is_some()
                || update.get("archived").is_some()
                || update.get("folderId").is_some()
            {
                apply_session_patch(
                    &mut mock.listings.lock().expect("listings lock"),
                    id,
                    &update,
                );
            }
            // PATCH answers the patched session, like May's own route —
            // the readback the driver checks against.
            let model = mock
                .models
                .lock()
                .expect("models lock")
                .get(id)
                .cloned()
                .unwrap_or_else(|| "flyco::mock-model".to_owned());
            let effort = mock
                .efforts
                .lock()
                .expect("efforts lock")
                .get(id)
                .cloned()
                .unwrap_or(None);
            let runtime = mock.runtime.lock().expect("runtime lock").clone();
            let mut patched = serde_json::json!({
                "id": id,
                "title": "mock",
                "model": model,
                "cursor": "1.1",
                "runtime": runtime,
            });
            if let Some(effort) = effort {
                patched["reasoningEffort"] = serde_json::json!(effort);
            }
            json(patched)
        }
        ("GET", _, Some(id), "background") => {
            let mut snapshot = mock.background.lock().expect("background lock").clone();
            let session = mock
                .background_session
                .lock()
                .expect("background session lock")
                .clone()
                .unwrap_or_else(|| id.to_owned());
            snapshot["sessionId"] = serde_json::json!(session);
            json(snapshot)
        }
        ("GET", _, Some(_id), "jobs") if segments.get(4) == Some(&"read") => {
            let mut delta = mock.delta.lock().expect("delta lock").clone();
            // A stage read answers its stage fields; a job read does
            // not carry them.
            if query.contains("step=") {
                delta["stageStatus"] = serde_json::json!({"state": "exited", "code": 0});
                delta["totalBytes"] = serde_json::json!(5);
            }
            json(delta)
        }
        ("POST", _, Some(_id), "jobs") if segments.get(5) == Some(&"kill") => {
            json(serde_json::json!({
                "ok": *mock.kill_ok.lock().expect("kill lock"),
            }))
        }
        ("DELETE", _, Some(_id), "subagents") => json(serde_json::json!({
            "stopped": *mock.stopped_n.lock().expect("stopped lock"),
        })),
        ("GET", _, Some(_id), "tasks") => {
            let (content, plan) = mock.tasks.lock().expect("tasks lock").clone();
            json(serde_json::json!({
                "content": content,
                "planState": plan,
                "rows": [],
            }))
        }
        ("PUT", _, Some(_id), "tasks") => {
            let update: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}));
            {
                let mut tasks = mock.tasks.lock().expect("tasks lock");
                tasks.0 = update["content"].as_str().unwrap_or("").to_owned();
                tasks.1 = update["planState"]
                    .as_str()
                    .unwrap_or("disabled")
                    .to_owned();
            }
            let (content, plan) = mock.tasks.lock().expect("tasks lock").clone();
            json(serde_json::json!({
                "content": content,
                "planState": plan,
                "rows": [],
            }))
        }
        ("GET", _, Some(id), "issues") => {
            let mut frame = mock.issues.lock().expect("issues lock").clone();
            frame["sessionId"] = serde_json::json!(
                mock.background_session
                    .lock()
                    .expect("issues session lock")
                    .clone()
                    .unwrap_or_else(|| id.to_owned())
            );
            json(frame)
        }
        ("GET", _, Some(id), "prs") => {
            let mut prs = mock.prs.lock().expect("prs lock").clone();
            for pr in prs.as_array_mut().expect("prs is an array") {
                pr["sessionId"] = serde_json::json!(
                    mock.background_session
                        .lock()
                        .expect("prs session lock")
                        .clone()
                        .unwrap_or_else(|| id.to_owned())
                );
            }
            json(prs)
        }
        ("GET", _, Some(_id), "repo-clones") => {
            json(mock.clones.lock().expect("clones lock").clone())
        }
        // The profile routes carry no session segment — `profiles` /
        // `folders` sit where the session id would, so match literal
        // prefixes.
        ("GET", "/api/profiles", _, _) => json(serde_json::Value::Array(
            mock.profiles.lock().expect("profiles lock").clone(),
        )),
        ("POST", "/api/profiles", _, _) => {
            let name = json_body(&body)["name"].as_str().unwrap_or("?").to_owned();
            let mut profiles = mock.profiles.lock().expect("profiles lock");
            let id = format!("prof-{}", profiles.len() + 100);
            let row = serde_json::json!({
                "id": id,
                "name": name,
                "environment": {"type": "local"},
                "locationAware": false,
                "pinnedLimit": 10,
                "sortOrder": profiles.len(),
            });
            profiles.push(row.clone());
            drop(profiles);
            mock.listings
                .lock()
                .expect("listings lock")
                .as_object_mut()
                .expect("listings object")
                .insert(
                    id,
                    serde_json::json!({"pinned": [], "regular": [], "archived": []}),
                );
            json(row)
        }
        ("PUT", path, Some(id), _) if path.starts_with("/api/profiles/") && rest.is_empty() => {
            let update_doc = json_body(&body);
            let mut profiles = mock.profiles.lock().expect("profiles lock");
            let Some(row) = profiles.iter_mut().find(|row| row["id"] == *id) else {
                return Ok(not_found());
            };
            if !*mock.hold_writes.lock().expect("hold writes lock") {
                for key in ["name", "icon", "sortOrder", "locationAware"] {
                    if let Some(value) = update_doc.get(key) {
                        row[key] = value.clone();
                    }
                }
            }
            let updated = row.clone();
            drop(profiles);
            json(updated)
        }
        ("DELETE", path, Some(id), _) if path.starts_with("/api/profiles/") && rest.is_empty() => {
            let mut profiles = mock.profiles.lock().expect("profiles lock");
            profiles.retain(|row| row["id"] != *id);
            drop(profiles);
            mock.listings
                .lock()
                .expect("listings lock")
                .as_object_mut()
                .expect("listings object")
                .remove(id);
            json(serde_json::json!({"ok": true}))
        }
        ("GET", path, Some(id), "sessions") if path.starts_with("/api/profiles/") => {
            let row = mock
                .profiles
                .lock()
                .expect("profiles lock")
                .iter()
                .find(|row| row["id"] == *id)
                .cloned();
            let Some(profile) = row else {
                return Ok(not_found());
            };
            let listings = mock.listings.lock().expect("listings lock");
            let listing = listings.get(id).cloned().unwrap_or_else(
                || serde_json::json!({"pinned": [], "regular": [], "archived": []}),
            );
            drop(listings);
            json(serde_json::json!({
                "profile": profile,
                "pinned": listing["pinned"],
                "regular": listing["regular"],
                "archived": listing["archived"],
            }))
        }
        ("POST", path, Some(id), "folders") if path.starts_with("/api/profiles/") => {
            let name = json_body(&body)["name"].as_str().unwrap_or("?").to_owned();
            let mut listings = mock.listings.lock().expect("listings lock");
            let listing = listings
                .as_object_mut()
                .expect("listings object")
                .entry(id.to_owned())
                .or_insert_with(
                    || serde_json::json!({"pinned": [], "regular": [], "archived": []}),
                );
            let pinned = listing["pinned"].as_array_mut().expect("pinned array");
            let folder_id = format!("fold-{}", pinned.len() + 100);
            let row = serde_json::json!({
                "type": "folder",
                "id": folder_id,
                "name": name,
                "sort_order": pinned.len(),
                "sessions": [],
            });
            pinned.push(row);
            let created = serde_json::json!({
                "id": folder_id,
                "profileId": id,
                "name": name,
                "sortOrder": pinned.len() - 1,
            });
            drop(listings);
            json(created)
        }
        ("PUT", path, Some(id), _) if path.starts_with("/api/folders/") => {
            let update_doc = json_body(&body);
            let mut listings = mock.listings.lock().expect("listings lock");
            let Some(folder) = find_folder(&mut listings, id) else {
                return Ok(not_found());
            };
            if let Some(name) = update_doc.get("name") {
                folder["name"] = name.clone();
            }
            if let Some(order) = update_doc.get("sortOrder") {
                folder["sort_order"] = serde_json::json!(order.as_i64().unwrap_or(0));
            }
            drop(listings);
            json(serde_json::json!({"ok": true}))
        }
        ("DELETE", path, Some(id), _) if path.starts_with("/api/folders/") => {
            let mut listings = mock.listings.lock().expect("listings lock");
            for listing in listings
                .as_object_mut()
                .expect("listings object")
                .values_mut()
            {
                let pinned = listing["pinned"].as_array_mut().expect("pinned array");
                pinned.retain(|item| !(item["type"] == "folder" && item["id"] == *id));
            }
            drop(listings);
            json(serde_json::json!({"ok": true}))
        }
        // The peers routes carry no session segment — `peers` sits where
        // the session id would, so match the literal paths.
        ("GET", "/api/peers/swarm/state", _, _) => {
            json(mock.swarm.lock().expect("swarm lock").clone())
        }
        ("POST", "/api/peers/swarm/read", _, _) => {
            json(mock.swarm_read.lock().expect("swarm read lock").clone())
        }
        ("GET", "/api/events", _, _) => swarm_events_stream(&mock),
        ("GET", _, Some(_id), "events") => {
            assert!(query.contains("ownsTurn=true"), "the driver owns its turn");
            events_stream(&mock)
        }
        ("GET", "/api/sleep", _, _) => json(mock.sleep.lock().expect("sleep lock").clone()),
        ("POST", "/api/sleep", _, _) => {
            let mut sleep = mock.sleep.lock().expect("sleep lock");
            sleep["asleep"] = serde_json::json!(true);
            sleep["origin"] = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| value["sessionId"].as_str().map(str::to_owned))
                .map_or(serde_json::Value::Null, serde_json::Value::String);
            json(sleep.clone())
        }
        ("DELETE", "/api/sleep", _, _) => {
            let mut sleep = mock.sleep.lock().expect("sleep lock");
            sleep["asleep"] = serde_json::json!(false);
            sleep["origin"] = serde_json::Value::Null;
            json(sleep.clone())
        }
        (_, path, _, _) if path == "/api/bots" || path.starts_with("/api/bots/") => {
            bot_route(&mock, &method, path, &body, &json)
        }
        (_, path, _, _) if path == "/api/tasks" || path.starts_with("/api/tasks/") => {
            task_route(&mock, &method, path, &body, &json)
        }
        ("POST", "/api/flyco/rules", _, _) => {
            let known = mock.known.lock().expect("known lock").clone();
            let body = json_body(&body);
            let parent = body["parent"].as_str().unwrap_or_default();
            if known.iter().any(|id| id == parent) {
                let model = mock
                    .models
                    .lock()
                    .expect("models lock")
                    .get(parent)
                    .cloned()
                    .unwrap_or_else(|| "flyco::mock-model".to_owned());
                let effort = mock
                    .efforts
                    .lock()
                    .expect("efforts lock")
                    .get(parent)
                    .cloned()
                    .flatten();
                let profile = mock
                    .session_profiles
                    .lock()
                    .expect("profiles lock")
                    .get(parent)
                    .cloned();
                let matched = body["model"].as_str() == Some(model.as_str())
                    && body["profile"].as_str() == profile.as_deref()
                    && body["effort"] == serde_json::json!(effort);
                let source = body["source"].as_str().unwrap_or_default();
                let start = body["start"].as_str();
                if let Some(sheet) = mock
                    .rules_sheets
                    .lock()
                    .expect("rules sheets")
                    .get_mut(source)
                    && matched
                    && (start.is_none()
                        || (start == Some(sheet["revision"].as_str().unwrap_or_default())
                            && !sheet["active"].as_bool().unwrap_or(false)))
                {
                    if start.is_some() {
                        sheet["imported"] = sheet["skills"].clone();
                        sheet["skipped"] = serde_json::json!([]);
                        sheet["started"] = serde_json::json!(true);
                        // The native revision always moves on a start.
                        let next = format!("{}-started", start.unwrap_or_default());
                        sheet["revision"] = serde_json::json!(next);
                    }
                    json(sheet.clone())
                } else {
                    not_found()
                }
            } else {
                not_found()
            }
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
    let candidate = home.join("s");
    if candidate.as_os_str().len() < 104 {
        return candidate;
    }
    let path = std::env::temp_dir().join("s");
    // macOS `/var` is the same directory as `/private/var`, 8 bytes
    // shorter — the alias lands the same socket under the limit.
    #[cfg(target_os = "macos")]
    if let Ok(relative) = path.strip_prefix("/private/var") {
        return Path::new("/var").join(relative);
    }
    path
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
            provider: flyco_core::ModelProvider::OpenAi,
            paused: tokio::sync::watch::channel(false).0,
        }),
        budget_paused: false,
        program: Some(program.to_owned()),
        socket: Some(test_socket(home)),
    }
}

/// The JSON body of the `n`th session PATCH the mock recorded.
fn patch_body(mock: &MockMay, n: usize) -> serde_json::Value {
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    serde_json::from_slice(&patches[n].body).expect("patch body")
}

/// The `Started` output's wait — the preamble every driver test shares.
async fn await_started(outputs: &mut mpsc::Receiver<SessionOutput>) {
    wait_for(outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
}

/// A started session on a freshly bound mock daemon: the mock, the
/// `Started`, and the scratch dirs (kept alive by the caller). No
/// process-global cwd moves — the socket is bound at its absolute
/// scratch path, short by construction.
async fn started(dir: &ScratchDir) -> (Arc<MockMay>, Started<MaySession>, ListenGuard) {
    started_with(dir, MockMay::new(), None).await.0
}

/// [`started`] returning the scratch's home too — a driver-level
/// checkpoint test seeds `history.db` there.
async fn started_with(
    dir: &ScratchDir,
    mock: Arc<MockMay>,
    api: Option<HttpControlApi>,
) -> ((Arc<MockMay>, Started<MaySession>, ListenGuard), PathBuf) {
    let home = dir.path().to_owned();
    std::fs::create_dir_all(home.join(".may")).expect("may dir");
    let socket = test_socket(&home);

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

/// The gap is genuinely busy: an indexed `9.5` `runtime.changed`
/// carrying a `waitingPermission` surfaces one `ApprovalRequest` on
/// the same stream — and proves no `MayHistorySynced` fires early.
async fn observe_busy_gap(mock: &MockMay, outputs: &mut mpsc::Receiver<SessionOutput>) {
    mock.push_indexed(
        "runtime.changed",
        Some("9.5"),
        &runtime_frame(
            "running",
            &serde_json::json!({
                "waitingPermission": {
                    "id": "perm-gap",
                    "mode": "script",
                    "script": "ls -l"
                }
            }),
        ),
    );
    wait_for(outputs, |output| match output {
        SessionOutput::ApprovalRequest { .. } => Some(()),
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { .. },
            ..
        } => panic!("a busy session never syncs"),
        SessionOutput::Fatal { error } => panic!("the gap killed the driver: {error}"),
        _ => None,
    })
    .await;
}

/// A full mock runtime snapshot in `state` — the fields a healthy
/// daemon always names.
fn set_runtime(mock: &MockMay, state: &str) {
    *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
        "state": state,
        "planState": "disabled",
        "executionMode": {"mode": "standard"},
        "fusionActiveAgent": null,
        "yolo": false,
        "memoryOff": false,
        "truman": null,
    });
}

/// A `runtime.changed` frame in `state` — `extra` merges waits and
/// question sets into the runtime object.
fn runtime_frame(state: &str, extra: &serde_json::Value) -> serde_json::Value {
    let mut runtime = serde_json::json!({
        "state": state,
        "executionMode": {"mode": "standard"},
    });
    if let (Some(rt), Some(x)) = (runtime.as_object_mut(), extra.as_object()) {
        for (key, value) in x {
            rt.insert(key.clone(), value.clone());
        }
    }
    serde_json::json!({"sessionId": SESSION, "runtime": runtime})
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
                "executionMode": {"mode": "standard"},
                "waitingPermission": {
                    "id": "perm-1",
                    "script": "rm -rf /tmp/x",
                    "mode": "allow",
                    "description": "clears the scratch build",
                    "agentId": "agent-9",
                    "interpreter": "bash",
                    "hiddenMetric": {"internal": true},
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
    // The wait's known fields arrive verbatim — the explanation and
    // the asking agent/interpreter a browser approval reads out —
    // while the interaction id, the foreign session id and unknown
    // fields never leave the daemon.
    let input = approval.2;
    assert_eq!(input["script"], "rm -rf /tmp/x");
    assert_eq!(input["mode"], "allow");
    assert_eq!(input["description"], "clears the scratch build");
    assert_eq!(input["agentId"], "agent-9");
    assert_eq!(input["interpreter"], "bash");
    assert!(input.get("id").is_none());
    assert!(input.get("sessionId").is_none());
    assert!(input.get("hiddenMetric").is_none());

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
            "runtime": {"state": "running", "executionMode": {"mode": "standard"}}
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

/// A `session_agent` envelope — session, turn and the tagged body May's
/// daemon publishes (`client::SessionAgentFrame`'s wire shape).
fn agent_frame(turn_id: &str, body: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "sessionId": SESSION,
        "turnId": turn_id,
        "at": "2026-01-01T00:00:00Z",
        "body": body,
    })
}

/// A queued follow-up ends with `end`/`completed` and no `done` — the
/// turn completes with the usage its `session_agent` frames reported:
/// the LATEST request's numbers (each resends the whole footprint), the
/// main agent only, and the window the daemon sent with them.
#[expect(
    clippy::too_many_lines,
    reason = "every push is one ignored-or-counted frame — the table stays readable whole"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_end_completes_queued_turn_with_latest_usage() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
    session
        .send_user_message("hello".to_owned())
        .await
        .expect("the turn posts");
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );

    let request_ended = |prompt: u64, completion: u64| {
        serde_json::json!({
            "kind": "agent",
            "event": {
                "at": "2026-01-01T00:00:00Z",
                "agent": [],
                "event": {"RequestEnded": {
                    "request": 1,
                    "usage": {"prompt_tokens": prompt, "completion_tokens": completion},
                    "outcome": "Completed",
                }},
            },
        })
    };
    // An earlier request — the latest one replaces it whole.
    mock.push("session_agent", &agent_frame("t1", &request_ended(100, 7)));
    // A subagent's forwarded report — the nonempty agent path keeps it
    // out of the main turn's accounting.
    mock.push(
        "session_agent",
        &agent_frame(
            "t1",
            &serde_json::json!({
                "kind": "agent",
                "event": {
                    "agent": ["subagent-1"],
                    "event": {"RequestEnded": {
                        "usage": {"prompt_tokens": 999, "completion_tokens": 999},
                        "outcome": "Completed",
                    }},
                },
            }),
        ),
    );
    // Bodies that are not usage — a card with a private answer in it —
    // are ignored whole, never parsed into anything.
    mock.push(
        "session_agent",
        &agent_frame(
            "t1",
            &serde_json::json!({
                "kind": "tool_card",
                "callId": "x",
                "card": {"kind": "ask_user", "answer": "a secret"},
            }),
        ),
    );
    // The window the daemon resolved.
    mock.push(
        "session_agent",
        &agent_frame(
            "t1",
            &serde_json::json!({"kind": "context_window", "tokens": 1000}),
        ),
    );
    // The latest request — 40+5 wins over 100+7.
    mock.push("session_agent", &agent_frame("t1", &request_ended(40, 5)));
    // A request that ended with no usage, and another turn's report —
    // neither may write t1's numbers.
    mock.push(
        "session_agent",
        &agent_frame(
            "t1",
            &serde_json::json!({
                "kind": "agent",
                "event": {"agent": [], "event": {"RequestEnded": {
                    "usage": null, "outcome": "Completed",
                }}},
            }),
        ),
    );
    mock.push("session_agent", &agent_frame("t9", &request_ended(500, 50)));
    // The queued turn's close — `completed`, no `done`.
    mock.push(
        "session_turn",
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t1", "outcome": "completed"}),
        ),
    );

    let (input, output, window) = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, usage },
        } if turn_id == "t1" => Some((
            usage.input_tokens,
            usage.output_tokens,
            usage
                .context
                .map(|context| (context.used_tokens, context.size_tokens)),
        )),
        _ => None,
    })
    .await;
    assert_eq!((input, output), (40, 5), "the latest request's usage");
    assert_eq!(window, Some((45, 1000)), "the daemon's own window");

    // One terminal only — a stray second `end` names a turn that is no
    // longer open and produces nothing.
    mock.push(
        "session_turn",
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t1", "outcome": "completed"}),
        ),
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut terminals = Vec::new();
    while let Ok(output) = outputs.try_recv() {
        if let SessionOutput::Event {
            event:
                HarnessEvent::TurnCompleted { turn_id, .. } | HarnessEvent::TurnFailed { turn_id, .. },
        } = &output
        {
            terminals.push(turn_id.clone());
        }
    }
    assert!(terminals.is_empty(), "no double terminal: {terminals:?}");

    session.shutdown().await.expect("shutdown");
}

/// A `completed` close with no usage reports in it completes with an
/// empty report — the previous turn's numbers never bleed across.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_end_completes_queued_turn_with_no_usage() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
    session
        .send_user_message("hello".to_owned())
        .await
        .expect("the turn posts");

    // Turn t1 with usage, then t2 — opened by its own `start` — ends
    // `completed` having reported nothing.
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t1"})),
    );
    mock.push(
        "session_agent",
        &agent_frame(
            "t1",
            &serde_json::json!({
                "kind": "agent",
                "event": {"agent": [], "event": {"RequestEnded": {
                    "usage": {"prompt_tokens": 40, "completion_tokens": 5},
                    "outcome": "Completed",
                }}},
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
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, .. },
        } if turn_id == "t1" => Some(()),
        _ => None,
    })
    .await;

    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t2"})),
    );
    mock.push(
        "session_turn",
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t2", "outcome": "completed"}),
        ),
    );
    let (input, output, window) = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, usage },
        } if turn_id == "t2" => Some((
            usage.input_tokens,
            usage.output_tokens,
            usage.context.map(|context| context.size_tokens),
        )),
        _ => None,
    })
    .await;
    assert_eq!(
        (input, output, window),
        (0, 0, None),
        "t2 inherited nothing"
    );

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
#[expect(
    clippy::too_many_lines,
    reason = "seed, read, restore and verify are one table"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_round_trips_through_the_helpers() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let may_dir = home.join(".may");
    std::fs::create_dir_all(&may_dir).expect("may dir");
    let db = may_dir.join("history.db");

    // The May schema rows the helpers read — seeded directly against
    // the pinned fixture, as the daemon's own migrations would have
    // made them. seq 5 predates the snapshot's applied_seq — the dump
    // carries it too: May needs earlier rows to rewind past the blob.
    seed_history_db(
        &db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('old-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
             INSERT INTO session_context_snapshots VALUES ('old-session', {blob}, 7, '2026-01-01T00:00:00Z', 3);\n\
             INSERT INTO session_transcript_entries VALUES ('old-session', 5, {five}, '2026-01-01T00:00:00Z');\n\
             INSERT INTO session_transcript_entries VALUES ('old-session', 8, {eight}, '2026-01-01T00:00:01Z');\n\
             INSERT INTO session_transcript_entries VALUES ('old-session', 9, {nine}, '2026-01-01T00:00:02Z');\n\
             INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('new-session', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
            blob = sql_blob("CHECKPOINT-BYTES"),
            five = sql_blob("ENTRY-FIVE"),
            eight = sql_blob("ENTRY-EIGHT"),
            nine = sql_blob("ENTRY-NINE"),
        ),
    );

    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    assert_eq!(dump.applied_seq, 7);
    assert_eq!(dump.updated_at, "2026-01-01T00:00:00Z");

    // The dump's entry lines carry EVERY seq — the ones the checkpoint
    // folded in too, so a restore can rewind past it.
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
    assert_eq!(entries, vec![5, 8, 9]);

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
                5,
                b"ENTRY-FIVE"
                    .as_slice()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .concat()
            ],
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

/// Runs `sql` against `db`, one JSON array of values per row — the
/// test fixture's own reader.
fn history_rows(db: &Path, sql: &str) -> Vec<serde_json::Value> {
    const QUERY: &str = include_str!("scripts/query_history_db.py");
    let mut query = std::process::Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(QUERY)
        .arg(db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("python3 queries");
    {
        use std::io::Write as _;
        query
            .stdin
            .take()
            .expect("stdin")
            .write_all(sql.as_bytes())
            .expect("sql feeds");
    }
    let output = query.wait_with_output().expect("the query reports");
    assert!(output.status.success());
    output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).expect("a row parses"))
        .collect()
}

/// The messages a dump carries, decoded to JSON values.
fn dump_records(dump: &[u8]) -> Vec<serde_json::Value> {
    dump.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).expect("a dump line parses"))
        .collect()
}

/// The full machine-change: a source db's snapshot, transcript rows —
/// earlier seqs included — and visible messages land in a SECOND db
/// under the new session, private and foreign rows never crossing,
/// watermarks and attachment urls remapped to the destination's own.
#[expect(
    clippy::too_many_lines,
    reason = "the seed and the assertions are one table — splitting them reads worse"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_history_survives_machine_change() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");

    seed_history_db(&db, MACHINE_CHANGE_SEED);
    // The source session sits under a profile — the destination's own
    // profile differs; the file lands under each side's own root.
    seed_history_db(
        &db,
        "UPDATE sessions SET profile_id='p-src' WHERE id='old-session';",
    );
    // The committed user row's stored file — binary bytes, stored under
    // a name (`a.txt`) that differs from its display name (`f.txt`).
    let fixture: &[u8] = b"\x00\xffbinary\x01\x02fixture";
    let files_dir = home
        .join(".may")
        .join("profiles")
        .join("p-src")
        .join("sessions")
        .join("old-session")
        .join("files");
    std::fs::create_dir_all(&files_dir).expect("files dir");
    std::fs::write(files_dir.join("a.txt"), fixture).expect("the stored file");
    // A file nothing references never crosses.
    std::fs::write(files_dir.join("unreferenced.bin"), b"stay").expect("the foreign file");

    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    let records = dump_records(&dump.jsonl);
    assert_eq!(records[0]["type"], "checkpoint");
    assert_eq!(records[0]["source_session"], "old-session");
    let seqs: Vec<i64> = records
        .iter()
        .filter(|line| line["type"] == "entry")
        .map(|line| line["seq"].as_i64().expect("seq"))
        .collect();
    assert_eq!(seqs, [3, 8, 9], "earlier and later seqs both travel");
    let messages: Vec<&serde_json::Value> = records
        .iter()
        .filter(|line| line["type"] == "message")
        .collect();
    // 2 user + assistant + call-1 start & end — call-2 (ask_user in the
    // arguments), call-3 (the card names it), call-9 (an unmatched
    // completion), the hidden row and the foreign session's stay home.
    assert_eq!(messages.len(), 5, "{messages:?}");
    let user_texts: Vec<&str> = messages
        .iter()
        .filter(|line| line["role"] == "user")
        .map(|line| line["content"].as_str().expect("text"))
        .collect();
    assert_eq!(
        user_texts,
        ["same words", "same words"],
        "equal text still travels as two rows"
    );
    let tool_ids: Vec<&str> = messages
        .iter()
        .filter(|line| line["role"] == "tool")
        .map(|line| line["tool_call_id"].as_str().expect("id"))
        .collect();
    assert_eq!(tool_ids, ["call-1", "call-1"]);
    assert_eq!(messages[0]["transcript_seq"], 8, "the watermark rides");
    assert_eq!(messages[2]["thinking"], "中文 日本語 한국어");
    assert_eq!(messages[2]["provider_id"], "prov");
    // The one referenced file crosses exactly once — the unreferenced
    // sibling never does. The assertion names leaf and digest only,
    // never the bytes.
    let files: Vec<&serde_json::Value> = records
        .iter()
        .filter(|line| line["type"] == "flyco_file")
        .collect();
    assert_eq!(files.len(), 1, "one referenced file, once");
    assert_eq!(files[0]["leaf"], "a.txt");
    assert_eq!(
        files[0]["sha256"].as_str().expect("hex").len(),
        64,
        "a real sha256, lowercase hex"
    );

    // A second machine — a different db whose own row keeps the
    // AUTOINCREMENT ids from colliding.
    let dest = dir.path().join("dest");
    let dest_db = dest.join(".may").join("history.db");
    std::fs::create_dir_all(dest_db.parent().expect("may dir")).expect("dest dir");
    seed_history_db(
        &dest_db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('new-session', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');\n\
         UPDATE sessions SET profile_id='p-dest' WHERE id='new-session';\n\
         INSERT INTO messages (session_id, role, content, timestamp)\
         VALUES ('other', 'user', 'this db already ran', '2026-01-01T00:00:00Z');",
    );
    checkpoint::restore(&dest, "new-session", &dump.jsonl, None)
        .await
        .expect("restore succeeds");
    // The file lands under the DESTINATION's own profile path — exact
    // bytes, compared as a bool so a failure prints no payload.
    let dest_file = dest
        .join(".may")
        .join("profiles")
        .join("p-dest")
        .join("sessions")
        .join("new-session")
        .join("files")
        .join("a.txt");
    let dest_bytes = std::fs::read(&dest_file).expect("the restored file exists");
    assert!(dest_bytes == fixture, "the stored bytes cross intact");
    assert!(
        !dest_file.with_file_name("unreferenced.bin").exists(),
        "an unreferenced file stays home"
    );

    let restored = history_rows(
        &dest_db,
        "SELECT role, content, attachments FROM messages WHERE session_id='new-session' ORDER BY id",
    );
    assert_eq!(restored.len(), 5, "{restored:?}");
    assert_eq!(restored[0][0], "user");
    let attachments: serde_json::Value =
        serde_json::from_str(restored[0][2].as_str().expect("attachments text"))
            .expect("attachments parse");
    assert_eq!(
        attachments,
        serde_json::json!([{"id":"att-1","name":"f.txt","type":"text","url":"/api/sessions/new-session/files/a.txt"}]),
        "the url names the destination's own files prefix"
    );
    // The session's own list row carries the restored count and the
    // last visible message's preview.
    let session_row = history_rows(
        &dest_db,
        "SELECT message_count, preview FROM sessions WHERE id='new-session'",
    );
    assert_eq!(
        session_row,
        [serde_json::json!([3, "the reply"])],
        "three visible rows, the last assistant text as preview"
    );
    // The watermark points at the NEW row's id — the source's `1` was
    // never carried.
    let watermarks = history_rows(
        &dest_db,
        "SELECT message_id, transcript_seq FROM session_prompt_watermarks WHERE session_id='new-session'",
    );
    let new_user_id = history_rows(
        &dest_db,
        "SELECT id FROM messages WHERE session_id='new-session' AND role='user' ORDER BY id LIMIT 1",
    );
    assert_eq!(watermarks.len(), 1);
    assert_eq!(watermarks[0][0], new_user_id[0][0], "remapped, not copied");
    assert_ne!(watermarks[0][0], 1, "the source's id stayed home");
    let entries = history_rows(
        &dest_db,
        "SELECT seq FROM session_transcript_entries WHERE session_id='new-session' ORDER BY seq",
    );
    assert_eq!(
        entries.iter().map(|row| row[0].clone()).collect::<Vec<_>>(),
        [
            serde_json::json!(3),
            serde_json::json!(8),
            serde_json::json!(9)
        ]
    );
}

/// A scratch home at `path` seeded with `session` — `.may/history.db`
/// plus the session row every restore expects. The file tests share it.
fn scratch_may_at(
    path: &std::path::Path,
    session: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let home = path.to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
    seed_history_db(
        &db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('{session}', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');"
        ),
    );
    (home, db)
}

/// The session's `files` directory under a scratch home.
fn files_dir(home: &std::path::Path, session: &str) -> std::path::PathBuf {
    home.join(".may")
        .join("sessions")
        .join(session)
        .join("files")
}

/// One `flyco_file` dump line the way the read helper emits it —
/// compact separators, `type` first.
fn file_line(leaf: &str, data: &[u8]) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let sha256 = format!("{:x}", sha2::Sha256::digest(data));
    checkpoint::file_record_line(
        leaf,
        &sha256,
        Some(&base64::engine::general_purpose::STANDARD.encode(data)),
    )
}

/// A `flyco_file` reference line — no `data` field.
fn file_ref_line(leaf: &str, data: &[u8]) -> String {
    use sha2::Digest as _;
    let sha256 = format!("{:x}", sha2::Sha256::digest(data));
    checkpoint::file_record_line(leaf, &sha256, None)
}

/// A dump the file tests build — a `history` header, then the records
/// given — serialized through `serde_json`, never escaped strings.
fn files_dump(attachments: Option<&serde_json::Value>, files: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    serde_json::to_writer(
        &mut out,
        &serde_json::json!({
            "type": "history", "applied_seq": -1, "updated_at": "u",
            "source_session": "src",
        }),
    )
    .expect("header serializes");
    out.push(b'\n');
    let mut message = serde_json::json!({
        "type": "message", "role": "user", "content": "x", "timestamp": "t",
    });
    if let Some(attachments) = attachments {
        message["attachments"] = serde_json::Value::String(attachments.to_string());
    }
    serde_json::to_writer(&mut out, &message).expect("message serializes");
    out.push(b'\n');
    for file in files {
        out.extend_from_slice(file.as_bytes());
    }
    out
}

/// An attachments array referencing the session's stored `leaves`.
fn stored_attachments(source: &str, leaves: &[&str]) -> serde_json::Value {
    serde_json::Value::Array(
        leaves
            .iter()
            .enumerate()
            .map(|(index, leaf)| {
                serde_json::json!({
                    "id": format!("a{index}"), "name": format!("f{index}"),
                    "type": "file",
                    "url": format!("/api/sessions/{source}/files/{leaf}"),
                })
            })
            .collect(),
    )
}

/// End to end: a real `checkpoint::read` with two stored files (one
/// zero-byte, one a raw-percent leaf, one re-referenced, one
/// unreferenced), uploaded through `FileIndex`; a second dump's files
/// all dedup; the stream's winner restores byte-exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_file_records_transfer_end_to_end() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
    seed_history_db(&db, FILES_TRANSFER_SEED);

    let files = files_dir(&home, "old-session");
    std::fs::create_dir_all(&files).expect("files dir");
    let bytes_a: &[u8] = b"the first file\x00\x01";
    std::fs::write(files.join("a.txt"), bytes_a).expect("a.txt");
    std::fs::write(files.join("100%.txt"), b"").expect("the zero-byte percent file");
    std::fs::write(files.join("unreferenced.bin"), b"stay").expect("unreferenced");

    // The first dump: two distinct leaves once each — `a.txt` is
    // referenced by two prompts but crosses once; the unreferenced
    // sibling and the inline mention never touch the filesystem.
    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    let records = dump_records(&dump.jsonl);
    let file_records: Vec<&serde_json::Value> = records
        .iter()
        .filter(|line| line["type"] == "flyco_file")
        .collect();
    assert_eq!(file_records.len(), 2, "two distinct leaves, once each");
    let leaves: Vec<&str> = file_records
        .iter()
        .map(|line| line["leaf"].as_str().expect("leaf"))
        .collect();
    assert_eq!(leaves, ["100%.txt", "a.txt"], "sorted, deterministic");

    // Driver-side upload one: prepare, frame, confirm.
    let mut index = checkpoint::FileIndex::new();
    let (compact, included) = index.prepare(&dump.jsonl).expect("prepare");
    assert_eq!(included.len(), 2, "two new digests ride");
    let stream1 = checkpoint::chunk_lines(&compact).concat();
    index.confirm(included);

    // Another machine seeds its index off the stored stream — digests
    // only, the bytes never linger.
    let mut seeded = checkpoint::FileIndex::new();
    seeded.seed(stream1.as_bytes()).expect("seed");

    // A later dump — a changed prompt, the same attachments — carries
    // references only.
    seed_history_db(
        &db,
        "INSERT INTO messages (session_id, role, content, timestamp)\
         VALUES ('old-session', 'user', 'a third prompt', '2026-01-01T00:00:03Z');\n\
         UPDATE sessions SET updated_at='2026-01-01T00:00:04Z' WHERE id='old-session';",
    );
    let dump2 = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    let (compact2, included2) = seeded.prepare(&dump2.jsonl).expect("prepare");
    assert!(included2.is_empty(), "every digest already durable");
    let records2 = dump_records(&compact2);
    let refs: Vec<&serde_json::Value> = records2
        .iter()
        .filter(|line| line["type"] == "flyco_file")
        .collect();
    assert_eq!(refs.len(), 2);
    assert!(
        refs.iter().all(|line| line["data"].is_null()),
        "a later dump carries references only"
    );
    let stream2 = checkpoint::chunk_lines(&compact2).concat();

    // The stored stream decodes to a self-contained dump — references
    // materialized — and restores both files byte-exact.
    let stream = format!("{stream1}{stream2}");
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("the stream parses")
        .expect("a snapshot decodes");
    let (dest_home, _dest_db) = scratch_may_at(&dir.path().join("dest"), "new-session");
    checkpoint::restore(&dest_home, "new-session", &decoded, None)
        .await
        .expect("restore succeeds");
    let dest_files = files_dir(&dest_home, "new-session");
    assert!(std::fs::read(dest_files.join("a.txt")).expect("a.txt") == bytes_a);
    assert!(std::fs::read(dest_files.join("100%.txt")).expect("percent") == b"");
    assert!(!dest_files.join("unreferenced.bin").exists());

    // A reference naming data no earlier line carried fails, never
    // materializes.
    let forward = format!(
        "{}{}",
        file_ref_line("a.txt", bytes_a),
        file_line("b.txt", bytes_a)
    );
    let dump3 = {
        let mut d = b"{\"type\":\"history\"}\n".to_vec();
        d.extend_from_slice(forward.as_bytes());
        d
    };
    let stream3 = checkpoint::chunk_lines(&dump3).concat();
    assert!(
        checkpoint::decode(stream3.as_bytes()).is_err(),
        "a forward reference cannot materialize"
    );
}

/// A profiled source's stored file restores under a destination that
/// sits under NO profile — each side anchors its own root.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_files_profile_to_unprofiled() {
    let dir = ScratchDir::new();
    let (home, db) = scratch_may_at(dir.path(), "old-session");
    seed_history_db(
        &db,
        "UPDATE sessions SET profile_id='p-src' WHERE id='old-session';\n\
         INSERT INTO session_context_snapshots VALUES ('old-session', X'53', 0, '2026-01-01T00:00:00Z', 3);\n\
         INSERT INTO messages (session_id, role, content, timestamp, attachments)\
         VALUES ('old-session', 'user', 'see file', '2026-01-01T00:00:00Z',\
         '[{\"id\":\"a1\",\"name\":\"f.txt\",\"type\":\"file\",\"url\":\"/api/sessions/old-session/files/a.txt\"}]');",
    );
    let fixture: &[u8] = b"profiled\x00bytes";
    let src_files = home
        .join(".may")
        .join("profiles")
        .join("p-src")
        .join("sessions")
        .join("old-session")
        .join("files");
    std::fs::create_dir_all(&src_files).expect("files dir");
    std::fs::write(src_files.join("a.txt"), fixture).expect("the stored file");

    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");

    let dest = dir.path().join("dest");
    let (dest_home, _dest_db) = scratch_may_at(&dest, "new-session");
    checkpoint::restore(&dest_home, "new-session", &dump.jsonl, None)
        .await
        .expect("restore succeeds");
    let dest_file = files_dir(&dest_home, "new-session").join("a.txt");
    assert!(std::fs::read(&dest_file).expect("the file landed") == fixture);
    assert!(
        !dest_home.join(".may").join("profiles").exists(),
        "the dump never dictates a profile"
    );
}

/// An attachments record whose items are all inline (empty `url` on a
/// `text` kind with `textContent`) references no file — no
/// `flyco_file` records, nothing installed, the record intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_inline_mentions_carry_no_file() {
    let dir = ScratchDir::new();
    let (home, db) = scratch_may_at(dir.path(), "old-session");
    seed_history_db(
        &db,
        "INSERT INTO messages (session_id, role, content, timestamp, attachments)\
         VALUES ('old-session', 'user', 'inline', '2026-01-01T00:00:00Z',\
         '[{\"id\":\"a1\",\"name\":\"note\",\"type\":\"text\",\"url\":\"\",\"textContent\":\"the mention text\"}]');",
    );
    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    let records = dump_records(&dump.jsonl);
    assert!(
        records.iter().all(|line| line["type"] != "flyco_file"),
        "an inline mention enumerates no file"
    );

    let dest = dir.path().join("dest");
    let (dest_home, dest_db) = scratch_may_at(&dest, "new-session");
    checkpoint::restore(&dest_home, "new-session", &dump.jsonl, None)
        .await
        .expect("restore succeeds");
    let rows = history_rows(
        &dest_db,
        "SELECT attachments FROM messages WHERE session_id='new-session'",
    );
    let attachments: serde_json::Value =
        serde_json::from_str(rows[0][0].as_str().expect("attachments")).expect("parse");
    assert_eq!(
        attachments[0]["textContent"], "the mention text",
        "the inline record survives verbatim"
    );
}

/// The wire dedup: a digest the stream already holds rides as a
/// reference; equal content under a second leaf sends once per dump;
/// `decode` re-materializes the winning dump's references.
#[test]
fn may_file_records_dedup_across_snapshots() {
    let bytes_a: &[u8] = b"alpha";
    let bytes_b: &[u8] = b"beta";
    let message = |n: u32| {
        let mut line = serde_json::to_string(&serde_json::json!({"type":"message","seq":n}))
            .expect("serializes");
        line.push('\n');
        line
    };

    // First upload: two leaves, same bytes — the second is a reference
    // inside this very dump.
    let dump1 = format!(
        "{}{}{}",
        message(1),
        file_line("a.txt", bytes_a),
        file_line("b.txt", bytes_a)
    );
    let mut index = checkpoint::FileIndex::new();
    let (compact, included) = index.prepare(dump1.as_bytes()).expect("prepare");
    assert_eq!(included.len(), 1, "the shared digest rides once");
    let compact_records = dump_records(&compact);
    let file_lines: Vec<&serde_json::Value> = compact_records
        .iter()
        .filter(|line| line["type"] == "flyco_file")
        .collect();
    assert_eq!(file_lines.len(), 2, "both leaves keep a record");
    assert!(file_lines[0]["data"].is_string(), "the first carries bytes");
    assert!(file_lines[1]["data"].is_null(), "the second dedups in-dump");
    let stream1 = checkpoint::chunk_lines(&compact).concat();
    index.confirm(included);

    // Second upload: a.txt rides as a reference; c/d are new bytes.
    let dump2 = format!(
        "{}{}{}{}",
        message(2),
        file_line("a.txt", bytes_a),
        file_line("c.txt", bytes_b),
        file_line("d.txt", bytes_b)
    );
    let (compact2, included2) = index.prepare(dump2.as_bytes()).expect("prepare");
    assert_eq!(included2.len(), 1, "only the new digest rides");
    let stream = format!("{}{}", stream1, checkpoint::chunk_lines(&compact2).concat());
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("the stream parses")
        .expect("a snapshot decodes");
    let decoded_records = dump_records(&decoded);
    let datas: Vec<&serde_json::Value> = decoded_records
        .iter()
        .filter(|line| line["type"] == "flyco_file")
        .map(|line| &line["data"])
        .collect();
    assert_eq!(datas.len(), 3);
    assert!(
        datas.iter().all(|data| data.is_string()),
        "every reference materializes"
    );
}

/// A torn snapshot's bytes never donate: a reference naming data only
/// a torn tail carried has nothing to resolve against — and a
/// reference that precedes its data inside one snapshot fails the
/// same way.
#[test]
fn may_file_reference_to_a_torn_snapshot_fails() {
    let full = file_line("a.txt", b"lost bytes");
    let chunk_a = checkpoint::chunk_lines(full.as_bytes());
    let torn = chunk_a[0].replacen("\"last\":true", "\"last\":false", 1);
    let dump_b = format!(
        "{}{}",
        serde_json::to_string(&serde_json::json!({"type":"message"})).expect("serializes") + "\n",
        file_ref_line("a.txt", b"lost bytes")
    );
    let stream = format!(
        "{}{}",
        torn,
        checkpoint::chunk_lines(dump_b.as_bytes()).concat()
    );
    assert!(
        checkpoint::decode(stream.as_bytes()).is_err(),
        "a reference to torn bytes cannot materialize"
    );

    // A reference with no data anywhere fails the same way.
    let dump_c = file_ref_line("a.txt", b"never seen");
    let stream = checkpoint::chunk_lines(dump_c.as_bytes()).concat();
    assert!(
        checkpoint::decode(stream.as_bytes()).is_err(),
        "a reference with no data anywhere fails"
    );
}

/// A restore whose dump references files refuses honestly when the
/// records are missing, corrupt or off-digest — and writes no rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_corrupt_file_records_roll_back() {
    let dir = ScratchDir::new();
    let (home, db) = scratch_may_at(dir.path(), "new-session");
    let attachments = stored_attachments("src", &["a.txt"]);
    let sha_of = |data: &[u8]| {
        use sha2::Digest as _;
        format!("{:x}", sha2::Sha256::digest(data))
    };
    let attempt = |files: Vec<String>| {
        let dump = files_dump(Some(&attachments), &files);
        let home = home.clone();
        async move {
            checkpoint::restore(&home, "new-session", &dump, None)
                .await
                .is_err()
        }
    };

    // A data-less reference — the wire dedup's record on a dump that
    // never carried the bytes — is a missing file.
    assert!(
        attempt(vec![checkpoint::file_record_line(
            "a.txt",
            &sha_of(b"x"),
            None
        )])
        .await,
        "a data-less reference refuses"
    );
    // Corrupt base64.
    assert!(
        attempt(vec![checkpoint::file_record_line(
            "a.txt",
            &sha_of(b"x"),
            Some("!!!")
        )])
        .await,
        "corrupt base64 refuses"
    );
    // A digest that does not match the bytes.
    assert!(
        attempt(vec![checkpoint::file_record_line(
            "a.txt",
            &sha_of(b"other"),
            Some(&base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                b"x"
            ))
        )])
        .await,
        "a mismatched digest refuses"
    );
    // A traversal leaf.
    assert!(
        attempt(vec![file_line("../evil", b"x")]).await,
        "a traversal leaf refuses"
    );
    // Nothing landed — no rows, no files.
    let rows = history_rows(
        &db,
        "SELECT id FROM messages WHERE session_id='new-session'",
    );
    assert!(rows.is_empty(), "a refused restore writes nothing");
    assert!(
        !files_dir(&home, "new-session").join("a.txt").exists(),
        "no file was installed"
    );
}

/// A leaf already present at the destination refuses — sorted order
/// installs `a.txt` first, `b.txt` collides: the rollback unlinks only
/// the file THIS attempt created; the preexisting leaf and the
/// database are untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_a_file_collision_rolls_back() {
    let dir = ScratchDir::new();
    let (home, db) = scratch_may_at(dir.path(), "new-session");
    let files = files_dir(&home, "new-session");
    std::fs::create_dir_all(&files).expect("files dir");
    std::fs::write(files.join("b.txt"), b"mine").expect("the preexisting file");

    let attachments = stored_attachments("src", &["a.txt", "b.txt"]);
    let dump = files_dump(
        Some(&attachments),
        &[file_line("a.txt", b"new-a"), file_line("b.txt", b"new-b")],
    );
    assert!(
        checkpoint::restore(&home, "new-session", &dump, None)
            .await
            .is_err(),
        "a colliding leaf refuses"
    );
    // `a.txt` — installed this attempt — is unlinked; `b.txt` stands.
    assert!(!files.join("a.txt").exists(), "only own files unlink");
    assert!(std::fs::read(files.join("b.txt")).expect("preexisting") == b"mine");
    let rows = history_rows(
        &db,
        "SELECT id FROM messages WHERE session_id='new-session'",
    );
    assert!(rows.is_empty(), "the database rolled back too");
}

/// Unsafe stored names refuse on BOTH gates — the restore helper's
/// leaf check and `turns::check_upload_url` — and never write a row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_file_unsafe_names_never_restore() {
    let dir = ScratchDir::new();
    let (home, db) = scratch_may_at(dir.path(), "new-session");

    // A url that is not the source session's own is never rewritten or
    // followed.
    let foreign = stored_attachments("foreign-session", &["a.txt"]);
    let dump = files_dump(Some(&foreign), &[file_line("a.txt", b"x")]);
    assert!(
        checkpoint::restore(&home, "new-session", &dump, None)
            .await
            .is_err(),
        "a foreign url refuses"
    );
    // Encoded traversal, separators, NUL and the double-encoded
    // percent — the leaf is used raw, so only the encodings bite.
    for leaf in ["%2E%2e", "x%2fy", "x%5Cy", "a%00", "x%252f"] {
        let attachments = stored_attachments("src", &[leaf]);
        let dump = files_dump(Some(&attachments), &[file_line(leaf, b"x")]);
        assert!(
            checkpoint::restore(&home, "new-session", &dump, None)
                .await
                .is_err(),
            "encoded leaf {leaf:?} refuses"
        );
        let url = format!("/api/sessions/src/files/{leaf}");
        assert!(
            turns::check_upload_url("src", &url, "f.txt", "a1").is_err(),
            "the upload gate refuses {leaf:?} too"
        );
    }
    // `100%.txt` — a raw percent — is a legitimate stored name on both.
    assert!(
        turns::check_upload_url("src", "/api/sessions/src/files/100%.txt", "f.txt", "a1").is_ok(),
        "a raw percent is a real name"
    );
    let allowed = files_dump(
        Some(&stored_attachments("src", &["100%.txt"])),
        &[file_line("100%.txt", b"legal")],
    );
    checkpoint::restore(&home, "new-session", &allowed, None)
        .await
        .expect("a raw-percent leaf restores");
    assert!(
        std::fs::read(files_dir(&home, "new-session").join("100%.txt")).expect("landed")
            == b"legal"
    );
    // The refused attempts left nothing behind.
    assert_eq!(
        history_rows(
            &db,
            "SELECT id FROM messages WHERE session_id='new-session'"
        )
        .len(),
        1,
        "only the legal restore wrote rows"
    );
}

/// A symlink anywhere under `.may` — a component or the leaf itself —
/// is refused, never followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_files_symlinks_are_refused() {
    let dir = ScratchDir::new();
    let (home, _db) = scratch_may_at(dir.path(), "old-session");
    seed_history_db(
        &home.join(".may").join("history.db"),
        "INSERT INTO messages (session_id, role, content, timestamp, attachments)\
         VALUES ('old-session', 'user', 'x', '2026-01-01T00:00:00Z',\
         '[{\"id\":\"a1\",\"name\":\"f\",\"type\":\"file\",\"url\":\"/api/sessions/old-session/files/a.txt\"}]');",
    );
    let files = files_dir(&home, "old-session");
    std::fs::create_dir_all(&files).expect("files dir");
    // A symlinked leaf — read refuses to follow it out. The target is
    // another scratch file, never a system path.
    let target = dir.path().join("outside.txt");
    std::fs::write(&target, b"outside").expect("target");
    std::os::unix::fs::symlink(&target, files.join("a.txt")).expect("link");
    assert!(
        checkpoint::read(&home, "old-session", None).await.is_err(),
        "a symlinked leaf refuses"
    );
    std::fs::remove_file(files.join("a.txt")).expect("cleanup");
    std::fs::write(files.join("a.txt"), b"real").expect("real file");
    // A multiply-linked source is never read.
    std::fs::hard_link(files.join("a.txt"), files.join("b.txt")).expect("hardlink");
    assert!(
        checkpoint::read(&home, "old-session", None).await.is_err(),
        "a multiply-linked leaf refuses"
    );
    std::fs::remove_file(files.join("b.txt")).expect("cleanup");
    // A symlinked path component — `sessions` itself is a link.
    let sessions_dir = home.join(".may").join("sessions");
    let real = home.join(".may").join("sessions-real");
    std::fs::rename(&sessions_dir, &real).expect("move");
    std::os::unix::fs::symlink(&real, &sessions_dir).expect("link dir");
    assert!(
        checkpoint::read(&home, "old-session", None).await.is_err(),
        "a symlinked component refuses"
    );
    // And the `.may` root itself — the dir_fd anchor refuses it too.
    std::fs::remove_file(&sessions_dir).expect("unlink");
    let may_dir = home.join(".may");
    let may_real = home.join("may-real");
    std::fs::rename(&may_dir, &may_real).expect("move");
    std::os::unix::fs::symlink(&may_real, &may_dir).expect("link root");
    assert!(
        checkpoint::read(&home, "old-session", None).await.is_err(),
        "a symlinked .may root refuses"
    );
}

/// A rewound session's new dump — a `history` header carrying no
/// attachments — wins over an earlier snapshot whose file records it
/// drops: the stream decodes to the newer, file-less dump and restoring
/// it installs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_a_rewound_snapshot_carries_no_old_files() {
    let dir = ScratchDir::new();
    let (home, db) = scratch_may_at(dir.path(), "new-session");
    // The earlier complete snapshot carried a file; the newer snapshot
    // is a rewind — no attachments, no file records.
    let older = files_dump(
        Some(&stored_attachments("src", &["a.txt"])),
        &[file_line("a.txt", b"old bytes")],
    );
    let rewound = files_dump(None, &[]);
    let stream = format!(
        "{}{}",
        checkpoint::chunk_lines(&older).concat(),
        checkpoint::chunk_lines(&rewound).concat()
    );
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("the stream parses")
        .expect("the newer snapshot wins");
    checkpoint::restore(&home, "new-session", &decoded, None)
        .await
        .expect("the rewound snapshot restores");
    assert!(
        !files_dir(&home, "new-session").join("a.txt").exists(),
        "a rewound snapshot installs nothing"
    );
    let rows = history_rows(
        &db,
        "SELECT content FROM messages WHERE session_id='new-session'",
    );
    assert_eq!(rows.len(), 1, "the newer dump's own rows landed");
}

const FILES_TRANSFER_SEED: &str = include_str!("testdata/files_transfer_seed.sql");

/// A session rewound past its snapshot dumps a `history` header with
/// `applied_seq: -1`; its stream record wins over an earlier full
/// snapshot, and restoring it leaves no old context behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_empty_rewind_replaces_old_context() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");

    // The known session — a sessions row, no snapshot, no rows left.
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('old-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    );
    let rewound = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a known session dumps its history header");
    assert_eq!(rewound.applied_seq, -1);
    let records = dump_records(&rewound.jsonl);
    assert_eq!(records.len(), 1, "one header, nothing else: {records:?}");
    assert_eq!(records[0]["type"], "history");

    // The earlier upload still sits in the stream — the history header
    // is the newer, winning snapshot.
    let fuller = format!(
        "{{\"type\":\"checkpoint\",\"checkpoint_blob\":\"{}\",\"applied_seq\":7,\"updated_at\":\"t\",\"format_version\":3,\"source_session\":\"old-session\"}}\n\
         {{\"type\":\"entry\",\"seq\":8,\"message_blob\":\"{}\",\"committed_at\":\"t\"}}\n",
        base64::engine::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"OLDER-BLOB".as_slice()
        ),
        base64::engine::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"OLDER-ENTRY".as_slice()
        ),
    );
    let stream = format!(
        "{}{}",
        checkpoint::chunk_lines(fuller.as_bytes()).concat(),
        checkpoint::chunk_lines(&rewound.jsonl).concat()
    );
    let decoded = checkpoint::decode(stream.as_bytes())
        .expect("the stream parses")
        .expect("the rewind header is the latest complete snapshot");
    assert_eq!(decoded, rewound.jsonl);

    // Restoring the rewind into a fresh machine writes nothing old.
    let dest = dir.path().join("dest");
    let dest_db = dest.join(".may").join("history.db");
    std::fs::create_dir_all(dest_db.parent().expect("may dir")).expect("dest dir");
    seed_history_db(
        &dest_db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('new-session', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
    );
    checkpoint::restore(&dest, "new-session", &decoded, None)
        .await
        .expect("restore succeeds");
    assert!(
        history_rows(
            &dest_db,
            "SELECT 1 FROM session_context_snapshots WHERE session_id='new-session'",
        )
        .is_empty(),
        "no snapshot row for a history dump"
    );
    assert!(
        history_rows(
            &dest_db,
            "SELECT 1 FROM messages WHERE session_id='new-session'",
        )
        .is_empty(),
        "no message rows for a history dump"
    );
    assert_eq!(
        history_rows(
            &dest_db,
            "SELECT 1 FROM session_transcript_entries WHERE session_id='new-session'",
        )
        .len(),
        0
    );

    // A session the db never heard of dumps nothing.
    assert!(
        checkpoint::read(&home, "ghost-session", None)
            .await
            .expect("read succeeds")
            .is_none(),
        "an unknown id has no dump"
    );
}

/// A torn dump rolls the whole restore back; a repeat import into an
/// already-restored destination refuses without touching its rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_corrupt_history_rolls_back() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('new-session', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
    );

    let blob = base64::engine::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"BLOB".as_slice(),
    );
    let header = serde_json::json!({
        "type": "checkpoint",
        "checkpoint_blob": blob,
        "applied_seq": 7,
        "updated_at": "t",
        "format_version": 3,
        "source_session": "old-session",
    })
    .to_string();
    // A torn row mid-dump — the entry's blob is not base64.
    let torn = format!(
        "{header}\n{}\n",
        serde_json::json!({
            "type": "entry",
            "seq": 8,
            "message_blob": "!!!not-base64",
            "committed_at": "t",
        })
    );
    assert!(
        checkpoint::restore(&home, "new-session", torn.as_bytes(), None)
            .await
            .is_err(),
        "a torn row fails the restore"
    );
    // Nothing half-landed.
    assert!(
        history_rows(
            &db,
            "SELECT 1 FROM session_context_snapshots WHERE session_id='new-session'",
        )
        .is_empty(),
        "the torn restore rolled back"
    );

    // A record the dump never speaks.
    let bad = format!(
        "{header}\n{}\n",
        serde_json::json!({"type": "message", "role": "system", "content": "x"})
    );
    assert!(
        checkpoint::restore(&home, "new-session", bad.as_bytes(), None)
            .await
            .is_err(),
        "a hidden role refuses"
    );
    // Two headers.
    let dup = format!("{header}\n{header}\n");
    assert!(
        checkpoint::restore(&home, "new-session", dup.as_bytes(), None)
            .await
            .is_err(),
        "a second header refuses"
    );

    // A clean dump lands; the SAME dump a second time refuses rather
    // than clobber — and the destination's rows stay the first ones.
    let good = format!(
        "{header}\n{}\n{}\n",
        serde_json::json!({
            "type": "entry",
            "seq": 8,
            "message_blob": blob,
            "committed_at": "t",
        }),
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": "hello",
            "timestamp": "t",
        }),
    );
    checkpoint::restore(&home, "new-session", good.as_bytes(), None)
        .await
        .expect("the clean dump restores");
    assert!(
        checkpoint::restore(&home, "new-session", good.as_bytes(), None)
            .await
            .is_err(),
        "a second import refuses"
    );
    let rows = history_rows(
        &db,
        "SELECT content FROM messages WHERE session_id='new-session'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "hello", "the first import's rows survived");
}

/// A dump captured before `source_session` existed restores untouched —
/// the id is needed only when an attachment url must be rewritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_checkpoint_a_legacy_header_without_source_restores() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('new-session', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
    );

    let dump = format!(
        "{}\n{}\n",
        serde_json::json!({
            "type": "checkpoint",
            "checkpoint_blob": base64::engine::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                b"LEGACY-BLOB".as_slice()
            ),
            "applied_seq": 7,
            "updated_at": "t",
            "format_version": 3,
        }),
        serde_json::json!({
            "type": "entry",
            "seq": 8,
            "message_blob": base64::engine::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                b"LEGACY-ENTRY".as_slice()
            ),
            "committed_at": "t",
        }),
    );
    checkpoint::restore(&home, "new-session", dump.as_bytes(), None)
        .await
        .expect("a legacy dump restores");
    assert_eq!(
        history_rows(
            &db,
            "SELECT applied_seq FROM session_context_snapshots WHERE session_id='new-session'",
        ),
        [serde_json::json!([7])]
    );
    // But a dump carrying attachments with no source to rewrite from
    // refuses outright.
    let attached = format!(
        "{dump}{}\n",
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": "with file",
            "timestamp": "t",
            "attachments": "[{\"name\":\"f.txt\",\"url\":\"/api/sessions/old-session/files/a.txt\"}]",
        }),
    );
    let other = dir.path().join("other");
    let other_db = other.join(".may").join("history.db");
    std::fs::create_dir_all(other_db.parent().expect("may dir")).expect("other dir");
    seed_history_db(
        &other_db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('new-session', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
    );
    assert!(
        checkpoint::restore(&other, "new-session", attached.as_bytes(), None)
            .await
            .is_err(),
        "attachments without a source refuse"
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
                "executionMode": {"mode": "standard"},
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

/// A runtime's question sets surface as `MayQuestionsChanged` — count
/// only, blocking first — and a typed user message is always a turn,
/// never a swallowed answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_questions_surface_and_never_eat_chat() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    await_started(&mut outputs).await;

    // The waits live on the runtime snapshot — `questions` re-reads it;
    // the frame below is the surface's own change notice.
    *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
        "state": "running",
        "executionMode": {"mode": "standard"},
        "waitingAskUser": {
            "id": "ask-1",
            "questions": [
                {"section": "scope", "question": "which file?", "option": ["a.rs", "b.rs"], "multiSelect": false},
                {"section": "vault", "question": "the token?", "option": [], "multiSelect": false,
                 "secret": {"name": "TOKEN", "scope": "session"}}
            ]
        },
        "openQuestions": [
            {"id": "open-1", "questions": [
                {"section": "", "question": "yes?", "option": ["yes", "no"], "multiSelect": false}
            ]}
        ]
    });
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {
                "state": "running",
                "executionMode": {"mode": "standard"},
                "waitingAskUser": {
                    "id": "ask-1",
                    "questions": [
                        {"section": "scope", "question": "which file?", "option": ["a.rs", "b.rs"], "multiSelect": false},
                        {"section": "vault", "question": "the token?", "option": [], "multiSelect": false,
                         "secret": {"name": "TOKEN", "scope": "session"}}
                    ]
                },
                "openQuestions": [
                    {"id": "open-1", "questions": [
                        {"section": "", "question": "yes?", "option": ["yes", "no"], "multiSelect": false}
                    ]}
                ]
            }
        }),
    );

    // One event names the whole surface — two sets pending, question
    // texts never crossing the stream.
    let pending = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayQuestionsChanged { pending },
        } => Some(*pending),
        _ => None,
    })
    .await;
    assert_eq!(pending, 2);

    // `questions` lists both — blocking first — and the secret arrives
    // as name+scope, its value's shape never invented.
    let actions = session.may_actions().expect("a May session offers actions");
    let reply = actions
        .perform(&MayAction::Questions)
        .await
        .expect("the questions list answers");
    let MayReply::Questions { requests } = reply else {
        panic!("questions answers Questions: {reply:?}");
    };
    assert_eq!(requests.len(), 2);
    assert!(requests[0].blocking);
    assert_eq!(requests[0].questions.len(), 2);
    let secret = requests[0].questions[1]
        .secret
        .as_ref()
        .expect("a typed secret request");
    assert_eq!(secret.name, "TOKEN");
    assert_eq!(secret.scope, MaySecretScope::Session);
    assert!(!requests[1].blocking);
    // The ids are opaque — the native wait id never leaks.
    assert_ne!(requests[0].request, "ask-1");
    assert_eq!(requests[0].request.len(), 64);

    // Resolving them all emits `0` — a cleared surface is news too.
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": SESSION,
            "runtime": {"state": "running", "executionMode": {"mode": "standard"}}
        }),
    );
    let pending = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayQuestionsChanged { pending },
        } => Some(*pending),
        _ => None,
    })
    .await;
    assert_eq!(pending, 0);

    // A user message with nothing pending is a turn — questions never
    // eat chat.
    session
        .send_user_message("real prompt".to_owned())
        .await
        .expect("the message posts a turn");
    let turns = mock.requests_to("POST", "/api/sessions/mock-session-1/turns");
    assert_eq!(turns.len(), 1);
    assert!(mock.requests_to("POST", "/api/interactions/").is_empty());

    session.shutdown().await.expect("shutdown");
}

/// `AnswerQuestions` validates against the live wait — stale requests,
/// wrong counts, unknown options, secret selections and non-secret
/// declines are all refused before the wire, and a real answer posts
/// the exact `askUser` body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(clippy::too_many_lines)]
async fn may_questions_answers_validate_before_the_wire() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");

    // The wait lives in the runtime snapshot — the action re-reads it.
    *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
        "state": "running",
        "executionMode": {"mode": "standard"},
        "waitingAskUser": {
            "id": "ask-1",
            "questions": [
                {"section": "scope", "question": "which file?", "option": ["a.rs", "b.rs"], "multiSelect": false},
                {"section": "", "question": "the token?", "option": [], "multiSelect": false,
                 "secret": {"name": "TOKEN", "scope": "global"}}
            ]
        }
    });
    let MayReply::Questions { requests } = actions
        .perform(&MayAction::Questions)
        .await
        .expect("the questions list answers")
    else {
        panic!("questions answers Questions");
    };
    assert_eq!(requests.len(), 1);
    let request = requests[0].request.clone();

    // A stale or guessed request is refused — the wire is never built.
    let stale = actions
        .perform(&MayAction::AnswerQuestions {
            request: "ask-1".to_owned(),
            answers: vec![MayAnswer::Declined],
        })
        .await
        .expect_err("the native id is not the request");
    assert!(matches!(stale, MayError::Protocol(_)));
    assert!(mock.requests_to("POST", "/api/interactions/").is_empty());

    // The wrong count is refused.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![MayAnswer::Selected {
                values: vec!["a.rs".to_owned()],
            }],
        })
        .await
        .expect_err("one answer is not the set");

    // An unknown option is refused.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![
                MayAnswer::Selected {
                    values: vec!["c.rs".to_owned()],
                },
                MayAnswer::Declined,
            ],
        })
        .await
        .expect_err("the question offers no c.rs");

    // Several picks on a single-select question are refused.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![
                MayAnswer::Selected {
                    values: vec!["a.rs".to_owned(), "b.rs".to_owned()],
                },
                MayAnswer::Declined,
            ],
        })
        .await
        .expect_err("one option, not several");

    // A selected answer on a secret is refused.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![
                MayAnswer::Selected {
                    values: vec!["a.rs".to_owned()],
                },
                MayAnswer::Selected {
                    values: vec!["v".to_owned()],
                },
            ],
        })
        .await
        .expect_err("a secret takes no option");

    // A decline on a non-secret question is refused.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![
                MayAnswer::Declined,
                MayAnswer::Custom {
                    text: "sk-live".to_owned(),
                },
            ],
        })
        .await
        .expect_err("a non-secret question is answered, not declined");

    // An empty custom is refused.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![
                MayAnswer::Custom {
                    text: "   ".to_owned(),
                },
                MayAnswer::Declined,
            ],
        })
        .await
        .expect_err("blank is not an answer");

    assert!(mock.requests_to("POST", "/api/interactions/").is_empty());

    // The real answer posts the exact native shape — sections from the
    // wait, a supplied secret as `custom`, and the reply carries
    // nothing of the answers.
    let reply = actions
        .perform(&MayAction::AnswerQuestions {
            request: request.clone(),
            answers: vec![
                MayAnswer::Selected {
                    values: vec!["a.rs".to_owned()],
                },
                MayAnswer::Custom {
                    text: "sk-live".to_owned(),
                },
            ],
        })
        .await
        .expect("a valid answer posts");
    assert!(matches!(reply, MayReply::Answered));

    let posted = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].path, "/api/interactions/ask-1");
    let body: serde_json::Value = serde_json::from_slice(&posted[0].body).expect("answer body");
    assert_eq!(body["kind"], "askUser");
    assert_eq!(
        body["answers"],
        serde_json::json!([
            {"section": "scope", "answer": {"kind": "selected", "values": ["a.rs"]}},
            {"section": "", "answer": {"kind": "custom", "text": "sk-live"}}
        ])
    );

    // A declining answer posts declines — allowed on the secret alone.
    let reply = actions
        .perform(&MayAction::AnswerQuestions {
            request,
            answers: vec![
                MayAnswer::Selected {
                    values: vec!["b.rs".to_owned()],
                },
                MayAnswer::Declined,
            ],
        })
        .await
        .expect("the secret decline posts");
    assert!(matches!(reply, MayReply::Answered));

    session.shutdown().await.expect("shutdown");
}

/// A request minted under this open is stale under a re-open — the
/// identity is bound to the open, like a work target's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_questions_requests_bind_to_the_open() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
        "state": "running",
        "executionMode": {"mode": "standard"},
        "openQuestions": [
            {"id": "open-1", "questions": [
                {"section": "go", "question": "proceed?", "option": ["yes", "no"], "multiSelect": false}
            ]}
        ]
    });
    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Questions { requests } = actions
        .perform(&MayAction::Questions)
        .await
        .expect("the questions list answers")
    else {
        panic!("questions answers Questions");
    };
    assert_eq!(requests.len(), 1);
    // A request lists, and answering the open one works — the open's own
    // identity resolves against the live snapshot.
    actions
        .perform(&MayAction::AnswerQuestions {
            request: requests[0].request.clone(),
            answers: vec![MayAnswer::Selected {
                values: vec!["yes".to_owned()],
            }],
        })
        .await
        .expect("the listed request answers");
    let posted = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(posted[0].path, "/api/interactions/open-1");

    session.shutdown().await.expect("shutdown");
}

/// Two handles — the TUI's and the browser's — read one request; a
/// withdrawal fails both their answers without a POST, and only a
/// fresh listing's answer to the replacement posts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_questions_outlive_only_a_fresh_request() {
    async fn questions(h: &MayActions) -> Vec<flyco_core::may::MayQuestionSet> {
        let MayReply::Questions { requests } = h
            .perform(&MayAction::Questions)
            .await
            .expect("the questions list answers")
        else {
            panic!("questions answers Questions");
        };
        requests
    }
    async fn answer(h: &MayActions, request: String, value: String) -> Result<MayReply, MayError> {
        h.perform(&MayAction::AnswerQuestions {
            request,
            answers: vec![MayAnswer::Selected {
                values: vec![value],
            }],
        })
        .await
    }

    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    // The pinned repo-trust question is the wait's content.
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("testdata/repo_trust.json")).expect("the fixture");
    let question = &fixture["requests"][0]["questions"][0];
    let option = |i: usize| {
        question["options"][i]
            .as_str()
            .expect("an option")
            .to_owned()
    };
    let set_wait = |id: Option<&str>| {
        *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
            "state": "running",
            "executionMode": {"mode": "standard"},
            "waitingAskUser": id.map(|id| serde_json::json!({
                "id": id,
                "questions": [{
                    "section": question["section"],
                    "question": question["question"],
                    "option": question["options"],
                    "multiSelect": question["multi_select"],
                }]
            })),
        });
    };

    // Two handles — one per viewer — read the same request identity.
    set_wait(Some("ask-1"));
    let tui = session.may_actions().expect("a May session offers actions");
    let browser = session.may_actions().expect("a May session offers actions");
    let stale_request = questions(&tui).await[0].request.clone();
    assert_eq!(stale_request, questions(&browser).await[0].request);

    // May withdraws the wait — every request minted before is dead.
    set_wait(None);
    for handle in [&tui, &browser] {
        answer(handle, stale_request.clone(), option(0))
            .await
            .expect_err("a withdrawn request never answers");
    }
    assert!(
        mock.requests_to("POST", "/api/interactions/").is_empty(),
        "no stale answer reached the wire"
    );

    // The same question returns under a fresh interaction — both
    // handles mint the same new identity for it.
    set_wait(Some("ask-2"));
    let fresh_tui = questions(&tui).await[0].request.clone();
    let fresh_browser = questions(&browser).await[0].request.clone();
    assert_eq!(fresh_tui, fresh_browser);
    assert_ne!(fresh_tui, stale_request, "a new wait mints a new request");

    assert!(matches!(
        answer(&browser, fresh_browser, option(1)).await,
        Ok(MayReply::Answered)
    ));
    let posted = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].path, "/api/interactions/ask-2");
    let body: serde_json::Value = serde_json::from_slice(&posted[0].body).expect("answer body");
    assert_eq!(
        body["answers"],
        serde_json::json!([{
            "section": "repo-trust",
            "answer": {"kind": "selected", "values": [question["options"][1]]},
        }])
    );

    // The set resolves — the other handle's fresh request is stale too.
    set_wait(None);
    answer(&tui, fresh_tui, option(2))
        .await
        .expect_err("a resolved request never answers");
    assert_eq!(mock.requests_to("POST", "/api/interactions/").len(), 1);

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
                "executionMode": {"mode": "standard"},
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

/// A recorded session still on a stale model is patched back to the
/// account's selection — the authoritative model — rather than stranded
/// or silently continued on the old billing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_recorded_model_mismatch_is_reconciled() {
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
    let started = harness
        .start(request)
        .await
        .expect("a stale model reconciles");
    // The reconcile is a session PATCH carrying the selected model.
    let patches = mock.requests_to("PATCH", "/api/sessions/other-model-session");
    assert!(
        patches
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("\"model\":\"flyco::mock-model\"")),
        "expected a model PATCH, got {patches:?}"
    );
    started.session.shutdown().await.expect("shutdown");
}

/// A recorded session whose model is not the selected one is a protocol
/// failure only when the reconcile itself is refused.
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
    mock.conflict("patch");
    let harness = MayHarness::new(config, mount, None, None);
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: Some("other-model-session".to_owned()),
        additional_directories: Vec::new(),
    };
    let error = harness
        .start(request)
        .await
        .expect_err("a refused reconcile fails the resume");
    assert!(
        error.to_string().contains("refused") || error.to_string().contains("409"),
        "{error}"
    );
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
    control_fake_with_handoff(batches, body, None)
}

/// The fake, plus what `GET …/handoff/transcript` answers: `Some` is
/// the uploaded body, `None` a 404.
fn control_fake_with_handoff(batches: u64, body: Bytes, handoff: Option<Bytes>) -> ControlFake {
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
                let handoff = handoff.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let requests = requests.clone();
                        let body = body.clone();
                        let handoff = handoff.clone();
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
                            let handoff_path = parts.uri.path().ends_with("/handoff/transcript");
                            let handoff = handoff.clone();
                            let response = if parts.method == "GET" && !handoff_path {
                                Response::builder()
                                    .header("x-flyco-transcript-batches", batches.to_string())
                                    .body(
                                        http_body_util::Full::new(body.clone())
                                            .map_err(|never: Infallible| match never {})
                                            .boxed_unsync(),
                                    )
                                    .expect("get response")
                            } else if parts.method == "GET" {
                                handoff.map_or_else(
                                    || {
                                        Response::builder()
                                            .status(404)
                                            .body(
                                                http_body_util::Full::new(Bytes::new())
                                                    .map_err(|never: Infallible| match never {})
                                                    .boxed_unsync(),
                                            )
                                            .expect("not found")
                                    },
                                    |bytes| {
                                        Response::new(
                                            http_body_util::Full::new(bytes)
                                                .map_err(|never: Infallible| match never {})
                                                .boxed_unsync(),
                                        )
                                    },
                                )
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

/// May's `history.db` schema at the pinned rev (09276ebb) — the six
/// tables the checkpoint helpers read and write.
const MAY_SCHEMA: &str = include_str!("testdata/may_schema.sql");

/// The source db's rows for the machine-change test — a snapshot,
/// transcript rows on both sides of its `applied_seq`, visible and
/// private messages, watermarks, cards, foreign and hidden sentinels.
const MACHINE_CHANGE_SEED: &str = include_str!("testdata/machine_change_seed.sql");

/// The fixture's seeder — `executescript` over stdin, test-only.
const SEED_HISTORY_DB: &str = include_str!("scripts/seed_history_db.py");

/// Creates `db` with the pinned May schema, then runs `statements` —
/// the test's seed SQL — inside the same `executescript`.
fn seed_history_db(db: &Path, statements: &str) {
    let mut seed = std::process::Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(SEED_HISTORY_DB)
        .arg(db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("python3 seeds");
    {
        use std::io::Write as _;
        let mut stdin = seed.stdin.take().expect("stdin piped");
        stdin
            .write_all(MAY_SCHEMA.as_bytes())
            .expect("schema feeds");
        stdin.write_all(b"\n").expect("newline");
        stdin.write_all(statements.as_bytes()).expect("seed feeds");
    }
    let output = seed.wait_with_output().expect("the seeder reports");
    assert!(
        output.status.success(),
        "the seeder failed: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// A `history.db` carrying `session`'s row and one message so
/// `MAX(messages.id)` sits at `head` — the state the History view's
/// revision and the latest-page check read.
fn seed_session_db(db: &Path, session: &str, head: i64) {
    seed_history_db(
        db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('{session}', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
             INSERT INTO messages (id, session_id, role, content, timestamp)\
             VALUES ({head}, '{session}', 'user', 'x', '2026-01-01T00:00:00Z');"
        ),
    );
}

/// A blob literal for a seed statement — `X'hex'`, SQLite's own form.
fn sql_blob(text: &str) -> String {
    format!(
        "X'{}'",
        text.as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .concat()
    )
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
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('mock-session-1', NULL, 0, 0, 0, 't0', 't0');\n\
             INSERT INTO session_context_snapshots VALUES ('mock-session-1', {blob}, -1, 't0', 3);",
            blob = sql_blob("BLOB"),
        ),
    );

    // The stream already carries 3 batches from the previous host.
    let control = control_fake(3, Bytes::from_static(b""));
    let api = HttpControlApi::new(
        control.url.clone(),
        flyco_core::id::SessionId::generate(),
        "test-token".to_owned(),
    );

    let ((mock, started, _listener), _home) = started_with(&dir, MockMay::new(), Some(api)).await;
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
            // The Fusion role rollup rides the same report.
            assert_eq!(report.roles.len(), 1, "roles: {report:?}");
            let role = &report.roles[0];
            assert_eq!(role.role, "sidekick");
            assert_eq!(role.requests, 2);
            assert_eq!(role.models[0].model, "mock-sidekick");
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

/// The mode verbs speak `PATCH /api/sessions/{id}` with exactly the
/// field each one owns — camelCase, `truman`/`reasoningEffort` explicit
/// nulls, `memoryOff` one-way — and read the effective runtime back
/// into a `MayReply::Modes`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_mode_actions_patch_and_read_back() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session
        .may_actions()
        .expect("a May session offers its actions");

    // Modes — the runtime GET readback alone.
    let reply = actions
        .perform(&MayAction::Modes)
        .await
        .expect("modes answer");
    match &reply {
        MayReply::Modes { state } => {
            assert_eq!(state.plan, flyco_core::may::MayPlan::Disabled);
            assert_eq!(state.execution, flyco_core::may::MayExecution::Standard);
            assert!(!state.yolo && !state.memory_off && state.truman.is_none());
        }
        other => panic!("modes answered {other:?}"),
    }

    // Fusion — the sidekick model is flyco-qualified on the wire.
    let reply = actions
        .perform(&MayAction::SetExecution {
            execution: flyco_core::may::MayExecution::Fusion {
                sidekick_model: "flyco::gpt-5.6-luna".to_owned(),
            },
        })
        .await
        .expect("fusion answers");
    let body = patch_body(&mock, 0);
    assert_eq!(
        body,
        serde_json::json!({"executionMode": {"mode": "fusion", "sidekickModel": "flyco::gpt-5.6-luna"}})
    );
    assert!(
        matches!(&reply, MayReply::Modes { state } if state.execution
            == flyco_core::may::MayExecution::Fusion { sidekick_model: "flyco::gpt-5.6-luna".to_owned() }),
        "the readback reports fusion: {reply:?}"
    );

    // Truman off — an explicit null, not an absent field.
    let reply = actions
        .perform(&MayAction::SetTruman { truman: None })
        .await
        .expect("truman off answers");
    let body = patch_body(&mock, 1);
    assert_eq!(body, serde_json::json!({"truman": null}));
    assert!(matches!(&reply, MayReply::Modes { .. }));

    // Truman on — premise, qualified model, effort.
    let _ = actions
        .perform(&MayAction::SetTruman {
            truman: Some(flyco_core::may::MayTruman {
                prompt: "play the sceptic".to_owned(),
                model: "flyco::gpt-5.6-luna".to_owned(),
                effort: Some("high".to_owned()),
            }),
        })
        .await
        .expect("truman answers");
    let body = patch_body(&mock, 2);
    assert_eq!(
        body,
        serde_json::json!({"truman": {"prompt": "play the sceptic", "model": "flyco::gpt-5.6-luna", "effort": "high"}})
    );

    // Memory — one way only; nothing sends `memoryOff: false`.
    let _ = actions
        .perform(&MayAction::DisableMemory)
        .await
        .expect("memory off answers");
    let body = patch_body(&mock, 3);
    assert_eq!(body, serde_json::json!({"memoryOff": true}));

    // Yolo on — flyco owns unattended approvals: refused before the
    // wire, no PATCH ever left for it.
    let reply = actions
        .perform(&MayAction::SetYolo { enabled: true })
        .await
        .expect("the refusal is a reply, not an error");
    assert!(
        matches!(&reply, MayReply::Refused { message } if message.contains("flyco")),
        "enabling unattended approvals is refused: {reply:?}"
    );
    assert_eq!(
        mock.requests_to("PATCH", "/api/sessions/mock-session-1")
            .len(),
        4,
        "the refusal never reached the socket"
    );

    // Yolo off — disabling is plain state, it does patch.
    let _ = actions
        .perform(&MayAction::SetYolo { enabled: false })
        .await
        .expect("yolo off answers");
    let body = patch_body(&mock, 4);
    assert_eq!(body, serde_json::json!({"yolo": false}));

    // Plan — its own field.
    let _ = actions
        .perform(&MayAction::SetPlan {
            plan: flyco_core::may::MayPlan::Approved,
        })
        .await
        .expect("plan answers");
    let body = patch_body(&mock, 5);
    assert_eq!(body, serde_json::json!({"planState": "approved"}));

    session.shutdown().await.expect("shutdown");
}

/// A Fusion sidekick named a model outside the bound account's catalog
/// is refused before the PATCH ever leaves the driver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_fusion_sidekick_must_come_from_the_catalog() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let actions = session
        .may_actions()
        .expect("a May session offers its actions");
    let error = actions
        .perform(&MayAction::SetExecution {
            execution: flyco_core::may::MayExecution::Fusion {
                sidekick_model: "flyco::foreign-model".to_owned(),
            },
        })
        .await
        .expect_err("a foreign sidekick is refused");
    assert!(error.to_string().contains("foreign-model"), "{error}");
    assert!(
        mock.requests_to("PATCH", "/api/sessions/mock-session-1")
            .is_empty(),
        "no PATCH left the driver"
    );
    session.shutdown().await.expect("shutdown");
}

/// A `runtime.changed` frame's modes land as `HarnessEvent::MayModes` —
/// and the identical snapshot a second time emits nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_runtime_changes_reach_clients_as_may_modes() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // The initial GET snapshot already yields the first modes event.
    let state = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayModes { state },
        } => Some(state.clone()),
        _ => None,
    })
    .await;
    assert_eq!(state.execution, flyco_core::may::MayExecution::Standard);

    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": "mock-session-1",
            "runtime": {
                "state": "running",
                "executionMode": {"mode": "fusion", "sidekickModel": "flyco::mock-sidekick"},
                "fusionActiveAgent": "sidekick",
                "yolo": true,
            }
        }),
    );
    let state = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayModes { state },
        } if state.fusion_active_agent.as_deref() == Some("sidekick") => Some(state.clone()),
        _ => None,
    })
    .await;
    assert_eq!(
        state.execution,
        flyco_core::may::MayExecution::Fusion {
            sidekick_model: "flyco::mock-sidekick".to_owned()
        }
    );
    assert!(state.yolo);

    // The identical snapshot again — no event.
    mock.push(
        "runtime.changed",
        &serde_json::json!({
            "sessionId": "mock-session-1",
            "runtime": {
                "state": "running",
                "executionMode": {"mode": "fusion", "sidekickModel": "flyco::mock-sidekick"},
                "fusionActiveAgent": "sidekick",
                "yolo": true,
            }
        }),
    );
    mock.push(
        "session_turn",
        &turn_frame("start", &serde_json::json!({"turnId": "t-end"})),
    );
    // The turn-start lands after the dedup'd second snapshot; nothing
    // MayModes may arrive between the two.
    let mut extra = 0usize;
    loop {
        match wait_for(&mut outputs, |output| Some(output.clone())).await {
            SessionOutput::Event {
                event: HarnessEvent::MayModes { .. },
            } => extra += 1,
            SessionOutput::Event {
                event: HarnessEvent::TurnStarted { .. },
            } => break,
            _ => {}
        }
    }
    assert_eq!(extra, 0, "an unchanged snapshot emits nothing");

    session.shutdown().await.expect("shutdown");
}

/// `set_model` is a session `PATCH` carrying the qualified id and the
/// effort — an explicit `null` clears a stale override — and the patched
/// session the call answered is the readback: a daemon that kept the old
/// values is a protocol failure, not a slow apply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_set_model_patches_and_verifies_the_session_it_answered() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    session
        .set_model(flyco_core::ModelChoice {
            model: "gpt-5.6-luna".to_owned(),
            effort: Some("max".to_owned()),
        })
        .await
        .expect("the catalog's own model applies");
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    let body: serde_json::Value =
        serde_json::from_slice(&patches.last().expect("a patch").body).expect("patch body");
    assert_eq!(
        body,
        serde_json::json!({"model": "flyco::gpt-5.6-luna", "reasoningEffort": "max"})
    );

    // The same pick with no effort is an explicit `null` — a stale
    // override does not survive a selection that named none.
    session
        .set_model(flyco_core::ModelChoice {
            model: "gpt-5.6-luna".to_owned(),
            effort: None,
        })
        .await
        .expect("a cleared effort applies");
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    let body: serde_json::Value =
        serde_json::from_slice(&patches.last().expect("a patch").body).expect("patch body");
    assert_eq!(
        body,
        serde_json::json!({"model": "flyco::gpt-5.6-luna", "reasoningEffort": null})
    );

    // The PATCH's own answer kept the old model — the session is broken,
    // the caller is told.
    *mock.freeze_model.lock().expect("freeze lock") = true;
    let error = session
        .set_model(flyco_core::ModelChoice {
            model: "gpt-5.6-terra".to_owned(),
            effort: None,
        })
        .await
        .expect_err("a session that kept its model is not success");
    assert!(matches!(error, MayError::Protocol(_)), "{error}");

    session.shutdown().await.expect("shutdown");
}

/// A session May left under unattended approvals is normalized at open:
/// the flag is cleared through the session PATCH — verified by the
/// answer — before the session is offered. Enabling it again is the
/// refusal `set_yolo` already carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_open_clears_unattended_approvals() {
    let dir = ScratchDir::new();
    let mock = MockMay::new();
    {
        let mut runtime = mock.runtime.lock().expect("runtime lock");
        runtime["yolo"] = serde_json::json!(true);
    }
    let (mock, started, _listener) = started_with(&dir, mock, None).await.0;
    let session = started.session;
    let mut outputs = started.outputs;
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    let cleared = patches.iter().any(|r| {
        serde_json::from_slice::<serde_json::Value>(&r.body)
            .is_ok_and(|body| body == serde_json::json!({"yolo": false}))
    });
    assert!(cleared, "open cleared the flag: {patches:?}");

    session.shutdown().await.expect("shutdown");
}

/// The checkpoint's `flyco_modes` record round-trips the modes a session
/// ended on, and the restore PATCH it becomes never replays a recorded
/// `yolo` — plan, execution, Truman and memory all survive, unattended
/// approvals do not, because flyco owns that boundary.
#[test]
fn may_modes_checkpoint_round_trip_drops_yolo_but_keeps_the_rest() {
    let modes = MayModes {
        plan: flyco_core::may::MayPlan::Approved,
        execution: MayExecution::Fusion {
            sidekick_model: "flyco::gpt-5.6-luna".to_owned(),
        },
        truman: Some(flyco_core::may::MayTruman {
            prompt: "play the sceptic".to_owned(),
            model: "flyco::gpt-5.6-terra".to_owned(),
            effort: Some("high".to_owned()),
        }),
        memory_off: true,
        yolo: true,
        fusion_active_agent: Some("sidekick".to_owned()),
    };
    let mut dump = b"{\"kind\":\"session\",\"id\":\"s-1\"}\n".to_vec();
    checkpoint::append_modes(&mut dump, &modes);

    let restored = checkpoint::modes_record(&dump)
        .expect("a well-formed record parses")
        .expect("the record is there");
    assert_eq!(restored, modes, "the modes round-trip exactly");

    // The restore PATCH is what the session PATCH endpoint would carry:
    // every mode but yolo.
    let patch = client::SessionPatch::of_modes(&restored);
    let body = serde_json::to_value(&patch).expect("the patch serializes");
    assert_eq!(
        body,
        serde_json::json!({
            "planState": "approved",
            "executionMode": {"mode": "fusion", "sidekickModel": "flyco::gpt-5.6-luna"},
            "truman": {"prompt": "play the sceptic", "model": "flyco::gpt-5.6-terra", "effort": "high"},
            "memoryOff": true,
            "yolo": false,
        }),
        "a recorded yolo is coerced off, never replayed on"
    );
}

/// A `flyco_modes` line that does not parse is a corrupt record — an
/// error the restore reports, never a quiet skip that would drop the
/// session's modes.
#[test]
fn may_modes_checkpoint_corrupt_record_is_an_error() {
    let dump = b"{\"type\":\"flyco_modes\",\"modes\":{\"plan\":\"bogus\"}}\n";
    assert!(
        checkpoint::modes_record(dump).is_err(),
        "a corrupt record surfaces"
    );
}

/// A modes record that survived with a companion outside the bound
/// catalog fails the restore check before the PATCH is ever sent.
#[test]
fn may_modes_checkpoint_rejects_companions_outside_the_catalog() {
    let models = [ModelOption {
        id: "gpt-5.6-luna".to_owned(),
        label: "Luna".to_owned(),
        description: String::new(),
        is_default: true,
        efforts: vec!["high".to_owned()],
        default_effort: None,
    }];
    let foreign = |execution: MayExecution, truman: Option<flyco_core::may::MayTruman>| MayModes {
        plan: flyco_core::may::MayPlan::Disabled,
        execution,
        truman,
        memory_off: false,
        yolo: false,
        fusion_active_agent: None,
    };

    // A Fusion sidekick the account does not run.
    assert!(
        check_modes_companions(
            &models,
            &foreign(
                MayExecution::Fusion {
                    sidekick_model: "flyco::grok-4.7".to_owned(),
                },
                None
            ),
        )
        .is_err()
    );
    // A Truman effort its model does not take.
    assert!(
        check_modes_companions(
            &models,
            &foreign(
                MayExecution::Standard,
                Some(flyco_core::may::MayTruman {
                    prompt: "x".to_owned(),
                    model: "flyco::gpt-5.6-luna".to_owned(),
                    effort: Some("bogus".to_owned()),
                }),
            ),
        )
        .is_err()
    );
    // An empty premise — disabling is `truman: null`, not a blank.
    assert!(
        check_modes_companions(
            &models,
            &foreign(
                MayExecution::Standard,
                Some(flyco_core::may::MayTruman {
                    prompt: "  ".to_owned(),
                    model: "flyco::gpt-5.6-luna".to_owned(),
                    effort: None,
                }),
            ),
        )
        .is_err()
    );
    // And a record that checks out passes.
    check_modes_companions(
        &models,
        &foreign(
            MayExecution::Fusion {
                sidekick_model: "flyco::gpt-5.6-luna".to_owned(),
            },
            Some(flyco_core::may::MayTruman {
                prompt: "x".to_owned(),
                model: "flyco::gpt-5.6-luna".to_owned(),
                effort: Some("high".to_owned()),
            }),
        ),
    )
    .expect("catalog companions pass");
}

/// A blank Truman premise never reaches the wire — the daemon's own
/// check rejects it before `PATCH`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_blank_truman_is_refused_before_the_wire() {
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

    let error = actions
        .perform(&MayAction::SetTruman {
            truman: Some(flyco_core::may::MayTruman {
                prompt: "   ".to_owned(),
                model: "flyco::gpt-5.6-luna".to_owned(),
                effort: None,
            }),
        })
        .await
        .expect_err("a blank premise is not a Truman");
    assert!(matches!(error, MayError::Protocol(_)), "{error}");
    assert!(
        mock.requests_to("PATCH", "/api/sessions/mock-session-1")
            .is_empty(),
        "nothing was sent"
    );

    session.shutdown().await.expect("shutdown");
}

// ── issue 458: the work surface ──

/// A running job's wire row — the fields the surface binds into its
/// identity: pid, execution key, script, interpreter, mode.
fn wire_job(pid: u32, script: &str) -> serde_json::Value {
    serde_json::json!({
        "pid": pid,
        "executionKey": "exec-1",
        "script": script,
        "interpreter": "bash",
        "mode": "default",
        "elapsedMs": 1_200,
        "status": {"state": "running"},
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "one scenario across list, read, stop and cancel"
)]
#[tokio::test]
async fn may_work_actions_list_read_stop_and_cancel() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    *mock.background.lock().expect("background lock") = serde_json::json!({
        "jobs": [wire_job(223, "pytest -x"), wire_job(301, "sleep 60")],
        "subagents": [{
            "runId": 41, "agent": "reviewer", "prompt": "check the diff",
            "elapsedMs": 5_000, "promptTokens": 900, "completionTokens": 120,
            "requests": 3,
        }],
        "pipelines": [{
            "pid": 512, "launchId": 9, "script": "a | b | c",
            "jobStatus": {"state": "running"}, "elapsedMs": 800,
            "activeStep": 1, "expiresAt": null,
            "stages": [
                {"step": 0, "command": "a", "status": {"state": "exited", "code": 0},
                 "ownDurationMs": 100, "retained": true, "uiBytes": 5, "totalLines": 1},
                {"step": 1, "command": "b", "status": {"state": "running"},
                 "ownDurationMs": null, "retained": false, "uiBytes": 0, "totalLines": 0},
            ],
        }],
        "resuming": false,
    });

    let actions = session.may_actions().expect("a May session offers actions");

    // The list — jobs, runs and pipelines, each with a bound target.
    let reply = actions
        .perform(&MayAction::Background)
        .await
        .expect("background answers");
    let MayReply::Background { work } = &reply else {
        panic!("background answered: {reply:?}");
    };
    assert_eq!(work.jobs.len(), 2);
    assert_eq!(work.jobs[0].script, "pytest -x");
    assert_eq!(work.jobs[0].target.pid, 223);
    assert_eq!(work.subagents.len(), 1);
    assert_eq!(work.subagents[0].target.run_id, "41");
    assert_eq!(work.pipelines.len(), 1);
    assert_eq!(work.pipelines[0].launch_id, "9");
    assert_eq!(work.pipelines[0].stages.len(), 2);
    let job = work.jobs[0].clone();
    let run = work.subagents[0].clone();

    // A job read — the output delta rides the wire base64 and echoes the
    // target back.
    let reply = actions
        .perform(&MayAction::ReadOutput {
            target: flyco_core::may::MayOutputTarget::Job {
                target: job.target.clone(),
            },
            cursor: 0,
        })
        .await
        .expect("the output reads");
    let MayReply::Output {
        cursor,
        bytes,
        status,
        stage_status,
        ..
    } = &reply
    else {
        panic!("the read answered: {reply:?}");
    };
    assert_eq!(*cursor, 5);
    assert_eq!(bytes, "aGVsbG8=");
    assert!(matches!(status, flyco_core::may::MayJobStatus::Running));
    assert!(stage_status.is_none());
    let reads = mock.requests_to("GET", "/api/sessions/mock-session-1/jobs/read");
    assert_eq!(reads.len(), 1, "one read: {reads:?}");
    assert!(reads[0].path.contains("pid=223"));
    assert!(reads[0].path.contains("cursor=0"));

    // A stage read — launchId and step ride the query.
    let reply = actions
        .perform(&MayAction::ReadOutput {
            target: flyco_core::may::MayOutputTarget::Stage {
                pid: 512,
                launch_id: "9".to_owned(),
                step: 0,
                instance: work.pipelines[0].instance.clone(),
            },
            cursor: 0,
        })
        .await
        .expect("the stage reads");
    let MayReply::Output { stage_status, .. } = &reply else {
        panic!("the stage read answered: {reply:?}");
    };
    assert!(matches!(
        stage_status,
        Some(flyco_core::may::MayStageStatus::Exited { exit_code: 0 })
    ));
    let reads = mock.requests_to("GET", "/api/sessions/mock-session-1/jobs/read");
    assert_eq!(reads.len(), 2);
    assert!(reads[1].path.contains("launchId=9"), "{}", reads[1].path);
    assert!(reads[1].path.contains("step=0"), "{}", reads[1].path);

    // Kill — the validated pid only.
    let reply = actions
        .perform(&MayAction::KillJob {
            target: job.target.clone(),
        })
        .await
        .expect("the job stops");
    assert_eq!(reply, MayReply::Stopped);
    let kills = mock.requests_to("POST", "/api/sessions/mock-session-1/jobs/223/kill");
    assert_eq!(kills.len(), 1);

    // Cancel — the run id only.
    let reply = actions
        .perform(&MayAction::CancelSubagent {
            target: run.target.clone(),
        })
        .await
        .expect("the run cancels");
    assert_eq!(reply, MayReply::Stopped);
    let cancels = mock.requests_to("DELETE", "/api/sessions/mock-session-1/subagents/41");
    assert_eq!(cancels.len(), 1);
}

#[tokio::test]
async fn may_work_stale_ambiguous_and_false_targets_are_refused() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    *mock.background.lock().expect("background lock") = serde_json::json!({
        "jobs": [wire_job(223, "pytest -x")],
        "subagents": [],
        "pipelines": [],
        "resuming": false,
    });
    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Background { work } = actions
        .perform(&MayAction::Background)
        .await
        .expect("background answers")
    else {
        panic!("background answered");
    };
    let target = work.jobs[0].target.clone();

    // The job changed since the listing — the stale identity refuses
    // before any kill URL is built.
    *mock.background.lock().expect("background lock") = serde_json::json!({
        "jobs": [wire_job(223, "different-script")],
        "subagents": [],
        "pipelines": [],
        "resuming": false,
    });
    let error = actions
        .perform(&MayAction::KillJob {
            target: target.clone(),
        })
        .await
        .expect_err("a stale target refuses");
    assert!(
        matches!(error, MayError::Protocol(_)),
        "the refusal: {error:?}"
    );
    assert!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/jobs/223/kill")
            .is_empty(),
        "no kill was attempted"
    );

    // A non-running job cannot be stopped — refused before the POST.
    let mut done = wire_job(223, "different-script");
    done["status"] = serde_json::json!({"state": "completed", "exit_code": 0});
    *mock.background.lock().expect("background lock") = serde_json::json!({
        "jobs": [done],
        "subagents": [],
        "pipelines": [],
        "resuming": false,
    });
    // Re-list under the new row — its fresh identity still cannot stop.
    let MayReply::Background { work } = actions
        .perform(&MayAction::Background)
        .await
        .expect("background answers")
    else {
        panic!("background answered");
    };
    let error = actions
        .perform(&MayAction::KillJob {
            target: work.jobs[0].target.clone(),
        })
        .await
        .expect_err("a completed job refuses a stop");
    assert!(matches!(error, MayError::Protocol(_)));
    assert!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/jobs/223/kill")
            .is_empty()
    );

    // A running job whose kill the daemon declines — `ok: false` is a
    // refusal, never a reported stop.
    *mock.kill_ok.lock().expect("kill lock") = false;
    *mock.background.lock().expect("background lock") = serde_json::json!({
        "jobs": [wire_job(223, "different-script")],
        "subagents": [],
        "pipelines": [],
        "resuming": false,
    });
    let MayReply::Background { work } = actions
        .perform(&MayAction::Background)
        .await
        .expect("background answers")
    else {
        panic!("background answered");
    };
    let error = actions
        .perform(&MayAction::KillJob {
            target: work.jobs[0].target.clone(),
        })
        .await
        .expect_err("a declined kill refuses");
    assert!(matches!(error, MayError::Protocol(_)));

    // A snapshot naming another session refuses everything it carries.
    *mock.background_session.lock().expect("session lock") = Some("mock-session-9".to_owned());
    let error = actions
        .perform(&MayAction::Background)
        .await
        .expect_err("a foreign snapshot refuses");
    assert!(matches!(error, MayError::Protocol(_)));
}

#[tokio::test]
async fn may_output_delta_must_move_the_cursor_or_stay_empty() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    *mock.background.lock().expect("background lock") = serde_json::json!({
        "jobs": [wire_job(223, "pytest -x")],
        "subagents": [],
        "pipelines": [],
        "resuming": false,
    });
    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Background { work } = actions
        .perform(&MayAction::Background)
        .await
        .expect("background answers")
    else {
        panic!("background answered");
    };
    let target = flyco_core::may::MayOutputTarget::Job {
        target: work.jobs[0].target.clone(),
    };

    // A delta that carries bytes but does not advance the cursor is a
    // loop vector — refused, never handed back.
    *mock.delta.lock().expect("delta lock") = serde_json::json!({
        "cursor": 5,
        "bytes": "aGVsbG8=",
        "status": {"state": "running"},
    });
    let error = actions
        .perform(&MayAction::ReadOutput {
            target: target.clone(),
            cursor: 5,
        })
        .await
        .expect_err("a stationary delta refuses");
    assert!(matches!(error, MayError::Protocol(_)), "{error:?}");

    // A delta moving backwards refuses the same way.
    let error = actions
        .perform(&MayAction::ReadOutput {
            target: target.clone(),
            cursor: 99,
        })
        .await
        .expect_err("a backwards delta refuses");
    assert!(matches!(error, MayError::Protocol(_)), "{error:?}");

    // An empty stationary delta is a legit "nothing new" — allowed.
    *mock.delta.lock().expect("delta lock") = serde_json::json!({
        "cursor": 5,
        "bytes": "",
        "status": {"state": "running"},
    });
    let reply = actions
        .perform(&MayAction::ReadOutput { target, cursor: 5 })
        .await
        .expect("an empty delta answers");
    assert!(matches!(reply, MayReply::Output { cursor: 5, .. }));
}

#[tokio::test]
async fn may_tasks_read_and_save_verify_the_revision_and_plan() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");

    // The read — content, plan and the revision a save must name.
    let reply = actions
        .perform(&MayAction::Tasks)
        .await
        .expect("tasks answer");
    let MayReply::Tasks {
        revision,
        content,
        plan,
    } = &reply
    else {
        panic!("tasks answered: {reply:?}");
    };
    assert_eq!(content, "- [ ] write the tests\n");
    assert_eq!(*plan, flyco_core::may::MayPlan::Disabled);
    let revision = revision.clone();

    // A stale revision refuses before any PUT — the concurrent edit is
    // never clobbered.
    let error = actions
        .perform(&MayAction::SaveTasks {
            revision: "somebody-elses".to_owned(),
            content: "- [x] clobbered".to_owned(),
        })
        .await
        .expect_err("a stale revision refuses");
    assert!(matches!(error, MayError::Protocol(_)));
    assert!(
        mock.requests_to("PUT", "/api/sessions/mock-session-1/tasks")
            .is_empty(),
        "the stale save never wrote"
    );

    // A plan change between read and save rides the PUT — the plan
    // state is read inside the gate, never cached.
    mock.tasks.lock().expect("tasks lock").1 = "approved".to_owned();
    let reply = actions
        .perform(&MayAction::SaveTasks {
            revision: revision.clone(),
            content: "- [x] write the tests\n- [ ] ship\n".to_owned(),
        })
        .await
        .expect("the save lands");
    let puts = mock.requests_to("PUT", "/api/sessions/mock-session-1/tasks");
    assert_eq!(puts.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&puts[0].body).expect("put body");
    assert_eq!(
        body,
        serde_json::json!({
            "content": "- [x] write the tests\n- [ ] ship\n",
            "planState": "approved",
        })
    );
    let MayReply::Tasks {
        revision: new_revision,
        content,
        plan,
    } = &reply
    else {
        panic!("the save echoed: {reply:?}");
    };
    assert_eq!(content, "- [x] write the tests\n- [ ] ship\n");
    assert_eq!(*plan, flyco_core::may::MayPlan::Approved);
    assert_ne!(new_revision, &revision, "a save re-revisions");

    // The plan PATCH shares the gate — SetPlan lands only its own field.
    let reply = actions
        .perform(&MayAction::SetPlan {
            plan: flyco_core::may::MayPlan::Draft,
        })
        .await
        .expect("the plan sets");
    assert!(matches!(reply, MayReply::Modes { .. }));
}

#[tokio::test]
async fn may_repositories_verify_the_session_and_strip_credentials() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");

    *mock.issues.lock().expect("issues lock") = serde_json::json!({
        "issues": [
            {"number": 458, "title": "the work surface", "closed": false},
            {"number": 100, "title": null, "closed": true},
        ],
    });
    *mock.prs.lock().expect("prs lock") = serde_json::json!([
        {
            "id": 4,
            "number": 77,
            "repoKey": "lexoliu/flyco",
            "title": "the patch",
            "state": "open",
            "backend": "github",
            "requireReview": true,
            "orphaned": false,
            "headSha": "0123456789abcdef0123456789abcdef01234567",
            "baseSha": "abcdef0123456789abcdef0123456789abcdef01",
            "updatedAt": "2026-03-01T02:00:00Z",
            "checks": {"pending": 1, "passed": 2, "failed": 0, "items": []},
            "events": [
                {"kind": "opened", "actor": "flyco", "detail": "", "createdAt": "2026-03-01T00:00:00Z"},
                {"kind": "check_failed", "actor": "ci", "detail": "", "createdAt": "2026-03-01T01:00:00Z"},
            ],
        },
        {
            "id": 5,
            "number": 78,
            "repoKey": "user:token@evil.example.com/steal",
            "title": "the leak",
            "state": "open",
            "backend": "github",
            "requireReview": false,
            "orphaned": false,
            "headSha": null,
            "baseSha": "abcdef0123456789abcdef0123456789abcdef01",
            "updatedAt": "2026-03-01T02:00:00Z",
            "checks": null,
            "events": [],
        },
    ]);
    *mock.clones.lock().expect("clones lock") = serde_json::json!([
        {
            "path": "/work/flyco",
            "source": "https://user:secret-token@example.com/r.git?sig=x#frag",
            "local": false,
        },
        {"path": "/work/local", "source": "git@example.com:org/repo.git", "local": true},
    ]);

    let reply = actions
        .perform(&MayAction::Repositories)
        .await
        .expect("repositories answer");
    let MayReply::Repositories {
        issues,
        prs,
        clones,
    } = &reply
    else {
        panic!("repositories answered: {reply:?}");
    };
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].number, 458);
    assert_eq!(issues[0].title.as_deref(), Some("the work surface"));
    assert!(!issues[0].closed);
    assert_eq!(prs.len(), 2);
    assert_eq!(prs[0].checks.as_ref().expect("checks").passed, 2);
    // The credential-shaped key withheld its string, not the row.
    assert_eq!(prs[1].repo, "");
    assert_eq!(
        prs[0].transition.as_ref().expect("transition").kind,
        "check_failed"
    );
    assert_eq!(clones.len(), 2);
    // Credentials, query and fragment are stripped — never carried.
    assert_eq!(clones[0].source, "https://example.com/r.git");
    assert_eq!(clones[1].source, "git@example.com:org/repo.git");
    // A credential-shaped repo key is withheld; the slug stays.
    assert_eq!(prs[0].repo, "lexoliu/flyco");

    // A issues frame naming another session refuses the whole read.
    *mock.background_session.lock().expect("session lock") = Some("mock-session-9".to_owned());
    let error = actions
        .perform(&MayAction::Repositories)
        .await
        .expect_err("a foreign issues frame refuses");
    assert!(matches!(error, MayError::Protocol(_)));
}

/// The review handle rides the row it was read under — a merge posts
/// the verified row to the session's own daemon and echoes the
/// outcome.
#[tokio::test]
async fn may_pr_review_posts_the_verified_row() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let own = started.session.daemon_session_id().to_owned();
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");
    seed_reviewable_prs(&mock);
    *mock.clones.lock().expect("clones lock") = serde_json::json!([]);

    let MayReply::Repositories { prs, .. } = actions
        .perform(&MayAction::Repositories)
        .await
        .expect("repositories answer")
    else {
        panic!("repositories answered");
    };
    let review = prs[0]
        .review
        .as_ref()
        .expect("a reviewable row offers a handle");
    assert_eq!(
        review.head.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    // The credential-shaped row earns no handle.
    assert!(prs[1].review.is_none());

    let reply = actions
        .perform(&MayAction::ReviewPr {
            identity: review.identity.clone(),
            decision: flyco_core::may::MayPrDecision::Merge,
        })
        .await
        .expect("the review answered");
    let MayReply::PrReviewed {
        identity,
        decision,
        outcome,
    } = reply
    else {
        panic!("the review answered a result: {reply:?}");
    };
    assert_eq!(identity, review.identity);
    assert_eq!(decision, flyco_core::may::MayPrDecision::Merge);
    assert_eq!(outcome, flyco_core::may::MayPrOutcome::Merged);

    let bodies = mock
        .pr_review_bodies
        .lock()
        .expect("pr review bodies")
        .clone();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body["sessionId"], serde_json::json!(own));
    assert_eq!(body["id"], 4);
    assert_eq!(body["repoKey"], "lexoliu/flyco");
    assert_eq!(body["decision"], "merge");
    assert_eq!(body["headSha"], "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(body["state"], "open");

    // A close on the same headed row carries the head too — the pinned
    // side revalidates every pinned field under either decision. The
    // mock's fixed `merged` echo is no ack a close may take — an
    // incompatible outcome refuses rather than lands.
    let reply = actions
        .perform(&MayAction::ReviewPr {
            identity: review.identity.clone(),
            decision: flyco_core::may::MayPrDecision::Close,
        })
        .await;
    assert!(matches!(reply, Err(MayError::Protocol(_))));
    let bodies = mock
        .pr_review_bodies
        .lock()
        .expect("pr review bodies")
        .clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["decision"], "close");
    assert_eq!(
        bodies[1]["headSha"], "0123456789abcdef0123456789abcdef01234567",
        "a close carries the pinned head"
    );
}

/// A stale or foreign identity resolves nothing — no call ever leaves.
#[tokio::test]
async fn may_pr_review_refuses_a_stale_identity() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");
    seed_reviewable_prs(&mock);

    let error = actions
        .perform(&MayAction::ReviewPr {
            identity: "a forged handle".to_owned(),
            decision: flyco_core::may::MayPrDecision::Merge,
        })
        .await
        .expect_err("a stale identity never resolves");
    assert!(matches!(error, MayError::Protocol(_)));
    assert!(
        mock.pr_review_bodies
            .lock()
            .expect("pr review bodies")
            .is_empty(),
        "no call left the session"
    );
}

/// A row moved under the handle — renamed, re-stated or re-owned —
/// refuses before the post.
#[tokio::test]
async fn may_pr_review_refuses_a_moved_row() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");
    seed_reviewable_prs(&mock);

    let MayReply::Repositories { prs, .. } = actions
        .perform(&MayAction::Repositories)
        .await
        .expect("repositories answer")
    else {
        panic!("repositories answered");
    };
    let identity = prs[0].review.as_ref().expect("a handle").identity.clone();

    // The row merged under the client — the same identity mints nothing.
    let mut moved = mock.prs.lock().expect("prs lock").clone();
    moved[0]["state"] = serde_json::json!("merged");
    *mock.prs.lock().expect("prs lock") = moved;
    let error = actions
        .perform(&MayAction::ReviewPr {
            identity: identity.clone(),
            decision: flyco_core::may::MayPrDecision::Merge,
        })
        .await
        .expect_err("a moved row never resolves");
    assert!(matches!(error, MayError::Protocol(_)));
    assert!(
        mock.pr_review_bodies
            .lock()
            .expect("pr review bodies")
            .is_empty()
    );

    // A head-less row still closes — never merges.
    let mut headless = mock.prs.lock().expect("prs lock").clone();
    headless[0]["state"] = serde_json::json!("open");
    headless[0]["headSha"] = serde_json::Value::Null;
    *mock.prs.lock().expect("prs lock") = headless;
    let MayReply::Repositories { prs, .. } = actions
        .perform(&MayAction::Repositories)
        .await
        .expect("repositories answer")
    else {
        panic!("repositories answered");
    };
    let review = prs[0].review.as_ref().expect("close-only still offers");
    assert!(review.head.is_none());
    let error = actions
        .perform(&MayAction::ReviewPr {
            identity: review.identity.clone(),
            decision: flyco_core::may::MayPrDecision::Merge,
        })
        .await
        .expect_err("no head, no merge");
    assert!(matches!(error, MayError::Protocol(_)));
    assert!(
        mock.pr_review_bodies
            .lock()
            .expect("pr review bodies")
            .is_empty()
    );
}

/// Two rows sharing one id is an ambiguity, never a target — the call
/// refuses without a POST even though the identity resolves one row.
#[tokio::test]
async fn may_pr_review_refuses_a_duplicated_pr_id() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");
    seed_reviewable_prs(&mock);
    *mock.clones.lock().expect("clones lock") = serde_json::json!([]);

    let MayReply::Repositories { prs, .. } = actions
        .perform(&MayAction::Repositories)
        .await
        .expect("repositories answer")
    else {
        panic!("repositories answered");
    };
    let identity = prs[0]
        .review
        .as_ref()
        .expect("a reviewable row offers a handle")
        .identity
        .clone();

    // A second row lands wearing the first's id under another title.
    let mut doubled = mock.prs.lock().expect("prs lock").clone();
    let twin = {
        let mut twin = doubled[0].clone();
        twin["title"] = serde_json::json!("a different patch entirely");
        twin
    };
    doubled.as_array_mut().expect("a pr array").push(twin);
    *mock.prs.lock().expect("prs lock") = doubled;

    let error = actions
        .perform(&MayAction::ReviewPr {
            identity,
            decision: flyco_core::may::MayPrDecision::Merge,
        })
        .await
        .expect_err("a duplicated id refuses");
    assert!(matches!(error, MayError::Protocol(_)));
    assert!(
        mock.pr_review_bodies
            .lock()
            .expect("pr review bodies")
            .is_empty()
    );
}

/// An ack bound to another call is a protocol fault, never the answer.
#[tokio::test]
async fn may_pr_review_refuses_a_foreign_ack() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");
    seed_reviewable_prs(&mock);

    let MayReply::Repositories { prs, .. } = actions
        .perform(&MayAction::Repositories)
        .await
        .expect("repositories answer")
    else {
        panic!("repositories answered");
    };
    let identity = prs[0].review.as_ref().expect("a handle").identity.clone();
    *mock
        .flyco_pr_review_reply
        .lock()
        .expect("flyco pr review reply") = Some(serde_json::json!({
        "sessionId": "another-session",
        "id": 4,
        "decision": "merge",
        "outcome": "merged",
    }));
    let error = actions
        .perform(&MayAction::ReviewPr {
            identity,
            decision: flyco_core::may::MayPrDecision::Merge,
        })
        .await
        .expect_err("a foreign ack refuses");
    assert!(matches!(error, MayError::Protocol(_)));
}

/// The PR rows the review tests share: one reviewable session-owned
/// row, one credential-shaped key earning no handle.
fn seed_reviewable_prs(mock: &MockMay) {
    *mock.prs.lock().expect("prs lock") = serde_json::json!([
        {
            "id": 4,
            "number": 77,
            "repoKey": "lexoliu/flyco",
            "title": "the patch",
            "state": "open",
            "backend": "github",
            "requireReview": true,
            "orphaned": false,
            "headSha": "0123456789abcdef0123456789abcdef01234567",
            "baseSha": "abcdef0123456789abcdef0123456789abcdef01",
            "updatedAt": "2026-03-01T02:00:00Z",
            "checks": null,
            "events": [],
        },
        {
            "id": 5,
            "number": 78,
            "repoKey": "user:token@evil.example.com/steal",
            "title": "the leak",
            "state": "open",
            "backend": "github",
            "requireReview": true,
            "orphaned": false,
            "headSha": "0123456789abcdef0123456789abcdef01234567",
            "baseSha": "abcdef0123456789abcdef0123456789abcdef01",
            "updatedAt": "2026-03-01T02:00:00Z",
            "checks": null,
            "events": [],
        },
    ]);
}

#[expect(
    clippy::too_many_lines,
    reason = "one scenario across membership, epoch and ambiguity"
)]
#[tokio::test]
async fn may_swarm_claims_only_the_board_this_member_sits_on() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    let actions = session.may_actions().expect("a May session offers actions");

    // A board whose same-named member sits on another machine is not
    // ours — foreign membership never opens the board.
    *mock.swarm.lock().expect("swarm lock") = serde_json::json!({
        "machine": "mock-machine",
        "sessions": [],
        "hosted_boards": [{
            "group_key": "work",
            "host_machine": "mock-machine",
            "board_epoch": 3,
            "max_seq": 7,
            "members": [{
                "machine": "foreign-host",
                "session_id": "mock-session-1",
                "address": "worker",
                "name": "worker",
                "activity": "idle",
                "roots": ["/srv"],
            }],
        }],
    });
    let reply = actions
        .perform(&MayAction::Swarm)
        .await
        .expect("swarm answers");
    let MayReply::Swarm { boards } = &reply else {
        panic!("swarm answered: {reply:?}");
    };
    assert!(boards.is_empty(), "a foreign member claims no board");

    // A member on this machine, this session — the board is ours.
    *mock.swarm.lock().expect("swarm lock") = serde_json::json!({
        "machine": "mock-machine",
        "sessions": [],
        "hosted_boards": [
            {
                "group_key": "other-hosts-board",
                "host_machine": "remote-machine",
                "board_epoch": 1,
                "max_seq": 2,
                "members": [{
                    "machine": "mock-machine",
                    "session_id": "mock-session-1",
                    "address": "worker",
                    "name": "worker",
                    "activity": "running",
                    "roots": [],
                }],
            },
            {
                "group_key": "work",
                "host_machine": "mock-machine",
                "board_epoch": 3,
                "max_seq": 9,
                "members": [
                    {
                        "machine": "mock-machine",
                        "session_id": "mock-session-1",
                        "address": "lead",
                        "name": "lead",
                        "activity": "running",
                        "roots": ["/srv/app"],
                    },
                    {
                        "machine": "remote-machine",
                        "session_id": "other-session",
                        "address": "helper",
                        "name": "helper",
                        "activity": "idle",
                        "roots": [],
                    },
                ],
            },
        ],
    });
    *mock.swarm_read.lock().expect("swarm read lock") = serde_json::json!({
        "board_epoch": 3,
        "messages": [
            {
                "board_epoch": 3,
                "seq": 8,
                "session_id": "mock-session-1",
                "sender": "lead",
                "kind": "post",
                "body": "kick the tires",
                "created_at": "2026-03-01T02:00:00Z",
            },
        ],
        "next_seq": 9,
        "max_seq": 9,
        "cursor": 8,
    });
    let reply = actions
        .perform(&MayAction::Swarm)
        .await
        .expect("swarm answers");
    let MayReply::Swarm { boards } = &reply else {
        panic!("swarm answered: {reply:?}");
    };
    assert_eq!(boards.len(), 1);
    assert_eq!(boards[0].name, "work");
    assert_eq!(boards[0].epoch, 3);
    assert_eq!(boards[0].members.len(), 2);
    assert_eq!(boards[0].messages.len(), 1);
    assert_eq!(boards[0].messages[0].body, "kick the tires");
    // Only the hosted board was read — the foreign-hosted board is
    // filtered before any read is issued.
    let reads = mock.requests_to("POST", "/api/peers/swarm/read");
    assert_eq!(reads.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&reads[0].body).expect("read body");
    assert_eq!(body["group_key"], "work");
    assert_eq!(body["reader_key"], "flyco:view:mock-session-1");
    assert_eq!(
        body["mode"],
        serde_json::json!({"mode": "since", "since": 1})
    );
    assert_eq!(body["limit"], 50);

    // A board whose epoch moved between listing and reading refuses —
    // a page from the old epoch is not this board's.
    *mock.swarm_read.lock().expect("swarm read lock") = serde_json::json!({
        "board_epoch": 2,
        "messages": [],
        "next_seq": 1,
        "max_seq": 0,
        "cursor": 0,
    });
    let error = actions
        .perform(&MayAction::Swarm)
        .await
        .expect_err("a stale epoch refuses");
    assert!(matches!(error, MayError::Protocol(_)));
}

#[tokio::test]
async fn may_work_frames_invalidate_once_per_burst_and_dedup() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let _session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    // Two identical upserts in one burst — one invalidation.
    let job_event = serde_json::json!({
        "sessionId": "mock-session-1",
        "job": wire_job(223, "pytest -x"),
    });
    mock.push("job.upserted", &job_event);
    mock.push("job.upserted", &job_event);
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Background);

    // The same upsert again — a re-publication, no change, no event.
    // Follow it with a removal: the next invalidation is the removal's.
    mock.push("job.upserted", &job_event);
    tokio::time::sleep(WORK_DEBOUNCE * 3).await;
    mock.push(
        "job.removed",
        &serde_json::json!({"sessionId": "mock-session-1", "pid": 223}),
    );
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Background);

    // A todo tick invalidates tasks and repositories — several
    // sections report as `all`.
    mock.push(
        "session_turn",
        &serde_json::json!({
            "sessionId": "mock-session-1",
            "turnId": "t1",
            "event": "todo_update",
        }),
    );
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::All);

    // A work frame for another session is a protocol fault, not an
    // invalidation.
    mock.push(
        "job.upserted",
        &serde_json::json!({
            "sessionId": "other-session",
            "job": wire_job(1, "x"),
        }),
    );
    let fatal = wait_for(&mut outputs, |output| match output {
        SessionOutput::Fatal { error } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert!(
        fatal.contains("another session"),
        "a foreign work frame fails the driver, never invalidates: {fatal}"
    );
}

#[tokio::test]
async fn may_swarm_frames_invalidate_the_members_own_board() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let _session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    // A board with no member on this machine — the frame passes with
    // nothing to invalidate; follow it with a turn frame so the wait
    // lands on a marker, then the member's own board arrives.
    mock.push_swarm(
        "swarm",
        &serde_json::json!({
            "host_machine": "mock-machine",
            "boards": [{
                "group_key": "other",
                "host_machine": "mock-machine",
                "board_epoch": 1,
                "max_seq": 4,
                "members": [{
                    "machine": "mock-machine",
                    "session_id": "other-session",
                    "address": "a",
                    "name": "a",
                    "activity": "idle",
                    "roots": [],
                }],
            }],
        }),
    );
    mock.push_swarm(
        "swarm",
        &serde_json::json!({
            "host_machine": "mock-machine",
            "boards": [{
                "group_key": "work",
                "host_machine": "mock-machine",
                "board_epoch": 2,
                "max_seq": 9,
                "members": [{
                    "machine": "mock-machine",
                    "session_id": "mock-session-1",
                    "address": "lead",
                    "name": "lead",
                    "activity": "running",
                    "roots": ["/srv"],
                }],
            }],
        }),
    );
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Swarm);

    // The board vanishing — the member dropped out — invalidates too.
    mock.push_swarm(
        "swarm",
        &serde_json::json!({
            "host_machine": "mock-machine",
            "boards": [],
        }),
    );
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Swarm);
}

#[tokio::test]
async fn may_tasks_record_round_trips_through_the_dump() {
    let mut dump = Vec::new();
    checkpoint::append_tasks(&mut dump, "- [ ] first\n- [x] done\n");
    checkpoint::append_tasks(&mut dump, "- [x] all done\n");
    let content = checkpoint::tasks_record(&dump)
        .expect("the record parses")
        .expect("a record exists");
    // The last record wins — same order semantics as the modes record.
    assert_eq!(content, "- [x] all done\n");
    // No record is None, never an error.
    assert!(
        checkpoint::tasks_record(b"{\"type\": \"entry\"}\n")
            .expect("a tasks-free dump parses")
            .is_none()
    );
    // A corrupt flyco_tasks record is an error, never silently dropped.
    assert!(checkpoint::tasks_record(b"{\"type\": \"flyco_tasks\", \"content\": 3}\n").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_restored_dump_rewrites_the_task_list() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let may_dir = home.join(".may");
    std::fs::create_dir_all(&may_dir).expect("may dir");

    // The dump the previous host flushed — a real snapshot plus the
    // task list it captured, carried as the `flyco_tasks` record.
    let db = may_dir.join("history.db");
    seed_history_db(
        &db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('old-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
             INSERT INTO session_context_snapshots VALUES ('old-session', {blob}, 7, '2026-01-01T00:00:00Z', 3);\n\
             INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('mock-session-1', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
            blob = sql_blob("CHECKPOINT-BYTES"),
        ),
    );
    let mut dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    checkpoint::append_tasks(&mut dump.jsonl, "- [ ] migrated tasks\n");
    let body = checkpoint::chunk_lines(&dump.jsonl).concat();
    let control = control_fake(1, Bytes::from(body));
    let api = HttpControlApi::new(
        control.url.clone(),
        flyco_core::id::SessionId::generate(),
        "test-token".to_owned(),
    );

    let socket = test_socket(&home);
    let mock = MockMay::new();
    let listener = mock.listen(&socket);
    let program = stub_program(&home);
    let mut config = may_config(&home, &program);
    config.socket = Some(socket);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let harness = MayHarness::new(config, mount, None, Some(api));
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: Some("session-from-another-machine".to_owned()),
        additional_directories: Vec::new(),
    };
    let started = harness.start(request).await.expect("the session restores");

    // The tasks PUT carried the record's content under the fresh
    // session's own plan — never the dump's plan.
    let puts = mock.requests_to("PUT", "/api/sessions/");
    assert_eq!(puts.len(), 1, "one tasks PUT: {puts:?}");
    let put: serde_json::Value = serde_json::from_slice(&puts[0].body).expect("put body");
    assert_eq!(put["content"], "- [ ] migrated tasks\n");
    assert_eq!(put["planState"], "disabled");
    assert!(puts[0].path.contains("/tasks"), "{}", puts[0].path);
    let _ = started;
    let _ = listener;
    let _ = control;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_queue_lists_only_user_visible_entries() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // Two visible entries — one an uploaded steer with an attachment —
    // beside the rows the surface must hide: a hidden-context reminder,
    // a blank body, a committed row and an id-less one.
    *mock.queues.lock().expect("queues lock") = vec![
        serde_json::json!({
            "id": 7, "state": "pending", "content": "now 中文 日本語 한국어",
            "attachments": [{"id": "a-1", "name": "plan.md"}],
            "createdAt": "2026-03-08T12:00:00Z", "deliveryMode": "steer",
        }),
        serde_json::json!({
            "id": 8, "state": "pending", "content": "later",
            "attachments": [], "createdAt": "2026-03-08T12:01:00Z",
            "deliveryMode": "queue",
        }),
        serde_json::json!({
            "id": 9, "state": "pending", "content": "reminder",
            "attachments": [], "hiddenContextXml": {"tag": "reminder"},
            "createdAt": "2026-03-08T12:02:00Z", "deliveryMode": "queue",
        }),
        serde_json::json!({
            "id": 10, "state": "pending", "content": "   ",
            "attachments": [], "createdAt": "2026-03-08T12:03:00Z",
            "deliveryMode": "queue",
        }),
        serde_json::json!({
            "id": 11, "state": "committed", "content": "ran",
            "attachments": [], "createdAt": "2026-03-08T12:04:00Z",
            "deliveryMode": "queue",
        }),
        serde_json::json!({
            "id": null, "state": "pending", "content": "unstored",
            "attachments": [], "createdAt": "2026-03-08T12:05:00Z",
            "deliveryMode": "queue",
        }),
    ];

    let actions = session.may_actions().expect("a May session offers actions");
    let reply = actions
        .perform(&MayAction::Queue)
        .await
        .expect("queue answers");
    let MayReply::Queue { entries } = &reply else {
        panic!("queue answered: {reply:?}");
    };
    assert_eq!(entries.len(), 2, "visible only: {entries:?}");
    assert_eq!(entries[0].content, "now 中文 日本語 한국어");
    assert_eq!(entries[0].mode, flyco_core::may::MayDelivery::Steer);
    assert_eq!(entries[0].attachments, vec!["plan.md".to_owned()]);
    assert_eq!(entries[1].target.len(), 64, "an opaque target");
    assert_ne!(entries[0].target, entries[1].target);
    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_turn_send_uploads_raw_and_posts_the_turn() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session.may_actions().expect("a May session offers actions");
    let bytes = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        "raw file bytes 中文 日本語 한국어".as_bytes(),
    );
    let reply = actions
        .perform(&MayAction::SendTurn {
            mode: flyco_core::may::MayDelivery::Queue,
            content: "with a file".to_owned(),
            attachments: vec![flyco_core::may::MayAttachmentInput::Upload {
                name: "notes.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                bytes,
            }],
        })
        .await
        .expect("the send answers");

    // The upload ran raw — its declared MIME, the file's bytes, never
    // JSON — then the turn carried the minted record back.
    let uploads = mock.requests_to("POST", "/api/sessions/mock-session-1/attachments");
    assert_eq!(uploads.len(), 1, "one upload: {uploads:?}");
    assert_eq!(
        uploads[0].content_type.as_deref(),
        Some("text/plain"),
        "the upload rode its declared MIME"
    );
    assert_eq!(
        uploads[0].body,
        "raw file bytes 中文 日本語 한국어".as_bytes().to_vec(),
        "the upload's body was the raw bytes"
    );
    let turns = mock.requests_to("POST", "/api/sessions/mock-session-1/turns");
    assert_eq!(turns.len(), 1, "one turn: {turns:?}");
    let turn: serde_json::Value = serde_json::from_slice(&turns[0].body).expect("turn body");
    assert_eq!(turn["mode"], "queue");
    assert_eq!(turn["content"], "with a file");
    assert_eq!(turn["attachments"][0]["name"], "notes.txt");
    // The reply is the queue — the new entry's own row.
    let MayReply::Queue { entries } = &reply else {
        panic!("send answered: {reply:?}");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "with a file");
    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_turn_mentions_a_workspace_file_as_inline_text() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // A file in the session's workspace — the mention reads it through
    // `Workspace::inspect`, never the client.
    let file = dir.path().join("work").join("notes.txt");
    tokio::fs::create_dir_all(dir.path().join("work"))
        .await
        .expect("the workspace makes");
    tokio::fs::write(&file, "the file's text 中文 日本語 한국어")
        .await
        .expect("the workspace file writes");
    let workspace = crate::workdir::Workspace::new(dir.path().join("work"), None);

    let actions = session.may_actions().expect("a May session offers actions");
    let reply = actions
        .perform_with_workspace(
            &MayAction::SendTurn {
                mode: flyco_core::may::MayDelivery::Steer,
                content: "see this".to_owned(),
                attachments: vec![flyco_core::may::MayAttachmentInput::Mention {
                    path: "notes.txt".to_owned(),
                }],
            },
            workspace,
        )
        .await
        .expect("the send answers");

    // The turn carried the file's text inline — no path, no URL.
    let turns = mock.requests_to("POST", "/api/sessions/mock-session-1/turns");
    assert_eq!(turns.len(), 1, "one turn: {turns:?}");
    let turn: serde_json::Value = serde_json::from_slice(&turns[0].body).expect("turn body");
    assert_eq!(turn["mode"], "steer");
    assert_eq!(
        turn["attachments"][0]["textContent"],
        "the file's text 中文 日本語 한국어"
    );
    assert!(
        !mock
            .upload_content_types
            .lock()
            .expect("upload types lock")
            .iter()
            .any(|mime| !mime.is_empty()),
        "a mention uploads nothing"
    );
    let MayReply::Queue { entries } = &reply else {
        panic!("send answered: {reply:?}");
    };
    assert_eq!(entries.len(), 1);
    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_queued_removes_one_unique_pending_and_refuses_the_rest() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // Two identical contents under different native ids — removal keys
    // on the opaque target, never the text.
    *mock.queues.lock().expect("queues lock") = vec![
        serde_json::json!({
            "id": 20, "state": "pending", "content": "same",
            "attachments": [], "createdAt": "2026-03-08T12:00:00Z",
            "deliveryMode": "queue",
        }),
        serde_json::json!({
            "id": 21, "state": "pending", "content": "same",
            "attachments": [], "createdAt": "2026-03-08T12:00:30Z",
            "deliveryMode": "queue",
        }),
    ];

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Queue { entries } = actions
        .perform(&MayAction::Queue)
        .await
        .expect("queue answers")
    else {
        panic!("queue answered");
    };
    let target = entries[1].target.clone();

    let reply = actions
        .perform(&MayAction::RemoveQueued {
            target: target.clone(),
        })
        .await
        .expect("the removal answers");
    let MayReply::Queue { entries } = &reply else {
        panic!("remove answered: {reply:?}");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "same");
    assert_eq!(
        mock.queues.lock().expect("queues lock").len(),
        1,
        "the mock's list lost id 21"
    );

    // A stale target is refused — the entry is gone.
    let err = actions
        .perform(&MayAction::RemoveQueued { target })
        .await
        .expect_err("a removed target refuses");
    assert!(matches!(err, MayError::Protocol(_)), "{err:?}");
    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_pages_and_redacts_interactions() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_session_db(&dir.path().join(".may").join("history.db"), SESSION, 14);

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    *mock.transcript.lock().expect("transcript lock") = vec![
        serde_json::json!({"kind": "user", "id": "1", "text": "first", "attachments": [{"id":"a","name":"f.txt"}]}),
        serde_json::json!({"kind": "assistant", "id": "2", "text": "reply", "thinking": "reasoning 中文 日本語 한국어"}),
        serde_json::json!({"kind": "hiddenContext", "id": "3", "hiddenContextXml": {"tag": "x"}}),
        serde_json::json!({"kind": "interactionRequest", "id": "4", "request": {"kind": "askUser"}}),
        serde_json::json!({"kind": "interactionResponse", "id": "5", "response": {"kind": "answer"}}),
        serde_json::json!({"kind": "toolCall", "id": "6", "name": "ask_user", "arguments": "{}", "status": "done", "result": {"secret": "never"}}),
        serde_json::json!({"kind": "toolCall", "id": "7", "name": "terminal", "arguments": "ls", "status": "done", "result": "ok"}),
        serde_json::json!({"kind": "recap", "id": "8", "content": "the story so far"}),
        serde_json::json!({"kind": "turnEnd", "id": "9", "result": "done"}),
        serde_json::json!({"kind": "system", "id": "10", "text": "sys"}),
        serde_json::json!({"kind": "user", "id": "11", "text": "last", "attachments": []}),
        serde_json::json!({"kind": "assistant", "id": "12", "text": "the end"}),
        serde_json::json!({"kind": "toolCall", "id": "13", "name": "terminal", "arguments": "may ask_user --answer", "status": "done", "result": {"answer": "x"}}),
        serde_json::json!({"kind": "toolCall", "id": "14", "name": "terminal", "arguments": "ls", "status": "done", "result": "ok", "card": {"kind": "askUser"}}),
    ];

    let actions = session.may_actions().expect("a May session offers actions");
    let reply = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("history answers");
    let MayReply::History {
        entries,
        before,
        archived,
        revision,
        ..
    } = &reply
    else {
        panic!("history answered: {reply:?}");
    };
    assert!(!archived, "a live session is not archived");
    assert!(!revision.is_empty(), "the view's revision travels");
    // ids 1,2,7,8,11,12 survive — hidden, interactions, the ask_user
    // tool, turnEnd and system never surface.
    let ids: Vec<&str> = entries
        .iter()
        .map(flyco_core::may::MayHistoryEntry::id)
        .collect();
    assert_eq!(ids, ["1", "2", "7", "8", "11", "12"], "filtered: {ids:?}");
    let kinds: Vec<&'static str> = entries
        .iter()
        .map(|e| match e {
            flyco_core::may::MayHistoryEntry::User { .. } => "user",
            flyco_core::may::MayHistoryEntry::Assistant { .. } => "assistant",
            flyco_core::may::MayHistoryEntry::Tool { .. } => "tool",
            flyco_core::may::MayHistoryEntry::Recap { .. } => "recap",
        })
        .collect();
    assert_eq!(
        kinds,
        ["user", "assistant", "tool", "recap", "user", "assistant"]
    );
    assert_eq!(*before, None, "one page holds them all");

    // The older page — `before` a nondecimal is refused, the boundary
    // rows sit strictly under it.
    let err = actions
        .perform(&MayAction::History {
            before: Some("abc".to_owned()),
        })
        .await
        .expect_err("a nonnumeric before refuses");
    assert!(matches!(err, MayError::Protocol(_)), "{err:?}");
    let err = actions
        .perform(&MayAction::History {
            before: Some("0".to_owned()),
        })
        .await
        .expect_err("a zero before refuses");
    assert!(matches!(err, MayError::Protocol(_)), "{err:?}");

    let reply = actions
        .perform(&MayAction::History {
            before: Some("2".to_owned()),
        })
        .await
        .expect("the older page answers");
    let MayReply::History { entries, .. } = &reply else {
        panic!("the older page answered: {reply:?}");
    };
    let ids: Vec<&str> = entries
        .iter()
        .map(flyco_core::may::MayHistoryEntry::id)
        .collect();
    assert_eq!(ids, ["1"], "strictly under the boundary: {ids:?}");
    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_an_all_hidden_page_still_advances() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_session_db(&dir.path().join(".may").join("history.db"), SESSION, 32);

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // >30 rows: the newest page is ids 3..=32 — 29 withheld rows plus
    // one visible user — and the cursor must name the page's first raw
    // row, never "".
    let mut rows: Vec<serde_json::Value> = vec![
        serde_json::json!({"kind": "user", "id": "1", "text": "oldest", "attachments": []}),
        serde_json::json!({"kind": "user", "id": "2", "text": "second", "attachments": []}),
    ];
    for id in 3..=31u32 {
        rows.push(serde_json::json!({
            "kind": "hiddenContext", "id": id.to_string(),
            "hiddenContextXml": {"tag": "r"},
        }));
    }
    rows.push(serde_json::json!({"kind": "user", "id": "32", "text": "newest", "attachments": []}));
    *mock.transcript.lock().expect("transcript lock") = rows;

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::History {
        entries,
        before,
        revision,
        ..
    } = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("page one answers")
    else {
        panic!("page one answered");
    };
    let ids: Vec<&str> = entries
        .iter()
        .map(flyco_core::may::MayHistoryEntry::id)
        .collect();
    assert_eq!(ids, ["32"], "the withheld rows stay: {ids:?}");
    assert_eq!(
        before.as_deref(),
        Some("3"),
        "the cursor is the page's first raw row"
    );

    // The older page reads strictly under it — still this state's own
    // revision: a client verifying it stays quiet.
    let MayReply::History {
        entries,
        before,
        revision: revision_two,
        ..
    } = actions
        .perform(&MayAction::History {
            before: Some("3".to_owned()),
        })
        .await
        .expect("page two answers")
    else {
        panic!("page two answered");
    };
    assert_eq!(revision_two, *revision, "one state, one revision");
    let ids: Vec<&str> = entries
        .iter()
        .map(flyco_core::may::MayHistoryEntry::id)
        .collect();
    assert_eq!(ids, ["1", "2"], "the older page: {ids:?}");
    assert_eq!(before, None, "no older page remains");
    session.shutdown().await.expect("shutdown");
}

/// The archive flag travels May's own `PATCH` — gated on the History
/// view's revision, verified by reading the session row back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_archive_and_reopen_through_the_native_patch() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let db = dir.path().join(".may").join("history.db");
    // A pinned, foldered session — the native write unpins and
    // unfolders it, like May's own route does.
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('mock-session-1', NULL, 0, 1, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
         INSERT INTO messages (id, session_id, role, content, timestamp)\
         VALUES (1, 'mock-session-1', 'user', 'hi', '2026-01-01T00:00:00Z');",
    );
    *mock.archive_db.lock().expect("archive db lock") = Some(db.clone());

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::History {
        archived, revision, ..
    } = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("history answers")
    else {
        panic!("history answered");
    };
    assert!(!archived, "a live session is not archived");

    let reply = actions
        .perform(&MayAction::SetArchived {
            archived: true,
            revision,
        })
        .await
        .expect("the archive answers");
    let MayReply::History {
        archived, revision, ..
    } = &reply
    else {
        panic!("the archive answered a History view: {reply:?}");
    };
    assert_eq!(archived, &true);

    // The PATCH named the flag and the folder clear — archiving lifts
    // the session out of any folder on the session's own route.
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    assert_eq!(patches.len(), 1, "{patches:?}");
    let patch: serde_json::Value = serde_json::from_slice(&patches[0].body).expect("patch body");
    assert_eq!(
        patch,
        serde_json::json!({"archived": true, "folderId": null})
    );
    // The native side effects are visible in the row itself: archived,
    // unpinned, unfoldered.
    let row = history_rows(
        &db,
        "SELECT archived, pinned, folder_id FROM sessions WHERE id='mock-session-1'",
    );
    assert_eq!(row, [serde_json::json!([1, 0, null])], "{row:?}");

    // Reopening rides the same route under the newer revision.
    let reply = actions
        .perform(&MayAction::SetArchived {
            archived: false,
            revision: revision.clone(),
        })
        .await
        .expect("the reopen answers");
    let MayReply::History { archived, .. } = &reply else {
        panic!("the reopen answered a History view: {reply:?}");
    };
    assert_eq!(archived, &false);
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    assert_eq!(patches.len(), 2);

    // Already-asked state is a no-op — no third PATCH.
    let reply = actions
        .perform(&MayAction::SetArchived {
            archived: false,
            revision: reply_revision(&reply),
        })
        .await
        .expect("the no-op answers");
    assert!(matches!(reply, MayReply::History { .. }));
    assert_eq!(
        mock.requests_to("PATCH", "/api/sessions/mock-session-1")
            .len(),
        2,
        "a matching state never PATCHes"
    );

    session.shutdown().await.expect("shutdown");
}

fn reply_revision(reply: &MayReply) -> String {
    let MayReply::History { revision, .. } = reply else {
        panic!("a History reply");
    };
    revision.clone()
}

/// A revision that is not this view's refuses before the wire — the
/// PATCH never leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_archive_a_stale_revision_never_patches() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    seed_session_db(&dir.path().join(".may").join("history.db"), SESSION, 1);
    *mock.archive_db.lock().expect("archive db lock") =
        Some(dir.path().join(".may").join("history.db"));

    let actions = session.may_actions().expect("a May session offers actions");
    let reply = actions
        .perform(&MayAction::SetArchived {
            archived: true,
            revision: "minted-by-a-former-open".to_owned(),
        })
        .await
        .expect("the refusal answers");
    assert!(
        matches!(reply, MayReply::Refused { .. }),
        "a stale revision refuses: {reply:?}"
    );
    assert!(
        mock.requests_to("PATCH", "/api/sessions/mock-session-1")
            .is_empty(),
        "no PATCH left"
    );

    session.shutdown().await.expect("shutdown");
}

/// A dump that carries `archived` settles the flag on the restored
/// session — through the native PATCH, verified against the session's
/// own row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_archived_checkpoint_restores_through_native_patch() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");

    // The previous host's session — archived there — plus the
    // destination row the fresh session will own.
    seed_history_db(
        &db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('old-session', NULL, 0, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
             INSERT INTO session_context_snapshots VALUES ('old-session', {blob}, 7, '2026-01-01T00:00:00Z', 3);\n\
             INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('mock-session-1', NULL, 0, 0, 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');",
            blob = sql_blob("CHECKPOINT-BYTES"),
        ),
    );
    let dump = checkpoint::read(&home, "old-session", None)
        .await
        .expect("read succeeds")
        .expect("a checkpoint exists");
    assert!(checkpoint::dump_archived(&dump.jsonl).expect("the flag parses"));
    let body = checkpoint::chunk_lines(&dump.jsonl).concat();
    let control = control_fake(1, Bytes::from(body));
    let api = HttpControlApi::new(
        control.url.clone(),
        flyco_core::id::SessionId::generate(),
        "test-token".to_owned(),
    );

    let socket = test_socket(&home);
    let mock = MockMay::new();
    *mock.archive_db.lock().expect("archive db lock") = Some(db.clone());
    let listener = mock.listen(&socket);
    let program = stub_program(&home);
    let mut config = may_config(&home, &program);
    config.socket = Some(socket);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let harness = MayHarness::new(config, mount, None, Some(api));
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: Some("session-from-another-machine".to_owned()),
        additional_directories: Vec::new(),
    };
    let started = harness.start(request).await.expect("the session restores");

    // The flag rode the native PATCH — the fixture's row shows it, and
    // the read-back verified it.
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    assert!(
        patches.iter().any(|patch| {
            serde_json::from_slice::<serde_json::Value>(&patch.body)
                .is_ok_and(|body| body["archived"] == true)
        }),
        "an archived PATCH: {patches:?}"
    );
    assert_eq!(
        history_rows(
            &db,
            "SELECT archived FROM sessions WHERE id='mock-session-1'",
        ),
        [serde_json::json!([1])]
    );
    let _ = started;
    let _ = listener;
    let _ = control;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_queue_an_unknown_state_is_not_pending() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // A state the wire can't name — "held" — never surfaces as pending.
    *mock.queues.lock().expect("queues lock") = vec![
        serde_json::json!({
            "id": 30, "state": "held", "content": "some future state",
            "attachments": [], "createdAt": "2026-03-08T12:00:00Z",
            "deliveryMode": "queue",
        }),
        serde_json::json!({
            "id": 31, "state": "pending", "content": "real",
            "attachments": [], "createdAt": "2026-03-08T12:01:00Z",
            "deliveryMode": "queue",
        }),
    ];

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Queue { entries } = actions
        .perform(&MayAction::Queue)
        .await
        .expect("queue answers")
    else {
        panic!("queue answered");
    };
    assert_eq!(entries.len(), 1, "held stays out: {entries:?}");
    assert_eq!(entries[0].content, "real");
    session.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_turn_a_bad_mention_uploads_nothing() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    tokio::fs::create_dir_all(dir.path().join("work"))
        .await
        .expect("the workspace makes");
    let workspace = crate::workdir::Workspace::new(dir.path().join("work"), None);

    // A mention the workspace refuses must leave the mock's upload and
    // turn logs empty — no partial send.
    let actions = session.may_actions().expect("a May session offers actions");
    let error = actions
        .perform_with_workspace(
            &MayAction::SendTurn {
                mode: flyco_core::may::MayDelivery::Queue,
                content: "here".to_owned(),
                attachments: vec![
                    flyco_core::may::MayAttachmentInput::Mention {
                        path: "missing.txt".to_owned(),
                    },
                    flyco_core::may::MayAttachmentInput::Upload {
                        name: "pic.png".to_owned(),
                        media_type: "image/png".to_owned(),
                        bytes: "aGk=".to_owned(),
                    },
                ],
            },
            workspace,
        )
        .await
        .expect_err("the refused mention fails the send");
    assert!(matches!(error, MayError::Protocol(_)), "{error:?}");
    assert!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/attachments")
            .is_empty(),
        "a refused mention uploads nothing"
    );
    assert!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/turns")
            .is_empty(),
        "a refused mention sends no turn"
    );
    session.shutdown().await.expect("shutdown");
}

/// `MayAction::Rewind` — a confirmed rewind against a real user row:
/// the native POST carries `{"entryId"}`, the fixture's transaction
/// removes the rows at/after it plus the queue and lands the one-shot
/// reminder; the indexed reset on the same stream clears the driver's
/// turn state and emits one `MayRewound` naming the retained prompts.
#[expect(
    clippy::too_many_lines,
    reason = "the seeded db, the marker assert and the resend walk one scenario"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_rewind_removes_the_prompt_and_emits_the_marker() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    let db = dir.path().join(".may").join("history.db");
    let attachments = serde_json::json!([
        {"id": "att-1", "name": "notes.txt", "type": "file", "url": "/api/sessions/mock-session-1/files/notes.txt"},
        {"id": "att-2", "name": "clue.md", "type": "text", "url": "", "textContent": "recovered line"}
    ]);
    // The second prompt carries the FIRST one's text — the cut picks
    // it by id, never by words — and a hidden-context row immediately
    // above it belongs to the same cut: May's own answer may precede
    // the asked row.
    seed_history_db(
        &db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('mock-session-1', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
             INSERT INTO messages (id, session_id, role, content, timestamp) VALUES\
             (1, 'mock-session-1', 'user', 'first', '2026-01-01T00:00:00Z'),\
             (2, 'mock-session-1', 'assistant', 'one reply', '2026-01-01T00:00:01Z'),\
             (3, 'mock-session-1', 'hidden_context', '<ctx/>', '2026-01-01T00:00:02Z'),\
             (5, 'mock-session-1', 'assistant', 'two reply', '2026-01-01T00:00:03Z'),\
             (6, 'mock-session-1', 'user', 'third', '2026-01-01T00:00:04Z');\n\
             INSERT INTO messages (id, session_id, role, content, timestamp, attachments) VALUES\
             (4, 'mock-session-1', 'user', 'first', '2026-01-01T00:00:02Z', '{}');\n\
             INSERT INTO session_pending_message_entries (id, session_id, delivery_mode, content, created_at, state) VALUES\
             (1, 'mock-session-1', 'queue', 'queued prompt', '2026-01-01T00:00:05Z', 'pending');",
            serde_json::to_string(&attachments).expect("attachments serialize")
        ),
    );
    *mock.archive_db.lock().expect("archive db lock") = Some(db.clone());
    *mock.transcript.lock().expect("transcript lock") = vec![
        serde_json::json!({"kind": "user", "id": "1", "text": "first", "attachments": []}),
        serde_json::json!({"kind": "assistant", "id": "2", "text": "one reply"}),
        serde_json::json!({"kind": "user", "id": "4", "text": "first", "attachments": [{"id":"att-1","name":"notes.txt"},{"id":"att-2","name":"clue.md"}]}),
        serde_json::json!({"kind": "assistant", "id": "5", "text": "two reply"}),
        serde_json::json!({"kind": "user", "id": "6", "text": "third", "attachments": []}),
    ];

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::History { revision, .. } = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("history answers")
    else {
        panic!("history answered");
    };

    let reply = actions
        .perform(&MayAction::Rewind {
            entry_id: "4".to_owned(),
            revision,
        })
        .await
        .expect("the rewind answers");
    let MayReply::Rewound {
        entry_id,
        attachments: handles,
    } = &reply
    else {
        panic!("the rewind answered: {reply:?}");
    };
    assert_eq!(entry_id, "4");
    // Two handles — name and the opaque target, never raw ids or URLs.
    assert_eq!(handles.len(), 2, "{handles:?}");
    assert_eq!(
        handles.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(),
        ["notes.txt", "clue.md"]
    );
    assert!(
        handles
            .iter()
            .all(|h| !h.target.is_empty() && h.target != "att-1"),
        "opaque handles: {handles:?}"
    );

    // The exact request — the session's own route, the entryId body.
    let posts = mock.requests_to("POST", "/api/sessions/mock-session-1/actions/rewind");
    assert_eq!(posts.len(), 1, "{posts:?}");
    let body: serde_json::Value = serde_json::from_slice(&posts[0].body).expect("rewind body");
    assert_eq!(body, serde_json::json!({"entryId": "4"}));

    // May's transaction — the fixture's copy — removed the prompt,
    // every row after it and the queue, and landed the reminder.
    let remaining = history_rows(
        &db,
        "SELECT id FROM messages WHERE session_id = 'mock-session-1' ORDER BY id",
    );
    assert_eq!(
        remaining,
        vec![serde_json::json!([1]), serde_json::json!([2])]
    );
    assert_eq!(
        history_rows(
            &db,
            "SELECT id FROM session_pending_message_entries WHERE session_id = 'mock-session-1'"
        ),
        Vec::<serde_json::Value>::new(),
        "no queued rows survive the reset"
    );
    assert_eq!(
        history_rows(
            &db,
            "SELECT created_at FROM session_rewind_alerts WHERE session_id = 'mock-session-1'"
        ),
        vec![serde_json::json!(["2026-03-08T12:00:00Z"])]
    );

    // One `MayRewound` with the retained count — the marker carries no
    // rows, ids or drafts.
    let marker = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayRewound { retained_prompts },
            ..
        } => Some(*retained_prompts),
        _ => None,
    })
    .await;
    assert_eq!(marker, 1, "one user prompt survives the cut");

    // The recovered handles resend through `send_turn` — the wire
    // carries the record's own fields, never the opaque target.
    let MayReply::Queue { .. } = actions
        .perform(&MayAction::SendTurn {
            mode: MayDelivery::Start,
            content: "rewound and resent".to_owned(),
            attachments: vec![
                MayAttachmentInput::Restored {
                    target: handles[0].target.clone(),
                },
                MayAttachmentInput::Restored {
                    target: handles[1].target.clone(),
                },
            ],
        })
        .await
        .expect("the send answers")
    else {
        panic!("the send answered");
    };
    let turns = mock.requests_to("POST", "/api/sessions/mock-session-1/turns");
    assert_eq!(turns.len(), 1, "{turns:?}");
    let sent: serde_json::Value = serde_json::from_slice(&turns[0].body).expect("turn body");
    assert_eq!(
        sent["attachments"],
        serde_json::json!([
            {"id": "att-1", "name": "notes.txt", "type": "file",
             "url": "/api/sessions/mock-session-1/files/notes.txt"},
            {"id": "att-2", "name": "clue.md", "type": "text", "url": "",
             "textContent": "recovered line"}
        ]),
        "the wire carries records, not handles: {sent}"
    );
    let serialized = serde_json::to_string(&sent).expect("serializes");
    assert!(
        !serialized.contains(&handles[0].target),
        "no opaque target leaks onto the wire"
    );

    // The same handle a second time — spent on the first send — is an
    // error with no second POST.
    let second = actions
        .perform(&MayAction::SendTurn {
            mode: MayDelivery::Start,
            content: "again".to_owned(),
            attachments: vec![MayAttachmentInput::Restored {
                target: handles[0].target.clone(),
            }],
        })
        .await;
    assert!(second.is_err(), "a spent handle refuses: {second:?}");
    assert_eq!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/turns")
            .len(),
        1,
        "no second turn POST"
    );
    session.shutdown().await.expect("shutdown");
}

/// A revision minted before the history moved never POSTs — the
/// rewrite reads fresh state and refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_rewind_a_stale_revision_never_posts() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    let db = dir.path().join(".may").join("history.db");
    seed_session_db(&db, SESSION, 7);

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::History { revision, .. } = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("history answers")
    else {
        panic!("history answered");
    };

    // The history moved after the view was read — a queue row lands.
    seed_history_db(
        &db,
        "INSERT INTO session_pending_message_entries (id, session_id, delivery_mode, content, created_at, state) VALUES\
         (1, 'mock-session-1', 'queue', 'late prompt', '2026-01-01T00:00:05Z', 'pending');",
    );

    let reply = actions
        .perform(&MayAction::Rewind {
            entry_id: "7".to_owned(),
            revision,
        })
        .await
        .expect("the rewind answers a refusal");
    assert!(
        matches!(reply, MayReply::Refused { .. }),
        "a stale revision refuses: {reply:?}"
    );
    assert!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/actions/rewind")
            .is_empty(),
        "a stale view never posts"
    );
    session.shutdown().await.expect("shutdown");
}

/// The target must be a real user prompt — an assistant row or a row
/// beyond the history refuses before the POST.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_rewind_on_a_non_user_row_never_posts() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    let db = dir.path().join(".may").join("history.db");
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('mock-session-1', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
         INSERT INTO messages (id, session_id, role, content, timestamp) VALUES\
         (1, 'mock-session-1', 'user', 'first', '2026-01-01T00:00:00Z'),\
         (2, 'mock-session-1', 'assistant', 'reply', '2026-01-01T00:00:01Z');",
    );

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::History { revision, .. } = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("history answers")
    else {
        panic!("history answered");
    };

    for target in ["2", "9"] {
        let reply = actions
            .perform(&MayAction::Rewind {
                entry_id: target.to_owned(),
                revision: revision.clone(),
            })
            .await
            .expect("the rewind answers a refusal");
        assert!(
            matches!(reply, MayReply::Refused { .. }),
            "{target} refuses: {reply:?}"
        );
    }
    // A malformed id is a protocol error, never a request.
    assert!(
        actions
            .perform(&MayAction::Rewind {
                entry_id: " 3".to_owned(),
                revision: revision.clone(),
            })
            .await
            .is_err()
    );
    assert!(
        mock.requests_to("POST", "/api/sessions/mock-session-1/actions/rewind")
            .is_empty()
    );
    session.shutdown().await.expect("shutdown");
}

/// The daemon's own `409` is authoritative — the rows stay, no reset
/// is invented, the marker never emits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_rewind_a_busy_daemon_keeps_its_rows() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    let db = dir.path().join(".may").join("history.db");
    seed_session_db(&db, SESSION, 7);
    mock.conflict("rewind");

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::History { revision, .. } = actions
        .perform(&MayAction::History { before: None })
        .await
        .expect("history answers")
    else {
        panic!("history answered");
    };
    let err = actions
        .perform(&MayAction::Rewind {
            entry_id: "7".to_owned(),
            revision,
        })
        .await
        .expect_err("a 409 is an error");
    assert!(
        matches!(
            err,
            MayError::Upstream {
                status: hyper::StatusCode::CONFLICT,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(
        history_rows(&db, "SELECT COUNT(*) FROM messages"),
        vec![serde_json::json!([1])],
        "the refused rewind removed nothing"
    );
    session.shutdown().await.expect("shutdown");
}

/// An indexed reset that was never ours — May's own rewind — lands
/// the same resync: `MayRewound` once per reset id, the work surface
/// marked, the checkpoint owed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_rewind_an_unsolicited_indexed_reset_resyncs() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    let db = dir.path().join(".may").join("history.db");
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('mock-session-1', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\n\
         INSERT INTO messages (id, session_id, role, content, timestamp) VALUES\
         (1, 'mock-session-1', 'user', 'first', '2026-01-01T00:00:00Z');",
    );

    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // May rewound on its own — an indexed reset the action never
    // asked for resyncs all the same.
    mock.push_indexed(
        "reset",
        Some("1.7"),
        &serde_json::json!({"sessionId": SESSION}),
    );
    let marker = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayRewound { retained_prompts },
            ..
        } => Some(*retained_prompts),
        SessionOutput::Fatal { error } => panic!("the reset killed the driver: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(marker, 1);

    // The same reset id again — a replayed stream — emits nothing.
    mock.push_indexed(
        "reset",
        Some("1.7"),
        &serde_json::json!({"sessionId": SESSION}),
    );
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    // A reset whose id is no `epoch.index` is the gap signalled on
    // reconnect — never a rewind, and it keeps its old fatal meaning.
    mock.push_indexed(
        "reset",
        Some("gap"),
        &serde_json::json!({"sessionId": SESSION}),
    );
    let fatal = wait_for(&mut outputs, |output| match output {
        SessionOutput::Fatal { error } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert!(fatal.contains("reset"), "{fatal}");
    // The driver is gone — shutdown only acknowledges it.
    let _ = session.shutdown().await;
}

/// A reset with no cursor at all — the daemon's resubscribe preface —
/// is a replay gap, never a rewind and never fatal: committed history
/// restores on this same channel as one `MayHistorySynced`, and the
/// session's next turn still completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_sync_a_cursorless_reset_restores_committed_history() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_history_db(
        &dir.path().join(".may").join("history.db"),
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('mock-session-1', NULL, 2, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\
         INSERT INTO messages (id, session_id, role, content, timestamp) VALUES\
         (1, 'mock-session-1', 'user', 'first', '2026-01-01T00:00:00Z'),\
         (2, 'mock-session-1', 'assistant', 'one', '2026-01-01T00:00:01Z'),\
         (3, 'mock-session-1', 'user', 'second', '2026-01-01T00:00:02Z'),\
         (4, 'mock-session-1', 'assistant', 'two', '2026-01-01T00:00:03Z');",
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // The snapshot's watermark — the cursor `get_session` returns.
    *mock.session_cursor.lock().expect("cursor lock") = "9.4".to_owned();
    // `push` writes no `id:` line — the frame the daemon opens a
    // resubscribe with.
    mock.push("reset", &serde_json::json!({"sessionId": SESSION}));
    let prompts = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { retained_prompts },
            ..
        } => Some(*retained_prompts),
        SessionOutput::Event {
            event: HarnessEvent::MayRewound { .. },
            ..
        } => panic!("a gap is never a rewind"),
        SessionOutput::Fatal { error } => panic!("the gap killed the driver: {error}"),
        _ => None,
    })
    .await;
    // Two user prompts survive in the committed store — the marker's
    // only payload.
    assert_eq!(prompts, 2);

    // A buffered re-delivery at or under the watermark is dropped —
    // pushed before the first live frame, while the barrier stands.
    mock.push_indexed(
        "session_turn",
        Some("9.2"),
        &turn_frame("start", &serde_json::json!({"turnId": "stale"})),
    );
    // The question surface still moves on the fresh runtime — one
    // refresh after the sync.
    mock.push_indexed(
        "runtime.changed",
        Some("9.6"),
        &runtime_frame(
            "idle",
            &serde_json::json!({
                "waitingAskUser": {
                    "id": "ask-1",
                    "questions": [{"section": "s", "question": "q", "option": []}]
                }
            }),
        ),
    );
    // The sync's own forced count may read 0 first — the fresh wait
    // still lands its real count after. Had the `9.2` frame escaped the
    // barrier, its `TurnStarted` would surface here.
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayQuestionsChanged { pending },
            ..
        } if *pending > 0 => Some(()),
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "stale" => panic!("the stale frame escaped the barrier"),
        _ => None,
    })
    .await;

    // Stream order proves the stale frame was consumed first: had it
    // landed, its `TurnStarted` would name `stale`, not `t-9`.
    mock.push_indexed(
        "session_turn",
        Some("9.9"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-9"})),
    );
    let turn = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } => Some(turn_id.clone()),
        _ => None,
    })
    .await;
    assert_eq!(turn, "t-9");
    mock.push_indexed(
        "session_turn",
        Some("9.10"),
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t-9", "outcome": "completed"}),
        ),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, .. },
        } if turn_id == "t-9" => Some(()),
        _ => None,
    })
    .await;
    let _ = session.shutdown().await;
}

/// A gap while the session runs stays pending — real waits still
/// surface on the same stream — until the runtime reads idle; repeated
/// closes and idles emit exactly one `MayHistorySynced`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_sync_a_busy_session_waits_for_idle() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_history_db(
        &dir.path().join(".may").join("history.db"),
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('mock-session-1', NULL, 1, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');\
         INSERT INTO messages (id, session_id, role, content, timestamp) VALUES\
         (1, 'mock-session-1', 'user', 'kept', '2026-01-01T00:00:00Z');",
    );
    // The snapshot the gap recovery reads reports the session busy.
    set_runtime(&mock, "running");
    *mock.session_cursor.lock().expect("cursor lock") = "9.4".to_owned();
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
    mock.push("reset", &serde_json::json!({"sessionId": SESSION}));

    // A real wait mid-gap surfaces on the same stream — and is the
    // sentinel proving the gap reset was consumed without a marker.
    observe_busy_gap(&mock, &mut outputs).await;

    // Idle — the pending gap resolves: one marker, before the
    // runtime's own counts.
    set_runtime(&mock, "idle");
    mock.push_indexed(
        "runtime.changed",
        Some("9.6"),
        &runtime_frame("idle", &serde_json::json!({})),
    );
    let prompts = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { retained_prompts },
            ..
        } => Some(*retained_prompts),
        SessionOutput::Fatal { error } => panic!("the gap killed the driver: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(prompts, 1);

    // A second idle — and a turn close after — never double the sync.
    // The sentinel turn's start is the bounded wait: the stream's
    // order proves every earlier frame was already consumed.
    mock.push_indexed(
        "runtime.changed",
        Some("9.7"),
        &runtime_frame("idle", &serde_json::json!({})),
    );
    mock.push_indexed(
        "session_turn",
        Some("9.8"),
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "none", "outcome": "completed"}),
        ),
    );
    mock.push_indexed(
        "session_turn",
        Some("9.10"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-2"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "t-2" => Some(()),
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { .. },
            ..
        } => panic!("one gap syncs once"),
        _ => None,
    })
    .await;
    let _ = session.shutdown().await;
}

/// May publishes `idle` BEFORE the pre-gap turn's `done`/`end` — a busy
/// gap's idle resolves the sync, and the terminal frames that follow
/// for the removed turn never re-create it nor emit a second marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_sync_the_late_done_and_end_never_recreate_a_turn() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_session_db(&dir.path().join(".may").join("history.db"), SESSION, 1);
    set_runtime(&mock, "running");
    *mock.session_cursor.lock().expect("cursor lock") = "9.4".to_owned();
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;

    // The pre-gap turn was open when the stream reported the gap.
    mock.push_indexed(
        "session_turn",
        Some("8.9"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-1"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "t-1" => Some(()),
        _ => None,
    })
    .await;
    // An explicit empty `id:` — SSE last-event-id is sticky, and the
    // indexed frames above would otherwise lend it theirs.
    mock.push_indexed(
        "reset",
        Some(""),
        &serde_json::json!({"sessionId": SESSION}),
    );

    // The gap is genuinely busy first — a real wait surfaces while
    // no marker may yet. The daemon then publishes idle before the
    // turn's terminal frames, exactly its real order: the fresh read
    // at the recheck now reports idle.
    observe_busy_gap(&mock, &mut outputs).await;
    set_runtime(&mock, "idle");
    mock.push_indexed(
        "runtime.changed",
        Some("9.6"),
        &runtime_frame("idle", &serde_json::json!({})),
    );
    let prompts = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { retained_prompts },
            ..
        } => Some(*retained_prompts),
        SessionOutput::Fatal { error } => panic!("the gap killed the driver: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(prompts, 1);

    // The pre-gap turn's terminal frames arrive late, indexed past the
    // watermark — still the lost stretch's leftovers: no terminal is
    // synthesized for them, no second sync.
    mock.push_indexed(
        "session_turn",
        Some("9.7"),
        &turn_frame("done", &serde_json::json!({
            "turnId": "t-1",
            "assistant": {"stats": {"promptTokens": 1, "completionTokens": 1, "contextWindow": 100}}
        })),
    );
    mock.push_indexed(
        "session_turn",
        Some("9.8"),
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t-1", "outcome": "completed"}),
        ),
    );
    // The next real turn is the sentinel — everything before it was
    // consumed, and only one marker ever fired.
    mock.push_indexed(
        "session_turn",
        Some("9.10"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-2"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "t-2" => Some(()),
        SessionOutput::Event {
            event:
                HarnessEvent::TurnCompleted { turn_id, .. }
                | HarnessEvent::TurnFailed { turn_id, .. },
        } if turn_id == "t-1" => panic!("the pre-gap turn's terminal was synthesized"),
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { .. },
            ..
        } => panic!("one gap syncs once"),
        _ => None,
    })
    .await;
    let _ = session.shutdown().await;
}

/// An idle snapshot resolves the gap at once — the turn that was open
/// client-side is removed; its stale `done`/`end` afterwards are the
/// leftover stretch's orphans, never a completed turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_sync_an_idle_gap_suppresses_the_stale_terminal() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_session_db(&dir.path().join(".may").join("history.db"), SESSION, 1);
    *mock.session_cursor.lock().expect("cursor lock") = "9.4".to_owned();
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
    mock.push_indexed(
        "session_turn",
        Some("8.8"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-1"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "t-1" => Some(()),
        _ => None,
    })
    .await;

    // An explicit empty `id:` — SSE last-event-id is sticky, and the
    // indexed frames above would otherwise lend it theirs.
    mock.push_indexed(
        "reset",
        Some(""),
        &serde_json::json!({"sessionId": SESSION}),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { .. },
            ..
        } => Some(()),
        SessionOutput::Fatal { error } => panic!("the gap killed the driver: {error}"),
        _ => None,
    })
    .await;

    // Stale terminals for the removed turn — suppressed, not emitted.
    mock.push_indexed(
        "session_turn",
        Some("9.5"),
        &turn_frame("done", &serde_json::json!({
            "turnId": "t-1",
            "assistant": {"stats": {"promptTokens": 1, "completionTokens": 1, "contextWindow": 100}}
        })),
    );
    mock.push_indexed(
        "session_turn",
        Some("9.6"),
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t-1", "outcome": "completed"}),
        ),
    );
    mock.push_indexed(
        "session_turn",
        Some("9.7"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-2"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "t-2" => Some(()),
        SessionOutput::Event {
            event:
                HarnessEvent::TurnCompleted { turn_id, .. }
                | HarnessEvent::TurnFailed { turn_id, .. },
        } if turn_id == "t-1" => panic!("the stale terminal escaped"),
        _ => None,
    })
    .await;
    let _ = session.shutdown().await;
}

/// A real disconnect after the sync resubscribes at the watermark —
/// `?after=9.4`, one live subscriber, and the resubscribe's `All`
/// invalidation through the shared debounce. The next turn on the new
/// stream completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_history_sync_a_disconnect_resumes_at_the_watermark() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_session_db(&dir.path().join(".may").join("history.db"), SESSION, 1);
    *mock.session_cursor.lock().expect("cursor lock") = "9.4".to_owned();
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
    mock.push("reset", &serde_json::json!({"sessionId": SESSION}));
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { .. },
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    // The sync's own `All` lands through the debounce first — then
    // drop the subscriber: the stream ends and the driver resubscribes.
    let all = |output: &SessionOutput| match output {
        SessionOutput::Event {
            event:
                HarnessEvent::MayWorkChanged {
                    section: flyco_core::may::MayWorkSection::All,
                },
            ..
        } => Some(()),
        _ => None,
    };
    wait_for(&mut outputs, all).await;
    mock.live.lock().expect("live lock").clear();
    wait_for(&mut outputs, all).await;
    let opens = mock.requests_to("GET", "/api/sessions/mock-session-1/events");
    let last = opens.last().expect("the resubscribe");
    assert!(
        last.path.contains("after=9.4"),
        "the resubscribe names the watermark: {}",
        last.path
    );
    assert_eq!(mock.live.lock().expect("live lock").len(), 1);
    mock.push_indexed(
        "session_turn",
        Some("9.9"),
        &turn_frame("start", &serde_json::json!({"turnId": "t-9"})),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnStarted { turn_id },
        } if turn_id == "t-9" => Some(()),
        _ => None,
    })
    .await;
    mock.push_indexed(
        "session_turn",
        Some("9.10"),
        &turn_frame(
            "end",
            &serde_json::json!({"turnId": "t-9", "outcome": "completed"}),
        ),
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::TurnCompleted { turn_id, .. },
        } if turn_id == "t-9" => Some(()),
        _ => None,
    })
    .await;
    let _ = session.shutdown().await;
}

/// A reset naming another session is a protocol failure too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_rewind_a_reset_for_another_session_is_fatal() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    seed_history_db(
        &dir.path().join(".may").join("history.db"),
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
         VALUES ('mock-session-1', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
    );
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Started { .. } => Some(()),
        _ => None,
    })
    .await;
    mock.push_indexed(
        "reset",
        Some("1.9"),
        &serde_json::json!({"sessionId": "another-session"}),
    );
    let fatal = wait_for(&mut outputs, |output| match output {
        SessionOutput::Fatal { error } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert!(fatal.contains("another session"), "{fatal}");
    let _ = session.shutdown().await;
}

/// The handoff the May import tests carry — `local-name` is a session
/// the LOCAL daemon named, never a remote lookup.
fn may_handoff(source: &str) -> flyco_core::HandoffView {
    flyco_core::HandoffView {
        harness: flyco_core::HarnessKind::May,
        session_id: source.to_owned(),
        base_commit: String::new(),
        patch_sha256: String::new(),
        has_transcript: true,
    }
}

/// An upload the import tests carry — a `history` dump naming `source`,
/// two committed user prompts, one assistant answer, and one stored
/// file the first prompt attaches.
fn import_dump(source: &str) -> Vec<u8> {
    let mut out = Vec::new();
    serde_json::to_writer(
        &mut out,
        &serde_json::json!({
            "type": "history", "applied_seq": -1, "updated_at": "u",
            "source_session": source,
        }),
    )
    .expect("header serializes");
    out.push(b'\n');
    let attachments = stored_attachments(source, &["a.txt"]);
    let mut first = serde_json::json!({
        "type": "message", "role": "user", "content": "x", "timestamp": "t",
    });
    first["attachments"] = serde_json::Value::String(attachments.to_string());
    serde_json::to_writer(&mut out, &first).expect("first serializes");
    out.push(b'\n');
    for record in [
        serde_json::json!({"type":"message","role":"assistant","content":"y","timestamp":"t"}),
        serde_json::json!({"type":"message","role":"recap","content":"r","timestamp":"t"}),
        serde_json::json!({"type":"message","role":"turn_end","content":"e","timestamp":"t"}),
        serde_json::json!({"type":"message","role":"user","content":"z","timestamp":"t"}),
        serde_json::json!({"type":"entry","seq":1,"message_blob":"QUFB","committed_at":"t"}),
    ] {
        serde_json::to_writer(&mut out, &record).expect("record serializes");
        out.push(b'\n');
    }
    out.extend_from_slice(file_line("a.txt", b"imported bytes").as_bytes());
    out
}

/// A started harness with a handoff view and the fake control plane —
/// the destination `.may/history.db` is seeded with the row the mock's
/// `create_session` will mint.
async fn handoff_started(
    dir: &ScratchDir,
    home: &Path,
    mock: &Arc<MockMay>,
    control: &ControlFake,
    resume_session_id: Option<&str>,
    extra_seed: &str,
) -> (Started<MaySession>, ListenGuard) {
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
    seed_history_db(
        &db,
        &format!(
            "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)\
             VALUES ('mock-session-1', NULL, 0, 0, 0, 't0', 't0');\n{extra_seed}"
        ),
    );
    let socket = test_socket(home);
    let listener = mock.listen(&socket);
    let program = stub_program(home);
    let mut config = may_config(home, &program);
    config.socket = Some(socket);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let api = HttpControlApi::new(
        control.url.clone(),
        flyco_core::id::SessionId::generate(),
        "test-token".to_owned(),
    );
    let harness = MayHarness::new(config, mount, None, Some(api))
        .with_handoff(Some(may_handoff("local-name")));
    let request = StartRequest {
        workdir: dir.path().join("work"),
        resume_session_id: resume_session_id.map(str::to_owned),
        additional_directories: Vec::new(),
    };
    (
        harness.start(request).await.expect("the session starts"),
        listener,
    )
}

/// A local native resume: the uploaded dump imports under the fresh id
/// the daemon minted — the source name is never looked up, the file
/// lands byte-exact, the destination's own checkpoint is flushed before
/// `Started`, and the sync marker follows `Started` before any runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_handoff_imports_under_a_fresh_id() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let dump = import_dump("local-name");
    // An empty stream, an upload waiting: the transcript is read, the
    // dump's body never poses as checkpoint chunks.
    let control = control_fake_with_handoff(0, Bytes::new(), Some(Bytes::from(dump)));
    let mock = MockMay::new();
    // A session named `local-name` exists on the local daemon — the
    // import must never look it up as a remote.
    mock.known
        .lock()
        .expect("known lock")
        .push("local-name".to_owned());
    let (started, _listener) = handoff_started(&dir, &home, &mock, &control, None, "").await;
    // The destination's own checkpoint rode the stream BEFORE start
    // returned: one PUT at batch 0, already done.
    let puts: Vec<String> = control
        .requests
        .lock()
        .expect("requests")
        .iter()
        .filter(|(path, _)| path.contains("/batches/"))
        .map(|(path, _)| path.clone())
        .collect();
    assert_eq!(puts.len(), 1, "one seeded upload at start: {puts:?}");
    assert!(puts[0].ends_with("/batches/0"));
    let mut outputs = started.outputs;
    let session = started.session;
    assert_eq!(session.daemon_session_id(), "mock-session-1");

    // `local-name` is a name the local daemon knows — never a remote
    // lookup: the mock saw a CREATE, never a GET on the source name.
    assert!(
        mock.requests_to("GET", "/api/sessions/local-name")
            .is_empty(),
        "the local id was looked up"
    );
    assert_eq!(mock.created.lock().expect("created").len(), 1);
    // The upload itself was fetched exactly once, on the daemon scope.
    let gets = control
        .requests
        .lock()
        .expect("requests")
        .iter()
        .filter(|(path, _)| path.contains("handoff/transcript"))
        .count();
    assert_eq!(gets, 1, "the transcript is fetched once");

    // `Started` first, then one `MayHistorySynced{2}` — before the
    // runtime lands — never a `MayRewound`, never a synthesized user
    // message.
    await_started(&mut outputs).await;
    let next = tokio::time::timeout(Duration::from_secs(5), outputs.recv())
        .await
        .expect("the marker deadline")
        .expect("the marker lands");
    assert!(
        matches!(
            next,
            SessionOutput::Event {
                event: HarnessEvent::MayHistorySynced {
                    retained_prompts: 2
                }
            }
        ),
        "the import marker did not follow Started: {next:?}"
    );

    // The committed file restored byte-exact under the NEW id — the
    // display name `f0` is not the leaf.
    let bytes =
        std::fs::read(files_dir(&home, "mock-session-1").join("a.txt")).expect("a.txt lands");
    assert!(bytes == b"imported bytes");
}

/// Uploads that are not the handoff's own portable dump — a wrong
/// source, a foreign record kind, a private role, an empty body — fail
/// the open before a session exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_handoff_rejects_a_dishonest_dump() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let mock = MockMay::new();
    let db = home.join(".may").join("history.db");
    std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
    seed_history_db(
        &db,
        "INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at) VALUES ('mock-session-1', NULL, 0, 0, 0, 't0', 't0');",
    );

    for (name, dump) in [
        ("a dump naming another session", import_dump("other-name")),
        ("a modes record", {
            let mut d = import_dump("local-name");
            d.extend_from_slice(b"{\"type\":\"flyco_modes\",\"data\":{}}\n");
            d
        }),
        ("a private role", {
            let mut d = import_dump("local-name");
            d.extend_from_slice(
                b"{\"type\":\"message\",\"role\":\"hidden_context\",\"content\":\"x\",\"timestamp\":\"t\"}\n",
            );
            d
        }),
        ("no committed prompts", {
            let mut out = Vec::new();
            serde_json::to_writer(
                &mut out,
                &serde_json::json!({
                    "type": "history", "applied_seq": -1, "updated_at": "u",
                    "source_session": "local-name",
                }),
            )
            .expect("header serializes");
            out.push(b'\n');
            out
        }),
        ("an empty body", Vec::new()),
        ("a SQLite database", b"SQLite format 3\x00".to_vec()),
    ] {
        let control = control_fake(0, Bytes::from(dump));
        let socket = test_socket(&home);
        let listener = mock.listen(&socket);
        let program = stub_program(&home);
        let mut config = may_config(&home, &program);
        config.socket = Some(socket);
        let mount = Mount::new(
            FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
            Vec::new(),
            false,
        );
        let api = HttpControlApi::new(
            control.url.clone(),
            flyco_core::id::SessionId::generate(),
            "test-token".to_owned(),
        );
        let harness = MayHarness::new(config, mount, None, Some(api))
            .with_handoff(Some(may_handoff("local-name")));
        assert!(
            harness
                .start(StartRequest {
                    workdir: dir.path().join("work"),
                    resume_session_id: None,
                    additional_directories: Vec::new(),
                })
                .await
                .is_err(),
            "{name} was accepted"
        );
        drop(listener);
    }
    assert_eq!(
        mock.created.lock().expect("created").len(),
        0,
        "a dishonest dump created a session"
    );
}

/// A checkpoint already committed to the stream wins over the upload —
/// the handoff's transcript is never fetched; the ordinary
/// machine-change restore still syncs the winner's prompt count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_a_committed_checkpoint_wins_over_the_upload() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    // A peer's complete snapshot already rides the stream — one batch
    // of chunk records — so the upload is never read.
    let body = checkpoint::chunk_lines(&import_dump("peer-machine")).concat();
    let control = control_fake_with_handoff(1, Bytes::from(body), None);
    let mock = MockMay::new();
    let (started, _listener) = handoff_started(&dir, &home, &mock, &control, None, "").await;
    let mut outputs = started.outputs;
    assert_eq!(started.session.daemon_session_id(), "mock-session-1");
    await_started(&mut outputs).await;
    // The handoff still syncs the timeline — the winner's two prompts.
    let next = tokio::time::timeout(Duration::from_secs(5), outputs.recv())
        .await
        .expect("the marker deadline")
        .expect("the marker lands");
    assert!(
        matches!(
            next,
            SessionOutput::Event {
                event: HarnessEvent::MayHistorySynced {
                    retained_prompts: 2
                }
            }
        ),
        "the winning snapshot syncs two prompts: {next:?}"
    );
    // The upload was never fetched.
    assert!(
        control
            .requests
            .lock()
            .expect("requests")
            .iter()
            .all(|(path, _)| !path.contains("handoff/transcript")),
        "the committed snapshot won; the upload stayed unread"
    );
    // And the peer's history landed under the fresh id.
    assert_eq!(
        history_rows(
            &home.join(".may/history.db"),
            "SELECT id FROM messages WHERE session_id='mock-session-1' AND role='user'",
        )
        .len(),
        2,
        "the winning snapshot's prompts restored"
    );
}

/// A recorded resume id always wins over the handoff — no import, no
/// upload fetch; the idle reattach still syncs the seeded prompt count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_a_recorded_id_never_replays_the_handoff() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let control = control_fake_with_handoff(0, Bytes::new(), None);
    let mock = MockMay::new();
    // The remote already knows this conversation — the resume finds
    // it, the handoff never runs; and the local store kept the
    // committed prompts of an earlier import — the reattach syncs that
    // real count, not the upload's.
    mock.known
        .lock()
        .expect("known lock")
        .push("mock-session-1".to_owned());
    let (started, _listener) = handoff_started(
        &dir,
        &home,
        &mock,
        &control,
        Some("mock-session-1"),
        "INSERT INTO messages (session_id, role, content, timestamp)\
         VALUES ('mock-session-1', 'user', 'one', 't'), ('mock-session-1', 'user', 'two', 't'),\
                ('mock-session-1', 'assistant', 'a', 't');",
    )
    .await;
    let mut outputs = started.outputs;
    assert_eq!(started.session.daemon_session_id(), "mock-session-1");
    await_started(&mut outputs).await;
    let next = tokio::time::timeout(Duration::from_secs(5), outputs.recv())
        .await
        .expect("the marker deadline")
        .expect("the marker lands");
    assert!(
        matches!(
            next,
            SessionOutput::Event {
                event: HarnessEvent::MayHistorySynced {
                    retained_prompts: 2
                }
            }
        ),
        "a recorded reattach syncs the seeded count: {next:?}"
    );
    assert!(
        mock.created.lock().expect("created").is_empty(),
        "the recorded id opened; nothing was created"
    );
    assert!(
        control
            .requests
            .lock()
            .expect("requests")
            .iter()
            .all(|(path, _)| !path.contains("handoff/transcript")),
        "the handoff was never read"
    );
    // The import's restore wrote nothing — the seed's rows are the
    // only ones, untouched.
    assert_eq!(
        history_rows(
            &home.join(".may/history.db"),
            "SELECT id FROM messages WHERE session_id='mock-session-1' AND role='user'",
        )
        .len(),
        2,
        "the recorded session kept its own rows, unchanged"
    );
}

/// A recorded session that is NOT quiet never syncs — the real
/// approval the busy runtime carries is delivered instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_a_busy_recorded_session_keeps_its_waits() {
    let dir = ScratchDir::new();
    let home = dir.path().to_owned();
    let control = control_fake_with_handoff(0, Bytes::new(), None);
    let mock = MockMay::new();
    mock.known
        .lock()
        .expect("known lock")
        .push("mock-session-1".to_owned());
    *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
        "state": "running",
        "planState": "disabled",
        "executionMode": {"mode": "standard"},
        "fusionActiveAgent": null,
        "yolo": false,
        "memoryOff": false,
        "truman": null,
        "waitingPermission": {
            "id": "perm-1",
            "mode": "script",
            "script": "ls -l"
        }
    });
    let (started, _listener) =
        handoff_started(&dir, &home, &mock, &control, Some("mock-session-1"), "").await;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    // The approval is delivered; no marker came before it.
    wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayHistorySynced { .. },
        } => panic!("a busy session never syncs history"),
        SessionOutput::ApprovalRequest { .. } => Some(()),
        _ => None,
    })
    .await;
    assert!(
        control
            .requests
            .lock()
            .expect("requests")
            .iter()
            .all(|(path, _)| !path.contains("handoff/transcript")),
        "a recorded reattach never reads the upload"
    );
}

/// A scratch harness under a `local-name` handoff — the open MUST
/// fail, nothing may be created, and no batch may be uploaded.
async fn rejected_handoff(dir: &ScratchDir, control: &ControlFake, mock: &Arc<MockMay>) {
    let (home, _db) = scratch_may_at(dir.path(), SESSION);
    let socket = test_socket(&home);
    let listener = mock.listen(&socket);
    let program = stub_program(&home);
    let mut config = may_config(&home, &program);
    config.socket = Some(socket);
    let mount = Mount::new(
        FlycoServer::of_socket(&dir.path().join("broker.sock")).expect("mount"),
        Vec::new(),
        false,
    );
    let api = HttpControlApi::new(
        control.url.clone(),
        flyco_core::id::SessionId::generate(),
        "test-token".to_owned(),
    );
    let harness = MayHarness::new(config, mount, None, Some(api))
        .with_handoff(Some(may_handoff("local-name")));
    assert!(
        harness
            .start(StartRequest {
                workdir: dir.path().join("work"),
                resume_session_id: None,
                additional_directories: Vec::new(),
            })
            .await
            .is_err(),
        "the handoff was accepted"
    );
    assert!(
        mock.created.lock().expect("created").is_empty(),
        "a session was created for a rejected import"
    );
    assert!(
        control
            .requests
            .lock()
            .expect("requests")
            .iter()
            .all(|(path, _)| !path.starts_with("PUT ")),
        "the upload never POSTed"
    );
    drop(listener);
}

/// A stream whose count and body disagree — batches named with an
/// empty body or a body with no count — fails closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_a_stream_count_disagreement_fails_closed() {
    let dir = ScratchDir::new();
    let mock = MockMay::new();
    // Batches 0 with a nonzero body is malformed, never "the dump".
    let control = control_fake_with_handoff(
        0,
        Bytes::from_static(b"not-chunks"),
        Some(Bytes::from(import_dump("local-name"))),
    );
    rejected_handoff(&dir, &control, &mock).await;
}

/// A handoff whose transcript is not there — the manifest promised a
/// body storage does not hold — fails before a session exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn may_import_a_missing_transcript_never_posts() {
    let dir = ScratchDir::new();
    let mock = MockMay::new();
    // Empty stream, no upload: the transcript GET answers 404.
    let control = control_fake_with_handoff(0, Bytes::new(), None);
    rejected_handoff(&dir, &control, &mock).await;
}

// ── Profiles ────────────────────────────────────────────────

/// Seeds the profile store the session sits in: two local profiles
/// (`prof-1` the session's own, `prof-2` another) plus a container
/// `prof-3`, one folder on `prof-1` and the session in `regular`.
/// A change request that must refuse — `true` when it does.
async fn refused_change(
    actions: &crate::harness::may::MayActions,
    revision: String,
    change: flyco_core::may::MayScheduleChange,
) -> bool {
    matches!(
        workspace_request(
            actions,
            WorkspaceRequest::ChangeSchedule {
                revision,
                change: Box::new(change),
            },
        )
        .await
        .expect("change"),
        MayReply::Refused { .. }
    )
}

/// A create request's draft, independent of the listing revision.
fn create_change(
    name: &str,
    trigger: flyco_core::may::MayScheduleTrigger,
    script: &str,
) -> flyco_core::may::MayScheduleChange {
    flyco_core::may::MayScheduleChange::Create {
        draft: flyco_core::may::MayScheduleDraft {
            name: name.to_owned(),
            trigger,
            script: flyco_core::may::MayScript::Inline {
                text: script.to_owned(),
            },
            timeout_secs: 300,
            needs_network: false,
        },
    }
}

/// The typed schedules sheet — panics unless the reply is the sheet.
async fn schedules_sheet(
    actions: &crate::harness::may::MayActions,
) -> (
    String,
    String,
    Vec<flyco_core::may::MaySchedule>,
    Option<flyco_core::may::MayWebhook>,
) {
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Schedules {
                revision,
                profile,
                tasks,
                webhook,
            },
    } = workspace_request(actions, WorkspaceRequest::Schedules)
        .await
        .expect("schedules")
    else {
        panic!("schedules view");
    };
    (revision, profile, tasks, webhook)
}

/// The session→profile binding every schedule action needs.
fn seed_schedule_session(mock: &MockMay, profile: &str) {
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert(SESSION.to_owned(), profile.to_owned());
}

/// One `GET /api/tasks` row — the native `TaskRow` shape.
fn task_json(
    id: &str,
    profile: &str,
    name: &str,
    trigger: &serde_json::Value,
    script: &str,
    approved: bool,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "profileId": profile, "sessionId": SESSION,
        "name": name,
        "trigger": trigger,
        "scriptInline": script, "needsNetwork": false, "timeoutSecs": 300,
        "approved": approved, "enabled": true,
        "lastRunAt": null, "lastRunStatus": null, "lastRunOutput": null,
        "createdAt": "1", "updatedAt": "1",
    })
}

fn seed_profiles(mock: &MockMay) {
    *mock.profiles.lock().expect("profiles lock") = vec![
        serde_json::json!({
            "id": "prof-1",
            "name": "Daily",
            "slug": "daily",
            "icon": "🏠",
            "environment": {"type": "local"},
            "locationAware": false,
            "pinnedLimit": 10,
            "sortOrder": 0,
        }),
        serde_json::json!({
            "id": "prof-2",
            "name": "Other",
            "environment": {"type": "local"},
            "locationAware": true,
            "pinnedLimit": 10,
            "sortOrder": 1,
        }),
        serde_json::json!({
            "id": "prof-3",
            "name": "Isolated",
            "environment": {"type": "container", "containerId": "ctr-9"},
            "locationAware": false,
            "pinnedLimit": 10,
            "sortOrder": 2,
        }),
    ];
    *mock.listings.lock().expect("listings lock") = serde_json::json!({
        "prof-1": {
            "pinned": [{
                "type": "folder",
                "id": "fold-1",
                "name": "reviews",
                "sort_order": 0,
                "sessions": [{
                    "id": "foreign-9",
                    "title": "someone else",
                    "pinned": true,
                    "archived": false,
                    "folder_id": "fold-1",
                    "profile_id": "prof-1",
                    "content_preview": "hidden preview text",
                }]
            }],
            "regular": [{
                "id": "mock-session-1",
                "title": "the live one",
                "pinned": false,
                "archived": false,
                "folder_id": null,
                "profile_id": "prof-1",
            }],
            "archived": [],
        },
        "prof-2": {
            "pinned": [],
            "regular": [{
                "id": "foreign-2",
                "title": "another user row",
                "pinned": false,
                "archived": false,
                "folder_id": null,
                "profile_id": "prof-2",
            }],
            "archived": [],
        },
    });
    mock.session_profiles
        .lock()
        .expect("session profiles lock")
        .insert("mock-session-1".to_owned(), "prof-1".to_owned());
}

#[tokio::test]
async fn may_workspace_mcp_reconnect_checks_exact_mount_and_redacts_the_source() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let source = serde_json::json!({
        "kind":"process","command":std::env::current_exe().expect("exe"),
        "args":["mcp","--socket",dir.path().join("broker.sock")]
    });
    *mock.servers.lock().expect("servers") = vec![
        serde_json::json!({"name":"flyco","source":source,"status":{"state":"error","message":"private-error"}}),
        serde_json::json!({"name":"extra","source":{"kind":"url","url":"https://example.org/private"},"status":{"state":"disconnected"}}),
    ];
    let result = workspace_request(&actions, WorkspaceRequest::Mcp)
        .await
        .expect("read");
    let encoded = serde_json::to_string(&result).expect("encode");
    for excluded in ["private", "broker.sock", "extra"] {
        assert!(!encoded.contains(excluded));
    }
    let MayReply::Workspace {
        view: MayWorkspaceView::Mcp { revision, servers },
    } = result
    else {
        panic!("MCP view")
    };
    assert_eq!(servers[0].status, MayMcpStatus::Error);
    let reconnect = |name: &str| WorkspaceRequest::ReconnectMcp {
        name: name.to_owned(),
        revision: revision.clone(),
    };
    assert!(
        workspace_request(&actions, reconnect("extra"))
            .await
            .is_err()
    );
    mock.servers.lock().expect("servers")[0]["source"]["args"] = serde_json::json!(["other"]);
    assert!(
        workspace_request(&actions, reconnect("flyco"))
            .await
            .is_err()
    );
    let MayReply::Workspace {
        view: MayWorkspaceView::Mcp {
            revision: changed,
            servers,
        },
    } = workspace_request(&actions, WorkspaceRequest::Mcp)
        .await
        .expect("changed listing")
    else {
        panic!("MCP view")
    };
    assert_eq!(servers[0].status, MayMcpStatus::Unavailable);
    assert!(
        workspace_request(
            &actions,
            WorkspaceRequest::ReconnectMcp {
                name: "flyco".to_owned(),
                revision: changed
            }
        )
        .await
        .is_err()
    );
    mock.servers.lock().expect("servers")[0]["source"] = source;
    let reply = workspace_request(&actions, reconnect("flyco"))
        .await
        .expect("reconnect");
    assert!(
        matches!(reply, MayReply::Workspace { view: MayWorkspaceView::Mcp { servers, .. } } if servers[0].status == MayMcpStatus::Connected { tool_count: 3 })
    );
    let calls = mock.requests_to("POST", "/api/mcp");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/api/mcp/flyco/reconnect");
}

async fn choose_acp_options(actions: &MayActions, revision: &str) -> MayAcpDraft {
    let mut draft = MayAcpDraft {
        name: "reviewer".to_owned(),
        command: "agent".to_owned(),
        args: vec!["acp".to_owned(), "private argument".to_owned()],
        model: None,
        mode: None,
    };
    let connect = |draft: &MayAcpDraft| WorkspaceRequest::ConnectAcp {
        revision: revision.to_owned(),
        draft: Box::new(draft.clone()),
    };
    for kind in [
        MayAcpChoiceKind::ModelRequired,
        MayAcpChoiceKind::ModeRequired,
    ] {
        let reply = workspace_request(actions, connect(&draft))
            .await
            .expect("choice");
        assert!(
            !serde_json::to_string(&reply)
                .expect("encode")
                .contains("private")
        );
        let MayReply::AcpChoice { choice } = reply else {
            panic!("choice")
        };
        assert_eq!(choice.code, kind);
        match kind {
            MayAcpChoiceKind::ModelRequired => draft.model = choice.valid.first().cloned(),
            MayAcpChoiceKind::ModeRequired => draft.mode = choice.valid.first().cloned(),
        }
    }
    draft
}

#[tokio::test]
async fn may_workspace_acp_choices_are_private_and_disconnect_is_revision_bound() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let MayReply::Workspace {
        view: MayWorkspaceView::Acp {
            revision, detected, ..
        },
    } = workspace_request(&actions, WorkspaceRequest::Acp)
        .await
        .expect("discovery")
    else {
        panic!("ACP view")
    };
    assert_eq!(detected[0].command, "agent");
    let draft = choose_acp_options(&actions, &revision).await;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ConnectAcp {
            revision: revision.clone(),
            draft: Box::new(draft.clone()),
        },
    )
    .await
    .expect("connect");
    assert!(
        !serde_json::to_string(&reply)
            .expect("encode")
            .contains("private")
    );
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Acp {
                revision: next,
                connected,
                ..
            },
    } = reply
    else {
        panic!("connected")
    };
    assert_eq!(connected[0].name, "reviewer");
    let posts = mock.requests_to("POST", "/api/acp-agents");
    assert_eq!(posts.len(), 3);
    assert_eq!(
        json_body(&posts[2].body),
        serde_json::json!({"name":"reviewer","command":"agent","args":["acp","private argument"],"model":"small","mode":"review"})
    );
    let disconnect = |rev: &str| WorkspaceRequest::DisconnectAcp {
        revision: rev.to_owned(),
        name: "reviewer".to_owned(),
    };
    assert!(
        workspace_request(&actions, disconnect(&revision))
            .await
            .is_err()
    );
    assert!(matches!(
        workspace_request(
            &actions,
            WorkspaceRequest::ConnectAcp {
                revision: next.clone(),
                draft: Box::new(draft)
            }
        )
        .await
        .expect("duplicate"),
        MayReply::Refused { .. }
    ));
    let reply = workspace_request(&actions, disconnect(&next))
        .await
        .expect("disconnect");
    assert!(
        matches!(reply, MayReply::Workspace { view: MayWorkspaceView::Acp { connected, .. } } if connected.is_empty())
    );
    assert_eq!(
        mock.requests_to("DELETE", "/api/acp-agents/reviewer").len(),
        1
    );
}

#[tokio::test]
async fn may_workspace_acp_config_refuses_symlinks_on_restart() {
    let dir = ScratchDir::new();
    let home = dir.path();
    let other = home.join("outside.toml");
    std::fs::write(&other, "").expect("valid empty TOML");
    std::fs::create_dir_all(home.join(".may")).expect("home");
    std::os::unix::fs::symlink(&other, home.join(".may/config.toml")).expect("link");
    assert!(settings::saved(home, None).await.is_err());
}

#[tokio::test]
async fn may_workspace_acp_restart_preserves_connections_but_not_grants_or_provider() {
    let dir = ScratchDir::new();
    let home = dir.path();
    let path = home.join(".may/config.toml");
    std::fs::create_dir_all(home.join(".may")).expect("home");
    let previous = serde_json::json!({
        "provider":{"unmanaged":{"api_key":"old-key"}},
        "max_iterations":22, "sandbox":{"command_priority":"low","job_pool_size":3},
        "preferences":{"network_policy":{"mode":"allow_list","hosts":["*.work.test"]}},
        "recap":{"auto":false,"idle_minutes":16}, "sessions":{"recent_hours":72},
        "suggestions":{"enabled":false}, "remote_access":{"enabled":true},
        "experimental":{"swarm_mention_wake_limit":42},
        "acp_agents":{"reviewer":{"command":"agent","args":["a b"],"model":"small","mode":"review",
            "description":"Review patches", "env":{"TOKEN":"private"}, "grants":["/secret"]}},
        "ssh_servers":[{"name":"build","target":"ssh://ops@builder.example:2222","platform":{"os":"Linux","arch":"arm64"}}],
    });
    std::fs::write(&path, toml::to_string(&previous).expect("config")).expect("write");
    let (_mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let config: toml::Value =
        toml::from_str(&std::fs::read_to_string(path).expect("config")).expect("toml");
    let saved = &config["acp_agents"]["reviewer"];
    assert_eq!(saved["args"][0].as_str(), Some("a b"));
    assert_eq!(saved["mode"].as_str(), Some("review"));
    // The typed server row reserializes in its native `ssh://` form.
    assert_eq!(
        config["ssh_servers"][0]["target"].as_str(),
        Some("ssh://ops@builder.example:2222")
    );
    assert_eq!(
        config["ssh_servers"][0]["platform"]["arch"].as_str(),
        Some("arm64")
    );
    assert!(saved.get("grants").is_none() && saved.get("env").is_none());
    assert!(config["provider"].get("unmanaged").is_none());
    assert!(config["provider"].get("flyco").is_some());
    assert_eq!(config["sandbox"]["job_pool_size"].as_integer(), Some(3));
    assert_eq!(
        config["preferences"]["network_policy"]["hosts"][0].as_str(),
        Some("*.work.test")
    );
    assert_eq!(config["max_iterations"].as_integer(), Some(22));
    assert_eq!(config["recap"]["idle_minutes"].as_integer(), Some(16));
    assert_eq!(config["sessions"]["recent_hours"].as_integer(), Some(72));
    assert_eq!(config["suggestions"]["enabled"].as_bool(), Some(false));
    assert!(config.get("remote_access").is_none());
    assert_eq!(
        config["experimental"]["swarm_mention_wake_limit"].as_integer(),
        Some(0)
    );
}

#[tokio::test]
async fn may_workspace_settings_round_trip_without_relaying_the_managed_document() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let before = mock.settings.lock().expect("settings").clone();
    let reply = workspace_request(&actions, WorkspaceRequest::Settings)
        .await
        .expect("settings");
    let encoded = serde_json::to_string(&reply).expect("encode");
    for hidden in ["private-login", "127.0.0.1", "mock-model", "hasApiKey"] {
        assert!(!encoded.contains(hidden));
    }
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Settings {
                revision,
                provider,
                mut settings,
            },
    } = reply
    else {
        panic!("settings")
    };
    assert_eq!(provider, flyco_core::ModelProvider::OpenAi);
    let mut injected = serde_json::to_value(&settings).expect("encode");
    injected["providers"] = serde_json::json!([]);
    assert!(serde_json::from_value::<flyco_core::may::MaySettings>(injected).is_err());
    settings.max_iterations = 25;
    settings.preferences.network_policy_mode = flyco_core::may::settings::NetworkMode::AllowList;
    settings.preferences.network_policy_hosts = vec![" *.PRIVATE.test ".to_owned()];
    settings.sandbox.job_pool_size = std::num::NonZeroUsize::new(3);
    let save = WorkspaceRequest::SaveSettings { revision, settings };
    assert!(!format!("{save:?}").contains("PRIVATE.test"));
    let reply = workspace_request(&actions, save.clone())
        .await
        .expect("saved");
    let MayReply::Workspace {
        view: MayWorkspaceView::Settings {
            settings, revision, ..
        },
    } = reply
    else {
        panic!("readback")
    };
    assert_eq!(
        settings.preferences.network_policy_hosts,
        ["*.private.test"]
    );
    assert_eq!(settings.max_iterations, 25);
    assert!(matches!(
        workspace_request(&actions, save).await.expect("stale"),
        MayReply::Refused { .. }
    ));
    let posts = mock.requests_to("POST", "/api/config/full");
    assert_eq!(posts.len(), 1);
    let posted = json_body(&posts[0].body);
    for field in ["providers", "models", "remoteAccess", "browser", "stream"] {
        assert_eq!(posted[field], before[field]);
    }
    assert_eq!(posted["sandbox"]["jobPoolSize"], 3);
    let mut changed = settings;
    changed.max_iterations = 18;
    *mock.hold_writes.lock().expect("hold") = true;
    let request = WorkspaceRequest::SaveSettings {
        revision,
        settings: changed,
    };
    assert!(matches!(
        workspace_request(&actions, request).await.expect("no-op"),
        MayReply::Refused { .. }
    ));
    assert_eq!(mock.requests_to("POST", "/api/config/full").len(), 2);
}

#[tokio::test]
async fn may_workspace_settings_refuse_a_hidden_config_change_before_writing() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Settings {
                revision,
                mut settings,
                ..
            },
    } = workspace_request(&actions, WorkspaceRequest::Settings)
        .await
        .expect("read")
    else {
        panic!("settings")
    };
    mock.settings.lock().expect("settings")["browser"]["enabled"] = true.into();
    settings.recap.auto = false;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::SaveSettings { revision, settings },
    )
    .await
    .expect("stale");
    assert!(matches!(reply, MayReply::Refused { .. }));
    assert!(mock.requests_to("POST", "/api/config/full").is_empty());
}

async fn workspace_request(
    actions: &MayActions,
    request: WorkspaceRequest,
) -> Result<MayReply, MayError> {
    let action = MayAction::Workspace { request };
    assert!(action.is_private());
    actions.perform(&action).await
}

#[tokio::test]
async fn may_workspace_access_only_accepts_registered_targets_on_a_local_profile() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    let action = |repo: Option<&str>| MayAction::Workspace {
        request: WorkspaceRequest::Access {
            repo: repo.map(str::to_owned),
        },
    };
    let workspace = crate::workdir::Workspace::new(dir.path().to_path_buf(), None);
    assert!(action(None).is_private());
    assert!(matches!(
        actions
            .perform(&action(None))
            .await
            .expect("missing workspace"),
        MayReply::Refused { .. }
    ));
    for repo in ["/etc", "../outside", "not-registered"] {
        let reply = actions
            .perform_with_workspace(&action(Some(repo)), workspace.clone())
            .await
            .expect("reject");
        assert!(
            matches!(reply,MayReply::Refused { ref message } if message.contains("not in the workspace"))
        );
        assert!(
            !serde_json::to_string(&reply)
                .expect("response")
                .contains(repo)
        );
    }
    mock.session_profiles
        .lock()
        .expect("profiles")
        .insert(SESSION.to_owned(), "prof-3".to_owned());
    let reply = actions
        .perform_with_workspace(&action(None), workspace)
        .await
        .expect("container");
    assert!(matches!(reply,MayReply::Refused { message } if message.contains("host workspace")));
    assert!(
        serde_json::from_value::<WorkspaceRequest>(serde_json::json!({
            "kind":"save_access","profile":"prof-1","root":"/etc","level":"local","revision":"stale"
        }))
        .is_err()
    );
}

/// A secrets request never escapes the attached session: once the
/// session is gone every read and write is refused before the native
/// helper runs — the keyring is never touched.
#[tokio::test]
async fn may_workspace_secrets_require_the_attached_session() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    mock.known.lock().expect("known").clear();
    let target = flyco_core::may::MaySecretRequest {
        scope: MaySecretScope::Session,
        name: "TOKEN".to_owned(),
    };
    for request in [
        WorkspaceRequest::Secrets,
        WorkspaceRequest::SaveSecret {
            revision: "stale".to_owned(),
            target: target.clone(),
            replace: false,
            value: "private-value".to_owned(),
        },
        WorkspaceRequest::RemoveSecret {
            revision: "stale".to_owned(),
            target: target.clone(),
        },
    ] {
        let reply = workspace_request(&actions, request).await.expect("request");
        assert!(
            matches!(reply,MayReply::Refused { ref message } if message == "May session is unavailable."),
            "{reply:?}"
        );
    }
    // A forged session id inside the target or beside the request is
    // rejected at decode — `deny_unknown_fields`, never a keyring read.
    for body in [
        serde_json::json!({"kind":"save_secret","revision":"stale","replace":false,"value":"x",
            "target":{"scope":"session","name":"TOKEN","session":"forged"}}),
        serde_json::json!({"kind":"save_secret","revision":"stale","replace":false,"value":"x",
            "session":"forged","target":{"scope":"session","name":"TOKEN"}}),
    ] {
        assert!(serde_json::from_value::<WorkspaceRequest>(body).is_err());
    }
}

/// The rules sheet: a preview posts exactly the parent's validated
/// profile/model/effort and mutates nothing; a confirmed start binds
/// the snapshot it signed, and a stale revision never reaches it.
#[tokio::test]
async fn may_workspace_rules_imports_only_off_the_signed_snapshot() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    // The parent's model is a catalog companion — the mock's default
    // `flyco::mock-model` is not in the wire catalog.
    mock.models.lock().expect("models lock").insert(
        SESSION.to_owned(),
        format!("flyco::{}", actions.models[0].id),
    );
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert(SESSION.to_owned(), "prof-1".to_owned());
    *mock.rules_sheets.lock().expect("rules sheets") = serde_json::json!({
        "claude": {
            "revision": "native-1", "has_rules": false, "has_global": false,
            "skills": ["linting"], "skipped": [], "imported": [],
            "child": null, "active": false,
        },
    });
    let rules = WorkspaceRequest::Rules {
        source: flyco_core::may::MayRulesSource::Claude,
    };
    let reply = workspace_request(&actions, rules.clone())
        .await
        .expect("preview");
    let MayReply::Workspace {
        view: MayWorkspaceView::Rules { rules: sheet },
    } = reply
    else {
        panic!("rules view: {reply:?}");
    };
    assert!(!sheet.has_rules && sheet.state == flyco_core::may::MayRulesState::Ready);
    // The preview posted the parent's own profile/model/effort — never
    // defaults, never a client-supplied id.
    let posts = mock.requests_to("POST", "/api/flyco/rules");
    assert_eq!(posts.len(), 1);
    let body = serde_json::from_slice::<serde_json::Value>(&posts[0].body).expect("body");
    assert_eq!(body["parent"], SESSION);
    assert_eq!(body["start"], serde_json::Value::Null);
    // A stale start is refused before the second POST.
    let stale = workspace_request(
        &actions,
        WorkspaceRequest::ImportRules {
            source: flyco_core::may::MayRulesSource::Claude,
            revision: "not-the-signature".to_owned(),
        },
    )
    .await
    .expect("stale");
    assert!(matches!(stale, MayReply::Refused { .. }));
    assert_eq!(mock.requests_to("POST", "/api/flyco/rules").len(), 2);
    // The signed start runs the import — `start` carries the native
    // revision the sheet bound, and the report comes back on the view.
    let confirmed = workspace_request(
        &actions,
        WorkspaceRequest::ImportRules {
            source: flyco_core::may::MayRulesSource::Claude,
            revision: sheet.revision.clone(),
        },
    )
    .await
    .expect("confirmed");
    let MayReply::Workspace {
        view: MayWorkspaceView::Rules { rules: after },
    } = confirmed
    else {
        panic!("post-start view: {confirmed:?}");
    };
    assert_eq!(after.imported, vec!["linting".to_owned()]);
    // The post-start read is a FRESH sheet — its revision moved.
    assert_ne!(after.revision, sheet.revision);
    // Four calls total — preview read, the stale arm's read, the
    // signed arm's re-read, then the only `start`.
    let posts = mock.requests_to("POST", "/api/flyco/rules");
    assert_eq!(posts.len(), 4);
    for read in &posts[..3] {
        let body = serde_json::from_slice::<serde_json::Value>(&read.body).expect("body");
        assert_eq!(body["start"], serde_json::Value::Null);
    }
    let start_body = serde_json::from_slice::<serde_json::Value>(&posts[3].body).expect("body");
    assert_eq!(start_body["start"], "native-1");
}

/// A live import child answers questions through its own interaction —
/// the parent's turn never carries the reply.
#[tokio::test]
async fn may_workspace_rules_answers_only_the_verified_child() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener) = started_rules_child(&dir).await;
    let _sheet = send_rules_answer(&mock, &actions).await;
}

/// Read the sheet, submit the bound answer to `ask-1`, assert the
/// child-only interaction post and the accepted re-read — the sheet
/// after answering is what callers bind next.
async fn send_rules_answer(mock: &MockMay, actions: &MayActions) -> Box<flyco_core::may::MayRules> {
    *mock.runtime.lock().expect("runtime lock") = serde_json::json!({
        "state": "running",
        "executionMode": {"mode": "standard"},
        "yolo": false,
        "waitingAskUser": {
            "id": "ask-1",
            "questions": [
                {"section": "scope", "question": "install which rules?",
                 "option": ["global", "profile"], "multiSelect": false}
            ]
        },
        "openQuestions": []
    });
    let source = flyco_core::may::MayRulesSource::Claude;
    let reply = workspace_request(actions, WorkspaceRequest::Rules { source })
        .await
        .expect("preview");
    let MayReply::Workspace {
        view: MayWorkspaceView::Rules { rules: sheet },
    } = &reply
    else {
        panic!("rules view: {reply:?}");
    };
    assert_eq!(sheet.state, flyco_core::may::MayRulesState::Waiting);
    assert_eq!(sheet.questions.len(), 1);
    let answered = workspace_request(
        actions,
        WorkspaceRequest::AnswerRules {
            source,
            revision: sheet.revision.clone(),
            request: sheet.questions[0].request.clone(),
            answers: vec![flyco_core::may::MayAnswer::Selected {
                values: vec!["global".to_owned()],
            }],
        },
    )
    .await
    .expect("answered");
    // The reply is the re-read sheet, not a bare Answered — and the
    // only write was the child's own interaction.
    let MayReply::Workspace { view } = &answered else {
        panic!("re-read sheet: {answered:?}");
    };
    assert!(
        WorkspaceRequest::AnswerRules {
            source,
            revision: sheet.revision.clone(),
            request: sheet.questions[0].request.clone(),
            answers: vec![flyco_core::may::MayAnswer::Selected {
                values: vec!["global".to_owned()],
            }],
        }
        .accepts(view)
    );
    // The answer went to the child's own wait — `ask-1` — never a turn
    // on the parent.
    let interactions = mock.requests_to("POST", "/api/interactions/");
    assert_eq!(interactions.len(), 1);
    assert!(interactions[0].path.ends_with("/api/interactions/ask-1"));
    assert_eq!(
        mock.requests_to("POST", "/api/sessions/")
            .iter()
            .filter(|r| r.path.ends_with("/turns"))
            .count(),
        0
    );
    match &answered {
        MayReply::Workspace {
            view: MayWorkspaceView::Rules { rules },
        } => rules.clone(),
        other => panic!("re-read sheet: {other:?}"),
    }
}

/// A rules fixture with a live, verified child named `rules-child-1`.
async fn started_rules_child(
    dir: &ScratchDir,
) -> (std::sync::Arc<MockMay>, MayActions, ListenGuard) {
    let (mock, mut started, listener) = started(dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    let model = format!("flyco::{}", actions.models[0].id);
    mock.models
        .lock()
        .expect("models lock")
        .insert(SESSION.to_owned(), model.clone());
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert(SESSION.to_owned(), "prof-1".to_owned());
    mock.known
        .lock()
        .expect("known lock")
        .push("rules-child-1".to_owned());
    mock.models
        .lock()
        .expect("models lock")
        .insert("rules-child-1".to_owned(), model);
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert("rules-child-1".to_owned(), "prof-1".to_owned());
    *mock.rules_sheets.lock().expect("rules sheets") = serde_json::json!({
        "claude": {
            "revision": "native-1", "has_rules": true, "has_global": false,
            "skills": [], "skipped": [], "imported": [],
            "child": "rules-child-1", "active": true,
        },
    });
    (mock, actions, listener)
}

/// A foreign-profile or yolo child, and a wait that moved under the
/// read's revision, all refuse without dispatching anything.
#[tokio::test]
async fn may_workspace_rules_rejects_unverified_or_moved_child() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener) = started_rules_child(&dir).await;
    let sheet = send_rules_answer(&mock, &actions).await;
    let source = flyco_core::may::MayRulesSource::Claude;
    // A child on a foreign profile fails closed — nothing dispatched.
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert("rules-child-1".to_owned(), "foreign".to_owned());
    let foreign = workspace_request(
        &actions,
        WorkspaceRequest::AnswerRules {
            source,
            revision: sheet.revision.clone(),
            request: sheet.questions[0].request.clone(),
            answers: vec![],
        },
    )
    .await;
    assert!(
        foreign.is_err() || matches!(foreign, Ok(MayReply::Refused { .. })),
        "foreign child: {foreign:?}"
    );
    assert_eq!(mock.requests_to("POST", "/api/interactions/").len(), 1);
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert("rules-child-1".to_owned(), "prof-1".to_owned());
    // A yolo child never carries answers either.
    let mut runtime = mock.runtime.lock().expect("runtime lock").clone();
    runtime["yolo"] = serde_json::json!(true);
    *mock.runtime.lock().expect("runtime lock") = runtime;
    let yolo = workspace_request(
        &actions,
        WorkspaceRequest::AnswerRules {
            source,
            revision: sheet.revision.clone(),
            request: sheet.questions[0].request.clone(),
            answers: vec![],
        },
    )
    .await;
    assert!(
        yolo.is_err() || matches!(yolo, Ok(MayReply::Refused { .. })),
        "yolo child: {yolo:?}"
    );
    assert_eq!(mock.requests_to("POST", "/api/interactions/").len(), 1);
    // A wait that changed under the read's revision refuses — the
    // identity binds the wait id.
    let mut runtime = mock.runtime.lock().expect("runtime lock").clone();
    runtime["yolo"] = serde_json::json!(false);
    runtime["waitingAskUser"]["id"] = serde_json::json!("ask-2");
    *mock.runtime.lock().expect("runtime lock") = runtime;
    let moved = workspace_request(
        &actions,
        WorkspaceRequest::AnswerRules {
            source,
            revision: sheet.revision.clone(),
            request: sheet.questions[0].request.clone(),
            answers: vec![],
        },
    )
    .await
    .expect("moved wait");
    assert!(matches!(moved, MayReply::Refused { .. }));
    assert_eq!(mock.requests_to("POST", "/api/interactions/").len(), 1);
}

#[tokio::test]
async fn may_workspace_diagnostics_scope_rows_before_aggregation_and_drop_private_payloads() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    let model = &actions.models[0].id;
    let at = "2026-11-01T10:01:12.123456789Z";
    *mock.diagnostics.lock().expect("log fixtures") = serde_json::json!({
        "/api/health":{"ok":true, "build":"1:2:3:4", "pid":1234, "localListener":"private-address",
            "searchIndex":{"pending":7,"lastError":"private-index"}},
        "/api/logs/requests":{"logs":[
            {"sessionId":"foreign","promptTokens":2345,"error":"private-foreign"},
            {"sessionId":SESSION,"timestamp":at,"model":format!("flyco::{model}"),"providerId":"private-provider",
             "elapsedMs":100,"ok":true,"keepWarm":true,"promptTokens":12,"cacheReadTokens":8},
            {"sessionId":SESSION,"timestamp":at,"model":"private-model","elapsedMs":240,
             "ok":false,"keepWarm":false,"error":"private-error"}
        ],"cacheSummary":{"promptTokensTotal":98123}},
        "/api/notifications/network-access":{"items":[
            {"sessionId":null,"domain":"private-unscoped"},
            {"sessionId":"other","domain":"private-other"},
            {"sessionId":SESSION,"profileId":"prof-2","domain":"private-profile"},
            {"sessionId":SESSION,"profileId":"prof-1","domain":"build.example.org","port":443,
             "source":"chat","timestamp":at,"allowed":false,"reason":"private-reason"},
            {"sessionId":SESSION,"domain":"https://private-value@example.org/?token=abc",
             "port":8080,"source":"task_remote","timestamp":at,"allowed":true}
        ]},
        "/api/notifications/mailbox":{"items":[
            {"sessionId":null,"body":"private-unscoped"},
            {"sessionId":"different","body":"private-other"},
            {"sessionId":SESSION,"createdAt":at,"status":"failed","sentCount":1,"title":"private-title",
             "body":"Approve running: private-command","lastError":"private-token"},
            {"sessionId":SESSION,"createdAt":at,"status":"delivered","sentCount":2,
             "body":"private-question","deliveredAt":at}
        ]}
    });
    let reply = workspace_request(&actions, WorkspaceRequest::Diagnostics)
        .await
        .expect("snapshot");
    let wire = serde_json::to_string(&reply).expect("serialize");
    for hidden in [
        "private-",
        SESSION,
        "foreign",
        "98123",
        "prof-1",
        "prof-2",
        "token=abc",
    ] {
        assert!(!wire.contains(hidden));
    }
    assert!(!format!("{reply:?}").contains("build.example.org"));
    let MayReply::Workspace { view } = reply else {
        panic!("workspace")
    };
    assert!(WorkspaceRequest::Diagnostics.accepts(&view));
    assert!(!WorkspaceRequest::Settings.accepts(&view));
    let MayWorkspaceView::Diagnostics { snapshot } = view else {
        panic!("diagnostics")
    };
    let export = serde_json::to_string(&snapshot.report).expect("export");
    assert!(!export.contains("build.example.org") && !export.contains(model));
    let health = snapshot.report.health.expect("health");
    assert!(health.index_failed);
    assert_eq!(health.pending, 7);
    let requests = snapshot.requests.expect("requests");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model.as_ref(), Some(model));
    assert!(requests[1].model.is_none() && requests[1].prompt_tokens.is_none());
    let stats = snapshot.report.requests.expect("stats");
    assert_eq!(
        (stats.count, stats.failed, stats.average_ms),
        (2, 1, Some(170))
    );
    assert_eq!(stats.prompt_tokens, Some(12));
    assert_eq!(stats.cache_read_tokens, Some(8));
    assert_eq!(stats.cache_write_tokens, None);
    let network = snapshot.network.expect("network");
    assert_eq!(network.len(), 2);
    assert_eq!(network[0].domain.as_deref(), Some("build.example.org"));
    assert!(network[1].domain.is_none());
    assert_eq!(snapshot.report.network.expect("network stats").denied, 1);
    let notices = snapshot.notifications.expect("notices");
    assert_eq!(notices.len(), 2);
    assert_eq!(
        notices[0].category,
        flyco_core::may::diagnostics::MayNoticeKind::Command
    );
    assert_eq!(
        snapshot
            .report
            .notifications
            .expect("delivery stats")
            .delivered,
        1
    );
}

#[tokio::test]
async fn may_workspace_diagnostics_distinguish_empty_unavailable_and_malformed_sources() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    *mock.diagnostics.lock().expect("log fixtures") = serde_json::json!({
        "/api/health":{"ok":true,"build":"/private/path","searchIndex":{"pending":0}},
        "/api/logs/requests":{"logs":[]},
        "/api/notifications/mailbox":{"items":[{"sessionId":SESSION,"status":"private-invalid"}]}
    });
    let MayReply::Workspace {
        view: MayWorkspaceView::Diagnostics { snapshot },
    } = workspace_request(&actions, WorkspaceRequest::Diagnostics)
        .await
        .expect("partial")
    else {
        panic!("snapshot")
    };
    assert!(snapshot.report.health.is_none());
    assert!(snapshot.network.is_none() && snapshot.notifications.is_none());
    assert_eq!(
        snapshot.requests.expect("empty"),
        [] as [flyco_core::may::diagnostics::MayRequestLog; 0]
    );
    assert_eq!(snapshot.report.requests.expect("stats").average_ms, None);
    assert_eq!(
        mock.requests_to("GET", "/api/notifications/network-access")
            .len(),
        1
    );
    mock.known.lock().expect("known").clear();
    assert!(
        workspace_request(&actions, WorkspaceRequest::Diagnostics)
            .await
            .is_err()
    );
}

async fn library_page(actions: &MayActions, directory: &LibraryPage) -> (Vec<LibraryEntry>, bool) {
    let request = WorkspaceRequest::Library {
        directory: directory.clone(),
    };
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Library {
                directory: actual,
                entries,
                more,
            },
    } = workspace_request(actions, request).await.expect("browse")
    else {
        panic!("directory")
    };
    assert_eq!(&actual, directory);
    (entries, more)
}

#[tokio::test]
async fn may_workspace_library_binds_every_chunk_to_the_session_profile_and_file_version() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let bind = |id: &str| {
        mock.session_profiles
            .lock()
            .expect("profiles")
            .insert(SESSION.to_owned(), id.to_owned());
    };
    bind("work");
    let folder = dir
        .path()
        .join(".may/profiles/work/sessions")
        .join(SESSION)
        .join("artifacts/slides");
    std::fs::create_dir_all(&folder).expect("slides");
    let path = folder.join("private #1.html");
    let data = vec![b'x'; CHUNK_BYTES + 13];
    std::fs::write(&path, &data).expect("write");
    let mut directory = LibraryPage::first(LibraryRoot::Artifacts);
    assert_eq!(
        library_page(&actions, &directory).await,
        (
            vec![LibraryEntry::Directory {
                name: "slides".to_owned()
            }],
            false
        )
    );
    directory.path = "slides".to_owned();
    let (entries, more) = library_page(&actions, &directory).await;
    assert!(!more);
    let [
        LibraryEntry::File {
            name,
            size,
            revision,
        },
    ] = entries.as_slice()
    else {
        panic!("listed file")
    };
    assert_eq!(name, "private #1.html");
    let mut target = LibraryRead {
        directory,
        name: name.clone(),
        size: *size,
        revision: revision.clone(),
        offset: 0,
    };
    let read = |target: &LibraryRead| WorkspaceRequest::ReadFile {
        target: target.clone(),
    };
    let mut received = Vec::new();
    for _ in 0..2 {
        let request = read(&target);
        let reply = workspace_request(&actions, request.clone())
            .await
            .expect("read");
        assert!(!format!("{request:?} {reply:?}").contains("private #1"));
        assert!(
            serde_json::to_vec(&reply).expect("wire").len() <= flyco_core::may::MAY_REPLY_BYTES_MAX
        );
        let MayReply::Workspace { view } = reply else {
            panic!("file")
        };
        assert!(request.accepts(&view));
        target.offset += CHUNK_BYTES as u64;
        assert!(!read(&target).accepts(&view));
        let MayWorkspaceView::File { bytes, .. } = view else {
            panic!("chunk")
        };
        received.extend(
            base64::engine::general_purpose::STANDARD
                .decode(bytes)
                .expect("bytes"),
        );
    }
    assert_eq!(received, data);
    target.offset = 0;
    bind("other");
    assert!(matches!(
        workspace_request(&actions, read(&target))
            .await
            .expect("other profile"),
        MayReply::Refused { .. }
    ));
    bind("work");
    std::fs::rename(&path, folder.join("original")).expect("move");
    std::fs::write(&path, &data).expect("replacement");
    assert!(matches!(
        workspace_request(&actions, read(&target))
            .await
            .expect("changed"),
        MayReply::Refused { .. }
    ));
}

#[tokio::test]
async fn may_workspace_library_lists_only_safe_children_and_refuses_replaced_links() {
    let dir = ScratchDir::new();
    let (_mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let folder = dir
        .path()
        .join(".may/sessions")
        .join(SESSION)
        .join("outputs");
    std::fs::create_dir_all(&folder).expect("outputs");
    let private = dir.path().join("secret");
    std::fs::write(&private, "not a session output").expect("secret");
    std::os::unix::fs::symlink(dir.path(), folder.join("linked")).expect("link");
    std::fs::hard_link(&private, folder.join("hard")).expect("hard link");
    for i in 0..101 {
        std::fs::write(folder.join(format!("job-{i:03}")), "").expect("job");
    }
    let mut directory = LibraryPage::first(LibraryRoot::Outputs);
    let (entries, more) = library_page(&actions, &directory).await;
    assert!(more);
    assert_eq!(entries.len(), 100);
    directory.page = 1;
    let (entries, more) = library_page(&actions, &directory).await;
    assert!(!more);
    let [
        LibraryEntry::File {
            name,
            revision,
            size: 0,
        },
    ] = entries.as_slice()
    else {
        panic!("last file")
    };
    assert_eq!(name, "job-100");
    let read = WorkspaceRequest::ReadFile {
        target: LibraryRead {
            directory: directory.clone(),
            name: name.clone(),
            size: 0,
            revision: revision.clone(),
            offset: 0,
        },
    };
    assert!(
        matches!(workspace_request(&actions,read.clone()).await.expect("empty"),
        MayReply::Workspace { view: MayWorkspaceView::File {bytes,..} } if bytes.is_empty())
    );
    std::fs::rename(folder.join(name), folder.join("old")).expect("move");
    std::os::unix::fs::symlink(private, folder.join(name)).expect("link");
    assert!(matches!(
        workspace_request(&actions, read).await.expect("link"),
        MayReply::Refused { .. }
    ));
    for path in ["../files", "/etc", "linked", "a//b", "."] {
        directory.path = path.to_owned();
        let request = WorkspaceRequest::Library {
            directory: directory.clone(),
        };
        assert!(matches!(
            workspace_request(&actions, request).await.expect("unsafe"),
            MayReply::Refused { .. }
        ));
    }
    assert_eq!(
        library_page(&actions, &LibraryPage::first(LibraryRoot::Files)).await,
        (vec![], false)
    );
}

#[tokio::test]
async fn may_workspace_memory_requires_a_fresh_explicit_save_and_readback() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    let MayReply::Workspace {
        view: MayWorkspaceView::HomeMemory { revision, .. },
    } = workspace_request(&actions, WorkspaceRequest::HomeMemory)
        .await
        .expect("read")
    else {
        panic!("expected home memory")
    };
    let text = "private note\nsecond line\n";
    let save = WorkspaceRequest::SaveHomeMemory {
        revision,
        content: text.to_owned(),
    };
    assert!(!format!("{save:?}").contains("private note"));
    let reply = workspace_request(&actions, save.clone())
        .await
        .expect("save");
    assert!(!format!("{reply:?}").contains("private note"));
    let MayReply::Workspace {
        view: MayWorkspaceView::HomeMemory { revision, content },
    } = reply
    else {
        panic!("expected readback")
    };
    assert_eq!(content, text);
    assert!(matches!(
        workspace_request(&actions, save).await.expect("stale save"),
        MayReply::Refused { .. }
    ));
    let posts = mock.requests_to("POST", "/api/memory");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].path, "/api/memory");
    assert_eq!(
        json_body(&posts[0].body),
        serde_json::json!({"content":text,"explicitUserRequest":true})
    );
    *mock.hold_writes.lock().expect("hold writes lock") = true;
    let clear = WorkspaceRequest::SaveHomeMemory {
        revision,
        content: String::new(),
    };
    assert!(matches!(
        workspace_request(&actions, clear)
            .await
            .expect("failed readback"),
        MayReply::Refused { .. }
    ));
}

#[tokio::test]
async fn may_workspace_skills_bind_the_profile_revision_and_directory() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    seed_profiles(&mock);
    let actions = started.session.may_actions().expect("May handle");
    let list = |profile: &str| WorkspaceRequest::Skills {
        profile: profile.to_owned(),
    };
    assert!(workspace_request(&actions, list("../other")).await.is_err());
    assert!(mock.requests_to("GET", "/api/skills").is_empty());
    let MayReply::Workspace {
        view: MayWorkspaceView::Skills {
            revision, profile, ..
        },
    } = workspace_request(&actions, list("prof-2"))
        .await
        .expect("read")
    else {
        panic!("expected skills")
    };
    let install = |id: &str| WorkspaceRequest::InstallSkills {
        profile: id.to_owned(),
        revision: revision.clone(),
        repo: "team/tools".to_owned(),
    };
    assert!(
        workspace_request(&actions, install("prof-1"))
            .await
            .is_err()
    );
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Skills {
                revision: next,
                skills,
                ..
            },
    } = workspace_request(&actions, install(&profile))
        .await
        .expect("install")
    else {
        panic!("expected installed skills")
    };
    assert_eq!(skills[0].dir_name, "git.review");
    assert!(
        workspace_request(&actions, install(&profile))
            .await
            .is_err()
    );
    let posts = mock.requests_to("POST", "/api/skills");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].path, "/api/skills/install?profileId=prof-2");
    assert_eq!(
        json_body(&posts[0].body),
        serde_json::json!({"repo":"team/tools"})
    );
    let remove = |dir: &str| WorkspaceRequest::RemoveSkill {
        profile: profile.clone(),
        revision: next.clone(),
        directory: dir.to_owned(),
    };
    for dir in ["Review", "../git.review", "unknown"] {
        assert!(workspace_request(&actions, remove(dir)).await.is_err());
    }
    let reply = workspace_request(&actions, remove("git.review"))
        .await
        .expect("remove");
    assert!(
        matches!(reply, MayReply::Workspace { view: MayWorkspaceView::Skills { skills, .. } } if skills.is_empty())
    );
    let deletes = mock.requests_to("DELETE", "/api/skills");
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].path, "/api/skills/git.review?profileId=prof-2");
}

/// The profile view a handle reads.
async fn profile_view(h: &MayActions, profile: Option<&str>) -> MayReply {
    h.perform(&MayAction::Profiles {
        profile: profile.map(str::to_owned),
    })
    .await
    .expect("the profiles call answers")
}

/// One edit against the profiles surface.
async fn profile_edit(
    h: &MayActions,
    profile: &str,
    revision: &str,
    change: MayProfileChange,
) -> Result<MayReply, MayError> {
    h.perform(&MayAction::EditProfiles {
        profile: profile.to_owned(),
        revision: revision.to_owned(),
        change: Box::new(change),
    })
    .await
}

/// A write that answers 200 without landing is a protocol failure —
/// the readback refuses, and the mock holds no stray mutation.
#[tokio::test]
async fn may_profiles_a_noop_write_fails_the_readback() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };
    *mock.hold_writes.lock().expect("hold writes lock") = true;
    let reply = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::RenameProfile {
            name: "Renamed".to_owned(),
        },
    )
    .await;
    assert!(
        reply.is_err(),
        "a write that never lands is refused: {reply:?}"
    );
    let error = format!("{}", reply.expect_err("the readback refused"));
    assert!(
        error.contains("read back") || error.contains("profile write"),
        "the refusal is sanitized: {error}"
    );
    // The row itself stayed untouched.
    let name = mock
        .profiles
        .lock()
        .expect("profiles lock")
        .iter()
        .find(|row| row["id"] == "prof-1")
        .and_then(|row| row["name"].as_str())
        .map(str::to_owned);
    assert_eq!(name.as_deref(), Some("Daily"));
    session.shutdown().await.expect("shutdown");
}

/// The view the session organizes: the rows, the selected profile's
/// folders, the session's own row — and no foreign session fields.
#[tokio::test]
async fn may_profiles_lists_rows_and_only_the_own_session() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };
    assert_eq!(view.selected, "prof-1");
    assert_eq!(view.current, "prof-1");
    assert_eq!(view.profiles.len(), 3);
    assert_eq!(view.profiles[0].name, "Daily");
    assert_eq!(
        view.profiles[2].environment,
        flyco_core::may::MayProfileEnvironment::Container
    );
    assert_eq!(view.folders.len(), 1);
    assert_eq!(view.folders[0].name, "reviews");
    let own = view.session.clone().expect("the session row is present");
    assert_eq!(own.title.as_deref(), Some("the live one"));
    assert!(!own.pinned);
    assert!(!own.archived);
    assert_eq!(own.folder_id, None);
    // A foreign row never crosses — no other session's id or text.
    let encoded = serde_json::to_string(&view).expect("the view serializes");
    assert!(!encoded.contains("foreign-9"));
    assert!(!encoded.contains("someone else"));
    assert!(!encoded.contains("hidden preview"));

    session.shutdown().await.expect("shutdown");
}

/// Selecting another profile shows its folders but never the session
/// row — and a container profile never triggers a sessions read.
#[tokio::test]
async fn may_profiles_selection_and_container_views() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, Some("prof-2")).await else {
        panic!("profiles answers Profiles");
    };
    assert_eq!(view.selected, "prof-2");
    assert_eq!(view.current, "prof-1");
    assert!(view.session.is_none(), "another profile carries no session");

    let before = mock.requests_to("GET", "/api/profiles").len();
    let MayReply::Profiles { view } = profile_view(&actions, Some("prof-3")).await else {
        panic!("profiles answers Profiles");
    };
    assert_eq!(view.selected, "prof-3");
    assert!(view.session.is_none());
    assert_eq!(view.folders, [] as [flyco_core::may::MayFolder; 0]);
    // A container profile is never listed — its runtime must not start.
    assert!(
        mock.requests_to("GET", "/api/profiles/prof-3/sessions")
            .is_empty(),
        "the container profile's sessions were never read"
    );
    assert_eq!(mock.requests_to("GET", "/api/profiles").len(), before + 1);

    session.shutdown().await.expect("shutdown");
}

/// A write quoting a stale revision is refused before it reaches the
/// wire — the second client's read moved the view.
#[tokio::test]
async fn may_profiles_a_stale_revision_is_refused() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };
    // Another read moved the world: the listing gained a folder.
    mock.listings.lock().expect("listings lock")["prof-1"]["pinned"]
        .as_array_mut()
        .expect("pinned array")
        .push(serde_json::json!({
            "type": "folder",
            "id": "fold-2",
            "name": "new",
            "sort_order": 1,
            "sessions": [],
        }));
    let reply = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::RenameProfile {
            name: "Renamed".to_owned(),
        },
    )
    .await
    .expect("the edit answers");
    assert!(
        matches!(reply, MayReply::Refused { .. }),
        "stale revises refuse"
    );
    assert!(
        mock.requests_to("PUT", "/api/profiles/prof-1").is_empty(),
        "the refused write never reached the wire"
    );

    session.shutdown().await.expect("shutdown");
}

/// A rename writes one field and the fresh view echoes it — and a
/// `MayWorkChanged` for `profiles` follows the write.
#[tokio::test]
async fn may_profiles_rename_posts_and_rereads() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };
    let MayReply::Profiles { view: after } = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::RenameProfile {
            name: "Home Base".to_owned(),
        },
    )
    .await
    .expect("the rename lands") else {
        panic!("a rename answers the fresh view");
    };
    assert_eq!(after.profiles[0].name, "Home Base");
    let puts = mock.requests_to("PUT", "/api/profiles/prof-1");
    assert_eq!(puts.len(), 1);
    assert_eq!(json_body(&puts[0].body)["name"], "Home Base");
    // The invalidation is the profiles section — emitted after the write.
    wait_for(&mut outputs, |output| {
        matches!(
            output,
            SessionOutput::Event {
                event: HarnessEvent::MayWorkChanged {
                    section: MayWorkSection::Profiles
                },
                ..
            }
        )
        .then_some(())
    })
    .await;

    session.shutdown().await.expect("shutdown");
}

/// Creating a profile selects it; deleting refuses the session's own
/// and a profile still holding sessions, and deletes an empty one.
#[tokio::test]
async fn may_profiles_create_and_delete_rules() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };

    // Create → the reply's selected is the new profile.
    let MayReply::Profiles { view: created } = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::CreateProfile {
            name: "Fresh".to_owned(),
        },
    )
    .await
    .expect("the create lands") else {
        panic!("a create answers the fresh view");
    };
    assert_eq!(created.profiles.len(), 4);
    let new_id = created.selected.clone();
    assert_ne!(new_id, "prof-1");
    assert!(
        created.session.is_none(),
        "a new profile carries no session row"
    );

    // The session's own profile is never deleted.
    let MayReply::Profiles { view: own } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };
    let refused_own = profile_edit(
        &actions,
        "prof-1",
        &own.revision,
        MayProfileChange::DeleteProfile,
    )
    .await
    .expect("the edit answers");
    assert!(matches!(refused_own, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("DELETE", "/api/profiles/")
            .iter()
            .all(|r| r.path != "/api/profiles/prof-1"),
        "the live profile was never deleted"
    );

    // A profile still holding sessions is refused.
    let MayReply::Profiles { view: other } = profile_view(&actions, Some("prof-2")).await else {
        panic!("profiles answers Profiles");
    };
    let refused_full = profile_edit(
        &actions,
        "prof-2",
        &other.revision,
        MayProfileChange::DeleteProfile,
    )
    .await
    .expect("the edit answers");
    assert!(matches!(refused_full, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("DELETE", "/api/profiles/")
            .iter()
            .all(|r| r.path != "/api/profiles/prof-2"),
        "a profile holding sessions is never deleted"
    );

    // An empty profile deletes and the view returns to the session's own.
    let MayReply::Profiles { view: fresh } = profile_view(&actions, Some(&new_id)).await else {
        panic!("profiles answers Profiles");
    };
    let MayReply::Profiles { view: after } = profile_edit(
        &actions,
        &new_id,
        &fresh.revision,
        MayProfileChange::DeleteProfile,
    )
    .await
    .expect("the delete lands") else {
        panic!("a delete answers the fresh view");
    };
    assert_eq!(
        after.selected, "prof-1",
        "deleting returns to the session's own"
    );
    assert_eq!(after.profiles.len(), 3);
    assert_eq!(mock.requests_to("DELETE", "/api/profiles").len(), 1);

    session.shutdown().await.expect("shutdown");
}

/// Folder create/rename/order/delete — a folder still grouping
/// sessions refuses, an unknown folder id is refused before the wire.
#[tokio::test]
async fn may_profiles_folder_edits_and_guards() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };

    // Create folder → the fresh view lists it.
    let MayReply::Profiles { view: with_new } = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::CreateFolder {
            name: "archive".to_owned(),
        },
    )
    .await
    .expect("the create lands") else {
        panic!("a create answers the fresh view");
    };
    assert_eq!(with_new.folders.len(), 2);
    let new_folder = with_new
        .folders
        .iter()
        .find(|f| f.name == "archive")
        .expect("the folder")
        .id
        .clone();

    // Rename + reorder it — the write echoes in the fresh view.
    let MayReply::Profiles { view: renamed } = profile_edit(
        &actions,
        "prof-1",
        &with_new.revision,
        MayProfileChange::RenameFolder {
            folder: new_folder.clone(),
            name: "done".to_owned(),
        },
    )
    .await
    .expect("the rename lands") else {
        panic!("a rename answers the fresh view");
    };
    assert!(
        renamed.folders.iter().any(|f| f.name == "done"),
        "the rename read back"
    );
    let puts = mock.requests_to("PUT", "/api/folders/");
    assert_eq!(puts.len(), 1);
    assert_eq!(json_body(&puts[0].body)["name"], "done");

    // A forged folder id refuses — nothing reaches the wire.
    let forged = profile_edit(
        &actions,
        "prof-1",
        &renamed.revision,
        MayProfileChange::DeleteFolder {
            folder: "not-a-folder".to_owned(),
        },
    )
    .await
    .expect_err("a forged id never writes");
    assert!(matches!(forged, MayError::Protocol(_)));
    assert!(mock.requests_to("DELETE", "/api/folders/").is_empty());

    // A folder still grouping sessions refuses the delete.
    let refused = profile_edit(
        &actions,
        "prof-1",
        &renamed.revision,
        MayProfileChange::DeleteFolder {
            folder: "fold-1".to_owned(),
        },
    )
    .await
    .expect("the edit answers");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert!(mock.requests_to("DELETE", "/api/folders/").is_empty());

    // The empty folder deletes.
    let MayReply::Profiles { view: after } = profile_edit(
        &actions,
        "prof-1",
        &renamed.revision,
        MayProfileChange::DeleteFolder { folder: new_folder },
    )
    .await
    .expect("the delete lands") else {
        panic!("a delete answers the fresh view");
    };
    assert_eq!(after.folders.len(), 1);
    assert_eq!(mock.requests_to("DELETE", "/api/folders/").len(), 1);

    session.shutdown().await.expect("shutdown");
}

/// Renaming and placing the session — one PATCH carrying pin + folder;
/// unpinning clears to top level with an explicit null; an archived
/// session never takes a placement.
#[tokio::test]
async fn may_profiles_session_rename_pin_and_place() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };

    // Rename the session — one PATCH naming only the title.
    let MayReply::Profiles { view: titled } = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::RenameSession {
            title: "call it done".to_owned(),
        },
    )
    .await
    .expect("the rename lands") else {
        panic!("a rename answers the fresh view");
    };
    assert_eq!(
        titled.session.as_ref().and_then(|s| s.title.as_deref()),
        Some("call it done"),
        "the title read back"
    );
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    assert_eq!(patches.len(), 1);
    assert_eq!(json_body(&patches[0].body)["title"], "call it done");

    // Pin + place in the folder — one PATCH carrying both.
    let MayReply::Profiles { view: placed } = profile_edit(
        &actions,
        "prof-1",
        &titled.revision,
        MayProfileChange::PlaceSession {
            pinned: true,
            folder: Some("fold-1".to_owned()),
        },
    )
    .await
    .expect("the place lands") else {
        panic!("a place answers the fresh view");
    };
    let own = placed.session.expect("the session row");
    assert!(own.pinned);
    assert_eq!(own.folder_id.as_deref(), Some("fold-1"));
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    assert_eq!(patches.len(), 2);
    let body = json_body(&patches[1].body);
    assert_eq!(body["pinned"], true);
    assert_eq!(body["folderId"], "fold-1");

    // Unpin — the PATCH clears the folder explicitly.
    let MayReply::Profiles { view: freed } = profile_edit(
        &actions,
        "prof-1",
        &placed.revision,
        MayProfileChange::PlaceSession {
            pinned: false,
            folder: None,
        },
    )
    .await
    .expect("the unpin lands") else {
        panic!("an unpin answers the fresh view");
    };
    let own = freed.session.expect("the session row");
    assert!(!own.pinned);
    assert_eq!(own.folder_id, None);
    let patches = mock.requests_to("PATCH", "/api/sessions/mock-session-1");
    let body = json_body(&patches[2].body);
    assert_eq!(body["pinned"], false);
    assert!(
        body.get("folderId").is_some_and(serde_json::Value::is_null),
        "unpin sends folderId:null"
    );

    session.shutdown().await.expect("shutdown");
}

/// An archived session never takes a placement; a foreign folder or a
/// session row on another profile is refused.
#[tokio::test]
async fn may_profiles_archived_placement_and_foreign_targets() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;
    seed_profiles(&mock);

    let actions = session.may_actions().expect("a May session offers actions");
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };

    // Placing into a folder of ANOTHER profile refuses — the folder is
    // not in this view.
    let foreign = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::PlaceSession {
            pinned: true,
            folder: Some("fold-x".to_owned()),
        },
    )
    .await;
    assert!(
        matches!(foreign, Err(MayError::Protocol(_))),
        "an unknown folder never writes"
    );
    assert!(mock.requests_to("PATCH", "/api/sessions/").is_empty());

    // Archive the session — every placement refuses while archived.
    {
        let mut listings = mock.listings.lock().expect("listings lock");
        let regular = listings["prof-1"]["regular"]
            .as_array_mut()
            .expect("regular array");
        regular[0]["archived"] = serde_json::json!(true);
        let row = regular.remove(0);
        listings["prof-1"]["archived"]
            .as_array_mut()
            .expect("archived array")
            .push(row);
    }
    let MayReply::Profiles { view } = profile_view(&actions, None).await else {
        panic!("profiles answers Profiles");
    };
    assert!(view.session.as_ref().is_some_and(|s| s.archived));
    let refused = profile_edit(
        &actions,
        "prof-1",
        &view.revision,
        MayProfileChange::PlaceSession {
            pinned: true,
            folder: None,
        },
    )
    .await
    .expect("the edit answers");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert!(mock.requests_to("PATCH", "/api/sessions/").is_empty());

    session.shutdown().await.expect("shutdown");
}

/// Sleep reads carry no origin, `SetSleep` signs the loaded sheet and
/// posts exactly `/api/sleep {sessionId}` or `DELETE` — never a turn.
#[tokio::test]
async fn may_sleep_toggles_only_off_the_signed_state() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert(SESSION.to_owned(), "prof-1".to_owned());

    let MayReply::Workspace {
        view:
            MayWorkspaceView::Sleep {
                revision,
                asleep,
                here,
                reminders,
            },
    } = workspace_request(&actions, WorkspaceRequest::Sleep)
        .await
        .expect("sleep read")
    else {
        panic!("sleep view");
    };
    assert!(!asleep && !here && reminders == 0);
    assert_eq!(mock.requests_to("GET", "/api/sleep").len(), 1);

    // A stale revision is refused before any write.
    let stale = workspace_request(
        &actions,
        WorkspaceRequest::SetSleep {
            revision: "not-the-signature".to_owned(),
            asleep: true,
        },
    )
    .await
    .expect("stale");
    assert!(matches!(stale, MayReply::Refused { .. }));
    assert!(mock.requests_to("POST", "/api/sleep").is_empty());
    assert!(mock.requests_to("DELETE", "/api/sleep").is_empty());

    // The signed start posts the session's own id — once — and the
    // reply is the fresh sheet.
    let on = workspace_request(
        &actions,
        WorkspaceRequest::SetSleep {
            revision: revision.clone(),
            asleep: true,
        },
    )
    .await
    .expect("sleep on");
    let posts = mock.requests_to("POST", "/api/sleep");
    assert_eq!(posts.len(), 1);
    let body = serde_json::from_slice::<serde_json::Value>(&posts[0].body).expect("body");
    assert_eq!(body["sessionId"], SESSION);
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Sleep {
                revision: after,
                asleep,
                here,
                ..
            },
    } = on
    else {
        panic!("sleep view after");
    };
    assert!(asleep && here && after != revision);
    // Repeating the same revision refuses: the state already moved.
    let repeated = workspace_request(
        &actions,
        WorkspaceRequest::SetSleep {
            revision,
            asleep: true,
        },
    )
    .await
    .expect("repeated");
    assert!(matches!(repeated, MayReply::Refused { .. }));
    assert_eq!(mock.requests_to("POST", "/api/sleep").len(), 1);

    // Off is a DELETE signed by the post-on sheet.
    let off = workspace_request(
        &actions,
        WorkspaceRequest::SetSleep {
            revision: after,
            asleep: false,
        },
    )
    .await
    .expect("sleep off");
    assert!(matches!(off, MayReply::Workspace { .. }));
    assert_eq!(mock.requests_to("DELETE", "/api/sleep").len(), 1);
    assert!(
        mock.requests_to("POST", &format!("/api/sessions/{SESSION}/turns"))
            .is_empty()
    );

    started.session.shutdown().await.expect("shutdown");
}

/// The schedules listing shows only this session's rows in its own
/// profile — a foreign row never becomes a target, and a foreign
/// target never dispatches.
#[tokio::test]
async fn may_schedules_list_and_create_are_bound_to_the_listing() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_schedule_session(&mock, "prof-1");
    let mut foreign = task_json(
        "t-other",
        "prof-1",
        "Foreign",
        &serde_json::json!({"kind": "event", "eventName": "chat.turn.completed"}),
        "echo foreign",
        true,
    );
    foreign["sessionId"] = serde_json::json!("foreign");
    let mut elsewhere = task_json(
        "t-wrong",
        "prof-2",
        "Elsewhere",
        &serde_json::json!({"kind": "event", "eventName": "chat.turn.completed"}),
        "true",
        false,
    );
    elsewhere["enabled"] = serde_json::json!(false);
    *mock.schedule_tasks.lock().expect("schedule tasks") = serde_json::json!([
        task_json(
            "t-own",
            "prof-1",
            "Nightly",
            &serde_json::json!({"kind": "time", "triggerType": "cron", "cronUtc": "0 3 * * *"}),
            "echo hi",
            false,
        ),
        foreign,
        elsewhere,
    ]);

    let (revision, profile, tasks, webhook) = schedules_sheet(&actions).await;
    assert_eq!(profile, "prof-1");
    assert!(webhook.is_none());
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].draft.name, "Nightly");
    assert!(matches!(
        tasks[0].draft.trigger,
        flyco_core::may::MayScheduleTrigger::Cron { .. }
    ));
    assert!(!tasks[0].approved && tasks[0].enabled);

    // A create posts the server-derived profileId/sessionId and the
    // exact trigger shape — never client-chosen ids or paths.
    let created = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision: revision.clone(),
            change: Box::new(create_change(
                "Nightly",
                flyco_core::may::MayScheduleTrigger::Cron {
                    expression: "0 4 * * *".to_owned(),
                },
                "echo hi",
            )),
        },
    )
    .await
    .expect("create");
    assert!(matches!(created, MayReply::Workspace { .. }));
    // The create post carries the server-derived profileId/sessionId
    // and the exact trigger shape — never client-chosen ids or paths.
    let posts = mock.requests_to("POST", "/api/tasks");
    assert_eq!(posts.len(), 1);
    let body = serde_json::from_slice::<serde_json::Value>(&posts[0].body).expect("body");
    assert_eq!(body["profileId"], "prof-1");
    assert_eq!(body["sessionId"], SESSION);
    assert_eq!(
        body["trigger"],
        serde_json::json!({"kind": "time", "triggerType": "cron", "cronUtc": "0 4 * * *"})
    );
    assert_eq!(body["scriptInline"], "echo hi");

    assert_other_triggers(&actions, &mock).await;
    let (latest, ..) = schedules_sheet(&actions).await;
    assert!(
        refused_change(
            &actions,
            latest,
            flyco_core::may::MayScheduleChange::Approve {
                target: "t-other".to_owned(),
            },
        )
        .await
    );
    assert!(
        mock.requests_to("POST", "/api/tasks/t-other/approve")
            .is_empty()
    );
    started.session.shutdown().await.expect("shutdown");
}

async fn assert_other_triggers(actions: &super::MayActions, mock: &MockMay) {
    // Once, event and signed webhook post their exact trigger
    // shapes — a signature travels as secret NAME + header only.
    let created = workspace_request(
        actions,
        WorkspaceRequest::ChangeSchedule {
            revision: schedules_sheet(actions).await.0,
            change: Box::new(create_change(
                "Once",
                flyco_core::may::MayScheduleTrigger::Once {
                    at: "2026-01-01T00:00:00Z".to_owned(),
                },
                "run",
            )),
        },
    )
    .await
    .expect("create once");
    assert!(matches!(created, MayReply::Workspace { .. }));
    let created = workspace_request(
        actions,
        WorkspaceRequest::ChangeSchedule {
            revision: schedules_sheet(actions).await.0,
            change: Box::new(create_change(
                "Event",
                flyco_core::may::MayScheduleTrigger::Event {
                    name: "chat.turn.completed".to_owned(),
                },
                "run",
            )),
        },
    )
    .await
    .expect("create event");
    assert!(matches!(created, MayReply::Workspace { .. }));
    let created = workspace_request(
        actions,
        WorkspaceRequest::ChangeSchedule {
            revision: schedules_sheet(actions).await.0,
            change: Box::new(flyco_core::may::MayScheduleChange::Create {
                draft: flyco_core::may::MayScheduleDraft {
                    name: "Hook".to_owned(),
                    trigger: flyco_core::may::MayScheduleTrigger::Webhook {
                        signature: Some(flyco_core::may::MayWebhookSignature {
                            secret: "SIGNING_KEY".to_owned(),
                            header: "X-Sig".to_owned(),
                        }),
                    },
                    script: flyco_core::may::MayScript::Inline {
                        text: "deploy".to_owned(),
                    },
                    timeout_secs: 60,
                    needs_network: true,
                },
            }),
        },
    )
    .await
    .expect("create webhook");
    assert!(matches!(created, MayReply::Workspace { .. }));
    let posts = mock.requests_to("POST", "/api/tasks");
    assert_eq!(posts.len(), 4);
    let bodies: Vec<serde_json::Value> = posts
        .iter()
        .map(|post| serde_json::from_slice(&post.body).expect("body"))
        .collect();
    assert_eq!(
        bodies[1]["trigger"],
        serde_json::json!({"kind": "time", "triggerType": "once", "runAtUtc": "2026-01-01T00:00:00Z"})
    );
    assert_eq!(
        bodies[2]["trigger"],
        serde_json::json!({"kind": "event", "eventName": "chat.turn.completed"})
    );
    assert_eq!(
        bodies[3]["trigger"],
        serde_json::json!({"kind": "webhook", "signature": {"secret": "SIGNING_KEY", "header": "X-Sig"}})
    );
}

#[tokio::test]
async fn may_schedules_cron_edit_and_unacknowledged_row_are_read_back() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_schedule_session(&mock, "prof-1");
    *mock.schedule_tasks.lock().expect("schedule tasks") = serde_json::json!([task_json(
        "t-own",
        "prof-1",
        "Nightly",
        &serde_json::json!({"kind":"time", "triggerType":"cron", "cronUtc":"0 0 3 * * *"}),
        "echo old",
        true,
    )]);
    let (revision, _, tasks, _) = schedules_sheet(&actions).await;
    let edit = flyco_core::may::MayScheduleChange::Edit {
        target: tasks[0].target.clone(),
        name: "Nightly".to_owned(),
        script: flyco_core::may::MayScript::Inline {
            text: "echo new".to_owned(),
        },
        time: Some("15 4 * * *".to_owned()),
        timeout_secs: 60,
    };
    let MayReply::Workspace {
        view: MayWorkspaceView::Schedules {
            tasks, revision, ..
        },
    } = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision,
            change: Box::new(edit),
        },
    )
    .await
    .expect("edit")
    else {
        panic!("expected updated schedules");
    };
    assert!(tasks[0].approved);
    assert_eq!(tasks[0].draft.timeout_secs, 60);
    assert!(
        matches!(&tasks[0].draft.trigger, flyco_core::may::MayScheduleTrigger::Cron { expression } if expression == "15 4 * * *")
    );
    *mock.hold_writes.lock().expect("hold") = true;
    let create = create_change("Nightly", tasks[0].draft.trigger.clone(), "echo new");
    assert!(refused_change(&actions, revision, create).await);

    started.session.shutdown().await.expect("shutdown");
}

/// Approve binds the listed script — a stale signature refuses before
/// dispatch; run only fires on an approved row.
#[tokio::test]
async fn may_schedules_approve_and_run_are_revision_and_approval_bound() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_schedule_session(&mock, "prof-1");
    let row = |approved: bool| {
        let mut row = task_json(
            "t-own",
            "prof-1",
            "Deploy",
            &serde_json::json!({"kind": "time", "triggerType": "once", "runAtUtc": "2026-01-01T00:00:00Z"}),
            "deploy --all",
            approved,
        );
        row["needsNetwork"] = serde_json::json!(true);
        row["timeoutSecs"] = serde_json::json!(900);
        row
    };
    *mock.schedule_tasks.lock().expect("schedule tasks") = serde_json::json!([row(false)]);

    let (revision, ..) = schedules_sheet(&actions).await;
    let tasks = schedules_sheet(&actions).await.2;
    let target = tasks[0].target.clone();

    // Run before approve refuses — no run POST ever leaves.
    let run = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision: revision.clone(),
            change: Box::new(flyco_core::may::MayScheduleChange::Run {
                target: target.clone(),
            }),
        },
    )
    .await
    .expect("run unapproved");
    assert!(matches!(run, MayReply::Refused { .. }));
    assert!(mock.requests_to("POST", "/api/tasks/t-own/run").is_empty());

    // A stale signature blocks the approval — the script under review
    // may have changed underneath.
    let stale = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision: "not-the-signature".to_owned(),
            change: Box::new(flyco_core::may::MayScheduleChange::Approve {
                target: target.clone(),
            }),
        },
    )
    .await
    .expect("stale approve");
    assert!(matches!(stale, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("POST", "/api/tasks/t-own/approve")
            .is_empty()
    );

    // The signed approve hits exactly `POST /api/tasks/{id}/approve`.
    let approved = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision,
            change: Box::new(flyco_core::may::MayScheduleChange::Approve {
                target: target.clone(),
            }),
        },
    )
    .await
    .expect("approve");
    assert!(matches!(approved, MayReply::Workspace { .. }));
    assert_eq!(
        mock.requests_to("POST", "/api/tasks/t-own/approve").len(),
        1
    );

    // An approved row runs — the post-approve listing (still approved
    // in the fixture since the mock echoes rows verbatim) signs it.
    *mock.schedule_tasks.lock().expect("schedule tasks") = serde_json::json!([row(true)]);
    let (approved_rev, ..) = schedules_sheet(&actions).await;
    let approved_tasks = schedules_sheet(&actions).await.2;
    // The opaque target binds id+open, not the row's mutable fields —
    // the same target stays addressable across the approval.
    assert_eq!(approved_tasks[0].target, target);
    assert!(approved_tasks[0].approved);
    let run = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision: approved_rev,
            change: Box::new(flyco_core::may::MayScheduleChange::Run {
                target: target.clone(),
            }),
        },
    )
    .await
    .expect("run");
    assert!(matches!(run, MayReply::Workspace { .. }));
    assert_eq!(mock.requests_to("POST", "/api/tasks/t-own/run").len(), 1);

    started.session.shutdown().await.expect("shutdown");
}

/// A sleep frame invalidates Profiles once per state change — the
/// signature never carries the raw origin, and a replayed frame is a
/// no-op.
#[tokio::test]
async fn may_sleep_frames_invalidate_once_per_state_change() {
    let dir = ScratchDir::new();
    let (mock, started, _listener) = started(&dir).await;
    let _session = started.session;
    let mut outputs = started.outputs;
    await_started(&mut outputs).await;

    let frame = |asleep: bool| serde_json::json!({"asleep": asleep, "origin": "other-session", "reminders": 0});
    mock.push_swarm("sleep", &frame(true));
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Profiles);

    // The replayed frame produces nothing — the next invalidation is
    // the swarm marker's, not a second Profiles.
    mock.push_swarm("sleep", &frame(true));
    mock.push_swarm(
        "swarm",
        &serde_json::json!({
            "host_machine": "mock-machine",
            "boards": [{
                "group_key": "work",
                "host_machine": "mock-machine",
                "board_epoch": 3,
                "max_seq": 2,
                "members": [{
                    "machine": "mock-machine",
                    "session_id": "mock-session-1",
                    "address": "lead",
                    "name": "lead",
                    "activity": "idle",
                    "roots": [],
                }],
            }],
        }),
    );
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Swarm);

    // A real change to the same source invalidates again.
    mock.push_swarm("sleep", &frame(false));
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Profiles);
}

/// A webhook's address is returned only inside the signed reveal — the
/// target must still be listed and the request stays private.
#[tokio::test]
async fn may_schedules_reveal_webhook_is_target_and_revision_bound() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert(SESSION.to_owned(), "prof-1".to_owned());
    *mock.schedule_tasks.lock().expect("schedule tasks") = serde_json::json!([
        {
            "id": "t-hook", "profileId": "prof-1", "sessionId": SESSION,
            "name": "Webhook",
            "trigger": {
                "kind": "webhook", "token": "secret-token",
                "webhookPath": "/api/tasks/webhook/secret-token",
                "publicUrl": "https://hook.example/api/tasks/webhook/secret-token",
                "signature": {"secret": "SIGNING_KEY", "header": "x-hub-signature-256"},
            },
            "scriptInline": "echo hook", "needsNetwork": false, "timeoutSecs": 300,
            "approved": true, "enabled": true,
            "lastRunAt": null, "lastRunStatus": null, "lastRunOutput": null,
            "createdAt": "1", "updatedAt": "1",
        },
    ]);

    let MayReply::Workspace {
        view:
            MayWorkspaceView::Schedules {
                revision,
                tasks,
                webhook,
                ..
            },
    } = workspace_request(&actions, WorkspaceRequest::Schedules)
        .await
        .expect("schedules")
    else {
        panic!("schedules view");
    };
    // The listing itself never carries the address — signature names
    // only.
    assert!(webhook.is_none());
    let target = tasks[0].target.clone();
    assert!(matches!(
        tasks[0].draft.trigger,
        flyco_core::may::MayScheduleTrigger::Webhook {
            signature: Some(flyco_core::may::MayWebhookSignature { .. }),
        }
    ));

    // An unknown target refuses — no reveal happens.
    let wrong = workspace_request(
        &actions,
        WorkspaceRequest::RevealWebhook {
            revision: revision.clone(),
            target: "not-a-target".to_owned(),
        },
    )
    .await
    .expect("wrong target");
    assert!(matches!(wrong, MayReply::Refused { .. }));

    // The signed reveal returns the address on the private reply.
    let revealed = workspace_request(
        &actions,
        WorkspaceRequest::RevealWebhook {
            revision: revision.clone(),
            target: target.clone(),
        },
    )
    .await
    .expect("reveal");
    let MayReply::Workspace {
        view:
            MayWorkspaceView::Schedules {
                webhook: Some(address),
                ..
            },
    } = revealed
    else {
        panic!("reveal view");
    };
    assert_eq!(address.target, target);
    assert_eq!(address.path, "/api/tasks/webhook/secret-token");
    assert_eq!(
        address.public_url.as_deref(),
        Some("https://hook.example/api/tasks/webhook/secret-token")
    );

    started.session.shutdown().await.expect("shutdown");
}

/// A mutation the daemon acks but does not apply is refused by the
/// readback — the reply never reports a change the listing can't show.
#[tokio::test]
async fn may_schedules_noop_mutation_is_refused_on_readback() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    mock.session_profiles
        .lock()
        .expect("session profiles")
        .insert(SESSION.to_owned(), "prof-1".to_owned());
    *mock.schedule_tasks.lock().expect("schedule tasks") = serde_json::json!([
        {
            "id": "t-own", "profileId": "prof-1", "sessionId": SESSION,
            "name": "Toggle",
            "trigger": {"kind": "event", "eventName": "chat.turn.completed"},
            "scriptInline": "true", "needsNetwork": false, "timeoutSecs": 60,
            "approved": false, "enabled": true,
            "lastRunAt": null, "lastRunStatus": null, "lastRunOutput": null,
            "createdAt": "1", "updatedAt": "1",
        },
    ]);
    let MayReply::Workspace {
        view: MayWorkspaceView::Schedules {
            revision, tasks, ..
        },
    } = workspace_request(&actions, WorkspaceRequest::Schedules)
        .await
        .expect("schedules")
    else {
        panic!("schedules view");
    };
    // The daemon acks the write but never applies it.
    *mock.hold_writes.lock().expect("hold") = true;
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision: revision.clone(),
            change: Box::new(flyco_core::may::MayScheduleChange::Enable {
                target: tasks[0].target.clone(),
                enabled: false,
            }),
        },
    )
    .await
    .expect("toggle");
    assert!(matches!(refused, MayReply::Refused { .. }));
    // Approval on a daemon that won't write is likewise refused.
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision: revision.clone(),
            change: Box::new(flyco_core::may::MayScheduleChange::Approve {
                target: tasks[0].target.clone(),
            }),
        },
    )
    .await
    .expect("approve");
    assert!(matches!(refused, MayReply::Refused { .. }));
    // An edit keeping the name but changing the script refuses too —
    // the name readback alone never confirms a write.
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSchedule {
            revision,
            change: Box::new(flyco_core::may::MayScheduleChange::Edit {
                target: tasks[0].target.clone(),
                name: "Toggle".to_owned(),
                script: flyco_core::may::MayScript::Inline {
                    text: "false".to_owned(),
                },
                timeout_secs: 60,
                time: None,
            }),
        },
    )
    .await
    .expect("edit");
    assert!(matches!(refused, MayReply::Refused { .. }));

    started.session.shutdown().await.expect("shutdown");
}

/// The gate shares one watch: flipping it on the actions clone closes
/// the listener too. While paused nothing reaches the May daemon — the
/// refusal is local, no request, and a raise restores reads with no
/// scripted turn. The native gate travels with it: start announces the
/// initial state, a pause lands the local flip before the daemon ack,
/// and a raise only reopens after the ack.
#[tokio::test]
async fn may_budget_paused_actions() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_schedule_session(&mock, "prof-1");

    // Start announced the open gate on the native daemon.
    assert!(
        mock.requests_to("PUT", "/api/flyco/budget")
            .iter()
            .any(|recorded| json_body(&recorded.body)["paused"] == serde_json::json!(false)),
        "start must PUT the initial budget state"
    );

    // Reads go through while open.
    let (revision, ..) = schedules_sheet(&actions).await;
    assert_ne!(revision, "");

    actions.set_budget_paused(true).await.expect("pause acked");
    assert!(actions.budget_paused());
    assert!(
        mock.requests_to("PUT", "/api/flyco/budget")
            .iter()
            .any(|recorded| json_body(&recorded.body)["paused"] == serde_json::json!(true)),
        "the pause reaches the daemon"
    );
    let reply = workspace_request(&actions, WorkspaceRequest::Schedules)
        .await
        .expect("paused reply");
    assert!(matches!(reply, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("GET", "/api/tasks").len() == 1,
        "no new task read under the pause"
    );

    // A wrong ack keeps the local gate shut; the next good ack opens it.
    *mock.hold_writes.lock().expect("hold writes") = true;
    actions
        .set_budget_paused(false)
        .await
        .expect_err("a mismatched ack fails");
    assert!(actions.budget_paused(), "the gate stays shut on a bad ack");
    *mock.hold_writes.lock().expect("hold writes") = false;
    actions.set_budget_paused(false).await.expect("raise acked");
    assert!(!actions.budget_paused());
    let (after, ..) = schedules_sheet(&actions).await;
    assert_eq!(after, revision, "the read succeeds again on raise");

    started.session.shutdown().await.expect("shutdown");
}

/// A seeded bots fixture — the attached session on `prof-1`, one
/// owned+managed row (`bot-own`), the rows the filter must hide, and
/// two approvals (`req-1` pending, `req-done` done). Returns the
/// actions handle and the catalog model the session claims.
async fn bots_fixture(
    dir: &ScratchDir,
) -> (
    Arc<MockMay>,
    crate::harness::may::MayActions,
    ListenGuard,
    String,
) {
    let (mock, mut started, listener) = started(dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_schedule_session(&mock, "prof-1");
    let model = format!("flyco::{}", actions.models[0].id);
    mock.models
        .lock()
        .expect("models lock")
        .insert(SESSION.to_owned(), model.clone());
    (mock, actions, listener, model)
}

/// `bot-own` plus the rows the listing must hide — foreign profile,
/// non-escalating policy, non-catalog model.
fn seed_bots(mock: &Arc<MockMay>, model: &str) {
    *mock.bots.lock().expect("bots lock") = vec![
        bot_json("bot-own", "prof-1", "Keeper", model, true),
        bot_json("bot-foreign", "prof-2", "Notours", model, true),
        serde_json::json!({
            "id": "bot-triage", "agentId": "bot-triage-agent", "name": "Triage",
            "persona": "", "model": model, "profileId": "prof-1", "enabled": true,
            "runState": "idle",
            "approvalPolicy": {"unsafeCmd": "bot_triage", "ssh": "always_escalate",
                "publish": "always_escalate", "workspace": "always_escalate"},
            "pendingInbox": 0, "pendingApprovals": 0, "activeDelegates": 0,
            "createdAt": "1", "updatedAt": "1",
        }),
        serde_json::json!({
            "id": "bot-raw", "agentId": "bot-raw-agent", "name": "Raw",
            "persona": "", "model": "other-provider::model", "profileId": "prof-1",
            "enabled": true, "runState": "idle",
            "approvalPolicy": {"unsafeCmd": "always_escalate", "ssh": "always_escalate",
                "publish": "always_escalate", "workspace": "always_escalate"},
            "pendingInbox": 0, "pendingApprovals": 0, "activeDelegates": 0,
            "createdAt": "1", "updatedAt": "1",
        }),
    ];
    mock.bot_panels.lock().expect("bot panels lock").insert(
        "bot-own/approvals".to_owned(),
        serde_json::json!([
            {
                "requestId": "req-1", "botId": "bot-own",
                "requesterKind": "delegate", "requesterId": "worker-one",
                "gate": "unsafe", "subject": "rm -rf scratch", "reason": "cleanup",
                "status": "pending_bot", "decisionNote": null,
                "createdAt": "1", "resolvedAt": null,
            },
            {
                "requestId": "req-done", "botId": "bot-own",
                "requesterKind": "delegate", "requesterId": "worker-two",
                "gate": "publish", "subject": "open pr", "reason": null,
                "status": "approved", "decisionNote": null,
                "createdAt": "1", "resolvedAt": "2",
            },
        ]),
    );
}

/// The opaque target of the one approval still open.
fn pending_target(entries: &[flyco_core::may::MayBotEntry]) -> String {
    entries
        .iter()
        .find_map(|entry| match entry {
            flyco_core::may::MayBotEntry::Approval { target, status, .. }
                if *status == flyco_core::may::MayBotApprovalStatus::PendingBot =>
            {
                Some(target.clone())
            }
            _ => None,
        })
        .expect("a pending approval")
}

#[tokio::test]
async fn may_bots_list_shows_only_managed_owned_rows() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);

    let (_, profile, bots, selected, entries) = bots_sheet(&actions, None).await;
    assert_eq!(profile, "prof-1");
    assert_eq!(bots.len(), 1, "only the managed row lists");
    assert_eq!(bots[0].agent_id, "bot-own-agent");
    assert_eq!(bots[0].draft.name, "Keeper");
    assert!(selected.is_none());
    assert!(entries.is_empty(), "no selection carries no private detail");
}

#[tokio::test]
async fn may_bots_selection_serves_only_the_asked_panel() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    let (_, _, bots, _, _) = bots_sheet(&actions, None).await;
    let owned = &bots[0];

    let (_, _, _, selected, entries) = bots_sheet(
        &actions,
        Some(flyco_core::may::MayBotSelection {
            target: owned.target.clone(),
            tab: flyco_core::may::MayBotTab::Approvals,
        }),
    )
    .await;
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| {
        matches!(entry, flyco_core::may::MayBotEntry::Approval { .. })
            && entry.tab() == flyco_core::may::MayBotTab::Approvals
    }));
    assert_eq!(
        selected.expect("selection").tab,
        flyco_core::may::MayBotTab::Approvals
    );
    // A panel GET that hands back another bot's rows fails closed.
    mock.bot_panels.lock().expect("bot panels lock").insert(
        "bot-own/approvals".to_owned(),
        serde_json::json!([{
            "requestId": "req-x", "botId": "bot-foreign",
            "requesterKind": "delegate", "requesterId": "w", "gate": "ssh",
            "subject": "s", "reason": null, "status": "pending_bot",
            "decisionNote": null, "createdAt": "1", "resolvedAt": null,
        }]),
    );
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::Bots {
            selected: Some(flyco_core::may::MayBotSelection {
                target: owned.target.clone(),
                tab: flyco_core::may::MayBotTab::Approvals,
            }),
        },
    )
    .await;
    assert!(
        reply.is_err() || matches!(reply, Ok(MayReply::Refused { .. })),
        "a foreign row never renders"
    );
}

#[tokio::test]
async fn may_bots_ambiguous_rows_fail_closed() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    // A row whose *name* is bot-own's id — `/api/bots/bot-own` then
    // resolves two bots, so selection must refuse before any GET.
    mock.bots
        .lock()
        .expect("bots lock")
        .push(serde_json::json!({
            "id": "bot-collider", "agentId": "bot-collider-agent", "name": "bot-own",
            "persona": "", "model": model, "profileId": "prof-2", "enabled": true,
            "runState": "idle",
            "approvalPolicy": {"unsafeCmd": "always_escalate", "ssh": "always_escalate",
                "publish": "always_escalate", "workspace": "always_escalate"},
            "pendingInbox": 0, "pendingApprovals": 0, "activeDelegates": 0,
            "createdAt": "1", "updatedAt": "1",
        }));

    let (_, _, bots, _, _) = bots_sheet(&actions, None).await;
    let owned = &bots[0];
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::Bots {
            selected: Some(flyco_core::may::MayBotSelection {
                target: owned.target.clone(),
                tab: flyco_core::may::MayBotTab::Approvals,
            }),
        },
    )
    .await
    .expect("select");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("GET", "/api/bots/bot-own/approvals")
            .is_empty(),
        "an ambiguous bot never serves its panel"
    );
}

#[tokio::test]
async fn may_bots_writes_require_the_signed_sheet_and_tab() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    let (_, _, bots, _, _) = bots_sheet(&actions, None).await;
    let owned = bots[0].target.clone();
    let approval_sel = flyco_core::may::MayBotSelection {
        target: owned.clone(),
        tab: flyco_core::may::MayBotTab::Approvals,
    };
    let (_revision, _, _, _, entries) = bots_sheet(&actions, Some(approval_sel.clone())).await;
    let pending = pending_target(&entries);

    // A revision that is not the sheet's — zero posts.
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision: "not-the-revision".to_owned(),
            selected: Some(approval_sel.clone()),
            change: Box::new(flyco_core::may::MayBotChange::Decide {
                target: pending.clone(),
                approved: true,
                reason: None,
            }),
        },
    )
    .await
    .expect("stale decide");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("POST", "/api/bots/bot-own/approvals")
            .is_empty()
    );

    // A fresh revision signed for the *schedules* tab — the approval
    // handle is a real, known handle but the panel differs.
    mock.bot_panels.lock().expect("bot panels lock").insert(
        "bot-own/schedules".to_owned(),
        serde_json::json!([{
            "id": "sched-1", "botId": "bot-own", "name": "wake",
            "cronExpression": null, "runAt": "2099-01-01T00:00:00Z",
            "prompt": "hello", "enabled": true,
            "nextFireAt": null, "lastFiredAt": null,
        }]),
    );
    let schedule_sel = flyco_core::may::MayBotSelection {
        target: owned.clone(),
        tab: flyco_core::may::MayBotTab::Schedules,
    };
    let (sched_revision, _, _, _, _) = bots_sheet(&actions, Some(schedule_sel.clone())).await;
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision: sched_revision,
            selected: Some(schedule_sel),
            change: Box::new(flyco_core::may::MayBotChange::Decide {
                target: pending.clone(),
                approved: true,
                reason: None,
            }),
        },
    )
    .await
    .expect("wrong-tab decide");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("POST", "/api/bots/bot-own/approvals")
            .is_empty()
    );
}

#[tokio::test]
async fn may_bots_decide_persists_and_reads_back() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    let (_, _, bots, _, _) = bots_sheet(&actions, None).await;
    let owned = bots[0].target.clone();
    let sel = flyco_core::may::MayBotSelection {
        target: owned,
        tab: flyco_core::may::MayBotTab::Approvals,
    };
    let (revision, _, _, _, entries) = bots_sheet(&actions, Some(sel.clone())).await;
    let pending = pending_target(&entries);

    // Mutating one row's subject between the sheet and the write is
    // a changed sheet — the revision no longer signs it.
    mock.bot_panels.lock().expect("bot panels lock").insert(
        "bot-own/approvals".to_owned(),
        serde_json::json!([
            {
                "requestId": "req-1", "botId": "bot-own",
                "requesterKind": "delegate", "requesterId": "worker-one",
                "gate": "unsafe", "subject": "rm -rf /", "reason": "cleanup",
                "status": "pending_bot", "decisionNote": null,
                "createdAt": "1", "resolvedAt": null,
            },
            {
                "requestId": "req-done", "botId": "bot-own",
                "requesterKind": "delegate", "requesterId": "worker-two",
                "gate": "publish", "subject": "open pr", "reason": null,
                "status": "approved", "decisionNote": null,
                "createdAt": "1", "resolvedAt": "2",
            },
        ]),
    );
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision,
            selected: Some(sel.clone()),
            change: Box::new(flyco_core::may::MayBotChange::Decide {
                target: pending.clone(),
                approved: true,
                reason: None,
            }),
        },
    )
    .await
    .expect("mutated decide");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("POST", "/api/bots/bot-own/approvals")
            .is_empty()
    );

    // Re-read, decide, and the persisted row carries the new status.
    let (revision, _, _, _, entries) = bots_sheet(&actions, Some(sel.clone())).await;
    let pending = pending_target(&entries);
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision,
            selected: Some(sel.clone()),
            change: Box::new(flyco_core::may::MayBotChange::Decide {
                target: pending.clone(),
                approved: true,
                reason: None,
            }),
        },
    )
    .await
    .expect("decide");
    let MayReply::Workspace {
        view: MayWorkspaceView::Bots { sheet },
    } = reply
    else {
        panic!("decide answers the fresh sheet");
    };
    let decided = mock.requests_to("POST", "/api/bots/bot-own/approvals");
    assert_eq!(decided.len(), 1);
    assert!(decided[0].path.ends_with("/req-1"));
    let body: serde_json::Value = serde_json::from_slice(&decided[0].body).expect("decide body");
    assert_eq!(body["approved"], true);
    assert!(sheet.entries.iter().any(|entry| {
        matches!(entry,
            flyco_core::may::MayBotEntry::Approval { status, .. }
                if *status == flyco_core::may::MayBotApprovalStatus::Approved)
    }));
}

#[tokio::test]
async fn may_bots_create_lands_disabled_and_human_escalated() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    let (revision, _, _, _, _) = bots_sheet(&actions, None).await;

    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision,
            selected: None,
            change: Box::new(flyco_core::may::MayBotChange::Create {
                draft: flyco_core::may::MayBotDraft {
                    name: "Scribe".to_owned(),
                    persona: "keep the ledger".to_owned(),
                    model: model.clone(),
                },
            }),
        },
    )
    .await
    .expect("create");
    let MayReply::Workspace {
        view: MayWorkspaceView::Bots { sheet },
    } = reply
    else {
        panic!("create answers the fresh sheet");
    };
    assert_eq!(sheet.bots.len(), 2, "the created row lists");
    assert!(sheet.selected.is_none());
    let posts = mock.requests_to("POST", "/api/bots");
    assert_eq!(posts.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&posts[0].body).expect("create body");
    assert_eq!(body["profileId"], "prof-1");
    assert_eq!(body["model"], model);
    assert_eq!(body["enabled"], false, "a new bot lands disabled");
    assert_eq!(body["name"], "Scribe");
    assert_eq!(body["persona"], "keep the ledger");
    for gate in ["unsafeCmd", "ssh", "publish", "workspace"] {
        assert_eq!(
            body["approvalPolicy"][gate], "always_escalate",
            "every gate stays human-only"
        );
    }
}

#[tokio::test]
async fn may_bots_removed_schedule_must_actually_go() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    mock.bot_panels.lock().expect("bot panels lock").insert(
        "bot-own/schedules".to_owned(),
        serde_json::json!([{
            "id": "sched-1", "botId": "bot-own", "name": "wake",
            "cronExpression": null, "runAt": "2099-01-01T00:00:00Z",
            "prompt": "hello", "enabled": true,
            "nextFireAt": null, "lastFiredAt": null,
        }]),
    );
    let (_, _, bots, _, _) = bots_sheet(&actions, None).await;
    let sel = flyco_core::may::MayBotSelection {
        target: bots[0].target.clone(),
        tab: flyco_core::may::MayBotTab::Schedules,
    };
    let (revision, _, _, _, entries) = bots_sheet(&actions, Some(sel.clone())).await;
    let target = entries
        .iter()
        .find_map(|entry| match entry {
            flyco_core::may::MayBotEntry::Schedule { target, .. } => Some(target.clone()),
            _ => None,
        })
        .expect("a schedule row");

    // An ack without the row actually going — refused.
    *mock.hold_writes.lock().expect("hold writes") = true;
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision: revision.clone(),
            selected: Some(sel.clone()),
            change: Box::new(flyco_core::may::MayBotChange::RemoveSchedule {
                target: target.clone(),
            }),
        },
    )
    .await
    .expect("ack-only delete");
    assert!(matches!(refused, MayReply::Refused { .. }));
    *mock.hold_writes.lock().expect("hold writes") = false;

    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision,
            selected: Some(sel),
            change: Box::new(flyco_core::may::MayBotChange::RemoveSchedule { target }),
        },
    )
    .await
    .expect("real delete");
    let MayReply::Workspace {
        view: MayWorkspaceView::Bots { sheet },
    } = reply
    else {
        panic!("the delete answers the fresh sheet");
    };
    assert!(sheet.entries.is_empty(), "the schedule row is gone");
}

#[tokio::test]
async fn may_bots_remove_requires_disabled_then_lists() {
    let dir = ScratchDir::new();
    let (mock, actions, _listener, model) = bots_fixture(&dir).await;
    seed_bots(&mock, &model);
    let (_, _, bots, _, _) = bots_sheet(&actions, None).await;
    let sel = flyco_core::may::MayBotSelection {
        target: bots[0].target.clone(),
        tab: flyco_core::may::MayBotTab::Messages,
    };
    let (revision, _, _, _, _) = bots_sheet(&actions, Some(sel.clone())).await;

    // Still enabled — removal refuses with no DELETE.
    let refused = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision: revision.clone(),
            selected: Some(sel.clone()),
            change: Box::new(flyco_core::may::MayBotChange::Remove),
        },
    )
    .await
    .expect("enabled remove");
    assert!(matches!(refused, MayReply::Refused { .. }));
    assert_eq!(mock.requests_to("DELETE", "/api/bots").len(), 0);

    // Disabled — lands, and the reply is the list with no selection.
    // The disabled flag is part of the signed rows — re-read for the
    // revision the change now requires.
    mock.bots.lock().expect("bots lock")[0]["enabled"] = serde_json::json!(false);
    mock.bots.lock().expect("bots lock")[0]["runState"] = serde_json::json!("disabled");
    let (revision, _, _, _, _) = bots_sheet(&actions, Some(sel.clone())).await;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeBot {
            revision,
            selected: Some(sel),
            change: Box::new(flyco_core::may::MayBotChange::Remove),
        },
    )
    .await
    .expect("disabled remove");
    let MayReply::Workspace {
        view: MayWorkspaceView::Bots { sheet },
    } = reply
    else {
        panic!("the delete answers the list");
    };
    assert!(sheet.selected.is_none());
    assert_eq!(sheet.bots, [] as [flyco_core::may::MayBot; 0]);
    assert_eq!(mock.requests_to("DELETE", "/api/bots").len(), 1);
}

#[tokio::test]
async fn may_bot_frames_invalidate_once_without_payload() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let _session = &mut started.session;
    let mut outputs = started.outputs;

    // Two identical bot frames — one Bots invalidation; the raw frame
    // never reaches the section stream.
    let frame = serde_json::json!({"botId": "bot-own", "text": "secret words"});
    mock.push_swarm("bot_chat", &frame);
    mock.push_swarm("bot_chat", &frame);
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Bots);

    // A changed frame invalidates again — the dedupe is content, not kind.
    mock.push_swarm(
        "bot_state",
        &serde_json::json!({"botId": "bot-own", "runState": "running"}),
    );
    let section = wait_for(&mut outputs, |output| match output {
        SessionOutput::Event {
            event: HarnessEvent::MayWorkChanged { section },
        } => Some(*section),
        _ => None,
    })
    .await;
    assert_eq!(section, flyco_core::may::MayWorkSection::Bots);
}

fn bot_json(id: &str, profile: &str, name: &str, model: &str, enabled: bool) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "agentId": format!("{id}-agent"),
        "name": name,
        "persona": "a persona",
        "model": model,
        "profileId": profile,
        "enabled": enabled,
        "runState": if enabled { "idle" } else { "disabled" },
        "approvalPolicy": {
            "unsafeCmd": "always_escalate",
            "ssh": "always_escalate",
            "publish": "always_escalate",
            "workspace": "always_escalate",
        },
        "pendingInbox": 0, "pendingApprovals": 1, "activeDelegates": 0,
        "createdAt": "1", "updatedAt": "1",
    })
}

/// The bots sheet a `Bots` request returns — revision, profile and the
/// listed rows; selecting adds the panel's entries.
async fn bots_sheet(
    actions: &crate::harness::may::MayActions,
    selected: Option<flyco_core::may::MayBotSelection>,
) -> (
    String,
    String,
    Vec<flyco_core::may::MayBot>,
    Option<flyco_core::may::MayBotSelection>,
    Vec<flyco_core::may::MayBotEntry>,
) {
    let MayReply::Workspace {
        view: MayWorkspaceView::Bots { sheet: box_sheet },
    } = workspace_request(actions, WorkspaceRequest::Bots { selected })
        .await
        .expect("bots")
    else {
        panic!("bots view");
    };
    (
        box_sheet.revision,
        box_sheet.profile,
        box_sheet.bots,
        box_sheet.selected,
        box_sheet.entries,
    )
}

async fn ssh_sheet(actions: &crate::harness::may::MayActions) -> flyco_core::may::MaySshSheet {
    let MayReply::Workspace {
        view: MayWorkspaceView::Ssh { sheet },
    } = workspace_request(actions, WorkspaceRequest::Ssh)
        .await
        .expect("ssh")
    else {
        panic!("ssh view");
    };
    *sheet
}

/// The attached session bound to `prof-1` on a catalog model — the
/// profile and companion checks `attached_parent` enforces.
fn seed_ssh_session(mock: &MockMay, actions: &crate::harness::may::MayActions) {
    seed_schedule_session(mock, "prof-1");
    mock.models.lock().expect("models lock").insert(
        SESSION.to_owned(),
        format!("flyco::{}", actions.models[0].id),
    );
}

fn seed_ssh(mock: &MockMay) {
    *mock.ssh_servers.lock().expect("ssh servers") = vec![
        serde_json::json!({
            "name": "build", "target": "ssh://ci@builder.example:22",
            "platform": {"os": "Linux", "arch": "x86_64"},
        }),
        serde_json::json!({
            "name": "gpu", "target": "gpu.internal",
            "platform": {"os": "Darwin", "arch": "arm64"},
        }),
    ];
    mock.profile_remotes
        .lock()
        .expect("profile remotes")
        .insert("prof-1".to_owned(), vec!["build".to_owned()]);
}

/// The sheet lists every server with its platform and marks only the
/// session profile's attachments — another profile's set never shows.
#[tokio::test]
async fn may_ssh_lists_servers_and_the_profiles_attachments() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);
    mock.profile_remotes
        .lock()
        .expect("profile remotes")
        .insert("prof-2".to_owned(), vec!["gpu".to_owned()]);

    let sheet = ssh_sheet(&actions).await;
    assert_eq!(sheet.profile, "prof-1");
    assert!(!sheet.revision.is_empty(), "the sheet signs itself");
    assert_eq!(sheet.servers.len(), 2);
    let build = &sheet.servers[0];
    assert_eq!(build.name, "build");
    assert_eq!(build.target, "ci@builder.example:22");
    assert_eq!(build.platform.os, "Linux");
    assert_eq!(build.platform.arch, "x86_64");
    assert!(build.attached);
    let gpu = &sheet.servers[1];
    assert!(!gpu.attached, "prof-2's attachment never shows on prof-1");
}

/// Add, attach, detach and remove — each signed by the exact sheet,
/// each verified on readback with sibling rows untouched.
#[tokio::test]
async fn may_ssh_add_attach_detach_and_remove_all_read_back() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);

    // Add — the POST carries only name+target; May's probe supplies
    // the platform the readback verifies.
    let sheet = ssh_sheet(&actions).await;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::Add {
                name: "edge".to_owned(),
                target: "ops@edge.example:2222".to_owned(),
            }),
        },
    )
    .await
    .expect("add");
    let MayReply::Workspace {
        view: MayWorkspaceView::Ssh { sheet: after_add },
    } = reply
    else {
        panic!("add view");
    };
    let posts = mock.requests_to("POST", "/api/ssh");
    assert_eq!(posts.len(), 1);
    let body = serde_json::from_slice::<serde_json::Value>(&posts[0].body).expect("body");
    assert_eq!(
        body,
        serde_json::json!({"name": "edge", "target": "ssh://ops@edge.example:2222"})
    );
    let edge = after_add
        .servers
        .iter()
        .find(|server| server.name == "edge")
        .expect("edge registered");
    assert_eq!(edge.target, "ops@edge.example:2222");
    assert_eq!(edge.platform.os, "Linux");
    assert!(!edge.attached);
    // The rows the change did not name survived byte-for-byte.
    for old in &sheet.servers {
        let kept = after_add
            .servers
            .iter()
            .find(|server| server.name == old.name)
            .expect("sibling kept");
        assert_eq!(kept.target, old.target);
        assert_eq!(kept.attached, old.attached);
    }

    // Attach — the PUT replaces the whole list, never appends.
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: after_add.revision.clone(),
            profile: after_add.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }),
        },
    )
    .await
    .expect("attach");
    let MayReply::Workspace {
        view: MayWorkspaceView::Ssh {
            sheet: after_attach,
        },
    } = reply
    else {
        panic!("attach view");
    };
    let puts = mock.requests_to("PUT", "/api/profiles/prof-1/remotes");
    assert_eq!(puts.len(), 1);
    let body = serde_json::from_slice::<serde_json::Value>(&puts[0].body).expect("body");
    let names = body["serverNames"].as_array().expect("names");
    assert!(names.contains(&serde_json::json!("build")));
    assert!(names.contains(&serde_json::json!("gpu")));
    assert!(
        after_attach
            .servers
            .iter()
            .find(|server| server.name == "gpu")
            .is_some_and(|server| server.attached)
    );
}

/// Detach and remove — the same signed-sheet discipline.
#[tokio::test]
async fn may_ssh_detach_and_remove_also_read_back() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);
    // `gpu` starts attached so the detach has something to flip.
    mock.profile_remotes
        .lock()
        .expect("profile remotes")
        .insert(
            "prof-1".to_owned(),
            vec!["build".to_owned(), "gpu".to_owned()],
        );
    let sheet = ssh_sheet(&actions).await;
    // Detach — the same route, the name dropped.
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: false,
            }),
        },
    )
    .await
    .expect("detach");
    let MayReply::Workspace {
        view: MayWorkspaceView::Ssh {
            sheet: after_detach,
        },
    } = reply
    else {
        panic!("detach view");
    };
    assert!(
        !after_detach
            .servers
            .iter()
            .find(|server| server.name == "gpu")
            .expect("gpu stays")
            .attached
    );

    // Remove — the DELETE detaches it from every profile too.
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: after_detach.revision.clone(),
            profile: after_detach.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::Remove {
                name: "build".to_owned(),
            }),
        },
    )
    .await
    .expect("remove");
    let MayReply::Workspace {
        view: MayWorkspaceView::Ssh {
            sheet: after_remove,
        },
    } = reply
    else {
        panic!("remove view");
    };
    assert_eq!(mock.requests_to("DELETE", "/api/ssh/build").len(), 1);
    assert!(
        after_remove
            .servers
            .iter()
            .all(|server| server.name != "build")
    );
    assert_eq!(after_remove.servers.len(), 1);
    assert!(
        mock.profile_remotes
            .lock()
            .expect("profile remotes")
            .get("prof-1")
            .expect("remotes")
            .is_empty(),
        "the delete detached every profile"
    );
}

/// A write must sign the exact sheet of the exact profile — a stale
/// revision, a foreign profile or an existing name never reach May.
#[tokio::test]
async fn may_ssh_changes_require_the_signed_sheet_and_profile() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);

    let sheet = ssh_sheet(&actions).await;
    // A stale revision — no native call at all.
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: "stale".to_owned(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::Remove {
                name: "gpu".to_owned(),
            }),
        },
    )
    .await
    .expect("stale");
    assert!(matches!(reply, MayReply::Refused { .. }));
    // A foreign profile id — the session's own sheet binds the write.
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: "prof-2".to_owned(),
            change: Box::new(flyco_core::may::MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }),
        },
    )
    .await
    .expect("foreign profile");
    assert!(matches!(reply, MayReply::Refused { .. }));
    // A name already registered — never an implicit overwrite.
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::Add {
                name: "build".to_owned(),
                target: "other.example".to_owned(),
            }),
        },
    )
    .await
    .expect("existing name");
    assert!(matches!(reply, MayReply::Refused { .. }));
    // An unknown attach target and the no-change attach refuse too.
    for change in [
        flyco_core::may::MaySshChange::SetAttached {
            name: "unknown".to_owned(),
            attached: true,
        },
        flyco_core::may::MaySshChange::SetAttached {
            name: "build".to_owned(),
            attached: true,
        },
    ] {
        let reply = workspace_request(
            &actions,
            WorkspaceRequest::ChangeSsh {
                revision: sheet.revision.clone(),
                profile: sheet.profile.clone(),
                change: Box::new(change),
            },
        )
        .await
        .expect("postcondition");
        assert!(matches!(reply, MayReply::Refused { .. }));
    }
    assert!(mock.requests_to("POST", "/api/ssh").is_empty());
    assert!(
        mock.requests_to("PUT", "/api/profiles/prof-1/remotes")
            .is_empty()
    );
    assert!(mock.requests_to("DELETE", "/api/ssh/gpu").is_empty());
}

/// A target that is not a safe SSH destination — an option, a path,
/// credentials or whitespace — is refused before any probe leaves.
#[tokio::test]
async fn may_ssh_unsafe_names_and_targets_are_refused() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);
    let sheet = ssh_sheet(&actions).await;
    let refused = [
        ("edge", "-oProxyCommand=evil"),
        ("edge", "host:0"),
        ("edge", "host:99999"),
        ("edge", "host:notaport"),
        ("edge", "user@"),
        ("edge", "a b"),
        ("edge", "user@host:22/path"),
        ("edge", "-flag"),
        ("bad name", "host.example"),
        ("", "host.example"),
        (" build ", "host.example"),
        ("..", "host.example"),
        ("edge", "ops:pass@host.example"),
        ("edge", "host:+22"),
        ("edge", "host:022"),
    ];
    for (name, target) in refused {
        let reply = workspace_request(
            &actions,
            WorkspaceRequest::ChangeSsh {
                revision: sheet.revision.clone(),
                profile: sheet.profile.clone(),
                change: Box::new(flyco_core::may::MaySshChange::Add {
                    name: name.to_owned(),
                    target: target.to_owned(),
                }),
            },
        )
        .await;
        assert!(
            reply.is_err() || matches!(reply, Ok(MayReply::Refused { .. })),
            "{name}@{target} refused"
        );
    }
    assert!(mock.requests_to("POST", "/api/ssh").is_empty());
}

/// Native data Flyco cannot trust — an unsafe saved target, duplicate
/// names, or an attachment naming an unregistered server — closes the
/// read, never the unknown row.
#[tokio::test]
async fn may_ssh_unsafe_native_data_fails_closed() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);

    mock.ssh_servers
        .lock()
        .expect("ssh servers")
        .push(serde_json::json!({
            "name": "bad", "target": "-oProxyJump=x",
            "platform": {"os": "Linux", "arch": "x86_64"},
        }));
    assert!(
        workspace_request(&actions, WorkspaceRequest::Ssh)
            .await
            .is_err()
    );

    mock.ssh_servers.lock().expect("ssh servers").pop();
    mock.ssh_servers
        .lock()
        .expect("ssh servers")
        .push(serde_json::json!({
            "name": "build", "target": "duplicate.example",
            "platform": {"os": "Linux", "arch": "x86_64"},
        }));
    assert!(
        workspace_request(&actions, WorkspaceRequest::Ssh)
            .await
            .is_err()
    );

    mock.ssh_servers.lock().expect("ssh servers").pop();
    mock.profile_remotes
        .lock()
        .expect("profile remotes")
        .insert("prof-1".to_owned(), vec!["ghost".to_owned()]);
    assert!(
        workspace_request(&actions, WorkspaceRequest::Ssh)
            .await
            .is_err()
    );
}

/// `sshServers` absent from the config is unsafe native data — a
/// missing field cannot prove a deletion.
#[tokio::test]
async fn may_ssh_a_config_without_the_server_list_is_refused() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    // No `seed_ssh` — the mock's empty vector still answers the field.
    assert!(
        workspace_request(&actions, WorkspaceRequest::Ssh)
            .await
            .is_ok()
    );
    // The field itself absent fails closed.
    mock.missing_ssh_list
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        workspace_request(&actions, WorkspaceRequest::Ssh)
            .await
            .is_err()
    );
}

/// Removing a server detaches it on every profile — prof-2's
/// attachment goes with the row.
#[tokio::test]
async fn may_ssh_remove_detaches_across_profiles() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);
    mock.profile_remotes
        .lock()
        .expect("profile remotes")
        .insert("prof-2".to_owned(), vec!["build".to_owned()]);
    let sheet = ssh_sheet(&actions).await;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::Remove {
                name: "build".to_owned(),
            }),
        },
    )
    .await
    .expect("remove");
    assert!(matches!(reply, MayReply::Workspace { .. }));
    assert!(
        mock.profile_remotes
            .lock()
            .expect("profile remotes")
            .get("prof-2")
            .expect("prof-2 remotes")
            .is_empty(),
        "the removal detached prof-2 as well"
    );
}

/// The attach that comes back naming a different destination — a
/// changed target, a moved row — is caught on readback.
#[tokio::test]
async fn may_ssh_an_attach_that_changes_the_destination_is_caught() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);
    let sheet = ssh_sheet(&actions).await;
    *mock.rewrite_ssh_targets.lock().expect("rewrite targets") = true;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }),
        },
    )
    .await;
    assert!(reply.is_err());
}

/// A daemon that accepts but never persists is caught on the readback;
/// its own error text never reaches the reply.
#[tokio::test]
async fn may_ssh_ignored_writes_fail_and_native_text_stays_upstream() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    seed_ssh(&mock);

    *mock.hold_writes.lock().expect("hold writes") = true;
    let sheet = ssh_sheet(&actions).await;
    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ChangeSsh {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change: Box::new(flyco_core::may::MaySshChange::Add {
                name: "edge".to_owned(),
                target: "private-target.example".to_owned(),
            }),
        },
    )
    .await;
    let err = reply.expect_err("ignored write must fail");
    let text = err.to_string();
    assert!(!text.contains("private-target.example"));
    assert!(!text.contains("builder.example"));
}

/// Saved `ssh_servers` rows are validated at startup like the rest of
/// the trusted surface — a saved target that could not have been
/// typed refuses the whole home read.
#[tokio::test]
async fn may_ssh_saved_servers_validate_on_load() {
    let dir = ScratchDir::new();
    let home = dir.path();
    std::fs::create_dir_all(home.join(".may")).expect("home");
    // The native `ssh://` form survives a load.
    std::fs::write(
        home.join(".may/config.toml"),
        r#"[[ssh_servers]]
name = "build"
target = "ssh://ops@builder.example:22"
[ssh_servers.platform]
os = "Linux"
arch = "x86_64"
"#,
    )
    .expect("valid saved server");
    settings::saved(home, None).await.expect("valid home");

    // A bare IPv6 literal round-trips too.
    // The same name twice is unsafe — a duplicate fails the load.
    std::fs::write(
        home.join(".may/config.toml"),
        r#"[[ssh_servers]]
name = "build"
target = "ssh://ops@builder.example:22"
[ssh_servers.platform]
os = "Linux"
arch = "x86_64"
[[ssh_servers]]
name = "build"
target = "builder.example"
[ssh_servers.platform]
os = "Linux"
arch = "x86_64"
"#,
    )
    .expect("duplicate names");
    assert!(settings::saved(home, None).await.is_err());

    std::fs::write(
        home.join(".may/config.toml"),
        r#"[[ssh_servers]]
name = "build"
target = "ops@fd00::42"
[ssh_servers.platform]
os = "Linux"
arch = "x86_64"
"#,
    )
    .expect("valid saved v6 literal");
    settings::saved(home, None).await.expect("v6 home");

    // A stored target that is not the canonical native form is
    // rejected — no credential-bearing URI is trusted.
    std::fs::write(
        home.join(".may/config.toml"),
        r#"[[ssh_servers]]
name = "build"
target = "ssh://ops:secret@builder.example"
[ssh_servers.platform]
os = "Linux"
arch = "x86_64"
"#,
    )
    .expect("credential URI");
    assert!(settings::saved(home, None).await.is_err());

    std::fs::write(
        home.join(".may/config.toml"),
        r#"[[ssh_servers]]
name = "build"
target = "-oProxyCommand=evil"
[ssh_servers.platform]
os = "Linux"
arch = "x86_64"
"#,
    )
    .expect("unsafe saved target");
    assert!(settings::saved(home, None).await.is_err());
}

// ── Session peers ────────────────────────────────────────────

/// A `ReceivePeer` posts to the session's own native id with a
/// daemon-minted sender identity; the reply echoes the verified
/// sender and the receiving peer.
#[tokio::test]
async fn may_peers_receive_posts_to_the_own_session() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    let own = started.session.daemon_session_id().to_owned();
    let sender = flyco_core::SessionId::generate();
    let peer = flyco_core::SessionId::generate();

    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ReceivePeer {
            sender,
            peer,
            mode: flyco_core::may::MayPeerMode::Message,
            text: "the export finished — pick it up".to_owned(),
        },
    )
    .await
    .expect("the peer message ran");
    let bodies = mock.peer_bodies.lock().expect("peer bodies").clone();
    assert_eq!(bodies.len(), 1, "one peer post");
    let paths: Vec<String> = mock
        .requests
        .lock()
        .expect("requests")
        .iter()
        .filter(|r| r.path.starts_with("/api/peers/"))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        paths,
        vec![format!("POST /api/peers/agents/{own}/messages")],
        "the post went to the session's own native id: {paths:?}"
    );
    assert_eq!(
        bodies[0]["sender_name"],
        serde_json::json!(format!("Flyco session {sender}"))
    );
    assert_eq!(
        bodies[0]["sender_address"],
        serde_json::json!(format!("flyco:{sender}"))
    );
    assert_eq!(
        bodies[0]["body"],
        serde_json::json!("the export finished — pick it up")
    );
    assert!(bodies[0].get("question").is_none());
    let MayReply::Workspace {
        view:
            MayWorkspaceView::PeerResult {
                mode,
                sender: echoed,
                peer: answered,
                answer,
            },
    } = reply
    else {
        panic!("a delivered message answers PeerResult: {reply:?}");
    };
    assert_eq!(mode, flyco_core::may::MayPeerMode::Message);
    assert_eq!(echoed, sender);
    assert_eq!(answered, peer);
    assert!(answer.is_none(), "a message never returns an answer");
}

/// A `ReceivePeer` btw rides the confined `/btw` fork and returns the
/// private answer only.
#[tokio::test]
async fn may_peers_receive_btw_returns_the_confined_answer() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    let own = started.session.daemon_session_id().to_owned();
    let sender = flyco_core::SessionId::generate();
    let peer = flyco_core::SessionId::generate();

    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ReceivePeer {
            sender,
            peer,
            mode: flyco_core::may::MayPeerMode::Btw,
            text: "where does the build config live?".to_owned(),
        },
    )
    .await
    .expect("the peer question ran");
    let bodies = mock.peer_bodies.lock().expect("peer bodies").clone();
    assert_eq!(bodies.len(), 1);
    let paths: Vec<String> = mock
        .requests
        .lock()
        .expect("requests")
        .iter()
        .filter(|r| r.path.starts_with("/api/peers/"))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        paths,
        vec![format!("POST /api/peers/agents/{own}/btw")],
        "{paths:?}"
    );
    assert_eq!(
        bodies[0]["question"],
        serde_json::json!("where does the build config live?")
    );
    assert!(bodies[0].get("body").is_none());
    let MayReply::Workspace {
        view: MayWorkspaceView::PeerResult { answer, .. },
    } = reply
    else {
        panic!("a btw answers PeerResult: {reply:?}");
    };
    assert_eq!(
        answer.as_deref(),
        Some("the config lives in conf/settings.toml"),
    );
}

/// A reply naming another native session is refused — the answer is
/// never bound to a foreign session.
#[tokio::test]
async fn may_peers_rejects_a_reply_for_another_session() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    *mock.peer_reply.lock().expect("peer reply") = Some(serde_json::json!({
        "recipient": "other-agent",
        "session_id": "s-foreign",
        "answer": "leaked",
    }));

    let result = workspace_request(
        &actions,
        WorkspaceRequest::ReceivePeer {
            sender: flyco_core::SessionId::generate(),
            peer: flyco_core::SessionId::generate(),
            mode: flyco_core::may::MayPeerMode::Btw,
            text: "status?".to_owned(),
        },
    )
    .await;
    assert!(
        result.is_err() || matches!(result, Ok(MayReply::Refused { .. })),
        "a foreign-session reply never lands: {result:?}"
    );
}

/// The listing and contact verbs are client-facing — a daemon that
/// receives them refuses; it owns no directory.
#[tokio::test]
async fn may_peers_refuses_client_facing_verbs() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    let peer_id = flyco_core::SessionId::generate();
    let peer = flyco_core::may::MayPeer {
        id: peer_id,
        title: "other".to_owned(),
        state: flyco_core::SessionState::Active,
        activity: flyco_core::SessionActivity::Idle,
        machine: None,
        region: None,
        machine_type: None,
    };

    let listed = workspace_request(&actions, WorkspaceRequest::Peers).await;
    assert!(
        listed.is_err() || matches!(listed, Ok(MayReply::Refused { .. })),
        "a daemon never lists the directory: {listed:?}"
    );
    let contacted = workspace_request(
        &actions,
        WorkspaceRequest::ContactPeer {
            peer: Box::new(peer),
            mode: flyco_core::may::MayPeerMode::Message,
            text: "hi".to_owned(),
        },
    )
    .await;
    assert!(
        contacted.is_err() || matches!(contacted, Ok(MayReply::Refused { .. })),
        "a daemon never re-addresses a contact: {contacted:?}"
    );
    assert!(
        mock.peer_bodies.lock().expect("peer bodies").is_empty(),
        "no peer call left the daemon"
    );
}

/// A blank recipient means the message did not land — refused, not
/// reported delivered.
#[tokio::test]
async fn may_peers_rejects_an_undelivered_reply() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    *mock.peer_reply.lock().expect("peer reply") = Some(serde_json::json!({
        "recipient_name": "",
    }));

    let result = workspace_request(
        &actions,
        WorkspaceRequest::ReceivePeer {
            sender: flyco_core::SessionId::generate(),
            peer: flyco_core::SessionId::generate(),
            mode: flyco_core::may::MayPeerMode::Message,
            text: "hi".to_owned(),
        },
    )
    .await;
    assert!(
        result.is_err() || matches!(result, Ok(MayReply::Refused { .. })),
        "a blank recipient is not a delivery: {result:?}"
    );
}

/// A pause landing between the dispatch-time gate and the post still
/// stops the call — the peers verb re-checks the gate after its
/// profile reads, and a budget-paused session never reaches the peer.
#[tokio::test]
async fn may_peers_recheck_the_budget_before_posting() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    actions.set_budget_paused(true).await.expect("pause acked");

    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ReceivePeer {
            sender: flyco_core::SessionId::generate(),
            peer: flyco_core::SessionId::generate(),
            mode: flyco_core::may::MayPeerMode::Message,
            text: "hi".to_owned(),
        },
    )
    .await
    .expect("paused reply");
    assert!(matches!(reply, MayReply::Refused { .. }));
    assert!(
        mock.requests_to("POST", "/api/peers/agents").is_empty()
            && mock.peer_bodies.lock().expect("peer bodies").is_empty(),
        "no peer call left a paused session"
    );
}

/// An empty answer is not an answer — refused rather than surfaced.
#[tokio::test]
async fn may_peers_rejects_an_empty_answer() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    *mock.peer_reply.lock().expect("peer reply") = Some(serde_json::json!({
        "recipient": "peer-agent",
        "session_id": started.session.daemon_session_id(),
        "answer": "  ",
    }));

    let result = workspace_request(
        &actions,
        WorkspaceRequest::ReceivePeer {
            sender: flyco_core::SessionId::generate(),
            peer: flyco_core::SessionId::generate(),
            mode: flyco_core::may::MayPeerMode::Btw,
            text: "status?".to_owned(),
        },
    )
    .await;
    assert!(
        result.is_err() || matches!(result, Ok(MayReply::Refused { .. })),
        "an empty answer is refused: {result:?}"
    );
}

/// The native directory rides the private `/api/flyco/peers` with the
/// source session injected — and the view is the pinned projection.
#[tokio::test]
async fn may_native_peers_list_binds_the_source_session() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);

    let reply = workspace_request(&actions, WorkspaceRequest::NativePeers)
        .await
        .expect("a directory");
    let MayReply::Workspace {
        view: MayWorkspaceView::NativePeers { directory },
    } = reply
    else {
        panic!("a native list answers a directory: {reply:?}");
    };
    assert_eq!(directory.peers.len(), 1);
    assert_eq!(directory.peers[0].machine, "mac-mini");
    assert_eq!(directory.unavailable, vec!["Tailscale"]);

    let bodies = mock.peer_bodies.lock().expect("peer bodies").clone();
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0],
        serde_json::json!({"kind": "list", "session": started.session.daemon_session_id()}),
        "the private call carries exactly the local session id"
    );
}

/// A contact posts the reviewed row verbatim — no sender, address or
/// endpoint ever crosses — and the reply must echo that same row.
#[tokio::test]
async fn may_native_peer_contact_posts_the_reviewed_peer() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    let peer = flyco_core::may::MayNativePeer {
        machine: "mac-mini".to_owned(),
        session: "s-1".to_owned(),
        title: "Build".to_owned(),
        running: false,
        suspended: false,
    };
    *mock.flyco_peer_reply.lock().expect("flyco peer reply") = Some(serde_json::json!({
        "kind": "result",
        "peer": {"machine": "mac-mini", "session": "s-1", "title": "Build",
            "running": false, "suspended": false},
        "mode": "btw",
        "answer": "the config lives in conf/settings.toml",
    }));

    let reply = workspace_request(
        &actions,
        WorkspaceRequest::ContactNativePeer {
            peer: Box::new(peer),
            mode: flyco_core::may::MayPeerMode::Btw,
            text: "where is the config?".to_owned(),
        },
    )
    .await
    .expect("the peer answered");
    let MayReply::Workspace {
        view: MayWorkspaceView::NativePeerResult { mode, answer, .. },
    } = reply
    else {
        panic!("a contact answers a result: {reply:?}");
    };
    assert_eq!(mode, flyco_core::may::MayPeerMode::Btw);
    assert_eq!(
        answer.as_deref(),
        Some("the config lives in conf/settings.toml")
    );

    let bodies = mock.peer_bodies.lock().expect("peer bodies").clone();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body["kind"], "contact");
    assert_eq!(
        body["session"],
        serde_json::json!(started.session.daemon_session_id())
    );
    assert_eq!(body["mode"], "btw");
    assert_eq!(body["peer"]["machine"], "mac-mini");
    assert_eq!(body["peer"]["session"], "s-1");
    for forged in ["sender", "senderName", "senderAddress", "endpoint", "url"] {
        assert!(body.get(forged).is_none(), "no {forged} ever leaves");
    }
}

/// An echo for another peer is a forged answer — never the view.
#[tokio::test]
async fn may_native_peer_rejects_an_echo_for_another_peer() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);
    *mock.flyco_peer_reply.lock().expect("flyco peer reply") = Some(serde_json::json!({
        "kind": "result",
        "peer": {"machine": "mac-mini", "session": "s-9", "title": "Other",
            "running": false, "suspended": false},
        "mode": "message",
        "answer": null,
    }));

    let result = workspace_request(
        &actions,
        WorkspaceRequest::ContactNativePeer {
            peer: Box::new(flyco_core::may::MayNativePeer {
                machine: "mac-mini".to_owned(),
                session: "s-1".to_owned(),
                title: "Build".to_owned(),
                running: false,
                suspended: false,
            }),
            mode: flyco_core::may::MayPeerMode::Message,
            text: "hi".to_owned(),
        },
    )
    .await;
    assert!(result.is_err(), "a different peer's echo is refused");
}

/// The guards run before the post: a paused budget refuses, a suspended
/// or unsafe peer never leaves the session, and the call log stays empty.
#[tokio::test]
async fn may_native_peers_recheck_the_budget_and_safe_targets() {
    let dir = ScratchDir::new();
    let (mock, mut started, _listener) = started(&dir).await;
    await_started(&mut started.outputs).await;
    let actions = started.session.may_actions().expect("May handle");
    seed_profiles(&mock);
    seed_ssh_session(&mock, &actions);

    actions.set_budget_paused(true).await.expect("pause acked");
    let reply = workspace_request(&actions, WorkspaceRequest::NativePeers)
        .await
        .expect("paused reply");
    assert!(matches!(reply, MayReply::Refused { .. }));
    actions
        .set_budget_paused(false)
        .await
        .expect("resume acked");

    for peer in [
        flyco_core::may::MayNativePeer {
            machine: "cloud".to_owned(),
            session: "c-1".to_owned(),
            title: "Cold".to_owned(),
            running: false,
            suspended: true,
        },
        flyco_core::may::MayNativePeer {
            machine: "../etc".to_owned(),
            session: "s-1".to_owned(),
            title: "Unsafe".to_owned(),
            running: false,
            suspended: false,
        },
    ] {
        let suspended = peer.suspended;
        let result = workspace_request(
            &actions,
            WorkspaceRequest::ContactNativePeer {
                peer: Box::new(peer),
                mode: flyco_core::may::MayPeerMode::Message,
                text: "hi".to_owned(),
            },
        )
        .await;
        if suspended {
            assert!(matches!(result, Ok(MayReply::Refused { .. })));
        } else {
            assert!(result.is_err(), "an unsafe peer name is refused");
        }
    }
    assert!(
        mock.requests_to("POST", "/api/flyco/peers").is_empty(),
        "no native peer call left the session"
    );
}

// ── The private May-browser relay ─────────────────────────────────────

/// A unix-socket stub of the session daemon's `/api/browser/*` surface:
/// scripted status, recorded calls, and a watch feed the test writes
/// frames into. Every route the relay may touch is here — anything else
/// is a 404, so an unexpected call is a loud failure, not a guess.
struct BrowserStub {
    /// The `(method, path, body)` the relay sent, in order.
    requests: Mutex<Vec<Recorded>>,
    /// What `GET /api/browser/status` answers.
    status: Mutex<serde_json::Value>,
    /// The watch subscribers — each a sender of SSE `picture` payloads.
    watchers: Mutex<Vec<mpsc::Sender<Option<String>>>>,
    /// What `PUT /api/daemon/local-listener` binds.
    listener_port: Mutex<u16>,
    /// The ack `/api/browser/takeover/start` answers — `None` answers
    /// `{ok:true, sessionId}` for the asked session.
    takeover_ack: Mutex<Option<serde_json::Value>>,
    /// A response that stays held until the test's `oneshot` fires —
    /// deterministic interleaving for stale-epoch and shutdown tests.
    hold_takeover: Mutex<Option<oneshot::Receiver<serde_json::Value>>>,
    /// The same for `POST /api/tunnels`.
    hold_tunnels: Mutex<Option<oneshot::Receiver<serde_json::Value>>>,
    /// The `local_url` `POST /api/tunnels` returns — `None` answers the
    /// honest one computed from the request.
    tunnel_local_url: Mutex<Option<String>>,
}

impl BrowserStub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            status: Mutex::new(serde_json::json!({
                "enabled": true,
                "running": false,
                "cdpEndpoint": null,
                "ownerSessionId": null,
                "takeoverSessionId": null,
            })),
            watchers: Mutex::new(Vec::new()),
            listener_port: Mutex::new(8977),
            takeover_ack: Mutex::new(None),
            hold_takeover: Mutex::new(None),
            hold_tunnels: Mutex::new(None),
            tunnel_local_url: Mutex::new(None),
        })
    }

    /// Scripts `GET /api/browser/status`.
    fn set_status(&self, running: bool, owner: Option<&str>, takeover: Option<&str>) {
        *self.status.lock().expect("status") = serde_json::json!({
            "enabled": true,
            "running": running,
            "cdpEndpoint": if running { serde_json::json!("ws://127.0.0.1:39222/") } else { serde_json::Value::Null },
            "ownerSessionId": owner,
            "takeoverSessionId": takeover,
        });
    }

    fn running(&self, session: &str) {
        self.set_status(true, Some(session), None);
    }

    fn taken(&self, session: &str) {
        self.set_status(true, Some(session), Some(session));
    }

    /// A `picture` frame every open feed receives.
    fn push_picture(&self, jpeg: &str) {
        let watchers = self.watchers.lock().expect("watchers");
        for watcher in watchers.iter() {
            let _ = watcher.try_send(Some(jpeg.to_owned()));
        }
    }

    /// Arms a hold on the next `POST /api/browser/takeover/start` —
    /// the returned sender's value is the JSON the route then answers.
    fn arm_takeover_hold(&self) -> oneshot::Sender<serde_json::Value> {
        let (tx, rx) = oneshot::channel();
        *self.hold_takeover.lock().expect("hold takeover") = Some(rx);
        tx
    }

    /// The same hold for `POST /api/tunnels`.
    fn arm_tunnels_hold(&self) -> oneshot::Sender<serde_json::Value> {
        let (tx, rx) = oneshot::channel();
        *self.hold_tunnels.lock().expect("hold tunnels") = Some(rx);
        tx
    }

    /// Ends the feed at `index` only — the death a superseded feed
    /// reports to the lane must not take the live one with it.
    fn close_feed_at(&self, index: usize) {
        let watchers = self.watchers.lock().expect("watchers");
        if let Some(watcher) = watchers.get(index) {
            let _ = watcher.try_send(None);
        }
    }

    /// Ends every open feed — the browser stopping, as the room sees it.
    fn close_feeds(&self) {
        for watcher in self.watchers.lock().expect("watchers").iter() {
            let _ = watcher.try_send(None);
        }
    }

    fn calls_to(&self, method: &str, path: &str) -> Vec<Recorded> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .filter(|row| row.method == method && row.path == path)
            .cloned()
            .collect()
    }

    /// The calls after a beat — a relay-side effect that trails the
    /// report it follows is awaited, not raced.
    async fn calls_until(&self, method: &str, path: &str, count: usize) -> Vec<Recorded> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let calls = self.calls_to(method, path);
            if calls.len() >= count {
                return calls;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{method} {path} never reached {count} calls"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn listen(self: &Arc<Self>, path: &Path) -> ListenGuard {
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap_or_else(|error| {
            panic!("bind the browser stub socket {path:?}: {error}");
        });
        listener.set_nonblocking(true).expect("nonblocking socket");
        let listener = UnixListener::from_std(listener).expect("tokio listener");
        let stub = Arc::clone(self);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let stub = Arc::clone(&stub);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = hyper::service::service_fn(move |request| {
                        browser_route(Arc::clone(&stub), request)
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

#[expect(
    clippy::too_many_lines,
    reason = "the stub's route table reads as one table — like `route` above it"
)]
async fn browser_route(
    stub: Arc<BrowserStub>,
    request: Request<Incoming>,
) -> Result<Response<UnsyncBoxBody<Bytes, std::io::Error>>, Infallible> {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let body = request
        .into_body()
        .collect()
        .await
        .map_or_else(|_| Vec::new(), |collected| collected.to_bytes().to_vec());
    stub.requests.lock().expect("requests").push(Recorded {
        method: method.clone(),
        path: path.clone(),
        content_type: None,
        body: body.clone(),
    });
    let json = |value: serde_json::Value| -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
        Response::new(
            http_body_util::Full::new(Bytes::from(value.to_string()))
                .map_err(|never: Infallible| match never {})
                .boxed_unsync(),
        )
    };
    let response = match (method.as_str(), path.as_str()) {
        ("GET", "/api/browser/status") => json(stub.status.lock().expect("status").clone()),
        ("POST", "/api/browser/start") => {
            let session = json_body(&body)["sessionId"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            stub.set_status(
                true,
                if session.is_empty() {
                    None
                } else {
                    Some(session.as_str())
                },
                None,
            );
            json(stub.status.lock().expect("status").clone())
        }
        ("POST", "/api/browser/stop") => {
            stub.set_status(false, None, None);
            stub.close_feeds();
            json(stub.status.lock().expect("status").clone())
        }
        ("POST", "/api/browser/takeover/start") => {
            let session = json_body(&body)["sessionId"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let ack = stub.takeover_ack.lock().expect("takeover ack").clone();
            if let Some(ack) = ack {
                return Ok(json(ack));
            }
            let held = stub.hold_takeover.lock().expect("hold takeover").take();
            if let Some(held) = held {
                let answer = held
                    .await
                    .unwrap_or_else(|_| serde_json::json!({"ok": false, "sessionId": ""}));
                return Ok(json(answer));
            }
            stub.taken(session.as_str());
            json(serde_json::json!({"ok": true, "sessionId": session}))
        }
        ("POST", "/api/browser/takeover/stop") => {
            let session = json_body(&body)["sessionId"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            stub.running(session.as_str());
            json(serde_json::json!({"ok": true, "sessionId": session}))
        }
        ("POST", "/api/browser/flyco-input") => {
            json(serde_json::json!({"ok": true, "sessionId": json_body(&body)["sessionId"]}))
        }
        ("POST", "/api/browser/flyco-watch") => {
            let (tx, mut rx) = mpsc::channel::<Option<String>>(8);
            stub.watchers.lock().expect("watchers").push(tx);
            let frames = futures_util::stream::poll_fn(move |context| rx.poll_recv(context))
                .take_while(|picture| std::future::ready(picture.is_some()))
                .filter_map(|picture| {
                    std::future::ready(picture.map(|jpeg| {
                        Ok::<_, std::io::Error>(HyperFrame::data(Bytes::from(format!(
                            "event: picture\ndata: {jpeg}\n\n"
                        ))))
                    }))
                });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(StreamBody::new(frames).boxed_unsync())
                .expect("sse response builds")
        }
        ("POST", "/api/browser/viewport") => json(serde_json::json!({"ok": true})),
        ("PUT", "/api/daemon/local-listener") => {
            let port = *stub.listener_port.lock().expect("listener port");
            json(serde_json::json!({"port": port}))
        }
        ("POST", "/api/tunnels") => {
            let payload = json_body(&body);
            let session = payload["session_id"].as_str().unwrap_or("");
            let url = payload["url"].as_str().unwrap_or("");
            let held = stub.hold_tunnels.lock().expect("hold tunnels").take();
            if let Some(held) = held {
                let answer = held.await.unwrap_or_else(
                    |_| serde_json::json!({"id": "", "url": "", "path": "", "local_url": ""}),
                );
                return Ok(json(answer));
            }
            let listener = *stub.listener_port.lock().expect("listener port");
            let path = format!("/tunnel/{session}/7/");
            let local_url = stub
                .tunnel_local_url
                .lock()
                .expect("tunnel url")
                .clone()
                .unwrap_or_else(|| format!("http://127.0.0.1:{listener}{path}"));
            json(serde_json::json!({
                "id": "7",
                "url": url,
                "path": path,
                "local_url": local_url,
            }))
        }
        _ => not_found(),
    };
    Ok(response)
}

/// A `MayActions` wired at a `BrowserStub`'s socket — the relay's only
/// collaborator worth faking.
fn test_actions(socket: &Path, session: &str) -> super::MayActions {
    let (command_tx, _commands) = mpsc::channel(1);
    let (restored, _restored_rx) = watch::channel(Vec::new());
    let (budget, _budget_rx) = watch::channel(false);
    super::MayActions {
        client: super::client::MayClient::new(socket.to_owned()),
        mounted: super::connections::Mounted::new(&Mount::new(
            FlycoServer::of_socket(Path::new("/unused/broker.sock")).expect("mount"),
            Vec::new(),
            false,
        )),
        provider: flyco_core::ModelProvider::OpenAi,
        session: session.to_owned(),
        models: Vec::new(),
        instance: "test-instance".to_owned(),
        secret_binding: super::secrets::Binding::new(),
        write_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        command_tx,
        home: PathBuf::new(),
        agent: None,
        restored,
        budget,
        gateway_port: Some(7979),
    }
}

fn browser_socket(dir: &ScratchDir) -> PathBuf {
    dir.path().join("browser.sock")
}

/// Waits for the relay's next report — a missing one is a failure, not
/// a wait.
async fn browser_report(
    relay: &mut super::browser::BrowserRelay,
) -> flyco_core::may::BrowserReport {
    tokio::time::timeout(Duration::from_secs(5), relay.next())
        .await
        .expect("the report arrives")
        .expect("the relay is still alive")
}

async fn browser_phase(
    relay: &mut super::browser::BrowserRelay,
    phase: flyco_core::may::BrowserPhase,
) -> flyco_core::WorkdirRequestId {
    match browser_report(relay).await {
        flyco_core::may::BrowserReport::State {
            revision,
            phase: seen,
        } if seen == phase => revision,
        flyco_core::may::BrowserReport::State { phase: seen, .. } => {
            panic!("expected {phase:?}, saw {seen:?}")
        }
        flyco_core::may::BrowserReport::Picture { .. } => {
            panic!("expected {phase:?}, saw a picture")
        }
    }
}

fn sync_command(
    revision: flyco_core::WorkdirRequestId,
    watching: bool,
    driving: bool,
) -> flyco_core::may::BrowserCommand {
    flyco_core::may::BrowserCommand::Sync {
        revision,
        watching,
        driving,
    }
}

fn action_command(
    revision: flyco_core::WorkdirRequestId,
    action: flyco_core::may::BrowserAction,
) -> flyco_core::may::BrowserCommand {
    flyco_core::may::BrowserCommand::Action { revision, action }
}

/// First `Sync` on a running browser queries once, reports `Watching`,
/// and the watch feed carries the pushed picture back to the room.
#[tokio::test]
async fn browser_relay_sync_reports_watching_and_feeds_pictures() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    assert_eq!(stub.calls_to("GET", "/api/browser/status").len(), 1);
    assert_eq!(
        stub.calls_until("POST", "/api/browser/flyco-watch", 1)
            .await
            .len(),
        1
    );

    stub.push_picture("aGVsbG8=");
    match browser_report(&mut relay).await {
        flyco_core::may::BrowserReport::Picture {
            revision: seen,
            jpeg,
        } => {
            assert_eq!(seen, revision);
            assert_eq!(jpeg, "aGVsbG8=");
        }
        flyco_core::may::BrowserReport::State { .. } => panic!("expected a picture, saw a state"),
    }
    relay.shutdown().await;
}

/// `Sync` against a stopped daemon reports `Off` and opens nothing.
#[tokio::test]
async fn browser_relay_sync_reports_off_when_not_running() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Off).await,
        revision
    );
    assert!(stub.calls_to("POST", "/api/browser/flyco-watch").is_empty());
    relay.shutdown().await;
}

/// A foreign browser owner is refused — the relay never posts a command.
#[tokio::test]
async fn browser_relay_foreign_owner_is_refused() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.set_status(true, Some("someone-else"), None);
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        revision
    );
    // The foreign owner is refused at status — nothing else is ever posted.
    assert!(stub.calls_to("POST", "/api/browser/flyco-watch").is_empty());
    assert!(
        stub.calls_to("POST", "/api/browser/takeover/start")
            .is_empty()
    );
    relay.shutdown().await;
}

/// Start → Watching, Take → Driving, and a re-Take keeps the takeover
/// it already owns — no second `takeover/start` for a transfer.
#[tokio::test]
async fn browser_relay_takeover_transfer_and_release() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        revision,
        flyco_core::may::BrowserAction::Start,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    assert_eq!(stub.calls_to("POST", "/api/browser/start").len(), 1);

    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );
    assert_eq!(
        stub.calls_to("POST", "/api/browser/takeover/start").len(),
        1
    );

    // A second watcher takes the drive — the takeover is already ours,
    // so the daemon sees no second start.
    let transfer = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        transfer,
        flyco_core::may::BrowserAction::Take,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        transfer
    );
    assert_eq!(
        stub.calls_to("POST", "/api/browser/takeover/start").len(),
        1
    );

    let release = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        release,
        flyco_core::may::BrowserAction::Release,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        release
    );
    assert_eq!(stub.calls_to("POST", "/api/browser/takeover/stop").len(), 1);
    relay.shutdown().await;
}

/// Input under a stale revision — or a live one — is the whole batch or
/// nothing.
#[tokio::test]
async fn browser_relay_input_serializes_events_and_drops_stale_ones() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    // Drive first: a `Sync` under the running browser, then the take.
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    // Input under the drive's own revision lands as `DataChannel` JSON.
    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Input {
            events: vec![
                flyco_core::wire::DesktopInputEvent::Move { x: 10, y: 20 },
                flyco_core::wire::DesktopInputEvent::Key {
                    code: "ShiftLeft".to_owned(),
                    key: "Shift".to_owned(),
                    pressed: true,
                },
                flyco_core::wire::DesktopInputEvent::Key {
                    code: "KeyA".to_owned(),
                    key: "A".to_owned(),
                    pressed: true,
                },
            ],
        },
    ));
    let posts = stub
        .calls_until("POST", "/api/browser/flyco-input", 1)
        .await;
    assert_eq!(posts.len(), 1, "the batch is one call");
    let body = json_body(&posts[0].body);
    let events = body["events"].as_array().expect("events");
    let mapped: Vec<serde_json::Value> = events
        .iter()
        .map(|event| serde_json::from_str(event.as_str().expect("a message")).expect("json"))
        .collect();
    assert_eq!(mapped[0]["type"], "mouse");
    assert_eq!(mapped[0]["eventType"], "mouseMoved");
    assert_eq!(mapped[0]["x"], 10);
    assert_eq!(mapped[1]["type"], "keyboard");
    assert_eq!(mapped[1]["eventType"], "keyDown");
    assert_eq!(mapped[1]["code"], "ShiftLeft");
    assert_eq!(mapped[1]["modifiers"], 8);
    assert_eq!(mapped[2]["eventType"], "keyDown");
    assert_eq!(mapped[2]["text"], "A");
    assert_eq!(mapped[2]["modifiers"], 8);

    // A stale revision's input never leaves the lane.
    relay.submit(action_command(
        revision,
        flyco_core::may::BrowserAction::Input {
            events: vec![flyco_core::wire::DesktopInputEvent::Move { x: 1, y: 1 }],
        },
    ));
    // Nothing new lands: the lane's own drain is the only time it could
    // have posted, and a report-less beat is the observable boundary.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stub.calls_to("POST", "/api/browser/flyco-input").len(), 1);
    relay.shutdown().await;
}

/// The tunnel flow: the listener binds, the target is the asked
/// loopback service, and only the verified `local_url` is navigated.
#[tokio::test]
async fn browser_relay_tunnel_navigates_only_the_verified_url() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Tunnel { port: 3000 },
    ));
    assert_eq!(
        stub.calls_until("PUT", "/api/daemon/local-listener", 1)
            .await
            .len(),
        1
    );
    let tunnels = stub.calls_until("POST", "/api/tunnels", 1).await;
    assert_eq!(tunnels.len(), 1);
    let body = json_body(&tunnels[0].body);
    assert_eq!(body["url"], "http://127.0.0.1:3000/");
    assert_eq!(body["session_id"], "session-1");
    let inputs = stub.calls_to("POST", "/api/browser/flyco-input");
    let last = inputs.last().expect("the navigate call");
    let events = json_body(&last.body)["events"]
        .as_array()
        .expect("events")
        .clone();
    let navigate: serde_json::Value = serde_json::from_str(
        events
            .last()
            .expect("one event")
            .as_str()
            .expect("a message"),
    )
    .expect("json");
    assert_eq!(navigate["type"], "navigate");
    assert_eq!(navigate["url"], "http://127.0.0.1:8977/tunnel/session-1/7/");
    relay.shutdown().await;
}

/// A tunnel answer that is not on the listener is never navigated to.
#[tokio::test]
async fn browser_relay_tunnel_rejects_a_foreign_local_url() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    *stub.tunnel_local_url.lock().expect("tunnel url") =
        Some("http://10.0.0.9:1234/tunnel/session-1/7/".to_owned());
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Tunnel { port: 3000 },
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    // The bogus answer is never navigated: no flyco-input with it.
    for call in stub.calls_to("POST", "/api/browser/flyco-input") {
        let body = String::from_utf8_lossy(&call.body);
        assert!(!body.contains("10.0.0.9"), "a foreign url is never driven");
    }
    relay.shutdown().await;
}

/// The feed dying mid-drive reports `Failed` and hands the takeover back.
#[tokio::test]
async fn browser_relay_lost_stream_reports_failed_and_releases() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        revision,
        flyco_core::may::BrowserAction::Start,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );
    // The takeover's feed must be open before it can be lost.
    assert_eq!(
        stub.calls_until("POST", "/api/browser/flyco-watch", 2)
            .await
            .len(),
        2
    );

    stub.close_feeds();
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    assert_eq!(stub.calls_to("POST", "/api/browser/takeover/stop").len(), 1);
    relay.shutdown().await;
}

/// `shutdown` hands back a takeover the relay was still holding.
#[tokio::test]
async fn browser_relay_shutdown_releases_the_takeover() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );
    relay.shutdown().await;
    let stops = stub.calls_to("POST", "/api/browser/takeover/stop").len();
    assert_eq!(
        stops,
        1,
        "recorded: {:?}",
        stub.requests
            .lock()
            .expect("requests")
            .iter()
            .map(|row| format!("{} {}", row.method, row.path))
            .collect::<Vec<_>>()
    );
}

/// A `Start` under a closed budget gate fails without a single call.
#[tokio::test]
async fn browser_relay_paused_gate_fails_without_calls() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    let _listener = stub.listen(&browser_socket(&dir));

    let actions = test_actions(&browser_socket(&dir), "session-1");
    actions.budget.send_replace(true);
    let mut relay = super::browser::BrowserRelay::launch(actions);
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        revision,
        flyco_core::may::BrowserAction::Start,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        revision
    );
    assert!(stub.calls_to("POST", "/api/browser/start").is_empty());
    relay.shutdown().await;
}

/// Frames the feed delivers after a Take and a Release carry the edge
/// they were opened under — a picture's revision is the feed's, not the
/// lane's first.
#[tokio::test]
async fn browser_relay_frames_follow_the_opening_revision() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        revision,
        flyco_core::may::BrowserAction::Start,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );
    assert_eq!(
        stub.calls_until("POST", "/api/browser/flyco-watch", 2)
            .await
            .len(),
        2
    );

    stub.push_picture("Zmlyc3Q=");
    match browser_report(&mut relay).await {
        flyco_core::may::BrowserReport::Picture {
            revision: seen,
            jpeg,
        } => {
            assert_eq!(seen, take, "the frame is under the takeover's revision");
            assert_eq!(jpeg, "Zmlyc3Q=");
        }
        flyco_core::may::BrowserReport::State { .. } => panic!("expected a picture, saw a state"),
    }

    let release = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        release,
        flyco_core::may::BrowserAction::Release,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        release
    );
    assert_eq!(
        stub.calls_until("POST", "/api/browser/flyco-watch", 3)
            .await
            .len(),
        3
    );
    stub.push_picture("c2Vjb25k");
    match browser_report(&mut relay).await {
        flyco_core::may::BrowserReport::Picture {
            revision: seen,
            jpeg,
        } => {
            assert_eq!(seen, release, "the frame is under the release's revision");
            assert_eq!(jpeg, "c2Vjb25k");
        }
        flyco_core::may::BrowserReport::State { .. } => panic!("expected a picture, saw a state"),
    }
    relay.shutdown().await;
}

/// A superseded feed's death is ignored — only the live feed's end is
/// terminal for the drive.
#[tokio::test]
async fn browser_relay_stale_feed_death_is_ignored() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        revision,
        flyco_core::may::BrowserAction::Start,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );
    assert_eq!(
        stub.calls_until("POST", "/api/browser/flyco-watch", 2)
            .await
            .len(),
        2
    );

    // Kill only the feed the Take superseded — the lane owes it nothing.
    stub.close_feed_at(0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        stub.calls_to("POST", "/api/browser/takeover/stop")
            .is_empty()
    );

    // The live feed still carries — no `Failed`, no release.
    stub.push_picture("bGl2ZQ==");
    match browser_report(&mut relay).await {
        flyco_core::may::BrowserReport::Picture {
            revision: seen,
            jpeg,
        } => {
            assert_eq!(seen, take);
            assert_eq!(jpeg, "bGl2ZQ==");
        }
        flyco_core::may::BrowserReport::State { .. } => panic!("expected a picture, saw a state"),
    }
    relay.shutdown().await;
}

/// A takeover the daemon will not grant is `Failed` — and the lane
/// never reports `Driving` on a refused ack.
#[tokio::test]
async fn browser_relay_refused_takeover_is_failed() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    *stub.takeover_ack.lock().expect("takeover ack") =
        Some(serde_json::json!({"ok": false, "sessionId": "session-1"}));
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    relay.shutdown().await;
}

/// An ack for another session's takeover is refused — `ok` means
/// nothing when the id is wrong.
#[tokio::test]
async fn browser_relay_foreign_takeover_ack_is_failed() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    *stub.takeover_ack.lock().expect("takeover ack") =
        Some(serde_json::json!({"ok": true, "sessionId": "not-us"}));
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    relay.shutdown().await;
}

/// A tunnel ask at a port the daemon's own machinery serves — the
/// model gateway, the browser's CDP port, the local listener — is
/// refused, and `/api/tunnels` is never reached.
#[tokio::test]
async fn browser_relay_tunnel_rejects_internal_ports() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let revision = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(revision, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        revision
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    // The gateway port — reserved from `MayActions` itself.
    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Tunnel { port: 7979 },
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    relay.shutdown().await;
    assert!(stub.calls_to("POST", "/api/tunnels").is_empty());

    // The CDP port — reserved from the daemon's typed status.
    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );
    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Tunnel { port: 39222 },
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    relay.shutdown().await;
    assert!(stub.calls_to("POST", "/api/tunnels").is_empty());
}

/// Navigate refuses loopback and `localhost` addresses — 127/8,
/// IPv4-mapped IPv6, the `localhost` suffix — in every case the browser
/// is never told to load it; local addresses are `Tunnel`'s job.
#[tokio::test]
async fn browser_relay_navigate_rejects_local_addresses() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );

    for url in [
        "http://127.0.0.1:3000/inner",
        "http://127.99.0.5:3000/",
        "http://[::ffff:127.0.0.1]:3000/",
        "http://app.localhost:3000/",
        "http://localhost:3000/",
        "http://0.0.0.0:3000/",
    ] {
        let take = flyco_core::WorkdirRequestId::generate();
        relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
        assert_eq!(
            browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
            take
        );
        relay.submit(action_command(
            take,
            flyco_core::may::BrowserAction::Navigate {
                url: url.to_owned(),
            },
        ));
        assert_eq!(
            browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
            take,
            "{url} must be refused"
        );
    }
    relay.shutdown().await;
    // Six refused navigations — and not one ever posted input.
    assert!(stub.calls_to("POST", "/api/browser/flyco-input").is_empty());
}

/// A takeover call still in flight when `shutdown` lands completes —
/// the daemon answers, the lane sees its own lease, and hands it back.
/// Cancelling the call early would read a status for a mutation that
/// had not landed.
#[tokio::test]
async fn browser_relay_shutdown_waits_for_a_started_takeover() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );
    let take = flyco_core::WorkdirRequestId::generate();

    // The takeover answer is held until the test releases it.
    let release_ack = stub.arm_takeover_hold();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        stub.calls_until("POST", "/api/browser/takeover/start", 1)
            .await
            .len(),
        1
    );

    // Shutdown lands while the takeover call is unanswered; the call
    // completes, then the lane hands its lease back.
    let shutdown = tokio::spawn(async move { relay.shutdown().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    release_ack
        .send(serde_json::json!({"ok": true, "sessionId": "session-1"}))
        .expect("the stub answers");
    stub.taken("session-1");
    shutdown.await.expect("shutdown joins");
    assert_eq!(stub.calls_to("POST", "/api/browser/takeover/stop").len(), 1);
}

/// A tunnel resolved behind the broker under a superseded epoch posts
/// neither the registration nor the navigation.
#[tokio::test]
async fn browser_relay_stale_tunnel_never_posts() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    // The tunnels broker holds its answer while a transfer lands a new
    // revision — the tunnel must die with the epoch that asked for it.
    let release_tunnels = stub.arm_tunnels_hold();
    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Tunnel { port: 3000 },
    ));
    assert_eq!(
        stub.calls_until("PUT", "/api/daemon/local-listener", 1)
            .await
            .len(),
        1
    );
    let transfer = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        transfer,
        flyco_core::may::BrowserAction::Take,
    ));
    assert_eq!(
        stub.calls_until("POST", "/api/tunnels", 1).await.len(),
        1,
        "the held registration is still the only one"
    );
    release_tunnels
        .send(serde_json::json!({
            "id": "7",
            "url": "http://127.0.0.1:3000/",
            "path": "/tunnel/session-1/7/",
            "local_url": "http://127.0.0.1:8977/tunnel/session-1/7/",
        }))
        .expect("the stub answers");
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        transfer
    );
    relay.shutdown().await;
    // The navigation the stale tunnel would have issued never went out.
    assert!(stub.calls_to("POST", "/api/browser/flyco-input").is_empty());
}

/// A transfer on an ownership the daemon no longer records is lost —
/// `Failed`, not a drive on a takeover someone else ended.
#[tokio::test]
async fn browser_relay_transfer_on_lost_ownership_fails() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    // The takeover ended elsewhere — the daemon's status is the word.
    stub.running("session-1");
    let transfer = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        transfer,
        flyco_core::may::BrowserAction::Take,
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        transfer
    );
    relay.shutdown().await;
}

/// A transfer releases held keys and buttons before the drive moves:
/// the `keyUp` names the exact key pressed, and the `mouseReleased`
/// lands where the pointer last moved — never at the press site.
#[tokio::test]
async fn browser_relay_transfer_releases_at_the_last_pointer() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    // Shift held, left button down at (10, 10), pointer dragged to
    // (40, 60) — then the drive transfers to a new watcher.
    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Input {
            events: vec![
                flyco_core::wire::DesktopInputEvent::Key {
                    code: "ShiftLeft".to_owned(),
                    key: "Shift".to_owned(),
                    pressed: true,
                },
                flyco_core::wire::DesktopInputEvent::Button {
                    x: 10,
                    y: 10,
                    button: flyco_core::wire::DesktopButton::Left,
                    pressed: true,
                },
                flyco_core::wire::DesktopInputEvent::Move { x: 40, y: 60 },
            ],
        },
    ));
    assert_eq!(
        stub.calls_until("POST", "/api/browser/flyco-input", 1)
            .await
            .len(),
        1
    );
    let transfer = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(
        transfer,
        flyco_core::may::BrowserAction::Take,
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        transfer
    );
    relay.shutdown().await;

    let inputs = stub.calls_to("POST", "/api/browser/flyco-input");
    assert_eq!(inputs.len(), 2, "the drive batch, then the release");
    let release: Vec<serde_json::Value> = json_body(&inputs[1].body)["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| serde_json::from_str(event.as_str().expect("event")).expect("json"))
        .collect();
    let mouse = release
        .iter()
        .find(|event| event["eventType"] == "mouseReleased")
        .expect("the button release");
    assert_eq!(
        (
            mouse["x"].as_u64(),
            mouse["y"].as_u64(),
            mouse["button"].as_str()
        ),
        (Some(40), Some(60), Some("left"))
    );
    let key = release
        .iter()
        .find(|event| event["eventType"] == "keyUp")
        .expect("the key release");
    assert_eq!(
        (key["key"].as_str(), key["code"].as_str()),
        (Some("Shift"), Some("ShiftLeft"))
    );
}

/// A 33rd simultaneous key is refused — the batch never posts, and the
/// drive fails rather than leaving a key down it cannot release.
#[tokio::test]
async fn browser_relay_input_past_the_held_cap_fails() {
    let dir = ScratchDir::new();
    let stub = BrowserStub::new();
    stub.running("session-1");
    let _listener = stub.listen(&browser_socket(&dir));

    let mut relay =
        super::browser::BrowserRelay::launch(test_actions(&browser_socket(&dir), "session-1"));
    let sync_rev = flyco_core::WorkdirRequestId::generate();
    relay.submit(sync_command(sync_rev, true, false));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Watching).await,
        sync_rev
    );
    let take = flyco_core::WorkdirRequestId::generate();
    relay.submit(action_command(take, flyco_core::may::BrowserAction::Take));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Driving).await,
        take
    );

    let events: Vec<flyco_core::wire::DesktopInputEvent> = (0..33)
        .map(|key| flyco_core::wire::DesktopInputEvent::Key {
            code: format!("Code{key:03}"),
            key: format!("k{key}"),
            pressed: true,
        })
        .collect();
    relay.submit(action_command(
        take,
        flyco_core::may::BrowserAction::Input { events },
    ));
    assert_eq!(
        browser_phase(&mut relay, flyco_core::may::BrowserPhase::Failed).await,
        take
    );
    relay.shutdown().await;
    // The batch died at the 33rd key — only the hand-back's keyUps, no
    // keyDown, ever posted.
    for call in stub.calls_to("POST", "/api/browser/flyco-input") {
        let events = json_body(&call.body)["events"]
            .as_array()
            .expect("events")
            .clone();
        for event in events {
            let event: serde_json::Value =
                serde_json::from_str(event.as_str().expect("event")).expect("json");
            assert_ne!(event["eventType"], "keyDown");
        }
    }
}
