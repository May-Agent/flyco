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

/// One session May's own peer discovery sees — the machine and the
/// native session id are the only coordinates a contact carries.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayNativePeer {
    /// The machine that hosts the session.
    pub machine: String,
    /// The native session id on that machine.
    pub session: String,
    /// The session's display title.
    pub title: String,
    /// Whether a turn is in flight.
    pub running: bool,
    /// A suspended cloud home — a private ask never wakes it.
    pub suspended: bool,
}

impl std::fmt::Debug for MayNativePeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayNativePeer(private)")
    }
}

/// May's own peer directory — the peers that answered and the machine
/// names that did not, never why they did not.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayNativeDirectory {
    /// The sessions that answered.
    pub peers: Vec<MayNativePeer>,
    /// The machine names that did not.
    pub unavailable: Vec<String>,
}

impl std::fmt::Debug for MayNativeDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayNativeDirectory(private)")
    }
}

#[cfg(test)]
mod tests {
    use super::{MayNativeDirectory, MayNativePeer};

    #[test]
    fn a_forged_native_peer_field_is_rejected() {
        let forged = serde_json::json!({
            "machine": "mac-mini",
            "session": "s-1",
            "title": "build",
            "running": true,
            "suspended": false,
            "sender": "forged",
        });
        assert!(serde_json::from_value::<MayNativePeer>(forged).is_err());
        let forged_directory = serde_json::json!({
            "peers": [],
            "unavailable": [],
            "endpoints": {"mac-mini": "http://10.0.0.9:7979"},
        });
        assert!(serde_json::from_value::<MayNativeDirectory>(forged_directory).is_err());
    }

    #[test]
    fn native_peer_debug_never_speaks() {
        let peer = MayNativePeer {
            machine: "mac-mini".to_owned(),
            session: "s-1".to_owned(),
            title: "secret title".to_owned(),
            running: true,
            suspended: false,
        };
        let shown = format!("{peer:?}");
        assert!(!shown.contains("mac-mini"));
        assert!(!shown.contains("secret"));
        let directory = MayNativeDirectory {
            peers: vec![peer],
            unavailable: vec!["gcp-1".to_owned()],
        };
        let shown = format!("{directory:?}");
        assert!(!shown.contains("gcp-1"));
    }
}
