//! The managed `ChatGPT` renewal route — `POST /oauth/token`, the whole
//! surface of a refresh listener.
//!
//! Codex's built-in renewer POSTs `{grant_type, refresh_token}` here; the
//! listener answers with the grant's next bearer, rotated through the
//! control plane's `model-access` lease. The vendor's refresh token never
//! leaves the control plane — `refresh_token` in and out is the
//! session-local capability, the only credential this route accepts.

use std::time::{Duration, Instant};

use http_body_util::{BodyExt as _, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, StatusCode};
use tokio::sync::Mutex;

use super::access::Access;
use super::{Body, Failure, Family, Response, failure_response, json};

/// A refresh request is a few hundred bytes of JSON — `grant_type`, a
/// UUID-shaped `refresh_token`, the pinned `client_id` and an optional
/// `refresh_reason`. 4 KiB is generous; anything bigger is refused
/// before a byte is parsed.
const REFRESH_BODY_BYTES: usize = 4096;

/// One forced-refresh window: a renewer that asks again before Codex
/// has persisted the last rotation is answered with the same bearer,
/// not a second redemption of the single-use vendor token.
const FORCED_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

/// A managed `ChatGPT` session's listener state — the credential cache
/// it renews through, the capability it accepts, and the rotation it
/// last served.
pub(super) struct Refresh {
    /// The control-plane lease, authorized for the session's grant —
    /// never a model pairing, so a native Codex may change models
    /// freely under the same `ChatGPT` subscription.
    access: Access,
    /// The per-session opaque capability `auth.json` carries as its
    /// refresh token — the only credential the route accepts.
    capability: String,
    /// The workspace the grant must still belong to — the `account_id`
    /// the session was provisioned under.
    account_id: String,
    /// The rotation last served: deduplicates a renewer's re-ask before
    /// Codex has persisted it, so the single-use vendor token is never
    /// redeemed twice for one refresh.
    issued: Mutex<Issued>,
}

/// The rotation the listener last served.
#[derive(Default)]
pub(super) struct Issued {
    /// The bearer handed back, still valid inside the cooldown.
    access_token: String,
    /// The grant version it was issued from — the `rejected_version` the
    /// next renewal names. Initialized with the version the session was
    /// provisioned at, so the first renewal already names its grant.
    version: String,
    /// When the next control-plane rotation is allowed; a re-ask inside
    /// the window is answered with the same bearer.
    refresh_after: Option<Instant>,
}

impl Refresh {
    /// The listener's state for `managed` material: the control-plane
    /// lease, the session-local capability as its one credential, and
    /// the version the grant was provisioned at as the first renewal's
    /// `rejected_version`. Only the account id is retained — the rest
    /// of the provisioned material belongs to `auth.json`, not here.
    pub(super) fn new(
        access: Access,
        capability: String,
        account_id: String,
        version: String,
    ) -> Self {
        Self {
            access,
            capability,
            account_id,
            issued: Mutex::new(Issued {
                access_token: String::new(),
                version,
                refresh_after: None,
            }),
        }
    }

    /// Ends the rotation dedup window — the next renewal redeems again.
    /// Only ever called from tests: real time is the window otherwise.
    #[cfg(test)]
    pub(super) async fn force_renewal(&self) {
        self.issued.lock().await.refresh_after = None;
    }
}

/// The refresh grant a Codex renewer posts — `grant_type`,
/// `refresh_token`, `client_id` and an optional `refresh_reason`; only
/// the first two are this listener's business.
#[derive(serde::Deserialize)]
struct RefreshRequest {
    grant_type: String,
    refresh_token: String,
}

/// The rotation body a Codex renewer writes back over `auth.json`'s
/// tokens: the new bearer, and the capability echoed as the refresh
/// token so the next renewal presents it again.
#[derive(serde::Serialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: String,
}

/// The whole surface a refresh listener serves: `POST /oauth/token`
/// alone, its body read within [`REFRESH_BODY_BYTES`].
pub(super) async fn route(
    refresh: &Refresh,
    family: Family,
    method: hyper::Method,
    path: String,
    request: Request<Incoming>,
) -> Response<Body> {
    if method != "POST" || path != "/oauth/token" {
        return failure_response(
            family,
            &Failure::new(StatusCode::NOT_FOUND, "not_found_error", "no such route"),
        );
    }
    let body = match Limited::new(request.into_body(), REFRESH_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return failure_response(
                family,
                &Failure::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request_too_large",
                    "the request body is larger than 4 KiB",
                ),
            );
        }
    };
    respond(refresh, &body).await
}

/// Answers `POST /oauth/token` for a managed session.
///
/// Cost per call: at most one `model-access` request to the control
/// plane; a re-ask inside [`FORCED_REFRESH_COOLDOWN`] costs none.
async fn respond(refresh: &Refresh, body: &Bytes) -> Response<Body> {
    let fail = |status: StatusCode, kind: &'static str, message: &'static str| {
        failure_response(Family::Responses, &Failure::new(status, kind, message))
    };
    let Ok(request) = serde_json::from_slice::<RefreshRequest>(body) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "the refresh request is not a JSON object",
        );
    };
    if request.grant_type != "refresh_token" || request.refresh_token != refresh.capability {
        return fail(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "missing or wrong refresh credential",
        );
    }

    let mut issued = refresh.issued.lock().await;
    if issued
        .refresh_after
        .is_some_and(|after| after > Instant::now())
        && !issued.access_token.is_empty()
    {
        return grant_response(&issued.access_token, &refresh.capability);
    }
    // The renewal names the grant it was issued from: the version the
    // session was provisioned at, then the version each rotation moved
    // to — never the stale cached bearer `credential()` would re-serve.
    let version = issued.version.clone();
    let grant = match refresh.access.rejected(&version).await {
        Ok(Some(grant)) => grant,
        Ok(None) => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
                "ChatGPT did not renew the access token",
            );
        }
        Err(failure) => return failure_response(Family::Responses, &failure),
    };
    if grant.account_id.as_deref() != Some(refresh.account_id.as_str()) {
        // The grant moved workspaces — a relink this session was never
        // told about. Refuse rather than renew under the old account.
        return fail(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "the ChatGPT account changed — relink the session",
        );
    }
    issued.access_token.clone_from(&grant.access_token);
    issued.version.clone_from(&grant.version);
    issued.refresh_after = Some(Instant::now() + FORCED_REFRESH_COOLDOWN);
    drop(issued);
    grant_response(&grant.access_token, &refresh.capability)
}

/// The `200` a successful renewal writes: JSON, `no-store`, no
/// `id_token` — Codex accepts its absence and keeps the one it has.
fn grant_response(access_token: &str, capability: &str) -> Response<Body> {
    let body = serde_json::to_vec(&RefreshResponse {
        access_token: access_token.to_owned(),
        refresh_token: capability.to_owned(),
    })
    .expect("a refresh response serializes");
    let mut response = json(body);
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}
