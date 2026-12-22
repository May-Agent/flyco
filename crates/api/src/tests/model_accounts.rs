//! Linking a unified `ChatGPT` or Grok model account, end to end through the
//! router.
//!
//! The vendor wire formats are pinned separately in [`crate::openai`] and
//! [`crate::xai`]. What is asserted here is the account boundary around
//! them: the secret half of a device authorization never reaches the
//! browser, polling is not consumption, approval creates a provider-scoped
//! account rather than a harness account, the grant is sealed before D1
//! sees it, and refresh-on-use rotates it behind the same compare-and-swap
//! rule harness credentials use.

use flyco_core::{
    ModelAccess, ModelAccessRequest, ModelAccountView, ModelOauthPending, ModelOauthStart,
    ModelProvider, Problem, SessionState,
};
use skyzen::routing::Router;
use skyzen::sql;
use skyzen_services::{Db, Kv, Queue};
use skyzen_test::mock::InMemoryQueue;
use skyzen_test::{TestClient, TestContext};

use crate::anthropic::ClaudeClient;
use crate::clock::now_unix;
use crate::devin::DevinClient;
use crate::error::ApiError;
use crate::google::GoogleClient;
use crate::microsoft::MicrosoftClient;
use crate::model_accounts::{self, StoredModelCredential};
use crate::openai::CodexClient;
use crate::session;
use crate::testing::{
    CODEX_ACCESS_TOKEN, CODEX_ACCOUNT_EMAIL, CODEX_ACCOUNT_ID, CODEX_DEVICE_AUTH_ID,
    CODEX_ID_TOKEN, CODEX_POLL_INTERVAL_SECONDS, CODEX_REFRESH_TOKEN, CODEX_RENEWED_ACCESS_TOKEN,
    CODEX_RENEWED_REFRESH_TOKEN, CODEX_TOKEN_EXPIRY, CODEX_USER_CODE, CodexBehaviour, TestClaude,
    TestCodex, TestDevin, TestGithub, TestGoogle, TestMicrosoft, TestXai, XAI_ACCESS_TOKEN,
    XAI_ACCOUNT_EMAIL, XAI_DEVICE_CODE, XAI_ID_TOKEN, XAI_POLL_INTERVAL_SECONDS, XAI_REFRESH_TOKEN,
    XAI_RENEWED_ACCESS_TOKEN, XAI_RENEWED_REFRESH_TOKEN, XAI_RENEWED_TOKEN_EXPIRY,
    XAI_TOKEN_EXPIRY, XAI_USER_CODE, migrate, seed_other_user, seed_user, test_config,
    test_router_with, test_vendors,
};
use crate::vendors::Vendors;
use crate::xai::XaiClient;

/// Where a running attempt is polled.
fn poll_path(started: &ModelOauthStart) -> String {
    format!("/v1/model-accounts/oauth/{}", started.attempt_id)
}

/// A signed-in caller and the router they call, with both vendors standing
/// in for whatever this test needs them to be.
async fn signed_in_with(
    ctx: &TestContext,
    kv: &Kv,
    db: &Db,
    codex: TestCodex,
    xai: TestXai,
) -> (TestClient<Router>, flyco_core::CurrentUser, String) {
    migrate(db).await;
    let router = test_router_with(
        db.clone(),
        Queue::new(InMemoryQueue::new()),
        TestGithub::default(),
        Vendors::new(
            ClaudeClient::Fake(TestClaude),
            CodexClient::Fake(codex),
            XaiClient::Fake(xai),
            MicrosoftClient::Fake(TestMicrosoft::succeeding()),
            GoogleClient::Fake(TestGoogle::succeeding()),
            DevinClient::Fake(TestDevin),
        ),
    );
    let user = seed_user(db).await;
    let token = session::issue(kv, user.id).await.expect("issue a session");
    (ctx.client(router), user, token)
}

/// Begins a provider's sign-in, returning what the page is given to show.
async fn begin(client: &TestClient<Router>, token: &str, provider: &str) -> ModelOauthStart {
    let response = client
        .post(&format!("/v1/model-accounts/{provider}/oauth/start"))
        .bearer(token)
        .send()
        .await;
    response.assert_status(200);
    response.json()
}

/// Writes one sealed credential as a linked model account.
async fn seed_xai_account(db: &Db, user: flyco_core::UserId, expires_at_unix: u64) {
    let credential = StoredModelCredential::XaiOauth {
        id_token: Some(XAI_ID_TOKEN.to_owned()),
        access_token: XAI_ACCESS_TOKEN.to_owned(),
        refresh_token: XAI_REFRESH_TOKEN.to_owned(),
        expires_at_unix,
    };
    seed_credential(db, user, ModelProvider::Xai, &credential).await;
}

/// Writes one sealed `ChatGPT` credential as a linked model account.
async fn seed_openai_account(db: &Db, user: flyco_core::UserId, expires_at_unix: u64) {
    let credential = StoredModelCredential::OpenAiOauth {
        id_token: CODEX_ID_TOKEN.to_owned(),
        access_token: CODEX_ACCESS_TOKEN.to_owned(),
        refresh_token: CODEX_REFRESH_TOKEN.to_owned(),
        account_id: CODEX_ACCOUNT_ID.to_owned(),
        expires_at_unix,
    };
    seed_credential(db, user, ModelProvider::OpenAi, &credential).await;
}

/// Writes one sealed credential as a linked model account.
async fn seed_credential(
    db: &Db,
    user: flyco_core::UserId,
    provider: ModelProvider,
    credential: &StoredModelCredential,
) {
    let id = flyco_core::ModelAccountId::generate();
    let encoded = serde_json::to_string(credential).expect("encode a model credential");
    let sealed = test_config()
        .token_cipher()
        .seal(&encoded)
        .expect("seal a model credential");
    let label = match provider {
        ModelProvider::OpenAi => CODEX_ACCOUNT_EMAIL.to_owned(),
        ModelProvider::Xai => XAI_ACCOUNT_EMAIL.to_owned(),
    };
    let linked_at = 1_787_000_000_u64;
    let expires_at = match credential {
        StoredModelCredential::OpenAiOauth {
            expires_at_unix, ..
        }
        | StoredModelCredential::XaiOauth {
            expires_at_unix, ..
        } => *expires_at_unix,
    };

    sql!(
        db,
        "INSERT INTO model_accounts \
         (id, user_id, provider, label, credential_enc, linked_at_unix, expires_at_unix) \
         VALUES ({id}, {user}, {provider}, {label}, {sealed}, {linked_at}, {expires_at})"
    )
    .execute()
    .await
    .expect("link a model account");
}

/// Reads the sealed grant exactly as it is stored, without the refresh
/// point-of-use would perform. Approval tests need the issued grant rather
/// than the renewed one, because every fixture token is deliberately fixed
/// in time and may already be inside the renewal window.
async fn stored_credential(
    db: &Db,
    user: flyco_core::UserId,
    provider: ModelProvider,
) -> StoredModelCredential {
    let sealed: String = sql!(
        db,
        "SELECT credential_enc FROM model_accounts WHERE user_id = {user} AND provider = {provider}"
    )
    .fetch_scalar()
    .await
    .expect("read the sealed credential");
    let encoded = test_config()
        .token_cipher()
        .open(&sealed)
        .expect("unseal the credential");
    serde_json::from_str(&encoded).expect("decode the credential")
}

#[skyzen::test]
async fn a_chatgpt_sign_in_starts_with_a_code_and_never_its_secret_half(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::pending()).await;
    let response = client
        .post("/v1/model-accounts/openai/oauth/start")
        .bearer(&token)
        .send()
        .await;
    response.assert_status(200);
    let started: ModelOauthStart = response.json();

    assert_eq!(started.user_code, CODEX_USER_CODE);
    assert_eq!(
        started.verification_url,
        "https://auth.openai.com/codex/device"
    );
    assert_eq!(started.interval_seconds, CODEX_POLL_INTERVAL_SECONDS);
    assert!(
        !response.body_text().contains(CODEX_DEVICE_AUTH_ID),
        "the id that redeems the grant must stay in the control plane"
    );
}

#[skyzen::test]
async fn a_grok_sign_in_starts_with_xais_own_verification_page(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::pending()).await;
    let response = client
        .post("/v1/model-accounts/xai/oauth/start")
        .bearer(&token)
        .send()
        .await;
    response.assert_status(200);
    let started: ModelOauthStart = response.json();

    assert_eq!(started.user_code, XAI_USER_CODE);
    assert_eq!(
        started.verification_url,
        "https://accounts.x.ai/oauth2/device"
    );
    assert_eq!(
        started.verification_url_complete.as_deref(),
        Some("https://accounts.x.ai/oauth2/device?user_code=XAI-8QK2")
    );
    assert_eq!(started.interval_seconds, XAI_POLL_INTERVAL_SECONDS);
    assert!(
        !response.body_text().contains(XAI_DEVICE_CODE),
        "the code that redeems the grant must stay in the control plane"
    );
}

#[skyzen::test]
async fn an_unknown_provider_is_not_a_sign_in(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::pending()).await;
    let response = client
        .post("/v1/model-accounts/google/oauth/start")
        .bearer(&token)
        .send()
        .await;
    response.assert_status(404);
    assert_eq!(
        response.json::<Problem>().kind,
        "https://flyco.dev/problems/model-provider-not-found"
    );
}

#[skyzen::test]
async fn a_poll_before_approval_says_pending_and_keeps_the_attempt(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::pending()).await;
    let started = begin(&client, &token, "openai").await;

    for _ in 0..3 {
        let response = client.get(&poll_path(&started)).bearer(&token).send().await;
        response.assert_status(200);
        assert_eq!(
            response.json::<ModelOauthPending>(),
            ModelOauthPending::Pending {
                interval_seconds: CODEX_POLL_INTERVAL_SECONDS
            }
        );
    }
}

#[skyzen::test]
async fn an_expired_chatgpt_attempt_is_over_rather_than_a_vendor_error(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::expired(), TestXai::pending()).await;
    let started = begin(&client, &token, "openai").await;

    let response = client.get(&poll_path(&started)).bearer(&token).send().await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        "https://flyco.dev/problems/model-oauth-attempt-expired"
    );

    let again = client.get(&poll_path(&started)).bearer(&token).send().await;
    again.assert_status(400);
    assert_eq!(
        again.json::<Problem>().kind,
        "https://flyco.dev/problems/model-oauth-attempt-expired"
    );
}

#[skyzen::test]
async fn an_expired_grok_attempt_is_over_rather_than_a_vendor_error(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::expired()).await;
    let started = begin(&client, &token, "xai").await;

    let response = client.get(&poll_path(&started)).bearer(&token).send().await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        "https://flyco.dev/problems/model-oauth-attempt-expired"
    );

    let again = client.get(&poll_path(&started)).bearer(&token).send().await;
    again.assert_status(400);
}

#[skyzen::test]
async fn a_declined_grok_sign_in_is_terminal(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::denied()).await;
    let started = begin(&client, &token, "xai").await;

    let response = client.get(&poll_path(&started)).bearer(&token).send().await;
    response.assert_status(422);
    assert_eq!(
        response.json::<Problem>().kind,
        "https://flyco.dev/problems/model-oauth-rejected"
    );

    let again = client.get(&poll_path(&started)).bearer(&token).send().await;
    again.assert_status(400);
    assert_eq!(
        again.json::<Problem>().kind,
        "https://flyco.dev/problems/model-oauth-attempt-expired"
    );
}

#[skyzen::test]
async fn xais_slow_down_is_cumulative_across_stateless_polls(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::slow_down()).await;
    let started = begin(&client, &token, "xai").await;

    let response = client.get(&poll_path(&started)).bearer(&token).send().await;
    response.assert_status(200);
    assert_eq!(
        response.json::<ModelOauthPending>(),
        ModelOauthPending::Pending {
            interval_seconds: XAI_POLL_INTERVAL_SECONDS + 5
        }
    );

    let second = client.get(&poll_path(&started)).bearer(&token).send().await;
    second.assert_status(200);
    assert_eq!(
        second.json::<ModelOauthPending>(),
        ModelOauthPending::Pending {
            interval_seconds: XAI_POLL_INTERVAL_SECONDS + 10
        }
    );
}

#[skyzen::test]
async fn openais_slow_down_is_cumulative_across_stateless_polls(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) = signed_in_with(
        &ctx,
        &kv,
        &db,
        TestCodex {
            behaviour: CodexBehaviour::SlowDown,
        },
        TestXai::pending(),
    )
    .await;
    let started = begin(&client, &token, "openai").await;

    for extra in [5_u64, 10] {
        let response = client.get(&poll_path(&started)).bearer(&token).send().await;
        response.assert_status(200);
        assert_eq!(
            response.json::<ModelOauthPending>(),
            ModelOauthPending::Pending {
                interval_seconds: CODEX_POLL_INTERVAL_SECONDS + extra
            }
        );

        // Backing off must never prolong the attempt: every rewrite keeps
        // the deadline the sign-in was stored with.
        let entry = crate::expiring::get_entry::<serde_json::Value>(
            &kv,
            &format!("auth:model-oauth:{}", started.attempt_id),
        )
        .await
        .expect("read the attempt")
        .expect("a live attempt");
        assert_eq!(entry.expires_at_unix, started.expires_at_unix);
    }
}

#[skyzen::test]
async fn an_approved_chatgpt_code_links_a_model_account_not_a_harness_account(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::pending()).await;
    let started = begin(&client, &token, "openai").await;

    let response = client.get(&poll_path(&started)).bearer(&token).send().await;
    response.assert_status(201);
    let view: ModelAccountView = response.json();
    assert_eq!(view.provider, ModelProvider::OpenAi);
    assert_eq!(view.label, CODEX_ACCOUNT_EMAIL);
    assert_eq!(view.expires_at_unix, CODEX_TOKEN_EXPIRY);

    let credential = stored_credential(&db, user.id, ModelProvider::OpenAi).await;
    assert!(matches!(
        credential,
        StoredModelCredential::OpenAiOauth {
            id_token,
            access_token,
            refresh_token,
            account_id,
            expires_at_unix,
        } if id_token == CODEX_ID_TOKEN
            && access_token == CODEX_ACCESS_TOKEN
            && refresh_token == CODEX_REFRESH_TOKEN
            && account_id == CODEX_ACCOUNT_ID
            && expires_at_unix == CODEX_TOKEN_EXPIRY
    ));

    let user_id = user.id;
    let harness_rows: i64 = sql!(
        db,
        "SELECT COUNT(*) FROM harness_accounts WHERE user_id = {user_id}"
    )
    .fetch_scalar()
    .await
    .expect("count harness accounts");
    assert_eq!(harness_rows, 0);
}

#[skyzen::test]
async fn an_approved_grok_code_links_the_account_the_id_token_names(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::approved()).await;
    let started = begin(&client, &token, "xai").await;

    let response = client.get(&poll_path(&started)).bearer(&token).send().await;
    response.assert_status(201);
    let view: ModelAccountView = response.json();
    assert_eq!(view.provider, ModelProvider::Xai);
    assert_eq!(view.label, XAI_ACCOUNT_EMAIL);
    assert_eq!(view.expires_at_unix, XAI_TOKEN_EXPIRY);

    let credential = stored_credential(&db, user.id, ModelProvider::Xai).await;
    assert!(matches!(
        credential,
        StoredModelCredential::XaiOauth {
            id_token: Some(id_token),
            access_token,
            refresh_token,
            expires_at_unix,
        } if id_token == XAI_ID_TOKEN
            && access_token == XAI_ACCESS_TOKEN
            && refresh_token == XAI_REFRESH_TOKEN
            && expires_at_unix == XAI_TOKEN_EXPIRY
    ));
}

#[skyzen::test]
async fn the_grant_is_sealed_before_the_database_sees_it(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::approved()).await;
    let started = begin(&client, &token, "xai").await;
    client
        .get(&poll_path(&started))
        .bearer(&token)
        .send()
        .await
        .assert_status(201);

    let user_id = user.id;
    let sealed: String = sql!(
        db,
        "SELECT credential_enc FROM model_accounts WHERE user_id = {user_id}"
    )
    .fetch_scalar()
    .await
    .expect("read the sealed credential");
    assert!(!sealed.contains(XAI_REFRESH_TOKEN));
    assert!(!sealed.contains(XAI_ACCESS_TOKEN));
}

#[skyzen::test]
async fn an_approved_attempt_is_good_once(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::pending()).await;
    let started = begin(&client, &token, "openai").await;

    client
        .get(&poll_path(&started))
        .bearer(&token)
        .send()
        .await
        .assert_status(201);

    let again = client.get(&poll_path(&started)).bearer(&token).send().await;
    again.assert_status(400);
    assert_eq!(
        again.json::<Problem>().kind,
        "https://flyco.dev/problems/model-oauth-attempt-expired"
    );
}

#[skyzen::test]
async fn one_users_attempt_is_not_another_users_to_finish(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::pending()).await;
    let started = begin(&client, &token, "openai").await;

    let other = seed_other_user(&db).await;
    let other_token = session::issue(&kv, other.id)
        .await
        .expect("issue a session for the other user");

    let stolen = client
        .get(&poll_path(&started))
        .bearer(&other_token)
        .send()
        .await;
    stolen.assert_status(400);

    client
        .get(&poll_path(&started))
        .bearer(&token)
        .send()
        .await
        .assert_status(201);
}

#[skyzen::test]
async fn a_switched_off_chatgpt_device_flow_says_where_the_switch_is(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, _user, token) = signed_in_with(
        &ctx,
        &kv,
        &db,
        TestCodex::device_auth_disabled(),
        TestXai::pending(),
    )
    .await;

    let response = client
        .post("/v1/model-accounts/openai/oauth/start")
        .bearer(&token)
        .send()
        .await;
    response.assert_status(409);
    let problem: Problem = response.json();
    assert_eq!(
        problem.kind,
        "https://flyco.dev/problems/model-oauth-device-auth-disabled"
    );
    assert!(
        problem
            .detail
            .contains("https://chatgpt.com/#settings/Security")
    );
}

#[skyzen::test]
async fn relinking_a_provider_replaces_its_grant_and_keeps_one_account(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let (client, user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::approved()).await;
    let old = StoredModelCredential::XaiOauth {
        id_token: Some(XAI_ID_TOKEN.to_owned()),
        access_token: "old-access".to_owned(),
        refresh_token: "old-refresh".to_owned(),
        expires_at_unix: XAI_TOKEN_EXPIRY,
    };
    seed_credential(&db, user.id, ModelProvider::Xai, &old).await;

    let started = begin(&client, &token, "xai").await;
    client
        .get(&poll_path(&started))
        .bearer(&token)
        .send()
        .await
        .assert_status(201);

    let listed = client.get("/v1/model-accounts").bearer(&token).send().await;
    listed.assert_status(200);
    assert_eq!(listed.json::<Vec<ModelAccountView>>().len(), 1);
    let stored = stored_credential(&db, user.id, ModelProvider::Xai).await;
    assert!(matches!(
        stored,
        StoredModelCredential::XaiOauth { refresh_token, .. }
            if refresh_token == XAI_REFRESH_TOKEN
    ));
}

#[skyzen::test]
async fn accounts_list_and_unlink_without_exposing_the_grant(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::approved()).await;
    let started = begin(&client, &token, "xai").await;
    client
        .get(&poll_path(&started))
        .bearer(&token)
        .send()
        .await
        .assert_status(201);

    let listed = client.get("/v1/model-accounts").bearer(&token).send().await;
    listed.assert_status(200);
    let accounts: Vec<ModelAccountView> = listed.json();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider, ModelProvider::Xai);
    assert!(!listed.body_text().contains(XAI_REFRESH_TOKEN));

    client
        .delete(&format!("/v1/model-accounts/{}", accounts[0].id))
        .bearer(&token)
        .send()
        .await
        .assert_status(204);
    let empty = client.get("/v1/model-accounts").bearer(&token).send().await;
    let remaining: Vec<ModelAccountView> = empty.json();
    assert!(remaining.is_empty(), "{remaining:?}");
}

#[skyzen::test]
async fn one_users_account_is_not_another_users_to_unlink(ctx: TestContext, kv: Kv, db: Db) {
    let (client, _user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::pending(), TestXai::approved()).await;
    let started = begin(&client, &token, "xai").await;
    client
        .get(&poll_path(&started))
        .bearer(&token)
        .send()
        .await
        .assert_status(201);
    let accounts: Vec<ModelAccountView> = client
        .get("/v1/model-accounts")
        .bearer(&token)
        .send()
        .await
        .json();

    let other = seed_other_user(&db).await;
    let other_token = session::issue(&kv, other.id)
        .await
        .expect("issue a session for the other user");
    client
        .delete(&format!("/v1/model-accounts/{}", accounts[0].id))
        .bearer(&other_token)
        .send()
        .await
        .assert_status(404);

    let still_there: Vec<ModelAccountView> = client
        .get("/v1/model-accounts")
        .bearer(&token)
        .send()
        .await
        .json();
    assert_eq!(still_there.len(), 1);
    assert_eq!(still_there[0].id, accounts[0].id);
}

#[skyzen::test]
async fn fresh_model_grants_do_not_contact_the_vendor(_ctx: TestContext, db: Db) {
    migrate(&db).await;
    let user = seed_user(&db).await;
    let expiry = now_unix() + crate::harness_accounts::REFRESH_WINDOW_SECONDS + 3600;
    seed_openai_account(&db, user.id, expiry).await;
    seed_xai_account(&db, user.id, expiry).await;
    let mut vendors = test_vendors();
    vendors.codex = CodexClient::Fake(TestCodex::refused());
    vendors.xai = XaiClient::Fake(TestXai::refused());
    for provider in [ModelProvider::OpenAi, ModelProvider::Xai] {
        let original = stored_credential(&db, user.id, provider).await;
        let current = model_accounts::credential(&db, &test_config(), &vendors, user.id, provider)
            .await
            .expect("no renewal needed");
        assert_eq!(current, Some(original));
    }
}

#[skyzen::test]
async fn a_grok_grant_near_its_end_is_renewed_before_inference_gets_it(_ctx: TestContext, db: Db) {
    migrate(&db).await;
    let user = seed_user(&db).await;
    seed_xai_account(&db, user.id, now_unix() + 60).await;

    let credential = model_accounts::credential(
        &db,
        &test_config(),
        &crate::testing::test_vendors(),
        user.id,
        ModelProvider::Xai,
    )
    .await
    .expect("unseal the credential")
    .expect("the account is linked");

    assert!(matches!(
        credential,
        StoredModelCredential::XaiOauth {
            access_token,
            refresh_token,
            ..
        } if access_token == XAI_RENEWED_ACCESS_TOKEN
            && refresh_token == XAI_RENEWED_REFRESH_TOKEN
    ));

    let stored = stored_credential(&db, user.id, ModelProvider::Xai).await;
    assert!(matches!(
        stored,
        StoredModelCredential::XaiOauth {
            expires_at_unix, ..
        } if expires_at_unix == XAI_RENEWED_TOKEN_EXPIRY
    ));
}

#[skyzen::test]
async fn a_chatgpt_grant_near_its_end_is_renewed_before_inference_gets_it(
    _ctx: TestContext,
    db: Db,
) {
    migrate(&db).await;
    let user = seed_user(&db).await;
    seed_openai_account(&db, user.id, now_unix() + 60).await;

    let credential = model_accounts::credential(
        &db,
        &test_config(),
        &crate::testing::test_vendors(),
        user.id,
        ModelProvider::OpenAi,
    )
    .await
    .expect("unseal the credential")
    .expect("the account is linked");

    assert!(matches!(
        credential,
        StoredModelCredential::OpenAiOauth {
            access_token,
            refresh_token,
            ..
        } if access_token == CODEX_RENEWED_ACCESS_TOKEN
            && refresh_token == CODEX_RENEWED_REFRESH_TOKEN
    ));
}

#[skyzen::test]
async fn a_refused_chatgpt_renewal_is_a_model_account_refusal(_ctx: TestContext, db: Db) {
    migrate(&db).await;
    let user = seed_user(&db).await;
    seed_openai_account(&db, user.id, now_unix() + 60).await;
    let mut vendors = test_vendors();
    vendors.codex = CodexClient::Fake(TestCodex::refused());

    let error = model_accounts::credential(
        &db,
        &test_config(),
        &vendors,
        user.id,
        ModelProvider::OpenAi,
    )
    .await
    .expect_err("a refused renewal cannot produce a credential");

    assert!(matches!(
        error,
        ApiError::ModelOauthRejected { ref reason } if reason.contains("invalid_grant")
    ));
}

#[skyzen::test]
async fn a_refused_grok_renewal_is_a_model_account_refusal(_ctx: TestContext, db: Db) {
    migrate(&db).await;
    let user = seed_user(&db).await;
    seed_xai_account(&db, user.id, now_unix() + 60).await;
    let mut vendors = test_vendors();
    vendors.xai = XaiClient::Fake(TestXai::refused());

    let error =
        model_accounts::credential(&db, &test_config(), &vendors, user.id, ModelProvider::Xai)
            .await
            .expect_err("a refused renewal cannot produce a credential");

    assert!(matches!(
        error,
        ApiError::ModelOauthRejected { ref reason } if reason.contains("invalid_grant")
    ));
}

/// An expiry that puts a seeded grant safely outside the renewal window,
/// so a read never contacts the vendor.
fn fresh_expiry() -> u64 {
    now_unix() + crate::harness_accounts::REFRESH_WINDOW_SECONDS + 3600
}

/// A session bound to the user's linked account for `provider`, plus the
/// `fd_` token that speaks for it — the two facts the endpoint scopes by.
async fn bound_daemon(
    db: &Db,
    user: &flyco_core::CurrentUser,
    provider: ModelProvider,
) -> (flyco_core::SessionId, String) {
    let session = crate::testing::seed_session(db, user).await;
    let daemon = crate::daemon_tokens::issue(db, user.id, session)
        .await
        .expect("pair a daemon")
        .token;
    let user_id = user.id;
    let model = match provider {
        ModelProvider::OpenAi => "gpt-5.2",
        ModelProvider::Xai => "grok-4",
    };
    sql!(
        db,
        "UPDATE sessions SET \
         model_account_id = (SELECT id FROM model_accounts \
             WHERE user_id = {user_id} AND provider = {provider}), \
         model = {model} WHERE id = {session}"
    )
    .execute()
    .await
    .expect("bind the model account");
    (session, daemon)
}

/// The daemon endpoint, as the model-access tests all call it.
async fn ask_model_access(
    client: &TestClient<Router>,
    session: flyco_core::SessionId,
    daemon: &str,
    rejected_version: Option<String>,
) -> skyzen_test::TestResponse {
    client
        .post(&format!("/v1/sessions/{session}/model-access"))
        .bearer(daemon)
        .json(&ModelAccessRequest { rejected_version })
        .send()
        .await
}

#[skyzen::test]
async fn a_sessions_daemon_gets_the_credential_and_nothing_else(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, _token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::approved()).await;
    let expiry = fresh_expiry();
    seed_openai_account(&db, user.id, expiry).await;
    seed_xai_account(&db, user.id, expiry).await;

    for (provider, model, access_token, account_id) in [
        (
            ModelProvider::OpenAi,
            "gpt-5.2",
            CODEX_ACCESS_TOKEN,
            Some(CODEX_ACCOUNT_ID),
        ),
        (ModelProvider::Xai, "grok-4", XAI_ACCESS_TOKEN, None),
    ] {
        let (session, daemon) = bound_daemon(&db, &user, provider).await;
        let response = ask_model_access(&client, session, &daemon, None).await;
        response.assert_status(200);
        response.assert_header("cache-control", "no-store");
        // The sealed halves and the storage detail never leave the row.
        let body = response.body_text();
        assert!(!body.contains("id_token"), "{body}");
        assert!(!body.contains("refresh_token"), "{body}");
        assert!(!body.contains("credential_enc"), "{body}");

        let access: ModelAccess = response.json();
        assert_eq!(access.provider, provider);
        assert_eq!(access.model, model);
        assert_eq!(access.access_token, access_token);
        assert_eq!(access.account_id.as_deref(), account_id);
        assert_eq!(access.expires_at_unix, expiry);
        assert_eq!(access.version, crate::crypto::token_hash(access_token));

        // A debug-formatted access is a log line: it carries no token at all.
        let debug = format!("{access:?}");
        assert!(!debug.contains(access_token), "{debug}");
        assert!(!debug.contains("access_token"), "{debug}");
    }
}

#[skyzen::test]
async fn model_access_answers_only_the_sessions_own_daemon(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::approved()).await;
    seed_xai_account(&db, user.id, fresh_expiry()).await;
    let (session, _daemon) = bound_daemon(&db, &user, ModelProvider::Xai).await;

    // A user session token is not an `fd_` credential.
    ask_model_access(&client, session, &token, None)
        .await
        .assert_status(401);

    // A daemon token minted for another session does not match this one.
    let other = crate::testing::seed_session(&db, &user).await;
    let foreign = crate::daemon_tokens::issue(&db, user.id, other)
        .await
        .expect("pair a daemon")
        .token;
    ask_model_access(&client, session, &foreign, None)
        .await
        .assert_status(401);
}

#[skyzen::test]
async fn model_access_answers_only_a_bound_live_session(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, _token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::approved()).await;
    seed_xai_account(&db, user.id, fresh_expiry()).await;

    // A session that never selected a model account.
    let unbound = crate::testing::seed_session(&db, &user).await;
    let daemon = crate::daemon_tokens::issue(&db, user.id, unbound)
        .await
        .expect("pair a daemon")
        .token;
    ask_model_access(&client, unbound, &daemon, None)
        .await
        .assert_status(404);

    // A session bound to an account of another user's: nothing writes this
    // binding, and the join is what refuses it.
    let other = seed_other_user(&db).await;
    seed_xai_account(&db, other.id, fresh_expiry()).await;
    let crossed = crate::testing::seed_session(&db, &user).await;
    let provider = ModelProvider::Xai;
    sql!(
        db,
        "UPDATE sessions SET \
         model_account_id = (SELECT id FROM model_accounts \
             WHERE user_id = {other.id} AND provider = {provider}), \
         model = 'grok-4' WHERE id = {crossed}"
    )
    .execute()
    .await
    .expect("bind somebody else's account");
    let daemon = crate::daemon_tokens::issue(&db, user.id, crossed)
        .await
        .expect("pair a daemon")
        .token;
    ask_model_access(&client, crossed, &daemon, None)
        .await
        .assert_status(404);

    // An archived session keeps its selection on the row, but the endpoint
    // answers only live ones.
    let (session, daemon) = bound_daemon(&db, &user, ModelProvider::Xai).await;
    let archived = SessionState::Archived;
    sql!(
        db,
        "UPDATE sessions SET state = {archived} WHERE id = {session}"
    )
    .execute()
    .await
    .expect("archive the session");
    ask_model_access(&client, session, &daemon, None)
        .await
        .assert_status(404);
}

#[skyzen::test]
async fn unlinking_an_account_a_session_runs_on_is_refused(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::approved()).await;
    seed_xai_account(&db, user.id, fresh_expiry()).await;
    let (session, _daemon) = bound_daemon(&db, &user, ModelProvider::Xai).await;
    let accounts: Vec<ModelAccountView> = client
        .get("/v1/model-accounts")
        .bearer(&token)
        .send()
        .await
        .json();

    let refused = client
        .delete(&format!("/v1/model-accounts/{}", accounts[0].id))
        .bearer(&token)
        .send()
        .await;
    refused.assert_status(409);
    let problem = refused.json::<Problem>();
    assert_eq!(
        problem.kind,
        "https://flyco.dev/problems/model-account-in-use"
    );
    assert_eq!(problem.extensions.active_sessions, Some(1));

    // The selection survives archiving, so the unlink only succeeds once
    // nothing live can still run on the grant.
    let archived = SessionState::Archived;
    sql!(
        db,
        "UPDATE sessions SET state = {archived} WHERE id = {session}"
    )
    .execute()
    .await
    .expect("archive the session");
    client
        .delete(&format!("/v1/model-accounts/{}", accounts[0].id))
        .bearer(&token)
        .send()
        .await
        .assert_status(204);
}

#[skyzen::test]
async fn a_rejected_version_rotates_the_grant_once(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, _token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::approved()).await;
    seed_openai_account(&db, user.id, fresh_expiry()).await;
    let (session, daemon) = bound_daemon(&db, &user, ModelProvider::OpenAi).await;

    // The vendor's 401 names the credential it refused; the daemon reports
    // that version and gets the rotation.
    let rejected = crate::crypto::token_hash(CODEX_ACCESS_TOKEN);
    let rotated: ModelAccess = ask_model_access(&client, session, &daemon, Some(rejected.clone()))
        .await
        .json();
    assert_eq!(rotated.access_token, CODEX_RENEWED_ACCESS_TOKEN);
    assert_eq!(
        rotated.expires_at_unix,
        crate::testing::CODEX_RENEWED_TOKEN_EXPIRY
    );

    // The same rejection arriving late names a credential already rotated
    // by somebody else — the stored winner answers it, so the refresh
    // token is redeemed once. A second redemption would have made the
    // fixture vendor refuse, because the stored refresh token is the
    // renewed one.
    let again: ModelAccess = ask_model_access(&client, session, &daemon, Some(rejected))
        .await
        .json();
    assert_eq!(again.access_token, CODEX_RENEWED_ACCESS_TOKEN);
    assert_eq!(again.version, rotated.version);
}

#[skyzen::test]
async fn a_held_refresh_lease_is_busy_until_it_lapses(ctx: TestContext, kv: Kv, db: Db) {
    let (client, user, _token) =
        signed_in_with(&ctx, &kv, &db, TestCodex::approved(), TestXai::approved()).await;
    seed_openai_account(&db, user.id, now_unix() + 60).await;
    let (session, daemon) = bound_daemon(&db, &user, ModelProvider::OpenAi).await;

    // Somebody else's renewal is in flight: the daemon waits out the lease
    // and asks again, never racing the single-use refresh token.
    let user_id = user.id;
    let held_until = now_unix() + 120;
    sql!(
        db,
        "UPDATE model_accounts SET refresh_until_unix = {held_until} \
         WHERE user_id = {user_id}"
    )
    .execute()
    .await
    .expect("hold the lease");
    let busy = ask_model_access(&client, session, &daemon, None).await;
    busy.assert_status(503);
    busy.assert_header("retry-after", "2");
    assert_eq!(
        busy.json::<Problem>().kind,
        "https://flyco.dev/problems/model-refresh-busy"
    );

    // A claim whose holder never came back lapses on its own; the next
    // caller takes over and rotates.
    let lapsed = now_unix() - 120;
    sql!(
        db,
        "UPDATE model_accounts SET refresh_until_unix = {lapsed} \
         WHERE user_id = {user_id}"
    )
    .execute()
    .await
    .expect("let the lease lapse");
    let access: ModelAccess = ask_model_access(&client, session, &daemon, None)
        .await
        .json();
    assert_eq!(access.access_token, CODEX_RENEWED_ACCESS_TOKEN);
}
