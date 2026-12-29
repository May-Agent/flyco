//! Editable subset of May's home settings. The full document, including
//! the managed provider and remote access, never crosses the relay.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Settings shared by all profiles in one May home.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaySettings {
    /// Iteration cap per query. Zero means unlimited.
    pub max_iterations: u64,
    /// Display and sandbox network preferences.
    pub preferences: Preferences,
    /// Scheduling of local and container commands.
    pub sandbox: Sandbox,
    /// Suggested prompts after a completed turn.
    pub suggestions: Suggestions,
    /// Automatic idle-session recaps.
    pub recap: Recap,
    /// Retention in May's recent list.
    pub sessions: Sessions,
    /// May's native web appearance.
    pub appearance: Appearance,
}

impl std::fmt::Debug for MaySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaySettings(private)")
    }
}

/// Native May preferences. Host patterns are private.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Preferences {
    /// Ask before changing a model.
    pub warn_on_model_change: bool,
    /// Show context usage.
    pub show_token_usage: bool,
    /// Show streaming speed.
    pub show_decode_speed: bool,
    /// How May titles commands.
    pub tool_description_mode: ToolDescription,
    /// May sandbox network policy.
    pub network_policy_mode: NetworkMode,
    /// Host patterns for the two list modes.
    pub network_policy_hosts: Vec<String>,
}

impl std::fmt::Debug for Preferences {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Preferences(private)")
    }
}

/// Command title generation for sandboxed calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolDescription {
    /// Local patterns alone.
    PatternOnly,
    /// Generate descriptions with the main model.
    ModelAndPattern,
    /// Consult the fast tier for unrecognized commands.
    PatternWithFastFallback,
}

/// Network restrictions for May sandbox commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    /// Do not restrict hosts.
    Disabled,
    /// Block all hosts.
    Restricted,
    /// Only allow matching hosts.
    AllowList,
    /// Block matching hosts.
    DenyList,
}

/// Local and container command priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandPriority {
    /// Host priority.
    Normal,
    /// Yield under contention.
    Low,
    /// Background CPU and I/O.
    Lowest,
}

/// How May schedules commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Sandbox {
    /// Default process priority.
    pub command_priority: CommandPriority,
    /// Shared job tokens. Null uses host parallelism.
    #[schema(value_type = Option<usize>, minimum = 1, required = true)]
    pub job_pool_size: Option<std::num::NonZeroUsize>,
}

/// Next-prompt generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Suggestions {
    /// Generate suggestions.
    pub enabled: bool,
}

/// Idle-session catch-up cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Recap {
    /// Automatically generate recaps.
    pub auto: bool,
    /// Inactivity before generating a recap.
    pub idle_minutes: u64,
}

/// May's session list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Sessions {
    /// Idle hours before an unpinned conversation is archived.
    pub recent_hours: u64,
}

/// Native May UI settings, independent of Flyco's own theme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Appearance {
    /// Font family.
    pub font: String,
    /// Theme identifier.
    pub theme: String,
}
