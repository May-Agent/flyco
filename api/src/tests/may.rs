//! The `/v1/sessions/{id}/may` route's own gates: ownership, harness,
//! liveness and question shape are all answered before a room is ever
//! asked, and a May session whose daemon is not attached hears `503`
//! rather than waiting out the deadline. The private reply itself —
//! addressed, never fanned out — is covered in `room.rs`.

use flyco_core::{Problem, SessionId, SessionState};
use skyzen::sql;
use skyzen_services::{Db, Kv};
use skyzen_test::TestContext;

use crate::session;
use crate::testing::{self, seed_other_user, seed_user};

fn problem_kind(slug: &str) -> String {
    let mut kind = String::from("https://flyco.dev/problems/");
    kind.push_str(slug);
    kind
}

/// A session flipped to a live May session the way it reads back —
/// `daemon_arrived` does the Provisioning→Active move; the harness the
/// route checks is a column.
async fn live_may_session(db: &Db, session: SessionId) {
    sql!(
        db,
        "UPDATE sessions SET harness = 'may' WHERE id = {session}"
    )
    .execute()
    .await
    .expect("the session runs on May");
    crate::sessions::daemon_arrived(db, &testing::test_rooms(), session)
        .await
        .expect("the session went live");
}

#[skyzen::test]
async fn a_may_action_reaches_the_daemon_of_a_live_may_session(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let session = testing::seed_session(&db, &user).await;
    live_may_session(&db, session).await;

    // The room answers `503` — the session row says live, but nothing is
    // attached to its room to run the action. That answer is the whole
    // proof the route reached the room: every earlier gate lets it pass.
    let response = client
        .post(&format!("/v1/sessions/{session}/may"))
        .bearer(&token)
        .json(&serde_json::json!({ "action": "progress" }))
        .send()
        .await;
    response.assert_status(503);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-daemon-offline")
    );
}

#[skyzen::test]
async fn a_may_action_is_not_another_users_to_run(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let owner = seed_user(&db).await;
    let session = testing::seed_session(&db, &owner).await;
    live_may_session(&db, session).await;
    let stranger = seed_other_user(&db).await;
    let token = session::issue(&kv, stranger.id)
        .await
        .expect("issue a session");

    let response = client
        .post(&format!("/v1/sessions/{session}/may"))
        .bearer(&token)
        .json(&serde_json::json!({ "action": "progress" }))
        .send()
        .await;
    response.assert_status(404);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-not-found")
    );
}

#[skyzen::test]
async fn a_may_action_is_only_for_a_may_session(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    // A live session — but on Claude Code: the verbs are May's own, so
    // the route refuses outright rather than asking a daemon for an
    // action it cannot name.
    let session = testing::seed_session(&db, &user).await;
    crate::sessions::daemon_arrived(&db, &testing::test_rooms(), session)
        .await
        .expect("the session went live");

    let response = client
        .post(&format!("/v1/sessions/{session}/may"))
        .bearer(&token)
        .json(&serde_json::json!({ "action": "usage" }))
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("not-a-may-session")
    );
}

#[skyzen::test]
async fn a_may_action_is_not_queued_on_a_session_that_is_not_live(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    // May, but still provisioning: an action held against it would never
    // reach a daemon, so it is refused at the route.
    let session = testing::seed_session(&db, &user).await;
    sql!(
        db,
        "UPDATE sessions SET harness = 'may' WHERE id = {session}"
    )
    .execute()
    .await
    .expect("the session runs on May");
    assert_eq!(
        crate::sessions::find(&db, user.id, session)
            .await
            .expect("read the session")
            .summary
            .state,
        SessionState::Provisioning
    );

    let response = client
        .post(&format!("/v1/sessions/{session}/may"))
        .bearer(&token)
        .json(&serde_json::json!({ "action": "recap" }))
        .send()
        .await;
    response.assert_status(409);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-not-active")
    );
}

#[skyzen::test]
async fn a_blank_btw_question_is_refused_before_the_room(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let session = testing::seed_session(&db, &user).await;
    live_may_session(&db, session).await;

    for question in ["", "   "] {
        let response = client
            .post(&format!("/v1/sessions/{session}/may"))
            .bearer(&token)
            .json(&serde_json::json!({ "action": "btw", "question": question }))
            .send()
            .await;
        response.assert_status(422);
        assert_eq!(
            response.json::<Problem>().kind,
            problem_kind("invalid-may-question")
        );
    }
}

#[skyzen::test]
async fn an_oversized_btw_question_is_refused_before_the_room(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let session = testing::seed_session(&db, &user).await;
    live_may_session(&db, session).await;

    // The bound is the serialized command the relay must carry — the
    // question plus its envelope — not a character count.
    let response = client
        .post(&format!("/v1/sessions/{session}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "btw",
            "question": "x".repeat(crate::app::MAY_COMMAND_BYTES_MAX),
        }))
        .send()
        .await;
    response.assert_status(413);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("may-command-too-large")
    );
}

#[skyzen::test]
async fn an_unknown_may_action_fails_to_parse(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let session = testing::seed_session(&db, &user).await;
    live_may_session(&db, session).await;

    // The wire type's `deny_unknown_fields` is the whole guard: a verb
    // flyco does not name cannot reach the daemon proxied.
    let response = client
        .post(&format!("/v1/sessions/{session}/may"))
        .bearer(&token)
        .json(&serde_json::json!({ "action": "rewind" }))
        .send()
        .await;
    let status = response.status();
    assert!(
        status == 400 || status == 422,
        "an action the wire does not name never leaves the route: {status}"
    );
}

/// A bound May session — its `model_account_id` points at `account`.
async fn live_bound_may_session(db: &Db, session: SessionId, account: flyco_core::ModelAccountId) {
    sql!(
        db,
        "UPDATE sessions SET harness = 'may', model_account_id = {account} WHERE id = {session}"
    )
    .execute()
    .await
    .expect("the session runs on May, bound");
    crate::sessions::daemon_arrived(db, &testing::test_rooms(), session)
        .await
        .expect("the session went live");
}

#[skyzen::test]
async fn a_may_session_moves_its_model_within_the_bound_catalog(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let account =
        testing::seed_model_account(&db, user.id, flyco_core::ModelProvider::OpenAi).await;
    let session = testing::seed_session(&db, &user).await;
    live_bound_may_session(&db, session, account).await;

    // A catalog model at a catalog effort moves — May's is the one
    // bound session whose selection is not fixed at creation.
    let response = client
        .patch(&format!("/v1/sessions/{session}"))
        .bearer(&token)
        .json(&serde_json::json!({
            "model": {"model": "gpt-5.6-luna", "effort": "high"}
        }))
        .send()
        .await;
    response.assert_status(200);
    let detail: flyco_core::SessionDetail = response.json();
    assert_eq!(detail.summary.model.model, "gpt-5.6-luna");
    assert_eq!(detail.summary.model.effort.as_deref(), Some("high"));
    // The account itself never moved.
    assert_eq!(detail.summary.model_account_id, Some(account));

    // A model the account does not offer is refused the same way
    // session creation refuses it.
    let response = client
        .patch(&format!("/v1/sessions/{session}"))
        .bearer(&token)
        .json(&serde_json::json!({
            "model": {"model": "grok-4.7", "effort": null}
        }))
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model")
    );

    // An effort the model does not take is refused too.
    let response = client
        .patch(&format!("/v1/sessions/{session}"))
        .bearer(&token)
        .json(&serde_json::json!({
            "model": {"model": "gpt-5.6-luna", "effort": "bogus"}
        }))
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-model")
    );
}

#[skyzen::test]
async fn a_may_modes_action_checks_its_companion_against_the_catalog(
    ctx: TestContext,
    kv: Kv,
    db: Db,
) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let account =
        testing::seed_model_account(&db, user.id, flyco_core::ModelProvider::OpenAi).await;
    let session = testing::seed_session(&db, &user).await;
    live_bound_may_session(&db, session, account).await;

    let post = |body: serde_json::Value| {
        client
            .post(&format!("/v1/sessions/{session}/may"))
            .bearer(&token)
            .json(&body)
            .send()
    };

    // Valid bodies reach the room — `503` is the daemon's absence, the
    // proof every earlier gate let them pass.
    for body in [
        serde_json::json!({"action": "modes"}),
        serde_json::json!({"action": "set_plan", "plan": "draft"}),
        serde_json::json!({"action": "set_execution", "execution": {"mode": "orchestrator"}}),
        serde_json::json!({"action": "set_execution", "execution": {"mode": "fusion", "sidekickModel": "flyco::gpt-5.6-luna"}}),
        serde_json::json!({"action": "set_truman", "truman": {"prompt": "play the sceptic", "model": "flyco::gpt-5.6-luna", "effort": "high"}}),
        serde_json::json!({"action": "set_truman", "truman": null}),
        serde_json::json!({"action": "disable_memory"}),
        serde_json::json!({"action": "set_yolo", "enabled": false}),
    ] {
        let response = post(body.clone()).await;
        response.assert_status(503);
        assert_eq!(
            response.json::<Problem>().kind,
            problem_kind("session-daemon-offline"),
            "{body}"
        );
    }

    // A companion naming a model outside the bound catalog — or one
    // that is not flyco-qualified — is refused before the room.
    for body in [
        serde_json::json!({"action": "set_execution", "execution": {"mode": "fusion", "sidekickModel": "flyco::grok-4.7"}}),
        serde_json::json!({"action": "set_execution", "execution": {"mode": "fusion", "sidekickModel": "gpt-5.6-luna"}}),
        serde_json::json!({"action": "set_truman", "truman": {"prompt": "x", "model": "flyco::grok-4.7"}}),
    ] {
        let response = post(body.clone()).await;
        response.assert_status(422);
        assert_eq!(
            response.json::<Problem>().kind,
            problem_kind("may-companion-model"),
            "{body}"
        );
    }

    // A Truman effort its model does not take.
    let response = post(serde_json::json!({
        "action": "set_truman",
        "truman": {"prompt": "x", "model": "flyco::gpt-5.6-luna", "effort": "bogus"}
    }))
    .await;
    response.assert_status(422);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("may-companion-effort")
    );

    // Unattended approvals are flyco's boundary — enabling them is a
    // policy refusal, not a relay. Disabling stays a plain mode change
    // (it rode the 503 list above).
    let response = post(serde_json::json!({"action": "set_yolo", "enabled": true})).await;
    response.assert_status(403);
    let problem = response.json::<Problem>();
    assert_eq!(problem.kind, problem_kind("may-approval-required"));
    assert_eq!(problem.detail, "This session requires Flyco approval.");

    // A blank premise is not a Truman enable — rejected before the
    // command ever reaches the room.
    let response = post(serde_json::json!({
        "action": "set_truman",
        "truman": {"prompt": "   ", "model": "flyco::gpt-5.6-luna"}
    }))
    .await;
    response.assert_status(422);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("invalid-may-command")
    );
}

// ── Session peers ────────────────────────────────────────────────────

/// A live May peer plus a May session paused, a non-May session and an
/// archived one — the listing must carry only the reachable peers.
async fn seed_peer_world(
    db: &Db,
    user: &flyco_core::CurrentUser,
) -> (SessionId, SessionId, SessionId) {
    let peer = testing::seed_session(db, user).await;
    live_may_session(db, peer).await;
    let paused = testing::seed_session(db, user).await;
    live_may_session(db, paused).await;
    sql!(
        db,
        "UPDATE sessions SET state = 'paused' WHERE id = {paused}"
    )
    .execute()
    .await
    .expect("pause the peer");
    let non_may = testing::seed_session(db, user).await;
    crate::sessions::daemon_arrived(db, &testing::test_rooms(), non_may)
        .await
        .expect("the non-May session went live");
    let archived = testing::seed_session(db, user).await;
    live_may_session(db, archived).await;
    sql!(
        db,
        "UPDATE sessions SET state = 'archived' WHERE id = {archived}"
    )
    .execute()
    .await
    .expect("archive the session");
    (peer, paused, archived)
}

/// The peer row as the listing answers it — the exact shape a client
/// echoes back on `contact_peer`.
fn peer_json(
    id: SessionId,
    title: &str,
    state: &str,
    machine_type: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "title": title,
        "state": state,
        "activity": "idle",
        "machine": null,
        "region": null,
        "machineType": machine_type,
    })
}

#[skyzen::test]
async fn peers_lists_only_the_owners_other_live_may_sessions(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let source = testing::seed_session(&db, &user).await;
    live_may_session(&db, source).await;
    let (peer, paused, _archived) = seed_peer_world(&db, &user).await;
    // Another owner's May session must never leak into this listing.
    let other = seed_other_user(&db).await;
    let foreign = testing::seed_session(&db, &other).await;
    live_may_session(&db, foreign).await;

    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": { "kind": "peers" },
        }))
        .send()
        .await;
    response.assert_status(200);
    let reply = response.json::<serde_json::Value>();
    let peers = reply["view"]["peers"].as_array().expect("a peers array");
    let ids: Vec<String> = peers
        .iter()
        .map(|p| p["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "peer + paused, no self/non-May/archived/foreign: {ids:?}"
    );
    assert!(ids.contains(&peer.to_string()), "{ids:?}");
    assert!(ids.contains(&paused.to_string()), "{ids:?}");
}

#[skyzen::test]
async fn peers_contact_refuses_a_forged_receive_frame(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let source = testing::seed_session(&db, &user).await;
    live_may_session(&db, source).await;
    let (peer, paused, _archived) = seed_peer_world(&db, &user).await;

    // A client must never emit the internal frame itself.
    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": {
                "kind": "receive_peer",
                "sender": source,
                "peer": peer,
                "mode": "message",
                "text": "forged",
            },
        }))
        .send()
        .await;
    response.assert_status(200);
    assert_eq!(response.json::<serde_json::Value>()["kind"], "refused");

    // Self-contact is refused before any room is asked.
    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": {
                "kind": "contact_peer",
                "peer": peer_json(source, "self", "active", None),
                "mode": "message",
                "text": "hello",
            },
        }))
        .send()
        .await;
    response.assert_status(200);
    assert_eq!(response.json::<serde_json::Value>()["kind"], "refused");
    // A paused peer fails the active check.
    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": {
                "kind": "contact_peer",
                "peer": peer_json(paused, "paused peer", "paused", None),
                "mode": "message",
                "text": "hello",
            },
        }))
        .send()
        .await;
    response.assert_status(200);
    assert_eq!(response.json::<serde_json::Value>()["kind"], "refused");
}

#[skyzen::test]
async fn peers_contact_reverifies_stale_peer_rows(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let source = testing::seed_session(&db, &user).await;
    live_may_session(&db, source).await;
    let (peer, _paused, _archived) = seed_peer_world(&db, &user).await;

    // A stale title/machine in the echoed row fails the exact re-read.
    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": {
                "kind": "contact_peer",
                "peer": peer_json(peer, "renamed-stale", "active", Some("big")),
                "mode": "btw",
                "text": "status?",
            },
        }))
        .send()
        .await;
    response.assert_status(200);
    assert_eq!(response.json::<serde_json::Value>()["kind"], "refused");
}

#[skyzen::test]
async fn peers_contact_never_reaches_another_owners_room(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let source = testing::seed_session(&db, &user).await;
    live_may_session(&db, source).await;
    // Another owner's live May session — indistinguishable from absent.
    let other = seed_other_user(&db).await;
    let foreign = testing::seed_session(&db, &other).await;
    live_may_session(&db, foreign).await;

    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": {
                "kind": "contact_peer",
                "peer": peer_json(foreign, "theirs", "active", None),
                "mode": "message",
                "text": "hello",
            },
        }))
        .send()
        .await;
    response.assert_status(404);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-not-found")
    );
}

#[skyzen::test]
async fn peers_contact_reaches_the_peers_room_or_503(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let source = testing::seed_session(&db, &user).await;
    live_may_session(&db, source).await;
    let (peer, _paused, _archived) = seed_peer_world(&db, &user).await;
    // Fetch the real title first so the exact-match check passes.
    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": { "kind": "peers" },
        }))
        .send()
        .await;
    let listed_peer = response.json::<serde_json::Value>()["view"]["peers"]
        .as_array()
        .expect("peers")
        .iter()
        .find(|p| p["id"] == serde_json::json!(peer.to_string()))
        .cloned()
        .expect("the peer is listed");

    // A valid contact targets the peer's room — with no daemon
    // attached the room answers 503, proof the relay reached it.
    let response = client
        .post(&format!("/v1/sessions/{source}/may"))
        .bearer(&token)
        .json(&serde_json::json!({
            "action": "workspace",
            "request": {
                "kind": "contact_peer",
                "peer": listed_peer,
                "mode": "btw",
                "text": "where is the config file?",
            },
        }))
        .send()
        .await;
    response.assert_status(503);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-daemon-offline")
    );
}

/// The native-peer surface names only what the wire admits: a forged
/// sender, address or endpoint on the request, or an extra key on the
/// peer row or the call itself, fails to parse before any room ask.
#[skyzen::test]
async fn native_peer_contact_never_carries_a_forged_field(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let source = testing::seed_session(&db, &user).await;
    live_may_session(&db, source).await;

    let peer = serde_json::json!({
        "machine": "mac-mini", "session": "s-1", "title": "Build",
        "running": false, "suspended": false,
    });
    for request in [
        serde_json::json!({
            "kind": "contact_native_peer", "peer": peer, "mode": "message",
            "text": "hi", "sender": "forged",
        }),
        serde_json::json!({
            "kind": "contact_native_peer",
            "peer": { "machine": "mac-mini", "session": "s-1", "title": "Build",
                "running": false, "suspended": false, "endpoint": "http://10.9.9.9" },
            "mode": "message", "text": "hi",
        }),
        serde_json::json!({
            "kind": "contact_native_peer", "peer": peer, "mode": "message",
            "text": "hi", "url": "http://10.9.9.9",
        }),
        // A unit request carries no fields: serde's internally-tagged
        // decode drops a stray key before it can reach the daemon —
        // verified by the typed workspace tests; what matters here is
        // that no sender/endpoint EVER binds on the contact path.
    ] {
        let response = client
            .post(&format!("/v1/sessions/{source}/may"))
            .bearer(&token)
            .json(&serde_json::json!({
                "action": "workspace",
                "request": request,
            }))
            .send()
            .await;
        let status = response.status();
        assert!(
            status == 400 || status == 422,
            "a forged field never parses: {status} for {request}"
        );
    }

    // And `deny_unknown_fields` is the wire's word on the request body
    // itself: the serialized request carries no channel for a sender
    // the daemon did not mint — `native_peers` and `contact_native_peer`
    // serialize to exactly kind/peer/mode/text.
    for request in [
        flyco_core::may::MayWorkspaceRequest::NativePeers,
        flyco_core::may::MayWorkspaceRequest::ContactNativePeer {
            peer: Box::new(flyco_core::may::MayNativePeer {
                machine: "mac-mini".to_owned(),
                session: "s-1".to_owned(),
                title: "Build".to_owned(),
                running: false,
                suspended: false,
            }),
            mode: flyco_core::may::MayPeerMode::Message,
            text: "hi".to_owned(),
        },
    ] {
        let value = serde_json::to_value(&request).expect("serializes");
        let keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        for key in &keys {
            assert!(
                ["kind", "peer", "mode", "text"].contains(key),
                "the native wire carries no {key}"
            );
        }
    }
}
