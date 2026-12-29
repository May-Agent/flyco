//! May's native permission sheet, scoped by the registered Flyco workspace.

use flyco_core::may::access::{MayAccess, MayAccessLevel};
use flyco_core::may::{MayProfileEnvironment, MayReply, MayWorkspaceView};
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;

use super::profiles::{notify_changed, profile_rows};
use super::work::identity_of;
use super::{MAY_BIN, MayActions, MayError, checkpoint};
use crate::workdir::Workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sheet {
    revision: String,
    level: MayAccessLevel,
    choices: Vec<MayAccessLevel>,
    saved: bool,
    inherited: bool,
    writable: bool,
    forge: Option<String>,
}

pub(super) async fn sheet(
    actions: &MayActions,
    workspace: Option<&Workspace>,
    repo: Option<&str>,
    change: Option<(&str, MayAccessLevel)>,
) -> Result<MayReply, MayError> {
    let Some(workspace) = workspace else {
        return Ok(MayReply::refused("This session has no workspace."));
    };
    let (root, checkouts) = workspace.access_targets();
    if repo.is_some_and(|name| !checkouts.iter().any(|dir| dir == name)) {
        return Ok(MayReply::refused("This checkout is not in the workspace."));
    }
    let ctx = actions.work();
    let _gate = ctx.write_gate.lock().await;
    let Some(session) = actions.client.get_session(&actions.session).await? else {
        return Ok(MayReply::refused("May session is unavailable."));
    };
    let profile = if let Some(id) = &session.profile_id {
        let Some(row) = profile_rows(&actions.client)
            .await?
            .into_iter()
            .find(|row| &row.id == id)
        else {
            return Ok(MayReply::refused("May profile is unavailable."));
        };
        if row.environment != MayProfileEnvironment::Local {
            return Ok(MayReply::refused(
                "This profile does not use the host workspace.",
            ));
        }
        Some(row.name)
    } else {
        None
    };
    let scope = identity_of(&json!([ctx.instance, ctx.session, profile, checkouts]));
    let input = json!({
        "root":root, "repo":repo, "profile":session.profile_id, "scope":scope,
        "change":change.map(|(revision,level)| json!({"revision":revision,"level":level})),
    });
    let mut command = Command::new(MAY_BIN);
    command
        .arg("--flyco-project-access")
        .current_dir(&actions.home);
    let Ok(bytes) = checkpoint::run_private(
        command,
        input.to_string().into_bytes(),
        &actions.home,
        actions.agent.as_ref(),
    )
    .await
    else {
        return Ok(MayReply::refused(if change.is_some() {
            "Project access could not be saved. Refresh and check the current decision."
        } else {
            "May could not read project access for this workspace."
        }));
    };
    let sheet: Sheet = serde_json::from_slice(&bytes)
        .map_err(|_| MayError::Protocol("Invalid May access response.".to_owned()))?;
    if let Some((old, level)) = change {
        if !sheet.saved || sheet.level != level || sheet.revision == old {
            return Ok(MayReply::refused(
                "Project access did not read back as saved.",
            ));
        }
        notify_changed(&ctx).await?;
    }
    Ok(MayReply::Workspace {
        view: MayWorkspaceView::Access {
            access: Box::new(MayAccess {
                repo: repo.map(str::to_owned),
                profile,
                checkouts,
                forge: sheet.forge,
                revision: sheet.revision,
                level: sheet.level,
                choices: sheet.choices,
                saved: sheet.saved,
                inherited: sheet.inherited,
                writable: sheet.writable,
            }),
        },
    })
}
