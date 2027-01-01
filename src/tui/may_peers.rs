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
    MayNativePeer, MayPeer, MayPeerMode, MayWorkspaceRequest as Request, MayWorkspaceView as View,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::input::Composer;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;

/// One contactable row — a Flyco network peer or a discovered
/// May-network native peer. The two listings share the editor, the
/// frozen review and the channels; which wire request a submit builds
/// is the only difference.
#[derive(Clone)]
enum Target {
    Flyco(MayPeer),
    Native(MayNativePeer),
}

impl Target {
    /// The review's one-line name.
    fn title(&self) -> &str {
        match self {
            Self::Flyco(peer) => &peer.title,
            Self::Native(peer) => &peer.title,
        }
    }

    /// The id line under the title.
    fn address(&self) -> String {
        match self {
            Self::Flyco(peer) => format!("  session {}", peer.id),
            Self::Native(peer) => format!("  {}:{}", peer.machine, peer.session),
        }
    }

    /// The wire request the armed review submits — the frozen row,
    /// channel and text, never the editor's live contents.
    fn request(self, mode: MayPeerMode, text: String) -> Request {
        match self {
            Self::Flyco(peer) => Request::ContactPeer {
                peer: Box::new(peer),
                mode,
                text,
            },
            Self::Native(peer) => Request::ContactNativePeer {
                peer: Box::new(peer),
                mode,
                text,
            },
        }
    }
}

/// A contact ready to send — frozen peer row, channel and text. The
/// review shows exactly this; the submit re-uses it, never the
/// editor's current contents.
struct Arm {
    target: Target,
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
    draft: Option<(Target, MayPeerMode, Composer)>,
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

    /// Keys shared by the listings and the results: `Esc` closes the
    /// surface outright, `Tab` swaps the Flyco and the discovered
    /// May-network listings, `r` re-reads the listing on screen —
    /// never while a draft or an arm holds unsent text.
    pub(super) fn key(&mut self, key: KeyEvent, view: &View) -> Outcome {
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Esc if self.draft.is_none() && self.arm.is_none() => {
                    return Outcome::Close;
                }
                KeyCode::Char('r') if !self.editing() => {
                    return Outcome::Workspace(Self::read_of(view));
                }
                KeyCode::Tab if !self.editing() => {
                    return Outcome::Workspace(match view {
                        View::Peers { .. } | View::PeerResult { .. } => Request::NativePeers,
                        _ => Request::Peers,
                    });
                }
                _ => {}
            }
        }
        match view {
            View::Peers { peers } => self.listing_key(key, peers.len(), |index| {
                let peer = peers.get(index)?;
                (peer.state == SessionState::Active).then(|| Target::Flyco(peer.clone()))
            }),
            View::NativePeers { directory } => {
                self.listing_key(key, directory.peers.len(), |index| {
                    let peer = directory.peers.get(index)?;
                    (!peer.suspended).then(|| Target::Native(peer.clone()))
                })
            }
            View::PeerResult { .. } | View::NativePeerResult { .. } => {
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

    /// The re-read the listing on screen answers.
    const fn read_of(view: &View) -> Request {
        match view {
            View::NativePeers { .. } | View::NativePeerResult { .. } => Request::NativePeers,
            _ => Request::Peers,
        }
    }

    /// Keys on a listing — a peer that cannot be contacted takes no
    /// channel: `m`/`b` refuse to open on it. `selected` materializes
    /// only the row the draft is opened for — a key read never clones
    /// the whole directory.
    fn listing_key(
        &mut self,
        key: KeyEvent,
        len: usize,
        selected: impl Fn(usize) -> Option<Target>,
    ) -> Outcome {
        // Armed review — `y` submits the frozen target and text, `n`
        // or `Esc` backs the arm out without touching the draft list.
        if self.arm.is_some() {
            match key.code {
                KeyCode::Char('y') if key.modifiers.is_empty() => {
                    let arm = self.arm.take().expect("armed");
                    return Outcome::Workspace(arm.target.request(arm.mode, arm.text));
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
        if let Some((target, mode, editor)) = &mut self.draft {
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
                            target: target.clone(),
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
                self.cursor = (self.cursor + 1).min(len.saturating_sub(1));
            }
            KeyCode::Char('m' | 'b') => {
                let Some(target) = selected(self.cursor) else {
                    return Outcome::None;
                };
                let mode = if key.code == KeyCode::Char('m') {
                    MayPeerMode::Message
                } else {
                    MayPeerMode::Btw
                };
                self.draft = Some((target, mode, Composer::default()));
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
                self.draw_result(frame, area, *mode, None, answer.as_deref())
            }
            View::NativePeerResult { mode, answer, peer } => self.draw_result(
                frame,
                area,
                *mode,
                Some(&format!("{}:{}", peer.machine, peer.session)),
                answer.as_deref(),
            ),
            View::Peers { peers } => self.draw_listing(
                frame,
                area,
                peers.iter().map(|peer| {
                    (
                        Line::from(format!(
                            "{}  {:?} {:?}  {}  {}  {}",
                            peer.title,
                            peer.state,
                            peer.activity,
                            peer.region.as_deref().unwrap_or("—"),
                            peer.machine_type.as_deref().unwrap_or("—"),
                            peer.id,
                        )),
                        peer.state == SessionState::Active,
                    )
                }),
                &[],
                "No other May sessions are running.",
            ),
            View::NativePeers { directory } => self.draw_listing(
                frame,
                area,
                directory.peers.iter().map(|peer| {
                    let liveness = if peer.suspended {
                        "suspended"
                    } else if peer.running {
                        "running"
                    } else {
                        "idle"
                    };
                    (
                        Line::from(format!(
                            "{}  {}:{}  {}",
                            peer.title, peer.machine, peer.session, liveness
                        )),
                        !peer.suspended,
                    )
                }),
                &directory.unavailable,
                "No May peers discovered.",
            ),
            _ => "Esc back",
        }
    }

    /// A landed result — the channel's word plus the answer; a native
    /// result also names the machine:session it came from, so two
    /// same-titled rows never blur.
    fn draw_result(
        &self,
        frame: &mut Frame,
        area: Rect,
        mode: MayPeerMode,
        address: Option<&str>,
        answer: Option<&str>,
    ) -> &'static str {
        let heading = match mode {
            MayPeerMode::Message => "Message queued",
            MayPeerMode::Btw => "Private answer",
        };
        let mut lines = vec![Line::from(heading).bold()];
        if let Some(address) = address {
            lines.push(Line::from(format!("  {address}")).dim());
        }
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
        "Tab network   r refresh   Esc back"
    }

    /// The shared listing render — armed review, draft editor, empty
    /// state, or the scrollable rows; `rows` is `(line, enabled)` in
    /// cursor order, `unavailable` the machine names that did not
    /// answer — shown even when no peer did.
    fn draw_listing(
        &self,
        frame: &mut Frame,
        area: Rect,
        rows: impl IntoIterator<Item = (Line<'static>, bool)>,
        unavailable: &[String],
        empty: &'static str,
    ) -> &'static str {
        if let Some(arm) = &self.arm {
            let what = match arm.mode {
                MayPeerMode::Message => "Queue message for",
                MayPeerMode::Btw => "Private question for",
            };
            let mut lines = vec![
                Line::from(format!("{what} {}", arm.target.title()).bold()),
                Line::from(arm.target.address()).dim(),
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
        if let Some((target, mode, editor)) = &self.draft {
            let what = match mode {
                MayPeerMode::Message => "Queue message for",
                MayPeerMode::Btw => "Private question for",
            };
            let lines = vec![
                Line::from(format!("{what} {}", target.title()).bold()),
                Line::from(target.address()).dim(),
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
        let mut lines = rows
            .into_iter()
            .enumerate()
            .skip(self.cursor)
            .map(|(index, (mut line, enabled))| {
                line.spans
                    .insert(0, if index == self.cursor { "> " } else { "  " }.into());
                if enabled { line } else { line.dark_gray() }
            })
            .collect::<Vec<_>>();
        // No peer answered — the empty line still shows, beside every
        // machine name that did not.
        if lines.is_empty() {
            lines.push(Line::from(empty).dim());
        }
        for machine in unavailable {
            lines.push(Line::from(format!("  {machine}  unreachable")).dark_gray());
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        "Tab network   m message   b question   r refresh   Esc back"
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
            target: Target::Flyco(peer(SessionId::generate(), SessionState::Active, "t")),
            mode: MayPeerMode::Btw,
            text: "secret".to_owned(),
        };
        let debug = format!("{arm:?}");
        assert_eq!(debug, "PeerArm(private)");
        assert!(!debug.contains("secret"));
    }

    fn native_peer(session: &str, title: &str, suspended: bool) -> MayNativePeer {
        MayNativePeer {
            machine: "mac-mini".to_owned(),
            session: session.to_owned(),
            title: title.to_owned(),
            running: false,
            suspended,
        }
    }

    fn native_listing(peers: Vec<MayNativePeer>) -> View {
        View::NativePeers {
            directory: flyco_core::may::MayNativeDirectory {
                peers,
                unavailable: vec!["Tailscale".to_owned()],
            },
        }
    }

    /// `Tab` swaps networks only while nothing is being typed — a
    /// draft or an armed review keeps the key.
    #[test]
    fn peers_tab_swaps_networks_but_never_mid_edit() {
        let mut tool = Peers::new();
        let flyco = listing(vec![peer(
            SessionId::generate(),
            SessionState::Active,
            "build",
        )]);
        assert!(matches!(
            tool.key(press(KeyCode::Tab), &flyco),
            Outcome::Workspace(Request::NativePeers)
        ));
        let native = native_listing(vec![native_peer("s-1", "Build", false)]);
        assert!(matches!(
            tool.key(press(KeyCode::Tab), &native),
            Outcome::Workspace(Request::Peers)
        ));
        // `r` refreshes the listing on screen, not the other network.
        assert!(matches!(
            tool.key(press(KeyCode::Char('r')), &native),
            Outcome::Workspace(Request::NativePeers)
        ));
        // A draft swallows Tab — the key never switches mid-text.
        tool.key(press(KeyCode::Char('b')), &native);
        tool.paste("where?");
        assert!(matches!(
            tool.key(press(KeyCode::Tab), &native),
            Outcome::None
        ));
        assert!(tool.editing());
    }

    /// A native row drafts and arms like any peer — the submit names
    /// the reviewed row on the native wire request.
    #[test]
    fn native_peer_arm_submits_the_native_request() {
        let target = native_peer("s-1", "Build", false);
        let mut tool = Peers::new();
        let view = native_listing(vec![target.clone()]);
        tool.key(press(KeyCode::Char('b')), &view);
        tool.paste("where is the config?");
        tool.key(press(KeyCode::Enter), &view);
        let outcome = tool.key(press(KeyCode::Char('y')), &view);
        let Outcome::Workspace(Request::ContactNativePeer { peer, mode, text }) = outcome else {
            panic!("y submits the armed native contact");
        };
        assert!(*peer == target && mode == MayPeerMode::Btw);
        assert_eq!(text, "where is the config?");
    }

    /// A suspended row takes no channel; the unreachable machine names
    /// still list.
    #[test]
    fn native_suspended_rows_take_no_channel() {
        let mut tool = Peers::new();
        let view = native_listing(vec![native_peer("c-1", "Cold", true)]);
        for code in [KeyCode::Char('m'), KeyCode::Char('b')] {
            assert!(matches!(tool.key(press(code), &view), Outcome::None));
            assert!(!tool.editing());
        }
    }

    /// The empty native listing says so; the draw shows machine names
    /// and liveness, never a path or endpoint.
    #[test]
    fn native_listing_draws_names_and_liveness_only() {
        let view = native_listing(vec![native_peer("s-1", "Build", true)]);
        let tool = Peers::new();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        terminal
            .draw(|frame| {
                tool.draw(frame, frame.area(), &view);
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
        assert!(text.contains("mac-mini:s-1"), "{text}");
        assert!(text.contains("suspended"), "{text}");
        assert!(text.contains("Tailscale"), "{text}");

        let empty = native_listing(vec![]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        terminal
            .draw(|frame| {
                tool.draw(frame, frame.area(), &empty);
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
        assert!(text.contains("No May peers discovered"), "{text}");
        // The unreachable machine names still list on an empty network.
        assert!(text.contains("Tailscale"), "{text}");
        assert!(text.contains("unreachable"), "{text}");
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
