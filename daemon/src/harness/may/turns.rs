//! `MayAction::{Queue,SendTurn,RemoveQueued,History}` — the session's
//! pending-message queue and stored conversation, run through the
//! native daemon's own endpoints.
//!
//! Visibility is the session's own: a `hiddenContextXml` row, a blank
//! body without attachments, a committed row and one with no stored id
//! are not user-authored prompts and never surface. A tool call whose
//! card or name is `ask_user` is withheld whole — structured answers
//! never surface either. No raw URLs, `textContent`, errors or card
//! payloads ride a reply.

use flyco_core::may::{
    MayAttachmentInput, MayDelivery, MayHistoryEntry, MayQueueState, MayQueuedEntry, MayReply,
};
use futures_util::StreamExt as _;
use hyper::body::Bytes;

use super::MayError;
use super::work::{WorkContext, identity_of};

/// The largest an upload may be — the May command frame's own ceiling,
/// shared with the CLI's local transcript read.
pub(super) use flyco_core::may::MAY_UPLOAD_BYTES_MAX as MAX_UPLOAD_BYTES;

/// How many uploads run at once — bounded, order kept.
const UPLOAD_PARALLEL: usize = 4;

/// One pending message the way the native queue answers it.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePending {
    /// The stored row id — `None` before insertion; invisible.
    #[serde(default)]
    pub id: Option<i64>,
    /// The lifecycle state.
    #[serde(default)]
    pub state: String,
    /// The message text.
    #[serde(default)]
    pub content: String,
    /// The attachments the message carries.
    #[serde(default)]
    pub attachments: Vec<WirePendingAttachment>,
    /// A system-reminder row — consumed for presence, never retained.
    #[serde(
        default,
        rename = "hiddenContextXml",
        deserialize_with = "hidden_context"
    )]
    pub hidden: bool,
    /// The creation timestamp, as stored.
    #[serde(default)]
    pub created_at: String,
    /// `steer` or `queue`.
    #[serde(default)]
    pub delivery_mode: String,
}

/// `hiddenContextXml` → presence only; any value reads as `true`.
fn hidden_context<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        <Option<serde::de::IgnoredAny> as serde::Deserialize>::deserialize(deserializer)
            .map_err(serde::de::Error::custom)?
            .is_some(),
    )
}

/// One attachment on a pending message — only the display name rides a
/// reply.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePendingAttachment {
    /// The native attachment id — part of the entry's identity.
    #[serde(default)]
    pub id: String,
    /// The display name.
    #[serde(default)]
    pub name: String,
}

/// `GET /api/sessions/{id}/queue`'s body.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireQueuePage {
    /// The pending entries — immediate first, then queued.
    #[serde(default)]
    pub entries: Vec<WirePending>,
}

/// The queue-bearing piece of a `/turns` or `DELETE /queue` response —
/// the same two fields a runtime snapshot carries.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireRuntimeQueues {
    /// The message running next, when one is.
    #[serde(default)]
    pub pending_immediate: Option<WirePending>,
    /// The messages behind it.
    #[serde(default)]
    pub queued_messages: Vec<WirePending>,
}

/// The attachment record `POST /attachments` returns — the metadata a
/// message then sends.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireAttachment {
    /// The native attachment id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The attachment kind — `text`, `image`, …
    #[serde(rename = "type")]
    pub kind: String,
    /// The daemon-served URL — checked, never forwarded raw.
    pub url: String,
}

/// The turn body's attachment as May's `/turns` takes it — borrowed
/// from the upload's own record, never resynthesized.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireTurnAttachment<'a> {
    /// The attachment id.
    pub id: &'a str,
    /// The display name.
    pub name: &'a str,
    /// The attachment kind.
    #[serde(rename = "type")]
    pub kind: &'a str,
    /// The daemon-served URL — kept only to echo back to its own
    /// endpoint.
    pub url: &'a str,
    /// Inline text — mentions carry their file's content here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_content: Option<&'a str>,
}

/// `POST /api/sessions/{id}/turns`'s body.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireTurnBody<'a> {
    /// The message text.
    pub content: &'a str,
    /// The attachments, already stored server-side.
    pub attachments: Vec<WireTurnAttachment<'a>>,
    /// `start`, `steer` or `queue`.
    pub mode: &'a str,
}

/// One page of the stored conversation.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireTranscriptPage {
    /// The entries, oldest within the page first.
    #[serde(default)]
    pub entries: Vec<WireTranscriptEntry>,
    /// Whether an older page exists.
    #[serde(default)]
    pub has_more: bool,
}

/// One transcript row — every row carries its id so a withheld kind
/// still advances the page boundary.
#[derive(Debug, serde::Deserialize)]
pub struct WireTranscriptEntry {
    /// The row id — decimal text.
    pub id: String,
    /// The row body — an allowed kind's fields or a withheld kind's
    /// presence alone.
    #[serde(flatten)]
    pub body: WireTranscriptBody,
}

/// The body of one transcript row — the kinds a client may see carry
/// their fields; every other kind deserializes as ignorable.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WireTranscriptBody {
    /// A user message.
    User {
        /// The text.
        #[serde(default)]
        text: String,
        /// The attachments — display names only are used.
        #[serde(default)]
        attachments: Vec<WirePendingAttachment>,
    },
    /// An assistant message.
    Assistant {
        /// The text.
        #[serde(default)]
        text: String,
        /// The recorded reasoning, when present.
        #[serde(default)]
        thinking: Option<String>,
    },
    /// A tool call — suppressed whole when its card, name or arguments
    /// name `ask_user`, so a structured answer never surfaces.
    ToolCall {
        /// The tool name.
        #[serde(default)]
        name: String,
        /// The stored arguments.
        #[serde(default)]
        arguments: String,
        /// The call's status.
        #[serde(default)]
        status: String,
        /// The stored result — raw JSON, never passthrough-parsed.
        #[serde(default)]
        result: Option<serde_json::Value>,
        /// The command card — an `ask_user`/`askUser` card withholds
        /// the entry.
        #[serde(default)]
        card: Option<serde_json::Value>,
    },
    /// A compaction recap.
    Recap {
        /// The recap content.
        #[serde(default)]
        content: String,
    },
    /// Everything else — `hiddenContext`, `interactionRequest`,
    /// `interactionResponse`, `system`, `turnEnd`, unknowns — withheld.
    #[serde(other)]
    Other,
}

/// The pending entries the user may see and act on — the native
/// `is_user_visible` plus stored-id and not-committed.
pub(super) fn visible(entry: &WirePending) -> bool {
    !entry.hidden
        && (!entry.content.trim().is_empty() || !entry.attachments.is_empty())
        && matches!(entry.state.as_str(), "pending" | "claimed" | "failed")
        && entry.id.is_some()
}

/// The entries a snapshot shows, in queue order — what both the GET
/// and the invalidation signature see.
pub(super) fn queue_entries(runtime: &super::events::RuntimeSnapshot) -> Vec<&WirePending> {
    runtime
        .pending_immediate
        .iter()
        .chain(runtime.queued_messages.iter())
        .filter(|entry| visible(entry))
        .collect()
}

/// One wire entry → the reply's row — the opaque `target` is the only
/// removal identity: the open, the session, the stored id and the
/// immutable contents hashed together.
fn entry_view(context: &WorkContext, entry: &WirePending) -> MayQueuedEntry {
    let target = identity_of(&serde_json::json!([
        context.instance,
        context.session,
        entry.id,
        entry.content,
        entry
            .attachments
            .iter()
            .map(|a| serde_json::json!([a.id, a.name]))
            .collect::<Vec<_>>(),
        entry.delivery_mode,
        entry.created_at,
    ]));
    MayQueuedEntry {
        target,
        mode: if entry.delivery_mode == "steer" {
            MayDelivery::Steer
        } else {
            MayDelivery::Queue
        },
        content: entry.content.clone(),
        attachments: entry.attachments.iter().map(|a| a.name.clone()).collect(),
        state: match entry.state.as_str() {
            "claimed" => MayQueueState::Claimed,
            "failed" => MayQueueState::Failed,
            _ => MayQueueState::Pending,
        },
        created_at: entry.created_at.clone(),
    }
}

/// `MayAction::Queue`.
pub async fn queue(context: &WorkContext) -> Result<MayReply, MayError> {
    let page = context.client.queue(&context.session).await?;
    Ok(MayReply::Queue {
        entries: page
            .entries
            .iter()
            .filter(|entry| visible(entry))
            .map(|entry| entry_view(context, entry))
            .collect(),
    })
}

/// A `pendingImmediate`+`queuedMessages` response → the queue reply.
fn queues_view(context: &WorkContext, queues: &WireRuntimeQueues) -> MayReply {
    let entries = queues
        .pending_immediate
        .iter()
        .chain(queues.queued_messages.iter())
        .filter(|entry| visible(entry))
        .map(|entry| entry_view(context, entry))
        .collect();
    MayReply::Queue { entries }
}

/// A basename may hold: nothing that renames the upload server-side —
/// no separators, no dot names, no controls.
fn check_name(name: &str) -> Result<(), MayError> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && name
            .chars()
            .all(|ch| ch != '/' && ch != '\\' && !ch.is_control());
    if ok {
        Ok(())
    } else {
        Err(MayError::Protocol(format!(
            "attachment name `{name}` is not a plain file name"
        )))
    }
}

/// One attachment a rewind recovered — the daemon's own stored record
/// re-sent through an opaque handle; `Debug` names the file, never the
/// contents, the URL or the handle.
#[derive(Clone)]
pub struct RestoreHandle {
    /// The opaque handle the client names — a UUID, never the record.
    pub target: String,
    /// May's attachment id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// `text` inline or a stored upload's kind.
    pub kind: String,
    /// The daemon-served URL — empty on an inline mention.
    pub url: String,
    /// An inline mention's text.
    pub text_content: Option<String>,
}

impl std::fmt::Debug for RestoreHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RestoreHandle")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The record must serve from this session's own files — a plain leaf
/// under `/api/sessions/{id}/files/`, never another host, a traversal,
/// a query or a fragment.
pub(super) fn check_upload_url(
    session: &str,
    url: &str,
    name: &str,
    id: &str,
) -> Result<(), MayError> {
    let prefix = format!("/api/sessions/{session}/files/");
    let leaf = url.strip_prefix(&prefix).ok_or_else(|| {
        MayError::Protocol(
            "the session's daemon answered an attachment that is not the upload's".to_owned(),
        )
    })?;
    if leaf.is_empty()
        || leaf.contains('/')
        || leaf.contains('\\')
        || leaf.contains('?')
        || leaf.contains('#')
        || leaf == "."
        || leaf == ".."
        || name.is_empty()
        || id.is_empty()
        // Encoded separators, traversal, NUL and the double-encoded
        // percent — a raw `%` is a legitimate name (`100%.txt`); the
        // leaf is used raw, never decoded, so only the encodings bite.
        || leaf.bytes().enumerate().any(|(at, byte)| {
            byte == b'%'
                && leaf
                    .as_bytes()
                    .get(at + 1..at + 3)
                    .is_some_and(|pair| {
                        matches!(
                            [pair[0].to_ascii_lowercase(), pair[1].to_ascii_lowercase()],
                            [b'2', b'f' | b'e' | b'5'] | [b'5', b'c'] | [b'0', b'0']
                        )
                    })
        })
        || leaf.chars().any(char::is_control)
    {
        return Err(MayError::Protocol(
            "the session's daemon answered an unsafe attachment URL".to_owned(),
        ));
    }
    Ok(())
}

/// `MayAction::SendTurn` — mentions resolve first (a workspace
/// refusal writes nothing), then uploads, then the turn: a failure
/// anywhere means the turn never posts.
#[expect(
    clippy::too_many_lines,
    reason = "one send's check-upload-mention-post pipeline stays together"
)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "the restored branch's write gate spans resolution through the POST by design"
)]
pub async fn send_turn(
    context: &WorkContext,
    mode: MayDelivery,
    text: &str,
    attachments: &[MayAttachmentInput],
    workspace: Option<crate::workdir::Workspace>,
    restored: &tokio::sync::watch::Sender<Vec<RestoreHandle>>,
) -> Result<MayReply, MayError> {
    // Everything is validated before one byte moves — a failed check
    // writes nothing server-side. Uploads decode once here; the wire
    // command's total stays under the 1 MiB May frame: encoded bytes,
    // names and text together.
    if text.trim().is_empty() && attachments.is_empty() {
        return Err(MayError::Protocol(
            "a turn needs text or at least one attachment".to_owned(),
        ));
    }
    let mut names = std::collections::HashSet::new();
    let mut restored_targets = std::collections::HashSet::new();
    let mut decoded: Vec<(usize, String, String, Vec<u8>)> = Vec::new();
    let mut encoded_total = text.len() + 256;
    for (at, attachment) in attachments.iter().enumerate() {
        match attachment {
            MayAttachmentInput::Upload {
                name,
                media_type,
                bytes,
            } => {
                check_name(name)?;
                if !names.insert(name.clone()) {
                    return Err(MayError::Protocol(format!(
                        "two attachments are both named `{name}`"
                    )));
                }
                media_type
                    .parse::<hyper::header::HeaderValue>()
                    .map_err(|_| {
                        MayError::Protocol(format!(
                            "attachment `{name}`'s media type is not a valid MIME"
                        ))
                    })?;
                let raw = base64_decode(bytes)?;
                // The wire pays the ENCODED length — the base64 text
                // the command carries, not the file's bytes.
                encoded_total += bytes.len() + name.len();
                if encoded_total > MAX_UPLOAD_BYTES {
                    return Err(MayError::Protocol(format!(
                        "`{name}` pushes the message over the 1 MiB wire ceiling"
                    )));
                }
                decoded.push((at, name.clone(), media_type.clone(), raw));
            }
            MayAttachmentInput::Restored { target } => {
                if !restored_targets.insert(target.clone()) {
                    return Err(MayError::Protocol(
                        "the same restored attachment is listed twice".to_owned(),
                    ));
                }
            }
            MayAttachmentInput::Mention { path } => {
                if workspace.is_none() {
                    return Err(MayError::Protocol(
                        "a workspace mention needs the session's workspace".to_owned(),
                    ));
                }
                // The workspace confines the path itself — a dotfile
                // name is the checkout's own business.
                if path.is_empty() || path.chars().any(|ch| ch == '\\' || ch.is_control()) {
                    return Err(MayError::Protocol(
                        "a mention needs a workspace-relative path".to_owned(),
                    ));
                }
                if !names.insert(path.clone()) {
                    return Err(MayError::Protocol(format!(
                        "two attachments are both `{path}`"
                    )));
                }
            }
        }
    }

    // Restored handles spend under the write gate from resolution
    // through the POST — a rewind landing between them can never
    // respend a target the send already claimed. The records came
    // from the session's own rewind, validated at mint; they count
    // toward the wire budget like the mentions.
    let mut recovered: std::collections::BTreeMap<usize, RestoreHandle> =
        std::collections::BTreeMap::new();
    // The restored branch's gate starts at resolution and is moved
    // into `_gate` at the POST — the handle check and the send must
    // stay one write.
    let restored_gate = if restored_targets.is_empty() {
        None
    } else {
        Some(context.write_gate.lock().await)
    };
    if !restored_targets.is_empty() {
        let known = restored.borrow();
        for (at, attachment) in attachments.iter().enumerate() {
            let MayAttachmentInput::Restored { target } = attachment else {
                continue;
            };
            let Some(handle) = known.iter().find(|h| h.target == *target) else {
                return Err(MayError::Protocol(
                    "a restored attachment is no longer there — rewind again".to_owned(),
                ));
            };
            if !names.insert(handle.name.clone()) {
                return Err(MayError::Protocol("duplicate attachment name".to_owned()));
            }
            encoded_total += handle.name.len()
                + handle.url.len()
                + handle.text_content.as_deref().map_or(0, str::len);
            if encoded_total > MAX_UPLOAD_BYTES {
                return Err(MayError::Protocol(
                    "the restored attachments push the message over the 1 MiB wire ceiling"
                        .to_owned(),
                ));
            }
            recovered.insert(at, handle.clone());
        }
        drop(known);
    }

    // Mentions resolve before any upload: a workspace refusal writes
    // nothing server-side. The reads run bounded-parallel and their
    // combined text shares the wire budget — a mention is inline
    // content, not an arbitrary memory read.
    let mention_at: Vec<(usize, String)> = attachments
        .iter()
        .enumerate()
        .filter_map(|(at, attachment)| match attachment {
            MayAttachmentInput::Mention { path } => Some((at, path.clone())),
            MayAttachmentInput::Upload { .. } | MayAttachmentInput::Restored { .. } => None,
        })
        .collect();
    // The reads run bounded-parallel and their combined text shares
    // the wire budget — each landing result is checked against the cap
    // as it arrives, never after the whole batch read.
    let mut mention_results = std::pin::pin!(
        futures_util::stream::iter(mention_at)
            .map(|(at, path)| {
                let workspace = workspace.clone();
                async move {
                    let Some(workspace) = workspace else {
                        unreachable!("validated above");
                    };
                    let reply = workspace
                        .inspect(flyco_core::workdir::WorkdirRequest::File { path: path.clone() })
                        .await;
                    let flyco_core::workdir::WorkdirReply::File { content } = reply else {
                        return Err(MayError::Protocol(format!(
                            "the workspace would not read `{path}` for the message"
                        )));
                    };
                    Ok::<_, MayError>((at, uuid::Uuid::new_v4().to_string(), path, content.text))
                }
            })
            .buffered(UPLOAD_PARALLEL)
    );
    let mut mentions = std::collections::BTreeMap::new();
    while let Some(result) = mention_results.next().await {
        let (at, id, path, text) = result?;
        encoded_total += text.len() + path.len();
        if encoded_total > MAX_UPLOAD_BYTES {
            return Err(MayError::Protocol(
                "the mentions push the message over the 1 MiB wire ceiling".to_owned(),
            ));
        }
        mentions.insert(at, (id, path, text));
    }

    // Uploads: bounded-parallel, order kept; each returns the record
    // its own endpoint minted — the URL stays server-side.
    let client = context.client.clone();
    let session = context.session.clone();
    let uploads = futures_util::stream::iter(decoded)
        .map(|(at, name, media_type, raw)| {
            let client = client.clone();
            let session = session.clone();
            async move {
                let mime = media_type
                    .parse::<hyper::header::HeaderValue>()
                    .map_err(|_| {
                        MayError::Protocol(format!(
                            "attachment `{name}`'s media type is not a valid MIME"
                        ))
                    })?;
                let record = client
                    .upload_attachment(&session, &name, &mime, Bytes::from(raw))
                    .await?;
                check_upload_url(&session, &record.url, &record.name, &record.id)?;
                if record.name != name {
                    return Err(MayError::Protocol(
                        "the session's daemon answered an attachment that is not the upload's"
                            .to_owned(),
                    ));
                }
                Ok::<_, MayError>((at, record))
            }
        })
        .buffered(UPLOAD_PARALLEL)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<std::collections::BTreeMap<usize, WireAttachment>, _>>()?;

    let mut sent = Vec::with_capacity(attachments.len());
    for (at, _) in attachments.iter().enumerate() {
        if let Some(record) = uploads.get(&at) {
            sent.push(WireTurnAttachment {
                id: record.id.as_str(),
                name: record.name.as_str(),
                kind: record.kind.as_str(),
                url: record.url.as_str(),
                text_content: None,
            });
        } else if let Some((id, path, file_text)) = mentions.get(&at) {
            sent.push(WireTurnAttachment {
                id: id.as_str(),
                name: path.as_str(),
                kind: "text",
                url: "",
                text_content: Some(file_text.as_str()),
            });
        } else if let Some(handle) = recovered.get(&at) {
            sent.push(WireTurnAttachment {
                id: handle.id.as_str(),
                name: handle.name.as_str(),
                kind: handle.kind.as_str(),
                url: handle.url.as_str(),
                text_content: handle.text_content.as_deref(),
            });
        }
    }

    let mode_str = match mode {
        MayDelivery::Start => "start",
        MayDelivery::Steer => "steer",
        MayDelivery::Queue => "queue",
    };
    // One write per session — the restored branch already holds it;
    // otherwise the gate only serializes the POST.
    let _gate = match restored_gate {
        Some(gate) => gate,
        None => context.write_gate.lock().await,
    };
    let queues = context
        .client
        .send_turn(
            &context.session,
            &WireTurnBody {
                content: text,
                attachments: sent,
                mode: mode_str,
            },
        )
        .await?;
    // The send landed — the spent handles die now, never before: a
    // failed POST keeps them usable, and newer handles minted after
    // this send started are untouched.
    if !restored_targets.is_empty() {
        restored.send_modify(|handles| {
            handles.retain(|h| !restored_targets.contains(&h.target));
        });
    }
    Ok(queues_view(context, &queues))
}

/// `MayAction::RemoveQueued` — one fresh pending entry, by its opaque
/// target, under the write gate.
pub async fn remove_queued(context: &WorkContext, target: &str) -> Result<MayReply, MayError> {
    let _gate = context.write_gate.lock().await;
    let page = context.client.queue(&context.session).await?;
    let matches: Vec<&WirePending> = page
        .entries
        .iter()
        .filter(|entry| visible(entry))
        .filter(|entry| entry_view(context, entry).target == target)
        .collect();
    let [entry] = matches.as_slice() else {
        return Err(MayError::Protocol(
            "the queue entry is not open — it resolved, changed or was never this session's"
                .to_owned(),
        ));
    };
    if entry.state != "pending" {
        return Err(MayError::Protocol(
            "only a queued message still waiting can be removed".to_owned(),
        ));
    }
    let entry_id = entry.id.expect("visible implies a stored id");
    let queues = context
        .client
        .remove_queue_entry(&context.session, entry_id)
        .await?;
    // The returned runtime is the authority — the entry must be gone.
    if queues
        .pending_immediate
        .iter()
        .chain(queues.queued_messages.iter())
        .any(|pending| pending.id == Some(entry_id))
    {
        return Err(MayError::Protocol(
            "the session's daemon kept the removed queue entry".to_owned(),
        ));
    }
    Ok(queues_view(context, &queues))
}

/// One transcript page — fetched and validated: `before` names the
/// oldest entry already shown: decimal, positive, and the page must
/// actually sit below it — a repeat or an out-of-order cursor is
/// refused rather than paged under.
pub async fn transcript_page(
    context: &WorkContext,
    before: Option<&str>,
) -> Result<WireTranscriptPage, MayError> {
    let before_row = before
        .map(|value| {
            let row = value
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|row| *row > 0)
                .ok_or_else(|| {
                    MayError::Protocol(
                        "`before` names a transcript entry id — a positive number".to_owned(),
                    )
                })?;
            Ok::<_, MayError>(row)
        })
        .transpose()?;
    let page = context
        .client
        .transcript(&context.session, before_row)
        .await?;
    // Ids must be positive decimals in row order — a transcript that
    // hands back something else is a protocol failure, not a page.
    let mut previous = 0i64;
    for entry in &page.entries {
        let row = entry.id.trim().parse::<i64>().ok().filter(|row| *row > 0);
        let Some(row) = row else {
            return Err(MayError::Protocol(
                "a transcript entry id is not a positive number".to_owned(),
            ));
        };
        if row <= previous {
            return Err(MayError::Protocol(
                "transcript entry ids are not ascending".to_owned(),
            ));
        }
        if let Some(boundary) = before_row
            && row >= boundary
        {
            return Err(MayError::Protocol(
                "the transcript page did not sit under the asked `before`".to_owned(),
            ));
        }
        previous = row;
    }
    Ok(page)
}

/// `MayAction::History`'s reply — the page mapped against the state
/// `history_state` read beside it: `archived` and the opaque `revision`
/// it mints travel to the panel.
pub fn history_reply(
    context: &WorkContext,
    page: &WireTranscriptPage,
    state: &super::checkpoint::HistoryState,
) -> Result<MayReply, MayError> {
    let mut entries = Vec::new();
    for entry in &page.entries {
        let mapped = match &entry.body {
            WireTranscriptBody::User { text, attachments } => Some(MayHistoryEntry::User {
                id: entry.id.clone(),
                text: text.clone(),
                attachments: attachments.iter().map(|a| a.name.clone()).collect(),
            }),
            WireTranscriptBody::Assistant { text, thinking } => Some(MayHistoryEntry::Assistant {
                id: entry.id.clone(),
                text: text.clone(),
                thinking: thinking.clone(),
            }),
            WireTranscriptBody::ToolCall {
                name,
                arguments,
                status,
                result,
                card,
            } => {
                // An ask_user call — by name, by the arguments a
                // terminal run carries, or by its card — stays
                // server-side: a structured answer never surfaces.
                let card_kind = card
                    .as_ref()
                    .and_then(|card| card.get("kind"))
                    .and_then(serde_json::Value::as_str);
                let ask_user = name == "ask_user"
                    || arguments.contains("ask_user")
                    || matches!(card_kind, Some("ask_user" | "askUser"));
                if ask_user {
                    None
                } else {
                    Some(MayHistoryEntry::Tool {
                        id: entry.id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        status: status.clone(),
                        result: result.as_ref().map(ToString::to_string),
                    })
                }
            }
            WireTranscriptBody::Recap { content } => Some(MayHistoryEntry::Recap {
                id: entry.id.clone(),
                content: content.clone(),
            }),
            WireTranscriptBody::Other => None,
        };
        if let Some(entry) = mapped {
            entries.push(entry);
        }
    }
    // The next page's boundary is the oldest id on THIS page — the
    // first raw row's, withheld rows included, so a page that is all
    // withheld still advances.
    let next = if page.has_more {
        Some(
            page.entries
                .first()
                .map(|entry| entry.id.clone())
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    MayError::Protocol("a transcript page with more rows carried none".to_owned())
                })?,
        )
    } else {
        None
    };
    Ok(MayReply::History {
        entries,
        before: next,
        archived: state.archived,
        revision: state.revision(&context.instance, &context.session),
    })
}

/// Standard base64 — strict, no whitespace tolerance.
fn base64_decode(text: &str) -> Result<Vec<u8>, MayError> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| MayError::Protocol("an upload's bytes are not valid base64".to_owned()))
}
