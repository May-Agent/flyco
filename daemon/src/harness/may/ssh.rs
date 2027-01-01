//! Private SSH servers — the session's remote environments and the
//! attached profile's selections.
//!
//! `GET /api/config`'s `sshServers` plus `GET /api/profiles/{profile}/
//! remotes` — the profile is always the attached session's own, never
//! a client's choice. `ChangeSsh` signs the exact sheet reviewed and
//! re-reads under the write gate before any mutation leaves; the reply
//! is the verified readback. May's own error text never crosses —
//! every failure here is a fixed refusal or protocol error.
//!
//! May passes the saved target to OpenSSH unchanged, where `host:port`
//! means the literal host `host:port` — a port travels only as the
//! `ssh://` URI form OpenSSH resolves. The daemon canonicalizes on the
//! way down (`user@host:2222` → `ssh://user@host:2222`) and strips the
//! scheme on the way up, so the sheet always shows what the user
//! typed. Bare IPv6 literals take no port — OpenSSH parses them bare.

use serde::{Deserialize, Serialize};
use serde_json::json;

use flyco_core::may::{
    MayReply, MaySshChange, MaySshPlatform, MaySshServer, MaySshSheet, MayWorkspaceRequest,
};

use super::client::REQUEST_BUDGET;
use super::profiles::{ApiOk, notify_changed};
use super::rules::attached_parent;
use super::work::identity_of;
use super::{MayActions, MayError};

/// `GET /api/config` — only the SSH section is read. `sshServers`
/// must be present: a missing field cannot prove a deletion.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    ssh_servers: Vec<SavedServer>,
}

/// A server config as `~/.may/config.toml` saves it and as the native
/// config lists it — `name`, `target` (native form, `ssh://` when a
/// port is carried) and the reported platform. Validated at startup
/// like the saved session surface; never credentials or grants.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SavedServer {
    name: String,
    target: String,
    platform: MaySshPlatform,
}

impl SavedServer {
    /// The row's display target — checked like a wire row: safe name
    /// and platform text, then the native target must round-trip.
    fn validated_target(&self) -> Result<String, MayError> {
        if !safe_name(&self.name)
            || !safe_text(&self.platform.os)
            || !safe_text(&self.platform.arch)
        {
            return Err(MayError::Config("May's saved SSH server is invalid"));
        }
        display_target(&self.target)
    }
}

/// The saved `ssh_servers` block — every row valid, every name unique.
pub(super) fn validate_saved(servers: &[SavedServer]) -> Result<(), MayError> {
    let mut names = std::collections::HashSet::new();
    for server in servers {
        server.validated_target()?;
        if !names.insert(&server.name) {
            return Err(MayError::Config(
                "May's saved SSH server names are not unique",
            ));
        }
    }
    Ok(())
}

/// A canonical target — `user@host[:port]` or `host[:port]` — becomes
/// the native form May saves: `ssh://` when a port is carried, the
/// literal otherwise.
fn native_target(target: &str) -> Result<String, MayError> {
    let (target, ported) = checked_target(target)?;
    if ported {
        Ok(format!("ssh://{target}"))
    } else {
        Ok(target)
    }
}

/// The stored native form → the target the user sees. A row that does
/// not round-trip is unsafe native data.
fn display_target(raw: &str) -> Result<String, MayError> {
    let display = raw.strip_prefix("ssh://").unwrap_or(raw);
    if native_target(display)? != raw {
        return Err(MayError::Protocol(
            "May returned an SSH server Flyco cannot safely show.".to_owned(),
        ));
    }
    Ok(display.to_owned())
}

/// A server name — a safe SSH alias, never an option or a path. No
/// padding: `.`, `..` and a name that trims shorter are all rejected.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with('-')
}

/// A platform string — bounded printable text, never markup or prose.
fn safe_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// An SSH alias the user may type — same rules as a saved name. The
/// typed value is used verbatim; nothing is trimmed.
fn checked_name(name: &str) -> Result<String, MayError> {
    if safe_name(name) {
        Ok(name.to_owned())
    } else {
        Err(MayError::Protocol(
            "Server names may use letters, digits, dots, dashes and underscores.".to_owned(),
        ))
    }
}

/// `user@host[:port]` or `host[:port]` — DNS or IPv4, a bare IPv6
/// literal without a port. Returns the canonical target and whether a
/// port is carried. No whitespace before or after, no signs or leading
/// zeros on ports, no passwords, URIs or paths — the canonical form
/// only.
fn checked_target(target: &str) -> Result<(String, bool), MayError> {
    let invalid = || {
        MayError::Protocol(
            "Targets look like user@host[:port] — no options, URIs or credentials.".to_owned(),
        )
    };
    if target.is_empty()
        || target.len() > 255
        || target.starts_with('-')
        || target != target.trim()
        || !target.chars().all(|c| {
            c.is_ascii_graphic()
                && !matches!(
                    c,
                    '\\' | '\'' | '"' | '`' | '$' | '(' | ')' | '/' | '%' | '?' | '#'
                )
        })
    {
        return Err(invalid());
    }
    // Optional user — exactly one `@`, a non-empty user on each side.
    let (user, rest) = match target.split('@').collect::<Vec<_>>().as_slice() {
        [rest] => (None, *rest),
        [user, rest] if !user.is_empty() && !rest.is_empty() => (Some(*user), *rest),
        _ => return Err(invalid()),
    };
    if let Some(user) = user
        && !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
    {
        return Err(invalid());
    }
    // `[v6]` is a URI-only form — a bracketed port cannot round-trip.
    if rest.starts_with('[') || rest.contains(']') {
        return Err(invalid());
    }
    if rest.parse::<std::net::Ipv6Addr>().is_ok() {
        // A bare IPv6 literal carries no port.
        return Ok((target.to_owned(), false));
    }
    if rest.matches(':').count() > 1 {
        return Err(invalid());
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    if let Some(port) = port {
        if port.starts_with(['+', '-']) || port.len() > 1 && port.starts_with('0') {
            return Err(invalid());
        }
        match port.parse::<u16>() {
            Ok(value) if value != 0 => {}
            _ => return Err(invalid()),
        }
    }
    if !host_is_valid(host) {
        return Err(invalid());
    }
    Ok((target.to_owned(), port.is_some()))
}

/// A DNS name or IPv4 literal — labels of letters, digits and dashes.
fn host_is_valid(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// A row the sheet may list — the native target converted to display
/// form, failing closed on anything May should never have saved.
fn listed(server: SavedServer) -> Result<MaySshServer, MayError> {
    let target = server.validated_target().map_err(|_| {
        MayError::Protocol("May returned an SSH server Flyco cannot safely show.".to_owned())
    })?;
    Ok(MaySshServer {
        name: server.name,
        target,
        platform: server.platform,
        attached: false,
    })
}

/// The sheet's listed servers and the profile's attachments — one
/// hash over everything a change's postcondition depends on.
async fn sheet(actions: &MayActions) -> Result<MaySshSheet, MayError> {
    let parent = attached_parent(actions).await?;
    let ctx = actions.work();
    // Two independent reads, one pair — the profile's names are only
    // meaningful against the registered list.
    let (config, remotes) = futures_lite::future::zip(
        ctx.client
            .call::<Config>("GET", "/api/config", None, REQUEST_BUDGET, "SSH servers"),
        ctx.client.call::<Vec<String>>(
            "GET",
            &format!("/api/profiles/{}/remotes", parent.profile),
            None,
            REQUEST_BUDGET,
            "profile SSH attachments",
        ),
    )
    .await;
    let config = config?;
    let remotes = remotes?;

    let mut attached = std::collections::HashSet::new();
    for name in remotes {
        if !safe_name(&name) || !attached.insert(name) {
            return Err(MayError::Protocol(
                "May returned a duplicated or invalid attachment.".to_owned(),
            ));
        }
    }
    let mut servers = Vec::with_capacity(config.ssh_servers.len());
    for row in config.ssh_servers {
        let mut server = listed(row)?;
        server.attached = attached.remove(&server.name);
        if servers
            .iter()
            .any(|seen: &MaySshServer| seen.name == server.name)
        {
            return Err(MayError::Protocol(
                "May returned two SSH servers under one name.".to_owned(),
            ));
        }
        servers.push(server);
    }
    // An attachment May could not resolve is not silently dropped.
    if !attached.is_empty() {
        return Err(MayError::Protocol(
            "May listed an attachment that is not a registered server.".to_owned(),
        ));
    }
    let mut rows: Vec<_> = servers.iter().collect();
    rows.sort_unstable_by_key(|server| &server.name);
    Ok(MaySshSheet {
        revision: identity_of(&json!([
            ctx.instance,
            ctx.session,
            "ssh",
            parent.profile,
            rows
        ])),
        profile: parent.profile,
        servers,
    })
}

pub(super) async fn perform(
    actions: &MayActions,
    request: &MayWorkspaceRequest,
) -> Result<MayReply, MayError> {
    match request {
        MayWorkspaceRequest::Ssh => Ok(MayReply::Workspace {
            view: flyco_core::may::MayWorkspaceView::Ssh {
                sheet: Box::new(sheet(actions).await?),
            },
        }),
        MayWorkspaceRequest::ChangeSsh {
            revision,
            profile,
            change,
        } => apply(actions, revision, profile, change).await,
        _ => Err(MayError::Unsupported("not an SSH request")),
    }
}

/// The native write itself — preconditions checked against the
/// fresh `before` sheet, then the single route call. A refusal is a
/// reply; `Ok(None)` means the write landed and the readback follows.
async fn send_change(
    actions: &MayActions,
    before: &MaySshSheet,
    profile: &str,
    change: &MaySshChange,
) -> Result<Option<MayReply>, MayError> {
    let ctx = actions.work();
    match change {
        MaySshChange::Add { name, target } => {
            let name = checked_name(name)?;
            if before.servers.iter().any(|server| server.name == name) {
                return Ok(Some(MayReply::refused("that server name already exists")));
            }
            let native = native_target(target)?;
            let ack: ApiOk = ctx
                .client
                .call(
                    "POST",
                    "/api/ssh",
                    Some(json!({"name": name, "target": native}).to_string().into()),
                    REQUEST_BUDGET,
                    "add SSH server",
                )
                .await?;
            if !ack.ok {
                return Ok(Some(MayReply::refused(
                    "May refused the server registration",
                )));
            }
        }
        MaySshChange::SetAttached { name, attached } => {
            let Some(before_row) = before.servers.iter().find(|server| server.name == *name) else {
                return Ok(Some(MayReply::refused("that server is not registered")));
            };
            if before_row.attached == *attached {
                return Ok(Some(MayReply::refused(
                    "the profile already holds that state",
                )));
            }
            let mut names: Vec<&str> = before
                .servers
                .iter()
                .filter(|server| server.attached)
                .map(|server| server.name.as_str())
                .collect();
            if *attached {
                names.push(name);
            } else {
                names.retain(|attached_name| *attached_name != name);
            }
            let ack: ApiOk = ctx
                .client
                .call(
                    "PUT",
                    &format!("/api/profiles/{profile}/remotes"),
                    Some(json!({"serverNames": names}).to_string().into()),
                    REQUEST_BUDGET,
                    "profile SSH attachments",
                )
                .await?;
            if !ack.ok {
                return Ok(Some(MayReply::refused("May refused the attachment change")));
            }
        }
        MaySshChange::Remove { name } => {
            if !before.servers.iter().any(|server| server.name == *name) {
                return Ok(Some(MayReply::refused("that server is not registered")));
            }
            let ack: ApiOk = ctx
                .client
                .call(
                    "DELETE",
                    &format!("/api/ssh/{name}"),
                    None,
                    REQUEST_BUDGET,
                    "remove SSH server",
                )
                .await?;
            if !ack.ok {
                return Ok(Some(MayReply::refused("May refused to remove the server")));
            }
        }
    }
    Ok(None)
}

/// One signed write — re-read under the write gate, verify the
/// reviewed rows, write, then verify the exact postcondition.
async fn apply(
    actions: &MayActions,
    revision: &str,
    profile: &str,
    change: &MaySshChange,
) -> Result<MayReply, MayError> {
    let _gate = actions.write_gate.lock().await;
    let ctx = actions.work();
    let before = sheet(actions).await?;
    if before.revision != revision || before.profile != *profile {
        return Ok(MayReply::refused(
            "the SSH servers changed — review them again before writing",
        ));
    }
    if actions.budget_paused() {
        return Ok(MayReply::refused(
            "the session is budget-paused — its model gateway is shut",
        ));
    }
    if let Some(refused) = send_change(actions, &before, profile, change).await? {
        return Ok(refused);
    }
    notify_changed(&ctx).await?;
    // The reply is the verified readback — the exact change applied
    // and no extras: same profile, every untouched row preserved
    // byte-for-byte, a new row starts unattached.
    let after = sheet(actions).await?;
    if after.profile != before.profile
        || !after.accepts_change(change)
        || !readback_exact(&before, &after, change)
    {
        return Err(MayError::Protocol(
            "the SSH sheet did not read back as written — refresh to check".to_owned(),
        ));
    }
    Ok(MayReply::Workspace {
        view: flyco_core::may::MayWorkspaceView::Ssh {
            sheet: Box::new(after),
        },
    })
}

/// The postcondition beyond `accepts_change`: every server the change
/// did not name survives byte-for-byte — an Add or Remove never moves
/// another row's attachment, a toggle keeps its target and platform —
/// and nothing extra appears.
fn readback_exact(before: &MaySshSheet, after: &MaySshSheet, change: &MaySshChange) -> bool {
    let named = match change {
        MaySshChange::Add { name, .. }
        | MaySshChange::SetAttached { name, .. }
        | MaySshChange::Remove { name } => name.as_str(),
    };
    // No extras: an Add adds exactly the named row, nothing else grows.
    let extras = after
        .servers
        .iter()
        .any(|new| new.name != named && !before.servers.iter().any(|old| old.name == new.name));
    if extras {
        return false;
    }
    if let MaySshChange::Add { name, target } = change {
        let Some(new) = after.servers.iter().find(|server| server.name == *name) else {
            return false;
        };
        // The exact destination and no implicit attachment.
        if new.target != *target || new.attached {
            return false;
        }
    }
    before
        .servers
        .iter()
        .filter(|server| server.name != named)
        .all(|old| {
            after.servers.iter().any(|new| {
                new.name == old.name
                    && new.target == old.target
                    && new.platform == old.platform
                    && new.attached == old.attached
            })
        })
        // The named row itself: a toggle changes only `attached`.
        && match change {
            MaySshChange::SetAttached { name, attached } => {
                let old = before
                    .servers
                    .iter()
                    .find(|server| server.name == *name);
                let new = after
                    .servers
                    .iter()
                    .find(|server| server.name == *name);
                old.is_some_and(|old| {
                    new.is_some_and(|new| {
                        new.attached == *attached
                            && new.target == old.target
                            && new.platform == old.platform
                    })
                })
            }
            _ => true,
        }
}
