//! The rules-import sheet — preview plus live import state.
//!
//! A signed preview of importing another agent's global rules and
//! skills, plus the live state of the dedicated import child May opens
//! for it. The main conversation is never involved.

use serde::{Deserialize, Serialize};

use super::questions::MayQuestionSet;

/// The foreign agent whose rules and skills May imports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum MayRulesSource {
    /// Claude Code (`~/.claude`).
    Claude,
    /// Codex (`~/.codex`).
    Codex,
}

impl std::fmt::Debug for MayRulesApproval {
    /// Approval payloads carry scripts — the Debug form stays opaque.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayRulesApproval(private)")
    }
}

/// The import child's liveness as the sheet reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayRulesState {
    /// Nothing imported yet, nothing running.
    Ready,
    /// An import turn is in flight.
    Running,
    /// The child is blocked on a question or approval.
    Waiting,
    /// The import finished; nothing is live.
    Idle,
    /// The OTHER agent's import is live — this source previews and
    /// switches; it never starts and never stops.
    OtherActive,
}

/// A permission or workspace request the import child is blocked on.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayRulesApproval {
    /// `permission` or `workspace`.
    pub kind: String,
    /// The exact thing being decided: mode and script, or path.
    pub detail: String,
    /// Why the child says it needs it.
    pub reason: String,
}

/// The signed rules-import sheet for one source.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayRules {
    /// The agent the import reads from.
    pub source: MayRulesSource,
    /// Profile both the parent and the import child live in.
    pub profile: String,
    /// The parent's exact model — never a default.
    pub model: String,
    /// The parent's exact reasoning effort.
    pub effort: Option<String>,
    /// Opaque signature of everything this sheet reports; every mutation
    /// must echo it exactly.
    pub revision: String,
    /// A global rules file exists at the source.
    pub has_rules: bool,
    /// May already has a global AGENTS.md.
    pub has_global: bool,
    /// Source skills by directory name.
    pub skills: Vec<String>,
    /// Source skills already present in May.
    pub skipped: Vec<String>,
    /// Skills the last confirmed start actually copied.
    pub imported: Vec<String>,
    /// Import child liveness.
    pub state: MayRulesState,
    /// Open questions from the import child, never the parent.
    pub questions: Vec<MayQuestionSet>,
    /// The approval the child is blocked on, if any.
    pub approval: Option<MayRulesApproval>,
}

impl std::fmt::Debug for MayRules {
    /// Identifies the sheet without reporting skill names or request ids.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayRules(private)")
    }
}
