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

use std::time::Duration;

use serde::{Deserialize, Serialize};

use flyco_core::may::{
    MayNativeDirectory, MayNativePeer, MayPeerMode, MayReply, MayWorkspaceRequest, MayWorkspaceView,
};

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

// ---- `/api/flyco/peers` — May's own discovered network ----

/// The private call shape `/api/flyco/peers` answers — the local
/// native session id injected by this daemon, a reviewed peer row,
/// the channel and the private text. Nothing a client could write
/// ever names a sender, an address or an endpoint.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NativePeerCall<'a> {
    /// Read the directory.
    List { session: &'a str },
    /// Contact exactly one reviewed peer row.
    Contact {
        session: &'a str,
        peer: &'a MayNativePeer,
        mode: MayPeerMode,
        text: &'a str,
    },
}

/// `/api/flyco/peers`' reply — a directory or a contact result, bound
/// to what was asked.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NativePeerReply {
    #[serde(rename_all = "camelCase")]
    Directory {
        peers: Vec<MayNativePeer>,
        unavailable: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Result {
        peer: MayNativePeer,
        mode: MayPeerMode,
        answer: Option<String>,
    },
}

/// The one shared post — the typed call at `/api/flyco/peers` on the
/// session's own daemon.
async fn native_call(
    actions: &MayActions,
    call: &NativePeerCall<'_>,
    budget: Duration,
    label: &'static str,
) -> Result<NativePeerReply, MayError> {
    actions
        .client
        .call(
            "POST",
            "/api/flyco/peers",
            Some(
                serde_json::to_vec(call)
                    .expect("a peer payload serializes")
                    .into(),
            ),
            budget,
            label,
        )
        .await
}

/// `NativePeers` — the directory the session's own daemon re-listed;
/// every name it carries must already be a safe target.
async fn native_directory(actions: &MayActions) -> Result<MayReply, MayError> {
    let reply = native_call(
        actions,
        &NativePeerCall::List {
            session: &actions.session,
        },
        REQUEST_BUDGET,
        "peer directory",
    )
    .await?;
    let NativePeerReply::Directory { peers, unavailable } = reply else {
        return Err(MayError::Protocol(
            "the peer reply was not a directory".to_owned(),
        ));
    };
    for peer in &peers {
        if !safe_segment(&peer.machine) || !safe_segment(&peer.session) {
            return Err(MayError::Protocol(
                "the directory carried an unsafe name".to_owned(),
            ));
        }
    }
    Ok(MayReply::Workspace {
        view: MayWorkspaceView::NativePeers {
            directory: MayNativeDirectory { peers, unavailable },
        },
    })
}

/// `ContactNativePeer` — the daemon re-lists and sends itself; the
/// reply must come back bound to the exact peer and channel asked, a
/// message answered by ack alone, a btw by nonempty text.
async fn native_contact(
    actions: &MayActions,
    peer: &MayNativePeer,
    mode: MayPeerMode,
    text: &str,
) -> Result<MayReply, MayError> {
    let text = text.trim();
    if text.is_empty() || text.len() > 16 * 1024 {
        return Ok(MayReply::refused("the peer text is not a message"));
    }
    if peer.suspended {
        return Ok(MayReply::refused("a suspended peer cannot be contacted"));
    }
    if !safe_segment(&peer.machine) || !safe_segment(&peer.session) {
        return Err(MayError::Protocol(
            "the peer is not a safe target".to_owned(),
        ));
    }
    let reply = native_call(
        actions,
        &NativePeerCall::Contact {
            session: &actions.session,
            peer,
            mode,
            text,
        },
        GENERATION_BUDGET,
        "peer contact",
    )
    .await?;
    let NativePeerReply::Result {
        peer: answered,
        mode: actual,
        answer,
    } = reply
    else {
        return Err(MayError::Protocol(
            "the peer reply was not a result".to_owned(),
        ));
    };
    if answered != *peer || actual != mode {
        return Err(MayError::Protocol(
            "the peer reply came back bound to another contact".to_owned(),
        ));
    }
    match (mode, answer.as_deref()) {
        (MayPeerMode::Message, None) => {}
        (MayPeerMode::Btw, Some(answer)) if !answer.trim().is_empty() => {}
        _ => {
            return Err(MayError::Protocol(
                "the peer reply did not match its channel".to_owned(),
            ));
        }
    }
    Ok(MayReply::Workspace {
        view: MayWorkspaceView::NativePeerResult {
            peer: Box::new(answered),
            mode: actual,
            answer,
        },
    })
}

/// `NativePeers`/`ContactNativePeer` — the request rides the session's
/// own daemon to its own `/api/flyco/peers`, which re-lists and sends
/// itself. The daemon side verifies the reply is the one asked for —
/// exact peer, exact channel, the answer shape the channel dictates.
pub(super) async fn native(
    actions: &MayActions,
    request: &MayWorkspaceRequest,
) -> Result<MayReply, MayError> {
    let _parent = attached_parent(actions).await?;
    // A pause landing mid-request still stops the post — the model
    // gateway behind a contact spends budget.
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
    match request {
        MayWorkspaceRequest::NativePeers => native_directory(actions).await,
        MayWorkspaceRequest::ContactNativePeer { peer, mode, text } => {
            native_contact(actions, peer, *mode, text).await
        }
        _ => Err(MayError::Protocol("not a native peer request".to_owned())),
    }
}
