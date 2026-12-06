//! Gmail sync into SQLite. See PLAN.md, "Sync".
//!
//! One entry point, [`sync_account`], that is safe to call at any time:
//! - First run: initial sync, newest first, resumable after a crash or restart.
//! - Later runs: incremental sync from the stored `historyId`.
//! - If Gmail no longer has that history (HTTP 404): a full reconcile repairs the local copy.

use super::{Error, api::Api};
use crate::db::{self, Db, key};
use log::{info, warn};
use rusqlite::Connection;
use std::collections::HashSet;

/// Messages stored per transaction. Small enough that an interruption (or a rate-limit stall) loses
/// little work and progress shows up quickly, large enough to keep transactions cheap.
const BATCH_SIZE: usize = 100;
const STATE_IN_PROGRESS: &str = "in_progress";
const STATE_DONE: &str = "done";

/// Brings the local copy of the account up to date.
/// `on_progress` receives the number of stored messages after each batch.
pub async fn sync_account(
    api: &Api,
    db: &Db,
    account_id: i64,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    let labels = api.labels().await?;
    db.run(move |c| db::sync_labels(c, account_id, &labels))
        .await?;

    initial_sync(api, db, account_id, on_progress).await?;

    // Initial sync always stores a history id. If it is missing, the state is damaged: repair.
    let start = db
        .run(move |c| db::get_state(c, account_id, key::HISTORY_ID))
        .await?;
    let result = match start {
        Some(start) => incremental(api, db, account_id, start).await,
        None => Err(Error::NotFound),
    };
    match result {
        Err(Error::NotFound) => {
            warn!("account {account_id}: history is gone, running a full reconcile");
            repair(api, db, account_id, on_progress).await
        }
        other => other,
    }
}

/// Downloads all headers once. Does nothing when already done.
async fn initial_sync(
    api: &Api,
    db: &Db,
    account_id: i64,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    let state = db
        .run(move |c| db::get_state(c, account_id, key::INITIAL_SYNC_STATE))
        .await?;
    match state.as_deref() {
        Some(STATE_DONE) => return Ok(()),
        Some(_) => info!("account {account_id}: resuming initial sync"),
        None => {
            // Read the history id BEFORE listing. Changes made while we list are then
            // replayed by the incremental sync that follows, instead of being missed.
            let profile = api.profile().await?;
            db.run(move |c| {
                let tx = c.transaction()?;
                db::set_state(&tx, account_id, key::HISTORY_ID, &profile.history_id)?;
                db::set_state(&tx, account_id, key::INITIAL_SYNC_STATE, STATE_IN_PROGRESS)?;
                tx.commit()
            })
            .await?;
            info!("account {account_id}: starting initial sync");
        }
    }

    // Continue from the saved page token. The database started empty, so nothing needs deleting:
    // messages deleted meanwhile arrive through the incremental sync that follows.
    let mut page_token = db
        .run(move |c| db::get_state(c, account_id, key::INITIAL_SYNC_PAGE_TOKEN))
        .await?;
    loop {
        let page = api.list_message_ids(page_token.as_deref()).await?;
        let listed = page.ids.clone();
        let stored = db
            .run(move |c| db::stored_remote_ids(c, account_id, &listed))
            .await?;
        let wanted: Vec<String> = page
            .ids
            .into_iter()
            .filter(|id| !stored.contains(id))
            .collect();
        store_batches(api, db, account_id, &wanted, on_progress).await?;

        let Some(token) = page.next_page_token else {
            break;
        };
        // The page is complete: remember where the next one starts. A crash before this point
        // only repeats the current page, and the stored messages in it are skipped.
        let saved = token.clone();
        db.run(move |c| db::set_state(c, account_id, key::INITIAL_SYNC_PAGE_TOKEN, &saved))
            .await?;
        page_token = Some(token);
    }

    db.run(move |c| {
        sweep_orphans(c)?;
        db::set_state(c, account_id, key::INITIAL_SYNC_STATE, STATE_DONE)?;
        db::delete_state(c, account_id, key::INITIAL_SYNC_PAGE_TOKEN)
    })
    .await?;
    info!("account {account_id}: initial sync done");
    Ok(())
}

/// Applies the changes Gmail recorded since the stored history id.
/// Returns `Error::NotFound` when Gmail has dropped that history.
async fn incremental(api: &Api, db: &Db, account_id: i64, start: String) -> Result<(), Error> {
    let (mut changed, mut deleted) = (HashSet::new(), HashSet::new());
    let mut page_token: Option<String> = None;
    let latest = loop {
        let page = api.history(&start, page_token.as_deref()).await?;
        changed.extend(page.changed);
        deleted.extend(page.deleted);
        match page.next_page_token {
            Some(token) => page_token = Some(token),
            None => break page.history_id,
        }
    };

    // A message added and then deleted inside the window needs no fetch.
    changed.retain(|id| !deleted.contains(id));
    let ids: Vec<String> = changed.into_iter().collect();
    let fetched = api.fetch_metadata(&ids).await?;
    let mut gone: Vec<String> = deleted.into_iter().collect();
    gone.extend(fetched.missing);

    // Spam and trash are not synced. A message that moved there is dropped from the local copy,
    // and one that arrived there is never stored.
    let (excluded, found): (Vec<_>, Vec<_>) = fetched
        .found
        .into_iter()
        .partition(|m| m.label_ids.iter().any(|l| l == "SPAM" || l == "TRASH"));
    gone.extend(excluded.into_iter().map(|m| m.remote_id));
    info!(
        "account {account_id}: incremental sync, {} updated, {} removed (deleted, spam or trash)",
        found.len(),
        gone.len()
    );

    // The history id is saved last. If anything above fails, the same changes are replayed next time.
    db.run(move |c| {
        db::upsert_messages(c, account_id, &found)?;
        db::delete_messages(c, account_id, &gone)?;
        db::set_state(c, account_id, key::HISTORY_ID, &latest)
    })
    .await?;
    Ok(())
}

/// Full repair after Gmail dropped the history: re-reads every message to refresh labels and flags,
/// then removes local messages Gmail no longer has. Not resumable: a crash starts over.
/// Expensive on a big mailbox, but only needed after a long absence.
async fn repair(
    api: &Api,
    db: &Db,
    account_id: i64,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    // As in the initial sync, read the history id before listing.
    let profile = api.profile().await?;

    let mut listed = HashSet::new();
    let mut page_token: Option<String> = None;
    loop {
        let page = api.list_message_ids(page_token.as_deref()).await?;
        listed.extend(page.ids.iter().cloned());
        store_batches(api, db, account_id, &page.ids, on_progress).await?;
        match page.next_page_token {
            Some(token) => page_token = Some(token),
            None => break,
        }
    }

    db.run(move |c| {
        let stale: Vec<String> = db::all_remote_ids(c, account_id)?
            .into_iter()
            .filter(|id| !listed.contains(id))
            .collect();
        info!(
            "account {account_id}: removing {} messages deleted on the server",
            stale.len()
        );
        db::delete_messages(c, account_id, &stale)?;
        sweep_orphans(c)?;
        db::set_state(c, account_id, key::HISTORY_ID, &profile.history_id)
    })
    .await?;
    Ok(())
}

/// Fetches headers for `ids` and stores them, one transaction per batch of [`BATCH_SIZE`].
/// Ids Gmail no longer has (deleted after they were listed) are removed locally.
async fn store_batches(
    api: &Api,
    db: &Db,
    account_id: i64,
    ids: &[String],
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    for batch in ids.chunks(BATCH_SIZE) {
        let fetched = api.fetch_metadata(batch).await?;
        let stored_total = db
            .run(move |c| {
                db::upsert_messages(c, account_id, &fetched.found)?;
                db::delete_messages(c, account_id, &fetched.missing)?;
                db::count_messages(c, account_id)
            })
            .await?;
        info!("account {account_id}: {stored_total} messages stored");
        on_progress(stored_total);
    }
    Ok(())
}

/// Deletes dangling label links. Any found means a delete path skipped its cleanup: a bug.
fn sweep_orphans(conn: &Connection) -> rusqlite::Result<()> {
    let orphans = db::sweep_orphans(conn)?;
    if orphans > 0 {
        warn!("removed {orphans} orphaned message_labels rows: a delete path skipped its cleanup");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::test_support as mock;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn message_json(id: &str) -> String {
        let label = if id.starts_with("spam") {
            "SPAM"
        } else {
            "INBOX"
        };
        format!(
            r#"{{"id":"{id}","threadId":"t-{id}","labelIds":["{label}"],"snippet":"s","internalDate":"1000",
                "payload":{{"headers":[{{"name":"Subject","value":"subject {id}"}}]}}}}"#
        )
    }

    /// Answers the parts of the Gmail API every test needs. Individual tests override `/messages?`,
    /// `/history`, and `/profile` by matching first.
    fn common(target: &str) -> Option<(u16, String)> {
        if target.starts_with("/labels") {
            return Some((200, r#"{"labels":[{"id":"INBOX","name":"INBOX"}]}"#.into()));
        }
        if let Some(rest) = target.strip_prefix("/messages/") {
            let id = rest.split('?').next().unwrap();
            return Some(if id.starts_with("gone") {
                (404, "{}".into())
            } else {
                (200, message_json(id))
            });
        }
        None
    }

    async fn setup(
        handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (mock::Server, Api, Db, i64) {
        let server = mock::serve(handler).await;
        let api = mock::api(&server);
        let db = Db::open_in_memory();
        let account = db
            .run(|c| db::upsert_account(c, "gmail", "me@example.com"))
            .await
            .unwrap();
        (server, api, db, account)
    }

    async fn ids(db: &Db, account: i64) -> Vec<String> {
        let mut ids: Vec<String> = db
            .run(move |c| db::all_remote_ids(c, account))
            .await
            .unwrap()
            .into_iter()
            .collect();
        ids.sort();
        ids
    }

    async fn state(db: &Db, account: i64, key: &'static str) -> Option<String> {
        db.run(move |c| db::get_state(c, account, key))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn initial_sync_pages_through_the_mailbox_then_goes_incremental() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/profile") {
                return (
                    200,
                    r#"{"emailAddress":"me@example.com","messagesTotal":3,"historyId":"100"}"#
                        .into(),
                );
            }
            if t.starts_with("/messages?") && t.contains("pageToken=p2") {
                return (200, r#"{"messages":[{"id":"m3"}]}"#.into());
            }
            if t.starts_with("/messages?") {
                return (
                    200,
                    r#"{"messages":[{"id":"m1"},{"id":"m2"}],"nextPageToken":"p2"}"#.into(),
                );
            }
            if t.starts_with("/history?") {
                return (200, r#"{"historyId":"105"}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        let progress = AtomicI64::new(0);

        sync_account(&api, &db, account, &|n| {
            progress.store(n, Ordering::Relaxed)
        })
        .await
        .unwrap();

        assert_eq!(ids(&db, account).await, ["m1", "m2", "m3"]);
        assert_eq!(progress.load(Ordering::Relaxed), 3);
        assert_eq!(
            state(&db, account, key::HISTORY_ID).await.as_deref(),
            Some("105")
        );
        assert_eq!(
            state(&db, account, key::INITIAL_SYNC_STATE)
                .await
                .as_deref(),
            Some("done")
        );
        assert_eq!(
            state(&db, account, key::INITIAL_SYNC_PAGE_TOKEN).await,
            None
        );

        // A second run does no initial sync: no profile call, no listing.
        server.requests.lock().unwrap().clear();
        sync_account(&api, &db, account, &|_| {}).await.unwrap();
        let again = server.requests.lock().unwrap().clone();
        assert!(
            again
                .iter()
                .all(|t| !t.starts_with("/messages?") && !t.starts_with("/profile")),
            "{again:?}"
        );
    }

    #[tokio::test]
    async fn interrupted_initial_sync_resumes_and_skips_stored_messages() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/messages?") && t.contains("pageToken=p2") {
                return (200, r#"{"messages":[{"id":"m2"},{"id":"m3"}]}"#.into());
            }
            if t.starts_with("/history?") {
                return (200, r#"{"historyId":"105"}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        db.run(move |c| {
            db::set_state(c, account, key::HISTORY_ID, "100")?;
            db::set_state(c, account, key::INITIAL_SYNC_STATE, "in_progress")?;
            db::set_state(c, account, key::INITIAL_SYNC_PAGE_TOKEN, "p2")
        })
        .await
        .unwrap();
        // m2 was stored just before the interruption.
        db.run(move |c| db::upsert_messages(c, account, &[mock::stored_message("m2")]))
            .await
            .unwrap();

        sync_account(&api, &db, account, &|_| {}).await.unwrap();

        assert_eq!(ids(&db, account).await, ["m2", "m3"]);
        let requests = server.requests.lock().unwrap().clone();
        assert!(requests.iter().any(|t| t.starts_with("/messages/m3")));
        assert!(
            !requests.iter().any(|t| t.starts_with("/messages/m2")),
            "stored message re-fetched: {requests:?}"
        );
        assert!(
            !requests.iter().any(|t| t.starts_with("/profile")),
            "history id must not be reset on resume"
        );
    }

    #[tokio::test]
    async fn incremental_sync_applies_additions_and_deletions() {
        let (_server, api, db, account) = setup(|t| {
            if t.starts_with("/history?startHistoryId=100") {
                return (
                    200,
                    r#"{"history":[
                        {"messagesAdded":[{"message":{"id":"m4"}},{"message":{"id":"temp"}}]},
                        {"messagesDeleted":[{"message":{"id":"m1"}},{"message":{"id":"temp"}}]},
                        {"labelsAdded":[{"message":{"id":"m2"}}]},
                        {"labelsAdded":[{"message":{"id":"gone-later"}}]}],
                       "historyId":"120"}"#
                        .into(),
                );
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        db.run(move |c| {
            db::set_state(c, account, key::HISTORY_ID, "100")?;
            db::set_state(c, account, key::INITIAL_SYNC_STATE, "done")
        })
        .await
        .unwrap();
        for id in ["m1", "m2"] {
            db.run(move |c| {
                let mut m = mock::stored_message(id);
                m.subject = Some("old".into());
                db::upsert_messages(c, account, &[m])
            })
            .await
            .unwrap();
        }

        sync_account(&api, &db, account, &|_| {}).await.unwrap();

        assert_eq!(
            ids(&db, account).await,
            ["m2", "m4"],
            "m1 deleted, m4 added, temp never stored"
        );
        let subject: String = db
            .run(move |c| {
                c.query_row(
                    "SELECT subject FROM messages WHERE remote_id = 'm2'",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(subject, "subject m2", "label change refreshes the row");
        assert_eq!(
            state(&db, account, key::HISTORY_ID).await.as_deref(),
            Some("120")
        );
    }

    #[tokio::test]
    async fn incremental_sync_keeps_spam_out() {
        let (_server, api, db, account) = setup(|t| {
            if t.starts_with("/history?startHistoryId=100") {
                return (
                    200,
                    r#"{"history":[
                        {"messagesAdded":[{"message":{"id":"m4"}},{"message":{"id":"spam-new"}}]},
                        {"labelsAdded":[{"message":{"id":"spam-moved"}}]}],
                       "historyId":"120"}"#
                        .into(),
                );
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        db.run(move |c| {
            db::set_state(c, account, key::HISTORY_ID, "100")?;
            db::set_state(c, account, key::INITIAL_SYNC_STATE, "done")?;
            db::upsert_messages(c, account, &[mock::stored_message("spam-moved")])
        })
        .await
        .unwrap();

        sync_account(&api, &db, account, &|_| {}).await.unwrap();

        assert_eq!(ids(&db, account).await, ["m4"]);
    }

    #[tokio::test]
    async fn expired_history_triggers_a_full_reconcile() {
        let (_server, api, db, account) = setup(|t| {
            if t.starts_with("/history?") {
                return (404, r#"{"error":{"code":404}}"#.into());
            }
            if t.starts_with("/profile") {
                return (
                    200,
                    r#"{"emailAddress":"me@example.com","messagesTotal":2,"historyId":"900"}"#
                        .into(),
                );
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"m1"},{"id":"gone-1"}]}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        db.run(move |c| {
            db::set_state(c, account, key::HISTORY_ID, "1")?;
            db::set_state(c, account, key::INITIAL_SYNC_STATE, "done")
        })
        .await
        .unwrap();
        for id in ["m1", "stale"] {
            db.run(move |c| db::upsert_messages(c, account, &[mock::stored_message(id)]))
                .await
                .unwrap();
        }

        sync_account(&api, &db, account, &|_| {}).await.unwrap();

        assert_eq!(
            ids(&db, account).await,
            ["m1"],
            "stale removed, message deleted mid-listing skipped"
        );
        assert_eq!(
            state(&db, account, key::HISTORY_ID).await.as_deref(),
            Some("900")
        );
    }
}
