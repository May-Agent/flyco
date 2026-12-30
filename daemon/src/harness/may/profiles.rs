//! `MayAction::Profiles` / `MayAction::EditProfiles` — the profile rows,
//! folders and the session's own placement, read and written through
//! May's profile routes.
//!
//! The view never names a session other than the live one: `session` is
//! populated only while the selected profile is the session's own, and
//! only the folders' ids and names leave the listing — no foreign
//! titles, previews or ids. A selected container profile lists folders
//! without ever preparing its runtime (no `sessions` read), so it is
//! never a delete or folder-create target. Writes run under the
//! session's write gate — one validated listing re-read, refuse a stale
//! revision or absent target, write one field, then verify the fresh
//! view reads the change back; a landed write posts `ProfilesChanged`
//! so the invalidation stays driver-side.

use flyco_core::may::{
    MayFolder, MayProfileChange, MayProfileEnvironment, MayProfileRow, MayProfileSession,
    MayProfileView, MayReply,
};
use serde::Deserialize;

use super::MayError;
use super::client::{MayClient, REQUEST_BUDGET};
use super::work::{WorkContext, identity_of};

/// `GET /api/profiles/{id}/sessions` is refused on a container profile —
/// it would prepare the runtime. Only local listings are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ApiEnvironment {
    /// On the host.
    Local,
    /// In a container — the listing stays unread.
    Container {},
}

/// `GET /api/profiles` — the row fields a client shows.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiProfile {
    id: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    environment: Option<ApiEnvironment>,
    #[serde(default)]
    location_aware: bool,
    #[serde(default)]
    pinned_limit: i32,
    #[serde(default)]
    sort_order: i32,
}

/// `GET /api/profiles/{id}/sessions`. The sections are mandatory — a
/// listing missing one is malformed, not empty.
#[derive(Debug, Deserialize)]
struct ApiProfileSessions {
    profile: ApiProfile,
    pinned: Vec<ApiPinnedItem>,
    regular: Vec<ApiSessionRow>,
    archived: Vec<ApiSessionRow>,
}

/// One pinned row — a bare session or a folder grouping sessions.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ApiPinnedItem {
    /// A pinned session at top level.
    Session(Box<ApiSessionRow>),
    /// A folder and its sessions — `sessions` is mandatory: a folder
    /// without the list is malformed, not empty.
    Folder {
        /// Folder id.
        id: String,
        /// Folder name.
        name: String,
        /// Order in the pinned section.
        #[serde(default)]
        sort_order: i32,
        /// The grouped sessions — counted for occupancy, never shown.
        sessions: Vec<ApiSessionRow>,
    },
}

/// The session fields the view needs — nothing else is read out.
#[derive(Debug, Deserialize)]
struct ApiSessionRow {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    folder_id: Option<String>,
    /// The row's own profile binding — validated against the listing.
    #[serde(default)]
    profile_id: Option<String>,
}

/// `POST /api/profiles/{id}/folders` — the created row.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiFolder {
    id: String,
    profile_id: String,
}

/// `{ok:true}` — the folder/profile write acknowledgements.
#[derive(Debug, Deserialize)]
pub(super) struct ApiOk {
    pub(super) ok: bool,
}

/// A selected profile's validated listing — the folders the view shows
/// and the occupancy the write guards count, computed once under the
/// write gate so a delete can never race a re-read.
struct Listing {
    /// The folders the view shows.
    folders: Vec<MayFolder>,
    /// Sessions inside each folder — occupancy only, identities die here.
    folder_sessions: std::collections::HashMap<String, usize>,
    /// Sessions anywhere in the listing — the delete guard's count.
    total_sessions: usize,
    /// The session's own row — only populated on the session's own
    /// profile.
    own: Option<MayProfileSession>,
}

impl MayClient {
    /// `GET /api/profiles`.
    async fn profiles(&self) -> Result<Vec<ApiProfile>, MayError> {
        self.call("GET", "/api/profiles", None, REQUEST_BUDGET, "profiles")
            .await
    }

    /// `GET /api/profiles/{id}/sessions` — the selected profile's own
    /// listing; the caller verifies `profile.id`.
    async fn profile_sessions(&self, id: &str) -> Result<ApiProfileSessions, MayError> {
        self.call(
            "GET",
            &format!("/api/profiles/{id}/sessions"),
            None,
            REQUEST_BUDGET,
            "profile sessions",
        )
        .await
    }

    /// `POST /api/profiles {name}`.
    async fn create_profile(&self, name: &str) -> Result<ApiProfile, MayError> {
        self.call(
            "POST",
            "/api/profiles",
            Some(serde_json::json!({ "name": name }).to_string().into()),
            REQUEST_BUDGET,
            "create profile",
        )
        .await
    }

    /// `PUT /api/profiles/{id}` — one field per write.
    async fn update_profile(
        &self,
        id: &str,
        body: serde_json::Value,
    ) -> Result<ApiProfile, MayError> {
        self.call(
            "PUT",
            &format!("/api/profiles/{id}"),
            Some(body.to_string().into()),
            REQUEST_BUDGET,
            "update profile",
        )
        .await
    }

    /// `DELETE /api/profiles/{id}`.
    async fn delete_profile(&self, id: &str) -> Result<ApiOk, MayError> {
        self.call(
            "DELETE",
            &format!("/api/profiles/{id}"),
            None,
            REQUEST_BUDGET,
            "delete profile",
        )
        .await
    }

    /// `POST /api/profiles/{id}/folders {name}`.
    async fn create_folder(&self, profile: &str, name: &str) -> Result<ApiFolder, MayError> {
        self.call(
            "POST",
            &format!("/api/profiles/{profile}/folders"),
            Some(serde_json::json!({ "name": name }).to_string().into()),
            REQUEST_BUDGET,
            "create folder",
        )
        .await
    }

    /// `PUT /api/folders/{id}` — one field per write.
    async fn update_folder(&self, id: &str, body: serde_json::Value) -> Result<ApiOk, MayError> {
        self.call(
            "PUT",
            &format!("/api/folders/{id}"),
            Some(body.to_string().into()),
            REQUEST_BUDGET,
            "update folder",
        )
        .await
    }

    /// `DELETE /api/folders/{id}`.
    async fn delete_folder(&self, id: &str) -> Result<ApiOk, MayError> {
        self.call(
            "DELETE",
            &format!("/api/folders/{id}"),
            None,
            REQUEST_BUDGET,
            "delete folder",
        )
        .await
    }
}

/// A path-safe target id — profile and folder ids interpolate into
/// request URLs; anything outside the May id alphabet never reaches
/// the wire.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What a read produced: the client view plus the occupancy the write
/// guards count — computed in one pass so a delete can never race a
/// second listing.
struct Snapshot {
    /// The client-facing view.
    view: MayProfileView,
    /// Sessions inside each folder of the selected profile.
    folder_sessions: std::collections::HashMap<String, usize>,
    /// Sessions anywhere in the selected profile's listing.
    total_sessions: usize,
}

/// `MayAction::Profiles` — the whole view: every profile row, the
/// selected profile's folders, and the session's own row only when the
/// selected profile is the session's own.
pub(super) async fn view(
    context: &WorkContext,
    selected: Option<&str>,
) -> Result<MayReply, MayError> {
    match snapshot(context, selected).await? {
        Some(found) => Ok(MayReply::Profiles { view: found.view }),
        None => Ok(MayReply::refused(
            "that profile is not in the list — refresh".to_owned(),
        )),
    }
}

/// One consistent read: the profile list, the session's own binding and
/// — for a local selected profile — its listing, validated once.
async fn snapshot(
    context: &WorkContext,
    selected: Option<&str>,
) -> Result<Option<Snapshot>, MayError> {
    let (doc, rows) = tokio::try_join!(
        context.client.get_session(&context.session),
        profile_rows(&context.client),
    )?;
    let doc = doc
        .ok_or_else(|| MayError::Protocol("the session vanished from its own daemon".to_owned()))?;
    let current = doc.profile_id.clone().ok_or_else(|| {
        MayError::Protocol("the session names no profile — nothing to organize".to_owned())
    })?;

    if !rows.iter().any(|row| row.id == current) {
        return Err(MayError::Protocol(
            "the session's own profile is missing from the list".to_owned(),
        ));
    }
    let selected_id = selected.unwrap_or(&current).to_owned();

    // A container profile's listing would start its runtime — read it
    // never; a local one hands the folders and, for the session's own
    // profile, the session's own row.
    let Some(selected_row) = rows.iter().find(|row| row.id == selected_id) else {
        return Ok(None);
    };
    let listing = if selected_row.environment == MayProfileEnvironment::Local {
        let raw = context.client.profile_sessions(&selected_id).await?;
        if raw.profile.id != selected_id {
            return Err(MayError::Protocol(
                "the sessions listing answered a different profile".to_owned(),
            ));
        }
        Some(validated_listing(context, &selected_id, &current, &raw)?)
    } else {
        None
    };

    let mut view = MayProfileView {
        revision: String::new(),
        profiles: rows,
        selected: selected_id,
        current,
        folders: listing.as_ref().map_or_default(|l| l.folders.clone()),
        session: listing.as_ref().and_then(|l| l.own.clone()),
    };
    view.revision = view_revision(context, &view);
    Ok(Some(Snapshot {
        view,
        folder_sessions: listing
            .as_ref()
            .map_or_default(|l| l.folder_sessions.clone()),
        total_sessions: listing.as_ref().map_or(0, |l| l.total_sessions),
    }))
}

pub(super) async fn profile_rows(client: &MayClient) -> Result<Vec<MayProfileRow>, MayError> {
    let profiles = client.profiles().await?;
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::with_capacity(profiles.len());
    for profile in profiles {
        if !seen.insert(profile.id.clone()) {
            return Err(MayError::Protocol(
                "the profile list carried a duplicate id".to_owned(),
            ));
        }
        rows.push(row_of(profile)?);
    }
    Ok(rows)
}

/// The listing decoded and validated once: folder ids unique, the
/// session's own row found exactly once on its own profile and absent
/// elsewhere — occupancy counted, identities never carried out.
fn validated_listing(
    context: &WorkContext,
    selected: &str,
    current: &str,
    raw: &ApiProfileSessions,
) -> Result<Listing, MayError> {
    let mut folders = Vec::new();
    let mut folder_sessions = std::collections::HashMap::new();
    let mut total = 0_usize;
    let mut own: Option<MayProfileSession> = None;
    let mut own_seen = false;

    let mut check = |row: &ApiSessionRow,
                     pinned_bucket: bool,
                     archived_bucket: bool,
                     folder: Option<&str>|
     -> Result<(), MayError> {
        if row.id != context.session {
            return Ok(());
        }
        if own_seen {
            return Err(MayError::Protocol(
                "the session appears twice in one listing".to_owned(),
            ));
        }
        own_seen = true;
        if row.profile_id.as_deref() != Some(selected) {
            return Err(MayError::Protocol(
                "the session's listing row names another profile".to_owned(),
            ));
        }
        if row.pinned != pinned_bucket || row.archived != archived_bucket {
            return Err(MayError::Protocol(
                "the session's flags disagree with its listing section".to_owned(),
            ));
        }
        if row.folder_id.as_deref() != folder {
            return Err(MayError::Protocol(
                "the session's folder row is inconsistent".to_owned(),
            ));
        }
        own = Some(MayProfileSession {
            title: row.title.clone(),
            pinned: row.pinned,
            archived: row.archived,
            folder_id: row.folder_id.clone(),
        });
        Ok(())
    };

    for item in &raw.pinned {
        match item {
            ApiPinnedItem::Session(row) => {
                total += 1;
                check(row, true, false, None)?;
            }
            ApiPinnedItem::Folder {
                id,
                name,
                sort_order,
                sessions,
            } => {
                if !safe_id(id) || folder_sessions.contains_key(id) {
                    return Err(MayError::Protocol(
                        "the listing carried an unusable or duplicate folder".to_owned(),
                    ));
                }
                for row in sessions {
                    check(row, true, false, Some(id))?;
                }
                total += sessions.len();
                folder_sessions.insert(id.clone(), sessions.len());
                folders.push(MayFolder {
                    id: id.clone(),
                    name: name.clone(),
                    sort_order: *sort_order,
                });
            }
        }
    }
    for row in &raw.regular {
        total += 1;
        check(row, false, false, None)?;
    }
    for row in &raw.archived {
        total += 1;
        check(row, false, true, None)?;
    }

    if selected == current && !own_seen {
        return Err(MayError::Protocol(
            "the session is missing from its own profile's listing".to_owned(),
        ));
    }
    if selected != current && own_seen {
        return Err(MayError::Protocol(
            "the session appears under a profile it is not bound to".to_owned(),
        ));
    }
    Ok(Listing {
        folders,
        folder_sessions,
        total_sessions: total,
        own,
    })
}

/// `MayAction::EditProfiles` — under the write gate: one validated
/// read, refuse a stale revision or absent target, write the single
/// field, then verify the fresh view reads the change back.
pub(super) async fn edit(
    context: &WorkContext,
    profile: &str,
    revision: &str,
    change: &MayProfileChange,
) -> Result<MayReply, MayError> {
    let _gate = context.write_gate.lock().await;
    let Some(before) = snapshot(context, Some(profile)).await? else {
        return Ok(MayReply::refused(
            "that profile is not in the list — refresh".to_owned(),
        ));
    };
    if before.view.revision != revision {
        return Ok(MayReply::refused(
            "the profiles changed since they were read — refresh".to_owned(),
        ));
    }
    match change {
        MayProfileChange::CreateProfile { name } => create_profile(context, &before, name).await,
        MayProfileChange::RenameProfile { name } => {
            update_profile_field(context, &before, "name", checked_name(name)?.into()).await
        }
        MayProfileChange::SetIcon { icon } => {
            let icon = icon.trim().to_owned();
            if icon.is_empty() {
                return Ok(MayReply::refused("an icon needs a name".to_owned()));
            }
            update_profile_field(context, &before, "icon", icon.into()).await
        }
        MayProfileChange::SetLocationAware { enabled } => {
            update_profile_field(
                context,
                &before,
                "locationAware",
                serde_json::json!(enabled),
            )
            .await
        }
        MayProfileChange::SetProfileOrder { order } => {
            update_profile_field(context, &before, "sortOrder", serde_json::json!(order)).await
        }
        MayProfileChange::DeleteProfile => delete_profile(context, &before).await,
        MayProfileChange::CreateFolder { name } => create_folder(context, &before, name).await,
        MayProfileChange::RenameFolder { folder, name } => {
            update_folder_field(context, &before, folder, "name", checked_name(name)?.into()).await
        }
        MayProfileChange::SetFolderOrder { folder, order } => {
            update_folder_field(
                context,
                &before,
                folder,
                "sortOrder",
                serde_json::json!(order),
            )
            .await
        }
        MayProfileChange::DeleteFolder { folder } => delete_folder(context, &before, folder).await,
        MayProfileChange::RenameSession { title } => rename_session(context, &before, title).await,
        MayProfileChange::PlaceSession { pinned, folder } => {
            place_session(context, &before, *pinned, folder.as_deref()).await
        }
    }
}

/// `CreateProfile` — the new row must carry a fresh safe id and the
/// asked name; the fresh view selects it.
async fn create_profile(
    context: &WorkContext,
    before: &Snapshot,
    name: &str,
) -> Result<MayReply, MayError> {
    let name = checked_name(name)?;
    let created = context.client.create_profile(&name).await?;
    if !safe_id(&created.id) || before.view.profiles.iter().any(|row| row.id == created.id) {
        return Err(MayError::Protocol(
            "the created profile's id is unusable".to_owned(),
        ));
    }
    let created_id = created.id;
    let reselect = created_id.clone();
    changed(context, Some(&reselect), move |view| {
        view.selected == created_id
            && view
                .profiles
                .iter()
                .any(|row| row.id == created_id && row.name == name)
    })
    .await
}

/// The profile-field writes — `RenameProfile`, `SetIcon`,
/// `SetLocationAware`, `SetProfileOrder`: one field per PUT, the
/// readback proves the field on the same profile.
async fn update_profile_field(
    context: &WorkContext,
    before: &Snapshot,
    field: &str,
    value: serde_json::Value,
) -> Result<MayReply, MayError> {
    let profile = before.view.selected.clone();
    let updated = context
        .client
        .update_profile(&profile, serde_json::json!({ field: value }))
        .await?;
    if updated.id != profile {
        return Err(MayError::Protocol(
            "the profile write answered a different profile".to_owned(),
        ));
    }
    let expected = value;
    let field_name = field.to_owned();
    let target = profile.clone();
    changed(context, Some(&profile), move |view| {
        view.profiles.iter().any(|row| {
            row.id == target
                && match field_name.as_str() {
                    "name" => serde_json::json!(row.name) == expected,
                    "icon" => serde_json::json!(row.icon) == expected,
                    "locationAware" => serde_json::json!(row.location_aware) == expected,
                    "sortOrder" => serde_json::json!(row.sort_order) == expected,
                    _ => false,
                }
        })
    })
    .await
}

/// `DeleteProfile` — the live profile, the Build shell and container
/// profiles are off-limits; an occupied local profile keeps its rows.
async fn delete_profile(context: &WorkContext, before: &Snapshot) -> Result<MayReply, MayError> {
    let profile = before.view.selected.clone();
    let row = before
        .view
        .profiles
        .iter()
        .find(|row| row.id == profile)
        .expect("selected is a listed row");
    if profile == before.view.current {
        return Ok(MayReply::refused(
            "the session's own profile cannot be deleted".to_owned(),
        ));
    }
    if row.slug.as_deref() == Some("build") {
        return Ok(MayReply::refused(
            "the built-in Build profile cannot be deleted".to_owned(),
        ));
    }
    if row.environment == MayProfileEnvironment::Container {
        return Ok(MayReply::refused(
            "a container profile cannot be deleted here".to_owned(),
        ));
    }
    if before.total_sessions > 0 {
        return Ok(MayReply::refused(
            "that profile still holds sessions — empty it first".to_owned(),
        ));
    }
    let ok = context.client.delete_profile(&profile).await?;
    if !ok.ok {
        return Err(MayError::Protocol(
            "the profile delete was not acknowledged".to_owned(),
        ));
    }
    // Deleting the selected view returns to the session's own.
    changed(context, Some(&before.view.current), move |view| {
        view.profiles.iter().all(|row| row.id != profile)
    })
    .await
}

/// `CreateFolder` — local profiles only; the created id must be fresh
/// and the write must answer the profile it was sent to.
async fn create_folder(
    context: &WorkContext,
    before: &Snapshot,
    name: &str,
) -> Result<MayReply, MayError> {
    let profile = before.view.selected.clone();
    if before
        .view
        .profiles
        .iter()
        .any(|row| row.id == profile && row.environment == MayProfileEnvironment::Container)
    {
        return Ok(MayReply::refused(
            "folders belong to local profiles".to_owned(),
        ));
    }
    let name = checked_name(name)?;
    let created = context.client.create_folder(&profile, &name).await?;
    if !safe_id(&created.id)
        || created.profile_id != profile
        || before.view.folders.iter().any(|f| f.id == created.id)
    {
        return Err(MayError::Protocol(
            "the created folder's identity is unusable".to_owned(),
        ));
    }
    changed(context, Some(&profile), move |view| {
        view.folders
            .iter()
            .any(|f| f.id == created.id && f.name == name)
    })
    .await
}

/// `RenameFolder`/`SetFolderOrder` — one field per PUT, the readback
/// proves the field on the same folder.
async fn update_folder_field(
    context: &WorkContext,
    before: &Snapshot,
    folder: &str,
    field: &str,
    value: serde_json::Value,
) -> Result<MayReply, MayError> {
    require_folder(&before.view, folder)?;
    let ok = context
        .client
        .update_folder(folder, serde_json::json!({ field: value }))
        .await?;
    if !ok.ok {
        return Err(MayError::Protocol(
            "the folder write was not acknowledged".to_owned(),
        ));
    }
    let profile = before.view.selected.clone();
    let folder_id = folder.to_owned();
    let field_name = field.to_owned();
    changed(context, Some(&profile), move |view| {
        view.folders.iter().any(|f| {
            f.id == folder_id
                && match field_name.as_str() {
                    "name" => serde_json::json!(f.name) == value,
                    "sortOrder" => serde_json::json!(f.sort_order) == value,
                    _ => false,
                }
        })
    })
    .await
}

/// `DeleteFolder` — a folder still grouping sessions stays.
async fn delete_folder(
    context: &WorkContext,
    before: &Snapshot,
    folder: &str,
) -> Result<MayReply, MayError> {
    require_folder(&before.view, folder)?;
    if before.folder_sessions.get(folder).is_some_and(|n| *n > 0) {
        return Ok(MayReply::refused(
            "that folder still holds sessions — empty it first".to_owned(),
        ));
    }
    let ok = context.client.delete_folder(folder).await?;
    if !ok.ok {
        return Err(MayError::Protocol(
            "the folder delete was not acknowledged".to_owned(),
        ));
    }
    let profile = before.view.selected.clone();
    let folder_id = folder.to_owned();
    changed(context, Some(&profile), move |view| {
        view.folders.iter().all(|f| f.id != folder_id)
    })
    .await
}

/// `RenameSession` — the session's own row only.
async fn rename_session(
    context: &WorkContext,
    before: &Snapshot,
    title: &str,
) -> Result<MayReply, MayError> {
    require_own_session(&before.view)?;
    let title = checked_name(title)?;
    let patched = context
        .client
        .patch_session(
            &context.session,
            &super::client::SessionPatch {
                title: Some(title.clone()),
                ..super::client::SessionPatch::default()
            },
        )
        .await?;
    if patched.id != context.session {
        return Err(MayError::Protocol(
            "the session rename answered a different session".to_owned(),
        ));
    }
    let profile = before.view.selected.clone();
    changed(context, Some(&profile), move |view| {
        view.session
            .as_ref()
            .is_some_and(|s| s.title.as_deref() == Some(title.as_str()))
    })
    .await
}

/// `PlaceSession` — pin/move in one PATCH; archived sessions and
/// folders outside the view are refused.
async fn place_session(
    context: &WorkContext,
    before: &Snapshot,
    pinned: bool,
    folder: Option<&str>,
) -> Result<MayReply, MayError> {
    let session = require_own_session(&before.view)?;
    if session.archived {
        return Ok(MayReply::refused(
            "an archived session cannot be placed — unarchive it first".to_owned(),
        ));
    }
    if let Some(folder) = folder {
        require_folder(&before.view, folder)?;
        if !pinned {
            return Ok(MayReply::refused(
                "a folder holds only pinned sessions".to_owned(),
            ));
        }
    }
    let folder = folder.map(str::to_owned);
    let patched = context
        .client
        .patch_session(
            &context.session,
            &super::client::SessionPatch {
                pinned: Some(pinned),
                folder_id: Some(folder.clone()),
                ..super::client::SessionPatch::default()
            },
        )
        .await?;
    if patched.id != context.session {
        return Err(MayError::Protocol(
            "the session move answered a different session".to_owned(),
        ));
    }
    let profile = before.view.selected.clone();
    changed(context, Some(&profile), move |view| {
        view.session
            .as_ref()
            .is_some_and(|s| s.pinned == pinned && s.folder_id == folder)
    })
    .await
}

/// A landed write — posts `ProfilesChanged`, then answers the fresh
/// view after verifying the change read back. A mismatch is a
/// sanitized protocol failure — the write hit the wire but the world
/// refused to show it.
async fn changed(
    context: &WorkContext,
    selected: Option<&str>,
    verify: impl Fn(&MayProfileView) -> bool,
) -> Result<MayReply, MayError> {
    notify_changed(context).await?;
    let MayReply::Profiles { view } = view(context, selected).await? else {
        return Err(MayError::Protocol(
            "the profiles view is unreadable".to_owned(),
        ));
    };
    if !verify(&view) {
        return Err(MayError::Protocol(
            "the profile write did not read back as asked".to_owned(),
        ));
    }
    Ok(MayReply::Profiles { view })
}

pub(super) async fn notify_changed(context: &WorkContext) -> Result<(), MayError> {
    notify(context, |ack| super::Command::ProfilesChanged { ack }).await
}

/// A bots write landed — dirties only the `Bots` section.
pub(super) async fn notify_bots_changed(context: &WorkContext) -> Result<(), MayError> {
    notify(context, |ack| super::Command::BotsChanged { ack }).await
}

async fn notify(
    context: &WorkContext,
    command: impl FnOnce(tokio::sync::oneshot::Sender<Result<(), MayError>>) -> super::Command,
) -> Result<(), MayError> {
    let (ack, outcome) = tokio::sync::oneshot::channel();
    context
        .command_tx
        .send(command(ack))
        .await
        .map_err(|_| MayError::Stopped)?;
    outcome.await.map_err(|_| MayError::Stopped)?
}

/// A non-blank display name — trimmed; the error never echoes content.
fn checked_name(name: &str) -> Result<String, MayError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(MayError::Protocol(
            "a name must be at least one visible character".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// The folder the change names must be one this view listed.
fn require_folder(view: &MayProfileView, folder: &str) -> Result<(), MayError> {
    if !safe_id(folder) || !view.folders.iter().any(|f| f.id == *folder) {
        return Err(MayError::Protocol(
            "that folder is not in the selected profile — refresh".to_owned(),
        ));
    }
    Ok(())
}

/// The session row exists only on the session's own profile.
fn require_own_session(view: &MayProfileView) -> Result<&MayProfileSession, MayError> {
    view.session.as_ref().ok_or_else(|| {
        MayError::Protocol("the session's row lives on its own profile — select it".to_owned())
    })
}

/// One `ApiProfile` → the row — only listed fields, verified shape.
fn row_of(profile: ApiProfile) -> Result<MayProfileRow, MayError> {
    if !safe_id(&profile.id) {
        return Err(MayError::Protocol(
            "a profile id arrived in an unsafe form".to_owned(),
        ));
    }
    let Some(name) = profile.name else {
        return Err(MayError::Protocol(
            "a profile row came with no name".to_owned(),
        ));
    };
    let Some(environment) = profile.environment else {
        return Err(MayError::Protocol(
            "a profile row came with no environment".to_owned(),
        ));
    };
    Ok(MayProfileRow {
        id: profile.id,
        name,
        icon: profile.icon,
        slug: profile.slug,
        environment: match environment {
            ApiEnvironment::Local => MayProfileEnvironment::Local,
            ApiEnvironment::Container {} => MayProfileEnvironment::Container,
        },
        location_aware: profile.location_aware,
        pinned_limit: profile.pinned_limit,
        sort_order: profile.sort_order,
    })
}

/// The view's revision — the open, the session and the whole view
/// minus the revision field itself.
fn view_revision(context: &WorkContext, view: &MayProfileView) -> String {
    identity_of(&serde_json::json!([
        context.instance,
        context.session,
        view.profiles,
        view.selected,
        view.current,
        view.folders,
        view.session,
    ]))
}
