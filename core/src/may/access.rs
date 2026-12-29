//! May's `/permission` targets the launch directory or a registered checkout.
//! The client never supplies a filesystem path, profile or remote.

use serde::{Deserialize, Serialize};

/// The choices offered by May's trust and write-grant sheets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MayAccessLevel {
    /// Directory access without a write grant.
    ReadOnly,
    /// Grant writes to this directory.
    ReadWrite,
    /// Work in an isolated clone and keep PRs and issues local.
    LocalBranch,
    /// Write the checkout directly.
    Local,
    /// Screen published text and keep issues local.
    PrsOnly,
    /// Publish PRs and issues to the forge.
    Full,
}

/// The active profile's decision for one workspace target.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayAccess {
    /// The checkout's registered name, or the launch directory when absent.
    pub repo: Option<String>,
    /// Checkouts available alongside the launch directory.
    pub checkouts: Vec<String>,
    /// Session's profile, absent for a profile-less session.
    pub profile: Option<String>,
    /// Sanitized forge coordinate, never a clone URL.
    pub forge: Option<String>,
    /// The current trust level or write decision.
    pub level: MayAccessLevel,
    /// A persisted decision rather than the default.
    pub saved: bool,
    /// Whether a parent workdir grants direct writes regardless of this decision.
    pub inherited: bool,
    /// Whether May currently permits direct writes to this directory.
    pub writable: bool,
    /// Choices for this target, in May's order.
    pub choices: Vec<MayAccessLevel>,
    /// Bound to the open, profile, checkout identity, remote and workspace file.
    pub revision: String,
}

impl std::fmt::Debug for MayAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayAccess(private)")
    }
}
