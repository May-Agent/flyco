//! A session directory stays mounted while a file is open. Only the next
//! explicitly requested range of the same revision may extend the preview.

use std::sync::Arc;

use base64::Engine as _;
use crossterm::event::{KeyCode, KeyEvent};
use flyco_core::may::library::{LibraryEntry, LibraryPage, LibraryRead, LibraryRoot};
use flyco_core::may::{MayWorkspaceRequest as Request, MayWorkspaceView as View};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::widgets::Paragraph;
use tokio::io::AsyncWriteExt as _;

use super::input::Composer;
use super::may_connections::draw_list;
use super::may_profiles::ProfilesOutcome as Outcome;
use super::may_workspace::draw_document;

pub(super) const fn first_page() -> Request {
    Request::Library {
        directory: LibraryPage::first(LibraryRoot::Files),
    }
}

pub(super) struct SaveFile {
    path: String,
    data: Arc<Vec<u8>>,
}

impl std::fmt::Debug for SaveFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SaveFile(private)")
    }
}

impl SaveFile {
    pub(super) const fn new(path: String, data: Arc<Vec<u8>>) -> Self {
        Self { path, data }
    }

    pub(super) async fn write(self) -> std::io::Result<()> {
        let mut options = tokio::fs::OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.write(true).create_new(true).open(self.path).await?;
        file.write_all(&self.data).await?;
        file.flush().await
    }
}

struct Preview {
    next: LibraryRead,
    data: Arc<Vec<u8>>,
    lines: Vec<String>,
    decoded: usize,
    binary: bool,
    row: usize,
    column: usize,
    save: Option<Composer>,
}

impl Preview {
    fn append(&mut self, chunk: Vec<u8>) {
        let data = Arc::make_mut(&mut self.data);
        data.extend(chunk);
        self.next.offset = data.len() as u64;
        if self.binary {
            return;
        }
        if data.is_empty() {
            self.lines.push("Empty file".to_owned());
            return;
        }
        // A trailing UTF-8 prefix is part of the next read, not a binary marker.
        let pending = &data[self.decoded..];
        let valid = match std::str::from_utf8(pending) {
            Ok(text) => Some(text),
            Err(error) if self.next.offset < self.next.size && error.error_len().is_none() => {
                std::str::from_utf8(&pending[..error.valid_up_to()]).ok()
            }
            Err(_) => None,
        };
        let Some(text) = valid.filter(|text| !text.contains('\0')) else {
            self.binary = true;
            self.lines = vec!["Binary file".to_owned()];
            return;
        };
        self.decoded += text.len();
        let mut line = self.lines.pop().unwrap_or_default();
        for ch in text.chars() {
            match ch {
                '\n' => self.lines.push(std::mem::take(&mut line)),
                '\r' => {}
                ch if ch.is_control() => line.push(' '),
                ch => line.push(ch),
            }
        }
        self.lines.push(line);
    }

    const fn complete(&self) -> bool {
        self.next.offset == self.next.size
    }

    fn key(&mut self, key: KeyEvent) -> Outcome {
        if let Some(input) = &mut self.save {
            match key.code {
                KeyCode::Esc => self.save = None,
                KeyCode::Enter => {
                    if !input.is_empty() {
                        let path = input.take_private();
                        self.save = None;
                        return Outcome::SaveFile(SaveFile::new(path, Arc::clone(&self.data)));
                    }
                }
                _ => input.edit_document(key),
            }
            return Outcome::None;
        }
        let last = self.lines.len().saturating_sub(1);
        match key.code {
            KeyCode::Down => self.row = (self.row + 1).min(last),
            KeyCode::Up => self.row = self.row.saturating_sub(1),
            KeyCode::PageDown => self.row = (self.row + 10).min(last),
            KeyCode::PageUp => self.row = self.row.saturating_sub(10),
            KeyCode::Home => {
                self.row = 0;
                self.column = 0;
            }
            KeyCode::End => self.row = last,
            KeyCode::Right => self.column = self.column.saturating_add(8),
            KeyCode::Left => self.column = self.column.saturating_sub(8),
            KeyCode::Char('n') if !self.complete() => {
                return Outcome::Workspace(Request::ReadFile {
                    target: self.next.clone(),
                });
            }
            KeyCode::Char('s') if self.complete() => self.save = Some(Composer::default()),
            _ => {}
        }
        Outcome::None
    }

    fn draw(&self, frame: &mut Frame, area: Rect) -> &'static str {
        let [title, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
        frame.render_widget(
            Paragraph::new(format!(
                "{}/{} B  {}",
                self.next.offset, self.next.size, self.next.name
            ))
            .cyan(),
            title,
        );
        if let Some(input) = &self.save {
            let [label, field] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(body);
            frame.render_widget(Paragraph::new("Save as (new local file)"), label);
            draw_document(frame, field, input);
            return "Enter save  Esc cancel";
        }
        let visible = self
            .lines
            .iter()
            .skip(self.row)
            .take(usize::from(body.height))
            .map(|line| {
                let start = if line.is_ascii() {
                    self.column.min(line.len())
                } else {
                    let mut width = 0;
                    line.char_indices()
                        .find_map(|(index, ch)| {
                            let visible = width >= self.column;
                            width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or_default();
                            visible.then_some(index)
                        })
                        .unwrap_or(line.len())
                };
                ratatui::text::Line::from(&line[start..])
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(visible), body);
        if self.complete() {
            "s save as  Arrows scroll  Esc back"
        } else {
            "n load more  Arrows scroll  Esc back"
        }
    }
}

#[derive(Default)]
pub(super) struct Library {
    cursor: usize,
    preview: Option<Preview>,
}

impl Library {
    pub(super) const fn previewing(&self) -> bool {
        self.preview.is_some()
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(input) = self.preview.as_mut().and_then(|p| p.save.as_mut()) {
            input.insert_str(text);
        }
    }

    pub(super) fn receive(
        &mut self,
        view: &View,
        target: &LibraryRead,
        bytes: &str,
    ) -> Result<(), &'static str> {
        let invalid = "File changed or incomplete. Refresh and reopen it.";
        let View::Library {
            directory, entries, ..
        } = view
        else {
            return Err(invalid);
        };
        let Some(LibraryEntry::File {
            name,
            size,
            revision,
        }) = entries.get(self.cursor)
        else {
            return Err(invalid);
        };
        if directory != &target.directory
            || name != &target.name
            || *size != target.size
            || revision != &target.revision
            || self.preview.as_ref().map_or(0, |p| p.next.offset) != target.offset
        {
            return Err(invalid);
        }
        let chunk = base64::engine::general_purpose::STANDARD
            .decode(bytes)
            .map_err(|_| invalid)?;
        let end = target
            .offset
            .checked_add(chunk.len() as u64)
            .ok_or(invalid)?;
        if end > *size || (chunk.is_empty() && *size != 0) {
            return Err(invalid);
        }
        let preview = self.preview.get_or_insert_with(|| Preview {
            next: target.clone(),
            data: Arc::default(),
            lines: Vec::new(),
            decoded: 0,
            binary: false,
            row: 0,
            column: 0,
            save: None,
        });
        preview.append(chunk);
        Ok(())
    }

    pub(super) fn key(&mut self, view: &View, key: KeyEvent) -> Outcome {
        if let Some(preview) = &mut self.preview {
            if key.code == KeyCode::Esc && preview.save.is_none() {
                self.preview = None;
                return Outcome::None;
            }
            return preview.key(key);
        }
        let View::Library {
            directory,
            entries,
            more,
        } = view
        else {
            return Outcome::Close;
        };
        let mut next = directory.clone();
        match key.code {
            KeyCode::Char('1') => next = LibraryPage::first(LibraryRoot::Files),
            KeyCode::Char('2') => next = LibraryPage::first(LibraryRoot::Outputs),
            KeyCode::Char('3') => next = LibraryPage::first(LibraryRoot::Artifacts),
            KeyCode::Char(']') if *more => next.page = next.page.saturating_add(1),
            KeyCode::Char('[') => next.page = next.page.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(entries.len().saturating_sub(1)),
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Esc | KeyCode::Backspace => {
                if directory.path.is_empty() {
                    return Outcome::Close;
                }
                next.path.truncate(directory.path.rfind('/').unwrap_or(0));
                next.page = 0;
            }
            KeyCode::Enter => match entries.get(self.cursor) {
                Some(LibraryEntry::Directory { name }) => {
                    if !next.path.is_empty() {
                        next.path.push('/');
                    }
                    next.path.push_str(name);
                    next.page = 0;
                }
                Some(LibraryEntry::File {
                    name,
                    size,
                    revision,
                }) => {
                    return Outcome::Workspace(Request::ReadFile {
                        target: LibraryRead {
                            directory: next,
                            name: name.clone(),
                            size: *size,
                            revision: revision.clone(),
                            offset: 0,
                        },
                    });
                }
                None => {}
            },
            _ => {}
        }
        if next == *directory {
            Outcome::None
        } else {
            Outcome::Workspace(Request::Library { directory: next })
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, view: &View) -> &'static str {
        if let Some(preview) = &self.preview {
            return preview.draw(frame, area);
        }
        let View::Library {
            directory,
            entries,
            more,
        } = view
        else {
            return "Esc back";
        };
        let [tabs, path, body] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new("1 Files  2 Outputs  3 Artifacts").cyan(),
            tabs,
        );
        let title = format!(
            "{:?}/{}   Page {}",
            directory.root,
            directory.path,
            directory.page.saturating_add(1)
        );
        frame.render_widget(Paragraph::new(title), path);
        if entries.is_empty() {
            frame.render_widget(Paragraph::new("No items"), body);
        } else {
            draw_list(
                frame,
                body,
                self.cursor,
                entries.iter().map(|entry| match entry {
                    LibraryEntry::Directory { name } => format!("{name}/"),
                    LibraryEntry::File { name, size, .. } => format!("{name}  {size} B"),
                }),
            );
        }
        if *more || directory.page > 0 {
            "Enter open  [ ] pages  Ctrl+R refresh  Esc back"
        } else {
            "Enter open  Ctrl+R refresh  Esc back"
        }
    }
}
