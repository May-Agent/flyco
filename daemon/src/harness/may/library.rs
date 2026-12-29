//! May's preview routes read entire files into memory. Use the same
//! session layout and unprivileged, descriptor-relative reads as restores
//! so the size bound applies before either daemon allocates the body.

use flyco_core::may::library::{CHUNK_BYTES, LibraryEntry, LibraryPage, LibraryRead};
use flyco_core::may::{MayReply, MayWorkspaceView};
use serde::Deserialize;
use serde_json::json;

use super::{MayActions, MayError, checkpoint};

const LIBRARY: &str = concat!(
    include_str!("scripts/checkpoint_files.py"),
    include_str!("scripts/library.py")
);

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResultPage {
    Directory {
        entries: Vec<LibraryEntry>,
        more: bool,
    },
    Chunk {
        bytes: String,
    },
    Changed,
    Unavailable,
    TooLarge,
}

pub(super) async fn load(
    actions: &MayActions,
    directory: &LibraryPage,
    target: Option<&LibraryRead>,
) -> Result<MayReply, MayError> {
    let Some(session) = actions.client.get_session(&actions.session).await? else {
        return Ok(MayReply::refused("May session is unavailable."));
    };
    let input = json!({
        "session": actions.session,
        "instance": actions.instance,
        "profile": session.profile_id,
        "directory": directory,
        "target": target,
        "limit": CHUNK_BYTES,
    });
    let output = checkpoint::run_helper(
        LIBRARY,
        &[],
        input.to_string().into_bytes(),
        &actions.home,
        actions.agent.as_ref(),
    )
    .await?;
    let page = serde_json::from_slice(&output)
        .map_err(|_| MayError::Protocol("Invalid May library response.".to_owned()))?;
    let view = match (page, target) {
        (ResultPage::Directory { entries, more }, None) => MayWorkspaceView::Library {
            directory: directory.clone(),
            entries,
            more,
        },
        (ResultPage::Chunk { bytes }, Some(target)) => MayWorkspaceView::File {
            target: target.clone(),
            bytes,
        },
        (ResultPage::Changed, _) => {
            return Ok(MayReply::refused(
                "File changed. Refresh the directory and reopen it.",
            ));
        }
        (ResultPage::Unavailable, _) => {
            return Ok(MayReply::refused("This library item is unavailable."));
        }
        (ResultPage::TooLarge, _) => {
            return Ok(MayReply::refused(
                "Too many entries to list this directory.",
            ));
        }
        _ => {
            return Err(MayError::Protocol(
                "Unexpected May library response.".to_owned(),
            ));
        }
    };
    Ok(MayReply::Workspace { view })
}
