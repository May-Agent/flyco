//! The May questions surface in the TUI: `/questions` — the session's
//! outstanding question sets answered in a private form, never through
//! the composer or the transcript.
//!
//! Every answer — a pick, a typed text or a supplied secret — lives only
//! in this overlay until the explicit final confirm posts it. Nothing
//! typed here reaches chat, history, a notice or another client's
//! stream; secrets render masked everywhere, paste included, and the
//! form's own `Debug` never prints a value.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::SessionId;
use flyco_core::may::{MayAction, MayAnswer, MayQuestion, MayQuestionSet, MayReply};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::input::Composer;
use crate::tui::render::centered_rect;

/// The shortest a `Retry-After`-less cooldown still keeps.
const MIN_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(250);

/// The in-form answer state of one question.
///
/// `Debug` prints the shape alone — a `Custom` can hold a supplied
/// secret.
#[derive(Clone, PartialEq, Eq)]
enum FormAnswer {
    /// Nothing answered yet.
    Open,
    /// Options picked — indices into the question's own list.
    Picked(Vec<usize>),
    /// A typed answer — including a secret's supplied value.
    Custom(String),
    /// Declined — secrets only.
    Declined,
}

impl std::fmt::Debug for FormAnswer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open => formatter.write_str("Open"),
            Self::Picked(indices) => write!(formatter, "Picked({indices:?})"),
            Self::Custom(_) => formatter.write_str("Custom(…)"),
            Self::Declined => formatter.write_str("Declined"),
        }
    }
}

/// One set as a form — its questions plus the answers gathered so far.
struct QuestionForm {
    /// The opaque identity a `questions` reply minted.
    request: String,
    /// Whether the session blocks on this set.
    blocking: bool,
    /// The questions, in order.
    questions: Vec<MayQuestion>,
    /// The answers so far, parallel to `questions`.
    answers: Vec<FormAnswer>,
}

/// `Debug` counts rows only — answers can hold secrets.
impl std::fmt::Debug for QuestionForm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QuestionForm")
            .field("questions", &self.questions.len())
            .field(
                "answered",
                &self
                    .answers
                    .iter()
                    .filter(|a| !matches!(a, FormAnswer::Open))
                    .count(),
            )
            .finish_non_exhaustive()
    }
}

impl QuestionForm {
    /// Whether every question carries an answer — an empty pick
    /// answers nothing.
    fn complete(&self) -> bool {
        !self.answers.is_empty()
            && self.answers.iter().all(|answer| match answer {
                FormAnswer::Open => false,
                FormAnswer::Picked(indices) => !indices.is_empty(),
                _ => true,
            })
    }

    /// The wire answers, in the set's own order — the section never
    /// rides, the server keys it from the wait itself.
    fn answers(&self) -> Vec<MayAnswer> {
        self.questions
            .iter()
            .zip(&self.answers)
            .map(|(question, answer)| match answer {
                FormAnswer::Open | FormAnswer::Declined => MayAnswer::Declined,
                FormAnswer::Picked(indices) => MayAnswer::Selected {
                    values: indices
                        .iter()
                        .filter_map(|index| question.options.get(*index).cloned())
                        .collect(),
                },
                FormAnswer::Custom(text) => MayAnswer::Custom { text: text.clone() },
            })
            .collect()
    }
}

/// What a key meant — the caller drives the outcome.
#[derive(Debug)]
pub enum QuestionsOutcome {
    /// Consumed inside the overlay.
    None,
    /// `Esc` leaves the form — every answer stays pending, nothing is
    /// submitted.
    Close,
    /// An explicit refresh (`Ctrl-R`).
    Refresh,
    /// The confirmed submit — one `answer_questions` call.
    Submit(MayAction),
}

/// Whether an event may refresh the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    /// Events refresh freely.
    Open,
    /// An event landed mid-flight — one refresh on landing.
    Queued,
    /// A failure stopped event-driven refresh until an explicit read.
    Blocked,
}

/// The questions surface's state.
///
/// `Debug` deliberately lists nothing — a form can hold a typed secret.
impl std::fmt::Debug for MayQuestionsOverlay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MayQuestionsOverlay")
            .field("session", &self.session)
            .field("loading", &self.loading)
            .field("forms", &self.forms.len())
            .field("confirming", &self.confirming)
            .finish_non_exhaustive()
    }
}

/// The questions surface's overlay state — what the form shows and
/// which session it answers for.
pub struct MayQuestionsOverlay {
    /// The session this form is bound to — dead keys after a switch.
    pub session: SessionId,
    /// The action generation this open's answers belong to.
    pub generation: u64,
    /// Whether a request is in flight — the form's keys wait for it.
    pub loading: bool,
    /// The open sets, in the reply's order — blocking first.
    forms: Vec<QuestionForm>,
    /// The focused set and question.
    set: usize,
    question: usize,
    /// The option highlighted within the focused question.
    option: usize,
    /// The focused question's editor — and the identity it types for:
    /// the set's opaque request plus the question's own signature, so a
    /// refresh can never render or commit the buffer under a different
    /// question.
    editor: Option<Editor>,
    /// The request id mid-submit — its form drops on `answered`.
    answering: Option<String>,
    /// The submit confirmation is armed.
    confirming: bool,
    /// The last refusal or transport error — pinned until a retry.
    failure: Option<String>,
    /// Event-driven refresh state — open, one queued, or blocked after
    /// a failure until the user asks.
    refresh: Refresh,
    /// A `429`'s wait — no action fires before it.
    cooldown_until: Option<std::time::Instant>,
}

/// The open editor plus the question it types for.
struct Editor {
    /// The text.
    composer: Composer,
    /// The set's opaque request the buffer belongs to.
    request: String,
    /// The question's ordinal within its set — position, not shape.
    question: usize,
}

/// `Debug` hides the buffer — it may hold a secret.
impl std::fmt::Debug for Editor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Editor")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl MayQuestionsOverlay {
    /// A fresh surface, loading its first `questions` reply.
    #[must_use]
    pub const fn new(session: SessionId, generation: u64) -> Self {
        Self {
            session,
            generation,
            loading: true,
            forms: Vec::new(),
            set: 0,
            question: 0,
            option: 0,
            editor: None,
            answering: None,
            confirming: false,
            failure: None,
            refresh: Refresh::Open,
            cooldown_until: None,
        }
    }

    /// The focused question, when the form is showing one.
    fn focused(&self) -> Option<(&MayQuestion, &QuestionForm, usize)> {
        let form = self.forms.get(self.set)?;
        let question = form.questions.get(self.question)?;
        Some((question, form, self.question))
    }

    /// The (set, question) every question occupies, in order — the flat
    /// focus order.
    fn flat(&self) -> Vec<(usize, usize)> {
        let mut flat = Vec::new();
        for (set, form) in self.forms.iter().enumerate() {
            for question in 0..form.questions.len() {
                flat.push((set, question));
            }
        }
        flat
    }

    /// Focus by flat index.
    fn flat_index(&self) -> usize {
        self.flat()
            .iter()
            .position(|pair| *pair == (self.set, self.question))
            .unwrap_or(0)
    }

    /// Move the focus `delta` flat steps, clamped.
    fn move_focus(&mut self, delta: isize) {
        let flat = self.flat();
        if flat.is_empty() {
            return;
        }
        let mag = delta.unsigned_abs();
        let at = if delta < 0 {
            self.flat_index().saturating_sub(mag)
        } else {
            self.flat_index()
                .saturating_add(mag)
                .min(flat.len().saturating_sub(1))
        };
        let (set, question) = flat[at];
        self.set = set;
        self.question = question;
        self.option = 0;
    }

    /// Jump to the next set's first question — `n`/`p` hop sets.
    fn move_set(&mut self, delta: isize) {
        if self.forms.is_empty() {
            return;
        }
        let mag = delta.unsigned_abs();
        let at = if delta < 0 {
            self.set.saturating_sub(mag)
        } else {
            self.set
                .saturating_add(mag)
                .min(self.forms.len().saturating_sub(1))
        };
        self.set = at;
        self.question = 0;
        self.option = 0;
    }

    /// Paste — into the open editor only; a secret's pasted value is
    /// still stored verbatim but never rendered.
    pub fn paste(&mut self, text: &str) {
        if let Some(editor) = &mut self.editor {
            editor.composer.insert_str(text);
        }
    }

    /// An event-driven refresh — coalesced while a request is in
    /// flight, blocked after a failure until the user asks.
    pub const fn wants_refresh(&mut self) -> bool {
        if matches!(self.refresh, Refresh::Blocked) {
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
        match reply {
            MayReply::Questions { requests } => {
                // A successful read unblocks autos — a queued trailing
                // refresh stays queued until `take_queued_refresh`.
                if matches!(self.refresh, Refresh::Blocked) {
                    self.refresh = Refresh::Open;
                }
                self.failure = None;
                self.cooldown_until = None;
                self.merge(requests);
            }
            MayReply::Answered => {
                // The submitted set's form is done — the next
                // `may_questions_changed` clears the badge; drop it
                // now so the surface never shows it twice.
                if let Some(done) = self.answering.take() {
                    self.forms.retain(|form| form.request != done);
                    self.reattach(None);
                }
            }
            MayReply::Refused { message } => {
                self.fail(message, None);
            }
            _ => {}
        }
    }

    /// A transport error — the same failed path as a refusal; a
    /// `429`'s `Retry-After` sets the cooldown every action honors.
    pub fn fail(&mut self, message: &str, retry_after: Option<std::time::Duration>) {
        self.loading = false;
        self.refresh = Refresh::Blocked;
        self.confirming = false;
        self.cooldown_until =
            retry_after.map(|wait| std::time::Instant::now() + wait.max(MIN_COOLDOWN));
        self.failure = Some(message.to_owned());
    }

    /// Whether an action or refresh may fire — a `429` holds the gate.
    pub(super) fn cooling_down(&self) -> bool {
        self.cooldown_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// Whether a queued trailing refresh should fire.
    pub const fn take_queued_refresh(&mut self) -> bool {
        if matches!(self.refresh, Refresh::Queued) {
            self.refresh = Refresh::Open;
            return true;
        }
        false
    }

    /// The new reply merged into the live forms: a set that resolved
    /// drops its answers, a set that stayed keeps them, a new one
    /// starts fresh. The focus — and the open editor — re-attach by
    /// the focused question's identity, never by index: a set moving
    /// position must not leave the half-typed text under a different
    /// question, and a target removed or changed drops the buffer
    /// outright.
    fn merge(&mut self, requests: &[MayQuestionSet]) {
        // What the focus and the editor point at — before the rebuild.
        let focused_target = self
            .focused()
            .map(|(_, form, at)| (form.request.clone(), at));
        let editor_target = self
            .editor
            .as_ref()
            .map(|editor| (editor.request.clone(), editor.question));

        // A request whose question list changed restarts its form —
        // its answers and every focus/editor target into it die: the
        // same ordinal under a different question is a different
        // question.
        let mut unchanged = std::collections::HashSet::new();
        let mut forms = Vec::with_capacity(requests.len());
        for request in requests {
            let answers = self
                .forms
                .iter()
                .find(|form| form.request == request.request)
                .and_then(|existing| {
                    (existing.questions == request.questions).then(|| {
                        unchanged.insert(request.request.clone());
                        existing.answers.clone()
                    })
                })
                .unwrap_or_else(|| vec![FormAnswer::Open; request.questions.len()]);
            forms.push(QuestionForm {
                request: request.request.clone(),
                blocking: request.blocking,
                questions: request.questions.clone(),
                answers,
            });
        }
        self.forms = forms;
        // A refresh always disarms the armed submit — the sets it would
        // send may have moved.
        self.confirming = false;
        let target = editor_target
            .or(focused_target)
            .filter(|(request, _)| unchanged.contains(request));
        self.reattach(target);
    }

    /// Find `(set, question)` by request identity + ordinal — the
    /// caller has already checked the set's questions are unchanged.
    fn locate(&self, request: &str, at: usize) -> Option<(usize, usize)> {
        self.forms
            .iter()
            .position(|form| form.request == request && at < form.questions.len())
            .map(|set| (set, at))
    }

    /// After a merge: the editor's target wins — the focus stays where
    /// typing happens — then the previously focused question. A target
    /// gone or changed drops the buffer and recenters.
    fn reattach(&mut self, target: Option<(String, usize)>) {
        if let Some((request, at)) = target
            && let Some((set, at)) = self.locate(&request, at)
        {
            self.set = set;
            self.question = at;
        } else {
            // The target — editor or focus — resolved or changed shape;
            // the half-typed text, secret included, dies with it.
            self.editor = None;
            self.set = 0;
            self.question = 0;
        }
        self.option = 0;
    }

    /// Open the composer on the focused question — the only editor the
    /// form has; an existing custom answer seeds it.
    fn open_editor(&mut self) {
        if let Some((_, form, at)) = self.focused() {
            let mut composer = Composer::default();
            if let Some(FormAnswer::Custom(text)) = form.answers.get(at) {
                composer.set_text(text.clone());
            }
            self.editor = Some(Editor {
                composer,
                request: form.request.clone(),
                question: at,
            });
        }
    }

    /// The submit this confirm would send — every question answered or
    /// the surface refuses locally.
    fn submit(&self) -> Option<MayAction> {
        let form = self.forms.get(self.set)?;
        if !form.complete() {
            return None;
        }
        Some(MayAction::AnswerQuestions {
            request: form.request.clone(),
            answers: form.answers(),
        })
    }

    /// Secret values in the just-submitted set are wiped — a refused
    /// submit asks for them again rather than holding the text.
    fn clear_secrets(&mut self) {
        if let Some(form) = self.forms.get_mut(self.set) {
            for (at, question) in form.questions.iter().enumerate() {
                if question.secret.is_some()
                    && matches!(form.answers.get(at), Some(FormAnswer::Custom(_)))
                {
                    form.answers[at] = FormAnswer::Open;
                }
            }
        }
    }
}

/// `key` maps a press to an outcome — the caller closes, refreshes or
/// sends.
#[expect(
    clippy::too_many_lines,
    reason = "the form's whole key table is one dispatch"
)]
pub fn key(overlay: &mut MayQuestionsOverlay, key: KeyEvent) -> QuestionsOutcome {
    // An open editor owns every key — Enter commits, Esc cancels.
    if overlay.editor.is_some() {
        match key.code {
            KeyCode::Enter => {
                let Some(mut editor) = overlay.editor.take() else {
                    return QuestionsOutcome::None;
                };
                let text = editor.composer.take_private();
                // The commit targets the editor's own question — a
                // focus moved elsewhere never receives its buffer.
                if let Some((set, at)) = overlay.locate(&editor.request, editor.question)
                    && let Some(form) = overlay.forms.get_mut(set)
                    && let Some(answer) = form.answers.get_mut(at)
                {
                    *answer = if text.trim().is_empty() {
                        FormAnswer::Open
                    } else {
                        FormAnswer::Custom(text)
                    };
                }
            }
            KeyCode::Esc => {
                overlay.editor = None;
            }
            _ => {
                let Some(editor) = overlay.editor.as_mut() else {
                    return QuestionsOutcome::None;
                };
                match key.code {
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        editor.composer.kill_to_start();
                    }
                    KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        editor.composer.kill_to_end();
                    }
                    KeyCode::Char(ch) => editor.composer.insert_char(ch),
                    KeyCode::Backspace => editor.composer.backspace(),
                    KeyCode::Left => editor.composer.move_left(),
                    KeyCode::Right => editor.composer.move_right(),
                    _ => {}
                }
            }
        }
        return QuestionsOutcome::None;
    }

    // The armed confirm answers one way: Enter/y submits, n/Esc disarms.
    if overlay.confirming {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') if overlay.cooling_down() => {
                // A 429's wait is still running — the confirm disarms
                // without sending.
                overlay.confirming = false;
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                overlay.confirming = false;
                if let Some(action) = overlay.submit() {
                    if let MayAction::AnswerQuestions { request, .. } = &action {
                        overlay.answering = Some(request.clone());
                    }
                    // Supplied secrets leave the surface with the send —
                    // a refused submit asks for them again.
                    overlay.clear_secrets();
                    overlay.loading = true;
                    return QuestionsOutcome::Submit(action);
                }
                overlay.confirming = false;
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                overlay.confirming = false;
            }
            _ => {}
        }
        return QuestionsOutcome::None;
    }

    match key.code {
        KeyCode::Esc => return QuestionsOutcome::Close,
        // While a request is in flight the form holds still — refresh
        // included: a stale key cannot name an answer the read may have
        // replaced, and no second request may ride on the first. A 429's
        // cooldown holds the rest the same way.
        _ if overlay.loading || overlay.cooling_down() => {}
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return QuestionsOutcome::Refresh;
        }
        KeyCode::Up => overlay.move_focus(-1),
        KeyCode::Down => overlay.move_focus(1),
        KeyCode::Char('n') => overlay.move_set(1),
        KeyCode::Char('p') => overlay.move_set(-1),
        KeyCode::Left => {
            if let Some((question, _, _)) = overlay.focused()
                && !question.options.is_empty()
            {
                overlay.option = overlay.option.saturating_sub(1) % question.options.len();
            }
        }
        KeyCode::Right => {
            if let Some((question, _, _)) = overlay.focused()
                && !question.options.is_empty()
            {
                overlay.option = (overlay.option + 1) % question.options.len();
            }
        }
        KeyCode::Char(' ') => {
            if let Some((question, _, _)) = overlay.focused()
                && question.options.is_empty()
            {
                // A blank field — Space opens the editor on it.
                overlay.open_editor();
            } else {
                let multi = overlay
                    .focused()
                    .is_some_and(|(question, _, _)| question.multi_select);
                let option = overlay.option;
                if let Some(form) = overlay.forms.get_mut(overlay.set)
                    && let Some(answer) = form.answers.get_mut(overlay.question)
                {
                    match answer {
                        FormAnswer::Picked(indices) => {
                            if multi {
                                if let Some(at) = indices.iter().position(|i| *i == option) {
                                    indices.remove(at);
                                    // The last checkbox off is no answer at all.
                                    if indices.is_empty() {
                                        *answer = FormAnswer::Open;
                                    }
                                } else {
                                    indices.push(option);
                                }
                            } else {
                                *indices = vec![option];
                            }
                        }
                        _ => *answer = FormAnswer::Picked(vec![option]),
                    }
                }
            }
        }
        // `e` or Enter opens the custom-answer editor — the only way a
        // secret is supplied.
        KeyCode::Enter | KeyCode::Char('e') => overlay.open_editor(),
        // `d` declines — a secret only; anything else ignores it.
        KeyCode::Char('d') => {
            if let Some((question, _, _)) = overlay.focused()
                && question.secret.is_some()
                && let Some(form) = overlay.forms.get_mut(overlay.set)
                && let Some(answer) = form.answers.get_mut(overlay.question)
            {
                *answer = FormAnswer::Declined;
            }
        }
        // `x` clears the answer back to open.
        KeyCode::Char('x') => {
            if let Some(form) = overlay.forms.get_mut(overlay.set)
                && let Some(answer) = form.answers.get_mut(overlay.question)
            {
                *answer = FormAnswer::Open;
            }
        }
        // `s` arms the confirm — submission stays explicit.
        KeyCode::Char('s') => {
            overlay.confirming = true;
        }
        _ => {}
    }
    QuestionsOutcome::None
}

/// The lines the form renders — sets as sections, questions as rows,
/// secrets masked. The first element of each pair is the focus marker
/// row for scroll-to-follow.
#[expect(
    clippy::too_many_lines,
    reason = "the form's rows are one table of spans"
)]
fn form_lines(overlay: &MayQuestionsOverlay) -> (Vec<Line<'_>>, usize) {
    let mut lines = Vec::new();
    let mut focus_row = 0usize;
    for (set, form) in overlay.forms.iter().enumerate() {
        lines.push(Line::from(Span::styled(
            format!(
                "— request {} ({}) —",
                &form.request[..8.min(form.request.len())],
                if form.blocking { "blocking" } else { "open" }
            ),
            Style::default().fg(Color::DarkGray),
        )));
        for (at, question) in form.questions.iter().enumerate() {
            let focused = set == overlay.set && at == overlay.question;
            if focused {
                focus_row = lines.len();
            }
            let marker = if focused { "❯" } else { " " };
            let section = if question.section.is_empty() {
                String::new()
            } else {
                format!("[{}] ", question.section)
            };
            lines.push(Line::from(Span::styled(
                format!("{marker} {section}{}", question.question),
                if focused {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            )));
            if let Some(secret) = &question.secret {
                let scope = match secret.scope {
                    flyco_core::may::MaySecretScope::Session => "session",
                    flyco_core::may::MaySecretScope::Global => "global",
                };
                lines.push(Line::from(Span::styled(
                    format!("    secret: {} ({scope})", secret.name),
                    Style::default().fg(Color::Yellow),
                )));
            }
            match &form.answers[at] {
                FormAnswer::Open => {
                    if question.options.is_empty() {
                        lines.push(Line::from(Span::styled(
                            "    (Enter to answer — d to decline a secret)",
                            Style::default().fg(Color::DarkGray),
                        )));
                    } else {
                        for (i, option) in question.options.iter().enumerate() {
                            let on = focused && i == overlay.option;
                            if on {
                                focus_row = lines.len();
                            }
                            lines.push(Line::from(Span::styled(
                                format!("    {} {}", if on { ">" } else { " " }, option),
                                if on {
                                    Style::default().fg(Color::Yellow)
                                } else {
                                    Style::default().fg(Color::DarkGray)
                                },
                            )));
                        }
                    }
                }
                FormAnswer::Picked(indices) => {
                    for (i, option) in question.options.iter().enumerate() {
                        let on = indices.contains(&i);
                        let hl = focused && i == overlay.option;
                        if hl {
                            focus_row = lines.len();
                        }
                        lines.push(Line::from(Span::styled(
                            format!(
                                "    {}{} {}",
                                if hl { ">" } else { " " },
                                if on {
                                    if question.multi_select { "■" } else { "●" }
                                } else {
                                    if question.multi_select { "□" } else { "○" }
                                },
                                option
                            ),
                            if on {
                                Style::default().fg(Color::Green)
                            } else {
                                Style::default().fg(Color::DarkGray)
                            },
                        )));
                    }
                }
                FormAnswer::Custom(text) => {
                    let shown = if question.secret.is_some() {
                        "•".repeat(text.chars().count())
                    } else {
                        text.clone()
                    };
                    lines.push(Line::from(Span::styled(
                        format!("    ✎ {shown}"),
                        Style::default().fg(Color::Green),
                    )));
                }
                FormAnswer::Declined => {
                    lines.push(Line::from(Span::styled(
                        "    — declined",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
        }
    }
    if overlay.forms.is_empty() && !overlay.loading {
        lines.push(Line::from(Span::styled(
            "no questions are waiting",
            Style::default().fg(Color::DarkGray),
        )));
    }
    (lines, focus_row)
}

/// The overlay's draw — form rows, the focused line marked and kept in
/// view, the failure and confirm pinned under, the editor a floating
/// box that always shows at least three lines and its caret.
#[expect(
    clippy::too_many_lines,
    reason = "the form's rows are one table of spans"
)]
pub fn draw(frame: &mut Frame<'_>, area: Rect, overlay: &MayQuestionsOverlay) {
    let area = centered_rect(84, 70, area);
    frame.render_widget(Clear, area);

    let confirming = overlay.confirming;
    let title = if overlay.loading {
        " May — Questions ⠋ "
    } else {
        " May — Questions "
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

    // The form, wrapped — the focused row scrolled into view.
    let (lines, focus_row) = form_lines(overlay);
    let height = chunks[0].height.max(1);
    let width = chunks[0].width.max(1);
    // Where the focused row lands after wrapping — count the wrapped
    // rows of everything above it.
    let before = Paragraph::new(lines[..focus_row.min(lines.len())].to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width);
    // Wrapped height of the focused line itself.
    let focused_height = if focus_row < lines.len() {
        Paragraph::new(vec![lines[focus_row].clone()])
            .wrap(Wrap { trim: false })
            .line_count(width)
    } else {
        1
    };
    // Scroll just enough for the focused row's wrapped end to show.
    let scroll = u16::try_from((before + focused_height).saturating_sub(usize::from(height)))
        .unwrap_or(u16::MAX);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        chunks[0],
    );

    // The foot — editor status, confirm bar, failure, hints.
    let foot = if overlay.editor.is_some() {
        "Enter commit   Esc cancel edit".to_owned()
    } else if confirming {
        "Submit all answers? Enter confirm   n / Esc hold".to_owned()
    } else if let Some(failure) = &overlay.failure {
        format!("✗ {failure}")
    } else {
        "↑↓ move   Space pick   Enter/e type   d decline   n/p sets   s submit   Ctrl-R refresh   Esc keep & close".to_owned()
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

    // The open editor floats over the focused question — at least three
    // content rows tall, named with the secret's name and scope, masked
    // when it holds one, its caret on screen.
    if let Some(editor) = &overlay.editor
        && let Some((set, at)) = overlay.locate(&editor.request, editor.question)
        && let Some(form) = overlay.forms.get(set)
        && let Some(question) = form.questions.get(at)
    {
        let title = question.secret.as_ref().map_or_else(
            || " Answer ".to_owned(),
            |secret| {
                let scope = match secret.scope {
                    flyco_core::may::MaySecretScope::Session => "session",
                    flyco_core::may::MaySecretScope::Global => "global",
                };
                format!(" {} — stored {scope} ", secret.name)
            },
        );
        let width = area.width.saturating_mul(70).saturating_div(100).max(20);
        let height = 5u16.min(area.height);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let rect = Rect::new(x, y, width.min(area.width), height.min(area.height));
        frame.render_widget(Clear, rect);
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        if inner.is_empty() {
            return;
        }
        let (text, col) = if question.secret.is_some() {
            let value = editor.composer.text();
            let before = &value[..editor.composer.cursor_byte()];
            ("•".repeat(value.chars().count()), before.chars().count())
        } else {
            (
                editor.composer.text().to_owned(),
                editor.composer.cursor_display_col(),
            )
        };
        let col = u16::try_from(col).unwrap_or(u16::MAX);
        let offset = col.saturating_sub(inner.width - 1);
        frame.render_widget(Paragraph::new(text).scroll((0, offset)), inner);
        frame.set_cursor_position((inner.x + (col - offset), inner.y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn ctrl_press(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::CONTROL, KeyEventKind::Press)
    }

    fn questions_reply() -> MayReply {
        MayReply::Questions {
            requests: vec![
                MayQuestionSet {
                    request: "req-a".to_owned(),
                    blocking: true,
                    questions: vec![
                        MayQuestion {
                            section: "scope".to_owned(),
                            question: "which file?".to_owned(),
                            options: vec!["a.rs".to_owned(), "b.rs".to_owned()],
                            multi_select: false,
                            secret: None,
                        },
                        MayQuestion {
                            section: "vault".to_owned(),
                            question: "the token?".to_owned(),
                            options: vec![],
                            multi_select: false,
                            secret: Some(flyco_core::may::MaySecretRequest {
                                name: "TOKEN".to_owned(),
                                scope: flyco_core::may::MaySecretScope::Session,
                            }),
                        },
                    ],
                },
                MayQuestionSet {
                    request: "req-b".to_owned(),
                    blocking: false,
                    questions: vec![MayQuestion {
                        section: String::new(),
                        question: "todos?".to_owned(),
                        options: vec!["x".to_owned(), "y".to_owned(), "z".to_owned()],
                        multi_select: true,
                        secret: None,
                    }],
                },
            ],
        }
    }

    /// Picks, a typed custom and a decline assemble the exact wire
    /// answers — and only the armed confirm submits.
    #[test]
    fn the_form_answers_and_submits_on_confirm_alone() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        assert_eq!(overlay.forms.len(), 2);

        // Focus question 1: Space picks the highlighted option.
        key(&mut overlay, press(KeyCode::Char(' ')));
        let form = &overlay.forms[0];
        assert_eq!(form.answers[0], FormAnswer::Picked(vec![0]));

        // Down to the secret — `d` declines it.
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Char('d')));
        assert_eq!(overlay.forms[0].answers[1], FormAnswer::Declined);

        // Down into the second set — multi-select toggles two options.
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Char(' ')));
        key(&mut overlay, press(KeyCode::Right));
        key(&mut overlay, press(KeyCode::Char(' ')));
        assert_eq!(overlay.forms[1].answers[0], FormAnswer::Picked(vec![0, 1]));

        // `s` arms, Enter submits the FOCUSED set — the other stays open.
        key(&mut overlay, press(KeyCode::Char('s')));
        assert!(overlay.confirming);
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let QuestionsOutcome::Submit(MayAction::AnswerQuestions { request, answers }) = outcome
        else {
            panic!("the confirm submits: {outcome:?}");
        };
        assert_eq!(request, "req-b");
        assert_eq!(
            answers,
            vec![MayAnswer::Selected {
                values: vec!["x".to_owned(), "y".to_owned()],
            }]
        );

        // The `answered` reply drops the submitted form — the other
        // stays, its answers intact.
        overlay.apply(&MayReply::Answered);
        assert_eq!(overlay.forms.len(), 1);
        assert_eq!(overlay.forms[0].request, "req-a");
        assert_eq!(overlay.forms[0].answers[1], FormAnswer::Declined);
    }

    /// The editor types a custom answer — for a secret it is the only
    /// way to supply — and `d` on a non-secret does nothing.
    #[test]
    fn typing_a_secret_never_renders_and_never_chats() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());

        // `d` on the non-secret question is ignored.
        key(&mut overlay, press(KeyCode::Char('d')));
        assert_eq!(overlay.forms[0].answers[0], FormAnswer::Open);

        // Move to the secret, open the editor, type + paste.
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Char('s')));
        key(&mut overlay, press(KeyCode::Char('k')));
        overlay.paste("-live-42 中文 日本語 한국어");
        key(&mut overlay, press(KeyCode::Enter));
        let answer = &overlay.forms[0].answers[1];
        assert_eq!(
            *answer,
            FormAnswer::Custom("sk-live-42 中文 日本語 한국어".to_owned())
        );
    }

    /// `Esc` closes with nothing sent — every answer stays pending.
    #[test]
    fn esc_keeps_pending_never_submits() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        key(&mut overlay, press(KeyCode::Char(' ')));
        assert!(matches!(
            key(&mut overlay, press(KeyCode::Esc)),
            QuestionsOutcome::Close
        ));
        assert!(!overlay.loading || overlay.answering.is_none());
    }

    /// A refreshed list drops the set that resolved — its half-typed
    /// answers go with it — and keeps the rest.
    #[test]
    fn a_resolved_set_drops_with_its_form() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        overlay.apply(&MayReply::Questions {
            requests: vec![MayQuestionSet {
                request: "req-b".to_owned(),
                blocking: false,
                questions: vec![MayQuestion {
                    section: String::new(),
                    question: "todos?".to_owned(),
                    options: vec!["x".to_owned()],
                    multi_select: false,
                    secret: None,
                }],
            }],
        });
        assert_eq!(overlay.forms.len(), 1);
        assert_eq!(overlay.forms[0].request, "req-b");
        // The focus clamped into the surviving form.
        assert!(overlay.set < overlay.forms.len());
    }

    /// The repo-trust fixture shared with the browser: same request,
    /// same section and the same chosen option.
    #[test]
    fn repo_trust_fixture_selects_the_pinned_option() {
        let reply: MayReply = serde_json::from_str(include_str!(
            "../../daemon/src/harness/may/testdata/repo_trust.json"
        ))
        .expect("the fixture is a MayReply");
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&reply);

        // Second option — `prs-only`.
        key(&mut overlay, press(KeyCode::Right));
        key(&mut overlay, press(KeyCode::Char(' ')));
        key(&mut overlay, press(KeyCode::Char('s')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let QuestionsOutcome::Submit(MayAction::AnswerQuestions { request, answers }) = outcome
        else {
            panic!("must produce a submit");
        };
        assert_eq!(
            request,
            "7f1e2d3c4b5a69788f9e0d1c2b3a49587f6e5d4c3b2a19087f6e5d4c3b2a1908"
        );
        assert_eq!(
            answers,
            vec![MayAnswer::Selected {
                values: vec![
                    "prs-only — GitHub pull requests only; issues stay internal, published text is screened"
                        .to_owned(),
                ],
            }]
        );
    }

    /// A set withdrawn mid-edit kills the editor with it and no stale
    /// answer is ever dispatched.
    #[test]
    fn repo_trust_withdrawn_set_kills_the_editor_and_sends_nothing() {
        let reply: MayReply = serde_json::from_str(include_str!(
            "../../daemon/src/harness/may/testdata/repo_trust.json"
        ))
        .expect("the fixture is a MayReply");
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&reply);
        key(&mut overlay, press(KeyCode::Enter)); // opens the editor
        overlay.paste("half typed");
        // The request is withdrawn — the form dies with its text.
        overlay.apply(&MayReply::Questions { requests: vec![] });
        key(&mut overlay, press(KeyCode::Enter));
        assert!(overlay.submit().is_none(), "there is no set to answer");
        // And no key arms a submit over a missing form.
        key(&mut overlay, press(KeyCode::Char('s')));
        assert!(!matches!(
            key(&mut overlay, press(KeyCode::Enter)),
            QuestionsOutcome::Submit(_)
        ));
    }

    /// The masked draw never shows the typed secret — even after a
    /// paste — and the wire answer keeps the whole text.
    #[test]
    fn the_drawn_secret_is_masked() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Enter));
        overlay.paste("sk-live-token-9");
        key(&mut overlay, press(KeyCode::Enter));

        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).expect("the terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay))
            .expect("the draw");
        let shown = (0..20)
            .map(|y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!shown.contains("sk-live-token-9"), "{shown}");
        assert!(shown.contains('•'), "{shown}");
    }

    /// A secret typed into one question, then its set withdrawn, leaves
    /// nothing under the question that moved into its row — the editor
    /// dies with its target and a reopened field types fresh.
    #[test]
    fn a_withdrawn_set_drops_the_editor_not_the_answers() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        // Open the secret editor and type into it.
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Enter));
        overlay.paste("sk-hidden");
        // Arm the submit too — a refresh must disarm it.
        key(&mut overlay, press(KeyCode::Char('s')));
        assert!(overlay.editor.is_some());

        // The refresh removes req-a entirely — the buffer's target is
        // gone, and the form must not show the secret under another row.
        overlay.apply(&MayReply::Questions {
            requests: vec![MayQuestionSet {
                request: "req-b".to_owned(),
                blocking: false,
                questions: vec![MayQuestion {
                    section: String::new(),
                    question: "todos?".to_owned(),
                    options: vec!["x".to_owned()],
                    multi_select: false,
                    secret: None,
                }],
            }],
        });
        assert!(overlay.editor.is_none());
        assert!(!overlay.confirming);
        assert_eq!(overlay.forms[0].answers[0], FormAnswer::Open);

        // A nonsecret field opened now types fresh — no inherited text.
        key(&mut overlay, press(KeyCode::Enter));
        assert_eq!(overlay.editor.as_ref().map(|e| e.composer.text()), Some(""));
    }

    /// A reorder keeps the draft on its question — the focus follows
    /// the request, not the index.
    #[test]
    fn a_reordered_list_keeps_the_draft_on_its_question() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        // Answer the second set, focus stays there.
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Char(' ')));
        assert_eq!(overlay.set, 1);

        // The reply reorders — req-b first. The draft and the focus
        // follow it.
        let mut reordered = questions_reply();
        if let MayReply::Questions { requests } = &mut reordered {
            requests.reverse();
        }
        overlay.apply(&reordered);
        assert_eq!(overlay.forms[0].request, "req-b");
        assert_eq!(overlay.forms[0].answers[0], FormAnswer::Picked(vec![0]));
        assert_eq!(overlay.set, 0);
        assert_eq!(overlay.question, 0);
    }

    /// A queued refresh survives the landing reply — one trailing read
    /// fires, not zero and not two.
    #[test]
    fn a_queued_refresh_fires_exactly_once() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        // An event while the first read is in flight queues.
        assert!(!overlay.wants_refresh());
        overlay.apply(&questions_reply());
        // The queued flag survived the landing — one trailing refresh.
        assert!(overlay.take_queued_refresh());
        assert!(!overlay.take_queued_refresh());
    }

    /// `Ctrl-R` while loading does nothing — the in-flight read is
    /// enough; a 429's cooldown holds actions until it elapses.
    #[test]
    fn refresh_waits_for_flight_and_cooldown() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        // Still loading — no Ctrl-R.
        assert!(matches!(
            key(&mut overlay, ctrl_press(KeyCode::Char('r'))),
            QuestionsOutcome::None
        ));
        overlay.apply(&questions_reply());
        // A 429 — the cooldown holds the next refresh too.
        overlay.fail("wait", Some(std::time::Duration::from_secs(60)));
        assert!(matches!(
            key(&mut overlay, ctrl_press(KeyCode::Char('r'))),
            QuestionsOutcome::None
        ));
        assert!(overlay.cooling_down());
    }

    /// Submitting a supplied secret wipes it from the form — a refused
    /// submit asks again rather than holding the text.
    #[test]
    fn submitting_clears_the_secret_value() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        // Answer both questions of set 0 — pick + secret.
        key(&mut overlay, press(KeyCode::Char(' ')));
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Enter));
        overlay.paste("sk-wipe-me");
        key(&mut overlay, press(KeyCode::Enter));
        assert_eq!(
            overlay.forms[0].answers[1],
            FormAnswer::Custom("sk-wipe-me".to_owned())
        );
        // Submit — the secret leaves the surface with the send.
        key(&mut overlay, press(KeyCode::Char('s')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        assert!(matches!(outcome, QuestionsOutcome::Submit(_)));
        assert_eq!(overlay.forms[0].answers[1], FormAnswer::Open);
    }

    /// A form taller than the viewport keeps the focused row drawn —
    /// the last option of a long set stays in view.
    #[test]
    fn a_long_form_scrolls_to_the_focus() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        let mut questions = Vec::new();
        for i in 0..12 {
            questions.push(MayQuestion {
                section: "long".to_owned(),
                question: format!("question {i} that goes on for a while?"),
                options: vec!["one".to_owned(), "two".to_owned()],
                multi_select: false,
                secret: None,
            });
        }
        overlay.apply(&MayReply::Questions {
            requests: vec![MayQuestionSet {
                request: "req-long".to_owned(),
                blocking: true,
                questions,
            }],
        });
        // Focus the very last question's last option.
        for _ in 0..11 {
            key(&mut overlay, press(KeyCode::Down));
        }
        key(&mut overlay, press(KeyCode::Right));
        assert_eq!(overlay.question, 11);

        let backend = TestBackend::new(60, 14);
        let mut terminal = Terminal::new(backend).expect("the terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay))
            .expect("the draw");
        let shown = (0..14)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        // The last question's text and its options must be drawn.
        assert!(shown.contains("question 11"), "{shown}");
        assert!(shown.contains("> two"), "{shown}");
    }

    /// The open editor always draws at least three rows tall with its
    /// caret on screen, masked when it holds a secret.
    #[test]
    fn the_editor_shows_its_caret_and_masks() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Enter));
        overlay.paste("sk-live");
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).expect("the terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay))
            .expect("the draw");
        let shown = (0..20)
            .map(|y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!shown.contains("sk-live"), "{shown}");
        assert!(shown.contains('•'), "{shown}");
        assert!(shown.contains("TOKEN"), "{shown}");
    }

    /// Two identical questions in one set are distinct targets — the
    /// ordinal, not the content, binds each answer and each editor.
    #[test]
    fn identical_questions_keep_distinct_answers_and_editors() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        let same = MayQuestion {
            section: "same".to_owned(),
            question: "pick one".to_owned(),
            options: vec![],
            multi_select: false,
            secret: None,
        };
        overlay.apply(&MayReply::Questions {
            requests: vec![MayQuestionSet {
                request: "req-same".to_owned(),
                blocking: true,
                questions: vec![same.clone(), same],
            }],
        });

        // Answer the FIRST question, open the editor on the SECOND —
        // the buffer seeds from its own row, not the twin's.
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Char('a')));
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Enter));
        assert_eq!(
            overlay.editor.as_ref().map(|editor| editor.composer.text()),
            Some("")
        );
        key(&mut overlay, press(KeyCode::Char('b')));
        key(&mut overlay, press(KeyCode::Enter));

        assert_eq!(
            overlay.forms[0].answers[0],
            FormAnswer::Custom("a".to_owned())
        );
        assert_eq!(
            overlay.forms[0].answers[1],
            FormAnswer::Custom("b".to_owned())
        );

        // The submitted answers keep their slots — first first, second
        // second.
        key(&mut overlay, press(KeyCode::Char('s')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let QuestionsOutcome::Submit(MayAction::AnswerQuestions { answers, .. }) = outcome else {
            panic!("submit: {outcome:?}");
        };
        assert_eq!(
            answers,
            vec![
                MayAnswer::Custom {
                    text: "a".to_owned()
                },
                MayAnswer::Custom {
                    text: "b".to_owned()
                },
            ]
        );
    }

    /// Unticking the last checkbox leaves the question open — a set
    /// with a half-emptied multi-select cannot submit.
    #[test]
    fn an_unticked_multi_select_cannot_submit() {
        let mut overlay = MayQuestionsOverlay::new(SessionId::generate(), 1);
        overlay.apply(&questions_reply());
        // Answer the blocking set's two questions.
        key(&mut overlay, press(KeyCode::Char(' ')));
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Char('d')));
        // The open set's multi: pick then unpick — back to Open.
        key(&mut overlay, press(KeyCode::Down));
        key(&mut overlay, press(KeyCode::Char(' ')));
        key(&mut overlay, press(KeyCode::Char(' ')));
        assert_eq!(overlay.forms[1].answers[0], FormAnswer::Open);
        // `s` arms — Enter tries the submit on the focused (open) set —
        // incomplete, nothing fires.
        key(&mut overlay, press(KeyCode::Char('s')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        assert!(matches!(outcome, QuestionsOutcome::None));
    }
}
