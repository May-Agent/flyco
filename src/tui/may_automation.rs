//! May sleep and scheduled/triggered tasks — the daemon harness's
//! `automation.rs` enforces revision binding and readback; this
//! overlay only composes signed requests. Everything writes via
//! `y`-confirmed workspace requests; a fresh sheet drops arms, drafts
//! and the review, and `Esc` on the listing hands `Close` back.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use flyco_core::may::{
    MaySchedule, MayScheduleChange, MayScheduleDraft, MayScheduleTrigger, MayScript,
    MayWebhookSignature, MayWorkspaceRequest as Request, MayWorkspaceView as View,
};

use super::input::Composer;
use super::may_profiles::ProfilesOutcome as Outcome;

/// What an armed `y` sends — index = position in the view's tasks.
#[derive(Clone, Copy)]
enum Arm {
    SleepOn,
    SleepOff,
    Enable(usize),
    Disable(usize),
    Approve(usize),
    Run(usize),
    Remove(usize),
    Reveal(usize),
}

/// Field navigation inside the create/edit form — the signature pair
/// only exists under a webhook trigger, and an edit can only reach
/// the mutable fields.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Trigger,
    Secret,
    Header,
    Script,
    Timeout,
    Network,
}

/// The keyboard-edited draft for create and edit.
struct Draft {
    name: Composer,
    trigger_kind: usize,
    trigger_text: Composer,
    /// Webhook signature — a secret NAME and header, never a value;
    /// written only when both are filled.
    sig_secret: Composer,
    sig_header: Composer,
    script_path: bool,
    script: Composer,
    timeout: Composer,
    network: bool,
    field: Field,
    /// Create → edit → frozen review — trigger kind, script mode,
    /// network and signature are immutable on the wire in an edit.
    mode: DraftMode,
    /// Why the last save was refused — shown beside the submit hint.
    invalid: Option<String>,
}

/// The draft's lifecycle — an edit to an approved task freezes on
/// review until `y` sends the reviewed draft.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DraftMode {
    Create,
    Edit,
    Review,
}

impl Draft {
    fn new() -> Self {
        let mut timeout = Composer::default();
        timeout.set_text("300");
        Self {
            name: Composer::default(),
            trigger_kind: 0,
            trigger_text: Composer::default(),
            sig_secret: Composer::default(),
            sig_header: Composer::default(),
            script_path: false,
            script: Composer::default(),
            timeout,
            network: false,
            field: Field::Name,
            mode: DraftMode::Create,
            invalid: None,
        }
    }

    /// Prefill an edit from the listed task — `set_text` so multiline
    /// scripts paste as one buffer.
    fn from_task(task: &MaySchedule) -> Self {
        let mut draft = Self::new();
        draft.mode = DraftMode::Edit;
        draft.name.set_text(&*task.draft.name);
        let (kind, text) = match &task.draft.trigger {
            MayScheduleTrigger::Once { at } => (0, at.as_str()),
            MayScheduleTrigger::Cron { expression } => (1, expression.as_str()),
            MayScheduleTrigger::Event { name } => (2, name.as_str()),
            MayScheduleTrigger::Webhook { .. } => (3, ""),
        };
        draft.trigger_kind = kind;
        draft.trigger_text.set_text(text);
        draft.script_path = matches!(task.draft.script, MayScript::Path { .. });
        match &task.draft.script {
            MayScript::Inline { text } => draft.script.set_text(text.clone()),
            MayScript::Path { path } => draft.script.set_text(path.clone()),
        }
        if let MayScheduleTrigger::Webhook {
            signature: Some(signature),
        } = &task.draft.trigger
        {
            draft.sig_secret.set_text(signature.secret.clone());
            draft.sig_header.set_text(signature.header.clone());
        }
        draft.timeout.set_text(task.draft.timeout_secs.to_string());
        draft.network = task.draft.needs_network;
        draft
    }

    fn trigger(&self) -> MayScheduleTrigger {
        match TRIGGERS[self.trigger_kind] {
            "once" => MayScheduleTrigger::Once {
                at: self.trigger_text.text().trim().to_owned(),
            },
            "cron" => MayScheduleTrigger::Cron {
                expression: self.trigger_text.text().trim().to_owned(),
            },
            "event" => MayScheduleTrigger::Event {
                name: self.trigger_text.text().trim().to_owned(),
            },
            _ => {
                let secret = self.sig_secret.text().trim();
                let header = self.sig_header.text().trim();
                MayScheduleTrigger::Webhook {
                    signature: (secret.is_empty() == header.is_empty() && !secret.is_empty()).then(
                        || MayWebhookSignature {
                            secret: secret.to_owned(),
                            header: header.to_owned(),
                        },
                    ),
                }
            }
        }
    }

    /// Why this draft must not save — shown under the form.
    fn invalid_reason(&self) -> Option<String> {
        if self.name.text().trim().is_empty() {
            return Some("name is empty".to_owned());
        }
        let webhook = TRIGGERS[self.trigger_kind] == "webhook";
        if !webhook && self.trigger_text.text().trim().is_empty() {
            return Some("trigger value is empty".to_owned());
        }
        if webhook
            && (self.sig_secret.text().trim().is_empty()
                != self.sig_header.text().trim().is_empty())
        {
            return Some("signature needs both secret name and header".to_owned());
        }
        if self.script.text().trim().is_empty() {
            return Some("script is empty".to_owned());
        }
        if self
            .timeout
            .text()
            .trim()
            .parse::<u32>()
            .ok()
            .as_ref()
            .is_none_or(|n| *n == 0)
        {
            return Some("timeout must be a positive number of seconds".to_owned());
        }
        None
    }

    /// The editable fields — an edit reaches only name, the time
    /// trigger's own value, script content and timeout.
    fn editable(&self) -> Vec<Field> {
        if self.mode == DraftMode::Create {
            return vec![
                Field::Name,
                Field::Trigger,
                Field::Secret,
                Field::Header,
                Field::Script,
                Field::Timeout,
                Field::Network,
            ]
            .into_iter()
            .filter(|field| {
                !matches!(field, Field::Secret | Field::Header)
                    || TRIGGERS[self.trigger_kind] == "webhook"
            })
            .collect();
        }
        let mut fields = vec![Field::Name];
        if matches!(TRIGGERS[self.trigger_kind], "once" | "cron") {
            fields.push(Field::Trigger);
        }
        fields.extend([Field::Script, Field::Timeout]);
        fields
    }

    fn tab(&mut self) {
        let fields = self.editable();
        let next = fields
            .iter()
            .position(|field| *field == self.field)
            .map_or(0, |index| (index + 1) % fields.len());
        self.field = fields[next];
    }

    /// Arrow keys cycle mode fields on create; on edit they are a
    /// cursor move inside the field — immutable kinds never change.
    fn cycle(&mut self, key: KeyEvent) {
        if self.mode != DraftMode::Create {
            match self.field {
                Field::Trigger | Field::Script | Field::Network => {
                    self.editor().edit_document(key);
                }
                _ => self.editor().edit_document(key),
            }
            return;
        }
        match self.field {
            Field::Trigger => {
                let delta = if key.code == KeyCode::Left {
                    TRIGGERS.len() - 1
                } else {
                    1
                };
                self.trigger_kind = (self.trigger_kind + delta) % TRIGGERS.len();
                // Focus follows the editable set for the new kind.
                let fields = self.editable();
                if !fields.contains(&self.field) {
                    self.field = Field::Trigger;
                }
            }
            Field::Script => self.script_path = !self.script_path,
            Field::Network => self.network = !self.network,
            _ => self.editor().edit_document(key),
        }
    }

    const fn editor(&mut self) -> &mut Composer {
        match self.field {
            Field::Name => &mut self.name,
            Field::Trigger => &mut self.trigger_text,
            Field::Secret => &mut self.sig_secret,
            Field::Header => &mut self.sig_header,
            Field::Script => &mut self.script,
            Field::Timeout | Field::Network => &mut self.timeout,
        }
    }

    /// Paste goes to the focused editable field — never while the
    /// review is frozen, never into the cycle-only fields.
    fn paste(&mut self, text: &str) {
        if self.mode == DraftMode::Review || matches!(self.field, Field::Network) {
            return;
        }
        self.editor().insert_str(text);
    }

    /// The field a key reaches, frozen during review.
    fn edit(&mut self, key: KeyEvent) {
        if self.mode == DraftMode::Review {
            return;
        }
        self.invalid = None;
        match (key.code, key.modifiers) {
            (KeyCode::Tab, _) => self.tab(),
            (KeyCode::Left | KeyCode::Right, _) => self.cycle(key),
            (KeyCode::Char(' '), _)
                if self.field == Field::Network && self.mode == DraftMode::Create =>
            {
                self.network = !self.network;
            }
            _ => {
                if !matches!(self.field, Field::Network) {
                    self.editor().edit_document(key);
                }
            }
        }
    }
}

const TRIGGERS: [&str; 4] = ["once", "cron", "event", "webhook"];

/// The automation tool — sleep sheet or schedules list + form.
pub(super) struct Automation {
    armed: Option<Arm>,
    cursor: usize,
    scroll: u16,
    /// Open create form, or editing a listed target.
    draft: Option<(Option<usize>, Draft)>,
}

impl Automation {
    pub(super) const fn new() -> Self {
        Self {
            armed: None,
            cursor: 0,
            scroll: 0,
            draft: None,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = None;
        self.draft = None;
    }

    /// `/sleep off` prefill — the caller applies it only on an asleep
    /// sheet.
    pub(super) const fn arm_sleep_off(&mut self) {
        self.armed = Some(Arm::SleepOff);
    }

    /// The cursor — the workspace preselects the revealed webhook's
    /// row after a refresh.
    pub(super) const fn select(&mut self, index: usize) {
        self.cursor = index;
    }

    /// A draft open — caller treats `h`, back and refresh accordingly.
    pub(super) const fn editing(&self) -> bool {
        self.draft.is_some()
    }

    /// Text pasted while a form is open goes to the focused field.
    pub(super) fn paste(&mut self, text: &str) {
        if let Some((_, draft)) = &mut self.draft {
            draft.paste(text);
        }
    }

    /// `Ctrl+S` — the reviewed-or-fresh draft becomes a signed
    /// request; anything invalid stays open with its reason shown.
    fn draft_send(&mut self, revision: &str, tasks: &[MaySchedule]) -> Outcome {
        let Some((index, mut draft)) = self.draft.take() else {
            return Outcome::None;
        };
        // Validation first — an invalid draft stays editable, never
        // freezes on the review.
        if draft.mode != DraftMode::Review
            && let Some(reason) = draft.invalid_reason()
        {
            draft.invalid = Some(reason);
            self.draft = Some((index, draft));
            return Outcome::None;
        }
        // An approved task's edit stops on an explicit review — the
        // draft stays put until `y` resubmits or Esc drops it.
        if let Some(index) = index
            && tasks.get(index).is_some_and(|task| task.approved)
            && draft.mode != DraftMode::Review
        {
            draft.mode = DraftMode::Review;
            self.draft = Some((Some(index), draft));
            return Outcome::None;
        }
        let Ok(timeout_secs) = draft.timeout.text().trim().parse::<u32>() else {
            self.draft = Some((index, draft));
            return Outcome::None;
        };
        let script = if draft.script_path {
            MayScript::Path {
                path: draft.script.text().trim().to_owned(),
            }
        } else {
            MayScript::Inline {
                text: draft.script.text().to_owned(),
            }
        };
        match index {
            None => Outcome::Workspace(Request::ChangeSchedule {
                revision: revision.to_owned(),
                change: Box::new(MayScheduleChange::Create {
                    draft: MayScheduleDraft {
                        name: draft.name.text().trim().to_owned(),
                        trigger: draft.trigger(),
                        script,
                        timeout_secs,
                        needs_network: draft.network,
                    },
                }),
            }),
            Some(index) => tasks.get(index).map_or(Outcome::None, |task| {
                // Edits carry the existing trigger's own time field
                // only — the wire `time` is `runAt` or `cronExpression`.
                let time = match draft.trigger() {
                    MayScheduleTrigger::Once { at } => Some(at),
                    MayScheduleTrigger::Cron { expression } => Some(expression),
                    _ => None,
                };
                Outcome::Workspace(Request::ChangeSchedule {
                    revision: revision.to_owned(),
                    change: Box::new(MayScheduleChange::Edit {
                        target: task.target.clone(),
                        name: draft.name.text().trim().to_owned(),
                        script,
                        timeout_secs,
                        time,
                    }),
                })
            }),
        }
    }

    /// What the armed `y` sends.
    fn confirm(revision: &str, arm: Arm, view: &View) -> Outcome {
        let tasks = match view {
            View::Schedules { tasks, .. } => tasks.as_slice(),
            _ => &[],
        };
        let change = |kind: MayScheduleChange| {
            Outcome::Workspace(Request::ChangeSchedule {
                revision: revision.to_owned(),
                change: Box::new(kind),
            })
        };
        let target = |index: usize| tasks.get(index).map(|task| task.target.clone());
        match arm {
            Arm::SleepOn => Outcome::Workspace(Request::SetSleep {
                revision: revision.to_owned(),
                asleep: true,
            }),
            Arm::SleepOff => Outcome::Workspace(Request::SetSleep {
                revision: revision.to_owned(),
                asleep: false,
            }),
            Arm::Enable(index) => target(index).map_or(Outcome::None, |target| {
                change(MayScheduleChange::Enable {
                    target,
                    enabled: true,
                })
            }),
            Arm::Disable(index) => target(index).map_or(Outcome::None, |target| {
                change(MayScheduleChange::Enable {
                    target,
                    enabled: false,
                })
            }),
            Arm::Approve(index) => target(index).map_or(Outcome::None, |target| {
                change(MayScheduleChange::Approve { target })
            }),
            Arm::Run(index) => target(index).map_or(Outcome::None, |target| {
                change(MayScheduleChange::Run { target })
            }),
            Arm::Remove(index) => target(index).map_or(Outcome::None, |target| {
                change(MayScheduleChange::Remove { target })
            }),
            Arm::Reveal(index) => target(index).map_or(Outcome::None, |target| {
                Outcome::Workspace(Request::RevealWebhook {
                    revision: revision.to_owned(),
                    target,
                })
            }),
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, view: &View) -> Outcome {
        let revision = match view {
            View::Sleep { revision, .. } | View::Schedules { revision, .. } => revision.clone(),
            _ => return Outcome::None,
        };
        // One armed key — `y` fires, everything else cancels.
        if let Some(arm) = self.armed.take() {
            return if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                Self::confirm(&revision, arm, view)
            } else {
                Outcome::None
            };
        }
        if self.draft.is_some() {
            return self.draft_key(key, view, &revision);
        }
        self.browse_key(key, view)
    }

    /// Keys inside the create/edit form — the form swallows every key
    /// until saved or cancelled; a frozen review answers only y/Esc.
    fn draft_key(&mut self, key: KeyEvent, view: &View, revision: &str) -> Outcome {
        if let Some((_, draft)) = &self.draft
            && draft.mode == DraftMode::Review
        {
            return match (key.code, key.modifiers.is_empty()) {
                (KeyCode::PageUp, _) => {
                    self.scroll = self.scroll.saturating_sub(8);
                    Outcome::None
                }
                (KeyCode::PageDown, _) => {
                    self.scroll = self.scroll.saturating_add(8);
                    Outcome::None
                }
                (KeyCode::Char('y'), true) => {
                    let tasks = match view {
                        View::Schedules { tasks, .. } => tasks.as_slice(),
                        _ => &[],
                    };
                    self.draft_send(revision, tasks)
                }
                (KeyCode::Esc, _) => {
                    self.draft = None;
                    Outcome::None
                }
                _ => Outcome::None,
            };
        }
        let tasks = match view {
            View::Schedules { tasks, .. } => tasks.as_slice(),
            _ => &[],
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.draft = None;
                Outcome::None
            }
            (KeyCode::Char('s'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.draft_send(revision, tasks)
            }
            _ => {
                if let Some((_, draft)) = &mut self.draft {
                    draft.edit(key);
                }
                Outcome::None
            }
        }
    }

    /// Keys on the sleep sheet and the task listing — `Esc` closes.
    fn browse_key(&mut self, key: KeyEvent, view: &View) -> Outcome {
        if key.code == KeyCode::Esc {
            return Outcome::Close;
        }
        match view {
            View::Sleep { asleep, .. } => match key.code {
                KeyCode::Enter => {
                    self.armed = Some(if *asleep { Arm::SleepOff } else { Arm::SleepOn });
                    Outcome::None
                }
                _ => Outcome::None,
            },
            View::Schedules { tasks, .. } => {
                if key.modifiers.is_empty() {
                    match key.code {
                        KeyCode::Up => {
                            self.cursor = self.cursor.saturating_sub(1);
                            self.scroll = 0;
                            return Outcome::None;
                        }
                        KeyCode::Down => {
                            self.cursor = (self.cursor + 1).min(tasks.len().saturating_sub(1));
                            self.scroll = 0;
                            return Outcome::None;
                        }
                        KeyCode::PageUp => {
                            self.scroll = self.scroll.saturating_sub(8);
                            return Outcome::None;
                        }
                        KeyCode::PageDown => {
                            self.scroll = self.scroll.saturating_add(8);
                            return Outcome::None;
                        }
                        KeyCode::Char('n') => {
                            self.draft = Some((None, Draft::new()));
                            return Outcome::None;
                        }
                        _ => {}
                    }
                }
                self.task_key(key, tasks)
            }
            _ => Outcome::None,
        }
    }

    /// Keys on the selected task row.
    fn task_key(&mut self, key: KeyEvent, tasks: &[MaySchedule]) -> Outcome {
        let Some(task) = tasks.get(self.cursor) else {
            return Outcome::None;
        };
        match key.code {
            KeyCode::Char('e') if key.modifiers.is_empty() => {
                self.draft = Some((Some(self.cursor), Draft::from_task(task)));
                Outcome::None
            }
            KeyCode::Char('a') if !task.approved => {
                self.armed = Some(Arm::Approve(self.cursor));
                Outcome::None
            }
            KeyCode::Char('r') if task.approved => {
                self.armed = Some(Arm::Run(self.cursor));
                Outcome::None
            }
            KeyCode::Char('t') => {
                self.armed = Some(if task.enabled {
                    Arm::Disable(self.cursor)
                } else {
                    Arm::Enable(self.cursor)
                });
                Outcome::None
            }
            KeyCode::Char('d') => {
                self.armed = Some(Arm::Remove(self.cursor));
                Outcome::None
            }
            KeyCode::Char('v')
                if matches!(task.draft.trigger, MayScheduleTrigger::Webhook { .. }) =>
            {
                self.armed = Some(Arm::Reveal(self.cursor));
                Outcome::None
            }
            _ => Outcome::None,
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, view: &View) -> String {
        match view {
            View::Sleep {
                asleep,
                here,
                reminders,
                ..
            } => self.draw_sleep(frame, area, *asleep, *here, *reminders),
            View::Schedules {
                tasks,
                webhook,
                profile,
                ..
            } => self.draw_schedules(frame, area, tasks, webhook.as_ref(), profile),
            _ => String::new(),
        }
    }

    /// The sleep sheet.
    fn draw_sleep(
        &self,
        frame: &mut Frame,
        area: Rect,
        asleep: bool,
        here: bool,
        reminders: u64,
    ) -> String {
        let mut lines = vec![Line::from(format!(
            "State      {}",
            if asleep { "asleep" } else { "awake" }
        ))];
        if asleep {
            lines.push(Line::from(format!(
                "Run in     {}",
                if here {
                    "this session"
                } else {
                    "another session"
                }
            )));
        }
        lines.push(Line::from(format!("Reminders  {reminders}")));
        let scroll = Paragraph::new(lines).scroll((self.scroll, 0));
        frame.render_widget(scroll, area);
        match self.armed {
            Some(Arm::SleepOff) => "y confirm /sleep off  Esc cancel".to_owned(),
            Some(Arm::SleepOn) => "y confirm /sleep  Esc cancel".to_owned(),
            _ if asleep => "Enter turn off  Esc back  Ctrl+R refresh".to_owned(),
            _ => "Enter sleep  Esc back  Ctrl+R refresh".to_owned(),
        }
    }

    /// The schedules view — form or listing.
    fn draw_schedules(
        &self,
        frame: &mut Frame,
        area: Rect,
        tasks: &[MaySchedule],
        webhook: Option<&flyco_core::may::MayWebhook>,
        profile: &str,
    ) -> String {
        if let Some((editing, draft)) = &self.draft {
            self.draw_draft(frame, area, *editing, draft);
            return if draft.mode == DraftMode::Review {
                "y confirm saving over an approved task  Esc discard".to_owned()
            } else {
                draft.invalid.as_ref().map_or_else(
                    || "Tab next  ←/→ cycle field  Ctrl+S save  Esc cancel".to_owned(),
                    |reason| format!("{reason} — fix it or Esc cancel"),
                )
            };
        }
        let mut lines = vec![Line::from(format!("Profile    {profile}")).cyan()];
        // The selected task's block first — its detail stays visible.
        if let Some(selected) = tasks.get(self.cursor) {
            let cursor = self.cursor;
            lines.extend(self.task_lines(cursor, selected, webhook));
        }
        for (index, task) in tasks.iter().enumerate() {
            if index != self.cursor {
                lines.extend(self.task_lines(index, task, webhook));
            }
        }
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((self.scroll, 0)),
            area,
        );
        self.schedules_hint(tasks)
    }

    /// One task's listing block — the selected row carries the full
    /// detail.
    fn task_lines(
        &self,
        index: usize,
        task: &MaySchedule,
        webhook: Option<&flyco_core::may::MayWebhook>,
    ) -> Vec<Line<'static>> {
        let selected = index == self.cursor;
        let marker = if selected { ">" } else { " " };
        let status = match task.last_run_status {
            Some(flyco_core::may::MayRunStatus::Running) => "running",
            Some(flyco_core::may::MayRunStatus::Success) => "ok",
            Some(flyco_core::may::MayRunStatus::Failed) => "failed",
            Some(flyco_core::may::MayRunStatus::Interrupted) => "interrupted",
            None => "never run",
        };
        let mut lines = vec![Line::from(format!(
            "{marker} {}  {}  {}{}",
            task.draft.name,
            status,
            if task.approved {
                "approved"
            } else {
                "unapproved"
            },
            if task.enabled {
                "  enabled"
            } else {
                "  disabled"
            },
        ))];
        if !selected {
            return lines;
        }
        lines.push(Line::from(format!(
            "    trigger  {}",
            trigger_label(&task.draft.trigger)
        )));
        lines.push(Line::from(format!(
            "    timeout {}s   network {}",
            task.draft.timeout_secs,
            if task.draft.needs_network {
                "on"
            } else {
                "off"
            }
        )));
        if let Some(at) = &task.last_run_at {
            lines.push(Line::from(format!("    last run {at}")));
        }
        match &task.draft.script {
            MayScript::Inline { text } => {
                for line in text.lines() {
                    lines.push(Line::from(format!("    {line}")).dark_gray());
                }
            }
            MayScript::Path { path } => {
                lines.push(Line::from(format!("    script {path}")).dark_gray());
                lines.push(Line::from(
                    "    Runs the file at this path, including future edits",
                ));
            }
        }
        if let Some(output) = task.last_run_output.as_deref() {
            for line in output.lines() {
                lines.push(Line::from(format!("    {line}")).dark_gray());
            }
        }
        if let Some(webhook) = webhook
            && webhook.target == task.target
        {
            lines.push(Line::from(format!("    webhook  {}", webhook.path)).yellow());
            if let Some(url) = &webhook.public_url {
                lines.push(Line::from(format!("             {url}")).yellow());
            }
        }
        lines
    }

    /// The form — review shows the full proposed draft, frozen.
    fn draw_draft(&self, frame: &mut Frame, area: Rect, editing: Option<usize>, draft: &Draft) {
        let row = |field: Field, label: &str, value: String| {
            if draft.field == field {
                Line::from(format!(">{label:<10} {value}")).bold()
            } else {
                Line::from(format!(" {label:<10} {value}"))
            }
        };
        let mut lines = vec![
            Line::from(if draft.mode == DraftMode::Review {
                "Review — the task is approved".to_owned()
            } else if editing.is_some() {
                "Edit task".to_owned()
            } else {
                "New task".to_owned()
            })
            .cyan(),
            row(Field::Name, "Name", draft.name.text().to_owned()),
            row(
                Field::Trigger,
                "Trigger",
                format!(
                    "{}  {}",
                    TRIGGERS[draft.trigger_kind],
                    draft.trigger_text.text()
                ),
            ),
        ];
        if TRIGGERS[draft.trigger_kind] == "webhook" {
            lines.push(row(
                Field::Secret,
                "Secret name",
                draft.sig_secret.text().to_owned(),
            ));
            lines.push(row(
                Field::Header,
                "Header",
                draft.sig_header.text().to_owned(),
            ));
        }
        for (first, line) in draft.script.text().lines().enumerate() {
            if first == 0 {
                lines.push(row(
                    Field::Script,
                    "Script",
                    format!(
                        "{}  {}",
                        if draft.script_path { "path" } else { "inline" },
                        line
                    ),
                ));
            } else {
                lines.push(Line::from(format!("   {line}")));
            }
        }
        if draft.script.text().is_empty() {
            lines.push(row(
                Field::Script,
                "Script",
                if draft.script_path {
                    "path".to_owned()
                } else {
                    "inline".to_owned()
                },
            ));
        }
        lines.push(row(
            Field::Timeout,
            "Timeout",
            format!("{}s", draft.timeout.text()),
        ));
        lines.push(row(
            Field::Network,
            "Network",
            if draft.network {
                "on".to_owned()
            } else {
                "off".to_owned()
            },
        ));
        if let Some(reason) = &draft.invalid {
            lines.push(Line::from(format!(" {reason}")).red());
        }
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((self.scroll, 0)),
            area,
        );
    }

    /// The footer for the listing.
    fn schedules_hint(&self, tasks: &[MaySchedule]) -> String {
        match self.armed {
            Some(Arm::SleepOn | Arm::SleepOff) => String::new(),
            Some(Arm::Approve(_)) => {
                "y confirm approve — re-approves the listed script  Esc cancel".to_owned()
            }
            Some(Arm::Run(_)) => "y confirm run now  Esc cancel".to_owned(),
            Some(Arm::Remove(_)) => "y confirm delete  Esc cancel".to_owned(),
            Some(Arm::Enable(_)) => "y confirm enable  Esc cancel".to_owned(),
            Some(Arm::Disable(_)) => "y confirm disable  Esc cancel".to_owned(),
            Some(Arm::Reveal(_)) => "y confirm reveal webhook address  Esc cancel".to_owned(),
            _ if tasks.is_empty() => "n new task  Esc back  Ctrl+R refresh".to_owned(),
            _ => "n new  e edit  a approve  r run  t toggle  v reveal  d delete  PgUp/PgDn scroll  Ctrl+R refresh  Esc back".to_owned(),
        }
    }
}

/// The trigger's one-line label — times, event names and signature
/// secret NAMES only.
fn trigger_label(trigger: &MayScheduleTrigger) -> String {
    match trigger {
        MayScheduleTrigger::Once { at } => format!("once {at}"),
        MayScheduleTrigger::Cron { expression } => format!("cron {expression}"),
        MayScheduleTrigger::Event { name } => format!("event {name}"),
        MayScheduleTrigger::Webhook { signature } => signature.as_ref().map_or_else(
            || "webhook".to_owned(),
            |signature| format!("webhook signed {}/{}", signature.secret, signature.header),
        ),
    }
}
