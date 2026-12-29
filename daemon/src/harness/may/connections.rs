//! Home connections. Never return live commands, URLs, environment or
//! upstream error strings: they can all contain credentials.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use flyco_core::may::{
    MayAcpAgent, MayAcpDraft, MayDetectedAgent, MayMcpServer, MayMcpStatus, MayReply,
    MayWorkspaceView as View,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::MayError;
use super::client::{MAX_RESPONSE_BYTES, REQUEST_BUDGET};
use super::profiles::{ApiOk, notify_changed};
use super::work::{WorkContext, identity_of};
use crate::mount::{ClaudeMcpServer, Mount};
use crate::privilege::AgentUser;

/// Only fields written by the ACP trial. In particular, a modified home
/// cannot add filesystem grants, environment or providers at provisioning.
#[derive(Serialize, Deserialize, Default)]
pub(super) struct SavedConnections {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    acp_agents: BTreeMap<String, SavedAgent>,
}

#[derive(Serialize, Deserialize)]
struct SavedAgent {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    model: Option<String>,
    mode: Option<String>,
    description: String,
}

pub(super) async fn saved(
    home: &Path,
    agent: Option<&AgentUser>,
) -> Result<SavedConnections, MayError> {
    let bytes = super::checkpoint::run_helper(
        include_str!("scripts/read_config.py"),
        &[MAX_RESPONSE_BYTES.to_string()],
        Vec::new(),
        home,
        agent,
    )
    .await?;
    toml::from_slice(&bytes)
        .map_err(|_| MayError::Config("May's saved connections could not be read"))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Source {
    Process { command: String, args: Vec<String> },
    Url { url: String },
    Unknown,
}

impl Source {
    fn identity(&self) -> String {
        identity_of(&json!(self))
    }
}

#[derive(Deserialize)]
struct Server {
    name: String,
    source: Source,
    status: MayMcpStatus,
}

/// Compare May's source against the launch definition from provisioning,
/// not a client-supplied server name or a mutable config file.
#[derive(Clone, Debug)]
pub(super) struct Mounted(Arc<BTreeMap<String, String>>);

impl Mounted {
    pub(super) fn new(mount: &Mount) -> Self {
        Self(Arc::new(
            mount
                .claude_sdk_servers()
                .into_iter()
                .map(|(name, config)| {
                    let source = match config {
                        ClaudeMcpServer::Stdio { command, args, .. } => {
                            Source::Process { command, args }
                        }
                        ClaudeMcpServer::Http { url, .. } => Source::Url { url },
                    };
                    (name, source.identity())
                })
                .collect(),
        ))
    }

    async fn snapshot(&self, ctx: &WorkContext) -> Result<(String, Vec<MayMcpServer>), MayError> {
        let rows: Vec<Server> = ctx
            .client
            .call("GET", "/api/mcp", None, REQUEST_BUDGET, "MCP status")
            .await?;
        let mut live = BTreeMap::new();
        for row in rows {
            if live
                .insert(row.name, (row.source.identity(), row.status))
                .is_some()
            {
                return Err(MayError::Protocol(
                    "May reported duplicate MCP servers.".to_owned(),
                ));
            }
        }
        // May iterates a hash map. A reorder must not invalidate the picker.
        let revision = identity_of(&json!([ctx.instance, ctx.session, "mcp", live]));
        let servers = self
            .0
            .iter()
            .map(|(name, pinned)| {
                let status = match live.remove(name) {
                    Some((source, status)) if &source == pinned => status,
                    _ => MayMcpStatus::Unavailable,
                };
                MayMcpServer {
                    name: name.clone(),
                    status,
                }
            })
            .collect();
        Ok((revision, servers))
    }

    pub(super) async fn read(&self, ctx: &WorkContext) -> Result<View, MayError> {
        let (revision, servers) = self.snapshot(ctx).await?;
        Ok(View::Mcp { revision, servers })
    }

    pub(super) async fn reconnect(
        &self,
        ctx: &WorkContext,
        name: &str,
        revision: &str,
    ) -> Result<View, MayError> {
        let _gate = ctx.write_gate.lock().await;
        let (current, rows) = self.snapshot(ctx).await?;
        if current != revision
            || !rows.iter().any(|row| {
                row.name == name
                    && !matches!(
                        row.status,
                        MayMcpStatus::Unavailable | MayMcpStatus::Connecting
                    )
            })
        {
            return Err(MayError::Protocol(
                "MCP target unavailable or changed. Refresh the server list.".to_owned(),
            ));
        }
        let ack: ApiOk = ctx
            .client
            .call(
                "POST",
                &format!("/api/mcp/{name}/reconnect"),
                None,
                REQUEST_BUDGET,
                "reconnect MCP",
            )
            .await?;
        if !ack.ok {
            return Err(MayError::Protocol(
                "May refused the MCP reconnect.".to_owned(),
            ));
        }
        notify_changed(ctx).await?;
        self.read(ctx).await
    }
}

#[derive(Deserialize, Serialize)]
struct Connected {
    name: String,
    command: String,
    args: Vec<String>,
    model: Option<String>,
    mode: Option<String>,
    description: String,
}

#[derive(Deserialize)]
struct Agents {
    connected: Vec<Connected>,
    detected: Vec<MayDetectedAgent>,
}

fn revision(ctx: &WorkContext, agents: &[Connected]) -> Result<String, MayError> {
    let mut names = HashSet::new();
    for agent in agents {
        if agent.name.is_empty()
            || !agent
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || !names.insert(&agent.name)
        {
            return Err(MayError::Protocol(
                "May reported an invalid ACP name.".to_owned(),
            ));
        }
    }
    Ok(identity_of(&json!([
        ctx.instance,
        ctx.session,
        "acp",
        agents
    ])))
}

impl Agents {
    fn into_view(self, ctx: &WorkContext) -> Result<View, MayError> {
        Ok(View::Acp {
            revision: revision(ctx, &self.connected)?,
            connected: self
                .connected
                .into_iter()
                .map(|agent| MayAcpAgent {
                    name: agent.name,
                    model: agent.model,
                    mode: agent.mode,
                })
                .collect(),
            detected: self.detected,
        })
    }
}

async fn discover(ctx: &WorkContext) -> Result<Agents, MayError> {
    ctx.client
        .call(
            "GET",
            "/api/acp-agents",
            None,
            REQUEST_BUDGET,
            "ACP discovery",
        )
        .await
}

pub(super) async fn agents(ctx: &WorkContext) -> Result<View, MayError> {
    discover(ctx).await?.into_view(ctx)
}

async fn preflight(ctx: &WorkContext, expected: &str) -> Result<Vec<Connected>, MayError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Config {
        acp_agents: Vec<Connected>,
    }
    let config: Config = ctx
        .client
        .call(
            "GET",
            "/api/config",
            None,
            REQUEST_BUDGET,
            "ACP connections",
        )
        .await?;
    if revision(ctx, &config.acp_agents)? != expected {
        return Err(MayError::Protocol(
            "ACP connections changed. Refresh the list.".to_owned(),
        ));
    }
    Ok(config.acp_agents)
}

pub(super) async fn connect(
    ctx: &WorkContext,
    expected: &str,
    draft: &MayAcpDraft,
) -> Result<MayReply, MayError> {
    let _gate = ctx.write_gate.lock().await;
    if draft.command.trim().is_empty() || draft.name.trim().is_empty() {
        return Ok(MayReply::refused("Enter a name and command."));
    }
    if preflight(ctx, expected)
        .await?
        .iter()
        .any(|agent| agent.name == draft.name)
    {
        return Ok(MayReply::refused(
            "Disconnect the existing agent before reusing its name.",
        ));
    }
    if let Some(choice) = ctx.client.connect_acp(draft).await? {
        return Ok(MayReply::AcpChoice { choice });
    }
    notify_changed(ctx).await?;
    let after = discover(ctx).await?;
    if !after.connected.iter().any(|agent| {
        agent.name == draft.name
            && agent.command == draft.command.trim()
            && agent.args == draft.args
            && agent.model == draft.model
            && agent.mode == draft.mode
    }) {
        return Ok(MayReply::refused(
            "The ACP connection did not read back as requested. Refresh to check.",
        ));
    }
    Ok(MayReply::Workspace {
        view: after.into_view(ctx)?,
    })
}

pub(super) async fn disconnect(
    ctx: &WorkContext,
    expected: &str,
    name: &str,
) -> Result<View, MayError> {
    let _gate = ctx.write_gate.lock().await;
    if !preflight(ctx, expected)
        .await?
        .iter()
        .any(|agent| agent.name == name)
    {
        return Err(MayError::Protocol(
            "That ACP agent is not connected.".to_owned(),
        ));
    }
    let ack: ApiOk = ctx
        .client
        .call(
            "DELETE",
            &format!("/api/acp-agents/{name}"),
            None,
            REQUEST_BUDGET,
            "disconnect ACP",
        )
        .await?;
    if !ack.ok {
        return Err(MayError::Protocol(
            "May refused to disconnect the agent.".to_owned(),
        ));
    }
    notify_changed(ctx).await?;
    let after = discover(ctx).await?;
    if after.connected.iter().any(|agent| agent.name == name) {
        return Err(MayError::Protocol(
            "The ACP agent is still connected.".to_owned(),
        ));
    }
    after.into_view(ctx)
}
