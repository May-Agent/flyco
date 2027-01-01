//! Session peers — the other May sessions the owner runs, and the two
//! private ways one may reach another.
//!
//! `Peers` lists them; `ContactPeer` asks the control plane to carry a
//! message onto the peer's session queue — it waits there and can
//! reach the peer's next turn — or to ask it a confined `btw` question,
//! the read-only side channel that never enters the peer's turn. The
//! reply — the message was queued, or the private answer — is
//! addressed only to the request that asked and appears in neither
//! session's chat, like every `MayWorkspaceRequest`. `ReceivePeer` is
//! the internal frame the control plane hands the receiving session's
//! daemon: it is never accepted from a public client.

use serde::{Deserialize, Serialize};

/// One of the owner's other live May sessions, as the picker shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayPeer {
    /// Flyco session id — the only address the contact carries.
    pub id: crate::SessionId,
    /// The session's display title.
    pub title: String,
    /// The lifecycle state — only an `Active` session may be contacted.
    pub state: crate::SessionState,
    /// What the session is doing.
    pub activity: crate::SessionActivity,
    /// The machine it runs on, when one is attached.
    pub machine: Option<crate::MachineId>,
    /// The machine's region.
    pub region: Option<String>,
    /// The machine's type.
    pub machine_type: Option<String>,
}

impl std::fmt::Debug for MayPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayPeer(private)")
    }
}

/// The two private channels one May session may open onto another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayPeerMode {
    /// A queued message the peer sees on its own queue.
    Message,
    /// A confined, read-only side question — its answer comes back
    /// only to this request, never to either session's chat.
    Btw,
}
