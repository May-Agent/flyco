//! The `/v1/sessions/{id}/browser` routes' own gates: owner auth, the
//! May harness, and a live session are all answered before a room is
//! ever asked — and a May session whose daemon is not attached hears
//! `503` from the room itself rather than waiting on one.
//!
//! The relay's lifecycle — revisions, transitions, pictures, watchers —
//! is covered in `room.rs`.

use flyco_core::{Problem, SessionId};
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

/// A session flipped to a live May session — see `tests::may`.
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

/// The body every action POST carries — an unknown watcher under a
/// made-up revision: it reaches the room only once every outer gate has
/// passed.
fn request() -> serde_json::Value {
    // Valid ids, never minted by any stream: a well-formed body that
    // reaches the room only once every outer gate has passed.
    serde_json::json!({
        "watcher": flyco_core::WorkdirRequestId::generate().to_string(),
        "revision": flyco_core::WorkdirRequestId::generate().to_string(),
        "action": {"kind": "start"},
    })
}

#[skyzen::test]
async fn a_browser_stream_is_not_another_users_to_open(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let owner = seed_user(&db).await;
    let session = testing::seed_session(&db, &owner).await;
    live_may_session(&db, session).await;
    let stranger = seed_other_user(&db).await;
    let token = session::issue(&kv, stranger.id)
        .await
        .expect("issue a session");

    let response = client
        .get(&format!("/v1/sessions/{session}/browser/stream"))
        .bearer(&token)
        .send()
        .await;
    response.assert_status(404);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-not-found")
    );
}

#[skyzen::test]
async fn a_browser_stream_is_for_a_may_session_only(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let session = testing::seed_session(&db, &user).await;

    let response = client
        .get(&format!("/v1/sessions/{session}/browser/stream"))
        .bearer(&token)
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("not-a-may-session")
    );
}

#[skyzen::test]
async fn a_browser_action_is_not_another_users_to_send(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let owner = seed_user(&db).await;
    let session = testing::seed_session(&db, &owner).await;
    live_may_session(&db, session).await;
    let stranger = seed_other_user(&db).await;
    let token = session::issue(&kv, stranger.id)
        .await
        .expect("issue a session");

    let response = client
        .post(&format!("/v1/sessions/{session}/browser/action"))
        .bearer(&token)
        .json(&request())
        .send()
        .await;
    response.assert_status(404);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-not-found")
    );
}

#[skyzen::test]
async fn a_browser_action_needs_a_live_may_session(ctx: TestContext, kv: Kv, db: Db) {
    let client = ctx.client(testing::migrated_router(&db).await);
    let user = seed_user(&db).await;
    let token = session::issue(&kv, user.id).await.expect("issue a session");
    let session = testing::seed_session(&db, &user).await;

    // Not May: the harness column answers first.
    let response = client
        .post(&format!("/v1/sessions/{session}/browser/action"))
        .bearer(&token)
        .json(&request())
        .send()
        .await;
    response.assert_status(400);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("not-a-may-session")
    );

    // May but not active: the state column answers next.
    sql!(
        db,
        "UPDATE sessions SET harness = 'may' WHERE id = {session}"
    )
    .execute()
    .await
    .expect("the session runs on May");
    let response = client
        .post(&format!("/v1/sessions/{session}/browser/action"))
        .bearer(&token)
        .json(&request())
        .send()
        .await;
    response.assert_status(409);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-not-active")
    );

    // Live May session, no daemon attached: the room answers 503 — the
    // proof the route reached it is the refusal being its own.
    live_may_session(&db, session).await;
    let response = client
        .post(&format!("/v1/sessions/{session}/browser/action"))
        .bearer(&token)
        .json(&request())
        .send()
        .await;
    response.assert_status(503);
    assert_eq!(
        response.json::<Problem>().kind,
        problem_kind("session-daemon-offline")
    );
}
