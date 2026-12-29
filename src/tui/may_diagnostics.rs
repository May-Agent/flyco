//! `/bug` inspects one private snapshot. Filters never fetch another page.

use std::cell::Cell;
use std::fmt::Display;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::may::MayWorkspaceRequest;
use flyco_core::may::diagnostics::{MayBugReport, MayDeliveryStatus, MayDiagnostics};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::input::Composer;
use super::may_library::SaveFile;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;

#[derive(Clone, Copy, Default)]
enum Tab {
    #[default]
    Health,
    Requests,
    Network,
    Notifications,
}

impl Tab {
    const fn filters(self) -> &'static [&'static str] {
        match self {
            Self::Health => &["Overview"],
            Self::Requests => &["All", "Failed", "Successful"],
            Self::Network => &["All", "Denied", "Allowed"],
            Self::Notifications => &["All", "Failed", "Pending", "Delivered"],
        }
    }
}

#[derive(Default)]
pub(super) struct Diagnostics {
    tab: Tab,
    filter: usize,
    scroll: usize,
    max_scroll: Cell<usize>,
    save: Option<Composer>,
}

fn count(value: Option<impl Display>) -> String {
    value.map_or_else(|| "-".to_owned(), |n| n.to_string())
}

fn overview(report: &MayBugReport) -> Vec<String> {
    let mut lines = vec![format!("Wire protocol  {}", report.wire_version)];
    if let Some(health) = &report.health {
        let state = if health.ok { "Healthy" } else { "Unhealthy" };
        let index = if health.index_failed {
            "Failed"
        } else {
            "Ready"
        };
        lines.push(format!("Daemon  {state}"));
        lines.push(format!("Build  {}", health.build));
        lines.push(format!("Search index  {index}  {} pending", health.pending));
    } else {
        lines.push("Daemon health unavailable".to_owned());
    }
    lines.push(String::new());
    lines.push("Recent session activity".to_owned());
    if let Some(stats) = &report.requests {
        lines.push(format!(
            "Requests  {}  Failed  {}",
            stats.count, stats.failed
        ));
        if let Some(ms) = stats.average_ms {
            lines.push(format!("Average latency  {ms} ms"));
        }
        lines.push(format!(
            "Prompt tokens  {}  Cache read  {}  Written  {}",
            count(stats.prompt_tokens),
            count(stats.cache_read_tokens),
            count(stats.cache_write_tokens)
        ));
    } else {
        lines.push("Requests unavailable".to_owned());
    }
    lines.push(report.network.as_ref().map_or_else(
        || "Network unavailable".to_owned(),
        |n| format!("Network  {} allowed  {} denied", n.allowed, n.denied),
    ));
    lines.push(report.notifications.as_ref().map_or_else(
        || "Notifications unavailable".to_owned(),
        |n| {
            format!(
                "Notifications  {} delivered  {} pending  {} failed",
                n.delivered, n.pending, n.failed
            )
        },
    ));
    lines
}

impl Diagnostics {
    pub(super) fn refreshed(self) -> Self {
        Self {
            tab: self.tab,
            filter: self.filter,
            ..Self::default()
        }
    }

    pub(super) const fn editing(&self) -> bool {
        self.save.is_some()
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.save {
            input.insert_str(text);
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, data: &MayDiagnostics) -> Outcome {
        if let Some(input) = &mut self.save {
            match key.code {
                KeyCode::Esc => self.save = None,
                KeyCode::Enter if !input.is_empty() => {
                    let path = input.take_private();
                    self.save = None;
                    let bytes =
                        serde_json::to_vec_pretty(&data.report).expect("typed report serializes");
                    return Outcome::SaveFile(SaveFile::new(path, Arc::new(bytes)));
                }
                KeyCode::Enter => {}
                _ => input.edit_document(key),
            }
            return Outcome::None;
        }
        let max = self.max_scroll.get();
        match key.code {
            KeyCode::Char(ch @ '1'..='4') => {
                self.tab = match ch {
                    '1' => Tab::Health,
                    '2' => Tab::Requests,
                    '3' => Tab::Network,
                    _ => Tab::Notifications,
                };
                self.filter = 0;
                self.scroll = 0;
            }
            KeyCode::Char('f') => {
                self.filter = (self.filter + 1) % self.tab.filters().len();
                self.scroll = 0;
            }
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = (self.scroll + 1).min(max),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::PageDown => self.scroll = (self.scroll + 10).min(max),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = max,
            KeyCode::Char('s') => self.save = Some(Composer::default()),
            KeyCode::Char('r') => return Outcome::Workspace(MayWorkspaceRequest::Diagnostics),
            KeyCode::Esc => return Outcome::Close,
            _ => {}
        }
        Outcome::None
    }

    fn rows(&self, data: &MayDiagnostics) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        match self.tab {
            Tab::Health => return Some(overview(&data.report)),
            Tab::Requests => {
                for row in data.requests.as_ref()? {
                    if !self.matches(row.ok) {
                        continue;
                    }
                    let status = if row.ok { "OK" } else { "Failed" };
                    let model = row.model.as_deref().unwrap_or("Unknown model");
                    let warm = if row.keep_warm { "  Cache refresh" } else { "" };
                    lines.push(format!(
                        "{}  {status}  {model}  {} ms{warm}",
                        row.timestamp, row.elapsed_ms
                    ));
                    lines.push(format!(
                        "  In {}  Out {}  Total {}  Context {}",
                        count(row.prompt_tokens),
                        count(row.completion_tokens),
                        count(row.total_tokens),
                        count(row.context_window)
                    ));
                    lines.push(format!(
                        "  Cache read {}  Written {}",
                        count(row.cache_read_tokens),
                        count(row.cache_write_tokens)
                    ));
                }
            }
            Tab::Network => {
                for row in data.network.as_ref()? {
                    if !self.matches(row.allowed) {
                        continue;
                    }
                    let status = if row.allowed { "Allowed" } else { "Denied" };
                    let host = row.domain.as_deref().unwrap_or("Hidden host");
                    lines.push(format!(
                        "{}  {status}  {host}:{}  {:?}",
                        row.timestamp, row.port, row.source
                    ));
                }
            }
            Tab::Notifications => {
                for row in data.notifications.as_ref()? {
                    let index = match row.status {
                        MayDeliveryStatus::Failed => 1,
                        MayDeliveryStatus::Pending => 2,
                        MayDeliveryStatus::Delivered => 3,
                    };
                    if self.filter != 0 && self.filter != index {
                        continue;
                    }
                    lines.push(format!(
                        "{}  {:?}  {:?}  Sent {}",
                        row.created_at, row.category, row.status, row.sent_count
                    ));
                    if let Some(at) = &row.delivered_at {
                        lines.push(format!("  Delivered {at}"));
                    }
                }
            }
        }
        if lines.is_empty() {
            lines.push("No matching activity".to_owned());
        }
        Some(lines)
    }

    const fn matches(&self, success: bool) -> bool {
        self.filter == 0 || (self.filter == 2) == success
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        data: &MayDiagnostics,
    ) -> &'static str {
        let [tabs, filter, body] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(area);
        if let Some(input) = &self.save {
            frame.render_widget(
                Paragraph::new("Save summary as (new local JSON file)").cyan(),
                tabs,
            );
            draw_document(frame, body, input);
            return "Enter save  Esc cancel";
        }
        let titles = ["1 Health", "2 Requests", "3 Network", "4 Notifications"];
        let selected = self.tab as usize;
        frame.render_widget(Paragraph::new(titles.join("  ")).cyan(), tabs);
        frame.render_widget(
            Paragraph::new(format!(
                "{}  {}",
                titles[selected],
                self.tab.filters()[self.filter]
            ))
            .bold(),
            filter,
        );
        let lines = self
            .rows(data)
            .unwrap_or_else(|| vec!["Unavailable".to_owned()]);
        let content = Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
            .wrap(Wrap { trim: false });
        let max = content
            .line_count(body.width)
            .saturating_sub(usize::from(body.height));
        self.max_scroll.set(max);
        frame.render_widget(
            content.scroll((u16::try_from(self.scroll.min(max)).unwrap_or(u16::MAX), 0)),
            body,
        );
        "f filter  r refresh  s save summary  Esc back"
    }
}
