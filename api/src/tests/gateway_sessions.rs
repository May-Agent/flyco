//! The backend-selection contract: a browser session pairs a
//! gateway-capable harness with a linked `ChatGPT` or Grok model account
//! rather than a native harness credential.
//!
//! What is asserted at the API boundary: the selection is stored and
//! served back with the session, a pairing the contract does not allow is
//! refused by name, the account cannot disappear out from under a live
//! session, and a native credential is never written for a session that
//! does not use one.

use flyco_core::{
    CreateSession, GatewayHarness, HarnessKind, ModelChoice, ModelProvider, Problem,
    ProviderAccountId, SessionDetail, SessionState, UpdateSession, Usd,
};
use skyzen::sql;
use skyzen_services::{Db, Kv, Queue};
use skyzen_test::TestContext;
use skyzen_test::mock::InMemoryQueue;

use crate::daemon_tokens;
use crate::session;
use crate::testing::{
    machine_choice, migrated_router_on, seed_model_account, seed_provider_account, seed_user,
};

const REPO: &str = "lexoliu/flyco";
const PROMPT: &str = "audit the relay for dropped frames";

fn problem_kind(slug: &str) -> String {
    format!("https://flyco.dev/problems/{slug}")
}

/// A signed-in caller and the two model accounts they just linked.
struct Caller {
    user: flyco_core::CurrentUser,
    token: String,
    account: ProviderAccountId,
    openai: flyco_core::ModelAccountId,
    xai: flyco_core::ModelAccountId,
}

async fn sign_in(kv: &Kv, db: &Db) -> Caller {
    let user = seed_user(db).await;
    let token = session::issue(kv, user.id).await.expect("issue a session");
    let account = seed_provider_account(db, user.id).await;
    let openai = seed_model_account(db, user.id, ModelProvider::OpenAi).await;
    let xai = seed_model_account(db, user.id, ModelProvider::Xai).await;
    Caller {
        user,
        token,
        account,
        openai,
        xai,
    }
}

/// The `CreateSession` a gateway test sends: `harness` paired with the
/// linked account, nothing else varied.
fn gateway_open(caller: &Caller, harness: HarnessKind, account: ModelProvider) -> CreateSession {
    let model_account_id = match account {
        ModelProvider::OpenAi => caller.openai,
        ModelProvider::Xai => caller.xai,
    };
    CreateSession {
        source: None,
        prompt: PROMPT.to_owned(),
        harness,
        repos: vec![flyco_core::RepoSelection {
            repo: REPO.to_owned(),
            branch: None,
        }],
        budget_limit: Usd::from_dollars(10),
        machine: Some(machine_choice(caller.account)),
        spot: true,
        model: None,
        permission_mode: None,
        model_account_id: Some(model_account_id),
    }
}

/// Every session harness a gateway pairing exists for.
const GATEWAY_HARNESSES: [HarnessKind; 4] = [
    HarnessKind::ClaudeCode,
    HarnessKind::Codex,
    HarnessKind::Pi,
    HarnessKind::May,
];

#[skyzen::test]
async fn every_gateway_harness_opens_on_a_linked_account_and_reads_it_back(
    ctx: TestContext,
    kv: Kv,
    db: Db,
    queue: Queue,
) {
    let router = migrated_router_on(&db, queue.clone()).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    for (provider, default_model, explicit_model) in [
        (ModelProvider::OpenAi, "gpt-5.6-terra", "gpt-5.6-luna"),
        (ModelProvider::Xai, "grok-4.7", "grok-build-latest"),
    ] {
        for harness in GATEWAY_HARNESSES {
            let mut request = gateway_open(&caller, harness, provider);
            let created = client
                .post("/v1/sessions")
                .bearer(&caller.token)
                .json(&request)
                .send()
                .await;
            created.assert_status(201);
            let session: SessionDetail = created.json();
            assert_eq!(session.summary.harness, harness);
            assert_eq!(
                session.summary.model_account_id, request.model_account_id,
                "{harness:?} on {provider:?} lost its account selection"
            );
            // The account's own default resolves rather than a native list's.
            assert_eq!(session.summary.model.model, default_model);
            let first_id = session.summary.id;
            // Detail and list both carry the selection.
            let detail: SessionDetail = client
                .get(&format!("/v1/sessions/{}", session.summary.id))
                .bearer(&caller.token)
                .send()
                .await
                .json();
            assert_eq!(detail.summary.model_account_id, request.model_account_id);
            let listed: Vec<flyco_core::SessionSummary> = client
                .get("/v1/sessions")
                .bearer(&caller.token)
                .send()
                .await
                .json();
            assert_eq!(
                listed
                    .iter()
                    .find(|row| row.id == session.summary.id)
                    .expect("the session is listed")
                    .model_account_id,
                request.model_account_id
            );

            // An explicit model off the same provider catalog is taken.
            request.model = Some(ModelChoice {
                model: explicit_model.to_owned(),
                effort: None,
            });
            let created = client
                .post("/v1/sessions")
                .bearer(&caller.token)
                .json(&request)
                .send()
                .await;
            created.assert_status(201);
            let session: SessionDetail = created.json();
            assert_eq!(session.summary.model.model, explicit_model);
            assert_eq!(session.summary.model_account_id, request.model_account_id);

            // The cap is a live-session count — releasing both keeps the
            // matrix under it.
            for id in [first_id, session.summary.id] {
                client
                    .post(&format!("/v1/sessions/{id}/archive"))
                    .bearer(&caller.token)
                    .send()
                    .await
                    .assert_status(200);
            }
        }
    }
}

#[skyzen::test]
async fn a_foreign_or_missing_model_account_is_not_found(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    // Another user's account.
    let stranger = crate::testing::seed_other_user(&db).await;
    let foreign = seed_model_account(&db, stranger.id, ModelProvider::Xai).await;
    let mut request = gateway_open(&caller, HarnessKind::Pi, ModelProvider::Xai);
    request.model_account_id = Some(foreign);
    client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await
        .assert_status(404);

    // An account that never existed.
    request.model_account_id = Some(flyco_core::ModelAccountId::generate());
    client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await
        .assert_status(404);
}

#[skyzen::test]
async fn a_native_only_harness_cannot_pair_with_a_model_account(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    for harness in [HarnessKind::Devin, HarnessKind::Antigravity] {
        let response = client
            .post("/v1/sessions")
            .bearer(&caller.token)
            .json(&gateway_open(&caller, harness, ModelProvider::OpenAi))
            .send()
            .await;
        response.assert_status(400);
        let problem: Problem = response.json();
        assert_eq!(
            problem.kind,
            problem_kind("invalid-model-source"),
            "{harness:?}"
        );
    }
}

#[skyzen::test]
async fn a_gateway_only_harness_requires_a_model_account(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    for harness in [HarnessKind::Pi, HarnessKind::May] {
        let mut request = gateway_open(&caller, harness, ModelProvider::OpenAi);
        request.model_account_id = None;
        let response = client
            .post("/v1/sessions")
            .bearer(&caller.token)
            .json(&request)
            .send()
            .await;
        response.assert_status(400);
        let problem: Problem = response.json();
        assert_eq!(
            problem.kind,
            problem_kind("invalid-model-source"),
            "{harness:?}"
        );
    }
}

#[skyzen::test]
async fn a_model_the_account_does_not_offer_is_refused(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    // A model from no catalog this provider publishes.
    let mut request = gateway_open(&caller, HarnessKind::ClaudeCode, ModelProvider::Xai);
    request.model = Some(ModelChoice {
        model: "gpt-5.6-terra".to_owned(),
        effort: None,
    });
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model")
    );

    // An effort the Grok catalog does not spell.
    request.model = Some(ModelChoice {
        model: "grok-4.7".to_owned(),
        effort: Some("high".to_owned()),
    });
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model")
    );
}

#[skyzen::test]
async fn pi_and_may_spell_only_the_default_permission_mode(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let mut request = gateway_open(&caller, HarnessKind::Pi, ModelProvider::OpenAi);
    request.permission_mode = Some(flyco_core::PermissionMode::AcceptEdits);
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model-source")
    );

    // Omitted normalizes to the same stored answer as an explicit default.
    request.permission_mode = None;
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(201);
    let session: SessionDetail = response.json();
    assert_eq!(
        session.summary.permission_mode,
        flyco_core::PermissionMode::Default
    );

    request.permission_mode = Some(flyco_core::PermissionMode::Default);
    client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await
        .assert_status(201);
}

#[skyzen::test]
async fn a_gateway_selection_cannot_be_reseated_by_patch(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let created = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&gateway_open(
            &caller,
            HarnessKind::Codex,
            ModelProvider::Xai,
        ))
        .send()
        .await;
    created.assert_status(201);
    let session: SessionDetail = created.json();

    let response = client
        .patch(&format!("/v1/sessions/{}", session.summary.id))
        .bearer(&caller.token)
        .json(&UpdateSession {
            model: Some(ModelChoice {
                model: "grok-build-latest".to_owned(),
                effort: None,
            }),
            ..UpdateSession::default()
        })
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model-source")
    );

    // A native session's model still moves freely.
    let native = crate::testing::seed_session(&db, &caller.user).await;
    client
        .patch(&format!("/v1/sessions/{native}"))
        .bearer(&caller.token)
        .json(&UpdateSession {
            model: Some(ModelChoice {
                model: "default".to_owned(),
                effort: None,
            }),
            ..UpdateSession::default()
        })
        .send()
        .await
        .assert_status(200);
}

#[skyzen::test]
async fn a_pi_session_cannot_be_put_under_another_permission_mode(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let created = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&gateway_open(
            &caller,
            HarnessKind::May,
            ModelProvider::OpenAi,
        ))
        .send()
        .await;
    created.assert_status(201);
    let session: SessionDetail = created.json();

    let response = client
        .patch(&format!("/v1/sessions/{}", session.summary.id))
        .bearer(&caller.token)
        .json(&UpdateSession {
            permission_mode: Some(flyco_core::PermissionMode::Plan),
            ..UpdateSession::default()
        })
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model-source")
    );
}

#[skyzen::test]
async fn unlinking_the_model_account_a_session_runs_on_is_refused(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let created = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&gateway_open(
            &caller,
            HarnessKind::Pi,
            ModelProvider::OpenAi,
        ))
        .send()
        .await;
    created.assert_status(201);

    client
        .delete(&format!("/v1/model-accounts/{}", caller.openai))
        .bearer(&caller.token)
        .send()
        .await
        .assert_status(409);
}

#[skyzen::test]
async fn a_session_whose_account_vanished_does_not_resume(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let created = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&gateway_open(
            &caller,
            HarnessKind::Codex,
            ModelProvider::OpenAi,
        ))
        .send()
        .await;
    created.assert_status(201);
    let session: SessionDetail = created.json();

    // Archived sessions release their account — the delete goes through,
    // and a later resume names a session row pointing at nothing.
    client
        .post(&format!("/v1/sessions/{}/archive", session.summary.id))
        .bearer(&caller.token)
        .send()
        .await
        .assert_status(200);
    client
        .delete(&format!("/v1/model-accounts/{}", caller.openai))
        .bearer(&caller.token)
        .send()
        .await
        .assert_status(204);
    // A same-provider relink does not stand in for the row the session
    // recorded — the answer is the missing account either way.
    let _relinked = seed_model_account(&db, caller.user.id, ModelProvider::OpenAi).await;

    let response = client
        .post(&format!("/v1/sessions/{}/resume", session.summary.id))
        .bearer(&caller.token)
        .send()
        .await;
    response.assert_status(404);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("model-account-not-found")
    );
    // And the session was never transitioned out of archived.
    let stored: SessionDetail = client
        .get(&format!("/v1/sessions/{}", session.summary.id))
        .bearer(&caller.token)
        .send()
        .await
        .json();
    assert_eq!(stored.summary.state, SessionState::Archived);
    assert_eq!(stored.summary.model_account_id, Some(caller.openai));
}

#[skyzen::test]
async fn a_gateway_session_does_not_hold_the_native_account(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    // A Claude session bound to a model account runs no native
    // credential — unlinking the user's Claude account must not count it.
    let claude =
        crate::testing::seed_harness_account(&db, caller.user.id, HarnessKind::ClaudeCode).await;
    let created = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&gateway_open(
            &caller,
            HarnessKind::ClaudeCode,
            ModelProvider::OpenAi,
        ))
        .send()
        .await;
    created.assert_status(201);
    let session: SessionDetail = created.json();

    client
        .delete(&format!("/v1/harness-accounts/{claude}"))
        .bearer(&caller.token)
        .send()
        .await
        .assert_status(204);
    // The session still reports its gateway selection, untouched.
    let detail: SessionDetail = client
        .get(&format!("/v1/sessions/{}", session.summary.id))
        .bearer(&caller.token)
        .send()
        .await
        .json();
    assert_eq!(detail.summary.model_account_id, Some(caller.openai));
}

#[skyzen::test]
async fn a_gateway_sessions_model_report_is_acknowledged_not_recorded(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let claude =
        crate::testing::seed_harness_account(&db, caller.user.id, HarnessKind::ClaudeCode).await;
    let created = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&gateway_open(
            &caller,
            HarnessKind::ClaudeCode,
            ModelProvider::OpenAi,
        ))
        .send()
        .await;
    created.assert_status(201);
    let session: SessionDetail = created.json();
    let daemon = daemon_tokens::issue(&db, caller.user.id, session.summary.id)
        .await
        .expect("pair a daemon")
        .token;

    // A report a gateway session's daemon files does not rewrite the
    // native account's catalog.
    client
        .put(&format!("/v1/sessions/{}/models", session.summary.id))
        .bearer(&daemon)
        .json(&flyco_core::ReportModels {
            models: vec![flyco_core::ModelOption {
                id: "vendor-only".to_owned(),
                label: "Vendor Only".to_owned(),
                description: "not real".to_owned(),
                is_default: true,
                efforts: Vec::new(),
                default_effort: None,
            }],
        })
        .send()
        .await
        .assert_status(204);
    let stored: Option<String> = sql!(
        db,
        "SELECT models_json FROM harness_accounts WHERE id = {claude}"
    )
    .fetch_scalar_optional()
    .await
    .expect("read the account")
    .flatten();
    assert_eq!(stored, None, "the report wrote onto the native account");
}

#[skyzen::test]
async fn a_local_handoff_keeps_its_model_account(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let mut request = gateway_open(&caller, HarnessKind::Codex, ModelProvider::OpenAi);
    request.source = Some(flyco_core::SessionSource::LocalHandoff(
        flyco_core::LocalHandoff {
            harness: HarnessKind::Codex,
            session_id: "rollout-abc".to_owned(),
            base_commit: "deadbeef".to_owned(),
            local_workdir: "/home/u/flyco".to_owned(),
        },
    ));
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(201);
    let session: SessionDetail = response.json();
    assert_eq!(session.summary.model_account_id, Some(caller.openai));
}

#[skyzen::test]
async fn a_local_handoff_cannot_target_pi(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let mut request = gateway_open(&caller, HarnessKind::Pi, ModelProvider::OpenAi);
    request.source = Some(flyco_core::SessionSource::LocalHandoff(
        flyco_core::LocalHandoff {
            harness: HarnessKind::Pi,
            session_id: "rollout-abc".to_owned(),
            base_commit: "deadbeef".to_owned(),
            local_workdir: "/home/u/flyco".to_owned(),
        },
    ));
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model-source"),
        "Pi accepted a transcript handoff"
    );
}

/// A May local resume: context only — a sane source name, no prompt,
/// no local patch — lands pending with its provenance on the handoff
/// row and NO id seeded onto the session.
#[skyzen::test]
async fn a_may_handoff_resumes_without_a_prompt_or_a_recorded_id(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let mut request = gateway_open(&caller, HarnessKind::May, ModelProvider::OpenAi);
    request.prompt = String::new();
    request.source = Some(flyco_core::SessionSource::LocalHandoff(
        flyco_core::LocalHandoff {
            harness: HarnessKind::May,
            session_id: "may-session-7".to_owned(),
            base_commit: String::new(),
            local_workdir: String::new(),
        },
    ));
    let response = client
        .post("/v1/sessions")
        .bearer(&caller.token)
        .json(&request)
        .send()
        .await;
    response.assert_status(201);
    let session: SessionDetail = response.json();
    assert_eq!(session.summary.title, "Resumed May session");
    assert_eq!(session.summary.model_account_id, Some(caller.openai));

    // The provenance lives on the handoff row — the session's own
    // `harness_session_id` stays empty: a local May id is never a
    // remote lookup.
    let pending = crate::handoffs::find(&db, session.summary.id)
        .await
        .expect("read the handoff")
        .expect("a pending handoff exists");
    assert_eq!(pending.harness_session_id, "may-session-7");
    assert!(pending.completed_at_unix.is_none());
    assert_eq!(
        crate::sessions::harness_session(&db, session.summary.id)
            .await
            .expect("read")
            .harness_session_id,
        None,
        "the local May id is not seeded as a resume target"
    );

    // A valid handoff shape still needs the account May bills to —
    // the source never exempts the ordinary checks.
    let poor = sign_in(&kv, &db).await;
    sql!(db, "DELETE FROM model_accounts WHERE id = {poor.openai}")
        .execute()
        .await
        .expect("unlink the account");
    let mut request = gateway_open(&poor, HarnessKind::May, ModelProvider::OpenAi);
    request.prompt = String::new();
    request.source = Some(flyco_core::SessionSource::LocalHandoff(
        flyco_core::LocalHandoff {
            harness: HarnessKind::May,
            session_id: "may-session-8".to_owned(),
            base_commit: String::new(),
            local_workdir: String::new(),
        },
    ));
    let response = client
        .post("/v1/sessions")
        .bearer(&poor.token)
        .json(&request)
        .send()
        .await;
    // The deleted id 404s — the handoff never bypasses the ordinary
    // account binding.
    response.assert_status(404);
}

/// Every way a May handoff's shape is wrong — a prompt, a local patch,
/// a source name that is a path — refused as `invalid-model-source`.
#[skyzen::test]
async fn a_may_handoff_refuses_a_prompt_a_patch_or_an_unsafe_name(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let mut cases: Vec<(Option<String>, flyco_core::LocalHandoff)> = vec![
        // An initial prompt: a May resume syncs history instead.
        (
            Some("say hi".to_owned()),
            flyco_core::LocalHandoff {
                harness: HarnessKind::May,
                session_id: "may-1".to_owned(),
                base_commit: String::new(),
                local_workdir: String::new(),
            },
        ),
        // A local workdir patch — context only.
        (
            None,
            flyco_core::LocalHandoff {
                harness: HarnessKind::May,
                session_id: "may-1".to_owned(),
                base_commit: String::new(),
                local_workdir: "/home/u/flyco".to_owned(),
            },
        ),
        (
            None,
            flyco_core::LocalHandoff {
                harness: HarnessKind::May,
                session_id: "may-1".to_owned(),
                base_commit: "deadbeef".to_owned(),
                local_workdir: String::new(),
            },
        ),
    ];
    // Source names that are not May's word id shape.
    for bad in ["", "../etc", "a/b", "a b", "a%20b", "a.b"] {
        cases.push((
            None,
            flyco_core::LocalHandoff {
                harness: HarnessKind::May,
                session_id: bad.to_owned(),
                base_commit: String::new(),
                local_workdir: String::new(),
            },
        ));
    }
    for (prompt, handoff) in cases {
        let mut request = gateway_open(&caller, HarnessKind::May, ModelProvider::OpenAi);
        if let Some(prompt) = prompt {
            request.prompt = prompt;
        } else {
            request.prompt = String::new();
        }
        request.source = Some(flyco_core::SessionSource::LocalHandoff(handoff));
        let response = client
            .post("/v1/sessions")
            .bearer(&caller.token)
            .json(&request)
            .send()
            .await;
        response.assert_status(400);
        assert_eq!(
            response.json::<Problem>().kind,
            problem_kind("invalid-model-source"),
            "the case was accepted"
        );
    }
}

#[skyzen::test]
async fn the_account_view_carries_its_catalog_and_harnesses(ctx: TestContext, kv: Kv, db: Db) {
    let router = migrated_router_on(&db, Queue::new(InMemoryQueue::new())).await;
    let caller = sign_in(&kv, &db).await;
    let client = ctx.client(router);

    let listed = client
        .get("/v1/model-accounts")
        .bearer(&caller.token)
        .send()
        .await;
    listed.assert_status(200);
    let accounts: Vec<flyco_core::ModelAccountView> = listed.json();
    assert_eq!(accounts.len(), 2);
    for account in &accounts {
        assert_eq!(account.harnesses, GatewayHarness::ALL.to_vec());
        assert_ne!(account.models, Vec::<flyco_core::ModelOption>::new());
    }
    let xai = accounts
        .iter()
        .find(|account| account.provider == ModelProvider::Xai)
        .expect("the xai account is listed");
    assert_eq!(
        xai.models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["grok-4.7", "grok-build-latest"]
    );
    assert!(xai.models[0].is_default);
}

/// An unlink that slips past create-time validation writes nothing: the
/// account guard lives inside the create's batch, so a session bound to a
/// missing account leaves neither a session row nor an orphan budget.
#[skyzen::test]
async fn a_create_against_a_missing_account_leaves_no_orphan_budget(db: Db) {
    crate::testing::migrate(&db).await;
    let user = seed_user(&db).await;
    let missing = flyco_core::ModelAccountId::generate();
    let before: u32 = sql!(db, "SELECT COUNT(*) FROM budgets")
        .fetch_scalar()
        .await
        .expect("count budgets");
    let attempt = crate::sessions::create(
        &db,
        u32::MAX,
        crate::sessions::Opening {
            user: user.id,
            title: "orphan test",
            harness: HarnessKind::ClaudeCode,
            repos: &[crate::sessions::RepoOpening {
                slug: "lexoliu/flyco".parse().expect("a valid slug"),
                branch: "main".parse().expect("a valid branch"),
            }],
            machine_origin: flyco_core::MachineOrigin::Auto,
            budget: flyco_core::BudgetConfig::new(flyco_core::Usd::from_dollars(1))
                .expect("a valid budget"),
            model: &flyco_core::ModelChoice {
                model: "gpt-5.6-terra".to_owned(),
                effort: None,
            },
            permission_mode: None,
            model_account_id: Some(missing),
        },
    )
    .await;
    assert!(matches!(
        attempt,
        Err(crate::error::ApiError::ModelAccountNotFound)
    ));
    let budgets: u32 = sql!(db, "SELECT COUNT(*) FROM budgets")
        .fetch_scalar()
        .await
        .expect("count budgets");
    assert_eq!(budgets, before, "no orphan budget row was written");
    let sessions: u32 = sql!(db, "SELECT COUNT(*) FROM sessions")
        .fetch_scalar()
        .await
        .expect("count sessions");
    assert_eq!(sessions, 0, "no session row was written");
}
