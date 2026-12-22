//! Unified model accounts (`ChatGPT` and Grok), independently of any harness.
//!
//! The OAuth shape is deliberately the browser-friendly device-code flow in
//! both vendors: the page shows a short code, the user approves it on the
//! vendor's own page, and the browser polls one attempt id. The half that
//! redeems the grant never reaches the browser. A linked grant is sealed
//! before D1 sees it, and refresh happens at the point of use with a
//! compare-and-swap write, matching [`crate::harness_accounts`].

use flyco_core::{
    CurrentUser, ModelAccountId, ModelAccountView, ModelOauthAttemptId, ModelOauthPending,
    ModelOauthStart, ModelProvider, UserId,
};
use serde::{Deserialize, Serialize};
use skyzen::routing::{CreateRouteNode, Params, Route, RouteNode, Routes as _};
use skyzen::sql;
use skyzen::utils::{Json, State};
use skyzen::{Request, Responder, Response, StatusCode};
use skyzen_services::{Db, Kv};

use crate::clock::now_unix;
use crate::config::ApiConfig;
use crate::error::ApiError;
use crate::expiring;
use crate::extract::{path_id, path_segment};
use crate::openai::{self, CodexOauth as _, DevicePoll as OpenAiPoll, OpenAiError, TokenRequest};
use crate::problem::Outcome;
use crate::respond::{Created, NoContent};
use crate::vendors::Vendors;
use crate::xai::{self, XaiOauth as _};

/// How long `OpenAI` keeps a device authorization alive.
const OPENAI_ATTEMPT_TTL_SECONDS: u64 = 15 * 60;

/// What a linked account is called when the vendor exposes no address.
fn unnamed_account(provider: ModelProvider) -> String {
    match provider {
        ModelProvider::OpenAi => "ChatGPT subscription".to_owned(),
        ModelProvider::Xai => "Grok subscription".to_owned(),
    }
}

/// Prefix every attempt is stored under.
const ATTEMPT_KEY_PREFIX: &str = "auth:model-oauth:";

/// One model-account sign-in in flight, as KV holds it.
///
/// A secret by construction: both stored variants carry the half that
/// redeems the grant, so this value is never returned to anybody.
#[derive(Serialize, Deserialize)]
struct Attempt {
    /// Who started it. An approval polled by anybody else is not this
    /// attempt.
    user: UserId,
    /// The vendor-specific device authorization.
    secret: AttemptSecret,
}

impl core::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Attempt")
            .field("user", &self.user)
            .field("provider", &self.secret.provider())
            .finish_non_exhaustive()
    }
}

/// The vendor-specific half of an attempt.
#[derive(Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase")]
enum AttemptSecret {
    /// `OpenAI`'s device authorization, whose approval still has to be
    /// redeemed as an authorization code.
    OpenAi {
        /// `OpenAI`'s name for the device authorization.
        device_auth_id: String,
        /// The code the user was shown.
        user_code: String,
        /// How often the browser was told to poll.
        interval_seconds: u64,
    },
    /// xAI's RFC 8628 device authorization, whose approval is itself the
    /// token response.
    Xai {
        /// The device code polling redeems.
        device_code: String,
        /// How often the browser was told to poll.
        interval_seconds: u64,
    },
}

impl AttemptSecret {
    /// Which vendor this attempt belongs to.
    const fn provider(&self) -> ModelProvider {
        match self {
            Self::OpenAi { .. } => ModelProvider::OpenAi,
            Self::Xai { .. } => ModelProvider::Xai,
        }
    }
}

/// Where one attempt lives in the key-value store.
fn attempt_key(id: ModelOauthAttemptId) -> String {
    let rendered = id.to_string();
    let mut key = String::with_capacity(ATTEMPT_KEY_PREFIX.len() + rendered.len());
    key.push_str(ATTEMPT_KEY_PREFIX);
    key.push_str(&rendered);
    key
}

/// What `model_accounts.credential_enc` holds, unsealed.
///
/// The vendor is duplicated inside the tagged value rather than trusted
/// from the row, so opening a credential against the wrong row is a corrupt
/// record rather than a bearer token sent to the wrong issuer.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StoredModelCredential {
    /// A `ChatGPT` subscription grant from `OpenAI`'s device-code flow.
    #[serde(rename = "openai_oauth")]
    OpenAiOauth {
        /// The id token, which names the account and the workspace.
        id_token: String,
        /// The bearer token inference runs under, until it expires.
        access_token: String,
        /// Redeemed for the next set.
        refresh_token: String,
        /// `chatgpt_account_id`, the workspace the grant belongs to.
        account_id: String,
        /// When the access token stops working, seconds since the Unix
        /// epoch.
        expires_at_unix: u64,
    },
    /// A Grok subscription grant from xAI's RFC 8628 device flow.
    #[serde(rename = "xai_oauth")]
    XaiOauth {
        /// The `OpenID` Connect id token, when xAI returned one.
        id_token: Option<String>,
        /// The bearer token inference runs under, until it expires.
        access_token: String,
        /// Redeemed for the next set.
        refresh_token: String,
        /// When the access token stops working, seconds since the Unix
        /// epoch.
        expires_at_unix: u64,
    },
}

impl core::fmt::Debug for StoredModelCredential {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mode = match self {
            Self::OpenAiOauth { .. } => "openai_oauth",
            Self::XaiOauth { .. } => "xai_oauth",
        };
        f.debug_struct("StoredModelCredential")
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

impl StoredModelCredential {
    /// The grant an `OpenAI` device sign-in or refresh just produced.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] if the grant's tokens do not name the workspace
    /// or the moment the access token stops working.
    fn from_openai_grant(grant: &openai::Grant) -> Result<Self, ApiError> {
        Ok(Self::OpenAiOauth {
            id_token: grant.id_token.clone(),
            access_token: grant.access_token.clone(),
            refresh_token: grant.refresh_token.clone(),
            account_id: grant.account_id()?,
            expires_at_unix: grant.expires_at_unix()?,
        })
    }

    /// The grant an xAI device sign-in or refresh just produced.
    fn from_xai_grant(grant: &xai::Grant) -> Self {
        Self::XaiOauth {
            id_token: grant.id_token.clone(),
            access_token: grant.access_token.clone(),
            refresh_token: grant.refresh_token.clone(),
            expires_at_unix: grant.expires_at_unix,
        }
    }

    /// This credential's `OpenAI` grant, when it is one.
    fn openai_grant(&self) -> Option<openai::Grant> {
        match self {
            Self::OpenAiOauth {
                id_token,
                access_token,
                refresh_token,
                ..
            } => Some(openai::Grant {
                id_token: id_token.clone(),
                access_token: access_token.clone(),
                refresh_token: refresh_token.clone(),
            }),
            Self::XaiOauth { .. } => None,
        }
    }

    /// This credential's xAI grant, when it is one.
    fn xai_grant(&self) -> Option<xai::Grant> {
        match self {
            Self::XaiOauth {
                id_token,
                access_token,
                refresh_token,
                expires_at_unix,
            } => Some(xai::Grant {
                id_token: id_token.clone(),
                access_token: access_token.clone(),
                refresh_token: refresh_token.clone(),
                expires_at_unix: *expires_at_unix,
            }),
            Self::OpenAiOauth { .. } => None,
        }
    }

    /// When this credential's current access token stops working.
    const fn expires_at_unix(&self) -> u64 {
        match self {
            Self::OpenAiOauth {
                expires_at_unix, ..
            }
            | Self::XaiOauth {
                expires_at_unix, ..
            } => *expires_at_unix,
        }
    }

    /// Whether this credential belongs to `provider`.
    const fn suits(&self, provider: ModelProvider) -> bool {
        matches!(
            (self, provider),
            (Self::OpenAiOauth { .. }, ModelProvider::OpenAi)
                | (Self::XaiOauth { .. }, ModelProvider::Xai)
        )
    }
}

/// Browser-visible account columns. The sealed credential is never selected.
#[derive(Debug, skyzen::FromRow)]
struct ModelAccountRow {
    id: ModelAccountId,
    provider: ModelProvider,
    label: String,
    linked_at_unix: u64,
    expires_at_unix: u64,
}

impl ModelAccountRow {
    /// The row as the browser reads it.
    fn view(self) -> ModelAccountView {
        ModelAccountView {
            id: self.id,
            provider: self.provider,
            label: self.label,
            linked_at_unix: self.linked_at_unix,
            expires_at_unix: self.expires_at_unix,
        }
    }
}

/// Encodes and seals one credential for the `credential_enc` column.
fn seal(config: &ApiConfig, credential: &StoredModelCredential) -> Result<String, ApiError> {
    let encoded = serde_json::to_string(credential)
        .map_err(|_| ApiError::CorruptRecord("a model credential could not be encoded"))?;
    Ok(config.token_cipher().seal(&encoded)?)
}

/// Reads both the raw sealed ciphertext and decoded credential for one user's
/// provider so renewal writes can compare-and-swap on the exact row that was
/// read.
async fn stored_row(
    db: &Db,
    config: &ApiConfig,
    user: UserId,
    provider: ModelProvider,
) -> Result<Option<(String, StoredModelCredential)>, ApiError> {
    let sealed: Option<String> = sql!(
        db,
        "SELECT credential_enc FROM model_accounts \
         WHERE user_id = {user} AND provider = {provider}"
    )
    .fetch_scalar_optional()
    .await?;

    let Some(sealed) = sealed else {
        return Ok(None);
    };
    let encoded = config.token_cipher().open(&sealed)?;
    let credential: StoredModelCredential = serde_json::from_str(&encoded)
        .map_err(|_| ApiError::CorruptRecord("a model credential has an unknown encoding"))?;

    if credential.suits(provider) {
        Ok(Some((sealed, credential)))
    } else {
        Err(ApiError::CorruptRecord(
            "a model credential is incompatible with its account",
        ))
    }
}

/// Whether this credential is close enough to its end to renew first.
fn expiring_soon(credential: &StoredModelCredential) -> bool {
    credential.expires_at_unix()
        <= now_unix().saturating_add(crate::harness_accounts::REFRESH_WINDOW_SECONDS)
}

/// Redeems the refresh token of whichever grant this is, fencing the D1 write
/// on `prev_sealed` so concurrent single-use refresh rotations never overwrite
/// each other.
async fn renewed(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    provider: ModelProvider,
    prev_sealed: &str,
    credential: &StoredModelCredential,
) -> Result<StoredModelCredential, ApiError> {
    let renewed = match credential {
        StoredModelCredential::OpenAiOauth { refresh_token, .. } => {
            let previous = credential
                .openai_grant()
                .ok_or(ApiError::CorruptRecord("a ChatGPT grant lost its tokens"))?;
            let rotated = match vendors
                .codex
                .exchange(TokenRequest::RefreshToken {
                    refresh_token,
                    client_id: config.codex_oauth_client_id(),
                })
                .await
            {
                Ok(tokens) => tokens.rotated(&previous),
                Err(error @ OpenAiError::Rejected { .. }) => {
                    if let Some((current_sealed, current)) =
                        stored_row(db, config, user, provider).await?
                        && current_sealed != prev_sealed
                    {
                        return Ok(current);
                    }
                    return Err(openai_model_error(error));
                }
                Err(error) => return Err(openai_model_error(error)),
            };
            tracing::info!("refreshed a unified ChatGPT grant before using it");
            StoredModelCredential::from_openai_grant(&rotated)?
        }
        StoredModelCredential::XaiOauth { refresh_token, .. } => {
            let previous = credential
                .xai_grant()
                .ok_or(ApiError::CorruptRecord("a Grok grant lost its tokens"))?;
            let rotated = match vendors.xai.refresh(xai::CLIENT_ID, refresh_token).await {
                Ok(tokens) => tokens.rotated(&previous, now_unix())?,
                Err(error @ xai::XaiError::Rejected { .. }) => {
                    if let Some((current_sealed, current)) =
                        stored_row(db, config, user, provider).await?
                        && current_sealed != prev_sealed
                    {
                        return Ok(current);
                    }
                    return Err(ApiError::from(error));
                }
                Err(error) => return Err(ApiError::from(error)),
            };
            tracing::info!("refreshed a unified Grok grant before using it");
            StoredModelCredential::from_xai_grant(&rotated)
        }
    };

    let sealed = seal(config, &renewed)?;
    let expires_at_unix = renewed.expires_at_unix();
    let written = sql!(
        db,
        "UPDATE model_accounts \
         SET credential_enc = {sealed}, expires_at_unix = {expires_at_unix} \
         WHERE user_id = {user} AND provider = {provider} AND credential_enc = {prev_sealed}"
    )
    .execute()
    .await?
    .rows_written;
    if written == 0 {
        if let Some((_, current)) = stored_row(db, config, user, provider).await? {
            return Ok(current);
        }
        return Err(ApiError::ModelAccountNotFound);
    }

    Ok(renewed)
}

/// The stored credential for one user's provider, renewed when its access
/// token is close enough to expiry that provisioning it would hand over a
/// dying grant.
///
/// This is the single unsealing point future inference provisioning uses,
/// which is what makes refreshing here enough: nothing opens
/// `credential_enc` directly.
///
/// # Errors
///
/// Returns [`ApiError`] when the database read, authenticated decryption,
/// tagged credential decoding, vendor renewal, or compare-and-swap write
/// fails.
pub async fn credential(
    db: &Db,
    config: &ApiConfig,
    vendors: &Vendors,
    user: UserId,
    provider: ModelProvider,
) -> Result<Option<StoredModelCredential>, ApiError> {
    let Some((prev_sealed, credential)) = stored_row(db, config, user, provider).await? else {
        return Ok(None);
    };
    if !expiring_soon(&credential) {
        return Ok(Some(credential));
    }
    renewed(
        db,
        config,
        vendors,
        user,
        provider,
        &prev_sealed,
        &credential,
    )
    .await
    .map(Some)
}

/// Seals a credential and writes it as the user's account for that provider.
///
/// Relinking replaces the row through the `(user_id, provider)` uniqueness
/// invariant rather than creating a second credential for the same vendor.
async fn store(
    db: &Db,
    config: &ApiConfig,
    user: UserId,
    label: &str,
    provider: ModelProvider,
    credential: &StoredModelCredential,
) -> Result<ModelAccountView, ApiError> {
    let sealed = seal(config, credential)?;
    let id = ModelAccountId::generate();
    let now = now_unix();
    let expires_at_unix = credential.expires_at_unix();

    let stored_id: ModelAccountId = sql!(
        db,
        "INSERT INTO model_accounts \
         (id, user_id, provider, label, credential_enc, linked_at_unix, expires_at_unix) \
         VALUES ({id}, {user}, {provider}, {label}, {sealed}, {now}, {expires_at_unix}) \
         ON CONFLICT (user_id, provider) DO UPDATE SET \
         label = excluded.label, credential_enc = excluded.credential_enc, \
         linked_at_unix = excluded.linked_at_unix, \
         expires_at_unix = excluded.expires_at_unix \
         RETURNING id"
    )
    .fetch_scalar()
    .await?;

    tracing::info!(?provider, account = %stored_id, "linked a model account");
    Ok(ModelAccountView {
        id: stored_id,
        provider,
        label: label.to_owned(),
        linked_at_unix: now,
        expires_at_unix,
    })
}

/// Lists the caller's linked model accounts.
///
/// Cost per call: one D1 query reading up to one row per supported
/// provider, and no KV, Durable Object, R2, write, or vendor subrequest.
/// Credentials are neither unsealed nor refreshed for a list response.
#[skyzen::openapi]
async fn list_model_accounts(
    State(user): State<CurrentUser>,
    db: Db,
) -> Outcome<Json<Vec<ModelAccountView>>> {
    list(&db, user.id).await.map(Json).into()
}

async fn list(db: &Db, user: UserId) -> Result<Vec<ModelAccountView>, ApiError> {
    let rows: Vec<ModelAccountRow> = sql!(
        db,
        "SELECT id, provider, label, linked_at_unix, expires_at_unix \
         FROM model_accounts WHERE user_id = {user} ORDER BY provider"
    )
    .fetch_all()
    .await?;
    Ok(rows.into_iter().map(ModelAccountRow::view).collect())
}

/// Unlinks one model account owned by the caller.
///
/// Cost per call: one D1 delete, and no KV, Durable Object, R2, or vendor
/// subrequest. There is no per-request write beyond the delete itself.
#[skyzen::openapi]
async fn unlink_model_account(
    State(user): State<CurrentUser>,
    params: Params,
    db: Db,
) -> Outcome<NoContent> {
    unlink(&db, user.id, &params).await.into()
}

async fn unlink(db: &Db, user: UserId, params: &Params) -> Result<NoContent, ApiError> {
    let id: ModelAccountId = path_id(params, "id")?;
    let deleted = sql!(
        db,
        "DELETE FROM model_accounts WHERE id = {id} AND user_id = {user}"
    )
    .execute()
    .await?
    .rows_written;
    if deleted == 0 {
        return Err(ApiError::ModelAccountNotFound);
    }

    tracing::info!(account = %id, "unlinked a model account");
    Ok(NoContent)
}

/// Sorts an `OpenAI` failure in the unified-account flow into the problem a
/// model-account caller can act on. This deliberately does not reuse the
/// Codex wording: the account being linked is harness-independent.
fn openai_model_error(error: OpenAiError) -> ApiError {
    match error {
        OpenAiError::DeviceAuthDisabled => ApiError::ModelOauthDeviceAuthDisabled {
            settings_url: openai::DEVICE_AUTH_SETTINGS_URL,
        },
        rejected @ OpenAiError::Rejected { .. } => ApiError::ModelOauthRejected {
            reason: rejected.to_string(),
        },
        unavailable => ApiError::OpenAi(unavailable),
    }
}

/// Begins a model-account device sign-in.
///
/// Cost per call: one KV write with the vendor-stated expiry, no D1, Durable
/// Object, or R2 operation, and one vendor subrequest. The secret half of
/// the device authorization stays in KV and never reaches the browser.
#[skyzen::openapi]
async fn start_model_oauth(
    State(user): State<CurrentUser>,
    State(config): State<ApiConfig>,
    State(vendors): State<Vendors>,
    params: Params,
    kv: Kv,
) -> Outcome<Json<ModelOauthStart>> {
    let provider = match path_segment(&params, "provider").and_then(|segment: String| {
        ModelProvider::parse(&segment).ok_or(ApiError::ModelProviderNotFound)
    }) {
        Ok(provider) => provider,
        Err(error) => return Err(error).into(),
    };
    begin(&config, &vendors, &kv, user.id, provider)
        .await
        .map(Json)
        .into()
}

async fn begin(
    config: &ApiConfig,
    vendors: &Vendors,
    kv: &Kv,
    user: UserId,
    provider: ModelProvider,
) -> Result<ModelOauthStart, ApiError> {
    let attempt_id = ModelOauthAttemptId::generate();
    let now = now_unix();

    let (secret, start) = match provider {
        ModelProvider::OpenAi => {
            let device = vendors
                .codex
                .request_user_code(config.codex_oauth_client_id())
                .await
                .map_err(openai_model_error)?;
            let interval_seconds = device.interval_seconds();
            (
                AttemptSecret::OpenAi {
                    device_auth_id: device.device_auth_id,
                    user_code: device.user_code.clone(),
                    interval_seconds,
                },
                ModelOauthStart {
                    attempt_id,
                    user_code: device.user_code,
                    verification_url: openai::VERIFICATION_URL.to_owned(),
                    verification_url_complete: None,
                    interval_seconds,
                    expires_at_unix: now.saturating_add(OPENAI_ATTEMPT_TTL_SECONDS),
                },
            )
        }
        ModelProvider::Xai => {
            let device = vendors.xai.request_device_code(xai::CLIENT_ID).await?;
            let interval_seconds = device.interval_seconds();
            let ttl_seconds = device.lifetime_seconds().ok_or(xai::XaiError::Malformed(
                "the device authorization is missing its lifetime",
            ))?;
            (
                AttemptSecret::Xai {
                    device_code: device.device_code,
                    interval_seconds,
                },
                ModelOauthStart {
                    attempt_id,
                    user_code: device.user_code,
                    verification_url: device.verification_uri,
                    verification_url_complete: device.verification_uri_complete,
                    interval_seconds,
                    expires_at_unix: now.saturating_add(ttl_seconds),
                },
            )
        }
    };

    expiring::put_at(
        kv,
        &attempt_key(attempt_id),
        &Attempt { user, secret },
        start.expires_at_unix,
    )
    .await?;

    tracing::debug!(?provider, "created a model-account device authorization");
    Ok(start)
}

/// How far one poll of a model-account sign-in got.
#[derive(Debug)]
pub enum ModelOauthProgress {
    /// Nobody has approved the code yet.
    Pending {
        /// Seconds to wait before polling again.
        interval_seconds: u64,
    },
    /// The account is linked, and this is it.
    Linked(ModelAccountView),
}

impl Responder for ModelOauthProgress {
    type Error = <Json<ModelAccountView> as Responder>::Error;

    fn respond_to(self, request: &Request, response: &mut Response) -> Result<(), Self::Error> {
        match self {
            Self::Pending { interval_seconds } => {
                Json(ModelOauthPending::Pending { interval_seconds }).respond_to(request, response)
            }
            Self::Linked(view) => Created(Json(view)).respond_to(request, response),
        }
    }

    #[cfg(feature = "openapi")]
    fn openapi() -> Option<Vec<skyzen::openapi::ResponseSchema>> {
        let mut schemas = crate::respond::described(
            <Json<ModelOauthPending> as Responder>::openapi()?,
            StatusCode::OK,
            "Nobody has approved the code yet; ask again after `interval_seconds`.",
        );
        schemas.extend(<Created<Json<ModelAccountView>> as Responder>::openapi()?);
        Some(schemas)
    }

    #[cfg(feature = "openapi")]
    fn register_openapi_schemas(
        defs: &mut std::collections::BTreeMap<String, skyzen::openapi::SchemaRef>,
    ) {
        <Json<ModelOauthPending> as Responder>::register_openapi_schemas(defs);
        <Json<ModelAccountView> as Responder>::register_openapi_schemas(defs);
    }
}

/// Polls one model-account sign-in once.
///
/// Cost per call: one KV read while pending, plus one KV write only when
/// a vendor's `slow_down` changes the interval; on the first approved or terminally
/// refused poll, one KV delete, plus one D1 write replacing the
/// provider row on approval; no Durable Object or R2 operation; one vendor
/// subrequest while pending and for xAI on approval, two for `OpenAI` on
/// approval (poll plus authorization-code redemption). An ordinary pending
/// response writes nothing; a `slow_down` is the only pending answer that does.
#[skyzen::openapi]
async fn poll_model_oauth(
    State(user): State<CurrentUser>,
    State(config): State<ApiConfig>,
    State(vendors): State<Vendors>,
    params: Params,
    kv: Kv,
    db: Db,
) -> Outcome<ModelOauthProgress> {
    let attempt_id = match path_id(&params, "attempt_id") {
        Ok(id) => id,
        Err(error) => return Err(error).into(),
    };
    ask(&config, &vendors, &kv, &db, user.id, attempt_id)
        .await
        .into()
}

async fn ask(
    config: &ApiConfig,
    vendors: &Vendors,
    kv: &Kv,
    db: &Db,
    user: UserId,
    attempt_id: ModelOauthAttemptId,
) -> Result<ModelOauthProgress, ApiError> {
    let key = attempt_key(attempt_id);
    // Read rather than take: a poll that consumed the attempt would end the
    // sign-in every time the user had not approved it yet.
    let entry = expiring::get_entry::<Attempt>(kv, &key).await?;
    let Some(entry) = entry.filter(|entry| entry.value.user == user) else {
        return Err(ApiError::ModelOauthAttemptExpired);
    };
    let poll = Poll {
        config,
        vendors,
        kv,
        db,
        user,
        key: &key,
        expires_at_unix: entry.expires_at_unix,
    };

    match entry.value.secret {
        AttemptSecret::OpenAi {
            device_auth_id,
            user_code,
            interval_seconds,
        } => poll_openai(&poll, &device_auth_id, &user_code, interval_seconds).await,
        AttemptSecret::Xai {
            device_code,
            interval_seconds,
        } => poll_xai(&poll, device_code, interval_seconds).await,
    }
}

/// The request state one poll of a sign-in attempt runs against.
struct Poll<'a> {
    /// Where the client id and token cipher come from.
    config: &'a ApiConfig,
    /// The vendor clients the device flow is polled through.
    vendors: &'a Vendors,
    /// Where the attempt is stored.
    kv: &'a Kv,
    /// Where the linked account is written on approval.
    db: &'a Db,
    /// Who the attempt belongs to; it is rewritten under this user only.
    user: UserId,
    /// The attempt's key: deleted when the attempt is spent, rewritten at
    /// its stored deadline when a `slow_down` lengthens the interval.
    key: &'a str,
    /// The deadline the attempt was stored under.
    expires_at_unix: u64,
}

impl Poll<'_> {
    /// Rewrites the attempt with a lengthened poll interval, under the
    /// deadline it was stored with: backing off must never make the attempt
    /// live longer.
    async fn slow_down(&self, secret: AttemptSecret) -> Result<(), ApiError> {
        if self.expires_at_unix <= now_unix() {
            self.kv.delete(self.key).await?;
            return Err(ApiError::ModelOauthAttemptExpired);
        }
        expiring::put_at(
            self.kv,
            self.key,
            &Attempt {
                user: self.user,
                secret,
            },
            self.expires_at_unix,
        )
        .await?;
        Ok(())
    }
}

/// One poll of an `OpenAI` device authorization: pending until the code is
/// approved, then the approval is redeemed and the account stored.
async fn poll_openai(
    poll: &Poll<'_>,
    device_auth_id: &str,
    user_code: &str,
    interval_seconds: u64,
) -> Result<ModelOauthProgress, ApiError> {
    let progress = match poll
        .vendors
        .codex
        .poll_device_code(device_auth_id, user_code)
        .await
    {
        Ok(progress) => progress,
        Err(OpenAiError::Rejected { code, .. }) if code == "slow_down" => {
            // RFC 8628's wait answer, cumulative across polls: the attempt
            // persists under its own deadline, with the interval it tells
            // the next poll.
            let interval_seconds =
                interval_seconds.saturating_add(crate::vendors::SLOW_DOWN_INCREMENT_SECONDS);
            poll.slow_down(AttemptSecret::OpenAi {
                device_auth_id: device_auth_id.to_owned(),
                user_code: user_code.to_owned(),
                interval_seconds,
            })
            .await?;
            return Ok(ModelOauthProgress::Pending { interval_seconds });
        }
        Err(error) => {
            // Every OAuth refusal of a device poll is terminal: the
            // code is dead, declined or already spent. Spending the
            // attempt here stops later polls from asking the vendor
            // the same dead question until the TTL does it.
            if matches!(error, OpenAiError::Rejected { .. }) {
                poll.kv.delete(poll.key).await?;
            }
            if matches!(
                &error,
                OpenAiError::Rejected { code, .. } if code == "expired_token"
            ) {
                return Err(ApiError::ModelOauthAttemptExpired);
            }
            return Err(openai_model_error(error));
        }
    };
    let OpenAiPoll::Approved(code) = progress else {
        return Ok(ModelOauthProgress::Pending { interval_seconds });
    };

    // Approved once is approved for good: the code redeems exactly
    // once, so the attempt is spent here whether or not the exchange
    // then works.
    poll.kv.delete(poll.key).await?;
    let grant = poll
        .vendors
        .codex
        .exchange(TokenRequest::AuthorizationCode {
            code: &code.authorization_code,
            redirect_uri: openai::REDIRECT_URI,
            client_id: poll.config.codex_oauth_client_id(),
            code_verifier: &code.code_verifier,
        })
        .await
        .map_err(openai_model_error)?
        .issued()
        .map_err(openai_model_error)?;

    let label = grant
        .email_address()
        .unwrap_or_else(|| unnamed_account(ModelProvider::OpenAi));
    let credential = StoredModelCredential::from_openai_grant(&grant)?;
    let view = store(
        poll.db,
        poll.config,
        poll.user,
        &label,
        ModelProvider::OpenAi,
        &credential,
    )
    .await?;
    Ok(ModelOauthProgress::Linked(view))
}

/// One poll of an xAI device authorization: pending until approval, with a
/// `slow_down` persisted at the attempt's own deadline, then the approval's
/// tokens are stored as the account.
async fn poll_xai(
    poll: &Poll<'_>,
    device_code: String,
    interval_seconds: u64,
) -> Result<ModelOauthProgress, ApiError> {
    let progress = match poll
        .vendors
        .xai
        .poll_device_code(xai::CLIENT_ID, &device_code, interval_seconds)
        .await
    {
        Ok(progress) => progress,
        Err(error) => {
            let terminal = matches!(
                error,
                xai::XaiError::Denied | xai::XaiError::Expired | xai::XaiError::Rejected { .. }
            );
            if terminal {
                poll.kv.delete(poll.key).await?;
            }
            if matches!(error, xai::XaiError::Expired) {
                return Err(ApiError::ModelOauthAttemptExpired);
            }
            return Err(ApiError::from(error));
        }
    };
    let tokens = match progress {
        xai::DevicePoll::Pending {
            interval_seconds: next_interval,
        } => {
            // RFC 8628 slow_down is cumulative client state, while this
            // handler is one stateless poll at a time. Persist only a
            // changed interval, under the authorization's original
            // deadline: backing off must never make the attempt live
            // longer.
            if next_interval != interval_seconds {
                poll.slow_down(AttemptSecret::Xai {
                    device_code,
                    interval_seconds: next_interval,
                })
                .await?;
            }
            return Ok(ModelOauthProgress::Pending {
                interval_seconds: next_interval,
            });
        }
        xai::DevicePoll::Approved(tokens) => tokens,
    };

    // The device code is single-use; the attempt is spent whether or not
    // storing the grant then works.
    poll.kv.delete(poll.key).await?;
    let grant = tokens.issued(now_unix())?;
    let label = grant
        .email_address()
        .unwrap_or_else(|| unnamed_account(ModelProvider::Xai));
    let credential = StoredModelCredential::from_xai_grant(&grant);
    let view = store(
        poll.db,
        poll.config,
        poll.user,
        &label,
        ModelProvider::Xai,
        &credential,
    )
    .await?;
    Ok(ModelOauthProgress::Linked(view))
}

/// Authenticated unified model-account routes.
pub fn routes() -> Vec<RouteNode> {
    Route::new((
        "/v1/model-accounts".at(list_model_accounts),
        "/v1/model-accounts/{id}".delete(unlink_model_account),
        "/v1/model-accounts/{provider}/oauth/start".post(start_model_oauth),
        "/v1/model-accounts/oauth/{attempt_id}".at(poll_model_oauth),
    ))
    .into_route_nodes()
}

#[cfg(test)]
mod cas_tests {
    use flyco_core::ModelProvider;
    use skyzen_services::Db;

    use crate::clock::now_unix;
    use crate::model_accounts::{StoredModelCredential, renewed, store, stored_row};
    use crate::testing::{
        CODEX_ACCESS_TOKEN, CODEX_ACCOUNT_ID, CODEX_ID_TOKEN, CODEX_REFRESH_TOKEN, CodexBehaviour,
        TestCodex, TestXai, XAI_ACCESS_TOKEN, XAI_ID_TOKEN, XAI_REFRESH_TOKEN, migrate, seed_user,
        test_config, test_vendors,
    };
    use crate::xai::XaiClient;

    fn chatgpt(
        access_token: &str,
        refresh_token: &str,
        expires_at_unix: u64,
    ) -> StoredModelCredential {
        StoredModelCredential::OpenAiOauth {
            id_token: CODEX_ID_TOKEN.to_owned(),
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.to_owned(),
            account_id: CODEX_ACCOUNT_ID.to_owned(),
            expires_at_unix,
        }
    }

    fn grok(
        access_token: &str,
        refresh_token: &str,
        expires_at_unix: u64,
    ) -> StoredModelCredential {
        StoredModelCredential::XaiOauth {
            id_token: Some(XAI_ID_TOKEN.to_owned()),
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.to_owned(),
            expires_at_unix,
        }
    }

    #[test]
    fn stored_credential_modes_are_single_product_words() {
        let openai = serde_json::to_value(chatgpt("access", "refresh", 1)).expect("encode");
        let xai = serde_json::to_value(grok("access", "refresh", 1)).expect("encode");
        assert_eq!(openai["mode"], "openai_oauth");
        assert_eq!(xai["mode"], "xai_oauth");
    }

    #[skyzen::test]
    async fn chatgpt_refresh_cas_and_reload_handle_racing_rotations(db: Db) {
        migrate(&db).await;
        let user = seed_user(&db).await;
        let config = test_config();
        let vendors = test_vendors();
        let initial = chatgpt(
            CODEX_ACCESS_TOKEN,
            CODEX_REFRESH_TOKEN,
            now_unix().saturating_sub(10),
        );
        store(
            &db,
            &config,
            user.id,
            "ChatGPT",
            ModelProvider::OpenAi,
            &initial,
        )
        .await
        .expect("store the initial grant");
        let (stale_sealed, _) = stored_row(&db, &config, user.id, ModelProvider::OpenAi)
            .await
            .expect("read the initial grant")
            .expect("the account is linked");
        let winning = chatgpt(
            "winning-chatgpt-access",
            "winning-chatgpt-refresh",
            now_unix() + 3_600,
        );
        store(
            &db,
            &config,
            user.id,
            "ChatGPT",
            ModelProvider::OpenAi,
            &winning,
        )
        .await
        .expect("simulate the racing rotation");

        let reloaded = renewed(
            &db,
            &config,
            &vendors,
            user.id,
            ModelProvider::OpenAi,
            &stale_sealed,
            &initial,
        )
        .await
        .expect("a compare-and-swap miss reloads the winning grant");
        assert_eq!(reloaded, winning);

        let mut refusing = test_vendors();
        refusing.codex = crate::openai::CodexClient::Fake(TestCodex {
            behaviour: CodexBehaviour::Refused,
        });
        let reloaded_after_refusal = renewed(
            &db,
            &config,
            &refusing,
            user.id,
            ModelProvider::OpenAi,
            &stale_sealed,
            &initial,
        )
        .await
        .expect("a spent-token refusal after the row moved reloads it");
        assert_eq!(reloaded_after_refusal, winning);

        let (current_sealed, _) = stored_row(&db, &config, user.id, ModelProvider::OpenAi)
            .await
            .expect("read the current grant")
            .expect("the account is linked");
        let revoked = renewed(
            &db,
            &config,
            &refusing,
            user.id,
            ModelProvider::OpenAi,
            &current_sealed,
            &winning,
        )
        .await;
        assert!(
            revoked.is_err(),
            "a refusal on an unchanged row is a genuine revocation, not a race"
        );
    }

    #[skyzen::test]
    async fn grok_refresh_cas_and_reload_handle_racing_rotations(db: Db) {
        migrate(&db).await;
        let user = seed_user(&db).await;
        let config = test_config();
        let vendors = test_vendors();
        let initial = grok(
            XAI_ACCESS_TOKEN,
            XAI_REFRESH_TOKEN,
            now_unix().saturating_sub(10),
        );
        store(&db, &config, user.id, "Grok", ModelProvider::Xai, &initial)
            .await
            .expect("store the initial grant");
        let (stale_sealed, _) = stored_row(&db, &config, user.id, ModelProvider::Xai)
            .await
            .expect("read the initial grant")
            .expect("the account is linked");
        let winning = grok(
            "winning-grok-access",
            "winning-grok-refresh",
            now_unix() + 3_600,
        );
        store(&db, &config, user.id, "Grok", ModelProvider::Xai, &winning)
            .await
            .expect("simulate the racing rotation");

        let reloaded = renewed(
            &db,
            &config,
            &vendors,
            user.id,
            ModelProvider::Xai,
            &stale_sealed,
            &initial,
        )
        .await
        .expect("a compare-and-swap miss reloads the winning grant");
        assert_eq!(reloaded, winning);

        let mut refusing = test_vendors();
        refusing.xai = XaiClient::Fake(TestXai::refused());
        let reloaded_after_refusal = renewed(
            &db,
            &config,
            &refusing,
            user.id,
            ModelProvider::Xai,
            &stale_sealed,
            &initial,
        )
        .await
        .expect("a spent-token refusal after the row moved reloads it");
        assert_eq!(reloaded_after_refusal, winning);

        let (current_sealed, _) = stored_row(&db, &config, user.id, ModelProvider::Xai)
            .await
            .expect("read the current grant")
            .expect("the account is linked");
        let revoked = renewed(
            &db,
            &config,
            &refusing,
            user.id,
            ModelProvider::Xai,
            &current_sealed,
            &winning,
        )
        .await;
        assert!(
            revoked.is_err(),
            "a refusal on an unchanged row is a genuine revocation, not a race"
        );
    }
}
