//! Private subviews of `/profile`. The parent owns transport and cooldowns.

use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::may::library::LibraryRead;
use flyco_core::may::{
    MayAcpChoice, MayNativeDirectory, MaySkill, MayWorkspaceRequest as Request,
    MayWorkspaceView as View,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr as _;

use super::input::Composer;
use super::may_access::Access;
use super::may_automation::Automation;
use super::may_bots::Bots;
use super::may_connections::{Connections, Launch};
use super::may_diagnostics::Diagnostics;
use super::may_library::Library;
use super::may_peers::Peers;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_rules::Rules;
use super::may_secrets::Secrets;
use super::may_settings::SettingsEditor;
use super::may_ssh::Ssh;

enum SkillMode {
    Browse,
    Install,
    Remove,
}

pub(super) struct Workspace {
    view: View,
    editor: Composer,
    cursor: usize,
    mode: SkillMode,
    connections: Connections,
    settings: SettingsEditor,
    library: Library,
    diagnostics: Diagnostics,
    access: Access,
    secrets: Secrets,
    rules: Option<Rules>,
    automation: Option<Automation>,
    bots: Option<Bots>,
    ssh: Option<Ssh>,
    peers: Option<Peers>,
}

impl fmt::Debug for Workspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Workspace(private)")
    }
}

impl Workspace {
    pub(super) fn refreshed(
        view: &View,
        previous: Option<Self>,
        session: flyco_core::id::SessionId,
        generation: u64,
    ) -> Self {
        let mut editor = Composer::default();
        if let View::HomeMemory { content, .. } = view {
            editor.set_text(content);
            editor.move_home();
        }
        Self {
            view: view.clone(),
            editor,
            cursor: 0,
            mode: SkillMode::Browse,
            connections: Connections::default(),
            settings: SettingsEditor::default(),
            library: Library::default(),
            access: Access::new(view),
            secrets: Secrets::default(),
            rules: if let View::Rules { rules } = view {
                Some(Rules::new(rules, session, generation))
            } else {
                None
            },
            // A fresh sheet never inherits an armed confirm or an
            // open draft — each refresh re-reads. A revealed webhook
            // preselects its own row: the address is drawn only while
            // that row stays selected.
            automation: if let View::Schedules { tasks, webhook, .. } = view {
                let mut tool = Automation::new();
                if let Some(webhook) = webhook
                    && let Some(index) = tasks.iter().position(|task| task.target == webhook.target)
                {
                    tool.select(index);
                }
                Some(tool)
            } else {
                matches!(view, View::Sleep { .. }).then(Automation::new)
            },
            bots: matches!(view, View::Bots { .. }).then(Bots::new),
            ssh: matches!(view, View::Ssh { .. }).then(Ssh::new),
            peers: matches!(
                view,
                View::Peers { .. }
                    | View::PeerResult { .. }
                    | View::NativePeers { .. }
                    | View::NativePeerResult { .. }
            )
            .then(Peers::new),
            diagnostics: previous
                .filter(|_| matches!(view, View::Diagnostics { .. }))
                .map_or_else(Diagnostics::default, |old| old.diagnostics.refreshed()),
        }
    }

    pub(super) fn read(&self) -> Request {
        match &self.view {
            View::Secrets { .. } => Request::Secrets,
            View::Rules { rules } => Request::Rules {
                source: rules.source,
            },
            View::Sleep { .. } => Request::Sleep,
            View::Schedules { .. } => Request::Schedules,
            View::Bots { sheet } => Request::Bots {
                selected: sheet.selected.clone(),
            },
            View::Access { access } => Request::Access {
                repo: access.repo.clone(),
            },
            View::Diagnostics { .. } => Request::Diagnostics,
            View::Library { directory, .. } => Request::Library {
                directory: directory.clone(),
            },
            View::File { target, .. } => Request::Library {
                directory: target.directory.clone(),
            },
            View::Settings { .. } => Request::Settings,
            View::Mcp { .. } => Request::Mcp,
            View::Acp { .. } => Request::Acp,
            View::HomeMemory { .. } => Request::HomeMemory,
            View::Ssh { .. } => Request::Ssh,
            View::Peers { .. } | View::PeerResult { .. } => Request::Peers,
            View::NativePeers { .. } | View::NativePeerResult { .. } => Request::NativePeers,
            View::Skills { profile, .. } => Request::Skills {
                profile: profile.clone(),
            },
        }
    }

    /// A profile/All invalidation drops the secrets surface's in-flight
    /// edits and confirm — other tools' drafts are untouched.
    pub(super) fn invalidate_secrets(&mut self) {
        self.secrets = Secrets::default();
    }

    /// An invalidation drops an armed automation confirm, the open
    /// draft form and any revealed webhook address.
    pub(super) fn invalidate_automation(&mut self) {
        if let Some(tool) = &mut self.automation {
            tool.disarm();
        }
        if let Some(bots) = &mut self.bots {
            bots.disarm();
        }
        if let Some(ssh) = &mut self.ssh {
            ssh.disarm();
        }
        if let Some(peers) = &mut self.peers {
            peers.disarm();
        }
        if let View::Schedules { webhook, .. } = &mut self.view {
            *webhook = None;
        }
        // A landed peer answer never survives an invalidation — the
        // surface goes back to an empty listing, never a stale answer.
        if matches!(self.view, View::PeerResult { .. }) {
            self.view = View::Peers { peers: vec![] };
        }
        if matches!(self.view, View::NativePeerResult { .. }) {
            self.view = View::NativePeers {
                directory: MayNativeDirectory {
                    peers: Vec::new(),
                    unavailable: Vec::new(),
                },
            };
        }
    }

    pub(super) fn dirty(&self) -> bool {
        match &self.view {
            View::Secrets { .. } => self.secrets.editing(),
            View::Sleep { .. } | View::Schedules { .. } => self
                .automation
                .as_ref()
                .is_some_and(super::may_automation::Automation::editing),
            View::Bots { .. } => self
                .bots
                .as_ref()
                .is_some_and(super::may_bots::Bots::editing),
            View::Ssh { .. } => self.ssh.as_ref().is_some_and(super::may_ssh::Ssh::editing),
            View::Peers { .. } | View::NativePeers { .. } => self
                .peers
                .as_ref()
                .is_some_and(super::may_peers::Peers::editing),
            View::Rules { .. }
            | View::Access { .. }
            | View::Diagnostics { .. }
            | View::Library { .. }
            | View::File { .. }
            | View::PeerResult { .. }
            | View::NativePeerResult { .. } => false,
            View::Settings { settings, .. } => self.settings.dirty(settings),
            View::Mcp { .. } | View::Acp { .. } => self.connections.editing(),
            View::HomeMemory { content, .. } => self.editor.text() != content,
            View::Skills { .. } => {
                matches!(self.mode, SkillMode::Install) && !self.editor.is_empty()
            }
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        match self.view {
            View::Secrets { .. } => self.secrets.paste(text),
            View::Rules { .. } => {
                if let Some(rules) = &mut self.rules {
                    rules.paste(text);
                }
            }
            View::Sleep { .. } | View::Schedules { .. } => {
                if let Some(tool) = &mut self.automation {
                    tool.paste(text);
                }
            }
            View::Bots { .. } => {
                if let Some(tool) = &mut self.bots {
                    tool.paste(text);
                }
            }
            View::Ssh { .. } => {
                if let Some(tool) = &mut self.ssh {
                    tool.paste(text);
                }
            }
            View::Peers { .. } | View::NativePeers { .. } => {
                if let Some(tool) = &mut self.peers {
                    tool.paste(text);
                }
            }
            View::Diagnostics { .. } => self.diagnostics.paste(text),
            View::Library { .. } | View::File { .. } => self.library.paste(text),
            View::Settings { .. } => self.settings.paste(text),
            View::Mcp { .. } | View::Acp { .. } => self.connections.paste(text),
            View::HomeMemory { .. } => self.editor.insert_raw_str(text),
            View::Skills { .. } if matches!(self.mode, SkillMode::Install) => {
                self.editor.insert_str(text);
            }
            View::Access { .. }
            | View::Skills { .. }
            | View::PeerResult { .. }
            | View::NativePeerResult { .. } => {}
        }
    }

    /// Sleep/Schedules keys — `h` releases the revealed address from
    /// the view itself: no client-side copy can redisplay it.
    fn automation_key(&mut self, key: KeyEvent) -> Outcome {
        if let View::Schedules { webhook, .. } = &mut self.view
            && matches!(
                key.code,
                KeyCode::Char('h' | 'n' | 'e') | KeyCode::Up | KeyCode::Down
            )
            && key.modifiers.is_empty()
            && self.automation.as_ref().is_some_and(|tool| !tool.editing())
        {
            *webhook = None;
            if key.code == KeyCode::Char('h') {
                return Outcome::None;
            }
        }
        self.automation
            .as_mut()
            .map_or(Outcome::None, |tool| tool.key(key, &self.view))
    }

    /// The current view — tests only.
    #[cfg(test)]
    pub(super) const fn view_for_test(&self) -> &View {
        &self.view
    }

    /// `true` while this workspace is the Bots sheet — a `Bots`
    /// section event refreshes it, a `Profiles` event does not.
    pub(super) const fn is_bots(&self) -> bool {
        matches!(self.view, View::Bots { .. })
    }

    /// `true` while this workspace is a Sleep, Schedules or Bots sheet.
    pub(super) const fn is_automation(&self) -> bool {
        matches!(
            self.view,
            View::Sleep { .. }
                | View::Schedules { .. }
                | View::Bots { .. }
                | View::Ssh { .. }
                | View::Peers { .. }
                | View::PeerResult { .. }
                | View::NativePeers { .. }
                | View::NativePeerResult { .. }
        )
    }

    pub(super) const fn previewing(&self) -> bool {
        self.library.previewing() || self.diagnostics.editing()
    }

    pub(super) fn receive(
        &mut self,
        target: &LibraryRead,
        bytes: &str,
    ) -> Result<(), &'static str> {
        self.library.receive(&self.view, target, bytes)
    }

    pub(super) fn prefill(&mut self, launch: Launch) {
        if launch.args.trim() == "off"
            && matches!(self.view, View::Sleep { asleep: true, .. })
            && let Some(tool) = &mut self.automation
        {
            tool.arm_sleep_off();
        }
        if !launch.args.is_empty() && matches!(self.view, View::Secrets { .. }) {
            self.secrets.prefill(&launch.args);
        }
        if !launch.args.is_empty() && matches!(self.view, View::Acp { .. }) {
            self.connections.edit(launch.args);
        }
    }

    pub(super) fn choose(&mut self, choice: MayAcpChoice) {
        self.connections.choose(choice);
    }

    pub(super) fn disarm(&mut self) {
        self.secrets.disarm();
        self.access.disarm();
        self.connections.disarm();
        if let Some(rules) = &mut self.rules {
            rules.disarm();
        }
        if let Some(tool) = &mut self.automation {
            tool.disarm();
        }
        if let Some(bots) = &mut self.bots {
            bots.disarm();
        }
        if let Some(ssh) = &mut self.ssh {
            ssh.disarm();
        }
        if let Some(peers) = &mut self.peers {
            peers.disarm();
        }
        if let View::Schedules { webhook, .. } = &mut self.view {
            *webhook = None;
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        if !self.diagnostics.editing()
            && key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('r')
        {
            self.disarm();
            return Outcome::Workspace(self.read());
        }
        if key.code == KeyCode::Esc
            && matches!(self.view, View::HomeMemory { .. } | View::Skills { .. })
        {
            if matches!(self.mode, SkillMode::Browse) {
                return Outcome::Close;
            }
            self.editor.clear();
            self.mode = SkillMode::Browse;
            return Outcome::None;
        }
        match &self.view {
            View::Secrets { entries, revision } => return self.secrets.key(key, entries, revision),
            View::Rules { rules } => {
                return self
                    .rules
                    .as_mut()
                    .map_or(Outcome::None, |tool| tool.key(key, rules));
            }
            View::Sleep { .. } | View::Schedules { .. } => return self.automation_key(key),
            View::Bots { .. } => {
                return self
                    .bots
                    .as_mut()
                    .map_or(Outcome::None, |tool| tool.key(key, &self.view));
            }
            View::Ssh { sheet } => {
                return self
                    .ssh
                    .as_mut()
                    .map_or(Outcome::None, |tool| tool.key(key, sheet));
            }
            View::Peers { .. }
            | View::PeerResult { .. }
            | View::NativePeers { .. }
            | View::NativePeerResult { .. } => {
                return self
                    .peers
                    .as_mut()
                    .map_or(Outcome::None, |tool| tool.key(key, &self.view));
            }
            View::Access { access } => return self.access.key(key, access),
            View::Diagnostics { snapshot } => return self.diagnostics.key(key, snapshot),
            View::Library { .. } | View::File { .. } => return self.library.key(&self.view, key),
            View::Settings {
                settings, revision, ..
            } => return self.settings.key(key, settings, revision),
            View::Mcp { .. } | View::Acp { .. } => return self.connections.key(&self.view, key),
            View::HomeMemory { revision, .. } => {
                if key.modifiers == KeyModifiers::CONTROL
                    && key.code == KeyCode::Char('s')
                    && self.dirty()
                {
                    return Outcome::Workspace(Request::SaveHomeMemory {
                        revision: revision.clone(),
                        content: self.editor.text().to_owned(),
                    });
                }
                self.editor.edit_document(key);
            }
            View::Skills { .. } => {
                let outcome = self.skills_key(key);
                if !matches!(outcome, Outcome::None) {
                    return outcome;
                }
            }
        }
        Outcome::None
    }

    /// Skills keys — install/remove forms and the listing cursor.
    fn skills_key(&mut self, key: KeyEvent) -> Outcome {
        let View::Skills {
            profile,
            revision,
            skills,
            ..
        } = &self.view
        else {
            return Outcome::None;
        };
        match self.mode {
            SkillMode::Install => {
                if key.code == KeyCode::Enter {
                    let repo = self.editor.text().trim();
                    if key.modifiers.is_empty() && !repo.is_empty() {
                        return Outcome::Workspace(Request::InstallSkills {
                            profile: profile.clone(),
                            revision: revision.clone(),
                            repo: repo.to_owned(),
                        });
                    }
                } else {
                    self.editor.edit_document(key);
                }
            }
            SkillMode::Remove => {
                self.mode = SkillMode::Browse;
                if key.modifiers.is_empty()
                    && key.code == KeyCode::Char('y')
                    && let Some(skill) = skills.get(self.cursor)
                {
                    return Outcome::Workspace(Request::RemoveSkill {
                        profile: profile.clone(),
                        revision: revision.clone(),
                        directory: skill.dir_name.clone(),
                    });
                }
            }
            SkillMode::Browse if key.modifiers.is_empty() => match key.code {
                KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
                KeyCode::Down => {
                    self.cursor = (self.cursor + 1).min(skills.len().saturating_sub(1));
                }
                KeyCode::Char('i') => self.mode = SkillMode::Install,
                KeyCode::Char('d') if !skills.is_empty() => self.mode = SkillMode::Remove,
                KeyCode::Char('r') => return Outcome::Workspace(self.read()),
                _ => {}
            },
            SkillMode::Browse => {}
        }
        Outcome::None
    }

    /// The peers surface's draw — the listing, the draft's isolated
    /// editor, the frozen review, or the result.
    fn peers_hint(&self, frame: &mut Frame, body: Rect) -> String {
        self.peers.as_ref().map_or_else(
            || "Ctrl+R refresh  Esc back".to_owned(),
            |tool| tool.draw(frame, body, &self.view).to_owned(),
        )
    }

    /// The heading each view answers under.
    fn title(&self) -> String {
        match &self.view {
            View::Secrets { .. } => "May secrets".to_owned(),
            View::Rules { rules } => format!(
                "Import {} rules & skills",
                match rules.source {
                    flyco_core::may::MayRulesSource::Claude => "Claude Code",
                    flyco_core::may::MayRulesSource::Codex => "Codex",
                }
            ),
            View::Sleep { .. } => "Sleep".to_owned(),
            View::Schedules { .. } => "Scheduled tasks".to_owned(),
            View::Bots { .. } => "May bots".to_owned(),
            View::Ssh { .. } => "SSH servers".to_owned(),
            View::Peers { .. } | View::PeerResult { .. } => "May session peers".to_owned(),
            View::NativePeers { .. } | View::NativePeerResult { .. } => {
                "May network peers".to_owned()
            }
            View::Access { .. } => "Project access".to_owned(),
            View::Diagnostics { .. } => "May diagnostics".to_owned(),
            View::Library { .. } | View::File { .. } => "Session library".to_owned(),
            View::Settings { provider, .. } => {
                format!("May home settings / {} /login", provider.product_name())
            }
            View::Mcp { .. } => "MCP servers (managed)".to_owned(),
            View::Acp { .. } => "ACP agents".to_owned(),
            View::HomeMemory { .. } => "Home memory (all profiles)".to_owned(),
            View::Skills { name, .. } => format!("Skills: {name}"),
        }
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        notice: Option<&str>,
        spinner: Option<&str>,
    ) {
        let title = self.title();
        let block = Block::bordered()
            .title(format!(" {title} {} ", spinner.unwrap_or_default()))
            .cyan();
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [body, status, footer] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(u16::from(notice.is_some())),
            Constraint::Length(1),
        ])
        .areas(inner);
        if let Some(text) = notice {
            frame.render_widget(Paragraph::new(text).yellow(), status);
        }
        let hint = match &self.view {
            View::Secrets { entries, .. } => self.secrets.draw(frame, body, entries).to_owned(),
            View::Rules { rules } => self.rules.as_ref().map_or_else(
                || "Ctrl+R refresh  Esc back".to_owned(),
                |tool| tool.draw(frame, body, rules),
            ),
            View::Sleep { .. } | View::Schedules { .. } => self.automation.as_ref().map_or_else(
                || "Ctrl+R refresh  Esc back".to_owned(),
                |tool| tool.draw(frame, body, &self.view),
            ),
            View::Bots { .. } => self.bots.as_ref().map_or_else(
                || "Ctrl+R refresh  Esc back".to_owned(),
                |tool| tool.draw(frame, body, &self.view),
            ),
            View::Ssh { sheet } => self.ssh.as_ref().map_or_else(
                || "Ctrl+R refresh  Esc back".to_owned(),
                |tool| tool.draw(frame, body, sheet).to_owned(),
            ),
            View::Peers { .. }
            | View::PeerResult { .. }
            | View::NativePeers { .. }
            | View::NativePeerResult { .. } => self.peers_hint(frame, body),
            View::Access { access } => self.access.draw(frame, body, access).to_owned(),
            View::Diagnostics { snapshot } => {
                self.diagnostics.draw(frame, body, snapshot).to_owned()
            }
            View::Library { .. } | View::File { .. } => {
                self.library.draw(frame, body, &self.view).to_owned()
            }
            View::Settings { settings, .. } => self.settings.draw(frame, body, settings).to_owned(),
            View::Mcp { .. } | View::Acp { .. } => {
                self.connections.draw(frame, body, &self.view).to_owned()
            }
            View::HomeMemory { .. } => {
                draw_document(frame, body, &self.editor);
                "Ctrl+S save  Ctrl+R reload  Esc discard & back".to_owned()
            }
            View::Skills { skills, .. } => match self.mode {
                SkillMode::Install => {
                    let [label, field] =
                        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(body);
                    frame.render_widget(Paragraph::new("Skill repository"), label);
                    draw_document(frame, field, &self.editor);
                    "Enter install  Esc cancel".to_owned()
                }
                SkillMode::Remove => {
                    if let Some(skill) = skills.get(self.cursor) {
                        frame.render_widget(
                            Paragraph::new(format!("Remove {} ({})?", skill.dir_name, skill.name))
                                .yellow()
                                .wrap(Wrap { trim: false }),
                            body,
                        );
                    }
                    "y remove  Esc cancel".to_owned()
                }
                SkillMode::Browse => {
                    draw_skills(frame, body, skills, self.cursor);
                    "i install  d remove  r refresh  Esc back".to_owned()
                }
            },
        };
        frame.render_widget(Paragraph::new(hint).dark_gray(), footer);
    }
}

fn draw_skills(frame: &mut Frame, area: Rect, skills: &[MaySkill], cursor: usize) {
    let Some(selected) = skills.get(cursor) else {
        frame.render_widget(Paragraph::new("No skills installed"), area);
        return;
    };
    let [list, detail] = Layout::vertical([Constraint::Min(1), Constraint::Max(5)]).areas(area);
    let skip = (cursor + 1).saturating_sub(usize::from(list.height));
    let rows: Vec<_> = skills
        .iter()
        .enumerate()
        .skip(skip)
        .take(usize::from(list.height))
        .map(|(i, skill)| {
            let row = Line::from(format!("{}  {}", skill.name, skill.dir_name));
            if i == cursor { row.reversed() } else { row }
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), list);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(selected.source.as_str()).cyan(),
            Line::from(selected.description.as_str()),
        ])
        .wrap(Wrap { trim: false }),
        detail,
    );
}

pub(super) fn draw_document(frame: &mut Frame, area: Rect, editor: &Composer) {
    if area.is_empty() {
        return;
    }
    let before = &editor.text()[..editor.cursor_byte()];
    let row = before.bytes().filter(|b| *b == b'\n').count();
    let col = before
        .rsplit_once('\n')
        .map_or(before, |(_, last)| last)
        .width();
    let top = (row + 1).saturating_sub(usize::from(area.height));
    let left = (col + 1).saturating_sub(usize::from(area.width));
    let rows: Vec<_> = editor
        .text()
        .split('\n')
        .skip(top)
        .take(usize::from(area.height))
        .map(Line::from)
        .collect();
    frame.render_widget(
        Paragraph::new(rows).scroll((0, u16::try_from(left).unwrap_or(u16::MAX))),
        area,
    );
    frame.set_cursor_position((
        area.x + u16::try_from(col - left).unwrap_or_default(),
        area.y + u16::try_from(row - top).unwrap_or_default(),
    ));
}
