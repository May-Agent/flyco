//! Fixtures shared by the crate's unit tests.

use core::future::{Future, ready};

use flyco_core::{
    CpuArchitecture, CurrentUser, HarnessAccountId, HarnessKind, HostFacts, HostId, MachineChoice,
    ProviderAccountId, ProviderCredentials, SessionId, UserId,
};
use skyzen::routing::Router;
use skyzen::sql;
use skyzen::{Body, Method, Request};
use skyzen_services::durable::DurableDb;
use skyzen_services::{Db, Queue, Storage};
use skyzen_test::mock::{InMemoryQueue, InMemoryStorage};

use crate::anthropic::{
    Account, AnthropicError, ClaudeClient, ClaudeOauth, PlanUsageDocument, TokenRequest, TokenSet,
};
use crate::app::router;
use crate::clouds::{CloudLink, Clouds};
use crate::config::{ApiConfig, ApiSettings};
use crate::devin::{DevinApi, DevinClient, DevinError, DevinSelf};
use crate::error::ApiError;
use crate::github::{GithubClient, GithubError, GithubOauth, GithubToken, GithubUser};
use crate::google::{self, GoogleClient, GoogleError, GoogleOauth};
use crate::harness_accounts::StoredCredential;
use crate::microsoft::{
    self, AzureIdentity, AzureTokens, MicrosoftClient, MicrosoftError, MicrosoftOauth,
};
use crate::openai::{
    self, CodexClient, CodexOauth, DeviceAuth, DeviceCode, DevicePoll, OpenAiError,
};
use crate::room::{HEADER_INTERNAL, HEADER_SESSION, INTERNAL};
use crate::rooms::{HostRooms, NativeHostRooms, NativeRooms, NativeUserStreams, Rooms};
use crate::vendors::Vendors;
use crate::xai::{self, XaiError, XaiOauth};

/// The schema every database-backed test starts from, in the order
/// `wrangler d1 migrations apply` would run it.
pub const MIGRATIONS: [&str; 45] = [
    include_str!("../../migrations/0001_init.sql"),
    include_str!("../../migrations/0002_sessions.sql"),
    include_str!("../../migrations/0003_daemon.sql"),
    include_str!("../../migrations/0004_registry.sql"),
    include_str!("../../migrations/0005_session_env.sql"),
    include_str!("../../migrations/0006_machines.sql"),
    include_str!("../../migrations/0007_observations.sql"),
    include_str!("../../migrations/0008_provisioning.sql"),
    include_str!("../../migrations/0009_budget_metering.sql"),
    include_str!("../../migrations/0010_harness_session.sql"),
    include_str!("../../migrations/0012_harness_credentials.sql"),
    include_str!("../../migrations/0013_session_title.sql"),
    include_str!("../../migrations/0014_provider_workspace.sql"),
    include_str!("../../migrations/0015_session_branch.sql"),
    include_str!("../../migrations/0016_machine_facts.sql"),
    include_str!("../../migrations/0017_spot_reclaim.sql"),
    include_str!("../../migrations/0018_session_activity.sql"),
    include_str!("../../migrations/0019_hosts.sql"),
    include_str!("../../migrations/0020_provider_unlink.sql"),
    include_str!("../../migrations/0021_session_model.sql"),
    include_str!("../../migrations/0022_harness_usage.sql"),
    include_str!("../../migrations/0023_machine_runtime.sql"),
    include_str!("../../migrations/0024_usage_limit_pause.sql"),
    include_str!("../../migrations/0025_session_permission_mode.sql"),
    include_str!("../../migrations/0026_session_idempotency.sql"),
    include_str!("../../migrations/0027_codespaces.sql"),
    include_str!("../../migrations/0028_devin_harness.sql"),
    include_str!("../../migrations/0029_session_handoffs.sql"),
    include_str!("../../migrations/0030_github_grant.sql"),
    include_str!("../../migrations/0031_session_repos.sql"),
    include_str!("../../migrations/0032_session_computer_use.sql"),
    include_str!("../../migrations/0033_request_budgets.sql"),
    include_str!("../../migrations/0034_budget_folded_events.sql"),
    include_str!("../../migrations/0035_marketplaces.sql"),
    include_str!("../../migrations/0036_drop_harness_usage_snapshot.sql"),
    include_str!("../../migrations/0037_keep_machine_awake.sql"),
    include_str!("../../migrations/0038_shared_skills.sql"),
    include_str!("../../migrations/0039_idempotency_request_hash.sql"),
    include_str!("../../migrations/0040_antigravity_harness.sql"),
    include_str!("../../migrations/0041_storage_quota.sql"),
    include_str!("../../migrations/0042_provider_account_quotas.sql"),
    include_str!("../../migrations/0043_model_accounts.sql"),
    include_str!("../../migrations/0044_session_model_access.sql"),
    include_str!("../../migrations/0045_gateway_harnesses.sql"),
    include_str!("../../migrations/0046_one_chatgpt_link.sql"),
];

/// Client id the test configuration presents to GitHub.
pub const CLIENT_ID: &str = "Iv1.flyco-test-client";

/// Client secret the test configuration presents to GitHub.
pub const CLIENT_SECRET: &str = "flyco-test-client-secret";

/// Redirect URI the test configuration registers.
pub const REDIRECT_URI: &str = "https://flyco.test/v1/auth/github/callback";

/// A 32-byte AES key, hex-encoded.
pub const ENCRYPTION_KEY_HEX: &str =
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// Raw test-only P-256 VAPID private key.
pub const VAPID_PRIVATE_KEY: &str = "IQ9Ur0ykXoHS9gzfYX0aBjy9lvdrjx_PFUXmie9YRcY";

/// Contact URI carried by test VAPID signatures.
pub const VAPID_SUBJECT: &str = "mailto:me@lexo.cool";

/// Shared secret used to sign GitHub webhook fixtures.
pub const GITHUB_WEBHOOK_SECRET: &str = "a-shared-webhook-secret";

/// Turnstile sitekey the test configuration serves the login page.
///
/// Cloudflare's own always-passes testing sitekey — this one only ever
/// travels as far as an assertion.
pub const TURNSTILE_SITEKEY: &str = "1x00000000000000000000AA";

/// Turnstile secret the test configuration verifies tokens against.
pub const TURNSTILE_SECRET: &str = "flyco-test-turnstile-secret";

/// Hostnames the test configuration accepts a Turnstile token for.
pub const TURNSTILE_HOSTNAMES: &str = "flyco.test";

/// The GitHub access token [`TestGithub`] hands back.
pub const GITHUB_ACCESS_TOKEN: &str = "gho_test_access_token";

/// A codespace-injected `GITHUB_TOKEN` belonging to [`GITHUB_LOGIN`].
pub const CODESPACE_GITHUB_TOKEN: &str = "ghu_test_codespace_token";

/// A codespace-injected `GITHUB_TOKEN` belonging to [`GITHUB_LOGIN`] for which
/// GitHub returns an empty `X-OAuth-Scopes` header (`Some([])`), matching live
/// Codespaces `ghu_` responses on `GET /user`.
pub const CODESPACE_GITHUB_TOKEN_EMPTY_SCOPES: &str = "ghu_test_codespace_empty_scopes";

/// An unprefixed legacy OAuth token belonging to [`GITHUB_LOGIN`] that still
/// carries non-empty `X-OAuth-Scopes` (`repo`).
pub const LEGACY_OAUTH_GITHUB_TOKEN: &str = "legacy_unprefixed_oauth_token_with_repo_scope";

/// A codespace-injected `GITHUB_TOKEN` belonging to [`OTHER_LOGIN`] (e.g. a
/// collaborator on a shared repository).
pub const OTHER_CODESPACE_GITHUB_TOKEN: &str = "ghu_other_codespace_token";

/// The refresh token an expiring [`TestGithub`] grant carries.
pub const GITHUB_REFRESH_TOKEN: &str = "ghr_test_refresh_token";

/// The access token a [`TestGithub`] renewal yields, so a rotation is
/// visible.
pub const GITHUB_RENEWED_ACCESS_TOKEN: &str = "gho_test_renewed_access_token";

/// The refresh token a [`TestGithub`] renewal yields; GitHub rotates both
/// halves.
pub const GITHUB_RENEWED_REFRESH_TOKEN: &str = "ghr_test_renewed_refresh_token";

/// The GitHub account [`TestGithub`] resolves to.
pub const GITHUB_LOGIN: &str = "lexoliu";

/// GitHub's numeric id for [`GITHUB_LOGIN`].
pub const GITHUB_ID: i64 = 4_242;

/// A second GitHub account, for tests that check one user cannot reach
/// another's data.
pub const OTHER_LOGIN: &str = "octocat";

/// GitHub's numeric id for [`OTHER_LOGIN`].
pub const OTHER_GITHUB_ID: i64 = 8_484;

/// Client id the test configuration presents to Anthropic.
pub const CLAUDE_CLIENT_ID: &str = "flyco-test-claude-client";

/// Client id the test configuration presents to `OpenAI`.
pub const CODEX_CLIENT_ID: &str = "app_flyco-test-codex-client";

/// Client id the test configuration presents to Microsoft.
pub const AZURE_CLIENT_ID: &str = "flyco-test-microsoft-client";

/// Client secret the test configuration presents to Microsoft.
pub const AZURE_CLIENT_SECRET: &str = "flyco-test-microsoft-secret";

/// Client id the test configuration presents to Google.
pub const GOOGLE_CLIENT_ID: &str = "flyco-test.apps.googleusercontent.com";

/// Client secret the test configuration presents to Google.
pub const GOOGLE_CLIENT_SECRET: &str = "flyco-test-google-secret";

/// The bindings the test configuration is read from.
pub fn test_settings() -> ApiSettings {
    ApiSettings {
        github_client_id: CLIENT_ID.to_owned(),
        github_client_secret: CLIENT_SECRET.to_owned(),
        claude_oauth_client_id: CLAUDE_CLIENT_ID.to_owned(),
        codex_oauth_client_id: CODEX_CLIENT_ID.to_owned(),
        azure_oauth_client_id: AZURE_CLIENT_ID.to_owned(),
        azure_oauth_client_secret: AZURE_CLIENT_SECRET.to_owned(),
        google_oauth_client_id: GOOGLE_CLIENT_ID.to_owned(),
        google_oauth_client_secret: GOOGLE_CLIENT_SECRET.to_owned(),
        redirect_uri: REDIRECT_URI.to_owned(),
        encryption_key_hex: ENCRYPTION_KEY_HEX.to_owned(),
        vapid_private_key: VAPID_PRIVATE_KEY.to_owned(),
        vapid_subject: VAPID_SUBJECT.to_owned(),
        github_webhook_secret: GITHUB_WEBHOOK_SECRET.to_owned(),
        turnstile_sitekey: TURNSTILE_SITEKEY.to_owned(),
        turnstile_secret: TURNSTILE_SECRET.to_owned(),
        turnstile_hostnames: TURNSTILE_HOSTNAMES.to_owned(),
    }
}

/// A configuration built from the constants above.
pub fn test_config() -> ApiConfig {
    ApiConfig::new(test_settings()).expect("the test configuration is valid")
}

/// Session rooms backed by skyzen's in-process simulator.
///
/// A fresh namespace per call: nothing in the unit tests reads a room back,
/// they only need somewhere for a broadcast to land, and sharing one
/// namespace between tests would share its event streams too.
#[must_use]
pub fn test_rooms() -> Rooms {
    Rooms::from_native(NativeRooms::new(), NativeUserStreams::new())
}

/// Host rooms backed by skyzen's in-process simulator.
///
/// A fresh namespace per call, for the reason above — and one a test *does*
/// read back: what a provisioning dispatch did is a container job sitting in
/// a host's mailbox, and this is where it lands.
#[must_use]
pub fn test_host_rooms() -> HostRooms {
    HostRooms::from_native(NativeHostRooms::new())
}

/// One Worker→room call the way `rooms.rs` builds it: the internal and
/// session headers on a JSON body. A harness that drives the object
/// directly injects its storage on top, where the simulator would.
#[must_use]
pub fn room_request(
    session: SessionId,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Request {
    let mut request = Request::new(body.map_or_else(Body::empty, Body::from));
    *request.method_mut() = method;
    *request.uri_mut() = format!("https://session-room.flyco.invalid{path}")
        .parse()
        .expect("a valid room URL");
    for (name, value) in [
        (HEADER_INTERNAL, INTERNAL.to_owned()),
        (HEADER_SESSION, session.to_string()),
    ] {
        request
            .headers_mut()
            .insert(name, value.parse().expect("a valid header"));
    }
    request.headers_mut().insert(
        skyzen::header::CONTENT_TYPE,
        skyzen::header::HeaderValue::from_static("application/json"),
    );
    request
}

/// The rows a durable object's `row_budget` ledger says it read today.
pub async fn rows_billed(db: &DurableDb) -> u64 {
    db.query("SELECT COALESCE(SUM(rows_read), 0) FROM row_budget")
        .fetch_scalar::<u64>()
        .await
        .expect("the ledger reads")
}

/// The display name [`TestGithub`] reports, which is what a session's
/// commits are authored under.
pub const GITHUB_NAME: &str = "Lexo Liu";

/// The address a session's commits are authored under, derived from
/// [`GITHUB_ID`] and [`GITHUB_LOGIN`] the way GitHub itself derives it.
pub const GITHUB_COMMIT_EMAIL: &str = "4242+lexoliu@users.noreply.github.com";

/// The repository every test session works in.
pub const TEST_REPO: &str = "lexoliu/flyco";

/// Its default branch, which is what a session that names none records.
pub const TEST_DEFAULT_BRANCH: &str = "dev";

/// What [`TestGithub`] reports as the default branch of any *other*
/// repository, so a test that opens a session somewhere else still records
/// a branch — and a test that confused the two would see it.
pub const OTHER_DEFAULT_BRANCH: &str = "main";

/// Branches [`TestGithub`] reports for [`TEST_REPO`], in GitHub's own
/// alphabetical order — so a picker that failed to hoist the default branch
/// would visibly open on the wrong one.
pub const TEST_BRANCHES: [&str; 3] = ["add-tests", "dev", "release-1.0"];

/// A [`GithubOauth`] that answers without a network.
///
/// The scopes it reports are a field rather than a constant: whether a
/// stored token grants `repo` is what decides between a session that opens
/// and one that tells the user to sign in again, and both answers need
/// exercising.
#[derive(Debug, Clone, Copy)]
pub struct TestGithub {
    /// What GitHub says this token was granted, as `X-OAuth-Scopes` would
    /// report it. `None` stands in for a response with no such header.
    pub scopes: Option<&'static [&'static str]>,
    /// The plan name `GET /user` reports, which is what a Codespaces link's
    /// included core-hours are counted from.
    pub plan: Option<&'static str>,
    /// A repository slug `get_repo` answers `404` for — the shape GitHub
    /// gives a token that cannot read it, which is what the codespaces
    /// bootstrap check denies on.
    pub unreadable: Option<&'static str>,
    /// When set, `get_repo` reports the environment repository as public
    /// rather than private.
    pub public_env_repo: bool,
    /// What the token endpoint answers `exchange_code` and `refresh` with.
    pub grant: GithubGrantShape,
    /// When set, `GITHUB_ACCESS_TOKEN` is rejected with `HTTP 401` on resource
    /// calls while `GITHUB_RENEWED_ACCESS_TOKEN` succeeds — exercising forced
    /// renewal when GitHub invalidates an access token ahead of its local clock.
    pub reject_initial_access_token: bool,
    /// The files of each repository, by slug: what `read_tree` lists and
    /// `read_file` answers with. A repository not here has no files, which
    /// is the shape a marketplace that is not a marketplace has.
    pub files: &'static [(&'static str, FakeRepoFiles)],
}

/// Which kind of grant [`TestGithub`]'s token endpoint speaks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GithubGrantShape {
    /// A token GitHub never expires: the exchange answers with no refresh
    /// half, and `refresh` is never asked.
    #[default]
    Lasting,
    /// An expiring grant GitHub renews on redemption — rotating both halves
    /// each time, as it does.
    Renewable,
    /// An expiring grant whose refresh token GitHub refuses — the answer a
    /// revoked or already-spent renewal credential gets.
    RefusedRenewal,
}

impl Default for TestGithub {
    /// A token from a sign-in that predates the Codespaces ask: `repo`
    /// alone, which is what the direct link's scope check sends through the
    /// OAuth flow.
    fn default() -> Self {
        Self {
            scopes: Some(&["repo"]),
            plan: Some("pro"),
            unreadable: None,
            public_env_repo: false,
            grant: GithubGrantShape::Lasting,
            reject_initial_access_token: false,
            files: &[],
        }
    }
}

impl TestGithub {
    /// A token from a sign-in that predates flyco asking for `repo`.
    #[must_use]
    pub const fn without_repo_scope() -> Self {
        Self {
            scopes: Some(&["read:user"]),
            plan: Some("pro"),
            unreadable: None,
            public_env_repo: false,
            grant: GithubGrantShape::Lasting,
            reject_initial_access_token: false,
            files: &[],
        }
    }

    /// A token authorized the way a Codespaces link asks for.
    #[must_use]
    pub const fn codespaces_authorized() -> Self {
        Self {
            scopes: Some(&["repo", "codespace", "read:packages"]),
            plan: Some("pro"),
            unreadable: None,
            public_env_repo: false,
            grant: GithubGrantShape::Lasting,
            reject_initial_access_token: false,
            files: &[],
        }
    }

    /// A token from an OAuth app that expires user tokens — the grant
    /// carries the refresh half GitHub renews it with.
    #[must_use]
    pub const fn expiring() -> Self {
        Self {
            scopes: Some(&["repo"]),
            plan: Some("pro"),
            unreadable: None,
            public_env_repo: false,
            grant: GithubGrantShape::Renewable,
            reject_initial_access_token: false,
            files: &[],
        }
    }

    /// An expiring, renewable grant whose initial `access_token` GitHub
    /// already rejects with `401` even before its recorded expiry.
    #[must_use]
    pub const fn stale_access_token() -> Self {
        Self {
            reject_initial_access_token: true,
            ..Self::expiring()
        }
    }

    /// An expiring grant whose refresh token GitHub refuses — a revoked or
    /// already-spent renewal credential.
    #[must_use]
    pub const fn refused_renewal() -> Self {
        Self {
            scopes: Some(&["repo"]),
            plan: Some("pro"),
            unreadable: None,
            public_env_repo: false,
            grant: GithubGrantShape::RefusedRenewal,
            reject_initial_access_token: false,
            files: &[],
        }
    }

    /// An expiring, renewable grant on the Codespaces link's scopes.
    #[must_use]
    pub const fn expiring_codespaces() -> Self {
        Self {
            grant: GithubGrantShape::Renewable,
            ..Self::codespaces_authorized()
        }
    }

    /// The two repositories the picker sees, so a filter has something to
    /// exclude.
    fn repos() -> Vec<flyco_core::RepoSummary> {
        vec![
            flyco_core::RepoSummary {
                slug: TEST_REPO.parse().expect("a valid slug"),
                private: true,
                default_branch: TEST_DEFAULT_BRANCH.parse().expect("a valid branch"),
                description: Some("agentic coding on the web".to_owned()),
                pushed_at_unix: Some(1_787_000_000),
            },
            flyco_core::RepoSummary {
                slug: "zen-rs/skyzen".parse().expect("a valid slug"),
                private: false,
                default_branch: "main".parse().expect("a valid branch"),
                description: None,
                pushed_at_unix: None,
            },
        ]
    }
}

impl TestGithub {
    /// The grant a fresh exchange hands back, in this fake's shape.
    fn issued(&self) -> crate::github::GithubGrant {
        crate::github::GithubGrant {
            token: GithubToken {
                access_token: GITHUB_ACCESS_TOKEN.to_owned(),
            },
            refresh_token: (self.grant != GithubGrantShape::Lasting)
                .then(|| GITHUB_REFRESH_TOKEN.to_owned()),
            expires_at_unix: (self.grant != GithubGrantShape::Lasting)
                .then(|| crate::clock::now_unix() + 28_800),
        }
    }

    /// The grant a renewal hands back: GitHub rotates both halves.
    fn renewed() -> crate::github::GithubGrant {
        crate::github::GithubGrant {
            token: GithubToken {
                access_token: GITHUB_RENEWED_ACCESS_TOKEN.to_owned(),
            },
            refresh_token: Some(GITHUB_RENEWED_REFRESH_TOKEN.to_owned()),
            expires_at_unix: Some(crate::clock::now_unix() + 28_800),
        }
    }

    /// GitHub's answer to a refresh token it will not take.
    fn refused() -> GithubError {
        GithubError::Rejected {
            code: "bad_refresh_token".to_owned(),
            description: "The refresh token passed is incorrect or expired.".to_owned(),
        }
    }

    /// Whether the presented token is one this fake has minted.
    fn is_ours(token: &GithubToken) -> bool {
        token.access_token == GITHUB_ACCESS_TOKEN
            || token.access_token == GITHUB_RENEWED_ACCESS_TOKEN
    }
}

impl TestGithub {
    /// The same client, with repositories whose files it answers for.
    #[must_use]
    pub const fn with_files(mut self, files: &'static [(&'static str, FakeRepoFiles)]) -> Self {
        self.files = files;
        self
    }
}

impl GithubOauth for TestGithub {
    fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        _code: &str,
        redirect_uri: &str,
    ) -> impl Future<Output = Result<crate::github::GithubGrant, GithubError>> + Send {
        assert_eq!(client_id, CLIENT_ID);
        assert_eq!(client_secret, CLIENT_SECRET);
        assert_eq!(
            redirect_uri, REDIRECT_URI,
            "an exchange happens on the one registered GitHub callback"
        );
        ready(Ok(self.issued()))
    }

    fn refresh(
        &self,
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
    ) -> impl Future<Output = Result<crate::github::GithubGrant, GithubError>> + Send {
        assert_eq!(client_id, CLIENT_ID);
        assert_eq!(client_secret, CLIENT_SECRET);
        ready(
            if self.grant == GithubGrantShape::Renewable
                && (refresh_token == GITHUB_REFRESH_TOKEN
                    || refresh_token == GITHUB_RENEWED_REFRESH_TOKEN)
            {
                Ok(Self::renewed())
            } else {
                Err(Self::refused())
            },
        )
    }

    fn list_repos(
        &self,
        token: &GithubToken,
    ) -> impl Future<Output = Result<Vec<flyco_core::RepoSummary>, GithubError>> + Send {
        if self.reject_initial_access_token && token.access_token == GITHUB_ACCESS_TOKEN {
            return ready(Err(GithubError::Status {
                call: crate::github::GithubCall::Repositories,
                status: 401,
                reason: "Bad credentials".to_owned(),
            }));
        }
        ready(Ok(Self::repos()))
    }

    /// Answers for any repository, not only the two the picker lists.
    ///
    /// That is GitHub's own shape: `GET /user/repos` is the caller's own
    /// list, while `GET /repos/{slug}` answers for anything the token can
    /// see. A fake that 404'd outside its fixture list would refuse every
    /// test that opens a session on a repository of its own naming.
    fn get_repo(
        &self,
        token: &GithubToken,
        slug: &flyco_core::RepoSlug,
    ) -> impl Future<Output = Result<flyco_core::RepoSummary, GithubError>> + Send {
        if self.reject_initial_access_token && token.access_token == GITHUB_ACCESS_TOKEN {
            return ready(Err(GithubError::Status {
                call: crate::github::GithubCall::Repository,
                status: 401,
                reason: "Bad credentials".to_owned(),
            }));
        }
        if self.unreadable == Some(slug.as_str()) {
            return ready(Err(GithubError::Status {
                call: crate::github::GithubCall::Repository,
                status: 404,
                reason: "Not Found".to_owned(),
            }));
        }
        let is_env_repo = slug.as_str().ends_with("/flyco-sessions");
        ready(Ok(Self::repos()
            .into_iter()
            .find(|repo| &repo.slug == slug)
            .unwrap_or_else(|| flyco_core::RepoSummary {
                slug: slug.clone(),
                private: is_env_repo && !self.public_env_repo,
                default_branch: OTHER_DEFAULT_BRANCH.parse().expect("a valid branch"),
                description: None,
                pushed_at_unix: None,
            })))
    }

    fn list_branches(
        &self,
        _token: &GithubToken,
        _slug: &flyco_core::RepoSlug,
        page: u32,
    ) -> impl Future<Output = Result<crate::github::BranchListing, GithubError>> + Send {
        ready(Ok(crate::github::BranchListing {
            names: if page == 1 {
                TEST_BRANCHES
                    .iter()
                    .map(|name| name.parse().expect("a valid branch"))
                    .collect()
            } else {
                Vec::new()
            },
            has_more: false,
        }))
    }

    fn read_tree(
        &self,
        _token: &GithubToken,
        slug: &flyco_core::RepoSlug,
        _git_ref: &str,
    ) -> impl Future<Output = Result<crate::github::TreeListing, GithubError>> + Send {
        let wanted = slug.to_string();
        let entries = self
            .files
            .iter()
            .find(|(repo, _)| *repo == wanted)
            .map_or_default(|(_, files)| {
                files
                    .iter()
                    .map(|(path, body)| crate::github::TreeEntry {
                        path: (*path).to_owned(),
                        is_file: true,
                        size: body.len() as u64,
                    })
                    .collect()
            });
        ready(Ok(crate::github::TreeListing {
            entries,
            truncated: false,
        }))
    }

    fn read_file(
        &self,
        _token: &GithubToken,
        slug: &flyco_core::RepoSlug,
        _git_ref: &str,
        path: &str,
    ) -> impl Future<Output = Result<Vec<u8>, GithubError>> + Send {
        let wanted = slug.to_string();
        ready(
            self.files
                .iter()
                .find(|(repo, _)| *repo == wanted)
                .and_then(|(_, files)| {
                    files
                        .iter()
                        .find(|(candidate, _)| *candidate == path)
                        .map(|(_, body)| (*body).to_vec())
                })
                .ok_or_else(|| GithubError::Status {
                    call: crate::github::GithubCall::File,
                    status: 404,
                    reason: format!("no {path} in {slug}"),
                }),
        )
    }

    fn current_user(
        &self,
        token: &GithubToken,
    ) -> impl Future<Output = Result<crate::github::GithubIdentity, GithubError>> + Send {
        if token.access_token == CODESPACE_GITHUB_TOKEN
            || token.access_token == CODESPACE_GITHUB_TOKEN_EMPTY_SCOPES
        {
            return ready(Ok(crate::github::GithubIdentity {
                user: GithubUser {
                    id: GITHUB_ID,
                    login: GITHUB_LOGIN.to_owned(),
                    name: Some(GITHUB_NAME.to_owned()),
                    plan: self.plan.map(|name| crate::github::GithubPlan {
                        name: name.to_owned(),
                    }),
                },
                scopes: (token.access_token == CODESPACE_GITHUB_TOKEN_EMPTY_SCOPES).then(Vec::new),
            }));
        }
        if token.access_token == LEGACY_OAUTH_GITHUB_TOKEN {
            return ready(Ok(crate::github::GithubIdentity {
                user: GithubUser {
                    id: GITHUB_ID,
                    login: GITHUB_LOGIN.to_owned(),
                    name: Some(GITHUB_NAME.to_owned()),
                    plan: self.plan.map(|name| crate::github::GithubPlan {
                        name: name.to_owned(),
                    }),
                },
                scopes: Some(vec!["repo".to_owned()]),
            }));
        }
        if token.access_token == OTHER_CODESPACE_GITHUB_TOKEN {
            return ready(Ok(crate::github::GithubIdentity {
                user: GithubUser {
                    id: OTHER_GITHUB_ID,
                    login: OTHER_LOGIN.to_owned(),
                    name: None,
                    plan: None,
                },
                scopes: None,
            }));
        }
        assert!(
            Self::is_ours(token),
            "a call ran under a token this exchange never minted"
        );
        ready(Ok(crate::github::GithubIdentity {
            user: GithubUser {
                id: GITHUB_ID,
                login: GITHUB_LOGIN.to_owned(),
                name: Some(GITHUB_NAME.to_owned()),
                plan: self.plan.map(|name| crate::github::GithubPlan {
                    name: name.to_owned(),
                }),
            },
            scopes: self
                .scopes
                .map(|scopes| scopes.iter().map(|scope| (*scope).to_owned()).collect()),
        }))
    }
}

/// The only authorization code [`TestClaude`] will redeem.
pub const CLAUDE_CODE: &str = "ac_a-pasted-authorization-code";

/// The access token a redeemed code yields.
pub const CLAUDE_ACCESS_TOKEN: &str = "sk-ant-oat01-exchanged";

/// The refresh token a redeemed code yields.
pub const CLAUDE_REFRESH_TOKEN: &str = "sk-ant-ort01-exchanged";

/// The access token a refresh yields, so a rotation is visible.
pub const CLAUDE_RENEWED_ACCESS_TOKEN: &str = "sk-ant-oat01-renewed";

/// The refresh token a refresh yields; grants rotate both halves.
pub const CLAUDE_RENEWED_REFRESH_TOKEN: &str = "sk-ant-ort01-renewed";

/// How long Anthropic says an issued access token lasts, in seconds.
pub const CLAUDE_TOKEN_LIFETIME: u64 = 8 * 60 * 60;

/// The address [`TestClaude`] reports, which becomes the account's label.
pub const CLAUDE_ACCOUNT_EMAIL: &str = "me@lexo.cool";

/// A stored access token Anthropic refuses to read the plan for.
///
/// Linked accounts whose grant has gone bad are a state of their own — the
/// plan is unreadable while the credential is still on file — and this is
/// how a test puts an account into it.
pub const CLAUDE_UNREADABLE_TOKEN: &str = "sk-ant-oat01-unreadable";

/// One repository's files, as [`TestGithub`] answers for them.
///
/// A marketplace in a test is a list of path and bytes: the tree is its
/// paths and a file read is a lookup, which is the whole of what the skill
/// catalog asks GitHub for. Static rather than owned so [`TestGithub`]
/// stays a `const`-constructible `Copy` value, which every other test in
/// this crate builds it as.
pub type FakeRepoFiles = &'static [(&'static str, &'static [u8])];
/// A [`crate::mcp_catalog::McpRegistry`] that answers from captured pages.
///
/// Two real pages, captured from the registry on 2026-09-20: the first page
/// of a search for `github`, and the one entry of a search for `filesystem`
/// that carries an npm package with a named argument. Any other query is an
/// empty page. The counter says how often the registry itself was asked,
/// which is what the store in front of it is there to keep small.
#[derive(Debug, Clone)]
pub struct TestRegistry {
    pages: std::sync::Arc<Vec<(Option<String>, crate::mcp_catalog::RegistryPage)>>,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl TestRegistry {
    /// The two captured pages.
    #[must_use]
    pub fn fixtures() -> Self {
        let github: crate::mcp_catalog::RegistryPage =
            serde_json::from_str(include_str!("../fixtures/mcp-registry/search-github.json"))
                .expect("the fixture is a registry page");
        let filesystem: crate::mcp_catalog::RegistryPage = serde_json::from_str(include_str!(
            "../fixtures/mcp-registry/search-filesystem.json"
        ))
        .expect("the fixture is a registry page");
        Self {
            pages: std::sync::Arc::new(vec![
                (Some("github".to_owned()), github),
                (Some("filesystem".to_owned()), filesystem),
            ]),
            calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// How many pages the registry was asked for so far.
    #[must_use]
    pub fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::mcp_catalog::McpRegistry for TestRegistry {
    fn page(
        &self,
        search: Option<&str>,
        _cursor: Option<&str>,
    ) -> impl Future<
        Output = Result<crate::mcp_catalog::RegistryPage, crate::mcp_catalog::RegistryError>,
    > + Send {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // A search for an exact registry name answers the page that holds
        // it, the way the registry's substring match does.
        let page = self
            .pages
            .iter()
            .find(|(query, page)| {
                query.as_deref() == search
                    || search.is_some_and(|wanted| {
                        page.servers.iter().any(|entry| entry.server.name == wanted)
                    })
            })
            .map_or_default(|(_, page)| page.clone());
        core::future::ready(Ok(page))
    }
}

/// A [`crate::turnstile::SiteVerify`] that answers without a network.
///
/// [`TestGithub`] stands in for `github.com`; this stands in for
/// `challenges.cloudflare.com` — the verdict the sign-in gate consults.
/// The canned answer is constructed once, so a test's router is declared
/// with the verdict it wants rather than scripting a sequence.
#[derive(Debug, Clone)]
pub struct TestTurnstile {
    verdict: Result<crate::turnstile::Verification, crate::turnstile::TurnstileError>,
}

impl TestTurnstile {
    /// A verdict for a token Cloudflare passed on the test deployment.
    #[must_use]
    pub fn passing() -> Self {
        Self {
            verdict: Ok(crate::turnstile::Verification {
                success: true,
                action: Some(crate::turnstile::EXPECTED_ACTION.to_owned()),
                hostname: Some(TURNSTILE_HOSTNAMES.to_owned()),
                error_codes: Vec::new(),
            }),
        }
    }

    /// A verdict for a token Cloudflare examined and refused, carrying its
    /// own error codes.
    #[must_use]
    pub fn refusing(codes: &[&str]) -> Self {
        Self {
            verdict: Ok(crate::turnstile::Verification {
                success: false,
                action: None,
                hostname: None,
                error_codes: codes.iter().map(ToString::to_string).collect(),
            }),
        }
    }

    /// A pass Cloudflare issued for a different site — the hostname check
    /// is flyco's to make, and this is what it exists to refuse.
    #[must_use]
    pub fn elsewhere() -> Self {
        Self {
            verdict: Ok(crate::turnstile::Verification {
                success: true,
                action: Some(crate::turnstile::EXPECTED_ACTION.to_owned()),
                hostname: Some("turnstile.elsewhere.test".to_owned()),
                error_codes: Vec::new(),
            }),
        }
    }

    /// A siteverify call that failed before a verdict could be read.
    #[must_use]
    pub fn unreachable() -> Self {
        Self {
            verdict: Err(crate::turnstile::TurnstileError::Transport(
                "connection refused".to_owned(),
            )),
        }
    }
}

impl crate::turnstile::SiteVerify for TestTurnstile {
    fn verify(
        &self,
        _secret: &str,
        _token: &str,
        _remote_ip: Option<&str>,
    ) -> impl Future<
        Output = Result<crate::turnstile::Verification, crate::turnstile::TurnstileError>,
    > + Send {
        std::future::ready(self.verdict.clone())
    }
}

/// A [`ClaudeOauth`] that answers without a network.
///
/// It asserts what it was given rather than recording it: the client id and
/// the redirect URI are fixed by the deployment, and a PKCE flow that
/// exchanged a code without its verifier would be the bug worth catching.
/// What actually goes on the wire is pinned separately, against recorded
/// exchanges, in [`crate::anthropic`].
#[derive(Debug, Clone, Copy, Default)]
pub struct TestClaude;

impl TestClaude {
    /// The grant a fresh exchange hands back.
    fn issued() -> TokenSet {
        TokenSet {
            access_token: CLAUDE_ACCESS_TOKEN.to_owned(),
            refresh_token: CLAUDE_REFRESH_TOKEN.to_owned(),
            expires_in: CLAUDE_TOKEN_LIFETIME,
            account: Some(Account {
                email_address: Some(CLAUDE_ACCOUNT_EMAIL.to_owned()),
            }),
        }
    }

    /// The grant a refresh hands back.
    fn renewed() -> TokenSet {
        TokenSet {
            access_token: CLAUDE_RENEWED_ACCESS_TOKEN.to_owned(),
            refresh_token: CLAUDE_RENEWED_REFRESH_TOKEN.to_owned(),
            expires_in: CLAUDE_TOKEN_LIFETIME,
            account: Some(Account {
                email_address: Some(CLAUDE_ACCOUNT_EMAIL.to_owned()),
            }),
        }
    }

    /// The plan a live read answers with.
    ///
    /// Built against the clock rather than parsed from a frozen fixture,
    /// because the whole point of a live read is that its windows are
    /// still open: a document with instants in the past describes windows
    /// that have turned over, and flyco draws none of those.
    fn plan() -> PlanUsageDocument {
        let now = crate::clock::now_unix();
        let document = serde_json::json!({
            "five_hour": { "utilization": 43.4, "resets_at": iso8601(now + 2 * 60 * 60) },
            "seven_day": { "utilization": 78.0, "resets_at": iso8601(now + 3 * 24 * 60 * 60) },
            "seven_day_opus": { "utilization": 100.0, "resets_at": iso8601(now + 3 * 24 * 60 * 60) },
            "seven_day_sonnet": { "utilization": null, "resets_at": null },
        });
        serde_json::from_value(document).expect("the fixture is a plan document")
    }

    /// Anthropic's own answer to a code or refresh token it will not take.
    fn refused() -> AnthropicError {
        AnthropicError::Rejected {
            code: "invalid_grant".to_owned(),
            description: "The authorization code is invalid or has expired.".to_owned(),
        }
    }
}

impl ClaudeOauth for TestClaude {
    fn exchange(
        &self,
        request: TokenRequest<'_>,
    ) -> impl Future<Output = Result<TokenSet, AnthropicError>> + Send {
        ready(match request {
            TokenRequest::AuthorizationCode {
                code,
                state,
                client_id,
                redirect_uri,
                code_verifier,
            } => {
                assert_eq!(client_id, CLAUDE_CLIENT_ID);
                assert_eq!(redirect_uri, crate::anthropic::REDIRECT_URI);
                assert!(!state.is_empty(), "the exchange carries the minted state");
                assert!(
                    !code_verifier.is_empty(),
                    "the exchange carries the PKCE verifier the challenge was made from"
                );
                if code == CLAUDE_CODE {
                    Ok(Self::issued())
                } else {
                    Err(Self::refused())
                }
            }
            TokenRequest::RefreshToken {
                refresh_token,
                client_id,
            } => {
                assert_eq!(client_id, CLAUDE_CLIENT_ID);
                if refresh_token == CLAUDE_REFRESH_TOKEN {
                    Ok(Self::renewed())
                } else {
                    Err(Self::refused())
                }
            }
        })
    }

    fn usage(
        &self,
        access_token: &str,
    ) -> impl Future<Output = Result<PlanUsageDocument, AnthropicError>> + Send {
        ready(if access_token == CLAUDE_UNREADABLE_TOKEN {
            // A token Anthropic will not answer for: the account is linked
            // and the plan cannot be read, which is the third state the
            // account view has to be able to say out loud.
            Err(AnthropicError::Status(401))
        } else {
            Ok(Self::plan())
        })
    }
}

/// An instant as Anthropic states one: RFC 3339, to the second.
fn iso8601(unix: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp(i64::try_from(unix).expect("a plausible clock"))
        .expect("a plausible clock")
        .format(&time::format_description::well_known::Rfc3339)
        .expect("RFC 3339 formats any instant")
}

/// The only pasted key [`TestDevin`] resolves an identity for.
pub const DEVIN_API_KEY: &str = "devi-flyco-test-key";

/// The credential [`TestDevin`] redeems a code for — the
/// `devin-session-token$…` shape the live exchange mints.
pub const DEVIN_SESSION_TOKEN: &str = "devin-session-token$flyco-test-session-jwt";

/// The name [`TestDevin`] reports, which becomes the account's label.
pub const DEVIN_ACCOUNT_NAME: &str = "Test Devin";

/// The only authorization code [`TestDevin`] will redeem.
pub const DEVIN_CODE: &str = "a-pasted-devin-authorization-code";

/// A [`DevinApi`] that answers without a network.
///
/// The credentials it knows are [`DEVIN_API_KEY`] and
/// [`DEVIN_SESSION_TOKEN`] and the only code it redeems is
/// [`DEVIN_CODE`]; anything else is Devin's refusal, so a test
/// exercises the same accept-or-reject split the live exchange and
/// `/v3/self` reads make.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestDevin;

impl DevinApi for TestDevin {
    fn self_identity(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<DevinSelf, DevinError>> + Send {
        ready(if key == DEVIN_API_KEY || key == DEVIN_SESSION_TOKEN {
            Ok(DevinSelf::WindsurfSession {
                user_name: Some(DEVIN_ACCOUNT_NAME.to_owned()),
            })
        } else {
            Err(DevinError::Rejected)
        })
    }

    fn redeem_grant(
        &self,
        code: &str,
        verifier: &str,
    ) -> impl Future<Output = Result<String, DevinError>> + Send {
        ready(if code == DEVIN_CODE {
            assert!(
                !verifier.is_empty(),
                "the exchange carries the PKCE verifier the challenge was made from"
            );
            Ok(DEVIN_SESSION_TOKEN.to_owned())
        } else {
            Err(DevinError::GrantRejected(
                "invalid_grant: The authorization code is invalid or has expired.".to_owned(),
            ))
        })
    }
}

/// The device authorization [`TestCodex`] creates.
pub const CODEX_DEVICE_AUTH_ID: &str = "devauth_flyco-test";

/// The one-time code [`TestCodex`] shows the user.
pub const CODEX_USER_CODE: &str = "FLYC-8QK2";

/// How often [`TestCodex`] says to poll.
pub const CODEX_POLL_INTERVAL_SECONDS: u64 = 5;

/// The authorization code an approved device authorization yields.
pub const CODEX_AUTHORIZATION_CODE: &str = "ac_flyco-test-device";

/// The PKCE verifier `OpenAI` hands back with it.
pub const CODEX_CODE_VERIFIER: &str = "cGtjZS12ZXJpZmllci1mcm9tLW9wZW5haQ";

/// The id token a redeemed code yields. Names the account and workspace.
pub const CODEX_ID_TOKEN: &str = include_str!("../fixtures/openai/id_token.jwt");

/// The access token a redeemed code yields; its `exp` is
/// [`CODEX_TOKEN_EXPIRY`].
pub const CODEX_ACCESS_TOKEN: &str = include_str!("../fixtures/openai/access_token.jwt");

/// The access token a refresh yields, so a rotation is visible.
pub const CODEX_RENEWED_ACCESS_TOKEN: &str =
    include_str!("../fixtures/openai/renewed_access_token.jwt");

/// The refresh token a redeemed code yields.
pub const CODEX_REFRESH_TOKEN: &str = "rt_flyco-test-issued";

/// The refresh token a refresh yields; grants rotate both halves.
pub const CODEX_RENEWED_REFRESH_TOKEN: &str = "rt_flyco-test-renewed";

/// `exp` of [`CODEX_ACCESS_TOKEN`].
pub const CODEX_TOKEN_EXPIRY: u64 = 1_787_003_600;

/// `exp` of [`CODEX_RENEWED_ACCESS_TOKEN`].
pub const CODEX_RENEWED_TOKEN_EXPIRY: u64 = 1_893_459_600;

/// `chatgpt_account_id` of [`CODEX_ID_TOKEN`].
pub const CODEX_ACCOUNT_ID: &str = "acc_01JD5XKQZ8";

/// The address [`CODEX_ID_TOKEN`] names, which becomes the account's label.
pub const CODEX_ACCOUNT_EMAIL: &str = "me@lexo.cool";

/// What [`TestCodex`] does when a device authorization is polled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodexBehaviour {
    /// The user has already approved the code.
    #[default]
    Approved,
    /// Nobody has approved the code yet.
    Pending,
    /// `OpenAI` asks the client to wait longer (`slow_down`), each answer
    /// adding to the interval.
    SlowDown,
    /// `OpenAI` will not start a device sign-in for this account.
    DeviceAuthDisabled,
    /// The device authorization expired before it was approved.
    Expired,
    /// `OpenAI` refuses whatever it is handed.
    Refused,
}

/// A [`CodexOauth`] that answers without a network.
///
/// It asserts the client id rather than recording it, for the reason
/// [`TestClaude`] does: what actually goes on the wire is pinned separately,
/// against recorded exchanges, in [`crate::openai`]. What varies here is
/// only *which* of `OpenAI`'s four answers a test wants.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestCodex {
    /// Which answer this client gives.
    pub behaviour: CodexBehaviour,
}

impl TestCodex {
    /// A client whose device authorization is already approved.
    #[must_use]
    pub const fn approved() -> Self {
        Self {
            behaviour: CodexBehaviour::Approved,
        }
    }

    /// A client whose device authorization is still outstanding.
    #[must_use]
    pub const fn pending() -> Self {
        Self {
            behaviour: CodexBehaviour::Pending,
        }
    }

    /// A client whose account has device-code login switched off.
    #[must_use]
    pub const fn device_auth_disabled() -> Self {
        Self {
            behaviour: CodexBehaviour::DeviceAuthDisabled,
        }
    }

    /// A client whose device authorization expired before it was approved.
    #[must_use]
    pub const fn expired() -> Self {
        Self {
            behaviour: CodexBehaviour::Expired,
        }
    }

    /// A client that refuses every grant.
    #[must_use]
    pub const fn refused() -> Self {
        Self {
            behaviour: CodexBehaviour::Refused,
        }
    }

    /// `OpenAI`'s own answer to a grant it will not take.
    fn refusal() -> OpenAiError {
        OpenAiError::Rejected {
            code: "invalid_grant".to_owned(),
            description: "The authorization code is invalid or has expired.".to_owned(),
        }
    }

    /// `OpenAI`'s own answer to a device authorization that ran out.
    fn expiry() -> OpenAiError {
        OpenAiError::Rejected {
            code: "expired_token".to_owned(),
            description: "The device authorization expired.".to_owned(),
        }
    }
}

impl CodexOauth for TestCodex {
    fn request_user_code(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<DeviceAuth, OpenAiError>> + Send {
        assert_eq!(client_id, CODEX_CLIENT_ID);
        ready(match self.behaviour {
            CodexBehaviour::DeviceAuthDisabled => Err(OpenAiError::DeviceAuthDisabled),
            _ => Ok(serde_json::from_value(serde_json::json!({
                "device_auth_id": CODEX_DEVICE_AUTH_ID,
                "user_code": CODEX_USER_CODE,
                "interval": CODEX_POLL_INTERVAL_SECONDS.to_string(),
            }))
            .expect("the fixture is a device authorization")),
        })
    }

    fn poll_device_code(
        &self,
        device_auth_id: &str,
        user_code: &str,
    ) -> impl Future<Output = Result<DevicePoll, OpenAiError>> + Send {
        assert_eq!(device_auth_id, CODEX_DEVICE_AUTH_ID);
        assert_eq!(user_code, CODEX_USER_CODE);
        ready(match self.behaviour {
            CodexBehaviour::Pending => Ok(DevicePoll::Pending),
            CodexBehaviour::SlowDown => Err(OpenAiError::Rejected {
                code: "slow_down".to_owned(),
                description: "Wait longer".to_owned(),
            }),
            CodexBehaviour::Expired => Err(Self::expiry()),
            CodexBehaviour::Refused => Err(Self::refusal()),
            CodexBehaviour::DeviceAuthDisabled => Err(OpenAiError::DeviceAuthDisabled),
            CodexBehaviour::Approved => Ok(DevicePoll::Approved(
                serde_json::from_value::<DeviceCode>(serde_json::json!({
                    "authorization_code": CODEX_AUTHORIZATION_CODE,
                    "code_verifier": CODEX_CODE_VERIFIER,
                }))
                .expect("the fixture is a device code"),
            )),
        })
    }

    fn exchange(
        &self,
        request: openai::TokenRequest<'_>,
    ) -> impl Future<Output = Result<openai::TokenSet, OpenAiError>> + Send {
        if self.behaviour == CodexBehaviour::Refused {
            return ready(Err(Self::refusal()));
        }
        ready(match request {
            openai::TokenRequest::AuthorizationCode {
                code,
                redirect_uri,
                client_id,
                code_verifier,
            } => {
                assert_eq!(client_id, CODEX_CLIENT_ID);
                assert_eq!(redirect_uri, openai::REDIRECT_URI);
                assert_eq!(code_verifier, CODEX_CODE_VERIFIER);
                if code == CODEX_AUTHORIZATION_CODE {
                    Ok(openai::TokenSet {
                        id_token: Some(CODEX_ID_TOKEN.to_owned()),
                        access_token: Some(CODEX_ACCESS_TOKEN.to_owned()),
                        refresh_token: Some(CODEX_REFRESH_TOKEN.to_owned()),
                    })
                } else {
                    Err(Self::refusal())
                }
            }
            openai::TokenRequest::RefreshToken {
                refresh_token,
                client_id,
            } => {
                assert_eq!(client_id, CODEX_CLIENT_ID);
                if refresh_token == CODEX_REFRESH_TOKEN {
                    Ok(openai::TokenSet {
                        id_token: Some(CODEX_ID_TOKEN.to_owned()),
                        access_token: Some(CODEX_RENEWED_ACCESS_TOKEN.to_owned()),
                        refresh_token: Some(CODEX_RENEWED_REFRESH_TOKEN.to_owned()),
                    })
                } else {
                    Err(Self::refusal())
                }
            }
        })
    }
}

// ── Grok model-account sign-ins ──

/// The device code [`TestXai`] expects to be polled.
pub const XAI_DEVICE_CODE: &str = "dc_flyco-test-device";

/// The user code [`TestXai`] hands out.
pub const XAI_USER_CODE: &str = "XAI-8QK2";

/// How often xAI asks the browser to poll.
pub const XAI_POLL_INTERVAL_SECONDS: u64 = 5;

/// The id token an approved xAI device authorization yields.
pub const XAI_ID_TOKEN: &str = include_str!("../fixtures/xai/id_token.jwt");

/// The access token an approved xAI device authorization yields; its `exp` is
/// [`XAI_TOKEN_EXPIRY`].
pub const XAI_ACCESS_TOKEN: &str = include_str!("../fixtures/xai/access_token.jwt");

/// The access token an xAI refresh yields, so a rotation is visible.
pub const XAI_RENEWED_ACCESS_TOKEN: &str = include_str!("../fixtures/xai/renewed_access_token.jwt");

/// The refresh token an approved xAI device authorization yields.
pub const XAI_REFRESH_TOKEN: &str = "xrt_flyco-test-issued";

/// The refresh token an xAI refresh yields; grants rotate both halves.
pub const XAI_RENEWED_REFRESH_TOKEN: &str = "xrt_flyco-test-renewed";

/// `exp` of [`XAI_ACCESS_TOKEN`].
pub const XAI_TOKEN_EXPIRY: u64 = 1_893_456_000;

/// `exp` of [`XAI_RENEWED_ACCESS_TOKEN`].
pub const XAI_RENEWED_TOKEN_EXPIRY: u64 = 1_893_459_600;

/// The address [`XAI_ID_TOKEN`] names, which becomes the account's label.
pub const XAI_ACCOUNT_EMAIL: &str = "me@lexo.cool";

/// What [`TestXai`] does when a device authorization is polled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum XaiBehaviour {
    /// The user has already approved the code.
    #[default]
    Approved,
    /// Nobody has approved the code yet.
    Pending,
    /// xAI has asked the client to slow down.
    SlowDown,
    /// The device authorization expired before it was approved.
    Expired,
    /// The user declined the device authorization.
    Denied,
    /// xAI refuses whatever it is handed.
    Refused,
}

/// A [`XaiOauth`] that answers without a network.
///
/// It asserts the public client id and device code rather than recording
/// them, for the same reason [`TestCodex`] does: what goes on the wire is
/// pinned against recorded exchanges in [`crate::xai`]. What varies here is
/// only which of xAI's answers a test wants.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestXai {
    /// Which answer this client gives.
    pub behaviour: XaiBehaviour,
}

impl TestXai {
    /// A client whose device authorization is already approved.
    #[must_use]
    pub const fn approved() -> Self {
        Self {
            behaviour: XaiBehaviour::Approved,
        }
    }

    /// A client whose device authorization is still outstanding.
    #[must_use]
    pub const fn pending() -> Self {
        Self {
            behaviour: XaiBehaviour::Pending,
        }
    }

    /// A client whose device authorization is backing off.
    #[must_use]
    pub const fn slow_down() -> Self {
        Self {
            behaviour: XaiBehaviour::SlowDown,
        }
    }

    /// A client whose device authorization expired before it was approved.
    #[must_use]
    pub const fn expired() -> Self {
        Self {
            behaviour: XaiBehaviour::Expired,
        }
    }

    /// A client whose device authorization the user declined.
    #[must_use]
    pub const fn denied() -> Self {
        Self {
            behaviour: XaiBehaviour::Denied,
        }
    }

    /// A client that refuses every grant.
    #[must_use]
    pub const fn refused() -> Self {
        Self {
            behaviour: XaiBehaviour::Refused,
        }
    }

    /// xAI's own answer to a grant it will not take.
    fn refusal() -> XaiError {
        XaiError::Rejected {
            code: "invalid_grant".to_owned(),
            description: "The refresh token is invalid or has expired.".to_owned(),
        }
    }
}

impl XaiOauth for TestXai {
    fn request_device_code(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<xai::DeviceAuthorization, XaiError>> + Send {
        assert_eq!(client_id, xai::CLIENT_ID);
        ready(match self.behaviour {
            XaiBehaviour::Refused => Err(Self::refusal()),
            _ => Ok(xai::DeviceAuthorization {
                device_code: XAI_DEVICE_CODE.to_owned(),
                user_code: XAI_USER_CODE.to_owned(),
                verification_uri: "https://accounts.x.ai/oauth2/device".to_owned(),
                verification_uri_complete: Some(format!(
                    "https://accounts.x.ai/oauth2/device?user_code={XAI_USER_CODE}"
                )),
                expires_in: Some(900),
                interval: Some(XAI_POLL_INTERVAL_SECONDS),
            }),
        })
    }

    fn poll_device_code(
        &self,
        client_id: &str,
        device_code: &str,
        interval_seconds: u64,
    ) -> impl Future<Output = Result<xai::DevicePoll, XaiError>> + Send {
        assert_eq!(client_id, xai::CLIENT_ID);
        assert_eq!(device_code, XAI_DEVICE_CODE);
        ready(match self.behaviour {
            XaiBehaviour::Pending => Ok(xai::DevicePoll::Pending { interval_seconds }),
            XaiBehaviour::SlowDown => Ok(xai::DevicePoll::Pending {
                interval_seconds: interval_seconds
                    .saturating_add(crate::vendors::SLOW_DOWN_INCREMENT_SECONDS),
            }),
            XaiBehaviour::Expired => Err(XaiError::Expired),
            XaiBehaviour::Denied => Err(XaiError::Denied),
            XaiBehaviour::Refused => Err(Self::refusal()),
            XaiBehaviour::Approved => Ok(xai::DevicePoll::Approved(xai::TokenSet {
                access_token: Some(XAI_ACCESS_TOKEN.to_owned()),
                refresh_token: Some(XAI_REFRESH_TOKEN.to_owned()),
                id_token: Some(XAI_ID_TOKEN.to_owned()),
                expires_in: Some(3_600),
            })),
        })
    }

    fn refresh(
        &self,
        client_id: &str,
        refresh_token: &str,
    ) -> impl Future<Output = Result<xai::TokenSet, XaiError>> + Send {
        assert_eq!(client_id, xai::CLIENT_ID);
        ready(match self.behaviour {
            XaiBehaviour::Refused => Err(Self::refusal()),
            _ if refresh_token == XAI_REFRESH_TOKEN => Ok(xai::TokenSet {
                access_token: Some(XAI_RENEWED_ACCESS_TOKEN.to_owned()),
                refresh_token: Some(XAI_RENEWED_REFRESH_TOKEN.to_owned()),
                id_token: None,
                expires_in: Some(3_600),
            }),
            _ => Err(Self::refusal()),
        })
    }
}

// ── The two cloud sign-ins ──

/// The authorization code [`TestMicrosoft`] and [`TestGoogle`] will redeem.
///
/// One constant for both: what a fake is asked to distinguish is the code it
/// was given from anything else, and two spellings of "the right code" would
/// only be two things to keep in step.
pub const CLOUD_CODE: &str = "the-authorization-code";

/// The Microsoft account [`TestMicrosoft`] reports.
pub const AZURE_ACCOUNT: &str = "me@lexo.cool";

/// The subscription [`TestMicrosoft`] offers.
pub const AZURE_SUBSCRIPTION_ID: &str = "00000000-1111-4222-8333-444444444444";

/// What it is called.
pub const AZURE_SUBSCRIPTION_NAME: &str = "Visual Studio Enterprise";

/// The directory the signed-in Microsoft account belongs to.
pub const AZURE_TENANT_ID: &str = "11111111-2222-4333-8444-555555555555";

/// The application id of the service principal [`TestMicrosoft`] creates.
pub const AZURE_APP_CLIENT_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

/// The client secret it mints for it.
pub const AZURE_APP_CLIENT_SECRET: &str = "the-minted-client-secret";

/// The Google account [`TestGoogle`] reports.
pub const GCP_ACCOUNT: &str = "me@lexo.cool";

/// The project [`TestGoogle`] offers.
pub const GCP_PROJECT_ID: &str = "flyco-dev-4821";

/// What it is called.
pub const GCP_PROJECT_NAME: &str = "flyco dev";

/// The service-account key document [`TestGoogle`] mints.
pub const GCP_SERVICE_ACCOUNT_JSON: &str = include_str!("../fixtures/google/key_document.json");

/// What a cloud vendor does when a sign-in reaches it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CloudBehaviour {
    /// It signs the user in and creates what it is asked for.
    #[default]
    Succeeds,
    /// It refuses everything, the way it does when consent was declined.
    Refused,
}

/// A [`MicrosoftOauth`] that answers without a network.
///
/// It asserts the deployment's own client credentials rather than recording
/// them, for the reason [`TestClaude`] does: what actually goes on the wire
/// is pinned separately, against recorded exchanges, in
/// [`crate::microsoft`]. What varies here is only which of Microsoft's two
/// answers a test wants.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestMicrosoft {
    /// Which answer this client gives.
    pub behaviour: CloudBehaviour,
}

impl TestMicrosoft {
    /// A Microsoft that signs the user in.
    #[must_use]
    pub const fn succeeding() -> Self {
        Self {
            behaviour: CloudBehaviour::Succeeds,
        }
    }

    /// A Microsoft that refuses.
    #[must_use]
    pub const fn refusing() -> Self {
        Self {
            behaviour: CloudBehaviour::Refused,
        }
    }

    /// Microsoft's own answer to something it will not take.
    fn refusal() -> MicrosoftError {
        MicrosoftError::Rejected {
            code: "invalid_grant".to_owned(),
            description: "The authorization code is invalid or has expired.".to_owned(),
        }
    }
}

impl MicrosoftOauth for TestMicrosoft {
    fn sign_in(
        &self,
        client: microsoft::OauthClient<'_>,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> impl Future<Output = Result<microsoft::SignIn, MicrosoftError>> + Send {
        assert_eq!(client.id, AZURE_CLIENT_ID);
        assert_eq!(client.secret, AZURE_CLIENT_SECRET);
        assert!(
            redirect_uri.ends_with("/v1/providers/azure/oauth/callback"),
            "the exchange is bound to flyco's own callback: {redirect_uri}"
        );
        assert!(
            !code_verifier.is_empty(),
            "the exchange carries the attempt's PKCE verifier"
        );
        ready(
            if self.behaviour == CloudBehaviour::Succeeds && code == CLOUD_CODE {
                Ok(microsoft::SignIn {
                    account: AZURE_ACCOUNT.to_owned(),
                    choices: vec![flyco_core::ProviderOauthChoice {
                        id: AZURE_SUBSCRIPTION_ID.to_owned(),
                        name: AZURE_SUBSCRIPTION_NAME.to_owned(),
                    }],
                    tokens: AzureTokens {
                        tenant_id: AZURE_TENANT_ID.to_owned(),
                        arm_token: "the-arm-token".to_owned(),
                        graph_token: "the-graph-token".to_owned(),
                    },
                })
            } else {
                Err(Self::refusal())
            },
        )
    }

    fn create_identity(
        &self,
        tokens: &AzureTokens,
        subscription_id: &str,
    ) -> impl Future<Output = Result<AzureIdentity, MicrosoftError>> + Send {
        assert_eq!(tokens.tenant_id, AZURE_TENANT_ID);
        let tenant_id = tokens.tenant_id.clone();
        let chosen = subscription_id == AZURE_SUBSCRIPTION_ID;
        ready(if self.behaviour == CloudBehaviour::Succeeds && chosen {
            Ok(AzureIdentity {
                tenant_id,
                client_id: AZURE_APP_CLIENT_ID.to_owned(),
                client_secret: AZURE_APP_CLIENT_SECRET.to_owned(),
            })
        } else {
            Err(Self::refusal())
        })
    }
}

/// A [`GoogleOauth`] that answers without a network.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestGoogle {
    /// Which answer this client gives.
    pub behaviour: CloudBehaviour,
}

impl TestGoogle {
    /// A Google that signs the user in.
    #[must_use]
    pub const fn succeeding() -> Self {
        Self {
            behaviour: CloudBehaviour::Succeeds,
        }
    }

    /// A Google that refuses.
    #[must_use]
    pub const fn refusing() -> Self {
        Self {
            behaviour: CloudBehaviour::Refused,
        }
    }

    /// Google's own answer to something it will not take.
    fn refusal() -> GoogleError {
        GoogleError::Rejected {
            status: "PERMISSION_DENIED".to_owned(),
            message: "The caller does not have permission.".to_owned(),
        }
    }
}

impl GoogleOauth for TestGoogle {
    fn sign_in(
        &self,
        client: google::OauthClient<'_>,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> impl Future<Output = Result<google::SignIn, GoogleError>> + Send {
        assert_eq!(client.id, GOOGLE_CLIENT_ID);
        assert_eq!(client.secret, GOOGLE_CLIENT_SECRET);
        assert!(
            redirect_uri.ends_with("/v1/providers/gcp/oauth/callback"),
            "the exchange is bound to flyco's own callback: {redirect_uri}"
        );
        assert!(
            !code_verifier.is_empty(),
            "the exchange carries the attempt's PKCE verifier"
        );
        ready(
            if self.behaviour == CloudBehaviour::Succeeds && code == CLOUD_CODE {
                Ok(google::SignIn {
                    account: GCP_ACCOUNT.to_owned(),
                    choices: vec![flyco_core::ProviderOauthChoice {
                        id: GCP_PROJECT_ID.to_owned(),
                        name: GCP_PROJECT_NAME.to_owned(),
                    }],
                    access_token: "the-google-token".to_owned(),
                })
            } else {
                Err(Self::refusal())
            },
        )
    }

    fn create_identity(
        &self,
        token: &str,
        project_id: &str,
    ) -> impl Future<Output = Result<String, GoogleError>> + Send {
        assert_eq!(token, "the-google-token");
        ready(
            if self.behaviour == CloudBehaviour::Succeeds && project_id == GCP_PROJECT_ID {
                Ok(GCP_SERVICE_ACCOUNT_JSON.to_owned())
            } else {
                Err(Self::refusal())
            },
        )
    }
}

/// A [`CloudLink`] that checks a credential without a cloud account.
///
/// It reproduces the two answers the live one gives that anything depends
/// on: an Azure link owns the resource group flyco creates in the
/// subscription, and an enrolled machine is not linkable by presenting a
/// credential at all. Whether a *real* credential works is pinned where it
/// can be — against the recorded exchanges in `flyco_provider`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestClouds;

impl CloudLink for TestClouds {
    fn prepare(
        &self,
        credentials: &ProviderCredentials,
        _login_key: &flyco_provider::LoginKey,
    ) -> impl Future<Output = Result<Option<String>, ApiError>> {
        ready(match credentials {
            ProviderCredentials::Azure { .. } => {
                Ok(Some(flyco_provider::azure::RESOURCE_GROUP.to_owned()))
            }
            ProviderCredentials::Host { .. } => Err(ApiError::HostNotLinkable),
            ProviderCredentials::Aws { .. }
            | ProviderCredentials::Gcp { .. }
            | ProviderCredentials::Codespaces { .. } => Ok(None),
        })
    }
}

// ── Codespaces ──

/// The repository id [`TestCodespaces`] reports for the environment it
/// ensured, and what lands in the linked credential.
pub const CODESPACES_ENV_REPO_ID: u64 = 770_001;

/// The slug [`TestCodespaces`] reports — the test user's own
/// `flyco-sessions`.
pub const CODESPACES_ENV_REPO: &str = "lexoliu/flyco-sessions";

/// A [`CodespacesLink`] that answers without a network.
///
/// It asserts what it was given rather than recording it: the token is the
/// one the OAuth callback exchanged, the owner the sign-in resolved to, and
/// the devcontainer names the control plane sessions on it boot against.
/// Whether a real repository can be ensured is pinned where it can be —
/// against recorded exchanges, in `flyco_provider`'s codespaces tests.
///
/// The same fake also answers the reconcile's reads: `reported_state` is
/// what GitHub would name for the codespace a machine's native id names —
/// `None` is "no codespace by this name" — and `destroyed` counts the
/// deletes a reconcile issues against codespaces it reported dead.
#[derive(Debug, Clone, Default)]
pub struct TestCodespaces {
    /// Which answer this client gives.
    pub behaviour: CloudBehaviour,
    /// The state the reconcile reads back, as GitHub names it.
    pub reported_state: Option<&'static str>,
    /// How many codespaces this client has been asked to delete.
    pub destroyed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl TestCodespaces {
    /// A GitHub that prepares the environment repository, and reports its
    /// codespaces `Available`.
    #[must_use]
    pub fn succeeding() -> Self {
        Self {
            behaviour: CloudBehaviour::Succeeds,
            reported_state: Some("Available"),
            ..Self::default()
        }
    }

    /// A GitHub that refuses — the answer an existing *public*
    /// `flyco-sessions` produces.
    #[must_use]
    pub fn refusing() -> Self {
        Self {
            behaviour: CloudBehaviour::Refused,
            ..Self::default()
        }
    }
}

impl crate::codespaces::CodespacesLink for TestCodespaces {
    fn ensure_environment(
        &self,
        token: &GithubToken,
        owner: &str,
        devcontainer_json: &str,
    ) -> impl Future<Output = Result<flyco_provider::codespaces::EnvRepo, flyco_provider::ProviderError>>
    {
        assert_eq!(token.access_token, GITHUB_ACCESS_TOKEN);
        assert_eq!(owner, GITHUB_LOGIN);
        assert!(
            devcontainer_json.contains("https://flyco.test"),
            "the devcontainer is rendered against this control plane: {devcontainer_json}"
        );
        ready(if self.behaviour == CloudBehaviour::Succeeds {
            Ok(flyco_provider::codespaces::EnvRepo {
                id: CODESPACES_ENV_REPO_ID,
                full_name: CODESPACES_ENV_REPO.to_owned(),
            })
        } else {
            Err(flyco_provider::ProviderError::Rejected(format!(
                "{CODESPACES_ENV_REPO} exists and is public"
            )))
        })
    }
}

/// The Codespaces link seam every test router carries.
#[must_use]
pub fn test_codespaces() -> crate::codespaces::Codespaces {
    crate::codespaces::Codespaces::Fake(TestCodespaces::succeeding())
}

/// The cloud side of linking, as every test router carries it.
#[must_use]
pub fn test_clouds() -> Clouds {
    Clouds::Fake(TestClouds)
}

/// An object storage holding a complete daemon release, as
/// `cargo xtask publish-flycod` would have left it.
///
/// Every object [`flyco_core::release`] names, under the key a publish
/// writes — a provisioning test's machine installs its daemon from these,
/// the precondition the real consumer checks before building one.
pub async fn release_bucket() -> Storage {
    let storage = Storage::new(InMemoryStorage::new());
    for object in flyco_core::release::OBJECTS {
        storage
            .put(
                &format!("{}/{}", crate::releases::ROOT, object.storage_key()),
                object.name.into(),
            )
            .await
            .expect("seed a published object");
    }
    storage
}

/// The vendor clients every test router carries.
#[must_use]
pub fn test_vendors() -> Vendors {
    Vendors::new(
        ClaudeClient::Fake(TestClaude),
        CodexClient::Fake(TestCodex::approved()),
        crate::xai::XaiClient::Fake(TestXai::approved()),
        MicrosoftClient::Fake(TestMicrosoft::succeeding()),
        GoogleClient::Fake(TestGoogle::succeeding()),
        DevinClient::Fake(TestDevin),
    )
}

/// The full control-plane router, wired to [`TestGithub`], [`TestClaude`],
/// [`TestCodex`], `db`, and the provisioning queue its session routes
/// produce to.
pub fn test_router(db: Db, queue: Queue) -> Router {
    test_router_with(db, queue, TestGithub::default(), test_vendors())
}

/// The same router, against a GitHub whose token says something else.
pub fn test_router_with_github(db: Db, queue: Queue, github: TestGithub) -> Router {
    test_router_with(db, queue, github, test_vendors())
}

/// The same router, with the GitHub and vendor clients the caller chose.
pub fn test_router_with(db: Db, queue: Queue, github: TestGithub, vendors: Vendors) -> Router {
    test_router_full(
        db,
        queue,
        github,
        TestTurnstile::passing(),
        vendors,
        TestCodespaces::succeeding(),
    )
}

/// The same router, with the Turnstile and Codespaces link seams the
/// caller chose as well.
pub fn test_router_full(
    db: Db,
    queue: Queue,
    github: TestGithub,
    turnstile: TestTurnstile,
    vendors: Vendors,
    codespaces: TestCodespaces,
) -> Router {
    router(
        test_config(),
        GithubClient::Fake(github),
        crate::turnstile::TurnstileClient::Fake(turnstile),
        crate::mcp_catalog::RegistryClient::Fake(TestRegistry::fixtures()),
        vendors,
        test_clouds(),
        crate::codespaces::Codespaces::Fake(codespaces),
        crate::request_budget::Limits::PRODUCTION,
        db,
        queue,
    )
}

/// The same router, against a registry the caller holds, so a test can
/// count how often it was asked.
pub fn test_router_with_registry(db: Db, queue: Queue, registry: TestRegistry) -> Router {
    router(
        test_config(),
        GithubClient::Fake(TestGithub::default()),
        crate::turnstile::TurnstileClient::Fake(TestTurnstile::passing()),
        crate::mcp_catalog::RegistryClient::Fake(registry),
        test_vendors(),
        test_clouds(),
        crate::codespaces::Codespaces::Fake(TestCodespaces::succeeding()),
        crate::request_budget::Limits::PRODUCTION,
        db,
        queue,
    )
}

/// The default router under request ceilings a test can reach.
pub fn test_router_budgeted(db: Db, queue: Queue, limits: crate::request_budget::Limits) -> Router {
    router(
        test_config(),
        GithubClient::Fake(TestGithub::default()),
        crate::turnstile::TurnstileClient::Fake(TestTurnstile::passing()),
        crate::mcp_catalog::RegistryClient::Fake(TestRegistry::fixtures()),
        test_vendors(),
        test_clouds(),
        crate::codespaces::Codespaces::Fake(TestCodespaces::succeeding()),
        limits,
        db,
        queue,
    )
}

/// A migrated database plus the router that talks to it.
///
/// The provisioning queue is created here and kept by the router alone,
/// because most tests only need session creation to *accept* a job. A test
/// that has to read one back hands in its own with [`migrated_router_on`].
pub async fn migrated_router(db: &Db) -> Router {
    migrated_router_on(db, Queue::new(InMemoryQueue::new())).await
}

/// A migrated database plus a router producing to a queue the caller holds.
pub async fn migrated_router_on(db: &Db, queue: Queue) -> Router {
    migrate(db).await;
    test_router(db.clone(), queue)
}

/// Applies every migration to a fresh in-memory database.
///
/// `Db` executes one statement per call, so each file is split on statement
/// boundaries first. Deliberately not skyzen's migration runner: the
/// deployed schema is applied by `wrangler d1 migrations apply`, and a
/// second runner keeping its own bookkeeping table would be a second
/// opinion about which migrations a database has.
pub async fn migrate(db: &Db) {
    for migration in MIGRATIONS {
        for statement in statements(migration) {
            db.query(&statement)
                .execute()
                .await
                .unwrap_or_else(|error| panic!("failed to apply `{statement}`: {error}"));
        }
    }
}

/// Splits a migration file into executable statements, dropping `--` comments.
pub fn statements(sql: &str) -> Vec<String> {
    let without_comments = sql
        .lines()
        .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n");

    without_comments
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Creates a user row directly, for tests that need an authenticated caller
/// without going through the OAuth flow.
pub async fn seed_user(db: &Db) -> CurrentUser {
    seed_account(db, GITHUB_ID, GITHUB_LOGIN).await
}

/// Creates a second, unrelated account.
pub async fn seed_other_user(db: &Db) -> CurrentUser {
    seed_account(db, OTHER_GITHUB_ID, OTHER_LOGIN).await
}

/// Opens a provisioning session owned by `user`, for tests that need one to
/// exist without going through `POST /v1/sessions`.
pub async fn seed_session(db: &Db, user: &CurrentUser) -> flyco_core::SessionId {
    crate::sessions::create(
        db,
        flyco_core::SESSION_CAP_MAX,
        crate::sessions::Opening {
            user: user.id,
            title: SEEDED_TITLE,
            harness: flyco_core::HarnessKind::ClaudeCode,
            repos: &[crate::sessions::RepoOpening {
                slug: TEST_REPO.parse().expect("a valid repo slug"),
                branch: TEST_DEFAULT_BRANCH.parse().expect("a valid branch"),
            }],
            machine_origin: flyco_core::MachineOrigin::Auto,
            budget: flyco_core::BudgetConfig::new(flyco_core::Usd::from_dollars(10))
                .expect("a valid budget"),
            model: &flyco_core::ModelChoice::default_of(&flyco_core::builtin_models(
                flyco_core::HarnessKind::ClaudeCode,
            )),
            permission_mode: None,
            model_account_id: None,
        },
    )
    .await
    .expect("seed a session")
    .summary
    .id
}

/// Title a seeded session carries, standing in for the excerpt a real
/// session takes from its opening prompt.
pub const SEEDED_TITLE: &str = "wire up the relay";

/// A signed-in user whose stored GitHub grant is `grant` — for tests that
/// drive the renewal path, which an undated token never reaches.
pub async fn seed_user_with_grant(db: &Db, grant: &crate::github::GithubGrant) -> CurrentUser {
    crate::users::upsert_from_github(
        db,
        &test_config(),
        &GithubUser {
            id: GITHUB_ID,
            login: GITHUB_LOGIN.to_owned(),
            name: Some(GITHUB_NAME.to_owned()),
            plan: None,
        },
        grant,
    )
    .await
    .expect("seed the user row")
}

async fn seed_account(db: &Db, github_id: i64, login: &str) -> CurrentUser {
    crate::users::upsert_from_github(
        db,
        &test_config(),
        &GithubUser {
            id: github_id,
            login: login.to_owned(),
            name: Some(GITHUB_NAME.to_owned()),
            plan: None,
        },
        &crate::github::GithubGrant {
            token: GithubToken {
                access_token: GITHUB_ACCESS_TOKEN.to_owned(),
            },
            refresh_token: None,
            expires_at_unix: None,
        },
    )
    .await
    .expect("seed the user row")
}

/// The hostname the enrolled machine every test provisions onto reports.
///
/// A real address rather than a placeholder, because it is also the machine
/// type and the region a host's catalog offers: the tests assert against the
/// same string the planner reads out of the machine's own facts.
pub const SSH_HOST: &str = "build.lexo.cool";

/// What the fixture machine says about itself.
///
/// Big enough for flyco to pick on its own, so a test that leaves the
/// machine to flyco gets this one rather than a refusal.
#[must_use]
pub fn host_facts() -> HostFacts {
    HostFacts {
        architecture: CpuArchitecture::Arm64,
        vcpus: 10,
        memory_mib: 32 * 1024,
        disk_free_gib: 400,
        podman_version: "5.4.0".to_owned(),
        kernel: "6.11.0-19-generic".to_owned(),
        hostname: SSH_HOST.to_owned(),
    }
}

/// Enrols a machine and its provider account, exactly as
/// `POST /v1/hosts/enroll` writes them.
///
/// A host is the provider whose catalog needs no network: it reports the one
/// machine it is, out of the facts it enrolled with. That is what lets
/// creation-time validation and the whole provisioning queue be exercised
/// without a cloud account.
///
/// Seeded `online`, because what a test is usually about starts after the
/// machine has arrived — the enrollment tests drive the real routes instead.
pub async fn seed_host(db: &Db, user: UserId) -> HostId {
    let id = HostId::generate();
    let facts = serde_json::to_string(&host_facts()).expect("encode host facts");
    let online = flyco_core::HostState::Online;
    let created_at = 1_787_000_000_u64;
    sql!(
        db,
        "INSERT INTO hosts (id, user_id, label, facts, token_hash, state, created_at_unix) \
         VALUES ({id}, {user}, {SSH_HOST}, {facts}, {crate::crypto::token_hash(HOST_TOKEN)}, \
                 {online}, {created_at})"
    )
    .execute()
    .await
    .expect("enrol a host");
    id
}

/// The token the seeded machine authenticates with.
pub const HOST_TOKEN: &str = "fh_a-live-host-token";

/// Links the provider account a seeded host provisions through.
pub async fn seed_provider_account(db: &Db, user: UserId) -> ProviderAccountId {
    seed_host_account(db, user).await.1
}

/// The same, answering with the machine as well as its account.
pub async fn seed_host_account(db: &Db, user: UserId) -> (HostId, ProviderAccountId) {
    let host = seed_host(db, user).await;
    let account = crate::provider_accounts::create(
        db,
        &test_config(),
        user,
        SSH_HOST.to_owned(),
        &ProviderCredentials::Host { host },
        Some(host),
    )
    .await
    .expect("link a host account")
    .id;
    (host, account)
}

/// Links an Azure account the way the store path does, without a cloud.
///
/// Deliberately without a resource group: an account with no group is the
/// one shape whose provider calls refuse *before* they reach the network —
/// see `LinkedAccount::azure_workspace` — which is what lets a consumer or
/// a queue job that asks the provider be driven for real in a unit test.
pub async fn seed_azure_account(db: &Db, user: UserId) -> ProviderAccountId {
    crate::provider_accounts::create(
        db,
        &test_config(),
        user,
        "flyco test subscription".to_owned(),
        &ProviderCredentials::Azure {
            tenant_id: "11111111-2222-4333-8444-555555555555".to_owned(),
            client_id: "66666666-7777-4888-8999-aaaaaaaaaaaa".to_owned(),
            client_secret: "not-a-real-secret".to_owned(),
            subscription_id: AZURE_SUBSCRIPTION_ID.to_owned(),
        },
        None,
    )
    .await
    .expect("link an Azure account")
    .id
}

/// Links a Codespaces account the way the OAuth finish does, without
/// GitHub.
pub async fn seed_codespaces_account(db: &Db, user: UserId) -> ProviderAccountId {
    crate::provider_accounts::create(
        db,
        &test_config(),
        user,
        GITHUB_LOGIN.to_owned(),
        &ProviderCredentials::Codespaces {
            token: GITHUB_ACCESS_TOKEN.to_owned(),
            refresh_token: None,
            token_expires_at_unix: None,
            env_repo: CODESPACES_ENV_REPO.to_owned(),
            env_repo_id: CODESPACES_ENV_REPO_ID,
            owner_id: GITHUB_ID,
            included_core_hours: 180,
        },
        None,
    )
    .await
    .expect("link a Codespaces account")
    .id
}

/// Links a Codespaces account whose GitHub grant is expiring — carrying
/// the refresh credential the renewal path rotates before the token is
/// used.
pub async fn seed_expiring_codespaces_account(
    db: &Db,
    user: UserId,
    expires_at_unix: u64,
) -> ProviderAccountId {
    crate::provider_accounts::create(
        db,
        &test_config(),
        user,
        GITHUB_LOGIN.to_owned(),
        &ProviderCredentials::Codespaces {
            token: GITHUB_ACCESS_TOKEN.to_owned(),
            refresh_token: Some(GITHUB_REFRESH_TOKEN.to_owned()),
            token_expires_at_unix: Some(expires_at_unix),
            env_repo: CODESPACES_ENV_REPO.to_owned(),
            env_repo_id: CODESPACES_ENV_REPO_ID,
            owner_id: GITHUB_ID,
            included_core_hours: 180,
        },
        None,
    )
    .await
    .expect("link a Codespaces account")
    .id
}

/// The machine a test session asks for: the enrolled machine itself.
#[must_use]
pub fn machine_choice(account: ProviderAccountId) -> MachineChoice {
    MachineChoice {
        provider_account: account,
        machine_type: SSH_HOST.to_owned(),
        // An enrolled host offers exactly one entry, and it is a container:
        // a session there has always been a Podman container.
        runtime: flyco_core::Runtime::Container,
        region: SSH_HOST.to_owned(),
        spot: true,
        disk_gib: flyco_core::DEFAULT_DISK_GIB,
    }
}

/// Test secret a linked harness account seals.
///
/// Provisioned onto every machine a Claude Code session runs on, which is
/// why the provisioning tests assert on it: a credential that does not reach
/// the daemon is a session whose agent cannot sign in.
pub const HARNESS_TOKEN: &str = "sk-ant-oat01-a-linked-account";

/// Links a harness account, sealed the way the authenticated link route does.
pub async fn seed_harness_account(db: &Db, user: UserId, harness: HarnessKind) -> HarnessAccountId {
    let credential = match harness {
        HarnessKind::ClaudeCode => StoredCredential::OauthToken {
            token: HARNESS_TOKEN.to_owned(),
        },
        HarnessKind::Codex | HarnessKind::Devin | HarnessKind::Antigravity => {
            StoredCredential::ApiKey {
                key: HARNESS_TOKEN.to_owned(),
            }
        }
        // Gateway-only harnesses carry no native credential — the table's
        // own `CHECK` would refuse the row this function was about to
        // write, so the panic says the same thing first.
        HarnessKind::Pi | HarnessKind::May => {
            panic!("a gateway harness has no native credential to seed")
        }
    };
    seed_credential(db, user, harness, &credential).await
}

/// Links a model account of `provider` directly, sealed the way the
/// OAuth approval stores it — without performing the sign-in the
/// account tests exercise.
pub async fn seed_model_account(
    db: &Db,
    user: UserId,
    provider: flyco_core::ModelProvider,
) -> flyco_core::ModelAccountId {
    let expiry = crate::clock::now_unix() + 3600;
    let credential = match provider {
        flyco_core::ModelProvider::OpenAi => {
            crate::model_accounts::StoredModelCredential::OpenAiOauth {
                id_token: CODEX_ID_TOKEN.to_owned(),
                access_token: CODEX_ACCESS_TOKEN.to_owned(),
                refresh_token: CODEX_REFRESH_TOKEN.to_owned(),
                account_id: CODEX_ACCOUNT_ID.to_owned(),
                expires_at_unix: expiry,
            }
        }
        flyco_core::ModelProvider::Xai => crate::model_accounts::StoredModelCredential::XaiOauth {
            id_token: Some(XAI_ID_TOKEN.to_owned()),
            access_token: XAI_ACCESS_TOKEN.to_owned(),
            refresh_token: XAI_REFRESH_TOKEN.to_owned(),
            expires_at_unix: expiry,
        },
    };
    crate::model_accounts::store(
        db,
        &test_config(),
        user,
        "test account",
        provider,
        &credential,
    )
    .await
    .expect("link the model account")
    .id
}

/// Links a Claude account whose token Anthropic will not read the plan
/// for, so a test can put an account into the third plan state: linked,
/// and its plan unknown.
pub async fn seed_unreadable_claude_account(db: &Db, user: UserId) -> HarnessAccountId {
    seed_credential(
        db,
        user,
        HarnessKind::ClaudeCode,
        &StoredCredential::OauthToken {
            token: CLAUDE_UNREADABLE_TOKEN.to_owned(),
        },
    )
    .await
}

/// Links a Claude account holding an OAuth grant that expires at
/// `expires_at_unix`, for the paths that refresh one before using it.
pub async fn seed_claude_oauth_account(
    db: &Db,
    user: UserId,
    expires_at_unix: u64,
) -> HarnessAccountId {
    seed_credential(
        db,
        user,
        HarnessKind::ClaudeCode,
        &StoredCredential::ClaudeOauth {
            access_token: CLAUDE_ACCESS_TOKEN.to_owned(),
            refresh_token: CLAUDE_REFRESH_TOKEN.to_owned(),
            expires_at_unix,
        },
    )
    .await
}

/// Links an independent `ChatGPT` grant — a `native_only` model account —
/// and the Codex row that references it: the dual-linked shape the
/// one-link migration produces for a user who already had a `ChatGPT`
/// account.
pub async fn seed_codex_oauth_account(
    db: &Db,
    user: UserId,
    expires_at_unix: u64,
) -> HarnessAccountId {
    let credential = crate::model_accounts::StoredModelCredential::OpenAiOauth {
        id_token: CODEX_ID_TOKEN.to_owned(),
        access_token: CODEX_ACCESS_TOKEN.to_owned(),
        refresh_token: CODEX_REFRESH_TOKEN.to_owned(),
        account_id: CODEX_ACCOUNT_ID.to_owned(),
        expires_at_unix,
    };
    let id = HarnessAccountId::generate();
    let encoded = serde_json::to_string(&credential).expect("encode a model credential");
    let sealed = test_config()
        .token_cipher()
        .seal(&encoded)
        .expect("seal a model credential");
    let label = "lexo@lexo.cool";
    let linked_at = 1_787_000_000_u64;
    sql!(
        db,
        "INSERT INTO model_accounts \
         (id, user_id, provider, label, credential_enc, linked_at_unix, expires_at_unix, native_only) \
         VALUES ({id}, {user}, 'openai', {label}, {sealed}, {linked_at}, {expires_at_unix}, 1)"
    )
    .execute()
    .await
    .expect("link the native-only grant");
    sql!(
        db,
        "INSERT INTO harness_accounts \
         (id, user_id, harness, label, linked_at_unix, expires_at_unix, model_account_id) \
         VALUES ({id}, {user}, 'codex', {label}, {linked_at}, {expires_at_unix}, {id})"
    )
    .execute()
    .await
    .expect("project the Codex account");
    id
}

/// Writes one sealed credential as a linked account.
async fn seed_credential(
    db: &Db,
    user: UserId,
    harness: HarnessKind,
    credential: &StoredCredential,
) -> HarnessAccountId {
    let id = HarnessAccountId::generate();
    let encoded = serde_json::to_string(credential).expect("encode a harness credential");
    let sealed = test_config()
        .token_cipher()
        .seal(&encoded)
        .expect("seal a harness credential");
    let label = "lexo@lexo.cool".to_owned();
    let linked_at = 1_787_000_000_u64;
    let expires_at = credential.expires_at_unix();

    sql!(
        db,
        "INSERT INTO harness_accounts \
         (id, user_id, harness, label, credential_enc, linked_at_unix, expires_at_unix) \
         VALUES ({id}, {user}, {harness}, {label}, {sealed}, {linked_at}, {expires_at}) \
         ON CONFLICT (user_id, harness) DO UPDATE SET \
         label = excluded.label, credential_enc = excluded.credential_enc, \
         linked_at_unix = excluded.linked_at_unix, \
         expires_at_unix = excluded.expires_at_unix, model_account_id = NULL \
         RETURNING id"
    )
    .fetch_scalar()
    .await
    .expect("link a harness account")
}
