//! The questions a May session puts to its user — `waitingAskUser` waits
//! and `openQuestions` requests, carried typed end to end.
//!
//! Like the work surface, only fields a flyco client shows exist here —
//! the daemon maps May's own wire types onto these, never serializes them
//! through. The request's `request` id is an opaque identity the flyco
//! daemon minted bound to the session, the open and the wait's own
//! fields: a client can never name a native interaction id, and an id
//! minted under another open is always stale.
//!
//! Answers are private by construction —
//! [`AnswerQuestions`](super::MayAction::AnswerQuestions) (and
//! [`Btw`](super::MayAction::Btw)) ride the volatile part of the room's
//! command queue, so a typed answer or a secret never lands in the
//! persisted command stream, the transcript, or another client's events.

use serde::{Deserialize, Serialize};

/// Where a requested secret is stored — the answer never carries the
/// value out of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MaySecretScope {
    /// Stored for this session alone.
    Session,
    /// Stored on the machine for every session.
    Global,
}

/// A secret the question asks for — name and scope only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MaySecretRequest {
    /// The secret's name — the value is typed into the form, never
    /// carried as text anywhere.
    pub name: String,
    /// Where May stores it.
    pub scope: MaySecretScope,
}

/// One question inside a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayQuestion {
    /// The section the answer keys on — may be blank.
    pub section: String,
    /// The question text.
    pub question: String,
    /// The options to choose from — empty means the answer is typed or,
    /// for a secret, supplied once.
    pub options: Vec<String>,
    /// Whether several options may be chosen.
    pub multi_select: bool,
    /// Present when the question asks for a secret — its value never
    /// enters any stream, history or log; only the name and scope are
    /// shown.
    pub secret: Option<MaySecretRequest>,
}

/// One set of questions the session is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayQuestionSet {
    /// The request's opaque identity — `SHA-256` hex of the wait's own
    /// fields bound to the session and the open that listed it; a client
    /// never learns or supplies the native interaction id.
    pub request: String,
    /// Whether the session blocks on these answers (`waitingAskUser`)
    /// rather than asking alongside the turn (`openQuestions`).
    pub blocking: bool,
    /// The questions, in the order they must be answered.
    pub questions: Vec<MayQuestion>,
}

/// One answer, by kind — `answers` in
/// [`MayAction::AnswerQuestions`](super::MayAction::AnswerQuestions)
/// position themselves against the set's own question order.
///
/// The `Debug` impl never prints a value: a typed answer or a supplied
/// secret is sensitive the moment it exists.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayAnswer {
    /// Options chosen — one unless the question is multi-select.
    Selected {
        /// The chosen option strings, from the question's own list.
        values: Vec<String>,
    },
    /// A typed answer — for a secret question, the only way to supply.
    Custom {
        /// The text.
        text: String,
    },
    /// A refusal — the only answer a secret may take when nothing is
    /// supplied, and the only decline a non-secret question never takes.
    Declined,
}

impl std::fmt::Debug for MayAnswer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Selected { .. } => formatter.write_str("MayAnswer::Selected(..)"),
            Self::Custom { .. } => formatter.write_str("MayAnswer::Custom(..)"),
            Self::Declined => formatter.write_str("MayAnswer::Declined"),
        }
    }
}
