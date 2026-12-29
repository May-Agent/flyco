//! Account registry, not the live May mount. No registry document is
//! serialized as a May action or stored in the chat composer.

use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use flyco_core::{McpServerConfig, McpServerId, McpServerView, UpsertMcpServer};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize as _;
use ratatui::widgets::{Block, Paragraph};

use super::input::Composer;
use super::may_connections::{draw_fields, draw_list};
use super::may_profiles::ProfilesOutcome as Outcome;
use crate::Failure;
use crate::client::Api;

const SERVERS: &str = "/v1/mcp-servers";

pub(super) enum RegistryAction {
    List,
    Create(UpsertMcpServer),
    Update(McpServerView, UpsertMcpServer),
    Delete(McpServerView),
}

impl fmt::Debug for RegistryAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RegistryAction(private)")
    }
}

pub enum RegistryReply {
    Rows(Vec<McpServerView>),
    Saved(McpServerView),
    Deleted(McpServerId),
}

impl RegistryAction {
    pub(super) async fn run(self, api: &Api) -> crate::Outcome<RegistryReply> {
        match self {
            Self::List => api.get(SERVERS).await.map(RegistryReply::Rows),
            Self::Create(body) => api.post(SERVERS, &body).await.map(RegistryReply::Saved),
            Self::Update(before, body) => {
                let path = checked_path(api, &before).await?;
                api.patch(&path, &body).await.map(RegistryReply::Saved)
            }
            Self::Delete(before) => {
                let path = checked_path(api, &before).await?;
                api.delete(&path).await?;
                Ok(RegistryReply::Deleted(before.id))
            }
        }
    }
}

async fn checked_path(api: &Api, before: &McpServerView) -> crate::Outcome<String> {
    let path = format!("{SERVERS}/{}", before.id);
    if api.get::<McpServerView>(&path).await? != *before {
        return Err(Failure::usage("Registry changed. Refresh before editing."));
    }
    Ok(path)
}

#[derive(Default)]
pub(super) struct Registry {
    rows: Vec<McpServerView>,
    cursor: usize,
    form: Option<Editor>,
    confirm: Option<McpServerView>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Registry(private)")
    }
}

struct Editor {
    before: Option<McpServerView>,
    name: Composer,
    address: Composer,
    http: bool,
    naming: bool,
    error: Option<&'static str>,
}

impl Editor {
    fn new(before: Option<&McpServerView>, http: bool) -> Self {
        let mut form = Self {
            before: before.cloned(),
            name: Composer::default(),
            address: Composer::default(),
            http,
            naming: true,
            error: None,
        };
        if let Some(row) = before {
            form.name.set_text(&row.name);
            match &row.config {
                McpServerConfig::Stdio { command, args, .. } => {
                    form.http = false;
                    match shlex::try_join(
                        std::iter::once(command.as_str()).chain(args.iter().map(String::as_str)),
                    ) {
                        Ok(line) => form.address.set_text(line),
                        Err(_) => form.error = Some("Cannot display this command"),
                    }
                }
                McpServerConfig::Http { url, .. } => {
                    form.http = true;
                    form.address.set_text(url);
                }
            }
        }
        form
    }

    const fn field(&mut self) -> &mut Composer {
        self.error = None;
        if self.naming {
            &mut self.name
        } else {
            &mut self.address
        }
    }

    fn save(&self) -> Result<RegistryAction, &'static str> {
        let name = self.name.text().trim();
        if name.is_empty() {
            return Err("Enter a server name");
        }
        let previous = self.before.as_ref().map(|row| &row.config);
        let address = self.address.text().trim();
        let config = if self.http {
            let url = url::Url::parse(address).map_err(|_| "Enter an HTTP endpoint")?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err("Enter an HTTP endpoint");
            }
            let headers = match previous {
                Some(McpServerConfig::Http { headers, .. }) => headers.clone(),
                _ => Vec::new(),
            };
            McpServerConfig::Http {
                url: address.to_owned(),
                headers,
            }
        } else {
            let mut words = shlex::split(address)
                .ok_or("Unbalanced quotes")?
                .into_iter();
            let command = words
                .next()
                .filter(|s| !s.is_empty())
                .ok_or("Enter a command")?;
            let env = match previous {
                Some(McpServerConfig::Stdio { env, .. }) => env.clone(),
                _ => Vec::new(),
            };
            McpServerConfig::Stdio {
                command,
                args: words.collect(),
                env,
            }
        };
        let body = UpsertMcpServer {
            name: name.to_owned(),
            config,
            enabled: self.before.as_ref().is_none_or(|row| row.enabled),
        };
        Ok(match self.before.clone() {
            Some(row) => RegistryAction::Update(row, body),
            None => RegistryAction::Create(body),
        })
    }
}

impl Registry {
    pub(super) fn apply(&mut self, reply: RegistryReply) {
        self.form = None;
        self.confirm = None;
        match reply {
            RegistryReply::Rows(rows) => self.rows = rows,
            RegistryReply::Saved(row) => {
                let id = row.id;
                self.rows.retain(|old| old.id != id);
                self.rows.push(row);
                self.rows.sort_by(|a, b| a.name.cmp(&b.name));
                self.cursor = self
                    .rows
                    .iter()
                    .position(|entry| entry.id == id)
                    .expect("saved row");
            }
            RegistryReply::Deleted(id) => self.rows.retain(|row| row.id != id),
        }
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(form) = &mut self.form {
            form.field().insert_str(text);
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        let send = |action| Outcome::Registry(Box::new(action));
        if let Some(form) = &mut self.form {
            match key.code {
                KeyCode::Esc => self.form = None,
                KeyCode::Tab | KeyCode::BackTab => form.naming = !form.naming,
                KeyCode::Enter if key.modifiers.is_empty() => match form.save() {
                    Ok(action) => return send(action),
                    Err(error) => form.error = Some(error),
                },
                KeyCode::Enter => {}
                _ => form.field().edit_document(key),
            }
            return Outcome::None;
        }
        if let Some(row) = self.confirm.take() {
            if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                return send(RegistryAction::Delete(row));
            }
            return Outcome::None;
        }
        if key.modifiers != KeyModifiers::NONE {
            return Outcome::None;
        }
        let selected = self.rows.get(self.cursor);
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(self.rows.len().saturating_sub(1)),
            KeyCode::Char('r') => return send(RegistryAction::List),
            KeyCode::Char('a' | 'u') => {
                self.form = Some(Editor::new(None, key.code == KeyCode::Char('u')));
            }
            KeyCode::Char('e') if selected.is_some() => {
                self.form = Some(Editor::new(selected, false));
            }
            KeyCode::Char('d') => self.confirm = selected.cloned(),
            KeyCode::Char(' ') => {
                if let Some(row) = selected {
                    return send(RegistryAction::Update(
                        row.clone(),
                        UpsertMcpServer {
                            name: row.name.clone(),
                            enabled: !row.enabled,
                            config: row.config.clone(),
                        },
                    ));
                }
            }
            _ => {}
        }
        Outcome::None
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        notice: Option<&str>,
        spinner: Option<&str>,
    ) {
        let block = Block::bordered()
            .title(format!(
                " Account MCP registry (next launch) {} ",
                spinner.unwrap_or_default()
            ))
            .cyan();
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [body, message, foot] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(2),
        ])
        .areas(inner);
        let hint = if let Some(form) = &self.form {
            let label = if form.http { "URL" } else { "Command" };
            draw_fields(frame, body, &form.name, &form.address, label, form.naming);
            "Tab field  Enter save  Esc cancel"
        } else if let Some(row) = &self.confirm {
            frame.render_widget(
                Paragraph::new(format!("Remove {} from the account?", row.name)).yellow(),
                body,
            );
            "y remove  Esc cancel"
        } else {
            draw_list(
                frame,
                body,
                self.cursor,
                self.rows.iter().map(|row| {
                    let transport = match row.config {
                        McpServerConfig::Stdio { .. } => "process",
                        McpServerConfig::Http { .. } => "HTTP",
                    };
                    let state = if row.enabled { "enabled" } else { "disabled" };
                    format!("{}  {transport}  {state}", row.name)
                }),
            );
            "a add process  u add URL  e edit  Space toggle\nd delete  r refresh  Esc live servers"
        };
        if let Some(text) = notice.or_else(|| self.form.as_ref().and_then(|form| form.error)) {
            frame.render_widget(Paragraph::new(text).yellow(), message);
        }
        frame.render_widget(Paragraph::new(hint).dark_gray(), foot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flyco_core::EnvEntry;

    #[test]
    fn rename_preserves_arguments_and_environment_and_refresh_disarms_removal() {
        let entry = McpServerView {
            id: McpServerId::generate(),
            name: "original".to_owned(),
            config: McpServerConfig::Stdio {
                command: "program".to_owned(),
                args: vec!["two words".to_owned(), String::new()],
                env: vec![EnvEntry {
                    key: "KEY".to_owned(),
                    value: "registry-secret-value".to_owned(),
                }],
            },
            enabled: false,
            updated_at_unix: 1,
        };
        let mut registry = Registry::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        registry.apply(RegistryReply::Rows(vec![entry.clone()]));
        registry.key(key(KeyCode::Char('e')));
        registry.paste("-renamed");
        assert!(!format!("{registry:?}").contains("registry-secret-value"));
        let Outcome::Registry(action) = registry.key(key(KeyCode::Enter)) else {
            panic!("save")
        };
        assert!(!format!("{action:?}").contains("registry-secret-value"));
        let RegistryAction::Update(previous, body) = *action else {
            panic!("update")
        };
        assert_eq!(previous.id, entry.id);
        assert_eq!(body.name, "original-renamed");
        assert!(!body.enabled);
        assert_eq!(body.config, entry.config);
        registry.apply(RegistryReply::Saved(entry));
        registry.key(key(KeyCode::Char('d')));
        registry.apply(RegistryReply::Rows(vec![]));
        assert!(matches!(
            registry.key(key(KeyCode::Char('y'))),
            Outcome::None
        ));
    }
}
