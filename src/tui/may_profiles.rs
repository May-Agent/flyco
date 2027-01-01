//! `/profile` — the May session's profiles surface: every profile row,
//! the selected profile's folders and the live session's own row,
//! edited in place.
//!
//! Row keys only ever act on the loaded view: a highlighted profile is
//! just a cursor until `Enter` loads it, so `d`/`r`/`i`/`l`/`[`/`]`/`f`
//! on a non-selected profile never writes the still-loaded one. A
//! refresh re-reads the selected profile; it never rebases a typed
//! edit onto a view it wasn't written against — the editor and a
//! pending confirm die with the view that spawned them. Text lives in
//! the overlay's own composer — private, off the prompt history.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::SessionId;
use flyco_core::may::{
    MayAction, MayProfileChange, MayProfileEnvironment, MayProfileRow, MayProfileView, MayReply,
    MayWorkspaceRequest,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::tui::input::Composer;
use crate::tui::may_connections::Launch;
use crate::tui::may_library::{self, SaveFile};
use crate::tui::may_workspace::Workspace;
use crate::tui::mcp_registry::{Registry, RegistryAction, RegistryReply};
use crate::tui::render::centered_rect;

/// One navigable row — a profile, one of its folders, or the live
/// session's own row.
#[derive(Debug)]
enum Row {
    /// A profile — `Enter` selects it for viewing; only the selected
    /// one's row accepts edits.
    Profile(String),
    /// A folder of the selected profile.
    Folder(String),
    /// The live session — rename/pin/place actions apply here.
    Session,
}

impl Row {
    /// The row's identity across refreshes — the session is singular.
    fn id(&self) -> &str {
        match self {
            Self::Profile(id) | Self::Folder(id) => id,
            Self::Session => "#session",
        }
    }
}

/// The open text editor plus what it writes on Enter.
#[derive(Debug)]
struct Edit {
    /// What the text becomes.
    purpose: EditPurpose,
    /// The typed value — off the prompt history.
    composer: Composer,
}

/// What an editor's text becomes.
#[derive(Debug, Clone, Copy)]
enum EditPurpose {
    /// New profile name.
    CreateProfile,
    /// Selected profile's new name.
    RenameProfile,
    /// Selected profile's new icon.
    SetIcon,
    /// New folder name on the selected profile.
    CreateFolder,
    /// The focused folder's new name.
    RenameFolder,
    /// The session's new title.
    RenameSession,
}

impl EditPurpose {
    /// The prompt label beside the input.
    const fn prompt(self) -> &'static str {
        match self {
            Self::CreateProfile => "new profile name",
            Self::RenameProfile => "profile name",
            Self::SetIcon => "icon",
            Self::CreateFolder => "new folder name",
            Self::RenameFolder => "folder name",
            Self::RenameSession => "session title",
        }
    }
}

/// A delete awaiting `y` — the exact saved name is rendered beside it.
#[derive(Debug)]
struct Confirm {
    /// The change `y` submits.
    change: MayProfileChange,
    /// "profile \"Daily\"" / "folder \"reviews\"" — as armed.
    target: String,
}

/// What one key produced — the app dispatches the reads and writes.
#[derive(Debug)]
pub(super) enum ProfilesOutcome {
    /// Handled inside the overlay.
    None,
    /// Esc asked for the transcript.
    Close,
    /// Re-read — `None` is the session's own profile.
    Load(Option<String>),
    /// One write, bound to the view it was made under.
    Edit(Box<MayProfileChange>),
    /// An explicit workspace read or edit.
    Workspace(MayWorkspaceRequest),
    /// Explicit local download, never a May write.
    SaveFile(SaveFile),
    /// The user's account registry is never sent over the May wire.
    Registry(Box<RegistryAction>),
}

/// Where the overlay is on a refresh — an in-flight read queues at most
/// one follow-up; a failure blocks until the user asks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Refresh {
    /// Take the refresh.
    Now,
    /// One queued behind the in-flight read.
    Queued,
    /// A failure — refreshes stop until `R` explicitly asks.
    Blocked,
}

/// The overlay's own state.
#[derive(Debug)]
pub struct MayProfilesOverlay {
    /// The session this overlay is bound to — keys die on another.
    pub session: SessionId,
    /// The reply generation currently awaited.
    pub generation: u64,
    /// A read or write is in flight.
    pub loading: bool,
    /// The last loaded view — `None` until the first reply lands.
    view: Option<MayProfileView>,
    workspace: Option<Workspace>,
    registry: Option<Registry>,
    launch: Option<Launch>,
    /// Cursor over `rows`.
    cursor: usize,
    /// Row cache — rebuilt from the view.
    rows: Vec<Row>,
    /// First visible row.
    scroll: usize,
    /// The open text editor.
    editor: Option<Edit>,
    /// A delete awaiting confirmation.
    confirm: Option<Confirm>,
    /// A one-line notice — a refusal or an error, cleared by the next
    /// key (the key still acts).
    notice: Option<String>,
    /// A hard failure — retry hints draw instead of the surface.
    failed: Option<String>,
    /// Event-refresh state.
    refresh: Refresh,
    /// A replayed invalidation — flushes into at most one refresh on
    /// the first live item, like the work panel's catch-up.
    catchup: bool,
    /// `R`'s cooldown after a failed read.
    retry_after: Option<std::time::Instant>,
}

impl MayProfilesOverlay {
    /// The opening read is issued by the caller — the overlay starts
    /// loading, bound to this session and generation.
    #[must_use]
    pub const fn new(session: SessionId, generation: u64) -> Self {
        Self {
            session,
            generation,
            loading: true,
            view: None,
            workspace: None,
            registry: None,
            launch: None,
            cursor: 0,
            rows: Vec::new(),
            scroll: 0,
            editor: None,
            confirm: None,
            notice: None,
            failed: None,
            refresh: Refresh::Now,
            catchup: false,
            retry_after: None,
        }
    }

    /// Direct `/mcp` or `/connect` entry. Keep the first request for retries.
    pub fn open_tool(&mut self, request: MayWorkspaceRequest, args: &str) {
        self.launch = Some(Launch::new(request, args));
    }

    /// Paste — into the open editor only, never mid-flight.
    pub fn paste(&mut self, text: &str) {
        if self.loading {
            return;
        }
        if let Some(registry) = &mut self.registry {
            registry.paste(text);
        } else if let Some(workspace) = &mut self.workspace {
            workspace.paste(text);
        } else if let Some(edit) = &mut self.editor {
            edit.composer.insert_str(text);
        }
    }

    /// An automation surface — an open Sleep/Schedules view or a
    /// pending launch for one.
    pub(super) fn is_automation(&self) -> bool {
        let automation_launch = self.launch.as_ref().is_some_and(|launch| {
            matches!(
                launch.request,
                MayWorkspaceRequest::Sleep
                    | MayWorkspaceRequest::SetSleep { .. }
                    | MayWorkspaceRequest::Schedules
                    | MayWorkspaceRequest::ChangeSchedule { .. }
                    | MayWorkspaceRequest::RevealWebhook { .. }
                    | MayWorkspaceRequest::Bots { .. }
                    | MayWorkspaceRequest::ChangeBot { .. }
                    | MayWorkspaceRequest::Ssh
                    | MayWorkspaceRequest::ChangeSsh { .. }
                    | MayWorkspaceRequest::Peers
                    | MayWorkspaceRequest::ContactPeer { .. }
                    | MayWorkspaceRequest::NativePeers
                    | MayWorkspaceRequest::ContactNativePeer { .. }
            )
        });
        self.workspace
            .as_ref()
            .is_some_and(Workspace::is_automation)
            || automation_launch
    }

    /// A refresh is due — never past a refusal until the user asks.
    pub fn wants_refresh(&mut self) -> bool {
        // Secrets state is volatile — an invalidation drops armed
        // secrets edits before the dirty check; other tools keep their
        // drafts.
        if let Some(tool) = &mut self.workspace {
            tool.invalidate_secrets();
            tool.invalidate_automation();
        }
        if self.registry.is_some() || self.workspace.as_ref().is_some_and(Workspace::previewing) {
            return false;
        }
        if matches!(self.refresh, Refresh::Blocked) {
            return false;
        }
        if self.loading {
            self.refresh = Refresh::Queued;
            return false;
        }
        if self.workspace.as_ref().is_some_and(Workspace::dirty) {
            self.notice =
                Some("Workspace changed. Ctrl+R reloads and discards this draft.".to_owned());
            return false;
        }
        if let Some(tool) = &mut self.workspace {
            tool.disarm();
        }
        true
    }

    /// `true` while the open workspace is the bots sheet.
    pub(super) fn workspace_is_bots(&self) -> bool {
        self.workspace.as_ref().is_some_and(Workspace::is_bots)
    }

    /// A refresh targets the open tool, not its parent picker.
    #[must_use]
    pub fn refresh_action(&self) -> MayAction {
        if let Some(launch) = &self.launch {
            return MayAction::Workspace {
                request: launch.request.clone(),
            };
        }
        self.workspace.as_ref().map_or_else(
            || MayAction::Profiles {
                profile: self.view().map(|view| view.selected.clone()),
            },
            |tool| MayAction::Workspace {
                request: tool.read(),
            },
        )
    }

    /// A replayed invalidation — noted, flushed at the first live item.
    pub const fn note_replayed(&mut self) {
        self.catchup = true;
    }

    /// The first live item flushes at most one noted refresh — taken.
    pub const fn take_catchup(&mut self) -> bool {
        let had = self.catchup;
        self.catchup = false;
        had
    }

    /// One trailing refresh the in-flight read queued — taken once.
    pub const fn take_queued_refresh(&mut self) -> bool {
        if matches!(self.refresh, Refresh::Queued) {
            self.refresh = Refresh::Now;
            true
        } else {
            false
        }
    }

    /// A reply for this generation — a fresh view replaces everything
    /// the old one spawned: the editor, the confirm and the notice die
    /// with the view they were made against, so a typed value or an
    /// armed delete is never re-based onto different rows.
    pub fn apply(&mut self, reply: &MayReply) {
        self.loading = false;
        match reply {
            MayReply::AcpChoice { choice } => {
                if let Some(tool) = &mut self.workspace {
                    tool.choose(choice.clone());
                }
                self.refresh = Refresh::Blocked;
                self.notice = None;
            }
            MayReply::Workspace {
                view: flyco_core::may::MayWorkspaceView::File { target, bytes },
            } => {
                self.refresh = Refresh::Now;
                self.notice = self
                    .workspace
                    .as_mut()
                    .and_then(|tool| tool.receive(target, bytes).err())
                    .map(str::to_owned);
            }
            MayReply::Workspace { view } => {
                // A reply that landed while a newer refresh was queued
                // is already stale — its revealed webhook address is
                // discarded, never presented.
                let mut tool = Workspace::refreshed(
                    view,
                    self.workspace.take(),
                    self.session,
                    self.generation,
                );
                if let Some(launch) = self.launch.take() {
                    tool.prefill(launch);
                }
                if self.refresh == Refresh::Queued {
                    tool.invalidate_automation();
                }
                if tool.dirty() {
                    self.refresh = Refresh::Now;
                }
                self.workspace = Some(tool);
                self.notice = None;
                self.failed = None;
                if self.refresh == Refresh::Blocked {
                    self.refresh = Refresh::Now;
                }
            }
            MayReply::Profiles { view } => {
                self.workspace = None;
                // A refresh queued mid-flight still fires once after
                // this reply — only a refusal blocks it.
                let queued = self.refresh == Refresh::Queued;
                let rows = rows_of(view);
                // Initial load, a selection, a create and a delete
                // move the focus to the selected profile; a refresh of
                // the same profile keeps the focused row by identity.
                let same_selected = self
                    .view
                    .as_ref()
                    .is_some_and(|old| old.selected == view.selected);
                self.cursor = if same_selected {
                    self.rows
                        .get(self.cursor)
                        .and_then(|row| rows.iter().position(|r| r.id() == row.id()))
                        .unwrap_or_else(|| selected_index(&rows, view))
                } else {
                    selected_index(&rows, view)
                };
                self.rows = rows;
                self.scroll = self.scroll.min(self.cursor);
                self.view = Some(view.clone());
                self.editor = None;
                self.confirm = None;
                self.failed = None;
                self.notice = None;
                self.refresh = if queued {
                    Refresh::Queued
                } else {
                    Refresh::Now
                };
            }
            MayReply::Refused { message } => {
                if self.launch.is_some() {
                    self.fail(message, None);
                    return;
                }
                // A refusal blocks auto-refresh until the user asks —
                // the stale view stays exactly as read.
                self.notice = Some(message.clone());
                self.refresh = Refresh::Blocked;
            }
            _ => {}
        }
    }

    pub(super) fn saved(&mut self, result: std::io::Result<()>) {
        self.loading = false;
        self.refresh = Refresh::Now;
        self.notice = Some(match result {
            Ok(()) => "Saved locally".to_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                "File exists. Choose another name.".to_owned()
            }
            Err(_) => "Could not save the file locally.".to_owned(),
        });
    }

    pub(super) fn apply_registry(&mut self, result: crate::Outcome<RegistryReply>) {
        self.loading = false;
        self.refresh = Refresh::Now;
        match result {
            Ok(reply) => self
                .registry
                .get_or_insert_with(Registry::default)
                .apply(reply),
            Err(error) => self.notice = Some(error.text),
        }
    }

    /// A read or write failure — retries stay the user's until `R`.
    pub fn fail(&mut self, text: &str, retry_after: Option<std::time::Duration>) {
        self.loading = false;
        if self.workspace.is_some() {
            self.notice = Some(text.to_owned());
        } else {
            self.failed = Some(text.to_owned());
        }
        self.refresh = Refresh::Blocked;
        self.retry_after = retry_after.map(|wait| std::time::Instant::now() + wait);
    }

    /// The focused row.
    fn focused(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    /// The loaded view — the app reads `selected`/`revision` for
    /// writes.
    #[must_use]
    pub const fn view(&self) -> Option<&MayProfileView> {
        self.view.as_ref()
    }
}

/// The flat row list a view draws: profiles in order, then the selected
/// profile's folders, then the session's own row when present.
fn rows_of(view: &MayProfileView) -> Vec<Row> {
    let mut rows = Vec::new();
    for profile in &view.profiles {
        rows.push(Row::Profile(profile.id.clone()));
    }
    for folder in &view.folders {
        rows.push(Row::Folder(folder.id.clone()));
    }
    if view.session.is_some() {
        rows.push(Row::Session);
    }
    rows
}

/// The row index the selected profile sits at — the focus after a load.
fn selected_index(rows: &[Row], view: &MayProfileView) -> usize {
    rows.iter()
        .position(|row| matches!(row, Row::Profile(id) if *id == view.selected))
        .unwrap_or(0)
}

/// One row's display line — plain text, no pictographs.
fn row_line(view: &MayProfileView, row: &Row, focused: bool) -> String {
    let marker = if focused { "› " } else { "  " };
    match row {
        Row::Profile(id) => {
            let Some(profile) = view.profiles.iter().find(|p| p.id == *id) else {
                return format!("{marker}?");
            };
            let mut tags = Vec::new();
            if *id == view.selected {
                tags.push("selected");
            }
            if *id == view.current {
                tags.push("current");
            }
            let env = match profile.environment {
                MayProfileEnvironment::Local => "local",
                MayProfileEnvironment::Container => "container",
            };
            let icon = profile
                .icon
                .as_deref()
                .map_or_else(String::new, |icon| format!("{icon} "));
            let loc = if profile.location_aware {
                " location-aware"
            } else {
                ""
            };
            let tag = if tags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", tags.join(", "))
            };
            format!(
                "{marker}{icon}{} — {} order {}{}{tag}",
                profile.name, env, profile.sort_order, loc
            )
        }
        Row::Folder(id) => {
            let folder = view.folders.iter().find(|f| f.id == *id);
            let (name, order) =
                folder.map_or_else(|| ("?".to_owned(), 0), |f| (f.name.clone(), f.sort_order));
            format!("{marker}folder: {name} — order {order}")
        }
        Row::Session => {
            let session = view.session.as_ref().expect("a session row exists");
            let title = session.title.as_deref().unwrap_or("(untitled)");
            let place = session.folder_id.as_ref().map_or_else(
                || " at top level".to_owned(),
                |folder| {
                    view.folders
                        .iter()
                        .find(|f| f.id == *folder)
                        .map_or_else(String::new, |f| format!(" in folder {}", f.name))
                },
            );
            let state = if session.archived {
                " archived"
            } else if session.pinned {
                " pinned"
            } else {
                ""
            };
            format!("{marker}this session: {title}{place}{state}")
        }
    }
}

/// The selected profile's row.
fn selected_row(view: &MayProfileView) -> Option<&MayProfileRow> {
    view.profiles.iter().find(|p| p.id == view.selected)
}

/// `r` — opens the rename editor for the focused row, prefilled with
/// its current name.
fn open_rename(overlay: &mut MayProfilesOverlay, view: &MayProfileView) {
    let (purpose, text) = match overlay.focused() {
        Some(Row::Profile(_)) => (
            EditPurpose::RenameProfile,
            selected_row(view).map(|r| r.name.clone()),
        ),
        Some(Row::Folder(id)) => (
            EditPurpose::RenameFolder,
            view.folders
                .iter()
                .find(|f| f.id == *id)
                .map(|f| f.name.clone()),
        ),
        Some(Row::Session) => (
            EditPurpose::RenameSession,
            view.session.as_ref().and_then(|s| s.title.clone()),
        ),
        None => return,
    };
    let mut composer = Composer::default();
    if let Some(text) = text {
        composer.set_text(text);
    }
    overlay.editor = Some(Edit { purpose, composer });
}

/// `p` — pin toggle on the session row: pinning keeps its folder,
/// unpinning clears it (a pinned:false + folder pair is refused).
fn pin_key(overlay: &mut MayProfilesOverlay, view: &MayProfileView) -> ProfilesOutcome {
    if !matches!(overlay.focused(), Some(Row::Session)) {
        return ProfilesOutcome::None;
    }
    let session = view.session.as_ref().expect("a session row exists");
    if session.archived {
        overlay.notice =
            Some("an archived session cannot be placed — unarchive it first".to_owned());
        return ProfilesOutcome::None;
    }
    ProfilesOutcome::Edit(Box::new(MayProfileChange::PlaceSession {
        pinned: !session.pinned,
        folder: if session.pinned {
            None
        } else {
            session.folder_id.clone()
        },
    }))
}

/// `m` — on a folder row, places the live session inside exactly that
/// one (pinned). `u` — on the session row, back to top level.
fn place_key(
    overlay: &mut MayProfilesOverlay,
    view: &MayProfileView,
    code: KeyCode,
) -> ProfilesOutcome {
    let Some(session) = view.session.as_ref() else {
        overlay.notice = Some("session placement lives on the session's own profile".to_owned());
        return ProfilesOutcome::None;
    };
    if session.archived {
        overlay.notice =
            Some("an archived session cannot be placed — unarchive it first".to_owned());
        return ProfilesOutcome::None;
    }
    match code {
        KeyCode::Char('m') => {
            let Some(Row::Folder(id)) = overlay.focused() else {
                return ProfilesOutcome::None;
            };
            ProfilesOutcome::Edit(Box::new(MayProfileChange::PlaceSession {
                pinned: true,
                folder: Some(id.clone()),
            }))
        }
        KeyCode::Char('u') => {
            if !matches!(overlay.focused(), Some(Row::Session)) {
                return ProfilesOutcome::None;
            }
            ProfilesOutcome::Edit(Box::new(MayProfileChange::PlaceSession {
                pinned: session.pinned,
                folder: None,
            }))
        }
        _ => ProfilesOutcome::None,
    }
}

/// `[`/`]` — adjust the focused row's numeric order by one.
fn order_key(
    overlay: &MayProfilesOverlay,
    view: &MayProfileView,
    code: KeyCode,
) -> ProfilesOutcome {
    let delta: i32 = if matches!(code, KeyCode::Char('[')) {
        -1
    } else {
        1
    };
    let change = match overlay.focused() {
        Some(Row::Profile(_)) => selected_row(view).and_then(|r| {
            let order = r.sort_order.saturating_add(delta);
            // A saturated order is a no-op write — nothing to send.
            (order != r.sort_order).then_some(MayProfileChange::SetProfileOrder { order })
        }),
        Some(Row::Folder(id)) => view.folders.iter().find(|f| f.id == *id).and_then(|f| {
            let order = f.sort_order.saturating_add(delta);
            (order != f.sort_order).then_some(MayProfileChange::SetFolderOrder {
                folder: id.clone(),
                order,
            })
        }),
        _ => None,
    };
    change.map_or(ProfilesOutcome::None, |c| {
        ProfilesOutcome::Edit(Box::new(c))
    })
}

/// `d` — arms the delete confirm for the focused row, named exactly;
/// the session's own profile, the Build shell and container profiles
/// are never deletable here.
fn delete_key(overlay: &mut MayProfilesOverlay, view: &MayProfileView) -> ProfilesOutcome {
    match overlay.focused() {
        Some(Row::Profile(id)) => {
            let Some(row) = view.profiles.iter().find(|p| p.id == *id) else {
                return ProfilesOutcome::None;
            };
            if *id == view.current {
                overlay.notice = Some("the session's own profile cannot be deleted".to_owned());
                return ProfilesOutcome::None;
            }
            if row.slug.as_deref() == Some("build") {
                overlay.notice = Some("the built-in Build profile cannot be deleted".to_owned());
                return ProfilesOutcome::None;
            }
            if row.environment == MayProfileEnvironment::Container {
                overlay.notice = Some("a container profile cannot be deleted here".to_owned());
                return ProfilesOutcome::None;
            }
            overlay.confirm = Some(Confirm {
                change: MayProfileChange::DeleteProfile,
                target: format!("profile \"{}\"", row.name),
            });
            ProfilesOutcome::None
        }
        Some(Row::Folder(id)) => {
            let name = view
                .folders
                .iter()
                .find(|f| f.id == *id)
                .map_or_else(String::new, |f| f.name.clone());
            overlay.confirm = Some(Confirm {
                change: MayProfileChange::DeleteFolder { folder: id.clone() },
                target: format!("folder \"{name}\""),
            });
            ProfilesOutcome::None
        }
        _ => ProfilesOutcome::None,
    }
}

/// What `Enter` or the row keys build — the action for the focused row,
/// or an editor/confirm opening.
fn action_key(
    overlay: &mut MayProfilesOverlay,
    view: &MayProfileView,
    key: KeyEvent,
) -> ProfilesOutcome {
    // A highlighted profile that is not the loaded one is navigation,
    // not a target: only `Enter` (select) and `n` (create) act on it —
    // every editing key refuses so a press can never write the loaded
    // profile by mistake.
    if matches!(overlay.focused(), Some(Row::Profile(id)) if *id != view.selected)
        && !matches!(key.code, KeyCode::Enter | KeyCode::Char('n'))
    {
        overlay.notice = Some("press Enter to view this profile first".to_owned());
        return ProfilesOutcome::None;
    }
    match key.code {
        KeyCode::Char('h') => ProfilesOutcome::Workspace(MayWorkspaceRequest::HomeMemory),
        KeyCode::Char('g') => ProfilesOutcome::Workspace(MayWorkspaceRequest::Settings),
        KeyCode::Char('b') => ProfilesOutcome::Workspace(may_library::first_page()),
        KeyCode::Char('c') => ProfilesOutcome::Workspace(MayWorkspaceRequest::Acp),
        KeyCode::Char('t') => ProfilesOutcome::Workspace(MayWorkspaceRequest::Mcp),
        KeyCode::Char('s') => ProfilesOutcome::Workspace(MayWorkspaceRequest::Skills {
            profile: view.selected.clone(),
        }),
        KeyCode::Enter => match overlay.focused() {
            Some(Row::Profile(id)) if *id != view.selected => {
                ProfilesOutcome::Load(Some(id.clone()))
            }
            _ => ProfilesOutcome::None,
        },
        KeyCode::Char('n') => {
            overlay.editor = Some(Edit {
                purpose: EditPurpose::CreateProfile,
                composer: Composer::default(),
            });
            ProfilesOutcome::None
        }
        KeyCode::Char('f') => {
            if selected_row(view).is_some_and(|r| r.environment == MayProfileEnvironment::Container)
            {
                overlay.notice = Some("folders belong to local profiles".to_owned());
                return ProfilesOutcome::None;
            }
            overlay.editor = Some(Edit {
                purpose: EditPurpose::CreateFolder,
                composer: Composer::default(),
            });
            ProfilesOutcome::None
        }
        KeyCode::Char('r') => {
            open_rename(overlay, view);
            ProfilesOutcome::None
        }
        KeyCode::Char('i') => match overlay.focused() {
            Some(Row::Profile(_)) => {
                let mut composer = Composer::default();
                if let Some(icon) = selected_row(view).and_then(|r| r.icon.clone()) {
                    composer.set_text(icon);
                }
                overlay.editor = Some(Edit {
                    purpose: EditPurpose::SetIcon,
                    composer,
                });
                ProfilesOutcome::None
            }
            _ => ProfilesOutcome::None,
        },
        KeyCode::Char('l') => match overlay.focused() {
            Some(Row::Profile(_)) => {
                let enabled = selected_row(view).is_some_and(|r| !r.location_aware);
                ProfilesOutcome::Edit(Box::new(MayProfileChange::SetLocationAware { enabled }))
            }
            _ => ProfilesOutcome::None,
        },
        KeyCode::Char('[' | ']') => order_key(overlay, view, key.code),
        KeyCode::Char('d') => delete_key(overlay, view),
        KeyCode::Char('p') => pin_key(overlay, view),
        KeyCode::Char('m' | 'u') => place_key(overlay, view, key.code),
        _ => ProfilesOutcome::None,
    }
}

/// The failure screen's keys — Esc closes, `R` re-reads the selected
/// profile once the cooldown passes; everything else is dead.
fn failed_key(overlay: &mut MayProfilesOverlay, key: KeyEvent) -> ProfilesOutcome {
    match key.code {
        KeyCode::Esc => ProfilesOutcome::Close,
        KeyCode::Char('R') if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            let wait = overlay
                .retry_after
                .is_some_and(|at| std::time::Instant::now() < at);
            if wait {
                overlay.notice = Some("wait — the last call was limited".to_owned());
                ProfilesOutcome::None
            } else {
                overlay.failed = None;
                overlay.refresh = Refresh::Now;
                if let Some(launch) = &overlay.launch {
                    return ProfilesOutcome::Workspace(launch.request.clone());
                }
                ProfilesOutcome::Load(overlay.view.as_ref().map(|view| view.selected.clone()))
            }
        }
        _ => ProfilesOutcome::None,
    }
}

/// The editor's keys — text input privately, Esc abandons, Enter
/// submits the typed value as its purpose's change. Shift stays text;
/// Ctrl/Alt are dead.
fn editor_key(overlay: &mut MayProfilesOverlay, key: KeyEvent) -> ProfilesOutcome {
    let Some(edit) = &mut overlay.editor else {
        return ProfilesOutcome::None;
    };
    match key.code {
        KeyCode::Esc => {
            overlay.editor = None;
            ProfilesOutcome::None
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            let text = edit.composer.take_private();
            let Some(edit) = overlay.editor.take() else {
                return ProfilesOutcome::None;
            };
            if text.trim().is_empty() {
                return ProfilesOutcome::None;
            }
            let change = match edit.purpose {
                EditPurpose::CreateProfile => MayProfileChange::CreateProfile { name: text },
                EditPurpose::RenameProfile => MayProfileChange::RenameProfile { name: text },
                EditPurpose::SetIcon => MayProfileChange::SetIcon { icon: text },
                EditPurpose::CreateFolder => MayProfileChange::CreateFolder { name: text },
                EditPurpose::RenameFolder => {
                    let Some(Row::Folder(id)) = overlay.focused() else {
                        return ProfilesOutcome::None;
                    };
                    MayProfileChange::RenameFolder {
                        folder: id.clone(),
                        name: text,
                    }
                }
                EditPurpose::RenameSession => MayProfileChange::RenameSession { title: text },
            };
            ProfilesOutcome::Edit(Box::new(change))
        }
        KeyCode::Backspace => {
            edit.composer.backspace();
            ProfilesOutcome::None
        }
        KeyCode::Delete => {
            edit.composer.delete();
            ProfilesOutcome::None
        }
        KeyCode::Left => {
            edit.composer.move_left();
            ProfilesOutcome::None
        }
        KeyCode::Right => {
            edit.composer.move_right();
            ProfilesOutcome::None
        }
        KeyCode::Home => {
            edit.composer.move_home();
            ProfilesOutcome::None
        }
        KeyCode::End => {
            edit.composer.move_end();
            ProfilesOutcome::None
        }
        KeyCode::Char(ch) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            edit.composer.insert_char(ch);
            ProfilesOutcome::None
        }
        _ => ProfilesOutcome::None,
    }
}

/// A pending delete answers `y`/`n` alone — the target stays visible.
fn confirm_key(overlay: &mut MayProfilesOverlay, key: KeyEvent) -> ProfilesOutcome {
    match key.code {
        KeyCode::Char('y') if key.modifiers.is_empty() => {
            let Some(confirm) = overlay.confirm.take() else {
                return ProfilesOutcome::None;
            };
            ProfilesOutcome::Edit(Box::new(confirm.change))
        }
        KeyCode::Char('n') | KeyCode::Esc => {
            overlay.confirm = None;
            ProfilesOutcome::None
        }
        _ => ProfilesOutcome::None,
    }
}

/// One key → an outcome for the app to dispatch.
pub(super) fn key(overlay: &mut MayProfilesOverlay, key: KeyEvent) -> ProfilesOutcome {
    // The notice clears on the next key — the key still acts.
    overlay.notice = None;

    // Mid-flight the surface is inert: Esc closes, everything else —
    // keys and pastes alike — is dead; a second action never fires.
    if overlay.loading {
        return match key.code {
            KeyCode::Esc => ProfilesOutcome::Close,
            _ => ProfilesOutcome::None,
        };
    }

    // A failure screen takes only Esc and `R` — every other key is dead.
    if overlay.failed.is_some() {
        return failed_key(overlay, key);
    }
    if let Some(registry) = &mut overlay.registry {
        return match registry.key(key) {
            ProfilesOutcome::Close => {
                overlay.registry = None;
                ProfilesOutcome::Workspace(MayWorkspaceRequest::Mcp)
            }
            action => action,
        };
    }
    if let Some(workspace) = &mut overlay.workspace {
        return match workspace.key(key) {
            ProfilesOutcome::Close => {
                overlay.workspace = None;
                if overlay.view().is_none() {
                    return ProfilesOutcome::Close;
                }
                ProfilesOutcome::Load(overlay.view().map(|v| v.selected.clone()))
            }
            action => action,
        };
    }

    // The editor owns keys while open — Esc abandons, Enter submits.
    if overlay.editor.is_some() {
        return editor_key(overlay, key);
    }

    // A pending delete answers `y`/`n` alone.
    if overlay.confirm.is_some() {
        return confirm_key(overlay, key);
    }

    match key.code {
        KeyCode::Esc => ProfilesOutcome::Close,
        KeyCode::Char('R') if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            ProfilesOutcome::Load(overlay.view.as_ref().map(|v| v.selected.clone()))
        }
        KeyCode::Up => {
            overlay.cursor = overlay.cursor.saturating_sub(1);
            ProfilesOutcome::None
        }
        KeyCode::Down => {
            if overlay.cursor + 1 < overlay.rows.len() {
                overlay.cursor += 1;
            }
            ProfilesOutcome::None
        }
        KeyCode::PageUp => {
            overlay.cursor = overlay.cursor.saturating_sub(10);
            ProfilesOutcome::None
        }
        KeyCode::PageDown => {
            overlay.cursor = (overlay.cursor + 10).min(overlay.rows.len().saturating_sub(1));
            ProfilesOutcome::None
        }
        // Actions fire only on unmodified keys — Ctrl/Alt combos are
        // never edits or selects.
        _ if !key.modifiers.is_empty() => ProfilesOutcome::None,
        _ => {
            // The view is taken out, not cloned — the row keys read it
            // while the overlay mutates.
            let Some(view) = overlay.view.take() else {
                return ProfilesOutcome::None;
            };
            let outcome = action_key(overlay, &view, key);
            overlay.view = Some(view);
            outcome
        }
    }
}

/// The overlay's painter — a centered panel over a cleared transcript:
/// rows scroll in the top chunk; the editor, the confirm, the notice
/// and the footer keep their own fixed lines beneath.
pub fn draw(frame: &mut Frame, root: Rect, overlay: &MayProfilesOverlay, spinner: &str) {
    let area = centered_rect(84, 72, root);
    frame.render_widget(Clear, area);
    if let Some(registry) = &overlay.registry {
        registry.draw(
            frame,
            area,
            overlay.notice.as_deref(),
            overlay.loading.then_some(spinner),
        );
        return;
    }
    if let Some(workspace) = &overlay.workspace {
        workspace.draw(
            frame,
            area,
            overlay.notice.as_deref(),
            overlay.loading.then_some(spinner),
        );
        return;
    }

    let title = if overlay.loading {
        format!(" Profiles {spinner} ")
    } else {
        " Profiles ".to_owned()
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Fixed bottom band: editor, confirm, notice, footer — the row list
    // never draws into it, however long the listing is.
    let hint = footer_hint(overlay);
    let band_lines = usize::from(overlay.editor.is_some())
        + usize::from(overlay.confirm.is_some())
        + usize::from(overlay.notice.is_some())
        + hint.len();
    let band = u16::try_from(band_lines).unwrap_or(u16::MAX);
    let chunks = Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(band)])
        .split(inner);

    // One logical row per profile/folder — long names clip at the
    // border; the scroll offset always counts whole rows so the focused
    // row can never hide behind a wrapped line.
    let lines = row_lines(overlay, spinner);
    let scroll = cursor_scroll(overlay, chunks[0].height);
    frame.render_widget(
        Paragraph::new(lines).scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
        chunks[0],
    );

    let mut bottom: Vec<Line> = Vec::new();
    let caret_at = overlay.editor.as_ref().map(|edit| {
        let label = format!("{}: ", edit.purpose.prompt());
        let available = usize::from(chunks[1].width).saturating_sub(label.len());
        let (text, caret) = edit.composer.visible_window(available);
        bottom.push(Line::from(vec![
            Span::raw(label.clone()),
            Span::styled(text.to_owned(), Style::default().fg(Color::White)),
        ]));
        // The caret marks its column in the editor's band line, clamped
        // inside the panel.
        let x = inner
            .x
            .saturating_add(u16::try_from(label.len() + caret).unwrap_or(u16::MAX))
            .min(inner.right().saturating_sub(1));
        (x, chunks[1].y)
    });
    if let Some(confirm) = &overlay.confirm {
        bottom.push(Line::from(Span::styled(
            format!("delete {}?  y confirm   n cancel", confirm.target),
            Style::default().fg(Color::Yellow),
        )));
    }
    if let Some(notice) = &overlay.notice {
        bottom.push(Line::from(Span::styled(
            notice.clone(),
            Style::default().fg(Color::Yellow),
        )));
    }
    for line in hint {
        bottom.push(Line::from(Span::styled(
            line,
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(Paragraph::new(bottom), chunks[1]);
    if let Some((x, y)) = caret_at
        && y < inner.bottom()
    {
        frame.set_cursor_position(ratatui::layout::Position::new(x, y));
    }
}

/// The scrollable content — failure, refusal or the rows.
fn row_lines<'a>(overlay: &MayProfilesOverlay, spinner: &'a str) -> Vec<Line<'a>> {
    if let Some(failed) = &overlay.failed {
        return vec![
            Line::from(failed.clone()),
            Line::from(""),
            Line::from(Span::styled(
                "R retry   Esc close",
                Style::default().fg(Color::DarkGray),
            )),
        ];
    }
    let Some(view) = overlay.view() else {
        // No view yet — a refusal shows its notice with the retry hint;
        // only an unstarted read spins.
        if overlay.loading {
            return vec![Line::from(format!("{spinner} loading…"))];
        }
        return vec![Line::from(Span::styled(
            "R retry   Esc close",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let mut lines = Vec::new();
    for (at, row) in overlay.rows.iter().enumerate() {
        let style = if at == overlay.cursor {
            Style::default().fg(Color::White)
        } else {
            Style::default().fg(Color::Gray)
        };
        lines.push(Line::from(Span::styled(
            row_line(view, row, at == overlay.cursor),
            style,
        )));
    }
    if overlay.rows.is_empty() {
        lines.push(Line::from("(no profiles)"));
    }
    lines
}

/// The footer — one or two lines sized for narrow terminals, named for
/// the focused row's own keys.
fn footer_hint(overlay: &MayProfilesOverlay) -> Vec<&'static str> {
    if overlay.editor.is_some() {
        vec!["Enter save  Esc cancel"]
    } else if overlay.confirm.is_some() {
        vec!["y delete  n cancel  Esc cancel"]
    } else if overlay.failed.is_some() || overlay.view().is_none() {
        vec!["R refresh  Esc close"]
    } else {
        let view = overlay.view().expect("a view exists");
        match overlay.focused() {
            Some(Row::Folder(_)) => {
                vec!["r rename  m move here  [/] order  d delete"]
            }
            Some(Row::Session) => {
                vec!["r rename  p pin/unpin  u top level"]
            }
            Some(Row::Profile(id)) if *id != view.selected => {
                vec!["Enter view  n new profile  R refresh"]
            }
            _ => vec![
                "b library  g settings  h memory  s skills  t MCP  c ACP",
                "n new  f folder  r name  i icon  l location",
                "[/] order  d delete  R refresh  Esc close",
            ],
        }
    }
}

/// The scroll offset keeping the cursor inside the drawn height.
fn cursor_scroll(overlay: &MayProfilesOverlay, height: u16) -> usize {
    let height = usize::from(height.max(1));
    let cursor = overlay.cursor.min(overlay.rows.len().saturating_sub(1));
    if cursor < overlay.scroll {
        cursor
    } else if cursor >= overlay.scroll + height {
        cursor + 1 - height
    } else {
        overlay.scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use flyco_core::may::access::{MayAccess, MayAccessLevel as Level};
    use flyco_core::may::library::{LibraryEntry, LibraryPage, LibraryRoot};
    use flyco_core::may::{
        MayAcpAgent, MayAcpChoice, MayAcpChoiceKind, MayFolder, MayMcpServer, MayMcpStatus,
        MayProfileSession, MaySecretRequest, MaySecretScope, MaySkill, MayWorkspaceView,
    };
    use ratatui::{Terminal, backend::TestBackend};

    fn id() -> SessionId {
        SessionId::generate()
    }

    fn profile(id: &str, name: &str, order: i32) -> MayProfileRow {
        MayProfileRow {
            id: id.to_owned(),
            name: name.to_owned(),
            icon: None,
            slug: None,
            environment: MayProfileEnvironment::Local,
            location_aware: false,
            pinned_limit: 10,
            sort_order: order,
        }
    }

    fn view() -> MayProfileView {
        MayProfileView {
            revision: "rev-1".to_owned(),
            profiles: vec![profile("prof-1", "Daily", 0), profile("prof-2", "Other", 1)],
            selected: "prof-1".to_owned(),
            current: "prof-1".to_owned(),
            folders: vec![
                MayFolder {
                    id: "fold-1".to_owned(),
                    name: "first".to_owned(),
                    sort_order: 0,
                },
                MayFolder {
                    id: "fold-2".to_owned(),
                    name: "second".to_owned(),
                    sort_order: 1,
                },
            ],
            session: Some(MayProfileSession {
                title: Some("live".to_owned()),
                pinned: true,
                archived: false,
                folder_id: Some("fold-1".to_owned()),
            }),
        }
    }

    fn overlay_with(view: MayProfileView) -> MayProfilesOverlay {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.apply(&MayReply::Profiles { view });
        overlay
    }

    fn press_workspace(
        workspace: &mut crate::tui::may_workspace::Workspace,
        code: KeyCode,
    ) -> ProfilesOutcome {
        workspace.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn press_ctrl(overlay: &mut MayProfilesOverlay, code: KeyCode) -> ProfilesOutcome {
        key(overlay, KeyEvent::new(code, KeyModifiers::CONTROL))
    }

    fn press(overlay: &mut MayProfilesOverlay, code: KeyCode) -> ProfilesOutcome {
        key(overlay, KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn acp_trial_holds_quoted_arguments_and_prior_choices_without_history() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Acp, "agent 'private argument' ''");
        assert!(!format!("{overlay:?}").contains("private argument"));
        assert!(!overlay.wants_refresh());
        overlay.apply(&MayReply::Workspace {
            view: MayWorkspaceView::Acp {
                revision: "original".to_owned(),
                connected: vec![],
                detected: vec![],
            },
        });
        assert!(!overlay.take_queued_refresh());
        assert!(!overlay.wants_refresh());
        let submit = |overlay: &mut MayProfilesOverlay| {
            let ProfilesOutcome::Workspace(MayWorkspaceRequest::ConnectAcp { revision, draft }) =
                press(overlay, KeyCode::Enter)
            else {
                panic!("connect")
            };
            assert_eq!(revision, "original");
            assert_eq!(draft.name, "agent");
            assert_eq!(draft.args, ["private argument", ""]);
            draft
        };
        assert_eq!(submit(&mut overlay).model, None);
        overlay.apply(&MayReply::AcpChoice {
            choice: MayAcpChoice {
                code: MayAcpChoiceKind::ModelRequired,
                valid: vec!["small".to_owned(), "large".to_owned()],
            },
        });
        press(&mut overlay, KeyCode::Down);
        assert_eq!(submit(&mut overlay).model.as_deref(), Some("large"));
        overlay.apply(&MayReply::AcpChoice {
            choice: MayAcpChoice {
                code: MayAcpChoiceKind::ModeRequired,
                valid: vec!["review".to_owned()],
            },
        });
        let draft = submit(&mut overlay);
        assert_eq!(draft.mode.as_deref(), Some("review"));
        assert_eq!(draft.model.as_deref(), Some("large"));
        let listing = MayReply::Workspace {
            view: MayWorkspaceView::Acp {
                revision: "next".to_owned(),
                connected: vec![MayAcpAgent {
                    name: "agent".to_owned(),
                    model: draft.model,
                    mode: draft.mode,
                }],
                detected: vec![],
            },
        };
        overlay.apply(&listing);
        press(&mut overlay, KeyCode::Char('d'));
        overlay.apply(&listing);
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Char('d'));
        assert!(
            matches!(press(&mut overlay, KeyCode::Char('y')), ProfilesOutcome::Workspace(MayWorkspaceRequest::DisconnectAcp { name, revision }) if name=="agent" && revision=="next")
        );
    }

    #[test]
    fn mcp_reconnect_only_targets_a_loaded_mount_and_the_registry_is_separate() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Mcp, "");
        overlay.apply(&MayReply::refused("unreachable"));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('R')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::Mcp)
        ));
        overlay.apply(&MayReply::Workspace {
            view: MayWorkspaceView::Mcp {
                revision: "mount".to_owned(),
                servers: vec![
                    MayMcpServer {
                        name: "changed".to_owned(),
                        status: MayMcpStatus::Unavailable,
                    },
                    MayMcpServer {
                        name: "flyco".to_owned(),
                        status: MayMcpStatus::Error,
                    },
                ],
            },
        });
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('r')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Down);
        assert!(
            matches!(press(&mut overlay, KeyCode::Char('r')), ProfilesOutcome::Workspace(MayWorkspaceRequest::ReconnectMcp { name,revision }) if name=="flyco" && revision=="mount")
        );
        assert!(
            matches!(press(&mut overlay, KeyCode::Char('g')), ProfilesOutcome::Registry(request) if matches!(*request, RegistryAction::List))
        );
        overlay.apply_registry(Ok(RegistryReply::Rows(vec![])));
        assert!(!overlay.wants_refresh());
        press(&mut overlay, KeyCode::Char('a'));
        overlay.paste("local");
        press(&mut overlay, KeyCode::Tab);
        overlay.paste("launch 'two words'");
        let ProfilesOutcome::Registry(request) = press(&mut overlay, KeyCode::Enter) else {
            panic!("account request")
        };
        let RegistryAction::Create(body) = *request else {
            panic!("create")
        };
        assert_eq!(body.name, "local");
        assert!(
            matches!(body.config, flyco_core::McpServerConfig::Stdio { command,args,.. } if command=="launch" && args==["two words"])
        );
    }

    #[test]
    fn secrets_are_masked_and_never_resubmitted_or_removed_across_scopes() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        let target = MaySecretRequest {
            scope: MaySecretScope::Global,
            name: "TOKEN".into(),
        };
        let reply = MayReply::Workspace {
            view: MayWorkspaceView::Secrets {
                revision: "r1".into(),
                entries: vec![target.clone()],
            },
        };
        overlay.open_tool(MayWorkspaceRequest::Secrets, "TOKEN private-value");
        assert!(!format!("{overlay:?}").contains("private-value"));
        overlay.apply(&reply);
        // Enter arms the confirm; a profile/All invalidation drops
        // secrets state — wants_refresh proceeds and the armed `y`
        // lands nowhere.
        press(&mut overlay, KeyCode::Enter);
        assert!(overlay.wants_refresh());
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        // Reopen, prefill, arm again — this save is the one that fires.
        overlay.open_tool(MayWorkspaceRequest::Secrets, "TOKEN private-value");
        overlay.apply(&reply);
        press(&mut overlay, KeyCode::Enter);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, ""))
            .expect("draw");
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(screen.contains("Replace TOKEN in Global?"));
        assert!(!screen.contains("private-value"));
        let ProfilesOutcome::Workspace(save) = press(&mut overlay, KeyCode::Char('y')) else {
            panic!("expected confirmation")
        };
        assert!(!format!("{save:?}").contains("private-value"));
        assert!(
            matches!(save,MayWorkspaceRequest::SaveSecret {target:ref key,replace:true,revision,value}
            if key == &target && revision == "r1" && value == "private-value")
        );
        overlay.apply(&MayReply::refused("changed"));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        overlay.apply(&reply);
        press(&mut overlay, KeyCode::Char('d'));
        assert!(overlay.wants_refresh());
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Char('n'));
        overlay.paste("TOKEN");
        press(&mut overlay, KeyCode::Enter);
        overlay.paste("another-value");
        press(&mut overlay, KeyCode::Enter);
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::SaveSecret {
                target: MaySecretRequest {
                    scope: MaySecretScope::Session,
                    ..
                },
                replace: false,
                ..
            })
        ));
    }

    /// The rules sheet: nothing writes until `y` confirms, and the
    /// request signs the loaded source + revision only.
    #[test]
    fn rules_import_never_writes_unconfirmed_and_signs_the_loaded_sheet() {
        let reply = |state| MayReply::Workspace {
            view: MayWorkspaceView::Rules {
                rules: Box::new(flyco_core::may::MayRules {
                    source: flyco_core::may::MayRulesSource::Claude,
                    profile: "prof-1".into(),
                    model: "flyco::mock-model".into(),
                    effort: None,
                    revision: "sig-1".into(),
                    has_rules: true,
                    has_global: false,
                    skills: vec!["linting".into()],
                    skipped: vec![],
                    imported: vec![],
                    state,
                    questions: vec![],
                    approval: None,
                }),
            },
        };
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(
            MayWorkspaceRequest::Rules {
                source: flyco_core::may::MayRulesSource::Claude,
            },
            "",
        );
        overlay.apply(&reply(flyco_core::may::MayRulesState::Ready));
        // Enter arms; a stray key cancels — no write.
        assert!(matches!(
            press(&mut overlay, KeyCode::Enter),
            ProfilesOutcome::None
        ));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('x')),
            ProfilesOutcome::None
        ));
        // Arm + confirm → exactly one signed ImportRules.
        press(&mut overlay, KeyCode::Enter);
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::ImportRules { source, revision }) =
            press(&mut overlay, KeyCode::Char('y'))
        else {
            panic!("expected signed import");
        };
        assert!(matches!(source, flyco_core::may::MayRulesSource::Claude));
        assert_eq!(revision, "sig-1");
        // A live child exposes allow/deny/stop — each still bound.
        overlay.apply(&MayReply::Workspace {
            view: MayWorkspaceView::Rules {
                rules: Box::new(flyco_core::may::MayRules {
                    source: flyco_core::may::MayRulesSource::Claude,
                    profile: "prof-1".into(),
                    model: "flyco::mock-model".into(),
                    effort: None,
                    revision: "sig-2".into(),
                    has_rules: true,
                    has_global: true,
                    skills: vec![],
                    skipped: vec![],
                    imported: vec![],
                    state: flyco_core::may::MayRulesState::Waiting,
                    questions: vec![],
                    approval: Some(flyco_core::may::MayRulesApproval {
                        kind: "permission".into(),
                        detail: "bash rm -rf build".into(),
                        reason: "cleanup".into(),
                    }),
                }),
            },
        });
        press(&mut overlay, KeyCode::Char('d'));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::DecideRules {
                revision,
                approved: false,
                ..
            }) if revision == "sig-2"
        ));
        press(&mut overlay, KeyCode::Char('x'));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::StopRules {
                revision,
                ..
            }) if revision == "sig-2"
        ));
    }

    /// The sleep sheet: Enter arms, `y` sends the signed toggle —
    /// `/sleep off` arrives pre-armed but still needs the `y`.
    #[test]
    fn sleep_toggle_never_writes_unconfirmed() {
        let reply = |asleep, revision: &str| MayReply::Workspace {
            view: MayWorkspaceView::Sleep {
                revision: revision.to_owned(),
                asleep,
                here: false,
                reminders: 0,
            },
        };
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Sleep, "");
        overlay.apply(&reply(false, "sig-1"));
        // A stray key is not a write.
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('x')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Enter);
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::SetSleep { revision, asleep }) =
            press(&mut overlay, KeyCode::Char('y'))
        else {
            panic!("expected signed sleep");
        };
        assert!(asleep && revision == "sig-1");
        // `/sleep off` is armed by prefill — it still needs `y`.
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Sleep, "off");
        overlay.apply(&reply(true, "sig-2"));
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::SetSleep { revision, asleep }) =
            press(&mut overlay, KeyCode::Char('y'))
        else {
            panic!("expected signed sleep off");
        };
        assert!(!asleep && revision == "sig-2");
    }

    /// The schedules list: a target-bound change signs the loaded
    /// revision; an unconfirmed list never writes.
    #[test]
    fn schedules_changes_sign_the_loaded_revision() {
        let reply = |approved: bool| MayReply::Workspace {
            view: MayWorkspaceView::Schedules {
                revision: "sig-1".to_owned(),
                profile: "prof-1".to_owned(),
                tasks: vec![flyco_core::may::MaySchedule {
                    target: "t-1".to_owned(),
                    draft: flyco_core::may::MayScheduleDraft {
                        name: "Nightly".to_owned(),
                        trigger: flyco_core::may::MayScheduleTrigger::Cron {
                            expression: "0 3 * * *".to_owned(),
                        },
                        script: flyco_core::may::MayScript::Inline {
                            text: "echo hi".to_owned(),
                        },
                        timeout_secs: 300,
                        needs_network: false,
                    },
                    enabled: true,
                    approved,
                    last_run_at: None,
                    last_run_status: None,
                    last_run_output: None,
                }],
                webhook: None,
            },
        };
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Schedules, "");
        overlay.apply(&reply(false));
        // Enter/'y' on the raw list does nothing — every action arms
        // first.
        assert!(matches!(
            press(&mut overlay, KeyCode::Enter),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Char('a'));
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::ChangeSchedule { revision, change }) =
            press(&mut overlay, KeyCode::Char('y'))
        else {
            panic!("expected signed approve");
        };
        assert_eq!(revision, "sig-1");
        assert!(
            matches!(*change, flyco_core::may::MayScheduleChange::Approve { target } if target == "t-1")
        );
        // Esc disarms — the following `y` is not a write.
        press(&mut overlay, KeyCode::Char('d'));
        press(&mut overlay, KeyCode::Esc);
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
    }

    /// Esc on the task listing hands `Close` back — the tool itself
    /// decides when nothing is armed or edited.
    #[test]
    fn esc_on_the_task_listing_closes() {
        let view = MayWorkspaceView::Schedules {
            revision: "sig-1".to_owned(),
            profile: "prof-1".to_owned(),
            tasks: vec![],
            webhook: None,
        };
        let mut workspace = crate::tui::may_workspace::Workspace::refreshed(&view, None, id(), 0);
        assert!(matches!(
            workspace.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ProfilesOutcome::Close
        ));
    }

    /// `h` clears the real webhook in the view — pressing it again has
    /// nothing left to hide, so no client-side copy can redisplay it.
    #[test]
    fn hiding_the_webhook_never_redisplays() {
        let view = MayWorkspaceView::Schedules {
            revision: "sig-1".to_owned(),
            profile: "prof-1".to_owned(),
            tasks: vec![flyco_core::may::MaySchedule {
                target: "t-1".to_owned(),
                draft: flyco_core::may::MayScheduleDraft {
                    name: "Hook".to_owned(),
                    trigger: flyco_core::may::MayScheduleTrigger::Webhook { signature: None },
                    script: flyco_core::may::MayScript::Inline {
                        text: "echo hi".to_owned(),
                    },
                    timeout_secs: 300,
                    needs_network: false,
                },
                enabled: true,
                approved: true,
                last_run_at: None,
                last_run_status: None,
                last_run_output: None,
            }],
            webhook: Some(flyco_core::may::MayWebhook {
                target: "t-1".to_owned(),
                path: "/api/tasks/webhook/tok-secret".to_owned(),
                public_url: Some("https://example.dev/api/tasks/webhook/tok-secret".to_owned()),
            }),
        };
        let mut workspace = crate::tui::may_workspace::Workspace::refreshed(&view, None, id(), 0);
        // The refresh preselects the revealed row — `h` clears the
        // real view field.
        press_workspace(&mut workspace, KeyCode::Char('h'));
        press_workspace(&mut workspace, KeyCode::Char('h'));
        assert!(
            matches!(&workspace.view_for_test(), MayWorkspaceView::Schedules { webhook, .. } if webhook.is_none())
        );
    }

    /// An approved task's edit freezes on review — a paste during the
    /// review cannot touch the frozen draft, and the confirmed save
    /// carries the original multiline script unchanged.
    #[test]
    fn an_approved_edits_review_freezes_the_multiline_script() {
        let script = "echo one\necho two\necho three";
        let view = MayWorkspaceView::Schedules {
            revision: "sig-1".to_owned(),
            profile: "prof-1".to_owned(),
            tasks: vec![flyco_core::may::MaySchedule {
                target: "t-1".to_owned(),
                draft: flyco_core::may::MayScheduleDraft {
                    name: "Nightly".to_owned(),
                    trigger: flyco_core::may::MayScheduleTrigger::Cron {
                        expression: "0 3 * * *".to_owned(),
                    },
                    script: flyco_core::may::MayScript::Inline {
                        text: script.to_owned(),
                    },
                    timeout_secs: 300,
                    needs_network: false,
                },
                enabled: true,
                approved: true,
                last_run_at: None,
                last_run_status: None,
                last_run_output: None,
            }],
            webhook: None,
        };
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Schedules, "");
        overlay.apply(&MayReply::Workspace { view });
        press(&mut overlay, KeyCode::Char('e'));
        // Ctrl+S arms the review instead of writing.
        press_ctrl(&mut overlay, KeyCode::Char('s'));
        // A paste during the frozen review cannot touch the draft.
        overlay.paste("EVIL");
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::ChangeSchedule { change, revision }) =
            press(&mut overlay, KeyCode::Char('y'))
        else {
            panic!("expected signed edit after review");
        };
        assert_eq!(revision, "sig-1");
        let flyco_core::may::MayScheduleChange::Edit { script: sent, .. } = *change else {
            panic!("expected edit");
        };
        assert!(matches!(sent, flyco_core::may::MayScript::Inline { text } if text == script));
    }

    #[test]
    fn project_access_reviews_the_loaded_checkout_and_disarms_on_refresh() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Access { repo: None }, "");
        let reply = |repo: Option<&str>, revision: &str| MayReply::Workspace {
            view: MayWorkspaceView::Access {
                access: Box::new(MayAccess {
                    repo: repo.map(str::to_owned),
                    checkouts: vec!["private-project".into()],
                    profile: Some("active".into()),
                    forge: None,
                    revision: revision.into(),
                    choices: vec![Level::LocalBranch, Level::Local],
                    level: Level::LocalBranch,
                    saved: true,
                    writable: false,
                    inherited: false,
                }),
            },
        };
        overlay.apply(&reply(None, "root"));
        assert!(
            matches!(press(&mut overlay, KeyCode::Right), ProfilesOutcome::Workspace(
            MayWorkspaceRequest::Access {repo:Some(name)}) if name=="private-project")
        );
        overlay.apply(&reply(Some("private-project"), "first"));
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Enter);
        assert!(overlay.wants_refresh());
        overlay.apply(&reply(Some("private-project"), "second"));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Enter);
        press(&mut overlay, KeyCode::Esc);
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Enter);
        assert!(
            matches!(press(&mut overlay, KeyCode::Char('y')),ProfilesOutcome::Workspace(
            MayWorkspaceRequest::SaveAccess {repo:Some(name),level:Level::Local,revision}) if name=="private-project" && revision=="second")
        );
        assert!(!format!("{overlay:?}").contains("private-project"));
    }

    #[tokio::test]
    async fn diagnostics_refresh_keeps_the_filter_and_exports_only_the_summary() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.open_tool(MayWorkspaceRequest::Diagnostics, "");
        assert!(matches!(
            overlay.refresh_action(),
            MayAction::Workspace {
                request: MayWorkspaceRequest::Diagnostics
            }
        ));
        let report = serde_json::json!({
            "capturedAt":123,"wireVersion":flyco_core::WIRE_PROTOCOL_VERSION,
            "health":null,"requests":null,"notifications":null,"network":{"denied":1,"allowed":1}
        });
        let reply = MayReply::Workspace {view:MayWorkspaceView::Diagnostics {
            snapshot: serde_json::from_value(serde_json::json!({
                "report":report,
                "network":[
                    {"domain":"private.test","source":"chat","allowed":false,"port":443,"timestamp":"2026-01-01T00:01:00Z"},
                    {"domain":"other.test","source":"chat","allowed":true,"port":80,"timestamp":"2026-01-01T00:00:00Z"}
                ]
            })).expect("snapshot"),
        }};
        overlay.apply(&reply);
        for ch in ['3', 'f'] {
            assert!(matches!(
                press(&mut overlay, KeyCode::Char(ch)),
                ProfilesOutcome::None
            ));
        }
        assert!(overlay.wants_refresh());
        overlay.apply(&reply);
        let mut term = Terminal::new(TestBackend::new(92, 20)).expect("terminal");
        term.draw(|frame| draw(frame, frame.area(), &overlay, ""))
            .expect("draw");
        let screen = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(screen.contains("private.test:443") && !screen.contains("other.test"));
        assert!(!format!("{overlay:?}").contains("private.test"));
        let path =
            std::env::temp_dir().join(format!("flyco-diagnostics-{}", rand::random::<u64>()));
        press(&mut overlay, KeyCode::Char('s'));
        overlay.paste(path.to_str().expect("test path"));
        assert!(!overlay.wants_refresh());
        let ProfilesOutcome::SaveFile(save) = press(&mut overlay, KeyCode::Enter) else {
            panic!("save")
        };
        save.write().await.expect("saved");
        let written = tokio::fs::read(&path).await.expect("read");
        tokio::fs::remove_file(path).await.expect("cleanup");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&written).expect("report"),
            report
        );
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('r')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::Diagnostics)
        ));
    }

    #[tokio::test]
    async fn library_preview_rejects_mixed_ranges_and_saves_only_complete_files() {
        let mut overlay = overlay_with(view());
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('l')),
            ProfilesOutcome::Edit(_)
        ));
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('b')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::Library { .. })
        ));
        let directory = LibraryPage::first(LibraryRoot::Files);
        overlay.apply(&MayReply::Workspace {
            view: MayWorkspaceView::Library {
                directory,
                entries: vec![LibraryEntry::File {
                    name: "private.txt".to_owned(),
                    size: 5,
                    revision: "first".to_owned(),
                }],
                more: true,
            },
        });
        assert!(
            matches!(press(&mut overlay,KeyCode::Char(']')),ProfilesOutcome::Workspace(MayWorkspaceRequest::Library{directory}) if directory.page == 1)
        );
        assert!(
            matches!(press(&mut overlay,KeyCode::Char('2')),ProfilesOutcome::Workspace(MayWorkspaceRequest::Library{directory}) if directory.root == LibraryRoot::Outputs)
        );
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::ReadFile { target }) =
            press(&mut overlay, KeyCode::Enter)
        else {
            panic!("open")
        };
        let data = b"caf\xc3\xa9";
        let first = MayReply::Workspace {
            view: MayWorkspaceView::File {
                target: target.clone(),
                bytes: base64::engine::general_purpose::STANDARD.encode(&data[..4]),
            },
        };
        overlay.apply(&first);
        assert!(!overlay.wants_refresh());
        assert!(!format!("{overlay:?}").contains("private.txt"));
        press(&mut overlay, KeyCode::Char('s'));
        overlay.paste("not a download");
        assert!(matches!(
            press(&mut overlay, KeyCode::Enter),
            ProfilesOutcome::None
        ));
        overlay.apply(&first);
        assert!(overlay.notice.is_some());
        let ProfilesOutcome::Workspace(MayWorkspaceRequest::ReadFile { target: next }) =
            press(&mut overlay, KeyCode::Char('n'))
        else {
            panic!("continue")
        };
        assert_eq!(next.offset, 4);
        assert_eq!(next.revision, target.revision);
        overlay.apply(&MayReply::Workspace {
            view: MayWorkspaceView::File {
                target: next,
                bytes: base64::engine::general_purpose::STANDARD.encode(&data[4..]),
            },
        });
        let mut term = Terminal::new(TestBackend::new(48, 15)).expect("terminal");
        term.draw(|frame| draw(frame, frame.area(), &overlay, ""))
            .expect("draw");
        let screen = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(screen.contains("caf\u{e9}"));
        let path = std::env::temp_dir().join(format!("flyco-library-{}", rand::random::<u64>()));
        for existing in [false, true] {
            press(&mut overlay, KeyCode::Char('s'));
            overlay.paste(path.to_str().expect("test path"));
            let ProfilesOutcome::SaveFile(save) = press(&mut overlay, KeyCode::Enter) else {
                panic!("save")
            };
            let result = save.write().await;
            if existing {
                assert_eq!(
                    result.expect_err("no overwrite").kind(),
                    std::io::ErrorKind::AlreadyExists
                );
            } else {
                result.expect("saved");
            }
        }
        assert_eq!(tokio::fs::read(&path).await.expect("read"), data);
        tokio::fs::remove_file(path).await.expect("cleanup");
        assert!(matches!(
            press(&mut overlay, KeyCode::Esc),
            ProfilesOutcome::None
        ));
        assert!(overlay.wants_refresh());
    }

    #[test]
    fn settings_keep_private_network_edits_and_require_a_positive_job_count() {
        let mut overlay = overlay_with(view());
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('g')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::Settings)
        ));
        let reply = MayReply::Workspace {view: MayWorkspaceView::Settings {
            provider: flyco_core::ModelProvider::Xai, revision:"original".to_owned(),
            settings: serde_json::from_value(serde_json::json!({
                "maxIterations":0, "sandbox":{"commandPriority":"normal","jobPoolSize":null},
                "preferences":{"warnOnModelChange":true,"showTokenUsage":true,"showDecodeSpeed":false,
                    "networkPolicyMode":"restricted","networkPolicyHosts":[],"toolDescriptionMode":"pattern_only"},
                "suggestions":{"enabled":true},"sessions":{"recentHours":48},
                "recap":{"auto":true,"idleMinutes":30},"appearance":{"font":"Mono","theme":"system"}
            })).expect("settings"),
        }};
        overlay.apply(&reply);
        let save = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(matches!(key(&mut overlay, save), ProfilesOutcome::None));
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Enter);
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Enter);
        overlay.paste("0");
        assert!(matches!(key(&mut overlay, save), ProfilesOutcome::None));
        press(&mut overlay, KeyCode::Backspace);
        overlay.paste("4");
        press(&mut overlay, KeyCode::Enter);
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Enter);
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Enter);
        overlay.paste("private.test\n*.work.test");
        assert!(!overlay.wants_refresh());
        assert!(!format!("{overlay:?}").contains("private.test"));
        let mut term = Terminal::new(TestBackend::new(22, 9)).expect("terminal");
        term.draw(|frame| draw(frame, frame.area(), &overlay, ""))
            .expect("draw");
        let ProfilesOutcome::Workspace(request) = key(&mut overlay, save) else {
            panic!("save")
        };
        let MayWorkspaceRequest::SaveSettings { revision, settings } = &request else {
            panic!("draft")
        };
        assert_eq!(revision, "original");
        assert_eq!(
            settings.preferences.network_policy_hosts,
            ["private.test", "*.work.test"]
        );
        assert_eq!(
            settings.preferences.network_policy_mode,
            flyco_core::may::settings::NetworkMode::AllowList
        );
        assert_eq!(
            settings.sandbox.job_pool_size,
            std::num::NonZeroUsize::new(4)
        );
        assert_eq!(
            settings.sandbox.command_priority,
            flyco_core::may::settings::CommandPriority::Low
        );
        overlay.apply(&MayReply::refused("stale"));
        assert!(matches!(key(&mut overlay,save),ProfilesOutcome::Workspace(next) if next==request));
        overlay.apply(&reply);
        assert!(matches!(key(&mut overlay, save), ProfilesOutcome::None));
    }

    #[test]
    fn home_memory_is_multiline_private_and_never_rebased() {
        let mut overlay = overlay_with(view());
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('h')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::HomeMemory)
        ));
        overlay.apply(&MayReply::Workspace {
            view: MayWorkspaceView::HomeMemory {
                revision: "original".to_owned(),
                content: "line one".to_owned(),
            },
        });
        press(&mut overlay, KeyCode::End);
        press(&mut overlay, KeyCode::Enter);
        overlay.paste("private note\nlast line");
        assert!(!overlay.wants_refresh());
        let mut term = Terminal::new(TestBackend::new(24, 9)).expect("terminal");
        term.draw(|frame| draw(frame, frame.area(), &overlay, ""))
            .expect("draw");
        assert!(term.get_cursor_position().expect("caret").x < 24);
        assert!(!format!("{overlay:?}").contains("private note"));
        let save = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        let ProfilesOutcome::Workspace(request) = key(&mut overlay, save) else {
            panic!("save")
        };
        assert_eq!(
            request,
            MayWorkspaceRequest::SaveHomeMemory {
                revision: "original".to_owned(),
                content: "line one\nprivate note\nlast line".to_owned(),
            }
        );
        overlay.apply(&MayReply::refused("stale"));
        assert!(
            matches!(key(&mut overlay, save), ProfilesOutcome::Workspace(next) if next == request)
        );
        assert!(
            matches!(press(&mut overlay, KeyCode::Esc), ProfilesOutcome::Load(Some(profile)) if profile == "prof-1")
        );
    }

    #[test]
    fn skills_use_the_loaded_profile_and_disarm_on_refresh() {
        let mut overlay = overlay_with(view());
        assert!(
            matches!(press(&mut overlay, KeyCode::Char('s')), ProfilesOutcome::Workspace(MayWorkspaceRequest::Skills { profile }) if profile == "prof-1")
        );
        let listing = MayReply::Workspace {
            view: MayWorkspaceView::Skills {
                revision: "skills-1".to_owned(),
                profile: "prof-1".to_owned(),
                name: "Daily".to_owned(),
                skills: vec![MaySkill {
                    name: "Review".to_owned(),
                    dir_name: "git.review".to_owned(),
                    description: String::new(),
                    source: "local".to_owned(),
                }],
            },
        };
        overlay.apply(&listing);
        press(&mut overlay, KeyCode::Char('d'));
        overlay.apply(&listing);
        assert!(matches!(
            press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::None
        ));
        press(&mut overlay, KeyCode::Char('d'));
        assert!(matches!(press(&mut overlay, KeyCode::Char('y')),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::RemoveSkill { profile, revision, directory })
            if profile == "prof-1" && revision == "skills-1" && directory == "git.review"));
        press(&mut overlay, KeyCode::Char('i'));
        overlay.paste("team/tools");
        assert!(matches!(press(&mut overlay, KeyCode::Enter),
            ProfilesOutcome::Workspace(MayWorkspaceRequest::InstallSkills { profile, revision, repo })
            if profile == "prof-1" && revision == "skills-1" && repo == "team/tools"));
    }

    /// A highlighted profile that was never opened is navigation, not a
    /// target — every editing key refuses until `Enter` loads it.
    #[test]
    fn a_non_selected_profile_never_writes_the_loaded_one() {
        let mut overlay = overlay_with(view());
        // Move from the selected row onto `prof-2` without Enter.
        press(&mut overlay, KeyCode::Down);
        for code in [
            KeyCode::Char('s'),
            KeyCode::Char('h'),
            KeyCode::Char('d'),
            KeyCode::Char('r'),
            KeyCode::Char('i'),
            KeyCode::Char('l'),
            KeyCode::Char('['),
            KeyCode::Char(']'),
            KeyCode::Char('f'),
            KeyCode::Char('y'),
            KeyCode::Char('p'),
            KeyCode::Char('m'),
            KeyCode::Char('u'),
        ] {
            assert!(
                matches!(press(&mut overlay, code), ProfilesOutcome::None),
                "{code:?} must refuse on a profile that is not loaded"
            );
        }
        assert!(
            overlay.confirm.is_none() && overlay.editor.is_none(),
            "nothing armed on the wrong row"
        );
    }

    /// `Enter` selects; the edit that follows targets the newly loaded
    /// profile.
    #[test]
    fn enter_selects_and_the_next_edit_targets_it() {
        let mut overlay = overlay_with(view());
        press(&mut overlay, KeyCode::Down);
        let ProfilesOutcome::Load(Some(profile)) = press(&mut overlay, KeyCode::Enter) else {
            panic!("Enter loads the highlighted profile");
        };
        assert_eq!(profile, "prof-2");

        overlay.apply(&MayReply::Profiles {
            view: MayProfileView {
                selected: "prof-2".to_owned(),
                revision: "rev-2".to_owned(),
                ..view()
            },
        });
        assert!(
            matches!(
                press(&mut overlay, KeyCode::Char('r')),
                ProfilesOutcome::None
            ),
            "rename opens on the loaded profile"
        );
        for ch in "Renamed".chars() {
            press(&mut overlay, KeyCode::Char(ch));
        }
        let ProfilesOutcome::Edit(change) = press(&mut overlay, KeyCode::Enter) else {
            panic!("Enter submits the rename");
        };
        assert!(
            matches!(*change, MayProfileChange::RenameProfile { ref name } if name == "OtherRenamed"),
            "the rename appends to the loaded profile's name: {change:?}"
        );
    }

    /// A fresh view drops an armed confirm — `y` after a refresh can
    /// never land a delete against rows it didn't arm on.
    #[test]
    fn a_refresh_drops_an_armed_confirm() {
        let mut overlay = overlay_with(view());
        // Down past the two profiles onto `fold-1`, arm the delete.
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Char('d'));
        assert!(overlay.confirm.is_some(), "the folder delete is armed");

        overlay.apply(&MayReply::Profiles {
            view: MayProfileView {
                revision: "rev-2".to_owned(),
                ..view()
            },
        });
        assert!(overlay.confirm.is_none(), "the refresh disarmed it");
        assert!(
            matches!(
                press(&mut overlay, KeyCode::Char('y')),
                ProfilesOutcome::None
            ),
            "a stale confirm never confirms the new view"
        );
    }

    /// Mid-flight the surface is inert: every key except Esc is dead,
    /// pastes are dropped, a second action never fires.
    #[test]
    fn loading_ignores_everything_but_esc() {
        let mut overlay = overlay_with(view());
        overlay.loading = true;
        for code in [
            KeyCode::Char('d'),
            KeyCode::Char('r'),
            KeyCode::Char('y'),
            KeyCode::Char('R'),
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Char('n'),
        ] {
            assert!(
                matches!(press(&mut overlay, code), ProfilesOutcome::None),
                "{code:?} is dead while loading"
            );
        }
        overlay.editor = Some(Edit {
            purpose: EditPurpose::RenameProfile,
            composer: Composer::default(),
        });
        overlay.paste("pasted");
        assert_eq!(
            overlay.editor.as_ref().expect("editor").composer.text(),
            "",
            "a paste lands nothing mid-flight"
        );
        assert!(matches!(
            press(&mut overlay, KeyCode::Esc),
            ProfilesOutcome::Close
        ));
    }

    /// A refusal before any view shows the message and the retry hint —
    /// never an endless spinner.
    #[test]
    fn a_refusal_without_a_view_shows_the_retry() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        overlay.apply(&MayReply::Refused {
            message: "the profiles changed".to_owned(),
        });
        assert!(!overlay.loading, "the refusal settles the read");
        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("draw");
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(text.contains("the profiles changed"), "the notice shows");
        assert!(text.contains("R retry"), "the retry hint shows: {text}");
        assert!(!text.contains("loading"), "no spinner: {text}");
        assert!(
            matches!(
                press(&mut overlay, KeyCode::Char('R')),
                ProfilesOutcome::Load(None)
            ),
            "R reloads"
        );
    }

    /// Unpinning clears the folder in the same write — a `pinned:false`
    /// carrying a folder is refused by the daemon.
    #[test]
    fn unpin_sends_no_folder_and_m_places_into_the_focused_one() {
        let mut overlay = overlay_with(view());
        // To the session row: two profiles, two folders, then session.
        for _ in 0..4 {
            press(&mut overlay, KeyCode::Down);
        }
        let ProfilesOutcome::Edit(change) = press(&mut overlay, KeyCode::Char('p')) else {
            panic!("p toggles the pin");
        };
        assert!(
            matches!(
                *change,
                MayProfileChange::PlaceSession {
                    pinned: false,
                    folder: None
                }
            ),
            "unpin drops the folder: {change:?}"
        );

        // `m` on a folder row places the session in exactly that one.
        let mut overlay = overlay_with(view());
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Down);
        press(&mut overlay, KeyCode::Down);
        let ProfilesOutcome::Edit(change) = press(&mut overlay, KeyCode::Char('m')) else {
            panic!("m places the session into the focused folder");
        };
        assert!(
            matches!(
                *change,
                MayProfileChange::PlaceSession {
                    pinned: true,
                    folder: Some(ref folder)
                } if folder == "fold-2"
            ),
            "m names the focused folder: {change:?}"
        );
    }

    /// `R` refreshes — crossterm reports a capital R pressed with
    /// Shift as `Char('R')` + `SHIFT`; both spell the reload.
    #[test]
    fn shift_r_still_refreshes() {
        let mut overlay = overlay_with(view());
        assert!(matches!(
            key(
                &mut overlay,
                KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT)
            ),
            ProfilesOutcome::Load(Some(ref p)) if p == "prof-1"
        ));
        // And on the failure screen.
        let mut failed = MayProfilesOverlay::new(id(), 1);
        failed.fail("gone", None);
        assert!(matches!(
            key(
                &mut failed,
                KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT)
            ),
            ProfilesOutcome::Load(None)
        ));
    }

    /// The editor draws on a 16x8 terminal — the band holds the prompt
    /// and the caret stays inside the panel instead of underflowing.
    #[test]
    fn the_editor_draws_inside_a_narrow_terminal() {
        let mut overlay = overlay_with(view());
        overlay.editor = Some(Edit {
            purpose: EditPurpose::RenameProfile,
            composer: Composer::default(),
        });
        let backend = TestBackend::new(16, 8);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let text = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(text.contains("profile name"), "the prompt shows: {text}");
        assert!(text.contains("Enter save"), "the hint shows: {text}");
        let caret = terminal
            .get_cursor_position()
            .expect("the editor leaves a caret");
        assert!(caret.x < 16, "the caret stays inside the panel: {caret:?}");
        // Long names clip at one logical row — no wrapped line can hide
        // the focused row.
        let wide = overlay_with(MayProfileView {
            profiles: vec![profile(
                "prof-1",
                "a very long profile name that will not fit a narrow panel",
                0,
            )],
            folders: vec![],
            session: None,
            ..view()
        });
        let backend = TestBackend::new(16, 8);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &wide, "⠋"))
            .expect("draw");
        let rows = terminal
            .backend()
            .buffer()
            .content()
            .chunks(16)
            .map(|line| {
                line.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        // 'a very lon…' clips at the border — the tail would wrap into
        // a second row if rows were not one logical line each.
        let name_lines = rows.iter().filter(|l| l.contains("a very")).count();
        assert_eq!(name_lines, 1, "a long name stays one row: {rows:?}");
        assert!(
            !rows.iter().any(|l| l.contains("profile name that")),
            "nothing wrapped into a second row: {rows:?}"
        );
    }

    /// A long listing scrolls, the focused row and the banded editor/
    /// confirm/notice/footer stay visible, and the cleared panel leaves
    /// no transcript behind — all on a 60x16 terminal.
    #[test]
    fn the_panel_scrolls_and_keeps_its_band_and_clears_the_screen() {
        let mut overlay = MayProfilesOverlay::new(id(), 1);
        let mut long = view();
        long.profiles = (0..18)
            .map(|i| profile(&format!("prof-{i}"), &format!("row {i}"), i))
            .collect();
        overlay.apply(&MayReply::Profiles { view: long });
        // Navigate to the last folder row — 18 profiles, fold-1, fold-2,
        // then the session row at the very end.
        press(&mut overlay, KeyCode::PageDown);
        press(&mut overlay, KeyCode::PageDown);
        press(&mut overlay, KeyCode::Up);
        assert!(
            matches!(overlay.focused(), Some(Row::Folder(f)) if f == "fold-2"),
            "the last folder is focused"
        );
        press(&mut overlay, KeyCode::Char('d'));

        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(Paragraph::new("the transcript text behind the panel"), area);
                draw(frame, area, &overlay, "⠋");
            })
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let panel = centered_rect(84, 72, buffer.area);
        let panel_text = (panel.y..panel.bottom())
            .flat_map(|y| (panel.x..panel.right()).map(move |x| (x, y)))
            .filter_map(|at| buffer.cell(at).map(ratatui::buffer::Cell::symbol))
            .collect::<String>();
        let all_text = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(
            panel_text.contains("› folder: second"),
            "the focused folder shows: {panel_text}"
        );
        assert!(
            panel_text.contains("delete folder \"second\""),
            "the confirm names its target: {panel_text}"
        );
        assert!(
            !panel_text.contains("transcript"),
            "the panel cleared the transcript under it: {panel_text}"
        );
        assert!(
            all_text.contains("transcript"),
            "the transcript survives outside the panel: {all_text}"
        );

        // Escape cancels the confirm; `r` opens the editor — the band
        // holds it beneath the rows.
        press(&mut overlay, KeyCode::Esc);
        press(&mut overlay, KeyCode::Char('r'));
        let mut terminal = terminal;
        terminal
            .draw(|frame| {
                let area = frame.area();
                draw(frame, area, &overlay, "⠋");
            })
            .expect("draw");
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(text.contains("folder name:"), "the editor shows: {text}");
        assert!(
            text.contains("Enter save"),
            "the editor footer shows: {text}"
        );
    }
}

#[cfg(test)]
mod peers_tests {
    use super::*;

    /// A `/peers` launch mid-flight is still an automation overlay —
    /// a disconnect while the listing is outstanding drops it like
    /// any other private tool surface.
    #[test]
    fn a_pending_peers_launch_counts_as_automation() {
        let mut overlay = MayProfilesOverlay::new(flyco_core::SessionId::generate(), 1);
        assert!(!overlay.is_automation());
        overlay.open_tool(MayWorkspaceRequest::Peers, "");
        assert!(overlay.is_automation());
    }
}
