//! The session's work surface: background jobs, subagent runs and
//! pipelines, the task list, repositories and the swarm board.
//!
//! Every read or mutation re-reads `GET /api/sessions/{id}/background`
//! first and recomputes the identity the client was shown: a target
//! minted by a stale row, another session or another open fails closed
//! before any URL is built — the upstream kill is PID-only, so the pid
//! is the last thing validated, never the first thing trusted.
//!
//! Task writes run under `write_gate`, one per session, spanning the
//! check and the write, so a `/tasks` PUT and a plan PATCH from two
//! different flyco clients can never interleave — the PUT carries the
//! plan state it read inside the gate, and a read-only mode PATCH
//! cannot slip a different plan underneath it.

use std::sync::Arc;

use base64::Engine as _;
use flyco_core::may::{MayAction, MayReply};
use flyco_core::may::{
    MayAnswer, MayBackground, MayBoard, MayClone, MayIssue, MayJob, MayJobStatus, MayJobTarget,
    MayOutputTarget, MayPipeline, MayPipelineStage, MayPlan, MayPr, MayPrChecks, MayPrDecision,
    MayPrOutcome, MayPrReview, MayPrTransition, MayQuestion, MayQuestionSet, MayRunTarget,
    MayStageStatus, MaySubagent, MaySwarmMember, MaySwarmMessage,
};
use hyper::body::Bytes;
use tokio::sync::watch;

use super::MayError;
use super::client::{MayClient, REQUEST_BUDGET, eventsource_stream, required};
use super::events;

/// The page of recent board messages a `swarm` read asks for — May's
/// own default page.
const SWARM_READ_LIMIT: usize = 50;

/// The reader key a `swarm/read` posts under — one distinct identity per
/// session view, so the `since` cursor a read advances never belongs to
/// May's own reader.
fn reader_key(session: &str) -> String {
    format!("flyco:view:{session}")
}

// ── May's wire shapes — the fields the surface consumes, cased as May
// sends them. ──

/// `GET /api/sessions/{id}/background` — May's
/// `SessionBackgroundSnapshot`, camelCase.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireBackground {
    /// The session the snapshot belongs to — verified, never assumed.
    pub session_id: String,
    /// Terminal jobs.
    #[serde(default)]
    pub jobs: Vec<WireJob>,
    /// Subagent runs in flight.
    #[serde(default)]
    pub subagents: Vec<WireSubagentRun>,
    /// Running and retained pipelines.
    #[serde(default)]
    pub pipelines: Vec<WirePipeline>,
}

/// May's `WireJob`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireJob {
    /// Process id.
    pub pid: u32,
    /// Owning execution key.
    pub execution_key: String,
    /// The script it runs.
    pub script: String,
    /// Its interpreter, as a display label.
    pub interpreter: String,
    /// Its sandbox mode, as a display label.
    pub mode: String,
    /// Milliseconds since it started.
    pub elapsed_ms: u64,
    /// Its state.
    pub status: WireJobStatus,
}

/// May's `WireJobStatus` — `state`-tagged, `snake_case`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WireJobStatus {
    /// Still running.
    Running,
    /// Exited with `exit_code`.
    Completed {
        /// The exit code.
        exit_code: i32,
    },
    /// Failed.
    Failed {
        /// Why.
        error: String,
    },
    /// Killed.
    Killed {
        /// The kill cause — `{"kind": "user"|"timeout"|…}` upstream.
        cause: serde_json::Value,
    },
}

/// May's `WireSubagentRun`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSubagentRun {
    /// Run id within the session.
    pub run_id: u64,
    /// Subagent name or file.
    pub agent: String,
    /// The prompt it was given.
    pub prompt: String,
    /// Milliseconds since it started.
    pub elapsed_ms: u64,
    /// Prompt tokens so far.
    pub prompt_tokens: u64,
    /// Completion tokens so far.
    pub completion_tokens: u64,
    /// Model responses so far.
    pub requests: u64,
}

/// May's `WireStageStatus` — `state`-tagged, `snake_case`.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WireStageStatus {
    /// Not started.
    Pending,
    /// Running.
    Running,
    /// Exited with `code`.
    Exited {
        /// The stage's exit code.
        code: i32,
    },
}

impl WireStageStatus {
    /// The tag alone — the dedup marker records state changes, and
    /// `Exited`'s code travels with it.
    pub fn state_value(self) -> serde_json::Value {
        serde_json::to_value(self).expect("a stage status serializes")
    }
}

/// May's `WirePipelineStage`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePipelineStage {
    /// `0`-indexed stage index.
    pub step: usize,
    /// The stage command.
    pub command: String,
    /// Its lifecycle state.
    pub status: WireStageStatus,
    /// Own active duration once exited, milliseconds.
    #[serde(default)]
    pub own_duration_ms: Option<u64>,
    /// Whether its output is readable.
    pub retained: bool,
    /// Buffered UI bytes.
    #[serde(default)]
    pub ui_bytes: usize,
    /// Newline count in its output.
    #[serde(default)]
    pub total_lines: usize,
}

/// May's `WirePipeline`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePipeline {
    /// Process id.
    pub pid: u32,
    /// Launch generation key.
    pub launch_id: u64,
    /// The script, when known.
    #[serde(default)]
    pub script: String,
    /// Overall job status.
    pub job_status: WireJobStatus,
    /// Milliseconds elapsed.
    pub elapsed_ms: u64,
    /// When retained stages expire (RFC 3339).
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Earliest stage still pending or running.
    #[serde(default)]
    pub active_step: Option<usize>,
    /// Ordered stages.
    #[serde(default)]
    pub stages: Vec<WirePipelineStage>,
}

/// Bytes as base64 text — output need not be UTF-8, and invalid base64
/// is a parse failure, never silently empty.
mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer};

    /// Reads a base64 string back into bytes.
    ///
    /// # Errors
    /// Fails on invalid base64.
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(serde::de::Error::custom)
    }
}

/// `GET /api/sessions/{id}/jobs/read` — May's `WireTerminalDelta`;
/// `bytes` is base64 on the wire and invalid base64 is a parse failure,
/// never silently zero.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireTerminalDelta {
    /// Cursor for the next read.
    pub cursor: u64,
    /// The bytes since the previous cursor, base64.
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
    /// The job's state at the read.
    pub status: WireJobStatus,
    /// Total buffered bytes, when a pipeline stage was read.
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// The stage's lifecycle state, when a pipeline stage was read.
    #[serde(default)]
    pub stage_status: Option<WireStageStatus>,
}

/// `POST /api/sessions/{id}/jobs/{pid}/kill`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KillAnswer {
    /// Whether the job was running and is now killed.
    pub ok: bool,
}

/// `DELETE /api/sessions/{id}/subagents/{runId}`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelAnswer {
    /// How many runs were stopped.
    pub stopped: u64,
}

/// `GET`/`PUT /api/sessions/{id}/tasks` — May's `SessionTasksPayload`,
/// the fields the surface reads and writes.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTasks {
    /// The task list verbatim.
    pub content: String,
    /// The plan state — the field a PUT also carries.
    pub plan_state: MayPlan,
}

/// `GET /api/sessions/{id}/issues` — May's `SessionIssuesFrame`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIssues {
    /// Session the issues belong to — verified, never assumed.
    pub session_id: String,
    /// One brief per linked issue.
    #[serde(default)]
    pub issues: Vec<WireIssue>,
}

/// May's `IssueBrief`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireIssue {
    /// Issue number.
    pub number: i64,
    /// Title, when the lookup succeeded.
    #[serde(default)]
    pub title: Option<String>,
    /// Whether it is closed.
    #[serde(default)]
    pub closed: bool,
}

/// `GET /api/sessions/{id}/prs` — the fields of May's `ApiPr` the
/// surface shows.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePr {
    /// May's surrogate id for the row.
    #[serde(default)]
    pub id: i64,
    /// The session the PR belongs to — verified, never assumed.
    pub session_id: String,
    /// PR number.
    pub number: i64,
    /// Repository key.
    pub repo_key: String,
    /// Title.
    pub title: String,
    /// State, `snake_case` as May stores it.
    pub state: String,
    /// Hosting backend.
    pub backend: String,
    /// The owner may merge or close it — the session's own gate.
    pub require_review: bool,
    /// Its owning session is gone — never reviewable.
    pub orphaned: bool,
    /// The commit the PR owns, when pinned — always present, nullable.
    pub head_sha: Option<String>,
    /// The commit it was opened against.
    pub base_sha: String,
    /// Its last-update stamp.
    pub updated_at: String,
    /// Check rollup, when the poller has read one.
    #[serde(default)]
    pub checks: Option<WirePrChecks>,
    /// Transition events, newest last upstream.
    #[serde(default)]
    pub events: Vec<WirePrEvent>,
}

/// May's `ApiPrChecks` — rollup counts only; per-check rows stay
/// upstream.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePrChecks {
    /// Checks still running.
    pub pending: u32,
    /// Checks passed.
    pub passed: u32,
    /// Checks failed.
    pub failed: u32,
}

/// May's `ApiPrEvent`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePrEvent {
    /// What changed.
    pub kind: String,
    /// Who caused it.
    pub actor: String,
    /// When (RFC 3339).
    pub created_at: String,
}

/// `POST /api/flyco/pr-review` — the verified row plus the decision,
/// camelCase exactly as the pinned daemon expects.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FlycoPrReviewCall<'a> {
    /// The local session the review rides for.
    session_id: &'a str,
    /// The PR's surrogate id.
    id: i64,
    /// Its repository key.
    repo_key: &'a str,
    /// Its number.
    number: i64,
    /// Its backend.
    backend: &'a str,
    /// The verified head commit — merges only.
    head_sha: Option<&'a str>,
    /// Its base commit.
    base_sha: &'a str,
    /// Its last-update stamp.
    updated_at: &'a str,
    /// Its title.
    title: &'a str,
    /// Its state.
    state: &'a str,
    /// Merge or close.
    decision: MayPrDecision,
}

/// `/api/flyco/pr-review`'s ack — the session and id it bound to plus
/// the outcome the host reported.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FlycoPrReviewReply {
    /// The session the review ran for.
    session_id: String,
    /// The PR id.
    id: i64,
    /// The decision taken.
    decision: MayPrDecision,
    /// What the host reported.
    outcome: MayPrOutcome,
}

/// `GET /api/sessions/{id}/repo-clones` — May's `CloneView`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireClone {
    /// Where it sits on the machine.
    pub path: String,
    /// Where it came from — credentials stripped before it leaves here.
    pub source: String,
    /// Whether it is local.
    #[serde(default)]
    pub local: bool,
}

/// `GET /api/peers/swarm/state` — May's `PeerSwarmStateResponse`,
/// `snake_case` on the wire.
#[derive(Debug, serde::Deserialize)]
pub struct PeerSwarmState {
    /// The machine answering.
    pub machine: String,
    /// Boards this machine hosts.
    #[serde(default)]
    pub hosted_boards: Vec<WireSwarmBoard>,
}

/// May's `SwarmBoardSummary`, `snake_case` — `Eq` is the frame
/// comparison: a board that survives unchanged is replayed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct WireSwarmBoard {
    /// The board's key.
    pub group_key: String,
    /// The machine hosting it — only the answering machine's own boards
    /// are considered.
    pub host_machine: String,
    /// The board epoch.
    pub board_epoch: u64,
    /// Highest message sequence.
    pub max_seq: u64,
    /// Its members.
    #[serde(default)]
    pub members: Vec<WireSwarmMember>,
}

/// May's `SwarmMember`, `snake_case`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct WireSwarmMember {
    /// Machine the member runs on.
    pub machine: String,
    /// The member's native session id.
    pub session_id: String,
    /// Its board address.
    pub address: String,
    /// Its display name.
    pub name: String,
    /// `running` or `idle`.
    pub activity: String,
    /// The roots it works under.
    #[serde(default)]
    pub roots: Vec<String>,
}

/// `POST /api/peers/swarm/read` — the request, `snake_case` on the wire.
#[derive(Debug, serde::Serialize)]
pub struct SwarmReadRequest<'a> {
    /// The board to read.
    pub group_key: &'a str,
    /// Who reads — `flyco:view:{session}`, never May's own reader.
    pub reader_key: String,
    /// How — `since` from a sequence.
    pub mode: SwarmReadMode,
    /// Page size.
    pub limit: usize,
}

/// `{"mode": "since", "since": N}` — May's `WireSwarmReadMode`.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "mode", content = "since", rename_all = "snake_case")]
pub enum SwarmReadMode {
    /// Messages at or after the sequence.
    Since(u64),
}

/// A `swarm` SSE frame — May's `SwarmBoardsSsePayload`: the machine the
/// boards are hosted on plus every board it hosts. Nothing else of the
/// payload is consumed.
#[derive(Debug, serde::Deserialize)]
pub struct SwarmBoardsFrame {
    /// The machine hosting the boards.
    pub host_machine: String,
    /// The boards it hosts.
    #[serde(default)]
    pub boards: Vec<WireSwarmBoard>,
}

/// The `swarm/read` answer — May's `PeerSwarmReadResponse`.
#[derive(Debug, serde::Deserialize)]
pub struct SwarmReadResponse {
    /// The board epoch the read ran under — verified against the state
    /// that chose the board.
    pub board_epoch: u64,
    /// The page of messages.
    #[serde(default)]
    pub messages: Vec<WireSwarmMessage>,
    /// The board's highest sequence at the read.
    #[serde(default)]
    pub max_seq: u64,
}

/// May's `WireSwarmMessage`, `snake_case`.
#[derive(Debug, serde::Deserialize)]
pub struct WireSwarmMessage {
    /// The board epoch the message lives under — verified per message.
    pub board_epoch: u64,
    /// Its sequence.
    pub seq: u64,
    /// Who sent it.
    pub sender: String,
    /// `post`, `lifecycle` or `pr`.
    pub kind: String,
    /// Its text.
    pub body: String,
    /// When it was posted (RFC 3339).
    pub created_at: String,
}

// ── client calls ──

impl MayClient {
    /// `GET /api/sessions/{id}/background` — the session's live jobs,
    /// subagents and pipelines.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn background(&self, id: &str) -> Result<WireBackground, MayError> {
        let path = format!("/api/sessions/{id}/background");
        self.call("GET", &path, None, REQUEST_BUDGET, "background")
            .await
    }

    /// `GET /api/sessions/{id}/jobs/read` — a job's output since
    /// `cursor`, or a pipeline stage's when `launch`/`step` name one.
    /// `launch`/`step` are validated upstream ids, never client text.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn jobs_read(
        &self,
        id: &str,
        pid: u32,
        launch_id: Option<u64>,
        step: Option<u32>,
        cursor: u64,
    ) -> Result<WireTerminalDelta, MayError> {
        let mut path = format!("/api/sessions/{id}/jobs/read?pid={pid}&cursor={cursor}");
        {
            use std::fmt::Write as _;
            if let Some(launch_id) = launch_id {
                let _ = write!(path, "&launchId={launch_id}");
            }
            if let Some(step) = step {
                let _ = write!(path, "&step={step}");
            }
        }
        self.call("GET", &path, None, REQUEST_BUDGET, "read job output")
            .await
    }

    /// `POST /api/sessions/{id}/jobs/{pid}/kill`.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn kill_job(&self, id: &str, pid: u32) -> Result<KillAnswer, MayError> {
        let path = format!("/api/sessions/{id}/jobs/{pid}/kill");
        self.call(
            "POST",
            &path,
            Some(Bytes::from_static(b"{}")),
            REQUEST_BUDGET,
            "kill job",
        )
        .await
    }

    /// `DELETE /api/sessions/{id}/subagents/{run_id}`.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn cancel_subagent(&self, id: &str, run_id: u64) -> Result<CancelAnswer, MayError> {
        let path = format!("/api/sessions/{id}/subagents/{run_id}");
        self.call("DELETE", &path, None, REQUEST_BUDGET, "cancel subagent")
            .await
    }

    /// `GET /api/sessions/{id}/tasks` — the task list and the plan state
    /// its PUT must echo back.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn tasks(&self, id: &str) -> Result<SessionTasks, MayError> {
        let path = format!("/api/sessions/{id}/tasks");
        self.call("GET", &path, None, REQUEST_BUDGET, "tasks").await
    }

    /// `PUT /api/sessions/{id}/tasks` — answers the saved payload, the
    /// readback callers verify field-by-field.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn put_tasks(
        &self,
        id: &str,
        tasks: &SessionTasks,
    ) -> Result<SessionTasks, MayError> {
        let body = serde_json::to_vec(tasks).map_err(|e| MayError::Internal(e.to_string()))?;
        let path = format!("/api/sessions/{id}/tasks");
        self.call(
            "PUT",
            &path,
            Some(body.into()),
            REQUEST_BUDGET,
            "save tasks",
        )
        .await
    }

    /// `GET /api/sessions/{id}/issues` — the session's linked issues.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn issues(&self, id: &str) -> Result<SessionIssues, MayError> {
        let path = format!("/api/sessions/{id}/issues");
        self.call("GET", &path, None, REQUEST_BUDGET, "issues")
            .await
    }

    /// `GET /api/sessions/{id}/prs` — the session's pull requests.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn session_prs(&self, id: &str) -> Result<Vec<WirePr>, MayError> {
        let path = format!("/api/sessions/{id}/prs");
        self.call("GET", &path, None, REQUEST_BUDGET, "pull requests")
            .await
    }

    /// `GET /api/sessions/{id}/repo-clones` — the session's clones.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn repo_clones(&self, id: &str) -> Result<Vec<WireClone>, MayError> {
        let path = format!("/api/sessions/{id}/repo-clones");
        self.call("GET", &path, None, REQUEST_BUDGET, "repository clones")
            .await
    }

    /// `GET /api/peers/swarm/state` — the daemon's machine and the swarm
    /// boards it hosts.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn swarm_state(&self) -> Result<PeerSwarmState, MayError> {
        self.call(
            "GET",
            "/api/peers/swarm/state",
            None,
            REQUEST_BUDGET,
            "swarm state",
        )
        .await
    }

    /// `POST /api/peers/swarm/read` — a read-only page of a board under
    /// the session's own view reader.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or answers
    /// unparseably.
    pub async fn swarm_read(
        &self,
        request: &SwarmReadRequest<'_>,
    ) -> Result<SwarmReadResponse, MayError> {
        let body = serde_json::to_vec(request).map_err(|e| MayError::Internal(e.to_string()))?;
        self.call(
            "POST",
            "/api/peers/swarm/read",
            Some(body.into()),
            REQUEST_BUDGET,
            "swarm read",
        )
        .await
    }

    /// Subscribe to swarm and sleep changes on May's local UI stream.
    /// Its loss leaves both views refreshable on demand.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses the subscribe.
    pub async fn swarm_events(&self) -> Result<super::client::EventStream, MayError> {
        let response = self
            .request("GET", "/api/events?topics=swarm,sleep,bots", None)
            .await?;
        let response = required(response, "subscribe swarm events")?;
        Ok(eventsource_stream(response))
    }
}

// ── identities ──

/// `SHA-256` hex of `fields` serialized as a JSON tuple — the binding
/// between a listed row and the target that may act on it.
pub(super) fn identity_of(parts: &serde_json::Value) -> String {
    use sha2::Digest as _;
    let bytes = serde_json::to_vec(parts).expect("a tuple serializes");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// The identity a job target binds to: this open, this session, and the
/// row's immutable fields — elapsed and status deliberately absent, so
/// the same job stays addressable while it runs.
pub fn job_identity(instance: &str, session: &str, job: &WireJob) -> String {
    identity_of(&serde_json::json!([
        instance,
        session,
        job.pid,
        job.execution_key,
        job.script,
        job.interpreter,
        job.mode,
    ]))
}

/// The identity a subagent target binds to: this open, this session, and
/// the run's immutable fields — tokens and elapsed deliberately absent.
pub fn run_identity(instance: &str, session: &str, run: &WireSubagentRun) -> String {
    identity_of(&serde_json::json!([
        instance,
        session,
        run_id_text(run),
        run.agent,
        run.prompt,
    ]))
}

/// A run id as decimal text — the string form both the URL and the
/// target use.
fn run_id_text(run: &WireSubagentRun) -> String {
    run.run_id.to_string()
}

/// The revision a `tasks` answer binds to its content: this open, this
/// session, the bytes — the plan is read live at save time, never part
/// of the revision.
pub fn tasks_revision(instance: &str, session: &str, content: &str) -> String {
    identity_of(&serde_json::json!([instance, session, content]))
}

/// The kill cause's category — May tags it `kind`; a cause without one
/// is `other`, never a parse failure.
fn kill_cause(cause: &serde_json::Value) -> String {
    cause
        .get("kind")
        .and_then(|kind| kind.as_str())
        .unwrap_or("other")
        .to_owned()
}

/// May's job status → the client's — delivery bookkeeping is dropped,
/// the state kept.
pub fn job_status(status: &WireJobStatus) -> MayJobStatus {
    match status {
        WireJobStatus::Running => MayJobStatus::Running,
        WireJobStatus::Completed { exit_code } => MayJobStatus::Completed {
            exit_code: *exit_code,
        },
        WireJobStatus::Failed { error } => MayJobStatus::Failed {
            error: error.clone(),
        },
        WireJobStatus::Killed { cause } => MayJobStatus::Killed {
            cause: kill_cause(cause),
        },
    }
}

/// May's stage status → the client's.
const fn stage_status(status: WireStageStatus) -> MayStageStatus {
    match status {
        WireStageStatus::Pending => MayStageStatus::Pending,
        WireStageStatus::Running => MayStageStatus::Running,
        WireStageStatus::Exited { code } => MayStageStatus::Exited { exit_code: code },
    }
}

/// A clone source without credentials: scheme URLs lose userinfo, query
/// and fragment; a source that cannot be represented safely is withheld
/// rather than exposed.
fn safe_source(source: &str) -> Option<String> {
    // A local path shows as-is — a `?` or `#` is not path material a
    // source would carry, it is a smuggled query; strip the tail.
    let bare = source.split(['?', '#']).next()?;
    if bare.starts_with('/') || bare.starts_with("~/") {
        return Some(bare.to_owned());
    }
    if source.contains("://") {
        // A `file://` URL goes through the same wash — `file` carries
        // no userinfo, so `set_username` is not offered.
        let mut parsed = url::Url::parse(source).ok()?;
        match parsed.scheme() {
            "https" | "http" | "ssh" | "git" => {
                parsed.set_username("").ok()?;
            }
            "file" => {}
            _ => return None,
        }
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return Some(parsed.to_string());
    }
    // SCP-style remote — `login@host:path`: the only login worth naming
    // is `git`; any other is withheld from the shown source. A credential
    // pair in the login or a malformed host/path withholds all of it.
    let (login, rest) = source.split_once('@')?;
    let (host, path) = rest.split_once(':')?;
    let (path, _) = path.split_once(['?', '#']).unwrap_or((path, ""));
    if login != "git"
        || host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        || !path.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!("git@{host}:{path}"))
}

/// Everything that acts on the session's work — the parts of
/// [`super::MayActions`] the work verbs use.
pub struct WorkContext {
    /// The daemon client.
    pub client: MayClient,
    /// The daemon's session id.
    pub session: String,
    /// The per-open instance every minted identity is bound to.
    pub instance: String,
    /// The one gate serializing task saves and plan changes.
    pub write_gate: Arc<tokio::sync::Mutex<()>>,
    /// The driver's command channel — a successful save posts
    /// `TasksSaved` so the checkpoint flush stays driver-side.
    pub command_tx: tokio::sync::mpsc::Sender<super::Command>,
    /// The shared budget gate — rechecked after a fetch, before any
    /// spend, so a pause landing mid-request stops the post.
    pub budget: watch::Sender<bool>,
}

/// A fresh snapshot for this session — the session id is verified: a
/// daemon that answers another session's rows is a protocol fault.
async fn fresh_background(client: &MayClient, session: &str) -> Result<WireBackground, MayError> {
    let snapshot = client.background(session).await?;
    if snapshot.session_id != session {
        return Err(MayError::Protocol(
            "the session's daemon reported background work for a different session".to_owned(),
        ));
    }
    Ok(snapshot)
}

/// `target` must resolve to exactly one row of `items` — none or
/// several is a refusal, not a guess.
fn only<'a, T>(items: &'a [T], by: impl Fn(&'a T) -> bool, what: &str) -> Result<&'a T, MayError> {
    let mut found = items.iter().filter(|item| by(item));
    let Some(item) = found.next() else {
        return Err(MayError::Protocol(format!("no {what} matches the target")));
    };
    if found.next().is_some() {
        return Err(MayError::Protocol(format!(
            "the target is ambiguous — several {what}s match it"
        )));
    }
    Ok(item)
}

/// The work view's actions — each verifies its target against a fresh
/// background snapshot before the mutating URL is ever built.
pub async fn perform(context: &WorkContext, action: &MayAction) -> Result<MayReply, MayError> {
    match action {
        MayAction::Background => background(context).await,
        MayAction::ReadOutput { target, cursor } => read_output(context, target, *cursor).await,
        MayAction::KillJob { target } => kill_job(context, target).await,
        MayAction::CancelSubagent { target } => cancel_subagent(context, target).await,
        MayAction::Tasks => tasks(context).await,
        MayAction::SaveTasks { revision, content } => save_tasks(context, revision, content).await,
        MayAction::Repositories => repositories(context).await,
        MayAction::ReviewPr { identity, decision } => review_pr(context, identity, *decision).await,
        MayAction::Swarm => swarm(context).await,
        MayAction::Questions => questions(context).await,
        MayAction::AnswerQuestions { request, answers } => {
            answer_questions(context, request, answers).await
        }
        _ => unreachable!("perform dispatches only work actions"),
    }
}

/// `MayAction::Background`.
async fn background(context: &WorkContext) -> Result<MayReply, MayError> {
    let snapshot = fresh_background(&context.client, &context.session).await?;
    Ok(MayReply::Background {
        work: Box::new(snapshot_to_view(context, &snapshot)),
    })
}

/// One snapshot → the view's rows, each with its bound identity.
fn snapshot_to_view(context: &WorkContext, snapshot: &WireBackground) -> MayBackground {
    MayBackground {
        jobs: snapshot
            .jobs
            .iter()
            .map(|job| MayJob {
                target: MayJobTarget {
                    pid: job.pid,
                    identity: job_identity(&context.instance, &context.session, job),
                },
                script: job.script.clone(),
                interpreter: job.interpreter.clone(),
                mode: job.mode.clone(),
                elapsed_ms: job.elapsed_ms,
                status: job_status(&job.status),
            })
            .collect(),
        subagents: snapshot
            .subagents
            .iter()
            .map(|run| MaySubagent {
                target: MayRunTarget {
                    run_id: run_id_text(run),
                    identity: run_identity(&context.instance, &context.session, run),
                },
                agent: run.agent.clone(),
                prompt: run.prompt.clone(),
                prompt_tokens: run.prompt_tokens,
                completion_tokens: run.completion_tokens,
                requests: run.requests,
                elapsed_ms: run.elapsed_ms,
            })
            .collect(),
        pipelines: snapshot
            .pipelines
            .iter()
            .map(|pipeline| MayPipeline {
                pid: pipeline.pid,
                launch_id: pipeline.launch_id.to_string(),
                instance: context.instance.clone(),
                script: pipeline.script.clone(),
                status: job_status(&pipeline.job_status),
                active_step: pipeline
                    .active_step
                    .and_then(|step| u32::try_from(step).ok()),
                elapsed_ms: pipeline.elapsed_ms,
                expires_at: pipeline.expires_at.clone(),
                stages: pipeline
                    .stages
                    .iter()
                    .map(|stage| MayPipelineStage {
                        step: u32::try_from(stage.step).unwrap_or(u32::MAX),
                        command: stage.command.clone(),
                        status: stage_status(stage.status),
                        duration_ms: stage.own_duration_ms,
                        retained: stage.retained,
                        bytes: u64::try_from(stage.ui_bytes).unwrap_or(u64::MAX),
                        lines: u64::try_from(stage.total_lines).unwrap_or(u64::MAX),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// `MayAction::ReadOutput` — the target's row is re-found in a fresh
/// snapshot and its identity recomputed before the read leaves.
async fn read_output(
    context: &WorkContext,
    target: &MayOutputTarget,
    cursor: u64,
) -> Result<MayReply, MayError> {
    let snapshot = fresh_background(&context.client, &context.session).await?;
    match target {
        MayOutputTarget::Job { target } => {
            let job = only(&snapshot.jobs, |job| job.pid == target.pid, "job")?;
            if job_identity(&context.instance, &context.session, job) != target.identity {
                return Err(MayError::Protocol(
                    "the job changed since it was listed — list it again".to_owned(),
                ));
            }
            let delta = context
                .client
                .jobs_read(&context.session, target.pid, None, None, cursor)
                .await?;
            check_delta(&delta, cursor)?;
            Ok(MayReply::Output {
                target: MayOutputTarget::Job {
                    target: target.clone(),
                },
                cursor: delta.cursor,
                bytes: base64::engine::general_purpose::STANDARD.encode(&delta.bytes),
                status: job_status(&delta.status),
                stage_status: None,
                total_bytes: None,
            })
        }
        MayOutputTarget::Stage {
            pid,
            launch_id,
            step,
            instance,
        } => {
            if *instance != context.instance {
                return Err(MayError::Protocol(
                    "the pipeline was listed under a different open — list it again".to_owned(),
                ));
            }
            let launch: u64 = launch_id.parse().map_err(|_| {
                MayError::Protocol("the stage target's launch id is not a number".to_owned())
            })?;
            let pipeline = only(
                &snapshot.pipelines,
                |pipeline| pipeline.pid == *pid && pipeline.launch_id == launch,
                "pipeline",
            )?;
            let step_index = usize::try_from(*step)
                .map_err(|_| MayError::Protocol("the stage index overflowed".to_owned()))?;
            let stage = pipeline
                .stages
                .iter()
                .find(|stage| stage.step == step_index)
                .ok_or_else(|| MayError::Protocol("the pipeline has no such stage".to_owned()))?;
            if !stage.retained {
                return Err(MayError::Protocol(
                    "the stage's output is not retained — it cannot be read".to_owned(),
                ));
            }
            let delta = context
                .client
                .jobs_read(&context.session, *pid, Some(launch), Some(*step), cursor)
                .await?;
            check_delta(&delta, cursor)?;
            Ok(MayReply::Output {
                target: target.clone(),
                cursor: delta.cursor,
                bytes: base64::engine::general_purpose::STANDARD.encode(&delta.bytes),
                status: job_status(&delta.status),
                stage_status: delta.stage_status.map(stage_status),
                total_bytes: delta.total_bytes,
            })
        }
    }
}

/// A read's delta must be monotonic — a cursor that moved backward is
/// the daemon's, not the client's, fault.
fn check_delta(delta: &WireTerminalDelta, asked: u64) -> Result<(), MayError> {
    if delta.cursor < asked {
        return Err(MayError::Protocol(
            "the daemon's read cursor moved backwards".to_owned(),
        ));
    }
    if delta.cursor == asked && !delta.bytes.is_empty() {
        // A delta claiming bytes without progress would loop a reader
        // that pages until the cursor stalls — malformed, refused.
        return Err(MayError::Protocol(
            "the output delta carried bytes but did not move the cursor".to_owned(),
        ));
    }
    // A cursor that did not move with no bytes is May's `Unchanged` —
    // the state is the answer, legitimate.
    Ok(())
}

/// `MayAction::KillJob` — fresh row, matching identity, still running;
/// then the PID-only upstream kill, whose `ok` is checked.
async fn kill_job(context: &WorkContext, target: &MayJobTarget) -> Result<MayReply, MayError> {
    let snapshot = fresh_background(&context.client, &context.session).await?;
    let job = only(&snapshot.jobs, |job| job.pid == target.pid, "job")?;
    if job_identity(&context.instance, &context.session, job) != target.identity {
        return Err(MayError::Protocol(
            "the job changed since it was listed — it will not be stopped".to_owned(),
        ));
    }
    if !matches!(job.status, WireJobStatus::Running) {
        return Err(MayError::Protocol(
            "the job is no longer running — there is nothing to stop".to_owned(),
        ));
    }
    let answer = context
        .client
        .kill_job(&context.session, target.pid)
        .await?;
    if !answer.ok {
        return Err(MayError::Protocol(
            "the daemon refused to stop the job".to_owned(),
        ));
    }
    Ok(MayReply::Stopped)
}

/// `MayAction::CancelSubagent` — fresh row, matching identity; then the
/// DELETE, whose `stopped` count is checked.
async fn cancel_subagent(
    context: &WorkContext,
    target: &MayRunTarget,
) -> Result<MayReply, MayError> {
    let snapshot = fresh_background(&context.client, &context.session).await?;
    let run_id: u64 = target
        .run_id
        .parse()
        .map_err(|_| MayError::Protocol("the run target's id is not a number".to_owned()))?;
    let run = only(
        &snapshot.subagents,
        |run| run.run_id == run_id,
        "subagent run",
    )?;
    if run_identity(&context.instance, &context.session, run) != target.identity {
        return Err(MayError::Protocol(
            "the run changed since it was listed — it will not be cancelled".to_owned(),
        ));
    }
    let answer = context
        .client
        .cancel_subagent(&context.session, run_id)
        .await?;
    if answer.stopped != 1 {
        return Err(MayError::Protocol(
            "the daemon did not stop the run".to_owned(),
        ));
    }
    Ok(MayReply::Stopped)
}

/// `MayAction::Tasks` — the list plus the revision a save must name.
async fn tasks(context: &WorkContext) -> Result<MayReply, MayError> {
    let tasks = context.client.tasks(&context.session).await?;
    Ok(MayReply::Tasks {
        revision: tasks_revision(&context.instance, &context.session, &tasks.content),
        content: tasks.content,
        plan: tasks.plan_state,
    })
}

/// `MayAction::SaveTasks` — under the session's write gate: re-read,
/// refuse a stale revision, PUT the content with the plan state read
/// inside the gate (so a concurrent `SetPlan` can never be clobbered),
/// verify the echo.
async fn save_tasks(
    context: &WorkContext,
    revision: &str,
    text: &str,
) -> Result<MayReply, MayError> {
    let _gate = context.write_gate.lock().await;
    let current = context.client.tasks(&context.session).await?;
    let actual = tasks_revision(&context.instance, &context.session, &current.content);
    if revision != actual {
        return Err(MayError::Protocol(
            "the task list changed since it was read — refresh before saving".to_owned(),
        ));
    }
    let saved = context
        .client
        .put_tasks(
            &context.session,
            &SessionTasks {
                content: text.to_owned(),
                plan_state: current.plan_state,
            },
        )
        .await?;
    if saved.content != text || saved.plan_state != current.plan_state {
        return Err(MayError::Protocol(
            "the daemon did not echo the saved tasks — the write is unverified".to_owned(),
        ));
    }
    // The save landed — the driver flushes the checkpoint and dirties
    // the sections; the ack carries the outcome back to the caller.
    let (ack, outcome) = tokio::sync::oneshot::channel();
    context
        .command_tx
        .send(super::Command::TasksSaved { ack })
        .await
        .map_err(|_| MayError::Stopped)?;
    outcome
        .await
        .map_err(|_| MayError::Stopped)?
        .map_err(|error| {
            MayError::Protocol(format!("the task save did not checkpoint: {error}"))
        })?;
    Ok(MayReply::Tasks {
        revision: tasks_revision(&context.instance, &context.session, &saved.content),
        content: saved.content,
        plan: saved.plan_state,
    })
}

/// The review handle a `Repositories` row earns: `Some` only on a row
/// the owner may act on — session-owned, `require_review`, live and
/// actionable — and minted from the exact fields the pinned daemon
/// re-verifies, so a stale or foreign answer can never be trusted.
fn pr_review(context: &WorkContext, pr: &WirePr) -> Option<MayPrReview> {
    if pr.id <= 0
        || pr.session_id != context.session
        || pr.orphaned
        || !pr.require_review
        || !matches!(pr.state.as_str(), "open" | "failed" | "rejected")
        || !matches!(pr.backend.as_str(), "may" | "github" | "gitlab")
    {
        return None;
    }
    // The repo must display unambiguously — credentials, query or
    // fragment syntax and control characters never mint a handle, and
    // neither does a URL that names no reviewable source.
    let raw = pr.repo_key.as_str();
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '@' | '?' | '#'))
        || raw.is_empty()
        || (raw.contains("://") && safe_source(raw).is_none())
    {
        return None;
    }
    // A merge names only the verified head — a full 40/64-hex sha or
    // nothing; a row without one is close-only.
    let head = pr.head_sha.as_deref().filter(|sha| {
        (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
    });
    let identity = identity_of(&serde_json::json!([
        context.instance,
        context.session,
        "pr",
        pr.id,
        pr.repo_key,
        pr.backend,
        pr.number,
        pr.title,
        pr.base_sha,
        pr.head_sha,
        pr.updated_at,
        pr.state,
    ]));
    Some(MayPrReview {
        identity,
        head: head.map(str::to_owned),
    })
}

/// `MayAction::Repositories` — issues, PRs and clones joined, each
/// verified to belong to this session.
async fn repositories(context: &WorkContext) -> Result<MayReply, MayError> {
    let (issues, prs, clones) = tokio::try_join!(
        context.client.issues(&context.session),
        context.client.session_prs(&context.session),
        context.client.repo_clones(&context.session),
    )?;
    if issues.session_id != context.session {
        return Err(MayError::Protocol(
            "the session's daemon reported issues for a different session".to_owned(),
        ));
    }
    Ok(MayReply::Repositories {
        issues: issues
            .issues
            .into_iter()
            .map(|issue| MayIssue {
                number: issue.number,
                title: issue.title,
                closed: issue.closed,
            })
            .collect(),
        prs: prs
            .into_iter()
            .map(|pr| {
                if pr.session_id != context.session {
                    return Err(MayError::Protocol(
                        "the session's daemon reported a pull request for a different session"
                            .to_owned(),
                    ));
                }
                let review = pr_review(context, &pr);
                Ok(MayPr {
                    number: pr.number,
                    // A credential-shaped repo key gets the same wash as
                    // a clone source; a plain `host/org/name` slug is not
                    // a source and shows as-is — a `?`/`#` tail is never
                    // key material, it is stripped first.
                    repo: {
                        let bare = pr.repo_key.split(['?', '#']).next().unwrap_or_default();
                        if bare.contains('@') || bare.contains("://") {
                            safe_source(bare).unwrap_or_default()
                        } else {
                            bare.to_owned()
                        }
                    },
                    title: pr.title,
                    state: pr.state,
                    backend: pr.backend,
                    checks: pr.checks.map(|checks| MayPrChecks {
                        pending: checks.pending,
                        passed: checks.passed,
                        failed: checks.failed,
                    }),
                    transition: pr.events.last().map(|event| MayPrTransition {
                        kind: event.kind.clone(),
                        actor: event.actor.clone(),
                        time: event.created_at.clone(),
                    }),
                    review,
                })
            })
            .collect::<Result<Vec<MayPr>, MayError>>()?,
        clones: clones
            .into_iter()
            // The clone stays when its source is withheld — the row's
            // path and locality are the facts, the source is the secret.
            .map(|clone| MayClone {
                source: safe_source(&clone.source).unwrap_or_default(),
                path: clone.path,
                local: clone.local,
            })
            .collect(),
    })
}

/// `MayAction::Swarm` — the boards the answering machine hosts where a
/// member is this session on this machine; each surviving board's recent
/// messages are read under the session's own view reader.
/// `MayAction::ReviewPr` — one verified row, one host call, never a
/// retry: the fresh `session_prs` read re-verifies the reviewed
/// identity (which binds every field), then the pinned daemon owns
/// the policy and the forge call.
async fn review_pr(
    context: &WorkContext,
    identity: &str,
    decision: MayPrDecision,
) -> Result<MayReply, MayError> {
    let _gate = context.write_gate.lock().await;
    let prs = context.client.session_prs(&context.session).await?;
    // Exactly one row's review must mint this identity — a moved,
    // renamed or foreign answer never resolves.
    let pr = only(
        &prs,
        |pr| {
            pr.session_id == context.session
                && pr_review(context, pr).is_some_and(|r| r.identity == identity)
        },
        "reviewable pull request",
    )?;
    // Two rows could share an id only if the listing answered another
    // machine — the id that POSTs names one PR or nothing.
    if prs.iter().filter(|p| p.id == pr.id).count() != 1 {
        return Err(MayError::Protocol("ambiguous pull request".to_owned()));
    }
    // A pause landing between the read and the post stops the spend —
    // the forge call is the budget's, not the relay's.
    if *context.budget.borrow() {
        return Ok(MayReply::refused(
            "the session is budget-paused — its model gateway is shut",
        ));
    }
    let reviewed = pr_review(context, pr)
        .ok_or_else(|| MayError::Protocol("the pull request is no longer reviewable".to_owned()))?;
    // A merge needs the verified head; a close still carries the pinned
    // row's head verbatim — the pinned daemon revalidates every field
    // against the fresh row.
    if decision == MayPrDecision::Merge && reviewed.head.is_none() {
        return Err(MayError::Protocol(
            "the pull request has no merge head".to_owned(),
        ));
    }
    let head = pr.head_sha.as_deref();
    let reply: FlycoPrReviewReply = context
        .client
        .call(
            "POST",
            "/api/flyco/pr-review",
            Some(
                serde_json::to_vec(&FlycoPrReviewCall {
                    session_id: &context.session,
                    id: pr.id,
                    repo_key: &pr.repo_key,
                    number: pr.number,
                    backend: &pr.backend,
                    head_sha: head,
                    base_sha: &pr.base_sha,
                    updated_at: &pr.updated_at,
                    title: &pr.title,
                    state: &pr.state,
                    decision,
                })
                .expect("a review payload serializes")
                .into(),
            ),
            REQUEST_BUDGET,
            "pull request review",
        )
        .await?;
    // The ack must bind to the call asked — session, id and decision,
    // and an outcome that decision admits (Submitted either; Merged only
    // a merge; Closed only a close). A foreign or swapped answer is a
    // protocol fault, never shown.
    if reply.session_id != context.session {
        return Err(MayError::Protocol(
            "the review ack answered another session".to_owned(),
        ));
    }
    let outcome_fits = reply.outcome == MayPrOutcome::Submitted
        || (reply.outcome == MayPrOutcome::Merged && decision == MayPrDecision::Merge)
        || (reply.outcome == MayPrOutcome::Closed && decision == MayPrDecision::Close);
    if reply.id != pr.id || reply.decision != decision || !outcome_fits {
        return Err(MayError::Protocol(
            "the review ack answered another call".to_owned(),
        ));
    }
    Ok(MayReply::PrReviewed {
        identity: identity.to_owned(),
        decision,
        outcome: reply.outcome,
    })
}

async fn swarm(context: &WorkContext) -> Result<MayReply, MayError> {
    let state = context.client.swarm_state().await?;
    // Only boards this machine hosts, where a member on this machine is
    // this session — a board name from the client is never accepted.
    let boards: Vec<&WireSwarmBoard> = state
        .hosted_boards
        .iter()
        .filter(|board| {
            board.host_machine == state.machine
                && board.members.iter().any(|member| {
                    member.machine == state.machine && member.session_id == context.session.as_str()
                })
        })
        .collect();
    if boards.len() > 1 {
        return Err(MayError::Protocol(
            "the session claims more than one swarm board — the view is ambiguous".to_owned(),
        ));
    }
    let mut views = Vec::with_capacity(boards.len());
    for board in boards {
        let since = board
            .max_seq
            .saturating_sub(SWARM_READ_LIMIT as u64 - 1)
            .max(1);
        let read = context
            .client
            .swarm_read(&SwarmReadRequest {
                group_key: &board.group_key,
                reader_key: reader_key(&context.session),
                mode: SwarmReadMode::Since(since),
                limit: SWARM_READ_LIMIT,
            })
            .await?;
        if read.board_epoch != board.board_epoch {
            return Err(MayError::Protocol(
                "the swarm board's epoch changed between listing and reading".to_owned(),
            ));
        }
        views.push(MayBoard {
            name: board.group_key.clone(),
            epoch: board.board_epoch,
            max_seq: board.max_seq.max(read.max_seq),
            members: board
                .members
                .iter()
                .map(|member| MaySwarmMember {
                    name: member.name.clone(),
                    address: member.address.clone(),
                    activity: member.activity.clone(),
                    roots: member.roots.clone(),
                })
                .collect(),
            messages: read
                .messages
                .into_iter()
                .map(|message| {
                    if message.board_epoch != board.board_epoch {
                        return Err(MayError::Protocol(
                            "a swarm message arrived from another board epoch".to_owned(),
                        ));
                    }
                    Ok(MaySwarmMessage {
                        seq: message.seq,
                        sender: message.sender,
                        kind: message.kind,
                        body: message.body,
                        time: message.created_at,
                    })
                })
                .collect::<Result<Vec<MaySwarmMessage>, MayError>>()?,
        });
    }
    Ok(MayReply::Swarm { boards: views })
}

// ── Questions ────────────────────────────────────────────────────

/// The identity a question request binds to: this open, this session,
/// the wait's own id and its full question list — a stale or
/// foreign request never resolves, and a client can never name the
/// native interaction id.
fn request_identity(instance: &str, session: &str, wait: &events::AskUserWait) -> String {
    identity_of(&serde_json::json!([
        instance,
        session,
        wait.id,
        wait.questions
            .iter()
            .map(|question| {
                serde_json::json!([
                    question.section,
                    question.question,
                    question.option,
                    question.multi_select,
                    question
                        .secret
                        .as_ref()
                        .map(|secret| { serde_json::json!([secret.name, secret.scope]) }),
                ])
            })
            .collect::<Vec<_>>(),
    ]))
}

/// The runtime's question waits — the blocking `waitingAskUser` first,
/// then `openQuestions`, same native id listed once. The pending count,
/// the signature, the GET and the submit all see the same set.
pub(super) fn waits(
    runtime: &events::RuntimeSnapshot,
) -> impl Iterator<Item = (&events::AskUserWait, bool)> {
    let mut seen = std::collections::HashSet::new();
    runtime
        .waiting_ask_user
        .iter()
        .map(|wait| (wait, true))
        .chain(runtime.open_questions.iter().map(|wait| (wait, false)))
        .filter(move |(wait, _)| seen.insert(wait.id.clone()))
}

/// One wait as the public set — questions only, the native id folded
/// into the opaque request.
pub(super) fn to_question_set(
    context: &WorkContext,
    wait: &events::AskUserWait,
    blocking: bool,
) -> MayQuestionSet {
    MayQuestionSet {
        request: request_identity(&context.instance, &context.session, wait),
        blocking,
        questions: wait
            .questions
            .iter()
            .map(|question| MayQuestion {
                section: question.section.clone(),
                question: question.question.clone(),
                options: question.option.clone(),
                multi_select: question.multi_select,
                secret: question.secret.clone(),
            })
            .collect(),
    }
}

/// `MayAction::Questions` — the runtime's two categories, blocking
/// first, same-id deduplicated.
async fn questions(context: &WorkContext) -> Result<MayReply, MayError> {
    let runtime = context.client.runtime(&context.session).await?;
    let requests = waits(&runtime)
        .map(|(wait, blocking)| to_question_set(context, wait, blocking))
        .collect();
    Ok(MayReply::Questions { requests })
}

/// One `{section, answer}` pair in the native `askUser` body — the
/// answer borrows the client's own value, serialized under its `kind`.
#[derive(serde::Serialize)]
struct AnswerEntry<'a> {
    section: &'a str,
    answer: &'a MayAnswer,
}

/// The `POST /api/interactions/{id}` body for an ask-user answer.
#[derive(serde::Serialize)]
struct AskUserBody<'a> {
    kind: &'a str,
    answers: Vec<AnswerEntry<'a>>,
}

/// `MayAction::AnswerQuestions` — the gate serializes the
/// check-and-POST so two answers can never race the same wait.
async fn answer_questions(
    context: &WorkContext,
    request: &str,
    answers: &[MayAnswer],
) -> Result<MayReply, MayError> {
    let _gate = context.write_gate.lock().await;
    answer_questions_locked(context, request, answers).await
}

/// The gated body — callers holding the gate (rules import) delegate
/// without re-locking.
pub(super) async fn answer_questions_locked(
    context: &WorkContext,
    request: &str,
    answers: &[MayAnswer],
) -> Result<MayReply, MayError> {
    // The request is re-verified against a live runtime read — a reply's
    // identity is only as fresh as the last snapshot.
    let runtime = context.client.runtime(&context.session).await?;
    let wait = waits(&runtime)
        .map(|(wait, _)| wait)
        .find(|wait| request_identity(&context.instance, &context.session, wait) == request)
        .ok_or_else(|| {
            MayError::Protocol(
                "the question set is not open — it resolved or was never this session's".to_owned(),
            )
        })?;
    if answers.len() != wait.questions.len() {
        return Err(MayError::Protocol(format!(
            "the set asks {} questions — it got {} answers",
            wait.questions.len(),
            answers.len()
        )));
    }
    let mut body_answers = Vec::with_capacity(answers.len());
    for (question, answer) in wait.questions.iter().zip(answers) {
        match (answer, &question.secret) {
            // A secret takes a supplied value or an explicit decline —
            // never an option pick.
            (MayAnswer::Selected { .. }, Some(_)) => {
                return Err(MayError::Protocol(
                    "a secret question takes a value or a decline, not an option".to_owned(),
                ));
            }
            // A non-secret question is never declined — the form's own
            // decline control exists for secrets alone.
            (MayAnswer::Declined, None) => {
                return Err(MayError::Protocol(
                    "a non-secret question cannot be declined".to_owned(),
                ));
            }
            (MayAnswer::Declined, Some(_)) => {}
            (MayAnswer::Custom { text }, _) => {
                if text.trim().is_empty() {
                    return Err(MayError::Protocol(
                        "an empty answer is not an answer".to_owned(),
                    ));
                }
            }
            (MayAnswer::Selected { values }, None) => {
                if values.is_empty() {
                    return Err(MayError::Protocol(
                        "a selected answer names no option".to_owned(),
                    ));
                }
                if values.len() > 1 && !question.multi_select {
                    return Err(MayError::Protocol(
                        "the question takes one option, not several".to_owned(),
                    ));
                }
                let mut chosen = std::collections::HashSet::new();
                for value in values {
                    if !question.option.contains(value) {
                        return Err(MayError::Protocol(
                            "the selection names an option the question does not offer".to_owned(),
                        ));
                    }
                    if !chosen.insert(value) {
                        return Err(MayError::Protocol(
                            "the selection names an option twice".to_owned(),
                        ));
                    }
                }
            }
        }
        // The section is the wait's own, in order — never the client's;
        // the answer itself serializes borrowed, its {kind,…} shape.
        body_answers.push(AnswerEntry {
            section: &question.section,
            answer,
        });
    }
    // The native id can never shape the route: empty and dot segments
    // are refused outright, everything else is percent-encoded.
    if wait.id.is_empty() || wait.id == "." || wait.id == ".." {
        return Err(MayError::Protocol(
            "the wait's interaction id is malformed".to_owned(),
        ));
    }
    let native_id: String = url::form_urlencoded::byte_serialize(wait.id.as_bytes()).collect();
    let body = serde_json::to_value(AskUserBody {
        kind: "askUser",
        answers: body_answers,
    })
    .map_err(|error| MayError::Protocol(error.to_string()))?;
    context
        .client
        .respond_interaction(&native_id, &body)
        .await?;
    Ok(MayReply::Answered)
}
