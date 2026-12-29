//! The three May logs are home-wide. Scope them before parsing their
//! payloads; never forward raw errors, mailbox bodies or cache summaries.

use std::net::IpAddr;

use flyco_core::may::MayWorkspaceView;
use flyco_core::may::diagnostics::{
    MayBugReport, MayDeliveryLog, MayDeliveryStats, MayDeliveryStatus, MayDiagnostics, MayHealth,
    MayNetworkLog, MayNetworkStats, MayNoticeKind, MayRequestLog, MayRequestStats,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::client::REQUEST_BUDGET;
use super::{MayActions, MayError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Health {
    ok: bool,
    build: String,
    search_index: Index,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    pending: u64,
    last_error: Option<String>,
}

impl Health {
    fn public(self) -> Option<MayHealth> {
        // May's build ID is dev:ino:size:mtime_ns, not a path or a version.
        let mut parts = self.build.split(':');
        for _ in 0..4 {
            parts.next()?.parse::<u64>().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some(MayHealth {
            ok: self.ok,
            build: self.build,
            pending: self.search_index.pending,
            index_failed: self.search_index.last_error.is_some(),
        })
    }
}

#[derive(Deserialize)]
struct Requests {
    logs: Vec<Value>,
}

#[derive(Deserialize)]
struct Items {
    items: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Notification {
    status: MayDeliveryStatus,
    body: String,
    sent_count: u32,
    created_at: String,
    delivered_at: Option<String>,
}

impl Notification {
    fn delivery(self) -> Option<MayDeliveryLog> {
        timestamp(&self.created_at)?;
        if let Some(at) = &self.delivered_at {
            timestamp(at)?;
        }
        let category = if self.body.starts_with("Approve running: ") {
            MayNoticeKind::Command
        } else if self.body.starts_with("Approve SSH access: ") {
            MayNoticeKind::Ssh
        } else if self.body.starts_with("Approve publishing: ") {
            MayNoticeKind::Publication
        } else if self.body.starts_with("Allow access to ") {
            MayNoticeKind::Workspace
        } else {
            MayNoticeKind::Session
        };
        Some(MayDeliveryLog {
            category,
            status: self.status,
            sent_count: self.sent_count,
            created_at: self.created_at,
            delivered_at: self.delivered_at,
        })
    }
}

fn timestamp(value: &str) -> Option<()> {
    OffsetDateTime::parse(value, &Rfc3339).ok().map(|_| ())
}

fn host(value: &str) -> Option<String> {
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    if value.len() > 254
        || !value.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    Some(value.to_owned())
}

fn request_stats(rows: &[MayRequestLog]) -> MayRequestStats {
    let sum = |field: fn(&MayRequestLog) -> Option<u32>| {
        rows.iter()
            .filter_map(field)
            .map(u64::from)
            .reduce(u64::saturating_add)
    };
    let elapsed: u128 = rows.iter().map(|r| u128::from(r.elapsed_ms)).sum();
    MayRequestStats {
        count: rows.len(),
        failed: rows.iter().filter(|r| !r.ok).count(),
        average_ms: elapsed
            .checked_div(rows.len() as u128)
            .and_then(|ms| u64::try_from(ms).ok()),
        prompt_tokens: sum(|r| r.prompt_tokens),
        cache_read_tokens: sum(|r| r.cache_read_tokens),
        cache_write_tokens: sum(|r| r.cache_write_tokens),
    }
}

fn network_stats(rows: &[MayNetworkLog]) -> MayNetworkStats {
    let allowed = rows.iter().filter(|r| r.allowed).count();
    MayNetworkStats {
        allowed,
        denied: rows.len() - allowed,
    }
}

fn delivery_stats(rows: &[MayDeliveryLog]) -> MayDeliveryStats {
    let count = |state| rows.iter().filter(|r| r.status == state).count();
    MayDeliveryStats {
        pending: count(MayDeliveryStatus::Pending),
        delivered: count(MayDeliveryStatus::Delivered),
        failed: count(MayDeliveryStatus::Failed),
    }
}

async fn fetch<T: DeserializeOwned>(actions: &MayActions, path: &str) -> Option<T> {
    // A malformed feed is unavailable, not an error that can quote its input.
    actions
        .client
        .call("GET", path, None, REQUEST_BUDGET, "May diagnostics")
        .await
        .ok()
}

fn scoped(rows: Vec<Value>, session: &str) -> impl Iterator<Item = Value> {
    rows.into_iter()
        .filter(move |row| row["sessionId"].as_str() == Some(session))
}

pub(super) async fn read(actions: &MayActions) -> Result<MayWorkspaceView, MayError> {
    let (session, health, requests, network, mailbox) = tokio::join!(
        actions.client.get_session(&actions.session),
        fetch::<Health>(actions, "/api/health"),
        fetch::<Requests>(actions, "/api/logs/requests"),
        fetch::<Items>(actions, "/api/notifications/network-access"),
        fetch::<Items>(actions, "/api/notifications/mailbox"),
    );
    let session = session
        .ok()
        .flatten()
        .ok_or_else(|| MayError::Protocol("Cannot verify the active May session.".to_owned()))?;
    let requests: Option<Vec<_>> = requests.and_then(|feed| {
        scoped(feed.logs, &actions.session)
            .map(|value| {
                let mut row: MayRequestLog = serde_json::from_value(value).ok()?;
                timestamp(&row.timestamp)?;
                row.model = row.model.and_then(|model| {
                    let id = model.strip_prefix("flyco::").unwrap_or(&model);
                    actions
                        .models
                        .iter()
                        .find(|m| m.id == id)
                        .map(|m| m.id.clone())
                });
                Some(row)
            })
            .collect()
    });
    let network: Option<Vec<_>> = network.and_then(|feed| {
        scoped(feed.items, &actions.session)
            .filter(|row| {
                row["profileId"].is_null()
                    || row["profileId"]
                        .as_str()
                        .is_some_and(|id| Some(id) == session.profile_id.as_deref())
            })
            .map(|value| {
                let mut row: MayNetworkLog = serde_json::from_value(value).ok()?;
                timestamp(&row.timestamp)?;
                row.domain = row.domain.as_deref().and_then(host);
                Some(row)
            })
            .collect()
    });
    let notifications: Option<Vec<_>> = mailbox.and_then(|feed| {
        scoped(feed.items, &actions.session)
            .map(|row| serde_json::from_value::<Notification>(row).ok()?.delivery())
            .collect()
    });
    let report = MayBugReport {
        captured_at: OffsetDateTime::now_utc().unix_timestamp(),
        wire_version: flyco_core::WIRE_PROTOCOL_VERSION,
        health: health.and_then(Health::public),
        requests: requests.as_deref().map(request_stats),
        network: network.as_deref().map(network_stats),
        notifications: notifications.as_deref().map(delivery_stats),
    };
    Ok(MayWorkspaceView::Diagnostics {
        snapshot: Box::new(MayDiagnostics {
            report,
            requests,
            network,
            notifications,
        }),
    })
}
