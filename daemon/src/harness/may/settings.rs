//! Project May's full configuration onto the fields Flyco lets the user
//! edit. The provider, model tiers and remote controls stay on the socket.

use std::path::Path;

use flyco_core::ModelProvider;
use flyco_core::may::settings::{
    Appearance, CommandPriority, NetworkMode, Suggestions, ToolDescription,
};
use flyco_core::may::{MayReply, MaySettings, MayWorkspaceView};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::MayError;
use super::client::{MAX_RESPONSE_BYTES, REQUEST_BUDGET};
use super::connections::SavedConnections;
use super::profiles::{ApiOk, notify_changed};
use super::work::{WorkContext, identity_of};
use crate::privilege::AgentUser;

// TOML uses snake_case and a nested policy, unlike the native REST shape.
// Missing sections on a fresh home must keep May's own defaults.
#[derive(Serialize, Deserialize)]
pub(super) struct SavedHome {
    #[serde(flatten)]
    connections: SavedConnections,
    max_iterations: Option<u64>,
    preferences: Option<SavedPreferences>,
    sandbox: Option<SavedSandbox>,
    appearance: Option<Appearance>,
    suggestions: Option<Suggestions>,
    recap: Option<SavedRecap>,
    sessions: Option<SavedSessions>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ssh_servers: Vec<super::ssh::SavedServer>,
}

#[derive(Serialize, Deserialize)]
struct SavedPreferences {
    warn_on_model_change: Option<bool>,
    show_token_usage: Option<bool>,
    show_decode_speed: Option<bool>,
    tool_description_mode: Option<ToolDescription>,
    network_policy: Option<SavedPolicy>,
}

#[derive(Serialize, Deserialize)]
struct SavedPolicy {
    mode: Option<NetworkMode>,
    hosts: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct SavedSandbox {
    command_priority: Option<CommandPriority>,
    job_pool_size: Option<std::num::NonZeroUsize>,
}

#[derive(Serialize, Deserialize)]
struct SavedRecap {
    auto: Option<bool>,
    idle_minutes: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct SavedSessions {
    recent_hours: Option<u64>,
}

pub(super) async fn saved(home: &Path, agent: Option<&AgentUser>) -> Result<SavedHome, MayError> {
    let bytes = super::checkpoint::run_helper(
        include_str!("scripts/read_config.py"),
        &[MAX_RESPONSE_BYTES.to_string()],
        Vec::new(),
        home,
        agent,
    )
    .await?;
    let home: SavedHome = toml::from_slice(&bytes)
        .map_err(|_| MayError::Config("May's saved settings could not be read"))?;
    super::ssh::validate_saved(&home.ssh_servers)?;
    Ok(home)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    full_config: Map<String, Value>,
}

impl Snapshot {
    async fn fetch(ctx: &WorkContext) -> Result<Self, MayError> {
        ctx.client
            .call("GET", "/api/config", None, REQUEST_BUDGET, "May settings")
            .await
    }

    fn revision(&self, ctx: &WorkContext) -> String {
        identity_of(&json!([
            ctx.instance,
            ctx.session,
            "settings",
            self.full_config
        ]))
    }

    fn editable(&self) -> Result<MaySettings, MayError> {
        // Never echo a deserialization error: a bad enum can quote private data.
        let pick = |key: &str| self.full_config.get(key);
        serde_json::from_value(json!({
            "maxIterations": pick("maxIterations"),
            "preferences": pick("preferences"),
            "sandbox": pick("sandbox"),
            "suggestions": pick("suggestions"),
            "recap": pick("recap"),
            "sessions": pick("sessions"),
            "appearance": pick("appearance"),
        }))
        .map_err(|_| MayError::Protocol("May returned invalid settings.".to_owned()))
    }

    fn view(
        &self,
        ctx: &WorkContext,
        provider: ModelProvider,
    ) -> Result<MayWorkspaceView, MayError> {
        Ok(MayWorkspaceView::Settings {
            revision: self.revision(ctx),
            provider,
            settings: Box::new(self.editable()?),
        })
    }
}

pub(super) async fn read(
    ctx: &WorkContext,
    provider: ModelProvider,
) -> Result<MayWorkspaceView, MayError> {
    Snapshot::fetch(ctx).await?.view(ctx, provider)
}

pub(super) async fn save(
    ctx: &WorkContext,
    provider: ModelProvider,
    revision: &str,
    draft: &MaySettings,
) -> Result<MayReply, MayError> {
    let _gate = ctx.write_gate.lock().await;
    let mut current = Snapshot::fetch(ctx).await?;
    if current.revision(ctx) != revision {
        return Ok(MayReply::refused(
            "May settings changed. Reload before saving.",
        ));
    }
    let mut expected = draft.clone();
    // Match May's canonicalization before comparing the readback.
    expected.preferences.network_policy_hosts = draft
        .preferences
        .network_policy_hosts
        .iter()
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .collect();
    if current.editable()? == expected {
        return Ok(MayReply::refused("No settings changed."));
    }
    let Value::Object(fields) = json!(expected) else {
        return Err(MayError::Config("May settings must serialize as an object"));
    };
    current.full_config.extend(fields);
    let expected_revision = current.revision(ctx);
    let ack: ApiOk = ctx
        .client
        .call(
            "POST",
            "/api/config/full",
            Some(Value::Object(current.full_config).to_string().into()),
            REQUEST_BUDGET,
            "save May settings",
        )
        .await?;
    if !ack.ok {
        return Ok(MayReply::refused("May refused the settings update."));
    }
    notify_changed(ctx).await?;
    let after = Snapshot::fetch(ctx).await?;
    if after.revision(ctx) != expected_revision {
        return Ok(MayReply::refused(
            "Settings did not read back as saved. Reload to check.",
        ));
    }
    Ok(MayReply::Workspace {
        view: after.view(ctx, provider)?,
    })
}
