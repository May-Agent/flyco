//! Session peers — the private channel one flyco May session opens
//! onto another, relayed through May's own `/api/peers/agents/{id}`
//! surface. The daemon side only ever *receives*: the control plane
//! builds the internal `ReceivePeer` from a verified `ContactPeer`, so
//! the sender, the session and the text are already bound before they
//! get here.
//!
//! The message lands on the session's own native id — never a
//! caller-supplied one — and the sender's name and address are minted
//! here from the verified flyco session id (`flyco:{id}`), never from
//! anything a client could write. `body`/`question` is the only
//! caller text that crosses. `Peers` and `ContactPeer` are
//! client-facing verbs — a daemon that somehow gets one refuses it;
//! it owns no directory and never re-addresses.

use serde::{Deserialize, Serialize};

use flyco_core::may::{MayPeerMode, MayReply, MayWorkspaceRequest, MayWorkspaceView};

use super::client::{GENERATION_BUDGET, REQUEST_BUDGET};
use super::rules::{attached_parent, safe_segment};
use super::{MayActions, MayError};

/// `POST /api/peers/agents/{id}/messages` — what May queues a peer
/// message as.
#[derive(Serialize)]
struct PeerMessage<'a> {
    sender_name: String,
    sender_address: String,
    body: &'a str,
}

/// `POST /api/peers/agents/{id}/btw` — the confined read-only ask.
#[derive(Serialize)]
struct PeerBtw<'a> {
    sender_name: String,
    sender_address: String,
    question: &'a str,
}

/// `PeerSendResponse` — the queued reply names its recipient only.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerSent {
    recipient_name: String,
}

/// `PeerBtwResponse` — recipient, bare session id, and the answer.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerAnswered {
    recipient: String,
    session_id: String,
    answer: String,
}

/// Run the workspace peer verb. Only `ReceivePeer` is a daemon-side
/// verb — the directory and the contact read live on the control
/// plane, and a client-side verb reaching a daemon is refused.
pub(super) async fn perform(
    actions: &MayActions,
    request: &MayWorkspaceRequest,
) -> Result<MayReply, MayError> {
    let MayWorkspaceRequest::ReceivePeer {
        sender,
        peer,
        mode,
        text,
    } = request
    else {
        return Err(MayError::Protocol(
            "a daemon receives peers; it does not list or contact them".to_owned(),
        ));
    };
    // The peer action runs in the session's own profile — the same
    // guard every private verb takes.
    let _parent = attached_parent(actions).await?;
    // The budget check `perform_inner` ran was before the profile
    // reads — re-check it so a pause landing mid-ask still stops the
    // post, never reaching the peer.
    if *actions.budget.borrow() {
        return Ok(MayReply::refused(
            "the session is budget-paused — its model gateway is shut",
        ));
    }
    if !safe_segment(&actions.session) {
        return Err(MayError::Protocol(
            "the session id is not peer-safe".to_owned(),
        ));
    }
    let sender_name = format!("Flyco session {sender}");
    let sender_address = format!("flyco:{sender}");
    let path = format!("/api/peers/agents/{}/messages", actions.session);
    match mode {
        MayPeerMode::Message => {
            let sent: PeerSent = actions
                .client
                .call(
                    "POST",
                    &path,
                    Some(
                        serde_json::to_vec(&PeerMessage {
                            sender_name,
                            sender_address,
                            body: text,
                        })
                        .expect("a string payload serializes")
                        .into(),
                    ),
                    REQUEST_BUDGET,
                    "peer message",
                )
                .await?;
            if sent.recipient_name.trim().is_empty() {
                return Err(MayError::Protocol(
                    "the peer message was not delivered".to_owned(),
                ));
            }
        }
        MayPeerMode::Btw => {
            let answered: PeerAnswered = actions
                .client
                .call(
                    "POST",
                    &format!("/api/peers/agents/{}/btw", actions.session),
                    Some(
                        serde_json::to_vec(&PeerBtw {
                            sender_name,
                            sender_address,
                            question: text,
                        })
                        .expect("a string payload serializes")
                        .into(),
                    ),
                    GENERATION_BUDGET,
                    "peer question",
                )
                .await?;
            if answered.session_id != actions.session || answered.recipient.trim().is_empty() {
                return Err(MayError::Protocol(
                    "the peer answer came back bound to another session".to_owned(),
                ));
            }
            if answered.answer.trim().is_empty() {
                return Err(MayError::Protocol(
                    "the peer returned an empty answer".to_owned(),
                ));
            }
            return Ok(MayReply::Workspace {
                view: MayWorkspaceView::PeerResult {
                    mode: *mode,
                    sender: *sender,
                    peer: *peer,
                    answer: Some(answered.answer),
                },
            });
        }
    }
    Ok(MayReply::Workspace {
        view: MayWorkspaceView::PeerResult {
            mode: *mode,
            sender: *sender,
            peer: *peer,
            answer: None,
        },
    })
}
