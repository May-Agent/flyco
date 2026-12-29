//! Private May activity. An unavailable source is distinct from a successful
//! read with no matching rows. Only the summary is written to a bug report.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// A single session's slice of May's recent activity windows.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayDiagnostics {
    /// Exportable counters and daemon health, without log entries.
    pub report: MayBugReport,
    /// Model calls, newest first.
    pub requests: Option<Vec<MayRequestLog>>,
    /// Sandbox network policy decisions, newest first.
    pub network: Option<Vec<MayNetworkLog>>,
    /// Notification delivery records, newest first.
    pub notifications: Option<Vec<MayDeliveryLog>>,
}

impl std::fmt::Debug for MayDiagnostics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayDiagnostics(private)")
    }
}

/// The complete allowlist for local report downloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayBugReport {
    /// Snapshot time in seconds since the Unix epoch.
    pub captured_at: i64,
    /// Relay protocol version.
    pub wire_version: u32,
    /// Health of the May daemon, when reachable.
    pub health: Option<MayHealth>,
    /// Recent requests in this session, not May's home-wide cache totals.
    pub requests: Option<MayRequestStats>,
    /// Recent outbound decisions.
    pub network: Option<MayNetworkStats>,
    /// Recent mailbox delivery states.
    pub notifications: Option<MayDeliveryStats>,
}

/// Daemon and search index health. No listener address or raw error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayHealth {
    /// Whether the daemon reports healthy.
    pub ok: bool,
    /// Running executable's build identifier.
    pub build: String,
    /// Search entries awaiting indexing.
    pub pending: u64,
    /// Whether the last indexing attempt failed.
    pub index_failed: bool,
}

/// Aggregates over the returned model calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayRequestStats {
    /// Number of requests.
    pub count: usize,
    /// Requests that did not succeed.
    pub failed: usize,
    /// Mean latency in milliseconds, absent for an empty window.
    pub average_ms: Option<u64>,
    /// Reported prompt tokens, absent if nobody reported usage.
    pub prompt_tokens: Option<u64>,
    /// Reported cache reads.
    pub cache_read_tokens: Option<u64>,
    /// Reported cache writes.
    pub cache_write_tokens: Option<u64>,
}

/// Counts of May's sandbox decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayNetworkStats {
    /// Requests allowed.
    pub allowed: usize,
    /// Requests denied.
    pub denied: usize,
}

/// Counts by delivery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MayDeliveryStats {
    /// Waiting for delivery.
    pub pending: usize,
    /// Delivery succeeded.
    pub delivered: usize,
    /// Delivery failed.
    pub failed: usize,
}

/// A model call without prompt, response or upstream error text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MayRequestLog {
    /// When the request ran.
    pub timestamp: String,
    /// Catalog model, absent for an unrecognized selector.
    pub model: Option<String>,
    /// Wall time in milliseconds.
    pub elapsed_ms: u64,
    /// Success flag.
    pub ok: bool,
    /// Cache refresh only.
    pub keep_warm: bool,
    /// Prompt tokens.
    pub prompt_tokens: Option<u32>,
    /// Completion tokens.
    pub completion_tokens: Option<u32>,
    /// Total tokens reported.
    pub total_tokens: Option<u32>,
    /// Read from the prompt cache.
    pub cache_read_tokens: Option<u32>,
    /// Written to the prompt cache.
    pub cache_write_tokens: Option<u32>,
    /// The model's context capacity.
    pub context_window: Option<u32>,
}

/// Which May operation requested the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayNetworkSource {
    /// Conversation.
    Chat,
    /// One-shot command.
    Exec,
    /// Local scheduled task.
    TaskLocal,
    /// Local validation.
    TaskValidationLocal,
    /// Remote scheduled task.
    TaskRemote,
    /// Container scheduled task.
    TaskContainer,
    /// Validation in a container.
    TaskValidationContainer,
}

/// A session network decision. URLs, credentials and raw reasons are excluded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MayNetworkLog {
    /// When the decision was made.
    pub timestamp: String,
    /// Host only, absent if the original value was not a host.
    pub domain: Option<String>,
    /// Destination port.
    pub port: u16,
    /// Initiating process.
    pub source: MayNetworkSource,
    /// Whether access was allowed.
    pub allowed: bool,
}

impl std::fmt::Debug for MayRequestLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayRequestLog(private)")
    }
}

impl std::fmt::Debug for MayNetworkLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayNetworkLog(private)")
    }
}

/// Native May mailbox state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayDeliveryStatus {
    /// Awaiting delivery.
    Pending,
    /// Sent successfully.
    Delivered,
    /// Delivery failed.
    Failed,
}

/// Only fixed notification categories cross the relay, not the approval payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayNoticeKind {
    /// Local command approval.
    Command,
    /// SSH approval.
    Ssh,
    /// Publication approval.
    Publication,
    /// Workspace permission.
    Workspace,
    /// Other session notification.
    Session,
}

/// Delivery metadata for one notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MayDeliveryLog {
    /// Notification category.
    pub category: MayNoticeKind,
    /// Current delivery state.
    pub status: MayDeliveryStatus,
    /// May's reported send count.
    pub sent_count: u32,
    /// When May created the notification.
    pub created_at: String,
    /// When it was delivered, if recorded.
    pub delivered_at: Option<String>,
}
