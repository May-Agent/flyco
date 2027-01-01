//! Async state machine and event loop for the interactive `flyco` TUI.
//!
//! Multiplexes terminal events (`crossterm::event::EventStream`), at most one
//! live control-plane SSE stream ([`Follow`]), and background async REST /
//! local-session tasks without ever polling on a timer.

use std::io::stdout;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use flyco_core::may::{
    MayAction, MayExecution, MayPlan, MayReply, MayTruman, MayWorkSection, MayWorkspaceRequest,
};
use flyco_core::wire::{ApprovalDecision, ClientEvent};
use flyco_core::{
    ApprovalId, ApprovalView, CreateSession, DecideApproval, HarnessAccountView, HarnessKind,
    MachineCatalog, MachineCatalogEntry, MachineChoice, MachineDefault, MachineView,
    ModelAccountView, ModelChoice, ModelOption, ProviderAccountId, ProviderAccountView,
    RepoSelection, RepoSummary, RunShell, SendMessage, SessionDetail, SessionId, SessionState,
    SessionSummary, UpdateSession, Usd,
};
use futures_util::StreamExt as _;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::{mpsc, oneshot};

use crate::cli::SessionSpec;
use crate::client::Api;
use crate::follow::{Follow, Item};
use crate::local_sessions::{self, LocalSession, harness_label};
use crate::tui::cloud::{self, Cloud};
use crate::tui::commands::{CommandSpec, SlashCommand, contains_secret_command, parse_slash};
use crate::tui::input::Composer;
use crate::tui::link::{self, LinkCapture, LinkTarget, SignIn};
use crate::tui::may::{MayOverlay, MayOverlayState};
use crate::tui::may_profiles::{MayProfilesOverlay, ProfilesOutcome};
use crate::tui::may_questions::{MayQuestionsOverlay, QuestionsOutcome};
use crate::tui::may_turns::{MayTurnsOverlay, TurnView, TurnsOutcome};
use crate::tui::may_work::{MayWorkOverlay, WorkKeyOutcome, WorkView};
use crate::tui::mcp_registry::RegistryReply;
use crate::tui::picker::{Picker, PickerEntry};
use crate::tui::render;
use crate::tui::transcript::{
    Entry, PendingApproval, SessionTranscript, format_approval, format_model_choice,
};
use crate::{Exit, Failure, Outcome};

/// Optional picker to open immediately upon entering the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPicker {
    /// Open the active cloud sessions picker (`/sessions`).
    Sessions,
    /// Open the inactive cloud sessions picker (`/resume`).
    Resume,
}

/// Entry options for [`run`].
#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Pre-selected harness for lobby mode.
    pub initial_harness: Option<HarnessKind>,
    /// Pre-attached session (e.g. `flyco resume <id>`, `flyco handoff`, or `--prompt`).
    pub initial_session: Option<SessionDetail>,
    /// Whether to run bounded history catch-up when attaching to [`Self::initial_session`].
    pub initial_resume_history: bool,
    /// Optional modal picker opened immediately after startup.
    pub open_picker: Option<StartPicker>,
    /// CLI flags forwarded into lobby defaults.
    pub spec: SessionSpec,
}

/// Lobby configuration for the next cloud session to be created.
#[derive(Debug, Clone)]
pub struct LobbyConfig {
    /// Selected harness.
    pub harness: HarnessKind,
    /// Selected model (None = harness default).
    pub model: Option<ModelChoice>,
    /// Target `owner/repo`.
    pub repo: Option<String>,
    /// Optional explicit branch (`None` = repo default).
    pub branch: Option<String>,
    /// Explicit machine choice (`None` = control-plane automatic choice).
    pub machine: Option<MachineChoice>,
    /// Human display label for [`Self::machine`].
    pub machine_label: Option<String>,
    /// Whether spot capacity is preferred when auto-selecting.
    pub spot: bool,
    /// Spend limit in USD.
    pub budget: Usd,
    /// Extra environment variables (`KEY=VALUE`) applied on create.
    pub env: Vec<String>,
    /// Optional permission mode override.
    pub permission_mode: Option<flyco_core::PermissionMode>,
    /// The linked model account the session's inference bills to —
    /// required when `harness` is `pi` or `may`.
    pub model_account_id: Option<flyco_core::ModelAccountId>,
}

/// Active modal overlay, if any.
#[derive(Debug)]
pub enum Overlay {
    /// Commands and keybindings sheet (`/help`).
    Help,
    /// Active cloud sessions picker (`/sessions`).
    Sessions(Picker<SessionSummary>),
    /// Inactive cloud sessions picker (`/resume`).
    Resume(Picker<SessionSummary>),
    /// Model selector for the active harness (`/model`).
    Models(Picker<ModelSelection>),
    /// Harness selector (`/provider`).
    Providers(Picker<HarnessKind>),
    /// Local harness transcript picker (`/resume-{codex,claude,agy,devin}`).
    LocalSessions(Picker<LocalSession>),
    /// Repository selector (`/repo`).
    Repos(Picker<RepoSummary>),
    /// Machine selector (`/machine`).
    Machines(Picker<MachineCatalogEntry>),
    /// Account link target selector (`/link`).
    LinkAccounts(Picker<LinkTarget>),
    /// A May side action's private result (`/btw`, `/progress`, `/recap`,
    /// `/usage`, `/compact`, `/context dump`).
    May(Box<MayOverlay>),
    /// A bound May mode picker — plan, Fusion model, Truman model or
    /// effort — keyboard-navigable like every other selector.
    MayPicker(Picker<MayModePick>, SessionId),
    /// A May action that must be confirmed — `yolo` grants unattended
    /// approvals, `/memory off` is one-way.
    MayConfirm(MayConfirm),
    /// A May work view — `/jobs`, `/tasks`, `/repos`, `/swarm`.
    MayWork(Box<MayWorkOverlay>),
    /// The questions form — May's outstanding question sets.
    MayQuestions(Box<MayQuestionsOverlay>),
    /// The profiles surface — `/profile`.
    MayProfiles(Box<MayProfilesOverlay>),
    /// The turns surface — May's queue and history.
    MayTurns(Box<MayTurnsOverlay>),
    /// A pending May approval's detail view — bound to its approval id
    /// so a replacement front never receives its decision keys.
    MayApproval(ApprovalId, Box<MayOverlay>),
    /// The `/cloud` surface — linked compute accounts in the lobby,
    /// the session's machine when attached.
    Cloud(Box<crate::tui::cloud::Cloud>),
    /// The `/screen` surface — the session's remote desktop and the
    /// terminal's hands on it, bound to the session it opened on.
    Screen(Box<crate::tui::screen::Screen>),
    /// The `/browser` surface — the May session's private browser and
    /// the terminal's hands on it, bound to the session it opened on.
    Browser(Box<crate::tui::browser::Browser>),
}

/// The pick a [`Overlay::MayPicker`] entry stands for — translated to its
/// `MayAction` on Enter.
#[derive(Debug, Clone)]
pub enum MayModePick {
    /// A plan-mode state.
    Plan(MayPlan),
    /// An execution mode — `Fusion` carries the sidekick's `flyco::<id>`.
    Execution(MayExecution),
    /// The session model's effort — applied through the session PATCH,
    /// same route as `/model`.
    Effort(String),
    /// The Truman simulator's model, `flyco::<id>` qualified.
    TrumanModel(String),
    /// The Truman simulator's effort.
    /// `None` is the picker's Default entry — an explicit clear.
    TrumanEffort(Option<String>),
}

/// A pending May action awaiting confirmation: its title and the action
/// `Enter` fires.
#[derive(Debug)]
pub struct MayConfirm {
    /// The action's name, in the frame.
    pub title: &'static str,
    /// What confirming does, as the modal states it.
    pub prompt: &'static str,
    /// The action confirming runs.
    pub action: MayAction,
    /// The session the confirmation was opened under — a session that
    /// moved on makes the confirmation stale.
    pub session: SessionId,
}

/// Value returned by the model picker.
#[derive(Debug, Clone)]
pub struct ModelSelection {
    /// Model identifier.
    pub model: String,
    /// Optional default effort level.
    pub effort: Option<String>,
    /// The model account backing this pick — `None` for the harness's own
    /// credential. A session's inference bills here when set.
    pub account: Option<flyco_core::ModelAccountId>,
}

/// Complete mutable UI state rendered every frame.
#[derive(Debug)]
pub struct AppState {
    /// Active attached session, or `None` when in lobby mode.
    pub session: Option<SessionTranscript>,
    /// Launch defaults for the lobby.
    pub lobby: LobbyConfig,
    /// Cached linked harness accounts from `GET /v1/harness-accounts`.
    pub harness_accounts: Vec<HarnessAccountView>,
    /// Cached linked model accounts from `GET /v1/model-accounts`.
    pub model_accounts: Vec<ModelAccountView>,
    /// Account sign-in is never part of the conversation.
    pub(super) sign_in: Option<SignIn>,
    /// Current user R2 storage usage and effective quota.
    pub storage_usage: Option<flyco_core::StorageUsageView>,
    /// Composer text editor.
    pub composer: Composer,
    /// Selected row index inside the live `/` command palette.
    pub palette_selected: usize,
    /// Active modal overlay.
    pub overlay: Option<Overlay>,
    /// Whether timeline view follows the latest line.
    pub follow_tail: bool,
    /// Lines scrolled upward from bottom when `follow_tail` is false.
    pub scroll_from_bottom: usize,
    /// Inline notices/errors shown in lobby mode.
    pub lobby_log: Vec<Entry>,
    /// Account labels from the last machine-catalog load — the
    /// `/machine` picker's chosen label names the account too.
    picker_account_labels: std::collections::HashMap<ProviderAccountId, String>,
    /// The account the unlinked machine pick rode — `Some` while a
    /// launch is refused until the user picks again or hands the
    /// choice back with Auto.
    pub unlinked_machine_account: Option<ProviderAccountId>,
    /// Non-empty while a background REST or upload operation is in flight.
    pub busy_label: Option<String>,
    /// The approval the composer's fresh input may decide — bound on
    /// the first character typed into an empty line while it is front.
    /// Only `(session, approval)` matching live state may actually
    /// decide; anything else discards, never spawns.
    approval_draft: Option<(SessionId, ApprovalId)>,
    /// Which May overlay open this is — bumps on every open so a late
    /// reply can be told stale.
    pub may_generation: u64,
    /// Which retained-timeline read is current — separate from the
    /// overlay's generation so an unrelated action never cancels it.
    may_timeline_generation: u64,
    /// Whether the retained read is in flight — spins the footer.
    may_timeline_loading: bool,
    /// The in-flight read's handle — aborted when a newer marker or a
    /// session switch supersedes it.
    may_timeline_abort: Option<tokio::task::AbortHandle>,
    /// The earliest a retained read may fire again — the `Retry-After`
    /// a failed one named. Shared with the History panel's reads:
    /// they hit the same action route.
    may_timeline_retry_after: Option<std::time::Instant>,
    /// The control plane's named wait for cloud requests — honored by
    /// `/cloud` and `/machine` alike, even across a reopen.
    cloud_cooldown_until: Option<std::time::Instant>,
    /// The generation of a USER-TRIGGERED latest History read
    /// (panel open on History, or Ctrl-R there) — only its reply may
    /// seed a pending splice; older pages, auto-refreshes and stale
    /// generations never do.
    may_timeline_retry_generation: Option<u64>,
    /// Spinner animation frame index.
    pub spinner_tick: usize,
    /// Set to exit the main loop cleanly.
    pub should_quit: bool,
}

impl AppState {
    fn new(opts: &LaunchOptions) -> Self {
        let harness = opts.initial_harness.unwrap_or(HarnessKind::ClaudeCode);
        let model = opts.spec.model.clone().map(|m| ModelChoice {
            model: m,
            effort: opts.spec.effort.clone(),
        });
        let repo = opts.spec.repo.first().cloned();
        let machine = opts.spec.machine_choice().ok().flatten();
        let machine_label = machine
            .as_ref()
            .map(|m| format!("{} ({})", m.machine_type, m.region));
        let lobby = LobbyConfig {
            harness,
            model,
            repo,
            branch: opts.spec.branch.clone(),
            machine,
            machine_label,
            spot: !opts.spec.on_demand,
            budget: opts.spec.budget.unwrap_or_else(|| Usd::from_dollars(10)),
            env: opts.spec.env.clone(),
            permission_mode: opts.spec.permission_mode,
            model_account_id: opts.spec.model_account_id,
        };
        Self {
            session: opts.initial_session.clone().map(SessionTranscript::new),
            lobby,
            harness_accounts: Vec::new(),
            model_accounts: Vec::new(),
            sign_in: None,
            storage_usage: None,
            composer: Composer::default(),
            palette_selected: 0,
            overlay: None,
            follow_tail: true,
            scroll_from_bottom: 0,
            lobby_log: Vec::new(),
            picker_account_labels: std::collections::HashMap::new(),
            unlinked_machine_account: None,
            busy_label: None,
            approval_draft: None,
            may_generation: 0,
            may_timeline_generation: 0,
            may_timeline_loading: false,
            may_timeline_abort: None,
            may_timeline_retry_after: None,
            cloud_cooldown_until: None,
            may_timeline_retry_generation: None,
            spinner_tick: 0,
            should_quit: false,
        }
    }

    /// Pending approval for the currently attached session, if any.
    #[must_use]
    pub fn pending_approval(&self) -> Option<&PendingApproval> {
        self.session
            .as_ref()
            .and_then(SessionTranscript::front_approval)
    }

    /// Binds fresh composer input to the approval it may decide. Only
    /// the first input into an empty line binds — an approval arriving
    /// mid-draft can never claim the draft, and a draft cleared and
    /// retyped binds to whatever front stands then (or clears a stale
    /// binding when nothing is pending).
    fn bind_approval_draft(&mut self) {
        if !self.composer.is_empty() {
            return;
        }
        self.approval_draft = self
            .session
            .as_ref()
            .filter(|session| session.harness == HarnessKind::May)
            .map(|session| session.id)
            .zip(self.pending_approval().map(|p| p.id));
    }

    /// Whether the `MayApproval` detail view still names the live front
    /// on the attached session — a decided approval, a switch or a
    /// rewind makes it stale.
    fn approval_view_stale(&self, bound: ApprovalId, session: SessionId) -> bool {
        self.session.as_ref().is_none_or(|live| live.id != session)
            || self.pending_approval().is_none_or(|p| p.id != bound)
    }

    /// Matching slash commands for the current composer input (empty unless
    /// input begins with `/` and has no whitespace arguments yet).
    #[must_use]
    pub fn active_palette(&self) -> Vec<CommandSpec> {
        let text = self.composer.text();
        if !text.starts_with('/') || text.contains(char::is_whitespace) {
            return Vec::new();
        }
        let mut specs = SlashCommand::filter_for(
            text,
            self.session
                .as_ref()
                .is_some_and(|s| s.harness == HarnessKind::May),
        );
        // `/cloud` is the May surface — other harnesses keep their own.
        if !matches!(self.active_harness(), HarnessKind::May) {
            specs.retain(|spec| spec.command != SlashCommand::Cloud);
        }
        specs
    }

    /// Active harness (the attached session's harness, or the lobby's).
    #[must_use]
    pub fn active_harness(&self) -> HarnessKind {
        self.session
            .as_ref()
            .map_or(self.lobby.harness, |s| s.harness)
    }

    fn push_notice(&mut self, text: impl Into<String>) {
        if let Some(session) = &mut self.session {
            session.push_notice(text);
        } else {
            self.lobby_log.push(Entry::Notice { text: text.into() });
        }
    }

    fn push_warning(&mut self, text: impl Into<String>) {
        if let Some(session) = &mut self.session {
            session.push_warning(text);
        } else {
            self.lobby_log.push(Entry::Warning { text: text.into() });
        }
    }

    fn push_error(&mut self, text: impl Into<String>) {
        if let Some(session) = &mut self.session {
            session.push_error(text);
        } else {
            self.lobby_log.push(Entry::Error { text: text.into() });
        }
    }

    fn is_spinning(&self) -> bool {
        self.busy_label.is_some()
            || matches!(&self.overlay, Some(Overlay::May(overlay)) if overlay.state == MayOverlayState::Loading)
            || matches!(&self.overlay, Some(Overlay::MayWork(overlay)) if overlay.loading)
            || matches!(&self.overlay, Some(Overlay::MayQuestions(overlay)) if overlay.loading)
            || matches!(&self.overlay, Some(Overlay::MayProfiles(overlay)) if overlay.loading)
            || matches!(&self.overlay, Some(Overlay::MayTurns(overlay)) if overlay.loading)
            || self.may_timeline_loading
            || self
                .session
                .as_ref()
                .is_some_and(|s| s.turn_active || s.state == SessionState::Provisioning)
    }
}

/// Completed background task delivered back to the main TUI event loop.
pub(crate) enum BgResult {
    Bootstrap {
        accounts: Option<Vec<HarnessAccountView>>,
        model_accounts: Option<Vec<ModelAccountView>>,
        default_machine: Option<MachineDefault>,
        local_repo: Option<(String, String)>,
        storage_usage: Option<flyco_core::StorageUsageView>,
    },
    ActiveSessions(Outcome<Vec<SessionSummary>>),
    InactiveSessions(Outcome<Vec<SessionSummary>>),
    ModelsLoaded {
        harness: HarnessKind,
        /// The session the request was made for — an answer that arrives
        /// after a switch is stale and is dropped, not applied.
        session: Option<SessionId>,
        query: String,
        harness_accounts: Outcome<Vec<HarnessAccountView>>,
        model_accounts: Outcome<Vec<ModelAccountView>>,
    },
    ReposLoaded {
        query: String,
        result: Outcome<Vec<RepoSummary>>,
    },
    MachinesLoaded(
        Outcome<(
            MachineCatalog,
            Option<MachineDefault>,
            Vec<ProviderAccountView>,
        )>,
    ),
    /// One `/cloud` read or write's reply, bound to the generation and
    /// the session (`None` is the lobby) that asked for it.
    CloudReply {
        session: Option<SessionId>,
        generation: u64,
        reply: crate::tui::cloud::Reply,
    },
    LocalDiscovered {
        harness: HarnessKind,
        may_import: Option<local_sessions::MayImportSource>,
        query: String,
        result: Outcome<Vec<LocalSession>>,
    },
    LinkDeviceStarted {
        attempt: flyco_core::ModelOauthAttemptId,
        target: LinkTarget,
        user_code: String,
        verification_url: String,
        cancel: oneshot::Sender<()>,
    },
    LinkManualStarted {
        target: LinkTarget,
        result: Outcome<(String, LinkCapture)>,
    },
    LinkFinished {
        attempt: Option<flyco_core::ModelOauthAttemptId>,
        target: LinkTarget,
        result: Outcome<String>,
    },
    AccountsRefreshed {
        harness_accounts: Outcome<Vec<HarnessAccountView>>,
        model_accounts: Outcome<Vec<ModelAccountView>>,
    },
    AttachReady {
        detail: SessionDetail,
        replayed: Vec<Item>,
        pending: Vec<ApprovalView>,
        cursor: u64,
    },
    AttachFailed(Failure),
    LaunchRefused {
        reason: String,
        prompt: String,
    },
    ModelUpdated {
        session_id: SessionId,
        result: Outcome<SessionDetail>,
    },
    BudgetUpdated {
        session_id: SessionId,
        result: Outcome<SessionDetail>,
    },
    OutboundDone {
        action: &'static str,
        draft: Option<String>,
        result: Outcome<()>,
    },
    MayReply {
        /// Session the action ran on — dropped when the answer lands on
        /// another session or on a reopened overlay.
        session: SessionId,
        /// Which overlay open the answer belongs to.
        generation: u64,
        result: Outcome<MayReply>,
    },
    Registry {
        session: SessionId,
        generation: u64,
        result: Outcome<RegistryReply>,
    },
    LibrarySaved {
        session: SessionId,
        generation: u64,
        result: std::io::Result<()>,
    },
    /// The retained history a `may_rewound` marker's read answered —
    /// spliced under the live tail, only while its session and the
    /// timeline's own generation still stand.
    MayTimeline {
        session: SessionId,
        generation: u64,
        result: Outcome<Vec<flyco_core::may::MayHistoryEntry>>,
    },
    /// A picked upload's bytes — the path stays in the overlay.
    TurnUpload {
        session: SessionId,
        /// The panel the pick left — a stale completion names it,
        /// never a reopened panel.
        panel_id: u64,
        name: String,
        result: Result<Vec<u8>, String>,
    },
    DetailRefreshed {
        session_id: SessionId,
        result: Outcome<SessionDetail>,
    },
}

/// RAII guard restoring terminal mode on exit or panic.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<std::io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Outcome<Self> {
        enable_raw_mode().map_err(|e| Failure::transport(format!("raw mode: {e}")))?;
        let mut out = stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )
        .map_err(|e| {
            let _ = disable_raw_mode();
            Failure::transport(format!("terminal setup: {e}"))
        })?;
        let backend = CrosstermBackend::new(out);
        let terminal = Terminal::new(backend).map_err(|e| {
            let _ = disable_raw_mode();
            Failure::transport(format!("terminal init: {e}"))
        })?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

/// Launches the full-screen interactive `flyco` TUI and runs until `/quit` or `Ctrl+Q`.
///
/// # Errors
/// Returns [`Failure`] on terminal setup or fatal unrecoverable stream errors.
pub async fn run(api: &Api, opts: LaunchOptions) -> Outcome<Exit> {
    let mut guard = TerminalGuard::enter()?;
    let mut app = AppState::new(&opts);
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgResult>();

    // Kick off non-blocking bootstrap (linked harnesses, default machine, local git repo).
    spawn_bootstrap(api.clone(), bg_tx.clone());

    // If launched directly onto a session, run bounded catch-up & attach now.
    if let Some(detail) = opts.initial_session.clone() {
        app.busy_label = Some("connecting to session…".to_owned());
        spawn_attach(
            api.clone(),
            detail,
            opts.initial_resume_history,
            bg_tx.clone(),
        );
    } else if let Some(start_picker) = opts.open_picker {
        match start_picker {
            StartPicker::Sessions => trigger_sessions_picker(api, &mut app, &bg_tx),
            StartPicker::Resume => trigger_resume_picker(api, &mut app, &bg_tx),
        }
    }

    // Strictly ONE active SSE stream at a time (AGENTS.md rule #5).
    let mut active_follow: Option<(SessionId, Follow<'_>)> = None;
    let mut events = EventStream::new();
    let mut spinner_interval = tokio::time::interval(Duration::from_millis(120));
    spinner_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !app.should_quit {
        guard
            .terminal
            .draw(|frame| render::draw(frame, &app))
            .map_err(|e| Failure::transport(format!("draw: {e}")))?;

        let spinning = app.is_spinning();
        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(event)) => handle_terminal_event(
                        api,
                        &mut app,
                        &mut active_follow,
                        &bg_tx,
                        event,
                    ),
                    Some(Err(err)) => {
                        app.push_error(format!("terminal input error: {err}"));
                    }
                    None => break,
                }
            }
            maybe_bg = bg_rx.recv() => {
                if let Some(bg) = maybe_bg {
                    handle_bg_result(api, &mut app, &mut active_follow, &bg_tx, bg).await;
                }
            }
            stream_res = poll_follow(&mut active_follow) => {
                handle_stream_event(api, &mut app, &mut active_follow, &bg_tx, stream_res);
            }
            () = poll_screen(&mut app.overlay) => {}
            _ = spinner_interval.tick(), if spinning => {
                app.spinner_tick = app.spinner_tick.wrapping_add(1);
            }
        }
    }

    Ok(Exit::Ok)
}

async fn poll_follow(active: &mut Option<(SessionId, Follow<'_>)>) -> (SessionId, Outcome<Item>) {
    match active.as_mut() {
        Some((id, follow)) => (*id, follow.next().await),
        None => core::future::pending().await,
    }
}

/// Drives the `/screen` overlay — frames, answered POSTs and the input
/// flush are what repaint; without one this select branch stays dark.
async fn poll_screen(overlay: &mut Option<Overlay>) {
    match overlay.as_mut() {
        Some(Overlay::Screen(screen)) => screen.next().await,
        Some(Overlay::Browser(browser)) => browser.next().await,
        _ => core::future::pending().await,
    }
}

fn spawn_bootstrap(api: Api, tx: mpsc::UnboundedSender<BgResult>) {
    tokio::spawn(async move {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let (accounts, model_accounts, default_machine, storage_usage, local_repo) = tokio::join!(
            async {
                api.get::<Vec<HarnessAccountView>>("/v1/harness-accounts")
                    .await
                    .ok()
            },
            async {
                api.get::<Vec<ModelAccountView>>("/v1/model-accounts")
                    .await
                    .ok()
            },
            async { api.get::<MachineDefault>("/v1/machines/default").await.ok() },
            async {
                api.get::<flyco_core::StorageUsageView>("/v1/usage/storage")
                    .await
                    .ok()
            },
            async {
                local_sessions::try_local_repo(&cwd, None, None)
                    .await
                    .map(|r| (r.slug, r.branch))
            },
        );
        let _ = tx.send(BgResult::Bootstrap {
            accounts,
            model_accounts,
            default_machine,
            local_repo,
            storage_usage,
        });
    });
}

fn spawn_attach(
    api: Api,
    detail: SessionDetail,
    catch_up_history: bool,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    tokio::spawn(async move {
        let id = detail.summary.id;
        let mut cursor = 0_u64;
        let mut replayed = Vec::new();
        if catch_up_history {
            let mut pages = 0_u32;
            loop {
                let page = match crate::follow::events(&api, id, cursor).await {
                    Ok(page) => page,
                    Err(error) => {
                        let _ = tx.send(BgResult::AttachFailed(error));
                        return;
                    }
                };
                let advanced = page.events.iter().any(|stored| stored.seq > cursor);
                for stored in page.events {
                    if stored.seq <= cursor {
                        continue;
                    }
                    cursor = stored.seq;
                    replayed.push(Item::Replayed(stored));
                }
                if !page.more {
                    break;
                }
                if !advanced {
                    let _ = tx.send(BgResult::AttachFailed(crate::follow::paging_stalled()));
                    return;
                }
                pages += 1;
                if pages >= crate::follow::MAX_PAGES {
                    let _ = tx.send(BgResult::AttachFailed(crate::follow::paging_stalled()));
                    return;
                }
            }
        }
        let pending = api
            .get::<Vec<ApprovalView>>(&format!("/v1/approvals?session={id}&state=pending"))
            .await
            .unwrap_or_default();
        let _ = tx.send(BgResult::AttachReady {
            detail,
            replayed,
            pending,
            cursor,
        });
    });
}

#[expect(
    clippy::too_many_lines,
    reason = "handles all background task result variants in one state-update match"
)]
async fn handle_bg_result<'a>(
    api: &'a Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'a>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    bg: BgResult,
) {
    match bg {
        BgResult::Bootstrap {
            accounts,
            model_accounts,
            default_machine,
            local_repo,
            storage_usage,
        } => {
            if let Some(model_accounts) = model_accounts {
                app.model_accounts = model_accounts;
            }
            if storage_usage.is_some() {
                app.storage_usage = storage_usage;
            }
            if let Some(accounts) = accounts {
                // If the initial harness has nothing to drive it — no
                // native account row, and no gateway account whose
                // catalog reaches it — select the first linked one. A
                // harness with only gateway credentials (May) keeps its
                // choice instead of being replaced with the first
                // natively-linked harness.
                let driven = accounts.iter().any(|a| a.harness == app.lobby.harness)
                    || flyco_core::GatewayHarness::for_harness(app.lobby.harness).is_some_and(
                        |gateway| {
                            app.model_accounts
                                .iter()
                                .any(|a| a.harnesses.contains(&gateway))
                        },
                    );
                if !driven && let Some(first) = accounts.first() {
                    app.lobby.harness = first.harness;
                }
                if app.lobby.model.is_none()
                    && let Some(account) = accounts.iter().find(|a| a.harness == app.lobby.harness)
                    && !account.models.is_empty()
                {
                    app.lobby.model = Some(ModelChoice::default_of(&account.models));
                }
                app.harness_accounts = accounts;
            }
            // The default machine is a preview label only — it must
            // not read as the user's own pick when the session starts.
            if app.lobby.machine.is_none()
                && let Some(default) = default_machine
            {
                app.lobby.machine_label = Some(format!(
                    "{} ({}) [default]",
                    default.choice.machine_type, default.choice.region
                ));
            }
            if app.lobby.repo.is_none()
                && let Some((slug, branch)) = local_repo
            {
                app.lobby.repo = Some(slug);
                if app.lobby.branch.is_none() {
                    app.lobby.branch = Some(branch);
                }
            }
        }
        BgResult::ActiveSessions(result) => {
            app.busy_label = None;
            match result {
                Ok(sessions) => {
                    let entries = sessions
                        .into_iter()
                        .filter(|s| {
                            matches!(s.state, SessionState::Provisioning | SessionState::Active)
                        })
                        .map(session_picker_entry)
                        .collect();
                    app.overlay = Some(Overlay::Sessions(Picker::new(
                        "Active sessions (/sessions)",
                        entries,
                        "",
                        "No active cloud sessions",
                    )));
                }
                Err(error) => app.push_error(error.text),
            }
        }
        BgResult::InactiveSessions(result) => {
            app.busy_label = None;
            match result {
                Ok(sessions) => {
                    let entries = sessions
                        .into_iter()
                        .filter(|s| {
                            !matches!(s.state, SessionState::Provisioning | SessionState::Active)
                        })
                        .map(session_picker_entry)
                        .collect();
                    app.overlay = Some(Overlay::Resume(Picker::new(
                        "Inactive sessions (/resume)",
                        entries,
                        "",
                        "No inactive sessions to resume",
                    )));
                }
                Err(error) => app.push_error(error.text),
            }
        }
        BgResult::LinkDeviceStarted {
            attempt,
            target,
            user_code,
            verification_url,
            cancel,
        } => {
            app.busy_label = None;
            app.sign_in = Some(SignIn::Device {
                attempt,
                target,
                code: user_code,
                url: verification_url,
                _cancel: cancel,
            });
        }
        BgResult::LinkManualStarted { target, result } => {
            app.busy_label = None;
            match result {
                Ok((url, capture)) => {
                    if !url.is_empty() {
                        let _ = open::that(&url);
                    }
                    app.sign_in = Some(SignIn::Manual {
                        capture,
                        url,
                        input: Composer::default(),
                    });
                }
                Err(error) => {
                    app.sign_in = Some(SignIn::Finished(format!(
                        "could not start {} sign-in: {}",
                        target.label(),
                        error.text
                    )));
                }
            }
        }
        BgResult::LinkFinished {
            attempt,
            target,
            result,
        } => {
            if let Some(completed) = attempt
                && !matches!(app.sign_in, Some(SignIn::Device { attempt, .. }) if attempt == completed)
            {
                if result.is_ok() {
                    refresh_accounts(api, bg_tx);
                }
                return;
            }
            app.busy_label = None;
            app.sign_in = Some(SignIn::Finished(match result {
                Ok(label) => {
                    refresh_accounts(api, bg_tx);
                    format!("{} linked as {label}", target.label())
                }
                Err(error) => {
                    format!("linking {} failed: {}", target.label(), error.text)
                }
            }));
        }
        BgResult::AccountsRefreshed {
            harness_accounts,
            model_accounts,
        } => {
            if let Ok(accounts) = harness_accounts {
                app.harness_accounts = accounts;
            }
            if let Ok(accounts) = model_accounts {
                app.model_accounts = accounts;
            }
        }
        BgResult::ModelsLoaded {
            harness,
            session,
            query,
            harness_accounts,
            model_accounts,
        } => {
            app.busy_label = None;
            // The answer belongs to what was on screen when it was
            // asked — a switch since makes it stale, never applied.
            if app.session.as_ref().map(|s| s.id) != session || app.active_harness() != harness {
                return;
            }
            // Either list failing is a failed load: applying one side
            // would pick against the other's stale cache.
            let (harness_accounts, model_accounts) = match (harness_accounts, model_accounts) {
                (Ok(harness_accounts), Ok(model_accounts)) => (harness_accounts, model_accounts),
                (Err(error), _) | (_, Err(error)) => {
                    app.push_error(error.text);
                    return;
                }
            };
            app.harness_accounts = harness_accounts;
            app.model_accounts = model_accounts;
            let mut entries =
                model_picker_entries(&app.harness_accounts, &app.model_accounts, harness);
            // A live session's backing is fixed at creation: on a native
            // credential only native picks can apply, on a model account
            // only that account's.
            if let Some(session) = &app.session {
                match session.model_account {
                    Some(id) => entries.retain(|e| e.value.account == Some(id)),
                    None => entries.retain(|e| e.value.account.is_none()),
                }
            }
            // A model two credentials serve names which is which — the
            // credential reads first, ahead of the model's own line, so
            // dual ChatGPT grants and a native projection are told apart
            // at a glance.
            let mut counts = std::collections::HashMap::<String, usize>::new();
            for entry in &entries {
                *counts.entry(entry.primary.clone()).or_insert(0) += 1;
            }
            for entry in &mut entries {
                if counts.get(&entry.primary).is_some_and(|count| *count > 1) {
                    let via = if let Some(id) = entry.value.account {
                        app.model_accounts.iter().find(|a| a.id == id).map_or_else(
                            || "gateway".to_owned(),
                            |a| format!("gateway: {}", a.label),
                        )
                    } else {
                        let label = app
                            .harness_accounts
                            .iter()
                            .find(|a| a.harness == harness)
                            .map_or_default(|a| a.label.as_str());
                        format!("native: {label}")
                    };
                    entry.secondary = format!("{via} — {}", entry.secondary);
                }
            }
            // An exact match applies itself, one match alone — two
            // credentials serving the model is a pick to show, not a
            // guess to take.
            if !query.is_empty() {
                let mut matches = entries
                    .iter()
                    .filter(|e| e.value.model.eq_ignore_ascii_case(&query));
                if let (Some(exact), None) = (matches.next(), matches.next()) {
                    apply_model_selection(api, app, exact.value.clone(), bg_tx);
                    return;
                }
            }
            app.overlay = Some(Overlay::Models(Picker::new(
                format!("Models — {}", harness_label(harness)),
                entries,
                &query,
                "No models advertised for this harness",
            )));
        }
        BgResult::ReposLoaded { query, result } => {
            app.busy_label = None;
            match result {
                Ok(repos) => {
                    if !query.is_empty()
                        && let Some(exact) = repos
                            .iter()
                            .find(|r| r.slug.as_str().eq_ignore_ascii_case(&query))
                    {
                        app.lobby.repo = Some(exact.slug.to_string());
                        app.lobby.branch = None;
                        app.push_notice(format!("repo -> {}", exact.slug));
                        return;
                    }
                    let entries = repos
                        .into_iter()
                        .map(|r| PickerEntry {
                            badge: if r.private { "PRIVATE" } else { "PUBLIC" }.to_owned(),
                            primary: r.slug.to_string(),
                            secondary: r.description.clone().unwrap_or_default(),
                            trailing: r.default_branch.to_string(),
                            search_extra: r.slug.to_string(),
                            value: r,
                        })
                        .collect();
                    app.overlay = Some(Overlay::Repos(Picker::new(
                        "Repositories (/repo)",
                        entries,
                        &query,
                        "No repositories available",
                    )));
                }
                Err(error) => app.push_error(error.text),
            }
        }
        BgResult::MachinesLoaded(result) => {
            app.busy_label = None;
            match result {
                Ok((catalog, default, linked)) => {
                    app.picker_account_labels = linked
                        .iter()
                        .map(|account| (account.id, account.label.clone()))
                        .collect();
                    let entries = catalog
                        .entries
                        .into_iter()
                        .filter(|e| e.account.is_some())
                        .map(|entry| {
                            let is_def = default.as_ref().is_some_and(|d| {
                                entry.account == Some(d.choice.provider_account)
                                    && entry.machine_type == d.choice.machine_type
                                    && entry.region == d.choice.region
                                    && entry.runtime == d.choice.runtime
                            });
                            let size = entry.capacity.as_ref().map_or_else(
                                || "-".to_owned(),
                                |c| format!("{}c/{}GiB", c.vcpus, c.memory_mib / 1024),
                            );
                            // The account a machine is chosen on is part of
                            // what the pick means — name it in the row and
                            // in the label the choice lands as.
                            let account_label = entry.account.map_or_else(
                                || "unlinked".to_owned(),
                                |account| {
                                    linked
                                        .iter()
                                        .find(|linked| linked.id == account)
                                        .map_or_else(|| account.to_string(), |a| a.label.clone())
                                },
                            );
                            PickerEntry {
                                badge: if is_def {
                                    "DEFAULT".to_owned()
                                } else {
                                    format!("{:?}", entry.provider).to_ascii_uppercase()
                                },
                                primary: entry.machine_type.clone(),
                                secondary: format!("{}  {size}  {account_label}", entry.region),
                                trailing: crate::discover::pricing(&entry),
                                search_extra: format!(
                                    "{} {} {account_label}",
                                    entry.machine_type, entry.region
                                ),
                                value: entry,
                            }
                        })
                        .collect();
                    app.overlay = Some(Overlay::Machines(Picker::new(
                        "Cloud machines (/machine)",
                        entries,
                        "",
                        "No machines in catalog",
                    )));
                }
                Err(error) => {
                    let reply = cloud::failure_reply(&error);
                    remember_cloud_wait(app, &reply);
                    if let cloud::Reply::Failed { line, .. } = reply {
                        app.push_error(line);
                    }
                }
            }
        }
        BgResult::CloudReply {
            session,
            generation,
            reply,
        } => {
            // The reply belongs to this surface only while it answers
            // the overlay's bound session — still the session the app
            // shows — and the generation its request carried, under a
            // May surface. Anything else lands nowhere, busy included.
            remember_cloud_wait(app, &reply);
            let bound = matches!(app.active_harness(), HarnessKind::May)
                && app.session.as_ref().map(|s| s.id) == session;
            if bound
                && let Some(Overlay::Cloud(cloud)) = &mut app.overlay
                && cloud.session() == session
                && cloud.generation() == generation
            {
                let unlinked = match &reply {
                    cloud::Reply::Unlinked(account) => Some(*account),
                    _ => None,
                };
                let refresh = matches!(reply, cloud::Reply::Unlinked(_) | cloud::Reply::Linked);
                cloud.apply(reply);
                // A choice on the unlinked account is cleared, never
                // silently re-pointed — and the lobby refuses a launch
                // until the user picks again.
                if let Some(account) = unlinked
                    && app
                        .lobby
                        .machine
                        .as_ref()
                        .is_some_and(|choice| choice.provider_account == account)
                {
                    app.lobby.machine = None;
                    app.lobby.machine_label = None;
                    app.unlinked_machine_account = Some(account);
                    app.push_warning("the linked account is gone — pick the machine again");
                }
                if refresh {
                    cloud_dispatch(
                        app,
                        bg_tx,
                        session,
                        cloud::Pending::Read,
                        cloud_read(api.clone(), session),
                    );
                }
            }
        }
        BgResult::LocalDiscovered {
            harness,
            may_import,
            query,
            result,
        } => {
            app.busy_label = None;
            match result {
                Ok(sessions) => {
                    // May's source is always a deliberate pick — a path
                    // is never accepted and one match never auto-resumes.
                    if harness != HarnessKind::May && !query.is_empty() {
                        let hits: Vec<&LocalSession> = sessions
                            .iter()
                            .filter(|s| {
                                s.session_id == query
                                    || s.session_id.starts_with(&query)
                                    || s.session_id.contains(&query)
                            })
                            .collect();
                        if hits.len() == 1 {
                            start_local_native_resume(api, app, hits[0].clone(), bg_tx);
                            return;
                        }
                    }
                    let entries = sessions
                        .into_iter()
                        .map(|s| PickerEntry {
                            badge: harness_label(s.harness).to_ascii_uppercase(),
                            primary: s.title.clone(),
                            secondary: if s.harness == HarnessKind::May {
                                format!(
                                    "{}  {}",
                                    s.session_id,
                                    s.cwd.as_ref().map_or_default(|p| shorten_home(p))
                                )
                            } else {
                                s.cwd.as_ref().map_or_default(|p| shorten_home(p))
                            },
                            trailing: format_age(s.modified),
                            search_extra: s.session_id.clone(),
                            value: s,
                        })
                        .collect();
                    let title = may_import.map_or_else(
                        || {
                            if harness == HarnessKind::May {
                                "Resume local May session".to_owned()
                            } else {
                                format!(
                                    "Local {} sessions (same-harness resume)",
                                    harness_label(harness)
                                )
                            }
                        },
                        |source| format!("Import {} into May", source.label()),
                    );
                    app.overlay = Some(Overlay::LocalSessions(Picker::new(
                        title,
                        entries,
                        &query,
                        format!("No local {} sessions found", harness_label(harness)),
                    )));
                }
                Err(error) => app.push_error(error.text),
            }
        }
        BgResult::AttachReady {
            detail,
            replayed,
            pending,
            cursor,
        } => {
            // Drop any previous stream BEFORE opening the new one (AGENTS.md rule #5).
            *active_follow = None;
            abort_may_timeline(app);
            let id = detail.summary.id;
            let mut transcript = SessionTranscript::new(detail);
            for item in &replayed {
                transcript.apply_item(item, true);
            }
            transcript.reconcile_approvals(pending);
            // A screen bound to the previous session must not keep
            // streaming under the new one.
            if matches!(app.overlay.as_ref(), Some(Overlay::Screen(screen))
                if screen.session() != transcript.id)
                || matches!(app.overlay.as_ref(), Some(Overlay::Browser(browser))
                    if browser.session() != transcript.id)
            {
                app.overlay = None;
            }
            app.session = Some(transcript);
            app.follow_tail = true;
            app.scroll_from_bottom = 0;
            // A marker replayed in the catch-up owes the retained read
            // exactly once — before the stream connects so its answer
            // splices under everything the tail says next.
            maybe_spawn_may_timeline(api, app, bg_tx, None);

            let mut follow = Follow::new(api, id).after(cursor);
            match follow.connect().await {
                Ok(()) => {
                    *active_follow = Some((id, follow));
                    app.busy_label = None;
                }
                Err(error) => {
                    app.busy_label = None;
                    app.push_error(format!("stream connect failed: {}", error.text));
                }
            }
        }
        BgResult::LaunchRefused { reason, prompt } => {
            app.busy_label = None;
            // Whatever is in the composer now is a newer draft than the
            // refused prompt — never restore over it.
            if app.composer.is_empty() {
                app.composer.set_text(prompt);
            }
            app.push_warning(reason);
        }
        BgResult::AttachFailed(error) => {
            app.busy_label = None;
            app.push_error(error.text);
        }
        BgResult::ModelUpdated { session_id, result } => {
            app.busy_label = None;
            match result {
                Ok(detail) => {
                    let label = format_model_choice(&detail.summary.model);
                    if let Some(session) = &mut app.session
                        && session.id == session_id
                    {
                        session.sync_detail(detail);
                    }
                    app.push_notice(format!("model -> {label}"));
                }
                Err(error) => app.push_error(error.text),
            }
        }
        BgResult::BudgetUpdated { session_id, result } => {
            app.busy_label = None;
            match result {
                Ok(detail) => {
                    let limit = detail.budget.limit;
                    if let Some(session) = &mut app.session
                        && session.id == session_id
                    {
                        session.sync_detail(detail);
                    }
                    app.push_notice(format!("budget limit -> {limit}"));
                }
                Err(error) => app.push_error(error.text),
            }
        }
        BgResult::OutboundDone {
            action,
            draft,
            result,
        } => {
            app.busy_label = None;
            if let Err(error) = result {
                app.push_error(format!("{action} failed: {}", error.text));
                if let Some(draft) = draft
                    && app.composer.is_empty()
                {
                    app.composer.set_text(draft);
                }
            }
        }
        BgResult::LibrarySaved {
            session,
            generation,
            result,
        } => {
            if let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                overlay.saved(result);
            }
        }
        BgResult::Registry {
            session,
            generation,
            result,
        } => {
            if app.session.as_ref().map(|attached| attached.id) != Some(session) {
                return;
            }
            if let Err(error) = &result
                && let Some(wait) = error.retry_after
            {
                app.may_timeline_retry_after = Some(std::time::Instant::now() + wait);
            }
            if let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                overlay.apply_registry(result);
            }
        }
        BgResult::MayReply {
            session,
            generation,
            result,
        } => {
            // A 429 cools the shared read budget on this session — the
            // deadline lands even when the asking overlay is closed, so
            // no panel re-opens into another burst.
            if app.session.as_ref().map(|s| s.id) == Some(session)
                && let Err(error) = &result
                && let Some(wait) = error.retry_after
            {
                app.may_timeline_retry_after = Some(std::time::Instant::now() + wait);
            }
            // Read once, before the overlay's mutable borrow — a 429
            // that just landed cools the queued refresh below too.
            let cooling = may_timeline_cooling(app);
            // Stale answers are dropped: a session switch or a reopened
            // overlay makes the waiting one nobody's.
            if let Some(Overlay::May(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                match result {
                    Ok(reply) => {
                        if let MayReply::Modes { state } = &reply
                            && let Some(live) = &mut app.session
                            && live.id == session
                        {
                            live.may_modes = Some(state.clone());
                        }
                        overlay.lines = crate::tui::may::reply_lines(&reply);
                        overlay.scroll = 0;
                        overlay.state = MayOverlayState::Done;
                    }
                    Err(error) => {
                        overlay.lines = vec![error.text];
                        overlay.scroll = 0;
                        overlay.state = MayOverlayState::Failed;
                    }
                }
            } else if let Some(Overlay::MayWork(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                overlay.loading = false;
                match result {
                    Ok(reply) => {
                        let refresh =
                            matches!(&reply, MayReply::Stopped | MayReply::PrReviewed { .. });
                        overlay.apply(&reply);
                        // A queued invalidation or a stop fires exactly
                        // one refresh — never a queue of them.
                        if refresh || overlay.refresh_queued {
                            overlay.refresh_queued = false;
                            let generation = {
                                app.may_generation += 1;
                                app.may_generation
                            };
                            overlay.generation = generation;
                            overlay.loading = true;
                            spawn_may_action(
                                api.clone(),
                                session,
                                overlay.refresh_action(),
                                generation,
                                bg_tx.clone(),
                            );
                        }
                    }
                    Err(error) => {
                        overlay.fail(&error.text, error.retry_after);
                    }
                }
            } else if let Some(Overlay::MayQuestions(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                match result {
                    Ok(reply) => {
                        overlay.apply(&reply);
                        // A queued invalidation fires exactly one
                        // trailing refresh.
                        if overlay.take_queued_refresh() {
                            let generation = {
                                app.may_generation += 1;
                                app.may_generation
                            };
                            overlay.generation = generation;
                            overlay.loading = true;
                            spawn_may_action(
                                api.clone(),
                                session,
                                MayAction::Questions,
                                generation,
                                bg_tx.clone(),
                            );
                        }
                    }
                    Err(error) => {
                        overlay.fail(&error.text, error.retry_after);
                    }
                }
            } else if let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                match result {
                    Ok(reply) => {
                        overlay.apply(&reply);
                        // A queued invalidation fires exactly one
                        // trailing refresh of the selected profile —
                        // never inside a live cooldown.
                        if overlay.take_queued_refresh() && !cooling {
                            let generation = {
                                app.may_generation += 1;
                                app.may_generation
                            };
                            overlay.generation = generation;
                            overlay.loading = true;
                            spawn_may_action(
                                api.clone(),
                                session,
                                overlay.refresh_action(),
                                generation,
                                bg_tx.clone(),
                            );
                        }
                    }
                    Err(error) => {
                        overlay.fail(&error.text, error.retry_after);
                    }
                }
            } else if let Some(Overlay::MayTurns(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.generation == generation
            {
                // Seeding is judged on the read that was FIRED, before
                // `apply` consumes older_pending/discard_stale_read:
                // a user-triggered latest History read only.
                let seedable = overlay.can_seed_timeline();
                let mut seed: Option<MayReply> = None;
                match result {
                    Ok(reply) => {
                        overlay.apply(&reply);
                        // A pending splice the user re-fires by reading
                        // history: the page they already hold is the
                        // newest — the walk continues from it, never
                        // asks for it twice, and only while no retained
                        // read is already running.
                        if seedable
                            && matches!(&reply, MayReply::History { .. })
                            && !app.may_timeline_loading
                            && app.may_timeline_retry_generation == Some(generation)
                            && app.session.as_ref().is_some_and(|live| {
                                live.id == session && live.may_rewind_prompts.is_some()
                            })
                        {
                            seed = Some(reply.clone());
                        }
                        // A queued invalidation fires exactly one
                        // trailing refresh.
                        if overlay.take_queued_refresh() {
                            let generation = {
                                app.may_generation += 1;
                                app.may_generation
                            };
                            overlay.generation = generation;
                            overlay.loading = true;
                            let action = match reply {
                                MayReply::History { .. } => MayAction::History { before: None },
                                _ => MayAction::Queue,
                            };
                            spawn_may_action(
                                api.clone(),
                                session,
                                action,
                                generation,
                                bg_tx.clone(),
                            );
                        }
                    }
                    Err(error) => {
                        // The panel's `429` cools the retained read as
                        // well — same route, same budget.
                        if let Some(wait) = error.retry_after {
                            app.may_timeline_retry_after = Some(std::time::Instant::now() + wait);
                        }
                        overlay.fail(&error.text, error.retry_after);
                    }
                }
                if seed.is_some() {
                    app.may_timeline_retry_generation = None;
                    maybe_spawn_may_timeline(api, app, bg_tx, seed);
                }
            }
        }
        BgResult::MayTimeline {
            session,
            generation,
            result,
        } => {
            // A superseded or detached read answers nobody — its late
            // result drops silently, warning and all.
            if generation != app.may_timeline_generation {
                return;
            }
            app.may_timeline_loading = false;
            app.may_timeline_abort = None;
            let Some(live) = &mut app.session else {
                return;
            };
            if live.id != session {
                return;
            }
            match result {
                Ok(entries) => live.splice_retained(&entries),
                Err(error) => {
                    // The splice stays pending — the marker's rows are
                    // still owed; an explicit /history read re-fires
                    // after the wait the failure named. The open
                    // panel's own reads honor the same wait.
                    if let Some(wait) = error.retry_after {
                        app.may_timeline_retry_after = Some(std::time::Instant::now() + wait);
                        if let Some(Overlay::MayTurns(overlay)) = &mut app.overlay {
                            overlay.cool_with(error.retry_after);
                        }
                    }
                    app.push_warning(format!(
                        "the rewound timeline did not come back — Refresh /history ({})",
                        error.text
                    ));
                }
            }
        }
        BgResult::TurnUpload {
            session,
            panel_id,
            name,
            result,
        } => {
            if let Some(Overlay::MayTurns(overlay)) = &mut app.overlay
                && overlay.session == session
                && overlay.panel_id == panel_id
                && overlay.awaiting_upload
            {
                match result {
                    Ok(bytes) => {
                        let media_type = match name
                            .rsplit('.')
                            .next()
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "md" | "markdown" | "txt" | "log" | "rs" | "ts" | "tsx" | "js"
                            | "jsx" | "py" | "go" | "toml" | "yaml" | "yml" | "sh" | "css"
                            | "html" => "text/plain",
                            "json" => "application/json",
                            "png" => "image/png",
                            "jpg" | "jpeg" => "image/jpeg",
                            "gif" => "image/gif",
                            "pdf" => "application/pdf",
                            "svg" => "image/svg+xml",
                            _ => "application/octet-stream",
                        };
                        overlay.push_upload(name, media_type.to_owned(), bytes);
                    }
                    Err(message) => overlay.upload_refused(&message),
                }
            }
        }
        BgResult::DetailRefreshed { session_id, result } => {
            if let Ok(detail) = result
                && let Some(session) = &mut app.session
                && session.id == session_id
            {
                let notice = detail.failure.clone();
                session.sync_detail(detail);
                if let Some(failure) = notice {
                    session.push_error(failure);
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one polling surface maps every live and replayed item"
)]
fn handle_stream_event(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    (session_id, result): (SessionId, Outcome<Item>),
) {
    match result {
        Ok(item) => {
            let state_changed = match item.event() {
                Some(ClientEvent::SessionStateChanged { state }) => Some(state),
                _ => None,
            };
            // A live frame refreshes the open panel; a replayed one is
            // coalesced on it — catch-up fires at most one refresh when
            // the first live item arrives.
            let (work_changed, work_replayed, is_live) = match (&item, item.event()) {
                (
                    crate::follow::Item::Live(_),
                    Some(ClientEvent::Harness {
                        event: flyco_core::HarnessEvent::MayWorkChanged { section },
                    }),
                ) => (Some(section), None, true),
                (
                    crate::follow::Item::Live(_),
                    Some(ClientEvent::MachineConnection { connected: true }),
                ) => (Some(flyco_core::may::MayWorkSection::All), None, true),
                (
                    crate::follow::Item::Replayed(_),
                    Some(ClientEvent::Harness {
                        event: flyco_core::HarnessEvent::MayWorkChanged { section },
                    }),
                ) => (None, Some(section), false),
                (crate::follow::Item::Live(_), _) => (None, None, true),
                _ => (None, None, false),
            };
            if let Some(session) = &mut app.session
                && session.id == session_id
            {
                session.apply_item(&item, false);
            }
            // The screen overlay reads the lease and the `computer_use`
            // flag off the same stream — a takeover handed back or the
            // flag flipped is its business, bound to its own session.
            if let Some(Overlay::Screen(screen)) = &mut app.overlay
                && screen.session() == session_id
                && let Some(event) = item.event()
            {
                screen.on_event(&event);
            }
            // The browser overlay's lease lives on the same stream: a
            // session that leaves `active` closes the view outright —
            // its takeover belongs to a live session — and every other
            // event lands on `on_event` to lose the drive or the feed.
            if is_live
                && let Some(Overlay::Browser(browser)) = &mut app.overlay
                && browser.session() == session_id
                && let Some(event) = item.event()
            {
                if let ClientEvent::SessionStateChanged { state } = &event
                    && *state != SessionState::Active
                {
                    app.overlay = None;
                } else {
                    browser.on_event(&event);
                }
            }
            // A dead machine link leaves no automation surface a stale
            // reply could land on — the sheet and any pending launch
            // close; the next open re-reads.
            if is_live
                && matches!(
                    item.event(),
                    Some(ClientEvent::MachineConnection { connected: false })
                )
                && (matches!(app.overlay.as_ref(), Some(Overlay::MayProfiles(overlay))
                    if overlay.session == session_id && overlay.is_automation())
                    || matches!(app.overlay.as_ref(), Some(Overlay::Cloud(cloud))
                        if cloud.session() == Some(session_id)))
            {
                if let Some(Overlay::Cloud(cloud)) = &mut app.overlay {
                    cloud.abort_pending();
                }
                app.overlay = None;
            }
            // A dead link retires the repos panel's armed call the same
            // way — the frozen row belongs to the link it read under.
            if is_live
                && matches!(
                    item.event(),
                    Some(ClientEvent::MachineConnection { connected: false })
                )
                && matches!(&app.overlay, Some(Overlay::MayWork(o)) if o.session == session_id && o.view == WorkView::Repositories)
            {
                app.overlay = None;
            }
            // The approval it shows decided or rewound under it — the
            // view closes rather than answering the new front.
            if let Some(Overlay::MayApproval(bound, overlay)) = &app.overlay
                && app.approval_view_stale(*bound, overlay.session)
            {
                app.overlay = None;
            }
            // A timeline marker for the attached session — a rewind
            // or a replay-gap sync, live or replayed in a gap-fill —
            // owes the retained splice; the newest marker's read wins,
            // another session's is ignored. The same marker resets the
            // open turns panel's arms below.
            let timeline_changed = matches!(
                item.event(),
                Some(ClientEvent::Harness {
                    event: flyco_core::HarnessEvent::MayRewound { .. }
                        | flyco_core::HarnessEvent::MayHistorySynced { .. },
                })
            ) && app.session.as_ref().is_some_and(|s| s.id == session_id);
            if timeline_changed {
                maybe_spawn_may_timeline(api, app, bg_tx, None);
            }
            // A replayed may_work coalesces on the open panel; the
            // first live item flushes it into at most one refresh.
            let timeline_cooling = may_timeline_cooling(app);
            let mut catchup_refresh = false;
            if let Some(Overlay::MayWork(overlay)) = &mut app.overlay
                && overlay.session == session_id
            {
                if let Some(section) = work_replayed {
                    overlay.note_replayed(section);
                }
                if is_live {
                    catchup_refresh = overlay.flush_catchup();
                }
            }
            // A questions surface moving refreshes the open form once —
            // coalesced while a request is in flight, never past a
            // failure until the user asks. The badge's count is set by
            // `apply_item` above.
            let questions_changed = matches!(
                item.event(),
                Some(ClientEvent::Harness {
                    event: flyco_core::HarnessEvent::MayQuestionsChanged { .. },
                })
            );
            if questions_changed
                && let Some(Overlay::MayQuestions(overlay)) = &mut app.overlay
                && overlay.session == session_id
                && overlay.wants_refresh()
            {
                app.may_generation += 1;
                let generation = app.may_generation;
                overlay.generation = generation;
                overlay.loading = true;
                spawn_may_action(
                    api.clone(),
                    session_id,
                    MayAction::Questions,
                    generation,
                    bg_tx.clone(),
                );
            }
            // A replayed Profiles/All invalidation is noted on the open
            // surface — the first live item flushes it into at most one
            // refresh, like the work panel's catch-up. A replayed Bots
            // section notes the same only on an open bots sheet.
            if matches!(
                work_replayed,
                Some(MayWorkSection::Profiles | MayWorkSection::All)
            ) && let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay
                && overlay.session == session_id
            {
                overlay.note_replayed();
            }
            if matches!(work_replayed, Some(MayWorkSection::Bots))
                && matches!(
                    app.overlay.as_ref(),
                    Some(Overlay::MayProfiles(overlay))
                        if overlay.session == session_id && overlay.workspace_is_bots()
                )
                && let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay
            {
                overlay.note_replayed();
            }
            let profiles_catchup = is_live
                && matches!(
                    app.overlay.as_mut().map(|o| match o {
                        Overlay::MayProfiles(o) if o.session == session_id => o.take_catchup(),
                        _ => false,
                    }),
                    Some(true)
                );
            // A `Bots` section moving refreshes only an open bots
            // sheet — other tools are untouched.
            let bots_changed = matches!(work_changed, Some(MayWorkSection::Bots))
                && matches!(
                    app.overlay.as_ref(),
                    Some(Overlay::MayProfiles(overlay))
                        if overlay.session == session_id && overlay.workspace_is_bots()
                );
            // A live Profiles invalidation — or a mass `All`, or a
            // flushed replay — refreshes the open surface once, never
            // past a failure, never another session's overlay, never
            // inside a live cooldown.
            if (matches!(
                work_changed,
                Some(MayWorkSection::Profiles | MayWorkSection::All)
            ) || profiles_catchup
                || bots_changed)
                && !may_timeline_cooling(app)
                && let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay
                && overlay.session == session_id
                && overlay.wants_refresh()
            {
                app.may_generation += 1;
                let generation = app.may_generation;
                overlay.generation = generation;
                overlay.loading = true;
                spawn_may_action(
                    api.clone(),
                    session_id,
                    overlay.refresh_action(),
                    generation,
                    bg_tx.clone(),
                );
            }
            // A queue or history section moving refreshes the matching
            // open panel once — coalesced, never past a failure.
            // A marker's recorded cut — whichever client landed it,
            // the open turns panel's whole timeline is gone.
            if timeline_changed
                && let Some(Overlay::MayTurns(overlay)) = &mut app.overlay
                && overlay.session == session_id
            {
                overlay.reset_wind();
            }
            let turns_section = work_changed.filter(|section| {
                matches!(
                    section,
                    flyco_core::may::MayWorkSection::Queue
                        | flyco_core::may::MayWorkSection::History
                        | flyco_core::may::MayWorkSection::All
                )
            });
            if let Some(section) = turns_section
                && let Some(Overlay::MayTurns(overlay)) = &mut app.overlay
                && overlay.session == session_id
                && (matches!(section, flyco_core::may::MayWorkSection::All)
                    || matches!(
                        (section, overlay.view),
                        (flyco_core::may::MayWorkSection::Queue, TurnView::Queue)
                            | (flyco_core::may::MayWorkSection::History, TurnView::History)
                    ))
                && overlay.wants_refresh()
                && !(overlay.view == TurnView::History && timeline_cooling)
            {
                app.may_generation += 1;
                let generation = app.may_generation;
                overlay.generation = generation;
                overlay.loading = true;
                let action = match overlay.view {
                    TurnView::Queue => MayAction::Queue,
                    TurnView::History => MayAction::History { before: None },
                };
                spawn_may_action(api.clone(), session_id, action, generation, bg_tx.clone());
            }
            // A section moving invalidates the open panel for it — one
            // refresh, coalesced while a request is in flight, never
            // over a dirty draft.
            if (catchup_refresh
                || work_changed.is_some_and(|section| {
                    app.overlay.as_ref().is_some_and(|overlay| match overlay {
                        Overlay::MayWork(overlay) => {
                            overlay.session == session_id && overlay.view.touched_by(section)
                        }
                        _ => false,
                    })
                }))
                && let Some(Overlay::MayWork(overlay)) = &mut app.overlay
                && overlay.session == session_id
                && (catchup_refresh || overlay.wants_refresh())
            {
                app.may_generation += 1;
                let generation = app.may_generation;
                overlay.generation = generation;
                overlay.loading = true;
                overlay.failure = None;
                spawn_may_action(
                    api.clone(),
                    session_id,
                    overlay.refresh_action(),
                    generation,
                    bg_tx.clone(),
                );
            }
            if matches!(
                state_changed,
                Some(SessionState::Paused | SessionState::Failed)
            ) {
                let api = api.clone();
                let tx = bg_tx.clone();
                tokio::spawn(async move {
                    let result = api
                        .get::<SessionDetail>(&format!("/v1/sessions/{session_id}"))
                        .await;
                    let _ = tx.send(BgResult::DetailRefreshed { session_id, result });
                });
            }
        }
        Err(error) => {
            // Stop the stream cleanly on fatal error or budget exhaustion (AGENTS.md rule #2).
            *active_follow = None;
            if matches!(app.overlay.as_ref(), Some(Overlay::MayProfiles(overlay))
                if overlay.session == session_id && overlay.is_automation())
            {
                app.overlay = None;
            }
            // A dead link answers a cloud surface bound to it the same
            // way a MachineConnection{false} does.
            if matches!(app.overlay.as_ref(), Some(Overlay::Cloud(overlay))
                if overlay.session() == Some(session_id))
            {
                app.overlay = None;
            }
            // The follow's death ends the screen too — its lease, its
            // frames and its feed belong to the stream that died.
            if matches!(app.overlay.as_ref(), Some(Overlay::Screen(screen))
                if screen.session() == session_id)
                || matches!(app.overlay.as_ref(), Some(Overlay::Browser(browser))
                    if browser.session() == session_id)
            {
                app.overlay = None;
            }
            if error.is_budget_exhausted() {
                app.push_error(format!(
                    "control-plane daily quota exhausted (stream stopped): {}",
                    error.text
                ));
            } else {
                app.push_error(format!("session stream closed: {}", error.text));
            }
        }
    }
}

fn handle_terminal_event(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    event: Event,
) {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
                app.should_quit = true;
                return;
            }
            if app.sign_in.is_some() {
                handle_sign_in_key(api, app, bg_tx, key);
            } else if app.overlay.is_some() {
                handle_overlay_key(api, app, active_follow, bg_tx, key);
            } else {
                handle_main_key(api, app, active_follow, bg_tx, key);
            }
        }
        Event::Paste(text) if app.sign_in.is_some() => {
            if let Some(SignIn::Manual { input, .. }) = &mut app.sign_in {
                input.insert_str(&text);
            }
        }
        Event::Paste(text) => match &mut app.overlay {
            Some(Overlay::May(overlay)) if overlay.state == MayOverlayState::Input => {
                overlay.input.insert_str(&text);
            }
            // The task editor pastes verbatim — a bracketed paste's
            // newlines are content, not submits.
            Some(Overlay::MayWork(overlay)) => overlay.paste(&text),
            Some(Overlay::MayQuestions(overlay)) => overlay.paste(&text),
            Some(Overlay::MayProfiles(overlay)) => overlay.paste(&text),
            Some(Overlay::MayTurns(overlay)) => overlay.paste(&text),
            // `/screen` turns a paste into a bounded key batch or a
            // visible refusal — the composer never sees it.
            Some(Overlay::Screen(screen)) => screen.paste(&text),
            Some(Overlay::Browser(browser)) => browser.paste(&text),
            Some(_) => {}
            None => {
                app.bind_approval_draft();
                app.composer.insert_str(&text);
            }
        },
        Event::Mouse(mouse) => match &mut app.overlay {
            Some(Overlay::Screen(screen)) => screen.mouse(mouse),
            Some(Overlay::Browser(browser)) => browser.mouse(mouse),
            None if app.session.is_some() => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    app.follow_tail = false;
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(3);
                }
                MouseEventKind::ScrollDown => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(3);
                    if app.scroll_from_bottom == 0 {
                        app.follow_tail = true;
                    }
                }
                _ => {}
            },
            _ => {}
        },
        _ => {}
    }
}

fn handle_sign_in_key(
    api: &Api,
    app: &mut AppState,
    tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    if matches!(app.sign_in, Some(SignIn::Finished(_)))
        && matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        || key.code == KeyCode::Esc
            && matches!(
                app.sign_in,
                Some(SignIn::Device { .. } | SignIn::Manual { .. })
            )
    {
        app.sign_in = None;
    } else if let Some(SignIn::Manual { capture, input, .. }) = &mut app.sign_in {
        if key.code == KeyCode::Enter {
            let value = input.text().trim();
            if !value.is_empty() {
                link::complete(api, capture.clone(), value.to_owned(), tx.clone());
                app.sign_in = Some(SignIn::Redeeming);
                app.busy_label = Some("redeeming sign-in".to_owned());
            }
        } else {
            input.edit_document(key);
        }
    }
}

fn handle_overlay_key(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    if matches!(app.overlay, Some(Overlay::Help)) {
        if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
            app.overlay = None;
        }
        return;
    }

    // The May overlay is not a picker: Escape discards, arrows scroll the
    // result's wrapped rows, and `Input` collects the `btw` question in
    // its own composer — the main prompt's editor, minus history.
    if matches!(app.overlay, Some(Overlay::May(_))) {
        handle_may_overlay_key(api, app, bg_tx, key);
        return;
    }

    // The work overlay owns its key table — selection, output paging,
    // confirmations and the task editor live in `may_work::key`.
    if matches!(app.overlay, Some(Overlay::MayWork(_))) {
        handle_may_work_key(api, app, bg_tx, key);
        return;
    }

    // The questions form owns its key table — picks, the private
    // editor and the armed submit live in `may_questions::key`.
    if matches!(app.overlay, Some(Overlay::MayProfiles(_))) {
        handle_may_profiles_key(api, app, bg_tx, key);
        return;
    }

    if matches!(app.overlay, Some(Overlay::MayQuestions(_))) {
        handle_may_questions_key(api, app, bg_tx, key);
        return;
    }

    // The turns panel owns its key table — drafts, attachments and
    // the armed send/remove live in `may_turns::key`.
    if matches!(app.overlay, Some(Overlay::MayTurns(_))) {
        handle_may_turns_key(api, app, bg_tx, key);
        return;
    }

    // The approval detail view answers only its own bound approval —
    // every key is guarded against a switched session or a decided
    // front first.
    if matches!(app.overlay, Some(Overlay::MayApproval(_, _))) {
        handle_may_approval_key(api, app, bg_tx, key);
        return;
    }

    // The `/cloud` surface owns its key table — picks, arms and the
    // link flow live in `cloud::Cloud::key`.
    if matches!(app.overlay, Some(Overlay::Cloud(_))) {
        handle_cloud_key(api, app, bg_tx, key);
        return;
    }

    // `/screen` owns its whole key table — while driving, a keystroke
    // is the machine's, and `Esc` hands the screen back or leaves.
    if matches!(app.overlay, Some(Overlay::Screen(_))) {
        if let Some(Overlay::Screen(screen)) = &mut app.overlay
            && matches!(screen.key(key), crate::tui::screen::Outcome::Close)
        {
            app.overlay = None;
        }
        return;
    }
    if matches!(app.overlay, Some(Overlay::Browser(_))) {
        if let Some(Overlay::Browser(browser)) = &mut app.overlay
            && matches!(browser.key(key), crate::tui::screen::Outcome::Close)
        {
            app.overlay = None;
        }
        return;
    }

    // A confirm answers one question: `Enter` runs its action, `Esc`
    // or `n` leaves it alone.
    if matches!(app.overlay, Some(Overlay::MayConfirm(_))) {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                let Some(Overlay::MayConfirm(confirm)) = app.overlay.take() else {
                    return;
                };
                if app
                    .session
                    .as_ref()
                    .is_none_or(|live| live.id != confirm.session)
                {
                    app.push_warning("the session changed — the confirmation is stale");
                    return;
                }
                open_may_action(api, app, bg_tx, confirm.title, Some(confirm.action));
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                app.overlay = None;
            }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Esc => {
            app.overlay = None;
        }
        KeyCode::Up => with_overlay_picker_mut(app, |p| p.move_up()),
        KeyCode::Down => with_overlay_picker_mut(app, |p| p.move_down()),
        KeyCode::PageUp => with_overlay_picker_mut(app, |p| p.page_up(10)),
        KeyCode::PageDown => with_overlay_picker_mut(app, |p| p.page_down(10)),
        KeyCode::Backspace => with_overlay_picker_mut(app, |p| p.pop_char()),
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            with_overlay_picker_mut(app, |p| p.clear_query());
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            with_overlay_picker_mut(app, |p| p.push_char(ch));
        }
        KeyCode::Enter => {
            let overlay = app.overlay.take();
            if let Some(overlay) = overlay {
                confirm_overlay_selection(api, app, active_follow, bg_tx, overlay);
            }
        }
        _ => {}
    }
}

/// The May overlay's own key table — scrolling, and the `btw` input's
/// editing while it collects.
fn handle_may_overlay_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    let Some(Overlay::May(overlay)) = &mut app.overlay else {
        return;
    };
    match key.code {
        KeyCode::Esc => {
            app.overlay = None;
        }
        KeyCode::Down if overlay.state != MayOverlayState::Input => overlay.scroll_down(1),
        KeyCode::Up if overlay.state != MayOverlayState::Input => overlay.scroll_up(1),
        KeyCode::PageDown if overlay.state != MayOverlayState::Input => overlay.scroll_down(10),
        KeyCode::PageUp if overlay.state != MayOverlayState::Input => overlay.scroll_up(10),
        KeyCode::Left if overlay.state == MayOverlayState::Input => overlay.input.move_left(),
        KeyCode::Right if overlay.state == MayOverlayState::Input => overlay.input.move_right(),
        KeyCode::Home if overlay.state == MayOverlayState::Input => overlay.input.move_home(),
        KeyCode::End if overlay.state == MayOverlayState::Input => overlay.input.move_end(),
        KeyCode::Backspace if overlay.state == MayOverlayState::Input => {
            overlay.input.backspace();
        }
        KeyCode::Delete if overlay.state == MayOverlayState::Input => overlay.input.delete(),
        KeyCode::Char('u')
            if overlay.state == MayOverlayState::Input
                && key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            overlay.input.kill_to_start();
        }
        KeyCode::Char('k')
            if overlay.state == MayOverlayState::Input
                && key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            overlay.input.kill_to_end();
        }
        KeyCode::Char('w')
            if overlay.state == MayOverlayState::Input
                && key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            overlay.input.delete_prev_word();
        }
        KeyCode::Char(ch)
            if overlay.state == MayOverlayState::Input
                && !key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            overlay.input.insert_char(ch);
        }
        KeyCode::Enter if overlay.state == MayOverlayState::Input => {
            let question = overlay.input.take_private().trim().to_owned();
            // An empty line keeps the input open — the overlay stays
            // put and the question is still owed.
            if !question.is_empty() {
                overlay.state = MayOverlayState::Loading;
                spawn_may_action(
                    api.clone(),
                    overlay.session,
                    MayAction::Btw { question },
                    overlay.generation,
                    bg_tx.clone(),
                );
            }
        }
        _ => {}
    }
}

/// The approval detail's key table: scrolls, `Esc` closes, `a`/`d`
/// decide the bound approval — only while that approval is still the
/// live front on the same session. `Enter` never decides.
fn handle_may_approval_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    let (bound, overlay_session) = {
        let Some(Overlay::MayApproval(bound, overlay)) = &app.overlay else {
            return;
        };
        (*bound, overlay.session)
    };
    // A decided approval, a session switch or a rewind made the view
    // stale — close it and swallow the key: nothing of the stale view
    // may reach the new state.
    if app.approval_view_stale(bound, overlay_session) {
        app.overlay = None;
        return;
    }
    let Some(Overlay::MayApproval(_, overlay)) = &mut app.overlay else {
        return;
    };
    match key.code {
        KeyCode::Esc => {
            app.overlay = None;
        }
        KeyCode::Up => overlay.scroll_up(1),
        KeyCode::Down => overlay.scroll_down(1),
        KeyCode::PageUp => overlay.scroll_up(10),
        KeyCode::PageDown => overlay.scroll_down(10),
        KeyCode::Char('a' | 'd') if key.modifiers.is_empty() => {
            let decision = if matches!(key.code, KeyCode::Char('a')) {
                ApprovalDecision::Approved
            } else {
                ApprovalDecision::Denied
            };
            app.overlay = None;
            spawn_approval(api.clone(), bound, decision, bg_tx.clone());
        }
        _ => {}
    }
}

/// The full detail lines the approval view shows — the tool's name and
/// every input field verbatim (multiline scripts kept), or
/// `format_approval`'s headline + detail for the sentence payloads.
fn approval_detail_lines(payload: &flyco_core::wire::ApprovalPayload) -> Vec<String> {
    match payload {
        flyco_core::wire::ApprovalPayload::ToolUse { tool, input } => {
            let mut lines = vec![format!("Tool: {tool}")];
            if let Some(fields) = input.as_object() {
                for (key, value) in fields {
                    let text = match value {
                        serde_json::Value::String(s) => s.clone(),
                        other => serde_json::to_string_pretty(other).unwrap_or_default(),
                    };
                    let mut parts = text.split('\n');
                    if let Some(first) = parts.next() {
                        lines.push(format!("{key}: {first}"));
                    }
                    lines.extend(parts.map(str::to_owned));
                }
            } else {
                lines.push(serde_json::to_string_pretty(input).unwrap_or_default());
            }
            lines
        }
        other => {
            let (headline, detail) = format_approval(other);
            let mut lines = vec![headline];
            lines.extend(detail.split('\n').map(str::to_owned));
            lines
        }
    }
}

/// `F2` — the pending May approval's detail view. Only while a May
/// session is attached with an approval front; the view binds the
/// approval's id so a replacement front never receives its keys.
fn open_approval_detail(app: &mut AppState) {
    let (Some(session), Some(pending)) = (&app.session, app.pending_approval()) else {
        return;
    };
    if session.harness != HarnessKind::May {
        return;
    }
    let id = pending.id;
    let lines = approval_detail_lines(&pending.payload);
    let mut overlay = MayOverlay::new("Approval", session.id, 0, false);
    overlay.lines = lines;
    overlay.state = MayOverlayState::Done;
    overlay.hint = Some(" a Allow   d Deny   ↑/↓ scroll   Esc close ");
    app.overlay = Some(Overlay::MayApproval(id, Box::new(overlay)));
}

fn with_overlay_picker_mut(app: &mut AppState, f: impl FnOnce(&mut dyn PickerControl)) {
    match &mut app.overlay {
        Some(Overlay::Sessions(p) | Overlay::Resume(p)) => f(p),
        Some(Overlay::Models(p)) => f(p),
        Some(Overlay::Providers(p)) => f(p),
        Some(Overlay::LocalSessions(p)) => f(p),
        Some(Overlay::Repos(p)) => f(p),
        Some(Overlay::Machines(p)) => f(p),
        Some(Overlay::LinkAccounts(p)) => f(p),
        Some(Overlay::MayPicker(p, _)) => f(p),
        Some(
            Overlay::May(_)
            | Overlay::MayConfirm(_)
            | Overlay::MayWork(_)
            | Overlay::MayQuestions(_)
            | Overlay::MayProfiles(_)
            | Overlay::MayTurns(_)
            | Overlay::MayApproval(_, _)
            | Overlay::Cloud(_)
            | Overlay::Screen(_)
            | Overlay::Browser(_)
            | Overlay::Help,
        )
        | None => {}
    }
}

trait PickerControl {
    fn move_up(&mut self);
    fn move_down(&mut self);
    fn page_up(&mut self, step: usize);
    fn page_down(&mut self, step: usize);
    fn push_char(&mut self, ch: char);
    fn pop_char(&mut self);
    fn clear_query(&mut self);
}

impl<T> PickerControl for Picker<T> {
    fn move_up(&mut self) {
        Self::move_up(self);
    }
    fn move_down(&mut self) {
        Self::move_down(self);
    }
    fn page_up(&mut self, step: usize) {
        Self::page_up(self, step);
    }
    fn page_down(&mut self, step: usize) {
        Self::page_down(self, step);
    }
    fn push_char(&mut self, ch: char) {
        Self::push_char(self, ch);
    }
    fn pop_char(&mut self) {
        Self::pop_char(self);
    }
    fn clear_query(&mut self) {
        Self::clear_query(self);
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "dispatches every overlay's Enter in one match"
)]
fn confirm_overlay_selection(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    overlay: Overlay,
) {
    match overlay {
        Overlay::Help => {}
        // Enter is handled inside the May overlays themselves; reaching
        // here just puts them back rather than closing empty-handed.
        Overlay::May(overlay) => app.overlay = Some(Overlay::May(overlay)),
        Overlay::MayWork(overlay) => app.overlay = Some(Overlay::MayWork(overlay)),
        Overlay::MayQuestions(overlay) => {
            app.overlay = Some(Overlay::MayQuestions(overlay));
        }
        Overlay::MayProfiles(overlay) => {
            app.overlay = Some(Overlay::MayProfiles(overlay));
        }
        Overlay::MayTurns(overlay) => {
            app.overlay = Some(Overlay::MayTurns(overlay));
        }
        Overlay::MayApproval(id, overlay) => {
            app.overlay = Some(Overlay::MayApproval(id, overlay));
        }
        // `/cloud` owns its key table — Enter never reaches this
        // fallback while the overlay is open.
        Overlay::Cloud(cloud) => app.overlay = Some(Overlay::Cloud(cloud)),
        // `/screen` owns its key table — Enter never reaches this.
        Overlay::Screen(screen) => app.overlay = Some(Overlay::Screen(screen)),
        // `/browser` owns its key table the same way.
        Overlay::Browser(browser) => app.overlay = Some(Overlay::Browser(browser)),

        Overlay::Sessions(mut picker) => {
            if let Some(summary) = picker.take_selected() {
                app.busy_label = Some(format!("attaching to {}…", summary.title));
                let api = api.clone();
                let tx = bg_tx.clone();
                tokio::spawn(async move {
                    match api
                        .get::<SessionDetail>(&format!("/v1/sessions/{}", summary.id))
                        .await
                    {
                        Ok(detail) => spawn_attach(api, detail, true, tx),
                        Err(error) => {
                            let _ = tx.send(BgResult::AttachFailed(error));
                        }
                    }
                });
            }
        }
        Overlay::Resume(mut picker) => {
            if let Some(summary) = picker.take_selected() {
                app.busy_label = Some(format!("resuming {}…", summary.title));
                let api = api.clone();
                let tx = bg_tx.clone();
                tokio::spawn(async move {
                    let res = if summary.state.is_resumable() {
                        api.post::<serde_json::Value, SessionDetail>(
                            &format!("/v1/sessions/{}/resume", summary.id),
                            &serde_json::json!({}),
                        )
                        .await
                    } else {
                        api.get(&format!("/v1/sessions/{}", summary.id)).await
                    };
                    match res {
                        Ok(detail) => spawn_attach(api, detail, true, tx),
                        Err(error) => {
                            let _ = tx.send(BgResult::AttachFailed(error));
                        }
                    }
                });
            }
        }
        Overlay::Models(mut picker) => {
            if let Some(selection) = picker.take_selected() {
                apply_model_selection(api, app, selection, bg_tx);
            }
        }
        Overlay::MayPicker(mut picker, session) => {
            if let Some(pick) = picker.take_selected() {
                apply_may_mode_pick(api, app, pick, session, bg_tx);
            }
        }
        Overlay::MayConfirm(confirm) => {
            app.overlay = Some(Overlay::MayConfirm(confirm));
        }
        Overlay::Providers(mut picker) => {
            if let Some(harness) = picker.take_selected() {
                apply_provider_selection(app, active_follow, harness);
            }
        }
        Overlay::LinkAccounts(mut picker) => {
            if let Some(target) = picker.take_selected() {
                start_link(api, app, target, bg_tx);
            }
        }
        Overlay::LocalSessions(mut picker) => {
            if let Some(local) = picker.take_selected() {
                // A picker survives a lobby change: a May upload from a
                // lobby that no longer asks for one never sends.
                if local.harness == HarnessKind::May
                    && (app.session.is_some()
                        || app.lobby.harness != HarnessKind::May
                        || app.lobby.model_account_id.is_none()
                        || app.lobby.repo.is_none())
                {
                    app.push_warning("the May lobby selection changed — pick again");
                    return;
                }
                start_local_native_resume(api, app, local, bg_tx);
            }
        }
        Overlay::Repos(mut picker) => {
            if let Some(repo) = picker.take_selected() {
                app.lobby.repo = Some(repo.slug.to_string());
                app.lobby.branch = None;
                app.push_notice(format!("repo -> {}", repo.slug));
            }
        }
        Overlay::Machines(mut picker) => {
            if let Some(entry) = picker.take_selected()
                && let Some(account) = entry.account
            {
                let choice = MachineChoice {
                    provider_account: account,
                    machine_type: entry.machine_type.clone(),
                    runtime: entry.runtime,
                    region: entry.region.clone(),
                    spot: entry.pricing.offers_spot() && app.lobby.spot,
                    disk_gib: flyco_core::DEFAULT_DISK_GIB,
                };
                let account_label = app
                    .picker_account_labels
                    .get(&account)
                    .cloned()
                    .unwrap_or_else(|| account.to_string());
                app.lobby.machine_label = Some(format!(
                    "{} ({} on {})",
                    choice.machine_type, choice.region, account_label
                ));
                app.lobby.machine = Some(choice);
                app.unlinked_machine_account = None;
                app.push_notice(format!(
                    "machine -> {} ({} · {})",
                    entry.machine_type, entry.region, account_label
                ));
            }
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "dispatches all main-view keybindings and composer shortcuts in one match"
)]
fn handle_main_key(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    let palette = app.active_palette();
    let palette_open = !palette.is_empty();

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') => {
                if !app.composer.is_empty() {
                    app.composer.clear();
                    app.palette_selected = 0;
                    app.approval_draft = None;
                } else if let Some(session) = &app.session
                    && (session.turn_active
                        || session.active_shell.is_some()
                        || session.state == SessionState::Active)
                {
                    let id = session.id;
                    app.push_notice("interrupting…");
                    spawn_simple_post(
                        api.clone(),
                        format!("/v1/sessions/{id}/interrupt"),
                        "interrupt",
                        bg_tx.clone(),
                    );
                } else {
                    app.push_notice("press Ctrl+Q or type /quit to exit");
                }
                return;
            }
            KeyCode::Char('d') => {
                if !app.composer.is_empty() {
                    app.composer.delete();
                } else if app.session.is_some() {
                    detach_to_lobby(app, active_follow);
                } else {
                    app.should_quit = true;
                }
                return;
            }
            KeyCode::Char('u') => {
                app.composer.kill_to_start();
                app.palette_selected = 0;
                return;
            }
            KeyCode::Char('k') => {
                app.composer.kill_to_end();
                return;
            }
            KeyCode::Char('w') => {
                app.composer.delete_prev_word();
                app.palette_selected = 0;
                return;
            }
            KeyCode::Char('a') => {
                app.composer.move_home();
                return;
            }
            KeyCode::Char('e') => {
                app.composer.move_end();
                return;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Up => {
            if palette_open {
                app.palette_selected = if app.palette_selected == 0 {
                    palette.len() - 1
                } else {
                    app.palette_selected - 1
                };
            } else {
                app.composer.history_prev();
                app.approval_draft = None;
            }
        }
        KeyCode::Down => {
            if palette_open {
                app.palette_selected = (app.palette_selected + 1) % palette.len();
            } else {
                app.composer.history_next();
                app.approval_draft = None;
            }
        }
        KeyCode::Tab => {
            if palette_open {
                let idx = app.palette_selected.min(palette.len() - 1);
                let spec = palette[idx];
                let mut text = spec.name.to_owned();
                if !spec.args.is_empty() {
                    text.push(' ');
                }
                app.composer.set_text(text);
                app.palette_selected = 0;
                app.approval_draft = None;
            }
        }
        KeyCode::PageUp => {
            if app.session.is_some() {
                app.follow_tail = false;
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(10);
            }
        }
        KeyCode::PageDown => {
            if app.session.is_some() {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(10);
                if app.scroll_from_bottom == 0 {
                    app.follow_tail = true;
                }
            }
        }
        KeyCode::End => {
            if app.composer.is_empty() && app.session.is_some() {
                app.follow_tail = true;
                app.scroll_from_bottom = 0;
            } else {
                app.composer.move_end();
            }
        }
        KeyCode::Home => app.composer.move_home(),
        KeyCode::Left => app.composer.move_left(),
        KeyCode::Right => app.composer.move_right(),
        KeyCode::Backspace => {
            app.composer.backspace();
            app.palette_selected = 0;
        }
        KeyCode::Delete => app.composer.delete(),
        KeyCode::Esc => {
            if !app.composer.is_empty() {
                app.composer.clear();
                app.palette_selected = 0;
                app.approval_draft = None;
            }
        }
        KeyCode::Enter => {
            if palette_open {
                let idx = app.palette_selected.min(palette.len() - 1);
                let chosen = palette[idx].command;
                app.composer.clear();
                app.palette_selected = 0;
                app.approval_draft = None;
                execute_slash(api, app, active_follow, bg_tx, chosen, "");
                return;
            }
            // `/btw` collects a private question; the resume verbs name
            // a local conversation; a decision synonym typed under a
            // pending approval — none of them enters the prompt history.
            let bound = app.approval_draft.take();
            let decision = approval_decision(app.composer.text()).is_some()
                && (bound.is_some() || app.pending_approval().is_some());
            let raw = if decision
                || contains_secret_command(app.composer.text())
                || matches!(
                    parse_slash(app.composer.text()),
                    Some((
                        SlashCommand::Btw
                            | SlashCommand::Files
                            | SlashCommand::Bug
                            | SlashCommand::Permission
                            | SlashCommand::Login
                            | SlashCommand::Link
                            | SlashCommand::Config
                            | SlashCommand::Connect
                            | SlashCommand::Cloud
                            | SlashCommand::Screen
                            | SlashCommand::Browser
                            | SlashCommand::Ssh
                            | SlashCommand::Peers
                            | SlashCommand::ResumeMay
                            | SlashCommand::MayResumeCodex
                            | SlashCommand::MayResumeClaude,
                        _,
                    ))
                ) {
                app.composer.take_private()
            } else {
                app.composer.take()
            };
            app.palette_selected = 0;
            submit_line(api, app, active_follow, bg_tx, raw, bound);
        }
        KeyCode::F(2) => open_approval_detail(app),
        KeyCode::Char(ch) => {
            app.bind_approval_draft();
            app.composer.insert_char(ch);
            app.palette_selected = 0;
        }
        _ => {}
    }
}

/// One parser for the decision synonyms — anything else is chat text.
fn approval_decision(text: &str) -> Option<ApprovalDecision> {
    match text.trim().to_ascii_lowercase().as_str() {
        "a" | "allow" | "y" | "yes" => Some(ApprovalDecision::Approved),
        "d" | "deny" | "n" | "no" => Some(ApprovalDecision::Denied),
        _ => None,
    }
}

/// An inline approval decision is bound to the approval the draft
/// began under — it decides only if that approval is still the live
/// front on the same session. A stale binding (decided, replaced or a
/// session switch) discards the keystroke with a notice: nothing spawns
/// and nothing reaches the chat. With no binding and nothing pending it
/// is plain text, not a decision.
fn try_approval_decision(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    trimmed: &str,
    bound: Option<(SessionId, ApprovalId)>,
) -> bool {
    let Some(decision) = approval_decision(trimmed) else {
        return false;
    };
    if let Some((session_id, approval_id)) = bound {
        let still = app
            .session
            .as_ref()
            .is_some_and(|live| live.id == session_id)
            && app.pending_approval().is_some_and(|p| p.id == approval_id);
        if still {
            spawn_approval(api.clone(), approval_id, decision, bg_tx.clone());
        } else {
            app.push_notice("that approval was already decided — nothing was sent");
        }
        return true;
    }
    let Some(pending_id) = app.pending_approval().map(|p| p.id) else {
        return false;
    };
    // May demands a bound draft; the other harnesses keep the direct
    // `a`/`d` against the current front.
    if app
        .session
        .as_ref()
        .is_some_and(|s| s.harness == HarnessKind::May)
    {
        app.push_warning("approval pending — enter `a` to allow, `d` to deny, or a /command");
    } else {
        spawn_approval(api.clone(), pending_id, decision, bg_tx.clone());
    }
    true
}

fn submit_line(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    raw: String,
    bound: Option<(SessionId, ApprovalId)>,
) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }

    if let Some((cmd, args)) = parse_slash(trimmed) {
        execute_slash(api, app, active_follow, bg_tx, cmd, args);
        return;
    }
    if trimmed.starts_with('/') {
        app.push_warning(format!("unknown command `{trimmed}` — type /help"));
        return;
    }

    if try_approval_decision(api, app, bg_tx, trimmed, bound) {
        return;
    }

    // Any other line while an approval is front is a warning, not a
    // chat message.
    if app.pending_approval().is_some() {
        app.push_warning("approval pending — enter `a` to allow, `d` to deny, or a /command");
        return;
    }

    // Shell escape `!cmd` inside an active session.
    if let Some(shell) = trimmed.strip_prefix('!') {
        let cmd = shell.trim();
        let Some(session) = &app.session else {
            app.push_warning("attach or start a session before running `!` shell commands");
            return;
        };
        if !cmd.is_empty() {
            let id = session.id;
            let api = api.clone();
            let tx = bg_tx.clone();
            let command = cmd.to_owned();
            let draft = raw;
            app.busy_label = Some("sending shell command…".to_owned());
            tokio::spawn(async move {
                let result = api
                    .post_json_empty(&format!("/v1/sessions/{id}/shell"), &RunShell { command })
                    .await;
                let _ = tx.send(BgResult::OutboundDone {
                    action: "shell",
                    draft: Some(draft),
                    result,
                });
            });
        }
        return;
    }

    // Plain message: either send to attached session or create a new cloud session from lobby!
    if let Some(session) = &app.session {
        let id = session.id;
        let api = api.clone();
        let tx = bg_tx.clone();
        let text = trimmed.to_owned();
        let draft = raw;
        app.follow_tail = true;
        app.scroll_from_bottom = 0;
        app.busy_label = Some("sending message…".to_owned());
        tokio::spawn(async move {
            let result = api
                .post_json_empty(
                    &format!("/v1/sessions/{id}/messages"),
                    &SendMessage { text },
                )
                .await;
            let _ = tx.send(BgResult::OutboundDone {
                action: "message",
                draft: Some(draft),
                result,
            });
        });
    } else {
        create_session_from_lobby(api, app, trimmed.to_owned(), bg_tx);
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "dispatches every slash command's trigger in one match"
)]
fn execute_slash(
    api: &Api,
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    cmd: SlashCommand,
    args: &str,
) {
    // A May-only verb typed out by hand is refused before it can open a
    // picker, a confirmation, or an action — the palette's filter is a
    // courtesy, this is the boundary.
    if cmd.may_only()
        && !app
            .session
            .as_ref()
            .is_some_and(|session| session.harness == HarnessKind::May)
    {
        app.push_warning(format!("{} runs only on a May session", cmd.spec().name));
        return;
    }
    match cmd {
        SlashCommand::Sessions => trigger_sessions_picker(api, app, bg_tx),
        SlashCommand::Resume => trigger_resume_picker(api, app, bg_tx),
        SlashCommand::Model => trigger_model_picker(api, app, args, bg_tx),
        SlashCommand::Provider => trigger_provider_switch(app, active_follow, args),
        SlashCommand::Link | SlashCommand::Login => trigger_link(api, app, cmd, args, bg_tx),
        SlashCommand::ResumeCodex => {
            trigger_local_resume(api, app, HarnessKind::Codex, args, bg_tx);
        }
        SlashCommand::ResumeClaude => {
            trigger_local_resume(api, app, HarnessKind::ClaudeCode, args, bg_tx);
        }
        SlashCommand::ResumeAgy => {
            trigger_local_resume(api, app, HarnessKind::Antigravity, args, bg_tx);
        }
        SlashCommand::ResumeDevin => {
            trigger_local_resume(api, app, HarnessKind::Devin, args, bg_tx);
        }
        SlashCommand::ResumeMay => trigger_may_local_resume(app, args, bg_tx),
        SlashCommand::MayResumeCodex => {
            trigger_may_import(app, args, local_sessions::MayImportSource::Codex, bg_tx);
        }
        SlashCommand::MayResumeClaude => {
            trigger_may_import(app, args, local_sessions::MayImportSource::Claude, bg_tx);
        }
        SlashCommand::Repo => trigger_repo_picker(api, app, args, bg_tx),
        SlashCommand::Machine => trigger_machine_picker(api, app, bg_tx),
        // `/cloud` rides the same gate the pickers do — the May lobby
        // picks its account and machine here, an attached May session
        // manages the one it is on; other harnesses get their own
        // surfaces.
        SlashCommand::Cloud => {
            if matches!(app.active_harness(), HarnessKind::May) {
                trigger_cloud(api, app, bg_tx);
            } else {
                app.push_warning("/cloud is for May lobbies and sessions");
            }
        }
        // `/screen` belongs to the session, not the harness — desktop is
        // a session capability every harness can carry.
        SlashCommand::Screen => {
            if let Some(session) = &app.session {
                let mut screen =
                    crate::tui::screen::Screen::new(session.id, session.computer_use, api.clone());
                if session.machine_connected == Some(false) {
                    screen.on_event(&ClientEvent::MachineConnection { connected: false });
                } else if let Some(status) = session.desktop_status {
                    screen.desktop_state(status);
                }
                app.overlay = Some(Overlay::Screen(Box::new(screen)));
            } else {
                app.push_warning("not attached to a session");
            }
        }
        // `/browser` is May-only — the relay exists only on a May
        // session, and it takes no arguments.
        SlashCommand::Browser => {
            if !args.is_empty() {
                app.push_warning("/browser takes no arguments");
                return;
            }
            match &app.session {
                // An active session is the only one the relay drives.
                Some(session) if session.state == SessionState::Active => {
                    let mut browser = crate::tui::browser::Browser::new(session.id, api.clone());
                    if session.machine_connected == Some(false) {
                        browser.on_event(&ClientEvent::MachineConnection { connected: false });
                    }
                    app.overlay = Some(Overlay::Browser(Box::new(browser)));
                }
                Some(_) => app.push_warning("the session is not active"),
                None => app.push_warning("not attached to a session"),
            }
        }
        SlashCommand::Budget => apply_budget(api, app, args, bg_tx),
        SlashCommand::New | SlashCommand::Detach => detach_to_lobby(app, active_follow),
        SlashCommand::Interrupt => {
            if let Some(session) = &app.session {
                let id = session.id;
                app.push_notice("interrupting…");
                spawn_simple_post(
                    api.clone(),
                    format!("/v1/sessions/{id}/interrupt"),
                    "interrupt",
                    bg_tx.clone(),
                );
            } else {
                app.push_warning("not attached to a session");
            }
        }
        SlashCommand::Compact => {
            if matches!(app.active_harness(), HarnessKind::May) {
                let focus = args.trim().to_owned();
                open_may_action(
                    api,
                    app,
                    bg_tx,
                    "Compact",
                    Some(MayAction::Compact {
                        focus: (!focus.is_empty()).then_some(focus),
                    }),
                );
            } else if let Some(session) = &app.session {
                let id = session.id;
                app.push_notice("requesting compaction…");
                spawn_simple_post(
                    api.clone(),
                    format!("/v1/sessions/{id}/compact"),
                    "compact",
                    bg_tx.clone(),
                );
            } else {
                app.push_warning("not attached to a session");
            }
        }
        SlashCommand::Context => {
            // `/context` is the window breakdown on every harness — for
            // May it is a typed action, so the breakdown is reachable
            // before the session reports any of its own; `/context dump`
            // is May's export of the assembled context to a file.
            if matches!(app.active_harness(), HarnessKind::May) {
                if args.trim() == "dump" {
                    open_may_action(
                        api,
                        app,
                        bg_tx,
                        "Context dump",
                        Some(MayAction::ContextDump),
                    );
                } else {
                    open_may_action(api, app, bg_tx, "Context", Some(MayAction::Context));
                }
            } else if let Some(session) = &app.session {
                let id = session.id;
                spawn_simple_post(
                    api.clone(),
                    format!("/v1/sessions/{id}/context"),
                    "context",
                    bg_tx.clone(),
                );
            } else {
                app.push_warning("not attached to a session");
            }
        }
        SlashCommand::Btw => {
            // With a question it goes straight away; without one the
            // overlay itself collects it — both paths reach the same
            // private answer.
            let question = args.trim().to_owned();
            open_may_action(
                api,
                app,
                bg_tx,
                "Side question",
                if question.is_empty() {
                    None
                } else {
                    Some(MayAction::Btw { question })
                },
            );
        }
        SlashCommand::Progress => {
            open_may_action(api, app, bg_tx, "Progress", Some(MayAction::Progress));
        }
        SlashCommand::Recap => {
            open_may_action(api, app, bg_tx, "Recap", Some(MayAction::Recap));
        }
        SlashCommand::Usage => {
            open_may_action(api, app, bg_tx, "Usage", Some(MayAction::Usage));
        }
        SlashCommand::Effort => trigger_effort(api, app, args, bg_tx),
        SlashCommand::Plan => trigger_plan(api, app, args, bg_tx),
        SlashCommand::Orchestrator => trigger_orchestrator(api, app, args, bg_tx),
        SlashCommand::Fusion => trigger_fusion(api, app, args, bg_tx),
        SlashCommand::Truman => trigger_truman(api, app, args, bg_tx),
        SlashCommand::Memory => {
            if args.trim() == "off" {
                let session = app.session.as_ref().expect("may-only command").id;
                app.overlay = Some(Overlay::MayConfirm(MayConfirm {
                    title: "Memory",
                    prompt: "Turn memory off for the rest of this session? This cannot be undone.",
                    action: MayAction::DisableMemory,
                    session,
                }));
            } else {
                app.push_warning("usage: /memory off");
            }
        }
        SlashCommand::Yolo => {
            if args.trim() == "off" {
                open_may_action(
                    api,
                    app,
                    bg_tx,
                    "Unattended approvals",
                    Some(MayAction::SetYolo { enabled: false }),
                );
            } else {
                // Enabling unattended approvals is flyco's boundary,
                // not a confirmation: May grants them without asking,
                // so the session is told why there is no switch.
                app.push_notice(
                    "unattended approvals are managed by flyco — this session always asks"
                        .to_owned(),
                );
            }
        }
        SlashCommand::Modes => {
            open_may_action(api, app, bg_tx, "Modes", Some(MayAction::Modes));
        }
        SlashCommand::Jobs => open_may_work(api, app, bg_tx, WorkView::Jobs),
        SlashCommand::Questions => open_may_questions(api, app, bg_tx),
        SlashCommand::Profiles
        | SlashCommand::Files
        | SlashCommand::Bug
        | SlashCommand::Permission
        | SlashCommand::Secret
        | SlashCommand::ImportClaude
        | SlashCommand::ImportCodex
        | SlashCommand::Sleep
        | SlashCommand::Schedules
        | SlashCommand::Bots
        | SlashCommand::Ssh
        | SlashCommand::Peers
        | SlashCommand::Mcp
        | SlashCommand::Connect
        | SlashCommand::Config => {
            open_may_profiles(api, app, bg_tx, cmd, args);
        }
        SlashCommand::Queue => {
            open_may_turns(
                api,
                app,
                bg_tx,
                TurnView::Queue,
                args,
                flyco_core::may::MayDelivery::Queue,
            );
        }
        SlashCommand::Steer => {
            open_may_turns(
                api,
                app,
                bg_tx,
                TurnView::Queue,
                args,
                flyco_core::may::MayDelivery::Steer,
            );
        }
        SlashCommand::History | SlashCommand::Rewind => {
            open_may_turns(
                api,
                app,
                bg_tx,
                TurnView::History,
                "",
                flyco_core::may::MayDelivery::Queue,
            );
        }
        SlashCommand::Tasks => open_may_work(api, app, bg_tx, WorkView::Tasks),
        SlashCommand::Repositories => {
            open_may_work(api, app, bg_tx, WorkView::Repositories);
        }
        SlashCommand::Swarm => open_may_work(api, app, bg_tx, WorkView::Swarm),
        SlashCommand::Status => push_status_summary(app),
        SlashCommand::Help => {
            app.overlay = Some(Overlay::Help);
        }
        SlashCommand::Quit => {
            app.should_quit = true;
        }
    }
}

fn start_link(
    api: &Api,
    app: &mut AppState,
    target: LinkTarget,
    tx: &mpsc::UnboundedSender<BgResult>,
) {
    app.sign_in = Some(SignIn::Starting);
    app.busy_label = Some(format!("starting {} sign-in…", target.label()));
    link::start(api, target, tx.clone());
}

/// `/link` and May's model-only `/login` share the account flow.
fn trigger_link(
    api: &Api,
    app: &mut AppState,
    cmd: SlashCommand,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    if app.sign_in.is_some() {
        app.push_warning("sign-in already in progress");
        return;
    }
    let targets = LinkTarget::ALL
        .into_iter()
        .filter(|target| cmd != SlashCommand::Login || target.model_provider().is_some());
    if !args.trim().is_empty() {
        match LinkTarget::parse(args)
            .filter(|target| targets.clone().any(|allowed| allowed == *target))
        {
            Some(target) => {
                start_link(api, app, target, bg_tx);
            }
            None => app.push_warning(format!(
                "choose an account: {}",
                targets
                    .map(super::link::LinkTarget::slug)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
        return;
    }
    let entries = targets
        .map(|target| {
            let linked = link::is_linked(target, &app.harness_accounts, &app.model_accounts);
            PickerEntry {
                value: target,
                badge: if linked.is_some() {
                    "LINKED"
                } else {
                    "UNLINKED"
                }
                .to_owned(),
                primary: target.label().to_owned(),
                secondary: linked.unwrap_or_else(|| "not linked".to_owned()),
                trailing: target.slug().to_owned(),
                search_extra: format!("{} {}", target.label(), target.slug()),
            }
        })
        .collect();
    app.overlay = Some(Overlay::LinkAccounts(Picker::new(
        if cmd == SlashCommand::Login {
            "Model provider sign-in"
        } else {
            "Link an account"
        },
        entries,
        args,
        "nothing to link",
    )));
}

/// Re-reads both account lists after a link changes them.
fn refresh_accounts(api: &Api, bg_tx: &mpsc::UnboundedSender<BgResult>) {
    let api = api.clone();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        let (harness_accounts, model_accounts) = tokio::join!(
            api.get::<Vec<HarnessAccountView>>("/v1/harness-accounts"),
            api.get::<Vec<ModelAccountView>>("/v1/model-accounts"),
        );
        let _ = tx.send(BgResult::AccountsRefreshed {
            harness_accounts,
            model_accounts,
        });
    });
}

fn trigger_sessions_picker(api: &Api, app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgResult>) {
    app.busy_label = Some("loading active sessions…".to_owned());
    let api = api.clone();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        let result = api.get::<Vec<SessionSummary>>("/v1/sessions").await;
        let _ = tx.send(BgResult::ActiveSessions(result));
    });
}

fn trigger_resume_picker(api: &Api, app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgResult>) {
    app.busy_label = Some("loading inactive sessions…".to_owned());
    let api = api.clone();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        let result = api.get::<Vec<SessionSummary>>("/v1/sessions").await;
        let _ = tx.send(BgResult::InactiveSessions(result));
    });
}

fn trigger_model_picker(
    api: &Api,
    app: &mut AppState,
    query: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    // A session running on a model account is fixed at creation —
    // except May's, whose gateway serves the bound account's catalog
    // and whose session PATCH moves the model live.
    if app
        .session
        .as_ref()
        .is_some_and(|s| s.model_account.is_some() && s.harness != HarnessKind::May)
    {
        app.push_warning("This session's model is fixed. Use /new to choose another model.");
        return;
    }
    let harness = app.active_harness();
    let session = app.session.as_ref().map(|s| s.id);
    app.busy_label = Some("loading models…".to_owned());
    let api = api.clone();
    let tx = bg_tx.clone();
    let query = query.trim().to_owned();
    tokio::spawn(async move {
        // Both lists, fresh — a link finished since the startup cache
        // fills either side of the picker.
        let (harness_accounts, model_accounts) = tokio::join!(
            api.get::<Vec<HarnessAccountView>>("/v1/harness-accounts"),
            api.get::<Vec<ModelAccountView>>("/v1/model-accounts"),
        );
        let _ = tx.send(BgResult::ModelsLoaded {
            harness,
            session,
            query,
            harness_accounts,
            model_accounts,
        });
    });
}

fn trigger_provider_switch(
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    args: &str,
) {
    if !args.is_empty() {
        let parsed = match args.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude_code" | "claude-code" => Some(HarnessKind::ClaudeCode),
            "codex" => Some(HarnessKind::Codex),
            "devin" => Some(HarnessKind::Devin),
            "agy" | "antigravity" => Some(HarnessKind::Antigravity),
            "may" => Some(HarnessKind::May),
            _ => None,
        };
        if let Some(harness) = parsed {
            apply_provider_selection(app, active_follow, harness);
            return;
        }
    }
    let current = app.active_harness();
    let all = [
        (HarnessKind::ClaudeCode, "Claude Code"),
        (HarnessKind::Codex, "Codex"),
        (HarnessKind::Devin, "Devin"),
        (HarnessKind::Antigravity, "Antigravity"),
        (HarnessKind::May, "May"),
    ];
    let entries = all
        .into_iter()
        .map(|(harness, display)| {
            // May has no native account row — what links it is a model
            // account whose gateway admits it.
            let gateway_linked =
                flyco_core::GatewayHarness::for_harness(harness).is_some_and(|gateway| {
                    app.model_accounts
                        .iter()
                        .any(|a| a.harnesses.contains(&gateway))
                });
            let linked = app.harness_accounts.iter().find(|a| a.harness == harness);
            let badge = if harness == HarnessKind::May {
                if gateway_linked { "LINKED" } else { "UNLINKED" }.to_owned()
            } else if linked.is_some_and(|a| a.model_account_id.is_some()) {
                "CHATGPT".to_owned()
            } else if linked.is_some() {
                "LINKED".to_owned()
            } else {
                "UNLINKED".to_owned()
            };
            let secondary = if harness == HarnessKind::May {
                let account = flyco_core::GatewayHarness::May;
                let names: Vec<_> = app
                    .model_accounts
                    .iter()
                    .filter(|a| a.harnesses.contains(&account))
                    .map(|a| a.label.clone())
                    .collect();
                if names.is_empty() {
                    "not linked".to_owned()
                } else {
                    names.join(", ")
                }
            } else {
                linked.map_or_else(
                    || "not linked".to_owned(),
                    |a| format!("{} ({} models)", a.label, a.models.len()),
                )
            };
            PickerEntry {
                value: harness,
                primary: if harness == current {
                    format!("{display} (current)")
                } else {
                    display.to_owned()
                },
                secondary,
                badge,
                trailing: harness_label(harness).to_owned(),
                search_extra: format!("{display} {}", harness_label(harness)),
            }
        })
        .collect();
    app.overlay = Some(Overlay::Providers(Picker::new(
        "Harnesses (/provider)",
        entries,
        args,
        "No harnesses available",
    )));
}

fn trigger_repo_picker(
    api: &Api,
    app: &mut AppState,
    query: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    app.busy_label = Some("loading repositories…".to_owned());
    let api = api.clone();
    let tx = bg_tx.clone();
    let query = query.trim().to_owned();
    tokio::spawn(async move {
        let result = api.get::<Vec<RepoSummary>>("/v1/github/repos").await;
        let _ = tx.send(BgResult::ReposLoaded { query, result });
    });
}

fn remember_cloud_wait(app: &mut AppState, reply: &cloud::Reply) {
    if let cloud::Reply::Failed {
        wait: Some(wait), ..
    } = reply
    {
        let until = std::time::Instant::now() + *wait;
        app.cloud_cooldown_until =
            Some(app.cloud_cooldown_until.map_or(until, |old| old.max(until)));
    }
}

/// The control plane's named wait for cloud requests — remaining
/// seconds, when one is still running. Kept on the app so a reopen
/// can't retry inside the cooldown.
fn cloud_cooldown(app: &AppState) -> Option<u64> {
    let deadline = app.cloud_cooldown_until?;
    let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
    Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0))
}

fn trigger_machine_picker(api: &Api, app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgResult>) {
    if let Some(wait) = cloud_cooldown(app) {
        app.push_notice(format!(
            "the control plane asked us to wait {wait}s — the machine controls wait"
        ));
        return;
    }
    app.busy_label = Some("loading machine catalog…".to_owned());
    let api = api.clone();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        // The three reads are independent — the catalog, the linked
        // accounts the rows name, and flyco's default — so they go out
        // together and a refusal surfaces instead of silently degrading.
        let (catalog, linked, default) = tokio::join!(
            api.get::<MachineCatalog>("/v1/machines/catalog"),
            api.get::<Vec<ProviderAccountView>>("/v1/providers"),
            api.get::<MachineDefault>("/v1/machines/default"),
        );
        // flyco's default is optional — an owner with nothing
        // deployable still picks by hand; other refusals surface.
        let default = match default {
            Ok(default) => Ok(Some(default)),
            Err(error) => match crate::tui::cloud::problem_type(&error).as_deref() {
                Some("no-deployable-linux-machine" | "catalog-not-ready") => Ok(None),
                _ => Err(error),
            },
        };
        let _ = tx.send(BgResult::MachinesLoaded(catalog.and_then(|c| {
            default.and_then(|d| linked.map(|linked| (c, d, linked)))
        })));
    });
}

/// Opens `/cloud` — the lobby's account + machine pick or the attached
/// session's machine — and asks for its first read.
fn trigger_cloud(api: &Api, app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgResult>) {
    if let Some(wait) = cloud_cooldown(app) {
        app.push_notice(format!(
            "the control plane asked us to wait {wait}s — the machine controls wait"
        ));
        return;
    }
    let session = app.session.as_ref().map(|s| s.id);
    app.overlay = Some(Overlay::Cloud(Box::new(Cloud::new(session, 0))));
    cloud_dispatch(
        app,
        bg_tx,
        session,
        cloud::Pending::Read,
        cloud_read(api.clone(), session),
    );
}

/// Sends one `/cloud` request: bumps the generation so only its reply
/// can land, records the abort on the overlay, and turns a refusal
/// into the surface's fixed line.
fn cloud_dispatch(
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    session: Option<SessionId>,
    pending: cloud::Pending,
    work: impl std::future::Future<Output = Outcome<cloud::Reply>> + Send + 'static,
) {
    app.may_generation += 1;
    let generation = app.may_generation;
    if let Some(Overlay::Cloud(cloud)) = &mut app.overlay {
        cloud.set_generation(generation);
        // A fresh ask answers the state — yesterday's notice is not it.
        cloud.clear_notice();
    }
    let tx = bg_tx.clone();
    let handle = tokio::spawn(async move {
        let reply = match work.await {
            Ok(reply) => reply,
            Err(error) => cloud::failure_reply(&error),
        };
        let _ = tx.send(BgResult::CloudReply {
            session,
            generation,
            reply,
        });
    });
    if let Some(Overlay::Cloud(cloud)) = &mut app.overlay {
        cloud.set_pending(pending, handle.abort_handle());
    }
}

/// The surface's read — the lobby's accounts + Codespaces catalog, or
/// the session's machine and the types it may resize into.
async fn cloud_read(api: Api, session: Option<SessionId>) -> Outcome<cloud::Reply> {
    match session {
        None => {
            let (accounts, catalog) = tokio::join!(
                api.get::<Vec<ProviderAccountView>>("/v1/providers"),
                api.get::<MachineCatalog>("/v1/machines/catalog?provider=codespaces"),
            );
            Ok(cloud::Reply::Lobby {
                accounts: accounts?,
                catalog: catalog?,
            })
        }
        Some(session) => {
            let path = format!("/v1/sessions/{session}/machine");
            let view: MachineView = api.get(&path).await?;
            if view.session != session {
                return Err(Failure::problem(
                    Exit::Problem,
                    "the machine answer was not this session's",
                ));
            }
            // The resize set is the catalog scoped to the machine's own
            // axes — provider, account, region, runtime — as the resize
            // route reads it. A failed read is a failure, not an empty
            // list.
            let catalog = api
                .get::<MachineCatalog>(&cloud::catalog_query(&view))
                .await?;
            Ok(cloud::Reply::Machine {
                catalog: cloud::resize_entries(&catalog.entries, &view),
                view: Box::new(view),
            })
        }
    }
}

/// Runs the armed machine write: re-read the machine, refuse any
/// binding or state that moved since the arm, recheck the offered
/// resize, then POST.
async fn cloud_act(
    api: Api,
    session: SessionId,
    expected: Box<MachineView>,
    action: cloud::MachineAction,
) -> Outcome<cloud::Reply> {
    let path = format!("/v1/sessions/{session}/machine");
    let before: MachineView = api.get(&path).await?;
    if before != *expected {
        return Ok(cloud::Reply::Failed {
            line: "the machine moved since the review — re-open /cloud",
            wait: None,
        });
    }
    if let cloud::MachineAction::Resize(entry) = &action {
        // The offered entry must still be exactly what the review
        // named — type, price and billing minimum.
        let catalog = api
            .get::<MachineCatalog>(&cloud::catalog_query(&before))
            .await?;
        if !cloud::resize_entries(&catalog.entries, &before).contains(entry.as_ref()) {
            return Ok(cloud::Reply::Failed {
                line: "that size is no longer offered — re-open /cloud",
                wait: None,
            });
        }
    }
    match &action {
        cloud::MachineAction::Start => {
            api.post_json_empty(&format!("{path}/start"), &serde_json::json!({}))
                .await?;
        }
        cloud::MachineAction::Stop => {
            api.post_json_empty(&format!("{path}/stop"), &serde_json::json!({}))
                .await?;
        }
        cloud::MachineAction::Resize(entry) => {
            api.post_json_empty(
                &format!("{path}/resize"),
                &flyco_core::ResizeMachine {
                    machine_type: entry.machine_type.clone(),
                },
            )
            .await?;
        }
    }
    let after: MachineView = api.get(&path).await?;
    // The answer must be this session's machine on the same axes — a
    // foreign view is refused, not shown.
    if after.session != session
        || after.id != expected.id
        || after.provider_account != expected.provider_account
        || after.spec.provider != expected.spec.provider
        || after.spec.region != expected.spec.region
        || after.spec.runtime != expected.spec.runtime
    {
        return Ok(cloud::Reply::Failed {
            line: "the machine answer was not this session's",
            wait: None,
        });
    }
    Ok(cloud::Reply::Acted(Box::new(after)))
}

/// The link ask: direct, or — when GitHub's scope is missing — the
/// Flyco page where the user widens it. The URL is the API's origin, so
/// dev answers the dev server and never a hardcoded host.
async fn cloud_link(api: Api) -> Outcome<cloud::Reply> {
    match api
        .post::<serde_json::Value, ProviderAccountView>(
            "/v1/providers/codespaces/link",
            &serde_json::json!({}),
        )
        .await
    {
        Ok(_account) => Ok(cloud::Reply::Linked),
        Err(error) if error.retry_after.is_none() && cloud::is_scope_missing(&error) => {
            let url = api.base().origin().ascii_serialization();
            Ok(cloud::Reply::Consent(format!("{url}/connect/compute")))
        }
        Err(error) => Err(error),
    }
}

/// `DELETE /v1/providers/{id}` — the lobby re-reads after it lands.
async fn cloud_unlink(api: Api, account: ProviderAccountId) -> Outcome<cloud::Reply> {
    api.delete(&format!("/v1/providers/{account}"))
        .await
        .map(|()| cloud::Reply::Unlinked(account))
}

/// The `/cloud` key table — the overlay decides, the app dispatches.
fn handle_cloud_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    let Some(Overlay::Cloud(cloud)) = &mut app.overlay else {
        return;
    };
    let outcome = cloud.key(key);
    let session = cloud.session();
    match outcome {
        cloud::Outcome::None => {}
        cloud::Outcome::Close => app.overlay = None,
        cloud::Outcome::Refresh => {
            cloud_dispatch(
                app,
                bg_tx,
                session,
                cloud::Pending::Read,
                cloud_read(api.clone(), session),
            );
        }
        cloud::Outcome::Choose(choice, account_label) => {
            if let Some(mut choice) = choice {
                // Spot is asked for only where the entry offers it —
                // and still respects the lobby's own preference.
                choice.spot = choice.spot && app.lobby.spot;
                let account_label =
                    account_label.unwrap_or_else(|| choice.provider_account.to_string());
                app.lobby.machine_label = Some(format!(
                    "{} ({} on {})",
                    choice.machine_type, choice.region, account_label
                ));
                let notice = format!("machine -> {} ({})", choice.machine_type, choice.region);
                app.lobby.machine = Some(*choice);
                app.push_notice(notice);
            } else {
                app.lobby.machine = None;
                app.lobby.machine_label = None;
                app.push_notice("machine -> auto");
            }
            app.unlinked_machine_account = None;
            app.overlay = None;
        }
        cloud::Outcome::Act { expected, action } => {
            let Some(session) = session else {
                return;
            };
            cloud_dispatch(
                app,
                bg_tx,
                Some(session),
                cloud::Pending::Act,
                cloud_act(api.clone(), session, expected, action),
            );
        }
        cloud::Outcome::Link => {
            cloud_dispatch(
                app,
                bg_tx,
                session,
                cloud::Pending::Link,
                cloud_link(api.clone()),
            );
        }
        cloud::Outcome::Unlink(account) => {
            cloud_dispatch(
                app,
                bg_tx,
                session,
                cloud::Pending::Unlink,
                cloud_unlink(api.clone(), account),
            );
        }
    }
}

fn trigger_local_resume(
    api: &Api,
    app: &mut AppState,
    harness: HarnessKind,
    query: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let query = query.trim().to_owned();
    if !query.is_empty() && std::path::Path::new(&query).is_file() {
        app.busy_label = Some(format!(
            "resolving local {} session…",
            harness_label(harness)
        ));
        let api = api.clone();
        let tx = bg_tx.clone();
        let lobby = app.lobby.clone();
        tokio::spawn(async move {
            match local_sessions::resolve_query(harness, &query).await {
                Ok(local) => run_local_resume_upload(api, local, lobby, tx).await,
                Err(error) => {
                    let _ = tx.send(BgResult::AttachFailed(error));
                }
            }
        });
        return;
    }

    app.busy_label = Some(format!(
        "scanning local {} sessions…",
        harness_label(harness)
    ));
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        let result = local_sessions::discover(harness, None).await;
        let _ = tx.send(BgResult::LocalDiscovered {
            harness,
            may_import: None,
            query,
            result,
        });
    });
}

/// `/resume-may` — lobby-gated local May resume: a May lobby selection,
/// the model account it bills to and the repository it runs against all
/// must be chosen first; the source itself is always picked, never a
/// path and never auto-resumed off a single match.
/// The May lobby gate both local-resume triggers share — pushes the
/// matching warning when a piece is missing.
fn may_lobby_ready(app: &mut AppState) -> bool {
    if app.unlinked_machine_account.is_some() {
        app.push_warning("pick the machine again — /cloud or /machine");
        return false;
    }
    if app.session.is_some() || app.lobby.harness != HarnessKind::May {
        app.push_warning("select the `may` harness first with `/provider may`");
        return false;
    }
    if app.lobby.model_account_id.is_none() {
        app.push_warning("May needs a model account — pick one with `/model`");
        return false;
    }
    if app.lobby.repo.is_none() {
        app.push_warning("pick the repository the session resumes onto with `/repo`");
        return false;
    }
    true
}

fn trigger_may_local_resume(
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    // The command is a lobby verb — a picker left open across a switch
    // re-checks this gate at confirmation.
    if !may_lobby_ready(app) {
        return;
    }
    app.busy_label = Some("scanning local May sessions…".to_owned());
    let tx = bg_tx.clone();
    let query = args.trim().to_owned();
    tokio::spawn(async move {
        let result = local_sessions::discover(HarnessKind::May, None).await;
        let _ = tx.send(BgResult::LocalDiscovered {
            harness: HarnessKind::May,
            may_import: None,
            query,
            result,
        });
    });
}

/// `/may-resume-codex` and `/may-resume-claude` — the same May lobby
/// gates as a native resume, then a picker over foreign transcripts:
/// a `.jsonl` path resolves to itself, a query filters the discovered
/// list, and Enter is the only submit — never automatic.
fn trigger_may_import(
    app: &mut AppState,
    args: &str,
    source: local_sessions::MayImportSource,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    if !may_lobby_ready(app) {
        return;
    }
    app.busy_label = Some(format!("scanning local {} transcripts…", source.label()));
    let tx = bg_tx.clone();
    let query = args.trim().to_owned();
    tokio::spawn(async move {
        let result = local_sessions::may_import::candidates(source, query).await;
        let (query, result) = result.map_or_else(
            |error| (String::new(), Err(error)),
            |(query, sessions)| (query, Ok(sessions)),
        );
        let _ = tx.send(BgResult::LocalDiscovered {
            harness: HarnessKind::May,
            may_import: Some(source),
            query,
            result,
        });
    });
}

fn start_local_native_resume(
    api: &Api,
    app: &mut AppState,
    local: LocalSession,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    if app.unlinked_machine_account.is_some() {
        app.push_warning("pick the machine again — /cloud or /machine");
        return;
    }
    app.busy_label = Some(format!(
        "uploading {} session {}…",
        harness_label(local.harness),
        local.session_id
    ));
    let api = api.clone();
    let lobby = app.lobby.clone();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        run_local_resume_upload(api, local, lobby, tx).await;
    });
}

async fn run_local_resume_upload(
    api: Api,
    local: LocalSession,
    lobby: LobbyConfig,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    // May's transcript carries no local patch — its repo is the
    // lobby's selection, never the source's own checkout.
    let local_repo = if local.harness == HarnessKind::May {
        None
    } else {
        let probe_dir = local
            .cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        local_sessions::try_local_repo(&probe_dir, lobby.repo.as_deref(), lobby.branch.as_deref())
            .await
    };

    let mut spec = SessionSpec {
        budget: Some(lobby.budget),
        env: lobby.env.clone(),
        permission_mode: lobby.permission_mode,
        on_demand: !lobby.spot,
        model_account_id: (local.harness == HarnessKind::May)
            .then_some(lobby.model_account_id)
            .flatten(),
        ..SessionSpec::default()
    };
    if let Some(repo) = &lobby.repo {
        spec.repo.push(repo.clone());
    }
    spec.branch = lobby.branch.clone();
    if let Some(machine) = &lobby.machine {
        spec.account = Some(machine.provider_account.to_string());
        spec.machine = Some(machine.machine_type.clone());
        spec.region = Some(machine.region.clone());
        spec.runtime = Some(machine.runtime);
        spec.disk = Some(machine.disk_gib);
        spec.on_demand = !machine.spot;
    }
    if lobby.harness == local.harness
        && let Some(model) = &lobby.model
    {
        spec.model = Some(model.model.clone());
        spec.effort = model.effort.clone();
    }

    if spec.repo.is_empty() && local_repo.is_none() {
        let _ = tx.send(BgResult::AttachFailed(Failure::usage(
            "could not infer a GitHub repository for that local session — pick one with `/repo` first",
        )));
        return;
    }

    match local_sessions::resume_to_cloud(&api, &local, local_repo.as_ref(), spec, None, false)
        .await
    {
        Ok(detail) => spawn_attach(api, detail, false, tx),
        Err(error) => {
            let _ = tx.send(BgResult::AttachFailed(error));
        }
    }
}

fn create_session_from_lobby(
    api: &Api,
    app: &mut AppState,
    prompt: String,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    if app.unlinked_machine_account.is_some() {
        app.push_warning("pick the machine again — /cloud or /machine");
        app.composer.set_text(prompt);
        return;
    }
    let Some(repo) = app.lobby.repo.clone() else {
        app.push_warning("select a repository first with `/repo`");
        app.composer.set_text(prompt);
        return;
    };
    let lobby = app.lobby.clone();
    let api = api.clone();
    let tx = bg_tx.clone();
    app.busy_label = Some(format!(
        "creating {} session on {repo}…",
        harness_label(lobby.harness)
    ));
    tokio::spawn(async move {
        // Native credentials may have changed in the web app since startup.
        // A gateway selection is validated against its own account on create.
        if lobby.model_account_id.is_none() {
            let accounts = api
                .get::<Vec<HarnessAccountView>>("/v1/harness-accounts")
                .await;
            let refusal = match accounts {
                Err(error) => Some(error.text),
                Ok(rows) if rows.iter().any(|row| row.harness == lobby.harness) => None,
                Ok(_) => {
                    let action = match lobby.harness {
                        HarnessKind::ClaudeCode => "use /link claude or choose a model in /model",
                        HarnessKind::Codex => "use /link chatgpt or choose a model in /model",
                        HarnessKind::Devin => "use /link devin",
                        HarnessKind::Antigravity => "use /link agy",
                        HarnessKind::Pi | HarnessKind::May => {
                            "choose a ChatGPT or Grok model in /model"
                        }
                    };
                    Some(format!("{}: {action}", harness_label(lobby.harness)))
                }
            };
            if let Some(reason) = refusal {
                let _ = tx.send(BgResult::LaunchRefused { reason, prompt });
                return;
            }
        }
        let request = CreateSession {
            prompt,
            harness: lobby.harness,
            repos: vec![RepoSelection {
                repo,
                branch: lobby.branch,
            }],
            budget_limit: lobby.budget,
            machine: lobby.machine,
            spot: lobby.spot,
            model: lobby.model,
            permission_mode: lobby.permission_mode,
            model_account_id: lobby.model_account_id,
            source: None,
        };
        match api
            .post::<CreateSession, SessionDetail>("/v1/sessions", &request)
            .await
        {
            Ok(detail) => {
                if let Err(error) =
                    crate::session::set_env(&api, &detail.summary.id, &lobby.env).await
                {
                    let _ = tx.send(BgResult::AttachFailed(error));
                    return;
                }
                spawn_attach(api, detail, false, tx);
            }
            Err(error) => {
                let _ = tx.send(BgResult::AttachFailed(error));
            }
        }
    });
}

fn apply_model_selection(
    api: &Api,
    app: &mut AppState,
    selection: ModelSelection,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let choice = ModelChoice {
        model: selection.model,
        effort: selection.effort,
    };
    if let Some(session) = &app.session {
        let session_id = session.id;
        app.busy_label = Some(format!(
            "switching model to {}…",
            format_model_choice(&choice)
        ));
        let api = api.clone();
        let tx = bg_tx.clone();
        tokio::spawn(async move {
            let result = api
                .patch::<UpdateSession, SessionDetail>(
                    &format!("/v1/sessions/{session_id}"),
                    &UpdateSession {
                        title: None,
                        budget_limit: None,
                        model: Some(choice),
                        permission_mode: None,
                        computer_use: None,
                    },
                )
                .await;
            let _ = tx.send(BgResult::ModelUpdated { session_id, result });
        });
    } else {
        let label = format_model_choice(&choice);
        app.lobby.model = Some(choice);
        app.lobby.model_account_id = selection.account;
        let backing = if selection.account.is_some() {
            " (model account)"
        } else {
            ""
        };
        app.push_notice(format!("lobby model -> {label}{backing}"));
    }
}

fn apply_provider_selection(
    app: &mut AppState,
    active_follow: &mut Option<(SessionId, Follow<'_>)>,
    harness: HarnessKind,
) {
    let was_attached_other = app.session.as_ref().is_some_and(|s| s.harness != harness);
    app.lobby.harness = harness;
    // May runs no permission mode — the next session spec carries none.
    if harness == HarnessKind::May {
        app.lobby.permission_mode = None;
    }
    // A model-account pick survives a harness switch only while the account
    // can drive the harness it landed on.
    if let Some(account_id) = app.lobby.model_account_id {
        let compatible = flyco_core::GatewayHarness::for_harness(harness).is_some_and(|gateway| {
            app.model_accounts
                .iter()
                .any(|a| a.id == account_id && a.harnesses.contains(&gateway))
        });
        if !compatible {
            app.lobby.model_account_id = None;
            app.lobby.model = None;
        }
    }
    let models = models_for_harness(&app.harness_accounts, harness);
    // A `ChatGPT` pick that names the account Codex's own row projects
    // is the same grant either way — switching to Codex normalizes it to
    // the native pick, as long as the model the pick carried is one the
    // native catalog also serves.
    if harness == HarnessKind::Codex
        && let Some(account_id) = app.lobby.model_account_id
    {
        let projected = app
            .harness_accounts
            .iter()
            .find(|a| a.harness == harness)
            .and_then(|a| a.model_account_id);
        if projected == Some(account_id)
            && app
                .lobby
                .model
                .as_ref()
                .is_none_or(|choice| models.iter().any(|m| m.id == choice.model))
        {
            app.lobby.model_account_id = None;
        }
    }
    // A native pick belongs to the harness it was made for: switching
    // leaves a model the new harness cannot run behind rather than
    // carrying it.
    if app.lobby.model_account_id.is_none()
        && app
            .lobby
            .model
            .as_ref()
            .is_some_and(|choice| !models.iter().any(|m| m.id == choice.model))
    {
        app.lobby.model = None;
    }
    if app.lobby.model.is_none() {
        app.lobby.model = (!models.is_empty()).then(|| ModelChoice::default_of(&models));
    }
    if was_attached_other {
        *active_follow = None;
        abort_may_timeline(app);
        app.session = None;
        app.follow_tail = true;
        app.scroll_from_bottom = 0;
        app.push_notice(format!(
            "detached to lobby — harness switched to {}",
            harness_label(harness)
        ));
    } else {
        app.push_notice(format!("harness -> {}", harness_label(harness)));
    }
}

fn apply_budget(
    api: &Api,
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        app.push_warning("usage: /budget <usd> (e.g. /budget 15)");
        return;
    }
    let usd = match crate::cli::parse_usd(trimmed) {
        Ok(usd) => usd,
        Err(msg) => {
            app.push_error(msg);
            return;
        }
    };
    if let Some(session) = &app.session {
        let session_id = session.id;
        app.busy_label = Some(format!("updating budget to {usd}…"));
        let api = api.clone();
        let tx = bg_tx.clone();
        tokio::spawn(async move {
            let result = api
                .patch::<UpdateSession, SessionDetail>(
                    &format!("/v1/sessions/{session_id}"),
                    &UpdateSession {
                        title: None,
                        budget_limit: Some(usd),
                        model: None,
                        permission_mode: None,
                        computer_use: None,
                    },
                )
                .await;
            let _ = tx.send(BgResult::BudgetUpdated { session_id, result });
        });
    } else {
        app.lobby.budget = usd;
        app.push_notice(format!("lobby budget -> {usd}"));
    }
}

fn detach_to_lobby(app: &mut AppState, active_follow: &mut Option<(SessionId, Follow<'_>)>) {
    *active_follow = None;
    abort_may_timeline(app);
    // The screen and browser belong to the session they opened on —
    // detach ends them both.
    if matches!(app.overlay, Some(Overlay::Screen(_) | Overlay::Browser(_))) {
        app.overlay = None;
    }
    if let Some(old) = app.session.take() {
        app.follow_tail = true;
        app.scroll_from_bottom = 0;
        app.push_notice(format!(
            "detached from {} (still running in cloud — `/sessions` re-attaches)",
            old.id
        ));
    }
}

fn push_status_summary(app: &mut AppState) {
    let storage_info = app.storage_usage.map_or_else(
        || "unknown".to_owned(),
        |usage| {
            format!(
                "{}/{}",
                crate::discover::format_bytes(usage.used_bytes),
                crate::discover::format_bytes(usage.quota_bytes)
            )
        },
    );
    if let Some(session) = &app.session {
        let swarm_info = session.latest_swarm.as_ref().map_or_else(
            || "none".to_owned(),
            |s| {
                format!(
                    "{} members, {} messages",
                    s.members.len(),
                    session.swarm_message_count
                )
            },
        );
        let summary = format!(
            "session {}  harness={}  model={}  state={:?}  budget={}/{}  storage={storage_info}  swarm={swarm_info}",
            session.id,
            harness_label(session.harness),
            format_model_choice(&session.model),
            session.state,
            session.budget.spent,
            session.budget.limit
        );
        app.push_notice(summary);
    } else {
        let summary = format!(
            "lobby  harness={}  model={}  repo={}  budget={}  storage={storage_info}",
            harness_label(app.lobby.harness),
            app.lobby
                .model
                .as_ref()
                .map_or_else(|| "default".to_owned(), format_model_choice),
            app.lobby.repo.as_deref().unwrap_or("(unset)"),
            app.lobby.budget
        );
        app.push_notice(summary);
    }
}

/// Opens the private May overlay and fires the action, unless the
/// session is not attached or is not May — the two ways a May command
/// on the wrong session says so rather than timing out.
fn open_may_action(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    title: &'static str,
    action: Option<MayAction>,
) {
    let Some(session) = &app.session else {
        app.push_warning("not attached to a session");
        return;
    };
    if !matches!(session.harness, HarnessKind::May) {
        app.push_warning("May actions exist only on May sessions");
        return;
    }
    let session = session.id;
    app.may_generation += 1;
    let generation = app.may_generation;
    app.overlay = Some(Overlay::May(Box::new(MayOverlay::new(
        title,
        session,
        generation,
        action.is_none(),
    ))));
    if let Some(action) = action {
        spawn_may_action(api.clone(), session, action, generation, bg_tx.clone());
    }
}

/// The held request behind the overlay — one `POST /v1/sessions/{id}/may`
/// that the control plane answers with the daemon's typed reply.
fn spawn_may_action(
    api: Api,
    session: SessionId,
    action: MayAction,
    generation: u64,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    tokio::spawn(async move {
        let result = api
            .post::<_, MayReply>(&format!("/v1/sessions/{session}/may"), &action)
            .await;
        let _ = tx.send(BgResult::MayReply {
            session,
            generation,
            result,
        });
    });
}

/// The retained-history read behind a `may_rewound` marker — its own
/// generation so a newer marker replaces it and no overlay's action
/// cancels it. A `first` page the turns panel already answered is the
/// newest page: the walk continues under it, never asks for it twice.
fn spawn_may_timeline(
    api: Api,
    app: &mut AppState,
    session: SessionId,
    prompts: u64,
    first: Option<MayReply>,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    // A newer marker's read supersedes whatever is in flight.
    if let Some(handle) = app.may_timeline_abort.take() {
        handle.abort();
    }
    if let Some(session_live) = &mut app.session
        && session_live.id == session
    {
        session_live.may_rewind_prompts = Some(prompts);
    }
    app.may_timeline_generation += 1;
    let generation = app.may_timeline_generation;
    app.may_timeline_loading = true;
    let tx = bg_tx.clone();
    let handle = tokio::spawn(async move {
        let result = match first {
            Some(page) => {
                crate::tui::may_timeline::retained_from(&api, session, prompts, page).await
            }
            None => crate::tui::may_timeline::retained(&api, session, prompts).await,
        };
        let _ = tx.send(BgResult::MayTimeline {
            session,
            generation,
            result,
        });
    });
    app.may_timeline_abort = Some(handle.abort_handle());
}

/// Drops the in-flight retained read and its pending flag — the
/// session it belonged to is gone or the splice already landed.
fn abort_may_timeline(app: &mut AppState) {
    if let Some(handle) = app.may_timeline_abort.take() {
        handle.abort();
    }
    app.may_timeline_loading = false;
    app.may_timeline_generation += 1;
    // The wait a refusal named survives resets — a marker inside it
    // still asks for nothing; only the seeding receipt is owned by a
    // read's lifecycle.
    app.may_timeline_retry_generation = None;
}

/// The shared read cooldown — a `429` on the retained read cools the
/// History panel's reads too (same action route, same budget), and the
/// panel's own `cooldown_until` covers the reverse direction.
fn may_timeline_cooling(app: &AppState) -> bool {
    app.may_timeline_retry_after
        .is_some_and(|until| std::time::Instant::now() < until)
}

/// The retained read a marker owes, gated: May session, prompts above
/// zero, its `Retry-After` slept out.
fn maybe_spawn_may_timeline(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    first: Option<MayReply>,
) {
    let Some(session) = &app.session else { return };
    let id = session.id;
    let Some(prompts) = session.may_rewind_prompts else {
        return;
    };
    if prompts == 0 {
        // A cut to nothing splices nothing — the boundary stands and
        // the tail is already the whole of it; a previous marker's read
        // lands on nobody.
        abort_may_timeline(app);
        if let Some(session) = &mut app.session {
            session.may_rewind_boundary = None;
            session.may_rewind_prompts = None;
        }
        return;
    }
    if may_timeline_cooling(app) {
        return;
    }
    spawn_may_timeline(api.clone(), app, id, prompts, first, bg_tx);
}

/// Opens a May work view and fires its first read — same gates as
/// [`open_may_action`]: attached, May, session-bound.
fn open_may_work(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    view: WorkView,
) {
    let Some(session) = &app.session else {
        app.push_warning("not attached to a session");
        return;
    };
    if !matches!(session.harness, HarnessKind::May) {
        app.push_warning("May actions exist only on May sessions");
        return;
    }
    let session = session.id;
    app.may_generation += 1;
    let generation = app.may_generation;
    app.overlay = Some(Overlay::MayWork(Box::new(MayWorkOverlay::new(
        view, session, generation,
    ))));
    spawn_may_action(
        api.clone(),
        session,
        match view {
            WorkView::Jobs => MayAction::Background,
            WorkView::Tasks => MayAction::Tasks,
            WorkView::Repositories => MayAction::Repositories,
            WorkView::Swarm => MayAction::Swarm,
        },
        generation,
        bg_tx.clone(),
    );
}

/// Opens the questions form and fires its first read — the same gates
/// as [`open_may_work`]: attached, May, session-bound.
fn open_may_questions(api: &Api, app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgResult>) {
    let Some(session) = &app.session else {
        app.push_warning("not attached to a session");
        return;
    };
    if !matches!(session.harness, HarnessKind::May) {
        app.push_warning("May actions exist only on May sessions");
        return;
    }
    let session = session.id;
    app.may_generation += 1;
    let generation = app.may_generation;
    app.overlay = Some(Overlay::MayQuestions(Box::new(MayQuestionsOverlay::new(
        session, generation,
    ))));
    spawn_may_action(
        api.clone(),
        session,
        MayAction::Questions,
        generation,
        bg_tx.clone(),
    );
}

/// Opens `/profile` — May-only, fires the first `Profiles` read of the
/// session's own profile.
fn open_may_profiles(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    cmd: SlashCommand,
    args: &str,
) {
    let Some(session) = &app.session else {
        app.push_warning("not attached to a session");
        return;
    };
    if !matches!(session.harness, HarnessKind::May) {
        app.push_warning("May actions exist only on May sessions");
        return;
    }
    let session = session.id;
    app.may_generation += 1;
    let generation = app.may_generation;
    let mut overlay = MayProfilesOverlay::new(session, generation);
    match cmd {
        SlashCommand::Files => overlay.open_tool(super::may_library::first_page(), ""),
        SlashCommand::Bug => overlay.open_tool(MayWorkspaceRequest::Diagnostics, ""),
        SlashCommand::Secret => overlay.open_tool(MayWorkspaceRequest::Secrets, args),
        SlashCommand::ImportClaude => overlay.open_tool(
            MayWorkspaceRequest::Rules {
                source: flyco_core::may::MayRulesSource::Claude,
            },
            "",
        ),
        SlashCommand::ImportCodex => overlay.open_tool(
            MayWorkspaceRequest::Rules {
                source: flyco_core::may::MayRulesSource::Codex,
            },
            "",
        ),
        SlashCommand::Sleep => overlay.open_tool(MayWorkspaceRequest::Sleep, args),
        SlashCommand::Schedules => overlay.open_tool(MayWorkspaceRequest::Schedules, ""),
        SlashCommand::Bots => overlay.open_tool(MayWorkspaceRequest::Bots { selected: None }, ""),
        SlashCommand::Ssh => overlay.open_tool(MayWorkspaceRequest::Ssh, ""),
        SlashCommand::Peers => overlay.open_tool(MayWorkspaceRequest::Peers, ""),
        SlashCommand::Permission => {
            overlay.open_tool(MayWorkspaceRequest::Access { repo: None }, "");
        }
        SlashCommand::Config => overlay.open_tool(MayWorkspaceRequest::Settings, ""),
        SlashCommand::Connect => overlay.open_tool(MayWorkspaceRequest::Acp, args),
        SlashCommand::Mcp => overlay.open_tool(MayWorkspaceRequest::Mcp, ""),
        _ => {}
    }
    let action = overlay.refresh_action();
    app.overlay = Some(Overlay::MayProfiles(Box::new(overlay)));
    // A 429 on the shared read budget holds this open too — the
    // overlay opens already failed, `R` retries after the wait.
    if may_timeline_cooling(app) {
        let wait = app
            .may_timeline_retry_after
            .map(|until| until.saturating_duration_since(std::time::Instant::now()));
        if let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay {
            overlay.fail("the profiles read is cooling down", wait);
        }
        return;
    }
    spawn_may_action(api.clone(), session, action, generation, bg_tx.clone());
}

/// The profiles overlay's keys — bound to the session that opened it.
fn handle_may_profiles_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    // Read before the overlay's mutable borrow.
    let cooling = may_timeline_cooling(app);
    let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay else {
        return;
    };
    // The surface is bound to the session that opened it — after a
    // switch its keys are dead, never another session's.
    if app.session.as_ref().map(|s| s.id) != Some(overlay.session) {
        return;
    }
    let session = overlay.session;
    let action = match crate::tui::may_profiles::key(overlay, key) {
        ProfilesOutcome::None => return,
        ProfilesOutcome::Close => {
            app.overlay = None;
            return;
        }
        ProfilesOutcome::Load(profile) => MayAction::Profiles { profile },
        ProfilesOutcome::Workspace(request) => MayAction::Workspace { request },
        ProfilesOutcome::SaveFile(save) => {
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            let tx = bg_tx.clone();
            tokio::spawn(async move {
                let result = save.write().await;
                let _ = tx.send(BgResult::LibrarySaved {
                    session,
                    generation,
                    result,
                });
            });
            return;
        }
        ProfilesOutcome::Registry(request) => {
            if cooling {
                overlay.fail("the control plane asked us to wait", None);
                return;
            }
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            let tx = bg_tx.clone();
            let client = api.clone();
            tokio::spawn(async move {
                let result = request.run(&client).await;
                let _ = tx.send(BgResult::Registry {
                    session,
                    generation,
                    result,
                });
            });
            return;
        }
        ProfilesOutcome::Edit(change) => {
            let Some(view) = overlay.view() else { return };
            MayAction::EditProfiles {
                profile: view.selected.clone(),
                revision: view.revision.clone(),
                change,
            }
        }
    };
    if cooling {
        overlay.fail("the profiles read is cooling down", None);
        return;
    }
    app.may_generation += 1;
    overlay.generation = app.may_generation;
    overlay.loading = true;
    spawn_may_action(
        api.clone(),
        session,
        action,
        overlay.generation,
        bg_tx.clone(),
    );
}

/// Opens the turns panel — `/queue` for the pending queue and drafts,
/// `/history` for the stored conversation — and fires its first read.
/// `prefill` seeds a draft when the slash carried text (`/queue hi`,
/// `/steer go`).
fn open_may_turns(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    view: TurnView,
    prefill: &str,
    mode: flyco_core::may::MayDelivery,
) {
    let Some(session) = &app.session else {
        app.push_warning("not attached to a session");
        return;
    };
    if !matches!(session.harness, HarnessKind::May) {
        app.push_warning("May actions exist only on May sessions");
        return;
    }
    let session = session.id;
    app.may_generation += 1;
    let generation = app.may_generation;
    let mut overlay = MayTurnsOverlay::new(session, generation, view);
    if view == TurnView::Queue && !prefill.trim().is_empty() {
        overlay.prefill(mode, prefill.trim());
    }
    // Only a user-triggered latest History read may seed a pending
    // splice — its generation is the receipt.
    if view == TurnView::History {
        app.may_timeline_retry_generation = Some(generation);
    }
    app.overlay = Some(Overlay::MayTurns(Box::new(overlay)));
    if view == TurnView::History && may_timeline_cooling(app) {
        // The retained read's Retry-After holds this read too.
        let wait = app
            .may_timeline_retry_after
            .map(|u| u.saturating_duration_since(std::time::Instant::now()));
        if let Some(Overlay::MayTurns(overlay)) = &mut app.overlay {
            overlay.fail("the history read is cooling down", wait);
        }
        return;
    }
    spawn_may_action(
        api.clone(),
        session,
        match view {
            TurnView::Queue => MayAction::Queue,
            TurnView::History => MayAction::History { before: None },
        },
        generation,
        bg_tx.clone(),
    );
}

/// The turns panel's keys — `may_turns::key` maps them, the outcome
/// drives the overlay, fires the action or starts a file read.
#[expect(
    clippy::too_many_lines,
    reason = "each outcome's dispatch is a row — the table reads whole"
)]
fn handle_may_turns_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    // Read the shared cooldown before borrowing the panel.
    let timeline_cooling = may_timeline_cooling(app);
    let timeline_wait = app
        .may_timeline_retry_after
        .map(|u| u.saturating_duration_since(std::time::Instant::now()));
    let Some(Overlay::MayTurns(overlay)) = &mut app.overlay else {
        return;
    };
    // The panel is bound to the session that opened it — after a
    // switch its keys are dead, never another session's.
    if app.session.as_ref().map(|s| s.id) != Some(overlay.session) {
        return;
    }
    let session = overlay.session;
    match crate::tui::may_turns::key(overlay, key) {
        TurnsOutcome::None => {}
        TurnsOutcome::Close => {
            app.overlay = None;
        }
        TurnsOutcome::Refresh => {
            if overlay.cooling_down() {
                return;
            }
            if overlay.view == TurnView::History && timeline_cooling {
                overlay.fail("the history read is cooling down", timeline_wait);
                return;
            }
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            // Only a manual latest History read may seed a pending
            // splice — its generation is the receipt.
            if overlay.view == TurnView::History {
                app.may_timeline_retry_generation = Some(generation);
            }
            spawn_may_action(
                api.clone(),
                session,
                match overlay {
                    overlay if overlay.view == TurnView::History => {
                        MayAction::History { before: None }
                    }
                    _ => MayAction::Queue,
                },
                generation,
                bg_tx.clone(),
            );
        }
        TurnsOutcome::Older => {
            let Some(before) = overlay.older_cursor() else {
                return;
            };
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            spawn_may_action(
                api.clone(),
                session,
                MayAction::History {
                    before: Some(before),
                },
                generation,
                bg_tx.clone(),
            );
        }
        TurnsOutcome::Send(action)
        | TurnsOutcome::Remove(action)
        | TurnsOutcome::SetArchived(action)
        | TurnsOutcome::Rewind(action) => {
            if overlay.cooling_down() {
                return;
            }
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            spawn_may_action(api.clone(), session, action, generation, bg_tx.clone());
        }
        TurnsOutcome::PickUpload { path } => {
            // Read the file off the main loop — regular files only,
            // bounded: the size check precedes the open and the read
            // stops at the wire ceiling plus one.
            let tx = bg_tx.clone();
            let panel_id = overlay.panel_id;
            tokio::spawn(async move {
                let name = std::path::Path::new(&path)
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                let limit = crate::tui::may_turns::MAX_UPLOAD_BYTES;
                let result = match tokio::fs::metadata(&path).await {
                    Ok(meta) if !meta.is_file() => Err(format!("`{name}` is not a regular file")),
                    Ok(meta) if meta.len() > limit => Err(format!(
                        "`{name}` is over the upload ceiling — the wire pays base64"
                    )),
                    Ok(_) => match tokio::fs::File::open(&path).await {
                        Ok(file) => {
                            use tokio::io::AsyncReadExt;
                            let mut bytes = Vec::new();
                            match file.take(limit + 1).read_to_end(&mut bytes).await {
                                Ok(_) if bytes.len() as u64 > limit => {
                                    Err(format!("`{name}` is over the upload ceiling"))
                                }
                                Ok(_) => Ok(bytes),
                                Err(error) => Err(format!("could not read `{name}`: {error}")),
                            }
                        }
                        Err(error) => Err(format!("could not read `{name}`: {error}")),
                    },
                    Err(error) => Err(format!("could not read `{name}`: {error}")),
                };
                let _ = tx.send(BgResult::TurnUpload {
                    session,
                    panel_id,
                    name,
                    result,
                });
            });
        }
    }
}

/// The work overlay's keys — `may_work::key` maps them, the outcome
/// drives the overlay or fires the action.
fn handle_may_work_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: crossterm::event::KeyEvent,
) {
    let Some(Overlay::MayWork(overlay)) = &mut app.overlay else {
        return;
    };
    // The panel is bound to the session that opened it — after a
    // session switch its keys are dead, never another session's.
    if app.session.as_ref().map(|s| s.id) != Some(overlay.session) {
        return;
    }
    match crate::tui::may_work::key(overlay, key) {
        WorkKeyOutcome::None => {}
        WorkKeyOutcome::Close => {
            app.overlay = None;
        }
        // A `429`'s cooldown swallows the fire — the request never
        // leaves, the panel stays as it was.
        WorkKeyOutcome::Refresh | WorkKeyOutcome::Action(_) if overlay.cooling_down() => {}
        WorkKeyOutcome::Refresh => {
            let session = overlay.session;
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            overlay.failure = None;
            spawn_may_action(
                api.clone(),
                session,
                overlay.refresh_action(),
                generation,
                bg_tx.clone(),
            );
        }
        WorkKeyOutcome::Action(action) => {
            let session = overlay.session;
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            spawn_may_action(api.clone(), session, action, generation, bg_tx.clone());
        }
    }
}

/// The questions form's keys — `may_questions::key` maps them, the
/// outcome drives the overlay or fires the private action.
fn handle_may_questions_key(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    key: KeyEvent,
) {
    let Some(Overlay::MayQuestions(overlay)) = &mut app.overlay else {
        return;
    };
    // The form is bound to the session that opened it — after a switch
    // its keys are dead, never another session's.
    if app.session.as_ref().map(|s| s.id) != Some(overlay.session) {
        return;
    }
    let session = overlay.session;
    match crate::tui::may_questions::key(overlay, key) {
        QuestionsOutcome::None => {}
        QuestionsOutcome::Close => {
            app.overlay = None;
        }
        QuestionsOutcome::Refresh => {
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            overlay.loading = true;
            spawn_may_action(
                api.clone(),
                session,
                MayAction::Questions,
                generation,
                bg_tx.clone(),
            );
        }
        QuestionsOutcome::Submit(action) => {
            app.may_generation += 1;
            let generation = app.may_generation;
            overlay.generation = generation;
            spawn_may_action(api.clone(), session, action, generation, bg_tx.clone());
        }
    }
}

fn spawn_simple_post(
    api: Api,
    path: String,
    action: &'static str,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    tokio::spawn(async move {
        let result = api.post_json_empty(&path, &serde_json::json!({})).await;
        let _ = tx.send(BgResult::OutboundDone {
            action,
            draft: None,
            result,
        });
    });
}

fn spawn_approval(
    api: Api,
    id: ApprovalId,
    decision: ApprovalDecision,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    tokio::spawn(async move {
        let result = api
            .post_json_empty(
                &format!("/v1/approvals/{id}/decision"),
                &DecideApproval { decision },
            )
            .await;
        let _ = tx.send(BgResult::OutboundDone {
            action: "approval",
            draft: None,
            result,
        });
    });
}

/// Native harness-model rows for the picker, in the harness account's own
/// order.
fn model_entries(
    models: &[ModelOption],
    account: Option<flyco_core::ModelAccountId>,
    badge: Option<&str>,
) -> Vec<PickerEntry<ModelSelection>> {
    models
        .iter()
        .map(|m| PickerEntry {
            value: ModelSelection {
                model: m.id.clone(),
                effort: m.default_effort.clone(),
                account,
            },
            badge: badge.map_or_else(
                || if m.is_default { "DEFAULT" } else { "MODEL" }.to_owned(),
                str::to_owned,
            ),
            primary: m.id.clone(),
            secondary: m.label.clone(),
            trailing: m.default_effort.clone().unwrap_or_default(),
            search_extra: format!("{} {}", m.id, m.label),
        })
        .collect()
}

/// The `/model` entries for `harness`: its own credential's models first,
/// then every compatible model account's — minus the account the harness
/// row already projects. A projected Codex row *is* that model account:
/// listing it again under the gateway section would offer the same grant
/// twice, and the native pick keeps the direct path.
fn model_picker_entries(
    harness_accounts: &[HarnessAccountView],
    model_accounts: &[ModelAccountView],
    harness: HarnessKind,
) -> Vec<PickerEntry<ModelSelection>> {
    let projected = harness_accounts
        .iter()
        .find(|a| a.harness == harness)
        .and_then(|a| a.model_account_id);
    let models = models_for_harness(harness_accounts, harness);
    let mut entries = model_entries(&models, None, projected.map(|_| "CHATGPT"));
    // Gateway picks: every model a linked ChatGPT/Grok account offers this
    // harness, billed to that subscription rather than the harness's own
    // credential. The projected account's rows are filtered per model, not
    // per account: a model only its catalog knows — newer than the
    // native row's — is still a pick; a model both offer is the native
    // row alone, the same grant never listed twice.
    if let Some(gateway) = flyco_core::GatewayHarness::for_harness(harness) {
        for account in model_accounts
            .iter()
            .filter(|a| a.harnesses.contains(&gateway))
        {
            let product = match account.provider {
                flyco_core::ModelProvider::OpenAi => "CHATGPT",
                flyco_core::ModelProvider::Xai => "GROK",
            };
            entries.extend(
                model_entries(&account.models, Some(account.id), Some(product))
                    .into_iter()
                    .filter(|entry| {
                        Some(account.id) != projected
                            || !models.iter().any(|m| m.id == entry.value.model)
                    })
                    .map(|mut entry| {
                        entry.search_extra = format!("{} {}", entry.search_extra, account.label);
                        entry
                    }),
            );
        }
    }
    entries
}

fn models_for_harness(accounts: &[HarnessAccountView], harness: HarnessKind) -> Vec<ModelOption> {
    if let Some(account) = accounts.iter().find(|a| a.harness == harness)
        && !account.models.is_empty()
    {
        return account.models.clone();
    }
    flyco_core::builtin_models(harness)
}

/// The bound account's model catalog for the attached May session —
/// every mode verb that names a model checks against it, exactly as the
/// API does.
fn bound_may_catalog(app: &AppState) -> Vec<ModelOption> {
    app.session
        .as_ref()
        .and_then(|session| session.model_account)
        .and_then(|account| {
            app.model_accounts
                .iter()
                .find(|entry| entry.id == account)
                .map(|entry| entry.models.clone())
        })
        .unwrap_or_default()
}

/// `/effort [level]` — the session's own model at another effort,
/// applied through the same session PATCH `/model` takes.
fn trigger_effort(
    api: &Api,
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let Some(session) = &app.session else {
        app.push_warning("not attached to a session");
        return;
    };
    let account = session.model_account;
    let current = session.model.model.clone();
    let efforts = bound_may_catalog(app)
        .into_iter()
        .find(|option| option.id == current)
        .map_or_default(|option| option.efforts);
    if efforts.is_empty() {
        app.push_warning(format!("`{current}` accepts no effort setting"));
        return;
    }
    let apply = |effort: String| ModelSelection {
        model: current.clone(),
        effort: Some(effort),
        account,
    };
    let query = args.trim();
    if !query.is_empty() {
        if efforts.iter().any(|level| level == query) {
            apply_model_selection(api, app, apply(query.to_owned()), bg_tx);
        } else {
            app.push_warning(format!("`{query}` is not an effort `{current}` accepts"));
        }
        return;
    }
    let current_effort = session.model.effort.clone();
    let entries = efforts
        .into_iter()
        .map(|level| PickerEntry {
            value: MayModePick::Effort(level.clone()),
            badge: if current_effort.as_deref() == Some(level.as_str()) {
                "CURRENT".to_owned()
            } else {
                "EFFORT".to_owned()
            },
            primary: level.clone(),
            secondary: String::new(),
            trailing: String::new(),
            search_extra: level,
        })
        .collect();
    may_picker(
        app,
        format!("Effort — {current}"),
        entries,
        "No effort levels for this model",
    );
}

/// `/plan [disabled|draft|approved]` — direct with an argument, a picker
/// without one.
fn trigger_plan(
    api: &Api,
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let query = args.trim().to_ascii_lowercase();
    if !query.is_empty() {
        let plan = match query.as_str() {
            "off" | "disabled" => Some(MayPlan::Disabled),
            "draft" => Some(MayPlan::Draft),
            "approved" | "on" => Some(MayPlan::Approved),
            _ => None,
        };
        match plan {
            Some(plan) => {
                open_may_action(api, app, bg_tx, "Plan", Some(MayAction::SetPlan { plan }));
            }
            None => app.push_warning("usage: /plan [disabled|draft|approved]"),
        }
        return;
    }
    let current = app
        .session
        .as_ref()
        .and_then(|s| s.may_modes.as_ref())
        .map(|m| m.plan);
    let entries = [
        (MayPlan::Disabled, "disabled", "Planning off"),
        (MayPlan::Draft, "draft", "Draft a plan"),
        (MayPlan::Approved, "approved", "Plan approved"),
    ]
    .into_iter()
    .map(|(plan, name, label)| PickerEntry {
        value: MayModePick::Plan(plan),
        badge: if current == Some(plan) {
            "CURRENT".to_owned()
        } else {
            "PLAN".to_owned()
        },
        primary: name.to_owned(),
        secondary: label.to_owned(),
        trailing: String::new(),
        search_extra: name.to_owned(),
    })
    .collect();
    may_picker(app, "Plan", entries, "No plan states");
}

/// `/orchestrator [off]` — direct execution; `off` returns to standard.
fn trigger_orchestrator(
    api: &Api,
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let execution = match args.trim() {
        "" => Some(MayExecution::Orchestrator),
        "off" | "standard" => Some(MayExecution::Standard),
        _ => None,
    };
    match execution {
        Some(execution) => {
            open_may_action(
                api,
                app,
                bg_tx,
                "Orchestrator",
                Some(MayAction::SetExecution { execution }),
            );
        }
        None => app.push_warning("usage: /orchestrator [off]"),
    }
}

/// `/fusion [model|off]` — `off` returns to standard; a model or the
/// picker pairs the session with a sidekick on it.
fn trigger_fusion(
    api: &Api,
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let query = args.trim();
    if query == "off" || query == "standard" {
        open_may_action(
            api,
            app,
            bg_tx,
            "Fusion",
            Some(MayAction::SetExecution {
                execution: MayExecution::Standard,
            }),
        );
        return;
    }
    let catalog = bound_may_catalog(app);
    if catalog.is_empty() {
        app.push_warning("the bound account's model list is not loaded — try /model first");
        return;
    }
    if !query.is_empty() {
        if catalog.iter().any(|option| option.id == query) {
            open_may_action(
                api,
                app,
                bg_tx,
                "Fusion",
                Some(MayAction::SetExecution {
                    execution: MayExecution::Fusion {
                        sidekick_model: format!("flyco::{query}"),
                    },
                }),
            );
        } else {
            app.push_warning(format!("`{query}` is not a model this session may run"));
        }
        return;
    }
    let current = app
        .session
        .as_ref()
        .and_then(|s| s.may_modes.as_ref())
        .and_then(|modes| match &modes.execution {
            MayExecution::Fusion { sidekick_model } => {
                Some(sidekick_model.trim_start_matches("flyco::").to_owned())
            }
            _ => None,
        });
    let entries = catalog
        .into_iter()
        .map(|option| PickerEntry {
            value: MayModePick::Execution(MayExecution::Fusion {
                sidekick_model: format!("flyco::{}", option.id),
            }),
            badge: if current.as_deref() == Some(option.id.as_str()) {
                "CURRENT".to_owned()
            } else {
                "FUSION".to_owned()
            },
            primary: option.id.clone(),
            secondary: option.label.clone(),
            trailing: String::new(),
            search_extra: format!("{} {}", option.id, option.label),
        })
        .collect();
    may_picker(
        app,
        "Fusion sidekick model (/fusion off to leave)",
        entries,
        "No models the bound account offers",
    );
}

/// `/truman <prompt>|model|effort|off` — the simulator's premise, its
/// model or effort through pickers, `off` clears it.
fn trigger_truman(
    api: &Api,
    app: &mut AppState,
    args: &str,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let query = args.trim();
    if query == "off" {
        open_may_action(
            api,
            app,
            bg_tx,
            "Truman",
            Some(MayAction::SetTruman { truman: None }),
        );
        return;
    }
    let truman = app
        .session
        .as_ref()
        .and_then(|s| s.may_modes.as_ref())
        .and_then(|modes| modes.truman.clone());
    match query {
        "model" | "effort" => {
            let Some(truman) = &truman else {
                app.push_warning("truman needs a prompt first — /truman <prompt>");
                return;
            };
            let catalog = bound_may_catalog(app);
            if catalog.is_empty() {
                app.push_warning("the bound account's model list is not loaded — try /model first");
                return;
            }
            let entries = truman_pick_entries(query, truman, &catalog);
            may_picker(app, format!("Truman {query}"), entries, "Nothing to pick");
        }
        "" => app.push_warning("usage: /truman <prompt>|model|effort|off"),
        prompt => {
            let Some(session) = &app.session else {
                app.push_warning("not attached to a session");
                return;
            };
            // A fresh Truman rides the session's model; an existing one
            // keeps its own — only the premise changes.
            let model = truman.as_ref().map_or_else(
                || format!("flyco::{}", session.model.model),
                |t| t.model.clone(),
            );
            let effort = truman.as_ref().and_then(|t| t.effort.clone());
            let action = MayAction::SetTruman {
                truman: Some(MayTruman {
                    prompt: prompt.to_owned(),
                    model,
                    effort,
                }),
            };
            if truman.is_some() {
                open_may_action(api, app, bg_tx, "Truman", Some(action));
            } else {
                // Enabling Truman turns memory off for the rest of the
                // session — confirmed first, never implied by a prompt.
                app.overlay = Some(Overlay::MayConfirm(MayConfirm {
                    title: "Truman",
                    prompt: "Enable Truman? Memory turns off for the rest of this session.",
                    action,
                    session: session.id,
                }));
            }
        }
    }
}

/// A mode picker bound to the session it was opened under.
fn may_picker(
    app: &mut AppState,
    title: impl Into<String>,
    entries: Vec<PickerEntry<MayModePick>>,
    empty: &'static str,
) {
    let picker = Picker::new(title.into(), entries, "", empty);
    match app.session.as_ref().map(|s| s.id) {
        Some(session) => app.overlay = Some(Overlay::MayPicker(picker, session)),
        None => app.push_warning("not attached to a session"),
    }
}

/// The pick a mode overlay made → the action it stands for, fired.
fn apply_may_mode_pick(
    api: &Api,
    app: &mut AppState,
    pick: MayModePick,
    session: SessionId,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    // A picker opened for one session applies to it alone — an attached
    // session that moved on makes the pick nobody's.
    if app.session.as_ref().is_none_or(|live| live.id != session) {
        app.push_warning("the session changed — reopen the picker to act on this one");
        return;
    }
    match pick {
        MayModePick::Plan(plan) => {
            open_may_action(api, app, bg_tx, "Plan", Some(MayAction::SetPlan { plan }));
        }
        MayModePick::Execution(execution) => {
            open_may_action(
                api,
                app,
                bg_tx,
                "Fusion",
                Some(MayAction::SetExecution { execution }),
            );
        }
        MayModePick::Effort(effort) => {
            let Some(session) = &app.session else {
                return;
            };
            apply_model_selection(
                api,
                app,
                ModelSelection {
                    model: session.model.model.clone(),
                    effort: Some(effort),
                    account: session.model_account,
                },
                bg_tx,
            );
        }
        MayModePick::TrumanModel(model) => {
            let catalog = bound_may_catalog(app);
            apply_truman_edit(api, app, bg_tx, |truman| {
                truman_remodel(truman, model, &catalog);
            });
        }
        MayModePick::TrumanEffort(effort) => {
            apply_truman_edit(api, app, bg_tx, |truman| truman.effort = effort);
        }
    }
}

/// The pick entries for `/truman model|effort` — the effort list leads
/// with a Default row that clears the override outright.
fn truman_pick_entries(
    query: &str,
    truman: &MayTruman,
    catalog: &[ModelOption],
) -> Vec<PickerEntry<MayModePick>> {
    if query == "model" {
        let current = truman.model.trim_start_matches("flyco::").to_owned();
        return catalog
            .iter()
            .map(|option| PickerEntry {
                value: MayModePick::TrumanModel(format!("flyco::{}", option.id)),
                badge: if option.id == current {
                    "CURRENT".to_owned()
                } else {
                    "MODEL".to_owned()
                },
                primary: option.id.clone(),
                secondary: option.label.clone(),
                trailing: String::new(),
                search_extra: format!("{} {}", option.id, option.label),
            })
            .collect();
    }
    let model = truman.model.trim_start_matches("flyco::");
    let mut entries = vec![PickerEntry {
        value: MayModePick::TrumanEffort(None),
        badge: if truman.effort.is_none() {
            "CURRENT".to_owned()
        } else {
            "DEFAULT".to_owned()
        },
        primary: "Default".to_owned(),
        secondary: String::new(),
        trailing: String::new(),
        search_extra: "default".to_owned(),
    }];
    entries.extend(
        catalog
            .iter()
            .find(|option| option.id == model)
            .map_or_default(|option| option.efforts.clone())
            .into_iter()
            .map(|level| PickerEntry {
                value: MayModePick::TrumanEffort(Some(level.clone())),
                badge: if truman.effort.as_deref() == Some(level.as_str()) {
                    "CURRENT".to_owned()
                } else {
                    "EFFORT".to_owned()
                },
                primary: level.clone(),
                secondary: String::new(),
                trailing: String::new(),
                search_extra: level,
            }),
    );
    entries
}

/// The Truman after a model pick: the model moves; an effort the new
/// model does not take is dropped to `None` — the model's own default —
/// rather than riding the switch as a stale override the catalog would
/// refuse.
fn truman_remodel(truman: &mut MayTruman, model: String, catalog: &[ModelOption]) {
    truman.effort = truman.effort.take().filter(|level| {
        catalog.iter().any(|option| {
            Some(option.id.as_str()) == model.strip_prefix("flyco::")
                && option.efforts.contains(level)
        })
    });
    truman.model = model;
}

/// A Truman model/effort pick edits the running configuration — a pick
/// before a prompt exists warns rather than inventing one.
fn apply_truman_edit(
    api: &Api,
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
    edit: impl FnOnce(&mut MayTruman),
) {
    let mut truman = app
        .session
        .as_ref()
        .and_then(|s| s.may_modes.as_ref())
        .and_then(|modes| modes.truman.clone());
    match &mut truman {
        Some(truman) => {
            edit(truman);
            let truman = truman.clone();
            open_may_action(
                api,
                app,
                bg_tx,
                "Truman",
                Some(MayAction::SetTruman {
                    truman: Some(truman),
                }),
            );
        }
        None => app.push_warning("truman needs a prompt first — /truman <prompt>"),
    }
}

fn session_picker_entry(session: SessionSummary) -> PickerEntry<SessionSummary> {
    let badge = format!(
        "{} {}",
        harness_label(session.harness),
        crate::tui::transcript::state_label(session.state)
    );
    let secondary = crate::session::repos_label(&session.repos);
    let trailing = format_unix_age(session.last_active_unix);
    let search_extra = format!("{} {}", session.id, format_model_choice(&session.model));
    PickerEntry {
        primary: session.title.clone(),
        secondary,
        badge,
        trailing,
        search_extra,
        value: session,
    }
}

fn shorten_home(path: &std::path::Path) -> String {
    if let Some(home) = std::env::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

fn format_age(modified: SystemTime) -> String {
    let Ok(elapsed) = SystemTime::now().duration_since(modified) else {
        return "now".to_owned();
    };
    format_secs_age(elapsed.as_secs())
}

fn format_unix_age(unix: u64) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_secs_age(now.saturating_sub(unix))
}

fn format_secs_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use flyco_core::{GatewayHarness, ModelAccountId, ModelProvider, PlanUsage};

    use super::*;

    fn option(id: &str) -> ModelOption {
        ModelOption {
            id: id.to_owned(),
            label: id.to_owned(),
            description: String::new(),
            is_default: false,
            efforts: Vec::new(),
            default_effort: None,
        }
    }

    fn codex_account(model_account_id: Option<ModelAccountId>) -> HarnessAccountView {
        HarnessAccountView {
            id: flyco_core::HarnessAccountId::generate(),
            harness: HarnessKind::Codex,
            label: "codex".to_owned(),
            linked_at_unix: 1,
            expires_at_unix: None,
            model_account_id,
            models: vec![option("gpt-5.3-codex")],
            usage: PlanUsage::Unmetered,
        }
    }

    fn model_account(provider: ModelProvider, models: Vec<ModelOption>) -> ModelAccountView {
        ModelAccountView {
            id: ModelAccountId::generate(),
            provider,
            label: "account".to_owned(),
            linked_at_unix: 1,
            expires_at_unix: 9,
            models,
            harnesses: GatewayHarness::ALL.to_vec(),
        }
    }

    #[test]
    fn may_login_offers_only_gateway_accounts_without_changing_the_session() {
        let api = Api::new("http://localhost".parse().expect("url"), None);
        let mut app = app();
        let mut detail = may_detail();
        let bound = flyco_core::ModelAccountId::generate();
        detail.summary.model_account_id = Some(bound);
        app.session = Some(SessionTranscript::new(detail));
        let (tx, _rx) = mpsc::unbounded_channel();
        execute_slash(&api, &mut app, &mut None, &tx, SlashCommand::Login, "");
        let Some(Overlay::LinkAccounts(picker)) = &app.overlay else {
            panic!("login picker")
        };
        assert_eq!(
            picker.visible().map(|row| row.value).collect::<Vec<_>>(),
            [LinkTarget::ChatGpt, LinkTarget::Grok]
        );
        assert_eq!(
            app.session.as_ref().expect("session").model_account,
            Some(bound)
        );
        app.overlay = None;
        app.composer.set_text("/login private-invalid-provider");
        handle_main_key(
            &api,
            &mut app,
            &mut None,
            &tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert!(app.composer.is_empty());
        assert!(app.overlay.is_none());
    }

    #[tokio::test]
    async fn may_login_device_prompt_is_private_and_a_cancelled_result_cannot_dismiss_its_successor()
     {
        let api = Api::new("http://localhost".parse().expect("url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let attempt = flyco_core::ModelOauthAttemptId::generate();
        let (cancel, mut cancelled) = oneshot::channel();
        handle_bg_result(
            &api,
            &mut app,
            &mut None,
            &tx,
            BgResult::LinkDeviceStarted {
                attempt,
                cancel,
                target: LinkTarget::ChatGpt,
                verification_url: "https://example.org/private-device-link".to_owned(),
                user_code: "private-device-code".to_owned(),
            },
        )
        .await;
        assert!(!format!("{app:?}").contains("private-device"));
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(64, 18)).expect("terminal");
        term.draw(|frame| render::draw(frame, &app))
            .expect("render");
        let contents = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(contents.contains("private-device-code"));
        handle_terminal_event(
            &api,
            &mut app,
            &mut None,
            &tx,
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        );
        assert!(matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        app.sign_in = Some(SignIn::Starting);
        handle_bg_result(
            &api,
            &mut app,
            &mut None,
            &tx,
            BgResult::LinkFinished {
                attempt: Some(attempt),
                target: LinkTarget::ChatGpt,
                result: Err(Failure::usage("expired")),
            },
        )
        .await;
        assert!(matches!(app.sign_in, Some(SignIn::Starting)));
    }

    #[tokio::test]
    async fn sign_in_paste_is_redeemed_without_entering_prompt_history() {
        let (api, requests) = stub_api().await;
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.sign_in = Some(SignIn::Manual {
            capture: LinkCapture::AntigravityKey,
            url: String::new(),
            input: Composer::default(),
        });
        handle_terminal_event(
            &api,
            &mut app,
            &mut None,
            &tx,
            Event::Paste("private-sign-in-value".to_owned()),
        );
        assert!(!format!("{app:?}").contains("private-sign-in-value"));
        handle_terminal_event(
            &api,
            &mut app,
            &mut None,
            &tx,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        app.composer.history_prev();
        assert!(app.composer.is_empty());
        let _reply = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("redeem deadline")
            .expect("reply");
        let log = requests.lock().expect("requests").clone();
        assert_eq!(log.len(), 1);
        assert!(log[0].starts_with("POST /v1/harness-accounts "));
        assert!(log[0].contains("private-sign-in-value"));
    }

    #[test]
    fn one_chatgpt_target_is_the_whole_codex_sign_in() {
        // The picker offers `ChatGPT` once: no `codex` target, and the
        // argument does not alias one back in.
        assert_eq!(
            LinkTarget::ALL
                .iter()
                .filter(|target| **target == LinkTarget::ChatGpt)
                .count(),
            1
        );
        assert!(
            !LinkTarget::ALL
                .iter()
                .any(|target| target.slug() == "codex")
        );
        assert_eq!(LinkTarget::parse("chatgpt"), Some(LinkTarget::ChatGpt));
        assert_eq!(LinkTarget::parse("codex"), None);
    }

    #[test]
    fn a_projected_account_adds_only_the_models_its_catalog_alone_has() {
        // The projected grant's catalog knows a model the native row does
        // not: the gateway-only model is still a pick, billed to the
        // account, while the model both offer stays the native row alone.
        let grant = model_account(
            ModelProvider::OpenAi,
            vec![option("gpt-5.3-codex"), option("gpt-5.4-pro")],
        );
        let grant_id = grant.id;
        let entries = model_picker_entries(
            &[codex_account(Some(grant.id))],
            &[grant],
            HarnessKind::Codex,
        );

        let shared: Vec<_> = entries
            .iter()
            .filter(|entry| entry.primary == "gpt-5.3-codex")
            .collect();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].value.account, None);

        let extra: Vec<_> = entries
            .iter()
            .filter(|entry| entry.primary == "gpt-5.4-pro")
            .collect();
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].value.account, Some(grant_id));
    }

    #[test]
    fn a_projected_codex_row_is_not_offered_twice() {
        let grant = model_account(ModelProvider::OpenAi, vec![option("gpt-5.3-codex")]);
        let entries = model_picker_entries(
            &[codex_account(Some(grant.id))],
            &[grant],
            HarnessKind::Codex,
        );
        // One entry for the grant: the native pick, badged CHATGPT — the
        // gateway section does not list the same account again.
        let chatgpt: Vec<_> = entries
            .iter()
            .filter(|entry| entry.primary == "gpt-5.3-codex")
            .collect();
        assert_eq!(chatgpt.len(), 1);
        assert_eq!(chatgpt[0].badge, "CHATGPT");
        assert_eq!(chatgpt[0].value.account, None);
    }

    #[test]
    fn an_explicit_key_plus_a_grant_keeps_both_picks() {
        // A Codex row holding its own API key projects nothing, so the
        // grant still appears under the gateway picks.
        let grant = model_account(ModelProvider::OpenAi, vec![option("gpt-5.3-codex")]);
        let entries = model_picker_entries(&[codex_account(None)], &[grant], HarnessKind::Codex);
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .any(|entry| entry.value.account.is_none() && entry.badge != "CHATGPT")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.value.account.is_some() && entry.badge == "CHATGPT")
        );
    }

    fn app() -> AppState {
        AppState::new(&LaunchOptions {
            initial_harness: None,
            initial_session: None,
            initial_resume_history: false,
            open_picker: None,
            spec: SessionSpec::default(),
        })
    }

    fn may_detail() -> SessionDetail {
        SessionDetail {
            summary: SessionSummary {
                id: SessionId::generate(),
                title: "may session".to_owned(),
                machine_origin: flyco_core::MachineOrigin::Auto,
                harness: HarnessKind::May,
                repos: vec![flyco_core::SessionRepo {
                    slug: "o/r".parse().expect("a slug"),
                    branch: None,
                    dir: "r".to_owned(),
                    added_by: flyco_core::RepoAddedBy::User,
                }],
                state: SessionState::Active,
                activity: flyco_core::SessionActivity::Idle,
                interrupted_reason: None,
                paused_reason: None,
                created_at_unix: 0,
                last_active_unix: 0,
                model: ModelChoice {
                    model: "mock".to_owned(),
                    effort: None,
                },
                model_account_id: None,
                permission_mode: flyco_core::PermissionMode::PRODUCT_DEFAULT,
                awake_until_unix: None,
                computer_use: false,
            },
            budget: flyco_core::BudgetView {
                limit: Usd::from_dollars(10),
                spent: Usd::ZERO,
                remaining: Usd::from_dollars(10),
                stage: flyco_core::BudgetStage::Ok,
            },
            failure: None,
            usage_limit: None,
        }
    }

    #[test]
    fn the_provider_picker_offers_may_by_its_gateway_accounts() {
        let mut app = app();
        app.model_accounts = vec![model_account(
            ModelProvider::OpenAi,
            vec![option("gpt-5.3-codex")],
        )];
        let mut follow = None;
        trigger_provider_switch(&mut app, &mut follow, "");
        let Some(Overlay::Providers(picker)) = &app.overlay else {
            panic!("the provider picker opened");
        };
        let may: Vec<_> = picker
            .visible()
            .filter(|entry| entry.value == HarnessKind::May)
            .collect();
        assert_eq!(may.len(), 1);
        assert_eq!(may[0].badge, "LINKED");
    }

    #[test]
    fn provider_may_switches_and_drops_the_permission_mode() {
        let mut app = app();
        app.lobby.permission_mode = Some(flyco_core::PermissionMode::PRODUCT_DEFAULT);
        let mut follow = None;
        trigger_provider_switch(&mut app, &mut follow, "may");
        assert_eq!(app.lobby.harness, HarnessKind::May);
        assert_eq!(app.lobby.permission_mode, None);
    }

    #[test]
    fn the_may_verbs_leave_the_palette_of_another_harness() {
        let mut app = app();
        app.composer.set_text("/b");
        let labels: Vec<_> = app
            .active_palette()
            .iter()
            .map(|spec| spec.command)
            .collect();
        assert!(labels.contains(&SlashCommand::Budget));
        assert!(!labels.contains(&SlashCommand::Btw));

        // Attached to a May session, they come back — with `dump` and
        // `focus` on `/context` and `/compact`.
        app.session = Some(SessionTranscript::new(may_detail()));
        assert!(
            app.active_palette()
                .iter()
                .any(|spec| spec.command == SlashCommand::Btw)
        );
    }

    #[tokio::test]
    async fn a_blank_enter_in_the_may_input_keeps_it_open() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.overlay = Some(Overlay::May(Box::new(crate::tui::may::MayOverlay::new(
            "Side question",
            session,
            1,
            true,
        ))));

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_overlay_key(&api, &mut app, &mut follow, &bg_tx, enter);
        let Some(Overlay::May(overlay)) = &app.overlay else {
            panic!("a blank Enter keeps the input open");
        };
        assert_eq!(overlay.state, MayOverlayState::Input);

        // The composer the input rides edits like the prompt — type,
        // edit, move — and an Enter with text finally sends it.
        let key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
        handle_overlay_key(&api, &mut app, &mut follow, &bg_tx, key(KeyCode::Char('h')));
        handle_overlay_key(&api, &mut app, &mut follow, &bg_tx, key(KeyCode::Char('i')));
        handle_overlay_key(&api, &mut app, &mut follow, &bg_tx, key(KeyCode::Backspace));
        handle_overlay_key(&api, &mut app, &mut follow, &bg_tx, key(KeyCode::Char('i')));
        handle_overlay_key(&api, &mut app, &mut follow, &bg_tx, enter);
        let Some(Overlay::May(overlay)) = &app.overlay else {
            panic!("the overlay is still open");
        };
        assert_eq!(overlay.input.text(), "");
        assert_eq!(overlay.state, MayOverlayState::Loading);
    }

    #[test]
    fn a_resume_may_query_never_reaches_the_prompt_history() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        // `/resume-may` names a local conversation — recalling the last
        // line must not hand the name back, and a non-May lobby refuses
        // before scanning.
        app.composer.set_text("/resume-may local-name");
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert!(
            !app.composer.text().contains("local-name"),
            "the local name was recalled: {}",
            app.composer.text()
        );
        assert!(
            lobby_warnings(&app)
                .iter()
                .any(|text| text.contains("/provider")),
            "the lobby gate warned: {:?}",
            lobby_warnings(&app)
        );
    }

    #[tokio::test]
    async fn a_single_may_match_still_opens_the_picker() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut bare = app();
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        app.lobby.model_account_id = Some(flyco_core::ModelAccountId::generate());
        app.lobby.repo = Some("owner/repo".to_owned());
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let local = crate::local_sessions::LocalSession {
            harness: HarnessKind::May,
            session_id: "old-session".to_owned(),
            source_path: std::path::PathBuf::from("/tmp/history.db"),
            cwd: Some(std::path::PathBuf::from("/w/a")),
            modified: std::time::UNIX_EPOCH,
            title: "the conversation".to_owned(),
            may_import: None,
        };

        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::LocalDiscovered {
                harness: HarnessKind::May,
                may_import: None,
                query: "old".to_owned(),
                result: Ok(vec![local]),
            },
        )
        .await;
        let Some(Overlay::LocalSessions(picker)) = &app.overlay else {
            panic!("a single May match opens the picker, not the upload");
        };
        assert_eq!(picker.title, "Resume local May session");
        assert!(
            app.busy_label.is_none(),
            "nothing uploaded: {:?}",
            app.busy_label
        );

        // The lobby gates refuse before any scan runs.
        trigger_may_local_resume(&mut bare, "", &bg_tx);
        assert!(
            lobby_warnings(&bare)
                .iter()
                .any(|text| text.contains("/provider")),
            "the harness gate warned: {:?}",
            lobby_warnings(&bare)
        );
        bare.lobby.harness = HarnessKind::May;
        trigger_may_local_resume(&mut bare, "", &bg_tx);
        assert!(
            lobby_warnings(&bare)
                .iter()
                .any(|text| text.contains("/model")),
            "the account gate warned: {:?}",
            lobby_warnings(&bare)
        );
        bare.lobby.model_account_id = Some(flyco_core::ModelAccountId::generate());
        trigger_may_local_resume(&mut bare, "", &bg_tx);
        assert!(
            lobby_warnings(&bare)
                .iter()
                .any(|text| text.contains("/repo")),
            "the repo gate warned: {:?}",
            lobby_warnings(&bare)
        );
    }

    #[tokio::test]
    async fn a_may_import_pick_uses_the_picker_with_its_own_title() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        app.lobby.model_account_id = Some(flyco_core::ModelAccountId::generate());
        app.lobby.repo = Some("owner/repo".to_owned());
        let mut follow = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        // A real path argument drives the real scan — candidates()
        // resolves the fixture file to itself off the reactor.
        trigger_may_import(
            &mut app,
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/daemon/src/harness/may/testdata/foreign_codex.jsonl"
            ),
            crate::local_sessions::MayImportSource::Codex,
            &bg_tx,
        );
        assert!(
            app.busy_label.is_some(),
            "the scan is in flight until the result lands"
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), bg_rx.recv())
            .await
            .expect("the scan answers")
            .expect("a result");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, result).await;

        let Some(Overlay::LocalSessions(picker)) = &mut app.overlay else {
            panic!("a foreign import opens the picker");
        };
        assert_eq!(picker.title, "Import Codex into May");
        assert!(
            app.busy_label.is_none(),
            "a single foreign hit never auto-uploads"
        );
        // Enter is explicit: take_selected hands back the foreign pick
        // with its import marker and real path — nothing uploads on
        // selection alone.
        let pick = picker.take_selected().expect("the pick is explicit");
        assert_eq!(
            pick.may_import,
            Some(crate::local_sessions::MayImportSource::Codex)
        );
        assert_eq!(
            pick.source_path.file_name().and_then(|n| n.to_str()),
            Some("foreign_codex.jsonl")
        );
    }

    #[test]
    fn a_may_import_query_never_reaches_the_prompt_history() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        app.composer.set_text("/may-resume-codex local-name");
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert!(
            !app.composer.text().contains("local-name"),
            "the local name was recalled: {}",
            app.composer.text()
        );
        assert!(
            lobby_warnings(&app)
                .iter()
                .any(|text| text.contains("/provider")),
            "the lobby gate warned: {:?}",
            lobby_warnings(&app)
        );
    }

    #[test]
    fn a_btw_question_never_reaches_the_prompt_history() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        // `/btw` holds private text — recalling the last line must not
        // hand the question back.
        app.composer.set_text("/btw my private question");
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert!(
            !app.composer.text().contains("private question"),
            "the private question was recalled: {}",
            app.composer.text()
        );
        app.composer.set_text("/ssh private.example");
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert!(
            !app.composer.text().contains("private.example"),
            "the SSH destination was recalled"
        );
        app.composer.set_text("/connect agent 'private argument'");
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert!(!app.composer.text().contains("private argument"));

        for prefix in [
            "/secret",
            " /SECRET",
            "/queue /secret",
            "/steer /secret",
            "/queue /steer /queue /SECRET",
        ] {
            app.composer
                .set_text(format!("{prefix} TOKEN private-value"));
            assert!(!format!("{:?}", app.composer).contains("private-value"));
            handle_main_key(
                &api,
                &mut app,
                &mut follow,
                &bg_tx,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            );
            app.composer.history_prev();
            assert!(!app.composer.text().contains("private-value"));
            assert!(
                !lobby_warnings(&app)
                    .iter()
                    .any(|text| text.contains("private-value"))
            );
        }

        // An ordinary line, by contrast, is recalled — history itself
        // is not broken.
        app.composer.set_text("/frobnicate xyzzy");
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        app.composer.history_prev();
        assert_eq!(app.composer.text(), "/frobnicate xyzzy");
    }

    #[tokio::test]
    async fn a_may_reply_from_another_generation_is_dropped() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.overlay = Some(Overlay::May(Box::new(crate::tui::may::MayOverlay::new(
            "Usage", session, 7, false,
        ))));

        // A reply for an older open — same session, stale generation —
        // lands nowhere.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 6,
                result: Ok(MayReply::Btw {
                    answer: "the old answer".to_owned(),
                }),
            },
        )
        .await;
        let Some(Overlay::May(overlay)) = &app.overlay else {
            panic!("the overlay is still open");
        };
        assert_eq!(overlay.state, MayOverlayState::Loading);
        assert_eq!(overlay.lines, Vec::<String>::new());

        // A reply for another session is nobody's either.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session: SessionId::generate(),
                generation: 7,
                result: Ok(MayReply::Btw {
                    answer: "someone else's".to_owned(),
                }),
            },
        )
        .await;
        let Some(Overlay::May(overlay)) = &app.overlay else {
            panic!("the overlay is still open");
        };
        assert_eq!(overlay.state, MayOverlayState::Loading);

        // Its own generation's answer lands.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 7,
                result: Ok(MayReply::Btw {
                    answer: "the answer".to_owned(),
                }),
            },
        )
        .await;
        let Some(Overlay::May(overlay)) = &app.overlay else {
            panic!("the overlay is still open");
        };
        assert_eq!(overlay.state, MayOverlayState::Done);
        assert_eq!(overlay.lines, vec!["the answer".to_owned()]);
    }

    #[test]
    fn a_recap_card_lands_as_a_notice_in_the_transcript() {
        // `session_recap` reaches the TUI as local command output — the
        // transcript shows it rather than dropping it.
        let mut transcript = SessionTranscript::new(may_detail());
        let session = transcript.id;
        let item = |event: ClientEvent| {
            crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event,
            })
        };
        transcript.apply_item(
            &item(ClientEvent::Harness {
                event: flyco_core::HarnessEvent::LocalCommandOutput {
                    content: "halfway there".to_owned(),
                },
            }),
            false,
        );
        assert!(
            transcript.entries.iter().any(|entry| matches!(
                entry,
                Entry::Notice { text } if text.contains("halfway there")
            )),
            "the recap card became a notice"
        );

        // A context report lands on the transcript's slot, not a notice.
        transcript.apply_item(
            &item(ClientEvent::Harness {
                event: flyco_core::HarnessEvent::ContextUsage {
                    usage: flyco_core::ContextUsage {
                        model: Some("mock".to_owned()),
                        window: None,
                        auto_compact: None,
                        categories: Vec::new(),
                        mcp_tools: Vec::new(),
                        memory_files: Vec::new(),
                        agents: Vec::new(),
                        skills: Vec::new(),
                    },
                },
            }),
            false,
        );
        assert!(transcript.latest_context.is_some());
    }

    fn bound_may_detail() -> SessionDetail {
        let mut detail = may_detail();
        detail.summary.model_account_id = Some(flyco_core::ModelAccountId::generate());
        detail
    }

    fn catalog_account(id: flyco_core::ModelAccountId) -> ModelAccountView {
        ModelAccountView {
            id,
            provider: ModelProvider::OpenAi,
            label: "chatgpt".to_owned(),
            linked_at_unix: 1,
            expires_at_unix: 9,
            models: vec![ModelOption {
                id: "mock".to_owned(),
                label: "mock".to_owned(),
                description: String::new(),
                is_default: true,
                efforts: vec!["low".to_owned(), "high".to_owned()],
                default_effort: Some("low".to_owned()),
            }],
            harnesses: vec![flyco_core::GatewayHarness::May],
        }
    }

    fn lobby_warnings(app: &AppState) -> Vec<String> {
        app.lobby_log
            .iter()
            .filter_map(|entry| match entry {
                Entry::Warning { text } | Entry::Error { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn warnings(app: &AppState) -> Vec<String> {
        app.session.as_ref().map_or_default(|session| {
            session
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Warning { text } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        })
    }

    #[test]
    fn the_mode_verbs_join_the_palette_only_on_may() {
        for verb in [
            SlashCommand::Effort,
            SlashCommand::Plan,
            SlashCommand::Orchestrator,
            SlashCommand::Fusion,
            SlashCommand::Truman,
            SlashCommand::Memory,
            SlashCommand::Yolo,
            SlashCommand::Modes,
        ] {
            let spec = verb.spec_for(false);
            assert!(spec.is_none(), "{verb:?} visible off May");
            assert!(verb.spec_for(true).is_some(), "{verb:?} hidden on May");
        }
        let mut app = app();
        app.composer.set_text("/m");
        assert!(
            !app.active_palette()
                .iter()
                .any(|spec| spec.command == SlashCommand::Modes)
        );
        app.session = Some(SessionTranscript::new(may_detail()));
        assert!(
            app.active_palette()
                .iter()
                .any(|spec| spec.command == SlashCommand::Modes)
        );
    }

    #[tokio::test]
    async fn yolo_is_a_managed_denial_not_a_confirmation() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        // `/yolo` cannot offer what flyco does not allow: the session is
        // told who owns the boundary, and no overlay ever pretends a
        // switch exists.
        execute_slash(&api, &mut app, &mut follow, &bg_tx, SlashCommand::Yolo, "");
        assert!(
            !matches!(&app.overlay, Some(Overlay::MayConfirm(_))),
            "enabling unattended approvals is never a confirm: {:?}",
            app.overlay.is_some()
        );
        let notice = app
            .session
            .as_ref()
            .and_then(|session| {
                session.entries.iter().rev().find_map(|entry| match entry {
                    Entry::Notice { text } => Some(text.clone()),
                    _ => None,
                })
            })
            .expect("the denial explains itself");
        assert!(notice.contains("managed by flyco"), "{notice}");

        // `/yolo off` needs no ceremony — straight to the action.
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Yolo,
            "off",
        );
        assert!(
            matches!(&app.overlay, Some(Overlay::May(overlay)) if overlay.title == "Unattended approvals"),
            "/yolo off fires directly: {:?}",
            app.overlay.is_some()
        );
    }

    #[tokio::test]
    async fn enabling_truman_asks_first_because_memory_goes_with_it() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Truman,
            "argue both sides",
        );
        let Some(Overlay::MayConfirm(confirm)) = &app.overlay else {
            panic!("enabling Truman confirms its memory cost first");
        };
        assert!(
            confirm.prompt.contains("Memory turns off"),
            "{:?}",
            confirm.prompt
        );
        assert!(
            matches!(&confirm.action, MayAction::SetTruman { truman: Some(t) } if t.prompt == "argue both sides"),
            "the confirmed action carries the premise"
        );

        // `n` declines — nothing fires.
        handle_overlay_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        );
        assert!(app.overlay.is_none());

        // A session already running Truman skips the ceremony — a
        // premise edit costs nothing more than the text.
        app.session.as_mut().expect("the session").may_modes = Some(flyco_core::may::MayModes {
            plan: flyco_core::may::MayPlan::Disabled,
            execution: flyco_core::may::MayExecution::Standard,
            truman: Some(flyco_core::may::MayTruman {
                prompt: "be the sceptic".to_owned(),
                model: "flyco::mock".to_owned(),
                effort: None,
            }),
            memory_off: true,
            yolo: false,
            fusion_active_agent: None,
        });
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Truman,
            "a new premise",
        );
        assert!(
            matches!(&app.overlay, Some(Overlay::May(overlay)) if overlay.title == "Truman"),
            "an edit fires directly: {:?}",
            app.overlay.is_some()
        );
    }

    #[tokio::test]
    async fn memory_off_asks_for_confirmation_and_plain_memory_is_usage() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Memory,
            "off",
        );
        let Some(Overlay::MayConfirm(confirm)) = &app.overlay else {
            panic!("disabling memory asks first");
        };
        assert!(confirm.prompt.contains("cannot be undone"));

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Memory,
            "back on",
        );
        assert!(
            warnings(&app)
                .iter()
                .any(|text| text.contains("/memory off")),
            "the usage hint: {:?}",
            warnings(&app)
        );
    }

    #[tokio::test]
    async fn plan_opens_a_picker_and_fusion_off_goes_straight() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        execute_slash(&api, &mut app, &mut follow, &bg_tx, SlashCommand::Plan, "");
        assert!(
            matches!(&app.overlay, Some(Overlay::MayPicker(..))),
            "/plan without a state picks"
        );
        app.overlay = None;

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Plan,
            "bogus",
        );
        assert!(
            warnings(&app).iter().any(|text| text.contains("/plan")),
            "the usage hint: {:?}",
            warnings(&app)
        );

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Fusion,
            "off",
        );
        assert!(
            matches!(&app.overlay, Some(Overlay::May(overlay)) if overlay.title == "Fusion"),
            "/fusion off fires the standard-mode action"
        );
        app.overlay = None;

        // A model the bound account does not carry never leaves.
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        let account = app
            .session
            .as_ref()
            .expect("a session")
            .model_account
            .expect("a bound account");
        app.model_accounts = vec![catalog_account(account)];
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Fusion,
            "foreign",
        );
        assert!(
            warnings(&app).iter().any(|text| text.contains("foreign")),
            "a foreign model is refused: {:?}",
            warnings(&app)
        );
    }

    #[tokio::test]
    async fn truman_needs_a_prompt_before_its_pickers() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        let account = app
            .session
            .as_ref()
            .expect("a session")
            .model_account
            .expect("a bound account");
        app.model_accounts = vec![catalog_account(account)];
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        // No Truman running: `model`/`effort` warn rather than guess.
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Truman,
            "model",
        );
        assert!(
            warnings(&app).iter().any(|text| text.contains("prompt")),
            "a pick before a premise warns: {:?}",
            warnings(&app)
        );

        // A premise names it — the session's own model backs a fresh one,
        // but enabling confirms first because memory goes with it.
        app.overlay = None;
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Truman,
            "play the sceptic",
        );
        assert!(
            matches!(&app.overlay, Some(Overlay::MayConfirm(confirm)) if confirm.title == "Truman"),
            "the premise arms the enable: {:?}",
            app.overlay.is_some()
        );
    }

    #[tokio::test]
    async fn the_effort_picker_list_the_bound_models_levels() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        let account = app
            .session
            .as_ref()
            .expect("a session")
            .model_account
            .expect("a bound account");
        app.model_accounts = vec![catalog_account(account)];
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Effort,
            "",
        );
        let Some(Overlay::MayPicker(picker, _)) = &app.overlay else {
            panic!("the effort picker opened");
        };
        let levels: Vec<_> = picker
            .visible()
            .map(|entry| entry.primary.clone())
            .collect();
        assert_eq!(levels, ["low", "high"]);

        // A level the model does not take is refused by name.
        app.overlay = None;
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Effort,
            "ultra",
        );
        assert!(
            warnings(&app).iter().any(|text| text.contains("ultra")),
            "a bad effort says so: {:?}",
            warnings(&app)
        );
    }

    #[tokio::test]
    async fn the_work_verbs_open_their_may_only_panels() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        app.session = Some(SessionTranscript::new(bound_may_detail()));

        for (command, view) in [
            (SlashCommand::Jobs, WorkView::Jobs),
            (SlashCommand::Tasks, WorkView::Tasks),
            (SlashCommand::Repositories, WorkView::Repositories),
            (SlashCommand::Swarm, WorkView::Swarm),
        ] {
            execute_slash(&api, &mut app, &mut follow, &bg_tx, command, "");
            let Some(Overlay::MayWork(overlay)) = &app.overlay else {
                panic!("{command:?} opened its panel");
            };
            assert_eq!(overlay.view, view);
            assert!(overlay.loading);
            app.overlay = None;
        }

        // `/questions` opens its own form, loading its first read.
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Questions,
            "",
        );
        assert!(
            matches!(&app.overlay, Some(Overlay::MayQuestions(overlay)) if overlay.loading),
            "/questions opens the form: {:?}",
            app.overlay.is_some()
        );
        app.overlay = None;

        // On a non-May session the verbs refuse before any panel.
        let mut detail = may_detail();
        detail.summary.harness = HarnessKind::Codex;
        app.session = Some(SessionTranscript::new(detail));
        execute_slash(&api, &mut app, &mut follow, &bg_tx, SlashCommand::Jobs, "");
        assert!(app.overlay.is_none(), "no panel on a Codex session");
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Questions,
            "",
        );
        assert!(app.overlay.is_none(), "no form on a Codex session");
    }

    #[tokio::test]
    async fn a_work_reply_binds_to_the_panels_session_and_generation() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.overlay = Some(Overlay::MayWork(Box::new(MayWorkOverlay::new(
            WorkView::Jobs,
            session,
            9,
        ))));

        // A stale generation lands nowhere — the panel stays loading.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 8,
                result: Ok(MayReply::Background {
                    work: Box::new(flyco_core::may::MayBackground {
                        jobs: vec![],
                        subagents: vec![],
                        pipelines: vec![],
                    }),
                }),
            },
        )
        .await;
        let Some(Overlay::MayWork(overlay)) = &app.overlay else {
            panic!("the panel is open");
        };
        assert!(overlay.loading && overlay.background.is_none());

        // Its own generation's answer lands.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 9,
                result: Ok(MayReply::Background {
                    work: Box::new(flyco_core::may::MayBackground {
                        jobs: vec![],
                        subagents: vec![],
                        pipelines: vec![],
                    }),
                }),
            },
        )
        .await;
        let Some(Overlay::MayWork(overlay)) = &app.overlay else {
            panic!("the panel is open");
        };
        assert!(!overlay.loading && overlay.background.is_some());
    }

    #[tokio::test]
    async fn a_may_work_event_refreshes_the_open_panel_once() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.overlay = Some(Overlay::MayWork(Box::new(MayWorkOverlay::new(
            WorkView::Jobs,
            session,
            3,
        ))));
        let Some(Overlay::MayWork(overlay)) = &mut app.overlay else {
            panic!("the panel is open");
        };
        overlay.loading = false;

        // A background-section event refreshes the open jobs panel —
        // generation bumps so only the refresh's reply lands.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            (
                session,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session,
                    seq: None,
                    at_unix: 0,
                    event: ClientEvent::Harness {
                        event: flyco_core::HarnessEvent::MayWorkChanged {
                            section: flyco_core::may::MayWorkSection::Background,
                        },
                    },
                })),
            ),
        );
        let Some(Overlay::MayWork(overlay)) = &app.overlay else {
            panic!("the panel is open");
        };
        assert!(overlay.loading);
        assert_eq!(overlay.generation, app.may_generation);

        // An unrelated section does not refresh the jobs panel.
        let Some(Overlay::MayWork(overlay)) = &mut app.overlay else {
            panic!("the panel is open");
        };
        overlay.loading = false;
        let generation = overlay.generation;
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            (
                session,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session,
                    seq: None,
                    at_unix: 0,
                    event: ClientEvent::Harness {
                        event: flyco_core::HarnessEvent::MayWorkChanged {
                            section: flyco_core::may::MayWorkSection::Repositories,
                        },
                    },
                })),
            ),
        );
        let Some(Overlay::MayWork(overlay)) = &app.overlay else {
            panic!("the panel is open");
        };
        assert_eq!(overlay.generation, generation);
        assert!(!overlay.loading);

        // A replayed may_work frame refreshes nothing.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            (
                session,
                Ok(crate::follow::Item::Replayed(
                    flyco_core::wire::StoredEvent {
                        seq: 1,
                        at_unix: 0,
                        event: serde_json::json!({
                            "type": "harness",
                            "event": {"type": "may_work", "section": "all"},
                        }),
                    },
                )),
            ),
        );
        let Some(Overlay::MayWork(overlay)) = &app.overlay else {
            panic!("the panel is open");
        };
        assert_eq!(overlay.generation, generation);
    }

    #[tokio::test]
    async fn a_may_modes_event_lands_on_the_transcripts_state() {
        let mut transcript = SessionTranscript::new(may_detail());
        let session = transcript.id;
        transcript.apply_item(
            &crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event: ClientEvent::Harness {
                    event: flyco_core::HarnessEvent::MayModes {
                        state: flyco_core::may::MayModes {
                            plan: flyco_core::may::MayPlan::Approved,
                            execution: flyco_core::may::MayExecution::Fusion {
                                sidekick_model: "flyco::side".to_owned(),
                            },
                            truman: None,
                            memory_off: true,
                            yolo: false,
                            fusion_active_agent: Some("sidekick".to_owned()),
                        },
                    },
                },
            }),
            false,
        );
        let modes = transcript.may_modes.as_ref().expect("modes stored");
        assert_eq!(modes.plan, flyco_core::may::MayPlan::Approved);
        assert!(modes.memory_off);
        // Modes are state, not conversation — nothing reaches entries.
        assert!(
            !transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Notice { .. })),
            "a modes event writes no transcript text"
        );
    }

    #[tokio::test]
    async fn a_bound_may_session_keeps_its_model_picker() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        // `/model` on May must not hit the fixed-model warning — the
        // picker load runs.
        trigger_model_picker(&api, &mut app, "", &bg_tx);
        assert_eq!(app.busy_label.as_deref(), Some("loading models…"));
        // The background fetch fails (no server) — the error path is
        // still the picker's, never the refusal.
        let Some(BgResult::ModelsLoaded { .. }) = bg_rx.recv().await else {
            panic!("the picker asked for its lists");
        };
    }

    /// A May verb typed out on a session May does not drive is refused
    /// before any picker, confirmation or action can open — the palette
    /// already hid it, this is what hides the keystroke.
    #[tokio::test]
    async fn a_may_verb_typed_on_another_harness_is_refused_outright() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut detail = may_detail();
        detail.summary.harness = HarnessKind::Codex;
        app.session = Some(SessionTranscript::new(detail));
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();

        for (command, args) in [
            (SlashCommand::Plan, "draft"),
            (SlashCommand::Truman, "be the sceptic"),
            (SlashCommand::Fusion, ""),
            (SlashCommand::Memory, "off"),
            (SlashCommand::Yolo, ""),
            (SlashCommand::Modes, ""),
        ] {
            app.overlay = None;
            execute_slash(&api, &mut app, &mut follow, &bg_tx, command, args);
            assert!(
                app.overlay.is_none(),
                "{command:?} must not open anything on a non-May session"
            );
        }
        assert!(
            warnings(&app)
                .iter()
                .any(|text| text.contains("only on a May session")),
            "the refusal says why: {:?}",
            warnings(&app)
        );
    }

    /// A model pick drops an effort the new model does not take — the
    /// model's own default runs, not a stale override the catalog would
    /// refuse.
    #[test]
    fn a_truman_model_pick_resets_an_effort_the_model_does_not_take() {
        let catalog = vec![
            ModelOption {
                id: "gpt-a".to_owned(),
                label: "a".to_owned(),
                description: String::new(),
                is_default: true,
                efforts: vec!["low".to_owned(), "high".to_owned()],
                default_effort: None,
            },
            ModelOption {
                id: "gpt-b".to_owned(),
                label: "b".to_owned(),
                description: String::new(),
                is_default: false,
                efforts: vec!["low".to_owned()],
                default_effort: None,
            },
        ];
        let mut truman = MayTruman {
            prompt: "be the sceptic".to_owned(),
            model: "flyco::gpt-a".to_owned(),
            effort: Some("high".to_owned()),
        };
        truman_remodel(&mut truman, "flyco::gpt-b".to_owned(), &catalog);
        assert_eq!(truman.model, "flyco::gpt-b");
        assert_eq!(truman.effort, None, "`high` is not a level gpt-b takes");
        truman_remodel(&mut truman, "flyco::gpt-a".to_owned(), &catalog);
        assert_eq!(truman.model, "flyco::gpt-a");
        truman.effort = Some("low".to_owned());
        truman_remodel(&mut truman, "flyco::gpt-b".to_owned(), &catalog);
        assert_eq!(
            truman.effort.as_deref(),
            Some("low"),
            "a level both take survives the switch"
        );
    }

    // ── may_rewound main-transcript sync (#459) ─────────────────────

    /// A `!cmd` shell on the timeline, for the marker's survivors.
    fn shell_item(session: SessionId, run: flyco_core::ShellRunId) -> crate::follow::Item {
        crate::follow::Item::Live(flyco_core::wire::SessionEvent {
            session,
            seq: None,
            at_unix: 0,
            event: ClientEvent::ShellCommand {
                run,
                command: "ls".to_owned(),
            },
        })
    }

    /// The timeline a `may_rewound` marker lands on: the same prompt thrice (a
    /// queued repeat echo is why the splice counts native rows), an
    /// abandoned turn, a pending tool approval, an unrelated merge
    /// approval and a shell. Returns the two approval ids.
    fn feed_cut_timeline(
        transcript: &mut SessionTranscript,
    ) -> (flyco_core::ApprovalId, flyco_core::ApprovalId) {
        let session = transcript.id;
        let item = |event: ClientEvent| {
            crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event,
            })
        };
        for _ in 0..3 {
            transcript.apply_item(
                &item(ClientEvent::UserMessage {
                    text: "same prompt".to_owned(),
                    origin: flyco_core::MessageOrigin::User,
                }),
                false,
            );
        }
        for event in [
            flyco_core::HarnessEvent::TurnStarted {
                turn_id: "t1".to_owned(),
            },
            flyco_core::HarnessEvent::AssistantDelta {
                turn_id: "t1".to_owned(),
                text: "abandoned".to_owned(),
            },
            flyco_core::HarnessEvent::ToolStarted {
                turn_id: "t1".to_owned(),
                call_id: "call-1".to_owned(),
                tool: "Bash".to_owned(),
                input: serde_json::json!({"command": "ls"}),
            },
        ] {
            transcript.apply_item(&item(ClientEvent::Harness { event }), false);
        }
        let approval = flyco_core::ApprovalId::generate();
        let merge = flyco_core::ApprovalId::generate();
        for (id, payload) in [
            (
                approval,
                flyco_core::wire::ApprovalPayload::ToolUse {
                    tool: "Bash".to_owned(),
                    input: serde_json::json!({"command": "ls"}),
                },
            ),
            (
                merge,
                flyco_core::wire::ApprovalPayload::Merge {
                    repo: "o/r".to_owned(),
                    from_branch: "a".to_owned(),
                    into_branch: "b".to_owned(),
                },
            ),
        ] {
            transcript.apply_item(&item(ClientEvent::ApprovalPending { id, payload }), false);
        }
        transcript.apply_item(
            &shell_item(session, flyco_core::ShellRunId::generate()),
            false,
        );
        (approval, merge)
    }

    /// Two identical prompts, a queued repeat, an abandoned turn, a
    /// pending tool approval and a shell — the marker keeps prompt one.
    #[test]
    fn a_may_rewound_marker_clears_the_cut_and_the_splice_restores_the_survivors() {
        let mut transcript = SessionTranscript::new(may_detail());
        let session = transcript.id;
        let (_approval, merge) = feed_cut_timeline(&mut transcript);
        let item = |event: ClientEvent| {
            crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event,
            })
        };

        transcript.apply_item(
            &item(ClientEvent::Harness {
                event: flyco_core::HarnessEvent::MayRewound {
                    retained_prompts: 1,
                },
            }),
            false,
        );

        // Every conversation row is gone; the shell, its output index
        // and the unrelated approval stay. The abandoned turn's
        // approval is decided — a reattach never resurrects it.
        assert_eq!(transcript.entries.len(), 1);
        assert!(matches!(transcript.entries[0], Entry::Shell { .. }));
        assert_eq!(transcript.may_rewind_boundary, Some(1));
        assert_eq!(transcript.may_rewind_prompts, Some(1));
        assert_eq!(transcript.pending_approvals.len(), 1);
        assert_eq!(transcript.pending_approvals[0].id, merge);
        assert!(!transcript.turn_active);

        // A post-reset live tail grows past the boundary — the fresh
        // turn's own prompt echo lands after the marker.
        transcript.apply_item(
            &item(ClientEvent::UserMessage {
                text: "fresh prompt".to_owned(),
                origin: flyco_core::MessageOrigin::User,
            }),
            false,
        );

        transcript.splice_retained(&retained_fixture());

        // The splice lands at the boundary, before the live tail —
        // shell first, the retained rows, then the fresh echo.
        let kinds: Vec<&'static str> = transcript
            .entries
            .iter()
            .map(|entry| match entry {
                Entry::Shell { .. } => "shell",
                Entry::User { .. } => "user",
                Entry::Assistant { .. } => "assistant",
                Entry::Tool { .. } => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["shell", "user", "assistant", "tool", "user"]);
        assert!(matches!(
            &transcript.entries[1],
            Entry::User { text } if text.contains("[notes.txt]")
        ));
        assert!(matches!(
            &transcript.entries[4],
            Entry::User { text } if text == "fresh prompt"
        ));
        assert!(transcript.may_rewind_boundary.is_none());
        assert!(transcript.may_rewind_prompts.is_none());
    }

    /// The retained rows a marker's read answers — the prompt that
    /// stayed, its reply, and the call its turn ran.
    fn retained_fixture() -> Vec<flyco_core::may::MayHistoryEntry> {
        vec![
            flyco_core::may::MayHistoryEntry::User {
                id: "1".to_owned(),
                text: "same prompt".to_owned(),
                attachments: vec!["notes.txt".to_owned()],
            },
            flyco_core::may::MayHistoryEntry::Assistant {
                id: "2".to_owned(),
                text: "the reply".to_owned(),
                thinking: None,
            },
            flyco_core::may::MayHistoryEntry::Tool {
                id: "3".to_owned(),
                name: "Bash".to_owned(),
                arguments: "{\"command\":\"ls\"}".to_owned(),
                status: "completed".to_owned(),
                result: None,
            },
        ]
    }

    /// A replayed marker clears the same way — the catch-up reaches the
    /// reducer through the same `apply_item`.
    #[test]
    fn a_replayed_may_rewound_marker_clears_the_cut_the_same_way() {
        let mut transcript = SessionTranscript::new(may_detail());
        let session = transcript.id;
        transcript.apply_item(
            &crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event: ClientEvent::UserMessage {
                    text: "prompt".to_owned(),
                    origin: flyco_core::MessageOrigin::User,
                },
            }),
            true,
        );
        transcript.apply_item(
            &crate::follow::Item::Replayed(flyco_core::wire::StoredEvent {
                seq: 7,
                at_unix: 0,
                event: serde_json::json!({
                    "type": "harness",
                    "event": {"type": "may_rewound", "retained_prompts": 0},
                }),
            }),
            true,
        );
        assert!(transcript.entries.is_empty());
        assert_eq!(transcript.may_rewind_boundary, Some(0));
        assert_eq!(transcript.may_rewind_prompts, Some(0));
        // A cut to nothing splices nothing — the boundary closes empty.
        transcript.splice_retained(&[]);
        assert!(transcript.may_rewind_boundary.is_none());
    }

    /// A replay-gap `may_history_synced` marker clears the same way —
    /// no rewind side effect, and the retained splice restores the
    /// conversation under the post-marker live tail.
    #[test]
    fn a_may_history_synced_marker_clears_the_cut_and_the_splice_restores() {
        let mut transcript = SessionTranscript::new(may_detail());
        let session = transcript.id;
        let (_approval, merge) = feed_cut_timeline(&mut transcript);
        let item = |event: ClientEvent| {
            crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event,
            })
        };

        transcript.apply_item(
            &item(ClientEvent::Harness {
                event: flyco_core::HarnessEvent::MayHistorySynced {
                    retained_prompts: 1,
                },
            }),
            false,
        );
        assert_eq!(transcript.entries.len(), 1);
        assert!(matches!(transcript.entries[0], Entry::Shell { .. }));
        assert_eq!(transcript.may_rewind_boundary, Some(1));
        assert_eq!(transcript.pending_approvals.len(), 1);
        assert_eq!(transcript.pending_approvals[0].id, merge);

        // The post-marker live tail precedes the splice's answer.
        transcript.apply_item(
            &item(ClientEvent::UserMessage {
                text: "fresh prompt".to_owned(),
                origin: flyco_core::MessageOrigin::User,
            }),
            false,
        );
        transcript.splice_retained(&retained_fixture());
        let kinds: Vec<&'static str> = transcript
            .entries
            .iter()
            .map(|entry| match entry {
                Entry::Shell { .. } => "shell",
                Entry::User { .. } => "user",
                Entry::Assistant { .. } => "assistant",
                Entry::Tool { .. } => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["shell", "user", "assistant", "tool", "user"]);
        assert!(transcript.may_rewind_boundary.is_none());
    }

    /// The `MayTurns` `BgResult` a History read answers with.
    async fn feed_history_reply<'a>(
        api: &'a Api,
        app: &mut AppState,
        follow: &mut Option<(SessionId, Follow<'a>)>,
        bg_tx: &mpsc::UnboundedSender<BgResult>,
        session: SessionId,
        generation: u64,
    ) {
        handle_bg_result(
            api,
            app,
            follow,
            bg_tx,
            BgResult::MayReply {
                session,
                generation,
                result: Ok(MayReply::History {
                    entries: vec![],
                    before: None,
                    archived: false,
                    revision: "r1".to_owned(),
                }),
            },
        )
        .await;
    }

    /// Only a user-triggered latest History read may seed a pending
    /// splice — an older page, a stale-read page or a second call while
    /// one runs all keep their rows and never restart it.
    #[tokio::test]
    async fn a_may_timeline_seed_only_follows_a_user_latest_history_read() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let session = app.session.as_ref().expect("a session").id;
        app.session.as_mut().expect("a session").may_rewind_prompts = Some(2);
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel::<BgResult>();
        let mut follow = None;

        // Opening /history is a user-triggered latest read — its reply
        // seeds the pending splice (and consumes the receipt).
        open_may_turns(
            &api,
            &mut app,
            &bg_tx,
            TurnView::History,
            "",
            flyco_core::may::MayDelivery::Start,
        );
        let Some(Overlay::MayTurns(overlay)) = &app.overlay else {
            panic!("the panel opened");
        };
        let open_gen = overlay.generation;
        assert_eq!(app.may_timeline_retry_generation, Some(open_gen));
        feed_history_reply(&api, &mut app, &mut follow, &bg_tx, session, open_gen).await;
        assert!(
            app.may_timeline_loading,
            "the user's latest History read seeds the pending splice"
        );
        assert_eq!(app.may_timeline_retry_generation, None);
        if let Some(handle) = app.may_timeline_abort.take() {
            handle.abort();
        }

        // A stale-read page (read fired before the reset) is discarded
        // by the overlay and never seeds.
        app.may_timeline_loading = false;
        let Some(Overlay::MayTurns(overlay)) = &mut app.overlay else {
            panic!("the panel is open");
        };
        overlay.loading = true;
        overlay.reset_wind(); // arms discard_stale_read
        app.may_generation += 1;
        let stale_gen = app.may_generation;
        overlay.generation = stale_gen;
        overlay.loading = false;
        app.may_timeline_retry_generation = Some(stale_gen);
        feed_history_reply(&api, &mut app, &mut follow, &bg_tx, session, stale_gen).await;
        assert!(
            !app.may_timeline_loading,
            "a discarded stale read never seeds the splice"
        );

        // An Older page answer — even a successful one — is not the
        // latest read; it never seeds.
        let Some(Overlay::MayTurns(overlay)) = &mut app.overlay else {
            panic!("the panel is open");
        };
        overlay.apply(&MayReply::History {
            entries: vec![],
            before: Some("5".to_owned()),
            archived: false,
            revision: "r1".to_owned(),
        });
        let outcome = crate::tui::may_turns::key(
            overlay,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('o'),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        assert!(matches!(
            outcome,
            crate::tui::may_turns::TurnsOutcome::Older
        ));
        app.may_generation += 1;
        let older_gen = app.may_generation;
        overlay.generation = older_gen;
        app.may_timeline_retry_generation = Some(older_gen);
        feed_history_reply(&api, &mut app, &mut follow, &bg_tx, session, older_gen).await;
        assert!(
            !app.may_timeline_loading,
            "an older page never seeds the splice"
        );
    }

    /// A `may_history_synced` marker through `handle_stream_event`
    /// does the same work a rewind's marker does: the open History
    /// panel's armed rewind drops, the retained read starts — and a
    /// follow-up marker to nothing cancels it.
    #[tokio::test]
    async fn a_may_history_synced_marker_resets_the_open_panel_and_reads() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let session = app.session.as_ref().expect("a session").id;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel::<BgResult>();
        let mut follow = None;

        open_may_turns(
            &api,
            &mut app,
            &bg_tx,
            TurnView::History,
            "",
            flyco_core::may::MayDelivery::Start,
        );
        let open_gen = app
            .may_timeline_retry_generation
            .expect("the open's receipt");
        feed_history_reply(&api, &mut app, &mut follow, &bg_tx, session, open_gen).await;
        let Some(Overlay::MayTurns(overlay)) = &mut app.overlay else {
            panic!("the panel opened");
        };
        overlay.apply(&MayReply::History {
            entries: vec![flyco_core::may::MayHistoryEntry::User {
                id: "3".to_owned(),
                text: "the prompt".to_owned(),
                attachments: vec![],
            }],
            before: None,
            archived: false,
            revision: "r1".to_owned(),
        });
        let outcome = crate::tui::may_turns::key(
            overlay,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('r'),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        assert!(matches!(outcome, crate::tui::may_turns::TurnsOutcome::None));
        assert_eq!(overlay.rewind_armed(), Some("3"));

        let marker = |retained_prompts| {
            (
                session,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session,
                    seq: None,
                    at_unix: 0,
                    event: ClientEvent::Harness {
                        event: flyco_core::HarnessEvent::MayHistorySynced { retained_prompts },
                    },
                })),
            )
        };
        handle_stream_event(&api, &mut app, &mut follow, &bg_tx, marker(1));
        let Some(Overlay::MayTurns(overlay)) = &app.overlay else {
            panic!("the panel is open");
        };
        assert_eq!(overlay.rewind_armed(), None, "the marker disarms");
        assert!(app.may_timeline_loading, "the retained read started");
        // Nothing to retain: the pending read aborts.
        handle_stream_event(&api, &mut app, &mut follow, &bg_tx, marker(0));
        assert!(!app.may_timeline_loading && app.may_timeline_abort.is_none());
    }

    /// A refused retained read names a wait — a new marker inside it
    /// must not spend another request.
    #[tokio::test]
    async fn a_may_rewound_inside_the_cooldown_asks_nothing() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        app.session = Some(SessionTranscript::new(may_detail()));
        let session = app.session.as_ref().expect("a session").id;
        app.session.as_mut().expect("a session").may_rewind_prompts = Some(1);
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel::<BgResult>();
        let mut follow = None;

        // The failed read latches a wait.
        app.may_timeline_generation += 1;
        let timeline_gen = app.may_timeline_generation;
        app.may_timeline_loading = true;
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayTimeline {
                session,
                generation: timeline_gen,
                result: Err(crate::Failure::refused(
                    crate::Exit::Problem,
                    "rate limited",
                    Some(std::time::Duration::from_secs(3600)),
                )),
            },
        )
        .await;
        assert!(app.may_timeline_retry_after.is_some());
        assert!(!app.may_timeline_loading);

        // Markers inside the wait — a cut to zero then a fresh cut to
        // three: the reducer records each, no read fires for either.
        for retained_prompts in [0_u64, 3] {
            handle_stream_event(
                &api,
                &mut app,
                &mut follow,
                &bg_tx,
                (
                    session,
                    Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                        session,
                        seq: None,
                        at_unix: 0,
                        event: ClientEvent::Harness {
                            event: flyco_core::HarnessEvent::MayRewound { retained_prompts },
                        },
                    })),
                ),
            );
            assert!(
                !app.may_timeline_loading && app.may_timeline_abort.is_none(),
                "inside Retry-After a marker asks for nothing"
            );
        }
    }

    /// The stored status maps honestly — running stays running, an
    /// unknown word is a failure, and success needs a clean result.
    #[test]
    fn a_may_rewound_tool_status_maps_honestly() {
        let mut transcript = SessionTranscript::new(may_detail());
        let session = transcript.id;
        transcript.apply_item(
            &crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event: ClientEvent::Harness {
                    event: flyco_core::HarnessEvent::MayRewound {
                        retained_prompts: 1,
                    },
                },
            }),
            false,
        );
        let tool =
            |id: &str, status: &str, result: Option<&str>| flyco_core::may::MayHistoryEntry::Tool {
                id: id.to_owned(),
                name: "Bash".to_owned(),
                arguments: "plain text args".to_owned(),
                status: status.to_owned(),
                result: result.map(str::to_owned),
            };
        transcript.splice_retained(&[
            flyco_core::may::MayHistoryEntry::User {
                id: "1".to_owned(),
                text: "p".to_owned(),
                attachments: vec![],
            },
            tool("10", "running", None),
            tool("11", "stopped", None),
            tool("12", "completed", Some("{\"kind\":\"error\"}")),
            tool("13", "completed", None),
            tool("14", "done", Some("{\"kind\":\"ok\"}")),
        ]);
        let oks: Vec<(String, Option<bool>)> = transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { call_id, ok, .. } => Some((call_id.clone(), *ok)),
                _ => None,
            })
            .collect();
        assert_eq!(
            oks,
            [
                ("may-tool-10".to_owned(), None),
                ("may-tool-11".to_owned(), Some(false)),
                ("may-tool-12".to_owned(), Some(false)),
                ("may-tool-13".to_owned(), Some(true)),
                ("may-tool-14".to_owned(), Some(true)),
            ]
        );
    }

    /// A stub control plane on an ephemeral loopback port — answers
    /// `200 {}` and logs every full request so a test can assert the
    /// exact path and body that went out.
    async fn stub_api() -> (Api, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a stub server");
        let port = listener.local_addr().expect("a bound port").port();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = std::sync::Arc::clone(&shared);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    let mut expected: Option<usize> = None;
                    loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                        let text = String::from_utf8_lossy(&request);
                        if expected.is_none() {
                            let Some((head, _)) = text.split_once("\r\n\r\n") else {
                                continue;
                            };
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            expected = Some(head.len() + 4 + len);
                        }
                        if request.len() >= expected.unwrap_or(usize::MAX) {
                            break;
                        }
                    }
                    log.lock()
                        .expect("request log")
                        .push(String::from_utf8_lossy(&request).to_string());
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                              content-length: 2\r\nconnection: close\r\n\r\n{}",
                        )
                        .await;
                });
            }
        });
        (
            Api::new(
                format!("http://127.0.0.1:{port}").parse().expect("a url"),
                None,
            ),
            log,
        )
    }

    /// Attaches a May session when there is none and raises one pending
    /// approval on it — the current session is always reused.
    fn app_with_may_and_approval(app: &mut AppState, input: serde_json::Value) -> ApprovalId {
        if app.session.is_none() {
            app.session = Some(SessionTranscript::new(may_detail()));
        }
        let session = app.session.as_ref().expect("a session").id;
        let id = ApprovalId::generate();
        app.session.as_mut().expect("a session").apply_item(
            &crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event: ClientEvent::ApprovalPending {
                    id,
                    payload: flyco_core::wire::ApprovalPayload::ToolUse {
                        tool: "permission:write".to_owned(),
                        input,
                    },
                },
            }),
            false,
        );
        id
    }

    /// Decides an approval by event — the way another viewer's answer
    /// lands on this client.
    fn decide_approval(app: &mut AppState, id: ApprovalId) {
        let session = app.session.as_ref().expect("a session").id;
        app.session.as_mut().expect("a session").apply_item(
            &crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                session,
                seq: None,
                at_unix: 0,
                event: ClientEvent::ApprovalDecided {
                    id,
                    decision: ApprovalDecision::Denied,
                },
            }),
            false,
        );
    }

    /// `a` decides the approval the draft was typed under — over the
    /// real wire, naming that approval — and the key never lands in the
    /// prompt history.
    #[tokio::test]
    async fn a_may_approval_decides_only_the_bound_front() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let id = app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));

        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert_eq!(app.approval_draft.map(|(_, a)| a), Some(id));
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );

        let result = tokio::time::timeout(std::time::Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("the decision goes out")
            .expect("a result");
        assert!(matches!(
            result,
            BgResult::OutboundDone {
                action: "approval",
                result: Ok(()),
                ..
            }
        ));
        let sent = log.lock().expect("request log");
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].starts_with(&format!("POST /v1/approvals/{id}/decision")),
            "the bound approval is named: {}",
            sent[0]
        );
        assert!(
            sent[0].contains(r#""decision":"approved""#),
            "approves: {}",
            sent[0]
        );
        drop(sent);
        app.composer.history_prev();
        assert_eq!(app.composer.text(), "", "the `a` must not be recallable");
    }

    /// The front moved while typing (answered elsewhere and replaced):
    /// the stale `a` is discarded — no request, no chat, one notice.
    #[tokio::test]
    async fn a_stale_approval_draft_decides_nothing_on_the_new_front() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let id = app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));

        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        decide_approval(&mut app, id);
        app_with_may_and_approval(&mut app, serde_json::json!({"script": "pwd"}));
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );

        // Nothing spawned: the sender count never moved on the current
        // thread — no decision and no chat left the app.
        assert_eq!(bg_tx.strong_count(), 1, "nothing was spawned");
        assert!(log.lock().expect("request log").is_empty());
        let session = app.session.as_ref().expect("a session");
        assert!(
            session
                .entries
                .iter()
                .any(|e| matches!(e, Entry::Notice { text } if text.contains("already decided"))),
            "the discard notice is shown"
        );
        app.composer.history_prev();
        assert_eq!(app.composer.text(), "");
    }

    /// Same discard when the approval simply goes away with no
    /// replacement — the stale key dies with a notice.
    #[tokio::test]
    async fn a_stale_approval_draft_decides_nothing_when_removed() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let id = app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));

        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        decide_approval(&mut app, id);
        assert!(app.pending_approval().is_none());
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );

        assert_eq!(bg_tx.strong_count(), 1, "nothing was spawned");
        assert!(log.lock().expect("request log").is_empty());
    }

    /// A draft older than the approval is never converted: the lone
    /// `a` stays a warning, not a decision and not a message.
    #[tokio::test]
    async fn an_approval_arriving_mid_draft_cannot_take_the_draft() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        app.session = Some(SessionTranscript::new(may_detail()));

        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert_eq!(app.approval_draft, None);
        app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));
        handle_main_key(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );

        assert_eq!(bg_tx.strong_count(), 1, "nothing was spawned");
        assert!(log.lock().expect("request log").is_empty());
    }

    /// Plain `yes`/`no` with nothing pending is chat — regression for
    /// the synonyms being swallowed outside approvals.
    #[tokio::test]
    async fn no_approval_pending_means_yes_and_no_are_chat() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        app.session = Some(SessionTranscript::new(may_detail()));
        let session = app.session.as_ref().expect("a session").id;

        for text in ["yes", "no"] {
            app.composer.set_text(text);
            handle_main_key(
                &api,
                &mut app,
                &mut follow,
                &bg_tx,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            );
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("the first message goes out");
        tokio::time::timeout(std::time::Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("the second message goes out");
        let sent = log.lock().expect("request log");
        let messages = sent
            .iter()
            .filter(|r| r.starts_with(&format!("POST /v1/sessions/{session}/messages")))
            .count();
        assert_eq!(messages, 2, "both lines were chat: {sent:?}");
        drop(sent);
    }

    /// F2 opens the detail bound to the current front; Enter decides
    /// nothing, a plain `d` decides the bound id, and a modified `a`
    /// (Ctrl/Alt) never does.
    #[tokio::test]
    async fn f2_approval_view_is_bound_and_only_plain_keys_decide() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let id = app_with_may_and_approval(
            &mut app,
            serde_json::json!({"script": "rm -rf /tmp/x", "mode": "write"}),
        );

        let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        handle_terminal_event(&api, &mut app, &mut follow, &bg_tx, press(KeyCode::F(2)));
        assert!(matches!(
            &app.overlay,
            Some(Overlay::MayApproval(bound, _)) if *bound == id
        ));

        handle_terminal_event(&api, &mut app, &mut follow, &bg_tx, press(KeyCode::Enter));
        assert!(app.overlay.is_some(), "Enter neither closes nor decides");
        assert_eq!(bg_tx.strong_count(), 1, "Enter spawned nothing");

        // Modified `a` is not an allow.
        handle_terminal_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
        );
        handle_terminal_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)),
        );
        assert_eq!(bg_tx.strong_count(), 1, "modified keys spawned nothing");
        assert!(app.overlay.is_some(), "the view stays open");

        handle_terminal_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            press(KeyCode::Char('d')),
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("the decision goes out")
            .expect("a result");
        assert!(matches!(
            result,
            BgResult::OutboundDone {
                action: "approval",
                result: Ok(()),
                ..
            }
        ));
        assert!(app.overlay.is_none());
        let sent = log.lock().expect("request log");
        assert!(
            sent.iter().any(
                |r| r.starts_with(&format!("POST /v1/approvals/{id}/decision"))
                    && r.contains(r#""decision":"denied""#)
            ),
            "the bound id was denied: {sent:?}"
        );
        drop(sent);
    }

    /// A view left over a decided approval closes and its decision keys
    /// never reach the replacement front.
    #[tokio::test]
    async fn a_stale_approval_view_closes_and_swallows_keys() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let id = app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));

        open_approval_detail(&mut app);
        assert!(app.overlay.is_some());

        decide_approval(&mut app, id);
        app_with_may_and_approval(&mut app, serde_json::json!({"script": "pwd"}));
        handle_terminal_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        );
        assert!(app.overlay.is_none());
        assert_eq!(bg_tx.strong_count(), 1, "the stale view spawned nothing");
        assert!(log.lock().expect("request log").is_empty());
    }

    /// F2 and Esc leave the composer untouched.
    #[tokio::test]
    async fn f2_approval_view_and_esc_leave_the_composer_alone() {
        let (api, _log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));
        app.composer.set_text("draft");

        let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        handle_terminal_event(&api, &mut app, &mut follow, &bg_tx, press(KeyCode::F(2)));
        assert_eq!(app.composer.text(), "draft");
        handle_terminal_event(&api, &mut app, &mut follow, &bg_tx, press(KeyCode::Esc));
        assert_eq!(app.composer.text(), "draft");
        assert!(app.overlay.is_none());
    }

    /// The dock offers `[F2] Details` to a May session — even on a
    /// narrow 60-column terminal — and nothing to other harnesses.
    #[test]
    fn the_approval_dock_offers_f2_details_on_may() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app();
        app_with_may_and_approval(&mut app, serde_json::json!({"script": "ls"}));

        let mut terminal = Terminal::new(TestBackend::new(60, 24)).expect("terminal");
        terminal
            .draw(|frame| render::draw(frame, &app))
            .expect("draw");
        let text = (0..24)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[F2] Details"), "the F2 hint is drawn");
    }

    /// The detail paints the whole payload: with a 35-line script the
    /// last line is NOT on the first draw and `PageDown` reaches it.
    #[tokio::test]
    async fn the_approval_detail_pages_to_the_last_line() {
        use ratatui::{Terminal, backend::TestBackend};
        let (api, _log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let script = (1..=35)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app_with_may_and_approval(
            &mut app,
            serde_json::json!({"reason": "needs cleaning", "script": script}),
        );
        open_approval_detail(&mut app);

        let mut terminal = Terminal::new(TestBackend::new(90, 30)).expect("terminal");
        let frame_text = |app: &AppState, terminal: &mut Terminal<TestBackend>| {
            terminal
                .draw(|frame| render::draw(frame, app))
                .expect("draw");
            (0..30)
                .map(|y| {
                    (0..90)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let top = frame_text(&app, &mut terminal);
        assert!(top.contains("line 1"), "the start shows");
        assert!(top.contains("needs cleaning"), "the reason shows");
        assert!(!top.contains("line 35"), "the end is below the fold");

        for _ in 0..4 {
            handle_terminal_event(
                &api,
                &mut app,
                &mut follow,
                &bg_tx,
                Event::Key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
            );
        }
        let bottom = frame_text(&app, &mut terminal);
        assert!(bottom.contains("line 35"), "the last line is reachable");
    }

    /// A splice with no boundary owes nothing — it never appends a
    /// guess to the live tail.
    #[test]
    fn a_may_rewound_splice_without_a_boundary_lands_nothing() {
        let mut transcript = SessionTranscript::new(may_detail());
        transcript.splice_retained(&retained_fixture());
        assert!(transcript.entries.is_empty());
        assert!(transcript.may_rewind_prompts.is_none());
    }

    /// `/profile` on a May session opens the surface and fires its first
    /// read; on another harness it refuses before any panel.
    #[tokio::test]
    async fn a_profile_slash_opens_the_profiles_surface_may_only() {
        let api = Api::new("http://localhost".parse().expect("a url"), None);
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        app.session = Some(SessionTranscript::new(bound_may_detail()));

        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Profiles,
            "",
        );
        assert!(
            matches!(&app.overlay, Some(Overlay::MayProfiles(overlay)) if overlay.loading),
            "/profile opens the surface"
        );
        app.overlay = None;

        let mut detail = may_detail();
        detail.summary.harness = HarnessKind::Codex;
        app.session = Some(SessionTranscript::new(detail));
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Profiles,
            "",
        );
        assert!(app.overlay.is_none(), "no surface on a Codex session");
    }

    /// A Profiles reply binds to its overlay's generation — a stale one
    /// never lands, and an edit dispatches `EditProfiles` naming the
    /// view's own profile and revision.
    #[tokio::test]
    async fn a_profiles_reply_binds_and_an_edit_dispatches() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }
        app.overlay = Some(Overlay::MayProfiles(Box::new(
            crate::tui::may_profiles::MayProfilesOverlay::new(session, 4),
        )));

        let reply = || MayReply::Profiles {
            view: flyco_core::may::MayProfileView {
                revision: "rev-1".to_owned(),
                profiles: vec![flyco_core::may::MayProfileRow {
                    id: "prof-1".to_owned(),
                    name: "Daily".to_owned(),
                    icon: None,
                    slug: None,
                    environment: flyco_core::may::MayProfileEnvironment::Local,
                    location_aware: false,
                    pinned_limit: 10,
                    sort_order: 0,
                }],
                selected: "prof-1".to_owned(),
                current: "prof-1".to_owned(),
                folders: vec![],
                session: Some(flyco_core::may::MayProfileSession {
                    title: None,
                    pinned: false,
                    archived: false,
                    folder_id: None,
                }),
            },
        };

        // A stale generation lands nowhere.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 3,
                result: Ok(reply()),
            },
        )
        .await;
        assert!(
            matches!(&app.overlay, Some(Overlay::MayProfiles(overlay)) if overlay.loading),
            "a stale reply leaves it loading"
        );

        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Ok(reply()),
            },
        )
        .await;
        let Some(Overlay::MayProfiles(overlay)) = &app.overlay else {
            panic!("the surface is open");
        };
        assert!(!overlay.loading && overlay.view().is_some());

        // `r` opens the rename editor; Enter submits the prefilled
        // name — the write dispatches.
        for key in [KeyCode::Char('r'), KeyCode::Enter] {
            handle_may_profiles_key(
                &api,
                &mut app,
                &bg_tx,
                KeyEvent::new(key, KeyModifiers::NONE),
            );
        }
        let Some(Overlay::MayProfiles(overlay)) = &app.overlay else {
            panic!("the surface is open");
        };
        assert!(overlay.loading, "the write is in flight");
        tokio::time::timeout(Duration::from_secs(5), bg_rx.recv())
            .await
            .expect("the edit answered in time");

        // The spawned request went through the action route — the wire
        // body names the selected profile, the view's revision and the
        // typed change.
        let requests = log.lock().expect("request log").clone();
        let posted = requests
            .iter()
            .find(|r| r.contains("may"))
            .expect("a May action was posted");
        assert!(posted.contains("\"edit_profiles\""), "{posted}");
        assert!(posted.contains("\"rev-1\""), "{posted}");
        assert!(posted.contains("\"prof-1\""), "{posted}");
        assert!(posted.contains("\"rename_profile\""), "{posted}");
    }

    /// A machine disconnect while an automation sheet is open closes
    /// the overlay outright — a reply that lands afterwards has
    /// nowhere to go.
    #[tokio::test]
    async fn a_disconnect_drops_the_automation_overlay_for_good() {
        let (api, _log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }
        app.overlay = Some(Overlay::MayProfiles(Box::new(
            crate::tui::may_profiles::MayProfilesOverlay::new(session, 4),
        )));
        let sleep = |revision: &str, asleep: bool| MayReply::Workspace {
            view: flyco_core::may::MayWorkspaceView::Sleep {
                revision: revision.to_owned(),
                asleep,
                here: true,
                reminders: 0,
            },
        };
        let ssh = |revision: &str| MayReply::Workspace {
            view: flyco_core::may::MayWorkspaceView::Ssh {
                sheet: Box::new(flyco_core::may::MaySshSheet {
                    revision: revision.to_owned(),
                    profile: "prof-1".to_owned(),
                    servers: vec![flyco_core::may::MaySshServer {
                        name: "build".to_owned(),
                        target: "builder.example".to_owned(),
                        platform: flyco_core::may::MaySshPlatform {
                            os: "Linux".to_owned(),
                            arch: "x86_64".to_owned(),
                        },
                        attached: false,
                    }],
                }),
            },
        };
        let Some(Overlay::MayProfiles(overlay)) = &mut app.overlay else {
            panic!("the overlay is open");
        };
        overlay.apply(&sleep("s1", true));
        assert!(overlay.is_automation());
        // An open SSH sheet disarms the same way.
        overlay.apply(&ssh("r1"));
        assert!(overlay.is_automation());

        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            (
                session,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session,
                    seq: None,
                    at_unix: 0,
                    event: ClientEvent::MachineConnection { connected: false },
                })),
            ),
        );
        assert!(app.overlay.is_none(), "the automation overlay closed");

        // The stale reply that was already in flight lands nowhere —
        // the overlay never re-opens from a background result.
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Ok(sleep("s2", false)),
            },
        )
        .await;
        assert!(app.overlay.is_none(), "no surface reopened");
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Ok(ssh("r2")),
            },
        )
        .await;
        assert!(app.overlay.is_none(), "no SSH surface reopened");
    }

    /// The browser overlay answers its own session's live stream — a
    /// pause closes it, a machine loss clears the lease, and another
    /// session's events never reach it.
    #[tokio::test]
    async fn the_browser_overlay_answers_only_its_sessions_stream() {
        let (api, _log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        let other = SessionId::generate();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }
        app.overlay = Some(Overlay::Browser(Box::new(
            crate::tui::browser::Browser::new(session, api.clone()),
        )));
        let live = |id: SessionId, event: ClientEvent| {
            (
                id,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session: id,
                    seq: None,
                    at_unix: 0,
                    event,
                })),
            )
        };
        // Another session's disconnect is not this overlay's business.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            live(other, ClientEvent::MachineConnection { connected: false }),
        );
        let Some(Overlay::Browser(browser)) = &app.overlay else {
            panic!("the overlay stayed for the wrong session");
        };
        assert!(!browser.is_downed());

        // Its own machine loss clears the lease — the view stays open
        // for the reconnect, dead.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            live(session, ClientEvent::MachineConnection { connected: false }),
        );
        let Some(Overlay::Browser(browser)) = &app.overlay else {
            panic!("the overlay survived to reconnect");
        };
        assert!(browser.is_downed());

        // A pause closes the view outright — its takeover belonged to
        // a live session.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            live(
                session,
                ClientEvent::SessionStateChanged {
                    state: SessionState::Paused,
                },
            ),
        );
        assert!(app.overlay.is_none(), "the browser overlay closed");
    }

    #[tokio::test]
    async fn a_machine_loss_retires_an_armed_repos_review() {
        let (api, _log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        let other = SessionId::generate();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }
        app.overlay = Some(Overlay::MayWork(Box::new(MayWorkOverlay::new(
            WorkView::Repositories,
            session,
            1,
        ))));
        let live = |id: SessionId, event: ClientEvent| {
            (
                id,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session: id,
                    seq: None,
                    at_unix: 0,
                    event,
                })),
            )
        };
        // Another session's machine loss is not this panel's.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            live(other, ClientEvent::MachineConnection { connected: false }),
        );
        assert!(matches!(app.overlay, Some(Overlay::MayWork(_))));
        // Its own — the panel and any armed call die with the link.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            live(session, ClientEvent::MachineConnection { connected: false }),
        );
        assert!(app.overlay.is_none());
    }
    /// `/browser` opens only on an active session.
    #[tokio::test]
    async fn browser_overlay_needs_an_active_session() {
        let (api, _log) = stub_api().await;
        let mut app = app();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.state = SessionState::Paused;
        }
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Browser,
            "",
        );
        assert!(app.overlay.is_none());
        if let Some(attached) = &mut app.session {
            attached.state = SessionState::Active;
        }
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Browser,
            "",
        );
        assert!(matches!(app.overlay, Some(Overlay::Browser(_))));
    }

    /// A session plus its open profiles surface.
    fn profiles_app(session: SessionId) -> AppState {
        let mut app = app();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }
        app.overlay = Some(Overlay::MayProfiles(Box::new(
            crate::tui::may_profiles::MayProfilesOverlay::new(session, 4),
        )));
        app
    }

    /// A selected profile binds its own view to the next write — the
    /// `Load` re-reads under the focused id and the following edit names
    /// that view's selected profile and revision, never the old one's.
    #[tokio::test]
    async fn a_selected_profile_binds_the_wire_write() {
        let (api, log) = stub_api().await;
        let session = SessionId::generate();
        let mut app = profiles_app(session);
        let mut follow = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        let row = |id: &str, name: &str, order: i32| flyco_core::may::MayProfileRow {
            id: id.to_owned(),
            name: name.to_owned(),
            icon: None,
            slug: None,
            environment: flyco_core::may::MayProfileEnvironment::Local,
            location_aware: false,
            pinned_limit: 10,
            sort_order: order,
        };
        let view = |selected: &str, revision: &str| MayReply::Profiles {
            view: flyco_core::may::MayProfileView {
                revision: revision.to_owned(),
                profiles: vec![row("prof-1", "Daily", 0), row("prof-2", "Other", 1)],
                selected: selected.to_owned(),
                current: "prof-1".to_owned(),
                folders: vec![],
                session: None,
            },
        };
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Ok(view("prof-1", "rev-1")),
            },
        )
        .await;

        // Highlight `prof-2` without Enter — 'd' refuses; Enter loads
        // it and the wire read names prof-2.
        for code in [KeyCode::Down, KeyCode::Char('d'), KeyCode::Enter] {
            handle_may_profiles_key(
                &api,
                &mut app,
                &bg_tx,
                KeyEvent::new(code, KeyModifiers::NONE),
            );
        }
        tokio::time::timeout(Duration::from_secs(5), bg_rx.recv())
            .await
            .expect("the select read spawned");
        let posted = log
            .lock()
            .expect("request log")
            .iter()
            .find(|r| r.contains("may"))
            .cloned()
            .expect("a May action was posted");
        assert!(posted.contains("\"prof-2\""), "{posted}");
        assert!(!posted.contains("edit_profiles"), "{posted}");

        // The fresh view answers under the Load's own generation; the
        // rename now targets prof-2 and signs rev-2.
        let generation = match &app.overlay {
            Some(Overlay::MayProfiles(o)) => o.generation,
            _ => panic!("the surface is open"),
        };
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation,
                result: Ok(view("prof-2", "rev-2")),
            },
        )
        .await;
        for code in [KeyCode::Char('r'), KeyCode::Enter] {
            handle_may_profiles_key(
                &api,
                &mut app,
                &bg_tx,
                KeyEvent::new(code, KeyModifiers::NONE),
            );
        }
        tokio::time::timeout(Duration::from_secs(5), bg_rx.recv())
            .await
            .expect("the rename write spawned");
        let posted = log
            .lock()
            .expect("request log")
            .iter()
            .rfind(|r| r.contains("may"))
            .cloned()
            .expect("the write posted");
        for needle in ["edit_profiles", "prof-2", "rev-2", "rename_profile"] {
            assert!(posted.contains(needle), "{posted}");
        }
    }

    /// An armed confirm dies with the view it armed on — a fresh reply
    /// drops it and `y` after the refresh posts nothing.
    #[tokio::test]
    async fn a_stale_profiles_confirm_never_posts_against_a_fresh_view() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }
        app.overlay = Some(Overlay::MayProfiles(Box::new(
            crate::tui::may_profiles::MayProfilesOverlay::new(session, 4),
        )));

        let reply = |revision: &str| MayReply::Profiles {
            view: flyco_core::may::MayProfileView {
                revision: revision.to_owned(),
                profiles: vec![flyco_core::may::MayProfileRow {
                    id: "prof-1".to_owned(),
                    name: "Daily".to_owned(),
                    icon: None,
                    slug: None,
                    environment: flyco_core::may::MayProfileEnvironment::Local,
                    location_aware: false,
                    pinned_limit: 10,
                    sort_order: 0,
                }],
                selected: "prof-1".to_owned(),
                current: "prof-2".to_owned(),
                folders: vec![flyco_core::may::MayFolder {
                    id: "fold-1".to_owned(),
                    name: "reviews".to_owned(),
                    sort_order: 0,
                }],
                session: None,
            },
        };
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Ok(reply("rev-1")),
            },
        )
        .await;

        // Down onto the folder row, arm the delete, then a fresh view
        // lands — the arm dies with the old view.
        for code in [KeyCode::Down, KeyCode::Char('d')] {
            handle_may_profiles_key(
                &api,
                &mut app,
                &bg_tx,
                KeyEvent::new(code, KeyModifiers::NONE),
            );
        }
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Ok(reply("rev-2")),
            },
        )
        .await;
        handle_may_profiles_key(
            &api,
            &mut app,
            &bg_tx,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        );
        let requests = log.lock().expect("request log").clone();
        assert!(
            requests.iter().all(|r| !r.contains("may")),
            "the stale confirm posted nothing: {requests:?}"
        );
        assert_eq!(
            bg_tx.strong_count(),
            1,
            "no read or write spawned for the stale confirm"
        );
    }

    /// A `429` on the shared read budget holds the surface too — reopen
    /// and every key stays silent until the deadline; `R` after it
    /// re-reads. The deadline lands even with no overlay open.
    #[tokio::test]
    async fn a_limited_profiles_read_cools_the_next_ones() {
        let (api, log) = stub_api().await;
        let mut app = app();
        let mut follow = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        let session = SessionId::generate();
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        if let Some(attached) = &mut app.session {
            attached.id = session;
        }

        // A 429 lands on the closed surface — the shared deadline still
        // records itself.
        app.may_generation = 4;
        handle_bg_result(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            BgResult::MayReply {
                session,
                generation: 4,
                result: Err(crate::Failure::refused(
                    crate::Exit::Problem,
                    "the budget named a wait".to_owned(),
                    Some(Duration::from_secs(60)),
                )),
            },
        )
        .await;
        assert!(
            app.may_timeline_retry_after.is_some(),
            "the 429 cooled the session's reads"
        );

        // Reopening inside the window shows the failure, never fires.
        execute_slash(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            SlashCommand::Profiles,
            "",
        );
        let Some(Overlay::MayProfiles(overlay)) = &app.overlay else {
            panic!("the surface is open");
        };
        assert!(!overlay.loading, "the cooled open does not dispatch a read");
        assert_eq!(bg_tx.strong_count(), 1, "the cooled open spawned no read");
        assert!(
            log.lock().expect("request log").is_empty(),
            "no request left while cooling"
        );

        // A reconnect inside the window — `All` — is still silent.
        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            (
                session,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session,
                    seq: None,
                    at_unix: 0,
                    event: ClientEvent::MachineConnection { connected: true },
                })),
            ),
        );
        assert_eq!(
            bg_tx.strong_count(),
            1,
            "the reconnect refresh stayed quiet while cooling"
        );
        assert!(
            log.lock().expect("request log").is_empty(),
            "no request left while cooling"
        );
    }
    // ── /cloud ─────────────────────────────────────────────────────────

    /// A stub control plane that answers by path — `/cloud`'s reads and
    /// writes, never a real call.
    struct CloudStub {
        account: ProviderAccountId,
        machine: flyco_core::MachineId,
        /// The machine's lifecycle state — POSTs move it, GETs read it.
        state: std::sync::Arc<std::sync::Mutex<String>>,
        /// The type the machine answer currently names — a test moves
        /// it behind a review's back.
        machine_type: std::sync::Arc<std::sync::Mutex<String>>,
        /// The second catalog offer's price — moved behind an armed
        /// resize to prove the whole offer is re-checked.
        resize_hourly: std::sync::Arc<std::sync::Mutex<i64>>,
        /// Another provider's account `/v1/providers` lists — the
        /// surface must never act on it.
        other_account: ProviderAccountId,
        /// `false` answers the link with `github-scope-missing`.
        link_ready: bool,
    }

    async fn cloud_api(stub: CloudStub) -> (Api, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a stub server");
        let port = listener.local_addr().expect("a bound port").port();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&log);
        let stub = std::sync::Arc::new(stub);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = std::sync::Arc::clone(&shared);
                let stub = std::sync::Arc::clone(&stub);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    let mut expected: Option<usize> = None;
                    loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                        let text = String::from_utf8_lossy(&request);
                        if expected.is_none() {
                            let Some((head, _)) = text.split_once("\r\n\r\n") else {
                                continue;
                            };
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            expected = Some(head.len() + 4 + len);
                        }
                        if request.len() >= expected.unwrap_or(usize::MAX) {
                            break;
                        }
                    }
                    let request_text = String::from_utf8_lossy(&request).to_string();
                    log.lock().expect("request log").push(request_text.clone());
                    let line = request_text.lines().next().unwrap_or_default();
                    let mut parts = line.split(' ');
                    let verb = parts.next().unwrap_or_default();
                    let path = parts.next().unwrap_or_default();
                    let (status, body) = cloud_answer(&stub, verb, path);
                    let body = body.to_string();
                    let answer = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (
            Api::new(
                format!("http://127.0.0.1:{port}").parse().expect("a url"),
                None,
            ),
            log,
        )
    }

    /// One request's status + answer, chosen by verb + path.
    fn cloud_answer(stub: &CloudStub, verb: &str, path: &str) -> (u16, serde_json::Value) {
        let status = |body: serde_json::Value| (200, body);
        match (verb, path) {
            ("GET", "/v1/providers") => status(serde_json::json!([
                {
                    "id": stub.account,
                    "kind": "codespaces",
                    "label": "github-octocat",
                    "linked_at_unix": 1,
                    "monthly_limit": null,
                    "monthly_spent": 0,
                },
                {
                    "id": stub.other_account,
                    "kind": "aws",
                    "label": "aws-prod",
                    "linked_at_unix": 1,
                    "monthly_limit": null,
                    "monthly_spent": 0,
                },
            ])),
            ("GET", p) if p.starts_with("/v1/machines/catalog") => status(serde_json::json!({
                "entries": [
                    cloud_entry(stub.account),
                    serde_json::json!({
                        "provider": "codespaces",
                        "account": stub.account,
                        "region": "WestEurope",
                        "machine_type": "standardLinux64gb",
                        "runtime": "vm",
                        "os": "linux",
                        "capacity": {"vcpus": 8, "memory_mib": 65536},
                        "lineage": {"architecture": "x86_64", "family": "codespaces", "generation": null},
                        "pricing": {
                            "kind": "metered",
                            "on_demand_hourly": *stub.resize_hourly.lock().expect("resize price"),
                            "spot_hourly": null,
                            "minimum": {"hours": 24, "charge": 8_640_000},
                            "storage": {"kind": "per_gib_hourly", "rate": 100},
                        },
                    }),
                ],
                "pending_accounts": [],
            })),
            ("GET", p) if p.starts_with("/v1/sessions/") && p.ends_with("/machine") => {
                let session = p
                    .strip_prefix("/v1/sessions/")
                    .and_then(|rest| rest.strip_suffix("/machine"))
                    .unwrap_or_default();
                status(cloud_machine(stub, session))
            }
            ("POST", p) if p.ends_with("/machine/stop") => {
                *stub.state.lock().expect("state") = "deallocated".to_owned();
                status(serde_json::json!({}))
            }
            ("POST", p) if p.ends_with("/machine/start") => {
                *stub.state.lock().expect("state") = "running".to_owned();
                status(serde_json::json!({}))
            }
            ("POST", p) if p.ends_with("/machine/resize") => status(serde_json::json!({})),
            ("POST", "/v1/providers/codespaces/link") => {
                if stub.link_ready {
                    status(cloud_account(stub))
                } else {
                    (
                        400,
                        serde_json::json!({
                            "type": "https://flyco.dev/problems/github-scope-missing",
                            "title": "sign in again",
                        }),
                    )
                }
            }
            ("DELETE", p) if p.starts_with("/v1/providers/") => status(serde_json::json!({})),
            _ => status(serde_json::json!({})),
        }
    }

    fn cloud_account(stub: &CloudStub) -> serde_json::Value {
        serde_json::json!({
            "id": stub.account,
            "kind": "codespaces",
            "label": "github-octocat",
            "linked_at_unix": 1,
            "monthly_limit": null,
            "monthly_spent": 0,
        })
    }

    fn cloud_entry(account: ProviderAccountId) -> serde_json::Value {
        serde_json::json!({
            "provider": "codespaces",
            "account": account,
            "region": "WestEurope",
            "machine_type": "standardLinux32gb",
            "runtime": "vm",
            "os": "linux",
            "capacity": {"vcpus": 4, "memory_mib": 16384},
            "lineage": {"architecture": "x86_64", "family": "linux", "generation": 1},
            "pricing": {
                "kind": "metered",
                "on_demand_hourly": 180_000,
                "spot_hourly": null,
                "minimum": null,
                "storage": {"kind": "per_gib_hourly", "rate": 100},
            },
        })
    }

    fn cloud_machine(stub: &CloudStub, session: &str) -> serde_json::Value {
        serde_json::json!({
            "id": stub.machine,
            "session": session,
            "spec": {
                "provider": "codespaces",
                "machine_type": *stub.machine_type.lock().expect("type"),
                "runtime": "vm",
                "region": "WestEurope",
                "spot": false,
                "disk_gib": 64,
            },
            "state": *stub.state.lock().expect("state"),
            "spot": false,
            "hourly": 180_000,
            "storage_hourly": 7_040,
            "region": "WestEurope",
            "created_at_unix": 1,
            "provider_account": stub.account,
        })
    }

    fn cloud_stub(link_ready: bool) -> CloudStub {
        CloudStub {
            account: ProviderAccountId::generate(),
            machine: flyco_core::MachineId::generate(),
            state: std::sync::Arc::new(std::sync::Mutex::new("running".to_owned())),
            machine_type: std::sync::Arc::new(std::sync::Mutex::new(
                "standardLinux32gb".to_owned(),
            )),
            resize_hourly: std::sync::Arc::new(std::sync::Mutex::new(360_000)),
            other_account: ProviderAccountId::generate(),
            link_ready,
        }
    }

    /// The `/screen` stub — an SSE desktop stream plus the takeover,
    /// input and session-PATCH verbs the overlay speaks.
    struct ScreenStub {
        session: SessionId,
        /// The watcher the next `hello` mints.
        watcher: std::sync::Arc<std::sync::atomic::AtomicU64>,
        /// The status a takeover or input POST answers.
        takeover_status: std::sync::Arc<std::sync::Mutex<u16>>,
        input_status: std::sync::Arc<std::sync::Mutex<u16>>,
        /// What `computer_use` the session PATCH lands.
        enabled: std::sync::Arc<std::sync::Mutex<bool>>,
        /// Close the stream right after `hello` — a dead connection the
        /// feed must climb its ladder past.
        close_after_hello: bool,
    }

    fn screen_stub(session: SessionId, close_after_hello: bool) -> ScreenStub {
        ScreenStub {
            session,
            watcher: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            takeover_status: std::sync::Arc::new(std::sync::Mutex::new(204)),
            input_status: std::sync::Arc::new(std::sync::Mutex::new(204)),
            enabled: std::sync::Arc::new(std::sync::Mutex::new(false)),
            close_after_hello,
        }
    }

    /// A stub control plane that also speaks the desktop SSE.
    #[expect(
        clippy::too_many_lines,
        reason = "one stub walks every route the surface speaks"
    )]
    async fn screen_api(stub: ScreenStub) -> (Api, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a stub server");
        let port = listener.local_addr().expect("a bound port").port();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&log);
        let stub = std::sync::Arc::new(stub);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = std::sync::Arc::clone(&shared);
                let stub = std::sync::Arc::clone(&stub);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    let mut expected: Option<usize> = None;
                    loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                        let text = String::from_utf8_lossy(&request);
                        if expected.is_none() {
                            let Some((head, _)) = text.split_once("\r\n\r\n") else {
                                continue;
                            };
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            expected = Some(head.len() + 4 + len);
                        }
                        if request.len() >= expected.unwrap_or(usize::MAX) {
                            break;
                        }
                    }
                    if request.is_empty() {
                        return;
                    }
                    let request_text = String::from_utf8_lossy(&request).to_string();
                    let line = request_text.lines().next().unwrap_or_default();
                    let mut parts = line.split(' ');
                    let verb = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    if verb == "GET" && path.ends_with("/desktop/stream") {
                        let watcher = stub
                            .watcher
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                            + 1;
                        let hello = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: hello\ndata: {{\"watcher\":{watcher},\"takeover\":false}}\n\n"
                        );
                        if socket.write_all(hello.as_bytes()).await.is_err()
                            || stub.close_after_hello
                        {
                            return;
                        }
                        // Hold the stream — the client drops it.
                        loop {
                            match socket.write_all(b": ping\n\n").await {
                                Ok(()) => {
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                                Err(_) => return,
                            }
                        }
                    }
                    log.lock().expect("request log").push(request_text.clone());
                    let (status, body) = if verb == "POST" && path.ends_with("/desktop/takeover") {
                        (
                            *stub.takeover_status.lock().expect("status"),
                            "{}".to_owned(),
                        )
                    } else if verb == "POST" && path.ends_with("/desktop/input") {
                        (*stub.input_status.lock().expect("status"), "{}".to_owned())
                    } else if verb == "PATCH" && path.ends_with(&stub.session.to_string()) {
                        let enabled = request_text.contains("\"computer_use\":true");
                        *stub.enabled.lock().expect("enabled") = enabled;
                        let mut detail = may_detail();
                        detail.summary.id = stub.session;
                        detail.summary.computer_use = enabled;
                        (200, serde_json::to_string(&detail).expect("detail"))
                    } else {
                        (200, "{}".to_owned())
                    };
                    let answer = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (
            Api::new(
                format!("http://127.0.0.1:{port}").parse().expect("a url"),
                None,
            ),
            log,
        )
    }

    /// One `screen.next()` — every awaited update or flush has a bound.
    async fn screen_step(screen: &mut crate::tui::screen::Screen) {
        tokio::time::timeout(std::time::Duration::from_secs(10), screen.next())
            .await
            .expect("the screen update arrives in time");
    }

    /// Wait until the stub's log carries a request whose first line
    /// contains `needle`, with a bound.
    async fn logged_containing(log: &std::sync::Mutex<Vec<String>>, needle: &str) -> Vec<String> {
        for _ in 0..200 {
            let hits: Vec<String> = log
                .lock()
                .expect("request log")
                .iter()
                .filter(|request| request.contains(needle))
                .cloned()
                .collect();
            if !hits.is_empty() {
                return hits;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("no request containing {needle} ever landed: {log:?}");
    }

    /// A session, a hello, a takeover, one batched keypress, a release —
    /// the whole posture over the stub's real wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_takeover_drives_one_batch_and_release_hands_back() {
        let session = SessionId::generate();
        let (api, log) = screen_api(screen_stub(session, false)).await;
        let mut screen = crate::tui::screen::Screen::new(session, true, api);

        screen_step(&mut screen).await;
        assert_eq!(screen.watcher(), Some(1));

        // `t` posts the takeover; only the confirmed answer drives.
        screen.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        let takeovers = logged_containing(&log, "POST /v1/sessions/").await;
        assert!(takeovers.iter().any(|r| r.contains("/desktop/takeover")
            && r.contains("\"watcher\":1")
            && r.contains("\"active\":true")));
        screen_step(&mut screen).await;
        assert_eq!(screen.driving(), Some(1));

        // One keypress coalesces and ships as a single paired batch.
        screen.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        screen_step(&mut screen).await;
        let inputs = logged_containing(&log, "/desktop/input").await;
        let body = inputs.last().expect("an input POST");
        assert!(body.contains("\"watcher\":1"), "{body}");
        assert!(
            body.contains("\"KeyW\"") && body.contains("\"w\""),
            "{body}"
        );
        screen_step(&mut screen).await;

        // Esc hands it back — a release POST, drive dropped.
        screen.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        screen_step(&mut screen).await;
        let releases = logged_containing(&log, "\"active\":false").await;
        assert!(releases.iter().any(|r| r.contains("\"watcher\":1")));
        assert_eq!(screen.driving(), None);
    }

    /// A 409 acquire keeps the screen watching; a drive that outlives
    /// its lease drops instead of typing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_refused_takeover_and_lost_lease() {
        let session = SessionId::generate();
        let stub = screen_stub(session, false);
        *stub.takeover_status.lock().expect("status") = 409;
        let (api, _log) = screen_api(stub).await;
        let mut screen = crate::tui::screen::Screen::new(session, true, api);
        screen_step(&mut screen).await;
        screen.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        screen_step(&mut screen).await;
        assert_eq!(screen.driving(), None);
    }

    /// A dead stream mints a fresh watcher on reconnect — the old lease
    /// dies with the connection, the next `t` names the new watcher.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_reconnect_mints_a_fresh_watcher() {
        let session = SessionId::generate();
        let stub = screen_stub(session, true);
        let (api, _log) = screen_api(stub).await;
        let mut screen = crate::tui::screen::Screen::new(session, true, api);
        screen_step(&mut screen).await;
        assert_eq!(screen.watcher(), Some(1));
        // The stream drops after hello; the feed's ladder re-opens it
        // and the second hello mints watcher 2 — the posture resets.
        for _ in 0..20 {
            screen_step(&mut screen).await;
            if screen.watcher() == Some(2) {
                break;
            }
        }
        assert_eq!(screen.watcher(), Some(2));
        assert_eq!(screen.driving(), None);
    }

    /// `computer_use` off opens disabled; `E` arms, `y` `PATCH`es the
    /// session, and the verified answer opens the feed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_e_patch_enables_and_opens_the_feed() {
        let session = SessionId::generate();
        let (api, log) = screen_api(screen_stub(session, false)).await;
        let mut screen = crate::tui::screen::Screen::new(session, false, api);
        screen.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        screen.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        let patches = logged_containing(&log, "PATCH /v1/sessions/").await;
        assert!(
            patches[0].contains("\"computer_use\":true"),
            "{}",
            patches[0]
        );
        screen_step(&mut screen).await;
        assert!(screen.is_enabled());
        // The feed opened on the verified answer — the hello lands.
        for _ in 0..20 {
            screen_step(&mut screen).await;
            if screen.watcher() == Some(1) {
                break;
            }
        }
        assert_eq!(screen.watcher(), Some(1));
    }

    /// A takeover in flight across a reconnect must never land on the
    /// stale watcher — the answer is guarded by both op and watcher, and
    /// whatever lease it picked up releases itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_stale_takeover_answer_never_touches_a_new_lease() {
        let session = SessionId::generate();
        let (api, _log) = screen_api(screen_stub(session, true)).await;
        let mut screen = crate::tui::screen::Screen::new(session, true, api);
        for _ in 0..20 {
            screen_step(&mut screen).await;
            if screen.watcher() == Some(1) {
                break;
            }
        }
        assert_eq!(screen.watcher(), Some(1));
        // `t` posts the acquire and the stream dies — the answer and the
        // reconnect race, and whichever order they land in the new
        // watcher ends up holding the posture.
        screen.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        for _ in 0..30 {
            screen_step(&mut screen).await;
            if screen.watcher() == Some(2) {
                break;
            }
        }
        assert_eq!(screen.watcher(), Some(2));
        assert_eq!(screen.driving(), None);
    }

    /// Closing the overlay the moment `t` is pressed — before the answer
    /// is even processed — still releases whatever lease it acquired:
    /// the `Acquired` drops unadopted and posts its own release.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_early_close_releases_an_answered_acquire() {
        let session = SessionId::generate();
        let (api, log) = screen_api(screen_stub(session, false)).await;
        {
            let mut screen = crate::tui::screen::Screen::new(session, true, api);
            screen_step(&mut screen).await;
            screen.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
            // No `next` — the acquire is in flight when the view closes.
        }
        let releases = logged_containing(&log, "\"active\":false").await;
        // Exactly one release, naming the watcher the hello minted.
        let named = releases
            .iter()
            .filter(|r| r.contains("\"watcher\":1"))
            .count();
        assert_eq!(named, 1, "{releases:?}");
    }

    /// Drive one key through the cloud overlay's table.
    fn cloud_key(
        api: &Api,
        app: &mut AppState,
        bg_tx: &mpsc::UnboundedSender<BgResult>,
        code: KeyCode,
    ) {
        handle_cloud_key(api, app, bg_tx, KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// The request paths the stub saw, verb first.
    fn requests(log: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        log.lock()
            .expect("request log")
            .iter()
            .filter_map(|request| request.lines().next().map(str::to_owned))
            .collect()
    }

    /// The May lobby surface — opened, its first read answered.
    async fn cloud_lobby(
        api: &Api,
        app: &mut AppState,
        bg_tx: &mpsc::UnboundedSender<BgResult>,
        bg_rx: &mut mpsc::UnboundedReceiver<BgResult>,
    ) {
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        trigger_cloud(api, app, bg_tx);
        let bg = bg_rx.recv().await.expect("the lobby read lands");
        handle_bg_result(api, app, &mut follow, bg_tx, bg).await;
    }

    /// The attached-May surface — opened, its first read answered.
    async fn cloud_live(
        api: &Api,
        app: &mut AppState,
        bg_tx: &mpsc::UnboundedSender<BgResult>,
        bg_rx: &mut mpsc::UnboundedReceiver<BgResult>,
    ) -> SessionId {
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        app.session = Some(SessionTranscript::new(bound_may_detail()));
        let session = app.session.as_ref().expect("a session").id;
        trigger_cloud(api, app, bg_tx);
        let bg = bg_rx.recv().await.expect("the live read lands");
        handle_bg_result(api, app, &mut follow, bg_tx, bg).await;
        session
    }

    #[tokio::test]
    async fn cloud_home_lobby_lists_accounts_and_picks_a_machine() {
        let stub = cloud_stub(true);
        let account = stub.account;
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;
        let Some(Overlay::Cloud(_)) = &app.overlay else {
            panic!("the cloud surface opened");
        };
        // The accounts read and the catalog read went out together.
        let paths = requests(&log);
        assert!(paths.iter().any(|r| r == "GET /v1/providers HTTP/1.1"));
        assert!(
            paths
                .iter()
                .any(|r| r.starts_with("GET /v1/machines/catalog?provider=codespaces")),
            "{paths:?}"
        );

        // Rows: account, Auto, then the one offered type.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Down); // Auto
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Down); // entry
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        let choice = app.lobby.machine.as_ref().expect("a machine picked");
        assert_eq!(choice.provider_account, account);
        assert_eq!(choice.machine_type, "standardLinux32gb");
        assert_eq!(choice.runtime, flyco_core::Runtime::Vm);
        assert!(!choice.spot, "spot is asked only where offered");
        assert!(app.overlay.is_none(), "the pick closes the surface");
    }

    #[tokio::test]
    async fn cloud_home_auto_hands_the_choice_back() {
        let stub = cloud_stub(true);
        let (api, _log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        app.lobby.machine = Some(MachineChoice {
            provider_account: ProviderAccountId::generate(),
            machine_type: "big".to_owned(),
            runtime: flyco_core::Runtime::Vm,
            region: "eastus".to_owned(),
            spot: true,
            disk_gib: 64,
        });
        app.lobby.machine_label = Some("big".to_owned());
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Down); // account row 0 → Auto
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        assert!(app.lobby.machine.is_none());
        assert!(app.lobby.machine_label.is_none());
    }

    #[tokio::test]
    async fn cloud_home_live_stop_reviews_then_posts() {
        let stub = cloud_stub(true);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let session = cloud_live(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // `x` arms the stop, `y` sends it — the write re-reads first,
        // then POSTs, then re-reads again.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('x'));
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the write lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let paths = requests(&log);
        let machine = format!("/v1/sessions/{session}/machine");
        assert!(
            paths
                .iter()
                .any(|r| r == &format!("POST {machine}/stop HTTP/1.1")),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn cloud_home_a_moved_machine_refuses_the_arm() {
        let stub = cloud_stub(true);
        let state = std::sync::Arc::clone(&stub.state);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let session = cloud_live(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // Arm the stop on the running machine, then move it behind the
        // review's back — the pre-write re-read refuses.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('x'));
        *state.lock().expect("state") = "deallocated".to_owned();
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the write check lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let paths = requests(&log);
        let machine = format!("/v1/sessions/{session}/machine");
        assert!(
            !paths
                .iter()
                .any(|r| r == &format!("POST {machine}/stop HTTP/1.1")),
            "the stopped machine was never told to stop: {paths:?}"
        );
    }

    #[tokio::test]
    async fn cloud_home_a_stale_reply_lands_nowhere() {
        let stub = cloud_stub(true);
        let (api, _log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        // Open the surface, Esc before its read answers — the aborted
        // spawn never sends, and a reply that did escape lands nowhere.
        trigger_cloud(&api, &mut app, &bg_tx);
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Esc);
        assert!(app.overlay.is_none(), "Esc closed the pending surface");
        let queued = bg_rx.try_recv();
        // A reply that raced the abort is bound to a generation whose
        // surface no longer exists — it must be dropped.
        let bg = queued.unwrap_or(BgResult::CloudReply {
            session: None,
            generation: app.may_generation,
            reply: cloud::Reply::Lobby {
                accounts: vec![],
                catalog: MachineCatalog {
                    entries: vec![],
                    pending_accounts: vec![],
                },
            },
        });
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;
        assert!(app.overlay.is_none(), "the cancelled read reopened nothing");
        assert!(app.busy_label.is_none());
    }

    /// The frame's text, for what the surface actually shows.
    fn cloud_frame(
        app: &AppState,
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        height: usize,
    ) -> String {
        terminal
            .draw(|frame| render::draw(frame, app))
            .expect("draw");
        (0..u16::try_from(height).expect("frame height"))
            .map(|y| {
                (0..100u16)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn cloud_home_a_scope_refusal_shows_the_consent_page() {
        let stub = cloud_stub(false);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).expect("terminal");

        // `l` arms the link, `y` runs it — GitHub's missing scope shows
        // the Flyco consent page, never an attempt it can never finish.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('l'));
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the link lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let frame = cloud_frame(&app, &mut terminal, 24);
        assert!(frame.contains("/connect/compute"), "{frame}");
        let paths = requests(&log);
        assert!(
            paths
                .iter()
                .any(|r| r == "POST /v1/providers/codespaces/link HTTP/1.1"),
            "{paths:?}"
        );
        assert!(
            !paths.iter().any(|r| r.contains("/oauth/")),
            "no OAuth attempt runs in the TUI: {paths:?}"
        );

        // Enter asks for the fresh read once — no polling, no attempt.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        let bg = bg_rx.recv().await.expect("the re-read lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;
        let paths = requests(&log);
        let providers = paths
            .iter()
            .filter(|r| *r == "GET /v1/providers HTTP/1.1")
            .count();
        assert_eq!(providers, 2, "the consent Enter re-read: {paths:?}");
    }

    #[tokio::test]
    async fn cloud_home_a_ready_link_re_reads_the_lobby() {
        let stub = cloud_stub(true);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;

        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('l'));
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the link lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;
        // The landed link re-reads so the new account is a row.
        let bg = bg_rx.recv().await.expect("the re-read lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let paths = requests(&log);
        assert!(
            paths
                .iter()
                .any(|r| r == "POST /v1/providers/codespaces/link HTTP/1.1"),
            "{paths:?}"
        );
        let providers = paths
            .iter()
            .filter(|r| *r == "GET /v1/providers HTTP/1.1")
            .count();
        assert_eq!(providers, 2, "the landed link re-read: {paths:?}");
    }

    #[tokio::test]
    async fn cloud_home_unlink_needs_the_review_and_clears_the_pick() {
        let stub = cloud_stub(true);
        let account = stub.account;
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        app.lobby.machine = Some(MachineChoice {
            provider_account: account,
            machine_type: "standardLinux32gb".to_owned(),
            runtime: flyco_core::Runtime::Vm,
            region: "WestEurope".to_owned(),
            spot: false,
            disk_gib: 64,
        });
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // `d` on the account row arms the unlink; Esc walks away first.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('d'));
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Esc);
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('d'));
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        // The delete lands, then the surface re-reads.
        let bg = bg_rx.recv().await.expect("the delete lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;
        let bg = bg_rx.recv().await.expect("the re-read lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let paths = requests(&log);
        assert!(
            paths
                .iter()
                .any(|r| r == &format!("DELETE /v1/providers/{account} HTTP/1.1")),
            "{paths:?}"
        );
        // The pick that rode the unlinked account is gone — never
        // silently re-pointed at another.
        assert!(app.lobby.machine.is_none());
    }

    #[tokio::test]
    async fn cloud_home_disconnect_drops_the_live_surface() {
        let stub = cloud_stub(true);
        let (api, _log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let session = cloud_live(&api, &mut app, &bg_tx, &mut bg_rx).await;
        assert!(matches!(app.overlay, Some(Overlay::Cloud(_))));

        handle_stream_event(
            &api,
            &mut app,
            &mut follow,
            &bg_tx,
            (
                session,
                Ok(crate::follow::Item::Live(flyco_core::wire::SessionEvent {
                    session,
                    seq: None,
                    at_unix: 0,
                    event: ClientEvent::MachineConnection { connected: false },
                })),
            ),
        );
        assert!(app.overlay.is_none(), "the surface closed with the link");
    }

    #[tokio::test]
    async fn cloud_home_a_reopen_answers_only_the_second_read() {
        let stub = cloud_stub(true);
        let (api, _log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

        // Open the surface, then reopen it before the first reply —
        // the first read's real generation is superseded, not reset
        // to a sentinel.
        trigger_cloud(&api, &mut app, &bg_tx);
        let first = bg_rx.recv().await.expect("the first read answered");
        trigger_cloud(&api, &mut app, &bg_tx);
        let BgResult::CloudReply {
            generation: first_generation,
            ..
        } = &first
        else {
            panic!("the first answer was the lobby read");
        };
        assert_eq!(*first_generation, 1);
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, first).await;
        let second = bg_rx.recv().await.expect("the second read answered");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, second).await;

        // Only the second read landed: two entry rows still pick the
        // stub's single offered type, and nothing warns.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Down); // account -> Auto
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Down); // Auto -> entry
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        let choice = app.lobby.machine.as_ref().expect("a machine picked");
        assert_eq!(choice.machine_type, "standardLinux32gb");
    }

    #[tokio::test]
    async fn cloud_home_a_moved_type_refuses_the_arm_too() {
        let stub = cloud_stub(true);
        let machine_type = std::sync::Arc::clone(&stub.machine_type);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let session = cloud_live(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // Same machine id, same running state — but the type moved
        // since the review. The pre-write re-read refuses.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('x'));
        *machine_type.lock().expect("type") = "standardLinux8gb".to_owned();
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the write check lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let paths = requests(&log);
        let machine = format!("/v1/sessions/{session}/machine");
        assert!(
            !paths
                .iter()
                .any(|r| r == &format!("POST {machine}/stop HTTP/1.1")),
            "a moved machine was never written: {paths:?}"
        );
    }

    #[tokio::test]
    async fn cloud_home_resize_posts_once_onto_the_named_size() {
        let stub = cloud_stub(true);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_live(&api, &mut app, &bg_tx, &mut bg_rx).await;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).expect("terminal");

        // The first row IS the first move target — the current size is
        // never listed. Enter arms the review that names the size.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        let frame = cloud_frame(&app, &mut terminal, 24);
        assert!(frame.contains("Resize to standardLinux64gb"), "{frame}");
        // Enter again is not a confirm — only `y` posts.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the resize lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let posts = log
            .lock()
            .expect("request log")
            .iter()
            .filter(|request| request.contains("/machine/resize"))
            .count();
        assert_eq!(posts, 1, "the resize posted exactly once");
        let body = log
            .lock()
            .expect("request log")
            .iter()
            .find(|request| request.contains("/machine/resize"))
            .cloned()
            .expect("the resize body");
        assert!(
            body.contains("standardLinux64gb"),
            "the resize named the offered size: {body}"
        );
    }

    #[tokio::test]
    async fn cloud_home_a_stale_offer_refuses_the_resize() {
        let stub = cloud_stub(true);
        let price = std::sync::Arc::clone(&stub.resize_hourly);
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_live(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // Arm the resize on the offer as shown, then let the price
        // move — the pre-write re-read compares the whole entry and
        // refuses.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        *price.lock().expect("resize price") = 999_000;
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the write check lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;

        let posts = log
            .lock()
            .expect("request log")
            .iter()
            .filter(|request| request.contains("/machine/resize"))
            .count();
        assert_eq!(posts, 0, "a stale offer never posts");
    }

    #[tokio::test]
    async fn cloud_home_wait_survives_close_and_expires() {
        let (api, log) = cloud_api(cloud_stub(true)).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let (tx, mut rx) = mpsc::unbounded_channel();
        cloud_lobby(&api, &mut app, &tx, &mut rx).await;
        let reply = BgResult::CloudReply {
            session: None,
            generation: app.may_generation,
            reply: cloud::failure_reply(&Failure::refused(
                Exit::Problem,
                "private error",
                Some(core::time::Duration::from_secs(90)),
            )),
        };
        handle_bg_result(&api, &mut app, &mut None, &tx, reply).await;
        cloud_key(&api, &mut app, &tx, KeyCode::Esc);
        trigger_cloud(&api, &mut app, &tx);
        trigger_machine_picker(&api, &mut app, &tx);
        assert!(app.overlay.is_none() && app.busy_label.is_none());
        assert_eq!(requests(&log).len(), 2);
        app.cloud_cooldown_until = Some(
            std::time::Instant::now()
                .checked_sub(core::time::Duration::from_secs(1))
                .expect("a second ago exists"),
        );
        cloud_lobby(&api, &mut app, &tx, &mut rx).await;
        assert_eq!(requests(&log).len(), 4);
    }

    #[tokio::test]
    async fn cloud_home_unlink_blocks_the_launch_until_auto() {
        let stub = cloud_stub(true);
        let account = stub.account;
        let (api, _log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        app.lobby.repo = Some("octocat/hello".to_owned());
        app.lobby.model_account_id = Some(flyco_core::ModelAccountId::generate());
        app.lobby.machine = Some(MachineChoice {
            provider_account: account,
            machine_type: "standardLinux32gb".to_owned(),
            runtime: flyco_core::Runtime::Vm,
            region: "WestEurope".to_owned(),
            spot: false,
            disk_gib: 64,
        });
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // Unlink the account the pick rode, answer the delete, take the
        // re-read — the launch is refused until the user picks again.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('d'));
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('y'));
        let bg = bg_rx.recv().await.expect("the delete lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;
        let bg = bg_rx.recv().await.expect("the re-read lands");
        handle_bg_result(&api, &mut app, &mut follow, &bg_tx, bg).await;
        assert!(app.unlinked_machine_account.is_some());

        create_session_from_lobby(&api, &mut app, "build it".to_owned(), &bg_tx);
        assert!(
            app.busy_label.is_none(),
            "the session never started while the pick was unlinked"
        );

        // Picking again — Auto hands the choice back — clears it.
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Down); // account -> Auto
        cloud_key(&api, &mut app, &bg_tx, KeyCode::Enter);
        assert!(app.unlinked_machine_account.is_none());
        create_session_from_lobby(&api, &mut app, "build it".to_owned(), &bg_tx);
        assert!(app.busy_label.is_some(), "the launch went out again");
    }

    #[tokio::test]
    async fn cloud_home_other_providers_are_never_unlinked_here() {
        let stub = cloud_stub(true);
        let other = stub.other_account;
        let (api, log) = cloud_api(stub).await;
        let mut app = app();
        app.lobby.harness = HarnessKind::May;
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        cloud_lobby(&api, &mut app, &bg_tx, &mut bg_rx).await;

        // Walk every row answering `d` — the AWS row the stub listed
        // is not a row at all, so its DELETE may never go out.
        for _ in 0..4 {
            cloud_key(&api, &mut app, &bg_tx, KeyCode::Char('d'));
            cloud_key(&api, &mut app, &bg_tx, KeyCode::Esc);
            cloud_key(&api, &mut app, &bg_tx, KeyCode::Down);
        }
        let paths = requests(&log);
        assert!(
            !paths
                .iter()
                .any(|r| r == &format!("DELETE /v1/providers/{other} HTTP/1.1")),
            "the non-Codespaces account was never told to go: {paths:?}"
        );
    }

    #[tokio::test]
    async fn cloud_home_the_other_harnesses_get_a_warning() {
        let stub = cloud_stub(true);
        let (api, _log) = cloud_api(stub).await;
        let mut app = app();
        let mut follow: Option<(SessionId, Follow<'_>)> = None;
        let (bg_tx, _bg_rx) = mpsc::unbounded_channel();
        // A ClaudeCode lobby is not where cloud controls live.
        execute_slash(&api, &mut app, &mut follow, &bg_tx, SlashCommand::Cloud, "");
        assert!(app.overlay.is_none());
    }
}
