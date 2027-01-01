//! Private session peers — the owner's other May sessions, the queued
//! message or the confined side question, and the frozen review that
//! guards it. A queued message lands on the peer's queue and can reach
//! its next turn; a `btw` is the read-only question. Nothing typed
//! here ever enters the transcript: drafts, the arm and the result die
//! with the overlay, on invalidation, and on disconnect — a private
//! text is never re-sent.

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::SessionState;
use flyco_core::may::{
    MayPeer, MayPeerMode, MayWorkspaceRequest as Request, MayWorkspaceView as View,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::input::Composer;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;

/// A contact ready to send — frozen peer row, channel and text. The
/// review shows exactly this; the submit re-uses it, never the
/// editor's current contents.
struct Arm {
    peer: MayPeer,
    mode: MayPeerMode,
    text: String,
}

impl std::fmt::Debug for Arm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PeerArm(private)")
    }
}

/// The peers surface — one listing plus at most one draft, arm or
/// scroll position.
pub(super) struct Peers {
    cursor: usize,
    /// Wrapped-review/answer scroll — `PgUp`/`PgDown` only.
    scroll: u16,
    /// Peer, channel and the isolated editor — `Enter` freezes it.
    draft: Option<(MayPeer, MayPeerMode, Composer)>,
    /// The frozen review — `y` submits, `Esc`/`n` backs out.
    arm: Option<Arm>,
}

impl std::fmt::Debug for Peers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Peers(private)")
    }
}

impl Peers {
    pub(super) const fn new() -> Self {
        Self {
            cursor: 0,
            scroll: 0,
            draft: None,
            arm: None,
        }
    }

    /// An invalidation, close or disconnect drops every sensitive part
    /// — the draft, the armed text, the scroll position.
    pub(super) fn disarm(&mut self) {
        self.arm = None;
        self.draft = None;
        self.scroll = 0;
    }

    /// A pasted block goes into the draft only.
    pub(super) fn paste(&mut self, text: &str) {
        if let Some((_, _, editor)) = &mut self.draft {
            editor.insert_raw_str(text);
        }
    }

    /// A draft or armed review holds unsent private text.
    pub(super) const fn editing(&self) -> bool {
        self.draft.is_some() || self.arm.is_some()
    }

    /// Keys shared by the listing and the result: `Esc` closes the
    /// surface outright, `r` asks for one listing re-read — nothing
    /// else refreshes on its own.
    pub(super) fn key(&mut self, key: KeyEvent, view: &View) -> Outcome {
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Esc if self.draft.is_none() && self.arm.is_none() => {
                    return Outcome::Close;
                }
                KeyCode::Char('r') if !self.editing() => {
                    return Outcome::Workspace(Request::Peers);
                }
                _ => {}
            }
        }
        match view {
            View::Peers { peers } => self.listing_key(key, peers),
            View::PeerResult { .. } => {
                match key.code {
                    KeyCode::PageDown => self.scroll = self.scroll.saturating_add(8),
                    KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                    _ => {}
                }
                Outcome::None
            }
            _ => Outcome::None,
        }
    }

    /// Keys on the listing — a peer that is not `Active` cannot be
    /// contacted: `m`/`b` refuse to open.
    fn listing_key(&mut self, key: KeyEvent, peers: &[MayPeer]) -> Outcome {
        // Armed review — `y` submits the frozen target and text, `n`
        // or `Esc` backs the arm out without touching the draft list.
        if self.arm.is_some() {
            match key.code {
                KeyCode::Char('y') if key.modifiers.is_empty() => {
                    let arm = self.arm.take().expect("armed");
                    return Outcome::Workspace(Request::ContactPeer {
                        peer: Box::new(arm.peer),
                        mode: arm.mode,
                        text: arm.text,
                    });
                }
                KeyCode::Char('n') | KeyCode::Esc if key.modifiers.is_empty() => {
                    self.arm = None;
                    self.scroll = 0;
                    return Outcome::None;
                }
                KeyCode::PageDown => self.scroll = self.scroll.saturating_add(8),
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                _ => {}
            }
            return Outcome::None;
        }
        if let Some((peer, mode, editor)) = &mut self.draft {
            // The isolated editor: Enter arms, Esc drops the draft —
            // the peer and mode are frozen on it.
            match key.code {
                KeyCode::Esc if key.modifiers.is_empty() => {
                    self.draft = None;
                }
                KeyCode::Enter if key.modifiers.is_empty() => {
                    let text = editor.text().trim().to_owned();
                    if !text.is_empty() {
                        self.arm = Some(Arm {
                            peer: peer.clone(),
                            mode: *mode,
                            text,
                        });
                        self.draft = None;
                        self.scroll = 0;
                    }
                }
                _ => editor.edit_document(key),
            }
            return Outcome::None;
        }
        match key.code {
            KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(peers.len().saturating_sub(1));
            }
            KeyCode::Char('m' | 'b') => {
                let Some(peer) = peers.get(self.cursor) else {
                    return Outcome::None;
                };
                if peer.state != SessionState::Active {
                    return Outcome::None;
                }
                let mode = if key.code == KeyCode::Char('m') {
                    MayPeerMode::Message
                } else {
                    MayPeerMode::Btw
                };
                self.draft = Some((peer.clone(), mode, Composer::default()));
            }
            _ => {}
        }
        Outcome::None
    }

    /// Render the surface — the listing, the draft's isolated editor,
    /// the frozen review, or the result. Returns the footer hint.
    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, view: &View) -> &'static str {
        match view {
            View::PeerResult { mode, answer, .. } => {
                let heading = match mode {
                    MayPeerMode::Message => "Message queued",
                    MayPeerMode::Btw => "Private answer",
                };
                let mut lines = vec![Line::from(heading).bold()];
                if let Some(answer) = answer {
                    lines.push(Line::from(""));
                    for line in answer.split('\n') {
                        lines.push(Line::from(format!("  {line}")));
                    }
                }
                frame.render_widget(
                    Paragraph::new(lines)
                        .wrap(Wrap { trim: true })
                        .scroll((self.scroll, 0)),
                    area,
                );
                "r refresh   Esc back"
            }
            View::Peers { peers } => {
                if let Some(arm) = &self.arm {
                    let what = match arm.mode {
                        MayPeerMode::Message => "Queue message for",
                        MayPeerMode::Btw => "Private question for",
                    };
                    let mut lines = vec![
                        Line::from(format!("{what} {}", arm.peer.title).bold()),
                        Line::from(format!("  session {}", arm.peer.id)).dim(),
                        Line::from(""),
                    ];
                    for line in arm.text.split('\n') {
                        lines.push(Line::from(format!("  {line}")));
                    }
                    frame.render_widget(
                        Paragraph::new(lines)
                            .wrap(Wrap { trim: true })
                            .scroll((self.scroll, 0)),
                        area,
                    );
                    return "y send   Esc cancel";
                }
                if let Some((peer, mode, editor)) = &self.draft {
                    let what = match mode {
                        MayPeerMode::Message => "Queue message for",
                        MayPeerMode::Btw => "Private question for",
                    };
                    let lines = vec![
                        Line::from(format!("{what} {}", peer.title).bold()),
                        Line::from(format!("  session {}", peer.id)).dim(),
                        Line::from(""),
                    ];
                    let [head, input] = ratatui::layout::Layout::vertical([
                        ratatui::layout::Constraint::Length(4),
                        ratatui::layout::Constraint::Min(3),
                    ])
                    .areas(area);
                    frame.render_widget(Paragraph::new(lines), head);
                    draw_document(frame, input, editor);
                    return "Enter review   Esc cancel";
                }
                if peers.is_empty() {
                    frame.render_widget(
                        Paragraph::new("No other May sessions are running.").dim(),
                        area,
                    );
                    return "r refresh   Esc back";
                }
                let lines = peers
                    .iter()
                    .enumerate()
                    .skip(self.cursor)
                    .map(|(index, peer)| {
                        let mark = if index == self.cursor { ">" } else { " " };
                        let reachable = peer.state == SessionState::Active;
                        let line = Line::from(format!(
                            "{mark} {}  {:?} {:?}  {}  {}  {}",
                            peer.title,
                            peer.state,
                            peer.activity,
                            peer.region.as_deref().unwrap_or("—"),
                            peer.machine_type.as_deref().unwrap_or("—"),
                            peer.id,
                        ));
                        if reachable { line } else { line.dark_gray() }
                    })
                    .collect::<Vec<_>>();
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
                "m message   b question   r refresh   Esc back"
            }
            _ => "Esc back",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use flyco_core::{MachineId, SessionActivity, SessionId, SessionState};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn peer(id: SessionId, state: SessionState, title: &str) -> MayPeer {
        MayPeer {
            id,
            title: title.to_owned(),
            state,
            activity: SessionActivity::Idle,
            machine: Some(MachineId::generate()),
            region: Some("us-east-1".to_owned()),
            machine_type: Some("m7i.xlarge".to_owned()),
        }
    }

    fn listing(peers: Vec<MayPeer>) -> View {
        View::Peers { peers }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn peers_arm_submits_only_on_y() {
        let target = peer(SessionId::generate(), SessionState::Active, "build");
        let mut tool = Peers::new();
        let view = listing(vec![target.clone()]);
        tool.key(press(KeyCode::Char('m')), &view);
        tool.paste("the expo");
        // An `r` typed mid-draft goes into the text, never a refresh.
        assert!(matches!(
            tool.key(press(KeyCode::Char('r')), &view),
            Outcome::None
        ));
        tool.paste("t is done");
        assert!(tool.editing());
        // Enter freezes the review; a second Enter never sends.
        tool.key(press(KeyCode::Enter), &view);
        let again = tool.key(press(KeyCode::Enter), &view);
        assert!(matches!(again, Outcome::None));
        let outcome = tool.key(press(KeyCode::Char('y')), &view);
        let Outcome::Workspace(Request::ContactPeer { peer, mode, text }) = outcome else {
            panic!("y submits the armed contact");
        };
        assert!(peer.id == target.id && mode == MayPeerMode::Message);
        assert_eq!(text, "the export is done");
        assert!(!tool.editing());
    }

    #[test]
    fn peers_inactive_rows_take_no_channel() {
        let paused = peer(SessionId::generate(), SessionState::Paused, "paused");
        let mut tool = Peers::new();
        let view = listing(vec![paused]);
        for code in [KeyCode::Char('m'), KeyCode::Char('b')] {
            let outcome = tool.key(press(code), &view);
            assert!(
                matches!(outcome, Outcome::None),
                "{code:?} on a paused peer"
            );
            assert!(!tool.editing(), "no draft opened for a paused peer");
        }
    }

    #[test]
    fn peers_esc_drops_draft_and_arm() {
        let target = peer(SessionId::generate(), SessionState::Active, "build");
        let mut tool = Peers::new();
        let view = listing(vec![target]);
        tool.key(press(KeyCode::Char('b')), &view);
        tool.paste("where is the config?");
        tool.key(press(KeyCode::Esc), &view);
        assert!(!tool.editing(), "Esc dropped the draft");
        tool.key(press(KeyCode::Char('b')), &view);
        tool.paste("again");
        tool.key(press(KeyCode::Enter), &view);
        tool.key(press(KeyCode::Esc), &view);
        assert!(!tool.editing(), "Esc dropped the armed review");
        // Esc once more closes the surface; nothing was submitted.
        assert!(matches!(
            tool.key(press(KeyCode::Char('y')), &view),
            Outcome::None
        ));
        assert!(matches!(
            tool.key(press(KeyCode::Esc), &view),
            Outcome::Close
        ));
    }

    #[test]
    fn peers_esc_closes_the_result_and_r_only_reads() {
        let mut tool = Peers::new();
        let result = View::PeerResult {
            mode: MayPeerMode::Btw,
            sender: SessionId::generate(),
            peer: SessionId::generate(),
            answer: Some("conf/settings.toml".to_owned()),
        };
        assert!(matches!(
            tool.key(press(KeyCode::Esc), &result),
            Outcome::Close
        ));
        // `r` on the result is one refresh request, never a send.
        assert!(matches!(
            tool.key(press(KeyCode::Char('r')), &result),
            Outcome::Workspace(Request::Peers)
        ));
    }

    #[test]
    fn peers_disarm_drops_draft_and_arm() {
        let target = peer(SessionId::generate(), SessionState::Active, "build");
        let mut tool = Peers::new();
        let view = listing(vec![target]);
        tool.key(press(KeyCode::Char('m')), &view);
        tool.paste("in flight");
        tool.disarm();
        assert!(!tool.editing(), "disarm dropped the draft");
        tool.key(press(KeyCode::Char('b')), &view);
        tool.paste("again");
        tool.key(press(KeyCode::Enter), &view);
        assert!(tool.editing(), "armed");
        tool.disarm();
        assert!(!tool.editing(), "disarm dropped the arm");
    }

    #[test]
    fn peers_private_fields_never_debug() {
        let arm = Arm {
            peer: peer(SessionId::generate(), SessionState::Active, "t"),
            mode: MayPeerMode::Btw,
            text: "secret".to_owned(),
        };
        let debug = format!("{arm:?}");
        assert_eq!(debug, "PeerArm(private)");
        assert!(!debug.contains("secret"));
    }

    /// `Workspace::refreshed` keeps the peers tool alive for both
    /// views, a result draws its private answer to the buffer, and an
    /// invalidation drops it to an empty listing.
    #[test]
    fn workspace_invalidates_a_landed_result() {
        let target = peer(SessionId::generate(), SessionState::Active, "build");
        let listing = listing(vec![target]);
        let session = SessionId::generate();
        let mut workspace =
            super::super::may_workspace::Workspace::refreshed(&listing, None, session, 1);
        let result = View::PeerResult {
            mode: MayPeerMode::Btw,
            sender: session,
            peer: SessionId::generate(),
            answer: Some("line one\nline two".to_owned()),
        };
        workspace =
            super::super::may_workspace::Workspace::refreshed(&result, Some(workspace), session, 2);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                workspace.draw(frame, area, None, None);
            })
            .expect("draw");
        let text: String = (0..24u16)
            .flat_map(|y| (0..80u16).map(move |x| (x, y)))
            .filter_map(|(x, y)| {
                terminal
                    .backend()
                    .buffer()
                    .cell((x, y))
                    .map(|c| c.symbol().to_owned())
            })
            .collect();
        assert!(text.contains("Private answer"), "{text}");
        assert!(text.contains("line one"), "{text}");
        assert!(text.contains("line two"), "{text}");
        workspace.invalidate_automation();
        assert!(
            matches!(workspace.view_for_test(), View::Peers { peers } if peers.is_empty()),
            "the landed answer dropped to an empty listing"
        );
    }
}
