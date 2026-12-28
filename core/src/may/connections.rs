//! Session-local connection metadata. MCP launch details and connected ACP
//! arguments stay on the machine.

use serde::{Deserialize, Serialize};

/// A server provisioned into this session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayMcpServer {
    /// Registry key.
    pub name: String,
    /// May's observed state, or a managed mount mismatch.
    pub status: MayMcpStatus,
}

/// The raw connection error may contain credentials and is never forwarded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MayMcpStatus {
    /// Not connected.
    Disconnected,
    /// May is establishing a connection.
    Connecting,
    /// Connected and exposing tools.
    Connected {
        /// Tool count advertised by May.
        tool_count: usize,
    },
    /// Last attempt failed.
    Error,
    /// No matching source in May, so reconnect is unavailable.
    Unavailable,
}

/// An ACP connection already configured in the May home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayAcpAgent {
    /// Subagent type.
    pub name: String,
    /// Model id selected for this agent.
    pub model: Option<String>,
    /// Mode id selected for this agent.
    pub mode: Option<String>,
}

/// A known installed agent that answered May's initialization probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MayDetectedAgent {
    /// Reported display name.
    pub name: String,
    /// Reported version.
    pub version: String,
    /// Program from May's known-agent catalog.
    pub command: String,
    /// Catalog arguments for ACP mode.
    pub args: Vec<String>,
    /// Existing subagent type for this candidate, if any.
    pub connected_as: Option<String>,
}

/// One explicit ACP trial. Arguments are separate values, never a shell line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayAcpDraft {
    /// Subagent type to create.
    pub name: String,
    /// Program on the session machine.
    pub command: String,
    /// Ordered arguments.
    pub args: Vec<String>,
    /// Agent-advertised model id.
    pub model: Option<String>,
    /// Agent-advertised mode id.
    pub mode: Option<String>,
}

impl std::fmt::Debug for MayAcpDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayAcpDraft(private)")
    }
}

/// The field the ACP trial still requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayAcpChoiceKind {
    /// Select a model.
    ModelRequired,
    /// Select a mode.
    ModeRequired,
}

/// A typed projection of May's 422 response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MayAcpChoice {
    /// Which selector to show.
    pub code: MayAcpChoiceKind,
    /// The ids the agent accepts.
    pub valid: Vec<String>,
}
