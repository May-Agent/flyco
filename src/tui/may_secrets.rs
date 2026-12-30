//! Private keychain editor. A pending write never owns a chat draft.

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::may::{
    MaySecretRequest as Target, MaySecretScope as Scope, MayWorkspaceRequest as Request,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::widgets::{Paragraph, Wrap};

use super::input::Composer;
use super::may_connections::draw_list;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;

#[derive(Default)]
pub(super) struct Secrets {
    cursor: usize,
    edit: Option<Draft>,
    removal: Option<Target>,
}

struct Draft {
    scope: Scope,
    name: Composer,
    value: Composer,
    entering_value: bool,
    confirm: bool,
}

const fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::Global => "Global",
        Scope::Session => "Session",
    }
}

impl Draft {
    fn new(scope: Scope, name: &str, value: &str) -> Self {
        let mut draft = Self {
            scope,
            name: Composer::default(),
            value: Composer::default(),
            entering_value: !name.is_empty(),
            confirm: false,
        };
        draft.name.set_text(name);
        draft.value.set_text(value);
        draft
    }

    const fn field(&mut self) -> &mut Composer {
        if self.entering_value {
            &mut self.value
        } else {
            &mut self.name
        }
    }

    fn target(&self) -> Target {
        Target {
            scope: self.scope,
            name: self.name.text().to_owned(),
        }
    }

    fn valid_name(&self) -> bool {
        !self.name.is_empty()
            && self
                .name
                .text()
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
    }

    fn draw(&self, frame: &mut Frame, area: Rect, entries: &[Target]) -> &'static str {
        let [scope, name, value, note] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(area);
        frame.render_widget(Paragraph::new(scope_label(self.scope)).cyan(), scope);
        let [label, field] =
            Layout::horizontal([Constraint::Length(7), Constraint::Min(1)]).areas(name);
        frame.render_widget(Paragraph::new("Name"), label);
        if self.entering_value || self.confirm {
            frame.render_widget(Paragraph::new(self.name.text()), field);
        } else {
            draw_document(frame, field, &self.name);
        }
        let masked = "*".repeat(
            self.value
                .text()
                .chars()
                .take(usize::from(value.width))
                .count(),
        );
        frame.render_widget(Paragraph::new(format!("Value  {masked}")), value);
        if self.confirm {
            let verb = if entries.contains(&self.target()) {
                "Replace"
            } else {
                "Add"
            };
            frame.render_widget(
                Paragraph::new(format!(
                    "{verb} {} in {}?",
                    self.name.text(),
                    scope_label(self.scope)
                ))
                .yellow()
                .wrap(Wrap { trim: false }),
                note,
            );
            return "y save  Esc edit";
        }
        if self.entering_value && value.width > 7 {
            let col = self.value.text()[..self.value.cursor_byte()]
                .chars()
                .count();
            frame.set_cursor_position((
                value.x
                    + u16::try_from(col + 7)
                        .unwrap_or(u16::MAX)
                        .min(value.width - 1),
                value.y,
            ));
        }
        if !self.name.is_empty() && !self.valid_name() {
            frame.render_widget(
                Paragraph::new("Use an environment variable name").yellow(),
                note,
            );
        }
        "Tab field  F2 scope  Enter review  Esc cancel"
    }
}

impl Secrets {
    pub(super) const fn editing(&self) -> bool {
        self.edit.is_some()
    }

    pub(super) fn prefill(&mut self, args: &str) {
        let (name, value) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        self.edit = Some(Draft::new(Scope::Global, name, value.trim()));
    }

    pub(super) fn disarm(&mut self) {
        self.removal = None;
        if let Some(edit) = &mut self.edit {
            edit.confirm = false;
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(edit) = &mut self.edit
            && !edit.confirm
        {
            edit.field().insert_str(text);
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, entries: &[Target], revision: &str) -> Outcome {
        if let Some(target) = self.removal.take() {
            if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                return Outcome::Workspace(Request::RemoveSecret {
                    revision: revision.to_owned(),
                    target,
                });
            }
            return Outcome::None;
        }
        if let Some(edit) = &mut self.edit {
            if edit.confirm {
                edit.confirm = false;
                if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                    let target = edit.target();
                    let value = edit.value.take_private();
                    self.edit = None;
                    return Outcome::Workspace(Request::SaveSecret {
                        revision: revision.to_owned(),
                        replace: entries.contains(&target),
                        target,
                        value,
                    });
                }
                return Outcome::None;
            }
            match key.code {
                KeyCode::Esc => self.edit = None,
                KeyCode::F(2) => {
                    edit.scope = match edit.scope {
                        Scope::Global => Scope::Session,
                        Scope::Session => Scope::Global,
                    }
                }
                KeyCode::Tab | KeyCode::BackTab => edit.entering_value = !edit.entering_value,
                KeyCode::Enter if edit.valid_name() => {
                    if edit.entering_value && !edit.value.is_empty() {
                        edit.confirm = true;
                    }
                    edit.entering_value = true;
                }
                KeyCode::Enter => {}
                _ => edit.field().edit_document(key),
            }
            return Outcome::None;
        }
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(entries.len().saturating_sub(1)),
            KeyCode::Char('n') => self.edit = Some(Draft::new(Scope::Session, "", "")),
            KeyCode::Enter => {
                if let Some(target) = entries.get(self.cursor) {
                    self.edit = Some(Draft::new(target.scope, &target.name, ""));
                }
            }
            KeyCode::Char('d') => self.removal = entries.get(self.cursor).cloned(),
            _ => {}
        }
        Outcome::None
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, entries: &[Target]) -> &'static str {
        if let Some(edit) = &self.edit {
            return edit.draw(frame, area, entries);
        }
        if let Some(target) = &self.removal {
            frame.render_widget(
                Paragraph::new(format!(
                    "Remove {} from {}?",
                    target.name,
                    scope_label(target.scope)
                ))
                .yellow()
                .wrap(Wrap { trim: false }),
                area,
            );
            return "y remove  Esc cancel";
        }
        if entries.is_empty() {
            frame.render_widget(Paragraph::new("No saved secrets"), area);
        } else {
            draw_list(
                frame,
                area,
                self.cursor,
                entries
                    .iter()
                    .map(|entry| format!("{:<9} {}", scope_label(entry.scope), entry.name)),
            );
        }
        "n new  Enter replace  d remove  Ctrl+R refresh  Esc back"
    }
}
