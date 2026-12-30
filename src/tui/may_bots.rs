//! Resident bots — the daemon's `bots.rs` enforces ownership, policy
//! and revision binding; this overlay only composes signed requests.
//! Everything writes via `y`-confirmed workspace requests; a fresh
//! sheet drops arms and drafts, and `Esc` backs out to the list.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use flyco_core::may::{
    MayBot, MayBotApprovalStatus, MayBotChange, MayBotDraft, MayBotEntry, MayBotSelection,
    MayBotSheet, MayBotState, MayBotTab, MayWorkspaceRequest as Request, MayWorkspaceView as View,
};

use super::input::Composer;
use super::may_profiles::ProfilesOutcome as Outcome;

/// The panels a selection can open, in the order they render.
const TABS: &[MayBotTab] = &[
    MayBotTab::Messages,
    MayBotTab::Trace,
    MayBotTab::Inbox,
    MayBotTab::Delegates,
    MayBotTab::Approvals,
    MayBotTab::Schedules,
    MayBotTab::Memory,
    MayBotTab::History,
];

/// What an armed `y` sends — the complete frozen change; nothing is
/// re-derived from a draft or composer at confirm time.
#[derive(Clone)]
enum Arm {
    Create(MayBotDraft),
    Edit(MayBotDraft),
    Enable(bool),
    Remove,
    SendMessage(String),
    Decide {
        target: String,
        approved: bool,
        reason: Option<String>,
        subject: String,
    },
    StopDelegate {
        target: String,
        name: String,
    },
    RemoveSchedule {
        target: String,
        name: String,
    },
}

/// Field navigation inside the create/edit draft.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Persona,
    Model,
}

/// The keyboard-edited draft: create/edit share name+persona+model;
/// send-message and deny-reason reuse the single-field composer.
struct Draft {
    name: Composer,
    persona: Composer,
    model_index: usize,
    field: Field,
}

impl Draft {
    fn new() -> Self {
        Self {
            name: Composer::default(),
            persona: Composer::default(),
            model_index: 0,
            field: Field::Name,
        }
    }

    /// Prefill an edit from the listed bot.
    fn from_bot(bot: &MayBot, models: &[String]) -> Self {
        let mut draft = Self::new();
        draft.name.set_text(&bot.draft.name);
        draft.persona.set_text(&bot.draft.persona);
        draft.model_index = models
            .iter()
            .position(|model| model == &bot.draft.model)
            .unwrap_or(0);
        draft
    }

    /// A create/edit needs a name and an exact catalog model — no
    /// empty model and no silent default.
    fn checked(&self, models: &[String]) -> Result<MayBotDraft, String> {
        if self.name.text().trim().is_empty() {
            return Err("a bot needs a name".to_owned());
        }
        let Some(model) = models.get(self.model_index) else {
            return Err("the catalog holds no model".to_owned());
        };
        Ok(MayBotDraft {
            name: self.name.text().trim().to_owned(),
            persona: self.persona.text().to_owned(),
            model: model.clone(),
        })
    }
}

pub(super) struct Bots {
    cursor: usize,
    /// The chosen row of the selected panel — never the scroll.
    entry_cursor: usize,
    /// Wrapped-line scroll offset applied to the rendered paragraph.
    scroll: usize,
    draft: Option<Draft>,
    armed: Option<Arm>,
    /// The free-text composers for send-message and deny-reason.
    message: Option<Composer>,
    reason: Option<Composer>,
    /// The request `x` opened a denial reason for — the arm forms
    /// only when the reason freezes, never while it is typed.
    denying: Option<(String, String)>,
    invalid: Option<String>,
}

impl Default for Bots {
    fn default() -> Self {
        Self::new()
    }
}

impl Bots {
    pub(super) const fn new() -> Self {
        Self {
            cursor: 0,
            entry_cursor: 0,
            scroll: 0,
            draft: None,
            armed: None,
            message: None,
            reason: None,
            denying: None,
            invalid: None,
        }
    }

    /// A fresh sheet drops every arm and draft.
    pub(super) fn disarm(&mut self) {
        self.armed = None;
        self.draft = None;
        self.message = None;
        self.reason = None;
        self.denying = None;
        self.invalid = None;
    }

    /// `true` while a draft or composer is open — paste routes in.
    pub(super) const fn editing(&self) -> bool {
        self.draft.is_some() || self.message.is_some() || self.reason.is_some()
    }

    /// Keep both cursors inside their lists — a refresh re-derives
    /// nothing else.
    fn clamp(&mut self, sheet: &MayBotSheet) {
        self.cursor = if sheet.bots.is_empty() {
            0
        } else {
            self.cursor.min(sheet.bots.len() - 1)
        };
        self.entry_cursor = if sheet.entries.is_empty() {
            0
        } else {
            self.entry_cursor.min(sheet.entries.len() - 1)
        };
    }

    /// The signed write every arm resolves to.
    fn send(sheet: &MayBotSheet, change: MayBotChange) -> Outcome {
        Outcome::Workspace(Request::ChangeBot {
            revision: sheet.revision.clone(),
            selected: sheet.selected.clone(),
            change: Box::new(change),
        })
    }

    /// Arm a frozen change — scroll resets so the confirm lands in
    /// view even on a short terminal.
    fn arm(&mut self, arm: Arm) -> Outcome {
        self.armed = Some(arm);
        self.scroll = 0;
        Outcome::None
    }

    /// A `y` confirms the armed action exactly as shown — the change
    /// is already frozen in the arm.
    fn confirm(&self, sheet: &MayBotSheet) -> Outcome {
        let Some(arm) = &self.armed else {
            return Outcome::None;
        };
        match arm {
            Arm::Create(draft) => Self::send(
                sheet,
                MayBotChange::Create {
                    draft: draft.clone(),
                },
            ),
            Arm::Edit(draft) => Self::send(
                sheet,
                MayBotChange::Edit {
                    draft: draft.clone(),
                },
            ),
            Arm::Enable(enabled) => Self::send(sheet, MayBotChange::Enable { enabled: *enabled }),
            Arm::Remove => Self::send(sheet, MayBotChange::Remove),
            Arm::SendMessage(content) => Self::send(
                sheet,
                MayBotChange::Message {
                    content: content.clone(),
                },
            ),
            Arm::Decide {
                target,
                approved,
                reason,
                ..
            } => Self::send(
                sheet,
                MayBotChange::Decide {
                    target: target.clone(),
                    approved: *approved,
                    reason: reason.clone(),
                },
            ),
            Arm::StopDelegate { target, .. } => Self::send(
                sheet,
                MayBotChange::StopDelegate {
                    target: target.clone(),
                },
            ),
            Arm::RemoveSchedule { target, .. } => Self::send(
                sheet,
                MayBotChange::RemoveSchedule {
                    target: target.clone(),
                },
            ),
        }
    }

    /// The one read a tab switch or a selection issues — signed by
    /// nothing: the reply re-reads and re-signs.
    fn select(_sheet: &MayBotSheet, target: &str, tab: MayBotTab) -> Outcome {
        Outcome::Workspace(Request::Bots {
            selected: Some(MayBotSelection {
                target: target.to_owned(),
                tab,
            }),
        })
    }

    /// Paste — document fields keep newlines, single-line fields
    /// flatten them, and an armed confirm takes nothing.
    pub(super) fn paste(&mut self, text: &str) {
        if self.armed.is_some() {
            return;
        }
        if let Some(draft) = &mut self.draft {
            match draft.field {
                Field::Name => draft.name.insert_str(text),
                Field::Persona => draft.persona.insert_raw_str(text),
                Field::Model => {}
            }
            return;
        }
        if let Some(message) = &mut self.message {
            message.insert_raw_str(text);
            return;
        }
        if let Some(reason) = &mut self.reason {
            reason.insert_str(text);
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, view: &View) -> Outcome {
        let View::Bots { sheet } = view else {
            return Outcome::None;
        };
        self.clamp(sheet);
        // Page scroll works in every mode — it is never row selection.
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(8);
                    return Outcome::None;
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(8);
                    return Outcome::None;
                }
                _ => {}
            }
        }
        self.edit_key(key, sheet)
    }

    /// Composers and the armed confirm — each is a modal layer above
    /// the panel's browse keys.
    fn edit_key(&mut self, key: KeyEvent, sheet: &MayBotSheet) -> Outcome {
        // A denial's reason is typed first — `Enter` freezes it into
        // the arm, `y` while typing is just a character.
        if let Some(reason) = &mut self.reason {
            match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => {
                    let text = reason.text().trim().to_owned();
                    if let Some((target, subject)) = self.denying.take() {
                        self.armed = Some(Arm::Decide {
                            target,
                            approved: false,
                            reason: (!text.is_empty()).then_some(text),
                            subject,
                        });
                    }
                    self.reason = None;
                }
                KeyCode::Esc => {
                    self.reason = None;
                    self.denying = None;
                }
                _ => reason.edit_document(key),
            }
            return Outcome::None;
        }
        // The armed confirm answers next — only unmodified `y` sends,
        // every other key disarms or cancels. Nothing edits while armed.
        if self.armed.is_some() {
            if key.modifiers.is_empty() && key.code == KeyCode::Char('y') {
                let outcome = self.confirm(sheet);
                self.disarm();
                return outcome;
            }
            if key.code == KeyCode::Esc || !key.modifiers.is_empty() {
                self.disarm();
            }
            return Outcome::None;
        }
        if let Some(message) = &mut self.message {
            match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => {
                    if message.text().trim().is_empty() {
                        self.invalid = Some("the message is empty".to_owned());
                    } else {
                        let content = message.text().to_owned();
                        self.armed = Some(Arm::SendMessage(content));
                        self.message = None;
                        self.scroll = 0;
                    }
                }
                KeyCode::Esc => self.disarm(),
                _ => message.edit_document(key),
            }
            return Outcome::None;
        }
        if let Some(draft) = &mut self.draft {
            match key.code {
                KeyCode::Esc => self.disarm(),
                KeyCode::Tab | KeyCode::BackTab => {
                    draft.field = match draft.field {
                        Field::Name => Field::Persona,
                        Field::Persona => Field::Model,
                        Field::Model => Field::Name,
                    };
                }
                KeyCode::Left | KeyCode::Right if draft.field == Field::Model => {
                    if !sheet.models.is_empty() {
                        let delta = if key.code == KeyCode::Right {
                            1
                        } else {
                            sheet.models.len() - 1
                        };
                        draft.model_index = (draft.model_index + delta) % sheet.models.len();
                    }
                }
                KeyCode::Enter if key.modifiers.is_empty() => match draft.checked(&sheet.models) {
                    Ok(checked) => {
                        self.armed = Some(if sheet.selected.is_some() {
                            Arm::Edit(checked)
                        } else {
                            Arm::Create(checked)
                        });
                        self.draft = None;
                        self.scroll = 0;
                    }
                    Err(reason) => self.invalid = Some(reason),
                },
                _ => match draft.field {
                    Field::Name => draft.name.edit_document(key),
                    Field::Persona => draft.persona.edit_document(key),
                    Field::Model => {}
                },
            }
            return Outcome::None;
        }
        self.browse_key(key, sheet)
    }

    /// Keys on the list and the selected panel — `Esc` backs to the
    /// list first, then closes.
    fn browse_key(&mut self, key: KeyEvent, sheet: &MayBotSheet) -> Outcome {
        if key.code == KeyCode::Esc {
            return if sheet.selected.is_some() {
                Outcome::Workspace(Request::Bots { selected: None })
            } else {
                Outcome::Close
            };
        }
        if let Some(selected) = &sheet.selected {
            if key.modifiers.is_empty() {
                match key.code {
                    KeyCode::Up => {
                        self.entry_cursor = self.entry_cursor.saturating_sub(1);
                        self.scroll = 0;
                        return Outcome::None;
                    }
                    KeyCode::Down => {
                        self.entry_cursor =
                            (self.entry_cursor + 1).min(sheet.entries.len().saturating_sub(1));
                        self.scroll = 0;
                        return Outcome::None;
                    }
                    KeyCode::Tab | KeyCode::Right => {
                        let next = TABS
                            .iter()
                            .position(|tab| *tab == selected.tab)
                            .map_or(0, |index| (index + 1) % TABS.len());
                        self.scroll = 0;
                        self.entry_cursor = 0;
                        return Self::select(sheet, &selected.target, TABS[next]);
                    }
                    KeyCode::BackTab | KeyCode::Left => {
                        let current = TABS
                            .iter()
                            .position(|tab| *tab == selected.tab)
                            .unwrap_or(0);
                        let next = (current + TABS.len() - 1) % TABS.len();
                        self.scroll = 0;
                        self.entry_cursor = 0;
                        return Self::select(sheet, &selected.target, TABS[next]);
                    }
                    _ => {}
                }
            }
            self.panel_key(key, sheet)
        } else {
            if key.modifiers.is_empty() {
                match key.code {
                    KeyCode::Up => {
                        self.cursor = self.cursor.saturating_sub(1);
                        self.scroll = 0;
                        return Outcome::None;
                    }
                    KeyCode::Down => {
                        self.cursor = (self.cursor + 1).min(sheet.bots.len().saturating_sub(1));
                        self.scroll = 0;
                        return Outcome::None;
                    }
                    KeyCode::Char('n') => {
                        self.draft = Some(Draft::new());
                        return Outcome::None;
                    }
                    KeyCode::Enter => {
                        if let Some(bot) = sheet.bots.get(self.cursor) {
                            return Self::select(sheet, &bot.target, MayBotTab::Messages);
                        }
                        return Outcome::None;
                    }
                    _ => {}
                }
            }
            Outcome::None
        }
    }

    /// Keys on a selected bot — per-tab actions plus the always-live
    /// edit/enable/message sends.
    fn panel_key(&mut self, key: KeyEvent, sheet: &MayBotSheet) -> Outcome {
        if !key.modifiers.is_empty()
            && (key.code != KeyCode::Char('D') || key.modifiers != KeyModifiers::SHIFT)
        {
            return Outcome::None;
        }
        let Some(selected) = &sheet.selected else {
            return Outcome::None;
        };
        let Some(bot) = sheet.bots.iter().find(|bot| bot.target == selected.target) else {
            return Outcome::None;
        };
        match key.code {
            KeyCode::Char('e') => {
                self.draft = Some(Draft::from_bot(bot, &sheet.models));
                self.scroll = 0;
                Outcome::None
            }
            KeyCode::Char('t') => self.arm(Arm::Enable(!bot.enabled)),
            KeyCode::Char('D') if !bot.enabled => self.arm(Arm::Remove),
            KeyCode::Char('m') => {
                self.message = Some(Composer::default());
                self.scroll = 0;
                Outcome::None
            }
            _ => match sheet.entries.get(self.entry_cursor) {
                Some(
                    entry @ MayBotEntry::Approval {
                        target,
                        status,
                        subject,
                        ..
                    },
                ) if selected.tab == MayBotTab::Approvals => match key.code {
                    KeyCode::Char('a')
                        if matches!(
                            status,
                            MayBotApprovalStatus::PendingBot | MayBotApprovalStatus::Escalated
                        ) =>
                    {
                        self.armed = Some(Arm::Decide {
                            target: target.clone(),
                            approved: true,
                            reason: None,
                            subject: subject.clone(),
                        });
                        Outcome::None
                    }
                    KeyCode::Char('x')
                        if matches!(
                            status,
                            MayBotApprovalStatus::PendingBot | MayBotApprovalStatus::Escalated
                        ) =>
                    {
                        let _ = entry;
                        self.denying = Some((target.clone(), subject.clone()));
                        self.reason = Some(Composer::default());
                        Outcome::None
                    }
                    _ => Outcome::None,
                },
                Some(MayBotEntry::Delegate {
                    target,
                    status,
                    name,
                    ..
                }) if selected.tab == MayBotTab::Delegates
                    && key.code == KeyCode::Char('s')
                    && *status == flyco_core::may::MayBotDelegateStatus::Running =>
                {
                    self.armed = Some(Arm::StopDelegate {
                        target: target.clone(),
                        name: name.clone(),
                    });
                    Outcome::None
                }
                Some(MayBotEntry::Schedule { target, name, .. })
                    if selected.tab == MayBotTab::Schedules && key.code == KeyCode::Char('d') =>
                {
                    self.armed = Some(Arm::RemoveSchedule {
                        target: target.clone(),
                        name: name.clone(),
                    });
                    Outcome::None
                }
                _ => Outcome::None,
            },
        }
    }

    /// The armed confirm or the open editor — the only thing on
    /// screen besides the profile and the bot it names.
    fn focused_lines(&self, lines: &mut Vec<Line<'static>>, sheet: &MayBotSheet) {
        if let Some(selected) = &sheet.selected
            && let Some(bot) = sheet.bots.iter().find(|bot| bot.target == selected.target)
        {
            lines.push(Line::from(format!("bot {}", bot.draft.name)).dim());
        }
        if let Some(arm) = &self.armed {
            lines.push(Line::from(format!("Confirm — {arm}")).red());
            match arm {
                Arm::Create(draft) | Arm::Edit(draft) => {
                    for (label, value) in [
                        ("Name", draft.name.as_str()),
                        ("Persona", draft.persona.as_str()),
                        ("Model", draft.model.as_str()),
                    ] {
                        for (line_no, text) in value.split('\n').enumerate() {
                            let shown = if line_no == 0 {
                                format!("  {label}: {text}")
                            } else {
                                format!("  {text}")
                            };
                            lines.push(Line::from(shown));
                        }
                    }
                }
                Arm::SendMessage(content) => {
                    lines.push(Line::from("Message:").yellow());
                    for text in content.split('\n') {
                        lines.push(Line::from(format!("  {text}")));
                    }
                }
                Arm::Decide { reason, .. } => {
                    if let Some(entry) = armed_entry(arm, sheet) {
                        lines.extend(entry_lines(entry));
                    }
                    if let Some(reason) = reason {
                        lines.push(Line::from(format!("reason: {reason}")).dim());
                    }
                }
                Arm::StopDelegate { .. }
                | Arm::RemoveSchedule { .. }
                | Arm::Enable(_)
                | Arm::Remove => {
                    if let Some(entry) = armed_entry(arm, sheet) {
                        lines.extend(entry_lines(entry));
                    }
                }
            }
            return;
        }
        if let Some(draft) = &self.draft {
            let model = sheet
                .models
                .get(draft.model_index)
                .cloned()
                .unwrap_or_default();
            for (field, label, value) in [
                (Field::Name, "Name", draft.name.text().to_owned()),
                (Field::Persona, "Persona", draft.persona.text().to_owned()),
                (Field::Model, "Model", model),
            ] {
                let mark = if draft.field == field { ">" } else { " " };
                for (line_no, text) in value.split('\n').enumerate() {
                    let shown = if line_no == 0 {
                        format!("{mark} {label}: {text}")
                    } else {
                        format!("  {text}")
                    };
                    lines.push(Line::from(shown));
                }
            }
            return;
        }
        if let Some(message) = &self.message {
            lines.push(Line::from("Message:").yellow());
            for text in message.text().split('\n') {
                lines.push(Line::from(text.to_owned()));
            }
            return;
        }
        if let Some(reason) = &self.reason {
            lines.push(Line::from("Denial reason (optional):").yellow());
            for text in reason.text().split('\n') {
                lines.push(Line::from(text.to_owned()));
            }
        }
    }

    /// The selected panel — bot line, tab strip and the marked rows.
    fn panel_lines(
        &self,
        lines: &mut Vec<Line<'static>>,
        sheet: &MayBotSheet,
        bot: &MayBot,
        selected: &flyco_core::may::MayBotSelection,
    ) {
        lines.push(Line::from(bot.draft.name.clone()));
        lines.push(Line::from(format!("agent {agent}", agent = bot.agent_id)).dim());
        lines.push(Line::from(format!("state {}", state_label(bot))).dim());
        lines.push(Line::from(format!("model {}", bot.draft.model)).dim());
        lines.push(Line::from("gates unsafe, ssh, publish, workspace — human review").dim());
        let tabs: Vec<String> = TABS
            .iter()
            .map(|tab| {
                if *tab == selected.tab {
                    format!("[{}]", tab_label(*tab))
                } else {
                    tab_label(*tab).to_owned()
                }
            })
            .collect();
        lines.push(Line::from(tabs.join("  ")).yellow());
        lines.push(Line::from(""));
        for (index, entry) in sheet.entries.iter().enumerate().skip(self.entry_cursor) {
            let mut rendered = entry_lines(entry);
            if index == self.entry_cursor
                && let Some(first) = rendered.first_mut()
            {
                *first = Line::from(format!(
                    "> {}",
                    first
                        .spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                ));
            }
            lines.extend(rendered);
        }
    }

    /// The list rows — no actions live here.
    fn list_lines(&self, lines: &mut Vec<Line<'static>>, sheet: &MayBotSheet) {
        for (index, bot) in sheet.bots.iter().enumerate().skip(self.cursor) {
            let mark = if index == self.cursor { ">" } else { " " };
            lines.push(Line::from(format!(
                "{mark} {}  {}  {}  {}",
                bot.draft.name,
                state_label(bot),
                bot.agent_id,
                bot.draft.model,
            )));
            lines.push(
                Line::from(format!(
                    "  Inbox {}   Approvals {}   Delegates {}",
                    bot.pending_inbox, bot.pending_approvals, bot.active_delegates
                ))
                .dim(),
            );
        }
        if sheet.bots.is_empty() {
            lines.push(Line::from("No bots yet — n creates one disabled."));
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, view: &View) -> String {
        let View::Bots { sheet } = view else {
            return String::new();
        };
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(format!("Profile: {}", sheet.profile)).cyan());
        if self.armed.is_some() || self.editing() {
            self.focused_lines(&mut lines, sheet);
        } else if let Some(selected) = &sheet.selected {
            if let Some(bot) = sheet.bots.iter().find(|bot| bot.target == selected.target) {
                self.panel_lines(&mut lines, sheet, bot, selected);
            } else {
                lines.push(Line::from("(selected bot missing from the listing)"));
            }
        } else {
            self.list_lines(&mut lines, sheet);
        }
        if let Some(invalid) = &self.invalid {
            lines.push(Line::from(invalid.clone()).red());
        }
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((u16::try_from(self.scroll).unwrap_or(u16::MAX), 0)),
            area,
        );
        self.hint(sheet)
    }

    fn hint(&self, sheet: &MayBotSheet) -> String {
        if self.reason.is_some() {
            return "Enter freeze denial   Esc cancel   typed y stays text".to_owned();
        }
        if self.armed.is_some() {
            return "y confirm   Esc cancel".to_owned();
        }
        if self.message.is_some() {
            return "Enter send   Esc cancel".to_owned();
        }
        if self.draft.is_some() {
            return "Tab field   ←→ model   Enter submit   Esc cancel".to_owned();
        }
        sheet.selected.as_ref().map_or_else(
            || "Enter open   n new   PgUp/PgDn   Esc close".to_owned(),
            |selected| match selected.tab {
                MayBotTab::Approvals => {
                    "Tab/←→ tabs   Up/Dn row   a approve   x deny   e edit   m message   t toggle   D remove   Esc back"
                        .to_owned()
                }
                MayBotTab::Delegates => {
                    "Tab/←→ tabs   Up/Dn row   s stop   e edit   m message   t toggle   D remove   Esc back".to_owned()
                }
                MayBotTab::Schedules => {
                    "Tab/←→ tabs   Up/Dn row   d unschedule   e edit   m message   t toggle   D remove   Esc back".to_owned()
                }
                _ => {
                    "Tab/←→ tabs   Up/Dn row   e edit   m message   t toggle   D remove   PgUp/PgDn   Esc back".to_owned()
                }
            },
        )
    }
}

impl std::fmt::Display for Arm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create(draft) => write!(f, "create bot {}", draft.name),
            Self::Edit(draft) => write!(f, "save the edits to {}", draft.name),
            Self::Enable(true) => f.write_str("enable this bot"),
            Self::Enable(false) => f.write_str("disable this bot"),
            Self::Remove => f.write_str("remove this bot"),
            Self::SendMessage(_) => f.write_str("send the message to this bot"),
            Self::Decide {
                approved: true,
                subject,
                ..
            } => write!(f, "approve — human review gate — {subject}"),
            Self::Decide {
                approved: false,
                subject,
                ..
            } => write!(f, "deny — human review gate — {subject}"),
            Self::StopDelegate { name, .. } => write!(f, "stop delegate {name}"),
            Self::RemoveSchedule { name, .. } => write!(f, "remove schedule {name}"),
        }
    }
}

/// The entry an arm names — shown verbatim beside the confirm.
fn armed_entry<'a>(arm: &Arm, sheet: &'a MayBotSheet) -> Option<&'a MayBotEntry> {
    let (Arm::Decide { target, .. }
    | Arm::StopDelegate { target, .. }
    | Arm::RemoveSchedule { target, .. }) = arm
    else {
        return None;
    };
    sheet.entries.iter().find(|entry| {
        let (MayBotEntry::Approval { target: row, .. }
        | MayBotEntry::Delegate { target: row, .. }
        | MayBotEntry::Schedule { target: row, .. }) = entry
        else {
            return false;
        };
        row == target
    })
}

fn state_label(bot: &MayBot) -> String {
    match bot.state {
        MayBotState::Idle if !bot.enabled => "disabled".to_owned(),
        MayBotState::Idle => "idle".to_owned(),
        MayBotState::Running => "running".to_owned(),
        MayBotState::Disabled => "disabled".to_owned(),
        MayBotState::Error => "error".to_owned(),
    }
}

const fn tab_label(tab: MayBotTab) -> &'static str {
    match tab {
        MayBotTab::Messages => "messages",
        MayBotTab::Trace => "trace",
        MayBotTab::Inbox => "inbox",
        MayBotTab::Delegates => "delegates",
        MayBotTab::Approvals => "approvals",
        MayBotTab::Schedules => "schedules",
        MayBotTab::Memory => "memory",
        MayBotTab::History => "history",
    }
}

/// One panel entry as wrapped lines — every field on its own row.
fn entry_lines(entry: &MayBotEntry) -> Vec<Line<'static>> {
    if let Some(lines) = text_entry(entry) {
        return lines;
    }
    card_entry(entry)
}

/// Message, trace and inbox rows — a header then the body, line by line.
fn text_entry(entry: &MayBotEntry) -> Option<Vec<Line<'static>>> {
    match entry {
        MayBotEntry::Message { role, content, at } => {
            let mut lines = vec![Line::from(format!("{role}  ·  {at}")).dim()];
            for text in content.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            Some(lines)
        }
        MayBotEntry::Trace { event, content, at } => {
            let mut lines = vec![Line::from(format!("{event}  ·  {at}")).dim()];
            for text in content.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            Some(lines)
        }
        MayBotEntry::Inbox {
            event,
            sender,
            content,
            at,
            consumed,
        } => {
            let mut lines = vec![
                Line::from(format!(
                    "{event}  ·  {}  ·  {at}  ·  {}",
                    sender.clone().unwrap_or_else(|| "-".to_owned()),
                    if *consumed { "consumed" } else { "queued" },
                ))
                .dim(),
            ];
            for text in content.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            Some(lines)
        }
        _ => None,
    }
}

/// Delegate, approval, schedule, memory and commit rows — the
/// actionable panels.
fn card_entry(entry: &MayBotEntry) -> Vec<Line<'static>> {
    match entry {
        MayBotEntry::Delegate {
            agent_id,
            name,
            status,
            command,
            output,
            elapsed_ms,
            prompt_tokens,
            completion_tokens,
            ..
        } => {
            let mut lines = vec![Line::from(format!(
                "{name}  ·  {agent_id}  ·  {status:?}  ·  {elapsed_ms}ms  ·  {prompt_tokens}+{completion_tokens} tokens",
            ))];
            if let Some(command) = command {
                lines.push(Line::from(format!("  running: {command}")));
            }
            if let Some(output) = output {
                for text in output.lines() {
                    lines.push(Line::from(format!("  {text}")));
                }
            }
            lines
        }
        MayBotEntry::Approval {
            gate,
            requester_kind,
            requester_id,
            subject,
            reason,
            status,
            note,
            ..
        } => {
            let mut lines = vec![Line::from(format!(
                "{gate:?} (human review)  ·  {requester_kind}:{requester_id}  ·  {status:?}",
            ))];
            for text in subject.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            if let Some(reason) = reason {
                lines.push(Line::from(format!("  reason: {reason}")));
            }
            if let Some(note) = note {
                lines.push(Line::from(format!("  note: {note}")));
            }
            lines
        }
        MayBotEntry::Schedule {
            name,
            prompt,
            cron,
            run_at,
            next_fire,
            enabled,
            ..
        } => {
            let mut lines = vec![Line::from(format!(
                "{name}  ·  {}  ·  {}",
                cron.clone().or_else(|| run_at.clone()).unwrap_or_default(),
                if *enabled { "enabled" } else { "disabled" },
            ))];
            for text in prompt.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            if let Some(next) = next_fire {
                lines.push(Line::from(format!("  next: {next}")));
            }
            lines
        }
        MayBotEntry::Memory { path, content } => {
            let mut lines = vec![Line::from(path.clone()).cyan()];
            for text in content.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            lines
        }
        MayBotEntry::Commit {
            sha,
            author,
            subject,
            message,
            at,
        } => {
            let mut lines = vec![
                Line::from(format!("{sha} {author} {at}")),
                Line::from(subject.clone()),
            ];
            for text in message.lines() {
                lines.push(Line::from(format!("  {text}")));
            }
            lines
        }
        MayBotEntry::Message { .. } | MayBotEntry::Trace { .. } | MayBotEntry::Inbox { .. } => {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use flyco_core::may::MayBotGate;

    fn sheet(selected: Option<MayBotSelection>, entries: Vec<MayBotEntry>) -> MayBotSheet {
        MayBotSheet {
            revision: "rev-1".to_owned(),
            profile: "prof-1".to_owned(),
            models: vec!["flyco::a".to_owned(), "flyco::b".to_owned()],
            bots: vec![MayBot {
                target: "t-own".to_owned(),
                agent_id: "agent-own".to_owned(),
                draft: MayBotDraft {
                    name: "Keeper".to_owned(),
                    persona: "a persona".to_owned(),
                    model: "flyco::a".to_owned(),
                },
                enabled: true,
                state: MayBotState::Idle,
                pending_inbox: 0,
                pending_approvals: 2,
                active_delegates: 0,
            }],
            selected,
            entries,
        }
    }

    fn view(sheet: &MayBotSheet) -> View {
        View::Bots {
            sheet: Box::new(sheet.clone()),
        }
    }

    fn approvals(target: &str) -> Vec<MayBotEntry> {
        vec![
            MayBotEntry::Approval {
                target: format!("{target}-one"),
                gate: MayBotGate::Unsafe,
                requester_kind: "delegate".to_owned(),
                requester_id: "w-one".to_owned(),
                subject: "first".to_owned(),
                reason: None,
                status: MayBotApprovalStatus::PendingBot,
                note: None,
            },
            MayBotEntry::Approval {
                target: format!("{target}-two"),
                gate: MayBotGate::Ssh,
                requester_kind: "delegate".to_owned(),
                requester_id: "w-two".to_owned(),
                subject: "second".to_owned(),
                reason: None,
                status: MayBotApprovalStatus::Escalated,
                note: None,
            },
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn sent(outcome: &Outcome) -> &Request {
        let Outcome::Workspace(request) = outcome else {
            panic!("a workspace request");
        };
        request
    }

    #[test]
    fn may_bot_create_arms_then_sends_the_frozen_draft() {
        let view_sheet = sheet(None, vec![]);
        let view = view(&view_sheet);
        let mut bots = Bots::new();
        bots.key(key(KeyCode::Char('n')), &view);
        bots.paste("Scribe");
        bots.key(key(KeyCode::Tab), &view);
        bots.paste("line one\nline two");
        bots.key(key(KeyCode::Tab), &view);
        bots.key(key(KeyCode::Right), &view);
        bots.key(key(KeyCode::Enter), &view);
        assert!(bots.armed.is_some(), "create arms before it sends");
        // Nothing edits under an arm.
        bots.paste("should not land");
        let outcome = bots.key(key(KeyCode::Char('y')), &view);
        let Request::ChangeBot {
            revision,
            selected,
            change,
        } = sent(&outcome)
        else {
            panic!("a bot change");
        };
        assert_eq!(revision, "rev-1");
        assert!(selected.is_none());
        let MayBotChange::Create { draft } = &**change else {
            panic!("a create");
        };
        assert_eq!(draft.name, "Scribe");
        assert_eq!(draft.model, "flyco::b");
        assert_eq!(draft.persona, "line one\nline two");
    }

    #[test]
    fn may_bot_second_pending_row_decides_after_moving_down() {
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        let view_sheet = sheet(Some(selection), approvals("req"));
        let view = view(&view_sheet);
        let mut bots = Bots::new();
        bots.key(key(KeyCode::Down), &view);
        bots.key(key(KeyCode::Char('a')), &view);
        let outcome = bots.key(key(KeyCode::Char('y')), &view);
        let Request::ChangeBot { change, .. } = sent(&outcome) else {
            panic!("a bot change");
        };
        let MayBotChange::Decide {
            target, approved, ..
        } = &**change
        else {
            panic!("a decide");
        };
        assert_eq!(target, "req-two");
        assert!(*approved);
    }

    #[test]
    fn may_bot_denial_types_y_as_text_then_freezes() {
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        let view_sheet = sheet(Some(selection), approvals("req"));
        let view = view(&view_sheet);
        let mut bots = Bots::new();
        bots.key(key(KeyCode::Char('x')), &view);
        // `y` while the reason is being typed is just a character.
        bots.paste("why not y");
        bots.key(key(KeyCode::Char('y')), &view);
        assert!(bots.reason.is_some(), "the reason is still open");
        bots.key(key(KeyCode::Enter), &view);
        assert!(bots.reason.is_none());
        assert!(bots.armed.is_some(), "the frozen denial arms");
        let outcome = bots.key(key(KeyCode::Char('y')), &view);
        let Request::ChangeBot { change, .. } = sent(&outcome) else {
            panic!("a bot change");
        };
        let MayBotChange::Decide {
            target,
            approved,
            reason,
        } = &**change
        else {
            panic!("a decide");
        };
        assert_eq!(target, "req-one");
        assert!(!approved);
        assert_eq!(reason.as_deref(), Some("why not yy"));
    }

    #[test]
    fn may_bot_draw_focuses_the_cursor_row_and_the_arm() {
        use ratatui::{Terminal, backend::TestBackend};

        // A huge first entry — its content must never push the chosen
        // row or the confirm off screen.
        let huge = (0..50)
            .map(|index| format!("first filler line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        let mut first = approvals("req").remove(0);
        if let MayBotEntry::Approval { subject, .. } = &mut first {
            *subject = huge;
        }
        let second = MayBotEntry::Approval {
            target: "req-two".to_owned(),
            gate: MayBotGate::Ssh,
            requester_kind: "delegate".to_owned(),
            requester_id: "w-two".to_owned(),
            subject: "the second request".to_owned(),
            reason: None,
            status: MayBotApprovalStatus::PendingBot,
            note: None,
        };
        let view_sheet = sheet(Some(selection), vec![first, second]);
        let view = view(&view_sheet);
        let mut bots = Bots::new();
        bots.key(key(KeyCode::Down), &view);
        let mut term = Terminal::new(TestBackend::new(80, 10)).expect("terminal");
        term.draw(|frame| {
            let area = frame.area();
            bots.draw(frame, area, &view);
        })
        .expect("draw");
        let screen = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(screen.contains("the second request"));
        assert!(!screen.contains("first filler"));
        // An armed confirm shows only the confirmation and its row —
        // no draft, no list.
        bots.key(key(KeyCode::Char('a')), &view);
        term.draw(|frame| {
            let area = frame.area();
            bots.draw(frame, area, &view);
        })
        .expect("draw");
        let screen = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(screen.contains("Confirm — approve"));
        assert!(screen.contains("the second request"));
        assert!(!screen.contains("messages") && !screen.contains("first filler"));
    }

    #[test]
    fn may_bot_invalidation_disarms_a_pending_decide() {
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        let view_sheet = sheet(Some(selection), approvals("req"));
        let view = view(&view_sheet);
        let mut bots = Bots::new();
        bots.key(key(KeyCode::Char('a')), &view);
        assert!(bots.armed.is_some());
        bots.disarm();
        assert!(bots.armed.is_none());
        let outcome = bots.key(key(KeyCode::Char('y')), &view);
        assert!(
            matches!(outcome, Outcome::None),
            "a disarmed y sends nothing"
        );
    }
}
