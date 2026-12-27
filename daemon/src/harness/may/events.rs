//! `session_turn`/`runtime.changed` frames into [`HarnessEvent`]s and
//! interaction answers — the one place May's wire vocabulary is read.
//!
//! The frames are schemaless from the daemon's side: `data` is JSON whose
//! shape depends on `event`. Each event kind parses only what it needs;
//! a frame that does not parse is a protocol failure, not a guessed-at
//! default.

use flyco_core::may::{MayExecution, MayModes, MayPlan, MayTruman};
use flyco_core::{ContextCost, ContextUsage, ContextWindow, HarnessEvent, UsageReport};

use super::MayError;
use super::client::{ContextReport, Event};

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
struct TurnStats {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    context_window: Option<u64>,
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
    /// An ask-user question blocking the session.
    #[serde(default)]
    pub waiting_ask_user: Option<AskUserWait>,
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
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionWait {
    /// The interaction id.
    pub id: String,
    /// The script or command the permission covers.
    #[serde(default)]
    pub script: String,
    /// The mode being asked for.
    #[serde(default)]
    pub mode: String,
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
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserWait {
    /// The interaction id.
    pub id: String,
    /// The questions, in the order they must be answered.
    pub questions: Vec<AskUserQuestion>,
}

/// One ask-user question.
#[derive(Debug, Clone, serde::Deserialize)]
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
    /// Present when the question asks for a secret — its value never
    /// enters the transcript; the answer is a decline.
    #[serde(default)]
    pub secret: Option<serde_json::Value>,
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

/// What one SSE frame means to the driver.
#[derive(Debug)]
pub enum Frame {
    /// A `session_turn` event mapped to a [`HarnessEvent`].
    Event(HarnessEvent),
    /// A runtime diff — interactions to raise, resolves to drop.
    Runtime(Box<RuntimeChanged>),
    /// A `session_warning`, shown as local output.
    Notice(String),
    /// The daemon told this subscriber its history restarted — the
    /// cursor is stale; the stream must be reopened fresh.
    Reset,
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
    /// A kind the driver does not consume (`job.*`, `artifact.*`,
    /// `session_agent`, heartbeats).
    Ignored,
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
        "reset" => Ok(Frame::Reset),
        _ => Ok(Frame::Ignored),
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
            let stats = done.assistant.stats.unwrap_or_default();
            HarnessEvent::TurnCompleted {
                turn_id: done.turn_id,
                usage: UsageReport {
                    input_tokens: stats.prompt_tokens.unwrap_or(0),
                    output_tokens: stats.completion_tokens.unwrap_or(0),
                    context: stats
                        .context_window
                        .filter(|window| *window > 0)
                        .map(|window| ContextWindow {
                            used_tokens: stats.prompt_tokens.unwrap_or(0)
                                + stats.completion_tokens.unwrap_or(0),
                            size_tokens: window,
                        }),
                    estimated_cost: None,
                },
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
        _ => return Ok(Frame::Ignored),
    };
    Ok(Frame::Event(event))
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
