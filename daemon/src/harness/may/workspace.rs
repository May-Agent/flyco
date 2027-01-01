//! May's memory index belongs to the home. Skills belong to one profile.

use std::collections::HashSet;

use flyco_core::may::{
    MayReply, MaySkill, MayWorkspaceRequest as Request, MayWorkspaceView as View,
};
use serde::Deserialize;
use serde_json::json;

use super::client::REQUEST_BUDGET;
use super::connections;
use super::profiles::{ApiOk, notify_changed, profile_rows};
use super::settings;
use super::work::{WorkContext, identity_of};
use super::{
    MayActions, MayError, access, automation, bots, diagnostics, library, peers, rules, secrets,
    ssh,
};

#[derive(Deserialize)]
struct Memory {
    content: String,
}

impl Memory {
    fn revision(&self, ctx: &WorkContext) -> String {
        identity_of(&json!([ctx.instance, ctx.session, "memory", self.content]))
    }

    fn into_view(self, ctx: &WorkContext) -> View {
        View::HomeMemory {
            revision: self.revision(ctx),
            content: self.content,
        }
    }
}

struct SkillListing {
    revision: String,
    profile: String,
    name: String,
    skills: Vec<MaySkill>,
}

impl From<SkillListing> for View {
    fn from(value: SkillListing) -> Self {
        Self::Skills {
            revision: value.revision,
            profile: value.profile,
            name: value.name,
            skills: value.skills,
        }
    }
}

pub(super) async fn perform(
    actions: &MayActions,
    request: &Request,
    workspace: Option<&crate::workdir::Workspace>,
) -> Result<MayReply, MayError> {
    let ctx = &actions.work();
    let mounted = &actions.mounted;
    let provider = actions.provider;
    let view = match request {
        Request::Secrets | Request::SaveSecret { .. } | Request::RemoveSecret { .. } => {
            return secrets::perform(actions, request).await;
        }
        Request::Rules { .. }
        | Request::ImportRules { .. }
        | Request::AnswerRules { .. }
        | Request::DecideRules { .. }
        | Request::StopRules { .. } => {
            return rules::perform(actions, request).await;
        }
        Request::Sleep
        | Request::SetSleep { .. }
        | Request::Schedules
        | Request::ChangeSchedule { .. }
        | Request::RevealWebhook { .. } => {
            return automation::perform(actions, request).await;
        }
        Request::Bots { .. } | Request::ChangeBot { .. } => {
            return bots::perform(actions, request).await;
        }
        Request::Ssh | Request::ChangeSsh { .. } => {
            return ssh::perform(actions, request).await;
        }
        Request::Peers | Request::ContactPeer { .. } | Request::ReceivePeer { .. } => {
            return peers::perform(actions, request).await;
        }
        Request::NativePeers | Request::ContactNativePeer { .. } => {
            return peers::native(actions, request).await;
        }
        Request::Access { repo } => {
            return access::sheet(actions, workspace, repo.as_deref(), None).await;
        }
        Request::SaveAccess {
            repo,
            revision,
            level,
        } => {
            return access::sheet(
                actions,
                workspace,
                repo.as_deref(),
                Some((revision, *level)),
            )
            .await;
        }
        Request::Diagnostics => diagnostics::read(actions).await?,
        Request::Library { directory } => return library::load(actions, directory, None).await,
        Request::ReadFile { target } => {
            return library::load(actions, &target.directory, Some(target)).await;
        }
        Request::Settings => settings::read(ctx, provider).await?,
        Request::SaveSettings {
            revision,
            settings: draft,
        } => {
            return settings::save(ctx, provider, revision, draft).await;
        }
        Request::Mcp => mounted.read(ctx).await?,
        Request::ReconnectMcp { name, revision } => mounted.reconnect(ctx, name, revision).await?,
        Request::Acp => connections::agents(ctx).await?,
        Request::ConnectAcp { revision, draft } => {
            return connections::connect(ctx, revision, draft).await;
        }
        Request::DisconnectAcp { name, revision } => {
            connections::disconnect(ctx, revision, name).await?
        }
        Request::HomeMemory => memory(ctx).await?.into_view(ctx),
        Request::SaveHomeMemory { revision, content } => {
            return save_home_memory(ctx, revision, content).await;
        }
        Request::Skills { profile } => skills(ctx, profile).await?.into(),
        Request::InstallSkills {
            profile,
            revision,
            repo,
        } => edit_skills(ctx, profile, revision, Change::Install(repo.trim())).await?,
        Request::RemoveSkill {
            profile,
            revision,
            directory,
        } => edit_skills(ctx, profile, revision, Change::Remove(directory)).await?,
    };
    Ok(MayReply::Workspace { view })
}

/// `SaveHomeMemory` — the gate spans write + readback.
async fn save_home_memory(
    ctx: &WorkContext,
    revision: &str,
    content: &str,
) -> Result<MayReply, MayError> {
    let _gate = ctx.write_gate.lock().await;
    if memory(ctx).await?.revision(ctx) != *revision {
        return Ok(MayReply::refused(
            "Home memory changed. Reload before saving.",
        ));
    }
    let ack: ApiOk = ctx
        .client
        .call(
            "POST",
            "/api/memory",
            Some(
                json!({"content": content, "explicitUserRequest": true})
                    .to_string()
                    .into(),
            ),
            REQUEST_BUDGET,
            "save home memory",
        )
        .await?;
    if !ack.ok {
        return Ok(MayReply::refused("May refused the memory update."));
    }
    notify_changed(ctx).await?;
    let after = memory(ctx).await?;
    if after.content != *content {
        return Ok(MayReply::refused(
            "Memory did not read back as saved. Reload to check.",
        ));
    }
    Ok(MayReply::Workspace {
        view: after.into_view(ctx),
    })
}

async fn memory(ctx: &WorkContext) -> Result<Memory, MayError> {
    ctx.client
        .call("GET", "/api/memory", None, REQUEST_BUDGET, "home memory")
        .await
}

async fn skills(ctx: &WorkContext, profile: &str) -> Result<SkillListing, MayError> {
    // Only a listed, validated id can become a May profile path.
    let row = profile_rows(&ctx.client)
        .await?
        .into_iter()
        .find(|row| row.id == profile)
        .ok_or_else(|| MayError::Protocol("That profile no longer exists.".to_owned()))?;
    let mut skills: Vec<MaySkill> = ctx
        .client
        .call(
            "GET",
            &format!("/api/skills?profileId={profile}"),
            None,
            REQUEST_BUDGET,
            "profile skills",
        )
        .await?;
    let revision = identity_of(&json!([ctx.instance, ctx.session, "skills", row, skills]));
    let mut seen = HashSet::new();
    for skill in &mut skills {
        if !seen.insert(skill.dir_name.clone())
            || matches!(skill.dir_name.as_str(), "" | "." | "..")
            || skill.dir_name.contains(['/', '\\', '\0'])
        {
            return Err(MayError::Protocol(
                "May returned an invalid skill directory.".to_owned(),
            ));
        }
        // Local source paths are machine-private.
        if skill.source.starts_with("local:") {
            "local".clone_into(&mut skill.source);
        }
    }
    Ok(SkillListing {
        revision,
        profile: row.id,
        name: row.name,
        skills,
    })
}

enum Change<'a> {
    Install(&'a str),
    Remove(&'a str),
}

async fn edit_skills(
    ctx: &WorkContext,
    profile: &str,
    revision: &str,
    change: Change<'_>,
) -> Result<View, MayError> {
    let _gate = ctx.write_gate.lock().await;
    let before = skills(ctx, profile).await?;
    if before.revision != revision {
        return Err(MayError::Protocol(
            "The profile or skills changed. Refresh before editing.".to_owned(),
        ));
    }
    let installed: Vec<MaySkill> = match change {
        Change::Install(repo) => {
            if repo.is_empty() {
                return Err(MayError::Protocol("Choose a skill repository.".to_owned()));
            }
            ctx.client
                .call(
                    "POST",
                    &format!("/api/skills/install?profileId={profile}"),
                    Some(json!({"repo": repo}).to_string().into()),
                    REQUEST_BUDGET,
                    "install skills",
                )
                .await?
        }
        Change::Remove(directory) => {
            if !before
                .skills
                .iter()
                .any(|skill| skill.dir_name == directory)
            {
                return Err(MayError::Protocol(
                    "That skill is not in the selected profile.".to_owned(),
                ));
            }
            let dir = url::form_urlencoded::byte_serialize(directory.as_bytes())
                .collect::<String>()
                .replace('+', "%20");
            let ack: ApiOk = ctx
                .client
                .call(
                    "DELETE",
                    &format!("/api/skills/{dir}?profileId={profile}"),
                    None,
                    REQUEST_BUDGET,
                    "remove skill",
                )
                .await?;
            if !ack.ok {
                return Err(MayError::Protocol(
                    "May refused to remove the skill.".to_owned(),
                ));
            }
            Vec::new()
        }
    };
    notify_changed(ctx).await?;
    let fresh = skills(ctx, profile).await?;
    let verified = match change {
        Change::Install(_) => {
            !installed.is_empty() && installed.iter().all(|skill| fresh.skills.contains(skill))
        }
        Change::Remove(directory) => !fresh.skills.iter().any(|skill| skill.dir_name == directory),
    };
    if !verified {
        return Err(MayError::Protocol(
            "May did not report the requested skill change. Refresh to check.".to_owned(),
        ));
    }
    Ok(fresh.into())
}
