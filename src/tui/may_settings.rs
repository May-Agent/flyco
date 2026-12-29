//! May's home-wide settings. Enter commits a field to the local draft;
//! only Ctrl+S submits a revision-bound write.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::may::settings::{CommandPriority, NetworkMode, ToolDescription};
use flyco_core::may::{MaySettings, MayWorkspaceRequest};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::widgets::Paragraph;

use super::input::Composer;
use super::may_connections::draw_list;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Iterations,
    Priority,
    Jobs,
    Network,
    Hosts,
    Titles,
    Warn,
    Tokens,
    Speed,
    Suggestions,
    Recap,
    Idle,
    Recent,
    Font,
    Theme,
}

const FIELDS: [(Field, &str); 15] = [
    (Field::Iterations, "Iterations per turn"),
    (Field::Priority, "Command priority"),
    (Field::Jobs, "Parallel jobs"),
    (Field::Network, "Sandbox network"),
    (Field::Hosts, "Host patterns"),
    (Field::Titles, "Command titles"),
    (Field::Warn, "Warn on model change"),
    (Field::Tokens, "Token usage"),
    (Field::Speed, "Decode speed"),
    (Field::Suggestions, "Prompt suggestions"),
    (Field::Recap, "Automatic recaps"),
    (Field::Idle, "Recap after (minutes)"),
    (Field::Recent, "Archive after (hours)"),
    (Field::Font, "May web font"),
    (Field::Theme, "May web theme"),
];

impl Field {
    fn value(self, data: &MaySettings) -> String {
        let prefs = &data.preferences;
        let toggle = |enabled| if enabled { "On" } else { "Off" };
        match self {
            Self::Priority => match data.sandbox.command_priority {
                CommandPriority::Normal => "Normal",
                CommandPriority::Low => "Low",
                CommandPriority::Lowest => "Lowest",
            },
            Self::Network => match prefs.network_policy_mode {
                NetworkMode::Disabled => "Unrestricted",
                NetworkMode::Restricted => "Block all",
                NetworkMode::AllowList => "Allow listed hosts",
                NetworkMode::DenyList => "Block listed hosts",
            },
            Self::Titles => match prefs.tool_description_mode {
                ToolDescription::PatternOnly => "Patterns only",
                ToolDescription::PatternWithFastFallback => "Patterns, then fast model",
                ToolDescription::ModelAndPattern => "Model and patterns",
            },
            Self::Warn => toggle(prefs.warn_on_model_change),
            Self::Tokens => toggle(prefs.show_token_usage),
            Self::Speed => toggle(prefs.show_decode_speed),
            Self::Suggestions => toggle(data.suggestions.enabled),
            Self::Recap => toggle(data.recap.auto),
            Self::Iterations => return data.max_iterations.to_string(),
            Self::Jobs => {
                return data
                    .sandbox
                    .job_pool_size
                    .map_or_else(String::new, |n| n.to_string());
            }
            Self::Hosts => return prefs.network_policy_hosts.join("\n"),
            Self::Recent => return data.sessions.recent_hours.to_string(),
            Self::Idle => return data.recap.idle_minutes.to_string(),
            Self::Font => &data.appearance.font,
            Self::Theme => &data.appearance.theme,
        }
        .to_owned()
    }

    fn change(self, data: &mut MaySettings) -> Option<Composer> {
        let prefs = &mut data.preferences;
        match self {
            Self::Priority => {
                data.sandbox.command_priority = match data.sandbox.command_priority {
                    CommandPriority::Normal => CommandPriority::Low,
                    CommandPriority::Low => CommandPriority::Lowest,
                    CommandPriority::Lowest => CommandPriority::Normal,
                }
            }
            Self::Network => {
                prefs.network_policy_mode = match prefs.network_policy_mode {
                    NetworkMode::Disabled => NetworkMode::Restricted,
                    NetworkMode::Restricted => NetworkMode::AllowList,
                    NetworkMode::AllowList => NetworkMode::DenyList,
                    NetworkMode::DenyList => NetworkMode::Disabled,
                }
            }
            Self::Titles => {
                prefs.tool_description_mode = match prefs.tool_description_mode {
                    ToolDescription::PatternOnly => ToolDescription::PatternWithFastFallback,
                    ToolDescription::PatternWithFastFallback => ToolDescription::ModelAndPattern,
                    ToolDescription::ModelAndPattern => ToolDescription::PatternOnly,
                }
            }
            Self::Warn => prefs.warn_on_model_change ^= true,
            Self::Tokens => prefs.show_token_usage ^= true,
            Self::Speed => prefs.show_decode_speed ^= true,
            Self::Suggestions => data.suggestions.enabled ^= true,
            Self::Recap => data.recap.auto ^= true,
            _ => {
                let mut editor = Composer::default();
                editor.set_text(self.value(data));
                return Some(editor);
            }
        }
        None
    }

    fn commit(self, data: &mut MaySettings, text: &str) -> Result<(), &'static str> {
        let number = || {
            text.trim()
                .parse()
                .map_err(|_| "Enter a non-negative integer")
        };
        match self {
            Self::Iterations => data.max_iterations = number()?,
            Self::Idle => data.recap.idle_minutes = number()?,
            Self::Recent => data.sessions.recent_hours = number()?,
            Self::Jobs => {
                data.sandbox.job_pool_size = if text.trim().is_empty() {
                    None
                } else {
                    Some(
                        text.trim()
                            .parse()
                            .map_err(|_| "Enter a positive integer or leave blank for automatic")?,
                    )
                }
            }
            Self::Hosts => {
                data.preferences.network_policy_hosts = text
                    .lines()
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            Self::Font => text.clone_into(&mut data.appearance.font),
            Self::Theme => text.clone_into(&mut data.appearance.theme),
            _ => return Err("Not an editable text field"),
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct SettingsEditor {
    cursor: usize,
    draft: Option<Box<MaySettings>>,
    editor: Option<Composer>,
    error: Option<&'static str>,
}

impl SettingsEditor {
    pub(super) fn dirty(&self, original: &MaySettings) -> bool {
        self.editor.is_some() || self.draft.as_deref().is_some_and(|draft| draft != original)
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(editor) = self.editor.as_mut() {
            if FIELDS[self.cursor].0 == Field::Hosts {
                editor.insert_raw_str(text);
            } else {
                editor.insert_str(text);
            }
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, original: &MaySettings, revision: &str) -> Outcome {
        let field = FIELDS[self.cursor].0;
        let save = key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('s');
        self.error = None;
        if let Some(editor) = &mut self.editor {
            if key.code == KeyCode::Esc {
                self.editor = None;
                return Outcome::None;
            }
            if !save && (key.code != KeyCode::Enter || field == Field::Hosts) {
                editor.edit_document(key);
                return Outcome::None;
            }
            let draft = self.draft.get_or_insert_with(|| Box::new(original.clone()));
            if let Err(error) = field.commit(draft, editor.text()) {
                self.error = Some(error);
                return Outcome::None;
            }
            self.editor = None;
            if !save {
                return Outcome::None;
            }
        }
        if save {
            if let Some(settings) = self.draft.as_ref()
                && settings.as_ref() != original
            {
                return Outcome::Workspace(MayWorkspaceRequest::SaveSettings {
                    revision: revision.to_owned(),
                    settings: settings.clone(),
                });
            }
        } else if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Esc => return Outcome::Close,
                KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
                KeyCode::Down => self.cursor = (self.cursor + 1).min(FIELDS.len() - 1),
                KeyCode::Enter | KeyCode::Char(' ') => {
                    let draft = self.draft.get_or_insert_with(|| Box::new(original.clone()));
                    self.editor = field.change(draft);
                }
                _ => {}
            }
        }
        Outcome::None
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        original: &MaySettings,
    ) -> &'static str {
        let data = self.draft.as_deref().unwrap_or(original);
        if let Some(editor) = &self.editor {
            let (field, title) = FIELDS[self.cursor];
            let [label, body, error] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(area);
            frame.render_widget(Paragraph::new(title).cyan(), label);
            draw_document(frame, body, editor);
            frame.render_widget(
                Paragraph::new(self.error.unwrap_or_default()).yellow(),
                error,
            );
            return match field {
                Field::Hosts => "One host per line  Ctrl+S save  Esc cancel",
                Field::Jobs => "Blank: automatic  Enter apply  Esc cancel",
                Field::Iterations => "0: unlimited  Enter apply  Esc cancel",
                _ => "Enter apply  Esc cancel",
            };
        }
        draw_list(
            frame,
            area,
            self.cursor,
            FIELDS.iter().map(|&(field, title)| {
                let value = match field {
                    Field::Hosts => {
                        format!("{} patterns", data.preferences.network_policy_hosts.len())
                    }
                    Field::Jobs if data.sandbox.job_pool_size.is_none() => "Automatic".to_owned(),
                    Field::Iterations if data.max_iterations == 0 => "Unlimited".to_owned(),
                    _ => field.value(data),
                };
                format!("{title:<22} {value}")
            }),
        );
        if self.dirty(original) {
            "Enter edit  Ctrl+S save  Ctrl+R reload  Esc discard"
        } else {
            "Enter change  Ctrl+R refresh  Esc back"
        }
    }
}
