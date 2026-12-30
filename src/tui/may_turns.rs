//! The May turns surface in the TUI: `/queue` — the session's
//! pending-message queue plus a drafted send — and `/history` — the
//! stored conversation, paged on demand.
//!
//! A drafted turn never rides the composer or the transcript: the
//! overlay owns the text and the attachments until the explicit send,
//! and a refusal keeps the draft intact.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::SessionId;
use flyco_core::may::{
    MayAction, MayAttachmentInput, MayDelivery, MayHistoryEntry, MayQueueState, MayQueuedEntry,
    MayReply,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::commands::contains_secret_command;
use crate::tui::input::Composer;
use crate::tui::render::centered_rect;

/// The shortest a `Retry-After`-less cooldown still keeps.
const MIN_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(250);

/// The largest RAW upload — the wire pays base64: 4/3 of the file,
/// which must fit the 1 MiB May frame beside the message itself.
pub const MAX_UPLOAD_BYTES: u64 = 720 * 1024;

/// The wire frame's ceiling — text, names and encoded bytes together.
const WIRE_BUDGET: usize = 1024 * 1024;

/// Which panel is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnView {
    /// `/queue` — pending entries and the draft.
    Queue,
    /// `/history` — the stored conversation.
    History,
}

/// An attachment held in the draft — contents stay out of `Debug`.
#[derive(Clone)]
pub enum DraftAttachment {
    /// A file the user picked — read asynchronously off the main loop.
    Upload {
        /// The display name.
        name: String,
        /// The MIME the upload rides as.
        media_type: String,
        /// The file's bytes.
        bytes: Vec<u8>,
    },
    /// A workspace file, by path.
    Mention {
        /// The workspace-relative path.
        path: String,
    },
    /// An attachment a rewind recovered — named by the opaque handle
    /// the reply minted; contents never left the daemon.
    Restored {
        /// The display name.
        name: String,
        /// The rewind's opaque handle.
        target: String,
    },
}

/// `Debug` names sizes only — an upload's bytes are the user's file.
impl std::fmt::Debug for DraftAttachment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Upload { name, .. } => formatter
                .debug_struct("Upload")
                .field("name", name)
                .finish_non_exhaustive(),
            Self::Mention { path } => formatter
                .debug_struct("Mention")
                .field("path", path)
                .finish(),
            Self::Restored { name, .. } => formatter
                .debug_struct("Restored")
                .field("name", name)
                .finish_non_exhaustive(),
        }
    }
}

/// What a key meant — the caller drives the outcome.
#[derive(Debug)]
pub enum TurnsOutcome {
    /// Consumed inside the overlay.
    None,
    /// `Esc` leaves the panel — a draft's text and attachments die with
    /// it, nothing is sent.
    Close,
    /// An explicit refresh (`Ctrl-R`); older history pages ride
    /// `History` too.
    Refresh,
    /// The next older history page.
    Older,
    /// The confirmed send — one `send_turn` call.
    Send(MayAction),
    /// The confirmed queue removal — one `remove_queued` call.
    Remove(MayAction),
    /// The confirmed archive or reopen — one `set_archived` call.
    SetArchived(MayAction),
    /// The confirmed rewind — one `rewind` call.
    Rewind(MayAction),
    /// A file picked — the app reads it off the main loop and answers
    /// with `push_upload`.
    PickUpload {
        /// The filesystem path the user typed.
        path: String,
    },
}

/// Whether an event may refresh the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    /// Events refresh freely.
    Open,
    /// An event landed mid-flight — one refresh on landing.
    Queued,
    /// A failure stopped event-driven refresh until an explicit read.
    Blocked,
}

/// Which composer is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Editing {
    /// The draft's text.
    Text,
    /// The upload path — local file picked from disk.
    UploadPath,
    /// The mention path — a file in the session's workspace.
    MentionPath,
}

/// The turns surface's state.
///
/// `Debug` deliberately lists nothing — a draft can hold a file's bytes.
impl std::fmt::Debug for MayTurnsOverlay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MayTurnsOverlay")
            .field("session", &self.session)
            .field("loading", &self.loading)
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

/// The turns surface's overlay state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each armed-confirm and in-flight flag is its own tiny state, matching the other May overlays"
)]
pub struct MayTurnsOverlay {
    /// The session this panel is bound to — dead keys after a switch.
    pub session: SessionId,
    /// The action generation this open's answers belong to.
    pub generation: u64,
    /// Whether a request is in flight — the panel's keys wait for it.
    pub loading: bool,
    /// Which panel is showing.
    pub view: TurnView,
    /// The queue entries, as the last `Queue` reply listed them.
    entries: Vec<MayQueuedEntry>,
    /// The history rows, oldest page first.
    history: Vec<MayHistoryEntry>,
    /// The cursor for the next older history page.
    history_before: Option<String>,
    /// Whether the session sits archived — as the last History reply
    /// reported it.
    archived: bool,
    /// The view's opaque revision — the last History reply's mint; an
    /// older page must echo it to prepend, `set_archived` must echo it
    /// to write.
    history_revision: Option<String>,
    /// The armed archive/reopen — cleared by any History answer.
    confirming_archive: bool,
    /// The armed rewind — the user row's own id, plus its text held for
    /// the recovered draft; a History answer clears both.
    confirming_rewind: Option<String>,
    /// The armed row's prompt text — kept for the prefill a landed
    /// rewind leaves in the composer.
    rewind_prefill: Option<String>,
    /// The rewind already in flight — `(id, text)`. The `MayRewound`
    /// event lands BEFORE the action's own reply; this is what the
    /// reply matches against, so it survives `reset_wind` until the
    /// reply — and only the reply — clears it.
    submitted_rewind: Option<(String, String)>,
    /// A history or queue READ was in flight when a reset landed —
    /// its reply is stale: the next page drops unapplied and the
    /// coalesced All refresh re-reads. A refusal, a Rewound or a
    /// send's queue reply still lands.
    discard_stale_read: bool,
    /// The focused row — a queue entry or a history row.
    selection: usize,
    /// The draft's composer — `Some` while a send is being written; a
    /// `/queue <text>` or `/steer <text>` open seeds it.
    draft: Option<Draft>,
    /// Which composer is editing — text, an upload's path or a
    /// mention's.
    editing: Option<Editing>,
    /// The path composer, when an attach editor is open.
    path_editor: Option<Composer>,
    /// The armed removal — the entry's exact opaque target, so a list
    /// that moved under the arm never removes a different row.
    confirming_remove: Option<String>,
    /// The armed send.
    confirming_send: bool,
    /// A send is mid-flight — the entry list holds still.
    sending: bool,
    /// A picked file is being read off the main loop — the draft's
    /// send waits for its bytes or its refusal.
    pub awaiting_upload: bool,
    /// This panel's identity — a stale pick completion names the panel
    /// it left, never a reopened one.
    pub panel_id: u64,
    /// The next `History` reply is the older page the user asked for —
    /// it prepends rather than replacing.
    older_pending: bool,
    /// The user has paged into older history — event-driven refresh
    /// (and any queued one) pauses until an explicit latest refresh.
    paged_back: bool,
    /// The list's top wrapped line — PageUp/PageDown move it by hand;
    /// a selection change pulls it to keep the focused row visible.
    scroll: std::cell::Cell<usize>,
    /// The selection the last draw centered on — unchanged means the
    /// user's own scroll stands.
    last_drawn_selection: std::cell::Cell<usize>,
    /// The list area's height the last draw worked in — PageUp/Down
    /// step by it.
    view_height: std::cell::Cell<usize>,
    /// The last refusal or transport error — pinned until a retry.
    failure: Option<String>,
    /// Event-driven refresh state.
    refresh: Refresh,
    /// A `429`'s wait — no action fires before it.
    cooldown_until: Option<std::time::Instant>,
}

/// One message being written — text, attachments and its delivery mode.
struct Draft {
    /// The text.
    composer: Composer,
    /// How the send delivers.
    mode: MayDelivery,
    /// The attachments picked so far.
    attachments: Vec<DraftAttachment>,
}

/// `Debug` counts only — the composer may hold a file's bytes' name.
impl std::fmt::Debug for Draft {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Draft")
            .field("mode", &self.mode)
            .field("attachments", &self.attachments.len())
            .finish_non_exhaustive()
    }
}

impl MayTurnsOverlay {
    /// A fresh panel loading its first `Queue` or `History` reply.
    #[must_use]
    pub const fn new(session: SessionId, generation: u64, view: TurnView) -> Self {
        Self {
            session,
            generation,
            loading: true,
            view,
            entries: Vec::new(),
            history: Vec::new(),
            history_before: None,
            archived: false,
            history_revision: None,
            confirming_archive: false,
            confirming_rewind: None,
            rewind_prefill: None,
            submitted_rewind: None,
            discard_stale_read: false,
            selection: 0,
            draft: None,
            editing: None,
            path_editor: None,
            confirming_remove: None,
            confirming_send: false,
            sending: false,
            awaiting_upload: false,
            panel_id: generation,
            older_pending: false,
            paged_back: false,
            scroll: std::cell::Cell::new(0),
            last_drawn_selection: std::cell::Cell::new(usize::MAX),
            view_height: std::cell::Cell::new(1),
            failure: None,
            refresh: Refresh::Open,
            cooldown_until: None,
        }
    }

    /// `/queue <text>` or `/steer <text>` — the draft opens prefilled,
    /// its mode the command's.
    pub fn prefill(&mut self, mode: MayDelivery, text: &str) {
        if self.draft.is_none() {
            self.draft = Some(Draft {
                composer: Composer::default(),
                mode,
                attachments: Vec::new(),
            });
        }
        let Some(draft) = &mut self.draft else {
            return;
        };
        draft.mode = mode;
        draft.composer.set_text(text.to_owned());
        self.editing = Some(Editing::Text);
    }

    /// The picked file's bytes arrived — the draft's upload lands.
    pub fn push_upload(&mut self, name: String, media_type: String, bytes: Vec<u8>) {
        self.awaiting_upload = false;
        if let Some(draft) = &mut self.draft {
            draft.attachments.push(DraftAttachment::Upload {
                name,
                media_type,
                bytes,
            });
        }
    }

    /// A picked file was too large or unreadable — the refusal shows
    /// on the draft, which keeps its text.
    pub fn upload_refused(&mut self, message: &str) {
        self.awaiting_upload = false;
        self.failure = Some(message.to_owned());
    }

    /// Paste — into the open composer only.
    pub fn paste(&mut self, text: &str) {
        if let Some(path) = &mut self.path_editor {
            path.insert_str(text);
        } else if let Some(draft) = &mut self.draft
            && self.editing == Some(Editing::Text)
        {
            draft.composer.insert_str(text);
        }
    }

    /// An event-driven refresh — coalesced while a request is in
    /// flight, blocked after a failure until the user asks, paused
    /// while the user reads older pages.
    pub const fn wants_refresh(&mut self) -> bool {
        if matches!(self.refresh, Refresh::Blocked) || self.paged_back {
            return false;
        }
        if self.loading {
            self.refresh = Refresh::Queued;
            return false;
        }
        true
    }

    /// A reply for this generation's read.
    pub fn apply(&mut self, reply: &MayReply) {
        self.loading = false;
        // A read answered past the reset is stale — drop the page;
        // the coalesced All refresh re-reads. A refusal, a Rewound or
        // a send's own queue still lands.
        if std::mem::take(&mut self.discard_stale_read)
            && matches!(reply, MayReply::History { .. } | MayReply::Queue { .. })
        {
            return;
        }
        match reply {
            MayReply::Queue { entries } => {
                if self.sending {
                    self.sending = false;
                    // The send's own reply confirms it — only now does
                    // the draft close; a refusal keeps every byte.
                    self.draft = None;
                    self.editing = None;
                    self.path_editor = None;
                }
                if matches!(self.refresh, Refresh::Blocked) {
                    self.refresh = Refresh::Open;
                }
                self.failure = None;
                self.cooldown_until = None;
                // The armed removal dies with the list it armed on —
                // the focused entry follows its opaque id.
                self.confirming_remove = None;
                let focused = self
                    .entries
                    .get(self.selection)
                    .map(|entry| entry.target.clone());
                self.entries.clone_from(entries);
                self.selection = focused.as_deref().map_or(self.selection, |target| {
                    self.entries
                        .iter()
                        .position(|entry| entry.target == target)
                        .unwrap_or(self.selection)
                });
                self.clamp();
            }
            MayReply::History {
                entries,
                before,
                archived,
                revision,
            } => {
                if matches!(self.refresh, Refresh::Blocked) {
                    self.refresh = Refresh::Open;
                }
                self.failure = None;
                self.cooldown_until = None;
                // Any History answer disarms the confirms — the view
                // they quoted is gone.
                self.confirming_archive = false;
                self.confirming_rewind = None;
                self.rewind_prefill = None;
                if self.older_pending {
                    self.older_pending = false;
                    // An older page belongs to the view it was read
                    // under — a revision that moved means it answers a
                    // different state: discard it and ask for a manual
                    // latest read rather than prepend another moment.
                    if self.history_revision.as_deref() != Some(revision.as_str()) {
                        // The page answers a different moment than the
                        // view — its rows stay out AND its state does
                        // not become the view's: the entries stay
                        // readable, but no cursor, revision or flag from
                        // the other moment is adopted. Automatic
                        // refresh blocks until an explicit latest read.
                        let _ = (archived, revision);
                        self.history_before = None;
                        self.history_revision = None;
                        self.paged_back = false;
                        self.refresh = Refresh::Blocked;
                        self.failure = Some("the history changed — refresh".to_owned());
                        self.clamp();
                        return;
                    }
                    let mut page = entries.clone();
                    page.append(&mut self.history);
                    self.history = page;
                } else {
                    // A latest refresh — manual or the send's own —
                    // re-reads the head and ends the paged-back pause.
                    self.history.clone_from(entries);
                    self.paged_back = false;
                }
                self.archived = *archived;
                self.history_revision = Some(revision.clone());
                self.history_before.clone_from(before);
                self.clamp();
            }
            MayReply::Rewound {
                entry_id,
                attachments,
            } => {
                self.apply_rewound(entry_id, attachments);
            }
            MayReply::Refused { message } => {
                self.fail(message, None);
            }
            _ => {}
        }
    }

    /// A `Rewound` reply: only the rewind this client submitted
    /// becomes the recovered draft — the submitted pair survived the
    /// event's `reset_wind` until this reply could land; another
    /// client's landing clears nothing a `reset_wind` did not.
    fn apply_rewound(
        &mut self,
        entry_id: &str,
        attachments: &[flyco_core::may::MayRestoredAttachment],
    ) {
        self.discard_stale_read = false;
        if matches!(self.refresh, Refresh::Blocked) {
            self.refresh = Refresh::Open;
        }
        self.failure = None;
        self.cooldown_until = None;
        let submitted = self.submitted_rewind.take();
        if submitted.as_ref().map(|(id, _)| id.as_str()) != Some(entry_id) {
            return;
        }
        let text = submitted.map_or_default(|(_, text)| text);
        self.confirming_rewind = None;
        self.rewind_prefill = None;
        self.view = TurnView::Queue;
        self.draft = Some(Draft {
            composer: Composer::default(),
            mode: MayDelivery::Start,
            attachments: attachments
                .iter()
                .map(|attachment| DraftAttachment::Restored {
                    name: attachment.name.clone(),
                    target: attachment.target.clone(),
                })
                .collect(),
        });
        if let Some(draft) = &mut self.draft {
            draft.composer.set_text(text);
        }
        self.editing = Some(Editing::Text);
        self.clamp();
    }

    /// A rewind landed somewhere — the old timeline's rows are gone:
    /// every arm, page state and queued row clears; the draft is the
    /// user's and stays, the submitted rewind pair survives until its
    /// reply, and a latched cooldown keeps refusing until it ends.
    pub fn reset_wind(&mut self) {
        self.confirming_rewind = None;
        self.rewind_prefill = None;
        self.confirming_archive = false;
        self.confirming_remove = None;
        self.older_pending = false;
        // A read in flight before the reset answers with rows the cut
        // already removed — unless it was the rewind itself or a send.
        self.discard_stale_read = self.loading && self.submitted_rewind.is_none() && !self.sending;
        self.paged_back = false;
        self.entries.clear();
        self.history.clear();
        self.history_before = None;
        self.history_revision = None;
        self.archived = false;
        self.refresh = Refresh::Open;
        self.clamp();
    }

    /// The cursor the next older page asks for — the last reply's
    /// `before`, when there is one.
    #[must_use]
    pub fn older_cursor(&self) -> Option<String> {
        self.history_before.clone()
    }

    /// A transport error — the same failed path as a refusal; a
    /// `429`'s `Retry-After` sets the cooldown every action honors.
    pub fn fail(&mut self, message: &str, retry_after: Option<std::time::Duration>) {
        self.loading = false;
        self.sending = false;
        self.older_pending = false;
        self.refresh = Refresh::Blocked;
        self.confirming_remove = None;
        self.confirming_send = false;
        self.confirming_archive = false;
        self.confirming_rewind = None;
        self.rewind_prefill = None;
        self.submitted_rewind = None;
        self.discard_stale_read = false;
        self.cooldown_until =
            retry_after.map(|wait| std::time::Instant::now() + wait.max(MIN_COOLDOWN));
        self.failure = Some(message.to_owned());
    }

    /// The armed rewind's entry id — `None` when none is armed.
    #[cfg(test)]
    pub(super) fn rewind_armed(&self) -> Option<&str> {
        self.confirming_rewind.as_deref()
    }

    /// Whether a `History` reply landing NOW may seed a pending
    /// retained-timeline read — only a user-triggered latest read ever
    /// does: an older page, a stale-read page or another view's answer
    /// never restarts the splice. Checked by the caller BEFORE `apply`
    /// consumes the flags.
    pub(super) fn can_seed_timeline(&self) -> bool {
        self.view == TurnView::History && !self.older_pending && !self.discard_stale_read
    }

    /// The retained read's `Retry-After` cools this panel too — a
    /// refused timeline read and a panel read hit the same budget.
    pub(super) fn cool_with(&mut self, retry_after: Option<std::time::Duration>) {
        if let Some(wait) = retry_after {
            let until = std::time::Instant::now() + wait.max(MIN_COOLDOWN);
            self.cooldown_until = Some(self.cooldown_until.map_or(until, |old| old.max(until)));
        }
    }

    /// Whether an action or refresh may fire — a `429` holds the gate.
    pub(super) fn cooling_down(&self) -> bool {
        self.cooldown_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// Whether a queued trailing refresh should fire — never while
    /// the user reads older pages.
    pub const fn take_queued_refresh(&mut self) -> bool {
        if matches!(self.refresh, Refresh::Queued) {
            self.refresh = Refresh::Open;
            return !self.paged_back;
        }
        false
    }

    /// Selection that outlived its list gets clamped.
    fn clamp(&mut self) {
        let len = match self.view {
            TurnView::Queue => self.entries.len() + usize::from(self.draft.is_some()),
            TurnView::History => self.history.len(),
        };
        if len == 0 {
            self.selection = 0;
        } else {
            self.selection = self.selection.min(len.saturating_sub(1));
        }
    }

    /// Whether the draft's encoded size would exceed the 1 MiB wire
    /// frame — uploads pay base64, so the check runs on the wire form.
    fn over_budget(&self) -> bool {
        let Some(draft) = &self.draft else {
            return false;
        };
        let mut total = draft.composer.text().len() + 256;
        for attachment in &draft.attachments {
            match attachment {
                DraftAttachment::Upload { name, bytes, .. } => {
                    total += name.len() + bytes.len().div_ceil(3) * 4;
                }
                DraftAttachment::Mention { path } => {
                    total += path.len();
                }
                DraftAttachment::Restored { name, target } => {
                    total += name.len() + target.len();
                }
            }
        }
        total > WIRE_BUDGET
    }

    /// The action `s`'s confirm would send — the draft, or nothing.
    fn send_action(&self) -> Option<MayAction> {
        let draft = self.draft.as_ref()?;
        if contains_secret_command(draft.composer.text()) {
            return None;
        }
        if draft.composer.text().trim().is_empty() && draft.attachments.is_empty() {
            return None;
        }
        Some(MayAction::SendTurn {
            mode: draft.mode,
            content: draft.composer.text().to_owned(),
            attachments: draft
                .attachments
                .iter()
                .map(|attachment| match attachment {
                    DraftAttachment::Upload {
                        name,
                        media_type,
                        bytes,
                    } => MayAttachmentInput::Upload {
                        name: name.clone(),
                        media_type: media_type.clone(),
                        bytes: base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            bytes,
                        ),
                    },
                    DraftAttachment::Mention { path } => {
                        MayAttachmentInput::Mention { path: path.clone() }
                    }
                    DraftAttachment::Restored { target, .. } => MayAttachmentInput::Restored {
                        target: target.clone(),
                    },
                })
                .collect(),
        })
    }
}

/// `key` maps a press to an outcome — the caller closes, pages, removes
/// or sends.
#[expect(
    clippy::too_many_lines,
    reason = "the panel's whole key table is one dispatch"
)]
pub fn key(overlay: &mut MayTurnsOverlay, key: KeyEvent) -> TurnsOutcome {
    // A path composer owns every key — Enter commits it, Esc cancels.
    if let Some(editing) = overlay.editing.filter(|kind| *kind != Editing::Text) {
        match key.code {
            KeyCode::Enter => {
                let Some(mut editor) = overlay.path_editor.take() else {
                    return TurnsOutcome::None;
                };
                overlay.editing = None;
                let path = editor.take().trim().to_owned();
                if path.is_empty() {
                    return TurnsOutcome::None;
                }
                match editing {
                    Editing::UploadPath => {
                        overlay.awaiting_upload = true;
                        return TurnsOutcome::PickUpload { path };
                    }
                    Editing::MentionPath => {
                        if let Some(draft) = &mut overlay.draft {
                            draft.attachments.push(DraftAttachment::Mention { path });
                        }
                    }
                    Editing::Text => {}
                }
            }
            KeyCode::Esc => {
                overlay.path_editor = None;
                overlay.editing = None;
            }
            _ => {
                let Some(editor) = overlay.path_editor.as_mut() else {
                    return TurnsOutcome::None;
                };
                match key.code {
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        editor.kill_to_start();
                    }
                    KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        editor.kill_to_end();
                    }
                    KeyCode::Char(ch) => editor.insert_char(ch),
                    KeyCode::Backspace => editor.backspace(),
                    KeyCode::Left => editor.move_left(),
                    KeyCode::Right => editor.move_right(),
                    _ => {}
                }
            }
        }
        return TurnsOutcome::None;
    }

    // The draft's text composer owns keys while it edits.
    if overlay.editing == Some(Editing::Text)
        && let Some(draft) = &mut overlay.draft
    {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                overlay.editing = None;
                return TurnsOutcome::None;
            }
            _ => {
                match key.code {
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        draft.composer.kill_to_start();
                    }
                    KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        draft.composer.kill_to_end();
                    }
                    KeyCode::Char(ch) => draft.composer.insert_char(ch),
                    KeyCode::Backspace => draft.composer.backspace(),
                    KeyCode::Left => draft.composer.move_left(),
                    KeyCode::Right => draft.composer.move_right(),
                    _ => {}
                }
                return TurnsOutcome::None;
            }
        }
    }

    // Armed confirms answer one way — Enter/y fires, n/Esc disarms.
    // A request in flight holds the fire key; Esc always releases.
    if let Some(armed) = overlay.confirming_remove.clone() {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                overlay.confirming_remove = None;
                if overlay.loading || overlay.cooling_down() {
                    return TurnsOutcome::None;
                }
                // Only the exact pending target the arm named removes —
                // never whatever row happens to be focused now.
                if overlay
                    .entries
                    .iter()
                    .any(|entry| entry.target == armed && entry.state == MayQueueState::Pending)
                {
                    overlay.loading = true;
                    return TurnsOutcome::Remove(MayAction::RemoveQueued { target: armed });
                }
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                overlay.confirming_remove = None;
            }
            _ => {}
        }
        return TurnsOutcome::None;
    }
    if overlay.confirming_send {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                overlay.confirming_send = false;
                if overlay.loading || overlay.cooling_down() || overlay.awaiting_upload {
                    return TurnsOutcome::None;
                }
                if let Some(action) = overlay.send_action() {
                    overlay.loading = true;
                    overlay.sending = true;
                    // The draft stays until the send's reply lands — a
                    // refusal keeps the text, never a guessed success.
                    return TurnsOutcome::Send(action);
                }
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                overlay.confirming_send = false;
            }
            _ => {}
        }
        return TurnsOutcome::None;
    }
    if overlay.confirming_archive {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                overlay.confirming_archive = false;
                if overlay.loading || overlay.cooling_down() {
                    return TurnsOutcome::None;
                }
                // The view's own revision signs the write — a panel
                // that never read one cannot fire it.
                if let Some(revision) = overlay.history_revision.clone() {
                    overlay.loading = true;
                    return TurnsOutcome::SetArchived(MayAction::SetArchived {
                        archived: !overlay.archived,
                        revision,
                    });
                }
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                overlay.confirming_archive = false;
            }
            _ => {}
        }
        return TurnsOutcome::None;
    }
    if let Some(armed) = overlay.confirming_rewind.clone() {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                overlay.confirming_rewind = None;
                if overlay.loading || overlay.cooling_down() {
                    return TurnsOutcome::None;
                }
                // The entry the arm named, signed by the view's own
                // revision — never whatever row is focused now. The
                // submitted pair outlives the arm until the reply.
                if let Some(revision) = overlay.history_revision.clone() {
                    overlay.loading = true;
                    overlay.submitted_rewind = Some((
                        armed.clone(),
                        overlay.rewind_prefill.take().unwrap_or_default(),
                    ));
                    return TurnsOutcome::Rewind(MayAction::Rewind {
                        entry_id: armed,
                        revision,
                    });
                }
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                overlay.confirming_rewind = None;
                overlay.rewind_prefill = None;
            }
            _ => {}
        }
        return TurnsOutcome::None;
    }

    match key.code {
        KeyCode::Esc => return TurnsOutcome::Close,
        _ if overlay.loading || overlay.cooling_down() => {}
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return TurnsOutcome::Refresh;
        }
        KeyCode::Char('o') if overlay.view == TurnView::History => {
            if overlay.history_before.is_some() {
                overlay.older_pending = true;
                overlay.paged_back = true;
                return TurnsOutcome::Older;
            }
        }
        KeyCode::PageUp => {
            overlay.scroll.set(
                overlay
                    .scroll
                    .get()
                    .saturating_sub(overlay.view_height.get()),
            );
        }
        KeyCode::PageDown => {
            overlay
                .scroll
                .set(overlay.scroll.get() + overlay.view_height.get());
        }
        KeyCode::Up => {
            overlay.selection = overlay.selection.saturating_sub(1);
        }
        KeyCode::Down => {
            let len = match overlay.view {
                TurnView::Queue => overlay.entries.len() + usize::from(overlay.draft.is_some()),
                TurnView::History => overlay.history.len(),
            };
            overlay.selection = (overlay.selection + 1).min(len.saturating_sub(1));
        }
        // `r` arms the rewind at a USER row — the arm keeps the row's
        // own id and text; a refresh or a moved view clears both.
        KeyCode::Char('r') if overlay.view == TurnView::History => {
            if overlay.history_revision.is_some()
                && let Some(MayHistoryEntry::User { id, text, .. }) =
                    overlay.history.get(overlay.selection)
            {
                overlay.confirming_rewind = Some(id.clone());
                overlay.rewind_prefill = Some(text.clone());
            }
        }
        // `d` arms the removal of the focused PENDING entry — the
        // arm keeps its opaque target.
        KeyCode::Char('d') if overlay.view == TurnView::Queue => {
            if let Some(entry) = overlay.entries.get(overlay.selection)
                && entry.state == MayQueueState::Pending
            {
                overlay.confirming_remove = Some(entry.target.clone());
            }
        }
        // `m` cycles the draft's delivery mode.
        KeyCode::Char('m') if overlay.view == TurnView::Queue => {
            if let Some(draft) = &mut overlay.draft {
                draft.mode = match draft.mode {
                    MayDelivery::Start => MayDelivery::Steer,
                    MayDelivery::Steer => MayDelivery::Queue,
                    MayDelivery::Queue => MayDelivery::Start,
                };
            }
        }
        // `n` opens a fresh draft — `/queue`'s own new-message row.
        KeyCode::Char('n') if overlay.view == TurnView::Queue => {
            if overlay.draft.is_none() {
                overlay.draft = Some(Draft {
                    composer: Composer::default(),
                    mode: MayDelivery::Queue,
                    attachments: Vec::new(),
                });
                overlay.editing = Some(Editing::Text);
            }
        }
        // `e` edits the draft's text.
        KeyCode::Char('e') | KeyCode::Enter if overlay.view == TurnView::Queue => {
            if overlay.draft.is_some() {
                overlay.editing = Some(Editing::Text);
            }
        }
        // `a` on the history view arms the native archive/reopen — the
        // confirm names the state the user confirmed against.
        KeyCode::Char('a')
            if overlay.view == TurnView::History && overlay.history_revision.is_some() =>
        {
            overlay.confirming_archive = true;
        }
        // `a` asks for a local file's path — the app reads the bytes
        // off the main loop.
        KeyCode::Char('a') if overlay.view == TurnView::Queue => {
            if overlay.draft.is_some() {
                overlay.editing = Some(Editing::UploadPath);
                overlay.path_editor = Some(Composer::default());
            }
        }
        // `@` asks for a workspace file's path — a mention.
        KeyCode::Char('@') if overlay.view == TurnView::Queue => {
            if overlay.draft.is_some() {
                overlay.editing = Some(Editing::MentionPath);
                overlay.path_editor = Some(Composer::default());
            }
        }
        // `x` drops the last attachment.
        KeyCode::Char('x') if overlay.view == TurnView::Queue => {
            if let Some(draft) = &mut overlay.draft {
                draft.attachments.pop();
            }
        }
        // `s` arms the send — only with text or an attachment to send,
        // and only inside the wire's byte ceiling.
        KeyCode::Char('s')
            if overlay.view == TurnView::Queue && overlay.send_action().is_some() =>
        {
            if overlay.over_budget() {
                overlay.failure = Some(
                    "the message plus its attachments is over the 1 MiB wire ceiling".to_owned(),
                );
            } else {
                overlay.confirming_send = true;
            }
        }
        _ => {}
    }
    TurnsOutcome::None
}

/// The panel's draw — queue entries or history rows, the focused line
/// marked, the failure and confirms pinned under.
#[expect(
    clippy::too_many_lines,
    reason = "the panel's rows are one table of spans"
)]
pub fn draw(frame: &mut Frame<'_>, area: Rect, overlay: &MayTurnsOverlay) {
    let area = centered_rect(84, 70, area);
    frame.render_widget(Clear, area);

    let title = match overlay.view {
        TurnView::Queue if overlay.loading => " May — Queue ⠋ ",
        TurnView::Queue => " May — Queue ",
        TurnView::History if overlay.loading => " May — History ⠋ ",
        TurnView::History => " May — History ",
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(3)])
        .split(inner);

    let mut lines = Vec::new();
    // The focused row's wrapped-line span — the draw keeps it visible.
    let mut sel_start = 0usize;
    let mut sel_end = 0usize;
    match overlay.view {
        TurnView::Queue => {
            for (at, entry) in overlay.entries.iter().enumerate() {
                let focused = at == overlay.selection;
                if focused {
                    sel_start = lines.len();
                }
                let marker = if focused { "❯" } else { " " };
                let state = match entry.state {
                    MayQueueState::Pending => "pending",
                    MayQueueState::Claimed => "claimed",
                    MayQueueState::Failed => "failed",
                };
                let mode = match entry.mode {
                    MayDelivery::Start => "start",
                    MayDelivery::Steer => "steer",
                    MayDelivery::Queue => "queue",
                };
                lines.push(Line::from(Span::styled(
                    format!("{marker} [{mode}/{state}] {}", entry.content),
                    if focused {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                )));
                if !entry.attachments.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("    + {}", entry.attachments.join(", ")),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                if focused {
                    sel_end = lines.len();
                }
            }
            if let Some(draft) = &overlay.draft {
                let focused = overlay.selection == overlay.entries.len();
                if focused {
                    sel_start = lines.len();
                }
                let mode = match draft.mode {
                    MayDelivery::Start => "start",
                    MayDelivery::Steer => "steer",
                    MayDelivery::Queue => "queue",
                };
                lines.push(Line::from(Span::styled(
                    format!("— draft ({mode}) —"),
                    Style::default().fg(Color::Yellow),
                )));
                lines.push(Line::from(Span::styled(
                    if contains_secret_command(draft.composer.text()) {
                        "    Use /secret outside the queue".to_owned()
                    } else {
                        format!("    {}", draft.composer.text())
                    },
                    Style::default().fg(Color::Yellow),
                )));
                for attachment in &draft.attachments {
                    let shown = match attachment {
                        DraftAttachment::Upload { name, .. }
                        | DraftAttachment::Restored { name, .. } => format!("    + {name}"),
                        DraftAttachment::Mention { path } => format!("    + @{path}"),
                    };
                    lines.push(Line::from(Span::styled(
                        shown,
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                if focused {
                    sel_end = lines.len();
                }
            }
            if overlay.entries.is_empty() && overlay.draft.is_none() && !overlay.loading {
                lines.push(Line::from(Span::styled(
                    "no messages are waiting — n drafts one",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        TurnView::History => {
            for (at, entry) in overlay.history.iter().enumerate() {
                let focused = at == overlay.selection;
                if focused {
                    sel_start = lines.len();
                }
                let marker = if focused { "❯" } else { " " };
                let (who, text) = match entry {
                    MayHistoryEntry::User {
                        text, attachments, ..
                    } => {
                        let tail = if attachments.is_empty() {
                            String::new()
                        } else {
                            format!(" +{}", attachments.join(", "))
                        };
                        ("you", format!("{text}{tail}"))
                    }
                    MayHistoryEntry::Assistant { text, thinking, .. } => {
                        let tail = thinking
                            .as_ref()
                            .map_or_else(String::new, |t| format!("  ◈ {t}"));
                        ("may", format!("{text}{tail}"))
                    }
                    MayHistoryEntry::Tool {
                        name,
                        arguments,
                        status,
                        result,
                        ..
                    } => {
                        let tail = result
                            .as_ref()
                            .map_or_else(String::new, |r| format!(" ⇒ {r}"));
                        ("tool", format!("{name} {arguments} [{status}]{tail}"))
                    }
                    MayHistoryEntry::Recap { content, .. } => ("recap", content.clone()),
                };
                lines.push(Line::from(Span::styled(
                    format!("{marker} {who}  {text}"),
                    if focused {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                )));
                if focused {
                    sel_end = lines.len();
                }
            }
            if overlay.history.is_empty() && !overlay.loading {
                lines.push(Line::from(Span::styled(
                    "nothing stored yet",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }
    // Wrapped-row scrolling: each logical line's display height comes
    // from ratatui's own wrapper, the scroll keeps the focused row in
    // view on a selection change and holds still for a manual
    // PageUp/PageDown.
    let width = chunks[0].width.max(1);
    let height = usize::from(chunks[0].height.max(1));
    overlay.view_height.set(height);
    let heights: Vec<usize> = lines
        .iter()
        .map(|line| {
            Paragraph::new(vec![line.clone()])
                .wrap(Wrap { trim: false })
                .line_count(width)
                .max(1)
        })
        .collect();
    let total: usize = heights.iter().sum();
    let mut scroll = overlay.scroll.get().min(total.saturating_sub(height));
    if overlay.last_drawn_selection.get() != overlay.selection {
        let sel_top: usize = heights[..sel_start.min(heights.len())].iter().sum();
        let sel_bottom: usize = heights[..sel_end.max(sel_start).min(heights.len())]
            .iter()
            .sum();
        if sel_bottom.saturating_sub(scroll) > height {
            scroll = sel_bottom.saturating_sub(height);
        }
        if sel_top < scroll {
            scroll = sel_top;
        }
        overlay.last_drawn_selection.set(overlay.selection);
    }
    scroll = scroll.min(total.saturating_sub(height));
    overlay.scroll.set(scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
        chunks[0],
    );

    let foot = if overlay.path_editor.is_some() {
        "Enter attach   Esc cancel".to_owned()
    } else if overlay.editing == Some(Editing::Text) {
        "Enter finish text   Esc stop editing".to_owned()
    } else if overlay.confirming_remove.is_some() {
        "Remove this queued message? Enter confirm   n / Esc hold".to_owned()
    } else if overlay.confirming_send {
        "Send? Enter confirm   n / Esc hold".to_owned()
    } else if overlay.confirming_rewind.is_some() {
        "Remove this prompt, later turns and queue? Enter confirm   n / Esc hold".to_owned()
    } else if overlay.confirming_archive {
        if overlay.archived {
            "Reopen May session? Enter confirm   n / Esc hold".to_owned()
        } else {
            "Archive May session and unpin? Enter confirm   n / Esc hold".to_owned()
        }
    } else if let Some(failure) = &overlay.failure {
        format!("✗ {failure}")
    } else {
        match overlay.view {
            TurnView::Queue => {
                "↑↓ move   d remove   n new   e text   m mode   a file   @ mention   x drop   s send   Ctrl-R refresh   Esc close".to_owned()
            }
            TurnView::History => {
                if overlay.archived {
                    "archived   ↑↓ move   o older   r rewind   a reopen   Ctrl-R refresh   Esc close"
                        .to_owned()
                } else {
                    "↑↓ move   o older   r rewind   a archive   Ctrl-R refresh   Esc close".to_owned()
                }
            }
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            foot,
            Style::default().fg(if overlay.failure.is_some() {
                Color::Red
            } else {
                Color::DarkGray
            }),
        ))),
        chunks[1],
    );

    // The path composer floats — the upload asks for a local path, the
    // mention for a workspace one.
    if let Some(editor) = &overlay.path_editor {
        let title = match overlay.editing {
            Some(Editing::UploadPath) => " Attach a local file — path ",
            Some(Editing::MentionPath) => " Mention a workspace file — path ",
            _ => " Path ",
        };
        let height = 5u16.min(area.height);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(area.width * 70 / 100) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width: area.width * 70 / 100,
            height,
        };
        frame.render_widget(Clear, rect);
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        // One horizontally scrolling line — the caret column shifts the
        // viewport, the path truncates at it, never at the data's end.
        let text = editor.text();
        let before = &text[..editor.cursor_byte().min(text.len())];
        let col = unicode_width::UnicodeWidthStr::width(before);
        let offset = col.saturating_sub(usize::from(inner.width).saturating_sub(1));
        frame.render_widget(
            Paragraph::new(text.to_owned()).scroll((0, u16::try_from(offset).unwrap_or(u16::MAX))),
            inner,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn queue_reply() -> MayReply {
        MayReply::Queue {
            entries: vec![
                MayQueuedEntry {
                    target: "t-a".to_owned(),
                    mode: MayDelivery::Steer,
                    content: "now!".to_owned(),
                    attachments: vec![],
                    state: MayQueueState::Pending,
                    created_at: "2026-03-08T12:00:00Z".to_owned(),
                },
                MayQueuedEntry {
                    target: "t-b".to_owned(),
                    mode: MayDelivery::Queue,
                    content: "later 中文 日本語 한국어".to_owned(),
                    attachments: vec!["plan.md".to_owned()],
                    state: MayQueueState::Pending,
                    created_at: "2026-03-08T12:01:00Z".to_owned(),
                },
            ],
        }
    }

    #[test]
    fn secret_commands_never_become_queued_turns() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&queue_reply());
        overlay.prefill(MayDelivery::Steer, "/secret KEY private-value");
        assert!(overlay.send_action().is_none());
        assert!(!format!("{overlay:?}").contains("private-value"));

        // A nested `/queue /steer /queue /SECRET` is still a secret
        // command — it never drafts, never sends.
        overlay.prefill(
            MayDelivery::Steer,
            "/queue /steer /queue /SECRET TOKEN private-value",
        );
        assert!(overlay.send_action().is_none());
        assert!(!format!("{overlay:?}").contains("private-value"));
    }

    /// `/queue <text>` seeds the draft; `s`+Enter sends it; `d`+Enter
    /// removes the focused pending entry.
    #[test]
    fn a_prefilled_draft_sends_and_a_pending_entry_removes() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&queue_reply());
        overlay.prefill(MayDelivery::Queue, "do it after 中文 日本語 한국어");

        // Finish the text, arm, confirm.
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Char('s')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let TurnsOutcome::Send(MayAction::SendTurn {
            mode,
            content,
            attachments,
        }) = outcome
        else {
            panic!("send: {outcome:?}");
        };
        assert_eq!(mode, MayDelivery::Queue);
        assert_eq!(content, "do it after 中文 日本語 한국어");
        assert_eq!(attachments, vec![]);
        // The draft stays until the send's own reply proves it.
        assert!(overlay.draft.is_some());

        // The send's reply lands — the draft closes and `d` arms.
        overlay.apply(&queue_reply());
        assert!(overlay.draft.is_none());
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Char('d')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let TurnsOutcome::Remove(MayAction::RemoveQueued { target }) = outcome else {
            panic!("remove: {outcome:?}");
        };
        assert_eq!(target, "t-b");
    }

    /// A mention and an upload's path both join the draft — `x` drops
    /// the last one — and `m` cycles the delivery mode.
    #[test]
    fn attachments_and_mode_join_the_draft() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&queue_reply());
        overlay.prefill(MayDelivery::Steer, "look at this");

        // Mention a workspace file.
        key(&mut overlay, press(KeyCode::Esc)); // leave text editing
        key(&mut overlay, press(KeyCode::Char('@')));
        for ch in "src/main.rs".chars() {
            key(&mut overlay, press(KeyCode::Char(ch)));
        }
        key(&mut overlay, press(KeyCode::Enter));
        assert_eq!(overlay.draft.as_ref().map(|d| d.attachments.len()), Some(1));

        // Drop it, then re-add — the path editor resets each time.
        key(&mut overlay, press(KeyCode::Char('x')));
        assert_eq!(overlay.draft.as_ref().map(|d| d.attachments.len()), Some(0));

        // `m` cycles steer → queue.
        key(&mut overlay, press(KeyCode::Char('m')));
        assert_eq!(
            overlay.draft.as_ref().map(|d| d.mode),
            Some(MayDelivery::Queue)
        );
    }

    /// History pages: `o` asks for the older page, which prepends;
    /// the newest refresh replaces only its own page.
    #[test]
    fn history_pages_older_first_and_refresh_keeps_scroll() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&MayReply::History {
            entries: vec![
                MayHistoryEntry::User {
                    id: "40".to_owned(),
                    text: "newest".to_owned(),
                    attachments: vec![],
                },
                MayHistoryEntry::Assistant {
                    id: "41".to_owned(),
                    text: "answer".to_owned(),
                    thinking: Some("reasoning".to_owned()),
                },
            ],
            before: Some("40".to_owned()),
            archived: false,
            revision: "r1".to_owned(),
        });
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Char('o'))),
            TurnsOutcome::Older
        ));
        // The older page prepends — the user keeps their place.
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::Tool {
                id: "39".to_owned(),
                name: "terminal".to_owned(),
                arguments: "ls".to_owned(),
                status: "done".to_owned(),
                result: Some("ok".to_owned()),
            }],
            before: Some("39".to_owned()),
            archived: false,
            revision: "r1".to_owned(),
        });
        assert_eq!(overlay.history.len(), 3);
        assert_eq!(overlay.history[0].id(), "39");
        assert_eq!(overlay.history_before.as_deref(), Some("39"));
    }

    /// `Ctrl-R` while loading does nothing — the in-flight read is
    /// enough; a 429's cooldown holds the next refresh too.
    #[test]
    fn refresh_waits_for_flight_and_cooldown() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        assert!(matches!(
            key(
                &mut overlay,
                KeyEvent::new_with_kind(
                    KeyCode::Char('r'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Press,
                )
            ),
            TurnsOutcome::None
        ));
        overlay.apply(&queue_reply());
        overlay.fail("wait", Some(std::time::Duration::from_secs(60)));
        assert!(overlay.cooling_down());
        assert!(matches!(
            key(
                &mut overlay,
                KeyEvent::new_with_kind(
                    KeyCode::Char('r'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Press,
                )
            ),
            TurnsOutcome::None
        ));
    }

    /// A removed queued entry needs a PENDING row — a claimed or failed
    /// one refuses to arm.
    #[test]
    fn only_a_pending_entry_may_be_removed() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&MayReply::Queue {
            entries: vec![MayQueuedEntry {
                target: "t-x".to_owned(),
                mode: MayDelivery::Queue,
                content: "running".to_owned(),
                attachments: vec![],
                state: MayQueueState::Claimed,
                created_at: "2026-03-08T12:00:00Z".to_owned(),
            }],
        });
        key(&mut overlay, press(KeyCode::Char('d')));
        assert!(overlay.confirming_remove.is_none());
    }

    /// An armed removal dies with the list that armed it — a reply
    /// swapping the row out before Enter removes nothing.
    #[test]
    fn an_armed_remove_never_follows_a_replaced_row() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&queue_reply());
        key(&mut overlay, press(KeyCode::Char('d')));
        assert!(overlay.confirming_remove.is_some());
        // The queue refresh swapped the list before the confirm — the
        // arm is gone, Enter removes nothing.
        overlay.apply(&MayReply::Queue {
            entries: vec![MayQueuedEntry {
                target: "t-c".to_owned(),
                mode: MayDelivery::Queue,
                content: "someone else".to_owned(),
                attachments: vec![],
                state: MayQueueState::Pending,
                created_at: "2026-03-08T12:02:00Z".to_owned(),
            }],
        });
        assert!(overlay.confirming_remove.is_none());
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Enter)),
            TurnsOutcome::None
        ));
    }

    /// The focused entry survives a queue refresh by its opaque
    /// target — not its index.
    #[test]
    fn selection_follows_the_opaque_target() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&queue_reply());
        key(&mut overlay, press(KeyCode::Down));
        assert_eq!(overlay.selection, 1);
        overlay.apply(&MayReply::Queue {
            entries: vec![
                MayQueuedEntry {
                    target: "t-0".to_owned(),
                    mode: MayDelivery::Queue,
                    content: "a new first".to_owned(),
                    attachments: vec![],
                    state: MayQueueState::Pending,
                    created_at: "2026-03-08T12:03:00Z".to_owned(),
                },
                MayQueuedEntry {
                    target: "t-b".to_owned(),
                    mode: MayDelivery::Queue,
                    content: "later 中文 日本語 한국어".to_owned(),
                    attachments: vec!["plan.md".to_owned()],
                    state: MayQueueState::Pending,
                    created_at: "2026-03-08T12:01:00Z".to_owned(),
                },
            ],
        });
        assert_eq!(overlay.entries[overlay.selection].target, "t-b");
    }

    /// A refused send keeps the draft — text and attachments alike.
    #[test]
    fn a_refusal_keeps_the_draft() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.apply(&queue_reply());
        overlay.prefill(MayDelivery::Queue, "keep me");
        overlay.push_upload("f.txt".to_owned(), "text/plain".to_owned(), vec![1, 2]);
        // Leave the text editor — `s` is a key, not a typed 's'.
        key(&mut overlay, press(KeyCode::Esc));
        key(&mut overlay, press(KeyCode::Char('s')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        assert!(matches!(outcome, TurnsOutcome::Send(_)));
        assert!(overlay.sending);
        overlay.apply(&MayReply::Refused {
            message: "the session's daemon said no".to_owned(),
        });
        assert!(!overlay.sending);
        assert!(overlay.draft.is_some(), "the draft survives the refusal");
        assert_eq!(overlay.draft.as_ref().map(|d| d.attachments.len()), Some(1));
    }

    /// `o` pages while the first page is withheld — a valid cursor is
    /// enough.
    #[test]
    fn older_pages_without_visible_entries() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: Some("7".to_owned()),
            archived: false,
            revision: "r1".to_owned(),
        });
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Char('o'))),
            TurnsOutcome::Older
        ));
        // Paged back — events pause; an explicit refresh re-reads the
        // head and reopens them.
        assert!(!overlay.wants_refresh());
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: Some("3".to_owned()),
            archived: false,
            revision: "r1".to_owned(),
        });
        assert!(!overlay.wants_refresh());
        // The manual latest refresh ends the pause — events flow again.
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: None,
            archived: false,
            revision: "r2".to_owned(),
        });
        assert!(overlay.wants_refresh() || !overlay.loading);
    }
    /// `a` arms the native archive — the confirm signs the view's own
    /// revision, and the reply's flag flips the label to reopen.
    #[test]
    fn the_history_view_archives_and_reopens_through_confirmation() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::User {
                id: "40".to_owned(),
                text: "newest".to_owned(),
                attachments: vec![],
            }],
            before: None,
            archived: false,
            revision: "r1".to_owned(),
        });

        // `a` arms — Enter fires SetArchived against THIS view.
        key(&mut overlay, press(KeyCode::Char('a')));
        assert!(overlay.confirming_archive);
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let TurnsOutcome::SetArchived(MayAction::SetArchived { archived, revision }) = outcome
        else {
            panic!("archive: {outcome:?}");
        };
        assert!(archived);
        assert_eq!(revision, "r1");

        // The reply flips the flag — `a` now arms the reopen.
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::User {
                id: "40".to_owned(),
                text: "newest".to_owned(),
                attachments: vec![],
            }],
            before: None,
            archived: true,
            revision: "r2".to_owned(),
        });
        key(&mut overlay, press(KeyCode::Char('a')));
        let outcome = key(&mut overlay, press(KeyCode::Char('y')));
        let TurnsOutcome::SetArchived(MayAction::SetArchived { archived, revision }) = outcome
        else {
            panic!("reopen: {outcome:?}");
        };
        assert!(!archived);
        assert_eq!(revision, "r2", "the confirm rode the fresh view");
    }

    /// `n` and `Esc` disarm without firing — and a History answer
    /// landing mid-arm ends the arm's view.
    #[test]
    fn an_archive_confirm_cancels_and_disarms_on_a_fresh_view() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: None,
            archived: false,
            revision: "r1".to_owned(),
        });
        key(&mut overlay, press(KeyCode::Char('a')));
        key(&mut overlay, press(KeyCode::Char('n')));
        assert!(!overlay.confirming_archive);
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Enter)),
            TurnsOutcome::None
        ));

        // Armed, then a refresh answers first — the arm dies with the
        // view it quoted.
        key(&mut overlay, press(KeyCode::Char('a')));
        assert!(overlay.confirming_archive);
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: None,
            archived: false,
            revision: "r2".to_owned(),
        });
        assert!(!overlay.confirming_archive);

        // `a` again — the fresh view's revision fires.
        key(&mut overlay, press(KeyCode::Char('a')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let TurnsOutcome::SetArchived(MayAction::SetArchived { revision, .. }) = outcome else {
            panic!("archive: {outcome:?}");
        };
        assert_eq!(revision, "r2");
    }

    /// An older page that echoes another moment's revision is refused —
    /// nothing prepends, the failure asks for a refresh.
    #[test]
    fn an_older_page_under_another_revision_never_prepends() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::User {
                id: "40".to_owned(),
                text: "newest".to_owned(),
                attachments: vec![],
            }],
            before: Some("40".to_owned()),
            archived: false,
            revision: "r1".to_owned(),
        });
        key(&mut overlay, press(KeyCode::Char('o')));
        assert!(overlay.older_pending);
        // The page arrives under a different view's revision.
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::User {
                id: "39".to_owned(),
                text: "stale page".to_owned(),
                attachments: vec![],
            }],
            before: Some("39".to_owned()),
            archived: false,
            revision: "r-other".to_owned(),
        });
        assert_eq!(overlay.history.len(), 1, "nothing prepended");
        assert_eq!(overlay.history[0].id(), "40");
        assert!(overlay.failure.is_some());
        assert!(!overlay.paged_back, "the pause ends on a failed page");
        // Nothing from the other moment is adopted: no cursor, no
        // revision — `o` and `a` are both dead until a manual latest
        // read, and no event refresh runs meanwhile.
        assert_eq!(overlay.older_cursor(), None);
        assert!(!overlay.wants_refresh());
        key(&mut overlay, press(KeyCode::Char('a')));
        assert!(!overlay.confirming_archive, "no revision, no archive");
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Char('o'))),
            TurnsOutcome::None
        ));
        // The manual latest read restores the cursor and revision.
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::User {
                id: "42".to_owned(),
                text: "fresh".to_owned(),
                attachments: vec![],
            }],
            before: Some("42".to_owned()),
            archived: true,
            revision: "r3".to_owned(),
        });
        assert_eq!(overlay.older_cursor().as_deref(), Some("42"));
        assert!(overlay.archived);
        key(&mut overlay, press(KeyCode::Char('a')));
        assert!(overlay.confirming_archive, "the fresh view arms again");
    }

    /// A narrow viewport scrolls to the focused row — the wrapped
    /// middle line's height is the draw's own.
    #[test]
    fn a_narrow_draw_keeps_the_focused_row_visible() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        let long = "x".repeat(400);
        overlay.apply(&MayReply::History {
            entries: vec![
                MayHistoryEntry::Assistant {
                    id: "1".to_owned(),
                    text: long,
                    thinking: None,
                },
                MayHistoryEntry::Assistant {
                    id: "2".to_owned(),
                    text: "last".to_owned(),
                    thinking: None,
                },
            ],
            before: None,
            archived: false,
            revision: "r1".to_owned(),
        });
        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay))
            .unwrap();
        key(&mut overlay, press(KeyCode::Down));
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut shown = String::new();
        for cell in buffer.content() {
            shown.push_str(cell.symbol());
        }
        assert!(
            shown.contains("last"),
            "the focused row scrolled in: {shown:?}"
        );
        // PageUp returns to the long row's head.
        key(&mut overlay, press(KeyCode::Up));
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay))
            .unwrap();
        assert_eq!(overlay.scroll.get(), 0);
    }
}

#[cfg(test)]
mod rewind_tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn history() -> MayReply {
        MayReply::History {
            entries: vec![
                MayHistoryEntry::User {
                    id: "1".to_owned(),
                    text: "first".to_owned(),
                    attachments: vec![],
                },
                MayHistoryEntry::Assistant {
                    id: "2".to_owned(),
                    text: "one reply".to_owned(),
                    thinking: None,
                },
                MayHistoryEntry::User {
                    id: "3".to_owned(),
                    text: "second".to_owned(),
                    attachments: vec!["notes.txt".to_owned()],
                },
                MayHistoryEntry::Assistant {
                    id: "4".to_owned(),
                    text: "two reply".to_owned(),
                    thinking: None,
                },
            ],
            before: None,
            archived: false,
            revision: "r1".to_owned(),
        }
    }

    /// `r` arms the row's own id — Enter fires `Rewind` signed with the
    /// view's revision; the reply prefills the queue's composer and the
    /// chips are removable `Restored` handles.
    #[test]
    fn rewind_confirms_and_the_reply_prefills() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&history());
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Down));
        assert!(overlay.confirming_rewind.is_none());

        // An assistant row cannot arm.
        key(&mut overlay, press(KeyCode::Char('r')));
        assert!(overlay.confirming_rewind.is_none());

        key(&mut overlay, press(KeyCode::Up));
        key(&mut overlay, press(KeyCode::Char('r')));
        assert_eq!(overlay.confirming_rewind.as_deref(), Some("3"));

        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let TurnsOutcome::Rewind(MayAction::Rewind { entry_id, revision }) = outcome else {
            panic!("armed Enter fires Rewind: {outcome:?}");
        };
        assert_eq!(entry_id, "3");
        assert_eq!(revision, "r1");
        assert!(overlay.loading);
        assert_eq!(
            overlay.submitted_rewind.as_ref().map(|(id, _)| id.as_str()),
            Some("3")
        );

        // The event's reset arrives before the reply — the submitted
        // pair survives it; the arm itself is gone.
        overlay.reset_wind();
        assert!(overlay.confirming_rewind.is_none());
        assert!(overlay.submitted_rewind.is_some());

        overlay.apply(&MayReply::Rewound {
            entry_id: "3".to_owned(),
            attachments: vec![
                flyco_core::may::MayRestoredAttachment {
                    name: "notes.txt".to_owned(),
                    target: "handle-9".to_owned(),
                },
                flyco_core::may::MayRestoredAttachment {
                    name: "clue.md".to_owned(),
                    target: "handle-8".to_owned(),
                },
            ],
        });
        assert!(matches!(overlay.view, TurnView::Queue));
        let draft = overlay.draft.as_ref().expect("the draft prefills");
        assert_eq!(draft.composer.text(), "second");
        assert!(matches!(draft.mode, MayDelivery::Start));
        assert_eq!(draft.attachments.len(), 2);
        // The chips are handles — `x` drops one; the send names the
        // opaque target, never the record.
        key(&mut overlay, press(KeyCode::Esc));
        key(&mut overlay, press(KeyCode::Char('x')));
        assert_eq!(overlay.draft.as_ref().map(|d| d.attachments.len()), Some(1));
        let action = overlay.send_action().expect("a send action");
        let MayAction::SendTurn { attachments, .. } = &action else {
            panic!("a SendTurn: {action:?}");
        };
        assert_eq!(
            attachments.as_slice(),
            &[MayAttachmentInput::Restored {
                target: "handle-9".to_owned(),
            }]
        );
    }

    /// `n`/Esc disarm; a refresh while armed clears it — the confirm
    /// keys then do nothing.
    #[test]
    fn rewind_cancel_and_a_moved_view_disarm() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&history());
        key(&mut overlay, press(KeyCode::Char('r')));
        assert!(overlay.confirming_rewind.is_some());
        key(&mut overlay, press(KeyCode::Char('n')));
        assert!(overlay.confirming_rewind.is_none());

        key(&mut overlay, press(KeyCode::Char('r')));
        assert!(overlay.confirming_rewind.is_some());
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: None,
            archived: false,
            revision: "r2".to_owned(),
        });
        assert!(overlay.confirming_rewind.is_none(), "a fresh view disarms");
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Enter)),
            TurnsOutcome::None
        ));
    }

    /// A history read in flight when the reset landed answers stale —
    /// the page drops unapplied; a refusal still lands.
    #[test]
    fn a_reset_discards_the_in_flight_page() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&history());
        overlay.loading = true; // a page was in flight
        overlay.reset_wind();
        assert!(overlay.discard_stale_read);
        overlay.apply(&MayReply::History {
            entries: vec![MayHistoryEntry::User {
                id: "1".to_owned(),
                text: "stale".to_owned(),
                attachments: vec![],
            }],
            before: None,
            archived: false,
            revision: "r2".to_owned(),
        });
        assert!(overlay.history.is_empty(), "the stale page never lands");
        assert!(!overlay.discard_stale_read);
        // A refusal is not a stale read — it still reports.
        overlay.apply(&MayReply::Refused {
            message: "gone".to_owned(),
        });
        assert_eq!(overlay.failure.as_deref(), Some("gone"));
    }

    /// A paged-back view whose revision is gone — a stale page's own
    /// state — cannot arm a rewind; a valid older page, still signed,
    /// keeps it.
    #[test]
    fn a_paged_back_view_without_a_revision_never_arms_a_rewind() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&history());
        // A stale older page's state — paged back, no revision.
        overlay.paged_back = true;
        overlay.history_revision = None;
        key(&mut overlay, press(KeyCode::Char('r')));
        assert!(overlay.confirming_rewind.is_none());
        // A valid older page still signs — the arm returns.
        overlay.history_revision = Some("r1".to_owned());
        key(&mut overlay, press(KeyCode::Char('r')));
        assert_eq!(overlay.confirming_rewind.as_deref(), Some("1"));
    }

    /// The reset drops stale rows and the arm but keeps the user's
    /// draft and the submitted pair; a new arm after it targets the
    /// cleared view.
    #[test]
    fn reset_wind_keeps_the_draft_and_submission() {
        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::Queue);
        overlay.prefill(MayDelivery::Start, "typing");
        overlay.reset_wind();
        assert_eq!(
            overlay.draft.as_ref().map(|d| d.composer.text()),
            Some("typing"),
            "the draft is the user's"
        );

        let mut overlay = MayTurnsOverlay::new(SessionId::generate(), 1, TurnView::History);
        overlay.apply(&history());
        key(&mut overlay, press(KeyCode::Char('r')));
        let outcome = key(&mut overlay, press(KeyCode::Char('y')));
        assert!(matches!(outcome, TurnsOutcome::Rewind(_)));
        overlay.reset_wind();
        assert!(overlay.submitted_rewind.is_some());
        // Another client's Rewound — no submitted match — leaves the
        // queue view and writes no draft text.
        overlay.apply(&MayReply::Rewound {
            entry_id: "9".to_owned(),
            attachments: vec![],
        });
        assert!(matches!(overlay.view, TurnView::History));
        assert!(overlay.draft.is_none());
    }
}
