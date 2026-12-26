//! Linking harness and model accounts from the terminal (`/link`).
//!
//! One flow per vendor: `ChatGPT`, Grok and Codex sign in with a device
//! code the user approves on the vendor's page while a background task
//! polls; Claude and Devin show an authorize URL and take the pasted code
//! back through the composer; Antigravity is a pasted Gemini API key. The
//! halves that redeem a grant never leave the control plane — the CLI
//! carries attempt ids and pasted codes, exactly like the browser does.

use flyco_core::{
    ClaudeOauthAttemptId, CodexOauthStart, CompleteClaudeOauth, CompleteDevinOauth,
    DevinOauthAttemptId, HarnessAccountView, HarnessCredentialInput, HarnessKind,
    LinkHarnessAccount, ModelAccountView, ModelOauthStart, ModelProvider,
};
use tokio::sync::mpsc;

use crate::client::Api;
use crate::tui::app::BgResult;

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
    /// Codex's own credential — the `ChatGPT` device-code flow.
    Codex,
    /// Devin's own credential — the OAuth manual-code flow.
    Devin,
    /// Antigravity's own credential — a pasted Gemini API key.
    Antigravity,
    /// A `ChatGPT` subscription used through the model gateway.
    ChatGpt,
    /// A Grok subscription used through the model gateway.
    Grok,
}

impl LinkTarget {
    /// Every target in picker order.
    pub const ALL: [Self; 6] = [
        Self::Claude,
        Self::Codex,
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
            Self::Codex => "Codex",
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
            Self::Codex => "codex",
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
            "codex" => Some(Self::Codex),
            "devin" => Some(Self::Devin),
            "agy" | "antigravity" | "gemini" => Some(Self::Antigravity),
            "chatgpt" | "openai" => Some(Self::ChatGpt),
            "grok" | "xai" => Some(Self::Grok),
            _ => None,
        }
    }
}

/// A link flow waiting on the user's paste in the composer.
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

/// Starts the sign-in for `target`, reporting back through `tx`.
///
/// Device-code targets answer with [`BgResult::LinkDeviceStarted`] and then
/// poll themselves to completion; paste targets answer
/// [`BgResult::LinkManualStarted`] and wait for the composer.
pub(crate) fn start(api: &Api, target: LinkTarget, tx: mpsc::UnboundedSender<BgResult>) {
    let api = api.clone();
    tokio::spawn(async move {
        match target {
            LinkTarget::Codex => {
                let result = api
                    .post::<serde_json::Value, CodexOauthStart>(
                        "/v1/harness-accounts/codex/oauth/start",
                        &serde_json::json!({}),
                    )
                    .await;
                match result {
                    Ok(started) => {
                        let _ = tx.send(BgResult::LinkDeviceStarted {
                            target,
                            user_code: started.user_code.clone(),
                            verification_url: started.verification_url.clone(),
                        });
                        poll_codex(api, started, target, tx).await;
                    }
                    Err(error) => {
                        let _ = tx.send(BgResult::LinkFinished {
                            target,
                            result: Err(error),
                        });
                    }
                }
            }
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
            let _ = tx.send(BgResult::LinkDeviceStarted {
                target,
                user_code: started.user_code.clone(),
                verification_url,
            });
            poll_model(api, started, target, tx).await;
        }
        Err(error) => {
            let _ = tx.send(BgResult::LinkFinished {
                target,
                result: Err(error),
            });
        }
    }
}

/// Polls a Codex device authorization until it is approved or expires.
///
/// `OpenAI` keeps one alive for fifteen minutes; the loop's cadence is the
/// interval the vendor stated, never faster.
async fn poll_codex(
    api: Api,
    started: CodexOauthStart,
    target: LinkTarget,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    let path = format!("/v1/harness-accounts/codex/oauth/{}", started.attempt_id);
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_mins(15);
    let result = loop {
        tokio::time::sleep(tokio::time::Duration::from_secs(
            started.interval_seconds.max(2),
        ))
        .await;
        match api.get::<serde_json::Value>(&path).await {
            Ok(body) if body.get("harness").is_some() => {
                break Ok(body
                    .get("label")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Codex")
                    .to_owned());
            }
            Ok(_) => {
                if tokio::time::Instant::now() >= deadline {
                    break Err(crate::Failure::problem(
                        crate::Exit::Problem,
                        "the sign-in expired — run /link codex again",
                    ));
                }
            }
            Err(error) => break Err(error),
        }
    };
    let _ = tx.send(BgResult::LinkFinished { target, result });
}

/// Polls a model-account device authorization until approval or expiry,
/// the same shape as [`poll_codex`] with the model-accounts route.
async fn poll_model(
    api: Api,
    started: ModelOauthStart,
    target: LinkTarget,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    let path = format!("/v1/model-accounts/oauth/{}", started.attempt_id);
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_mins(15);
    let result = loop {
        tokio::time::sleep(tokio::time::Duration::from_secs(
            started.interval_seconds.max(2),
        ))
        .await;
        match api.get::<serde_json::Value>(&path).await {
            Ok(body) if body.get("provider").is_some() => {
                break Ok(body
                    .get("label")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("model account")
                    .to_owned());
            }
            Ok(_) => {
                if tokio::time::Instant::now() >= deadline {
                    break Err(crate::Failure::problem(
                        crate::Exit::Problem,
                        format!(
                            "the sign-in expired — run /link {} again",
                            target.label().to_ascii_lowercase()
                        ),
                    ));
                }
            }
            Err(error) => break Err(error),
        }
    };
    let _ = tx.send(BgResult::LinkFinished { target, result });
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
        LinkTarget::Codex => Some(HarnessKind::Codex),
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
