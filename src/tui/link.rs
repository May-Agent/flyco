//! Linking harness and model accounts from the terminal (`/link`).
//!
//! One flow per vendor: `ChatGPT` and Grok sign in with a device code the
//! user approves on the vendor's page while a background task polls;
//! Claude and Devin show an authorize URL and take the pasted code back
//! through a private field; Antigravity is a pasted Gemini API key. There is
//! no Codex target — `ChatGPT` *is* Codex's sign-in, one link for the
//! native driver and the gateways alike. The halves that redeem a grant
//! never leave the control plane — the CLI carries attempt ids and pasted
//! codes, exactly like the browser does.

use flyco_core::{
    ClaudeOauthAttemptId, CompleteClaudeOauth, CompleteDevinOauth, DevinOauthAttemptId,
    HarnessAccountView, HarnessCredentialInput, HarnessKind, LinkHarnessAccount, ModelAccountView,
    ModelOauthPending, ModelOauthStart, ModelProvider,
};
use tokio::sync::{mpsc, oneshot};

use crate::client::Api;
use crate::tui::app::BgResult;
use crate::tui::input::Composer;

/// Something `/link` can connect.
///
/// A harness's own credential, or a harness-independent model subscription.
/// Pi and May have no native credential, so they are not here — a gateway
/// model account is what drives them, and linking one is a model target
/// below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkTarget {
    /// Claude Code's own credential — the subscription OAuth flow.
    Claude,
    /// Devin's own credential — the OAuth manual-code flow.
    Devin,
    /// Antigravity's own credential — a pasted Gemini API key.
    Antigravity,
    /// A `ChatGPT` subscription — Codex's native credential and the model
    /// gateways' alike. The one link, not one per consumer.
    ChatGpt,
    /// A Grok subscription used through the model gateway.
    Grok,
}

impl LinkTarget {
    /// Every target in picker order.
    pub const ALL: [Self; 5] = [
        Self::Claude,
        Self::Devin,
        Self::Antigravity,
        Self::ChatGpt,
        Self::Grok,
    ];

    /// What the target is called in the interface.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Devin => "Devin",
            Self::Antigravity => "Antigravity",
            Self::ChatGpt => "ChatGPT",
            Self::Grok => "Grok",
        }
    }

    /// How the target is named in a `/link` argument.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Devin => "devin",
            Self::Antigravity => "agy",
            Self::ChatGpt => "chatgpt",
            Self::Grok => "grok",
        }
    }

    /// The model-provider path segment for a model target, `None` for a
    /// harness credential.
    #[must_use]
    pub const fn model_provider(self) -> Option<&'static str> {
        match self {
            Self::ChatGpt => Some("openai"),
            Self::Grok => Some("xai"),
            _ => None,
        }
    }

    /// Parses a `/link` argument into a target.
    #[must_use]
    pub fn parse(args: &str) -> Option<Self> {
        match args.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude_code" | "claude-code" => Some(Self::Claude),
            "chatgpt" | "openai" => Some(Self::ChatGpt),
            "devin" => Some(Self::Devin),
            "agy" | "antigravity" | "gemini" => Some(Self::Antigravity),
            "grok" | "xai" => Some(Self::Grok),
            _ => None,
        }
    }
}

/// A link flow waiting on a private paste.
#[derive(Debug, Clone)]
pub enum LinkCapture {
    /// Claude's authorize page showed a code; the next composer line redeems it.
    ClaudeCode {
        /// The attempt the paste belongs to.
        attempt_id: ClaudeOauthAttemptId,
    },
    /// Devin's authorize page showed a code; the next composer line redeems it.
    DevinCode {
        /// The attempt the paste belongs to.
        attempt_id: DevinOauthAttemptId,
    },
    /// Antigravity has no sign-in flow; the next composer line is the key itself.
    AntigravityKey,
}

/// The prompt owns the device poll's lifetime or the isolated paste field.
pub(super) enum SignIn {
    Starting,
    Device {
        attempt: flyco_core::ModelOauthAttemptId,
        target: LinkTarget,
        code: String,
        url: String,
        _cancel: oneshot::Sender<()>,
    },
    Manual {
        capture: LinkCapture,
        url: String,
        input: Composer,
    },
    Redeeming,
    Finished(String),
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignIn(private)")
    }
}

/// Starts the sign-in for `target`, reporting back through `tx`.
///
/// Device-code targets answer with [`BgResult::LinkDeviceStarted`] and then
/// poll themselves to completion; paste targets answer
/// [`BgResult::LinkManualStarted`] and wait for the private field.
pub(crate) fn start(api: &Api, target: LinkTarget, tx: mpsc::UnboundedSender<BgResult>) {
    let api = api.clone();
    tokio::spawn(async move {
        match target {
            LinkTarget::ChatGpt => start_model(api, "openai", target, tx).await,
            LinkTarget::Grok => start_model(api, "xai", target, tx).await,
            LinkTarget::Claude => {
                let result = api
                    .post::<serde_json::Value, flyco_core::ClaudeOauthStart>(
                        "/v1/harness-accounts/claude/oauth/start",
                        &serde_json::json!({}),
                    )
                    .await;
                let _ = tx.send(BgResult::LinkManualStarted {
                    target,
                    result: result.map(|started| {
                        (
                            started.authorize_url,
                            LinkCapture::ClaudeCode {
                                attempt_id: started.attempt_id,
                            },
                        )
                    }),
                });
            }
            LinkTarget::Devin => {
                let result = api
                    .post::<serde_json::Value, flyco_core::DevinOauthStart>(
                        "/v1/harness-accounts/devin/oauth/start",
                        &serde_json::json!({}),
                    )
                    .await;
                let _ = tx.send(BgResult::LinkManualStarted {
                    target,
                    result: result.map(|started| {
                        (
                            started.authorize_url,
                            LinkCapture::DevinCode {
                                attempt_id: started.attempt_id,
                            },
                        )
                    }),
                });
            }
            LinkTarget::Antigravity => {
                let _ = tx.send(BgResult::LinkManualStarted {
                    target,
                    result: Ok((String::new(), LinkCapture::AntigravityKey)),
                });
            }
        }
    });
}

/// Redeems one pasted line against a waiting capture.
pub(crate) fn complete(
    api: &Api,
    capture: LinkCapture,
    paste: String,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    let api = api.clone();
    tokio::spawn(async move {
        match capture {
            LinkCapture::ClaudeCode { attempt_id } => {
                let result = api
                    .post::<CompleteClaudeOauth, HarnessAccountView>(
                        "/v1/harness-accounts/claude/oauth/complete",
                        &CompleteClaudeOauth {
                            attempt_id,
                            code: paste,
                        },
                    )
                    .await
                    .map(|view| view.label);
                let _ = tx.send(BgResult::LinkFinished {
                    attempt: None,
                    target: LinkTarget::Claude,
                    result,
                });
            }
            LinkCapture::DevinCode { attempt_id } => {
                let result = api
                    .post::<CompleteDevinOauth, HarnessAccountView>(
                        "/v1/harness-accounts/devin/oauth/complete",
                        &CompleteDevinOauth {
                            attempt_id,
                            code: paste,
                        },
                    )
                    .await
                    .map(|view| view.label);
                let _ = tx.send(BgResult::LinkFinished {
                    attempt: None,
                    target: LinkTarget::Devin,
                    result,
                });
            }
            LinkCapture::AntigravityKey => {
                let result = api
                    .post::<LinkHarnessAccount, HarnessAccountView>(
                        "/v1/harness-accounts",
                        &LinkHarnessAccount {
                            label: Some("Gemini API key".to_owned()),
                            credential: HarnessCredentialInput::AntigravityApiKey { key: paste },
                        },
                    )
                    .await
                    .map(|view| view.label);
                let _ = tx.send(BgResult::LinkFinished {
                    attempt: None,
                    target: LinkTarget::Antigravity,
                    result,
                });
            }
        }
    });
}

/// Starts a model-account device sign-in and reports it like [`start`]
/// does for the harness flows.
async fn start_model(
    api: Api,
    provider: &str,
    target: LinkTarget,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    let result = api
        .post::<serde_json::Value, ModelOauthStart>(
            &format!("/v1/model-accounts/{provider}/oauth/start"),
            &serde_json::json!({}),
        )
        .await;
    match result {
        Ok(started) => {
            let verification_url = started
                .verification_url_complete
                .clone()
                .unwrap_or_else(|| started.verification_url.clone());
            let (cancel, cancelled) = oneshot::channel();
            let _ = tx.send(BgResult::LinkDeviceStarted {
                attempt: started.attempt_id,
                target,
                user_code: started.user_code.clone(),
                verification_url,
                cancel,
            });
            tokio::select! {
                () = poll_model(api, started, target, tx) => {}
                _ = cancelled => {}
            }
        }
        Err(error) => {
            let _ = tx.send(BgResult::LinkFinished {
                attempt: None,
                target,
                result: Err(error),
            });
        }
    }
}

/// The two answers a model-account poll returns: the linked account once
/// approval lands, or a pending marker until it does. Anything else fails
/// the flow rather than looping on an unreadable body.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ModelPoll {
    Linked(ModelAccountView),
    Waiting(ModelOauthPending),
}

/// Polls a model-account device authorization until approval or expiry.
///
/// The cadence is the interval the vendor states — updated as each answer
/// revises it and never under two seconds — and the whole loop, sleeps
/// and requests alike, is bound to the attempt's own deadline: an expired
/// sign-in stops in place rather than oversleeping into a dead attempt.
async fn poll_model(
    api: Api,
    started: ModelOauthStart,
    target: LinkTarget,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    let path = format!("/v1/model-accounts/oauth/{}", started.attempt_id);
    let now_unix = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    };
    let deadline = tokio::time::Instant::now()
        + tokio::time::Duration::from_secs(started.expires_at_unix.saturating_sub(now_unix()));
    let result = tokio::time::timeout_at(deadline, async {
        let mut interval = started.interval_seconds;
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(interval.max(2))).await;
            match api.get::<ModelPoll>(&path).await {
                Ok(ModelPoll::Linked(view)) => break Ok(view.label),
                Ok(ModelPoll::Waiting(ModelOauthPending::Pending { interval_seconds })) => {
                    interval = interval_seconds;
                }
                Err(error) => break Err(error),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(crate::Failure::problem(
            crate::Exit::Problem,
            format!(
                "the sign-in expired — run /link {} again",
                target.label().to_ascii_lowercase()
            ),
        ))
    });
    let _ = tx.send(BgResult::LinkFinished {
        attempt: Some(started.attempt_id),
        target,
        result,
    });
}

/// Whether `view` is the account behind `target`.
#[must_use]
pub fn is_linked(
    target: LinkTarget,
    harness_accounts: &[HarnessAccountView],
    model_accounts: &[ModelAccountView],
) -> Option<String> {
    let harness = match target {
        LinkTarget::Claude => Some(HarnessKind::ClaudeCode),
        LinkTarget::Devin => Some(HarnessKind::Devin),
        LinkTarget::Antigravity => Some(HarnessKind::Antigravity),
        LinkTarget::ChatGpt | LinkTarget::Grok => None,
    };
    if let Some(harness) = harness {
        return harness_accounts
            .iter()
            .find(|a| a.harness == harness)
            .map(|a| a.label.clone());
    }
    let provider = match target.model_provider() {
        Some("xai") => ModelProvider::Xai,
        _ => ModelProvider::OpenAi,
    };
    model_accounts
        .iter()
        .find(|a| a.provider == provider)
        .map(|a| a.label.clone())
}
