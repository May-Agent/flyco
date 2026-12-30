//! `session_turn`/`runtime.changed` frames into [`HarnessEvent`]s and
//! interaction answers — the one place May's wire vocabulary is read.
//!
//! The frames are schemaless from the daemon's side: `data` is JSON whose
//! shape depends on `event`. Each event kind parses only what it needs;
//! a frame that does not parse is a protocol failure, not a guessed-at
//! default.

use flyco_core::may::{
    MayExecution, MayModes, MayPlan, MaySecretRequest, MayTruman, MayWorkSection,
};
use flyco_core::{ContextCost, ContextUsage, ContextWindow, HarnessEvent, UsageReport};

use super::MayError;
use super::client::{ContextReport, Event};
use serde_json::Value;

/// `data` of a `session_turn` frame: which session it belongs to, which
/// event `data` carries, and the event's own payload.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnFrame {
    session_id: String,
    event: String,
    #[serde(default)]
    data: serde_json::Value,
}

/// The fields every per-turn payload shares.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnScoped {
    turn_id: String,
}

/// `session_turn`/`text`: one assistant chunk.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextData {
    turn_id: String,
    chunk: String,
}

/// `session_turn`/`tool_start`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolStartData {
    turn_id: String,
    id: String,
    name: String,
    /// The call's arguments, themselves JSON.
    #[serde(default)]
    arguments: Option<String>,
}

/// `session_turn`/`tool_end`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolEndData {
    turn_id: String,
    id: String,
    /// The wire tool result; `kind: "error"` is the failure marker.
    #[serde(default)]
    result: Option<WireResult>,
}

/// As much of `WireToolResult` as the driver needs: the tag alone.
#[derive(Debug, serde::Deserialize)]
struct WireResult {
    kind: String,
}

/// `session_turn`/`error`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorData {
    turn_id: String,
    message: String,
}

/// `session_turn`/`done` — `assistant.stats` carries the turn's token
/// accounting.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoneData {
    turn_id: String,
    assistant: DoneAssistant,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoneAssistant {
    #[serde(default)]
    stats: Option<TurnStats>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TurnStats {
    /// `done` names it `promptTokens`; `session_agent`'s usage objects
    /// carry aither's own `prompt_tokens`.
    #[serde(default, alias = "prompt_tokens")]
    pub(super) prompt_tokens: Option<u64>,
    #[serde(default, alias = "completion_tokens")]
    pub(super) completion_tokens: Option<u64>,
    #[serde(default)]
    pub(super) context_window: Option<u64>,
}

/// A turn's collected accounting → its completion report: input and
/// output tokens, plus the context window when the daemon reported one.
/// The window's usage is the prompt the request actually sent — the
/// latest one, which `session_agent` resends whole each time.
impl From<TurnStats> for UsageReport {
    fn from(stats: TurnStats) -> Self {
        let used = stats
            .prompt_tokens
            .unwrap_or(0)
            .saturating_add(stats.completion_tokens.unwrap_or(0));
        Self {
            input_tokens: stats.prompt_tokens.unwrap_or(0),
            output_tokens: stats.completion_tokens.unwrap_or(0),
            context: stats
                .context_window
                .filter(|window| *window > 0)
                .map(|window| ContextWindow {
                    used_tokens: used,
                    size_tokens: window,
                }),
            estimated_cost: None,
        }
    }
}

/// `session_turn`/`end` — the run's close, carrying its outcome.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndData {
    turn_id: String,
    outcome: String,
}

/// `session_turn`/`paused` — a browser takeover parked the turn.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PausedData {
    turn_id: String,
}

/// `runtime.changed`: the session's blocking interactions.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeChanged {
    /// The session the runtime belongs to.
    pub session_id: String,
    /// The runtime itself.
    pub runtime: RuntimeSnapshot,
}

/// The runtime pieces the driver watches — permission, workspace and
/// ask-user waits, and the modes both clients surface.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    /// The session's coarse state — used to pick `steer` over `start`.
    #[serde(default)]
    pub state: String,
    /// The planning workflow's state.
    #[serde(default)]
    pub plan_state: MayPlan,
    /// The execution mode in effect — required: a runtime that cannot
    /// report it predates modes and must not read as "fully capable"
    /// defaults.
    pub execution_mode: MayExecution,
    /// The Fusion member actively running a turn, when one is.
    #[serde(default)]
    pub fusion_active_agent: Option<String>,
    /// Whether unattended approvals run.
    #[serde(default)]
    pub yolo: bool,
    /// Whether memory is off for the rest of the session.
    #[serde(default)]
    pub memory_off: bool,
    /// The Truman simulator's configuration, when active.
    #[serde(default)]
    pub truman: Option<MayTruman>,
    /// A permission request blocking the session.
    #[serde(default)]
    pub waiting_permission: Option<PermissionWait>,
    /// A workspace-access request blocking the session.
    #[serde(default)]
    pub waiting_workspace: Option<WorkspaceWait>,
    /// An ask-user question set blocking the session.
    #[serde(default)]
    pub waiting_ask_user: Option<AskUserWait>,
    /// Ask-user sets open beside the turn — the session runs on while
    /// they wait for answers.
    #[serde(default)]
    pub open_questions: Vec<AskUserWait>,
    /// The message running next — the queue's head.
    #[serde(default)]
    pub pending_immediate: Option<super::turns::WirePending>,
    /// The messages queued behind it.
    #[serde(default)]
    pub queued_messages: Vec<super::turns::WirePending>,
}

impl RuntimeSnapshot {
    /// The modes this snapshot carries — the state both clients' mode
    /// controls show.
    #[must_use]
    pub fn modes(&self) -> MayModes {
        MayModes {
            plan: self.plan_state,
            execution: self.execution_mode.clone(),
            truman: self.truman.clone(),
            memory_off: self.memory_off,
            yolo: self.yolo,
            fusion_active_agent: self.fusion_active_agent.clone(),
        }
    }
}

/// A permission request `POST /api/interactions/{id}` answers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionWait {
    /// The interaction id — the client's answer names it; a client's
    /// view never does.
    #[serde(skip_serializing)]
    pub id: String,
    /// The script or command the permission covers.
    #[serde(default)]
    pub script: String,
    /// The mode being asked for.
    #[serde(default)]
    pub mode: String,
    /// Why May says it needs the permission, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The agent asking, when May names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The interpreter running the script, when May names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
}

/// A workspace request `POST /api/interactions/{id}` answers.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceWait {
    /// The interaction id.
    pub id: String,
    /// The directory being asked for.
    pub path: String,
    /// Why it is needed.
    pub reason: String,
}

/// An ask-user request `POST /api/interactions/{id}` answers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserWait {
    /// The interaction id.
    pub id: String,
    /// The questions, in the order they must be answered.
    pub questions: Vec<AskUserQuestion>,
}

/// One ask-user question.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestion {
    /// The section the question is grouped under — the answers array keys
    /// on it.
    pub section: String,
    /// The question text.
    pub question: String,
    /// The options the question offers, if any.
    #[serde(default)]
    pub option: Vec<String>,
    /// Whether several options may be chosen.
    #[serde(default)]
    pub multi_select: bool,
    /// Present when the question asks for a secret — its name and scope
    /// only; the value never crosses this boundary.
    #[serde(default)]
    pub secret: Option<MaySecretRequest>,
}

/// `session_warning`: a notice shown to the user, never part of the
/// agent's context.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WarningData {
    message: String,
}

/// `session_compaction` — a compaction running between turns.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionFrame {
    phase: String,
}

/// `session_recap` — the catch-up card a `/recap` action finishes with:
/// `ready` carries the summary, `error` means the generation failed.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecapFrame {
    session_id: String,
    state: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    next_action: Option<String>,
}

/// The canonical May cursor — `epoch.index`. A session snapshot may
/// name `epoch.0` (nothing published yet in that epoch); a streamed
/// frame's index is always positive.
pub fn cursor_parts(id: &str, snapshot: bool) -> Option<(u64, u64)> {
    let (epoch, index) = id.split_once('.')?;
    let index = index.parse::<u64>().ok()?;
    if index == 0 && !snapshot {
        return None;
    }
    Some((epoch.parse::<u64>().ok()?, index))
}

/// What one SSE frame means to the driver.
#[derive(Debug)]
pub enum Frame {
    /// A `session_turn` event mapped to a [`HarnessEvent`].
    Event(HarnessEvent),
    /// A runtime diff — interactions to raise, resolves to drop.
    Runtime(Box<RuntimeChanged>),
    /// A `session_warning`, shown as local output.
    Notice(String),
    /// The daemon told this subscriber its history restarted — a real
    /// rewind carries the frame's `epoch.index` id.
    Reset {
        /// The frame's `epoch.index` id — the cut's commit cursor.
        id: String,
    },
    /// The daemon's resubscribe preface — a `reset` naming this session
    /// with no cursor at all: the frames between the last cursor and
    /// now are gone, the stream itself is sound. Never a rewind.
    ReplayGap,
    /// A session compaction applied — the checkpoint should be
    /// snapshotted.
    Compacted,
    /// `session_turn`/`end` — the daemon's own close of a turn,
    /// whatever else already ended it.
    End {
        /// The turn that closed.
        turn_id: String,
        /// The daemon's outcome word.
        outcome: String,
    },
    /// A work-surface change — deduplicated by the driver against the
    /// stable marker each row carries (`key`/`marker`; a `None` marker
    /// is a removal, a `None` key is never deduplicated).
    Work(WorkEvent),
    /// `session_agent`/`agent` — the usage the main agent's latest
    /// `RequestEnded` reported; May resends the whole footprint each
    /// request, so the last one wins.
    RequestUsage {
        /// The turn the request belonged to.
        turn_id: String,
        /// That request's stats.
        stats: TurnStats,
    },
    /// `session_agent`/`context_window` — the model's window as the
    /// daemon resolved it, so the turn's usage can be shown against it.
    ContextWindow {
        /// The turn the report belongs to.
        turn_id: String,
        /// The window, in tokens.
        tokens: u64,
    },
    /// A kind the driver does not consume (`artifact.*`, heartbeats and
    /// the `session_agent` bodies that are not usage).
    Ignored,
}

/// Which sections of the work surface one frame dirtied.
pub mod sections {
    /// Jobs, subagents or pipelines.
    pub const BACKGROUND: u16 = 1;
    /// The task list.
    pub const TASKS: u16 = 2;
    /// Issues, pull requests or clones.
    pub const REPOSITORIES: u16 = 4;
    /// The swarm board.
    pub const SWARM: u16 = 8;

    /// The pending-message queue bit.
    pub const QUEUE: u16 = 16;

    /// The stored-conversation bit.
    pub const HISTORY: u16 = 32;

    /// The profiles surface bit.
    pub const PROFILES: u16 = 64;

    /// The resident-bots surface bit.
    pub const BOTS: u16 = 128;

    /// Every section — a rewind's whole-timeline invalidation.
    pub const ALL: u16 =
        BACKGROUND | TASKS | REPOSITORIES | SWARM | QUEUE | HISTORY | PROFILES | BOTS;
}

/// One work-surface event: the sections it dirties and, for a row the
/// stream dedupes, the stable key and the marker its change is seen by.
#[derive(Debug)]
pub struct WorkEvent {
    /// Section bits (`sections::*`) this frame turns on.
    pub bits: u16,
    /// The row key — `job:{pid}`, `run:{id}`, `pipeline:{launch}`,
    /// `issue:{number}`, `prs` — when the frame names a deduped row.
    pub key: Option<String>,
    /// The marker the row's change is seen by — `None` is a removal.
    pub marker: Option<String>,
}

/// The section a dirty mask resolves to — one bit is its section,
/// several is `All`.
#[must_use]
pub const fn work_section(bits: u16) -> MayWorkSection {
    match bits {
        sections::BACKGROUND => MayWorkSection::Background,
        sections::TASKS => MayWorkSection::Tasks,
        sections::REPOSITORIES => MayWorkSection::Repositories,
        sections::SWARM => MayWorkSection::Swarm,
        sections::QUEUE => MayWorkSection::Queue,
        sections::HISTORY => MayWorkSection::History,
        sections::PROFILES => MayWorkSection::Profiles,
        sections::BOTS => MayWorkSection::Bots,
        _ => MayWorkSection::All,
    }
}

/// Reads one [`Event`](super::client::Event) into what the driver does
/// with it. `session` is the id this driver owns — a frame for another
/// session is a protocol failure, not silence.
///
/// # Errors
///
/// Returns [`MayError`] when a frame does not parse or names another
/// session.
pub fn translate(session: &str, event: &Event) -> Result<Frame, MayError> {
    match event.kind.as_str() {
        "session_turn" => translate_turn(session, event),
        "runtime.changed" => {
            let changed: RuntimeChanged = parse(&event.data, "runtime.changed")?;
            if changed.session_id != session {
                return Err(MayError::Protocol(
                    "a `runtime.changed` frame named another session".to_owned(),
                ));
            }
            Ok(Frame::Runtime(Box::new(changed)))
        }
        "session_warning" => {
            let warning: WarningData = parse(&event.data, "session_warning")?;
            Ok(Frame::Notice(warning.message))
        }
        "session_compaction" => {
            let frame: CompactionFrame = parse(&event.data, "session_compaction")?;
            match frame.phase.as_str() {
                "applied" => Ok(Frame::Compacted),
                "failed" => Ok(Frame::Event(HarnessEvent::ContextCompactionFailed {
                    error: "the session's own compaction failed".to_owned(),
                })),
                _ => Ok(Frame::Ignored),
            }
        }
        "session_recap" => {
            let frame: RecapFrame = parse(&event.data, "session_recap")?;
            if frame.session_id != session {
                return Err(MayError::Protocol(
                    "a `session_recap` frame named another session".to_owned(),
                ));
            }
            match frame.state.as_str() {
                "ready" => {
                    let summary = frame
                        .summary
                        .filter(|text| !text.trim().is_empty())
                        .ok_or_else(|| {
                            MayError::Protocol(
                                "a `session_recap` frame was ready with no summary".to_owned(),
                            )
                        })?;
                    let card = match frame.next_action.filter(|text| !text.trim().is_empty()) {
                        Some(next) => format!("{summary}\nNext: {next}"),
                        None => summary,
                    };
                    Ok(Frame::Notice(card))
                }
                "error" => Ok(Frame::Notice(
                    "the recap could not be generated; try again in a moment".to_owned(),
                )),
                other => Err(MayError::Protocol(format!(
                    "a `session_recap` frame arrived in an unknown state ({other})"
                ))),
            }
        }
        "session_agent" => translate_agent(session, event),
        "reset" => {
            // A reset names its session — one naming another is a wire
            // fault, never a rewind for us. A cursorless reset is the
            // gap a resubscribe opens with: never a rewind, and never
            // fatal — the driver restores committed history. A real
            // rewind carries the typed `epoch.index` the daemon stamps
            // on the cut it committed; any other id is a wire fault.
            let data: Value = parse(&event.data, "reset")?;
            if data
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                != session
            {
                return Err(MayError::Protocol(
                    "a `reset` frame named another session".to_owned(),
                ));
            }
            if event.id.is_empty() {
                return Ok(Frame::ReplayGap);
            }
            if cursor_parts(&event.id, false).is_none() {
                return Err(MayError::Protocol(
                    "the session's daemon reset its event stream without a cursor".to_owned(),
                ));
            }
            Ok(Frame::Reset {
                id: event.id.clone(),
            })
        }
        "job.upserted" | "job.removed" | "subagent.upserted" | "subagent.removed"
        | "pipeline.upserted" | "pipeline.removed" => translate_work(session, event),
        "issue.upserted" | "issue.removed" | "prs.changed" => {
            translate_repositories(session, event)
        }
        _ => Ok(Frame::Ignored),
    }
}

/// `session_agent`'s outer envelope — session, turn and the tagged
/// body; `at` is the daemon's own clock and nothing reads it here.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentFrame {
    session_id: String,
    turn_id: String,
    body: AgentBody,
}

/// The `session_agent` bodies the turn accounting reads — every other
/// kind (cards, answers, readings, translations) is `Other`, its
/// payload never typed and never logged.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum AgentBody {
    /// An aither `TimedEvent` — only its `RequestEnded` is read, and
    /// only by object lookup, so anything else inside stays opaque.
    Agent {
        #[serde(default)]
        event: serde_json::Value,
    },
    /// The model's context window as the daemon resolved it.
    ContextWindow { tokens: u64 },
    /// Every body that is not usage.
    #[serde(other)]
    Other,
}

/// One `session_agent` frame → the usage signal it carries, or
/// [`Frame::Ignored`].
fn translate_agent(session: &str, event: &Event) -> Result<Frame, MayError> {
    let frame: AgentFrame = parse(&event.data, "session_agent")?;
    if frame.session_id != session {
        return Err(MayError::Protocol(
            "a `session_agent` frame named another session".to_owned(),
        ));
    }
    match frame.body {
        AgentBody::ContextWindow { tokens } => Ok(Frame::ContextWindow {
            turn_id: frame.turn_id,
            tokens,
        }),
        AgentBody::Agent { event } => {
            // The main agent only: a subagent's forwarded report must
            // never write the main turn's numbers.
            if event
                .get("agent")
                .and_then(serde_json::Value::as_array)
                .is_none_or(|agent| !agent.is_empty())
            {
                return Ok(Frame::Ignored);
            }
            // Only `RequestEnded`'s usage — a request that ended without
            // one, and every other agent event, changes nothing.
            let Some(usage) = event
                .get("event")
                .and_then(|event| event.get("RequestEnded"))
                .and_then(|ended| ended.get("usage"))
            else {
                return Ok(Frame::Ignored);
            };
            match serde_json::from_value::<TurnStats>(usage.clone()) {
                Ok(stats) => Ok(Frame::RequestUsage {
                    turn_id: frame.turn_id,
                    stats,
                }),
                Err(_) => Ok(Frame::Ignored),
            }
        }
        AgentBody::Other => Ok(Frame::Ignored),
    }
}

/// One `session_turn` frame → its [`HarnessEvent`].
fn translate_turn(session: &str, event: &Event) -> Result<Frame, MayError> {
    let frame: TurnFrame = parse(&event.data, "session_turn")?;
    if frame.session_id != session {
        return Err(MayError::Protocol(
            "a `session_turn` frame named another session".to_owned(),
        ));
    }
    let data = &frame.data;
    let event = match frame.event.as_str() {
        "start" => {
            let scoped: TurnScoped = parse_value(data, "start")?;
            HarnessEvent::TurnStarted {
                turn_id: scoped.turn_id,
            }
        }
        "text" => {
            let text: TextData = parse_value(data, "text")?;
            HarnessEvent::AssistantDelta {
                turn_id: text.turn_id,
                text: text.chunk,
            }
        }
        "tool_start" => {
            let tool: ToolStartData = parse_value(data, "tool_start")?;
            let input = match &tool.arguments {
                Some(arguments) if !arguments.is_empty() => serde_json::from_str(arguments)
                    .map_err(|_| {
                        MayError::Protocol(
                            "a `tool_start` event's `arguments` were not JSON".to_owned(),
                        )
                    })?,
                _ => serde_json::Value::Null,
            };
            HarnessEvent::ToolStarted {
                turn_id: tool.turn_id,
                call_id: tool.id,
                tool: tool.name,
                input,
            }
        }
        "tool_end" => {
            let tool: ToolEndData = parse_value(data, "tool_end")?;
            let ok = tool
                .result
                .as_ref()
                .is_none_or(|result| result.kind != "error");
            HarnessEvent::ToolCompleted {
                turn_id: tool.turn_id,
                call_id: tool.id,
                ok,
            }
        }
        "done" => {
            let done: DoneData = parse_value(data, "done")?;
            HarnessEvent::TurnCompleted {
                turn_id: done.turn_id,
                usage: done.assistant.stats.unwrap_or_default().into(),
            }
        }
        "error" => {
            let error: ErrorData = parse_value(data, "error")?;
            HarnessEvent::TurnFailed {
                turn_id: error.turn_id,
                error: error.message,
            }
        }
        "paused" => {
            let paused: PausedData = parse_value(data, "paused")?;
            HarnessEvent::TurnFailed {
                turn_id: paused.turn_id,
                error: "the turn was paused".to_owned(),
            }
        }
        // `end` reaches the driver unfiltered — whether the turn
        // already ended elsewhere (or never started) is the driver's
        // call, since only it knows the terminal it already emitted.
        "end" => {
            let end: EndData = parse_value(data, "end")?;
            return Ok(Frame::End {
                turn_id: end.turn_id,
                outcome: end.outcome,
            });
        }
        "todo_update" => {
            // The task list moved — and the issues it links may have.
            return Ok(Frame::Work(WorkEvent {
                bits: sections::TASKS | sections::REPOSITORIES,
                key: None,
                marker: None,
            }));
        }
        _ => return Ok(Frame::Ignored),
    };
    Ok(Frame::Event(event))
}

/// A `*.upserted`/`*removed` frame for jobs, subagents and pipelines —
/// each names its session and carries the row; the dedup marker holds
/// only the fields that make the row meaningfully different (pid and
/// execution key plus its state — never elapsed, tokens or output).
fn translate_work(session: &str, event: &Event) -> Result<Frame, MayError> {
    /// Every work frame is `sessionId`-scoped.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Scoped {
        session_id: String,
    }
    let data: serde_json::Value = parse(&event.data, "a work frame")?;
    let scoped: Scoped = serde_json::from_value(data.clone()).map_err(|_| {
        MayError::Protocol(format!(
            "a `{}` frame did not carry its session",
            event.kind
        ))
    })?;
    if scoped.session_id != session {
        return Err(MayError::Protocol(format!(
            "a `{}` frame named another session",
            event.kind
        )));
    }
    let (key, marker) = match event.kind.as_str() {
        "job.upserted" => {
            let job: super::work::WireJob = parse_field(&data, "job", "job.upserted")?;
            let marker = serde_json::to_string(&serde_json::json!([
                job.pid,
                job.execution_key,
                serde_json::to_value(&job.status).unwrap_or(serde_json::Value::Null),
            ]))
            .expect("the marker serializes");
            (format!("job:{}", job.pid), Some(marker))
        }
        "job.removed" => (
            format!("job:{}", parse_field::<u32>(&data, "pid", "job.removed")?),
            None,
        ),
        "subagent.upserted" => {
            let run: super::work::WireSubagentRun =
                parse_field(&data, "subagent", "subagent.upserted")?;
            let marker =
                serde_json::to_string(&serde_json::json!([run.run_id.to_string(), run.agent,]))
                    .expect("the marker serializes");
            (format!("run:{}", run.run_id), Some(marker))
        }
        "subagent.removed" => (
            format!(
                "run:{}",
                parse_field::<u64>(&data, "runId", "subagent.removed")?
            ),
            None,
        ),
        "pipeline.upserted" => {
            let pipeline: super::work::WirePipeline =
                parse_field(&data, "pipeline", "pipeline.upserted")?;
            let states: Vec<serde_json::Value> = pipeline
                .stages
                .iter()
                .map(|stage| serde_json::json!([stage.step, stage.status.state_value()]))
                .collect();
            let marker = serde_json::to_string(&serde_json::json!([
                pipeline.launch_id.to_string(),
                pipeline.active_step,
                states,
            ]))
            .expect("the marker serializes");
            (format!("pipeline:{}", pipeline.launch_id), Some(marker))
        }
        "pipeline.removed" => (
            format!(
                "pipeline:{}",
                parse_field::<u64>(&data, "launchId", "pipeline.removed")?
            ),
            None,
        ),
        _ => unreachable!("translate_work dispatches only work kinds"),
    };
    Ok(Frame::Work(WorkEvent {
        bits: sections::BACKGROUND,
        key: Some(key),
        marker,
    }))
}

/// An `issue.*`/`prs.changed` frame — the repositories section. Issues
/// dedupe per number on `(title, closed)`; the PR list dedupes on its
/// whole serialized shape.
fn translate_repositories(session: &str, event: &Event) -> Result<Frame, MayError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Scoped {
        session_id: String,
    }
    let data: serde_json::Value = parse(&event.data, "a repositories frame")?;
    let scoped: Scoped = serde_json::from_value(data.clone()).map_err(|_| {
        MayError::Protocol(format!(
            "a `{}` frame did not carry its session",
            event.kind
        ))
    })?;
    if scoped.session_id != session {
        return Err(MayError::Protocol(format!(
            "a `{}` frame named another session",
            event.kind
        )));
    }
    let (key, marker) = match event.kind.as_str() {
        "issue.upserted" => {
            let issue: super::work::WireIssue = parse_field(&data, "issue", "issue.upserted")?;
            let marker = serde_json::to_string(&serde_json::json!([issue.title, issue.closed,]))
                .expect("the marker serializes");
            (format!("issue:{}", issue.number), Some(marker))
        }
        "issue.removed" => (
            format!(
                "issue:{}",
                parse_field::<i64>(&data, "key", "issue.removed")?
            ),
            None,
        ),
        "prs.changed" => ("prs".to_owned(), Some(event.data.clone())),
        _ => unreachable!("translate_repositories dispatches only issue and prs kinds"),
    };
    Ok(Frame::Work(WorkEvent {
        bits: sections::REPOSITORIES,
        key: Some(key),
        marker,
    }))
}

/// `data[field]` parsed — a work frame missing its row is a protocol
/// failure.
fn parse_field<T: serde::de::DeserializeOwned>(
    data: &serde_json::Value,
    field: &str,
    what: &str,
) -> Result<T, MayError> {
    serde_json::from_value(
        data.get(field)
            .ok_or_else(|| MayError::Protocol(format!("a `{what}` frame had no `{field}`")))?
            .clone(),
    )
    .map_err(|_| MayError::Protocol(format!("a `{what}` frame's `{field}` did not parse")))
}

/// A `/context-report` answer as the wire's [`ContextUsage`] — what
/// `/context` renders, whoever asked it (the event on a turn's end and
/// the reply to an explicit action).
#[must_use]
pub fn context_usage(report: &ContextReport) -> ContextUsage {
    ContextUsage {
        model: Some(report.model_id.clone()),
        window: (report.window_tokens > 0).then_some(ContextWindow {
            used_tokens: report.used_tokens as u64,
            size_tokens: report.window_tokens as u64,
        }),
        auto_compact: (report.compact_start_tokens > 0)
            .then_some(report.compact_start_tokens as u64),
        categories: report
            .categories
            .iter()
            .map(|row| ContextCost {
                name: row.kind.clone(),
                tokens: row.tokens as u64,
                deferred: false,
            })
            .collect(),
        mcp_tools: Vec::new(),
        memory_files: Vec::new(),
        // Fusion companions each carry their own window — surface them
        // as agent rows so `/context` shows the pair's spend.
        agents: report
            .roles
            .iter()
            .map(|role| ContextCost {
                name: role.role.clone(),
                tokens: role.report.used_tokens as u64,
                deferred: false,
            })
            .collect(),
        skills: Vec::new(),
    }
}

fn parse<T: serde::de::DeserializeOwned>(data: &str, what: &'static str) -> Result<T, MayError> {
    serde_json::from_str(data).map_err(|source| MayError::Malformed {
        context: match what {
            "session_turn" => "a `session_turn` frame's data did not parse",
            "runtime.changed" => "a `runtime.changed` frame's data did not parse",
            "session_warning" => "a `session_warning` frame's data did not parse",
            "session_compaction" => "a `session_compaction` frame's data did not parse",
            _ => "a frame's data did not parse",
        },
        source,
    })
}

fn parse_value<T: serde::de::DeserializeOwned>(
    data: &serde_json::Value,
    event: &'static str,
) -> Result<T, MayError> {
    serde_json::from_value(data.clone()).map_err(|source| MayError::Malformed {
        context: match event {
            "start" => "a `start` event's data did not parse",
            "text" => "a `text` event's data did not parse",
            "tool_start" => "a `tool_start` event's data did not parse",
            "tool_end" => "a `tool_end` event's data did not parse",
            "done" => "a `done` event's data did not parse",
            "error" => "an `error` event's data did not parse",
            "paused" => "a `paused` event's data did not parse",
            "end" => "an `end` event's data did not parse",
            _ => "an event's data did not parse",
        },
        source,
    })
}
