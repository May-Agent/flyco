//! Sleep state and scheduled tasks — the daemon-wide automation sheet.
//!
//! `Sleep` mirrors `/sleep` and `/sleep off` for the whole daemon; the
//! `Schedules` sheet lists only the scheduled tasks the attached session
//! created, bound to the profile it actually lives in — never the
//! in-session checklist `/tasks` manipulates. Every mutation signs the
//! exact listing reviewed; a stale revision is a refusal, not a write.

use serde::{Deserialize, Serialize};

/// One scheduled task's script: the inline text or the path it runs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayScript {
    /// The script text, exactly as it runs.
    Inline {
        /// The script contents.
        text: String,
    },
    /// A script the task runner reads from the machine.
    Path {
        /// The path May resolves when the task runs.
        path: String,
    },
}

impl std::fmt::Debug for MayScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inline { .. } => f.write_str("MayScript::Inline(..)"),
            Self::Path { .. } => f.write_str("MayScript::Path(..)"),
        }
    }
}

/// How a scheduled task fires: once at a timestamp, on a cron
/// expression, on a named daemon event, or through a signed webhook.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayScheduleTrigger {
    /// A single run at a fixed UTC timestamp.
    Once {
        /// The `runAtUtc` timestamp May accepts.
        at: String,
    },
    /// A recurring UTC cron schedule.
    Cron {
        /// The `cronUtc` expression May accepts.
        expression: String,
    },
    /// Fires when the daemon emits the named event.
    Event {
        /// The `eventName` May accepts, such as `chat.turn.completed`.
        name: String,
    },
    /// Fires on an HTTP delivery to the minted webhook path. A webhook
    /// never names a scheme: May derives it from the header.
    Webhook {
        /// Signed-delivery requirement, when the task has one.
        signature: Option<MayWebhookSignature>,
    },
}

/// A webhook signature requirement: the NAME of a stored secret and the
/// request header carrying the signature — never a secret value, and
/// never a caller-supplied scheme (May reads the header).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayWebhookSignature {
    /// The `/secret` name holding the signature key.
    pub secret: String,
    /// The delivery header the signature arrives in.
    pub header: String,
}

impl std::fmt::Debug for MayScheduleTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Once { .. } => "MayScheduleTrigger::Once(..)",
            Self::Cron { .. } => "MayScheduleTrigger::Cron(..)",
            Self::Event { .. } => "MayScheduleTrigger::Event(..)",
            Self::Webhook { .. } => "MayScheduleTrigger::Webhook(..)",
        })
    }
}

/// A scheduled task's draft — the fields a create or edit writes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayScheduleDraft {
    /// The task's display name.
    pub name: String,
    /// What fires it.
    pub trigger: MayScheduleTrigger,
    /// What runs.
    pub script: MayScript,
    /// One run's time budget in seconds.
    pub timeout_secs: u32,
    /// Whether the run may reach the network.
    pub needs_network: bool,
}

impl std::fmt::Debug for MayScheduleDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A draft is untrusted text — never printed.
        f.write_str("MayScheduleDraft(..)")
    }
}

/// A change to the schedules listing — every arm names the opaque
/// target the listing issued, never a raw task id.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayScheduleChange {
    /// Create a task from a fresh draft — it lands unapproved.
    Create {
        /// The complete draft.
        draft: MayScheduleDraft,
    },
    /// Edit name, script, timeout or the existing trigger's own time
    /// fields — never the script kind or trigger kind.
    Edit {
        /// The listing's opaque target.
        target: String,
        /// The new name.
        name: String,
        /// The new script — same kind as the listed one.
        script: MayScript,
        /// The new run budget.
        timeout_secs: u32,
        /// The trigger's new time field: `runAt` for a `once` trigger,
        /// `cronExpression` for `cron`; absent for event and webhook.
        time: Option<String>,
    },
    /// Enable or pause a task.
    Enable {
        /// The listing's opaque target.
        target: String,
        /// The new enabled state.
        enabled: bool,
    },
    /// Approve a task whose listed script was reviewed in full.
    Approve {
        /// The listing's opaque target.
        target: String,
    },
    /// Run a task now — only ever an approved one.
    Run {
        /// The listing's opaque target.
        target: String,
    },
    /// Delete a task.
    Remove {
        /// The listing's opaque target.
        target: String,
    },
}

impl std::fmt::Debug for MayScheduleChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create { .. } => f.write_str("MayScheduleChange::Create(..)"),
            Self::Edit { .. } => f.write_str("MayScheduleChange::Edit(..)"),
            Self::Enable { enabled, .. } => f
                .debug_struct("MayScheduleChange::Enable")
                .field("target", &"..")
                .field("enabled", enabled)
                .finish(),
            Self::Approve { .. } => f.write_str("MayScheduleChange::Approve(..)"),
            Self::Run { .. } => f.write_str("MayScheduleChange::Run(..)"),
            Self::Remove { .. } => f.write_str("MayScheduleChange::Remove(..)"),
        }
    }
}

/// The outcome of a scheduled task's last run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayRunStatus {
    /// Still running.
    Running,
    /// Finished cleanly.
    Success,
    /// Exited nonzero or errored.
    Failed,
    /// Interrupted before finishing.
    Interrupted,
}

/// One scheduled task row as the sheet lists it — the opaque target is
/// what every change names; the draft echoes what was listed, including
/// the full script an approve reviews.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MaySchedule {
    /// Opaque identity bound to this open and row.
    pub target: String,
    /// The task's draft — name, trigger, script, budget and network.
    pub draft: MayScheduleDraft,
    /// Whether it is enabled.
    pub enabled: bool,
    /// Whether its script was approved.
    pub approved: bool,
    /// When the last run started.
    pub last_run_at: Option<String>,
    /// How the last run ended.
    pub last_run_status: Option<MayRunStatus>,
    /// What the last run printed, shown on selection.
    pub last_run_output: Option<String>,
}

impl std::fmt::Debug for MaySchedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaySchedule")
            .field("target", &"..")
            .field("enabled", &self.enabled)
            .field("approved", &self.approved)
            .field("last_run_status", &self.last_run_status)
            .finish_non_exhaustive()
    }
}

/// The webhook delivery address of one task — returned only by an
/// explicit reveal, never cached by the caller.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayWebhook {
    /// The opaque target the reveal signed.
    pub target: String,
    /// The local path deliveries post to.
    pub path: String,
    /// The full internet-facing URL while Funnel exposes webhooks.
    pub public_url: Option<String>,
}

impl std::fmt::Debug for MayWebhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MayWebhook")
            .field("target", &"..")
            .field("path", &"..")
            .field("public_url", &"..")
            .finish()
    }
}
