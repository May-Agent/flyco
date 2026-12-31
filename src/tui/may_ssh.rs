//! Private SSH servers — the daemon harness's `ssh.rs` enforces the
//! profile binding, the hash and the readback; this overlay only
//! composes signed requests. Writes freeze on `y`-confirmed arms
//! naming the profile, the server and the consequence; a fresh sheet
//! drops arms and drafts, and `Esc` on the listing hands `Close` back.

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::may::{MaySshChange, MaySshSheet, MayWorkspaceRequest as Request};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::input::Composer;
use super::may_profiles::ProfilesOutcome as Outcome;

/// What an armed `y` sends — revision, profile and change frozen at
/// arm time; `target` is the named row's destination at arm, so a
/// reordered or rewritten sheet can never redirect the write.
struct Arm {
    revision: String,
    profile: String,
    change: MaySshChange,
    target: String,
}

/// The add form — two fields, never a draft of an existing row.
struct Draft {
    name: Composer,
    target: Composer,
    /// `false` name, `true` target.
    on_target: bool,
    /// Why the last submit stayed open — shown beside the hint.
    invalid: Option<&'static str>,
}

impl Draft {
    fn new() -> Self {
        Self {
            name: Composer::default(),
            target: Composer::default(),
            on_target: false,
            invalid: None,
        }
    }

    fn invalid_reason(&self) -> Option<&'static str> {
        if self.name.text().trim().is_empty() {
            return Some("name is empty");
        }
        if self.target.text().trim().is_empty() {
            return Some("target is empty");
        }
        None
    }

    const fn editor(&mut self) -> &mut Composer {
        if self.on_target {
            &mut self.target
        } else {
            &mut self.name
        }
    }

    fn paste(&mut self, text: &str) {
        self.editor().insert_str(text);
    }

    fn edit(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Tab => self.on_target = !self.on_target,
            _ => {
                self.editor().edit_document(key);
            }
        }
    }
}

/// The SSH tool — the server listing, its add form and the arm.
pub(super) struct Ssh {
    armed: Option<Arm>,
    cursor: usize,
    scroll: u16,
    draft: Option<Draft>,
}

impl Ssh {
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

    /// A form open — the caller treats refresh and back accordingly.
    pub(super) const fn editing(&self) -> bool {
        self.draft.is_some()
    }

    /// Text pasted while the add form is open goes to the focused
    /// field — nothing pastes under an armed confirm.
    pub(super) fn paste(&mut self, text: &str) {
        if self.armed.is_none()
            && let Some(draft) = &mut self.draft
        {
            draft.paste(text);
        }
    }

    /// Arms the change against the sheet's own revision and profile —
    /// the named row's target is frozen so the confirm cannot send
    /// the write at a different destination.
    fn arm(&mut self, sheet: &MaySshSheet, change: MaySshChange) {
        let target = match &change {
            MaySshChange::Add { target, .. } => target.clone(),
            MaySshChange::SetAttached { name, .. } | MaySshChange::Remove { name } => sheet
                .servers
                .iter()
                .find(|server| server.name == *name)
                .map_or_else(String::new, |server| server.target.clone()),
        };
        self.armed = Some(Arm {
            revision: sheet.revision.clone(),
            profile: sheet.profile.clone(),
            change,
            target,
        });
        self.scroll = 0;
    }

    /// `y` sends only while the sheet still backs the arm — the same
    /// revision and profile, and the named row unchanged.
    fn confirm(&mut self, sheet: &MaySshSheet) -> Outcome {
        let Some(arm) = self.armed.take() else {
            return Outcome::None;
        };
        if arm.revision != sheet.revision || arm.profile != sheet.profile {
            return Outcome::None;
        }
        let named = match &arm.change {
            MaySshChange::Add { name, .. }
            | MaySshChange::SetAttached { name, .. }
            | MaySshChange::Remove { name } => name,
        };
        let current = sheet.servers.iter().find(|server| server.name == *named);
        match &arm.change {
            MaySshChange::Add { .. } => {
                if current.is_some() {
                    return Outcome::None;
                }
            }
            MaySshChange::SetAttached { attached, .. } => {
                if current.is_none_or(|server| {
                    server.target != arm.target || server.attached == *attached
                }) {
                    return Outcome::None;
                }
            }
            MaySshChange::Remove { .. } => {
                if current.is_none_or(|server| server.target != arm.target) {
                    return Outcome::None;
                }
            }
        }
        Outcome::Workspace(Request::ChangeSsh {
            revision: arm.revision,
            profile: arm.profile,
            change: Box::new(arm.change),
        })
    }

    pub(super) fn key(&mut self, key: KeyEvent, sheet: &MaySshSheet) -> Outcome {
        if self.armed.is_some() {
            match key.code {
                KeyCode::PageDown => self.scroll = self.scroll.saturating_add(8),
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                KeyCode::Char('y') if key.modifiers.is_empty() => {
                    return self.confirm(sheet);
                }
                KeyCode::Esc => self.armed = None,
                _ => {}
            }
            return Outcome::None;
        }
        if self.draft.is_some() {
            return self.draft_key(key, sheet);
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Esc => return Outcome::Close,
                KeyCode::Up => {
                    self.cursor = self.cursor.saturating_sub(1);
                    self.scroll = 0;
                }
                KeyCode::Down => {
                    self.cursor = (self.cursor + 1).min(sheet.servers.len().saturating_sub(1));
                    self.scroll = 0;
                }
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                KeyCode::PageDown => self.scroll = self.scroll.saturating_add(8),
                KeyCode::Char('a') => {
                    self.draft = Some(Draft::new());
                    self.scroll = 0;
                }
                KeyCode::Enter => {
                    if let Some(server) = sheet.servers.get(self.cursor) {
                        self.arm(
                            sheet,
                            MaySshChange::SetAttached {
                                name: server.name.clone(),
                                attached: !server.attached,
                            },
                        );
                    }
                }
                KeyCode::Char('d') => {
                    if let Some(server) = sheet.servers.get(self.cursor) {
                        self.arm(
                            sheet,
                            MaySshChange::Remove {
                                name: server.name.clone(),
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        Outcome::None
    }

    /// Keys inside the add form — `Enter` arms the typed write;
    /// `Esc` drops the form.
    fn draft_key(&mut self, key: KeyEvent, sheet: &MaySshSheet) -> Outcome {
        let Some(draft) = &mut self.draft else {
            return Outcome::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.draft = None;
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                if let Some(reason) = draft.invalid_reason() {
                    draft.invalid = Some(reason);
                } else {
                    let draft = self.draft.take().expect("draft just checked");
                    self.arm(
                        sheet,
                        MaySshChange::Add {
                            name: draft.name.text().trim().to_owned(),
                            target: draft.target.text().trim().to_owned(),
                        },
                    );
                }
            }
            _ => {
                draft.edit(key);
            }
        }
        Outcome::None
    }

    fn server_lines(lines: &mut Vec<Line<'static>>, sheet: &MaySshSheet, cursor: usize) {
        for (index, server) in sheet.servers.iter().enumerate().skip(cursor) {
            let mark = if index == cursor { ">" } else { " " };
            lines.push(Line::from(format!("{mark} {}", server.name)));
            lines.push(Line::from(format!("  Target: {}", server.target)).dim());
            lines.push(
                Line::from(format!(
                    "  Platform: {} {}",
                    server.platform.os, server.platform.arch
                ))
                .dim(),
            );
            lines.push(
                Line::from(format!(
                    "  {}",
                    if server.attached {
                        "Attached to this profile"
                    } else {
                        "Not attached"
                    }
                ))
                .dim(),
            );
        }
        if sheet.servers.is_empty() {
            lines.push(Line::from("No SSH servers — a registers one."));
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, sheet: &MaySshSheet) -> &'static str {
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(format!("Profile: {}", sheet.profile)).cyan());
        if let Some(arm) = &self.armed {
            match &arm.change {
                MaySshChange::Add { name, target } => {
                    lines.push(Line::from(format!("Probe and add {name}")).yellow());
                    lines.push(Line::from(format!("Target: {target}")).dim());
                }
                MaySshChange::SetAttached { name, attached } => {
                    lines.push(
                        Line::from(if *attached {
                            format!("Attach {name} to {}", arm.profile)
                        } else {
                            format!("Detach {name} from {}", arm.profile)
                        })
                        .yellow(),
                    );
                    lines.push(Line::from(format!("Target: {}", arm.target)).dim());
                }
                MaySshChange::Remove { name } => {
                    lines.push(Line::from(format!("Remove {name} from all profiles")).yellow());
                    lines.push(Line::from(format!("Target: {}", arm.target)).dim());
                }
            }
            frame.render_widget(
                Paragraph::new(lines)
                    .scroll((self.scroll, 0))
                    .wrap(Wrap { trim: false }),
                area,
            );
            return "y confirm  Esc cancel";
        }
        if let Some(draft) = &self.draft {
            let name_mark = if draft.on_target { " " } else { ">" };
            let target_mark = if draft.on_target { ">" } else { " " };
            lines.push(Line::from(format!(
                "{name_mark} Name: {}",
                draft.name.text()
            )));
            lines.push(Line::from(format!(
                "{target_mark} Target (user@host[:port]): {}",
                draft.target.text()
            )));
            if let Some(reason) = draft.invalid {
                lines.push(Line::from(reason.to_owned()).yellow());
            }
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
            return "Tab field  Enter review  Esc cancel";
        }
        Self::server_lines(&mut lines, sheet, self.cursor);
        frame.render_widget(
            Paragraph::new(lines)
                .scroll((self.scroll, 0))
                .wrap(Wrap { trim: false }),
            area,
        );
        "a add  Enter attach/detach  d remove  Ctrl+R refresh  Esc back"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flyco_core::may::{MaySshChange, MaySshPlatform, MaySshServer, MaySshSheet};

    fn sheet() -> MaySshSheet {
        MaySshSheet {
            revision: "rev-1".to_owned(),
            profile: "prof-1".to_owned(),
            servers: vec![
                MaySshServer {
                    name: "build".to_owned(),
                    target: "ci@builder.example:22".to_owned(),
                    platform: MaySshPlatform {
                        os: "Linux".to_owned(),
                        arch: "x86_64".to_owned(),
                    },
                    attached: true,
                },
                MaySshServer {
                    name: "gpu".to_owned(),
                    target: "gpu.internal".to_owned(),
                    platform: MaySshPlatform {
                        os: "Darwin".to_owned(),
                        arch: "arm64".to_owned(),
                    },
                    attached: false,
                },
            ],
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::empty())
    }

    fn sent(outcome: &Outcome) -> &Request {
        let Outcome::Workspace(request) = outcome else {
            panic!("a workspace request");
        };
        request
    }

    #[test]
    fn ssh_toggle_arms_then_sends_the_frozen_row() {
        let sheet = sheet();
        let mut tool = Ssh::new();
        tool.key(key(KeyCode::Down), &sheet);
        tool.key(key(KeyCode::Enter), &sheet);
        let outcome = tool.key(key(KeyCode::Char('y')), &sheet);
        let Request::ChangeSsh {
            revision,
            profile,
            change,
        } = sent(&outcome)
        else {
            panic!("an ssh change");
        };
        assert_eq!(revision, "rev-1");
        assert_eq!(profile, "prof-1");
        assert_eq!(
            **change,
            MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }
        );
    }

    #[test]
    fn ssh_a_reordered_sheet_never_redirects_the_arm() {
        let mut sheet = sheet();
        let mut tool = Ssh::new();
        // Arm the toggle on `gpu` then reorder the rows — `y` sends
        // only while the named row still holds its armed state.
        tool.key(key(KeyCode::Down), &sheet);
        tool.key(key(KeyCode::Enter), &sheet);
        sheet.servers.reverse();
        let outcome = tool.key(key(KeyCode::Char('y')), &sheet);
        let Request::ChangeSsh { change, .. } = sent(&outcome) else {
            panic!("an ssh change");
        };
        assert_eq!(
            **change,
            MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }
        );
        // A rewritten destination under the same name drops the arm.
        sheet.servers.reverse();
        tool.key(key(KeyCode::Up), &sheet);
        tool.key(key(KeyCode::Enter), &sheet);
        if let Some(server) = sheet.servers.iter_mut().find(|s| s.name == "build") {
            server.target = "elsewhere.example".to_owned();
        }
        assert!(matches!(
            tool.key(key(KeyCode::Char('y')), &sheet),
            Outcome::None
        ));
        // A fresh revision drops it too.
        tool.key(key(KeyCode::Down), &sheet);
        tool.key(key(KeyCode::Enter), &sheet);
        sheet.revision = "rev-2".to_owned();
        assert!(matches!(
            tool.key(key(KeyCode::Char('y')), &sheet),
            Outcome::None
        ));
    }

    #[test]
    fn ssh_remove_and_add_arm_and_cancel() {
        let sheet = sheet();
        let mut tool = Ssh::new();
        // `d` arms remove; Esc cancels without a send.
        tool.key(key(KeyCode::Char('d')), &sheet);
        tool.key(key(KeyCode::Esc), &sheet);
        assert!(tool.armed.is_none());
        // `a` opens the form; Enter arms the typed draft; `y` sends.
        tool.key(key(KeyCode::Char('a')), &sheet);
        tool.paste("edge");
        tool.key(key(KeyCode::Tab), &sheet);
        tool.paste("ops@edge.example:2222");
        tool.key(key(KeyCode::Enter), &sheet);
        let outcome = tool.key(key(KeyCode::Char('y')), &sheet);
        let Request::ChangeSsh { change, .. } = sent(&outcome) else {
            panic!("an ssh change");
        };
        assert_eq!(
            **change,
            MaySshChange::Add {
                name: "edge".to_owned(),
                target: "ops@edge.example:2222".to_owned(),
            }
        );
        // An empty form stays open with its reason, never arms.
        tool.key(key(KeyCode::Char('a')), &sheet);
        tool.key(key(KeyCode::Enter), &sheet);
        assert!(tool.armed.is_none() && tool.draft.is_some());
    }

    #[test]
    fn ssh_draw_focuses_the_armed_row_only() {
        use ratatui::{Terminal, backend::TestBackend};

        let sheet = sheet();
        let mut tool = Ssh::new();
        tool.key(key(KeyCode::Down), &sheet);
        tool.key(key(KeyCode::Enter), &sheet);
        let mut term = Terminal::new(TestBackend::new(80, 10)).expect("terminal");
        term.draw(|frame| {
            let area = frame.area();
            tool.draw(frame, area, &sheet);
        })
        .expect("draw");
        let screen = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(screen.contains("Attach gpu"));
        assert!(screen.contains("gpu.internal"));
        // No list rows under the armed confirm.
        assert!(!screen.contains("builder.example"));
    }
}
