//! Queued and queued-for-later user messages plus the session's stored
//! conversation — the May turns surface's shared shapes.
//!
//! A `SendTurn` is private like [`Btw`](super::MayAction::Btw): it rides
//! the volatile part of the room's command queue so an uploaded file's
//! bytes never land in the persisted command stream, a log or another
//! client's events. Everywhere else an attachment is only the metadata
//! the session's daemon returned — an id, a name, a MIME type, a URL —
//! never its contents.

use serde::{Deserialize, Serialize};

/// How a turn is delivered — the same modes the session's own `/turns`
/// endpoint takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayDelivery {
    /// Run the message now.
    Start,
    /// Interrupt the running turn with it.
    Steer,
    /// Run it after the current turn.
    Queue,
}

/// One attachment the client sends — freshly uploaded bytes, or a file
/// already in the session's workspace named by path.
///
/// `Debug` never prints `bytes` — an upload's contents are the user's
/// file, not a log line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayAttachmentInput {
    /// A file the client uploads — `bytes` is standard base64.
    Upload {
        /// The display name — a simple basename, never a path.
        name: String,
        /// The file's MIME type, sent as the upload's content type.
        media_type: String,
        /// The file's bytes, base64.
        bytes: String,
    },
    /// A file inside the session's workspace, by relative path — the
    /// daemon reads it and sends it as inline text.
    Mention {
        /// The workspace-relative path.
        path: String,
    },
    /// An attachment a [`MayAction::Rewind`] recovered — named only by
    /// the opaque handle the rewind minted; the daemon reuses its own
    /// stored record, never a client-sent URL or body.
    Restored {
        /// The rewind's opaque handle for the attachment.
        target: String,
    },
}

impl std::fmt::Debug for MayAttachmentInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Upload {
                name, media_type, ..
            } => formatter
                .debug_struct("Upload")
                .field("name", name)
                .field("media_type", media_type)
                .field("bytes", &format_args!("…"))
                .finish(),
            Self::Mention { path } => formatter
                .debug_struct("Mention")
                .field("path", path)
                .finish(),
            Self::Restored { .. } => formatter.debug_struct("Restored").finish_non_exhaustive(),
        }
    }
}

/// A queued message's lifecycle, as the native queue reports it —
/// `committed` never reaches a client: a committed entry already left
/// the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayQueueState {
    /// Waiting to run — the only state removal may take.
    Pending,
    /// A run owns it.
    Claimed,
    /// The run ended on a non-retryable error.
    Failed,
}

/// One entry of the session's queue — its opaque `target` is the only
/// removal identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayQueuedEntry {
    /// The opaque removal target — bound to this open, this session and
    /// the entry's own immutable content.
    pub target: String,
    /// How the entry delivers.
    pub mode: MayDelivery,
    /// The message text.
    pub content: String,
    /// The attachments' display names — names only, never contents.
    pub attachments: Vec<String>,
    /// The entry's lifecycle state.
    pub state: MayQueueState,
    /// When the entry was created, as the native queue reports it.
    pub created_at: String,
}

/// One row of the session's stored conversation.
///
/// Entries are the transcript's user, assistant, tool and recap rows —
/// the server-side `hiddenContext`, `interactionRequest`,
/// `interactionResponse`, `system` and `turnEnd` rows and every unknown
/// kind are withheld. A tool call whose card or name is `ask_user` is
/// withheld with it — structured answers never surface here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayHistoryEntry {
    /// A message the user sent — accepted prompts included.
    User {
        /// The native row id — decimal text, stable.
        id: String,
        /// The message text.
        text: String,
        /// The attachments' display names.
        attachments: Vec<String>,
    },
    /// A message the assistant sent.
    Assistant {
        /// The native row id.
        id: String,
        /// The message text.
        text: String,
        /// The reasoning the assistant recorded, when it did.
        thinking: Option<String>,
    },
    /// A tool call the turn ran — name, arguments and result as the
    /// transcript records them; `ask_user` calls never reach this
    /// variant.
    Tool {
        /// The native row id.
        id: String,
        /// The tool's name.
        name: String,
        /// The call's arguments, as stored.
        arguments: String,
        /// The call's status.
        status: String,
        /// The call's recorded result, when it is not redacted.
        result: Option<String>,
    },
    /// A recap of compacted history.
    Recap {
        /// The native row id.
        id: String,
        /// The recap's content.
        content: String,
    },
}

impl MayHistoryEntry {
    /// The entry's native row id — the paging boundary.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::User { id, .. }
            | Self::Assistant { id, .. }
            | Self::Tool { id, .. }
            | Self::Recap { id, .. } => id,
        }
    }
}

/// One attachment a rewind recovered, as the reply names it — the
/// display name and the opaque handle `SendTurn` re-uses it through.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayRestoredAttachment {
    /// The display name.
    pub name: String,
    /// The opaque handle — the daemon keeps the attachment's own
    /// record server-side.
    pub target: String,
}

// The handle is opaque but session-scoped — a log line naming it
// invites replay.
impl std::fmt::Debug for MayRestoredAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MayRestoredAttachment")
            .field("name", &self.name)
            .field("target", &"[redacted]")
            .finish()
    }
}
