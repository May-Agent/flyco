//! The May side-channel: typed actions a user can take on a May session
//! outside the conversation.
//!
//! May's own daemon exposes a small REST vocabulary — a side question
//! (`/btw`), the remaining-work report (`/progress`), the catch-up card
//! (`/recap`), the provider usage report (`/usage`), a context dump and a
//! compaction — and flyco carries it as typed wire frames end to end:
//! browser → [`crate::wire::ControlToDaemon::MayAction`] →
//! [`crate::wire::DaemonToControl::MayReply`]. Nothing here enters the
//! session's history, its next turn or its event stream: the reply is
//! addressed to the one HTTP request that asked, exactly like
//! [`crate::workdir::WorkdirReply`].

use serde::{Deserialize, Serialize};

pub mod access;
pub mod automation;
pub mod bots;
pub mod browser;
pub mod connections;
pub mod diagnostics;
pub mod library;
pub mod peers;
pub mod profiles;
pub mod questions;
pub mod rules;
pub mod settings;
pub mod ssh;
pub mod turns;
pub mod work;

pub use automation::{
    MayRunStatus, MaySchedule, MayScheduleChange, MayScheduleDraft, MayScheduleTrigger, MayScript,
    MayWebhook, MayWebhookSignature,
};
pub use bots::{
    MayBot, MayBotApprovalStatus, MayBotChange, MayBotDelegateStatus, MayBotDraft, MayBotEntry,
    MayBotGate, MayBotSelection, MayBotSheet, MayBotState, MayBotTab,
};
pub use browser::{
    BROWSER_INPUT_EVENTS_MAX, BROWSER_JPEG_BYTES_MAX, BrowserAction, BrowserCommand, BrowserPhase,
    BrowserReport, BrowserRequest,
};
pub use connections::{
    MayAcpAgent, MayAcpChoice, MayAcpChoiceKind, MayAcpDraft, MayDetectedAgent, MayMcpServer,
    MayMcpStatus,
};
pub use peers::{MayNativeDirectory, MayNativePeer, MayPeer, MayPeerMode};
pub use profiles::{
    MayFolder, MayProfileChange, MayProfileEnvironment, MayProfileRow, MayProfileSession,
    MayProfileView, MaySkill, MayWorkspaceRequest, MayWorkspaceView,
};
pub use questions::{MayAnswer, MayQuestion, MayQuestionSet, MaySecretRequest, MaySecretScope};
pub use rules::{MayRules, MayRulesApproval, MayRulesSource, MayRulesState};
pub use settings::MaySettings;
pub use ssh::{MaySshChange, MaySshPlatform, MaySshServer, MaySshSheet};
pub use turns::{
    MayAttachmentInput, MayDelivery, MayHistoryEntry, MayQueueState, MayQueuedEntry,
    MayRestoredAttachment,
};
pub use work::{
    MayBackground, MayBoard, MayClone, MayIssue, MayJob, MayJobStatus, MayJobTarget,
    MayOutputTarget, MayPipeline, MayPipelineStage, MayPr, MayPrChecks, MayPrDecision,
    MayPrOutcome, MayPrReview, MayPrTransition, MayRunTarget, MayStageStatus, MaySubagent,
    MaySwarmMember, MaySwarmMessage, MayWorkSection,
};

use crate::harness::{ContextUsage, ModelChoice, ModelChoiceError, ModelOption};
use crate::money::Usd;

/// Why a companion selector — a Fusion sidekick or a Truman model —
/// failed the bound account's catalog.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MayCompanionError {
    /// The selector is not `flyco::<id>` for a catalog `id`.
    #[error("`{model}` is not a model this session may run")]
    Model {
        /// The selector as received.
        model: String,
    },
    /// The effort is not a level the model takes.
    #[error("`{effort}` is not an effort level `{model}` takes")]
    Effort {
        /// The catalog `id` the effort was paired with.
        model: String,
        /// The level as received.
        effort: String,
    },
}

/// Whether a `flyco::<id>` companion selector — and an optional effort —
/// is in `catalog`, the bound account's authorized list.
///
/// One rule for the control plane's action check, the daemon's action
/// check and its checkpoint-restore check: a companion that fails
/// anywhere fails everywhere, named the same way.
///
/// # Errors
///
/// [`MayCompanionError::Model`] when the selector names no catalog
/// model — wrong prefix or wrong id; [`MayCompanionError::Effort`] when
/// the model exists but does not take the effort.
///
/// # Panics
///
/// Never — a `ModelChoice::validate` pass guarantees the id is in the
/// catalog.
pub fn check_may_companion<'a>(
    catalog: &'a [ModelOption],
    selector: &str,
    effort: Option<&str>,
) -> Result<&'a ModelOption, MayCompanionError> {
    // Companions must be flyco-qualified — a bare model id is foreign.
    let id = selector
        .strip_prefix("flyco::")
        .ok_or_else(|| MayCompanionError::Model {
            model: selector.to_owned(),
        })?;
    let choice = ModelChoice {
        model: id.to_owned(),
        effort: effort.map(str::to_owned),
    };
    choice.validate(catalog).map_err(|error| match error {
        ModelChoiceError::UnknownModel { .. } => MayCompanionError::Model {
            model: selector.to_owned(),
        },
        ModelChoiceError::UnknownEffort { model, effort } => {
            MayCompanionError::Effort { model, effort }
        }
    })?;
    Ok(catalog
        .iter()
        .find(|option| option.id == choice.model)
        .expect("a validated model is in the catalog"))
}

/// The largest `MayReply` body the relay carries — the 1 MiB frame,
/// minus a generous margin for the frame's envelope.
///
/// Both ends of the wire enforce it: the daemon refuses to send a reply
/// past it, and the room replaces one that slips past anyway with a
/// refusal that always fits.
pub const MAY_REPLY_BYTES_MAX: usize = 1024 * 1024 - 4096;

/// The largest a stored attachment upload may be — the May command
/// frame's own wire ceiling, shared by the daemon's upload path and the
/// CLI's local transcript read.
pub const MAY_UPLOAD_BYTES_MAX: usize = 1024 * 1024;

/// One action a user runs on a May session, outside the conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayAction {
    /// A side question answered with the session's context, outside the
    /// chat: the model's take on the work so far without the question
    /// entering the transcript.
    Btw {
        /// The question, in the session's language.
        question: String,
    },
    /// What remains to be done, grouped by what blocks it.
    Progress,
    /// The catch-up card — where the work stands and the agreed next step.
    /// The request only *starts* generation; the card itself arrives on
    /// the session's event stream when it is ready.
    Recap,
    /// The session's provider usage: API and wall times, per-model tokens
    /// and cost, prompt-cache misses.
    Usage,
    /// The context window's spend — model, totals, compaction threshold
    /// and categories — the answer `/context` shows.
    Context,
    /// Writes the assembled context to a file on the session's machine
    /// and carries its text back for the one who asked.
    ContextDump,
    /// Compacts the conversation, optionally steering what the summary
    /// should keep in focus.
    Compact {
        /// What the summary should keep in focus.
        focus: Option<String>,
    },
    /// The session's current modes — plan state, execution mode, Truman,
    /// memory and unattended approvals.
    Modes,
    /// Puts the planning workflow in another state.
    SetPlan {
        /// The state it moves to.
        plan: MayPlan,
    },
    /// Puts the execution mode in another state — including the Fusion
    /// pair's sidekick model.
    SetExecution {
        /// The mode it moves to.
        execution: MayExecution,
    },
    /// Enables or updates the Truman simulator; `None` turns it off.
    SetTruman {
        /// The Truman configuration, `None` to disable.
        truman: Option<MayTruman>,
    },
    /// Turns memory off for the rest of the session. One-way: May
    /// refuses to re-enable it, matching its own `/memory off`.
    DisableMemory,
    /// Turns unattended approvals (`yolo`) on or off.
    SetYolo {
        /// Whether they run.
        enabled: bool,
    },
    /// The session's live background work — terminal jobs, subagent runs
    /// in flight, and running or retained pipelines.
    Background,
    /// Reads a job's or a retained pipeline stage's output since
    /// `cursor`. The target must be one a `background` reply minted —
    /// it is bound to the row, the session and the open that listed it.
    ReadOutput {
        /// The job or stage to read.
        target: MayOutputTarget,
        /// The cursor the previous read returned; `0` reads from the
        /// start.
        cursor: u64,
    },
    /// Stops one background job. The target must be one a `background`
    /// reply minted — a pid alone could name a different process after
    /// reuse.
    KillJob {
        /// The job as it was listed.
        target: MayJobTarget,
    },
    /// Cancels one subagent run. The target must be one a `background`
    /// reply minted.
    CancelSubagent {
        /// The run as it was listed.
        target: MayRunTarget,
    },
    /// The session's task list — its raw content plus the revision a
    /// [`MayAction::SaveTasks`] must name to overwrite it.
    Tasks,
    /// Overwrites the session's task list. `revision` must be the one a
    /// `tasks` reply last returned — a stale one is refused rather than
    /// clobbering a concurrent edit.
    SaveTasks {
        /// The revision the client based its edit on.
        revision: String,
        /// The new task list, verbatim — never trimmed or normalized.
        content: String,
    },
    /// The session's repositories: linked issues, its pull requests and
    /// its clones.
    Repositories,
    /// The swarm board the session is a member of — members and recent
    /// messages. An empty `boards` answer means no board claims this
    /// session.
    Swarm,
    /// The session's outstanding question sets — blocking waits and open
    /// requests alike.
    Questions,
    /// Answers one question set. `request` must be the identity a
    /// `questions` reply minted — a stale, foreign or guessed one is
    /// refused, and a client can never name a native interaction id.
    ///
    /// The command bypasses the persisted queue: answers may carry a
    /// secret, so the payload lives only in the room's volatile
    /// per-activation map until the addressed daemon claims it.
    AnswerQuestions {
        /// The request as it was listed.
        request: String,
        /// One answer per question, in the set's own order.
        answers: Vec<MayAnswer>,
    },
    /// The profiles surface — `profile` selects the one the view
    /// describes; `None` describes the session's own. Selecting never
    /// switches the live session's profile.
    Profiles {
        /// The profile to view — `None` is the session's own.
        profile: Option<String>,
    },
    /// An explicitly opened private workspace tool.
    Workspace {
        /// The read or revision-bound edit.
        request: MayWorkspaceRequest,
    },
    /// One write against the profiles surface — `profile` names the
    /// view it applies to, `revision` the view it was read under. Both
    /// come from a `Profiles` reply; a stale or foreign one is refused.
    ///
    /// Private like `Btw`: a typed name or title is content, so the
    /// payload rides the volatile per-activation map, never the
    /// persisted command stream.
    EditProfiles {
        /// The profile the change names.
        profile: String,
        /// The view revision it was made under.
        revision: String,
        /// The write itself.
        change: Box<MayProfileChange>,
    },
    /// Read the session's pending-message queue — what `steer` would
    /// interrupt and what `queue` would wait behind.
    Queue,
    /// Send one user message — `start` runs it now, `steer` interrupts
    /// the running turn, `queue` runs it after. Private like `Btw`: an
    /// upload's bytes never land in the persisted command stream.
    SendTurn {
        /// How the message delivers.
        mode: MayDelivery,
        /// The message text — may be empty when attachments carry it.
        content: String,
        /// The message's attachments — uploaded bytes or workspace
        /// mentions.
        attachments: Vec<MayAttachmentInput>,
    },
    /// Remove one pending queue entry — the opaque target a `Queue`
    /// reply minted.
    RemoveQueued {
        /// The entry's opaque identity.
        target: String,
    },
    /// Read the session's stored conversation — the newest entries, or
    /// the page older than `before`.
    History {
        /// The oldest entry id already shown — pages walk back from it.
        before: Option<String>,
    },
    /// Archive the session away or reopen it — May's own flag on the
    /// session, never flyco's machine archive. `revision` is the
    /// History view's identity the user confirmed against: a view the
    /// daemon sees newer refuses.
    SetArchived {
        /// `true` archives, `false` reopens.
        archived: bool,
        /// The opaque History view revision the read carried.
        revision: String,
    },
    /// Rewind the session to before one user prompt — the entry, the
    /// turns that followed it and the queued messages all go. `revision`
    /// is the History view's identity the user confirmed against.
    Rewind {
        /// The history entry's id — the user prompt the rewind takes.
        entry_id: String,
        /// The opaque History view revision the read carried.
        revision: String,
    },
    /// Merge or close one reviewable pull request — `identity` is the
    /// opaque handle a `Repositories` reply minted on the row, never a
    /// forge id, repo or ref the client could name. The session's own
    /// daemon re-verifies the row before it acts; the pinned image
    /// owns the policy. Private: the payload rides the volatile map.
    ReviewPr {
        /// The review handle the listing carried.
        identity: String,
        /// The owner's decision.
        decision: MayPrDecision,
    },
}

impl MayAction {
    /// Actions whose payload is content the user typed — they ride the
    /// room's volatile private map, never the persisted command queue.
    #[must_use]
    pub const fn is_private(&self) -> bool {
        matches!(
            self,
            Self::Btw { .. }
                | Self::AnswerQuestions { .. }
                | Self::SendTurn { .. }
                | Self::EditProfiles { .. }
                | Self::Workspace { .. }
                | Self::ReviewPr { .. }
        )
    }
}

/// The answer to a [`MayAction`].
///
/// One flat enum like [`crate::workdir::WorkdirReply`]: a refusal is a
/// `kind` of its own rather than a transport error, so the control plane
/// can carry it to the waiting request without inventing a status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MayReply {
    /// The side question's answer.
    Btw {
        /// The answer.
        answer: String,
    },
    /// The remaining-work report.
    Progress {
        /// Items finished.
        done: u32,
        /// Items in all — `done` counts inside this.
        total: u32,
        /// Finished work waiting only to land.
        waiting_to_land: Vec<String>,
        /// Work blocked on something other than the user.
        waiting_on_other: Vec<String>,
        /// Work nobody has started.
        not_started: Vec<String>,
        /// Work blocked on an answer or action from the user.
        waiting_on_user: Vec<String>,
    },
    /// Whether a recap generation was started; the card follows on the
    /// session's event stream.
    Recap {
        /// `false` when the session has nothing to recap yet.
        started: bool,
    },
    /// The provider usage report.
    Usage {
        /// The report.
        report: MayUsage,
    },
    /// The context window's spend — the same [`ContextUsage`] a harness
    /// reports when asked for its breakdown.
    Context {
        /// The breakdown.
        usage: ContextUsage,
    },
    /// The context dump was written.
    ContextDump {
        /// Where it was written, on the session's machine.
        path: String,
        /// Messages it holds.
        message_count: u64,
        /// The dump itself — a browser cannot read a machine path, so the
        /// text travels with the answer, bounded by the relay's frame.
        text: String,
    },
    /// The compaction's outcome.
    Compact {
        /// Whether anything was compacted.
        compacted: bool,
        /// Messages folded into the summary.
        messages_compacted: u64,
        /// Messages kept verbatim.
        messages_remaining: u64,
        /// The summary, when one was produced.
        summary: Option<String>,
    },
    /// The session's current modes — the answer to [`MayAction::Modes`]
    /// and the readback every mode action returns: what is actually in
    /// effect, never what was asked for.
    Modes {
        /// The modes in effect.
        state: MayModes,
    },
    /// The session's live background work — the answer to
    /// [`MayAction::Background`].
    Background {
        /// Jobs, subagents and pipelines as they stand.
        work: Box<MayBackground>,
    },
    /// One read's worth of job or stage output — the answer to
    /// [`MayAction::ReadOutput`]. `target` echoes the target read, so a
    /// reply cannot be mistaken for another row's.
    Output {
        /// What was read, exactly as asked.
        target: MayOutputTarget,
        /// The cursor the next read continues from.
        cursor: u64,
        /// The bytes since the previous cursor, base64 — output need not
        /// be UTF-8.
        bytes: String,
        /// The job's state at the read.
        status: MayJobStatus,
        /// The stage's lifecycle state, when a stage was read.
        stage_status: Option<MayStageStatus>,
        /// Total bytes buffered for the read stream, when a stage was
        /// read.
        total_bytes: Option<u64>,
    },
    /// The job was stopped or the run was cancelled — the answer to
    /// [`MayAction::KillJob`] and [`MayAction::CancelSubagent`].
    Stopped,
    /// The session's task list — the answer to [`MayAction::Tasks`] and
    /// the echo a [`MayAction::SaveTasks`] verified.
    Tasks {
        /// The revision a save must name — changes on every write.
        revision: String,
        /// The task list, verbatim.
        content: String,
        /// The plan state in effect — the field a save's PUT also
        /// carries, so it is never clobbered by a stale read.
        plan: MayPlan,
    },
    /// The session's repositories — the answer to
    /// [`MayAction::Repositories`].
    Repositories {
        /// Issues the tasks link.
        issues: Vec<MayIssue>,
        /// Pull requests the session touched.
        prs: Vec<MayPr>,
        /// Clones in the session's registry.
        clones: Vec<MayClone>,
    },
    /// A pull request decision landed — the answer to
    /// [`MayAction::ReviewPr`]. It echoes the handle and the call it
    /// answered; `Submitted` means May took the work and the terminal
    /// state arrives on the next repositories read, `Merged`/`Closed`
    /// the verified terminal row.
    PrReviewed {
        /// The review handle the action named.
        identity: String,
        /// The decision answered.
        decision: MayPrDecision,
        /// What May reported.
        outcome: MayPrOutcome,
    },
    /// The session's swarm board — the answer to [`MayAction::Swarm`].
    /// Empty when no board claims this session.
    Swarm {
        /// Boards the session is a member of.
        boards: Vec<MayBoard>,
    },
    /// The session's outstanding question sets — the answer to
    /// [`MayAction::Questions`]. Blocking waits list first.
    Questions {
        /// Requests outstanding.
        requests: Vec<MayQuestionSet>,
    },
    /// The session's pending-message queue — immediate first, then
    /// queued oldest-first.
    Queue {
        /// The entries.
        entries: Vec<MayQueuedEntry>,
    },
    /// One page of the session's stored conversation — the entries in
    /// transcript order, `before` the page's oldest entry id when more
    /// remain. Also the answer to [`MayAction::SetArchived`] — the view
    /// the flag change left behind.
    History {
        /// The entries.
        entries: Vec<MayHistoryEntry>,
        /// The cursor for the next older page — `None` at the start.
        before: Option<String>,
        /// Whether the session sits archived.
        archived: bool,
        /// The view's opaque identity — bound to this open and the
        /// state the page was read under; `SetArchived` and rewind must
        /// echo it back so a stale panel can never write over a newer
        /// one.
        revision: String,
    },
    /// The profiles surface — one whole view, revisioned as it was
    /// read.
    Profiles {
        /// The view itself.
        view: MayProfileView,
    },
    /// A private workspace read or verified write.
    Workspace {
        /// The requested scope only.
        view: MayWorkspaceView,
    },
    /// The submitted connection needs an explicit choice before retrying.
    AcpChoice {
        /// Only the choice type and ids, never an upstream error.
        choice: MayAcpChoice,
    },
    /// The answers were delivered — the answer to
    /// [`MayAction::AnswerQuestions`]. Carries nothing: the daemon's
    /// own reply is never returned through.
    Answered,
    /// The rewind landed — the answer to [`MayAction::Rewind`]. Carries
    /// the attachments the removed prompt held, as opaque handles the
    /// next `SendTurn` may reuse.
    Rewound {
        /// The entry the rewind took.
        entry_id: String,
        /// The recovered attachments' handles.
        attachments: Vec<MayRestoredAttachment>,
    },
    /// The daemon would not run the action — paused session, unsupported
    /// harness, upstream refusal. `message` is the sanitized sentence a
    /// user can read, never a raw upstream error.
    Refused {
        /// Why it was refused.
        message: String,
    },
}

/// A session's planning workflow — orthogonal to its execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayPlan {
    /// Planning is off; the session behaves normally.
    #[default]
    Disabled,
    /// A plan is being drafted.
    Draft,
    /// The plan was approved; execution may proceed.
    Approved,
}

/// A session's execution mode — May's own `ExecutionMode`, serialized the
/// same way (`{"mode": "fusion", "sidekickModel": "…"}`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MayExecution {
    /// Default direct execution.
    #[default]
    Standard,
    /// Prompt-driven subagent delegation.
    Orchestrator,
    /// Frontier lead paired with a persistent companion sidekick.
    Fusion {
        /// The sidekick's model, `flyco::<id>` qualified.
        ///
        /// May's wire name is `sidekickModel` — spelled out because
        /// `rename_all_fields` is the one serde rename utoipa does not
        /// always pick up, and the schema must say what the wire says.
        #[serde(rename = "sidekickModel")]
        sidekick_model: String,
    },
}

/// The Truman simulator's configuration — `model` is `flyco::<id>`
/// qualified; `effort` follows May's own rungs when absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayTruman {
    /// The world-premise prompt.
    pub prompt: String,
    /// Model driving the simulator, `flyco::<id>` qualified.
    pub model: String,
    /// Session-specific reasoning effort of the simulator, `None` for
    /// May's default.
    pub effort: Option<String>,
}

/// The modes a May session runs under — the readback every
/// `runtime.changed` carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayModes {
    /// The planning workflow's state.
    pub plan: MayPlan,
    /// The execution mode in effect.
    pub execution: MayExecution,
    /// The Truman simulator's configuration, when active.
    pub truman: Option<MayTruman>,
    /// Whether memory is off for the rest of the session.
    pub memory_off: bool,
    /// Whether unattended approvals run.
    pub yolo: bool,
    /// The Fusion member running a turn (`lead`/`sidekick`), when one is.
    pub fusion_active_agent: Option<String>,
}

/// A session's aggregated provider usage — the answer of May's
/// `/api/sessions/{id}/usage`, re-typed so costs are exact integer
/// microdollars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayUsage {
    /// Session the report covers.
    pub session_id: String,
    /// Sum of provider request wall times, milliseconds.
    pub api_ms: u64,
    /// Session age, milliseconds since it was created.
    pub wall_ms: u64,
    /// Where the wall clock went; the parts sum to `wall_ms`.
    pub split: MayWallSplit,
    /// Total known cost — `None` when no model's pricing is known.
    pub total_cost: Option<Usd>,
    /// Per-model breakdown, most input first.
    pub models: Vec<MayModelUsage>,
    /// Per-role breakdown — `lead`/`sidekick` — on a Fusion session;
    /// empty otherwise.
    #[serde(default)]
    pub roles: Vec<MayRoleUsage>,
    /// Cache misses by cause, most missed tokens first.
    pub cache_miss_causes: Vec<MayMissCause>,
    /// The newest cache misses, newest first.
    pub recent_cache_misses: Vec<MayCacheMiss>,
}

/// Provider usage attributed to one role inside a Fusion session —
/// `lead` or `sidekick`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayRoleUsage {
    /// The role label.
    pub role: String,
    /// Requests the role made, keep-warm refreshes included.
    pub requests: u64,
    /// Input tokens, cached ones included.
    pub prompt_tokens: u64,
    /// Completion tokens.
    pub completion_tokens: u64,
    /// Input tokens served from the provider cache.
    pub cache_read_tokens: u64,
    /// Tokens written to the provider cache.
    pub cache_write_tokens: u64,
    /// Provider wall time across the role's requests, milliseconds.
    pub api_ms: u64,
    /// Cost when the role's models' pricing is known.
    pub cost: Option<Usd>,
    /// How many requests refreshed the prompt cache via keep-warm.
    pub keep_warm_requests: u64,
    /// Per-model breakdown within this role, most input first.
    pub models: Vec<MayModelUsage>,
}

/// Where a session's wall clock went, in milliseconds. The four parts sum
/// to the wall clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayWallSplit {
    /// A provider request was in flight.
    pub api_ms: u64,
    /// A tool call was running with no request in flight and no wait on
    /// the user.
    pub tools_ms: u64,
    /// The session waited on the user and no request was in flight.
    pub user_wait_ms: u64,
    /// None of the above.
    pub idle_ms: u64,
}

/// One model's aggregated usage inside a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayModelUsage {
    /// Model id as the provider reported it.
    pub model: String,
    /// Requests made to the model.
    pub requests: u64,
    /// Input tokens, cached ones included.
    pub prompt_tokens: u64,
    /// Completion tokens.
    pub completion_tokens: u64,
    /// Input tokens served from the provider cache.
    pub cache_read_tokens: u64,
    /// Tokens written to the provider cache.
    pub cache_write_tokens: u64,
    /// Provider wall time across the requests, milliseconds.
    pub api_ms: u64,
    /// Requests that read less from the prompt cache than the model's
    /// previous request had cached.
    pub cache_misses: u64,
    /// Cached tokens those requests did not read.
    pub cache_miss_tokens: u64,
    /// Cost when the model's pricing is known.
    pub cost: Option<Usd>,
    /// Requests that only refreshed the prompt cache while a background
    /// command ran; their cost is part of the row's totals.
    pub keep_warm_requests: u64,
}

/// The cache misses of one cause inside a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayMissCause {
    /// Why those requests missed.
    pub cause: MayCacheMissCause,
    /// How many requests missed for it.
    pub misses: u64,
    /// Cached tokens they did not read.
    pub missed_tokens: u64,
}

/// One recorded cache miss.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayCacheMiss {
    /// When the request's usage arrived (ISO 8601).
    pub timestamp: String,
    /// Model the request targeted.
    pub model: String,
    /// Why it missed.
    pub cause: MayCacheMissCause,
    /// Cached tokens it did not read.
    pub missed_tokens: u64,
    /// Time since the previous request on its route, milliseconds.
    pub gap_ms: u64,
    /// Kind of the first prefix block it changed — `tools` or a message
    /// role.
    pub diverged_kind: Option<String>,
    /// Message index of that block.
    pub diverged_index: Option<u64>,
}

/// Why a request read less from the prompt cache than its route had
/// cached — May's own cause vocabulary, snake-cased on its API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayCacheMissCause {
    /// The tool definitions changed, so nothing after them matched.
    ToolsChanged,
    /// A compaction replaced the conversation.
    Compaction,
    /// The gap since the previous request outlasted the cache lifetime.
    Expired,
    /// A new agent sent a different prefix.
    AgentRebuilt,
    /// The prefix changed with no compaction or rebuild behind it.
    PrefixChanged,
    /// The prefix was unchanged; the session had used another model
    /// since.
    ModelSwitched,
    /// The prefix was unchanged and still within its lifetime, yet the
    /// provider did not serve it.
    ProviderDropped,
}

impl MayReply {
    /// Wraps a refusal — every failure path builds one.
    #[must_use]
    pub fn refused(message: impl Into<String>) -> Self {
        Self::Refused {
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_round_trips_snake_tagged() {
        let action = MayAction::Btw {
            question: "¿qué falta?".to_owned(),
        };
        let json = serde_json::to_string(&action).expect("the action serializes");
        assert_eq!(json, r#"{"action":"btw","question":"¿qué falta?"}"#);
        assert_eq!(
            serde_json::from_str::<MayAction>(&json).expect("it parses back"),
            action
        );
    }

    #[test]
    fn unknown_action_fields_are_refused() {
        let err = serde_json::from_str::<MayAction>(r#"{"action":"btw","question":"q","extra":1}"#);
        assert!(err.is_err());
    }

    #[test]
    fn a_reply_round_trips() {
        let reply = MayReply::Usage {
            report: MayUsage {
                session_id: "s1".to_owned(),
                roles: vec![MayRoleUsage {
                    role: "lead".to_owned(),
                    requests: 2,
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    cache_read_tokens: 4,
                    cache_write_tokens: 3,
                    api_ms: 1_000,
                    cost: Some(Usd::from_micros(10)),
                    keep_warm_requests: 0,
                    models: vec![MayModelUsage {
                        model: "m".to_owned(),
                        requests: 2,
                        prompt_tokens: 10,
                        completion_tokens: 5,
                        cache_read_tokens: 4,
                        cache_write_tokens: 3,
                        api_ms: 1_000,
                        cache_misses: 0,
                        cache_miss_tokens: 0,
                        cost: Some(Usd::from_micros(10)),
                        keep_warm_requests: 0,
                    }],
                }],
                api_ms: 1_000,
                wall_ms: 5_000,
                split: MayWallSplit {
                    api_ms: 1_000,
                    tools_ms: 500,
                    user_wait_ms: 3_000,
                    idle_ms: 500,
                },
                total_cost: Some(Usd::from_micros(1_234_567)),
                models: vec![MayModelUsage {
                    model: "m".to_owned(),
                    requests: 3,
                    prompt_tokens: 10_000,
                    completion_tokens: 500,
                    cache_read_tokens: 8_000,
                    cache_write_tokens: 4_000,
                    api_ms: 900,
                    cache_misses: 1,
                    cache_miss_tokens: 2_000,
                    cost: Some(Usd::from_micros(42_000)),
                    keep_warm_requests: 1,
                }],
                cache_miss_causes: vec![MayMissCause {
                    cause: MayCacheMissCause::Expired,
                    misses: 1,
                    missed_tokens: 2_000,
                }],
                recent_cache_misses: vec![MayCacheMiss {
                    timestamp: "2026-01-01T00:00:00Z".to_owned(),
                    model: "m".to_owned(),
                    cause: MayCacheMissCause::Expired,
                    missed_tokens: 2_000,
                    gap_ms: 400_000,
                    diverged_kind: None,
                    diverged_index: None,
                }],
            },
        };
        let json = serde_json::to_string(&reply).expect("the reply serializes");
        assert_eq!(
            serde_json::from_str::<MayReply>(&json).expect("it parses back"),
            reply
        );
        assert!(json.contains(r#""kind":"usage""#));
    }

    #[test]
    fn a_refusal_is_a_reply_not_an_error() {
        let reply = MayReply::refused("the session is paused");
        assert_eq!(
            serde_json::to_string(&reply).expect("the reply serializes"),
            r#"{"kind":"refused","message":"the session is paused"}"#
        );
    }

    #[test]
    fn fusion_names_its_sidekick_camel_case_like_the_wire() {
        // The execution payload is camelCase on the wire — sidekickModel —
        // the same name the OpenAPI schema and the GUI post; a snake_case
        // slip here would make three serializations disagree.
        let execution = MayExecution::Fusion {
            sidekick_model: "flyco::gpt-5.6-luna".to_owned(),
        };
        let json = serde_json::to_string(&execution).expect("the mode serializes");
        assert_eq!(
            json,
            r#"{"mode":"fusion","sidekickModel":"flyco::gpt-5.6-luna"}"#
        );
        assert_eq!(
            serde_json::from_str::<MayExecution>(&json).expect("it parses back"),
            execution
        );
        assert!(
            serde_json::from_str::<MayExecution>(
                r#"{"mode":"fusion","sidekick_model":"flyco::gpt-5.6-luna"}"#
            )
            .is_err(),
            "the snake_case shape is not an alias — it is refused"
        );
    }
}
