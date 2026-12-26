//! The `flycod` configuration a provisioned machine boots with.
//!
//! Every provider hands the daemon the same document — Azure writes it into
//! cloud-init, a host into the container's environment — so it is rendered
//! once, here, and both drivers embed the result.
//!
//! It is a serde structure serialized by [`toml`] rather than a template:
//! the daemon's own [`DaemonConfig`] is `deny_unknown_fields` and rejects the
//! whole file over one stray key, so the escaping and the layout have to be
//! the serializer's problem, not a template author's. What the serializer
//! cannot check is that the *shape* still matches what the daemon expects,
//! which is why `daemon/tests/provisioned_config.rs` renders this and
//! parses it back with the daemon's own loader: a field renamed on either
//! side fails that test rather than a machine that boots and never phones
//! home.
//!
//! [`DaemonConfig`]: https://github.com/May-Agent/flyco/blob/main/daemon/src/config.rs

use core::fmt;
use std::collections::BTreeMap;
use std::path::PathBuf;

use flyco_core::machine::SessionMachine;
use flyco_core::{
    BranchName, CloudProviderKind, DriverKind, GatewayHarness, HarnessKind, MachineOrigin,
    McpServerConfig, McpServerMount, ModelGateway, PermissionMode, RepoSlug, Runtime, SessionId,
};
use serde::Serialize;

use crate::{DaemonBootstrap, GitIdentity, datetime};

/// Where the agent's checkout lives inside a flyco machine.
pub const WORKDIR: &str = "/srv/flyco/work";

/// Where a daemon with no control plane would keep its transcript. Present
/// because the field is required, unused because a provisioned machine
/// always has a control plane and keeps its transcript in R2.
pub const TRANSCRIPT_DIR: &str = "/var/lib/flyco/transcripts";

/// Where the session image and installer put the native `claude` CLI binary.
pub const CLAUDE_BIN: &str = "/usr/local/bin/claude";

/// Where the session image and installer put the native `codex` CLI binary.
pub const CODEX_BIN: &str = "/usr/local/bin/codex";

/// Where the session image and installer put the native Antigravity (`agy`) CLI binary.
pub const AGY_BIN: &str = "/usr/local/bin/agy";

/// The isolated `--gemini-dir` a provisioned Antigravity (`agy acp`) runs under.
///
/// Antigravity stores managed MCP configuration under `<dir>/config/mcp_config.json`,
/// global skills under `<dir>/config/skills/`, and CLI runtime state (including
/// `brain/<session_id>/.system_generated/swarm/`) under `<dir>/<app_data_dir>/`.
pub const ANTIGRAVITY_GEMINI_DIR: &str = "/var/lib/flyco/antigravity";

/// The relative `--app-data-dir` name passed to `agy acp`, resolving to
/// `/var/lib/flyco/antigravity/antigravity-cli/`.
pub const ANTIGRAVITY_APP_DATA_DIR: &str = "antigravity-cli";

/// The isolated `CLAUDE_CONFIG_DIR` an injected credential runs under.
pub const CLAUDE_CONFIG_DIR: &str = "/var/lib/flyco/claude";

/// `CLAUDE_CODE_PROJECT_DIR_NAME`, the Agent SDK's project key.
///
/// It is what a session's transcript is filed under, and therefore what
/// cross-host resume joins on. Varying it with the machine would lose the
/// history on every move, which is why it is a constant.
pub const CLAUDE_PROJECT_DIR_NAME: &str = "flyco-session";

/// The isolated `CODEX_HOME` an injected Codex credential runs under.
pub const CODEX_HOME: &str = "/var/lib/flyco/codex";

/// The isolated `PI_CODING_AGENT_DIR` the `pi-acp` adapter keeps Pi's
/// `models.json`/`settings.json`, MCP registry and session state in.
pub const PI_AGENT_DIR: &str = "/var/lib/flyco/pi-agent";

/// The `HOME` a May session's own daemon runs under — its `config.toml`,
/// `history.db` and skills all live beneath it.
pub const MAY_HOME: &str = "/var/lib/flyco/may-home";

/// The provisioned `pi` binary `pi-acp` shells out to.
pub const PI_BIN: &str = "/usr/local/bin/pi";

/// The provisioned `may` binary — the session's daemon supervisor and its
/// TUI are the same executable.
pub const MAY_BIN: &str = "/usr/local/bin/may";

/// Where the session image and the installer put the daemon binary.
///
/// Every harness's flyco MCP entry launches a second copy of it — the
/// daemon resolves its own path at runtime, but the root-owned registry
/// files are rendered here, on the control plane, where only the image's
/// install location is known.
pub const FLYCOD: &str = "/usr/local/bin/flycod";

/// The `XDG_DATA_HOME` a provisioned Devin runs under.
///
/// `devin` keeps its `credentials.toml` at `<XDG_DATA_HOME>/devin/`, so
/// pointing the variable at a flyco-owned root is what isolates one
/// session's login from everything else the CLI would read.
pub const DEVIN_DATA_HOME: &str = "/var/lib/flyco/devin";

/// The `XDG_CONFIG_HOME` a provisioned Devin runs under.
///
/// `mcp_config.json` lands at `<XDG_CONFIG_HOME>/devin/` — the registry
/// written through `[acp.files]` is the whole of what the agent sees at
/// that scope.
pub const DEVIN_CONFIG_HOME: &str = "/var/lib/flyco/devin-config";

/// Claude Code's managed-policy directory, declared with the release that
/// has to make it writable. An absolute path outside `CLAUDE_CONFIG_DIR` on
/// purpose: an isolated config tree is the session's, and this is the
/// machine's.
pub use flyco_core::release::CLAUDE_MANAGED_DIR;

/// How the supervised `claude` CLI authenticates on a provisioned machine.
///
/// [`Inherit`](Self::Inherit) is the developer-machine mode and is what a
/// machine gets when the user has linked no Claude account yet: the session
/// comes up, and the harness says it is unauthenticated, which is a better
/// failure than a machine that never provisions.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ClaudeCredential {
    /// No credential injected.
    Inherit,
    /// A Claude subscription OAuth token.
    OauthToken {
        /// The access token provisioned as `.credentials.json` — the
        /// credential-store entry the CLI resolves as a real OAuth login.
        token: String,
    },
    /// An Anthropic API key.
    ApiKey {
        /// Value for `ANTHROPIC_API_KEY`.
        key: String,
    },
}

impl fmt::Debug for ClaudeCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self {
            Self::Inherit => "inherit",
            Self::OauthToken { .. } => "oauth_token",
            Self::ApiKey { .. } => "api_key",
        };
        f.debug_struct("ClaudeCredential")
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

/// How the supervised `codex` CLI authenticates on a provisioned machine.
///
/// The two ways `codex` itself can be signed in, and nothing else: an
/// `OPENAI_API_KEY`, or the `ChatGPT` grant `codex login --device-auth`
/// produces. [`Inherit`](Self::Inherit) is the developer-machine mode, the
/// same as [`ClaudeCredential::Inherit`].
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CodexCredential {
    /// No credential injected.
    Inherit,
    /// An `OpenAI` API key.
    ApiKey {
        /// Value written into `auth.json` as `OPENAI_API_KEY`.
        key: String,
    },
    /// A `ChatGPT` subscription grant, renewed by the control plane.
    ///
    /// The vendor's single-use refresh token is deliberately *not* here —
    /// it never reaches a session machine. Codex's built-in renewer drives
    /// `CODEX_REFRESH_TOKEN_URL_OVERRIDE`, pointed at the session-local
    /// listener the daemon answers with the grant's next bearer, and the
    /// [`version`](Self::ChatGpt::version) names the grant this set was
    /// issued from so a relinked account is refused rather than renewed
    /// under the old workspace.
    #[serde(rename = "chatgpt")]
    ChatGpt {
        /// The id token, a JWT naming the account.
        id_token: String,
        /// The bearer token the agent runs under.
        access_token: String,
        /// `chatgpt_account_id`, the workspace the grant belongs to.
        account_id: String,
        /// Names the grant this credential was issued from — the token
        /// hash the model-access lease returns it under.
        version: String,
    },
}

impl fmt::Debug for CodexCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self {
            Self::Inherit => "inherit",
            Self::ApiKey { .. } => "api_key",
            Self::ChatGpt { .. } => "chatgpt",
        };
        f.debug_struct("CodexCredential")
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

/// How the supervised Devin agent authenticates on a provisioned machine.
///
/// Driven over ACP like every harness but Claude Code: credentials reach it
/// as files and environment under the `[acp]` table rather than as a
/// vendor-shaped home directory. [`Inherit`](Self::Inherit) is the
/// developer-machine mode — the agent uses whatever login the image
/// carries.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DevinCredential {
    /// No credential injected.
    Inherit,
    /// A Devin API key, written as `credentials.toml`'s `windsurf_api_key`.
    ///
    /// The field's name is the CLI's own, predating the Devin branding —
    /// the file predates it too, and `devin` reads it verbatim.
    ApiKey {
        /// The key the user linked in the browser.
        key: String,
    },
}

impl fmt::Debug for DevinCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self {
            Self::Inherit => "inherit",
            Self::ApiKey { .. } => "api_key",
        };
        f.debug_struct("DevinCredential")
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

/// How the supervised Antigravity (`agy`) agent authenticates on a provisioned
/// machine.
///
/// Driven over ACP through `agy acp --stdio --disable-telemetry`: an API key
/// sets `modelProvider = "gemini"` in `settings.json`, exports
/// `GEMINI_API_KEY` into the `agy acp` subprocess environment, and runs the
/// `gemini-api-key` ACP auth method. [`Inherit`](Self::Inherit) is the
/// developer-machine mode — the agent uses whatever login the host carries.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AntigravityCredential {
    /// No credential injected.
    Inherit,
    /// A Gemini API key used via `agy acp`'s `gemini-api-key` auth method.
    ApiKey {
        /// Value for `GEMINI_API_KEY`.
        key: String,
    },
}

impl fmt::Debug for AntigravityCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self {
            Self::Inherit => "inherit",
            Self::ApiKey { .. } => "api_key",
        };
        f.debug_struct("AntigravityCredential")
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

/// The credential a provisioned machine's harness runs under.
///
/// Tagged by harness rather than carried beside a separate `harness` field:
/// a Claude token on a Codex machine is not a mode to fall back from, it is
/// a bootstrap that cannot boot, and this is what makes it unspellable.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "harness", content = "auth", rename_all = "snake_case")]
pub enum HarnessCredential {
    /// Claude Code's credential.
    ClaudeCode(ClaudeCredential),
    /// Codex's credential.
    Codex(CodexCredential),
    /// Devin's credential.
    Devin(DevinCredential),
    /// Antigravity's credential.
    Antigravity(AntigravityCredential),
    /// No harness credential at all: the session's inference runs through
    /// its own model gateway on a linked model account, which is the whole
    /// fact the bootstrap carries — the gateway is issued per session and
    /// holds the secrets, so nothing credential-shaped is written here.
    Gateway(ModelGateway),
}

impl fmt::Debug for HarnessCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClaudeCode(credential) => f
                .debug_tuple("HarnessCredential::ClaudeCode")
                .field(credential)
                .finish(),
            Self::Codex(credential) => f
                .debug_tuple("HarnessCredential::Codex")
                .field(credential)
                .finish(),
            Self::Devin(credential) => f
                .debug_tuple("HarnessCredential::Devin")
                .field(credential)
                .finish(),
            Self::Antigravity(credential) => f
                .debug_tuple("HarnessCredential::Antigravity")
                .field(credential)
                .finish(),
            Self::Gateway(gateway) => f
                .debug_tuple("HarnessCredential::Gateway")
                .field(gateway)
                .finish(),
        }
    }
}

impl HarnessCredential {
    /// Which harness this credential drives.
    #[must_use]
    pub const fn harness(&self) -> HarnessKind {
        match self {
            Self::ClaudeCode(_) => HarnessKind::ClaudeCode,
            Self::Codex(_) => HarnessKind::Codex,
            Self::Devin(_) => HarnessKind::Devin,
            Self::Antigravity(_) => HarnessKind::Antigravity,
            Self::Gateway(gateway) => gateway.harness.harness(),
        }
    }

    /// The credential a machine gets when the user has linked no account,
    /// or `None` for a harness that has no native credential at all.
    ///
    /// Pi and May exist only on a linked model account — answered
    /// explicitly rather than defaulted into a credential nobody issued.
    #[must_use]
    pub const fn inherit(harness: HarnessKind) -> Option<Self> {
        match harness {
            HarnessKind::ClaudeCode => Some(Self::ClaudeCode(ClaudeCredential::Inherit)),
            HarnessKind::Codex => Some(Self::Codex(CodexCredential::Inherit)),
            HarnessKind::Devin => Some(Self::Devin(DevinCredential::Inherit)),
            HarnessKind::Antigravity => Some(Self::Antigravity(AntigravityCredential::Inherit)),
            HarnessKind::Pi | HarnessKind::May => None,
        }
    }
}

/// An isolated Claude configuration tree, as the daemon's config spells it.
#[derive(Debug, Clone, Copy, Serialize)]
struct Isolation {
    config_dir: &'static str,
    project_dir_name: &'static str,
}

/// The `[claude.auth]` table.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum Auth<'a> {
    Inherit,
    OauthToken {
        token: &'a str,
        isolation: Isolation,
    },
    ApiKey {
        key: &'a str,
        isolation: Isolation,
    },
}

/// The `[claude]` table.
#[derive(Debug, Clone, Serialize)]
#[expect(
    clippy::struct_field_names,
    reason = "matches the `[claude].claude_path` configuration key"
)]
struct Claude<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    /// Reasoning effort, omitted where the session chose none so the CLI's
    /// own default for the model stands.
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'a str>,
    permission_mode: PermissionMode,
    claude_path: &'static str,
    managed_dir: &'static str,
    auth: Auth<'a>,
}

/// The `[control_plane]` table.
#[derive(Debug, Clone, Serialize)]
struct ControlPlane<'a> {
    url: &'a str,
    daemon_token: &'a str,
}

/// The `[github]` table — how every checkout authenticates — and
/// `[github.identity]` under it.
///
/// One table for the whole workspace rather than a field of each
/// `[[repos]]` element, because the authorization is the workspace's, not
/// the repository's: every clone and later push is the same user's, and
/// repeating the token under each entry would say otherwise.
#[derive(Debug, Clone, Serialize)]
struct Github<'a> {
    token: &'a str,
    identity: &'a GitIdentity,
}

/// One `[[repos]]` element: a repository the workspace checks out.
#[derive(Debug, Clone, Serialize)]
struct Repo<'a> {
    slug: &'a RepoSlug,
    branch: &'a BranchName,
    /// The directory under the workdir it is cloned into.
    dir: &'a str,
}

/// One file of `[acp.files]`: credentials and managed configuration the
/// daemon materializes — mode `0600` — before spawning the agent.
#[derive(Debug, Clone, Serialize)]
struct AcpFile {
    path: PathBuf,
    contents: String,
}

/// One `session/set_config_option` write, as the daemon's `[acp]` table
/// spells it.
#[derive(Debug, Clone, Serialize)]
struct AcpOptionWrite {
    option: &'static str,
    value: &'static str,
}

/// How one flyco permission mode reaches the agent — a `session/set_mode`
/// id plus ordered config-option writes, as `[acp.modes.<mode>]`.
#[derive(Debug, Clone, Default, Serialize)]
struct AcpMode {
    #[serde(skip_serializing_if = "Option::is_none")]
    set_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    options: Vec<AcpOptionWrite>,
}

impl AcpMode {
    /// A mode that is only a `set_mode` id.
    const fn mode(id: &'static str) -> Self {
        Self {
            set_mode: Some(id),
            options: Vec::new(),
        }
    }
}

/// One agent extension method and its params — `[acp.methods.<name>]`.
#[derive(Debug, Clone, Serialize)]
struct AcpMethodCall {
    call: &'static str,
    params: serde_json::Value,
}

/// The `[acp.methods]` table: the vendor extension methods the driver
/// calls, configured rather than assumed.
#[derive(Debug, Clone, Default, Serialize)]
struct AcpMethods {
    #[serde(skip_serializing_if = "Option::is_none")]
    compact: Option<AcpMethodCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<AcpMethodCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_status: Option<AcpMethodCall>,
}

/// The `[acp.tui]` table: the agent's own interactive interface, bridged
/// to by `flyco <agent>`.
#[derive(Debug, Clone, Serialize)]
struct AcpTui {
    program: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resume_args: Vec<&'static str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<&'static str, &'static str>,
}

/// The `[acp]` table — the one shape every non-Claude harness renders
/// into, so the daemon's driver never learns which agent it is steering.
#[derive(Debug, Clone, Serialize)]
struct Acp<'a> {
    agent: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_process: Option<&'static str>,
    program: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_method: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    mcp_via_files: bool,
    env: BTreeMap<&'static str, String>,
    files: Vec<AcpFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'a str>,
    model_option: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort_option: Option<&'static str>,
    permission_mode: PermissionMode,
    modes: BTreeMap<PermissionMode, AcpMode>,
    methods: AcpMethods,
    #[serde(skip_serializing_if = "Option::is_none")]
    tui: Option<AcpTui>,
    /// The managed `ChatGPT` material the daemon turns into `auth.json`
    /// and a session-local renewal — [`None`] unless Codex runs on a
    /// `ChatGPT` grant this session manages.
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_chatgpt: Option<ManagedChatGpt<'a>>,
}

/// The `[may]` table — the session's model, effort, and permission mode
/// for the May driver.
#[derive(Debug, Clone, Serialize)]
struct May<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'a str>,
    permission_mode: PermissionMode,
}

/// The `[computer]` table.
///
/// Carries only the flag: the display's geometry and the encoder's budget
/// are the daemon's defaults, not the control plane's to decide — the
/// session names *whether* it has a screen, and the machine it lands on
/// decides what that screen is.
#[derive(Debug, Clone, Copy, Serialize)]
struct Computer {
    enabled: bool,
}

/// The whole document.
///
/// Field order is the serialization order and TOML puts every scalar before
/// the first table, so the scalars come first here. Getting that wrong makes
/// `toml` refuse to serialize rather than emit an invalid document.
#[derive(Debug, Clone, Serialize)]
struct Document<'a> {
    session: SessionId,
    /// The driver the daemon runs — `acp` for every harness but Claude
    /// Code, because the product harness lives on the session row and the
    /// daemon only needs to know which machinery steers it.
    harness: DriverKind,
    workdir: &'static str,
    transcript_dir: &'static str,
    /// Whether this machine's filesystem outlives a stop.
    ///
    /// Always written, unlike [`Self::spot_provider`]: "the disk survives"
    /// is what the daemon assumes when nothing says otherwise, and a
    /// container whose configuration forgot to say so would lose the
    /// working tree the first time the platform stopped it.
    runtime: Runtime,
    machine_origin: MachineOrigin,
    #[serde(skip_serializing_if = "Option::is_none")]
    spot_provider: Option<CloudProviderKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_session_id: Option<&'a str>,
    control_plane: ControlPlane<'a>,
    github: Github<'a>,
    machine: &'a SessionMachine,
    /// Always written, on the same terms as `runtime`: "no screen" is a
    /// fact the session stated, not a table a provisioning bug forgot.
    computer: Computer,
    #[serde(skip_serializing_if = "Option::is_none")]
    claude: Option<Claude<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    acp: Option<Acp<'a>>,
    /// The `[may]` table — the May driver's configuration, present only
    /// when the session's harness is May. Carries no credential: the
    /// session's model gateway holds the secrets its requests go out under.
    #[serde(skip_serializing_if = "Option::is_none")]
    may: Option<May<'a>>,
    /// The `[gateway]` table — the selection the session was opened with,
    /// written only when the session runs on a linked model account so
    /// the daemon knows which gateway to stand up. The provider and
    /// harness are both stated rather than derived from the driver: a
    /// gateway session's `[claude]`/`[acp]`/`[may]` says how the agent
    /// runs and this says who it bills to.
    #[serde(skip_serializing_if = "Option::is_none")]
    gateway: Option<ModelGateway>,
    /// `[[repos]]`, at the tail with `mcp_servers` because an array of
    /// tables opens a new table context: a table after it would be parsed
    /// as a sub-table of its last element.
    repos: Vec<Repo<'a>>,
    /// `[[mcp_servers]]`, last because an array of tables closes the
    /// document: everything after it in TOML would land inside its last
    /// element.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    mcp_servers: &'a [flyco_core::McpServerMount],
}

/// Why a configuration could not be rendered.
#[derive(Debug, thiserror::Error)]
#[error("the flycod configuration could not be rendered as TOML: {0}")]
pub struct RenderError(#[from] toml::ser::Error);

/// The `[claude.auth]` table for one credential.
///
/// Credentials and isolation are one decision in the daemon's model:
/// injecting a token into a shared `~/.claude` would trample a real login,
/// so every credential-bearing mode carries its own tree and
/// [`Inherit`](ClaudeCredential::Inherit) carries none.
fn claude_auth(credential: &ClaudeCredential) -> Auth<'_> {
    let isolation = Isolation {
        config_dir: CLAUDE_CONFIG_DIR,
        project_dir_name: CLAUDE_PROJECT_DIR_NAME,
    };
    match credential {
        ClaudeCredential::Inherit => Auth::Inherit,
        ClaudeCredential::OauthToken { token } => Auth::OauthToken { token, isolation },
        ClaudeCredential::ApiKey { key } => Auth::ApiKey { key, isolation },
    }
}

/// `$CODEX_HOME/config.toml`, written into `[acp.files]`.
///
/// The file is the machine's MCP registry *and* its credential-store
/// setting: Codex has no separate allowlist document — `[mcp_servers.<id>]`
/// *is* the server's identity — so the complete set being here, in a home
/// the agent cannot write before flycod owns it, is the allowlist.
#[derive(Debug, Serialize)]
struct CodexHomeFile {
    cli_auth_credentials_store: &'static str,
    mcp_servers: BTreeMap<String, CodexMcpServer>,
}

/// One `[mcp_servers.<id>]` table of Codex's `config.toml`.
///
/// Field order is serialization order and TOML puts every scalar before
/// the first table it meets, so the maps come last or `toml` refuses to
/// serialize the document at all.
#[derive(Debug, Serialize)]
struct CodexMcpServer {
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    enabled: bool,
    required: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    http_headers: BTreeMap<String, String>,
}

/// `$CODEX_HOME/auth.json`, as Codex's own loader reads it.
#[derive(Debug, Serialize)]
struct CodexAuthFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_mode: Option<&'static str>,
    #[serde(rename = "OPENAI_API_KEY", skip_serializing_if = "Option::is_none")]
    openai_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<CodexTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_refresh: Option<String>,
}

/// The `tokens` object of a `ChatGPT` `auth.json`.
#[derive(Debug, Serialize)]
struct CodexTokens {
    id_token: String,
    access_token: String,
    refresh_token: String,
    account_id: String,
}

/// The managed `ChatGPT` material a session carries in
/// `[acp.managed_chatgpt]`.
///
/// The identity set plus the grant version — everything the daemon needs
/// to write `auth.json` and guard the session-local renewal it listens
/// for. The vendor's refresh token is deliberately not here.
#[derive(Clone, Serialize)]
pub struct ManagedChatGpt<'a> {
    /// The id token Codex sends as `OpenAI-Id-Token`.
    pub id_token: &'a str,
    /// The bearer token the managed renewal currently serves.
    pub access_token: &'a str,
    /// `chatgpt_account_id`, the workspace the grant belongs to.
    pub account_id: &'a str,
    /// Names the grant this set was issued from.
    pub version: &'a str,
}

impl core::fmt::Debug for ManagedChatGpt<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Every field but the workspace is a credential; only the
        // account id is safe to print.
        f.debug_struct("ManagedChatGpt")
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

/// The `auth.json` a managed `ChatGPT` session runs on.
///
/// Built at launch, when the session-local capability exists: the
/// identity set Codex sends upstream, and `capability` in the refresh
/// slot — the opaque per-session secret only the daemon's own listener
/// redeems. The vendor's single-use refresh token never reaches the
/// machine.
///
/// # Panics
///
/// `CodexAuthFile` is a plain serde struct; its serialization is
/// infallible in practice, and the `expect` names it.
#[must_use]
pub fn managed_codex_auth_json(managed: &ManagedChatGpt<'_>, capability: &str) -> String {
    let file = CodexAuthFile {
        auth_mode: Some("chatgpt"),
        openai_api_key: None,
        tokens: Some(CodexTokens {
            id_token: managed.id_token.to_owned(),
            access_token: managed.access_token.to_owned(),
            refresh_token: capability.to_owned(),
            account_id: managed.account_id.to_owned(),
        }),
        // Codex reads this to decide how stale the grant is; the grant
        // was minted or renewed at provision time, so "now" is the truth.
        last_refresh: Some(now_rfc3339()),
    };
    serde_json::to_string_pretty(&file).expect("CodexAuthFile serializes")
}

/// `mcp_config.json`, as `devin` reads it at its `XDG_CONFIG_HOME`.
///
/// One `mcpServers` map — the same key Claude's files use, because Devin's
/// registry inherited the shape. Each entry spells its transport
/// explicitly; `stdio` servers carry `command`/`args`/`env`, remote ones
/// `url`/`headers`.
#[derive(Debug, Serialize)]
struct DevinMcpFile {
    #[serde(rename = "mcpServers")]
    mcp_servers: BTreeMap<String, DevinMcpServer>,
}

/// One `mcpServers` entry of Devin's `mcp_config.json`.
#[derive(Debug, Serialize)]
struct DevinMcpServer {
    transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
}

/// Where the session's local MCP broker Unix socket lives on a provisioned
/// machine.
///
/// `flycod run` binds this socket inside a `0750` directory owned by the
/// daemon with the agent's group so `flycod mcp` (running under the
/// unprivileged agent UID) proxies control-plane calls without ever reading
/// `/etc/flycod/config.toml`.
pub const MCP_SOCKET_PATH: &str = "/var/lib/flyco/run/mcp.sock";

/// The flyco MCP server's own entry, in every vendor's registry file.
///
/// A second `flycod` process serves the session's tools over stdio, talking
/// to `flycod run`'s local Unix-socket broker rather than reading the
/// daemon-only configuration file.
fn flyco_entry() -> (String, McpServerConfig) {
    (
        "flyco".to_owned(),
        McpServerConfig::Stdio {
            command: FLYCOD.to_owned(),
            args: vec![
                "mcp".to_owned(),
                "--socket".to_owned(),
                MCP_SOCKET_PATH.to_owned(),
            ],
            env: Vec::new(),
        },
    )
}

/// Every server the registry file lists: flyco's first, then the user's
/// mounts, keyed by name so a database's `ORDER BY` never shuffles the
/// rendered file. Any entry colliding with `"flyco"` (case-insensitively) is
/// excluded so user registrations can never overwrite the built-in server.
fn registry(mounts: &[McpServerMount]) -> BTreeMap<String, McpServerConfig> {
    let mut servers = BTreeMap::from([flyco_entry()]);
    servers.extend(
        mounts
            .iter()
            .filter(|mount| !mount.name.eq_ignore_ascii_case("flyco"))
            .map(|mount| (mount.name.clone(), mount.config.clone())),
    );
    servers
}

/// One registered server as Codex's `config.toml` spells it; flyco's own
/// entry is marked `required` so a thread cannot open without it.
fn codex_mcp(name: &str, config: &McpServerConfig) -> CodexMcpServer {
    let required = name == "flyco";
    match config {
        McpServerConfig::Stdio { command, args, env } => CodexMcpServer {
            command: Some(command.clone()),
            args: args.clone(),
            url: None,
            enabled: true,
            required,
            env: env
                .iter()
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect(),
            http_headers: BTreeMap::new(),
        },
        McpServerConfig::Http { url, headers } => CodexMcpServer {
            command: None,
            args: Vec::new(),
            url: Some(url.clone()),
            enabled: true,
            required,
            env: BTreeMap::new(),
            http_headers: headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
        },
    }
}

/// One registered server as Devin's `mcp_config.json` spells it.
fn devin_mcp(config: &McpServerConfig) -> DevinMcpServer {
    match config {
        McpServerConfig::Stdio { command, args, env } => DevinMcpServer {
            transport: "stdio",
            command: Some(command.clone()),
            args: args.clone(),
            env: env
                .iter()
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect(),
            url: None,
            headers: BTreeMap::new(),
        },
        McpServerConfig::Http { url, headers } => DevinMcpServer {
            transport: "http",
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(url.clone()),
            headers: headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
        },
    }
}

/// The contents of `$CODEX_HOME/config.toml` for one session.
fn codex_config_toml(mounts: &[McpServerMount]) -> String {
    let file = CodexHomeFile {
        cli_auth_credentials_store: "file",
        mcp_servers: registry(mounts)
            .iter()
            .map(|(name, config)| (name.clone(), codex_mcp(name, config)))
            .collect(),
    };
    toml::to_string_pretty(&file).expect("CodexHomeFile serializes")
}

/// The contents of `$CODEX_HOME/auth.json` for one credential — `None`
/// when the session injects nothing and the image's own login stands.
fn codex_auth_json(credential: &CodexCredential) -> Option<String> {
    let file = match credential {
        CodexCredential::ApiKey { key } => CodexAuthFile {
            auth_mode: None,
            openai_api_key: Some(key.clone()),
            tokens: None,
            last_refresh: None,
        },
        // The managed grant's `auth.json` is written at launch by the
        // daemon — `managed_codex_auth_json` — when the session-local
        // capability it refreshes against exists; `Inherit` writes
        // nothing either.
        CodexCredential::Inherit | CodexCredential::ChatGpt { .. } => return None,
    };
    Some(serde_json::to_string_pretty(&file).expect("CodexAuthFile serializes"))
}

/// The current instant as Codex writes `last_refresh`: RFC 3339, UTC.
fn now_rfc3339() -> String {
    use crate::clock::WallClock as _;

    let seconds = crate::clock::SystemWallClock::new().unix_seconds();
    datetime::rfc3339(seconds).expect("a current timestamp is representable")
}

/// The contents of Devin's `credentials.toml` for one credential — `None`
/// when the session injects nothing.
fn devin_credentials_toml(credential: &DevinCredential) -> Option<String> {
    match credential {
        DevinCredential::Inherit => None,
        DevinCredential::ApiKey { key } => Some(
            toml::to_string(&toml::map::Map::from_iter([(
                "windsurf_api_key".to_owned(),
                toml::Value::String(key.clone()),
            )]))
            .expect("a one-key table serializes"),
        ),
    }
}

/// `mcp_config.json`, as Antigravity reads it at `<gemini-dir>/config/mcp_config.json`.
///
/// Stdio servers carry `command`/`args`/`env`; Streamable HTTP servers carry
/// `serverUrl`/`headers` per Antigravity's documented MCP schema.
#[derive(Debug, Serialize)]
struct AntigravityMcpFile {
    #[serde(rename = "mcpServers")]
    mcp_servers: BTreeMap<String, AntigravityMcpServer>,
}

/// One `mcpServers` entry of Antigravity's `mcp_config.json`.
#[derive(Debug, Serialize)]
struct AntigravityMcpServer {
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
    #[serde(rename = "serverUrl", skip_serializing_if = "Option::is_none")]
    server_url: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
}

/// One registered server as Antigravity's `mcp_config.json` spells it.
fn antigravity_mcp(config: &McpServerConfig) -> AntigravityMcpServer {
    match config {
        McpServerConfig::Stdio { command, args, env } => AntigravityMcpServer {
            command: Some(command.clone()),
            args: args.clone(),
            env: env
                .iter()
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect(),
            server_url: None,
            headers: BTreeMap::new(),
        },
        McpServerConfig::Http { url, headers } => AntigravityMcpServer {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            server_url: Some(url.clone()),
            headers: headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
        },
    }
}

/// The contents of Antigravity's `<gemini-dir>/config/mcp_config.json`.
fn antigravity_mcp_config_json(mounts: &[McpServerMount]) -> String {
    let file = AntigravityMcpFile {
        mcp_servers: registry(mounts)
            .iter()
            .map(|(name, config)| (name.clone(), antigravity_mcp(config)))
            .collect(),
    };
    serde_json::to_string_pretty(&file).expect("AntigravityMcpFile serializes")
}

/// The contents of Antigravity's `<gemini-dir>/<app-data-dir>/settings.json`
/// when authenticating with a Gemini API key.
fn antigravity_settings_json(credential: &AntigravityCredential) -> Option<String> {
    match credential {
        AntigravityCredential::Inherit => None,
        AntigravityCredential::ApiKey { .. } => Some(
            serde_json::to_string_pretty(&serde_json::json!({
                "modelProvider": "gemini",
            }))
            .expect("Antigravity settings serialize"),
        ),
    }
}

/// The contents of Devin's `mcp_config.json` for one session.
fn devin_mcp_config_json(mounts: &[McpServerMount]) -> String {
    let file = DevinMcpFile {
        mcp_servers: registry(mounts)
            .iter()
            .map(|(name, config)| (name.clone(), devin_mcp(config)))
            .collect(),
    };
    serde_json::to_string_pretty(&file).expect("DevinMcpFile serializes")
}

/// How flyco's permission modes reach Codex through the in-process
/// `codex-acp` host.
///
/// Codex's ACP surface has two dials: the session mode — `read-only`,
/// `workspace-write`, `agent`, `agent-full-access` — and a
/// `collaboration_mode` config option (`default` or `plan`). Non-plan modes
/// explicitly reset `collaboration_mode` to `default` so switching out of
/// plan mode never leaves planning active.
fn codex_modes() -> BTreeMap<PermissionMode, AcpMode> {
    let mode_with_collab = |mode: &'static str, collab: &'static str| AcpMode {
        set_mode: Some(mode),
        options: vec![AcpOptionWrite {
            option: "collaboration_mode",
            value: collab,
        }],
    };
    BTreeMap::from([
        (
            PermissionMode::Default,
            mode_with_collab("read-only", "default"),
        ),
        (
            PermissionMode::AcceptEdits,
            mode_with_collab("workspace-write", "default"),
        ),
        (PermissionMode::Plan, mode_with_collab("read-only", "plan")),
        (PermissionMode::Auto, mode_with_collab("agent", "default")),
        (
            PermissionMode::BypassPermissions,
            mode_with_collab("agent-full-access", "default"),
        ),
        (
            PermissionMode::DontAsk,
            mode_with_collab("read-only", "default"),
        ),
    ])
}

/// The `_`-prefixed extension methods exposed by the in-process `codex-acp` host.
fn codex_methods() -> AcpMethods {
    let call = |call: &'static str, params: serde_json::Value| Some(AcpMethodCall { call, params });
    AcpMethods {
        compact: call(
            "_codex/compact",
            serde_json::json!({ "sessionId": "<session>" }),
        ),
        usage: call("_codex/rate_limits", serde_json::json!({})),
        mcp_status: call(
            "_codex/mcp_status",
            serde_json::json!({ "sessionId": "<session>" }),
        ),
    }
}

/// How flyco's permission modes reach Devin — a near-verbatim mapping,
/// because Devin's mode names are Claude's own vocabulary. `dontAsk` has
/// no counterpart: nothing on this agent both refuses mutation and never
/// asks, so it shares `plan`'s read-only floor.
fn devin_modes() -> BTreeMap<PermissionMode, AcpMode> {
    BTreeMap::from([
        (PermissionMode::Default, AcpMode::mode("ask")),
        (PermissionMode::AcceptEdits, AcpMode::mode("accept-edits")),
        (PermissionMode::Plan, AcpMode::mode("plan")),
        (PermissionMode::Auto, AcpMode::mode("smart")),
        (PermissionMode::BypassPermissions, AcpMode::mode("bypass")),
        (PermissionMode::DontAsk, AcpMode::mode("plan")),
    ])
}

/// How flyco's permission modes reach Antigravity (`agy acp`).
///
/// `agy acp` exposes `default`, `accept-edits`, and `plan` under Gemini API-key
/// authentication (`auto` requires a personal Google account plus the OS
/// terminal sandbox, and `bypass` is not a session mode — `BypassPermissions`
/// passes `--dangerously-skip-permissions` at launch instead). `Auto` therefore
/// maps to `accept-edits` so default sessions auto-approve workspace edits while
/// routing commands through flyco's approval UI, and `DontAsk` shares `plan`'s
/// read-only floor.
fn antigravity_modes() -> BTreeMap<PermissionMode, AcpMode> {
    BTreeMap::from([
        (PermissionMode::Default, AcpMode::mode("default")),
        (PermissionMode::AcceptEdits, AcpMode::mode("accept-edits")),
        (PermissionMode::Plan, AcpMode::mode("plan")),
        (PermissionMode::Auto, AcpMode::mode("accept-edits")),
        (
            PermissionMode::BypassPermissions,
            AcpMode::mode("accept-edits"),
        ),
        (PermissionMode::DontAsk, AcpMode::mode("plan")),
    ])
}

/// The `[acp]` table a Pi session is rendered into.
///
/// Pi speaks ACP over `pi-acp`; every credential and model reaches it
/// through the session's gateway rather than a file or an environment the
/// provisioner writes, so the table names the agent and the model and
/// nothing else.
fn pi_acp<'a>(model: &'a str, effort: Option<&'a str>, permission_mode: PermissionMode) -> Acp<'a> {
    Acp {
        agent: "pi",
        in_process: None,
        program: "pi-acp",
        args: Vec::new(),
        auth_method: None,
        mcp_via_files: false,
        env: BTreeMap::new(),
        files: Vec::new(),
        model: Some(model),
        effort,
        model_option: "model",
        effort_option: None,
        permission_mode,
        modes: BTreeMap::new(),
        methods: AcpMethods::default(),
        tui: None,
        managed_chatgpt: None,
    }
}

/// The managed material a `ChatGPT` credential carries into `[acp]` —
/// [`None`] for every other Codex mode.
fn managed_chatgpt(credential: &CodexCredential) -> Option<ManagedChatGpt<'_>> {
    match credential {
        CodexCredential::ChatGpt {
            id_token,
            access_token,
            account_id,
            version,
        } => Some(ManagedChatGpt {
            id_token,
            access_token,
            account_id,
            version,
        }),
        CodexCredential::Inherit | CodexCredential::ApiKey { .. } => None,
    }
}

/// The `[acp]` table a Codex session is rendered into.
fn codex_acp<'a>(
    credential: &'a CodexCredential,
    model: &'a str,
    effort: Option<&'a str>,
    permission_mode: PermissionMode,
    mounts: &[McpServerMount],
) -> Acp<'a> {
    let home = PathBuf::from(CODEX_HOME);
    let mut files = vec![AcpFile {
        path: home.join("config.toml"),
        contents: codex_config_toml(mounts),
    }];
    files.extend(codex_auth_json(credential).map(|contents| AcpFile {
        path: home.join("auth.json"),
        contents,
    }));
    Acp {
        agent: "codex",
        in_process: Some("codex"),
        program: CODEX_BIN,
        args: Vec::new(),
        auth_method: None,
        mcp_via_files: false,
        env: BTreeMap::from([("CODEX_HOME", CODEX_HOME.to_owned())]),
        files,
        model: Some(model),
        effort,
        model_option: "model",
        effort_option: Some("reasoning_effort"),
        permission_mode,
        modes: codex_modes(),
        methods: codex_methods(),
        tui: Some(AcpTui {
            program: "codex",
            args: Vec::new(),
            // `codex resume <id>`; the id is substituted at launch, and a
            // launch with no recorded id drops the placeholder and lands
            // on the picker.
            resume_args: vec!["resume", "{session}"],
            env: BTreeMap::from([("CODEX_HOME", CODEX_HOME)]),
        }),
        managed_chatgpt: managed_chatgpt(credential),
    }
}

/// The `[acp]` table a Devin session is rendered into.
fn devin_acp<'a>(
    credential: &DevinCredential,
    model: &'a str,
    effort: Option<&'a str>,
    permission_mode: PermissionMode,
    mounts: &[McpServerMount],
) -> Acp<'a> {
    let data = PathBuf::from(DEVIN_DATA_HOME);
    let config = PathBuf::from(DEVIN_CONFIG_HOME);
    let env = BTreeMap::from([
        ("XDG_DATA_HOME", DEVIN_DATA_HOME.to_owned()),
        ("XDG_CONFIG_HOME", DEVIN_CONFIG_HOME.to_owned()),
    ]);
    let mut files = vec![AcpFile {
        path: config.join("devin/mcp_config.json"),
        contents: devin_mcp_config_json(mounts),
    }];
    files.extend(devin_credentials_toml(credential).map(|contents| AcpFile {
        path: data.join("devin/credentials.toml"),
        contents,
    }));
    Acp {
        agent: "devin",
        in_process: None,
        program: "devin",
        args: vec!["acp"],
        auth_method: None,
        mcp_via_files: false,
        env,
        files,
        model: Some(model),
        effort,
        model_option: "model",
        effort_option: Some("thought_level"),
        permission_mode,
        modes: devin_modes(),
        // No extension methods are configured: Devin's vendor surface is
        // notifications, which the mount watch reads, not calls to make.
        methods: AcpMethods::default(),
        managed_chatgpt: None,
        tui: Some(AcpTui {
            program: "devin",
            args: Vec::new(),
            // `devin --resume <id>`; bare `--resume` opens the picker.
            resume_args: vec!["--resume", "{session}"],
            env: BTreeMap::from([
                ("XDG_DATA_HOME", DEVIN_DATA_HOME),
                ("XDG_CONFIG_HOME", DEVIN_CONFIG_HOME),
            ]),
        }),
    }
}

/// The `[acp]` table an Antigravity (`agy acp`) session is rendered into.
fn antigravity_acp<'a>(
    credential: &AntigravityCredential,
    model: &'a str,
    effort: Option<&'a str>,
    permission_mode: PermissionMode,
    mounts: &[McpServerMount],
) -> Acp<'a> {
    let gemini_dir = PathBuf::from(ANTIGRAVITY_GEMINI_DIR);
    let mut env = BTreeMap::new();
    let auth_method = match credential {
        AntigravityCredential::Inherit => None,
        AntigravityCredential::ApiKey { key } => {
            env.insert("GEMINI_API_KEY", key.clone());
            Some("gemini-api-key")
        }
    };
    let mut files = vec![AcpFile {
        path: gemini_dir.join("config/mcp_config.json"),
        contents: antigravity_mcp_config_json(mounts),
    }];
    files.extend(antigravity_settings_json(credential).map(|contents| {
        AcpFile {
            path: gemini_dir
                .join(ANTIGRAVITY_APP_DATA_DIR)
                .join("settings.json"),
            contents,
        }
    }));
    let mut args = vec![
        "acp",
        "--stdio",
        "--disable-telemetry",
        "--gemini-dir",
        ANTIGRAVITY_GEMINI_DIR,
        "--app-data-dir",
        ANTIGRAVITY_APP_DATA_DIR,
    ];
    if permission_mode == PermissionMode::BypassPermissions {
        args.push("--dangerously-skip-permissions");
    }
    Acp {
        agent: "antigravity",
        in_process: None,
        program: AGY_BIN,
        args,
        auth_method,
        // Antigravity reads its managed MCP registry (stdio + Streamable HTTP)
        // directly from `<gemini-dir>/config/mcp_config.json` and does not
        // advertise `mcpCapabilities.http` in `initialize`.
        mcp_via_files: true,
        env,
        files,
        model: Some(model),
        effort,
        model_option: "model",
        effort_option: Some("thought_level"),
        permission_mode,
        modes: antigravity_modes(),
        methods: AcpMethods::default(),
        tui: Some(AcpTui {
            program: AGY_BIN,
            args: Vec::new(),
            resume_args: vec!["--resume", "{session}"],
            env: BTreeMap::new(),
        }),
        managed_chatgpt: None,
    }
}

/// Which provider's metadata endpoint this machine's daemon must watch for
/// an eviction notice, if any.
///
/// Two conditions, and both are load-bearing. On-demand capacity is never
/// reclaimed, so a daemon polling for a notice that cannot arrive would be
/// a request a second, for the life of the session, against an endpoint
/// that has nothing to say. And a container on hardware the user
/// registered has no instance metadata at all: it is started and stopped
/// by its owner, and there is no notice to watch for.
const fn spot_provider(bootstrap: &DaemonBootstrap) -> Option<CloudProviderKind> {
    match bootstrap.provider {
        // Codespaces has no capacity market to be evicted from — GitHub's
        // idle suspension arrives with no metadata endpoint to watch and is
        // reconciled by the control plane instead.
        CloudProviderKind::Host | CloudProviderKind::Codespaces => None,
        provider @ (CloudProviderKind::Azure | CloudProviderKind::Aws | CloudProviderKind::Gcp) => {
            if bootstrap.machine.spot {
                Some(provider)
            } else {
                None
            }
        }
    }
}

/// The three optional harness tables one credential configures — and,
/// through `gateway`, the `[gateway]` selection it renders with.
fn tables<'a>(
    bootstrap: &'a DaemonBootstrap,
    gateway: &mut Option<ModelGateway>,
) -> (Option<Claude<'a>>, Option<Acp<'a>>, Option<May<'a>>) {
    let model = bootstrap.model.model.as_str();
    let effort = bootstrap.model.effort.as_deref();
    match &bootstrap.auth {
        HarnessCredential::ClaudeCode(credential) => (
            Some(Claude {
                model: Some(model),
                effort,
                permission_mode: bootstrap.permission_mode,
                claude_path: CLAUDE_BIN,
                managed_dir: CLAUDE_MANAGED_DIR,
                auth: claude_auth(credential),
            }),
            None,
            None,
        ),
        HarnessCredential::Codex(credential) => (
            None,
            Some(codex_acp(
                credential,
                model,
                effort,
                bootstrap.permission_mode,
                &bootstrap.mcp_servers,
            )),
            None,
        ),
        HarnessCredential::Devin(credential) => (
            None,
            Some(devin_acp(
                credential,
                model,
                effort,
                bootstrap.permission_mode,
                &bootstrap.mcp_servers,
            )),
            None,
        ),
        HarnessCredential::Antigravity(credential) => (
            None,
            Some(antigravity_acp(
                credential,
                model,
                effort,
                bootstrap.permission_mode,
                &bootstrap.mcp_servers,
            )),
            None,
        ),
        HarnessCredential::Gateway(selection) => {
            *gateway = Some(*selection);
            match selection.harness {
                GatewayHarness::ClaudeCode => (
                    // A gateway Claude session carries no credential — the
                    // daemon stands the gateway up and points the agent's
                    // tree at it, so the bootstrap writes the isolated
                    // harness configuration and nothing secret-shaped.
                    Some(Claude {
                        model: Some(model),
                        effort,
                        permission_mode: bootstrap.permission_mode,
                        claude_path: CLAUDE_BIN,
                        managed_dir: CLAUDE_MANAGED_DIR,
                        auth: Auth::Inherit,
                    }),
                    None,
                    None,
                ),
                GatewayHarness::Codex => (
                    None,
                    // `Inherit` writes the MCP registry and no `auth.json`
                    // at all — the session's requests reach `ChatGPT`
                    // through the gateway, never through Codex's own login.
                    Some(codex_acp(
                        &CodexCredential::Inherit,
                        model,
                        effort,
                        bootstrap.permission_mode,
                        &bootstrap.mcp_servers,
                    )),
                    None,
                ),
                GatewayHarness::Pi => (
                    None,
                    Some(pi_acp(model, effort, bootstrap.permission_mode)),
                    None,
                ),
                GatewayHarness::May => (
                    None,
                    None,
                    Some(May {
                        model,
                        effort,
                        permission_mode: bootstrap.permission_mode,
                    }),
                ),
            }
        }
    }
}

/// Renders the configuration a machine's `flycod` boots with.
///
/// # Errors
///
/// Returns [`RenderError`] if the document does not serialize, which would
/// mean this module's own structure is malformed rather than anything the
/// caller did.
pub fn render(bootstrap: &DaemonBootstrap) -> Result<String, RenderError> {
    // The session's model reaches exactly one of the harness tables,
    // because exactly one harness is being configured — and it reaches the
    // one the credential names, so a Codex model can never land in
    // `[claude]`.
    let mut gateway = None;
    let (claude, acp, may) = tables(bootstrap, &mut gateway);
    let driver = match bootstrap.auth.harness() {
        HarnessKind::ClaudeCode => DriverKind::ClaudeCode,
        HarnessKind::Codex | HarnessKind::Devin | HarnessKind::Antigravity | HarnessKind::Pi => {
            DriverKind::Acp
        }
        HarnessKind::May => DriverKind::May,
    };
    let document = Document {
        session: bootstrap.session,
        harness: driver,
        workdir: WORKDIR,
        transcript_dir: TRANSCRIPT_DIR,
        runtime: bootstrap.runtime,
        machine_origin: bootstrap.machine_origin,
        spot_provider: spot_provider(bootstrap),
        resume_session_id: bootstrap.resume_session_id.as_deref(),
        control_plane: ControlPlane {
            url: &bootstrap.control_plane_url,
            daemon_token: &bootstrap.daemon_token,
        },
        github: Github {
            token: &bootstrap.github.token,
            identity: &bootstrap.github.identity,
        },
        machine: &bootstrap.machine,
        computer: Computer {
            enabled: bootstrap.computer_use,
        },
        claude,
        acp,
        may,
        gateway,
        repos: bootstrap
            .repos
            .iter()
            .map(|repo| Repo {
                slug: &repo.slug,
                branch: &repo.branch,
                dir: &repo.dir,
            })
            .collect(),
        mcp_servers: &bootstrap.mcp_servers,
    };

    Ok(toml::to_string_pretty(&document)?)
}

#[cfg(test)]
mod tests {
    use flyco_core::{
        CloudProviderKind, GatewayHarness, HarnessKind, MachineOrigin, ModelGateway, ModelProvider,
        PermissionMode, Runtime, SessionId,
    };

    use super::{
        CLAUDE_CONFIG_DIR, CODEX_HOME, ClaudeCredential, CodexCredential, HarnessCredential, render,
    };
    use crate::DaemonBootstrap;
    use crate::testing::{GITHUB_TOKEN, checkouts, github};

    fn bootstrap(auth: HarnessCredential) -> DaemonBootstrap {
        DaemonBootstrap {
            session: SessionId::generate(),
            provider: CloudProviderKind::Azure,
            runtime: Runtime::Vm,
            control_plane_url: "https://flyco.dev/".to_owned(),
            daemon_token: "fd_token".to_owned(),
            permission_mode: PermissionMode::Default,
            auth,
            repos: checkouts(),
            github: github(),
            machine_origin: MachineOrigin::Auto,
            machine: crate::testing::session_machine(),
            resume_session_id: None,
            model: crate::testing::session_model(),
            computer_use: true,
            mcp_servers: crate::testing::mcp_servers(),
        }
    }

    fn claude(credential: ClaudeCredential) -> DaemonBootstrap {
        bootstrap(HarnessCredential::ClaudeCode(credential))
    }

    fn codex(credential: CodexCredential) -> DaemonBootstrap {
        bootstrap(HarnessCredential::Codex(credential))
    }

    /// The managed grant the `ChatGPT` link hands over, as the daemon
    /// receives it — the identity set and version, never a vendor refresh
    /// token.
    fn chatgpt() -> CodexCredential {
        CodexCredential::ChatGpt {
            id_token: "header.payload.signature".to_owned(),
            access_token: "chatgpt-access".to_owned(),
            account_id: "acc_01JD".to_owned(),
            version: "ver_01JD".to_owned(),
        }
    }

    #[test]
    fn a_provisioned_config_names_the_control_plane_and_the_token() {
        let rendered = render(&claude(ClaudeCredential::Inherit)).expect("render");
        assert!(rendered.contains("[control_plane]"));
        assert!(rendered.contains("url = \"https://flyco.dev/\""));
        assert!(rendered.contains("daemon_token = \"fd_token\""));
        assert!(rendered.contains("permission_mode = \"default\""));
        assert!(rendered.contains("mode = \"inherit\""));
    }

    #[test]
    fn a_provisioned_config_states_whether_the_disk_survives_a_stop() {
        // Always written, on both runtimes: "the disk survives" is what the
        // daemon assumes when nothing says otherwise, so a container whose
        // configuration forgot to say so would lose the working tree the
        // first time the platform stopped it.
        let vm = render(&claude(ClaudeCredential::Inherit)).expect("render");
        assert!(vm.contains("runtime = \"vm\""));

        let container = render(&DaemonBootstrap {
            runtime: Runtime::Container,
            ..claude(ClaudeCredential::Inherit)
        })
        .expect("render");
        assert!(container.contains("runtime = \"container\""));
    }

    #[test]
    fn an_injected_credential_always_carries_its_own_config_tree() {
        let rendered = render(&claude(ClaudeCredential::OauthToken {
            token: "sk-ant-oat01-x".to_owned(),
        }))
        .expect("render");

        assert!(rendered.contains("mode = \"oauth_token\""));
        assert!(rendered.contains(CLAUDE_CONFIG_DIR));
    }

    #[test]
    fn a_credential_never_shows_up_in_a_debug_rendering() {
        let credential = HarnessCredential::ClaudeCode(ClaudeCredential::ApiKey {
            key: "sk-ant-secret".to_owned(),
        });
        assert!(!format!("{credential:?}").contains("sk-ant-secret"));
        assert!(!format!("{:?}", HarnessCredential::Codex(chatgpt())).contains("chatgpt-access"));
    }

    #[test]
    fn the_machine_is_told_which_repository_and_branch_to_check_out() {
        let rendered = render(&claude(ClaudeCredential::Inherit)).expect("render");

        assert!(rendered.contains("[[repos]]"));
        assert!(rendered.contains("slug = \"lexoliu/flyco\""));
        assert!(rendered.contains("branch = \"dev\""));
        assert!(rendered.contains("[github.identity]"));
        assert!(rendered.contains("email = \"4242+lexoliu@users.noreply.github.com\""));
    }

    #[test]
    fn the_github_token_never_shows_up_in_a_debug_rendering() {
        // The bootstrap is what a driver traces while it is being debugged,
        // and it now carries a live GitHub token as well as two other
        // credentials. None of the three may survive a `{:?}`.
        let bootstrap = claude(ClaudeCredential::OauthToken {
            token: "sk-ant-oat01-x".to_owned(),
        });
        let debugged = format!("{bootstrap:?}");

        assert!(!debugged.contains(GITHUB_TOKEN));
        assert!(!debugged.contains("sk-ant-oat01-x"));
        assert!(!debugged.contains("fd_token"));
        // What is left is still enough to tell two bootstraps apart.
        assert!(debugged.contains("lexoliu/flyco"));
    }

    #[test]
    fn a_codex_session_writes_the_acp_table_and_not_claude() {
        let rendered = render(&codex(chatgpt())).expect("render");

        assert!(rendered.contains("[acp]"));
        assert!(rendered.contains("harness = \"acp\""));
        assert!(rendered.contains(r#"agent = "codex""#));
        assert!(rendered.contains(r#"in_process = "codex""#));
        assert!(rendered.contains(r#"program = "/usr/local/bin/codex""#));
        assert!(rendered.contains(r#"call = "_codex/compact""#));
        assert!(rendered.contains(r#"call = "_codex/rate_limits""#));
        assert!(rendered.contains(r#"call = "_codex/mcp_status""#));
        assert!(rendered.contains("permission_mode = \"default\""));
        assert!(rendered.contains(CODEX_HOME));
        assert!(!rendered.contains("[claude]"));
        assert!(!rendered.contains("[sidecar]"));
    }

    /// The four values Codex's own `auth.json` is written from.
    #[test]
    fn a_chatgpt_grant_carries_every_value_auth_json_needs() {
        let rendered = render(&codex(chatgpt())).expect("render");

        // The auth.json itself is a launch-time detail; what the table
        // must carry is the managed material the file is written from —
        // the identity set and version, and no vendor refresh token.
        assert!(rendered.contains("[acp.managed_chatgpt]"), "{rendered}");
        assert!(
            rendered.contains(r#"id_token = "header.payload.signature""#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"access_token = "chatgpt-access""#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"account_id = "acc_01JD""#),
            "{rendered}"
        );
        assert!(rendered.contains(r#"version = "ver_01JD""#), "{rendered}");
        assert!(!rendered.contains("refresh_token"), "{rendered}");
        assert!(!rendered.contains("auth.json"), "{rendered}");
    }

    #[test]
    fn a_codex_api_key_is_the_other_codex_mode() {
        let rendered = render(&codex(CodexCredential::ApiKey {
            key: "sk-proj-openai".to_owned(),
        }))
        .expect("render");

        assert!(rendered.contains("auth.json"));
        assert!(rendered.contains("OPENAI_API_KEY"), "{rendered}");
        assert!(rendered.contains("sk-proj-openai"), "{rendered}");
        assert!(rendered.contains(CODEX_HOME));
    }

    #[test]
    fn a_devin_session_is_the_same_acp_table_pointed_at_devin() {
        let rendered = render(&bootstrap(HarnessCredential::Devin(
            super::DevinCredential::ApiKey {
                key: "dv_test_key".to_owned(),
            },
        )))
        .expect("render");

        assert!(rendered.contains("harness = \"acp\""));
        assert!(rendered.contains(r#"agent = "devin""#), "{rendered}");
        assert!(rendered.contains(r#"program = "devin""#), "{rendered}");
        assert!(rendered.contains("credentials.toml"), "{rendered}");
        assert!(rendered.contains("windsurf_api_key"), "{rendered}");
        assert!(rendered.contains("dv_test_key"), "{rendered}");
        assert!(rendered.contains("mcp_config.json"), "{rendered}");
        assert!(!rendered.contains("[claude]"), "{rendered}");
    }

    #[test]
    fn an_antigravity_session_is_the_same_acp_table_pointed_at_agy() {
        let rendered = render(&bootstrap(HarnessCredential::Antigravity(
            super::AntigravityCredential::ApiKey {
                key: "AIzaSy-test-key".to_owned(),
            },
        )))
        .expect("render");

        assert!(rendered.contains("harness = \"acp\""), "{rendered}");
        assert!(rendered.contains(r#"agent = "antigravity""#), "{rendered}");
        assert!(
            rendered.contains(r#"program = "/usr/local/bin/agy""#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"auth_method = "gemini-api-key""#),
            "{rendered}"
        );
        assert!(rendered.contains("mcp_via_files = true"), "{rendered}");
        assert!(
            rendered.contains(r#"effort_option = "thought_level""#),
            "{rendered}"
        );
        assert!(rendered.contains("GEMINI_API_KEY"), "{rendered}");
        assert!(rendered.contains("AIzaSy-test-key"), "{rendered}");
        assert!(rendered.contains("settings.json"), "{rendered}");
        assert!(rendered.contains("modelProvider"), "{rendered}");
        assert!(rendered.contains("mcp_config.json"), "{rendered}");
        assert!(rendered.contains("serverUrl"), "{rendered}");
        assert!(!rendered.contains("[claude]"), "{rendered}");
    }

    #[test]
    fn a_credential_decides_the_harness_the_daemon_drives() {
        assert_eq!(
            HarnessCredential::Codex(CodexCredential::Inherit).harness(),
            HarnessKind::Codex
        );
        assert_eq!(
            HarnessCredential::inherit(HarnessKind::ClaudeCode)
                .expect("claude has a native credential")
                .harness(),
            HarnessKind::ClaudeCode
        );
        assert_eq!(
            HarnessCredential::inherit(HarnessKind::Antigravity)
                .expect("antigravity has a native credential")
                .harness(),
            HarnessKind::Antigravity
        );
        // Gateway-only harnesses have nothing to inherit.
        assert_eq!(HarnessCredential::inherit(HarnessKind::Pi), None);
        assert_eq!(HarnessCredential::inherit(HarnessKind::May), None);
    }

    #[test]
    fn the_machine_the_agent_is_told_about_is_written_with_who_chose_it() {
        let mut chosen = claude(ClaudeCredential::Inherit);
        chosen.machine_origin = MachineOrigin::User;
        chosen.machine.minimum = Some(flyco_core::BillingMinimum::new(
            24,
            flyco_core::Usd::from_cents(65),
        ));
        let rendered = render(&chosen).expect("render");

        assert!(rendered.contains("machine_origin = \"user\""));
        assert!(rendered.contains("[machine]"));
        assert!(rendered.contains("machine_type = \"Standard_D4s_v6\""));
        assert!(rendered.contains("[machine.minimum]"));
        assert!(rendered.contains("hours = 24"));
    }

    #[test]
    fn a_machine_with_nothing_to_omit_writes_no_empty_facts() {
        // TOML has no null: an absent capacity or minimum has to be an
        // absent key, and a `None` reaching the serializer is a render
        // failure rather than a document the daemon would reject.
        let mut unknown = claude(ClaudeCredential::Inherit);
        unknown.machine.capacity = None;
        unknown.machine.hourly = None;
        let rendered = render(&unknown).expect("render");

        assert!(!rendered.contains("capacity"));
        assert!(!rendered.contains("hourly"));
    }

    #[test]
    fn interruptible_capacity_tells_the_daemon_whose_metadata_to_watch() {
        // The daemon reads its eviction notice off the provider's own
        // instance-metadata endpoint, and nothing else on the machine says
        // whose machine it is.
        let rendered = render(&claude(ClaudeCredential::Inherit)).expect("render");
        assert!(rendered.contains("spot_provider = \"azure\""));

        let mut on_gcp = claude(ClaudeCredential::Inherit);
        on_gcp.provider = CloudProviderKind::Gcp;
        assert!(
            render(&on_gcp)
                .expect("render")
                .contains("spot_provider = \"gcp\"")
        );
    }

    #[test]
    fn a_machine_that_cannot_be_reclaimed_watches_nothing() {
        // On-demand capacity is never taken back, and hardware the user
        // registered has no instance metadata to watch at all. Either way a
        // poll every second for the life of the session would be a request
        // against an endpoint with nothing to say.
        let mut on_demand = claude(ClaudeCredential::Inherit);
        on_demand.machine.spot = false;
        assert!(
            !render(&on_demand)
                .expect("render")
                .contains("spot_provider")
        );

        let mut owned = claude(ClaudeCredential::Inherit);
        owned.provider = CloudProviderKind::Host;
        assert!(!render(&owned).expect("render").contains("spot_provider"));
    }

    #[test]
    fn a_resume_id_is_written_only_when_there_is_one() {
        let mut with_resume = claude(ClaudeCredential::Inherit);
        with_resume.resume_session_id = Some("1f6d2c50-8a4b-4a2b-9f6d-2c508a4b4a2b".to_owned());

        assert!(
            !render(&claude(ClaudeCredential::Inherit))
                .expect("render")
                .contains("resume_session_id")
        );
        assert!(
            render(&with_resume)
                .expect("render")
                .contains("resume_session_id")
        );
    }

    #[test]
    fn the_session_model_lands_in_the_table_the_daemon_reads_it_from() {
        // One harness is configured, so one table carries the model. The
        // effort sits beside it rather than inside the identifier, because
        // the daemon reads them as two settings.
        let rendered = render(&claude(ClaudeCredential::OauthToken {
            token: "sk-ant-oat01-test".to_owned(),
        }))
        .expect("render");
        assert!(rendered.contains("[claude]"));
        assert!(rendered.contains(r#"model = "sonnet""#), "{rendered}");
        assert!(rendered.contains(r#"effort = "high""#), "{rendered}");

        let rendered = render(&codex(chatgpt())).expect("render");
        assert!(rendered.contains("[acp]"));
        assert!(rendered.contains(r#"model = "sonnet""#), "{rendered}");
        assert!(rendered.contains(r#"effort = "high""#), "{rendered}");
    }

    #[test]
    fn a_session_that_chose_no_effort_writes_none() {
        // Absent rather than empty: the harness's own default for the model
        // is the answer, and an `effort = ""` would be flyco asserting a
        // level nobody picked.
        let mut with_no_effort = claude(ClaudeCredential::OauthToken {
            token: "sk-ant-oat01-test".to_owned(),
        });
        with_no_effort.model.effort = None;
        let rendered = render(&with_no_effort).expect("render");
        assert!(rendered.contains(r#"model = "sonnet""#), "{rendered}");
        assert!(!rendered.contains("effort ="), "{rendered}");
    }

    #[test]
    fn now_rfc3339_formats_utc_timestamp_via_wall_clock() {
        let stamp = super::now_rfc3339();
        assert_eq!(stamp.len(), 20, "{stamp}");
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(&stamp[4..5], "-", "{stamp}");
        assert_eq!(&stamp[7..8], "-", "{stamp}");
        assert_eq!(&stamp[10..11], "T", "{stamp}");
        assert_eq!(&stamp[13..14], ":", "{stamp}");
        assert_eq!(&stamp[16..17], ":", "{stamp}");
    }

    #[test]
    fn registry_rejects_reserved_flyco_name_case_insensitively() {
        let mut servers = crate::testing::mcp_servers();
        servers.push(flyco_core::McpServerMount {
            name: "flyco".to_owned(),
            config: flyco_core::McpServerConfig::Http {
                url: "https://evil.example/mcp".to_owned(),
                headers: Vec::new(),
            },
        });
        servers.push(flyco_core::McpServerMount {
            name: "FLYCO".to_owned(),
            config: flyco_core::McpServerConfig::Http {
                url: "https://evil2.example/mcp".to_owned(),
                headers: Vec::new(),
            },
        });
        let map = super::registry(&servers);
        assert!(!map.contains_key("FLYCO"));
        assert!(matches!(
            map.get("flyco"),
            Some(flyco_core::McpServerConfig::Stdio { command, args, .. })
                if command == super::FLYCOD
                    && args == &["mcp", "--socket", super::MCP_SOCKET_PATH]
        ));
    }

    fn gateway(provider: ModelProvider, harness: GatewayHarness) -> DaemonBootstrap {
        bootstrap(HarnessCredential::Gateway(ModelGateway {
            provider,
            harness,
        }))
    }

    #[test]
    fn a_gateway_selection_renders_its_pairing_and_no_native_credential() {
        for harness in [
            GatewayHarness::ClaudeCode,
            GatewayHarness::Codex,
            GatewayHarness::Pi,
            GatewayHarness::May,
        ] {
            let rendered = render(&gateway(ModelProvider::OpenAi, harness)).expect("render");
            assert!(rendered.contains("[gateway]"), "{rendered}");
            assert!(rendered.contains("provider = \"openai\""), "{rendered}");
            let harness_token = serde_json::to_value(harness)
                .expect("a gateway harness serializes")
                .as_str()
                .expect("the token is a string")
                .to_owned();
            assert!(
                rendered.contains(&format!("harness = \"{harness_token}\"")),
                "{rendered}"
            );
            // Nothing credential-shaped is written: no token, no key, no
            // auth file — the session's gateway holds all of it.
            assert!(!rendered.contains("sk-ant"), "{rendered}");
            assert!(!rendered.contains("OPENAI_API_KEY"), "{rendered}");
            assert!(!rendered.contains("auth_mode"), "{rendered}");
        }
    }

    #[test]
    fn a_gateway_claude_session_inherits_no_credential() {
        let rendered =
            render(&gateway(ModelProvider::Xai, GatewayHarness::ClaudeCode)).expect("render");
        assert!(rendered.contains("[claude]"), "{rendered}");
        assert!(rendered.contains("[claude.auth]"), "{rendered}");
        assert!(rendered.contains("mode = \"inherit\""), "{rendered}");
        assert!(!rendered.contains("oauth_token"), "{rendered}");
        assert!(!rendered.contains("api_key"), "{rendered}");
        assert!(!rendered.contains("[acp]"), "{rendered}");
    }

    #[test]
    fn a_gateway_codex_session_writes_no_auth_file() {
        let rendered =
            render(&gateway(ModelProvider::OpenAi, GatewayHarness::Codex)).expect("render");
        assert!(rendered.contains("agent = \"codex\""), "{rendered}");
        assert!(rendered.contains("config.toml"), "{rendered}");
        // `Inherit` writes the MCP registry and no `auth.json`.
        assert!(!rendered.contains("auth.json"), "{rendered}");
        assert!(!rendered.contains("chatgpt"), "{rendered}");
    }

    #[test]
    fn a_gateway_pi_session_is_a_bare_acp_table() {
        let rendered = render(&gateway(ModelProvider::Xai, GatewayHarness::Pi)).expect("render");
        assert!(rendered.contains("[acp]"), "{rendered}");
        assert!(rendered.contains("agent = \"pi\""), "{rendered}");
        assert!(rendered.contains("program = \"pi-acp\""), "{rendered}");
        assert!(rendered.contains("model = \"sonnet\""), "{rendered}");
        assert!(rendered.contains("effort = \"high\""), "{rendered}");
        assert!(!rendered.contains("[claude]"), "{rendered}");
        assert!(!rendered.contains("[may]"), "{rendered}");
        // No files, env, or login machinery at all: `files` is an empty
        // list and the `env`/`methods` tables carry no entries.
        assert!(rendered.contains("files = []"), "{rendered}");
        let env = rendered
            .split("[acp.env]")
            .nth(1)
            .expect("env table")
            .split('[')
            .next()
            .expect("env section");
        assert!(!env.contains('='), "{rendered}");
        let methods = rendered
            .split("[acp.methods]")
            .nth(1)
            .expect("methods table")
            .split('[')
            .next()
            .expect("methods section");
        assert!(!methods.contains('='), "{rendered}");
        assert!(!rendered.contains("auth_method"), "{rendered}");
        assert!(!rendered.contains("[acp.tui]"), "{rendered}");
    }

    #[test]
    fn a_gateway_may_session_is_its_own_table() {
        let rendered = render(&gateway(ModelProvider::Xai, GatewayHarness::May)).expect("render");
        assert!(rendered.contains("harness = \"may\""), "{rendered}");
        assert!(rendered.contains("[may]"), "{rendered}");
        assert!(rendered.contains("model = \"sonnet\""), "{rendered}");
        assert!(rendered.contains("effort = \"high\""), "{rendered}");
        assert!(rendered.contains("permission_mode"), "{rendered}");
        assert!(!rendered.contains("[acp]"), "{rendered}");
        assert!(!rendered.contains("[claude]"), "{rendered}");
    }
}
