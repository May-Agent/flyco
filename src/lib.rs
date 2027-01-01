//! flyco's terminal client library.
//!
//! Two surfaces share this crate:
//!
//! * **The human path** (`flyco claude`, `flyco codex`, `flyco devin`,
//!   `flyco antigravity`, `flyco resume`) provisions or resumes a session and
//!   attaches the local terminal directly to the control-plane ACP/SSE
//!   conversation interface.
//! * **The agent path** (`flyco session …`, `flyco run`, the discovery
//!   commands) is a faithful projection of the control-plane REST API —
//!   JSON-first, non-interactive, and versioned by `/v1` rather than by
//!   anything this binary invents.
//!
//! Both ride REST for commands and one SSE stream (`GET /v1/events`) for
//! push. There is no WebSocket anywhere in the system.

pub mod cli;
pub mod client;
pub mod creds;
pub mod follow;
pub mod local_sessions;
pub mod out;
pub mod pick;
pub mod tui;

pub mod auth;
pub mod discover;
pub mod handoff;
pub mod human;
pub mod run;
pub mod session;

/// The process exit code, the whole of the contract's second half.
///
/// Codes 7–10 are the ones a `wait`/`run` reports its ending with: they
/// are outcomes, not failures, and scripts switch on them. [`Exit::Remote`]
/// carries a remote command's own status through — `exec` is `ssh`-shaped,
/// so its answer is the code the command chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// The command did what was asked, or a `wait`/`run` matched a
    /// condition that is not an ending.
    Ok,
    /// The command line itself was wrong. `clap` reports usage itself;
    /// this is for inputs it accepted that the semantics rejected.
    Usage,
    /// No credential, a refused credential, or a denied approval of one.
    Auth,
    /// The named thing is not there, or the request conflicts with what
    /// is there (404/409).
    NotFoundOrConflict,
    /// The control plane answered with a problem document.
    Problem,
    /// The request never produced an answer: transport, timeout, a stream
    /// that dropped.
    Transport,
    /// A `run`/`wait` ended because an approval is waiting.
    ApprovalPending,
    /// A `run`/`wait` ended because the session paused.
    Paused,
    /// A `run`/`wait` ended because the session failed or stopped.
    Failed,
    /// The caller's `--timeout` elapsed.
    Timeout,
    /// A remote command's own exit status, passed through verbatim —
    /// `session exec` is `ssh`-shaped, and its answer is the code the
    /// command chose, even one that collides with this list.
    Remote(u8),
}

impl Exit {
    /// The process exit code.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Usage => 2,
            Self::Auth => 3,
            Self::NotFoundOrConflict => 4,
            Self::Problem => 5,
            Self::Transport => 6,
            Self::ApprovalPending => 7,
            Self::Paused => 8,
            Self::Failed => 9,
            Self::Timeout => 10,
            Self::Remote(code) => code,
        }
    }
}

/// A command's refusal: text for stderr and the code to exit with.
///
/// The text is either a sentence this CLI composed, or the control
/// plane's `application/problem+json` document verbatim — agents read the
/// document, humans read whichever it is.
#[derive(Debug, thiserror::Error)]
#[error("{text}")]
pub struct Failure {
    /// The code the process exits with.
    pub code: Exit,
    /// What goes to stderr.
    pub text: String,
    /// The wait the control plane named, when the failure is a `429`
    /// carrying `Retry-After` — how long a caller may choose to sleep
    /// before asking again.
    pub retry_after: Option<core::time::Duration>,
    /// Whether retrying the request or stream connect may succeed (`5xx`,
    /// transport, I/O, or timeout).
    transient: bool,
    /// Whether the control plane refused with `request-budget-exhausted` or
    /// `row-budget-exhausted`, which must stop immediately without retrying.
    budget_exhausted: bool,
    /// The HTTP status a refused request carried, for callers that decide
    /// by the code the control plane actually answered rather than the
    /// problem text. `None` for usage and transport failures.
    pub(crate) status: Option<u16>,
}

impl Failure {
    /// A usage error: the flag that is missing or malformed, named.
    pub fn usage(text: impl Into<String>) -> Self {
        Self {
            code: Exit::Usage,
            text: text.into(),
            retry_after: None,
            transient: false,
            budget_exhausted: false,
            status: None,
        }
    }

    /// A refusal by the control plane, carrying its problem document.
    pub fn problem(code: Exit, text: impl Into<String>) -> Self {
        Self::refused(code, text, None)
    }

    /// A refusal that may have named a wait: the `Retry-After` a `429`
    /// carried, when it carried one. `None` is [`Failure::problem`].
    pub fn refused(
        code: Exit,
        text: impl Into<String>,
        retry_after: Option<core::time::Duration>,
    ) -> Self {
        Self {
            code,
            text: text.into(),
            retry_after,
            transient: false,
            budget_exhausted: false,
            status: None,
        }
    }

    /// A transport-level failure: no answer arrived at all.
    pub fn transport(text: impl Into<String>) -> Self {
        Self {
            code: Exit::Transport,
            text: text.into(),
            retry_after: None,
            transient: true,
            budget_exhausted: false,
            status: None,
        }
    }

    #[must_use]
    pub(crate) const fn with_transient(mut self, transient: bool) -> Self {
        self.transient = transient;
        self
    }

    #[must_use]
    pub(crate) const fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    #[must_use]
    pub(crate) const fn with_budget_exhausted(mut self, budget_exhausted: bool) -> Self {
        self.budget_exhausted = budget_exhausted;
        self
    }

    #[must_use]
    pub(crate) const fn is_transient(&self) -> bool {
        self.transient
    }

    #[must_use]
    pub(crate) const fn is_budget_exhausted(&self) -> bool {
        self.budget_exhausted
    }
}

/// The control plane's own root, when the environment does not override it.
///
/// Which deployment that is depends on who the binary is for. A binary
/// someone compiled themselves talks to the dev deployment — the only
/// control plane that exists today — because it is developers who build
/// from source. A release-plz prebuilt is the binary end users install,
/// and end users get production: the release build sets
/// `FLYCO_RELEASE_API_URL` in its environment, and the constant becomes
/// what the variable names.
pub const DEFAULT_API_URL: &str = match option_env!("FLYCO_RELEASE_API_URL") {
    Some(url) => url,
    None => "https://dev.flyco.dev",
};

/// Environment variable that points the CLI at another control plane.
pub const API_URL_ENV: &str = "FLYCO_API_URL";

/// Environment variable carrying an `fk_` API key, overriding the
/// credentials file. The headless half of the auth contract.
pub const TOKEN_ENV: &str = "FLYCO_TOKEN";

/// A command's result: a value to render, or a failure to report.
pub type Outcome<T> = Result<T, Failure>;
