//! The rules-import sheet: `/import-claude` and `/import-codex` run
//! through the dedicated child May opens — never the main conversation.
//! Every mutation names the loaded sheet's revision; an invalidation
//! drops arms, the embedded form and the report together.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::SessionId;
use flyco_core::may::{
    MayAction, MayReply, MayRules, MayRulesState, MayWorkspaceRequest as Request,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_questions::{self, MayQuestionsOverlay, QuestionsOutcome};

/// One armed, unconfirmed action — dies with the sheet that armed it.
#[derive(Clone, Copy)]
enum Arm {
    Import,
    Allow,
    Deny,
    Stop,
}

/// The sheet's body lines — identity, state, skill rows and any
/// pending approval, untruncated.
fn sheet_lines(rules: &MayRules, source: &str) -> Vec<Line<'static>> {
    let state = match rules.state {
        MayRulesState::Ready => "ready",
        MayRulesState::Running => "running",
        MayRulesState::Waiting => "waiting",
        MayRulesState::Idle => "idle",
        MayRulesState::OtherActive => "other agent importing",
    };
    let mut lines = vec![
        Line::from(format!("{source} → May")).cyan(),
        Line::from(format!("Profile  {}", rules.profile)),
        Line::from(format!("Model    {}", rules.model)),
        Line::from(format!(
            "Effort   {}",
            rules.effort.as_deref().unwrap_or("default")
        )),
        Line::from(format!("State    {state}")),
        Line::from(format!(
            "Rules    {}",
            if rules.has_rules { "found" } else { "absent" }
        )),
        Line::from(if rules.has_rules {
            format!(
                "Global   May AGENTS.md {} — import replaces it for all profiles",
                if rules.has_global { "exists" } else { "absent" }
            )
        } else {
            format!(
                "Global   May AGENTS.md {}",
                if rules.has_global { "exists" } else { "absent" }
            )
        }),
    ];
    if !rules.skills.is_empty() {
        lines.push(Line::from(format!("Skills ({})", rules.skills.len())).cyan());
        for name in &rules.skills {
            let line = if rules.imported.contains(name) {
                Line::from(format!(" copied  {name}"))
            } else if rules.skipped.contains(name) {
                Line::from(format!(" skipped {name}").dark_gray())
            } else {
                Line::from(format!("         {name}"))
            };
            lines.push(line);
        }
    }
    if let Some(approval) = &rules.approval {
        lines.push(Line::from(format!("Approval: {}", approval.kind)).yellow());
        for line in approval.detail.lines() {
            lines.push(Line::from(format!("  {line}")));
        }
        if !approval.reason.is_empty() {
            lines.push(Line::from(format!("  {}", approval.reason)).dark_gray());
        }
    }
    lines
}

/// The sheet's own state: scroll position, the armed action, and the
/// embedded question form rebuilt for each fresh view.
pub(super) struct Rules {
    scroll: usize,
    armed: Option<Arm>,
    showing_questions: bool,
    form: MayQuestionsOverlay,
}

impl Rules {
    pub(super) fn new(rules: &MayRules, session: SessionId, generation: u64) -> Self {
        let mut form = MayQuestionsOverlay::new(session, generation);
        form.apply(&MayReply::Questions {
            requests: rules.questions.clone(),
        });
        Self {
            scroll: 0,
            armed: None,
            showing_questions: false,
            form,
        }
    }

    pub(super) const fn disarm(&mut self) {
        self.armed = None;
    }

    /// Paste reaches the open question form only.
    pub(super) fn paste(&mut self, text: &str) {
        if self.showing_questions {
            self.form.paste(text);
        }
    }

    /// A confirmed arm issues the signed workspace request.
    fn confirm(rules: &MayRules, arm: Arm) -> Outcome {
        let source = rules.source;
        let revision = rules.revision.clone();
        let request = match arm {
            Arm::Import => Request::ImportRules { source, revision },
            Arm::Allow => Request::DecideRules {
                source,
                revision,
                approved: true,
            },
            Arm::Deny => Request::DecideRules {
                source,
                revision,
                approved: false,
            },
            Arm::Stop => Request::StopRules { source, revision },
        };
        Outcome::Workspace(request)
    }

    pub(super) fn key(&mut self, key: KeyEvent, rules: &MayRules) -> Outcome {
        // The armed prompt eats exactly one key — `y` fires, everything
        // else cancels.
        if let Some(arm) = self.armed.take() {
            return if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                Self::confirm(rules, arm)
            } else {
                Outcome::None
            };
        }
        // Inside the question form, convert a confirmed submit into the
        // source-bound AnswerRules; Esc drops back to the sheet.
        if self.showing_questions {
            return match may_questions::key(&mut self.form, key) {
                QuestionsOutcome::Submit(MayAction::AnswerQuestions { request, answers }) => {
                    Outcome::Workspace(Request::AnswerRules {
                        source: rules.source,
                        revision: rules.revision.clone(),
                        request,
                        answers,
                    })
                }
                QuestionsOutcome::Close => {
                    self.showing_questions = false;
                    Outcome::None
                }
                QuestionsOutcome::Refresh => Outcome::Workspace(Request::Rules {
                    source: rules.source,
                }),
                _ => Outcome::None,
            };
        }
        if key.modifiers != KeyModifiers::NONE {
            return Outcome::None;
        }
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Enter => {
                // Nothing to copy — no rules file and no new skill —
                // is never a confirmable import.
                let copyable = rules.has_rules
                    || rules
                        .skills
                        .iter()
                        .any(|name| !rules.skipped.contains(name));
                if matches!(rules.state, MayRulesState::Ready | MayRulesState::Idle) && copyable {
                    self.armed = Some(Arm::Import);
                }
            }
            KeyCode::Char('q') if !rules.questions.is_empty() => {
                self.showing_questions = true;
            }
            KeyCode::Char('a') if rules.approval.is_some() => self.armed = Some(Arm::Allow),
            KeyCode::Char('d') if rules.approval.is_some() => self.armed = Some(Arm::Deny),
            KeyCode::Char('x')
                if matches!(rules.state, MayRulesState::Running | MayRulesState::Waiting) =>
            {
                self.armed = Some(Arm::Stop);
            }
            _ => {}
        }
        Outcome::None
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, rules: &MayRules) -> String {
        if self.showing_questions {
            may_questions::draw(frame, area, &self.form);
            return "Esc back  Ctrl+R refresh".to_owned();
        }
        let source = match rules.source {
            flyco_core::may::MayRulesSource::Claude => "Claude Code",
            flyco_core::may::MayRulesSource::Codex => "Codex",
        };
        let lines = sheet_lines(rules, source);
        // The confirmation pins to the band's last line so a long
        // script never pushes it out of view.
        let confirm = self.armed.map(|arm| match arm {
            Arm::Import if rules.has_rules => {
                format!("Import {source} rules and skills? Replaces global May AGENTS.md for all profiles.")
            }
            Arm::Import => format!("Import {source} skills?"),
            Arm::Allow => "Allow the pending approval?".to_owned(),
            Arm::Deny => "Deny the pending approval?".to_owned(),
            Arm::Stop => "Stop the import session?".to_owned(),
        });
        let (body, confirm_area) = if confirm.is_some() && area.height > 1 {
            (
                Rect {
                    height: area.height - 1,
                    ..area
                },
                Rect {
                    y: area.y + area.height - 1,
                    height: 1,
                    ..area
                },
            )
        } else {
            (area, area)
        };
        let content = Paragraph::new(lines).wrap(Wrap { trim: false });
        let max = content
            .line_count(body.width)
            .saturating_sub(usize::from(body.height));
        frame.render_widget(
            content.scroll((u16::try_from(self.scroll.min(max)).unwrap_or(u16::MAX), 0)),
            body,
        );
        if let Some(text) = confirm {
            frame.render_widget(Paragraph::new(text).yellow(), confirm_area);
        }
        if self.armed.is_some() {
            return "y confirm  Esc cancel".to_owned();
        }
        let mut hints = Vec::new();
        let copyable = rules.has_rules
            || rules
                .skills
                .iter()
                .any(|name| !rules.skipped.contains(name));
        if matches!(rules.state, MayRulesState::Ready | MayRulesState::Idle) && copyable {
            hints.push("Enter import");
        }
        if rules.approval.is_some() {
            hints.push("a allow  d deny");
        }
        if !rules.questions.is_empty() {
            hints.push("q questions");
        }
        if matches!(rules.state, MayRulesState::Running | MayRulesState::Waiting) {
            hints.push("x stop");
        }
        hints.push("Ctrl+R refresh  Esc back");
        hints.join("  ")
    }
}
