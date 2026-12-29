//! May's `/permission` sheet. A confirmation never survives navigation.

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::may::access::{MayAccess, MayAccessLevel as Level};
use flyco_core::may::{MayWorkspaceRequest as Request, MayWorkspaceView as View};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::may_profiles::ProfilesOutcome as Outcome;

pub(super) struct Access {
    cursor: usize,
    armed: Option<Level>,
}

const fn label(level: Level) -> &'static str {
    match level {
        Level::ReadOnly => "Read only",
        Level::ReadWrite => "Read and write",
        Level::LocalBranch => "Isolated clone, local PRs and issues",
        Level::Local => "Direct checkout writes",
        Level::PrsOnly => "Screened forge PRs, local issues",
        Level::Full => "Forge PRs and issues",
    }
}

impl Access {
    pub(super) fn new(view: &View) -> Self {
        let cursor = if let View::Access { access } = view {
            access
                .choices
                .iter()
                .position(|level| *level == access.level)
                .unwrap_or_default()
        } else {
            0
        };
        Self {
            cursor,
            armed: None,
        }
    }

    pub(super) const fn disarm(&mut self) {
        self.armed = None;
    }

    pub(super) fn key(&mut self, key: KeyEvent, access: &MayAccess) -> Outcome {
        if let Some(level) = self.armed.take() {
            return if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                Outcome::Workspace(Request::SaveAccess {
                    repo: access.repo.clone(),
                    revision: access.revision.clone(),
                    level,
                })
            } else {
                Outcome::None
            };
        }
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Left | KeyCode::Right if !access.checkouts.is_empty() => {
                let count = access.checkouts.len() + 1;
                let index = access
                    .checkouts
                    .iter()
                    .position(|name| Some(name) == access.repo.as_ref())
                    .map_or(0, |i| i + 1);
                let next = (index
                    + if key.code == KeyCode::Left {
                        count - 1
                    } else {
                        1
                    })
                    % count;
                let repo = next.checked_sub(1).map(|i| access.checkouts[i].clone());
                return Outcome::Workspace(Request::Access { repo });
            }
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(access.choices.len().saturating_sub(1));
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                self.armed = access
                    .choices
                    .get(self.cursor)
                    .copied()
                    .filter(|level| !access.saved || *level != access.level);
            }
            _ => {}
        }
        Outcome::None
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, access: &MayAccess) -> &'static str {
        let name = access.repo.as_deref().unwrap_or("Launch directory");
        let profile = access.profile.as_deref().unwrap_or("Default home");
        let mut lines = vec![
            Line::from(name).cyan(),
            Line::from(format!("Profile  {profile}")),
        ];
        if let Some(forge) = &access.forge {
            lines.push(Line::from(forge.as_str()));
        }
        let status = if access.saved {
            "Saved"
        } else if access.forge.is_some() {
            "Forge fallback"
        } else {
            "Default"
        };
        lines.push(Line::from(format!("{status}  {}", label(access.level))));
        lines.push(if access.inherited {
            Line::from("Writable through parent grant").yellow()
        } else if access.writable {
            Line::from("Direct writes allowed")
        } else {
            Line::from("No direct write grant")
        });
        if let Some(level) = self.armed {
            lines.push(Line::from(format!("Save for {name}: {}?", label(level))).yellow());
        } else {
            for (index, level) in access.choices.iter().enumerate() {
                let line = Line::from(label(*level));
                lines.push(if index == self.cursor {
                    line.reversed()
                } else {
                    line
                });
            }
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        if self.armed.is_some() {
            "y save  Esc cancel"
        } else if access.checkouts.is_empty() {
            "Up/Down select  Enter review  Ctrl+R refresh  Esc back"
        } else {
            "Left/Right project  Up/Down select  Enter review  Ctrl+R refresh"
        }
    }
}
