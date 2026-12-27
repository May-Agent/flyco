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

use crate::harness::ContextUsage;
use crate::money::Usd;

/// The largest `MayReply` body the relay carries — the 1 MiB frame,
/// minus a generous margin for the frame's envelope.
///
/// Both ends of the wire enforce it: the daemon refuses to send a reply
/// past it, and the room replaces one that slips past anyway with a
/// refusal that always fits.
pub const MAY_REPLY_BYTES_MAX: usize = 1024 * 1024 - 4096;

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
    /// The daemon would not run the action — paused session, unsupported
    /// harness, upstream refusal. `message` is the sanitized sentence a
    /// user can read, never a raw upstream error.
    Refused {
        /// Why it was refused.
        message: String,
    },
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
    /// Cache misses by cause, most missed tokens first.
    pub cache_miss_causes: Vec<MayMissCause>,
    /// The newest cache misses, newest first.
    pub recent_cache_misses: Vec<MayCacheMiss>,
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
}
