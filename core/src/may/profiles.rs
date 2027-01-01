//! The profiles a May session organizes into — `GET /api/profiles`, its
//! sessions listing and the folder rows — carried typed end to end.
//!
//! Like the rest of the work surface, only fields a flyco client shows
//! exist here — the daemon maps May's own wire types onto these, never
//! serializes them through. A view binds `selected` to one profile in
//! the list: selecting another profile re-reads, it never switches the
//! live session's profile. The session row exists only when `selected`
//! is `current` — no other session's identity crosses the wire.
//!
//! `EditProfiles` is private: a typed name or title is content, so the
//! action rides the volatile part of the room's command queue like the
//! questions and the queue, and its `Debug` names nothing.

use serde::{Deserialize, Serialize};

use super::automation::{MaySchedule, MayScheduleChange, MayWebhook};
use super::questions::MayAnswer;
use super::rules::{MayRules, MayRulesSource};

use super::access::{MayAccess, MayAccessLevel};
use super::diagnostics::MayDiagnostics;
use super::library::{LibraryEntry, LibraryPage, LibraryRead};
use super::{
    MayAcpAgent, MayAcpDraft, MayDetectedAgent, MayMcpServer, MaySecretRequest, MaySettings,
};
use crate::may::{
    MayBotChange, MayBotSelection, MayBotSheet, MayNativeDirectory, MayNativePeer, MayPeer,
    MayPeerMode, MaySshChange, MaySshSheet,
};

/// Private tools opened from the profile picker. Home memory deliberately
/// has no profile parameter: it is shared across the May home.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayWorkspaceRequest {
    /// Names only: global and current-session credentials.
    Secrets,
    /// Write a new value to the named May keychain scope.
    SaveSecret {
        /// The exact session-bound listing reviewed by the user.
        revision: String,
        /// Environment name and scope, never a client-supplied session id.
        target: MaySecretRequest,
        /// An explicit replacement, never an implicit upsert.
        replace: bool,
        /// Write-only credential. Never echoed by a reply.
        #[schema(write_only)]
        value: String,
    },
    /// Remove exactly one name in the selected scope.
    RemoveSecret {
        /// The exact session-bound listing reviewed by the user.
        revision: String,
        /// Environment name and scope.
        target: MaySecretRequest,
    },
    /// Preview importing one foreign agent's rules and skills.
    Rules {
        /// `claude` or `codex`.
        source: MayRulesSource,
    },
    /// Start the import signed by the loaded sheet.
    ImportRules {
        /// `claude` or `codex`.
        source: MayRulesSource,
        /// The exact sheet revision reviewed.
        revision: String,
    },
    /// Answer the import child's current question set.
    AnswerRules {
        /// `claude` or `codex`.
        source: MayRulesSource,
        /// The exact sheet revision reviewed.
        revision: String,
        /// The question set being answered.
        request: String,
        /// Chosen answers.
        answers: Vec<MayAnswer>,
    },
    /// Allow or deny the approval the import child is blocked on.
    DecideRules {
        /// `claude` or `codex`.
        source: MayRulesSource,
        /// The exact sheet revision reviewed.
        revision: String,
        /// Grant or refuse.
        approved: bool,
    },
    /// Stop the dedicated import child.
    StopRules {
        /// `claude` or `codex`.
        source: MayRulesSource,
        /// The exact sheet revision reviewed.
        revision: String,
    },
    /// Read the daemon's sleep state — this session's daemon only.
    Sleep,
    /// Turn the whole daemon's sleep on or off, signed by the read.
    SetSleep {
        /// The exact sleep state reviewed.
        revision: String,
        /// Asleep or awake.
        asleep: bool,
    },
    /// List the scheduled tasks the attached session created.
    Schedules,
    /// Create, edit, enable, approve, run or remove a listed task.
    ChangeSchedule {
        /// The exact schedules listing reviewed.
        revision: String,
        /// The change, bound to a listed opaque target.
        change: Box<MayScheduleChange>,
    },
    /// Reveal one webhook task's delivery address — the only reply
    /// that carries it, bound to the listing reviewed.
    RevealWebhook {
        /// The exact schedules listing reviewed.
        revision: String,
        /// The listing's opaque target for a webhook task.
        target: String,
    },
    /// Read this session's resident bots, or one selected bot's panel.
    Bots {
        /// A listed bot plus the tab to open — `None` is the list
        /// alone, never private detail.
        selected: Option<MayBotSelection>,
    },
    /// Mutate the bots sheet reviewed — a change to the list keeps the
    /// `None` selection; everything else re-reads its tab.
    ChangeBot {
        /// The exact bots sheet reviewed.
        revision: String,
        /// The selection the reply re-reads.
        selected: Option<MayBotSelection>,
        /// The change, bound to the sheet's opaque targets.
        change: Box<MayBotChange>,
    },
    /// Read this session's project access decision.
    Access {
        /// Registered checkout name or the launch directory.
        repo: Option<String>,
    },
    /// Confirm a project access choice on the exact target just read.
    SaveAccess {
        /// Registered checkout name or the launch directory.
        repo: Option<String>,
        /// The selected target's revision.
        revision: String,
        /// One of the choices May offered.
        level: MayAccessLevel,
    },
    /// Health and recent activity for the attached session only.
    Diagnostics,
    /// Browse one directory of this session's library.
    Library {
        /// Directory and page to load.
        directory: LibraryPage,
    },
    /// Read one chunk of a listed file.
    ReadFile {
        /// Version and byte offset to read.
        target: LibraryRead,
    },
    /// Read editable settings for the session's May home.
    Settings,
    /// Explicitly save a draft from this open, never a provider or gateway.
    SaveSettings {
        /// Loaded configuration revision.
        revision: String,
        /// Complete editable subset.
        settings: Box<MaySettings>,
    },
    /// Live state of this session's mounted servers.
    Mcp,
    /// Reconnect a registered server with its original source.
    ReconnectMcp {
        /// Revision of the loaded mount listing.
        revision: String,
        /// Mounted server name.
        name: String,
    },
    /// List connected and available ACP subagents.
    Acp,
    /// Trial and save a new ACP connection.
    ConnectAcp {
        /// Revision of the connected agents.
        revision: String,
        /// Private trial parameters.
        draft: Box<MayAcpDraft>,
    },
    /// Disconnect a previously listed agent.
    DisconnectAcp {
        /// Revision of the connected agents.
        revision: String,
        /// Subagent type to remove.
        name: String,
    },
    /// Read the home's memory index.
    HomeMemory,
    /// The owner's other live May sessions — the control plane lists
    /// them itself, nothing is relayed.
    Peers,
    /// Contact one listed peer — the exact peer row reviewed, the
    /// channel, and the user's private text. The control plane verifies
    /// the peer is still offered and re-addresses it internally;
    /// a client never supplies the internal receive frame itself.
    ContactPeer {
        /// The peer row as the listing showed it.
        peer: Box<MayPeer>,
        /// Queue message or confined side question.
        mode: MayPeerMode,
        /// The private text — never chat, never another client.
        text: String,
    },
    /// The sessions May's own network discovered — the machine's daemon
    /// lists them, never the control plane.
    NativePeers,
    /// Contact one discovered peer — the exact row reviewed, the
    /// channel and the private text. The source session's own daemon
    /// re-lists before it sends, and the sender identity is minted
    /// there — a client names no sender, address or endpoint.
    ContactNativePeer {
        /// The peer row as the directory showed it.
        peer: Box<MayNativePeer>,
        /// Queue message or confined side question.
        mode: MayPeerMode,
        /// The private text — never chat, never another client.
        text: String,
    },
    /// INTERNAL: the frame the control plane hands the receiving
    /// session's daemon. A public client sending this is refused before
    /// anything is relayed — the sender, peer and text are the control
    /// plane's re-address of a verified `ContactPeer`.
    ReceivePeer {
        /// The session the control plane verified as the sender.
        sender: crate::SessionId,
        /// The receiving session — echoed back so the result stays
        /// bound to the target the contact named.
        peer: crate::SessionId,
        /// Queue message or confined side question.
        mode: MayPeerMode,
        /// The private text, already bound to its sender.
        text: String,
    },
    /// An explicit user save, including clearing the entire index.
    SaveHomeMemory {
        /// Revision of the loaded index.
        revision: String,
        /// Complete replacement text.
        content: String,
    },
    /// List the registered SSH servers and the profile's attachments.
    Ssh,
    /// Add a server, flip one attachment or remove one — signed by
    /// the exact sheet reviewed and the session's own profile.
    ChangeSsh {
        /// The exact SSH sheet reviewed.
        revision: String,
        /// The attached session's profile, echoed from the sheet.
        profile: String,
        /// The change, bound to the sheet's listed names.
        change: Box<MaySshChange>,
    },
    /// List skills in a selected profile.
    Skills {
        /// Profile id from the picker.
        profile: String,
    },
    /// Install the repository's skills into a profile.
    InstallSkills {
        /// Selected profile id.
        profile: String,
        /// Revision of that profile's skill listing.
        revision: String,
        /// May forge repository spec.
        repo: String,
    },
    /// Remove one installed directory, not a display name.
    RemoveSkill {
        /// Selected profile id.
        profile: String,
        /// Revision of that profile's skill listing.
        revision: String,
        /// Directory from that listing.
        directory: String,
    },
}

/// Skill metadata as listed by May. Never includes the skill body.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MaySkill {
    /// Directory within this profile.
    pub dir_name: String,
    /// Display name from the skill's frontmatter.
    pub name: String,
    /// What the skill does.
    pub description: String,
    /// Canonical forge binding or origin kind.
    pub source: String,
}

impl std::fmt::Debug for MaySkill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaySkill(private)")
    }
}

/// One requested workspace view, never included in ordinary profile reads.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MayWorkspaceView {
    /// Private credential metadata, never credential values.
    Secrets {
        /// Opaque revision for a subsequent change.
        revision: String,
        /// Names and scopes visible to the attached session.
        entries: Vec<MaySecretRequest>,
    },
    /// The decision in force for the selected target.
    Access {
        /// Current profile and project binding.
        access: Box<MayAccess>,
    },
    /// Private diagnostic snapshot. Only its summary is exportable.
    Diagnostics {
        /// Independently available sources, read on demand.
        snapshot: Box<MayDiagnostics>,
    },
    /// A page of this session's library.
    Library {
        /// The page requested.
        directory: LibraryPage,
        /// Visible child directories and regular files.
        entries: Vec<LibraryEntry>,
        /// Whether a following page exists.
        more: bool,
    },
    /// A private file chunk, never a chat attachment.
    File {
        /// Exact requested version and byte offset.
        target: LibraryRead,
        /// Standard base64, including padding.
        bytes: String,
    },
    /// Home preferences without credentials or managed configuration.
    Settings {
        /// Bound to this open and May's full configuration.
        revision: String,
        /// The bound account's provider, not a client-selectable override.
        provider: crate::ModelProvider,
        /// Editable fields read from May.
        settings: Box<MaySettings>,
    },
    /// The provisioned MCP servers in this session.
    Mcp {
        /// Bound to the current open and server sources.
        revision: String,
        /// No process arguments, URLs or environment.
        servers: Vec<MayMcpServer>,
    },
    /// May's home-wide ACP subagent connections.
    Acp {
        /// Bound to the current open and saved definitions.
        revision: String,
        /// Saved subagent types.
        connected: Vec<MayAcpAgent>,
        /// Known commands detected by May.
        detected: Vec<MayDetectedAgent>,
    },
    /// The home's shared memory index.
    HomeMemory {
        /// Bound to the session open and index contents.
        revision: String,
        /// The full index, with line breaks.
        content: String,
    },
    /// The SSH servers and the session profile's attachments.
    Ssh {
        /// The session-bound SSH sheet.
        sheet: Box<MaySshSheet>,
    },
    /// The owner's other live May sessions.
    Peers {
        /// Every eligible session, newest activity first.
        peers: Vec<MayPeer>,
    },
    /// The result of a contact — a queued message, or the confined
    /// side question's private answer. Never an echo to chat.
    PeerResult {
        /// The channel the contact took.
        mode: MayPeerMode,
        /// The verified session the contact came from — its echo
        /// binds the reply to the request.
        sender: crate::SessionId,
        /// The session that answered — the peer the contact named.
        peer: crate::SessionId,
        /// `Btw` carries the peer's answer; `Message` never does.
        answer: Option<String>,
    },
    /// The sessions May's own network discovered.
    NativePeers {
        /// Reachable peers and the machine names that did not answer.
        directory: MayNativeDirectory,
    },
    /// The result of a native contact — queued message, or the
    /// confined side question's private answer.
    NativePeerResult {
        /// The peer that answered — the exact row the contact named.
        peer: Box<MayNativePeer>,
        /// The channel the contact took.
        mode: MayPeerMode,
        /// `Btw` carries the peer's answer; `Message` never does.
        answer: Option<String>,
    },
    /// Skills scoped to the profile selected in the picker.
    Skills {
        /// Bound to this open, profile and listing.
        revision: String,
        /// Profile id to echo on writes.
        profile: String,
        /// The target's display name.
        name: String,
        /// Installed skills in May's order.
        skills: Vec<MaySkill>,
    },
    /// The rules-import sheet for one source.
    Rules {
        /// Bound to this open, parent session and source world.
        rules: Box<MayRules>,
    },
    /// The daemon's sleep state.
    Sleep {
        /// Bound to this open and the read state.
        revision: String,
        /// Whether the user is asleep.
        asleep: bool,
        /// Whether this session ran the `/sleep` in force.
        here: bool,
        /// How many health reminders the daemon raised.
        reminders: u64,
    },
    /// The session's resident bots and the selected panel.
    Bots {
        /// The session-bound bots sheet.
        sheet: Box<MayBotSheet>,
    },
    /// The scheduled tasks this session created, in its own profile.
    Schedules {
        /// Bound to this open, profile and every listed row.
        revision: String,
        /// The attached session's profile — never a client's choice.
        profile: String,
        /// The session's scheduled tasks, stably ordered.
        tasks: Vec<MaySchedule>,
        /// A webhook delivery address revealed by `RevealWebhook`.
        webhook: Option<MayWebhook>,
    },
}

impl MayWorkspaceRequest {
    /// A reply must answer the requested scope, including the profile id.
    #[must_use]
    pub fn accepts(&self, view: &MayWorkspaceView) -> bool {
        match (self, view) {
            (Self::Access { repo }, MayWorkspaceView::Access { access }) => repo == &access.repo,
            (Self::SaveAccess { repo, level, .. }, MayWorkspaceView::Access { access }) => {
                repo == &access.repo && access.saved && *level == access.level
            }
            (
                Self::Library { directory },
                MayWorkspaceView::Library {
                    directory: actual, ..
                },
            ) => directory == actual,
            (Self::ReadFile { target }, MayWorkspaceView::File { target: actual, .. }) => {
                target == actual
            }
            (Self::Secrets, MayWorkspaceView::Secrets { .. })
            | (Self::Diagnostics, MayWorkspaceView::Diagnostics { .. })
            | (Self::Settings | Self::SaveSettings { .. }, MayWorkspaceView::Settings { .. })
            | (Self::Mcp | Self::ReconnectMcp { .. }, MayWorkspaceView::Mcp { .. })
            | (
                Self::Acp | Self::ConnectAcp { .. } | Self::DisconnectAcp { .. },
                MayWorkspaceView::Acp { .. },
            )
            | (
                Self::HomeMemory | Self::SaveHomeMemory { .. },
                MayWorkspaceView::HomeMemory { .. },
            )
            | (Self::Sleep, MayWorkspaceView::Sleep { .. })
            | (Self::Ssh, MayWorkspaceView::Ssh { .. })
            | (
                Self::Schedules | Self::ChangeSchedule { .. },
                MayWorkspaceView::Schedules { webhook: None, .. },
            )
            | (Self::Peers, MayWorkspaceView::Peers { .. })
            | (Self::NativePeers, MayWorkspaceView::NativePeers { .. }) => true,
            (
                Self::Skills { profile }
                | Self::InstallSkills { profile, .. }
                | Self::RemoveSkill { profile, .. },
                MayWorkspaceView::Skills {
                    profile: actual, ..
                },
            ) => profile == actual,
            (Self::Bots { selected }, MayWorkspaceView::Bots { sheet }) => {
                sheet.matches_selection(selected.as_ref())
            }
            (
                Self::ChangeBot {
                    selected, change, ..
                },
                MayWorkspaceView::Bots { sheet },
            ) => accepts_bot_change(selected.as_ref(), change, sheet),
            (
                Self::ChangeSsh {
                    revision,
                    profile,
                    change,
                },
                MayWorkspaceView::Ssh { sheet },
            ) => accepts_ssh(revision, profile, change, sheet),
            (
                Self::Rules { source }
                | Self::ImportRules { source, .. }
                | Self::AnswerRules { source, .. }
                | Self::DecideRules { source, .. }
                | Self::StopRules { source, .. },
                MayWorkspaceView::Rules { rules },
            ) => source == &rules.source,
            (Self::SetSleep { asleep, .. }, MayWorkspaceView::Sleep { asleep: now, .. }) => {
                asleep == now
            }
            (
                Self::RevealWebhook { revision, target },
                view @ MayWorkspaceView::Schedules { .. },
            ) => accepts_reveal(revision, target, view),
            (
                Self::ContactPeer { .. } | Self::ReceivePeer { .. },
                MayWorkspaceView::PeerResult { .. },
            ) => self.accepts_peer_result(view),
            (Self::ContactNativePeer { .. }, MayWorkspaceView::NativePeerResult { .. }) => {
                self.accepts_native_peer_result(view)
            }
            _ => self.accepts_mutation(view),
        }
    }

    /// A mutation's reply is the revisioned read after it — the secret
    /// set is gone or present, the entry list carries the target.
    fn accepts_mutation(&self, view: &MayWorkspaceView) -> bool {
        match (self, view) {
            (
                Self::SaveSecret {
                    target,
                    revision,
                    replace,
                    ..
                },
                MayWorkspaceView::Secrets {
                    entries,
                    revision: after,
                },
            ) => (*replace || revision != after) && entries.contains(target),
            (
                Self::RemoveSecret { target, revision },
                MayWorkspaceView::Secrets {
                    entries,
                    revision: after,
                },
            ) => revision != after && !entries.contains(target),
            _ => false,
        }
    }

    /// A `PeerResult` binds to the verified sender, the receiving peer
    /// and the channel — the exact triple a `ContactPeer` named, or the
    /// one the control plane injected into `ReceivePeer`. A message
    /// never returns an answer; a question always does.
    fn accepts_peer_result(&self, view: &MayWorkspaceView) -> bool {
        let MayWorkspaceView::PeerResult {
            mode: actual,
            sender,
            peer: answered,
            answer,
        } = view
        else {
            return false;
        };
        let shape = |mode: &MayPeerMode| {
            mode == actual && answer.is_some() == matches!(mode, MayPeerMode::Btw)
        };
        match self {
            Self::ContactPeer { peer, mode, .. } => *answered == peer.id && shape(mode),
            Self::ReceivePeer {
                sender: named,
                peer,
                mode,
                ..
            } => sender == named && *answered == *peer && shape(mode),
            _ => false,
        }
    }

    /// A `NativePeerResult` binds to the exact peer row and channel
    /// the contact named — never to a suspended peer, and a `Btw`
    /// answer is always there and never blank, a message never has one.
    fn accepts_native_peer_result(&self, view: &MayWorkspaceView) -> bool {
        let MayWorkspaceView::NativePeerResult {
            peer: answered,
            mode: actual,
            answer,
        } = view
        else {
            return false;
        };
        let Self::ContactNativePeer { peer, mode, .. } = self else {
            return false;
        };
        let answer_ok = match mode {
            MayPeerMode::Message => answer.is_none(),
            MayPeerMode::Btw => answer
                .as_deref()
                .is_some_and(|answer| !answer.trim().is_empty()),
        };
        mode == actual && answered == peer && !peer.suspended && answer_ok
    }
}

/// A revealed webhook only answers the arm that named its revision
/// and target — a stale sheet's reveal never lands.
fn accepts_reveal(revision: &str, target: &str, view: &MayWorkspaceView) -> bool {
    let MayWorkspaceView::Schedules {
        revision: current,
        webhook: Some(webhook),
        ..
    } = view
    else {
        return false;
    };
    revision == current && target == webhook.target
}

/// A `ChangeBot` reply — a create is only ever asked from the list; a
/// removal answers with the list again, the removed target gone;
/// everything else re-reads the selection it names.
fn accepts_bot_change(
    selected: Option<&MayBotSelection>,
    change: &MayBotChange,
    sheet: &MayBotSheet,
) -> bool {
    match change {
        MayBotChange::Create { .. } => selected.is_none() && sheet.matches_selection(None),
        MayBotChange::Remove => {
            let target = selected.map(|s| s.target.as_str());
            selected.is_some()
                && sheet.matches_selection(None)
                && target.is_some_and(|target| !sheet.bots.iter().any(|bot| bot.target == target))
        }
        _ => selected.is_some() && sheet.matches_selection(selected),
    }
}

/// A `ChangeSsh` reply — a fresh revision, the session's own profile
/// and the change's exact postcondition on the rows.
fn accepts_ssh(revision: &str, profile: &str, change: &MaySshChange, sheet: &MaySshSheet) -> bool {
    revision != sheet.revision && profile == sheet.profile && sheet.accepts_change(change)
}

impl std::fmt::Debug for MayWorkspaceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayWorkspaceRequest(private)")
    }
}

impl std::fmt::Debug for MayWorkspaceView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayWorkspaceView(private)")
    }
}

/// One profile row — the id and the fields the UI lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayProfileRow {
    /// Profile id — an opaque May id, only ever echoed back.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Icon identifier, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Built-in slug (`daily`/`build`/`work`) — `None` on user profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Where its agents run.
    pub environment: MayProfileEnvironment,
    /// Whether location context is injected.
    pub location_aware: bool,
    /// Maximum pinned items.
    pub pinned_limit: i32,
    /// Display order among profiles.
    pub sort_order: i32,
}

/// A profile's home environment — only the kind reaches a client, never
/// container ids or mount details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum MayProfileEnvironment {
    /// Agents run on the host.
    Local,
    /// Agents run inside a container.
    Container,
}

/// One folder in the selected profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayFolder {
    /// Folder id — opaque, echoed back to move or edit it.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Display order within the pinned section.
    pub sort_order: i32,
}

/// The live session's own row — title, pin and placement — present only
/// while the selected profile is the session's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayProfileSession {
    /// The session's display title, once assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Whether it is pinned in the profile.
    pub pinned: bool,
    /// Whether it is archived.
    pub archived: bool,
    /// The folder holding it — `None` is top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
}

/// The profiles surface of one open — a whole view whose `revision` is
/// the identity the open and the listing were read under. A write
/// quoting a stale revision is refused, never merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayProfileView {
    /// The view's identity — minted by the daemon, opaque to clients.
    pub revision: String,
    /// Every profile, in display order.
    pub profiles: Vec<MayProfileRow>,
    /// The profile this view describes.
    pub selected: String,
    /// The profile the live session runs under — `current == selected`
    /// is the only way `session` is populated.
    pub current: String,
    /// The selected profile's folders, in display order.
    pub folders: Vec<MayFolder>,
    /// The session's own row — `None` unless `selected == current`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<MayProfileSession>,
}

/// One write against the profiles surface — every variant names its
/// target inside the view and `EditProfiles` carries the revision it
/// was read under.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayProfileChange {
    /// Create a profile — becomes the selected one.
    CreateProfile {
        /// Its display name.
        name: String,
    },
    /// Rename the selected profile.
    RenameProfile {
        /// The new name.
        name: String,
    },
    /// Set the selected profile's icon.
    SetIcon {
        /// The new icon identifier.
        icon: String,
    },
    /// Toggle location awareness on the selected profile.
    SetLocationAware {
        /// The new flag.
        enabled: bool,
    },
    /// Reorder the selected profile.
    SetProfileOrder {
        /// The new sort order.
        order: i32,
    },
    /// Delete the selected profile — refused while it holds sessions or
    /// is the session's own or a built-in.
    DeleteProfile,
    /// Create a folder on the selected profile.
    CreateFolder {
        /// Its display name.
        name: String,
    },
    /// Rename one folder of the selected profile.
    RenameFolder {
        /// The folder id.
        folder: String,
        /// The new name.
        name: String,
    },
    /// Reorder one folder of the selected profile.
    SetFolderOrder {
        /// The folder id.
        folder: String,
        /// The new sort order.
        order: i32,
    },
    /// Delete one empty folder of the selected profile.
    DeleteFolder {
        /// The folder id.
        folder: String,
    },
    /// Rename the session — selected must be current.
    RenameSession {
        /// The new title.
        title: String,
    },
    /// Pin, unpin or place the session — `folder: None` is top level;
    /// `folder` must belong to the selected (= current) profile.
    PlaceSession {
        /// Pinned or not.
        pinned: bool,
        /// Target folder, or `None` for top level.
        folder: Option<String>,
    },
}

impl std::fmt::Debug for MayProfileChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Names and titles are content — the debug form says which write,
        // never what it writes.
        let kind = match self {
            Self::CreateProfile { .. } => "create_profile",
            Self::RenameProfile { .. } => "rename_profile",
            Self::SetIcon { .. } => "set_icon",
            Self::SetLocationAware { .. } => "set_location_aware",
            Self::SetProfileOrder { .. } => "set_profile_order",
            Self::DeleteProfile => "delete_profile",
            Self::CreateFolder { .. } => "create_folder",
            Self::RenameFolder { .. } => "rename_folder",
            Self::SetFolderOrder { .. } => "set_folder_order",
            Self::DeleteFolder { .. } => "delete_folder",
            Self::RenameSession { .. } => "rename_session",
            Self::PlaceSession { .. } => "place_session",
        };
        f.debug_struct("MayProfileChange")
            .field("kind", &kind)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MachineId, SessionId, SessionState};

    fn peer(title: &str) -> crate::may::MayPeer {
        crate::may::MayPeer {
            id: SessionId::generate(),
            title: title.to_owned(),
            state: SessionState::Active,
            activity: crate::SessionActivity::Idle,
            machine: Some(MachineId::generate()),
            region: Some("us-east-1".to_owned()),
            machine_type: Some("m7i.xlarge".to_owned()),
        }
    }

    #[test]
    fn contact_accepts_only_its_peer_mode_and_answer_shape() {
        let target = peer("build");
        let source = SessionId::generate();
        let request = MayWorkspaceRequest::ContactPeer {
            peer: Box::new(target.clone()),
            mode: crate::may::MayPeerMode::Btw,
            text: "where is it?".to_owned(),
        };
        // mode + peer + answer all match
        assert!(request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Btw,
            sender: source,
            peer: target.id,
            answer: Some("conf/settings.toml".to_owned()),
        }));
        // a message-mode reply never binds to a question
        assert!(!request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Message,
            sender: source,
            peer: target.id,
            answer: None,
        }));
        // an answer for a different peer never binds
        assert!(!request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Btw,
            sender: source,
            peer: SessionId::generate(),
            answer: Some("x".to_owned()),
        }));
        // a question's result must carry the answer
        assert!(!request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Btw,
            sender: source,
            peer: target.id,
            answer: None,
        }));
        // a message's result never echoes an answer
        let message = MayWorkspaceRequest::ContactPeer {
            peer: Box::new(target.clone()),
            mode: crate::may::MayPeerMode::Message,
            text: "done".to_owned(),
        };
        assert!(!message.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Message,
            sender: source,
            peer: target.id,
            answer: Some("leak".to_owned()),
        }));
        // a listing view never answers a contact
        assert!(!request.accepts(&MayWorkspaceView::Peers { peers: vec![] }));
    }

    fn native_peer(title: &str, suspended: bool) -> MayNativePeer {
        MayNativePeer {
            machine: "mac-mini".to_owned(),
            session: "s-1".to_owned(),
            title: title.to_owned(),
            running: false,
            suspended,
        }
    }

    #[test]
    fn native_contact_accepts_only_its_peer_mode_and_answer_shape() {
        let target = native_peer("build", false);
        let request = MayWorkspaceRequest::ContactNativePeer {
            peer: Box::new(target.clone()),
            mode: crate::may::MayPeerMode::Btw,
            text: "where is it?".to_owned(),
        };
        // peer + mode + a nonempty answer bind.
        assert!(request.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(target.clone()),
            mode: crate::may::MayPeerMode::Btw,
            answer: Some("conf/settings.toml".to_owned()),
        }));
        // the wrong peer, wrong channel, or an empty/missing answer do not.
        assert!(!request.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(native_peer("other", false)),
            mode: crate::may::MayPeerMode::Btw,
            answer: Some("conf/settings.toml".to_owned()),
        }));
        assert!(!request.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(target.clone()),
            mode: crate::may::MayPeerMode::Message,
            answer: None,
        }));
        assert!(!request.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(target.clone()),
            mode: crate::may::MayPeerMode::Btw,
            answer: Some("   ".to_owned()),
        }));
        assert!(!request.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(target),
            mode: crate::may::MayPeerMode::Btw,
            answer: None,
        }));
        // A suspended target's request refuses every result.
        let suspended = MayWorkspaceRequest::ContactNativePeer {
            peer: Box::new(native_peer("cold", true)),
            mode: crate::may::MayPeerMode::Message,
            text: "ping".to_owned(),
        };
        assert!(!suspended.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(native_peer("cold", true)),
            mode: crate::may::MayPeerMode::Message,
            answer: None,
        }));
        // A message result never carries an answer.
        let message = MayWorkspaceRequest::ContactNativePeer {
            peer: Box::new(native_peer("build", false)),
            mode: crate::may::MayPeerMode::Message,
            text: "ping".to_owned(),
        };
        assert!(message.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(native_peer("build", false)),
            mode: crate::may::MayPeerMode::Message,
            answer: None,
        }));
        assert!(!message.accepts(&MayWorkspaceView::NativePeerResult {
            peer: Box::new(native_peer("build", false)),
            mode: crate::may::MayPeerMode::Message,
            answer: Some("nope".to_owned()),
        }));
    }

    #[test]
    fn receive_accepts_exactly_its_sender_peer_and_shape() {
        let sender = SessionId::generate();
        let target = SessionId::generate();
        let request = MayWorkspaceRequest::ReceivePeer {
            sender,
            peer: target,
            mode: crate::may::MayPeerMode::Message,
            text: "private".to_owned(),
        };
        assert!(request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Message,
            sender,
            peer: target,
            answer: None,
        }));
        assert!(!request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Message,
            sender: SessionId::generate(),
            peer: target,
            answer: None,
        }));
        assert!(!request.accepts(&MayWorkspaceView::PeerResult {
            mode: crate::may::MayPeerMode::Btw,
            sender,
            peer: target,
            answer: Some("x".to_owned()),
        }));
        // Unknown wire fields are rejected outright.
        let forged = serde_json::json!({
            "kind": "receive_peer",
            "sender": sender,
            "peer": target,
            "mode": "message",
            "text": "hi",
            "extra": true,
        });
        assert!(serde_json::from_value::<MayWorkspaceRequest>(forged).is_err());
    }
}
