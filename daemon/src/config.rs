//! `flycod`'s on-disk configuration.
//!
//! One TOML file, deserialized with `deny_unknown_fields` throughout: a
//! typo in a session VM's config is a provisioning bug, and the daemon says
//! so at startup rather than running with a silently ignored setting.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use flyco_core::{
    BranchName, DAEMON_TOKEN_PREFIX, DriverKind, GatewayHarness, MachineOrigin, McpServerMount,
    ModelProvider, PermissionMode, RepoSlug, SessionId, SessionMachine,
};
use serde::Deserialize;
use url::Url;

/// The configuration file could not be used.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("could not read the flycod config at {path}")]
    Read {
        /// The path that was tried.
        path: PathBuf,
        /// The underlying cause.
        #[source]
        source: std::io::Error,
    },
    /// The file is not valid TOML, or names something flycod does not know.
    ///
    /// The source is a position-only `io::Error`: toml's own rendering
    /// quotes the offending line, and a config file's lines carry
    /// credentials — the parse failure never echoes them.
    #[error("the flycod config at {path} is invalid")]
    Parse {
        /// The path that was parsed.
        path: PathBuf,
        /// The underlying cause.
        #[source]
        source: std::io::Error,
    },
    /// `[control_plane].daemon_token` is not a daemon token.
    #[error(
        "`control_plane.daemon_token` must be a `{DAEMON_TOKEN_PREFIX}` token from \
         `POST /v1/sessions/{{id}}/daemon-token`, not a session token or an API key"
    )]
    NotADaemonToken,
    /// `[[repos]]` and `[github]` disagree, or a `dir` cannot name a checkout.
    #[error("{0}")]
    WrongRepos(String),
    /// The tables in the file do not match `harness`.
    #[error("{0}")]
    WrongHarness(&'static str),
}

/// An isolated Claude Code configuration tree.
///
/// Present on exactly the auth modes that inject credentials: a session VM
/// gets its own config directory and a stable project key, so nothing about
/// one session's Claude state can be seen or trampled by another.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Isolation {
    /// `CLAUDE_CONFIG_DIR` for the supervised CLI.
    pub config_dir: PathBuf,
    /// `CLAUDE_CODE_PROJECT_DIR_NAME` — the stable project key the Agent
    /// SDK files sessions and transcripts under.
    pub project_dir_name: String,
}

/// How the supervised `claude` CLI authenticates.
///
/// Credentials and isolation are one decision, not two: injecting a token
/// into the host's own `~/.claude` would rewrite a real person's login, and
/// an isolated config tree with no credentials has no way to authenticate.
/// Making [`Isolation`] a field of the credential-bearing variants means
/// neither mistake is expressible.
#[derive(Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClaudeAuth {
    /// Use the host user's existing Claude login.
    ///
    /// No `CLAUDE_CONFIG_DIR`, no credential injection — the CLI reads the
    /// default `~/.claude`. This is how flyco is driven on a developer's
    /// own machine; a provisioned session VM never uses it.
    Inherit,
    /// A Claude subscription OAuth token in an isolated config tree.
    OauthToken {
        /// The access token `flycod` writes as `.credentials.json` —
        /// a credentials-store entry, not `CLAUDE_CODE_OAUTH_TOKEN`,
        /// because env injection resolves as env-quad auth and is
        /// ineligible for plan rate limits.
        token: String,
        /// The config tree it applies to.
        isolation: Isolation,
    },
    /// An Anthropic API key in an isolated config tree.
    ApiKey {
        /// Value for `ANTHROPIC_API_KEY`.
        key: String,
        /// The config tree it applies to.
        isolation: Isolation,
    },
    /// The session's model gateway — a loopback endpoint and the local key
    /// it challenges for, never a vendor credential.
    ///
    /// Runtime-only: the gateway launcher swaps the provisioned
    /// [`Inherit`](Self::Inherit) for this once the listener exists, so the
    /// auth value a config file may name stays the original three.
    #[serde(skip)]
    Gateway {
        /// `ANTHROPIC_BASE_URL` — the gateway's `http://127.0.0.1` origin.
        origin: String,
        /// `ANTHROPIC_API_KEY` — the gateway's local bearer.
        key: String,
        /// The config tree it applies to.
        isolation: Isolation,
    },
}

impl core::fmt::Debug for ClaudeAuth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Every credential field stays out of the trace a `?config` would
        // print — a Debug that named the secret would put it in the log
        // line the launch writes.
        match self {
            Self::Inherit => f.write_str("ClaudeAuth::Inherit"),
            Self::OauthToken { isolation, .. } => f
                .debug_struct("ClaudeAuth::OauthToken")
                .field("isolation", isolation)
                .finish_non_exhaustive(),
            Self::ApiKey { isolation, .. } => f
                .debug_struct("ClaudeAuth::ApiKey")
                .field("isolation", isolation)
                .finish_non_exhaustive(),
            Self::Gateway {
                origin, isolation, ..
            } => f
                .debug_struct("ClaudeAuth::Gateway")
                .field("origin", origin)
                .field("isolation", isolation)
                .finish_non_exhaustive(),
        }
    }
}

impl ClaudeAuth {
    /// The isolated config tree, when this mode has one.
    #[must_use]
    pub const fn isolation(&self) -> Option<&Isolation> {
        match self {
            Self::Inherit => None,
            Self::OauthToken { isolation, .. }
            | Self::ApiKey { isolation, .. }
            | Self::Gateway { isolation, .. } => Some(isolation),
        }
    }

    /// The environment the credential resolves through — shared by the
    /// in-process host's spawn config and the TUI bridge so a supervised
    /// launch and a `flyco claude` attach authenticate identically.
    ///
    /// `model` names the gateway's model for its alias variables; it is
    /// set centrally on every request, so the aliases exist only to keep
    /// the CLI's own model resolution from drifting off it.
    #[must_use]
    pub fn env(&self, model: Option<&str>) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        match self {
            Self::Inherit => {}
            Self::OauthToken { isolation, .. } | Self::ApiKey { isolation, .. } => {
                env.insert(
                    "CLAUDE_CONFIG_DIR".to_owned(),
                    isolation.config_dir.to_string_lossy().into_owned(),
                );
                env.insert(
                    "CLAUDE_CODE_PROJECT_DIR_NAME".to_owned(),
                    isolation.project_dir_name.clone(),
                );
                if let Self::ApiKey { key, .. } = self {
                    env.insert("ANTHROPIC_API_KEY".to_owned(), key.clone());
                }
            }
            Self::Gateway {
                origin,
                key,
                isolation,
            } => {
                env.insert("ANTHROPIC_BASE_URL".to_owned(), origin.clone());
                env.insert("ANTHROPIC_API_KEY".to_owned(), key.clone());
                if let Some(model) = model {
                    for name in [
                        "ANTHROPIC_MODEL",
                        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                        "ANTHROPIC_DEFAULT_SONNET_MODEL",
                        "ANTHROPIC_DEFAULT_OPUS_MODEL",
                        "CLAUDE_CODE_SUBAGENT_MODEL",
                    ] {
                        env.insert(name.to_owned(), model.to_owned());
                    }
                }
                env.insert(
                    "CLAUDE_CONFIG_DIR".to_owned(),
                    isolation.config_dir.to_string_lossy().into_owned(),
                );
                env.insert(
                    "CLAUDE_CODE_PROJECT_DIR_NAME".to_owned(),
                    isolation.project_dir_name.clone(),
                );
            }
        }
        env
    }
}

/// Settings specific to the Claude Code harness.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeConfig {
    /// Model override; omitted leaves the CLI's own default in place.
    #[serde(default)]
    pub model: Option<String>,
    /// Reasoning effort for that model (`low`, `medium`, `high`, `xhigh`, `max`).
    ///
    /// Separate from [`Self::model`] because the harness takes them
    /// separately, and omitted where the session chose none so the CLI's
    /// own default for the model stands. Every provisioned machine now
    /// names the model, and most name no effort.
    #[serde(default)]
    pub effort: Option<String>,
    /// Permission mode (`default`, `acceptEdits`, `bypassPermissions`, `plan`,
    /// `auto`, `dontAsk`).
    pub permission_mode: PermissionMode,
    /// Explicit path to the native `claude` binary; omitted resolves `claude`
    /// through `PATH`.
    #[serde(default)]
    pub claude_path: Option<PathBuf>,
    /// Claude Code's managed-policy directory — `/etc/claude-code` on a
    /// provisioned machine.
    ///
    /// Where flycod writes `managed-settings.json` and `managed-mcp.json`,
    /// which outrank every other settings source and are what make the MCP
    /// allowlist a fact about the filesystem. Absent on a developer
    /// machine, where flycod is not root and the host's own managed policy
    /// is not flyco's to overwrite; the session's servers are still mounted
    /// there, through `--mcp-config` and `--strict-mcp-config`, without
    /// touching host managed policy.
    #[serde(default)]
    pub managed_dir: Option<PathBuf>,
    /// Credentials and config isolation.
    pub auth: ClaudeAuth,
}

/// An in-process ACP host embedded inside `flycod` rather than spawned as an
/// external ACP subprocess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InProcessAgent {
    /// Host `codex-acp::CodexAgent` in-process, spawning `codex app-server`.
    Codex,
}

/// A file the daemon writes before spawning an ACP agent.
///
/// Credentials and managed configuration reach an ACP agent as files —
/// Codex's `auth.json`, Devin's `credentials.toml`, an MCP registry — so
/// the `[acp]` table carries them as content rather than as a shape per
/// vendor. Everything here is written mode `0600`: the point of the field
/// is secrets, and a secret file's permissions are not a choice.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpFile {
    /// Absolute path to write.
    pub path: PathBuf,
    /// The file's exact contents.
    pub contents: String,
}

/// One config-option write on the agent's `session/set_config_option`.
///
/// A list rather than a map because writes can be order-dependent: Codex's
/// plan mode is a `collaboration_mode` write that reads differently
/// depending on the `mode` beside it, so the provisioner picks the order
/// and the daemon keeps it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpOptionWrite {
    /// The config option's id.
    pub option: String,
    /// The value to select.
    pub value: String,
}

/// How one flyco [`PermissionMode`] is expressed to an ACP agent.
///
/// ACP has two related dials — `session/set_mode` and
/// `session/set_config_option` — and agents expose their permission
/// surface through either or both. `set_mode` runs first, then the
/// option writes in order; an entry naming neither is a mode the agent
/// simply does not have, which the daemon refuses rather than approximates.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpMode {
    /// `session/set_mode` mode id, when the agent exposes modes.
    #[serde(default)]
    pub set_mode: Option<String>,
    /// Ordered `session/set_config_option` writes.
    #[serde(default)]
    pub options: Vec<AcpOptionWrite>,
}

/// How an ACP session's harness TUI is launched, when the agent has one.
///
/// Optional because the protocol carries no terminal surface: `devin` and
/// `codex` have interactive TUIs a `flyco devin`/`flyco codex` bridges to,
/// an arbitrary ACP agent may have nothing to launch.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpTui {
    /// The executable. A bare name is resolved through `PATH`.
    pub program: PathBuf,
    /// Arguments a fresh launch takes.
    #[serde(default)]
    pub args: Vec<String>,
    /// Arguments re-entering the session's own conversation takes.
    ///
    /// Distinct from `args` for the same reason Claude's `--resume <id>`
    /// is: a conversation that can be re-entered is what makes
    /// `flyco resume` more than a new window.
    #[serde(default)]
    pub resume_args: Vec<String>,
    /// Extra environment for the child, on top of the daemon's own.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Settings for the generic ACP driver — `[acp]`.
///
/// Everything the driver needs to spawn and steer one agent process:
/// which program, under which environment, with which files in place, and
/// how flyco's session vocabulary — model, effort, permission mode —
/// maps onto the agent's config options. Provisioned Codex and Devin
/// sessions are both rendered into this one table; a hand-written config
/// pointing `program` at any other ACP agent drives it identically.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpConfig {
    /// What to call the agent in logs and diagnostics (`"codex"`,
    /// `"devin"`, or whatever a hand-written config is driving).
    pub agent: String,
    /// Optional in-process ACP server embedded in `flycod` instead of
    /// spawning `program` directly as an ACP subprocess. When set to
    /// [`InProcessAgent::Codex`], `program` names the native `codex` binary.
    #[serde(default)]
    pub in_process: Option<InProcessAgent>,
    /// The ACP server executable (or the native `codex` binary when
    /// `in_process = "codex"`). A bare name is resolved through `PATH`.
    pub program: PathBuf,
    /// Arguments the program is spawned with (`["acp"]` for `devin acp`).
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional ACP `authenticate` method id to invoke right after `initialize`
    /// (for example `"gemini-api-key"` for Antigravity).
    #[serde(default)]
    pub auth_method: Option<String>,
    /// When true, MCP servers are mounted solely through `[acp.files]`
    /// rather than passed in `session/new` / `session/resume` (and HTTP MCP
    /// transport capability checks on the ACP handshake are skipped).
    #[serde(default)]
    pub mcp_via_files: bool,
    /// Extra environment for the agent process, on top of the daemon's
    /// own. Where credentials that travel as variables are injected —
    /// `CODEX_HOME`, `XDG_DATA_HOME` and friends are values here.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Files materialized before the agent is spawned: credentials and
    /// managed configuration, every one mode `0600`.
    #[serde(default)]
    pub files: Vec<AcpFile>,
    /// Model to select at session start, written to
    /// [`model_option`](Self::model_option). Omitted leaves the agent's
    /// own default in place.
    #[serde(default)]
    pub model: Option<String>,
    /// Effort level to select at session start, written to
    /// [`effort_option`](Self::effort_option).
    #[serde(default)]
    pub effort: Option<String>,
    /// Id of the config option that carries the model — `"model"` on both
    /// provisioned agents, configured rather than assumed because ACP does
    /// not reserve the id.
    #[serde(default = "default_model_option")]
    pub model_option: String,
    /// Id of the config option that carries the effort level, where the
    /// agent keeps one — Codex's `reasoning_effort`, or Devin and
    /// Antigravity's `thought_level`. `None` when the agent has no effort
    /// option; a configured `effort` then fails loudly rather than being
    /// dropped.
    #[serde(default)]
    pub effort_option: Option<String>,
    /// Permission mode the session opens under, expressed through
    /// [`modes`](Self::modes).
    pub permission_mode: PermissionMode,
    /// How each flyco [`PermissionMode`] reaches this agent. A mode with
    /// no entry is one the agent cannot express: asking for it fails with
    /// the name of the mode rather than silently running under another.
    #[serde(default)]
    pub modes: BTreeMap<PermissionMode, AcpMode>,
    /// Agent extension methods the driver calls, configured rather than
    /// assumed because none of them are ACP. Each entry names a JSON-RPC
    /// method and the params object to send; a `"<session>"` string in the
    /// params is replaced by the live session id, which is how
    /// `thread/compact/start` gets its `threadId` and
    /// `mcpServerStatus/list` its page parameters.
    #[serde(default)]
    pub methods: AcpMethods,
    /// The agent's interactive TUI, when it has one `flyco <agent>` can
    /// bridge to.
    #[serde(default)]
    pub tui: Option<AcpTui>,
    /// The managed `ChatGPT` material the daemon writes `auth.json` from
    /// and guards its session-local renewal with. `Some` only when Codex
    /// runs on a `ChatGPT` grant the control plane renews — the vendor's
    /// refresh token never appears here, only the identity set and the
    /// grant version.
    #[serde(default)]
    pub managed_chatgpt: Option<ManagedChatGpt>,
}

/// The `[acp.managed_chatgpt]` table: the identity set and grant version a
/// managed `ChatGPT` session is provisioned with, as the provider renders
/// it. See [`flyco_provider::flycod::ManagedChatGpt`].
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedChatGpt {
    /// The id token Codex sends as `OpenAI-Id-Token`.
    pub id_token: String,
    /// The bearer token the managed renewal currently serves.
    pub access_token: String,
    /// `chatgpt_account_id`, the workspace the grant belongs to.
    pub account_id: String,
    /// Names the grant this set was issued from — the token hash the
    /// model-access lease returns it under.
    pub version: String,
}

impl core::fmt::Debug for ManagedChatGpt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Every field but the workspace is a credential; only the
        // account id is safe to print.
        f.debug_struct("ManagedChatGpt")
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

impl core::fmt::Debug for AcpConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // `env` values are the table credentials live in — a Debug that
        // printed them would put the session's local key (and any user's
        // own secrets) in the trace a `?config` writes. Names alone are
        // enough to tell what was configured.
        f.debug_struct("AcpConfig")
            .field("agent", &self.agent)
            .field("in_process", &self.in_process)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("auth_method", &self.auth_method.is_some())
            .field("mcp_via_files", &self.mcp_via_files)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field(
                "files",
                &self.files.iter().map(|file| &file.path).collect::<Vec<_>>(),
            )
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("model_option", &self.model_option)
            .field("effort_option", &self.effort_option)
            .field("permission_mode", &self.permission_mode)
            .field("modes", &self.modes)
            .field("methods", &self.methods)
            .field("tui", &self.tui.is_some())
            .field("managed_chatgpt", &self.managed_chatgpt.is_some())
            .finish()
    }
}

/// One agent extension method and the params to send it.
///
/// Params are a template rather than a literal because the one value every
/// such method wants — which session to act on — only exists at runtime:
/// a string field reading exactly `"<session>"` is substituted with the
/// session id wherever it appears in the object.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpMethodCall {
    /// The JSON-RPC method name, e.g. `"thread/compact/start"`.
    pub call: String,
    /// The params object to send. Defaults to no params.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// The agent extension methods the driver knows how to use.
///
/// ACP standardizes the conversation, not the instrumentation around it:
/// compaction, plan-usage metering and MCP introspection are vendor
/// methods, and the provisioner that knows an agent's surface writes them
/// here. An agent without an entry simply lacks the feature — compacting
/// a session on an agent with no `compact` answers that plainly.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpMethods {
    /// Compacts the conversation's context — Codex's
    /// `thread/compact/start` through the adapter.
    #[serde(default)]
    pub compact: Option<AcpMethodCall>,
    /// Answers the account's plan-usage windows — Codex's
    /// `account/rateLimits/read`.
    #[serde(default)]
    pub usage: Option<AcpMethodCall>,
    /// Answers the mounted MCP servers' status — Codex's
    /// `mcpServerStatus/list`. With no method configured the mount is
    /// observed rather than asked: the driver watches the agent's own
    /// notifications for evidence the flyco server connected, and logs a
    /// mount it can neither prove nor disprove.
    #[serde(default)]
    pub mcp_status: Option<AcpMethodCall>,
}

/// `"model"`, the config-option id both provisioned ACP agents carry their
/// model selection under.
fn default_model_option() -> String {
    "model".to_owned()
}

fn default_shell() -> PathBuf {
    PathBuf::from("fish")
}

/// Settings specific to the May harness.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MayConfig {
    /// The model the session's agent loop runs.
    #[serde(default)]
    pub model: Option<String>,
    /// The effort it runs at, where one was chosen.
    #[serde(default)]
    pub effort: Option<String>,
    /// The permission mode the loop runs under.
    pub permission_mode: PermissionMode,
    /// The gateway binding the launcher filled in — the endpoint and local
    /// key May's own daemon is configured against, plus the agent-owned
    /// home it runs under.
    ///
    /// Runtime-only: never parsed from a config file, and its `Debug`
    /// never prints the key.
    #[serde(skip)]
    pub gateway: Option<MayGateway>,
    /// The session came up budget-paused — the gateway keeps model
    /// traffic shut until the control plane raises the budget.
    ///
    /// Runtime-only: never parsed from a config file.
    #[serde(skip)]
    pub budget_paused: bool,
    /// The `may` binary — the installer's path; a test substitutes a
    /// stub.
    ///
    /// Test-only: absent from the production struct, so a config file
    /// can never name a substitute.
    #[cfg(test)]
    #[serde(skip)]
    pub program: Option<std::path::PathBuf>,
    /// The socket the client dials — the default is
    /// `home/.may/daemon.sock`.
    ///
    /// Test-only: a test's sandbox temp root is too deep for a socket
    /// inside it, so the mock binds a short path beside TMPDIR and names
    /// it here.
    #[cfg(test)]
    #[serde(skip)]
    pub socket: Option<std::path::PathBuf>,
}

/// The gateway wiring a May session's own daemon is configured against.
///
/// Filled by [`crate::gateway::start_for`]; a config file cannot name it.
#[derive(Clone)]
pub struct MayGateway {
    /// The gateway's `http://127.0.0.1` origin — `api.x.ai`'s `/v1` is
    /// appended by the May config render, which speaks Responses.
    pub origin: String,
    /// The gateway's local bearer — May's `api_key`, never a vendor
    /// credential.
    pub key: String,
    /// The agent-owned `HOME` the `may` child runs under.
    pub home: PathBuf,
    /// The subscription the session's models bill to — the catalog the
    /// bound account authorizes.
    pub provider: flyco_core::ModelProvider,
    /// The gateway's budget gate — May flips it on the control plane's
    /// pause/raise; test fixtures start it low.
    pub(crate) paused: tokio::sync::watch::Sender<bool>,
}

impl core::fmt::Debug for MayGateway {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MayGateway")
            .field("origin", &self.origin)
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

/// The `[gateway]` table: the model account's subscription this session
/// bills to, and which harness the gateway drives.
///
/// The selection the bootstrap rendered, stated rather than derived, so
/// the daemon reads one fact from one place.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// The vendor the account belongs to.
    pub provider: ModelProvider,
    /// The harness the gateway is bound to.
    ///
    /// Absent on an operator's generic external `[acp]` configuration —
    /// the launcher validates it only as "an external agent, no native
    /// login" and wires the standard vendor env pairs.
    #[serde(default)]
    pub harness: Option<GatewayHarness>,
    /// The vendor base the listener forwards to.
    ///
    /// Test-only: never parsed from a config file and absent from the
    /// production struct — the vendor's upstream is fixed in the binary,
    /// and a test sets this to point the listener at its loopback fake.
    #[cfg(test)]
    #[serde(skip)]
    pub upstream: Option<String>,
}

/// The interactive web terminal flycod attaches to a session.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalConfig {
    /// Shell to spawn in the session workdir. A bare name is resolved
    /// through `PATH`.
    #[serde(default = "default_shell")]
    pub shell: PathBuf,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            shell: default_shell(),
        }
    }
}

/// `bash`, the program a `!` composer message is run by.
fn default_bash() -> PathBuf {
    PathBuf::from("bash")
}

/// How long a `!` command may run before it is killed.
///
/// Two minutes is a test suite or a build, and past that a command the user
/// wanted to watch belongs in the web terminal, which has no deadline. The
/// bound exists at all because the machine runs one `!` command at a time:
/// without it, a single `tail -f` would take the feature away for the rest
/// of the session.
const fn default_shell_timeout_seconds() -> u64 {
    120
}

/// How much of a `!` command's output reaches the transcript.
///
/// Every chunk is appended to the session room's durable stream, so this is
/// a bound on a Durable Object rather than on a terminal window.
const fn default_shell_max_output_bytes() -> usize {
    64 * 1024
}

/// How a message beginning with `!` is run (docs/ux.md §9.3).
///
/// The command runs as whoever `flycod` runs as — the agent's own user on a
/// provisioned machine — in the session's [`workdir`](DaemonConfig::workdir),
/// which is what makes `!git status` answer about the checkout the user is
/// looking at.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellConfig {
    /// The bash executable. A bare name is resolved through `PATH`.
    ///
    /// `bash` rather than the [terminal's](TerminalConfig) shell: the
    /// composer tells the user their `!` message is bash, so what runs it
    /// has to be bash whatever they chose to type in interactively.
    #[serde(default = "default_bash")]
    pub program: PathBuf,
    /// How long one command may run before it is killed.
    #[serde(default = "default_shell_timeout_seconds")]
    pub timeout_seconds: u64,
    /// How much output one command may put in the transcript.
    #[serde(default = "default_shell_max_output_bytes")]
    pub max_output_bytes: usize,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            program: default_bash(),
            timeout_seconds: default_shell_timeout_seconds(),
            max_output_bytes: default_shell_max_output_bytes(),
        }
    }
}

impl ShellConfig {
    /// The runner this configuration describes, for `workdir`.
    #[must_use]
    pub fn runner(&self, workdir: PathBuf) -> crate::shell::Bash {
        crate::shell::Bash::new(
            self.program.clone(),
            workdir,
            core::time::Duration::from_secs(self.timeout_seconds),
            self.max_output_bytes,
        )
    }
}

/// Where the control plane is, and what authenticates this daemon to it.
///
/// Present on a provisioned session VM; absent on a developer machine,
/// where `flycod run` falls back to the [REPL](crate::repl). Which of the
/// two a run chose is logged at startup, because "why is nothing reaching
/// the browser" has exactly one cheap answer and this is it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlPlaneConfig {
    /// Base URL of the control plane, e.g. `https://flyco.dev/`.
    ///
    /// The relay endpoint is derived from it, so the address is configured
    /// once rather than twice in two schemes.
    pub url: Url,
    /// The session's `fd_` daemon token, minted by
    /// `POST /v1/sessions/{id}/daemon-token`.
    pub daemon_token: String,
}

impl ControlPlaneConfig {
    /// Checks that the token is the kind of credential this field takes.
    ///
    /// A session token or an API key here would authenticate nothing and
    /// fail at the first relay attempt; a provisioning bug should stop the
    /// daemon at startup instead, where the message can name the mistake.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::NotADaemonToken`] if the token lacks the
    /// [`fd_`](flyco_core::DAEMON_TOKEN_PREFIX) prefix.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.daemon_token.starts_with(DAEMON_TOKEN_PREFIX) {
            Ok(())
        } else {
            Err(ConfigError::NotADaemonToken)
        }
    }
}

/// Who the checkout's commits are authored as.
///
/// Flyco's default is to behave as the user rather than as a bot: the clone
/// is authenticated with the user's own GitHub token, so the commits the
/// agent writes carry the user's own name and address. Configuring the two
/// here rather than leaving git to guess is what stops a session VM
/// authoring commits as `flyco@<hostname>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitIdentity {
    /// `user.name` for the checkout.
    pub name: String,
    /// `user.email` for the checkout.
    pub email: String,
}

/// The GitHub access every `[[repos]]` clone shares.
///
/// One table rather than a field per `[[repos]]` element, because the
/// authorization is the workspace's, not the repository's: every clone and
/// every later push is the same user's, and a per-repo copy could only
/// disagree with itself.
///
/// The token is fed to git through a credential helper that reads it from
/// the environment of one child process, so it is never written into a
/// remote URL, into `.git/config`, or into a log line. The hand-written
/// [`fmt::Debug`] is the other half of that: this structure is exactly what
/// a `?config` in a trace would print.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubAccess {
    /// The user's GitHub token.
    pub token: String,
    /// Who the checkouts' commits are authored as.
    pub identity: GitIdentity,
}

impl core::fmt::Debug for GithubAccess {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GithubAccess")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// One repository the session checks out.
///
/// Present on a provisioned session VM, once per repository it works
/// across; omitted entirely on a developer machine, where
/// [`DaemonConfig::workdir`] is a directory the developer already has. A
/// daemon with no `[[repos]]` clones nothing and works in the directory it
/// was pointed at.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    /// The repository, `owner/name`.
    pub slug: RepoSlug,
    /// The branch to check out.
    pub branch: BranchName,
    /// The directory under [`DaemonConfig::workdir`] the clone lands in.
    ///
    /// Chosen by the control plane ([`flyco_core::checkout_dir`]) and
    /// recorded on the session's row, so the daemon, the browser and the
    /// stored workdir patch all name the same directory. Checked at load
    /// for the same reason `deny_unknown_fields` exists: a `dir` that is
    /// not a single in-workspace component is a provisioning bug, and the
    /// daemon says so before it writes anywhere.
    pub dir: String,
}

impl RepoConfig {
    /// Where the repository is cloned from.
    ///
    /// HTTPS rather than SSH because the credential flyco holds is an OAuth
    /// token, not a key: `https://github.com/owner/name.git` is the one form
    /// a token can authenticate, and it carries no credential itself — the
    /// token reaches git through the credential helper instead, so nothing
    /// on disk or in a process listing ever holds it.
    #[must_use]
    pub fn remote_url(&self) -> String {
        format!("https://github.com/{}.git", self.slug)
    }

    /// The absolute path the clone lands in, under `workdir`.
    ///
    /// Safe by construction: [`DaemonConfig::load`] has already refused a
    /// `dir` that is not one in-workspace component.
    #[must_use]
    pub fn checkout_path(&self, workdir: &Path) -> PathBuf {
        workdir.join(&self.dir)
    }
}

/// Whether `dir` is a single path component that stays inside the workdir.
///
/// The rule the control plane's [`flyco_core::checkout_dir`] already
/// writes by, restated here so a hand-written or tampered config cannot
/// step outside the workspace: one segment, no separators, never `.` or
/// `..`, and not `.git` — the checkout's own metadata directory is
/// machinery a clone must not be pointed at.
pub(crate) fn valid_repo_dir(dir: &str) -> bool {
    !dir.is_empty()
        && dir != "."
        && dir != ".."
        && dir != ".git"
        && !dir.contains('/')
        && !dir.contains('\\')
        && !dir.contains('\0')
}

/// The display's width, in pixels.
///
/// 1280×800 is the geometry Anthropic's computer-use stack trains and
/// evals at, which makes it the geometry the `computer_*` tools' coordinate
/// space is documented in rather than an arbitrary default.
const fn default_display_width() -> u32 {
    1280
}

/// The display's height, in pixels.
const fn default_display_height() -> u32 {
    800
}

/// How many frames a second the encoder is asked to keep while a browser
/// watches.
///
/// Five is a watchable cadence for an agent driving a desktop and a sixth
/// of what interactive streaming would ask for — the budget it sets is the
/// VM's encoder CPU and the egress meter, not the eye's.
const fn default_fps() -> u32 {
    5
}

/// The session's desktop — the screen the model sees and drives, and the
/// stream the user watches and takes over.
///
/// The provisioned configuration always writes this table; on a developer
/// machine it is absent and the session has no screen.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputerConfig {
    /// Whether this session may have a screen.
    ///
    /// The capability at boot, not a lock: a session that starts with the
    /// flag off can still be given a screen later through
    /// [`SetComputerUse`](flyco_core::ControlToDaemon::SetComputerUse),
    /// which starts the same stack this flag would have started here.
    pub enabled: bool,
    /// Display width in pixels.
    #[serde(default = "default_display_width")]
    pub width: u32,
    /// Display height in pixels.
    #[serde(default = "default_display_height")]
    pub height: u32,
    /// Frames per second the encoder keeps while a browser watches. Encoded
    /// at all only while [`DesktopAudience`](flyco_core::ControlToDaemon::DesktopAudience)
    /// says someone is watching.
    #[serde(default = "default_fps")]
    pub fps: u32,
}

impl Default for ComputerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            width: default_display_width(),
            height: default_display_height(),
            fps: default_fps(),
        }
    }
}

/// Everything `flycod run` needs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// The flyco session this daemon serves.
    pub session: SessionId,
    /// Which driver supervises the agent: `claude_code` for in-process
    /// `claude-acp`, `acp` for in-process `codex-acp` or an external ACP agent.
    pub harness: DriverKind,
    /// Directory the agent works in.
    pub workdir: PathBuf,
    /// Whether flyco or the user chose the machine this session runs on.
    ///
    /// What the notice injected at session start turns on: a machine the
    /// user picked is a decision the agent must not quietly undo, and it is
    /// told so in as many words (docs/ux.md §9.5). A fact about the session
    /// rather than about the machine, so it outlives every resize.
    pub machine_origin: MachineOrigin,
    /// The machine this daemon booted on, as the agent is told about it.
    ///
    /// The boot-time description. It is what the session-start notice
    /// states, and it is *not* kept current here: a resize restarts the
    /// machine without rewriting this file, and the live answer comes from
    /// `GET /v1/sessions/{id}/agent/machine`, which is what the agent's
    /// `machine_status` tool reads.
    pub machine: SessionMachine,
    /// Whether the filesystem this daemon works on survives the machine
    /// stopping.
    ///
    /// The one fact nothing on the machine can discover for itself, and the
    /// one that decides what `SIGTERM` means here. On a
    /// [`Runtime::Vm`](flyco_core::Runtime::Vm) it is systemd stopping a
    /// unit on a disk that will still be there, and the daemon simply goes.
    /// On a [`Runtime::Container`](flyco_core::Runtime::Container) it is the
    /// platform taking the working tree away in about thirty seconds, so the
    /// daemon spends them saving the session — see [`crate::stop`].
    ///
    /// Defaulted, and the default is a VM: every configuration written
    /// before this field existed describes one, and so does the developer
    /// machine the example config is written for.
    #[serde(default)]
    pub runtime: flyco_core::Runtime,
    /// Whose instance-metadata endpoint announces this machine's
    /// reclamation, when it holds capacity that can be reclaimed at all.
    ///
    /// Written by the provisioner on exactly the machines a notice can
    /// arrive for: interruptible capacity on a cloud provider. Absent on
    /// on-demand capacity, on hardware the user registered, and on a
    /// developer machine — and an absent one is a daemon that watches
    /// nothing, rather than one that probes three endpoints to find out
    /// whose machine it is on (see [`crate::spot`]).
    #[serde(default)]
    pub spot_provider: Option<flyco_core::CloudProviderKind>,
    /// Root of the local append-only transcript store.
    ///
    /// Used only when there is no [`control_plane`](Self::control_plane):
    /// a session that reports to a control plane keeps its transcript there
    /// instead, which is what lets it resume onto another machine.
    pub transcript_dir: PathBuf,
    /// Harness-native session id to resume, for cross-host History.
    #[serde(default)]
    pub resume_session_id: Option<String>,
    /// The control plane to report to. Omitted drives the session from the
    /// [REPL](crate::repl) instead.
    #[serde(default)]
    pub control_plane: Option<ControlPlaneConfig>,
    /// The repositories to clone into [`workdir`](Self::workdir) before the
    /// harness starts, one `[[repos]]` table each. The clone for `dir`
    /// lands in `workdir/<dir>/` while the harness's working directory
    /// stays the shared `workdir`, so the session's prompt files and the
    /// checkouts all sit beneath the one path the harness is sandboxed to.
    /// Empty works in whatever is already there — the developer-machine
    /// shape. A provisioned machine may still grow entries after boot: an
    /// approved `AddRepo` clones into the next directory without
    /// rewriting this file.
    #[serde(default)]
    pub repos: Vec<RepoConfig>,
    /// The GitHub access the `[[repos]]` clones share.
    ///
    /// `Some` exactly when `repos` is non-empty — a provisioned machine
    /// brings both, a developer machine neither. [`load`](Self::load)
    /// refuses a config that names repositories without the access to
    /// clone them.
    #[serde(default)]
    pub github: Option<GithubAccess>,
    /// Claude Code settings. Required when [`harness`](Self::harness) is
    /// [`DriverKind::ClaudeCode`].
    #[serde(default)]
    pub claude: Option<ClaudeConfig>,
    /// ACP settings. Required when [`harness`](Self::harness) is
    /// [`DriverKind::Acp`].
    #[serde(default)]
    pub acp: Option<AcpConfig>,
    /// May settings. Required when [`harness`](Self::harness) is
    /// [`DriverKind::May`].
    #[serde(default)]
    pub may: Option<MayConfig>,
    /// The session's model gateway — present only when the session runs
    /// on a linked model account rather than a native credential.
    #[serde(default)]
    pub gateway: Option<GatewayConfig>,
    /// The interactive web terminal. Omitted uses `fish` in the session
    /// workdir.
    #[serde(default)]
    pub terminal: TerminalConfig,
    /// What a composer message beginning with `!` is run by. Omitted uses
    /// `bash` with the defaults below.
    #[serde(default)]
    pub shell: ShellConfig,
    /// The user's registered MCP servers, as the control plane provisioned
    /// them.
    ///
    /// The whole set the session gets, beside flyco's own local server.
    /// [`crate::mount`] writes it into the harness's root-owned
    /// configuration, which is the allowlist: an agent cannot reach a
    /// server that is not here, and cannot add one.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerMount>,
    /// The session's desktop. A configuration without the table is a
    /// session without a screen.
    #[serde(default)]
    pub computer: ComputerConfig,
}

impl DaemonConfig {
    /// Reads and validates a config file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the file cannot be read, is not valid
    /// TOML, or names a field flycod does not know.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        let config: Self = toml::from_str(&text).map_err(|error| {
            let line = error.span().map_or(0, |span| {
                text[..span.start.min(text.len())]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1
            });
            ConfigError::Parse {
                path: path.to_owned(),
                source: std::io::Error::other(format!("TOML parse error near line {line}")),
            }
        })?;
        if let Some(control_plane) = &config.control_plane {
            control_plane.validate()?;
        }
        config.validate_repos()?;
        config.validate_harness()?;
        Ok(config)
    }

    /// Returns the Claude Code settings, which a Claude session always has.
    ///
    /// # Panics
    ///
    /// Panics if [`load`](Self::load) admitted a Claude session without a
    /// `[claude]` table — that combination is unrepresentable after load.
    #[must_use]
    pub const fn claude(&self) -> &ClaudeConfig {
        self.claude
            .as_ref()
            .expect("a loaded Claude Code config has a [claude] table")
    }

    /// Returns the ACP settings, which an `acp` session always has.
    ///
    /// # Panics
    ///
    /// Panics if [`load`](Self::load) admitted an ACP session without an
    /// `[acp]` table — that combination is unrepresentable after load.
    #[must_use]
    pub const fn acp(&self) -> &AcpConfig {
        self.acp
            .as_ref()
            .expect("a loaded ACP config has an [acp] table")
    }

    /// Returns the May settings, which a `may` session always has.
    ///
    /// # Panics
    ///
    /// Panics if [`load`](Self::load) admitted a May session without a
    /// `[may]` table — that combination is unrepresentable after load.
    #[must_use]
    pub const fn may(&self) -> &MayConfig {
        self.may
            .as_ref()
            .expect("a loaded May config has a [may] table")
    }

    /// Checks `[[repos]]` and `[github]` agree, and that every `dir` names
    /// a distinct directory the workdir may hold.
    ///
    /// The repos-without-access half is the one a provisioner could write:
    /// a config listing repositories but no token produces a daemon that
    /// cannot clone them, and saying so at load beats a clone that fails
    /// with a credential error after the harness has been promised them.
    /// The access-without-repos half is only waste, so it is permitted:
    /// an approved `AddRepo` may need the token before the file gained a
    /// row for it.
    fn validate_repos(&self) -> Result<(), ConfigError> {
        if !self.repos.is_empty() && self.github.is_none() {
            return Err(ConfigError::WrongRepos(
                "a config that lists [[repos]] needs a [github] table to clone them with"
                    .to_owned(),
            ));
        }
        let mut dirs = std::collections::BTreeSet::new();
        for repo in &self.repos {
            if !valid_repo_dir(&repo.dir) {
                return Err(ConfigError::WrongRepos(format!(
                    "`{}` cannot name a checkout directory: it must be one plain \
                     directory name inside the workdir",
                    repo.dir,
                )));
            }
            if !dirs.insert(repo.dir.as_str()) {
                return Err(ConfigError::WrongRepos(format!(
                    "two repositories claim the checkout directory `{}`",
                    repo.dir,
                )));
            }
        }
        Ok(())
    }

    const fn validate_harness(&self) -> Result<(), ConfigError> {
        match self.harness {
            DriverKind::ClaudeCode => {
                if self.claude.is_none() {
                    return Err(ConfigError::WrongHarness(
                        "a claude_code session requires a [claude] table",
                    ));
                }
            }
            DriverKind::Acp => {
                if self.acp.is_none() {
                    return Err(ConfigError::WrongHarness(
                        "an acp session requires an [acp] table",
                    ));
                }
            }
            DriverKind::May => {
                match self.may.as_ref() {
                    // May only ever runs supervised through its own
                    // daemon's API — there is no native credential for a
                    // [may] table without the gateway selection to hold.
                    None => {
                        return Err(ConfigError::WrongHarness(
                            "a may session requires a [may] table",
                        ));
                    }
                    Some(may) if may.gateway.is_none() => {
                        return Err(ConfigError::WrongHarness(
                            "a may session requires [may.gateway]: May has no native                              credential to configure",
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
        // A `[gateway]` selection names the harness it is bound to; the
        // driver table for another harness beside it can only mean the
        // config was hand-assembled, and which of them is right is not a
        // guess flycod makes.
        if let Some(gateway) = &self.gateway
            && let Some(harness) = gateway.harness
        {
            let consistent = matches!(
                (self.harness, harness),
                (DriverKind::ClaudeCode, GatewayHarness::ClaudeCode)
                    | (DriverKind::Acp, GatewayHarness::Codex | GatewayHarness::Pi)
                    | (DriverKind::May, GatewayHarness::May)
            );
            if !consistent {
                return Err(ConfigError::WrongHarness(
                    "the [gateway] harness does not match the configured driver",
                ));
            }
        }
        Ok(())
    }
}

/// A complete, valid configuration, printed by `flycod example-config`.
pub const EXAMPLE: &str = include_str!("../config.example.toml");

#[cfg(test)]
mod tests {
    use super::{ClaudeAuth, DaemonConfig, EXAMPLE};
    use flyco_core::{DriverKind, PermissionMode};

    fn parse(text: &str) -> Result<DaemonConfig, toml::de::Error> {
        toml::from_str(text)
    }

    #[test]
    fn the_shipped_example_is_a_valid_config() {
        let config = parse(EXAMPLE).expect("the example config must parse");
        assert_eq!(config.harness, DriverKind::ClaudeCode);
        let claude = config
            .claude
            .as_ref()
            .expect("the example drives Claude Code");
        assert!(matches!(claude.auth, ClaudeAuth::Inherit));
        assert_eq!(claude.permission_mode, PermissionMode::Default);
    }

    #[test]
    fn inheriting_the_host_login_isolates_nothing() {
        let config = parse(EXAMPLE).expect("parse");
        let claude = config.claude.as_ref().expect("example");
        assert!(claude.auth.isolation().is_none());
        assert!(matches!(claude.auth, ClaudeAuth::Inherit));
    }

    #[test]
    fn injected_credentials_carry_their_own_config_tree() {
        let text = EXAMPLE.replace(
            "mode = \"inherit\"",
            "mode = \"oauth_token\"\ntoken = \"sk-ant-oat01-example\"\n\
             isolation = { config_dir = \"/var/lib/flyco/claude\", project_dir_name = \"flyco-session\" }",
        );
        let config = parse(&text).expect("parse");
        let isolation = config
            .claude
            .as_ref()
            .expect("example")
            .auth
            .isolation()
            .expect("credential modes are isolated");
        assert_eq!(isolation.project_dir_name, "flyco-session");
        assert!(matches!(
            config.claude.as_ref().expect("example").auth,
            ClaudeAuth::OauthToken { .. }
        ));
    }

    #[test]
    fn credentials_without_a_config_tree_do_not_parse() {
        let text = EXAMPLE.replace(
            "mode = \"inherit\"",
            "mode = \"api_key\"\nkey = \"sk-ant-example\"",
        );
        parse(&text).expect_err("an isolation-less credential mode is not expressible");
    }

    #[test]
    fn an_unknown_key_is_rejected_rather_than_ignored() {
        let text = format!("reconnect_delay_ms = 500\n{EXAMPLE}");
        let error = parse(&text).expect_err("unknown keys must fail the daemon at startup");
        assert!(
            error.to_string().contains("reconnect_delay_ms"),
            "the error should name the offending key: {error}"
        );
    }
}
