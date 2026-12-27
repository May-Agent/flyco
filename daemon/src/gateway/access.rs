//! The control plane's `model-access` endpoint, memoized per session.
//! A credential is fetched once, reused until it nears expiry, and
//! renewed only through the control plane — the refresh token itself
//! never leaves it.

use std::time::{Duration, Instant};

use flyco_core::ModelProvider;
use flyco_core::model_accounts::{ModelAccess, ModelAccessRequest};
use hyper::StatusCode;
use tokio::sync::Mutex;

use super::Failure;
use crate::control::rest::{ControlApiError, HttpControlApi};

/// A grant this close to its `expires_at_unix` is not worth handing to
/// a fresh call — renew rather than die mid-stream.
const RENEW_WITHIN_SECONDS: u64 = 60;

/// A control-plane failure without a `Retry-After` still backs off —
/// without it, a harness retry loop asks at line rate.
const NEGATIVE_COOLDOWN: Duration = Duration::from_secs(5);

/// The whole model-access call — the control plane's 30-second vendor
/// bound plus network — gets 40 seconds before it counts as transport.
const ACCESS_BUDGET: Duration = Duration::from_secs(40);

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// `wait` as whole seconds, rounding up — a fractional wait must not
/// come back as zero.
fn ceil_seconds(wait: Duration) -> u32 {
    let millis = wait.as_millis().div_ceil(1000);
    u32::try_from(millis.clamp(1, u128::from(u32::MAX))).unwrap_or(u32::MAX)
}

/// The shared credential state: at most one `model-access` call in
/// flight, one grant memoized, named waits honored across calls.
struct Cache {
    /// The grant the harness should keep using until it dies.
    grant: Option<ModelAccess>,
    /// The refusal that set `wait_until`, kept so the cooldown repeats
    /// the same status and message — a daily budget stays a daily budget.
    denied: Option<Failure>,
    /// Requests may not ask the control plane again before this.
    wait_until: Option<Instant>,
}

/// Per-gateway credential state: fetches through `api` once, serves the
/// winner to every caller.
pub struct Access {
    api: HttpControlApi,
    provider: ModelProvider,
    /// `None` on a managed refresh listener: the grant is authorized for
    /// the session, not for one model pairing — a native Codex may change
    /// models freely under the same `ChatGPT` grant.
    model: Option<String>,
    cache: Mutex<Cache>,
}

impl Access {
    pub fn new(api: HttpControlApi, provider: ModelProvider, model: String) -> Self {
        Self {
            api,
            provider,
            model: Some(model),
            cache: Mutex::new(Cache {
                grant: None,
                denied: None,
                wait_until: None,
            }),
        }
    }

    /// The `Access` of a managed `ChatGPT` session's refresh listener:
    /// authorized for the session's grant, never a model pairing.
    pub fn managed(api: HttpControlApi) -> Self {
        Self::managed_for(api, ModelProvider::OpenAi)
    }

    /// A grant bound to `provider` and this session, not to one model —
    /// what a May session's gateway fetches under, since its model
    /// moves over the session's life while the account stays the same.
    pub fn managed_for(api: HttpControlApi, provider: ModelProvider) -> Self {
        Self {
            api,
            provider,
            model: None,
            cache: Mutex::new(Cache {
                grant: None,
                denied: None,
                wait_until: None,
            }),
        }
    }

    /// The grant for an upstream call — the cached winner, or one fresh
    /// fetch under the single-flight lock.
    pub async fn credential(&self) -> Result<ModelAccess, Failure> {
        let mut cache = self.cache.lock().await;
        if let Some(grant) = cache.grant.as_ref()
            && self.usable(grant)
        {
            let grant = grant.clone();
            drop(cache);
            return Ok(grant);
        }
        let access = match self.fetch(&mut cache, None).await {
            Ok(access) => access,
            Err(failure) => {
                drop(cache);
                return Err(failure);
            }
        };
        self.accept(&mut cache, access)
    }

    /// The vendor refused `version` with a `401`. The answer is the
    /// rotated grant — `Some` when a newer version exists (the request
    /// may be replayed), `None` when the cached version is still the
    /// only one and the refusal was real.
    pub async fn rejected(&self, version: &str) -> Result<Option<ModelAccess>, Failure> {
        let mut cache = self.cache.lock().await;
        // A winner already rotated in under us — serve it without a
        // second control-plane call.
        if let Some(grant) = cache.grant.as_ref()
            && grant.version != version
            && self.usable(grant)
        {
            let grant = grant.clone();
            drop(cache);
            return Ok(Some(grant));
        }
        // Stop serving the rejected bearer while the control plane
        // decides: a second concurrent call must not read it back out.
        if cache
            .grant
            .as_ref()
            .is_some_and(|grant| grant.version == version)
        {
            cache.grant = None;
        }
        let access = self.fetch(&mut cache, Some(version.to_owned())).await?;
        if access.version == version {
            // The rejection stands: the credential is still current and
            // the `401` was real. Cool down so the harness's next ask
            // does not become line-rate control-plane traffic.
            cache.wait_until = Some(Instant::now() + NEGATIVE_COOLDOWN);
            drop(cache);
            return Ok(None);
        }
        self.accept(&mut cache, access).map(Some)
    }

    /// A rotated grant the vendor `401`d anyway: invalidate it and
    /// hold a short cooldown — the bearer is bad, and re-asking the
    /// control plane at line rate fixes nothing.
    pub async fn refused_again(&self, version: &str) {
        let mut cache = self.cache.lock().await;
        if cache
            .grant
            .as_ref()
            .is_some_and(|grant| grant.version == version)
        {
            cache.grant = None;
            cache.wait_until = Some(Instant::now() + NEGATIVE_COOLDOWN);
        }
    }

    /// Whether `grant` may drive an upstream call without a re-fetch:
    /// it names this session's provider and model, carries a bearer, and
    /// sits outside the renewal window.
    fn usable(&self, grant: &ModelAccess) -> bool {
        grant.provider == self.provider
            && self
                .model
                .as_ref()
                .is_none_or(|model| grant.model == *model)
            && !grant.access_token.is_empty()
            && grant.expires_at_unix > now_unix() + RENEW_WITHIN_SECONDS
    }

    /// `access` passed the shape check: memoize it for later calls.
    /// A malformed grant still rates a short cooldown — the next ask is
    /// no likelier to be well-formed.
    fn accept(&self, cache: &mut Cache, access: ModelAccess) -> Result<ModelAccess, Failure> {
        if let Err(failure) = self.validate(&access) {
            cache.wait_until = Some(Instant::now() + NEGATIVE_COOLDOWN);
            return Err(failure);
        }
        cache.denied = None;
        cache.grant = Some(access.clone());
        Ok(access)
    }

    /// One `model-access` call, honouring a named wait left by an
    /// earlier refusal — the control plane's throttle applies to the
    /// route, not to a single request.
    async fn fetch(
        &self,
        cache: &mut Cache,
        rejected_version: Option<String>,
    ) -> Result<ModelAccess, Failure> {
        if let Some(wait) = cache.wait_until {
            if wait > Instant::now() {
                let mut failure = cache.denied.clone().unwrap_or_else(|| {
                    Failure::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "api_error",
                        "the control plane is busy renewing this model account".to_owned(),
                    )
                });
                failure.retry_after = Some(ceil_seconds(wait - Instant::now()));
                return Err(failure);
            }
            cache.wait_until = None;
            cache.denied = None;
        }
        let request = ModelAccessRequest { rejected_version };
        match tokio::time::timeout(ACCESS_BUDGET, self.api.model_access(&request)).await {
            Ok(Ok(access)) => Ok(access),
            Ok(Err(error)) => {
                let wait = error.retry_after().unwrap_or(NEGATIVE_COOLDOWN);
                let failure = refusal(&error);
                cache.denied = Some(failure.clone());
                cache.wait_until = Some(Instant::now() + wait);
                Err(failure)
            }
            Err(_) => {
                let failure = Failure::new(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "the control plane took too long to answer".to_owned(),
                );
                cache.denied = Some(failure.clone());
                cache.wait_until = Some(Instant::now() + NEGATIVE_COOLDOWN);
                Err(failure)
            }
        }
    }

    /// The grant must name this session's provider — and its model, when
    /// the listener serves one — carry a bearer, and not already be dead.
    fn validate(&self, access: &ModelAccess) -> Result<(), Failure> {
        if access.provider != self.provider
            || self
                .model
                .as_ref()
                .is_some_and(|model| access.model != *model)
        {
            return Err(Failure::new(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "the control plane answered for a different model".to_owned(),
            ));
        }
        if access.access_token.is_empty() || access.expires_at_unix <= now_unix() {
            return Err(Failure::new(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "the control plane answered with an unusable credential".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A control-plane refusal as the gateway's error: daily budget
/// exhaustion stays a `429` — nothing a retry can fix today — while a
/// renewal busy waits out.
fn refusal(error: &ControlApiError) -> Failure {
    let mut failure = if error.kind() == Some("request-budget-exhausted") {
        Failure::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "the account's daily request budget is exhausted — try again tomorrow".to_owned(),
        )
    } else {
        Failure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "api_error",
            "the control plane is busy renewing this model account".to_owned(),
        )
    };
    failure.retry_after = error.retry_after().map(ceil_seconds);
    failure
}
