//! The work surface of a May session — what `MayAction`'s work verbs
//! carry back.
//!
//! Background jobs, subagent runs and pipelines the session has in
//! flight, its editable task list, its repositories (issues, pull
//! requests and clones), and the swarm board the session is a member
//! of. Only fields a flyco client shows exist here — the daemon maps
//! May's own wire types onto these, never serializes them through, so
//! nothing private (upstream internals, host configuration, credentials
//! in clone URLs) reaches a client.

use serde::{Deserialize, Serialize};

/// A job a client may read or stop: the pid plus the row's identity.
///
/// The identity is the `SHA-256` hex of the row's immutable fields bound
/// to the session and the open that listed it. A target minted by
/// another session, another open, or a row that changed since never
/// passes, so a stale row can neither be read nor killed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayJobTarget {
    /// The job's process id inside the session's environment.
    pub pid: u32,
    /// The row's bound identity, `SHA-256` hex — opaque to clients.
    pub identity: String,
}

/// A subagent run a client may cancel: the run's id as decimal text —
/// a `u64` would round through JavaScript — plus its bound identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayRunTarget {
    /// The run id within the session, decimal.
    pub run_id: String,
    /// The row's bound identity, `SHA-256` hex — opaque to clients.
    pub identity: String,
}

/// What a `read_output` action reads — one job's stream or one retained
/// pipeline stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayOutputTarget {
    /// A terminal job's interleaved output.
    Job {
        /// The job as the client listed it.
        target: MayJobTarget,
    },
    /// One stage of a pipeline — live or retained.
    Stage {
        /// The pipeline's process id.
        pid: u32,
        /// The launch generation key that disambiguates PID reuse —
        /// decimal text, `u64` upstream.
        launch_id: String,
        /// The `0`-indexed stage within the pipeline.
        step: u32,
        /// The open that listed the pipeline — a stage read under
        /// another open is stale and refused.
        instance: String,
    },
}

/// A job's lifecycle state — May's own states minus its delivery
/// bookkeeping, which is a daemon detail no client shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayJobStatus {
    /// Still running.
    Running,
    /// Exited normally or not.
    Completed {
        /// The process exit code.
        exit_code: i32,
    },
    /// Failed to run or crashed.
    Failed {
        /// Why it failed.
        error: String,
    },
    /// Killed — by the user, a timeout, or memory pressure.
    Killed {
        /// The cause category (`user`, `timeout`, `memory_runaway`).
        cause: String,
    },
}

/// One pipeline stage's execution state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayStageStatus {
    /// Not started yet.
    Pending,
    /// Running now.
    Running,
    /// Finished.
    Exited {
        /// The stage's exit code.
        exit_code: i32,
    },
}

/// One background terminal job, as the work view lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayJob {
    /// The identity clients read or stop it through.
    pub target: MayJobTarget,
    /// The script it runs.
    pub script: String,
    /// Its interpreter (`sh`, `python3`, …), as May reports it.
    pub interpreter: String,
    /// The sandbox mode it runs under.
    pub mode: String,
    /// Milliseconds since it started.
    pub elapsed_ms: u64,
    /// Where it stands.
    pub status: MayJobStatus,
}

/// One subagent run in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MaySubagent {
    /// The identity clients cancel it through.
    pub target: MayRunTarget,
    /// The subagent's name or file.
    pub agent: String,
    /// The prompt it was given.
    pub prompt: String,
    /// Prompt tokens so far.
    pub prompt_tokens: u64,
    /// Completion tokens so far.
    pub completion_tokens: u64,
    /// Model responses so far.
    pub requests: u64,
    /// Milliseconds since it started.
    pub elapsed_ms: u64,
}

/// One stage of a pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayPipelineStage {
    /// `0`-indexed position in the pipeline.
    pub step: u32,
    /// The stage's command text.
    pub command: String,
    /// Its lifecycle state.
    pub status: MayStageStatus,
    /// Its own active duration once exited, milliseconds.
    pub duration_ms: Option<u64>,
    /// Whether its output is readable (live or retained).
    pub retained: bool,
    /// Output bytes buffered for it.
    pub bytes: u64,
    /// Newlines in its output.
    pub lines: u64,
}

/// A running or retained multi-stage shell pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayPipeline {
    /// The pipeline's process id.
    pub pid: u32,
    /// The launch generation key — decimal text, `u64` upstream.
    pub launch_id: String,
    /// The open that listed it — stage targets bind to it.
    pub instance: String,
    /// The script, when the daemon knows it.
    pub script: String,
    /// Overall job status.
    pub status: MayJobStatus,
    /// The earliest stage still pending or running, `0`-indexed.
    pub active_step: Option<u32>,
    /// Milliseconds elapsed while it ran.
    pub elapsed_ms: u64,
    /// When retained stages expire (RFC 3339), while they do.
    pub expires_at: Option<String>,
    /// Ordered stages.
    pub stages: Vec<MayPipelineStage>,
}

/// A session's live background work — jobs, subagent runs and pipelines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayBackground {
    /// Terminal jobs.
    pub jobs: Vec<MayJob>,
    /// Subagent runs in flight.
    pub subagents: Vec<MaySubagent>,
    /// Running and retained pipelines.
    pub pipelines: Vec<MayPipeline>,
}

/// An issue the session's tasks link, as its issue store knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayIssue {
    /// The issue number.
    pub number: i64,
    /// Its title, when the lookup succeeded.
    pub title: Option<String>,
    /// Whether it is closed.
    pub closed: bool,
}

/// The check rollup a pull request's poller last read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayPrChecks {
    /// Checks still running.
    pub pending: u32,
    /// Checks that passed.
    pub passed: u32,
    /// Checks that failed.
    pub failed: u32,
}

/// The newest transition on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayPrTransition {
    /// What changed — May's own transition kind.
    pub kind: String,
    /// Who caused it.
    pub actor: String,
    /// When (RFC 3339).
    pub time: String,
}

/// The owner's call on a reviewable pull request — merge or close.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayPrDecision {
    /// Merge it.
    Merge,
    /// Close it unmerged.
    Close,
}

/// The review handle a `Repositories` reply offers on a row the owner
/// may act on.
///
/// The identity is opaque and bound to the exact row at read, and the
/// head is the verified commit the decision applies to. `head` absent
/// is close-only: a merge never names a branch, never a client-supplied
/// sha.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayPrReview {
    /// Opaque identity the action echoes back.
    pub identity: String,
    /// The head sha the row was read under, when mergeable.
    pub head: Option<String>,
}

/// What the session's daemon reported for a submitted decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayPrOutcome {
    /// May took the operation; its terminal state is still pending —
    /// the next repositories read carries the truth.
    Submitted,
    /// It merged.
    Merged,
    /// It closed.
    Closed,
}

/// A pull request the session touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayPr {
    /// The PR number.
    pub number: i64,
    /// The repository key it lives under.
    pub repo: String,
    /// Its title.
    pub title: String,
    /// Its state (`open`, `merged`, `closed`, …) as May names it.
    pub state: String,
    /// The backend hosting it (`github`, …).
    pub backend: String,
    /// The check rollup, when the poller has read one.
    pub checks: Option<MayPrChecks>,
    /// The newest transition, when the ledger has one.
    pub transition: Option<MayPrTransition>,
    /// The review handle — present only when the owner may merge or
    /// close this exact row.
    pub review: Option<MayPrReview>,
}

/// A repository clone in the session's registry.
///
/// Its `source` is the remote with credentials stripped — userinfo,
/// query and fragment are never carried; a source that cannot be
/// represented safely is withheld rather than exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayClone {
    /// Where the clone came from, sanitized.
    pub source: String,
    /// Where it sits on the session's machine.
    pub path: String,
    /// Whether it is local to the machine rather than remote-tracked.
    pub local: bool,
}

/// One member of a swarm board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MaySwarmMember {
    /// The member's display name.
    pub name: String,
    /// Its board address.
    pub address: String,
    /// `running` or `idle`.
    pub activity: String,
    /// The roots it works under.
    pub roots: Vec<String>,
}

/// One recent board message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MaySwarmMessage {
    /// Its sequence on the board.
    pub seq: u64,
    /// Who sent it.
    pub sender: String,
    /// The message kind (`post`, `lifecycle`, `pr`).
    pub kind: String,
    /// Its text.
    pub body: String,
    /// When it was posted (RFC 3339).
    pub time: String,
}

/// The swarm board the session is a member of, with its recent
/// messages — a session belongs to one board, so the list is short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayBoard {
    /// The board's key — its worktree group.
    pub name: String,
    /// The board epoch the read was answered under.
    pub epoch: u64,
    /// The highest message sequence on it.
    pub max_seq: u64,
    /// The board's members on this machine.
    pub members: Vec<MaySwarmMember>,
    /// Recent messages, newest last.
    pub messages: Vec<MaySwarmMessage>,
}

/// Which part of a session's work surface changed — the payload of
/// [`crate::harness::HarnessEvent::MayWorkChanged`]. `All` is the
/// reconnect sweep: any panel may be stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayWorkSection {
    /// Jobs, subagent runs or pipelines moved.
    Background,
    /// The task list changed.
    Tasks,
    /// Issues, pull requests or clones changed.
    Repositories,
    /// The session's swarm board changed.
    Swarm,
    /// The session's pending-message queue changed.
    Queue,
    /// The session's stored conversation gained entries.
    History,
    /// The profiles surface — rows, folders or the session's placement.
    Profiles,
    /// The session's resident bots — list, panels or inbox moved.
    Bots,
    /// Anything may have changed — the stream reconnected.
    All,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_survive_ids_past_javascripts_reach() {
        // Run ids and launch ids are u64 upstream; carried as decimal
        // text they survive the browser's f64 without rounding.
        let run = MayRunTarget {
            run_id: "9007199254740993".to_owned(), // 2^53 + 1
            identity: "ab".repeat(32),
        };
        let json = serde_json::to_string(&run).expect("serializes");
        assert_eq!(
            serde_json::from_str::<MayRunTarget>(&json).expect("round-trips"),
            run
        );
        let stage = MayOutputTarget::Stage {
            pid: 42,
            launch_id: "18446744073709551615".to_owned(), // u64::MAX
            step: 1,
            instance: "open-1".to_owned(),
        };
        let json = serde_json::to_string(&stage).expect("serializes");
        assert_eq!(
            json,
            r#"{"kind":"stage","pid":42,"launch_id":"18446744073709551615","step":1,"instance":"open-1"}"#
        );
        assert_eq!(
            serde_json::from_str::<MayOutputTarget>(&json).expect("round-trips"),
            stage
        );
    }

    #[test]
    fn unknown_target_fields_and_kinds_are_refused() {
        assert!(
            serde_json::from_str::<MayOutputTarget>(
                r#"{"kind":"job","target":{"pid":1,"identity":"x","extra":1}}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<MayOutputTarget>(r#"{"kind":"pipe","pid":1}"#).is_err());
        assert!(serde_json::from_str::<MayJobTarget>(r#"{"pid":1,"identity":"x","n":2}"#).is_err());
    }

    #[test]
    fn statuses_tag_by_state_like_mays() {
        let json = serde_json::to_string(&MayJobStatus::Killed {
            cause: "timeout".to_owned(),
        })
        .expect("serializes");
        assert_eq!(json, r#"{"state":"killed","cause":"timeout"}"#);
        let exited =
            serde_json::to_string(&MayStageStatus::Exited { exit_code: 0 }).expect("serializes");
        assert_eq!(exited, r#"{"state":"exited","exit_code":0}"#);
        assert_eq!(
            serde_json::from_str::<MayStageStatus>(&exited).expect("round-trips"),
            MayStageStatus::Exited { exit_code: 0 }
        );
    }
}
