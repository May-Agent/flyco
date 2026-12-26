//! Harness accounts (Claude Code, Codex, Devin, and Antigravity), plus observed LLM usage.
//!
//! Credentials enter through an authenticated JSON request — or through the
//! Claude OAuth flow in [`crate::claude_oauth`], which ends in the same
//! [`link`] — are encoded with their authentication mode, and are sealed
//! before D1 sees them. No response type contains the credential. A user has
//! one credential per harness; linking that harness again replaces it
//! through the database's `(user_id, harness)` uniqueness invariant.
//!
//! # A credential that expires
//!
//! The one expiring mode left here is the Claude subscription grant — the
//! `ChatGPT` grant is a [`crate::model_accounts`] record now, and a Codex
//! row that points at one is a *projection*: `model_account_id` set,
//! `credential_enc` `NULL`. Projections are refreshed where they are used
//! exactly like the modes below — [`credential`] is the one place a sealed
//! credential is opened for a session — except the open resolves through
//! the account the reference names. A cron pass would have to guess which
//! accounts matter; this one refreshes exactly the accounts that are about
//! to run something.

use flyco_core::{
    CurrentUser, HarnessAccountId, HarnessAccountView, HarnessCredentialInput, HarnessKind,
    LinkHarnessAccount, LlmUsageView, ModelAccountId, ModelOption, PlanUsage, SessionState, UserId,
    builtin_models,
};
use flyco_provider::{
    AntigravityCredential, ClaudeCredential, CodexCredential, DevinCredential, HarnessCredential,
};
use serde::{Deserialize, Serialize};
use skyzen::routing::{CreateRouteNode, Params, Route, RouteNode, Routes as _};
use skyzen::sql;
use skyzen::utils::{Json, State};
use skyzen_services::{BatchStatement, Db};

use crate::anthropic::{AnthropicError, ClaudeOauth as _, TokenRequest, TokenSet};
use crate::clock::now_unix;
use crate::config::ApiConfig;
use crate::devin::DevinApi as _;
use crate::error::ApiError;
use crate::extract::path_id;
use crate::observations;
use crate::problem::Outcome;
use crate::respond::{Created, NoContent};
use crate::sessions;
use crate::vendors::Vendors;

/// How close to its end an access token is refreshed before it is used.
///
/// Thirty minutes, because what happens after this call is a provision: a
/// machine takes minutes to boot and then runs a turn on the token it was
/// given. Handing over a credential that expires during that is the same
/// failure as handing over none.
pub const REFRESH_WINDOW_SECONDS: u64 = 30 * 60;

/// What `harness_accounts.credential_enc` holds, unsealed.
///
/// Tagged `mode`, and the two long-lived modes are spelled exactly as
/// [`ClaudeCredential`] spells them, because that is what the column has
/// always held. The OAuth grant is the shape that could not be stored as a
/// daemon credential: the daemon is handed a bearer token, while the
/// control plane has to keep the refresh token and the expiry that make the
/// next bearer token possible.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StoredCredential {
    /// A long-lived Claude subscription token from `claude setup-token`.
    OauthToken {
        /// The access token the daemon provisions as `.credentials.json`.
        token: String,
    },
    /// An Anthropic, `OpenAI`, Devin, or Gemini API key.
    ApiKey {
        /// Value for `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, Devin's
        /// `windsurf_api_key`, or `GEMINI_API_KEY`.
        key: String,
    },
    /// A Claude subscription grant from the browser OAuth flow.
    ClaudeOauth {
        /// The bearer token a machine provisions as `.credentials.json`,
        /// until it expires.
        access_token: String,
        /// Redeemed for the next pair.
        refresh_token: String,
        /// When [`access_token`](Self::ClaudeOauth::access_token) stops
        /// working, seconds since the Unix epoch.
        expires_at_unix: u64,
    },
}

/// A `ChatGPT` grant is *not* a stored mode: it lives in
/// [`crate::model_accounts`], and the Codex row that runs on it carries a
/// `model_account_id` reference instead of ciphertext.
impl core::fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mode = match self {
            Self::OauthToken { .. } => "oauth_token",
            Self::ApiKey { .. } => "api_key",
            Self::ClaudeOauth { .. } => "claude_oauth",
        };
        f.debug_struct("StoredCredential")
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

impl StoredCredential {
    /// The grant a Claude token exchange just produced.
    #[must_use]
    pub fn from_tokens(tokens: &TokenSet, now: u64) -> Self {
        Self::ClaudeOauth {
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            expires_at_unix: tokens.expires_at_unix(now),
        }
    }

    /// When this credential stops working, if the vendor states a lifetime.
    #[must_use]
    pub const fn expires_at_unix(&self) -> Option<u64> {
        match self {
            Self::OauthToken { .. } | Self::ApiKey { .. } => None,
            Self::ClaudeOauth {
                expires_at_unix, ..
            } => Some(*expires_at_unix),
        }
    }

    /// Whether this credential can authenticate `harness`.
    ///
    /// An API key suits either — the column has always held both — but a
    /// subscription grant belongs to exactly one vendor, and one on the
    /// other vendor's row is a corrupt record rather than a mode to try.
    const fn suits(&self, harness: HarnessKind) -> bool {
        match (self, harness) {
            // The false arm covers Pi and May for every credential shape:
            // a gateway-only harness has no native credential any key or
            // grant could be.
            (Self::ApiKey { .. }, HarnessKind::Pi | HarnessKind::May)
            | (
                Self::OauthToken { .. } | Self::ClaudeOauth { .. },
                HarnessKind::Codex
                | HarnessKind::Devin
                | HarnessKind::Antigravity
                | HarnessKind::Pi
                | HarnessKind::May,
            ) => false,
            (Self::ApiKey { .. }, _)
            | (Self::OauthToken { .. } | Self::ClaudeOauth { .. }, HarnessKind::ClaudeCode) => true,
        }
    }

    /// The credential a machine's `flycod` is provisioned with.
    ///
    /// A Claude OAuth grant becomes the bearer token the setup-token path
    /// already hands over, so the daemon has one Claude mode rather than
    /// two.
    ///
    /// `harness` decides only the API-key case, which is the one mode both
    /// harnesses share; every other mode names its own vendor, and
    /// [`suits`](Self::suits) has already refused the pairs that disagree.
    fn into_daemon_credential(self, harness: HarnessKind) -> HarnessCredential {
        match (self, harness) {
            (Self::OauthToken { token }, _) => {
                HarnessCredential::ClaudeCode(ClaudeCredential::OauthToken { token })
            }
            (Self::ClaudeOauth { access_token, .. }, _) => {
                HarnessCredential::ClaudeCode(ClaudeCredential::OauthToken {
                    token: access_token,
                })
            }
            (Self::ApiKey { key }, HarnessKind::ClaudeCode) => {
                HarnessCredential::ClaudeCode(ClaudeCredential::ApiKey { key })
            }
            (Self::ApiKey { key }, HarnessKind::Codex) => {
                HarnessCredential::Codex(CodexCredential::ApiKey { key })
            }
            (Self::ApiKey { key }, HarnessKind::Devin) => {
                HarnessCredential::Devin(DevinCredential::ApiKey { key })
            }
            (Self::ApiKey { key }, HarnessKind::Antigravity) => {
                HarnessCredential::Antigravity(AntigravityCredential::ApiKey { key })
            }
            (_, HarnessKind::Pi | HarnessKind::May) => {
                // A gateway-only harness stores no credential — `suits`
                // has already refused every pairing that could land here.
                unreachable!("a gateway harness carries no stored credential")
            }
        }
    }
}

/// Browser-visible account columns. The sealed credential is never selected.
#[derive(Debug, skyzen::FromRow)]
struct HarnessAccountRow {
    id: HarnessAccountId,
    harness: HarnessKind,
    label: String,
    linked_at_unix: u64,
    expires_at_unix: Option<u64>,
    /// The model list this account's last session reported, as JSON.
    ///
    /// `NULL` until one has, which is what [`builtin_models`] answers for.
    models_json: Option<String>,
    /// The model account this row projects, when it is a reference rather
    /// than a credential of its own.
    model_account_id: Option<ModelAccountId>,
}

impl HarnessAccountRow {
    /// The row as the browser reads it, with the plan just read from the
    /// vendor.
    ///
    /// The model list fails rather than falling back to the built-in one
    /// when the stored JSON will not parse: the two states are opposite
    /// facts. No stored list means nothing has reported yet and the
    /// built-in one is the honest answer; a stored list that does not
    /// parse means flyco wrote something it cannot read back, and
    /// answering the second with the first would hide the bug behind a
    /// picker that quietly showed the wrong models.
    fn view(self, usage: PlanUsage) -> Result<HarnessAccountView, ApiError> {
        Ok(HarnessAccountView {
            id: self.id,
            harness: self.harness,
            label: self.label,
            linked_at_unix: self.linked_at_unix,
            expires_at_unix: self.expires_at_unix,
            model_account_id: self.model_account_id,
            models: parse_models(self.harness, self.models_json.as_deref())?,
            usage,
        })
    }
}

/// The models an account offers: the stored list, or the built-in one.
fn parse_models(harness: HarnessKind, stored: Option<&str>) -> Result<Vec<ModelOption>, ApiError> {
    stored.map_or_else(
        || Ok(builtin_models(harness)),
        |stored| {
            serde_json::from_str(stored).map_err(|_| {
                ApiError::CorruptRecord("a stored harness model list could not be decoded")
            })
        },
    )
}

/// The models a session on the caller's account for `harness` may run on.
///
/// What `POST /v1/sessions` validates a requested model against, and what
/// it resolves a request that named none to. The account's own reported
/// list where one exists, because the harness build a machine runs is the
/// only authority on what it accepts.
///
/// # Errors
///
/// Returns [`ApiError`] if the database fails or the stored list is
/// malformed.
pub async fn models(
    db: &Db,
    user: UserId,
    harness: HarnessKind,
) -> Result<Vec<ModelOption>, ApiError> {
    let stored: Option<Option<String>> = sql!(
        db,
        "SELECT models_json FROM harness_accounts \
         WHERE user_id = {user} AND harness = {harness}"
    )
    .fetch_scalar_optional()
    .await?;
    // No row at all and a row that has never reported are the same answer:
    // nothing has told flyco otherwise, so the harness's built-in list
    // stands. A session cannot be opened without an account anyway — that
    // refusal belongs to provisioning, not to a model list.
    parse_models(harness, stored.flatten().as_deref())
}

/// How much of the caller's plan for `harness` is spent, read from the
/// vendor while answering this request.
///
/// One vendor subrequest, and no cache of any kind: a rolling window moves
/// whether or not flyco is watching, so the only reading worth drawing is
/// the one taken while the page was being built. A stored snapshot is what
/// showed a plan at 2% for days after it stood at 43% (#381).
///
/// A vendor that will not answer is [`PlanUsage::Unavailable`] rather than
/// an error: the plan is decoration on a page that also says whether the
/// account can open a session at all, and Anthropic being down is not a
/// reason to refuse the account list.
///
/// # Errors
///
/// Returns [`ApiError`] if the database read or the unsealing fails.
pub async fn usage(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    harness: HarnessKind,
) -> Result<PlanUsage, ApiError> {
    // A projection has no stored credential for `stored_row` to read —
    // and nothing its own plan query could answer: the grant's plan is
    // the model account's, drawn under Models. Answer unmetered without
    // touching `stored_row` at all.
    if harness == HarnessKind::Codex {
        let projected: Option<ModelAccountId> = sql!(
            db,
            "SELECT model_account_id FROM harness_accounts \
             WHERE user_id = {user} AND harness = {harness}"
        )
        .fetch_scalar_optional()
        .await?
        .flatten();
        if projected.is_some() {
            return Ok(PlanUsage::Unmetered);
        }
    }

    let Some((prev_sealed, credential)) = stored_row(db, config, user, harness).await? else {
        return Ok(PlanUsage::Unmetered);
    };

    // Only a Claude subscription has a plan flyco can read. An API key
    // bills per token, and a `ChatGPT` grant's plan is not readable
    // without a session — both are `Unmetered` rather than an empty set of
    // windows, so the UI says "no plan" instead of drawing zero. Decided
    // before anything else, because a credential with no plan behind it
    // must not be *touched* by a read: rotating a grant nobody is about to
    // spend is a write this request has no reason to make.
    match &credential {
        StoredCredential::ApiKey { .. } => {
            return Ok(PlanUsage::Unmetered);
        }
        StoredCredential::ClaudeOauth { .. } | StoredCredential::OauthToken { .. } => {}
    }

    // The same refresh-on-use rule the provisioning path follows: a grant
    // about to expire is rotated before it is spent, here on a read that
    // would otherwise be the one call that let it die of old age. A
    // renewal the vendor refuses is a plan flyco cannot read rather than a
    // failed request — the account is still linked, and what it needs is
    // to be linked again, which the page can only say if it renders.
    let credential = if expiring_soon(&credential) {
        match renewed(
            db,
            config,
            vendors,
            user,
            harness,
            &prev_sealed,
            &credential,
        )
        .await
        {
            Ok(rotated) => rotated,
            Err(error) => {
                tracing::warn!(%error, ?harness, "a grant could not be renewed to read the plan");
                return Ok(PlanUsage::Unavailable {
                    reason: error.to_string(),
                });
            }
        }
    } else {
        credential
    };

    let token = match &credential {
        StoredCredential::ClaudeOauth { access_token, .. } => access_token,
        StoredCredential::OauthToken { token } => token,
        // Refused above, and a renewal cannot change a grant's mode.
        StoredCredential::ApiKey { .. } => {
            return Ok(PlanUsage::Unmetered);
        }
    };

    match vendors.claude.usage(token).await {
        Ok(plan) => Ok(PlanUsage::Windows {
            windows: plan.windows(now_unix()),
        }),
        Err(error) => {
            tracing::warn!(%error, ?harness, "the vendor would not state the plan's usage");
            Ok(PlanUsage::Unavailable {
                reason: error.to_string(),
            })
        }
    }
}

/// Records what a session's harness said it offers.
///
/// Replaces the stored list wholesale: the harness answered the whole
/// question, and merging today's answer into yesterday's would keep a model
/// the vendor withdrew alive in the picker forever.
///
/// # Errors
///
/// Returns [`ApiError::CorruptRecord`] if `models` is empty — a harness
/// that lists nothing is a bug in the daemon, and storing it would leave
/// the account with a picker it can never open —
/// [`ApiError::HarnessAccountNotFound`] if the user has no account for that
/// harness, or [`ApiError`] if the database fails.
pub async fn record_models(
    db: &Db,
    user: UserId,
    harness: HarnessKind,
    models: &[ModelOption],
) -> Result<(), ApiError> {
    if models.is_empty() {
        return Err(ApiError::CorruptRecord(
            "a harness reported an empty model list",
        ));
    }
    let encoded = serde_json::to_string(models)
        .map_err(|_| ApiError::CorruptRecord("a harness model list could not be encoded"))?;
    // `RETURNING` rather than a bare `UPDATE`, so an account that is not
    // there is a refusal instead of a write that silently touched nothing
    // and a picker that quietly kept the built-in list. Unlinking is
    // refused while any session still runs on the harness, so a session
    // reporting its models always has an account to record them against.
    let stored: Option<HarnessAccountId> = sql!(
        db,
        "UPDATE harness_accounts SET models_json = {encoded} \
         WHERE user_id = {user} AND harness = {harness} RETURNING id"
    )
    .fetch_scalar_optional()
    .await?;
    let stored = stored.ok_or(ApiError::HarnessAccountNotFound)?;
    tracing::info!(
        ?harness,
        account = %stored,
        models = models.len(),
        "recorded a harness model list"
    );
    Ok(())
}

/// Lists the caller's linked harness accounts.
///
/// Costs one vendor subrequest per account whose plan flyco can read —
/// one, in practice, since a user has at most one Claude account — because
/// [`usage`] reads the plan live rather than serving a stored reading.
#[skyzen::openapi]
async fn list_harness_accounts(
    State(user): State<CurrentUser>,
    State(config): State<ApiConfig>,
    State(vendors): State<Vendors>,
    db: Db,
) -> Outcome<Json<Vec<HarnessAccountView>>> {
    list(&db, &config, &vendors, user.id).await.map(Json).into()
}

async fn list(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
) -> Result<Vec<HarnessAccountView>, ApiError> {
    // A projection reads its label and expiry off the grant it names —
    // the account the user actually linked — not the dormant row fields
    // left over from whatever ran Codex before. `credential_enc NULL`
    // and `model_account_id NULL` together is dormant metadata from an
    // earlier unlink, kept for a relink but not a linked account.
    let rows: Vec<HarnessAccountRow> = sql!(
        db,
        "SELECT h.id, h.harness, COALESCE(m.label, h.label) AS label, \
         h.linked_at_unix, COALESCE(m.expires_at_unix, h.expires_at_unix) AS expires_at_unix, \
         h.models_json, h.model_account_id \
         FROM harness_accounts h \
         LEFT JOIN model_accounts m ON m.id = h.model_account_id AND m.user_id = h.user_id \
         WHERE h.user_id = {user} \
         AND (h.credential_enc IS NOT NULL OR h.model_account_id IS NOT NULL) \
         ORDER BY h.harness"
    )
    .fetch_all()
    .await?;

    let mut views = Vec::with_capacity(rows.len());
    for row in rows {
        // Serially rather than joined: a Worker's subrequests are a
        // budget, and a user has one account per harness, so the whole
        // list is one vendor call in practice.
        let usage = usage(db, config, vendors, user, row.harness).await?;
        views.push(row.view(usage)?);
    }
    Ok(views)
}

/// Links a harness credential, replacing the credential for that harness.
///
/// Cost per call: 1 D1 write (`INSERT ... ON CONFLICT DO UPDATE ... WHERE`,
/// which carries the Codex guards), 2 D1 reads (model list and stored
/// credential for [`usage`]) plus up to 2 Codex-only reads on a refused
/// write (the `native_only` probe and the live-session count), 0 KV/DO/R2
/// ops, and 0–1 vendor subrequests (1 for Devin `/v3/self` identity
/// validation or Claude subscription plan usage; 0 for API-key harnesses
/// such as Antigravity).
#[skyzen::openapi]
async fn link_harness_account(
    State(user): State<CurrentUser>,
    State(config): State<ApiConfig>,
    State(vendors): State<Vendors>,
    Json(request): Json<LinkHarnessAccount>,
    db: Db,
) -> Outcome<Created<Json<HarnessAccountView>>> {
    link(&db, &config, &vendors, user.id, request)
        .await
        .map(|view| Created(Json(view)))
        .into()
}

fn validated(
    request: LinkHarnessAccount,
) -> Result<(Option<String>, HarnessKind, StoredCredential), ApiError> {
    let label = request
        .label
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty());
    if request.credential.secret().trim().is_empty() {
        return Err(ApiError::InvalidHarnessCredential(
            "the credential must not be empty",
        ));
    }

    let harness = request.credential.harness();
    let credential = match request.credential {
        HarnessCredentialInput::ClaudeSetupToken { token } => StoredCredential::OauthToken {
            token: token.trim().to_owned(),
        },
        HarnessCredentialInput::ClaudeApiKey { key }
        | HarnessCredentialInput::CodexApiKey { key }
        | HarnessCredentialInput::DevinApiKey { key }
        | HarnessCredentialInput::AntigravityApiKey { key } => StoredCredential::ApiKey {
            key: key.trim().to_owned(),
        },
        HarnessCredentialInput::ClaudeOauth {
            access_token,
            refresh_token,
            expires_at_unix,
        } => {
            if refresh_token.trim().is_empty() {
                return Err(ApiError::InvalidHarnessCredential(
                    "an OAuth grant must carry the refresh token that renews it",
                ));
            }
            StoredCredential::ClaudeOauth {
                access_token: access_token.trim().to_owned(),
                refresh_token: refresh_token.trim().to_owned(),
                expires_at_unix,
            }
        }
    };
    Ok((label, harness, credential))
}

/// Seals a credential and writes it as the user's account for that harness.
///
/// The one write path: the JSON link route and the Claude OAuth completion
/// both end here, so "linking again replaces the credential" is one rule
/// rather than two implementations of one.
///
/// # Errors
///
/// Returns [`ApiError`] if the credential cannot be sealed or the database
/// refuses the write.
pub async fn store(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    label: &str,
    harness: HarnessKind,
    credential: &StoredCredential,
) -> Result<HarnessAccountView, ApiError> {
    let sealed = seal(config, credential)?;
    let id = HarnessAccountId::generate();
    let now = now_unix();
    let expires_at_unix = credential.expires_at_unix();

    let stored_id: HarnessAccountId = if harness == HarnessKind::Codex {
        // The two link refusals — a `native_only` grant's reference and a
        // live native session — are written into the upsert's `WHERE` so a
        // check and the write it allows cannot be separated by a race: a
        // relink landing in between, a session starting on the grant, a
        // grant going `native_only`. `RETURNING` empty is the refusal's
        // signal; the probes run again to name it.
        let archived = SessionState::Archived;
        let results = db
            .execute_batch(vec![
                BatchStatement::new(
                    "INSERT INTO harness_accounts \
                 (id, user_id, harness, label, credential_enc, linked_at_unix, expires_at_unix) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (user_id, harness) DO UPDATE SET \
                 label = excluded.label, credential_enc = excluded.credential_enc, \
                 linked_at_unix = excluded.linked_at_unix, \
                 expires_at_unix = excluded.expires_at_unix, model_account_id = NULL \
                 WHERE NOT EXISTS (SELECT 1 FROM model_accounts m \
                                   WHERE m.id = harness_accounts.model_account_id \
                                   AND m.native_only = 1) \
                 AND NOT EXISTS (SELECT 1 FROM sessions s \
                                 WHERE s.user_id = harness_accounts.user_id \
                                 AND s.harness = 'codex' \
                                 AND s.model_account_id IS NULL AND s.state != ?) \
                 RETURNING id",
                )
                .bind(id)
                .bind(user)
                .bind(harness)
                .bind(label)
                .bind(sealed)
                .bind(now)
                .bind(expires_at_unix)
                .bind(archived),
            ])
            .await?;
        let Some(id) = results
            .first()
            .and_then(|result| result.rows.first())
            .and_then(|row| row.get("id"))
            .and_then(serde_json::Value::as_str)
            .and_then(|id| id.parse().ok())
        else {
            let native_only: Option<i64> = sql!(
                db,
                "SELECT m.native_only FROM harness_accounts h \
                 JOIN model_accounts m ON m.id = h.model_account_id \
                 WHERE h.user_id = {user} AND h.harness = {harness}"
            )
            .fetch_scalar_optional()
            .await?;
            if native_only == Some(1) {
                return Err(ApiError::InvalidHarnessCredential(
                    "an independent ChatGPT grant is linked to Codex — unlink it first",
                ));
            }
            let running = sessions::live_on_harness(db, user, harness).await?;
            if running > 0 {
                return Err(ApiError::HarnessAccountInUse { sessions: running });
            }
            return Err(ApiError::CorruptRecord(
                "the Codex account write was refused",
            ));
        };
        id
    } else {
        sql!(
            db,
            "INSERT INTO harness_accounts \
             (id, user_id, harness, label, credential_enc, linked_at_unix, expires_at_unix) \
             VALUES ({id}, {user}, {harness}, {label}, {sealed}, {now}, {expires_at_unix}) \
             ON CONFLICT (user_id, harness) DO UPDATE SET \
             label = excluded.label, credential_enc = excluded.credential_enc, \
             linked_at_unix = excluded.linked_at_unix, \
             expires_at_unix = excluded.expires_at_unix, model_account_id = NULL \
             RETURNING id"
        )
        .fetch_scalar()
        .await?
    };

    tracing::info!(?harness, account = %stored_id, "linked a harness account");
    Ok(HarnessAccountView {
        id: stored_id,
        harness,
        label: label.to_owned(),
        linked_at_unix: now,
        expires_at_unix,
        model_account_id: None,
        // Linking again replaces the credential and keeps the row, so a
        // relinked account keeps whatever its sessions have reported; a
        // fresh one has reported nothing and offers the built-in list.
        models: models(db, user, harness).await?,
        usage: usage(db, config, vendors, user, harness).await?,
    })
}

/// Encodes and seals one credential for the `credential_enc` column.
fn seal(config: &ApiConfig, credential: &StoredCredential) -> Result<String, ApiError> {
    let encoded = serde_json::to_string(credential)
        .map_err(|_| ApiError::CorruptRecord("a harness credential could not be encoded"))?;
    Ok(config.token_cipher().seal(&encoded)?)
}

/// What a linked Devin account is called when the principal names no
/// person — the same role [`claude_oauth`](crate::claude_oauth)'s
/// `UNNAMED_ACCOUNT` plays for a nameless Claude grant.
pub(crate) const UNNAMED_DEVIN_ACCOUNT: &str = "Devin account";

async fn link(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    request: LinkHarnessAccount,
) -> Result<HarnessAccountView, ApiError> {
    let (label, harness, credential) = validated(request)?;

    // Codex's row may be a projection rather than a credential: two cases
    // a link must never quietly overwrite — a `native_only` grant's
    // reference, which unlink alone releases, and the credential a running
    // native session renews against. `store` writes both guards into the
    // upsert itself and names whichever refused afterwards.
    // A Devin key opens its principal at `/v3/self`, so the account is
    // labelled with Devin's own name for it — like the OAuth flows beside
    // it, where the label is the vendor's answer rather than the caller's.
    // The read doubles as the key's validation: a key Devin refuses never
    // reaches the table.
    let label = match &credential {
        StoredCredential::ApiKey { key } if harness == HarnessKind::Devin => vendors
            .devin
            .self_identity(key)
            .await?
            .account_name()
            .unwrap_or(UNNAMED_DEVIN_ACCOUNT)
            .to_owned(),
        _ => label.ok_or(ApiError::InvalidHarnessCredential(
            "the account label must not be empty",
        ))?,
    };
    store(db, config, vendors, user, &label, harness, &credential).await
}

/// Reads both the raw sealed ciphertext and decoded credential for one user's
/// harness so renewal writes can compare-and-swap on the exact row that was
/// read.
async fn stored_row(
    db: &Db,
    config: &ApiConfig,
    user: UserId,
    harness: HarnessKind,
) -> Result<Option<(String, StoredCredential)>, ApiError> {
    // `credential_enc` is `NULL` on a projection (the grant lives in
    // `model_accounts`) and on a dormant row — both answer "no stored
    // credential" rather than erroring on the missing value.
    let sealed: Option<Option<String>> = sql!(
        db,
        "SELECT credential_enc FROM harness_accounts \
         WHERE user_id = {user} AND harness = {harness}"
    )
    .fetch_scalar_optional()
    .await?;

    let Some(Some(sealed)) = sealed else {
        return Ok(None);
    };
    let encoded = config.token_cipher().open(&sealed)?;
    let credential: StoredCredential = serde_json::from_str(&encoded)
        .map_err(|_| ApiError::CorruptRecord("a harness credential has an unknown encoding"))?;

    if credential.suits(harness) {
        Ok(Some((sealed, credential)))
    } else {
        Err(ApiError::CorruptRecord(
            "a harness credential is incompatible with its account",
        ))
    }
}

/// The stored credential for one user's harness, or `None` if unlinked.
///
/// # Errors
///
/// Returns [`ApiError`] when the database read, authenticated decryption, or
/// tagged credential decoding fails, or when the stored mode cannot
/// authenticate the harness its row names.
pub async fn stored(
    db: &Db,
    config: &ApiConfig,
    user: UserId,
    harness: HarnessKind,
) -> Result<Option<StoredCredential>, ApiError> {
    Ok(stored_row(db, config, user, harness)
        .await?
        .map(|(_, credential)| credential))
}

/// Credential provisioned for a user's selected harness.
///
/// A missing link yields [`ClaudeCredential::Inherit`]. A stored OAuth grant
/// within [`REFRESH_WINDOW_SECONDS`] of its expiry is renewed at Anthropic
/// first and the rotated pair is persisted, so the daemon is handed a token
/// that will outlive the provision — and so a user who linked once never
/// pastes anything again.
///
/// This is the single unsealing point for every session path — first
/// provision and resume alike, because both build their machine through the
/// same provisioning job — which is what makes refreshing here enough.
///
/// # Errors
///
/// Returns [`ApiError`] when the database read, authenticated decryption, or
/// tagged credential decoding fails, or when Anthropic refuses to renew a
/// grant that has to be renewed before it can be used.
pub async fn credential(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    harness: HarnessKind,
) -> Result<HarnessCredential, ApiError> {
    // The projection lookup is Codex's alone — only it can carry a
    // model-account reference — so no other harness pays the extra read.
    if harness == HarnessKind::Codex {
        let model_account_id: Option<ModelAccountId> = sql!(
            db,
            "SELECT model_account_id FROM harness_accounts \
             WHERE user_id = {user} AND harness = {harness}"
        )
        .fetch_scalar_optional()
        .await?
        .flatten();
        if let Some(account) = model_account_id {
            return managed_projection(db, config, vendors, user, harness, account).await;
        }
    }

    let Some((prev_sealed, credential)) = stored_row(db, config, user, harness).await? else {
        // Pi and May never reach this lookup for real — a gateway session
        // is provisioned off its model account, not a native credential —
        // so an inherit with no answer for them is refused by name rather
        // than silently handed an empty harness.
        return HarnessCredential::inherit(harness).ok_or(ApiError::InvalidModelSource(
            "this harness has no native credential to inherit",
        ));
    };

    let credential = if expiring_soon(&credential) {
        renewed(
            db,
            config,
            vendors,
            user,
            harness,
            &prev_sealed,
            &credential,
        )
        .await?
    } else {
        credential
    };
    Ok(credential.into_daemon_credential(harness))
}

/// The daemon credential a projected Codex row delegates to.
///
/// The grant lives in `model_accounts` — opened and renewed there through
/// the same lease-and-CAS path a gateway session's inference uses — and the
/// daemon is handed a *managed* `ChatGPT` credential: identity, bearer and
/// workspace, plus the version of the grant it was issued at, but never
/// the vendor's single-use refresh token. Renewal reaches the machine as a
/// session-local listener instead.
async fn managed_projection(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    harness: HarnessKind,
    account: ModelAccountId,
) -> Result<HarnessCredential, ApiError> {
    if harness != HarnessKind::Codex {
        return Err(ApiError::CorruptRecord(
            "only Codex carries a model-account reference",
        ));
    }
    let credential =
        crate::model_accounts::credential_for_id(db, config, vendors, user, account, None)
            .await?
            .ok_or(ApiError::HarnessAccountNotFound)?;
    match credential {
        crate::model_accounts::StoredModelCredential::OpenAiOauth {
            id_token,
            access_token,
            account_id,
            ..
        } => {
            let version = crate::crypto::token_hash(&access_token);
            Ok(HarnessCredential::Codex(CodexCredential::ChatGpt {
                id_token,
                access_token,
                account_id,
                version,
            }))
        }
        crate::model_accounts::StoredModelCredential::XaiOauth { .. } => Err(
            ApiError::CorruptRecord("a Codex projection points at a Grok account"),
        ),
    }
}

/// Whether this credential is close enough to its end to renew first.
fn expiring_soon(credential: &StoredCredential) -> bool {
    credential
        .expires_at_unix()
        .is_some_and(|at| at <= now_unix().saturating_add(REFRESH_WINDOW_SECONDS))
}

/// Redeems the refresh token of whichever grant this is, fencing the D1 write
/// on `prev_sealed` so concurrent single-use refresh rotations never overwrite
/// each other or falsely revoke a grant that another request already rotated.
async fn renewed(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    harness: HarnessKind,
    prev_sealed: &str,
    credential: &StoredCredential,
) -> Result<StoredCredential, ApiError> {
    let renewed = match credential {
        StoredCredential::ClaudeOauth { refresh_token, .. } => {
            let tokens = match vendors
                .claude
                .exchange(TokenRequest::RefreshToken {
                    refresh_token,
                    client_id: config.claude_oauth_client_id(),
                })
                .await
            {
                Ok(tokens) => tokens,
                Err(error @ AnthropicError::Rejected { .. }) => {
                    // Refresh tokens rotate on redemption: a refusal after the
                    // row moved means a racing request already redeemed it and
                    // wrote the new grant.
                    if let Some((current_sealed, current)) =
                        stored_row(db, config, user, harness).await?
                        && current_sealed != prev_sealed
                    {
                        return Ok(current);
                    }
                    return Err(ApiError::from(error));
                }
                Err(error) => return Err(ApiError::from(error)),
            };
            tracing::info!("refreshed a Claude OAuth grant before using it");
            StoredCredential::from_tokens(&tokens, now_unix())
        }
        // Only a grant has an end, and only a grant reaches here.
        StoredCredential::OauthToken { .. } | StoredCredential::ApiKey { .. } => {
            return Err(ApiError::CorruptRecord(
                "a credential with no lifetime was scheduled for renewal",
            ));
        }
    };

    let sealed = seal(config, &renewed)?;
    let expires_at_unix = renewed.expires_at_unix();
    let written = sql!(
        db,
        "UPDATE harness_accounts \
         SET credential_enc = {sealed}, expires_at_unix = {expires_at_unix} \
         WHERE user_id = {user} AND harness = {harness} AND credential_enc = {prev_sealed}"
    )
    .execute()
    .await?
    .rows_written;
    if written == 0 {
        // The row changed while our exchange was in flight: another request
        // (or a relink) persisted a newer grant first, so return what D1 holds
        // rather than overwriting it.
        if let Some((_, current)) = stored_row(db, config, user, harness).await? {
            return Ok(current);
        }
        return Err(ApiError::HarnessAccountNotFound);
    }

    Ok(renewed)
}

/// Unlinks one account owned by the caller.
///
/// Refused with `harness-account-in-use` while any session of the caller's
/// still runs on that harness: the account is what those sessions renew
/// their grant against, so unlinking it would break them at whatever moment
/// the token happened to expire. The problem document carries the count as
/// its `active_sessions` member.
///
/// Cost per call: 1 D1 read for the row, 1 D1 live-session count, and 1 D1
/// batch for a Codex unlink (the compare-and-swap wipe plus the projection
/// repoint) or the guarded delete a projection resolves to; 0 KV/DO/R2 ops
/// and 0 vendor subrequests.
#[skyzen::openapi]
async fn unlink_harness_account(
    State(user): State<CurrentUser>,
    params: Params,
    db: Db,
) -> Outcome<NoContent> {
    unlink(&db, user.id, &params).await.into()
}

/// The row's shape, read before deciding what an unlink of it means.
#[derive(Debug, skyzen::FromRow)]
struct UnlinkRow {
    harness: HarnessKind,
    /// `Some` marks a projection: the grant lives in `model_accounts` and
    /// the shared unlink guard decides, not this table's own rules.
    model_account_id: Option<ModelAccountId>,
    /// `NULL` together with `model_account_id` is dormant metadata — a row
    /// kept for relinking, which is not an account to unlink.
    credential_enc: Option<String>,
}

async fn unlink(db: &Db, user: UserId, params: &Params) -> Result<NoContent, ApiError> {
    let id: HarnessAccountId = path_id(params, "id")?;
    // Read before deciding: an account that is not the caller's has to be a
    // 404 rather than a `DELETE` that quietly writes nothing.
    let row: Option<UnlinkRow> = sql!(
        db,
        "SELECT harness, model_account_id, credential_enc FROM harness_accounts \
         WHERE id = {id} AND user_id = {user}"
    )
    .fetch_optional()
    .await?;
    let Some(row) = row else {
        return Err(ApiError::HarnessAccountNotFound);
    };

    // A projection unlinks through the grant it names: the shared guard
    // counts every session that could still draw on it — gateway-bound or
    // native — clears this row's reference, and repoints it at the
    // ordinary `ChatGPT` account when the deleted grant was `native_only`.
    if let Some(account) = row.model_account_id {
        return crate::model_accounts::unlink_account(db, user, account)
            .await
            .map(|_| NoContent);
    }
    if row.credential_enc.is_none() {
        return Err(ApiError::HarnessAccountNotFound);
    }

    // The credential is what a running session's grant is renewed against,
    // and it is renewed where it is used. Unlinking under a live session
    // therefore breaks it at a moment nobody chose — whenever the token
    // happens to expire — so it is refused while any session could still
    // ask for one.
    let running = sessions::live_on_harness(db, user, row.harness).await?;
    if running > 0 {
        return Err(ApiError::HarnessAccountInUse { sessions: running });
    }

    if row.harness == HarnessKind::Codex {
        // Codex keeps its row: deleting it would orphan the observations
        // attributed to it and drop the models a relink reuses. The wipe
        // is compare-and-swap on the credential that was read — a relink
        // that landed since is a different account, not this unlink's to
        // remove — and it cannot fire while a live native session could
        // still renew against it, the same guard the `NOT EXISTS` probe
        // carried a moment ago. `RETURNING` empty is the race's signal;
        // a guard that found nothing is not an unlink to report. The row
        // then repoints at the ordinary `ChatGPT` account when one is
        // linked — the same projection statement a store runs — while a
        // `native_only` reference it still holds is left alone.
        let archived = SessionState::Archived;
        let results = db
            .execute_batch(vec![
                BatchStatement::new(
                    "UPDATE harness_accounts \
                     SET credential_enc = NULL, expires_at_unix = NULL \
                     WHERE id = ? AND user_id = ? AND credential_enc = ? \
                     AND NOT EXISTS (SELECT 1 FROM sessions s \
                                     WHERE s.user_id = ? AND s.harness = 'codex' \
                                     AND s.model_account_id IS NULL AND s.state != ?) \
                     RETURNING id",
                )
                .bind(id)
                .bind(user)
                .bind(row.credential_enc.clone().expect("checked above"))
                .bind(user)
                .bind(archived),
                crate::model_accounts::project_chatgpt(user),
            ])
            .await?;
        if results.first().is_none_or(|result| result.rows.is_empty()) {
            let running = sessions::live_on_harness(db, user, row.harness).await?;
            if running > 0 {
                return Err(ApiError::HarnessAccountInUse { sessions: running });
            }
            // The credential the caller unlinked is already gone — a
            // relink won the race and replaced the row. Nothing was
            // removed; the grant they meant to drop no longer exists.
            return Ok(NoContent);
        }
    } else {
        sql!(
            db,
            "DELETE FROM harness_accounts WHERE id = {id} AND user_id = {user}"
        )
        .execute()
        .await?;
    }

    tracing::info!(account = %id, harness = ?row.harness, "unlinked a harness account");
    Ok(NoContent)
}

/// Reports observed usage for each linked harness account.
#[skyzen::openapi]
async fn llm_usage(State(user): State<CurrentUser>, db: Db) -> Outcome<Json<Vec<LlmUsageView>>> {
    observations::usage(&db, user.id).await.map(Json).into()
}

/// Authenticated harness-account routes.
pub fn routes() -> Vec<RouteNode> {
    Route::new((
        "/v1/harness-accounts"
            .at(list_harness_accounts)
            .post(link_harness_account),
        "/v1/harness-accounts/{id}".delete(unlink_harness_account),
        "/v1/usage/llm".at(llm_usage),
    ))
    .into_route_nodes()
}

#[cfg(test)]
mod cas_tests {
    use flyco_core::HarnessKind;
    use skyzen_services::Db;

    use crate::clock::now_unix;
    use crate::harness_accounts::{StoredCredential, renewed, store, stored_row};
    use crate::testing::{
        CLAUDE_ACCESS_TOKEN, CLAUDE_REFRESH_TOKEN, migrate, seed_user, test_config, test_vendors,
    };

    #[skyzen::test]
    async fn claude_refresh_cas_and_reload_never_overwrite_a_racing_rotation(db: Db) {
        migrate(&db).await;
        let user = seed_user(&db).await;
        let config = test_config();
        let vendors = test_vendors();

        // Store an expiring Claude OAuth grant.
        let initial = StoredCredential::ClaudeOauth {
            access_token: CLAUDE_ACCESS_TOKEN.to_owned(),
            refresh_token: CLAUDE_REFRESH_TOKEN.to_owned(),
            expires_at_unix: now_unix().saturating_sub(10),
        };
        store(
            &db,
            &config,
            &vendors,
            user.id,
            "Claude",
            HarnessKind::ClaudeCode,
            &initial,
        )
        .await
        .expect("store initial grant");
        let (stale_sealed, _) = stored_row(&db, &config, user.id, HarnessKind::ClaudeCode)
            .await
            .expect("read initial")
            .expect("row exists");

        // Simulate another worker rotating the row first.
        let winning = StoredCredential::ClaudeOauth {
            access_token: "sk-ant-oat01-winning-rotation".to_owned(),
            refresh_token: "sk-ant-ort01-winning-rotation".to_owned(),
            expires_at_unix: now_unix() + 28_800,
        };
        store(
            &db,
            &config,
            &vendors,
            user.id,
            "Claude",
            HarnessKind::ClaudeCode,
            &winning,
        )
        .await
        .expect("simulate racing rotation");

        // Case 1: Vendor exchange succeeded, but CAS sees `credential_enc` moved
        // — must return the winning row without overwriting D1.
        let cas_result = renewed(
            &db,
            &config,
            &vendors,
            user.id,
            HarnessKind::ClaudeCode,
            &stale_sealed,
            &initial,
        )
        .await
        .expect("CAS miss reloads winning grant");
        assert_eq!(cas_result, winning);

        // Case 2: Vendor rejects the already-spent single-use refresh token,
        // and D1 holds a newer `credential_enc` — must reload and return it.
        let spent = StoredCredential::ClaudeOauth {
            access_token: CLAUDE_ACCESS_TOKEN.to_owned(),
            refresh_token: "sk-ant-ort01-already-spent".to_owned(),
            expires_at_unix: now_unix().saturating_sub(10),
        };
        let reload_result = renewed(
            &db,
            &config,
            &vendors,
            user.id,
            HarnessKind::ClaudeCode,
            &stale_sealed,
            &spent,
        )
        .await
        .expect("rejection after row moved reloads winning grant");
        assert_eq!(reload_result, winning);

        // Case 3: Vendor rejects AND D1 row has NOT changed — genuine revocation
        // propagates as an error.
        let (current_sealed, _) = stored_row(&db, &config, user.id, HarnessKind::ClaudeCode)
            .await
            .expect("read current")
            .expect("row exists");
        let revoked = renewed(
            &db,
            &config,
            &vendors,
            user.id,
            HarnessKind::ClaudeCode,
            &current_sealed,
            &spent,
        )
        .await;
        assert!(
            revoked.is_err(),
            "a vendor refusal on an unchanged row must surface as an error"
        );
    }
}
