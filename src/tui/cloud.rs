//! Cloud-home and machine controls — `/cloud`.
//!
//! In the May lobby it picks the linked Codespaces account and machine
//! the next session starts on; attached to a May session it shows the
//! machine it is on with its start/stop/resize actions.
//!
//! Every write is an armed `y` that froze what it named — the account,
//! the machine view and the state it was armed under — so a switched
//! session, a dropped connection or a re-read that changed the
//! binding leaves the arm answering nothing. Replies carry the
//! generation they were asked under; one operation is in flight at a
//! time, `Esc` cancels it, and nothing here becomes chat or log.

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::{
    CloudProviderKind, MachineCatalog, MachineCatalogEntry, MachineChoice, MachineState,
    MachineView, ProviderAccountId, ProviderAccountView, SessionId,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize as _};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

/// The machine write an arm proposes — `Resize` carries the exact
/// catalog entry the review named.
#[derive(Debug, Clone)]
pub enum MachineAction {
    /// `POST …/machine/start` — a deallocated machine wakes.
    Start,
    /// `POST …/machine/stop` — a running machine deallocates.
    Stop,
    /// `POST …/machine/resize` — onto this catalog entry.
    Resize(Box<MachineCatalogEntry>),
}

/// One in-flight request — the kind decides what `Esc` cancels and
/// what lands when it answers.
#[derive(Debug)]
pub(crate) enum Pending {
    /// A read of the surface (lobby accounts, machine, scoped catalog).
    Read,
    /// A machine write and its follow-up read.
    Act,
    /// The link walk — direct link, OAuth check, or finish.
    Link,
    /// The account unlink.
    Unlink,
}

/// The armed `y` — froze what it names when it was raised.
enum Arm {
    /// Start, stop, or move the machine — against the view it was
    /// armed on.
    Machine {
        expected: Box<MachineView>,
        action: MachineAction,
    },
    /// Link the signed-in GitHub account for Codespaces.
    Link,
    /// Unlink the named account — running machines keep running.
    Unlink {
        account: ProviderAccountId,
        label: String,
    },
    /// The link needs GitHub's consent — the Flyco page's URL.
    Consent(String),
}

/// One selectable lobby row.
#[derive(Clone, Copy)]
enum Row {
    /// `accounts[i]` — a linked Codespaces account.
    Account(usize),
    /// Hand the choice back to flyco.
    Auto,
    /// `catalog.entries[i]` — a Codespaces machine type.
    Entry(usize),
}

/// The surface's own state, from the last fresh reply.
enum State {
    /// No answer yet — first read or refresh in flight.
    Loading,
    /// The read refused — `notice` says the fixed reason.
    Failed,
    /// The lobby's linked Codespaces accounts and offered types.
    Lobby {
        accounts: Vec<ProviderAccountView>,
        catalog: MachineCatalog,
    },
    /// The attached session's machine and the types it may become.
    Live {
        machine: MachineView,
        catalog: Vec<MachineCatalogEntry>,
    },
}

/// A reply to a read or write this overlay asked for. It is already
/// safe to show: fixed text only, no vendor reasons.
pub(crate) enum Reply {
    /// Lobby data: linked accounts and the curated Codespaces catalog.
    Lobby {
        accounts: Vec<ProviderAccountView>,
        catalog: MachineCatalog,
    },
    /// The live machine and the entries it may resize into.
    Machine {
        view: Box<MachineView>,
        catalog: Vec<MachineCatalogEntry>,
    },
    /// A start/stop/resize was accepted; the fresh machine with it.
    Acted(Box<MachineView>),
    /// The link landed — the lobby re-reads to see it.
    Linked,
    /// The link needs GitHub's consent — the Flyco page's URL.
    Consent(String),
    /// The named account was removed.
    Unlinked(ProviderAccountId),
    /// The ask refused; `Some(wait)` is the control plane's own
    /// Retry-After, when it named one.
    Failed {
        line: &'static str,
        wait: Option<core::time::Duration>,
    },
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reply(private)")
    }
}

/// What one key produced — the app performs the reads and writes.
#[derive(Debug)]
pub enum Outcome {
    /// Handled inside the overlay.
    None,
    /// Esc asked to leave.
    Close,
    /// Re-read the current surface (lobby or live).
    Refresh,
    /// The lobby picked a machine — `None` hands the choice to flyco.
    /// The account's label comes with the pick for the chip's line.
    Choose(Option<Box<MachineChoice>>, Option<String>),
    /// A machine write, frozen against the view it was armed under.
    Act {
        /// The machine view the arm froze — the write happens only
        /// while the re-read equals it.
        expected: Box<MachineView>,
        /// What `y` armed.
        action: MachineAction,
    },
    /// `POST /v1/providers/codespaces/link`.
    Link,
    /// `DELETE /v1/providers/{id}`.
    Unlink(ProviderAccountId),
}

/// The `/cloud` overlay — lobby picker or live machine panel.
pub struct Cloud {
    /// The attached session this surface is bound to — `None` is the
    /// lobby. A reply answering another session's read is dropped.
    session: Option<SessionId>,
    /// The generation the in-flight request carried — bumped by the
    /// caller before every spawn so a late reply lands nowhere.
    generation: u64,
    /// What the in-flight request is doing, plus its abort.
    pending: Option<(Pending, tokio::task::AbortHandle)>,
    /// Requests are refused until this instant — the control plane's
    /// own Retry-After. `None` until a wait was named.
    suppressed_until: Option<std::time::Instant>,
    state: State,
    cursor: usize,
    scroll: u16,
    arm: Option<Arm>,
    /// One fixed line worth keeping — never a vendor body.
    notice: Option<&'static str>,
}

impl Drop for Cloud {
    fn drop(&mut self) {
        self.abort_pending();
    }
}

impl std::fmt::Debug for Cloud {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cloud(private)")
    }
}

impl Cloud {
    /// A fresh surface for `session` (`None` is the lobby), answering
    /// `generation`.
    pub(crate) const fn new(session: Option<SessionId>, generation: u64) -> Self {
        Self {
            session,
            generation,
            pending: None,
            suppressed_until: None,
            state: State::Loading,
            cursor: 0,
            scroll: 0,
            arm: None,
            notice: None,
        }
    }

    /// The session this surface answers for.
    pub(crate) const fn session(&self) -> Option<SessionId> {
        self.session
    }

    /// The generation the live request carried.
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    /// The generation the next request should carry.
    pub(crate) const fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    /// A fresh ask answers the state — yesterday's notice is not it.
    pub(crate) const fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// Record the abort handle for the in-flight request.
    pub(crate) fn set_pending(&mut self, pending: Pending, abort: tokio::task::AbortHandle) {
        self.pending = Some((pending, abort));
    }

    /// Cancel the in-flight request — on `Esc`, on close, on a
    /// dropped connection. The reply still arrives but lands nowhere.
    pub(crate) fn abort_pending(&mut self) {
        if let Some((_, abort)) = self.pending.take() {
            abort.abort();
        }
    }

    /// The lobby's selectable rows — accounts, then `Auto`, then the
    /// offered types.
    fn lobby_rows(accounts: usize, catalog: &MachineCatalog) -> Vec<Row> {
        let mut rows: Vec<Row> = (0..accounts).map(Row::Account).collect();
        rows.push(Row::Auto);
        rows.extend((0..catalog.entries.len()).map(Row::Entry));
        rows
    }

    /// Apply a reply — the caller already bound it to this surface's
    /// session and generation.
    pub(crate) fn apply(&mut self, reply: Reply) {
        let was_read = matches!(
            self.pending.as_ref().map(|(kind, _)| kind),
            Some(Pending::Read)
        );
        self.pending = None;
        match reply {
            Reply::Lobby {
                mut accounts,
                mut catalog,
            } => {
                // Only the Codespaces surface: another provider's
                // account is not a machine this page can name, and
                // `d` must never reach it.
                accounts.retain(|account| account.kind == CloudProviderKind::Codespaces);
                catalog.entries.retain(|entry| {
                    entry.provider == CloudProviderKind::Codespaces
                        && accounts
                            .iter()
                            .any(|account| Some(account.id) == entry.account)
                });
                catalog
                    .pending_accounts
                    .retain(|pending| accounts.iter().any(|account| account.id == *pending));
                self.state = State::Lobby { accounts, catalog };
                self.cursor = 0;
                self.scroll = 0;
            }
            Reply::Machine { view, catalog } => {
                self.state = State::Live {
                    machine: *view,
                    catalog,
                };
                self.cursor = 0;
                self.scroll = 0;
            }
            Reply::Acted(view) => {
                if let State::Live { machine, .. } = &mut self.state {
                    *machine = *view;
                } else {
                    self.state = State::Live {
                        machine: *view,
                        catalog: Vec::new(),
                    };
                }
                self.arm = None;
            }
            Reply::Linked | Reply::Unlinked(_) => {
                self.arm = None;
            }
            Reply::Consent(url) => {
                self.arm = Some(Arm::Consent(url));
            }
            Reply::Failed { line, wait } => {
                self.notice = Some(line);
                if let Some(wait) = wait {
                    self.suppressed_until = Some(std::time::Instant::now() + wait);
                }
                if was_read {
                    self.state = State::Failed;
                }
            }
        }
    }

    /// Requests resume only after the server's named wait.
    fn requests_blocked(&self) -> bool {
        self.suppressed_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// `y` sends what the arm froze, only while the surface still
    /// shows what it was armed against.
    fn confirm(&mut self) -> Outcome {
        let Some(arm) = self.arm.take() else {
            return Outcome::None;
        };
        match arm {
            Arm::Machine { expected, action } => {
                let State::Live { machine, .. } = &self.state else {
                    return Outcome::None;
                };
                if machine.id != expected.id || machine.state != expected.state {
                    return Outcome::None;
                }
                Outcome::Act { expected, action }
            }
            Arm::Link => Outcome::Link,
            Arm::Unlink { account, .. } => Outcome::Unlink(account),
            Arm::Consent(_) => Outcome::None,
        }
    }

    /// The overlay's key table — `Esc` cancels anything in flight.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Outcome {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if self.pending.is_some() {
                // The abort travels with the handle — the queued reply
                // has nowhere to land once the surface is gone.
                self.abort_pending();
                return Outcome::Close;
            }
            if self.arm.is_some() {
                self.arm = None;
                return Outcome::None;
            }
            return Outcome::Close;
        }
        // One operation at a time: while a request is out, every other
        // key waits.
        if self.pending.is_some() {
            return Outcome::None;
        }
        if self.arm.is_some() {
            return self.armed_key(key);
        }
        if !key.modifiers.is_empty() {
            return Outcome::None;
        }
        match key.code {
            KeyCode::Char('r') => {
                if self.requests_blocked() {
                    return Outcome::None;
                }
                Outcome::Refresh
            }
            KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                self.scroll = 0;
                Outcome::None
            }
            KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(self.row_count().saturating_sub(1));
                self.scroll = 0;
                Outcome::None
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(8);
                Outcome::None
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(8);
                Outcome::None
            }
            KeyCode::Char('s') => {
                self.arm_action(MachineAction::Start);
                Outcome::None
            }
            KeyCode::Char('x') => {
                self.arm_action(MachineAction::Stop);
                Outcome::None
            }
            KeyCode::Char('l') => {
                if matches!(self.state, State::Lobby { .. }) && !self.requests_blocked() {
                    self.arm = Some(Arm::Link);
                    self.scroll = 0;
                }
                Outcome::None
            }
            KeyCode::Char('d') => {
                if let State::Lobby { accounts, catalog } = &self.state
                    && let Some(&Row::Account(index)) =
                        Self::lobby_rows(accounts.len(), catalog).get(self.cursor)
                {
                    let account = &accounts[index];
                    self.arm = Some(Arm::Unlink {
                        account: account.id,
                        label: account.label.clone(),
                    });
                    self.scroll = 0;
                }
                Outcome::None
            }
            KeyCode::Enter => self.pick(),
            _ => Outcome::None,
        }
    }

    /// Keys while an arm is held — `y` commits, `Esc`/`n` backs out.
    fn armed_key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(8),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
            KeyCode::Char('n') if key.modifiers.is_empty() => {
                self.arm = None;
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                // Only the consent page takes Enter — it asks for a
                // fresh read, since the user's answer lives upstream.
                if matches!(self.arm, Some(Arm::Consent(_))) && !self.requests_blocked() {
                    self.arm = None;
                    return Outcome::Refresh;
                }
            }
            KeyCode::Char('y') if key.modifiers.is_empty() => {
                if self.requests_blocked() || matches!(self.arm, Some(Arm::Consent(_))) {
                    return Outcome::None;
                }
                return self.confirm();
            }
            _ => {}
        }
        Outcome::None
    }

    /// How many rows the cursor walks.
    fn row_count(&self) -> usize {
        match &self.state {
            State::Loading | State::Failed => 0,
            State::Lobby { accounts, catalog } => Self::lobby_rows(accounts.len(), catalog).len(),
            State::Live { machine, catalog } => resize_targets(machine, catalog).count(),
        }
    }

    /// Arm a start/stop — only while the machine's state takes it.
    fn arm_action(&mut self, action: MachineAction) {
        let State::Live { machine, .. } = &self.state else {
            return;
        };
        let permitted = matches!(
            (&action, machine.state),
            (MachineAction::Start, MachineState::Deallocated)
                | (MachineAction::Stop, MachineState::Running)
        );
        if !permitted {
            self.notice = Some("the machine is not in a state that takes that");
            return;
        }
        self.arm = Some(Arm::Machine {
            expected: Box::new(machine.clone()),
            action,
        });
        self.scroll = 0;
    }

    /// `Enter` on the lobby row — the pick that goes to the caller.
    fn pick(&mut self) -> Outcome {
        let State::Lobby { accounts, catalog } = &self.state else {
            return self.arm_resize();
        };
        let rows = Self::lobby_rows(accounts.len(), catalog);
        match rows.get(self.cursor) {
            Some(Row::Auto) => Outcome::Choose(None, None),
            Some(&Row::Entry(index)) => {
                let entry = &catalog.entries[index];
                let Some(account) = entry.account else {
                    return Outcome::None;
                };
                let label = accounts
                    .iter()
                    .find(|linked| linked.id == account)
                    .map(|linked| linked.label.clone());
                Outcome::Choose(
                    Some(Box::new(MachineChoice {
                        provider_account: account,
                        machine_type: entry.machine_type.clone(),
                        runtime: entry.runtime,
                        region: entry.region.clone(),
                        spot: entry.pricing.offers_spot(),
                        disk_gib: flyco_core::DEFAULT_DISK_GIB,
                    })),
                    label,
                )
            }
            _ => Outcome::None,
        }
    }

    /// `Enter` on a live row — the resize arm, only while the machine
    /// can move and the row names a real other type.
    fn arm_resize(&mut self) -> Outcome {
        let State::Live { machine, catalog } = &self.state else {
            return Outcome::None;
        };
        if !matches!(
            machine.state,
            MachineState::Running | MachineState::Deallocated
        ) {
            self.notice = Some("the machine is moving — wait for its state");
            return Outcome::None;
        }
        let Some(entry) = resize_targets(machine, catalog).nth(self.cursor) else {
            return Outcome::None;
        };
        self.arm = Some(Arm::Machine {
            expected: Box::new(machine.clone()),
            action: MachineAction::Resize(Box::new(entry.clone())),
        });
        self.scroll = 0;
        Outcome::None
    }

    /// The title's hint line — only the keys the surface answers now.
    fn hint(&self) -> String {
        if self.pending.is_some() {
            return " Esc cancels ".to_owned();
        }
        if matches!(self.arm, Some(Arm::Consent(_))) {
            return " Enter refresh   Esc cancel ".to_owned();
        }
        if self.arm.is_some() {
            return " y confirm   Esc cancel ".to_owned();
        }
        match &self.state {
            State::Loading | State::Failed => " Esc close ".to_owned(),
            State::Lobby { .. } => {
                " ↑/↓ pick   Enter select   l link   d unlink   r refresh   Esc close ".to_owned()
            }
            State::Live { machine, catalog } => {
                // Only the keys this machine's state actually takes.
                let mut hint = String::new();
                if machine.state == MachineState::Deallocated {
                    hint.push_str(" s start   ");
                }
                if machine.state == MachineState::Running {
                    hint.push_str(" x stop   ");
                }
                if matches!(
                    machine.state,
                    MachineState::Running | MachineState::Deallocated
                ) && catalog
                    .iter()
                    .any(|entry| entry.machine_type != machine.spec.machine_type)
                {
                    hint.push_str(" Enter resize   ");
                }
                format!("{hint} r refresh   Esc close ")
            }
        }
    }

    /// Render the surface into `area`.
    fn draw(&self, frame: &mut Frame, area: Rect) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        if let Some(notice) = self.notice {
            lines.push(Line::from(notice.to_owned()).dim());
        }
        if let Some(remaining) = self
            .suppressed_until
            .and_then(|until| until.checked_duration_since(std::time::Instant::now()))
        {
            lines.push(Line::from(format!(
                "Retry in {}s",
                remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
            )));
        }
        match &self.arm {
            Some(arm) => {
                // Under a review the listing is replaced by the frozen
                // proposal — nothing underneath may look live.
                Self::arm_lines(&mut lines, arm);
            }
            None => match &self.state {
                State::Loading => lines.push(Line::from("reading…").dim()),
                State::Failed => {
                    lines.push(Line::from("the read refused — r asks again").dim());
                }
                State::Lobby { accounts, catalog } => {
                    Self::lobby_lines(&mut lines, accounts, catalog, self.cursor);
                }
                State::Live { machine, catalog } => {
                    Self::live_lines(&mut lines, machine, catalog, self.cursor);
                }
            },
        }
        let lines: Vec<Line<'static>> = lines.into_iter().skip(usize::from(self.scroll)).collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
    }

    /// The lobby's rows — linked accounts, then the choice itself.
    fn lobby_lines(
        lines: &mut Vec<Line<'static>>,
        accounts: &[ProviderAccountView],
        catalog: &MachineCatalog,
        cursor: usize,
    ) {
        if accounts.is_empty() {
            lines.push(Line::from("No linked GitHub Codespaces accounts — l links one.").dim());
        }
        let rows = Self::lobby_rows(accounts.len(), catalog);
        for (index, row) in rows.iter().enumerate().skip(cursor) {
            let mark = if index == cursor { ">" } else { " " };
            match row {
                Row::Account(i) => {
                    let account = &accounts[*i];
                    lines.push(Line::from(format!("{mark} {} — linked", account.label)));
                    lines.push(Line::from("    GitHub Codespaces").dim());
                }
                Row::Auto => {
                    lines.push(Line::from(format!("{mark} Auto — flyco picks the machine")));
                }
                Row::Entry(i) => {
                    let entry = &catalog.entries[*i];
                    let account = accounts
                        .iter()
                        .find(|linked| Some(linked.id) == entry.account)
                        .map_or_else(
                            || {
                                entry
                                    .account
                                    .map_or_else(|| "unlinked".to_owned(), |id| id.to_string())
                            },
                            |linked| linked.label.clone(),
                        );
                    lines.push(Line::from(format!(
                        "{mark} {} — {}",
                        entry.machine_type, entry.region
                    )));
                    let capacity = entry
                        .capacity
                        .as_ref()
                        .map_or_else(String::new, |capacity| {
                            format!(
                                "{} vCPU / {} GiB   ",
                                capacity.vcpus,
                                capacity.memory_mib / 1024
                            )
                        });
                    lines.push(
                        Line::from(format!(
                            "    {account}   {capacity}{}",
                            crate::discover::pricing(entry)
                        ))
                        .dim(),
                    );
                }
            }
        }
        if catalog.entries.is_empty() {
            lines.push(Line::from("No Codespaces machine types offered.").dim());
        }
        if !catalog.pending_accounts.is_empty() {
            lines.push(
                Line::from(format!(
                    "{} account(s) still being read — r asks again",
                    catalog.pending_accounts.len()
                ))
                .dim(),
            );
        }
    }

    /// The live machine's facts and the types it may become.
    fn live_lines(
        lines: &mut Vec<Line<'static>>,
        machine: &MachineView,
        catalog: &[MachineCatalogEntry],
        cursor: usize,
    ) {
        lines.push(Line::from(format!(
            "{} — {:?}",
            machine.spec.machine_type, machine.spec.provider
        )));
        lines.push(Line::from(format!("  account {}", machine.provider_account)).dim());
        lines.push(Line::from(format!("  region {}", machine.region)).dim());
        lines.push(Line::from(format!("  state {:?}", machine.state)).dim());
        lines.push(
            Line::from(if machine.spot {
                "  spot".to_owned()
            } else {
                "  on-demand".to_owned()
            })
            .dim(),
        );
        if let Some(hourly) = machine.hourly {
            lines.push(Line::from(format!("  {hourly}/hr")).dim());
        }
        let movable = matches!(
            machine.state,
            MachineState::Running | MachineState::Deallocated
        );
        let targets: Vec<_> = resize_targets(machine, catalog).enumerate().collect();
        if targets.is_empty() || !movable {
            if catalog.is_empty() {
                lines.push(Line::from("No other size offered.").dim());
            }
            return;
        }
        lines.push(Line::from("Resize to:"));
        for (index, entry) in targets.iter().skip(cursor) {
            let mark = if *index == cursor { ">" } else { " " };
            lines.push(Line::from(format!(
                "{mark} {} — {}",
                entry.machine_type,
                crate::discover::pricing(entry)
            )));
        }
    }

    /// What the armed `y` would do — stated before it is asked for.
    fn arm_lines(lines: &mut Vec<Line<'static>>, arm: &Arm) {
        match arm {
            Arm::Machine { expected, action } => {
                lines.push(Line::from(format!(
                    "machine {} — {:?} in {} ({:?})",
                    expected.spec.machine_type,
                    expected.spec.provider,
                    expected.region,
                    expected.state,
                )));
                lines.push(Line::from(format!("  on account {}", expected.provider_account)).dim());
                match action {
                    MachineAction::Start => {
                        lines.push(Line::from("Start it? y starts, Esc cancels"));
                    }
                    MachineAction::Stop => {
                        lines.push(Line::from("Stop it? y stops, Esc cancels"));
                    }
                    MachineAction::Resize(entry) => {
                        lines.push(Line::from(format!("Resize to {}?", entry.machine_type)));
                        // A container's disk is ephemeral — claiming it
                        // is kept would lie.
                        match expected.spec.runtime {
                            flyco_core::Runtime::Vm => {
                                lines.push(Line::from("  restarts the machine; the disk is kept"));
                            }
                            flyco_core::Runtime::Container => {
                                lines.push(Line::from("  restarts the machine"));
                            }
                        }
                        if let Some(capacity) = &entry.capacity {
                            lines.push(
                                Line::from(format!(
                                    "  {} vCPU / {} GiB",
                                    capacity.vcpus,
                                    capacity.memory_mib / 1024
                                ))
                                .dim(),
                            );
                        }
                        lines.push(
                            Line::from(format!("  {}", crate::discover::pricing(entry))).dim(),
                        );
                        if let Some(minimum) = entry.billing_minimum() {
                            lines.push(Line::from(format!(
                                "  bills at least {}h ({}) once moved",
                                minimum.hours, minimum.charge
                            )));
                        }
                        lines.push(Line::from("y resizes, Esc cancels"));
                    }
                }
            }
            Arm::Link => {
                lines.push(Line::from(
                    "Link GitHub Codespaces? A private flyco-sessions repository is created.",
                ));
                lines.push(Line::from("y links, Esc cancels"));
            }
            Arm::Unlink { label, .. } => {
                lines.push(Line::from(format!(
                    "Unlink {label}? y unlinks, Esc cancels"
                )));
            }
            Arm::Consent(url) => {
                lines.push(Line::from("Link GitHub Codespaces in Flyco"));
                lines.push(Line::from(format!("  {url}")).dim());
                lines.push(Line::from("  Enter refreshes once you're signed in"));
            }
        }
    }
}

/// The RFC 9457 problem `type` a refused request carried — the final
/// path segment, parsed out of the document, never grepped.
#[must_use]
pub(crate) fn problem_type(error: &crate::Failure) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(&error.text)
        .ok()?
        .get("type")
        .and_then(|kind| kind.as_str())
        .map(|kind| kind.rsplit('/').next().unwrap_or(kind).to_owned())
}

/// Whether the refusal is GitHub's missing `codespace` scope — the
/// answer that asks for the consent page instead of a direct link.
pub(crate) fn is_scope_missing(error: &crate::Failure) -> bool {
    problem_type(error).as_deref() == Some("github-scope-missing")
}

/// The fixed line a refused ask shows — budgets get their own.
pub(crate) const BUDGET_DEAD: &str = "the request budget is exhausted — it resets at midnight";

/// Turn a transport refusal into the overlay's fixed lines — parsed,
/// never the vendor's sentence.
pub(crate) const fn failure_reply(error: &crate::Failure) -> Reply {
    if error.is_budget_exhausted() {
        return Reply::Failed {
            line: BUDGET_DEAD,
            wait: error.retry_after,
        };
    }
    if error.retry_after.is_some() {
        return Reply::Failed {
            line: "the control plane asked us to wait",
            wait: error.retry_after,
        };
    }
    Reply::Failed {
        line: "the request refused — r asks again",
        wait: None,
    }
}

/// The entries a live machine may resize into: same provider, account,
/// region and runtime — and, when the current type's architecture is
/// known from the catalog, only entries on that architecture.
pub(crate) fn resize_entries(
    catalog: &[MachineCatalogEntry],
    machine: &MachineView,
) -> Vec<MachineCatalogEntry> {
    let scoped: Vec<MachineCatalogEntry> = catalog
        .iter()
        .filter(|entry| {
            entry.provider == machine.spec.provider
                && entry.account == Some(machine.provider_account)
                && entry.region == machine.region
                && entry.runtime == machine.spec.runtime
        })
        .cloned()
        .collect();
    let architecture = scoped
        .iter()
        .find(|entry| entry.machine_type == machine.spec.machine_type)
        .and_then(|entry| entry.lineage.as_ref().map(|lineage| lineage.architecture));
    match architecture {
        None => scoped,
        Some(architecture) => scoped
            .into_iter()
            .filter(|entry| {
                entry
                    .lineage
                    .as_ref()
                    .is_some_and(|lineage| lineage.architecture == architecture)
            })
            .collect(),
    }
}

/// The resize list the user sees — every entry the current type may
/// move to, never the type it is on.
fn resize_targets<'a>(
    machine: &'a MachineView,
    catalog: &'a [MachineCatalogEntry],
) -> impl Iterator<Item = &'a MachineCatalogEntry> {
    catalog
        .iter()
        .filter(move |entry| entry.machine_type != machine.spec.machine_type)
}

/// Build the scoped-catalog query path for a live machine.
pub(crate) fn catalog_query(machine: &MachineView) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("provider", provider_token(machine.spec.provider))
        .append_pair("account", &machine.provider_account.to_string())
        .append_pair("region", &machine.region)
        .append_pair("runtime", runtime_token(machine.spec.runtime));
    format!("/v1/machines/catalog?{}", query.finish())
}

/// The wire token of a provider kind for a `?provider=` query.
const fn provider_token(provider: CloudProviderKind) -> &'static str {
    match provider {
        CloudProviderKind::Codespaces => "codespaces",
        CloudProviderKind::Azure => "azure",
        CloudProviderKind::Aws => "aws",
        CloudProviderKind::Gcp => "gcp",
        CloudProviderKind::Host => "host",
    }
}

/// The wire token of a runtime for a `?runtime=` query.
const fn runtime_token(runtime: flyco_core::Runtime) -> &'static str {
    match runtime {
        flyco_core::Runtime::Vm => "vm",
        flyco_core::Runtime::Container => "container",
    }
}

/// Renders the overlay centered — lobby list or live machine panel.
pub(crate) fn draw(frame: &mut Frame, root: Rect, overlay: &Cloud) {
    let area = crate::tui::render::centered_rect(72, 70, root);
    let title = if overlay.session.is_some() {
        " Cloud — this session's machine "
    } else {
        " Cloud — linked accounts & machines "
    };
    let block = Block::default()
        .title(title)
        .title_bottom(
            Line::from(Span::styled(
                overlay.hint(),
                Style::default().fg(Color::DarkGray),
            ))
            .right_aligned(),
        )
        .borders(Borders::ALL);
    frame.render_widget(Clear, area);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    overlay.draw(frame, inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use flyco_core::{
        CpuArchitecture, MachineId, MachinePricing, MachineSpec, OsFamily, Runtime, StoragePricing,
        Usd,
    };

    fn machine(state: MachineState, machine_type: &str) -> MachineView {
        MachineView {
            id: MachineId::generate(),
            session: SessionId::generate(),
            spec: MachineSpec {
                provider: CloudProviderKind::Codespaces,
                machine_type: machine_type.to_owned(),
                runtime: Runtime::Vm,
                region: "WestEurope".to_owned(),
                spot: false,
                disk_gib: 64,
            },
            state,
            spot: false,
            hourly: Some(Usd::from_micros(180_000)),
            storage_hourly: Some(Usd::from_micros(7_040)),
            region: "WestEurope".to_owned(),
            created_at_unix: 0,
            provider_account: ProviderAccountId::generate(),
        }
    }

    fn entry(machine_type: &str, account: ProviderAccountId) -> MachineCatalogEntry {
        MachineCatalogEntry {
            provider: CloudProviderKind::Codespaces,
            account: Some(account),
            region: "WestEurope".to_owned(),
            location: None,
            machine_type: machine_type.to_owned(),
            runtime: Runtime::Vm,
            free_grant: None,
            os: OsFamily::Linux,
            capacity: Some(flyco_core::MachineCapacity {
                vcpus: 4,
                memory_mib: 16_384,
            }),
            lineage: Some(flyco_core::MachineLineage {
                architecture: CpuArchitecture::X8664,
                family: "codespaces".to_owned(),
                generation: None,
            }),
            pricing: MachinePricing::Metered {
                on_demand_hourly: Usd::from_micros(180_000),
                spot_hourly: None,
                minimum: None,
                storage: StoragePricing::PerGibHourly {
                    rate: Usd::from_micros(100),
                },
            },
        }
    }

    #[tokio::test]
    async fn cloud_esc_cancels_the_pending_read() {
        let mut cloud = Cloud::new(None, 1);
        let handle = tokio::spawn(async {
            tokio::time::sleep(core::time::Duration::from_secs(60)).await;
        });
        cloud.set_pending(Pending::Read, handle.abort_handle());
        let outcome = cloud.key(KeyEvent::new(
            KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        // Esc while pending is an abort and a close — the queued reply
        // has nowhere to land once the surface is gone.
        assert!(matches!(outcome, Outcome::Close));
        assert!(handle.await.is_err(), "the read was aborted");
    }

    #[tokio::test]
    async fn cloud_keys_wait_while_a_request_is_out() {
        let mut cloud = Cloud::new(None, 1);
        let handle = tokio::spawn(async {
            tokio::time::sleep(core::time::Duration::from_secs(60)).await;
        });
        cloud.set_pending(Pending::Read, handle.abort_handle());
        for code in [
            KeyCode::Char('r'),
            KeyCode::Char('d'),
            KeyCode::Char('l'),
            KeyCode::Enter,
            KeyCode::Down,
        ] {
            let outcome = cloud.key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE));
            assert!(
                matches!(outcome, Outcome::None),
                "{code:?} answered while pending"
            );
        }
        handle.abort();
    }

    #[tokio::test]
    async fn cloud_the_arm_refuses_a_machine_that_moved() {
        let mut cloud = Cloud::new(Some(SessionId::generate()), 1);
        let running = machine(MachineState::Running, "standardLinux32gb");
        cloud.apply(Reply::Machine {
            view: Box::new(running.clone()),
            catalog: vec![],
        });
        cloud.key(KeyEvent::new(
            KeyCode::Char('x'),
            crossterm::event::KeyModifiers::NONE,
        ));
        // The machine moved since the arm — the frozen view refuses.
        let moved = MachineView {
            state: MachineState::Deallocated,
            ..running
        };
        cloud.apply(Reply::Acted(Box::new(moved)));
        assert!(matches!(cloud.confirm(), Outcome::None));
    }

    #[test]
    fn cloud_only_a_codespaces_account_can_be_unlinked() {
        let mut cloud = Cloud::new(None, 1);
        let aws = ProviderAccountView {
            id: ProviderAccountId::generate(),
            kind: CloudProviderKind::Aws,
            label: "aws-prod".to_owned(),
            linked_at_unix: 1,
            host_id: None,
            monthly_limit: None,
            monthly_spent: Usd::ZERO,
        };
        let github = ProviderAccountView {
            id: ProviderAccountId::generate(),
            kind: CloudProviderKind::Codespaces,
            label: "github-octocat".to_owned(),
            linked_at_unix: 1,
            host_id: None,
            monthly_limit: None,
            monthly_spent: Usd::ZERO,
        };
        let github_id = github.id;
        cloud.apply(Reply::Lobby {
            // AWS first — the Codespaces account is still the only
            // unlinkable row.
            accounts: vec![aws, github],
            catalog: MachineCatalog {
                entries: vec![],
                pending_accounts: vec![],
            },
        });
        cloud.key(KeyEvent::new(
            KeyCode::Char('d'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(
            matches!(cloud.confirm(), Outcome::Unlink(id) if id == github_id),
            "only the GitHub row may unlink — never the AWS one"
        );
    }

    #[test]
    fn cloud_a_resize_arm_carries_the_entry_it_named() {
        let account = ProviderAccountId::generate();
        let mut cloud = Cloud::new(Some(SessionId::generate()), 1);
        let mut running = machine(MachineState::Running, "standardLinux32gb");
        running.provider_account = account;
        let bigger = entry("standardLinux64gb", account);
        cloud.apply(Reply::Machine {
            view: Box::new(running),
            catalog: vec![entry("standardLinux32gb", account), bigger.clone()],
        });
        // The first resize row IS the first target — the current type
        // is never a row. Enter arms it; Enter again does nothing; only
        // `y` commits.
        cloud.key(KeyEvent::new(
            KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        let again = cloud.key(KeyEvent::new(
            KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(matches!(again, Outcome::None), "Enter never confirms");
        match cloud.confirm() {
            Outcome::Act {
                action: MachineAction::Resize(offered),
                ..
            } => assert_eq!(offered.machine_type, bigger.machine_type),
            _ => panic!("a resize arm carries the catalog entry it named"),
        }
    }

    #[test]
    fn cloud_a_named_wait_suppresses_further_requests() {
        let mut cloud = Cloud::new(None, 1);
        cloud.apply(Reply::Failed {
            line: "the control plane asked us to wait",
            wait: Some(core::time::Duration::from_secs(60)),
        });
        let outcome = cloud.key(KeyEvent::new(
            KeyCode::Char('r'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(
            matches!(outcome, Outcome::None),
            "r inside the wait did nothing"
        );
    }
}
