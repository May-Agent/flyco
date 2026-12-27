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
