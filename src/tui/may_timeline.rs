//! The native history a `may_rewound` marker leaves behind.
//!
//! May's own reset removes every row after the rewind's cut, but the
//! control-plane event the cut produced — a recorded `may_rewound`
//! marker carrying only the surviving prompt count — is not the
//! timeline itself. This module re-reads the retained rows over the
//! session's own action channel (the same `POST /v1/sessions/{id}/may`
//! the turns panel uses), so the main transcript can splice them under
//! whatever the live stream has said since. Nothing fetched here is
//! inserted into the event log; the relay's record stays untouched.

use flyco_core::SessionId;
use flyco_core::may::{MayAction, MayHistoryEntry, MayReply};

use crate::client::Api;
use crate::{Failure, Outcome};

/// The rows a `may_rewound` marker says survived, in oldest-first
/// order: the `prompts` user rows the cut kept and every reply under
/// them — all entries strictly before the `(prompts + 1)`-th stored
/// user row.
///
/// The read walks the newest page then each older page `before` names,
/// prepending as it goes, under ONE revision — a revision that moves
/// mid-walk means the timeline moved and the whole read refuses. The
/// cursor must be a strictly decreasing positive decimal each page;
/// anything else is the server paging without progress, and the cap
/// [`crate::follow::MAX_PAGES`] bounds the walk. A refusal, a `429`
/// (its `retry_after` rides the failure untouched) or fewer stored
/// prompts than the marker names ends the read with no partial answer.
///
/// # Errors
///
/// Returns [`Failure`] on any failed or inconsistent page.
pub(super) async fn retained(
    api: &Api,
    session: SessionId,
    prompts: u64,
) -> Outcome<Vec<MayHistoryEntry>> {
    retained_seeded(api, session, prompts, None).await
}

/// The same walk continued from a page the caller already holds — a
/// panel's own history read is the newest page, so the walk takes its
/// entries and revision and asks only for what comes before it, never
/// twice for the same page.
///
/// # Errors
///
/// Returns [`Failure`] on any failed or inconsistent page.
pub(super) async fn retained_from(
    api: &Api,
    session: SessionId,
    prompts: u64,
    first: MayReply,
) -> Outcome<Vec<MayHistoryEntry>> {
    retained_seeded(api, session, prompts, Some(first)).await
}

async fn retained_seeded(
    api: &Api,
    session: SessionId,
    prompts: u64,
    mut seed: Option<MayReply>,
) -> Outcome<Vec<MayHistoryEntry>> {
    if prompts == 0 {
        // A cut to nothing splices nothing — no request at all.
        return Ok(Vec::new());
    }
    // Newest-first accumulation: each page lands reversed; one final
    // reverse yields oldest-first — no per-page front-splice.
    let mut tail: Vec<MayHistoryEntry> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut revision: Option<String> = None;
    let mut last_cursor: Option<u128> = None;
    let mut pages = 0u32;
    loop {
        let reply = if let Some(first) = seed.take() {
            first
        } else {
            api.post::<_, MayReply>(
                &format!("/v1/sessions/{session}/may"),
                &MayAction::History {
                    before: cursor.clone(),
                },
            )
            .await?
        };
        let MayReply::History {
            entries,
            before,
            revision: page_revision,
            ..
        } = reply
        else {
            return Err(Failure::usage(
                "the history read was refused — reopen /history",
            ));
        };
        // One view signs every page.
        match &revision {
            None => revision = Some(page_revision),
            Some(known) if *known == page_revision => {}
            Some(_) => {
                return Err(Failure::usage(
                    "the history moved while it was read — reopen /history",
                ));
            }
        }
        // A page with no visible rows still moves the walk.
        tail.extend(entries.into_iter().rev());
        let Some(raw) = before else { break };
        // The cursor names a stored row: decimal digits only (a huge
        // row id still parses), strictly above zero, strictly below
        // the cursor that produced it.
        let next = raw
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| raw.parse::<u128>().ok())
            .flatten()
            .filter(|n| *n > 0);
        match next {
            Some(n) if last_cursor.is_none_or(|prev| n < prev) => {
                last_cursor = Some(n);
                cursor = Some(raw);
            }
            _ => {
                return Err(Failure::usage("the history paged without a moving cursor"));
            }
        }
        pages += 1;
        if pages >= crate::follow::MAX_PAGES {
            return Err(crate::follow::paging_stalled());
        }
    }
    tail.reverse();
    // The retained slice ends where user row N+1 begins; fewer than N
    // user rows in the whole tail means the marker and the store
    // disagree — a splice must never guess.
    let mut users = 0u64;
    let mut end = tail.len();
    for (index, entry) in tail.iter().enumerate() {
        if matches!(entry, MayHistoryEntry::User { .. }) {
            users += 1;
            if users == prompts + 1 {
                end = index;
                break;
            }
        }
    }
    if users < prompts {
        return Err(Failure::usage(
            "the marker and the stored history disagree — reopen /history",
        ));
    }
    tail.truncate(end);
    Ok(tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers the n-th request with `pages[n]` (the last repeats), a raw
    /// HTTP response; the request log keeps every full request so a test
    /// can name exactly what was asked.
    async fn serve(pages: Vec<String>) -> (url::Url, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a stub server");
        let port = listener.local_addr().expect("a bound port").port();
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut n = 0_usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = pages[n.min(pages.len() - 1)].clone();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                n += 1;
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let mut expected: Option<usize> = None;
                    loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                        // Headers done? Then read until content-length
                        // bytes of body are in.
                        let text = String::from_utf8_lossy(&request);
                        if expected.is_none() {
                            let Some((head, _)) = text.split_once("\r\n\r\n") else {
                                continue;
                            };
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            expected = Some(head.len() + 4 + len);
                        }
                        if request.len() >= expected.unwrap_or(usize::MAX) {
                            break;
                        }
                    }
                    log.lock()
                        .expect("the request log")
                        .push(String::from_utf8_lossy(&request).into_owned());
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (
            url::Url::parse(&format!("http://127.0.0.1:{port}")).expect("a URL"),
            requests,
        )
    }

    /// One canned `MayReply::History` — `before` is the oldest raw row
    /// of THIS page (May's boundary is the withheld row too).
    fn page(entries: &[serde_json::Value], before: Option<u64>, revision: &str) -> String {
        serde_json::json!({
            "kind": "history",
            "entries": entries,
            "before": before.map(|b| b.to_string()),
            "archived": false,
            "revision": revision,
        })
        .to_string()
    }

    fn user(id: u64, text: &str) -> serde_json::Value {
        serde_json::json!({"kind": "user", "id": id.to_string(), "text": text,
                           "attachments": []})
    }

    fn assistant(id: u64, text: &str) -> serde_json::Value {
        serde_json::json!({"kind": "assistant", "id": id.to_string(), "text": text})
    }

    #[tokio::test]
    async fn retained_walks_back_under_one_revision_and_slices_the_survivors() {
        // Rows 1..6, two per page, `before` = oldest row of this
        // page; the same text twice is never the same row — the slice
        // is by order.
        let (base, requests) = serve(vec![
            page(&[user(5, "same"), user(6, "same")], Some(5), "r1"),
            page(&[user(3, "same"), assistant(4, "two")], Some(3), "r1"),
            page(&[user(1, "same"), assistant(2, "one")], None, "r1"),
        ])
        .await;
        let api = Api::new(base, None);
        let session = SessionId::generate();
        let entries = retained(&api, session, 2).await.expect("the walk answers");
        // prompts=2 → everything before the third user row (id 5).
        let ids: Vec<&str> = entries.iter().map(MayHistoryEntry::id).collect();
        assert_eq!(ids, ["1", "2", "3", "4"]);
        let log = requests.lock().expect("log");
        assert_eq!(log.len(), 3, "three pages, three requests");
        assert!(log[1].contains("\"before\":\"5\""), "{}", log[1]);
        assert!(log[2].contains("\"before\":\"3\""), "{}", log[2]);
    }

    #[tokio::test]
    async fn retained_zero_prompts_never_asks() {
        let (base, requests) = serve(vec!["{}".to_owned()]).await;
        let api = Api::new(base, None);
        let entries = retained(&api, SessionId::generate(), 0)
            .await
            .expect("empty");
        assert_eq!(entries, []);
        assert!(requests.lock().expect("log").is_empty());
    }

    #[tokio::test]
    async fn retained_a_moved_revision_stops_the_walk() {
        let (base, _requests) = serve(vec![
            page(&[user(5, "a")], Some(3), "r1"),
            page(&[user(2, "b")], None, "r2"),
        ])
        .await;
        let api = Api::new(base, None);
        assert!(retained(&api, SessionId::generate(), 1).await.is_err());
    }

    #[tokio::test]
    async fn retained_a_cursor_that_does_not_move_stops_the_walk() {
        // Both pages answer `before: 9` — the second equals the last
        // cursor, which is not a move.
        let (base, _requests) = serve(vec![
            page(&[user(5, "a")], Some(9), "r1"),
            page(&[user(4, "b")], Some(9), "r1"),
        ])
        .await;
        let api = Api::new(base, None);
        assert!(retained(&api, SessionId::generate(), 1).await.is_err());
    }

    #[tokio::test]
    async fn retained_a_non_decimal_cursor_stops_the_walk() {
        let (base, _requests) = serve(vec![
            serde_json::json!({
                "kind": "history", "entries": [user(5, "a")], "before": "x4",
                "archived": false, "revision": "r1"
            })
            .to_string(),
        ])
        .await;
        let api = Api::new(base, None);
        assert!(retained(&api, SessionId::generate(), 1).await.is_err());
    }

    #[tokio::test]
    async fn retained_fewer_prompts_than_the_marker_names_refuses() {
        let (base, _requests) = serve(vec![page(&[user(1, "only")], None, "r1")]).await;
        let api = Api::new(base, None);
        assert!(retained(&api, SessionId::generate(), 2).await.is_err());
    }

    #[tokio::test]
    async fn retained_an_all_hidden_page_still_advances_the_walk() {
        let (base, _requests) = serve(vec![
            page(&[user(5, "newest"), user(6, "two")], Some(5), "r1"),
            // A page whose rows were all withheld — empty entries, a
            // cursor that still moves.
            page(&[], Some(3), "r1"),
            page(&[user(1, "first"), assistant(2, "one")], None, "r1"),
        ])
        .await;
        let api = Api::new(base, None);
        let entries = retained(&api, SessionId::generate(), 2)
            .await
            .expect("the walk reaches the head");
        let ids: Vec<&str> = entries.iter().map(MayHistoryEntry::id).collect();
        assert_eq!(ids, ["1", "2", "5"]);
    }
}
