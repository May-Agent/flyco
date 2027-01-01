//! The May side action's private modal — its state, the reply's
//! rendering and the draw pass. Nothing here reaches the transcript:
//! the answer belongs to the one who asked.

use std::cell::Cell;

use flyco_core::may::{MayCacheMissCause, MayExecution, MayModes, MayPlan, MayReply, MayUsage};
use flyco_core::{ContextUsage, SessionId};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::input::Composer;
use crate::tui::render::centered_rect;

/// Where a [`MayOverlay`] stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MayOverlayState {
    /// Collecting free text — a `btw` opened without its question.
    Input,
    /// The control plane has not answered yet.
    Loading,
    /// `lines` holds the result.
    Done,
    /// The request failed — `lines` says why.
    Failed,
}

/// A May side action's private modal: input, loading, error or result —
/// never the transcript, because the answer belongs to who asked.
#[derive(Debug)]
pub struct MayOverlay {
    /// The action's name, in the frame.
    pub title: &'static str,
    /// Session the action was issued to — a reply landing after a switch
    /// is stale and is dropped.
    pub session: SessionId,
    /// Which open this is — a reopen stales an older answer.
    pub generation: u64,
    /// Result or error lines, scrollable.
    pub lines: Vec<String>,
    /// Where it stands.
    pub state: MayOverlayState,
    /// Top physical row of the scroll window — wrapped rows, not items.
    /// `Down` advances it, `Up` reverses, both bounded by the last
    /// rendered content height.
    pub scroll: usize,
    /// The `btw` question being collected — the composer's own editor:
    /// Unicode editing, cursor movement and kills identical to the main
    /// prompt's, and no history.
    pub input: Composer,
    /// Rows `lines` wrapped to at the last render's width — the bound
    /// `scroll` stays under. The renderer refreshes it every frame;
    /// before the first it reads `0`, keeping the view at top.
    pub wrap_rows: Cell<usize>,
    /// Rows the result area showed at the last render — `wrap_rows` less
    /// this is the scroll's ceiling.
    pub view_rows: Cell<usize>,
    /// A bottom-title hint overriding the per-state default — the
    /// approval detail view names its decision keys.
    pub hint: Option<&'static str>,
}

impl MayOverlay {
    /// A fresh modal — `needs_input` opens it collecting text (the `btw`
    /// question a bare `/btw` still owes), otherwise it is loading.
    #[must_use]
    pub fn new(
        title: &'static str,
        session: SessionId,
        generation: u64,
        needs_input: bool,
    ) -> Self {
        Self {
            title,
            session,
            generation,
            lines: Vec::new(),
            state: if needs_input {
                MayOverlayState::Input
            } else {
                MayOverlayState::Loading
            },
            scroll: 0,
            input: Composer::default(),
            wrap_rows: Cell::new(0),
            view_rows: Cell::new(0),
            hint: None,
        }
    }

    /// The furthest the top row may sit — content fully scrolled.
    fn scroll_max(&self) -> usize {
        self.wrap_rows
            .get()
            .saturating_sub(self.view_rows.get().max(1))
    }

    /// `Down`/`PageDown` — toward the end, stopping at it.
    pub fn scroll_down(&mut self, rows: usize) {
        self.scroll = (self.scroll + rows).min(self.scroll_max());
    }

    /// `Up`/`PageUp` — toward the top, stopping at it.
    pub const fn scroll_up(&mut self, rows: usize) {
        self.scroll = self.scroll.saturating_sub(rows);
    }
}

/// One reply → the lines the modal shows.
pub fn reply_lines(reply: &MayReply) -> Vec<String> {
    match reply {
        MayReply::Btw { answer } => answer.lines().map(str::to_owned).collect(),
        MayReply::PrReviewed { outcome, .. } => vec![match outcome {
            flyco_core::may::MayPrOutcome::Submitted => "Review submitted — refreshing".to_owned(),
            flyco_core::may::MayPrOutcome::Merged => "Merged".to_owned(),
            flyco_core::may::MayPrOutcome::Closed => "Closed".to_owned(),
        }],
        MayReply::Workspace { .. } => vec!["Private workspace".to_owned()],
        MayReply::AcpChoice { .. } => vec!["ACP choice required".to_owned()],
        MayReply::Profiles { view } => vec![format!(
            "{} profiles — {} selected",
            view.profiles.len(),
            view.profiles
                .iter()
                .find(|row| row.id == view.selected)
                .map_or("?", |row| row.name.as_str())
        )],
        MayReply::Progress {
            done,
            total,
            waiting_to_land,
            waiting_on_other,
            not_started,
            waiting_on_user,
        } => {
            let mut lines = vec![format!("{done} done of {total}"), String::new()];
            for (label, items) in [
                ("Waiting to land", waiting_to_land),
                ("Waiting on other", waiting_on_other),
                ("Not started", not_started),
                ("Waiting on you", waiting_on_user),
            ] {
                if !items.is_empty() {
                    lines.push(format!("{label}:"));
                    lines.extend(items.iter().map(|item| format!("  {item}")));
                }
            }
            lines
        }
        MayReply::Recap { started } => vec![
            if *started {
                "Recap started"
            } else {
                "Nothing to recap"
            }
            .to_owned(),
        ],
        MayReply::Usage { report } => usage_lines(report),
        MayReply::Context { usage } => context_lines(usage),
        MayReply::ContextDump {
            path,
            message_count,
            text,
        } => {
            let mut lines = vec![
                format!("Messages          {message_count}"),
                format!("Path              {path}"),
                String::new(),
            ];
            lines.extend(text.lines().map(str::to_owned));
            lines
        }
        MayReply::Compact {
            compacted,
            messages_compacted,
            messages_remaining,
            summary,
        } => {
            let mut lines = vec![if *compacted {
                format!("{messages_compacted} compacted, {messages_remaining} kept")
            } else {
                "Nothing to compact".to_owned()
            }];
            if let Some(summary) = summary.as_deref().filter(|s| !s.trim().is_empty()) {
                lines.push(String::new());
                lines.extend(summary.lines().map(str::to_owned));
            }
            lines
        }
        MayReply::Modes { state } => modes_lines(state),
        MayReply::Refused { message } => vec![message.clone()],
        // Work and turns replies land on their own overlays, not on
        // this modal — a stray one here means the reply outlived it.
        MayReply::Background { .. }
        | MayReply::Queue { .. }
        | MayReply::History { .. }
        | MayReply::Rewound { .. }
        | MayReply::Output { .. }
        | MayReply::Stopped
        | MayReply::Questions { .. }
        | MayReply::Answered
        | MayReply::Tasks { .. }
        | MayReply::Repositories { .. }
        | MayReply::Swarm { .. } => vec!["That answer belongs to a work view.".to_owned()],
    }
}

/// The modes snapshot's lines — one labeled row per setting, the same
/// readback `/modes` shows after every mode action.
fn modes_lines(modes: &MayModes) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Plan              {}",
            match modes.plan {
                MayPlan::Disabled => "disabled",
                MayPlan::Draft => "draft",
                MayPlan::Approved => "approved",
            }
        ),
        format!(
            "Execution         {}",
            match &modes.execution {
                MayExecution::Standard => "standard".to_owned(),
                MayExecution::Orchestrator => "orchestrator".to_owned(),
                MayExecution::Fusion { sidekick_model } =>
                    format!("fusion — {}", sidekick_model.trim_start_matches("flyco::")),
            }
        ),
        format!(
            "Truman            {}",
            modes.truman.as_ref().map_or_else(
                || "off".to_owned(),
                |truman| truman.model.trim_start_matches("flyco::").to_owned(),
            )
        ),
        format!(
            "Memory            {}",
            if modes.memory_off { "off" } else { "on" }
        ),
        format!(
            "Unattended        {}",
            if modes.yolo { "on" } else { "off" }
        ),
    ];
    if let Some(truman) = &modes.truman {
        if let Some(effort) = &truman.effort {
            lines.push(format!("  Truman effort   {effort}"));
        }
        lines.push(String::new());
        lines.extend(truman.prompt.lines().map(str::to_owned));
    }
    if let Some(agent) = &modes.fusion_active_agent {
        lines.push(format!("Active member     {agent}"));
    }
    lines
}

/// The window breakdown's lines — model, totals, threshold, categories:
/// the same rows `/context` reports on any harness.
fn context_lines(usage: &ContextUsage) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(model) = &usage.model {
        lines.push(format!("Model {model}"));
    }
    if let Some(window) = usage.window {
        let percent = window
            .used_tokens
            .saturating_mul(100)
            .checked_div(window.size_tokens)
            .unwrap_or(0);
        lines.push(format!(
            "Window {} / {} ({percent}%)",
            window.used_tokens, window.size_tokens
        ));
    }
    if let Some(threshold) = usage.auto_compact {
        lines.push(format!("Auto-compaction at {threshold}"));
    }
    if !usage.categories.is_empty() {
        lines.push(String::new());
        for row in &usage.categories {
            lines.push(format!("{:<20} {}", row.name, row.tokens));
        }
    }
    if !usage.agents.is_empty() {
        lines.push(String::new());
        for row in &usage.agents {
            lines.push(format!("{:<20} {}", row.name, row.tokens));
        }
    }
    lines
}

/// The usage report's lines: totals, then per-model rows, then the
/// cache-miss table and the newest misses — one labeled row per fact.
fn usage_lines(report: &MayUsage) -> Vec<String> {
    let mut lines = vec![
        format!("API time          {}", fmt_ms(report.api_ms)),
        format!("Wall time         {}", fmt_ms(report.wall_ms)),
        format!(
            "Cost              {}",
            report
                .total_cost
                .map_or_else(|| "—".to_owned(), |c| c.to_string())
        ),
        format!("In requests       {}", fmt_ms(report.split.api_ms)),
        format!("In tools          {}", fmt_ms(report.split.tools_ms)),
        format!("Waiting on you    {}", fmt_ms(report.split.user_wait_ms)),
        format!("Idle              {}", fmt_ms(report.split.idle_ms)),
    ];
    for model in &report.models {
        lines.push(String::new());
        lines.push(model.model.clone());
        lines.push(format!(
            "  Requests        {} ({} keep-warm)",
            model.requests, model.keep_warm_requests
        ));
        lines.push(format!("  Prompt tokens   {}", model.prompt_tokens));
        lines.push(format!("  Completion      {}", model.completion_tokens));
        lines.push(format!("  Cache read      {}", model.cache_read_tokens));
        lines.push(format!("  Cache written   {}", model.cache_write_tokens));
        lines.push(format!("  API time        {}", fmt_ms(model.api_ms)));
        lines.push(format!(
            "  Cost            {}",
            model.cost.map_or_else(|| "—".to_owned(), |c| c.to_string())
        ));
        if model.cache_misses > 0 {
            lines.push(format!("  Misses          {}", model.cache_misses));
            lines.push(format!("  Tokens not read {}", model.cache_miss_tokens));
        }
    }
    for role in &report.roles {
        lines.push(String::new());
        lines.push(format!("Role {}", role.role));
        lines.push(format!(
            "  Requests        {} ({} keep-warm)",
            role.requests, role.keep_warm_requests
        ));
        lines.push(format!("  Prompt tokens   {}", role.prompt_tokens));
        lines.push(format!("  Completion      {}", role.completion_tokens));
        lines.push(format!("  Cache read      {}", role.cache_read_tokens));
        lines.push(format!("  Cache written   {}", role.cache_write_tokens));
        lines.push(format!("  API time        {}", fmt_ms(role.api_ms)));
        lines.push(format!(
            "  Cost            {}",
            role.cost.map_or_else(|| "—".to_owned(), |c| c.to_string())
        ));
        for model in &role.models {
            lines.push(format!("    {} — {} requests", model.model, model.requests));
        }
    }
    if !report.cache_miss_causes.is_empty() {
        lines.push(String::new());
        lines.push("Cache misses".to_owned());
        for cause in &report.cache_miss_causes {
            lines.push(format!("  {}", cause_label(cause.cause)));
            lines.push(format!("    misses        {}", cause.misses));
            lines.push(format!("    tokens        {}", cause.missed_tokens));
        }
    }
    if !report.recent_cache_misses.is_empty() {
        lines.push(String::new());
        lines.push("Recent misses".to_owned());
        for miss in &report.recent_cache_misses {
            lines.push(format!("  {} — {}", miss.model, cause_label(miss.cause)));
            lines.push(format!("    at            {}", miss.timestamp));
            lines.push(format!("    tokens        {}", miss.missed_tokens));
            lines.push(format!("    gap           {}", fmt_ms(miss.gap_ms)));
        }
    }
    lines
}

/// A cache-miss cause as a person reads it — the API's snake name is the
/// wire's, not the row's.
const fn cause_label(cause: MayCacheMissCause) -> &'static str {
    match cause {
        MayCacheMissCause::ToolsChanged => "tools changed",
        MayCacheMissCause::Compaction => "compaction",
        MayCacheMissCause::Expired => "expired",
        MayCacheMissCause::AgentRebuilt => "agent rebuilt",
        MayCacheMissCause::PrefixChanged => "prefix changed",
        MayCacheMissCause::ModelSwitched => "model switched",
        MayCacheMissCause::ProviderDropped => "provider dropped",
    }
}

/// Milliseconds as a compact duration a person scans: `1.2s`, `3.0m`.
fn fmt_ms(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{}.{}m", ms / 60_000, ms % 60_000 / 6_000)
    } else {
        format!("{}.{}s", ms / 1_000, ms % 1_000 / 100)
    }
}

/// The May action's private modal: the title and what it is doing, an
/// input line while it collects a `btw` question, then the scrollable
/// result — `Esc` dismisses, and nothing of it reaches the transcript.
pub fn draw(frame: &mut Frame<'_>, root: Rect, overlay: &MayOverlay, spinner: &str) {
    let area = centered_rect(72, 62, root);
    let block = Block::default()
        .title(format!(" May — {} ", overlay.title))
        .title_bottom(
            Line::from(Span::styled(
                overlay.hint.unwrap_or(match overlay.state {
                    MayOverlayState::Input => " Enter send   Esc cancel ",
                    _ => " ↑/↓ scroll   Esc close ",
                }),
                Style::default().fg(Color::DarkGray),
            ))
            .right_aligned(),
        )
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    // The input row shows the slice of the composer's buffer the cursor
    // is inside — `visible_window` tracks it the way the prompt does.
    let input_width = usize::from(inner.width).saturating_sub(2);
    let (visible, cursor_col) = overlay.input.visible_window(input_width);

    let (head, body): (Vec<Line<'_>>, &[String]) = match overlay.state {
        MayOverlayState::Input => (
            vec![Line::from(vec![
                Span::styled(
                    "> ",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(visible.to_owned()),
            ])],
            &[],
        ),
        MayOverlayState::Loading => (
            vec![Line::from(Span::styled(
                format!("{spinner} Working…"),
                Style::default().fg(Color::DarkGray),
            ))],
            &[],
        ),
        MayOverlayState::Done => (Vec::new(), overlay.lines.as_slice()),
        MayOverlayState::Failed => (
            vec![Line::from(Span::styled(
                "The action could not run:",
                Style::default().fg(Color::Red),
            ))],
            overlay.lines.as_slice(),
        ),
    };

    // The composer cursor lands mid-line where editing put it — the
    // input row is the first line of `inner`.
    if overlay.state == MayOverlayState::Input && inner.width > 2 && !inner.is_empty() {
        let cx = inner.x
            + 2
            + u16::try_from(cursor_col)
                .unwrap_or(0)
                .min(inner.width.saturating_sub(3));
        frame.set_cursor_position((cx, inner.y));
    }

    let lines: Vec<Line<'_>> = head
        .into_iter()
        .chain(body.iter().map(|text| Line::from(text.clone())))
        .collect();
    // `scroll` counts wrapped physical rows from the top, bounded by the
    // paragraph's own measure at the width it is about to draw at.
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    overlay
        .wrap_rows
        .set(paragraph.line_count(inner.width).max(1));
    overlay.view_rows.set(inner.height as usize);
    let scroll = u16::try_from(overlay.scroll.min(overlay.scroll_max())).unwrap_or(0);
    frame.render_widget(paragraph.scroll((scroll, 0)), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use flyco_core::harness::ContextCost;

    #[test]
    fn context_lines_lists_each_companion_roles_tokens() {
        let usage = ContextUsage {
            model: Some("mock-model".to_owned()),
            window: None,
            auto_compact: None,
            categories: vec![ContextCost {
                name: "system".to_owned(),
                tokens: 3_000,
                deferred: false,
            }],
            mcp_tools: Vec::new(),
            memory_files: Vec::new(),
            agents: vec![ContextCost {
                name: "sidekick".to_owned(),
                tokens: 1_500,
                deferred: false,
            }],
            skills: Vec::new(),
        };
        let lines = context_lines(&usage);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("sidekick") && line.contains("1500")),
            "the companion role's tokens are visible: {lines:?}"
        );
    }
}
