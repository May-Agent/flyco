//! The May work surface in the TUI: `/jobs`, `/tasks`, `/repos` and
//! `/swarm` — four views of the session's live work, each fed by the
//! private action channel and refreshed by `may_work` stream events.
//!
//! Selection is by stable identity, never row index: a refresh that
//! reorders rows keeps the highlight on the same job, run or stage, and
//! a stop or read always names the identity the row carried — never
//! whatever now sits in its slot.

use std::cell::Cell;

use base64::Engine as _;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::may::{
    MayAction, MayBackground, MayBoard, MayClone, MayIssue, MayJob, MayJobStatus, MayJobTarget,
    MayOutputTarget, MayPipeline, MayPr, MayPrDecision, MayPrOutcome, MayReply, MayRunTarget,
    MayStageStatus, MaySubagent,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::input::Composer;
use crate::tui::render::centered_rect;
use flyco_core::SessionId;

/// Which work surface the overlay shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkView {
    /// `/jobs` — background jobs, subagent runs and pipelines.
    Jobs,
    /// `/tasks` — the editable task list.
    Tasks,
    /// `/repos` — issues, pull requests and clones.
    Repositories,
    /// `/swarm` — the board the session is a member of.
    Swarm,
}

impl WorkView {
    /// The section bit a `may_work` event for this view carries.
    #[must_use]
    pub const fn section(self) -> flyco_core::may::MayWorkSection {
        match self {
            Self::Jobs => flyco_core::may::MayWorkSection::Background,
            Self::Tasks => flyco_core::may::MayWorkSection::Tasks,
            Self::Repositories => flyco_core::may::MayWorkSection::Repositories,
            Self::Swarm => flyco_core::may::MayWorkSection::Swarm,
        }
    }

    /// Whether a `may_work` event's section concerns this view —
    /// `all` concerns every view.
    #[must_use]
    pub fn touched_by(self, section: flyco_core::may::MayWorkSection) -> bool {
        section == MayWorkSection::All || section == self.section()
    }

    /// This view's bit in a replay-dirt mask.
    const fn bit(self) -> u16 {
        match self {
            Self::Jobs => sections::BACKGROUND,
            Self::Tasks => sections::TASKS,
            Self::Repositories => sections::REPOSITORIES,
            Self::Swarm => sections::SWARM,
        }
    }
}

/// The work-surface sections as a bitmask — a replayed event's dirt is
/// collected in this shape until catch-up ends.
mod sections {
    pub const BACKGROUND: u16 = 1;
    pub const TASKS: u16 = 2;
    pub const REPOSITORIES: u16 = 4;
    pub const SWARM: u16 = 8;
    pub const QUEUE: u16 = 16;
    pub const HISTORY: u16 = 32;
    pub const PROFILES: u16 = 64;
    pub const BOTS: u16 = 128;
    pub const ALL: u16 =
        BACKGROUND | TASKS | REPOSITORIES | SWARM | QUEUE | HISTORY | PROFILES | BOTS;
}

/// A `MayWorkSection` as its bit.
const fn section_bits(section: MayWorkSection) -> u16 {
    match section {
        MayWorkSection::Background => sections::BACKGROUND,
        MayWorkSection::Tasks => sections::TASKS,
        MayWorkSection::Repositories => sections::REPOSITORIES,
        MayWorkSection::Swarm => sections::SWARM,
        MayWorkSection::Queue => sections::QUEUE,
        MayWorkSection::History => sections::HISTORY,
        MayWorkSection::Profiles => sections::PROFILES,
        MayWorkSection::Bots => sections::BOTS,
        MayWorkSection::All => sections::ALL,
    }
}

use flyco_core::may::MayWorkSection;

/// A row the Jobs view lists — borrowed, never cloned per draw.
///
/// Selection and actions key on the row's bound identity, so a
/// reordered refresh keeps both on the same row.
#[derive(Debug, Clone, Copy)]
pub enum WorkRow<'a> {
    /// A terminal job — `Enter` reads it, `x` stops it while running.
    Job(&'a MayJob),
    /// A subagent run — `x` cancels it.
    Run(&'a MaySubagent),
    /// A pipeline header row — its stages list under it.
    Pipeline(&'a MayPipeline),
    /// One pipeline stage — `Enter` reads it while retained.
    Stage {
        /// The pipeline's process id.
        pid: u32,
        /// Its launch generation key.
        launch_id: &'a str,
        /// The open that listed it.
        instance: &'a str,
        /// The stage.
        stage: &'a flyco_core::may::MayPipelineStage,
    },
}

impl WorkRow<'_> {
    /// The stable identity selection holds — survives a reordered or
    /// re-counted refresh.
    #[must_use]
    pub fn identity(&self) -> String {
        match self {
            Self::Job(job) => format!("job:{}", job.target.identity),
            Self::Run(run) => format!("run:{}", run.target.identity),
            Self::Pipeline(pipeline) => format!("pipe:{}:{}", pipeline.pid, pipeline.launch_id),
            Self::Stage {
                pid,
                launch_id,
                stage,
                ..
            } => format!("stage:{pid}:{launch_id}:{}", stage.step),
        }
    }

    /// One line as the list renders it.
    fn label(&self) -> String {
        match self {
            Self::Job(job) => format!(
                "{:<8} {:<11} {:<9} {}",
                job.target.pid,
                job_status_label(&job.status),
                job.interpreter,
                job.script
            ),
            Self::Run(run) => format!(
                "agent {:<10} {:>6} req {:>8} tok  {}",
                run.agent, run.requests, run.prompt_tokens, run.prompt
            ),
            Self::Pipeline(pipeline) => format!(
                "pipe {:<6} launch {:<6} {:<11} {}",
                pipeline.pid,
                pipeline.launch_id,
                job_status_label(&pipeline.status),
                pipeline.script
            ),
            Self::Stage { stage, .. } => {
                let read = if stage.retained { "" } else { " (no output)" };
                format!(
                    "  ├ {} {:<8} {}{}",
                    stage.step,
                    stage_status_label(stage.status),
                    stage.command,
                    read
                )
            }
        }
    }
}

/// A job status as one word plus detail.
fn job_status_label(status: &MayJobStatus) -> String {
    match status {
        MayJobStatus::Running => "running".to_owned(),
        MayJobStatus::Completed { exit_code } => format!("exit {exit_code}"),
        MayJobStatus::Failed { .. } => "failed".to_owned(),
        MayJobStatus::Killed { cause } => format!("killed:{cause}"),
    }
}

/// A stage status as one word.
const fn stage_status_label(status: MayStageStatus) -> &'static str {
    match status {
        MayStageStatus::Pending => "pending",
        MayStageStatus::Running => "running",
        MayStageStatus::Exited { .. } => "exited",
    }
}

/// The repositories view's three lists.
#[derive(Debug, Default)]
pub struct RepositoriesData {
    /// Linked issues.
    pub issues: Vec<MayIssue>,
    /// Pull requests.
    pub prs: Vec<MayPr>,
    /// Clones.
    pub clones: Vec<MayClone>,
}

/// The tasks view's state: the saved text, its revision, the plan it
/// last read, and whether the editor's draft differs.
#[derive(Debug)]
pub struct TasksState {
    /// The revision a save must name.
    pub revision: String,
    /// The content as last read or last saved.
    pub saved: String,
    /// The plan state in effect at the read.
    pub plan: flyco_core::may::MayPlan,
    /// Whether the editor's draft differs from `saved`.
    pub dirty: bool,
}

/// An output read in progress: decoded text plus the cursor the next
/// chunk continues from.
#[derive(Debug)]
pub struct OutputPager {
    /// What is being read — the next chunk asks with it verbatim.
    pub target: MayOutputTarget,
    /// The cursor the last read returned.
    pub cursor: u64,
    /// Decoded text — lines are split at draw.
    pub text: String,
    /// Bytes held over for a UTF-8 sequence split across pages.
    pub tail: Vec<u8>,
    /// The job's status label at the last read.
    pub status: String,
    /// Top row of the scroll window.
    pub scroll: usize,
    /// Whether the head was dropped to keep the text bounded.
    pub truncated: bool,
}

/// The pager's text ceiling — output past it drops oldest first.
const OUTPUT_TEXT_CAP: usize = 256 * 1024;

/// A stop or cancel the user armed with `x` — bound to the row's
/// identity; `Enter` fires it, `Esc` drops it.
#[derive(Debug, Clone)]
pub enum ConfirmStop {
    /// `MayAction::KillJob`.
    Job {
        /// The row's label, shown in the prompt.
        label: String,
        /// The target as listed.
        target: MayJobTarget,
    },
    /// `MayAction::CancelSubagent`.
    Run {
        /// The row's label, shown in the prompt.
        label: String,
        /// The target as listed.
        target: MayRunTarget,
    },
    /// `MayAction::ReviewPr` — the frozen row and call.
    Pr {
        /// The repo, number and call the confirm names.
        label: String,
        /// The row's title.
        title: String,
        /// The full verified head — absent on a close-only row.
        head: Option<String>,
        /// The review handle the listing carried.
        identity: String,
        /// Merge or close.
        decision: MayPrDecision,
    },
}

/// The work overlay — a private panel, session- and generation-bound
/// like [`super::may::MayOverlay`].
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "loading, editing, dirty and the refresh blockers are each a real independent state"
)]
pub struct MayWorkOverlay {
    /// The view this open shows.
    pub view: WorkView,
    /// Session the requests issue to.
    pub session: SessionId,
    /// Bumped on every request — the newest reply wins.
    pub generation: u64,
    /// Whether a request is in flight.
    pub loading: bool,
    /// The failure the last request ended in.
    pub failure: Option<String>,
    /// The jobs view's snapshot.
    pub background: Option<MayBackground>,
    /// The repositories view's data.
    pub repositories: Option<RepositoriesData>,
    /// The swarm view's boards.
    pub boards: Vec<MayBoard>,
    /// The tasks view's state.
    pub tasks: Option<TasksState>,
    /// A read that arrived while the draft was dirty — kept beside the
    /// pair it replaces only on an explicit `r` reload.
    pub stale_tasks: Option<TasksState>,
    /// The selected row's identity — kept across refreshes.
    pub selected: Option<String>,
    /// Top row of the scroll window.
    pub scroll: usize,
    /// Wrapped rows at the last render's width — the scroll bound.
    pub wrap_rows: Cell<usize>,
    /// Rows the result area showed at the last render.
    pub view_rows: Cell<usize>,
    /// The output read, when one is open.
    pub output: Option<OutputPager>,
    /// The armed stop/cancel/review, when one is.
    pub confirming: Option<ConfirmStop>,
    /// The reviewable PR row `Tab` picked — its handle, never an index.
    pub review_selected: Option<String>,
    /// The call in flight — its reply must name these, or it is noise.
    pub reviewing: Option<(String, MayPrDecision)>,
    /// The last review's word — Submitted, Merged, Closed.
    pub notice: Option<String>,
    /// Whether the task editor is open.
    pub editing: bool,
    /// The task draft — the composer's private buffer.
    pub editor: Composer,
    /// A refresh the last event asked for while a request was in flight
    /// — at most one trailing refresh, never a queue.
    pub refresh_queued: bool,
    /// Whether a refresh was skipped because the editor is dirty — the
    /// draft wins, the read waits for save or discard.
    pub refresh_blocked: bool,
    /// Section bits replayed events dirty — flushed to at most one
    /// refresh when catch-up ends.
    pub caught_up_bits: u16,
    /// Event-driven refreshes end after the first request failure —
    /// the next read is always the user's `r`.
    pub autos_blocked: bool,
    /// A `429`'s cooldown — no request, manual included, fires before it.
    pub cooldown_until: Option<std::time::Instant>,
}

impl MayWorkOverlay {
    /// A fresh panel in `view`, loading.
    #[must_use]
    pub fn new(view: WorkView, session: SessionId, generation: u64) -> Self {
        Self {
            view,
            session,
            generation,
            loading: true,
            failure: None,
            background: None,
            repositories: None,
            boards: Vec::new(),
            tasks: None,
            stale_tasks: None,
            selected: None,
            scroll: 0,
            wrap_rows: Cell::new(0),
            view_rows: Cell::new(0),
            output: None,
            confirming: None,
            review_selected: None,
            reviewing: None,
            notice: None,
            editing: false,
            editor: Composer::default(),
            refresh_queued: false,
            refresh_blocked: false,
            caught_up_bits: 0,
            autos_blocked: false,
            cooldown_until: None,
        }
    }

    /// The Jobs view's rows — jobs, then runs, then each pipeline with
    /// its stages.
    pub fn rows(&self) -> Vec<WorkRow<'_>> {
        let Some(background) = &self.background else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for job in &background.jobs {
            rows.push(WorkRow::Job(job));
        }
        for run in &background.subagents {
            rows.push(WorkRow::Run(run));
        }
        for pipeline in &background.pipelines {
            rows.push(WorkRow::Pipeline(pipeline));
            for stage in &pipeline.stages {
                rows.push(WorkRow::Stage {
                    pid: pipeline.pid,
                    launch_id: &pipeline.launch_id,
                    instance: &pipeline.instance,
                    stage,
                });
            }
        }
        rows
    }

    /// The selected row — `selected` is an identity, so a reordered
    /// refresh keeps the highlight honest.
    pub fn selected_row(&self) -> Option<WorkRow<'_>> {
        let rows = self.rows();
        if rows.is_empty() {
            return None;
        }
        let selected = self.selected.clone().unwrap_or_else(|| rows[0].identity());
        Some(
            rows.iter()
                .find(|row| row.identity() == selected)
                .copied()
                .unwrap_or(rows[0]),
        )
    }

    /// Selection one row down/up among the Jobs rows.
    pub fn select(&mut self, next: bool) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let current = self.selected.clone().unwrap_or_else(|| rows[0].identity());
        let index = rows
            .iter()
            .position(|row| row.identity() == current)
            .unwrap_or(0);
        let next_index = if next {
            (index + 1).min(rows.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.selected = Some(rows[next_index].identity());
    }

    /// Tab/BackTab — the next/previous reviewable PR row in the
    /// repositories view; a call on nothing selected picks the first.
    pub fn select_review(&mut self, next: bool) {
        let Some(data) = &self.repositories else {
            return;
        };
        let handles: Vec<String> = data
            .prs
            .iter()
            .filter_map(|pr| pr.review.as_ref().map(|r| r.identity.clone()))
            .collect();
        if handles.is_empty() {
            self.review_selected = None;
            return;
        }
        self.review_selected = Some(self.review_selected.as_ref().map_or_else(
            || handles[0].clone(),
            |current| {
                let index = handles.iter().position(|h| h == current);
                let next_index = match (index, next) {
                    (Some(i), true) => (i + 1) % handles.len(),
                    (Some(i), false) => i.checked_sub(1).unwrap_or(handles.len() - 1),
                    (None, true) => 0,
                    (None, false) => handles.len() - 1,
                };
                handles[next_index].clone()
            },
        ));
        // The row scrolls into view — the marker is the line under the
        // "Pull requests" header that sits after the issues block.
        if let (Some(data), Some(selected)) = (&self.repositories, &self.review_selected)
            && let Some(index) = data
                .prs
                .iter()
                .position(|pr| pr.review.as_ref().is_some_and(|r| r.identity == *selected))
        {
            let line = 2 + data.issues.len() + index;
            let view = self.view_rows.get().max(1);
            if line >= self.scroll + view {
                self.scroll = (line + 1).saturating_sub(view);
            } else if line < self.scroll {
                self.scroll = line;
            }
        }
    }

    /// The row `m`/`x` may act on — the selected handle's PR, when it
    /// still offers the call: a merge needs its verified head, a close
    /// needs nothing more.
    fn reviewable_arm(
        &self,
        decision: MayPrDecision,
    ) -> Option<(String, MayPrDecision, String, String, Option<String>)> {
        let selected = self.review_selected.as_ref()?;
        let data = self.repositories.as_ref()?;
        let pr = data
            .prs
            .iter()
            .find(|pr| pr.review.as_ref().is_some_and(|r| r.identity == *selected))?;
        let review = pr.review.as_ref()?;
        if decision == MayPrDecision::Merge && review.head.is_none() {
            return None;
        }
        let verb = match decision {
            MayPrDecision::Merge => "Merge",
            MayPrDecision::Close => "Close",
        };
        Some((
            review.identity.clone(),
            decision,
            format!("{verb} {} #{}", pr.repo, pr.number),
            pr.title.clone(),
            review.head.clone(),
        ))
    }

    /// The furthest the top row may sit.
    fn scroll_max(&self) -> usize {
        self.wrap_rows
            .get()
            .saturating_sub(self.view_rows.get().max(1))
    }

    /// `Down`/`PageDown` — toward the end, stopping at it.
    pub fn scroll_down(&mut self, rows: usize) {
        // A manual scroll retires the selection — the user leaves the
        // marked row on purpose, never on accident.
        self.review_selected = None;
        self.scroll = (self.scroll + rows).min(self.scroll_max());
    }

    /// `Up`/`PageUp` — toward the top, stopping at it.
    pub fn scroll_up(&mut self, rows: usize) {
        self.review_selected = None;
        self.scroll = self.scroll.saturating_sub(rows);
    }

    /// The action the current view refreshes with.
    pub const fn refresh_action(&self) -> MayAction {
        match self.view {
            WorkView::Jobs => MayAction::Background,
            WorkView::Tasks => MayAction::Tasks,
            WorkView::Repositories => MayAction::Repositories,
            WorkView::Swarm => MayAction::Swarm,
        }
    }

    /// A request's failure: the error shows, the stream stops driving
    /// refreshes until the user asks again, a queued invalidation does
    /// not fire, and a `429`'s wait holds its cooldown.
    pub fn fail(&mut self, message: &str, retry_after: Option<std::time::Duration>) {
        self.loading = false;
        self.autos_blocked = true;
        self.cooldown_until =
            retry_after.map(|wait| std::time::Instant::now() + wait.max(MIN_COOLDOWN));
        self.refresh_blocked = false;
        self.refresh_queued = false;
        self.confirming = None;
        self.reviewing = None;
        self.notice = None;
        self.failure = Some(message.to_owned());
    }

    /// A work reply lands: the newest generation only, everything older
    /// is dropped — the panel asked something else since.
    #[expect(
        clippy::too_many_lines,
        reason = "each reply kind's handling stays in the one table"
    )]
    pub fn apply(&mut self, reply: &MayReply) {
        self.loading = false;
        self.autos_blocked = false;
        self.failure = None;
        match reply {
            MayReply::Refused { message } => {
                // A refusal is a failure too — the notice shows, the
                // stream stops driving, a queued refresh is dropped.
                self.fail(message, None);
            }
            MayReply::Background { work } => {
                if self.view == WorkView::Jobs {
                    self.background = Some((**work).clone());
                    // Selection survives a reorder; a vanished row falls
                    // back to the first.
                    self.normalize_selection();
                }
            }
            MayReply::Tasks {
                revision,
                content,
                plan,
            } => {
                // A successful save echoes the editor's text — it lands
                // as the saved pair and clears the draft's dirt. A read
                // under an open dirty draft lands beside it — `r`
                // adopts it, the pair it replaces is the draft's own.
                // Outside the editor nothing can dirty a read.
                let held = self.tasks.as_ref().is_some_and(|tasks| tasks.dirty)
                    && self.editor.text() != content.as_str();
                if held {
                    self.stale_tasks = Some(TasksState {
                        revision: revision.clone(),
                        saved: content.clone(),
                        plan: *plan,
                        dirty: false,
                    });
                    self.refresh_blocked = true;
                } else {
                    match &mut self.tasks {
                        Some(tasks) => {
                            tasks.revision.clone_from(revision);
                            tasks.saved.clone_from(content);
                            tasks.plan = *plan;
                            tasks.dirty = self.editing && self.editor.text() != content.as_str();
                        }
                        None => {
                            self.tasks = Some(TasksState {
                                revision: revision.clone(),
                                saved: content.clone(),
                                plan: *plan,
                                dirty: false,
                            });
                        }
                    }
                    self.stale_tasks = None;
                    if !self.editing {
                        self.refresh_blocked = false;
                    }
                }
            }
            MayReply::Repositories {
                issues,
                prs,
                clones,
            } => {
                self.repositories = Some(RepositoriesData {
                    issues: issues.clone(),
                    prs: prs.clone(),
                    clones: clones.clone(),
                });
                // The selection survives only while its row still mints
                // the same handle — a moved, restated or de-owned row
                // drops it, and an armed confirm goes with it.
                let still_there = |identity: &String| {
                    self.repositories.as_ref().is_some_and(|data| {
                        data.prs
                            .iter()
                            .any(|pr| pr.review.as_ref().is_some_and(|r| r.identity == *identity))
                    })
                };
                if self
                    .review_selected
                    .as_ref()
                    .is_some_and(|selected| !still_there(selected))
                {
                    self.review_selected = None;
                }
                if matches!(&self.confirming, Some(ConfirmStop::Pr { identity, .. })
                    if !still_there(identity))
                {
                    self.confirming = None;
                }
            }
            MayReply::PrReviewed {
                identity,
                decision,
                outcome,
            } => {
                // The ack binds to the call in flight — identity,
                // decision, and an outcome that decision admits. A late
                // or foreign word never becomes this panel's result.
                let honest =
                    self.reviewing
                        .as_ref()
                        .is_some_and(|(asked_identity, asked_decision)| {
                            asked_identity == identity
                                && asked_decision == decision
                                && (matches!(outcome, MayPrOutcome::Submitted)
                                    || (*outcome == MayPrOutcome::Merged
                                        && *decision == MayPrDecision::Merge)
                                    || (*outcome == MayPrOutcome::Closed
                                        && *decision == MayPrDecision::Close))
                        });
                self.reviewing = None;
                if honest {
                    // Submitted is not merged — the refresh this
                    // triggers carries the terminal row.
                    self.notice = Some(match outcome {
                        MayPrOutcome::Submitted => "Submitted".to_owned(),
                        MayPrOutcome::Merged => "Merged".to_owned(),
                        MayPrOutcome::Closed => "Closed".to_owned(),
                    });
                } else {
                    self.failure = Some("the review answer did not match the request".to_owned());
                }
            }
            MayReply::Swarm { boards } => {
                self.boards.clone_from(boards);
            }
            MayReply::Output {
                target,
                cursor,
                bytes,
                status,
                stage_status,
                ..
            } => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(bytes)
                    .unwrap_or_default();
                let status = status_label(status, *stage_status);
                match &mut self.output {
                    Some(pager) if pager.target == *target && pager.cursor <= *cursor => {
                        pager.cursor = *cursor;
                        pager.status = status;
                        pager.push(&decoded);
                    }
                    _ => {
                        let mut pager = OutputPager {
                            target: target.clone(),
                            cursor: *cursor,
                            text: String::new(),
                            tail: Vec::new(),
                            status,
                            scroll: 0,
                            truncated: false,
                        };
                        pager.push(&decoded);
                        self.output = Some(pager);
                    }
                }
            }
            MayReply::Stopped => {
                // The row the stop acted on is gone or ending — the
                // refresh the caller fires re-lists.
            }
            _ => {
                self.failure = Some("the action answered an unexpected reply".to_owned());
            }
        }
    }

    /// Selection falls back to the first row when its identity vanished.
    fn normalize_selection(&mut self) {
        let rows = self.rows();
        if rows.is_empty() {
            self.selected = None;
            return;
        }
        if let Some(selected) = &self.selected
            && rows.iter().any(|row| row.identity() == *selected)
        {
            return;
        }
        self.selected = Some(rows[0].identity());
    }

    /// A `may_work` event's refresh — skipped while the user holds the
    /// panel (editing, an armed stop, a dirty draft: the draft wins) or
    /// coalesced while a request is in flight. Once a request has failed
    /// the stream stops driving — the next read is always `r`.
    pub fn wants_refresh(&mut self) -> bool {
        if self.autos_blocked || self.cooling_down() {
            return false;
        }
        if self.editing {
            self.refresh_blocked = true;
            return false;
        }
        if self.confirming.is_some() {
            // A stopped-job arm still freezes the list; a review arm
            // dies with the change that made its row stale.
            if matches!(self.confirming, Some(ConfirmStop::Pr { .. })) {
                self.confirming = None;
                self.review_selected = None;
            } else {
                self.refresh_blocked = true;
                return false;
            }
        }
        if self.loading {
            self.refresh_queued = true;
            return false;
        }
        true
    }

    /// A `429`'s cooldown is still running.
    pub(super) fn cooling_down(&self) -> bool {
        self.cooldown_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// A replayed `may_work` coalesces onto the panel — its bits flush
    /// to at most one refresh when the stream catches up.
    pub const fn note_replayed(&mut self, section: flyco_core::may::MayWorkSection) {
        self.caught_up_bits |= section_bits(section);
    }

    /// A live item ends catch-up: replayed dirt that touches this view
    /// asks for the one refresh it is worth.
    pub fn flush_catchup(&mut self) -> bool {
        if self.caught_up_bits == 0 {
            return false;
        }
        let bits = std::mem::take(&mut self.caught_up_bits);
        bits & self.view.bit() != 0 && self.wants_refresh()
    }

    /// A pasted payload lands inside the task editor — verbatim but
    /// the carriage returns, so a CRLF paste pastes newlines.
    pub fn paste(&mut self, text: &str) {
        if self.editing {
            self.editor.insert_raw_str(text);
            if let Some(tasks) = &mut self.tasks {
                tasks.dirty = self.editor.text() != tasks.saved;
            }
        }
    }
}

impl OutputPager {
    /// Appends raw output bytes: the tail held from the last read joins
    /// the front, valid UTF-8 decodes, an incomplete sequence stays for
    /// the next read, and every other invalid byte becomes `�` — a
    /// control character or escape never reaches the screen. The text
    /// is bounded — past the cap the oldest bytes drop first.
    fn push(&mut self, bytes: &[u8]) {
        self.tail.extend_from_slice(bytes);
        let mut rest = self.tail.as_slice();
        let mut consumed = 0usize;
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    push_sanitized(&mut self.text, valid);
                    consumed += rest.len();
                    break;
                }
                Err(error) => {
                    let up_to = error.valid_up_to();
                    // `up_to` bytes are valid UTF-8 by definition — the
                    // lossy view costs nothing over the guaranteed.
                    push_sanitized(&mut self.text, &String::from_utf8_lossy(&rest[..up_to]));
                    consumed += up_to;
                    match error.error_len() {
                        Some(len) => {
                            self.text.push('\u{fffd}');
                            consumed += len;
                            rest = &rest[up_to + len..];
                        }
                        // An incomplete sequence — the next chunk
                        // completes it or replaces it.
                        None => break,
                    }
                }
            }
        }
        self.tail.drain(..consumed);
        if self.text.len() > OUTPUT_TEXT_CAP {
            let mut drop = self.text.len() - OUTPUT_TEXT_CAP;
            while !self.text.is_char_boundary(drop) {
                drop += 1;
            }
            self.text.drain(..drop);
            self.truncated = true;
        }
    }
}

/// Text into the pager — newlines and tabs pass, every other control
/// character is dropped so no escape sequence reaches the screen.
fn push_sanitized(text: &mut String, chunk: &str) {
    text.extend(
        chunk
            .chars()
            .filter(|ch| matches!(ch, '\n' | '\t') || !ch.is_control()),
    );
}

/// The status line of an open read — job status plus the stage's when a
/// stage was read.
fn status_label(status: &MayJobStatus, stage: Option<MayStageStatus>) -> String {
    stage.map_or_else(
        || job_status_label(status),
        |stage| {
            format!(
                "stage {} — {}",
                stage_status_label(stage),
                job_status_label(status)
            )
        },
    )
}

/// The view's body rows — its empty state names what it watches.
#[expect(
    clippy::too_many_lines,
    reason = "each view's rows stay beside the others"
)]
fn view_lines(overlay: &MayWorkOverlay) -> Vec<String> {
    if let Some(failure) = &overlay.failure {
        return vec![format!("The action could not run: {failure}")];
    }
    match overlay.view {
        WorkView::Jobs => {
            let rows = overlay.rows();
            if rows.is_empty() && !overlay.loading {
                vec!["No background work — jobs, runs and pipelines appear here.".to_owned()]
            } else {
                rows.iter().map(WorkRow::label).collect()
            }
        }
        WorkView::Tasks => match &overlay.tasks {
            Some(tasks) if !overlay.editing => {
                let mut lines = vec![format!("Plan: {}", plan_label(tasks.plan))];
                lines.extend(tasks.saved.lines().map(str::to_owned));
                if tasks.saved.is_empty() {
                    lines.push("(empty task list)".to_owned());
                }
                lines
            }
            Some(tasks) => {
                let mut lines = vec![format!(
                    "Editing — Enter newline, Ctrl-S save{}",
                    if tasks.dirty { "   modified" } else { "" }
                )];
                lines.extend(overlay.editor.text().lines().map(str::to_owned));
                lines
            }
            None => vec!["Loading the task list…".to_owned()],
        },
        WorkView::Repositories => overlay.repositories.as_ref().map_or_else(
            || vec!["Loading repositories…".to_owned()],
            |data| {
                let mut lines = vec![format!("Issues ({})", data.issues.len())];
                for issue in &data.issues {
                    let state = if issue.closed { "closed" } else { "open" };
                    lines.push(format!(
                        "  #{:<5} {:<7} {}",
                        issue.number,
                        state,
                        issue.title.as_deref().unwrap_or("(no title)")
                    ));
                }
                lines.push(format!("Pull requests ({})", data.prs.len()));
                for pr in &data.prs {
                    let selected = overlay
                        .review_selected
                        .as_ref()
                        .is_some_and(|s| pr.review.as_ref().is_some_and(|r| r.identity == *s));
                    let marker = if selected { "▸" } else { " " };
                    let mut row = format!(
                        "{} #{:<5} {:<9} {:<15} {}",
                        marker, pr.number, pr.state, pr.backend, pr.title
                    );
                    if selected && let Some(review) = &pr.review {
                        use std::fmt::Write as _;
                        let _ = write!(
                            row,
                            "   {}{}",
                            pr.repo,
                            review.head.as_deref().map_or_else(
                                || "  no head — close only".to_owned(),
                                |head| format!("  head {}", &head[..head.len().min(12)])
                            )
                        );
                    }
                    if let Some(checks) = &pr.checks {
                        use std::fmt::Write as _;
                        let _ = write!(
                            row,
                            "   checks {}/{}/{}",
                            checks.passed, checks.pending, checks.failed
                        );
                    }
                    if let Some(transition) = &pr.transition {
                        use std::fmt::Write as _;
                        let _ = write!(row, "   {} by {}", transition.kind, transition.actor);
                    }
                    lines.push(row);
                }
                lines.push(format!("Clones ({})", data.clones.len()));
                for clone in &data.clones {
                    let kind = if clone.local { "local" } else { "remote" };
                    lines.push(format!("  {:<7} {:<40} {}", kind, clone.source, clone.path));
                }
                lines
            },
        ),
        WorkView::Swarm => {
            if overlay.boards.is_empty() && !overlay.loading {
                vec!["No swarm board claims this session.".to_owned()]
            } else {
                let mut lines = Vec::new();
                for board in &overlay.boards {
                    lines.push(format!(
                        "Board {} — epoch {}  max seq {}",
                        board.name, board.epoch, board.max_seq
                    ));
                    lines.push("Members".to_owned());
                    for member in &board.members {
                        let roots = member.roots.join(", ");
                        lines.push(format!(
                            "  {:<9} {:<20} {}{}{}",
                            member.activity,
                            member.name,
                            member.address,
                            if roots.is_empty() { "" } else { "  " },
                            roots
                        ));
                    }
                    lines.push("Messages".to_owned());
                    for message in &board.messages {
                        lines.push(format!(
                            "  #{:<4} {:<9} {:<16} {}",
                            message.seq, message.kind, message.sender, message.body
                        ));
                    }
                }
                lines
            }
        }
    }
}

/// The plan state as a word.
const fn plan_label(plan: flyco_core::may::MayPlan) -> &'static str {
    match plan {
        flyco_core::may::MayPlan::Disabled => "disabled",
        flyco_core::may::MayPlan::Draft => "draft",
        flyco_core::may::MayPlan::Approved => "approved",
    }
}

/// The key hints of the current view — what its controls do, nothing more.
const fn hints(overlay: &MayWorkOverlay) -> &'static str {
    if overlay.output.is_some() {
        " ↑/↓ scroll   n next chunk   Esc back "
    } else if overlay.confirming.is_some() {
        " Enter confirm   Esc cancel "
    } else if overlay.editing {
        " Enter newline   Ctrl-S save   Ctrl-R refresh   Esc keep & close "
    } else {
        match overlay.view {
            WorkView::Jobs => " ↑/↓ select   Enter read   x stop   r refresh   Esc close ",
            WorkView::Tasks => " Enter edit   r refresh   Esc close ",
            WorkView::Repositories => {
                " ↑/↓ scroll   Tab select   m merge   x close   r refresh   Esc close "
            }
            WorkView::Swarm => " ↑/↓ scroll   r refresh   Esc close ",
        }
    }
}

/// Draws the panel — same modal shape as the other May overlays.
#[expect(
    clippy::too_many_lines,
    reason = "the panel's whole layout is one render"
)]
pub fn draw(frame: &mut Frame<'_>, root: Rect, overlay: &MayWorkOverlay, spinner: &str) {
    let title = match overlay.view {
        WorkView::Jobs => "Jobs",
        WorkView::Tasks => "Tasks",
        WorkView::Repositories => "Repositories",
        WorkView::Swarm => "Swarm",
    };
    let area = centered_rect(84, 70, root);
    let block = Block::default()
        .title(format!(" May — {title} "))
        .title_bottom(
            Line::from(Span::styled(
                hints(overlay),
                Style::default().fg(Color::DarkGray),
            ))
            .right_aligned(),
        )
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    // The pinned foot — a failure, a pending-change notice or an armed
    // stop never scrolls away.
    let mut foot: Vec<Line<'_>> = Vec::new();
    if let Some(failure) = &overlay.failure {
        foot.push(Line::from(Span::styled(
            format!("The action could not run: {failure}"),
            Style::default().fg(Color::Red),
        )));
    }
    if overlay.refresh_blocked {
        foot.push(Line::from(Span::styled(
            "Draft held — refresh waits for save, discard or reload.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    if let Some(notice) = &overlay.notice {
        foot.push(Line::from(Span::styled(
            notice.clone(),
            Style::default().fg(Color::DarkGray),
        )));
    }
    if let Some(confirming) = &overlay.confirming {
        match confirming {
            ConfirmStop::Job { label, .. } => {
                foot.push(Line::from(Span::styled(
                    format!("Stop {label}?"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            ConfirmStop::Run { label, .. } => {
                foot.push(Line::from(Span::styled(
                    format!("Cancel {label}?"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            // The frozen call reads whole on its own lines — repo,
            // number, title and the full verified head never clip.
            ConfirmStop::Pr {
                label,
                head,
                title,
                decision,
                ..
            } => {
                foot.push(Line::from(Span::styled(
                    format!("{label}?"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                foot.push(Line::from(title.clone()));
                if let Some(head) = head {
                    foot.push(Line::from(Span::styled(
                        format!("head {head}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                foot.push(Line::from(Span::styled(
                    match decision {
                        MayPrDecision::Merge => "Enter merge   Esc cancel",
                        MayPrDecision::Close => "Enter close   Esc cancel",
                    },
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }
    // The foot wraps to its own height — a frozen review's full head
    // line takes the width it needs, the hint stays beside it.
    let foot_height = Paragraph::new(foot.clone())
        .wrap(Wrap { trim: false })
        .line_count(inner.width.max(1));
    let [body_area, foot_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(u16::try_from(foot_height).unwrap_or(0)),
    ])
    .areas(inner);

    // The body — a loading row, the pager, or the view's rows.
    let mut lines: Vec<Line<'_>> = Vec::new();
    if overlay.loading && overlay.output.is_none() {
        lines.push(Line::from(Span::styled(
            format!("{spinner} Loading…"),
            Style::default().fg(Color::DarkGray),
        )));
    }
    let selected_index: Option<usize>;
    if let Some(pager) = &overlay.output {
        lines.push(Line::from(Span::styled(
            format!(
                "Output — {}{}{}",
                pager.status,
                if pager.truncated {
                    "  (oldest dropped)"
                } else {
                    ""
                },
                if pager.cursor == 0 { "" } else { "  n more" },
            ),
            Style::default().fg(Color::DarkGray),
        )));
        for text in pager.text.lines() {
            lines.push(Line::from(text.to_owned()));
        }
        selected_index = None;
    } else {
        let selecting = overlay.view == WorkView::Jobs && !overlay.rows().is_empty();
        let body = view_lines(overlay);
        if selecting {
            let rows = overlay.rows();
            let selected = overlay.selected_row().map(|row| row.identity());
            selected_index = body
                .iter()
                .zip(rows.iter().map(WorkRow::identity))
                .position(|(_, identity)| selected.as_ref() == Some(&identity));
            let identities: Vec<String> = rows.iter().map(WorkRow::identity).collect();
            for (text, identity) in body.into_iter().zip(identities) {
                if selected.as_ref() == Some(&identity) {
                    lines.push(Line::from(Span::styled(
                        format!("▌ {text}"),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else {
                    lines.push(Line::from(format!("  {text}")));
                }
            }
        } else {
            // A repositories marker is a line — its wrapped row, not a
            // raw index, scrolls into view.
            selected_index = if overlay.view == WorkView::Repositories {
                body.iter()
                    .position(|line| line.starts_with('▸'))
                    .map(|i| i + lines.len())
            } else {
                None
            };
            for text in body {
                lines.push(Line::from(text));
            }
        }
    }

    // Wrapped height per row at this width — ratatui's own wrap does
    // the measuring, so scroll and the caret count in rendered rows.
    let wrap_width = body_area.width.max(1);
    let wrap_height = |line: &Line<'_>| {
        Paragraph::new(vec![line.clone()])
            .wrap(Wrap { trim: false })
            .line_count(wrap_width)
            .max(1)
    };
    let total: usize = lines.iter().map(&wrap_height).sum();
    overlay.wrap_rows.set(total.max(1));
    overlay.view_rows.set(body_area.height as usize);

    // The scroll lands on the pager's own state for output, the
    // overlay's otherwise; a selection keeps itself visible.
    let view_h = body_area.height.max(1) as usize;
    let mut scroll = overlay
        .output
        .as_ref()
        .map_or(overlay.scroll, |pager| pager.scroll)
        .min(total.saturating_sub(view_h));
    if let Some(selected) = selected_index {
        // The selected row's wrapped span.
        let start: usize = lines[..selected].iter().map(&wrap_height).sum();
        let end = start + wrap_height(&lines[selected]);
        if start < scroll {
            scroll = start;
        } else if end > scroll + view_h {
            scroll = end - view_h;
        }
    }

    // The editor's caret — its wrapped row keeps the scroll following.
    if overlay.editing {
        let text = overlay.editor.text();
        let cursor = overlay.editor.cursor_byte().min(text.len());
        let before = &text[..cursor];
        // Row 1 is the "Editing" header. Above the caret, each buffer
        // line takes its wrapped height; the caret's own line adds its
        // within-line wrapped offset.
        // The same pass the wrap uses, walked to the caret's byte:
        // a character over the edge wraps the row, a `\n` ends it — no
        // phantom row for a trailing empty line, no split-scan.
        let mut row = 0usize;
        let mut col = 0usize;
        let wrap_cols = wrap_width as usize;
        for ch in before.chars() {
            if ch == '\n' {
                row += 1;
                col = 0;
            } else {
                col += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if col >= wrap_cols {
                    row += 1;
                    col = 0;
                }
            }
        }
        // Header row + the caret's row within the wrap.
        let row = 1 + row;
        if row < scroll {
            scroll = row;
        } else if row >= scroll + view_h {
            scroll = row + 1 - view_h;
        }
        let cx = body_area.x.saturating_add(
            u16::try_from(col)
                .unwrap_or(0)
                .min(body_area.width.saturating_sub(1)),
        );
        let cy = body_area.y.saturating_add(
            u16::try_from(row.saturating_sub(scroll))
                .unwrap_or(0)
                .min(body_area.height.saturating_sub(1)),
        );
        frame.set_cursor_position((cx, cy));
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    frame.render_widget(
        paragraph.scroll((u16::try_from(scroll).unwrap_or(0), 0)),
        body_area,
    );

    // Scroll carets — an unshown head or tail names itself.
    let shown_bottom = scroll + view_h;
    let buf = frame.buffer_mut();
    if scroll > 0 {
        let arrow = "↑";
        let x = body_area.right().saturating_sub(1);
        let y = body_area.y;
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(arrow);
        }
    }
    if shown_bottom < total {
        let x = body_area.right().saturating_sub(1);
        let y = body_area.bottom().saturating_sub(1);
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol("↓");
        }
    }

    if !foot.is_empty() {
        frame.render_widget(Paragraph::new(foot).wrap(Wrap { trim: false }), foot_area);
    }
}

/// A key inside the work overlay → the action it asks for, when any.
///
/// Pure routing: `app.rs` owns firing the request; this maps the key
/// table — `Enter` reads output or opens the editor, `n` reads the
/// next chunk, `x` arms a stop, `r` refreshes, `Esc` backs out one
/// level at a time.
#[expect(
    clippy::too_many_lines,
    reason = "the overlay's whole key table is one dispatch"
)]
pub fn key(overlay: &mut MayWorkOverlay, key: KeyEvent) -> WorkKeyOutcome {
    // While a request is in flight the panel is read-only — Esc still
    // backs out; nothing else can double-submit.
    if overlay.loading && key.code != KeyCode::Esc {
        return WorkKeyOutcome::None;
    }

    // The editor takes every key until Esc — Enter is a newline,
    // Ctrl-S saves.
    if overlay.editing {
        match key.code {
            KeyCode::Esc => {
                overlay.editing = false;
                return WorkKeyOutcome::None;
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(tasks) = &overlay.tasks {
                    let content = overlay.editor.text().to_owned();
                    return WorkKeyOutcome::Action(MayAction::SaveTasks {
                        revision: tasks.revision.clone(),
                        content,
                    });
                }
                return WorkKeyOutcome::None;
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Ctrl-R: while a newer read waits it adopts it; otherwise
                // it is the panel's refresh. Plain `r` types a letter.
                if let Some(stale) = overlay.stale_tasks.take() {
                    overlay.editor.set_text(stale.saved.clone());
                    if let Some(tasks) = &mut overlay.tasks {
                        tasks.revision = stale.revision;
                        tasks.saved = stale.saved;
                        tasks.plan = stale.plan;
                        tasks.dirty = false;
                    }
                    overlay.refresh_blocked = false;
                } else {
                    return WorkKeyOutcome::Refresh;
                }
            }
            _ => overlay.editor.edit_document(key),
        }
        if let Some(tasks) = &mut overlay.tasks {
            tasks.dirty = overlay.editor.text() != tasks.saved;
        }
        return WorkKeyOutcome::None;
    }

    // An armed stop answers Enter or cancels on Esc — nothing else
    // reaches the list meanwhile.
    if let Some(confirming) = overlay.confirming.clone() {
        match key.code {
            KeyCode::Enter => {
                overlay.confirming = None;
                return WorkKeyOutcome::Action(match confirming {
                    ConfirmStop::Job { target, .. } => MayAction::KillJob { target },
                    ConfirmStop::Run { target, .. } => MayAction::CancelSubagent { target },
                    ConfirmStop::Pr {
                        identity, decision, ..
                    } => {
                        overlay.reviewing = Some((identity.clone(), decision));
                        MayAction::ReviewPr { identity, decision }
                    }
                });
            }
            KeyCode::Esc => {
                overlay.confirming = None;
            }
            _ => {}
        }
        return WorkKeyOutcome::None;
    }

    // The output pager's keys — `n` reads on, Esc returns to the list.
    // The wrapped ceiling is the overlay's own, taken before the
    // pager's borrow.
    let max_scroll = overlay.scroll_max();
    if let Some(pager) = &mut overlay.output {
        match key.code {
            KeyCode::Esc => {
                overlay.output = None;
            }
            KeyCode::Char('n') => {
                return WorkKeyOutcome::Action(MayAction::ReadOutput {
                    target: pager.target.clone(),
                    cursor: pager.cursor,
                });
            }
            KeyCode::Down => {
                pager.scroll = (pager.scroll + 1).min(max_scroll);
            }
            KeyCode::Up => pager.scroll = pager.scroll.saturating_sub(1),
            KeyCode::PageDown => {
                pager.scroll = (pager.scroll + 10).min(max_scroll);
            }
            KeyCode::PageUp => pager.scroll = pager.scroll.saturating_sub(10),
            _ => {}
        }
        return WorkKeyOutcome::None;
    }

    // The repositories view's review keys — Tab cycles the rows that
    // offer a handle, `m`/`x` freeze a call on it.
    if overlay.view == WorkView::Repositories {
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                overlay.select_review(!matches!(key.code, KeyCode::BackTab));
                return WorkKeyOutcome::None;
            }
            KeyCode::Char('m' | 'x') => {
                let Some((identity, decision, label, title, head)) =
                    overlay.reviewable_arm(if key.code == KeyCode::Char('m') {
                        MayPrDecision::Merge
                    } else {
                        MayPrDecision::Close
                    })
                else {
                    return WorkKeyOutcome::None;
                };
                overlay.confirming = Some(ConfirmStop::Pr {
                    label,
                    title,
                    head,
                    identity,
                    decision,
                });
                return WorkKeyOutcome::None;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc => return WorkKeyOutcome::Close,
        KeyCode::Char('r') => return WorkKeyOutcome::Refresh,
        KeyCode::Down => {
            if overlay.view == WorkView::Jobs {
                overlay.select(true);
            } else {
                overlay.scroll_down(1);
            }
        }
        KeyCode::Up => {
            if overlay.view == WorkView::Jobs {
                overlay.select(false);
            } else {
                overlay.scroll_up(1);
            }
        }
        KeyCode::PageDown => overlay.scroll_down(10),
        KeyCode::PageUp => overlay.scroll_up(10),
        KeyCode::Char('x') if overlay.view == WorkView::Jobs => match overlay.selected_row() {
            Some(WorkRow::Job(job)) if matches!(job.status, MayJobStatus::Running) => {
                overlay.confirming = Some(ConfirmStop::Job {
                    label: format!("job {}", job.target.pid),
                    target: job.target.clone(),
                });
            }
            Some(WorkRow::Job(job)) => {
                overlay.failure = Some(format!(
                    "job {} is not running — there is nothing to stop",
                    job.target.pid
                ));
            }
            Some(WorkRow::Run(run)) => {
                overlay.confirming = Some(ConfirmStop::Run {
                    label: format!("run {}", run.target.run_id),
                    target: run.target.clone(),
                });
            }
            _ => {}
        },
        KeyCode::Enter => match overlay.view {
            WorkView::Jobs => match overlay.selected_row() {
                Some(WorkRow::Job(job)) => {
                    return WorkKeyOutcome::Action(MayAction::ReadOutput {
                        target: MayOutputTarget::Job {
                            target: job.target.clone(),
                        },
                        cursor: 0,
                    });
                }
                Some(WorkRow::Stage {
                    pid,
                    launch_id,
                    instance,
                    stage,
                }) => {
                    if stage.retained {
                        return WorkKeyOutcome::Action(MayAction::ReadOutput {
                            target: MayOutputTarget::Stage {
                                pid,
                                launch_id: launch_id.to_owned(),
                                step: stage.step,
                                instance: instance.to_owned(),
                            },
                            cursor: 0,
                        });
                    }
                    overlay.failure =
                        Some("the stage's output is not retained — it cannot be read".to_owned());
                }
                _ => {}
            },
            WorkView::Tasks => {
                if let Some(tasks) = &mut overlay.tasks {
                    // Re-entering keeps a dirty draft — the edit the
                    // user left is theirs to finish; a clean editor
                    // shows the saved list.
                    if !tasks.dirty {
                        overlay.editor.set_text(tasks.saved.clone());
                    }
                    overlay.editing = true;
                }
            }
            _ => {}
        },
        _ => {}
    }
    WorkKeyOutcome::None
}

/// What a key inside the work overlay asked for.
#[derive(Debug)]
pub enum WorkKeyOutcome {
    /// Nothing.
    None,
    /// Close the overlay.
    Close,
    /// Refresh the current view.
    Refresh,
    /// Fire this May action.
    Action(MayAction),
}

/// The floor under any named wait — a `retry after 0` still cools a
/// second so the panel does not hammer.
const MIN_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use flyco_core::may::MayPrReview;

    use super::*;

    fn job() -> MayJob {
        MayJob {
            target: MayJobTarget {
                pid: 223,
                identity: "job-identity".to_owned(),
            },
            script: "pytest -x".to_owned(),
            interpreter: "bash".to_owned(),
            mode: "default".to_owned(),
            elapsed_ms: 1_200,
            status: MayJobStatus::Running,
        }
    }

    fn overlay(view: WorkView) -> MayWorkOverlay {
        MayWorkOverlay::new(view, SessionId::generate(), 1)
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_jobs_view_lists_rows_bound_to_their_identities() {
        let mut overlay = overlay(WorkView::Jobs);
        overlay.apply(&MayReply::Background {
            work: Box::new(MayBackground {
                jobs: vec![job()],
                subagents: vec![MaySubagent {
                    target: MayRunTarget {
                        run_id: "41".to_owned(),
                        identity: "run-identity".to_owned(),
                    },
                    agent: "reviewer".to_owned(),
                    prompt: "check it".to_owned(),
                    prompt_tokens: 10,
                    completion_tokens: 2,
                    requests: 1,
                    elapsed_ms: 5,
                }],
                pipelines: vec![],
            }),
        });
        let rows = overlay.rows();
        assert_eq!(rows.len(), 2);
        // Enter on the selected job → its read, cursor 0.
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let WorkKeyOutcome::Action(MayAction::ReadOutput { target, cursor }) = outcome else {
            panic!("enter read: {outcome:?}");
        };
        assert_eq!(cursor, 0);
        assert!(
            matches!(&target, MayOutputTarget::Job { target } if target.identity == "job-identity")
        );
        // Down selects the run — by identity, not position.
        key(&mut overlay, press(KeyCode::Down));
        let outcome = key(&mut overlay, press(KeyCode::Char('x')));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(matches!(
            overlay.confirming,
            Some(ConfirmStop::Run { ref target, .. }) if target.identity == "run-identity"
        ));
        // Enter on the armed confirm fires the cancel bound to it.
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let WorkKeyOutcome::Action(MayAction::CancelSubagent { target }) = outcome else {
            panic!("enter cancels: {outcome:?}");
        };
        assert_eq!(target.run_id, "41");
        assert_eq!(target.identity, "run-identity");
    }

    #[test]
    fn a_job_stop_arms_then_fires_with_the_rows_identity() {
        let mut overlay = overlay(WorkView::Jobs);
        overlay.apply(&MayReply::Background {
            work: Box::new(MayBackground {
                jobs: vec![job()],
                subagents: vec![],
                pipelines: vec![],
            }),
        });
        // x arms — nothing fires yet.
        let outcome = key(&mut overlay, press(KeyCode::Char('x')));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(matches!(
            overlay.confirming,
            Some(ConfirmStop::Job { ref target, .. }) if target.identity == "job-identity"
        ));
        // Esc drops the armed stop — no action.
        let outcome = key(&mut overlay, press(KeyCode::Esc));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(overlay.confirming.is_none());
        // Arm again, Enter fires KillJob with the row's identity.
        key(&mut overlay, press(KeyCode::Char('x')));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        let WorkKeyOutcome::Action(MayAction::KillJob { target }) = outcome else {
            panic!("enter stops: {outcome:?}");
        };
        assert_eq!(target.pid, 223);
        assert_eq!(target.identity, "job-identity");
    }

    #[test]
    fn a_completed_job_cannot_be_stopped() {
        let mut overlay = overlay(WorkView::Jobs);
        let mut finished = job();
        finished.status = MayJobStatus::Completed { exit_code: 0 };
        overlay.apply(&MayReply::Background {
            work: Box::new(MayBackground {
                jobs: vec![finished],
                subagents: vec![],
                pipelines: vec![],
            }),
        });
        let outcome = key(&mut overlay, press(KeyCode::Char('x')));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(overlay.confirming.is_none());
        assert!(overlay.failure.is_some());
    }

    #[test]
    fn the_output_pager_decodes_across_utf8_page_boundaries() {
        let mut overlay = overlay(WorkView::Jobs);
        // "中" is three bytes — split across the two page chunks.
        let mut chunk_one = "日本語の出力".as_bytes().to_vec();
        let tail = chunk_one.split_off(chunk_one.len() - 2);
        let target = MayOutputTarget::Job {
            target: job().target,
        };
        overlay.apply(&MayReply::Output {
            target: target.clone(),
            cursor: 9,
            bytes: base64::engine::general_purpose::STANDARD.encode(&chunk_one),
            status: MayJobStatus::Running,
            stage_status: None,
            total_bytes: None,
        });
        let pager = overlay.output.as_ref().expect("a pager opens");
        assert!(
            !pager.text.contains('\u{fffd}'),
            "no replacement char leaks"
        );
        overlay.apply(&MayReply::Output {
            target,
            cursor: 11,
            bytes: base64::engine::general_purpose::STANDARD.encode(&tail),
            status: MayJobStatus::Running,
            stage_status: None,
            total_bytes: None,
        });
        let pager = overlay.output.as_ref().expect("the pager");
        assert_eq!(pager.text, "日本語の出力");
        assert_eq!(pager.cursor, 11);
        // 'n' asks for the next chunk from the cursor the reply gave.
        let outcome = key(&mut overlay, press(KeyCode::Char('n')));
        let WorkKeyOutcome::Action(MayAction::ReadOutput { cursor, .. }) = outcome else {
            panic!("n reads on: {outcome:?}");
        };
        assert_eq!(cursor, 11);
        // Esc returns to the list.
        let outcome = key(&mut overlay, press(KeyCode::Esc));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(overlay.output.is_none());
    }

    #[test]
    fn the_task_editor_edits_saves_and_holds_its_draft() {
        let mut overlay = overlay(WorkView::Tasks);
        overlay.apply(&MayReply::Tasks {
            revision: "rev-1".to_owned(),
            content: "- [ ] first 任务\n".to_owned(),
            plan: flyco_core::may::MayPlan::Draft,
        });
        // Enter opens the editor seeded with the read content.
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(overlay.editing);
        assert_eq!(overlay.editor.text(), "- [ ] first 任务\n");
        // Enter inside the editor is a newline, typing is verbatim.
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Char('x')));
        assert_eq!(overlay.editor.text(), "- [ ] first 任务\n\nx");
        assert!(overlay.tasks.as_ref().expect("tasks").dirty);
        // A refused save keeps the draft and the notice — nothing
        // re-reads over it, and event refreshes stop until the user.
        overlay.apply(&MayReply::Refused {
            message: "the task list changed since it was read".to_owned(),
        });
        assert_eq!(overlay.editor.text(), "- [ ] first 任务\n\nx");
        assert!(overlay.tasks.as_ref().expect("tasks").dirty);
        assert!(overlay.autos_blocked);
        // A read under a dirty draft lands beside it — the draft keeps
        // its own revision pair, never a silent rebase.
        overlay.apply(&MayReply::Tasks {
            revision: "rev-2".to_owned(),
            content: "- [ ] someone else\n".to_owned(),
            plan: flyco_core::may::MayPlan::Draft,
        });
        assert_eq!(overlay.editor.text(), "- [ ] first 任务\n\nx");
        assert_eq!(overlay.tasks.as_ref().expect("tasks").revision, "rev-1");
        assert_eq!(
            overlay
                .stale_tasks
                .as_ref()
                .expect("the read waits")
                .revision,
            "rev-2"
        );
        assert!(overlay.refresh_blocked);
        // A plain `r` is a letter in the editor — typed, never fired.
        overlay.loading = false;
        key(&mut overlay, press(KeyCode::Char('r')));
        assert_eq!(overlay.editor.text(), "- [ ] first 任务\n\nxr");
        // Ctrl-R while a newer read waits is the explicit adopt — the
        // newer copy becomes the pair.
        key(
            &mut overlay,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert_eq!(overlay.editor.text(), "- [ ] someone else\n");
        assert_eq!(overlay.tasks.as_ref().expect("tasks").revision, "rev-2");
        assert!(overlay.stale_tasks.is_none());
        // Edit again — Ctrl-S saves under the revision the pair holds.
        key(&mut overlay, press(KeyCode::Char('x')));
        let outcome = key(
            &mut overlay,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        );
        let WorkKeyOutcome::Action(MayAction::SaveTasks { revision, content }) = outcome else {
            panic!("ctrl-s saves: {outcome:?}");
        };
        assert_eq!(revision, "rev-2");
        assert_eq!(content, "- [ ] someone else\nx");
    }

    #[test]
    fn a_dirty_draft_blocks_the_refresh_but_queues_nothing() {
        let mut overlay = overlay(WorkView::Tasks);
        overlay.apply(&MayReply::Tasks {
            revision: "rev-1".to_owned(),
            content: "- [ ] one\n".to_owned(),
            plan: flyco_core::may::MayPlan::Disabled,
        });
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Char('x')));
        // Editing + dirty — an event refresh is refused, flagged for the
        // notice, and never queued.
        assert!(!overlay.wants_refresh());
        assert!(overlay.refresh_blocked);
        // An armed stop blocks the same way.
        overlay = MayWorkOverlay::new(WorkView::Jobs, overlay.session, 1);
        overlay.loading = false;
        overlay.apply(&MayReply::Background {
            work: Box::new(MayBackground {
                jobs: vec![job()],
                subagents: vec![],
                pipelines: vec![],
            }),
        });
        key(&mut overlay, press(KeyCode::Char('x')));
        assert!(overlay.confirming.is_some());
        assert!(!overlay.wants_refresh());
        // A paste lands inside the editor verbatim.
        overlay = MayWorkOverlay::new(WorkView::Tasks, overlay.session, 1);
        overlay.apply(&MayReply::Tasks {
            revision: "rev-1".to_owned(),
            content: String::new(),
            plan: flyco_core::may::MayPlan::Disabled,
        });
        key(&mut overlay, press(KeyCode::Enter));
        overlay.paste("- [ ] pasted\n- [x] 第二行 日本語 한국어\r\n");
        assert_eq!(
            overlay.editor.text(),
            "- [ ] pasted\n- [x] 第二行 日本語 한국어\n"
        );
        assert!(overlay.tasks.as_ref().expect("tasks").dirty);
        // A clean panel refreshes at once.
        overlay = MayWorkOverlay::new(WorkView::Jobs, overlay.session, 1);
        overlay.loading = false;
        assert!(overlay.wants_refresh());
        // A pending request coalesces the invalidation to one trailing
        // refresh.
        overlay.loading = true;
        assert!(!overlay.wants_refresh());
        assert!(overlay.refresh_queued);
    }

    /// The drawn panel — rows wrapped at the body's width, the pager's
    /// own scroll honoured, the pinned foot and the scroll carets.
    #[test]
    fn the_drawn_panel_scrolls_wrapped_output_and_pins_its_foot() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut overlay = MayWorkOverlay::new(WorkView::Jobs, SessionId::generate(), 1);
        overlay.apply(&MayReply::Background {
            work: Box::new(MayBackground {
                jobs: vec![job()],
                subagents: vec![],
                pipelines: vec![],
            }),
        });
        // A read long enough that the tail sits below the fold.
        let text = (1..=40)
            .map(|n| format!("line {n:02} of some longer command output"))
            .collect::<Vec<_>>()
            .join("\n");
        overlay.apply(&MayReply::Output {
            target: MayOutputTarget::Job {
                target: job().target,
            },
            cursor: 7,
            bytes: base64::engine::general_purpose::STANDARD.encode(&text),
            status: MayJobStatus::Running,
            stage_status: None,
            total_bytes: None,
        });
        let pager = overlay.output.as_mut().expect("the pager");
        pager.scroll = 20;

        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend).expect("the terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");

        let shown = (0..16)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        // The scroll honoured: the head rows are not drawn, a row from
        // the middle is, and the tail carets name both directions.
        assert!(shown.contains("line 2"), "the scroll moved:\n{shown}");
        assert!(
            !shown.contains("line 01"),
            "the head scrolled off:\n{shown}"
        );
        assert!(shown.contains('↑'), "the head caret:\n{shown}");
        assert!(shown.contains('↓'), "the tail caret:\n{shown}");
        // The armed stop pins under the scroll — it never scrolls off.
        overlay.confirming = Some(ConfirmStop::Job {
            label: "job 223".to_owned(),
            target: flyco_core::may::MayJobTarget {
                identity: "job-id".to_owned(),
                pid: 223,
            },
        });
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");
        let shown = (0..16)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("Stop job 223?"), "the pinned foot:\n{shown}");
    }

    /// A 64-column panel: the selected marker scrolls its row into
    /// view, and the frozen confirm shows the whole verified head.
    #[test]
    fn a_narrow_panel_shows_the_full_review_and_brings_the_row_in_view() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut overlay = overlay(WorkView::Repositories);
        let head = "0123456789abcdef0123456789abcdef01234567";
        overlay.apply(&MayReply::Repositories {
            issues: (1..=10)
                .map(|n| MayIssue {
                    number: n,
                    title: Some(format!("issue {n}")),
                    closed: false,
                })
                .collect(),
            prs: vec![reviewable_pr(77, Some(head))],
            clones: vec![],
        });
        // The first row sits under a tall issues block — Tab must draw
        // its marker.
        key(&mut overlay, press(KeyCode::Tab));
        let backend = TestBackend::new(64, 14);
        let mut terminal = Terminal::new(backend).expect("the terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");
        let shown = (0..14)
            .map(|y| {
                (0..64)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains('▸'), "the marked row is drawn:\n{shown}");

        // Arm the merge — the foot takes wrapped rows, the head whole.
        key(&mut overlay, press(KeyCode::Char('m')));
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");
        let lines = (0..14)
            .map(|y| {
                (0..64)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let squashed = lines
            .iter()
            .map(|l| l.trim_end())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            squashed.contains(&format!("head {head}")),
            "the whole head is drawn:\n{}",
            lines.join("\n")
        );
        assert!(
            squashed.contains("Merge lexoliu/flyco #77?"),
            "the frozen call:\n{}",
            lines.join("\n")
        );

        // A manual scroll is the user leaving the row — the selection
        // retires, never follows.
        overlay.scroll_down(3);
        assert!(overlay.review_selected.is_none());
    }

    /// One long line wraps to many rows — `PageDown` scrolls it, and a
    /// draft's conflict pins its own notice under the list.
    #[test]
    fn page_down_scrolls_one_wrapped_line_and_a_conflict_shows() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut overlay = MayWorkOverlay::new(WorkView::Jobs, SessionId::generate(), 1);
        overlay.apply(&MayReply::Background {
            work: Box::new(MayBackground {
                jobs: vec![job()],
                subagents: vec![],
                pipelines: vec![],
            }),
        });
        // One line, far wider than the panel — its tail only exists
        // below the fold.
        overlay.apply(&MayReply::Output {
            target: MayOutputTarget::Job {
                target: job().target,
            },
            cursor: 3,
            bytes: base64::engine::general_purpose::STANDARD.encode("a".repeat(300)),
            status: MayJobStatus::Running,
            stage_status: None,
            total_bytes: None,
        });
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).expect("the terminal");
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");
        assert_eq!(overlay.output.as_ref().expect("pager").scroll, 0);
        assert!(overlay.scroll_max() > 0, "one long line wraps deep");

        key(&mut overlay, press(KeyCode::PageDown));
        assert_eq!(
            overlay.output.as_ref().expect("pager").scroll,
            overlay.scroll_max(),
            "PageDown lands at the wrap's end"
        );
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");
        let shown = (0..10)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains('↑'), "the scrolled-away head:\n{shown}");

        // A held draft names itself under the list — the rows stay up.
        overlay = MayWorkOverlay::new(WorkView::Tasks, overlay.session, 1);
        overlay.apply(&MayReply::Tasks {
            revision: "rev-1".to_owned(),
            content: "- [ ] one\n".to_owned(),
            plan: flyco_core::may::MayPlan::Disabled,
        });
        key(&mut overlay, press(KeyCode::Enter));
        key(&mut overlay, press(KeyCode::Char('x')));
        overlay.apply(&MayReply::Tasks {
            revision: "rev-2".to_owned(),
            content: "- [ ] changed\n".to_owned(),
            plan: flyco_core::may::MayPlan::Disabled,
        });
        assert!(overlay.stale_tasks.is_some());
        terminal
            .draw(|frame| draw(frame, frame.area(), &overlay, "⠋"))
            .expect("the draw");
        let shown = (0..10)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            shown.contains("Draft held"),
            "the held-draft notice:\n{shown}"
        );
        assert!(
            shown.contains("- [ ] one"),
            "the draft's rows stay:\n{shown}"
        );
    }
    fn reviewable_pr(number: i64, head: Option<&str>) -> MayPr {
        MayPr {
            number,
            repo: "lexoliu/flyco".to_owned(),
            title: format!("patch {number}"),
            state: "open".to_owned(),
            backend: "may".to_owned(),
            checks: None,
            transition: None,
            review: Some(MayPrReview {
                identity: format!("handle-{number}"),
                head: head.map(str::to_owned),
            }),
        }
    }

    fn plain_pr(number: i64) -> MayPr {
        MayPr {
            number,
            repo: "lexoliu/flyco".to_owned(),
            title: format!("patch {number}"),
            state: "open".to_owned(),
            backend: "may".to_owned(),
            checks: None,
            transition: None,
            review: None,
        }
    }

    #[test]
    fn tab_arms_review_and_enter_fires_the_frozen_call() {
        let mut overlay = overlay(WorkView::Repositories);
        overlay.apply(&MayReply::Repositories {
            issues: vec![],
            prs: vec![
                plain_pr(1),
                reviewable_pr(2, Some("0123456789abcdef0123456789abcdef01234567")),
                reviewable_pr(3, None),
            ],
            clones: vec![],
        });
        // No target until Tab picks one.
        let outcome = key(&mut overlay, press(KeyCode::Char('m')));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(overlay.confirming.is_none());
        // Tab lands on the first reviewable row, skipping plain ones.
        key(&mut overlay, press(KeyCode::Tab));
        assert_eq!(overlay.review_selected.as_deref(), Some("handle-2"));
        key(&mut overlay, press(KeyCode::Tab));
        assert_eq!(overlay.review_selected.as_deref(), Some("handle-3"));
        // BackTab wraps the other way.
        key(&mut overlay, press(KeyCode::BackTab));
        assert_eq!(overlay.review_selected.as_deref(), Some("handle-2"));
        // `m` freezes merge on the head-bearing row; Enter fires it.
        let outcome = key(&mut overlay, press(KeyCode::Char('m')));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(matches!(
            &overlay.confirming,
            Some(ConfirmStop::Pr {
                decision: MayPrDecision::Merge,
                ..
            })
        ));
        let outcome = key(&mut overlay, press(KeyCode::Enter));
        assert!(matches!(
            outcome,
            WorkKeyOutcome::Action(MayAction::ReviewPr {
                ref identity,
                decision: MayPrDecision::Merge,
            }) if identity == "handle-2"
        ));
        // A head-less row never merges — `m` is dead, `x` arms close.
        key(&mut overlay, press(KeyCode::Tab));
        assert_eq!(overlay.review_selected.as_deref(), Some("handle-3"));
        key(&mut overlay, press(KeyCode::Char('m')));
        assert!(overlay.confirming.is_none());
        key(&mut overlay, press(KeyCode::Char('x')));
        assert!(matches!(
            &overlay.confirming,
            Some(ConfirmStop::Pr {
                decision: MayPrDecision::Close,
                ..
            })
        ));
        // Esc cancels the arm, then the second Esc closes the panel.
        let outcome = key(&mut overlay, press(KeyCode::Esc));
        assert!(matches!(outcome, WorkKeyOutcome::None));
        assert!(overlay.confirming.is_none());
        let outcome = key(&mut overlay, press(KeyCode::Esc));
        assert!(matches!(outcome, WorkKeyOutcome::Close));
    }

    #[test]
    fn a_refreshed_listing_retires_the_arm_and_the_selection() {
        let mut overlay = overlay(WorkView::Repositories);
        overlay.apply(&MayReply::Repositories {
            issues: vec![],
            prs: vec![reviewable_pr(
                2,
                Some("0123456789abcdef0123456789abcdef01234567"),
            )],
            clones: vec![],
        });
        key(&mut overlay, press(KeyCode::Tab));
        key(&mut overlay, press(KeyCode::Char('x')));
        assert!(overlay.confirming.is_some());
        // The same handle under a moved row is gone — the arm dies.
        overlay.apply(&MayReply::Repositories {
            issues: vec![],
            prs: vec![{
                let mut pr = reviewable_pr(2, Some("0123456789abcdef0123456789abcdef01234567"));
                pr.review.as_mut().expect("handle").identity = "moved".to_owned();
                pr
            }],
            clones: vec![],
        });
        assert!(overlay.confirming.is_none());
        assert!(overlay.review_selected.is_none());
        // A refusal retires an arm too.
        overlay.apply(&MayReply::Repositories {
            issues: vec![],
            prs: vec![reviewable_pr(
                2,
                Some("0123456789abcdef0123456789abcdef01234567"),
            )],
            clones: vec![],
        });
        key(&mut overlay, press(KeyCode::Tab));
        key(&mut overlay, press(KeyCode::Char('x')));
        assert!(overlay.confirming.is_some());
        overlay.apply(&MayReply::Refused {
            message: "the session is paused".to_owned(),
        });
        assert!(overlay.confirming.is_none());
    }

    #[test]
    fn a_submitted_review_is_not_a_terminal_word() {
        let mut overlay = overlay(WorkView::Repositories);
        overlay.reviewing = Some(("handle-2".to_owned(), MayPrDecision::Merge));
        overlay.apply(&MayReply::PrReviewed {
            identity: "handle-2".to_owned(),
            decision: MayPrDecision::Merge,
            outcome: MayPrOutcome::Submitted,
        });
        assert_eq!(overlay.notice.as_deref(), Some("Submitted"));
        // A reply naming nothing asked is a fixed failure, not a notice.
        overlay.apply(&MayReply::PrReviewed {
            identity: "handle-3".to_owned(),
            decision: MayPrDecision::Close,
            outcome: MayPrOutcome::Closed,
        });
        assert_eq!(
            overlay.failure.as_deref(),
            Some("the review answer did not match the request")
        );
        overlay.failure = None;
        overlay.reviewing = Some(("handle-3".to_owned(), MayPrDecision::Close));
        overlay.apply(&MayReply::PrReviewed {
            identity: "handle-3".to_owned(),
            decision: MayPrDecision::Close,
            outcome: MayPrOutcome::Closed,
        });
        assert_eq!(overlay.notice.as_deref(), Some("Closed"));
    }
}
