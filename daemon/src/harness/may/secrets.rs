//! May's keychain is authoritative. Only scoped names can leave this helper.

use flyco_core::may::{
    MayReply, MaySecretRequest, MayWorkspaceRequest as Request, MayWorkspaceView,
};
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;

use super::profiles::notify_changed;
use super::work::identity_of;
use super::{MAY_BIN, MayActions, MayError, checkpoint};

#[derive(Clone)]
pub(super) struct Binding(uuid::Uuid);

impl Binding {
    pub(super) fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

impl std::fmt::Debug for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Binding(private)")
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    Secrets {
        revision: String,
        entries: Vec<MaySecretRequest>,
    },
    Changed,
    Unavailable,
}

fn unavailable() -> MayReply {
    MayReply::refused("May could not verify the keychain or its names index.")
}

pub(super) async fn perform(actions: &MayActions, request: &Request) -> Result<MayReply, MayError> {
    let _gate = actions.write_gate.lock().await;
    let Some(session) = actions.client.get_session(&actions.session).await? else {
        return Ok(MayReply::refused("May session is unavailable."));
    };
    let write = !matches!(request, Request::Secrets);
    let binding = identity_of(&json!([
        actions.secret_binding.0,
        session.id,
        session.profile_id
    ]));
    let body = json!({
        "session": actions.session,
        "binding": binding,
        "change": write.then_some(request),
    });
    let mut command = Command::new(MAY_BIN);
    command.arg("--flyco-secrets").current_dir(&actions.home);
    let Ok(bytes) = checkpoint::run_private(
        command,
        body.to_string().into_bytes(),
        &actions.home,
        actions.agent.as_ref(),
    )
    .await
    else {
        return Ok(unavailable());
    };
    // Do not forward parse errors: they can quote native input.
    let view = match serde_json::from_slice::<Response>(&bytes) {
        Ok(Response::Secrets { revision, entries }) => {
            MayWorkspaceView::Secrets { revision, entries }
        }
        Ok(Response::Changed) => {
            return Ok(MayReply::refused(
                "Secret changed. Refresh and review the selected name and scope.",
            ));
        }
        Ok(Response::Unavailable) | Err(_) => return Ok(unavailable()),
    };
    if !request.accepts(&view) {
        return Ok(MayReply::refused(
            "No verified change. Refresh the secret list.",
        ));
    }
    if write {
        notify_changed(&actions.work()).await?;
    }
    Ok(MayReply::Workspace { view })
}
