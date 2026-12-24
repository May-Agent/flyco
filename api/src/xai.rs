//! The xAI side of a Grok sign-in.
//!
//! xAI exposes the OAuth device-authorization grant RFC 8628 defines, with
//! the public Grok CLI client as the client every third-party application
//! reuses: there is no self-service OAuth application registration behind
//! it. Three requests implement the flow:
//!
//! 1. [`device_code_request`] creates the authorization and returns the
//!    code the user types.
//! 2. [`device_token_request`] asks whether it has been approved. RFC
//!    8628's `authorization_pending` and `slow_down` are both "wait", with
//!    `slow_down` using the new minimum xAI states, or the increment the
//!    RFC states when it states none.
//! 3. [`refresh_request`] redeems the stored refresh token for the next
//!    access token.
//!
//! Everything that leaves the control plane goes through an
//! [`HttpTransport`](flyco_provider::HttpTransport), as [`crate::openai`]
//! does, so tests pin the exact bytes xAI is sent rather than mocking the
//! meaning a layer above them.
//!
//! # Reading a token without verifying it
//!
//! The access token's `exp` and the id token's `email` are read without
//! signature verification for the same reason [`crate::openai`] reads
//! `OpenAI`'s: the tokens arrive in the TLS answer to a request this module
//! just made to `auth.x.ai`, and flyco uses the claims only to label the
//! account and schedule renewal, never to make an authorization decision.

use core::future::Future;

use flyco_provider::http::{HttpRequest, HttpResponse, Method};
use flyco_provider::{HttpError, HttpTransport, LiveTransport};
use jwt_compact::{Empty, UntrustedToken};
use serde::Deserialize;

/// Where a device authorization is created.
const DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";

/// Where the device grant is polled and a refresh token is redeemed.
const TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";

/// The public Grok CLI OAuth client xAI expects third-party applications
/// to present. xAI offers no self-service registration for another one.
pub const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

/// The scopes the Grok CLI requests: identity, a refresh token, and API
/// access for the account the subscription belongs to.
pub const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

/// The device grant type RFC 8628 names.
const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// How often to poll when xAI states no interval of its own.
pub const DEFAULT_POLL_INTERVAL_SECONDS: u64 = 5;

/// The shortest interval flyco will report, whatever xAI states.
///
/// RFC 8628 permits the server to omit `interval`; it does not permit a
/// client to turn that omission into a busy loop. The browser polls the
/// control plane, so flyco's own two-second floor applies on top of the
/// RFC.
pub const MIN_POLL_INTERVAL_SECONDS: u64 = 2;

/// The access-token lifetime xAI's public OAuth clients assume when a token
/// response omits `expires_in`.
pub const DEFAULT_TOKEN_LIFETIME_SECONDS: u64 = 3_600;

/// One device authorization, as xAI creates it.
#[derive(Clone, Deserialize)]
pub struct DeviceAuthorization {
    /// Redeemed by polling. Secret: it is half of what redeems the grant,
    /// so it never reaches the browser.
    pub device_code: String,
    /// The one-time code the user types at [`Self::verification_uri`].
    pub user_code: String,
    /// Where the user approves the code.
    pub verification_uri: String,
    /// The approval URL with the code already filled in, when xAI provides
    /// one.
    pub verification_uri_complete: Option<String>,
    /// Seconds before the authorization expires. RFC 8628 requires the
    /// field; it is optional here only so a missing one can be rejected as
    /// malformed rather than silently given a lifetime flyco invented.
    pub expires_in: Option<u64>,
    /// Seconds between polls.
    pub interval: Option<u64>,
}

impl core::fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeviceAuthorization")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .finish_non_exhaustive()
    }
}

impl DeviceAuthorization {
    /// Seconds to wait between polls, inside the floor flyco enforces.
    #[must_use]
    pub fn interval_seconds(&self) -> u64 {
        self.interval
            .filter(|seconds| *seconds > 0)
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS)
            .max(MIN_POLL_INTERVAL_SECONDS)
    }

    /// Seconds the authorization may be approved for. RFC 8628 makes
    /// `expires_in` required, so a missing or zero lifetime is no device
    /// authorization flyco can poll boundedly.
    #[must_use]
    pub fn lifetime_seconds(&self) -> Option<u64> {
        self.expires_in.filter(|seconds| *seconds > 0)
    }
}

/// What one poll of a device authorization found.
#[derive(Debug, Clone)]
pub enum DevicePoll {
    /// Nobody has approved the code yet; wait this many seconds before the
    /// next poll. `slow_down` has already been folded into the value.
    Pending {
        /// Seconds to wait before polling again.
        interval_seconds: u64,
    },
    /// The code was approved, and this is the grant it produced.
    Approved(TokenSet),
}

/// A complete OAuth token set, as xAI returns one.
#[derive(Clone, Deserialize)]
pub struct TokenSet {
    /// The bearer token API requests run under.
    pub access_token: Option<String>,
    /// Redeemed for the next set.
    pub refresh_token: Option<String>,
    /// The `OpenID` Connect id token, when xAI returns one.
    pub id_token: Option<String>,
    /// Lifetime of the access token in seconds, when xAI states it.
    pub expires_in: Option<u64>,
}

impl core::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TokenSet")
            .field("rotated_refresh_token", &self.refresh_token.is_some())
            .finish_non_exhaustive()
    }
}

impl TokenSet {
    /// The complete grant a device authorization must have produced.
    ///
    /// # Errors
    ///
    /// Returns [`XaiError::Malformed`] if the answer carries no access or
    /// refresh token, an empty one, or a zero lifetime. An omitted expiry is
    /// never a reason to refuse the grant: the
    /// token's own `exp` is exact when it has one, and otherwise xAI's
    /// public clients use a one-hour lifetime for a missing `expires_in`.
    pub fn issued(self, now: u64) -> Result<Grant, XaiError> {
        self.require_positive_lifetime()?;
        let access_token = Self::required_token(
            self.access_token,
            "the token response carries no access_token",
        )?;
        let expires_at_unix = Self::access_expires_at_unix(self.expires_in, &access_token, now);
        Ok(Grant {
            access_token,
            refresh_token: Self::required_token(
                self.refresh_token,
                "the token response carries no refresh_token",
            )?,
            id_token: Self::optional_token(
                self.id_token,
                "the token response carries an empty id_token",
            )?,
            expires_at_unix,
        })
    }

    /// `previous`, with whatever this refresh rotated written over it.
    ///
    /// xAI may omit the id or refresh token when it does not rotate them; the
    /// existing one stays. The access token may not be omitted: renewal is
    /// precisely the act of replacing it, and keeping the dying one would be
    /// no renewal.
    ///
    /// # Errors
    ///
    /// Returns [`XaiError::Malformed`] if the refresh answer carries no
    /// access token, an empty token, or a zero lifetime.
    pub fn rotated(self, previous: &Grant, now: u64) -> Result<Grant, XaiError> {
        self.require_positive_lifetime()?;
        let access_token = Self::required_token(
            self.access_token,
            "the refresh response carries no access_token",
        )?;
        let refresh_token = match self.refresh_token {
            Some(token) if token.is_empty() => {
                return Err(XaiError::Malformed(
                    "the refresh response carries an empty refresh_token",
                ));
            }
            Some(token) => token,
            None => previous.refresh_token.clone(),
        };
        let expires_at_unix = Self::access_expires_at_unix(self.expires_in, &access_token, now);
        let id_token = Self::optional_token(
            self.id_token,
            "the refresh response carries an empty id_token",
        )?
        .or_else(|| previous.id_token.clone());
        Ok(Grant {
            access_token,
            refresh_token,
            id_token,
            expires_at_unix,
        })
    }

    /// A token field xAI must not omit or empty.
    fn required_token(token: Option<String>, message: &'static str) -> Result<String, XaiError> {
        match token {
            Some(token) if !token.is_empty() => Ok(token),
            _ => Err(XaiError::Malformed(message)),
        }
    }

    /// An optional token field xAI must not empty when it carries one.
    fn optional_token(
        token: Option<String>,
        message: &'static str,
    ) -> Result<Option<String>, XaiError> {
        match token {
            Some(token) if token.is_empty() => Err(XaiError::Malformed(message)),
            token => Ok(token),
        }
    }

    /// Refuses a stated lifetime of zero; an omitted one has xAI's public
    /// client default instead.
    fn require_positive_lifetime(&self) -> Result<(), XaiError> {
        if self.expires_in == Some(0) {
            return Err(XaiError::Malformed(
                "the token response carries a zero expires_in",
            ));
        }
        Ok(())
    }

    /// When this answer's access token stops working.
    ///
    /// The token itself is authoritative when it is a JWT; `expires_in` is
    /// the fallback for an opaque one, and xAI's public-client default is
    /// the fallback for a response that omits it.
    fn access_expires_at_unix(expires_in: Option<u64>, access_token: &str, now: u64) -> u64 {
        access_expiry(access_token).unwrap_or_else(|| {
            now.saturating_add(expires_in.unwrap_or(DEFAULT_TOKEN_LIFETIME_SECONDS))
        })
    }
}

/// The OAuth grant a Grok sign-in is made of.
#[derive(Clone, PartialEq, Eq)]
pub struct Grant {
    /// The bearer token API requests run under, until
    /// [`expires_at_unix`](Self::expires_at_unix).
    pub access_token: String,
    /// Redeemed for the next set.
    pub refresh_token: String,
    /// The `OpenID` Connect id token, when xAI returned one.
    pub id_token: Option<String>,
    /// When the access token stops working, seconds since the Unix epoch.
    pub expires_at_unix: u64,
}

impl core::fmt::Debug for Grant {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Grant").finish_non_exhaustive()
    }
}

/// The identity claims of an xAI id token flyco reads.
#[derive(Debug, Default, Deserialize)]
struct IdClaims {
    #[serde(default)]
    email: Option<String>,
}

impl Grant {
    /// The address to label the linked account with, if the id token names
    /// one.
    #[must_use]
    pub fn email_address(&self) -> Option<String> {
        crate::jwt::claims::<IdClaims>(self.id_token.as_deref()?)
            .ok()
            .and_then(|claims| claims.email)
    }
}

/// The `exp` of a JWT access token, when it has one.
///
/// xAI's `expires_in` is the fallback rather than the source of truth: the
/// token itself is what the API will enforce.
fn access_expiry(token: &str) -> Option<u64> {
    let untrusted = UntrustedToken::new(token).ok()?;
    let expiration = untrusted
        .deserialize_claims_unchecked::<Empty>()
        .ok()?
        .expiration?;
    u64::try_from(expiration.timestamp()).ok()
}

/// The OAuth error document a refusal carries.
#[derive(Debug, Clone, Deserialize)]
struct OauthError {
    error: String,
    error_description: Option<String>,
    /// Some servers answer `slow_down` with the new required minimum rather
    /// than leaving the increment entirely to the client.
    #[serde(default)]
    interval: Option<u64>,
}

/// Why a call to xAI did not produce what flyco asked for.
#[derive(Debug, thiserror::Error)]
pub enum XaiError {
    /// The request never completed, or the response was not the expected
    /// JSON.
    #[error("xAI request failed: {0}")]
    Transport(String),
    /// The user declined the device authorization.
    #[error("the Grok sign-in was declined")]
    Denied,
    /// The device authorization expired before it was approved.
    #[error("the Grok sign-in expired before it was approved")]
    Expired,
    /// xAI refused the grant and said why.
    #[error("{code}: {description}")]
    Rejected {
        /// xAI's machine-readable error code.
        code: String,
        /// xAI's human-readable explanation.
        description: String,
    },
    /// xAI answered with something flyco cannot use.
    #[error("xAI answered with something flyco cannot use: {0}")]
    Malformed(&'static str),
    /// xAI answered with a status flyco cannot interpret.
    #[error("xAI responded with HTTP {0}")]
    Status(u16),
}

impl From<HttpError> for XaiError {
    fn from(error: HttpError) -> Self {
        Self::Transport(error.to_string())
    }
}

/// Describes the device-authorization creation as an [`HttpRequest`].
#[must_use]
pub fn device_code_request(client_id: &str) -> HttpRequest {
    HttpRequest::new(Method::Post, DEVICE_CODE_URL)
        .header("accept", "application/json")
        .form_body(&[
            ("client_id", client_id),
            ("scope", SCOPE),
            ("referrer", "flyco"),
        ])
}

/// Describes one poll of a device authorization as an [`HttpRequest`].
#[must_use]
pub fn device_token_request(client_id: &str, device_code: &str) -> HttpRequest {
    HttpRequest::new(Method::Post, TOKEN_URL)
        .header("accept", "application/json")
        .form_body(&[
            ("grant_type", DEVICE_CODE_GRANT),
            ("client_id", client_id),
            ("device_code", device_code),
        ])
}

/// Describes one refresh-token redemption as an [`HttpRequest`].
#[must_use]
pub fn refresh_request(client_id: &str, refresh_token: &str) -> HttpRequest {
    HttpRequest::new(Method::Post, TOKEN_URL)
        .header("accept", "application/json")
        .form_body(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ])
}

/// Turns a refusal into the reason xAI gave for it.
fn refusal(response: &HttpResponse) -> XaiError {
    response
        .json::<OauthError>()
        .map_or(XaiError::Status(response.status), |failure| {
            match failure.error.as_str() {
                "access_denied" | "authorization_denied" => XaiError::Denied,
                "expired_token" => XaiError::Expired,
                _ => XaiError::Rejected {
                    description: failure
                        .error_description
                        .unwrap_or_else(|| "no description".to_owned()),
                    code: failure.error,
                },
            }
        })
}

/// Reads a JSON body, or reports why the exchange failed.
fn decoded<T: serde::de::DeserializeOwned>(response: &HttpResponse) -> Result<T, XaiError> {
    if response.is_success() {
        return response
            .json::<T>()
            .map_err(|error| XaiError::Transport(error.to_string()));
    }
    Err(refusal(response))
}

/// The URL the parser vouched for, when `value` is an absolute HTTPS URL.
///
/// The browser opens this URL verbatim. xAI answers it over TLS, but the
/// value is still vendor-supplied input at the trust boundary, so only an
/// absolute HTTPS URL may become a link. The parser's normalization is what
/// is stored rather than the raw string: it is the URL the parser just
/// vouched for.
fn https_url(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    (parsed.scheme() == "https").then(|| parsed.to_string())
}

/// Creates one device authorization over any transport.
///
/// # Errors
///
/// Returns [`XaiError`] if the exchange fails or xAI answers with something
/// flyco cannot use.
pub async fn request_device_code_over<T: HttpTransport>(
    transport: &T,
    client_id: &str,
) -> Result<DeviceAuthorization, XaiError> {
    let response = transport.send(device_code_request(client_id)).await?;
    let mut authorization: DeviceAuthorization = decoded(&response)?;
    if authorization.device_code.trim().is_empty()
        || authorization.user_code.trim().is_empty()
        || authorization.verification_uri.trim().is_empty()
    {
        return Err(XaiError::Malformed(
            "the device authorization is missing its code or verification URL",
        ));
    }
    if authorization.lifetime_seconds().is_none() {
        return Err(XaiError::Malformed(
            "the device authorization is missing its lifetime",
        ));
    }
    let Some(verification_uri) = https_url(&authorization.verification_uri) else {
        return Err(XaiError::Malformed(
            "the device authorization's verification URL is not HTTPS",
        ));
    };
    let verification_uri_complete = authorization
        .verification_uri_complete
        .as_deref()
        .map(|complete| {
            https_url(complete).ok_or(XaiError::Malformed(
                "the device authorization's verification URL is not HTTPS",
            ))
        })
        .transpose()?;
    authorization.verification_uri = verification_uri;
    authorization.verification_uri_complete = verification_uri_complete;
    Ok(authorization)
}

/// Polls one device authorization once over any transport.
///
/// RFC 8628's two wait answers are both pending here; `slow_down` is
/// reported with its lengthened interval so the browser does not need to
/// know the rule.
///
/// # Errors
///
/// Returns [`XaiError`] if the exchange fails, the user declines, the
/// authorization expires, or xAI answers anything else.
pub async fn poll_device_code_over<T: HttpTransport>(
    transport: &T,
    client_id: &str,
    device_code: &str,
    interval_seconds: u64,
) -> Result<DevicePoll, XaiError> {
    let response = transport
        .send(device_token_request(client_id, device_code))
        .await?;
    if response.is_success() {
        return Ok(DevicePoll::Approved(decoded(&response)?));
    }

    if let Ok(failure) = response.json::<OauthError>() {
        match failure.error.as_str() {
            "authorization_pending" => {
                return Ok(DevicePoll::Pending { interval_seconds });
            }
            "slow_down" => {
                // The RFC's increment is cumulative; a stated interval is an
                // absolute minimum on top of it, never a shorter wait.
                let lengthened = interval_seconds
                    .saturating_add(crate::vendors::SLOW_DOWN_INCREMENT_SECONDS)
                    .max(failure.interval.unwrap_or_default());
                return Ok(DevicePoll::Pending {
                    interval_seconds: lengthened,
                });
            }
            _ => {}
        }
    }
    Err(refusal(&response))
}

/// Redeems one refresh token over any transport.
///
/// # Errors
///
/// Returns [`XaiError`] if the exchange fails or xAI refuses the grant.
pub async fn refresh_over<T: HttpTransport>(
    transport: &T,
    client_id: &str,
    refresh_token: &str,
) -> Result<TokenSet, XaiError> {
    let response = transport
        .send(refresh_request(client_id, refresh_token))
        .await?;
    decoded(&response)
}

/// The three calls the Grok sign-in and the refresh-on-use path make.
pub trait XaiOauth: Send + Sync + Clone + 'static {
    /// Creates a device authorization.
    ///
    /// # Errors
    ///
    /// Returns [`XaiError`] if the call fails or xAI answers with something
    /// flyco cannot use.
    fn request_device_code(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<DeviceAuthorization, XaiError>> + Send;

    /// Asks once whether a device authorization has been approved.
    ///
    /// # Errors
    ///
    /// Returns [`XaiError`] if the call fails, the user declines, or the
    /// authorization expires.
    fn poll_device_code(
        &self,
        client_id: &str,
        device_code: &str,
        interval_seconds: u64,
    ) -> impl Future<Output = Result<DevicePoll, XaiError>> + Send;

    /// Redeems a refresh token.
    ///
    /// # Errors
    ///
    /// Returns [`XaiError`] if the exchange fails or xAI refuses the grant.
    fn refresh(
        &self,
        client_id: &str,
        refresh_token: &str,
    ) -> impl Future<Output = Result<TokenSet, XaiError>> + Send;
}

/// The production client, speaking HTTP through zenwave — hyper natively,
/// Fetch inside the Worker.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZenwaveXai {
    transport: LiveTransport,
}

impl ZenwaveXai {
    /// Creates the client.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            transport: LiveTransport::new(),
        }
    }
}

impl XaiOauth for ZenwaveXai {
    async fn request_device_code(&self, client_id: &str) -> Result<DeviceAuthorization, XaiError> {
        request_device_code_over(&self.transport, client_id).await
    }

    async fn poll_device_code(
        &self,
        client_id: &str,
        device_code: &str,
        interval_seconds: u64,
    ) -> Result<DevicePoll, XaiError> {
        poll_device_code_over(&self.transport, client_id, device_code, interval_seconds).await
    }

    async fn refresh(&self, client_id: &str, refresh_token: &str) -> Result<TokenSet, XaiError> {
        refresh_over(&self.transport, client_id, refresh_token).await
    }
}

/// The xAI client the router and the provisioning consumer carry.
///
/// An enum rather than a type parameter for the same reason
/// [`CodexClient`](crate::openai::CodexClient) is one: `#[skyzen::openapi]`
/// cannot annotate a generic handler.
#[derive(Debug, Clone)]
pub enum XaiClient {
    /// Talks to `auth.x.ai`.
    Live(ZenwaveXai),
    /// Answers from fixtures, for tests.
    #[cfg(test)]
    Fake(crate::testing::TestXai),
}

impl Default for XaiClient {
    fn default() -> Self {
        Self::Live(ZenwaveXai::new())
    }
}

impl XaiOauth for XaiClient {
    async fn request_device_code(&self, client_id: &str) -> Result<DeviceAuthorization, XaiError> {
        match self {
            Self::Live(client) => client.request_device_code(client_id).await,
            #[cfg(test)]
            Self::Fake(client) => client.request_device_code(client_id).await,
        }
    }

    async fn poll_device_code(
        &self,
        client_id: &str,
        device_code: &str,
        interval_seconds: u64,
    ) -> Result<DevicePoll, XaiError> {
        match self {
            Self::Live(client) => {
                client
                    .poll_device_code(client_id, device_code, interval_seconds)
                    .await
            }
            #[cfg(test)]
            Self::Fake(client) => {
                client
                    .poll_device_code(client_id, device_code, interval_seconds)
                    .await
            }
        }
    }

    async fn refresh(&self, client_id: &str, refresh_token: &str) -> Result<TokenSet, XaiError> {
        match self {
            Self::Live(client) => client.refresh(client_id, refresh_token).await,
            #[cfg(test)]
            Self::Fake(client) => client.refresh(client_id, refresh_token).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use flyco_provider::http::HttpResponse;
    use flyco_provider::testing::RecordedTransport;

    use super::{
        CLIENT_ID, DEVICE_CODE_GRANT, DevicePoll, MIN_POLL_INTERVAL_SECONDS, XaiError,
        device_code_request, poll_device_code_over, refresh_over, request_device_code_over,
    };

    /// A device authorization as xAI creates one.
    const DEVICE_CODE_BODY: &str = include_str!("../fixtures/xai/device_code.json");

    /// RFC 8628's outstanding-authorization answer.
    const PENDING_BODY: &str = include_str!("../fixtures/xai/authorization_pending.json");

    /// RFC 8628's back-off answer.
    const SLOW_DOWN_BODY: &str = include_str!("../fixtures/xai/slow_down.json");

    /// A token response as xAI returns one for an approved device grant.
    const TOKEN_BODY: &str = include_str!("../fixtures/xai/token.json");

    /// A token response as xAI returns one for a refresh.
    const REFRESHED_BODY: &str = include_str!("../fixtures/xai/refreshed.json");

    /// A refusal as xAI returns one.
    const REFUSAL_BODY: &str = include_str!("../fixtures/xai/invalid_grant.json");

    /// One field of a form-encoded body.
    fn field(body: &str, name: &str) -> String {
        url::form_urlencoded::parse(body.as_bytes())
            .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
            .unwrap_or_else(|| panic!("the form body carries `{name}`"))
    }

    #[test]
    fn a_device_code_request_is_the_rfc_form_grok_cli_sends() {
        let request = device_code_request(CLIENT_ID);
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(request.url, "https://auth.x.ai/oauth2/device/code");
        let body = request.body_text().expect("UTF-8");
        assert_eq!(field(body, "client_id"), CLIENT_ID);
        assert_eq!(
            field(body, "scope"),
            "openid profile email offline_access grok-cli:access api:access"
        );
        assert_eq!(field(body, "referrer"), "flyco");
    }

    #[skyzen::test]
    async fn a_device_authorization_carries_everything_the_page_needs() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(200, DEVICE_CODE_BODY)]);
        let device = request_device_code_over(&transport, CLIENT_ID)
            .await
            .expect("create a device authorization");

        assert_eq!(device.device_code, "dc_flyco-test-device");
        assert_eq!(device.user_code, "XAI-8QK2");
        assert_eq!(
            device.verification_uri,
            "https://accounts.x.ai/oauth2/device"
        );
        assert_eq!(
            device.verification_uri_complete.as_deref(),
            Some("https://accounts.x.ai/oauth2/device?user_code=XAI-8QK2")
        );
        assert_eq!(device.interval_seconds(), 5);
        assert_eq!(device.lifetime_seconds(), Some(900));
    }

    #[skyzen::test]
    async fn a_vendor_interval_under_the_browser_floor_is_raised() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(
            200,
            r#"{"device_code":"dc","user_code":"code","verification_uri":"https://accounts.x.ai/oauth2/device","expires_in":300,"interval":1}"#,
        )]);
        let device = request_device_code_over(&transport, CLIENT_ID)
            .await
            .expect("create a device authorization");
        assert_eq!(device.interval_seconds(), MIN_POLL_INTERVAL_SECONDS);
    }

    #[skyzen::test]
    async fn an_outstanding_device_authorization_polls_as_pending() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(400, PENDING_BODY)]);
        let poll = poll_device_code_over(&transport, CLIENT_ID, "dc", 5)
            .await
            .expect("poll an outstanding authorization");

        assert!(matches!(
            poll,
            DevicePoll::Pending {
                interval_seconds: 5
            }
        ));
        let request = transport.request(0);
        let body = request.body_text().expect("UTF-8");
        assert_eq!(field(body, "grant_type"), DEVICE_CODE_GRANT);
        assert_eq!(field(body, "client_id"), CLIENT_ID);
        assert_eq!(field(body, "device_code"), "dc");
    }

    #[skyzen::test]
    async fn slow_down_lengthens_the_interval_by_the_rfcs_increment() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(400, SLOW_DOWN_BODY)]);
        let poll = poll_device_code_over(&transport, CLIENT_ID, "dc", 5)
            .await
            .expect("poll after slow_down");

        assert!(matches!(
            poll,
            DevicePoll::Pending {
                interval_seconds: 10
            }
        ));
    }

    #[skyzen::test]
    async fn a_slow_down_interval_the_server_states_replaces_the_current_one() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(
            400,
            r#"{"error":"slow_down","interval":12}"#,
        )]);
        let poll = poll_device_code_over(&transport, CLIENT_ID, "dc", 5)
            .await
            .expect("poll after slow_down");

        assert!(matches!(
            poll,
            DevicePoll::Pending {
                interval_seconds: 12
            }
        ));
    }

    #[skyzen::test]
    async fn a_slow_down_interval_under_the_incremented_wait_cannot_shorten_it() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(
            400,
            r#"{"error":"slow_down","interval":1}"#,
        )]);
        let poll = poll_device_code_over(&transport, CLIENT_ID, "dc", 10)
            .await
            .expect("poll after slow_down");

        assert!(matches!(
            poll,
            DevicePoll::Pending {
                interval_seconds: 15
            }
        ));
    }

    #[skyzen::test]
    async fn an_approved_device_authorization_yields_a_complete_grant() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(200, TOKEN_BODY)]);
        let poll = poll_device_code_over(&transport, CLIENT_ID, "dc", 5)
            .await
            .expect("poll an approved authorization");
        let DevicePoll::Approved(tokens) = poll else {
            panic!("an approved authorization must poll as approved");
        };

        let grant = tokens.issued(1_787_000_000).expect("a complete grant");
        assert_eq!(grant.refresh_token, "xrt_flyco-test-issued");
        assert_eq!(grant.email_address().as_deref(), Some("me@lexo.cool"));
        assert_eq!(grant.expires_at_unix, 1_893_456_000);
    }

    #[skyzen::test]
    async fn a_refresh_posts_the_standard_form_and_rotates_the_grant() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(200, REFRESHED_BODY)]);
        let tokens = refresh_over(&transport, CLIENT_ID, "xrt_flyco-test-issued")
            .await
            .expect("refresh the grant");

        let request = transport.request(0);
        let body = request.body_text().expect("UTF-8");
        assert_eq!(request.url, "https://auth.x.ai/oauth2/token");
        assert_eq!(field(body, "grant_type"), "refresh_token");
        assert_eq!(field(body, "client_id"), CLIENT_ID);
        assert_eq!(field(body, "refresh_token"), "xrt_flyco-test-issued");

        let previous = super::Grant {
            access_token: "stale-access".to_owned(),
            refresh_token: "xrt_flyco-test-issued".to_owned(),
            id_token: Some("the-id".to_owned()),
            expires_at_unix: 1,
        };
        let rotated = tokens
            .rotated(&previous, 1_787_000_000)
            .expect("a refreshed grant");
        assert_eq!(rotated.refresh_token, "xrt_flyco-test-renewed");
        assert_eq!(rotated.id_token.as_deref(), Some("the-id"));
        assert_eq!(rotated.expires_at_unix, 1_893_459_600);
    }

    #[test]
    fn empty_tokens_and_zero_lifetimes_are_malformed_not_grants() {
        for expires_in in [None, Some(0)] {
            let tokens = super::TokenSet {
                access_token: Some(String::new()),
                refresh_token: Some("refresh".to_owned()),
                id_token: None,
                expires_in,
            };
            assert!(matches!(tokens.issued(1_000), Err(XaiError::Malformed(_))));
        }

        let tokens = super::TokenSet {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            id_token: None,
            expires_in: Some(0),
        };
        assert!(matches!(tokens.issued(1_000), Err(XaiError::Malformed(_))));
    }

    #[test]
    fn a_refresh_that_does_not_rotate_the_refresh_token_keeps_it() {
        let previous = super::Grant {
            access_token: "dying-access".to_owned(),
            refresh_token: "same-refresh".to_owned(),
            id_token: None,
            expires_at_unix: 1,
        };
        let tokens = super::TokenSet {
            access_token: Some("fresh-access".to_owned()),
            refresh_token: None,
            id_token: None,
            expires_in: Some(3_600),
        };

        let rotated = tokens.rotated(&previous, 1_000).expect("a renewed grant");
        assert_eq!(rotated.refresh_token, "same-refresh");
    }

    #[test]
    fn an_empty_optional_token_is_malformed_not_absent() {
        let tokens = super::TokenSet {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            id_token: Some(String::new()),
            expires_in: Some(3_600),
        };
        assert!(matches!(tokens.issued(1_000), Err(XaiError::Malformed(_))));

        let previous = super::Grant {
            access_token: "dying-access".to_owned(),
            refresh_token: "refresh".to_owned(),
            id_token: Some("the-id".to_owned()),
            expires_at_unix: 1,
        };
        let tokens = super::TokenSet {
            access_token: Some("access".to_owned()),
            refresh_token: None,
            id_token: Some(String::new()),
            expires_in: Some(3_600),
        };
        assert!(matches!(
            tokens.rotated(&previous, 1_000),
            Err(XaiError::Malformed(_))
        ));
    }

    #[test]
    fn a_refresh_without_an_access_token_is_not_a_renewal() {
        let previous = super::Grant {
            access_token: "dying-access".to_owned(),
            refresh_token: "refresh".to_owned(),
            id_token: None,
            expires_at_unix: 1,
        };
        let tokens = super::TokenSet {
            access_token: None,
            refresh_token: None,
            id_token: None,
            expires_in: Some(3_600),
        };

        assert!(matches!(
            tokens.rotated(&previous, 1_000),
            Err(XaiError::Malformed(_))
        ));
    }

    #[test]
    fn a_token_response_without_expiry_uses_xais_public_client_default() {
        let tokens = super::TokenSet {
            access_token: Some("opaque-access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            id_token: None,
            expires_in: None,
        };

        let grant = tokens.issued(1_000).expect("a complete grant");
        assert_eq!(
            grant.expires_at_unix,
            1_000 + super::DEFAULT_TOKEN_LIFETIME_SECONDS
        );
    }

    #[skyzen::test]
    async fn a_refusal_keeps_xais_own_reason() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(400, REFUSAL_BODY)]);
        let error = refresh_over(&transport, CLIENT_ID, "stale")
            .await
            .expect_err("a refused grant");

        assert!(matches!(
            error,
            XaiError::Rejected { code, description }
                if code == "invalid_grant" && description.contains("expired")
        ));
    }

    #[skyzen::test]
    async fn a_verification_url_is_stored_as_the_url_the_parser_vouched_for() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(
            200,
            r#"{"device_code":"dc","user_code":"code","verification_uri":"HTTPS://ACCOUNTS.X.AI/oauth2/device","expires_in":300}"#,
        )]);
        let device = request_device_code_over(&transport, CLIENT_ID)
            .await
            .expect("create a device authorization");

        assert_eq!(
            device.verification_uri,
            "https://accounts.x.ai/oauth2/device"
        );
    }

    #[skyzen::test]
    async fn a_non_https_verification_url_never_becomes_a_browser_link() {
        for body in [
            r#"{"device_code":"dc","user_code":"code","verification_uri":"javascript:alert(1)","expires_in":300}"#,
            r#"{"device_code":"dc","user_code":"code","verification_uri":"https://accounts.x.ai/oauth2/device","verification_uri_complete":"javascript:alert(1)","expires_in":300}"#,
        ] {
            let transport = RecordedTransport::new(vec![HttpResponse::new(200, body)]);
            let error = request_device_code_over(&transport, CLIENT_ID)
                .await
                .expect_err("a non-HTTPS verification URL");

            assert!(matches!(error, XaiError::Malformed(_)));
        }
    }

    #[skyzen::test]
    async fn a_device_authorization_without_a_lifetime_is_not_a_sign_in() {
        for body in [
            r#"{"device_code":"dc","user_code":"code","verification_uri":"https://accounts.x.ai/oauth2/device"}"#,
            r#"{"device_code":"dc","user_code":"code","verification_uri":"https://accounts.x.ai/oauth2/device","expires_in":0}"#,
        ] {
            let transport = RecordedTransport::new(vec![HttpResponse::new(200, body)]);
            let error = request_device_code_over(&transport, CLIENT_ID)
                .await
                .expect_err("a device authorization without a positive lifetime");

            assert!(matches!(error, XaiError::Malformed(_)));
        }
    }

    #[skyzen::test]
    async fn a_device_authorization_missing_its_code_is_not_a_sign_in() {
        let transport = RecordedTransport::new(vec![HttpResponse::new(
            200,
            "{\"device_code\":\"\",\"user_code\":\"\",\"verification_uri\":\"\",\"expires_in\":300}",
        )]);
        let error = request_device_code_over(&transport, CLIENT_ID)
            .await
            .expect_err("a malformed device authorization");

        assert!(matches!(error, XaiError::Malformed(_)));
    }
}
