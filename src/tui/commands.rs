//! Slash command registry for the `flyco` interactive TUI.
//!
//! One authoritative table drives the live `/` completion popover, argument
//! parsing, command dispatch, and the `/help` overlay.

/// One slash command supported by the interactive `flyco` TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCommand {
    /// Browse and attach to an active cloud session (`provisioning`, `active`).
    Sessions,
    /// Browse and resume an inactive cloud session (`paused`, `interrupted`, `archived`, `failed`).
    Resume,
    /// Switch the model (and effort) for the active harness or live session.
    Model,
    /// Switch the active harness (`claude`, `codex`, `devin`, `antigravity`).
    Provider,
    /// Link a harness or model account (`claude`, `devin`, `antigravity`, `chatgpt`, `grok`).
    Link,
    /// Discover and natively resume a local Codex conversation on cloud Codex.
    ResumeCodex,
    /// Discover and natively resume a local Claude Code conversation on cloud Claude.
    ResumeClaude,
    /// Discover and natively resume a local Antigravity conversation on cloud Antigravity.
    ResumeAgy,
    /// Discover and natively resume a local Devin conversation on cloud Devin.
    ResumeDevin,
    /// Discover and natively resume a local May conversation on cloud May.
    ResumeMay,
    /// Import a local Codex transcript into a fresh cloud May session.
    MayResumeCodex,
    /// Import a local Claude Code transcript into a fresh cloud May session.
    MayResumeClaude,
    /// Pick target repository and branch for the next session.
    Repo,
    /// Pick cloud machine, region, and spot mode for the next session.
    Machine,
    /// Set budget limit in USD (updates live session or next session).
    Budget,
    /// Detach into a fresh lobby draft without stopping the cloud session.
    New,
    /// Interrupt the currently running turn.
    Interrupt,
    /// Compact conversation history on the active session.
    Compact,
    /// Query context window usage on the active session.
    Context,
    /// Ask the May session a side question (`/btw <question>`).
    Btw,
    /// May remaining-work report, grouped by what blocks it.
    Progress,
    /// May catch-up card — where the work stands.
    Recap,
    /// May provider usage report — times, tokens, cost.
    Usage,
    /// Reasoning effort of the May session's model.
    Effort,
    /// May plan-mode state (`disabled`, `draft`, `approved`).
    Plan,
    /// May orchestrator execution mode (`/orchestrator [off]`).
    Orchestrator,
    /// May fusion pairing (`/fusion [model|off]`).
    Fusion,
    /// May Truman simulator (`/truman <prompt>|model|effort|off`).
    Truman,
    /// Turn May's memory off for the session (`/memory off`).
    Memory,
    /// May unattended approvals (`/yolo [off]`).
    Yolo,
    /// The May session's current modes.
    Modes,
    /// May background jobs, runs and pipelines (`/jobs`).
    Jobs,
    /// The May session's task list (`/tasks`).
    Tasks,
    /// The May session's repositories (`/repos`).
    Repositories,
    /// The swarm board the May session is a member of (`/swarm`).
    Swarm,
    /// The May session's outstanding questions (`/questions`).
    Questions,
    /// The May session's profiles and organization (`/profile`).
    Profiles,
    /// Browse the active May session's library.
    Files,
    /// Inspect May health and session activity or save a private bug report.
    Bug,
    /// May's project trust and launch directory access.
    Permission,
    /// Manage May keychain entries without sending a chat turn.
    Secret,
    /// Import Claude Code's global rules and skills into May (`/import-claude`).
    ImportClaude,
    /// Import Codex's global rules and skills into May (`/import-codex`).
    ImportCodex,
    /// The daemon-wide sleep state (`/sleep`, `/sleep off`).
    Sleep,
    /// Scheduled tasks this session created (`/schedules`).
    Schedules,
    /// Resident bots of this session's profile (`/bot`).
    Bots,
    /// Private SSH servers and the profile's attachments (`/ssh`).
    Ssh,
    /// The owner's other May sessions — private messages and
    /// questions (`/peers`).
    Peers,
    /// Edit the session's May home preferences.
    Config,
    /// Sign in to a gateway model provider.
    Login,
    /// May's mounted MCP servers.
    Mcp,
    /// Installed ACP agents and private connection trials.
    Connect,
    /// The May session's queued messages and turn sends (`/queue [text]`).
    Queue,
    /// Queue a message that interrupts the running turn (`/steer <text>`).
    Steer,
    /// The May session's stored conversation (`/history`).
    History,
    /// Rewind the May session at a prompt — opens `/history` (`/rewind`).
    Rewind,
    /// Linked compute accounts and the session's machine (`/cloud`).
    Cloud,
    /// The session's remote desktop — live picture and typed input
    /// (`/screen`).
    Screen,
    /// The May session's private browser — the relayed page and the
    /// terminal's hands on it (`/browser`).
    Browser,
    /// Print detailed session, machine, budget, and swarm status.
    Status,
    /// Detach from the current session back to the lobby.
    Detach,
    /// Toggle the help overlay.
    Help,
    /// Exit the `flyco` CLI (cloud sessions keep running).
    Quit,
}

/// Display metadata for one [`SlashCommand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// The command variant.
    pub command: SlashCommand,
    /// Canonical slash name including leading `/`.
    pub name: &'static str,
    /// Optional argument signature hint.
    pub args: &'static str,
    /// Concise action label.
    pub summary: &'static str,
}

impl SlashCommand {
    /// Ordered table of all TUI slash commands.
    pub const ALL: [Self; 63] = [
        Self::Sessions,
        Self::Resume,
        Self::Model,
        Self::Provider,
        Self::Link,
        Self::ResumeCodex,
        Self::ResumeClaude,
        Self::ResumeAgy,
        Self::ResumeDevin,
        Self::ResumeMay,
        Self::MayResumeCodex,
        Self::MayResumeClaude,
        Self::Repo,
        Self::Machine,
        Self::Budget,
        Self::New,
        Self::Interrupt,
        Self::Compact,
        Self::Context,
        Self::Btw,
        Self::Progress,
        Self::Recap,
        Self::Usage,
        Self::Effort,
        Self::Plan,
        Self::Orchestrator,
        Self::Fusion,
        Self::Truman,
        Self::Memory,
        Self::Yolo,
        Self::Modes,
        Self::Jobs,
        Self::Tasks,
        Self::Repositories,
        Self::Swarm,
        Self::Questions,
        Self::Profiles,
        Self::Files,
        Self::Bug,
        Self::Permission,
        Self::Secret,
        Self::ImportClaude,
        Self::ImportCodex,
        Self::Sleep,
        Self::Schedules,
        Self::Bots,
        Self::Ssh,
        Self::Peers,
        Self::Config,
        Self::Login,
        Self::Mcp,
        Self::Connect,
        Self::Queue,
        Self::Steer,
        Self::History,
        Self::Rewind,
        Self::Status,
        Self::Detach,
        Self::Cloud,
        Self::Screen,
        Self::Browser,
        Self::Help,
        Self::Quit,
    ];

    /// Specification row for this command.
    #[must_use]
    pub const fn spec(self) -> CommandSpec {
        let (name, args, summary) = match self {
            Self::Sessions => ("/sessions", "", "Active cloud sessions"),
            Self::Resume => ("/resume", "", "Inactive cloud sessions"),
            Self::Model => ("/model", "[query]", "Switch model"),
            Self::Provider => ("/provider", "[harness]", "Switch harness"),
            Self::Link => ("/link", "[account]", "Link an account"),
            Self::ResumeCodex => ("/resume-codex", "[query]", "Resume local Codex session"),
            Self::ResumeClaude => ("/resume-claude", "[query]", "Resume local Claude session"),
            Self::ResumeAgy => ("/resume-agy", "[query]", "Resume local Antigravity session"),
            Self::ResumeDevin => ("/resume-devin", "[query]", "Resume local Devin session"),
            Self::ResumeMay => ("/resume-may", "[query]", "Resume local May session"),
            Self::MayResumeCodex => (
                "/may-resume-codex",
                "[query]",
                "Import Codex transcript into May",
            ),
            Self::MayResumeClaude => (
                "/may-resume-claude",
                "[query]",
                "Import Claude Code transcript into May",
            ),
            Self::Repo => ("/repo", "[owner/repo]", "Select repository"),
            Self::Machine => ("/machine", "", "Select cloud machine"),
            Self::Budget => ("/budget", "<usd>", "Set budget limit"),
            Self::New => ("/new", "", "New session lobby"),
            Self::Interrupt => ("/interrupt", "", "Interrupt current turn"),
            Self::Compact => ("/compact", "[focus]", "Compact conversation"),
            Self::Context => ("/context", "[dump]", "Context window usage"),
            Self::Btw => ("/btw", "[question]", "Ask a side question"),
            Self::Progress => ("/progress", "", "Work remaining"),
            Self::Recap => ("/recap", "", "Catch-up card"),
            Self::Usage => ("/usage", "", "Provider usage report"),
            Self::Effort => ("/effort", "[level]", "Reasoning effort"),
            Self::Plan => ("/plan", "[state]", "Plan-mode state"),
            Self::Orchestrator => ("/orchestrator", "[off]", "Orchestrator mode"),
            Self::Fusion => ("/fusion", "[model|off]", "Fusion pairing"),
            Self::Truman => ("/truman", "<prompt>|model|effort|off", "Truman simulator"),
            Self::Memory => ("/memory", "off", "Turn memory off"),
            Self::Yolo => ("/yolo", "[off]", "Unattended approvals"),
            Self::Modes => ("/modes", "", "Current modes"),
            Self::Jobs => ("/jobs", "", "Background jobs & pipelines"),
            Self::Tasks => ("/tasks", "", "Task list"),
            Self::Repositories => ("/repos", "", "Issues, PRs & clones"),
            Self::Swarm => ("/swarm", "", "Swarm board"),
            Self::Questions => ("/questions", "", "Answer May's questions"),
            Self::Profiles => ("/profile", "", "Profiles, folders, memory & skills"),
            Self::Files => ("/files", "", "Session files, outputs & artifacts"),
            Self::Bug => ("/bug", "", "Diagnostics, logs, notifications & report"),
            Self::Permission => ("/permission", "", "Project access & repository trust"),
            Self::Secret => ("/secret", "[KEY VALUE]", "May secrets"),
            Self::ImportClaude => ("/import-claude", "", "Import Claude Code rules & skills"),
            Self::ImportCodex => ("/import-codex", "", "Import Codex rules & skills"),
            Self::Sleep => ("/sleep", "[off]", "Daemon sleep state"),
            Self::Schedules => ("/schedules", "", "Scheduled tasks"),
            Self::Bots => ("/bot", "", "Resident bots"),
            Self::Ssh => ("/ssh", "", "SSH servers & profile attachments"),
            Self::Peers => ("/peers", "", "Reach another May session privately"),
            Self::Config => ("/config", "", "May settings & network access"),
            Self::Login => ("/login", "[provider]", "Sign in to a model provider"),
            Self::Mcp => ("/mcp", "", "Mounted MCP servers & reconnect"),
            Self::Connect => ("/connect", "[command args...]", "Connect ACP agents"),
            Self::Queue => ("/queue", "[text]", "Queued messages & sends"),
            Self::Steer => ("/steer", "<text>", "Interrupt the turn with a message"),
            Self::History => ("/history", "", "The stored conversation"),
            Self::Rewind => ("/rewind", "", "Rewind at a prompt"),
            Self::Status => ("/status", "", "Session & swarm status"),
            Self::Cloud => ("/cloud", "", "Compute account and machine controls"),
            Self::Screen => ("/screen", "", "Remote screen & control transfer"),
            Self::Browser => ("/browser", "", "Private browser relay & control transfer"),
            Self::Detach => ("/detach", "", "Detach to lobby"),
            Self::Help => ("/help", "", "Commands & keybindings"),
            Self::Quit => ("/quit", "", "Exit flyco"),
        };
        CommandSpec {
            command: self,
            name,
            args,
            summary,
        }
    }

    /// Canonical command name including leading `/`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        self.spec().name
    }

    /// Exact lookup by slash command name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cmd| cmd.name() == name)
    }

    /// `true` for the verbs that exist only while a May session drives —
    /// the palette and help omit them under any other harness.
    #[must_use]
    pub const fn may_only(self) -> bool {
        matches!(
            self,
            Self::Btw
                | Self::Progress
                | Self::Recap
                | Self::Usage
                | Self::Effort
                | Self::Plan
                | Self::Orchestrator
                | Self::Fusion
                | Self::Truman
                | Self::Memory
                | Self::Yolo
                | Self::Modes
                | Self::Jobs
                | Self::Tasks
                | Self::Repositories
                | Self::Swarm
                | Self::Queue
                | Self::Steer
                | Self::History
                | Self::Rewind
                | Self::Questions
                | Self::Profiles
                | Self::Files
                | Self::Bug
                | Self::Permission
                | Self::Secret
                | Self::ImportClaude
                | Self::ImportCodex
                | Self::Sleep
                | Self::Schedules
                | Self::Bots
                | Self::Ssh
                | Self::Peers
                | Self::Config
                | Self::Login
                | Self::Mcp
                | Self::Connect
                | Self::Browser
        )
    }

    /// The spec as the harness at hand sees it: May-only verbs and
    /// May-only argument hints appear only under a May session.
    #[must_use]
    pub fn spec_for(self, may: bool) -> Option<CommandSpec> {
        (!self.may_only() || may).then(|| {
            let mut spec = self.spec();
            if !may {
                match self {
                    Self::Context | Self::Compact => spec.args = "",
                    _ => {}
                }
            }
            spec
        })
    }

    /// Commands matching `query` (with or without leading `/`), prefix hits
    /// ranked ahead of substring hits.
    #[must_use]
    pub fn filter(query: &str) -> Vec<CommandSpec> {
        let needle = query.trim().trim_start_matches('/').to_ascii_lowercase();
        let mut prefix_hits = Vec::new();
        let mut other_hits = Vec::new();
        for cmd in Self::ALL {
            let spec = cmd.spec();
            let bare = spec.name.trim_start_matches('/');
            if needle.is_empty() || bare.starts_with(&needle) {
                prefix_hits.push(spec);
            } else if bare.contains(&needle) || spec.summary.to_ascii_lowercase().contains(&needle)
            {
                other_hits.push(spec);
            }
        }
        prefix_hits.extend(other_hits);
        prefix_hits
    }

    /// [`Self::filter`] shaped for the harness at hand — the palette's
    /// view of the registry.
    #[must_use]
    pub fn filter_for(query: &str, may: bool) -> Vec<CommandSpec> {
        Self::filter(query)
            .into_iter()
            .filter_map(|spec| spec.command.spec_for(may))
            .collect()
    }
}

/// Parses a submitted composer line as a slash command plus trimmed arguments.
#[must_use]
pub fn parse_slash(line: &str) -> Option<(SlashCommand, &str)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (head, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((head, rest)) => (head, rest.trim()),
        None => (trimmed, ""),
    };
    let cmd = SlashCommand::from_name(&head.to_ascii_lowercase())?;
    Some((cmd, rest))
}

/// A queue or steer draft can itself contain a pasted keychain command.
pub(super) fn contains_secret_command(line: &str) -> bool {
    let mut rest = line;
    while let Some((command, args)) = parse_slash(rest) {
        match command {
            SlashCommand::Secret => return true,
            SlashCommand::Queue | SlashCommand::Steer => rest = args,
            _ => break,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_commands_have_unique_slash_names() {
        for (idx, cmd) in SlashCommand::ALL.into_iter().enumerate() {
            assert!(cmd.name().starts_with('/'));
            assert_eq!(SlashCommand::from_name(cmd.name()), Some(cmd));
            assert_eq!(SlashCommand::ALL[idx], cmd);
        }
    }

    #[test]
    fn filter_ranks_prefix_matches_first() {
        let matches = SlashCommand::filter("/resume");
        assert_eq!(matches[0].command, SlashCommand::Resume);
        assert!(
            matches
                .iter()
                .any(|m| m.command == SlashCommand::ResumeCodex)
        );
        assert!(
            matches
                .iter()
                .any(|m| m.command == SlashCommand::ResumeClaude)
        );
        assert!(matches.iter().any(|m| m.command == SlashCommand::ResumeAgy));
        assert!(
            matches
                .iter()
                .any(|m| m.command == SlashCommand::ResumeDevin)
        );
        // `/resume-may` is a lobby verb — never gated behind a May session.
        assert_eq!(
            SlashCommand::filter("/resume-may")[0].command,
            SlashCommand::ResumeMay
        );
        assert!(!SlashCommand::ResumeMay.may_only());
        assert!(
            SlashCommand::filter_for("/resume-may", false)
                .iter()
                .any(|spec| spec.command == SlashCommand::ResumeMay)
        );
        // The foreign import verbs are lobby verbs too.
        assert_eq!(
            SlashCommand::filter("/may-resume-codex")[0].command,
            SlashCommand::MayResumeCodex
        );
        assert_eq!(
            SlashCommand::filter("/may-resume-claude")[0].command,
            SlashCommand::MayResumeClaude
        );
        assert!(!SlashCommand::MayResumeCodex.may_only());
        assert!(!SlashCommand::MayResumeClaude.may_only());
    }

    #[test]
    fn parse_slash_extracts_command_and_arguments() {
        assert_eq!(
            parse_slash("/model sonnet-4.6"),
            Some((SlashCommand::Model, "sonnet-4.6"))
        );
        assert_eq!(
            parse_slash("/resume-codex 01a1a85c"),
            Some((SlashCommand::ResumeCodex, "01a1a85c"))
        );
        assert_eq!(parse_slash("plain prompt"), None);
    }

    #[test]
    fn the_may_verbs_parse_with_their_arguments() {
        assert_eq!(
            parse_slash("/btw how big is the diff"),
            Some((SlashCommand::Btw, "how big is the diff"))
        );
        assert_eq!(parse_slash("/btw"), Some((SlashCommand::Btw, "")));
        assert_eq!(parse_slash("/progress"), Some((SlashCommand::Progress, "")));
        assert_eq!(parse_slash("/recap"), Some((SlashCommand::Recap, "")));
        assert_eq!(parse_slash("/usage"), Some((SlashCommand::Usage, "")));
        assert_eq!(
            parse_slash("/context dump"),
            Some((SlashCommand::Context, "dump"))
        );
        assert_eq!(
            parse_slash("/compact keep the relay"),
            Some((SlashCommand::Compact, "keep the relay"))
        );
        // The palette names them too.
        for name in ["/btw", "/progress", "/recap", "/usage"] {
            let matches = SlashCommand::filter(name);
            assert_eq!(matches[0].command.name(), name, "{name} filters to itself");
        }
    }

    #[test]
    fn the_work_verbs_parse_and_gate_may_only() {
        for (name, command) in [
            ("/jobs", SlashCommand::Jobs),
            ("/tasks", SlashCommand::Tasks),
            ("/repos", SlashCommand::Repositories),
            ("/swarm", SlashCommand::Swarm),
            ("/questions", SlashCommand::Questions),
            ("/profile", SlashCommand::Profiles),
            ("/files", SlashCommand::Files),
            ("/bug", SlashCommand::Bug),
            ("/permission", SlashCommand::Permission),
            ("/secret", SlashCommand::Secret),
            ("/import-claude", SlashCommand::ImportClaude),
            ("/import-codex", SlashCommand::ImportCodex),
            ("/sleep", SlashCommand::Sleep),
            ("/schedules", SlashCommand::Schedules),
            ("/bot", SlashCommand::Bots),
            ("/config", SlashCommand::Config),
            ("/login", SlashCommand::Login),
            ("/mcp", SlashCommand::Mcp),
            ("/connect", SlashCommand::Connect),
            ("/queue", SlashCommand::Queue),
            ("/steer", SlashCommand::Steer),
            ("/history", SlashCommand::History),
            ("/rewind", SlashCommand::Rewind),
        ] {
            assert_eq!(parse_slash(name), Some((command, "")), "{name} parses");
            assert!(command.may_only(), "{name} is May-only");
            // On a non-May palette they are not offered at all.
            assert!(
                SlashCommand::filter_for(name, false)
                    .iter()
                    .all(|spec| spec.command != command),
                "{name} is filtered out for other harnesses"
            );
            // On a May palette the verb filters to itself.
            let may = SlashCommand::ALL
                .iter()
                .filter(|command| command.may_only())
                .any(|known| *known == command);
            assert!(may, "{name} is in the May set");
        }
    }
}
