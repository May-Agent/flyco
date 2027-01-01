//! Harness abstraction: the supported coding agents and the normalized
//! event stream flyco extracts from them.

use serde::{Deserialize, Serialize};

use crate::id::{ClaudeOauthAttemptId, DevinOauthAttemptId, HarnessAccountId, ModelAccountId};
use crate::money::Usd;

/// The coding harness driving a session. Flyco supports exactly these
/// and never builds its own.
///
/// This is the *product* vocabulary — what a session row names, what an
/// account is linked to, what the picker offers. How each one is driven
/// is [`DriverKind`]'s question: every harness reaches its agent through
/// the unified ACP driver — Claude Code and Codex via in-process ACP hosts,
/// and Devin and Antigravity as ACP subprocesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sql", derive(skyzen::Column))]
pub enum HarnessKind {
    /// Anthropic's Claude Code, driven through the in-process `claude-acp` host.
    ClaudeCode,
    /// `OpenAI`'s Codex, driven through the in-process `codex-acp` host.
    Codex,
    /// Cognition's Devin, driven over ACP through `devin acp`.
    Devin,
    /// Google's Antigravity CLI, driven over ACP through `agy acp`.
    Antigravity,
    /// Pi, driven over ACP through `pi-acp` on the session's model gateway.
    Pi,
    /// May, supervised through its own daemon's Unix API on the session's
    /// model gateway.
    May,
}

impl HarnessKind {
    /// The harnesses a native credential exists for — the complement of
    /// [`GatewayHarness::ALL`], which pairs a session with a linked model
    /// account instead.
    pub const NATIVE: [Self; 4] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::Devin,
        Self::Antigravity,
    ];
}

/// A harness a session can pair with a linked model account.
///
/// Four of the six harnesses let a session route its model traffic through
/// a session-local gateway — one URL, one bearer, issued per session —
/// rather than a harness-native credential. Devin and
/// Antigravity have no such surface: they authenticate inside their own
/// CLI, so they are refused at [`Self::for_harness`] rather than spelled
/// and dropped later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewayHarness {
    /// Claude Code on the session's gateway.
    ClaudeCode,
    /// Codex on the session's gateway.
    Codex,
    /// Pi on the session's gateway.
    Pi,
    /// May on the session's gateway.
    May,
}

impl GatewayHarness {
    /// Every gateway-capable harness, in picker order.
    pub const ALL: [Self; 4] = [Self::ClaudeCode, Self::Codex, Self::Pi, Self::May];

    /// The session harness this gateway pairing drives.
    #[must_use]
    pub const fn harness(self) -> HarnessKind {
        match self {
            Self::ClaudeCode => HarnessKind::ClaudeCode,
            Self::Codex => HarnessKind::Codex,
            Self::Pi => HarnessKind::Pi,
            Self::May => HarnessKind::May,
        }
    }

    /// The gateway pairing `harness` supports, or `None` for a harness
    /// with no session-gateway surface.
    #[must_use]
    pub const fn for_harness(harness: HarnessKind) -> Option<Self> {
        match harness {
            HarnessKind::ClaudeCode => Some(Self::ClaudeCode),
            HarnessKind::Codex => Some(Self::Codex),
            HarnessKind::Pi => Some(Self::Pi),
            HarnessKind::May => Some(Self::May),
            HarnessKind::Devin | HarnessKind::Antigravity => None,
        }
    }
}

/// The daemon machinery a session's harness runs on.
///
/// This is the *driver* vocabulary — what `flycod`'s `harness = "…"`
/// setting selects. It is deliberately narrower than [`HarnessKind`]:
/// provisioned Codex, Devin, and Antigravity sessions store their product
/// harness on the session row and render `harness = "acp"` plus an `[acp]`
/// table onto the machine, because ACP is the whole interface the daemon
/// needs. A hand-written `flycod` config can drive *any* ACP agent the same
/// way — the daemon never learns which product harness it is standing
/// in for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    /// The Claude Code driver: in-process `claude-acp` supervising the native
    /// `claude` CLI.
    ClaudeCode,
    /// The generic ACP driver: in-process `codex-acp` or any external agent
    /// speaking the Agent Client Protocol over stdio.
    Acp,
    /// The May driver: a local `may` daemon supervised over its Unix
    /// socket, configured by the `[may]` table.
    May,
}

/// The permission mode a session runs under.
///
/// Spelled in `camelCase` matching Claude Code's permission-mode union so
/// every boundary shares one canonical vocabulary. Every mode other than
/// [`Self::Default`] narrows what reaches flyco's approval UI, because an
/// auto-approved tool never calls back.
///
/// It lives in the domain model rather than in the daemon because it
/// crosses every boundary flyco has: the control plane stores it on the
/// session row and writes it into the `flycod` configuration it provisions
/// onto a machine, and the daemon reads that configuration back and applies
/// mode changes to the running ACP session via `session/set_mode` and
/// `session/set_config_option`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "sql", derive(skyzen::Column))]
pub enum PermissionMode {
    /// Every non-auto-approved tool call reaches `canUseTool`.
    Default,
    /// File edits are auto-approved; everything else still asks.
    AcceptEdits,
    /// Nothing asks. Only ever safe behind flyco's managed-settings deny
    /// rules, which bind even in this mode.
    BypassPermissions,
    /// Planning only: the model may not mutate anything.
    Plan,
    /// Never prompt; deny anything not pre-approved.
    DontAsk,
    /// A model classifier decides prompts — the proposal's "Auto mode".
    Auto,
}

impl PermissionMode {
    /// The mode a session that never chose one runs under.
    ///
    /// Flyco's managed deny rules still bind even in this mode, and
    /// anything the classifier does not auto-allow still reaches the
    /// approval UI.
    pub const PRODUCT_DEFAULT: Self = Self::Auto;

    /// The approval policy a Codex thread runs under in this mode, as
    /// `thread/start` and `turn/start` spell it.
    ///
    /// Codex has no permission modes; it has two knobs that say the same
    /// thing together — when the agent may ask (`approval_policy`) and what
    /// runs without asking (`sandbox`). The pair each mode maps to:
    ///
    /// * `default` — `untrusted` + `read-only`: every mutation asks, which
    ///   is what `canUseTool` deciding everything means on Claude.
    /// * `acceptEdits` — `untrusted` + `workspace-write`: edits inside the
    ///   checkout go through the sandbox without asking; untrusted commands
    ///   still do.
    /// * `plan` — `never` + `read-only`: no mutation is possible and
    ///   nothing escalates the question.
    /// * `auto` — `on-request` + `workspace-write`: the agent asks when it
    ///   judges it needs to, the same delegation the classifier makes on
    ///   Claude.
    /// * `bypassPermissions` — `never` + `danger-full-access`: nothing asks
    ///   and nothing sandboxes, the `dangerously-bypass` pair in codex's
    ///   own vocabulary.
    /// * `dontAsk` — `never` + `read-only`: deny anything not pre-approved
    ///   reads the same as plan on this harness.
    #[must_use]
    pub const fn codex_approval_policy(self) -> &'static str {
        match self {
            Self::Default | Self::AcceptEdits => "untrusted",
            Self::Auto => "on-request",
            Self::BypassPermissions | Self::Plan | Self::DontAsk => "never",
        }
    }

    /// The sandbox a Codex thread runs under in this mode, on the same
    /// terms as [`Self::codex_approval_policy`].
    #[must_use]
    pub const fn codex_sandbox(self) -> &'static str {
        match self {
            Self::Default | Self::Plan | Self::DontAsk => "read-only",
            Self::AcceptEdits | Self::Auto => "workspace-write",
            Self::BypassPermissions => "danger-full-access",
        }
    }
}

/// A harness capability tracked in the per-harness feature matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// Account usage display.
    UsageDisplay,
    /// Context-window fill display.
    ContextWindowDisplay,
    /// Goal mode.
    GoalMode,
    /// Automatic permission mode.
    AutoMode,
    /// Side chat ("btw").
    SideChat,
    /// Ultra mode / dynamic workflows.
    DynamicWorkflows,
    /// Arbitrary settings passthrough.
    Settings,
    /// Context compaction.
    Compact,
    /// Advisor model.
    Advisor,
    /// Monitor tool.
    Monitor,
    /// Background tasks.
    BackgroundTasks,
    /// Automatic continue when the usage limit resets.
    AutoContinueAtUsageLimit,
    /// Remote control of a local official-app session.
    RemoteControl,
    /// Harness-native resume (flyco owns History instead).
    Resume,
    /// Skills.
    Skills,
    /// MCP servers.
    Mcp,
    /// Memory.
    Memory,
    /// Browser control.
    BrowserControl,
    /// Computer control.
    ComputerControl,
}

impl Feature {
    /// Every feature the matrix tracks, in display order.
    pub const ALL: &'static [Self] = &[
        Self::UsageDisplay,
        Self::ContextWindowDisplay,
        Self::GoalMode,
        Self::AutoMode,
        Self::SideChat,
        Self::DynamicWorkflows,
        Self::Settings,
        Self::Compact,
        Self::Advisor,
        Self::Monitor,
        Self::BackgroundTasks,
        Self::AutoContinueAtUsageLimit,
        Self::RemoteControl,
        Self::Resume,
        Self::Skills,
        Self::Mcp,
        Self::Memory,
        Self::BrowserControl,
        Self::ComputerControl,
    ];
}

/// Whether a [`Feature`] is available for a given harness, mirrored in the
/// UI so vendor releases create tracked gaps instead of broken promises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// Fully supported by flyco.
    Supported,
    /// The harness offers no programmatic route (e.g. terminal-only UI).
    HarnessLimitation,
    /// Reachable but not yet implemented in flyco.
    Planned,
    /// Flyco deliberately does not offer this; it owns the equivalent.
    Disabled,
    /// Flyco took the feature over from the harness (central registry, MCP).
    Takeover,
    /// Scheduled for a later product phase.
    Phase2,
    /// This harness does not have the feature.
    NotApplicable,
}

/// One row of the per-harness feature matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct HarnessFeature {
    /// The capability.
    pub feature: Feature,
    /// Status on Claude Code.
    pub claude_code: Availability,
    /// Status on Codex.
    pub codex: Availability,
    /// Status on Devin.
    pub devin: Availability,
    /// Status on Antigravity.
    pub antigravity: Availability,
    /// Status on Pi.
    pub pi: Availability,
    /// Status on May.
    pub may: Availability,
}

/// The verified availability of `feature` on `harness`.
#[must_use]
pub const fn availability(harness: HarnessKind, feature: Feature) -> Availability {
    match (harness, feature) {
        // May has unattended approvals, but Flyco policy refuses
        // enabling them.
        (HarnessKind::May, Feature::AutoMode) => Availability::Disabled,
        (
            HarnessKind::Pi,
            Feature::AutoMode | Feature::Advisor | Feature::Monitor,
        )
        | (HarnessKind::May, Feature::Advisor)
        | (
            HarnessKind::Codex | HarnessKind::Devin | HarnessKind::Antigravity,
            Feature::Advisor | Feature::Monitor,
        ) => Availability::NotApplicable,
        (
            HarnessKind::ClaudeCode | HarnessKind::Codex,
            Feature::UsageDisplay
            | Feature::ContextWindowDisplay
            | Feature::GoalMode
            | Feature::Compact
            | Feature::AutoContinueAtUsageLimit,
        )
        | (_, Feature::BackgroundTasks | Feature::AutoMode)
        // May's own daemon verbs — `/btw`, `/progress`, `/usage`,
        // `context-report`, `compact` — ride the typed May side channel,
        // and `/resume-may` (with the PWA's MayResume picker), its
        // Fusion/Orchestrator dynamic modes, home memory and skills are
        // verified native on the pinned May — supported, not planned or
        // taken over. The monitor registers as a native tool of the
        // pinned May's shell toolkit, so it rides the same native set.
        | (
            HarnessKind::May,
            Feature::SideChat
            | Feature::UsageDisplay
            | Feature::ContextWindowDisplay
            | Feature::Compact
            | Feature::Resume
            | Feature::DynamicWorkflows
            | Feature::Skills
            | Feature::Memory
            | Feature::Monitor,
        ) => Availability::Supported,
        // May's settings are a managed selection flyco writes on the
        // owner's behalf — not an arbitrary settings passthrough. Its
        // browser is likewise: the pinned daemon owns the Chrome, flyco
        // supplies the viewer and the ownership (takeover/watch/lease),
        // and the native WebRTC path stays off — one takeover set.
        (
            HarnessKind::May,
            Feature::Settings | Feature::BrowserControl,
        ) => Availability::Takeover,
        (
            HarnessKind::Devin | HarnessKind::Antigravity | HarnessKind::Pi | HarnessKind::May,
            Feature::UsageDisplay
            | Feature::ContextWindowDisplay
            | Feature::GoalMode
            | Feature::Compact
            | Feature::AutoContinueAtUsageLimit,
        )
        | (_, Feature::DynamicWorkflows | Feature::Settings)
        | (HarnessKind::ClaudeCode, Feature::Advisor | Feature::Monitor) => Availability::Planned,
        (_, Feature::SideChat) => Availability::HarnessLimitation,
        (_, Feature::RemoteControl | Feature::Resume) => Availability::Disabled,
        // Computer control joins the takeover set: one implementation
        // serves every harness, because the session's own flyco MCP
        // server carries the tools — the harness never had them.
        (_, Feature::Skills | Feature::Mcp | Feature::Memory | Feature::ComputerControl) => {
            Availability::Takeover
        }
        (_, Feature::BrowserControl) => Availability::Phase2,
    }
}

/// The full matrix, one row per [`Feature::ALL`] entry.
#[must_use]
pub fn matrix() -> Vec<HarnessFeature> {
    Feature::ALL
        .iter()
        .map(|&feature| HarnessFeature {
            feature,
            claude_code: availability(HarnessKind::ClaudeCode, feature),
            codex: availability(HarnessKind::Codex, feature),
            devin: availability(HarnessKind::Devin, feature),
            antigravity: availability(HarnessKind::Antigravity, feature),
            pi: availability(HarnessKind::Pi, feature),
            may: availability(HarnessKind::May, feature),
        })
        .collect()
}

/// How full the model's context window is.
///
/// Reported as a pair or not at all: a fill gauge needs both numbers, and a
/// harness that names only one of them tells us nothing displayable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContextWindow {
    /// Tokens currently occupying the context window.
    pub used_tokens: u64,
    /// Size of the context window in tokens.
    pub size_tokens: u64,
}

impl ContextWindow {
    /// The fill fraction in basis points (1/100 of a percent), rounded down.
    ///
    /// # Panics
    ///
    /// Panics if [`Self::size_tokens`] is zero — a zero-width context window
    /// is a harness bug, not a state the UI should render.
    #[must_use]
    pub const fn fill_basis_points(self) -> u64 {
        assert!(self.size_tokens > 0, "context window size must be positive");
        self.used_tokens * 10_000 / self.size_tokens
    }
}

/// One thing occupying the context window, as a [`ContextUsage`] lists it.
///
/// One shape for every section the harness reports — a usage category, an
/// MCP tool's schema, a memory file, an agent definition, a skill's
/// frontmatter — because each answers the same question (what is this, and
/// what does it cost) and the panel rows differ only in which list they
/// came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContextCost {
    /// What it is called: a category name, a tool, a file path, an agent
    /// type, a skill name — whatever the harness named it.
    pub name: String,
    /// Tokens it occupies.
    pub tokens: u64,
    /// Counted toward the window but not materialized in it yet — a
    /// deferred MCP tool's schema, for instance, which is summarized until
    /// it is first called.
    #[serde(default)]
    pub deferred: bool,
}

/// What the context window is spent on — the answer to `/context`.
///
/// A query answer rather than a meter: the breakdown exists only because a
/// user asked for it, so it is emitted in reply to
/// [`crate::wire::ControlToDaemon::ContextUsage`] rather than after every
/// turn. The *fill* alone is a different matter — that is
/// [`UsageReport::context`], refreshed on every completed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContextUsage {
    /// The model the window belongs to, when the harness names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The window's fill — `None` when the harness has not measured it yet
    /// (a Codex session that has not run a turn reports no token count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<ContextWindow>,
    /// The fill at which the harness compacts the window on its own, where
    /// it reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<u64>,
    /// The harness's own grouping of what fills the window — system prompt,
    /// tools, messages, and so on, in the order it reported them.
    #[serde(default)]
    pub categories: Vec<ContextCost>,
    /// MCP tool schemas held in context.
    #[serde(default)]
    pub mcp_tools: Vec<ContextCost>,
    /// Memory files held in context (Claude Code's `CLAUDE.md` tree).
    #[serde(default)]
    pub memory_files: Vec<ContextCost>,
    /// Custom agent definitions held in context.
    #[serde(default)]
    pub agents: Vec<ContextCost>,
    /// Skill frontmatter held in context.
    #[serde(default)]
    pub skills: Vec<ContextCost>,
}

/// Token and context-window accounting reported by the harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UsageReport {
    /// Input tokens consumed so far in this session.
    pub input_tokens: u64,
    /// Output tokens produced so far in this session.
    pub output_tokens: u64,
    /// Context-window fill, when the harness reports both halves of it.
    ///
    /// Codex reports `modelContextWindow` on every token-usage
    /// notification; the Claude Agent SDK only names a window size when its
    /// `result` message carries per-model usage, so this is `None` for
    /// sessions where it does not.
    pub context: Option<ContextWindow>,
    /// Cost estimate reported by the harness for this session, if any.
    pub estimated_cost: Option<Usd>,
}

/// One model a harness can run a session on, as the harness itself lists it.
///
/// Flyco never curates this: the identifiers, the names and the order are
/// the harness's own, so a model Anthropic or `OpenAI` adds tomorrow reaches
/// the picker the first time a session asks its harness what it offers.
/// [`builtin_models`] is what the picker shows before any session has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ModelOption {
    /// The identifier the harness accepts, verbatim.
    ///
    /// The Claude Agent SDK's `value` and Codex's model `id`. Passed
    /// through untouched — `default` and `claude-fable-5-1[1m]` are both
    /// things the CLI takes — because a normalized spelling would be a
    /// second vocabulary flyco would then have to translate back.
    pub id: String,
    /// What the picker shows, which is the harness's `displayName`.
    pub label: String,
    /// One line under the label, which is the harness's `description`.
    pub description: String,
    /// Whether the harness runs this one when nothing is chosen.
    ///
    /// Claude says so by naming the row `default`; Codex says so with
    /// `isDefault`. Exactly one row of a list carries it, which is what
    /// [`ModelChoice::default_of`] relies on.
    pub is_default: bool,
    /// The effort levels the model accepts, in the harness's own order.
    ///
    /// Empty for a model that accepts none — Claude's Haiku row names no
    /// effort levels at all — and an empty list is the whole answer: a
    /// picker that offered one anyway would be offering a request the
    /// harness refuses.
    pub efforts: Vec<String>,
    /// The effort the harness uses when none is chosen, where it says.
    ///
    /// Codex states one per model (`defaultReasoningEffort`); the Claude
    /// SDK does not, so this is `None` for every Claude row and the CLI's
    /// own default stands.
    pub default_effort: Option<String>,
}

/// What a session runs on: a model and, optionally, an effort.
///
/// One value rather than two fields wherever a session's model is written,
/// read or changed, because the pair is only ever meaningful together: an
/// effort names a level of a *model*, and a request that changed one
/// without the other would be asking for a combination nobody chose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ModelChoice {
    /// The model's [`id`](ModelOption::id).
    pub model: String,
    /// `None` leaves the harness's own default effort in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Why a model choice was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ModelChoiceError {
    /// The model is not in the list the harness offers.
    #[error("`{model}` is not a model this agent offers")]
    UnknownModel {
        /// What was asked for.
        model: String,
    },
    /// The model is offered but does not take this effort level.
    #[error("`{effort}` is not an effort level `{model}` accepts")]
    UnknownEffort {
        /// The model the effort was asked of.
        model: String,
        /// What was asked for.
        effort: String,
    },
}

impl ModelChoice {
    /// The choice a session opens with when the caller names none.
    ///
    /// The list's own default, with no effort: a session that did not
    /// choose a model has not chosen an effort either, and naming the
    /// harness's stated default here would freeze today's answer into the
    /// session row.
    ///
    /// # Panics
    ///
    /// Panics if `models` names no default, which is a harness that
    /// answered its own model list without saying which one it runs.
    #[must_use]
    pub fn default_of(models: &[ModelOption]) -> Self {
        let default = models
            .iter()
            .find(|model| model.is_default)
            .expect("a harness model list names exactly one default");
        Self {
            model: default.id.clone(),
            effort: None,
        }
    }

    /// Refuses a choice the list does not offer.
    ///
    /// Checked against the list rather than against a hardcoded set, so a
    /// model the harness dropped stops being accepted the moment a session
    /// reports the new list — and the refusal names the model, because
    /// "invalid model" alone tells a user nothing about which of the two
    /// halves they got wrong.
    ///
    /// # Errors
    ///
    /// Returns [`ModelChoiceError`] if the model is not in `models`, or if
    /// it is and does not accept the named effort.
    pub fn validate(&self, models: &[ModelOption]) -> Result<(), ModelChoiceError> {
        let offered = models
            .iter()
            .find(|model| model.id == self.model)
            .ok_or_else(|| ModelChoiceError::UnknownModel {
                model: self.model.clone(),
            })?;
        let Some(effort) = &self.effort else {
            return Ok(());
        };
        if offered.efforts.iter().any(|level| level == effort) {
            return Ok(());
        }
        Err(ModelChoiceError::UnknownEffort {
            model: self.model.clone(),
            effort: effort.clone(),
        })
    }
}

/// The models a harness offers before any session of the account has
/// reported its own list.
///
/// JSON documents rather than Rust literals, and they are the real lists as
/// the installed harnesses answered them: the picker has to show something
/// the first time an account is linked, and a list written out as Rust would
/// be a place for a stale identifier to hide behind a compiling expression.
/// A session that reports its harness's own list replaces this for that
/// account.
///
/// # Panics
///
/// Panics if a document does not parse, which is this crate's own data being
/// malformed rather than anything a caller did.
#[must_use]
pub fn builtin_models(harness: HarnessKind) -> Vec<ModelOption> {
    let document = match harness {
        HarnessKind::ClaudeCode => include_str!("../models/claude_code.json"),
        HarnessKind::Codex => include_str!("../models/codex.json"),
        HarnessKind::Devin => include_str!("../models/devin.json"),
        HarnessKind::Antigravity => include_str!("../models/antigravity.json"),
        // Pi and May have no native account or native model list — their
        // sessions name a linked model account's catalog instead — so
        // there is nothing built in to return.
        HarnessKind::Pi | HarnessKind::May => return Vec::new(),
    };
    serde_json::from_str(document).expect("a built-in model list parses")
}

/// Request body of `PUT /v1/sessions/{id}/models`.
///
/// What a session's daemon reports once its harness has answered what it
/// offers. Recorded against the account rather than the session, because
/// the list is a fact about the harness build the account runs on and the
/// composer needs it before any session of the next one exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ReportModels {
    /// Every model the harness listed, in its own order.
    pub models: Vec<ModelOption>,
}

/// A credential accepted when linking a Claude Code or Codex account.
///
/// Each variant determines its harness, so the wire format cannot pair a
/// Claude credential with Codex or vice versa. Secret fields are deliberately
/// omitted from [`Debug`](core::fmt::Debug).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HarnessCredentialInput {
    /// Long-lived Claude subscription token produced by `claude setup-token`.
    ClaudeSetupToken {
        /// Value printed by `claude setup-token`.
        token: String,
    },
    /// Anthropic API key used by Claude Code.
    ClaudeApiKey {
        /// Value for `ANTHROPIC_API_KEY`.
        key: String,
    },
    /// `OpenAI` API key used by Codex.
    CodexApiKey {
        /// Value for `OPENAI_API_KEY`.
        key: String,
    },
    /// A Claude subscription obtained through the OAuth code flow.
    ///
    /// The pair the flow yields rather than a single token: the access
    /// token is what a session's machine runs the agent under, and the
    /// refresh token is what keeps a linked account working past the
    /// access token's lifetime without the user pasting anything again.
    ClaudeOauth {
        /// The bearer token a session's machine provisions as
        /// `.credentials.json`, until it expires.
        access_token: String,
        /// Redeemed for a new pair once the access token is near its end.
        refresh_token: String,
        /// When the access token stops working, seconds since the Unix
        /// epoch.
        expires_at_unix: u64,
    },
    /// A Devin API key — the `windsurf_api_key` `devin auth login` writes
    /// into `credentials.toml`.
    DevinApiKey {
        /// The credential Devin's API server accepts: a `devi…` key or a
        /// `devin-session-token$…` session token.
        key: String,
    },
    /// A Gemini API key used by Antigravity CLI (`gemini-api-key` auth method).
    AntigravityApiKey {
        /// Value for `GEMINI_API_KEY`.
        key: String,
    },
}

impl core::fmt::Debug for HarnessCredentialInput {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let kind = match self {
            Self::ClaudeSetupToken { .. } => "claude_setup_token",
            Self::ClaudeApiKey { .. } => "claude_api_key",
            Self::CodexApiKey { .. } => "codex_api_key",
            Self::ClaudeOauth { .. } => "claude_oauth",
            Self::DevinApiKey { .. } => "devin_api_key",
            Self::AntigravityApiKey { .. } => "antigravity_api_key",
        };
        f.debug_struct("HarnessCredentialInput")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

impl HarnessCredentialInput {
    /// Harness this credential can authenticate.
    #[must_use]
    pub const fn harness(&self) -> HarnessKind {
        match self {
            Self::ClaudeSetupToken { .. }
            | Self::ClaudeApiKey { .. }
            | Self::ClaudeOauth { .. } => HarnessKind::ClaudeCode,
            Self::CodexApiKey { .. } => HarnessKind::Codex,
            Self::DevinApiKey { .. } => HarnessKind::Devin,
            Self::AntigravityApiKey { .. } => HarnessKind::Antigravity,
        }
    }

    /// Secret carried by this credential.
    #[must_use]
    pub fn secret(&self) -> &str {
        match self {
            Self::ClaudeSetupToken { token } => token,
            Self::ClaudeApiKey { key }
            | Self::CodexApiKey { key }
            | Self::DevinApiKey { key }
            | Self::AntigravityApiKey { key } => key,
            Self::ClaudeOauth { access_token, .. } => access_token,
        }
    }
}

/// Request to link a Claude Code, Codex, Devin, or Antigravity account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct LinkHarnessAccount {
    /// User-facing name that distinguishes this credential from another.
    ///
    /// Required for credential kinds that carry no identity — an
    /// Anthropic or `OpenAI` key opens no account lookup, so the caller
    /// names it. Ignored for `devin_api_key`: linking asks Devin's
    /// `/v3/self` who the key belongs to and labels the account with the
    /// vendor's own answer, so a Devin label is never the caller's to
    /// choose.
    pub label: Option<String>,
    /// Authentication material, tagged with the mode that consumes it.
    pub credential: HarnessCredentialInput,
}

/// Response of `POST /v1/harness-accounts/claude/oauth/start`.
///
/// The PKCE verifier never appears here: it stays in the control plane's
/// key-value store for the ten minutes the attempt lives, and the browser
/// carries only the opaque attempt id that names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ClaudeOauthStart {
    /// Names the verifier and `state` the completion must be redeemed
    /// against.
    pub attempt_id: ClaudeOauthAttemptId,
    /// Fully-formed `https://claude.ai/oauth/authorize` URL to open.
    pub authorize_url: String,
}

/// Request body of `POST /v1/harness-accounts/claude/oauth/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CompleteClaudeOauth {
    /// The attempt this code belongs to, from [`ClaudeOauthStart`].
    pub attempt_id: ClaudeOauthAttemptId,
    /// What Anthropic showed the user, which is `CODE#STATE` — the bare
    /// code alone is accepted too, because a user who selects only the
    /// first half of it has still supplied everything the exchange needs.
    pub code: String,
}

/// Response of `POST /v1/harness-accounts/devin/oauth/start`.
///
/// The PKCE verifier never appears here: it stays in the control plane's
/// key-value store for the ten minutes the attempt lives, and the browser
/// carries only the opaque attempt id that names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DevinOauthStart {
    /// Names the verifier the completion must be redeemed against.
    pub attempt_id: DevinOauthAttemptId,
    /// Fully-formed `https://app.devin.ai/auth/cli/continue` URL to open.
    /// It is the CLI's manual flow, so after sign-in the page shows the
    /// code rather than redirecting anywhere.
    pub authorize_url: String,
}

/// Request body of `POST /v1/harness-accounts/devin/oauth/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CompleteDevinOauth {
    /// The attempt this code belongs to, from [`DevinOauthStart`].
    pub attempt_id: DevinOauthAttemptId,
    /// The authorization code Devin's page shows after sign-in, as the
    /// user copied it.
    pub code: String,
}

/// A Claude or Codex account the user has linked, as `GET
/// /v1/harness-accounts` lists it.
///
/// No representation of an account carries its credential; the sealed value
/// leaves the control plane only when it is provisioned onto a session machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct HarnessAccountView {
    /// Identifier.
    pub id: HarnessAccountId,
    /// Which harness this account drives.
    pub harness: HarnessKind,
    /// Account name as the vendor reports it, so the user can tell two
    /// linked accounts apart.
    pub label: String,
    /// When it was linked, seconds since the Unix epoch.
    pub linked_at_unix: u64,
    /// When the stored credential expires, when the vendor states a
    /// lifetime.
    pub expires_at_unix: Option<u64>,
    /// The unified model account this row projects, when it is one.
    ///
    /// Set only on a Codex row that names a linked `ChatGPT` account rather
    /// than carrying a credential of its own: the account's grant is the
    /// session's credential, renewed centrally, and its linkage is managed
    /// under Models, not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_account_id: Option<ModelAccountId>,
    /// The models a session on this account may run on.
    ///
    /// What the account's last session reported its harness offers, and
    /// [`builtin_models`] until one has. Carried on the account rather than
    /// asked for separately because the composer picks a model *while*
    /// choosing which account to open the session on, and a second request
    /// per account would be a picker that renders after the form it belongs
    /// to.
    pub models: Vec<ModelOption>,
    /// How much of this account's plan is spent, read from the vendor
    /// while answering this request.
    ///
    /// Carried on the account for the same reason [`Self::models`] is —
    /// Settings reads the account and nothing else — and it is what the
    /// settings row draws its bars from. Never a stored reading: a plan
    /// moves whether or not flyco is watching, so anything but a live one
    /// is a number that was true once and is drawn as if it were true now.
    pub usage: PlanUsage,
}

/// What flyco can say about one account's plan right now.
///
/// Three outcomes, and they are not interchangeable: a plan flyco read, a
/// credential with no plan behind it, and a vendor that would not answer.
/// Drawing the last two as an empty set of windows is what made a dead
/// plan look like an untouched one — so the state is on the wire and the
/// UI says which of the three it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlanUsage {
    /// The windows the vendor stated, as of this request.
    ///
    /// Empty when the vendor answered and named no window, which is a
    /// plan with nothing to draw rather than a failure to read one.
    Windows {
        /// Every window the vendor stated, in no particular order; the UI
        /// sorts them by
        /// [`window_minutes`](crate::wire::UsageWindow::window_minutes).
        windows: Vec<crate::wire::UsageWindow>,
    },
    /// There is no plan behind this credential.
    ///
    /// An API key bills per token and has no rolling window, so there is
    /// nothing to read and nothing to draw.
    Unmetered,
    /// The vendor could not be read, and why.
    ///
    /// The plan is whatever it was; flyco simply does not know it, and
    /// says so rather than drawing a ring at zero.
    Unavailable {
        /// What went wrong, in the vendor's own words where it gave any.
        reason: String,
    },
}

impl PlanUsage {
    /// The windows to draw, and none where there is nothing to say.
    #[must_use]
    pub fn windows(&self) -> &[crate::wire::UsageWindow] {
        match self {
            Self::Windows { windows } => windows,
            Self::Unmetered | Self::Unavailable { .. } => &[],
        }
    }
}

/// Request body of `POST /v1/sessions/{id}/usage-limit`.
///
/// The one fact a session's daemon holds that stops it working: the
/// harness refused a turn because a window of the account's plan is spent.
/// The only plan reading the daemon files at all — the rings are read from
/// the vendor by the control plane ([`PlanUsage`]), and this is not a
/// reading but an event: it pauses the session and schedules its return.
///
/// The control plane refuses a window that names no reset: the whole of
/// what it does with this is stop the machine until a stated instant, and
/// there is nothing to schedule around a limit with no end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UsageLimitHit {
    /// The window that struck, as the harness reported it.
    pub window: crate::wire::UsageWindow,
}

/// A normalized event extracted from either harness's native stream.
///
/// The daemon translates Claude Code stream-json / Codex `item/*`
/// notifications into this shape; everything upstream (relay, transcript
/// store, frontend) consumes only this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    /// A turn began processing a user message.
    TurnStarted {
        /// Harness-native turn identifier.
        turn_id: String,
    },
    /// Incremental assistant text.
    AssistantDelta {
        /// Harness-native turn identifier.
        turn_id: String,
        /// The appended text fragment.
        text: String,
    },
    /// A tool call started.
    ToolStarted {
        /// Harness-native turn identifier.
        turn_id: String,
        /// Harness-native identifier of this tool invocation.
        call_id: String,
        /// Tool name as the harness reports it.
        tool: String,
        /// Tool input as the harness reports it.
        input: serde_json::Value,
    },
    /// A tool call finished.
    ToolCompleted {
        /// Harness-native turn identifier.
        turn_id: String,
        /// Harness-native identifier of this tool invocation.
        call_id: String,
        /// Whether the tool reported success.
        ok: bool,
    },
    /// The turn finished.
    TurnCompleted {
        /// Harness-native turn identifier.
        turn_id: String,
        /// Usage after this turn.
        usage: UsageReport,
    },
    /// The harness reported a fatal error for this turn.
    TurnFailed {
        /// Harness-native turn identifier.
        turn_id: String,
        /// Human-readable error from the harness.
        error: String,
    },
    /// The harness hit its account usage limit and is waiting for reset.
    ///
    /// The window is carried rather than a bare reset time because the
    /// conversation has to say *which* limit stopped it: "the 5-hour window
    /// is spent, it turns over at 14:20" is something a reader can act on,
    /// and "rate limited" is not. A window whose
    /// [`resets_at_unix`](crate::wire::UsageWindow::resets_at_unix) is
    /// `None` is a limit flyco cannot see the end of — it is still worth
    /// putting in the transcript, and it is not something a pause can be
    /// scheduled around.
    UsageLimited {
        /// The window that struck, as the harness reported it.
        window: crate::wire::UsageWindow,
    },
    /// The harness compacted the conversation context successfully.
    ContextCompacted,
    /// The harness could not compact the conversation context.
    ContextCompactionFailed {
        /// Harness-reported reason.
        error: String,
    },
    /// Output the harness produced outside the model's conversation.
    ///
    /// A local slash command's answer (`/usage` and friends are answered
    /// by the CLI itself, never reaching the API), or the text of a
    /// synthetic message that never streamed deltas. Rendered as a
    /// transcript block of its own rather than merged into a turn's prose,
    /// because it is not the model answering — the harness printed it.
    LocalCommandOutput {
        /// What the harness printed, as Markdown.
        content: String,
    },
    /// The harness's answer to
    /// [`crate::wire::ControlToDaemon::ContextUsage`]: what the context
    /// window is spent on.
    ContextUsage {
        /// The breakdown.
        usage: ContextUsage,
    },
    /// A May session's modes changed — plan state, execution mode,
    /// Truman, memory or unattended approvals.
    ///
    /// State rather than conversation, like the model catalog: the
    /// newest snapshot wins and it is what both clients' mode
    /// controls show as in effect — including changes made outside
    /// flyco's own `/modes` verbs, which a `runtime.changed` frame
    /// reports the same way. Never rendered as transcript text: it
    /// carries settings, not words.
    MayModes {
        /// The modes now in effect.
        state: crate::may::MayModes,
    },
    /// Part of a May session's work surface changed — its background
    /// jobs, task list, repositories or swarm board.
    ///
    /// Payload-free by design: the shared event stream fans this out to
    /// every attached client, so it names the section that moved and a
    /// client showing it re-reads through the private action channel.
    /// Never rendered as transcript text — it carries no words.
    MayWorkChanged {
        /// Which section moved (`all` on a reconnect — any panel may be
        /// stale).
        section: crate::may::MayWorkSection,
    },
    /// The session rewound — a recorded marker only: no chat text,
    /// tool content, private data, entry ids or drafts ride it, so the
    /// event may be logged without leaking the prompt it took.
    MayRewound {
        /// How many user prompts survived the rewind.
        retained_prompts: u64,
    },
    /// The May event stream reported a replay gap — the daemon's first
    /// frame after a resubscribe carries no cursor and the frames
    /// between are gone. The driver restored the committed history:
    /// like `MayRewound` the conversation before this marker is the
    /// store's, but no rewind happened — no draft, approval or
    /// attachment side effect rides it.
    MayHistorySynced {
        /// How many user prompts the committed history holds.
        retained_prompts: u64,
    },
    /// Part of a May session's question surface changed — a request
    /// arrived, one resolved, or the last cleared.
    ///
    /// Payload-free by design like `MayWorkChanged`: the shared event
    /// stream fans this out to every attached client, so it carries
    /// only the count — never a question, a section or an answer — and
    /// a client showing the form re-reads through the private action
    /// channel. Never rendered as transcript text.
    MayQuestionsChanged {
        /// Requests outstanding — `0` when the last resolved.
        pending: u32,
    },
}

#[cfg(test)]
mod tests {
    use super::{
        Availability, ContextWindow, Feature, HarnessEvent, HarnessKind, ModelChoice,
        ModelChoiceError, ModelOption, UsageReport, availability, builtin_models, matrix,
    };
    use crate::may::MayWorkSection;
    use crate::money::Usd;

    #[test]
    fn context_fill_is_exact() {
        let window = ContextWindow {
            used_tokens: 50_000,
            size_tokens: 200_000,
        };
        assert_eq!(window.fill_basis_points(), 2_500);
    }

    #[test]
    #[should_panic(expected = "context window size must be positive")]
    fn a_zero_width_context_window_is_a_bug() {
        let _ = ContextWindow {
            used_tokens: 1,
            size_tokens: 0,
        }
        .fill_basis_points();
    }

    #[test]
    fn a_harness_without_a_context_gauge_reports_none() {
        let event = HarnessEvent::TurnCompleted {
            turn_id: "t-1".to_owned(),
            usage: UsageReport {
                input_tokens: 12,
                output_tokens: 34,
                context: None,
                estimated_cost: Some(Usd::from_cents(7)),
            },
        };
        let json = serde_json::to_value(&event).expect("serialize");
        assert_eq!(json["type"], "turn_completed");
        assert!(json["usage"]["context"].is_null());
        let back: HarnessEvent = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, event);
    }

    /// May's browser rides the takeover path — flyco's viewer owns the
    /// stream — while every other harness stays Phase2.
    #[test]
    fn may_browser_is_a_takeover_and_the_rest_stay_phase2() {
        assert_eq!(
            availability(HarnessKind::May, Feature::BrowserControl),
            Availability::Takeover
        );
        for harness in [
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::Devin,
            HarnessKind::Antigravity,
            HarnessKind::Pi,
        ] {
            assert_eq!(
                availability(harness, Feature::BrowserControl),
                Availability::Phase2,
                "{harness:?}"
            );
        }
    }

    #[test]
    fn the_matrix_covers_every_feature_once() {
        let rows = matrix();
        assert_eq!(rows.len(), Feature::ALL.len());
        for (row, &feature) in rows.iter().zip(Feature::ALL) {
            assert_eq!(row.feature, feature);
            assert_eq!(
                row.claude_code,
                availability(HarnessKind::ClaudeCode, feature)
            );
            assert_eq!(row.codex, availability(HarnessKind::Codex, feature));
            assert_eq!(row.devin, availability(HarnessKind::Devin, feature));
            assert_eq!(
                row.antigravity,
                availability(HarnessKind::Antigravity, feature)
            );
            assert_eq!(row.pi, availability(HarnessKind::Pi, feature));
            assert_eq!(row.may, availability(HarnessKind::May, feature));
        }
    }

    #[test]
    fn verified_capabilities_are_supported() {
        for feature in [
            Feature::UsageDisplay,
            Feature::ContextWindowDisplay,
            Feature::GoalMode,
            Feature::AutoMode,
            Feature::Compact,
            Feature::BackgroundTasks,
            Feature::AutoContinueAtUsageLimit,
        ] {
            assert_eq!(
                availability(HarnessKind::ClaudeCode, feature),
                Availability::Supported
            );
            assert_eq!(
                availability(HarnessKind::Codex, feature),
                Availability::Supported
            );
            for acp_harness in [HarnessKind::Devin, HarnessKind::Antigravity] {
                assert_eq!(
                    availability(acp_harness, feature),
                    if feature == Feature::BackgroundTasks || feature == Feature::AutoMode {
                        Availability::Supported
                    } else {
                        Availability::Planned
                    }
                );
            }
        }
        assert_eq!(
            availability(HarnessKind::Codex, Feature::Advisor),
            Availability::NotApplicable
        );
        assert_eq!(
            availability(HarnessKind::Antigravity, Feature::Advisor),
            Availability::NotApplicable
        );
        assert_eq!(
            availability(HarnessKind::ClaudeCode, Feature::Skills),
            Availability::Takeover
        );
        assert_eq!(
            availability(HarnessKind::Antigravity, Feature::Mcp),
            Availability::Takeover
        );
        assert_eq!(
            availability(HarnessKind::ClaudeCode, Feature::Resume),
            Availability::Disabled
        );
        assert_eq!(
            availability(HarnessKind::ClaudeCode, Feature::SideChat),
            Availability::HarnessLimitation
        );
        // Pi has no auto-approving mode to spell; May spells one and
        // flyco policy keeps it off — two different answers.
        assert_eq!(
            availability(HarnessKind::Pi, Feature::AutoMode),
            Availability::NotApplicable
        );
        assert_eq!(
            availability(HarnessKind::May, Feature::AutoMode),
            Availability::Disabled
        );
        // The gateway harnesses promise only what flyco owns itself.
        for gateway_harness in [HarnessKind::Pi, HarnessKind::May] {
            assert_eq!(
                availability(gateway_harness, Feature::Mcp),
                Availability::Takeover
            );
        }
    }

    #[test]
    fn may_capabilities_contrast_the_other_harnesses() {
        // May's side channel makes its daemon's verbs real: the side
        // question, the usage report, the window breakdown and
        // compaction are shipped, not promised.
        for feature in [
            Feature::SideChat,
            Feature::UsageDisplay,
            Feature::ContextWindowDisplay,
            Feature::Compact,
        ] {
            assert_eq!(
                availability(HarnessKind::May, feature),
                Availability::Supported,
                "{feature:?}"
            );
        }
        // May's own resume, dynamic modes, skills and memory are
        // verified native — while the same axes stay promised or
        // owned on the other harnesses.
        for feature in [
            Feature::Resume,
            Feature::DynamicWorkflows,
            Feature::Skills,
            Feature::Memory,
        ] {
            assert_eq!(
                availability(HarnessKind::May, feature),
                Availability::Supported,
                "{feature:?}"
            );
        }
        for other in [
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::Devin,
            HarnessKind::Antigravity,
            HarnessKind::Pi,
        ] {
            assert_ne!(
                availability(other, Feature::Resume),
                Availability::Supported,
                "{other:?} resume is not May's"
            );
            assert_eq!(
                availability(other, Feature::DynamicWorkflows),
                Availability::Planned,
                "{other:?} workflows stay promised"
            );
            assert_eq!(
                availability(other, Feature::Settings),
                Availability::Planned,
                "{other:?} settings stay promised"
            );
        }
        assert_eq!(
            availability(HarnessKind::May, Feature::Settings),
            Availability::Takeover
        );
        assert_eq!(
            availability(HarnessKind::May, Feature::Monitor),
            Availability::Supported
        );
        assert_eq!(
            availability(HarnessKind::May, Feature::ComputerControl),
            Availability::Takeover
        );
        assert_eq!(
            availability(HarnessKind::Pi, Feature::Compact),
            Availability::Planned
        );
    }

    #[test]
    fn every_built_in_list_parses_and_names_one_default() {
        for harness in [
            HarnessKind::ClaudeCode,
            HarnessKind::Codex,
            HarnessKind::Devin,
            HarnessKind::Antigravity,
        ] {
            let models = builtin_models(harness);
            assert!(!models.is_empty(), "{harness:?} lists no models");
            let defaults = models.iter().filter(|model| model.is_default).count();
            assert_eq!(defaults, 1, "{harness:?} must name exactly one default");
            for model in &models {
                assert_ne!(model.id, "");
                assert_ne!(model.label, "");
                assert_ne!(model.description, "");
            }
        }
        // Pi and May have no native list — their models come from the
        // linked account's provider catalog.
        for harness in [HarnessKind::Pi, HarnessKind::May] {
            assert_eq!(
                builtin_models(harness),
                Vec::<ModelOption>::new(),
                "{harness:?}"
            );
        }
    }

    #[test]
    fn a_session_that_chose_nothing_opens_on_the_harnesss_default() {
        let claude = ModelChoice::default_of(&builtin_models(HarnessKind::ClaudeCode));
        assert_eq!(claude.model, "default");
        // No effort: not choosing a model is not choosing an effort either,
        // and the harness's own default stands.
        assert_eq!(claude.effort, None);
        let codex = ModelChoice::default_of(&builtin_models(HarnessKind::Codex));
        assert_eq!(codex.model, "gpt-5.6-terra");
        let agy = ModelChoice::default_of(&builtin_models(HarnessKind::Antigravity));
        assert_eq!(agy.model, "gemini-4-neon");
        assert_eq!(agy.effort, None);
    }

    #[test]
    #[should_panic(expected = "a harness model list names exactly one default")]
    fn a_model_list_with_no_default_is_a_harness_bug() {
        let _ = ModelChoice::default_of(&[]);
    }

    #[test]
    fn a_choice_is_refused_against_the_list_that_does_not_offer_it() {
        let models = builtin_models(HarnessKind::ClaudeCode);
        assert_eq!(
            ModelChoice {
                model: "sonnet".to_owned(),
                effort: Some("high".to_owned()),
            }
            .validate(&models),
            Ok(())
        );
        assert_eq!(
            ModelChoice {
                model: "gpt-5.6-terra".to_owned(),
                effort: None,
            }
            .validate(&models),
            Err(ModelChoiceError::UnknownModel {
                model: "gpt-5.6-terra".to_owned(),
            })
        );
        // Haiku names no effort levels, so every effort is one it refuses.
        assert_eq!(
            ModelChoice {
                model: "haiku".to_owned(),
                effort: Some("low".to_owned()),
            }
            .validate(&models),
            Err(ModelChoiceError::UnknownEffort {
                model: "haiku".to_owned(),
                effort: "low".to_owned(),
            })
        );
    }

    #[test]
    fn a_choice_without_an_effort_omits_it_rather_than_sending_null() {
        let json = serde_json::to_string(&ModelChoice {
            model: "opus".to_owned(),
            effort: None,
        })
        .expect("serialize");
        assert_eq!(json, r#"{"model":"opus"}"#);
    }

    #[test]
    fn a_model_option_round_trips() {
        let option = ModelOption {
            id: "gpt-5.5".to_owned(),
            label: "GPT-5.5".to_owned(),
            description: "Proven previous-generation model for coding and general work.".to_owned(),
            is_default: false,
            efforts: vec!["low".to_owned(), "medium".to_owned()],
            default_effort: Some("medium".to_owned()),
        };
        let json = serde_json::to_value(&option).expect("serialize");
        assert_eq!(json["is_default"], false);
        assert_eq!(json["default_effort"], "medium");
        let back: ModelOption = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, option);
    }

    #[test]
    fn may_work_changed_serializes_its_exact_tag() {
        // The GUI's hand-typed `wire.ts` union mirrors this spelling —
        // drift between them drops every work invalidation silently.
        let json = serde_json::to_value(&HarnessEvent::MayWorkChanged {
            section: MayWorkSection::Repositories,
        })
        .expect("serialize");
        assert_eq!(json["type"], "may_work_changed");
        assert_eq!(json["section"], "repositories");
        let back: HarnessEvent = serde_json::from_value(json).expect("deserialize");
        assert!(matches!(
            back,
            HarnessEvent::MayWorkChanged {
                section: MayWorkSection::Repositories,
            }
        ));
    }

    #[test]
    fn may_questions_changed_serializes_its_exact_tag() {
        // The GUI's hand-typed `wire.ts` union mirrors this spelling —
        // drift between them drops every questions invalidation.
        let json = serde_json::to_value(&HarnessEvent::MayQuestionsChanged { pending: 2 })
            .expect("serialize");
        assert_eq!(json["type"], "may_questions_changed");
        assert_eq!(json["pending"], 2);
        let back: HarnessEvent = serde_json::from_value(json).expect("deserialize");
        assert!(matches!(
            back,
            HarnessEvent::MayQuestionsChanged { pending: 2 }
        ));
    }

    #[test]
    fn the_devin_builtin_list_defaults_to_swe_2_1() {
        let models = builtin_models(HarnessKind::Devin);
        let default = models
            .iter()
            .find(|model| model.is_default)
            .expect("one default");
        assert_eq!(default.id, "swe-2-1-medium");
        assert_eq!(default.label, "SWE-2.1");
        assert_eq!(
            default.efforts,
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(default.default_effort.as_deref(), Some("medium"));
    }
}
