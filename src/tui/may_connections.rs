//! Private May connection picker. A trial keeps the same command and
//! revision while the agent asks for its model, then its mode.

use std::fmt;

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::may::{
    MayAcpAgent, MayAcpChoice, MayAcpChoiceKind, MayAcpDraft, MayDetectedAgent, MayMcpStatus,
    MayWorkspaceRequest as Request, MayWorkspaceView as View,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::input::Composer;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;
use super::mcp_registry::RegistryAction;

pub(super) struct Launch {
    pub request: Request,
    pub args: String,
}

impl Launch {
    pub(super) fn new(request: Request, args: &str) -> Self {
        Self {
            request,
            args: args.to_owned(),
        }
    }
}

impl fmt::Debug for Launch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Launch(private)")
    }
}

#[derive(Default)]
pub(super) struct Connections {
    cursor: usize,
    form: Option<Form>,
    disconnect: Option<String>,
}

#[derive(Default)]
struct Form {
    command: Composer,
    name: Composer,
    naming: bool,
    model: Option<String>,
    mode: Option<String>,
    choice: Option<(MayAcpChoice, usize)>,
    error: Option<&'static str>,
}

impl Form {
    fn field(&mut self) -> &mut Composer {
        self.model = None;
        self.mode = None;
        self.error = None;
        if self.naming {
            &mut self.name
        } else {
            &mut self.command
        }
    }

    fn submit(&mut self, revision: &str) -> Outcome {
        let Some(words) = shlex::split(self.command.text()) else {
            self.error = Some("Unbalanced quotes");
            return Outcome::None;
        };
        let mut words = words.into_iter();
        let Some(command) = words.next().filter(|s| !s.trim().is_empty()) else {
            self.error = Some("Enter a command");
            return Outcome::None;
        };
        if self.name.text().trim().is_empty() {
            self.error = Some("Enter a connection name");
            self.naming = true;
            return Outcome::None;
        }
        Outcome::Workspace(Request::ConnectAcp {
            revision: revision.to_owned(),
            draft: Box::new(MayAcpDraft {
                name: self.name.text().trim().to_owned(),
                command,
                args: words.collect(),
                model: self.model.clone(),
                mode: self.mode.clone(),
            }),
        })
    }

    fn key(&mut self, key: KeyEvent, revision: &str) -> Outcome {
        if let Some((choice, cursor)) = &mut self.choice {
            if !key.modifiers.is_empty() {
                return Outcome::None;
            }
            match key.code {
                KeyCode::Esc => self.choice = None,
                KeyCode::Up => *cursor = cursor.saturating_sub(1),
                KeyCode::Down => *cursor = (*cursor + 1).min(choice.valid.len().saturating_sub(1)),
                KeyCode::Enter => {
                    let Some(value) = choice.valid.get(*cursor).cloned() else {
                        return Outcome::None;
                    };
                    match choice.code {
                        MayAcpChoiceKind::ModelRequired => self.model = Some(value),
                        MayAcpChoiceKind::ModeRequired => self.mode = Some(value),
                    }
                    self.choice = None;
                    return self.submit(revision);
                }
                _ => {}
            }
        } else {
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => self.naming = !self.naming,
                KeyCode::Enter if key.modifiers.is_empty() => return self.submit(revision),
                KeyCode::Enter => {}
                _ => self.field().edit_document(key),
            }
        }
        Outcome::None
    }

    fn draw(&self, frame: &mut Frame, area: Rect) -> &'static str {
        if let Some((choice, cursor)) = &self.choice {
            let [title, list] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
            let label = match choice.code {
                MayAcpChoiceKind::ModelRequired => "Choose model",
                MayAcpChoiceKind::ModeRequired => "Choose mode",
            };
            frame.render_widget(Paragraph::new(label).cyan(), title);
            draw_list(frame, list, *cursor, choice.valid.iter().cloned());
            return "Enter choose  Esc edit";
        }
        let [fields, error] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
        draw_fields(
            frame,
            fields,
            &self.name,
            &self.command,
            "Command",
            self.naming,
        );
        frame.render_widget(
            Paragraph::new(self.error.unwrap_or_default()).yellow(),
            error,
        );
        "Tab field  Enter connect  Esc cancel"
    }
}

impl Connections {
    pub(super) const fn editing(&self) -> bool {
        self.form.is_some()
    }

    pub(super) fn edit(&mut self, line: String) {
        let mut form = Form::default();
        if let Some(words) = shlex::split(&line)
            && let Some(command) = words.first()
            && let Some(name) = command.rsplit('/').next()
        {
            form.name.set_text(name);
        }
        form.command.set_text(line);
        self.form = Some(form);
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(form) = &mut self.form
            && form.choice.is_none()
        {
            form.field().insert_str(text);
        }
    }

    pub(super) fn choose(&mut self, choice: MayAcpChoice) {
        if let Some(form) = &mut self.form {
            form.choice = Some((choice, 0));
        }
    }

    pub(super) fn disarm(&mut self) {
        self.disconnect = None;
    }

    pub(super) fn key(&mut self, view: &View, key: KeyEvent) -> Outcome {
        if let Some(form) = &mut self.form
            && let View::Acp { revision, .. } = view
        {
            if key.code == KeyCode::Esc && form.choice.is_none() {
                self.form = None;
                return Outcome::None;
            }
            return form.key(key, revision);
        }
        if let Some(name) = self.disconnect.take() {
            if key.modifiers.is_empty()
                && key.code == KeyCode::Char('y')
                && let View::Acp { revision, .. } = view
            {
                return Outcome::Workspace(Request::DisconnectAcp {
                    name,
                    revision: revision.clone(),
                });
            }
            return Outcome::None;
        }
        if !key.modifiers.is_empty() {
            return Outcome::None;
        }
        let len = match view {
            View::Mcp { servers, .. } => servers.len(),
            View::Acp {
                connected,
                detected,
                ..
            } => connected.len() + detected.len(),
            _ => return Outcome::None,
        };
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Char('g') if matches!(view, View::Mcp { .. }) => {
                return Outcome::Registry(Box::new(RegistryAction::List));
            }
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(len.saturating_sub(1)),
            KeyCode::Char('r') => {
                if let View::Mcp { servers, revision } = view
                    && let Some(server) = servers.get(self.cursor)
                    && !matches!(
                        server.status,
                        MayMcpStatus::Unavailable | MayMcpStatus::Connecting
                    )
                {
                    return Outcome::Workspace(Request::ReconnectMcp {
                        name: server.name.clone(),
                        revision: revision.clone(),
                    });
                }
            }
            _ => {
                if let View::Acp {
                    connected,
                    detected,
                    ..
                } = view
                {
                    self.agent_key(key.code, connected, detected);
                }
            }
        }
        Outcome::None
    }

    fn agent_key(
        &mut self,
        code: KeyCode,
        connected: &[MayAcpAgent],
        detected: &[MayDetectedAgent],
    ) {
        match code {
            KeyCode::Char('a') => self.edit(String::new()),
            KeyCode::Char('d') => {
                self.disconnect = connected.get(self.cursor).map(|agent| agent.name.clone());
            }
            KeyCode::Enter => {
                if let Some(index) = self.cursor.checked_sub(connected.len())
                    && let Some(agent) = detected.get(index)
                    && agent.connected_as.is_none()
                    && let Ok(line) = shlex::try_join(
                        std::iter::once(agent.command.as_str())
                            .chain(agent.args.iter().map(String::as_str)),
                    )
                {
                    self.edit(line);
                }
            }
            _ => {}
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, view: &View) -> &'static str {
        if let Some(form) = &self.form {
            return form.draw(frame, area);
        }
        if let Some(name) = &self.disconnect {
            frame.render_widget(Paragraph::new(format!("Disconnect {name}?")).yellow(), area);
            return "y disconnect  Esc cancel";
        }
        match view {
            View::Mcp { servers, .. } => {
                draw_list(
                    frame,
                    area,
                    self.cursor,
                    servers.iter().map(|row| {
                        let status = match row.status {
                            MayMcpStatus::Connected { tool_count } => {
                                format!("connected  {tool_count} tools")
                            }
                            MayMcpStatus::Connecting => "connecting".to_owned(),
                            MayMcpStatus::Disconnected => "disconnected".to_owned(),
                            MayMcpStatus::Unavailable => "unavailable".to_owned(),
                            MayMcpStatus::Error => "error".to_owned(),
                        };
                        format!("{}  {status}", row.name)
                    }),
                );
                "g registry  r reconnect  Ctrl+R refresh  Esc back"
            }
            View::Acp {
                connected,
                detected,
                ..
            } => {
                let saved = connected.iter().map(|row| {
                    format!(
                        "Connected  {}  {}  {}",
                        row.name,
                        row.model.as_deref().unwrap_or_default(),
                        row.mode.as_deref().unwrap_or_default()
                    )
                });
                let available = detected.iter().map(|row| {
                    format!(
                        "{}  {}  {}",
                        row.connected_as.as_deref().unwrap_or("Available"),
                        row.name,
                        row.version
                    )
                });
                draw_list(frame, area, self.cursor, saved.chain(available));
                "Enter select  a custom  d disconnect  Ctrl+R refresh"
            }
            _ => "",
        }
    }
}

pub(super) fn draw_fields(
    frame: &mut Frame,
    area: Rect,
    name: &Composer,
    command: &Composer,
    label: &str,
    naming: bool,
) {
    let [first, second] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    for (rect, title, value, active) in [
        (first, "Name", name, naming),
        (second, label, command, !naming),
    ] {
        let [caption, input] =
            Layout::horizontal([Constraint::Length(9), Constraint::Min(1)]).areas(rect);
        frame.render_widget(Paragraph::new(title).cyan(), caption);
        if active {
            draw_document(frame, input, value);
        } else {
            frame.render_widget(Paragraph::new(value.text()), input);
        }
    }
}

pub(super) fn draw_list(
    frame: &mut Frame,
    area: Rect,
    cursor: usize,
    rows: impl Iterator<Item = String>,
) {
    let skip = (cursor + 1).saturating_sub(usize::from(area.height));
    let mut lines: Vec<_> = rows
        .enumerate()
        .skip(skip)
        .take(usize::from(area.height))
        .map(|(index, text)| {
            let line = Line::from(text);
            if index == cursor {
                line.reversed()
            } else {
                line
            }
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::from("No connections"));
    }
    frame.render_widget(Paragraph::new(lines), area);
}
