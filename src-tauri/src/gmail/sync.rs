//! Gmail sync into SQLite. See PLAN.md, "Sync".
//!
//! One entry point, [`sync`], that is safe to call at any time. What it does depends on the folder:
//! - Inbox: the first run is an initial sync (newest first, resumable after a crash or restart).
//!   Later runs apply the changes Gmail recorded since the stored `historyId`. If Gmail no longer
//!   has that history (HTTP 404), a repair re-reads everything stored plus the Inbox.
//! - Any other folder: lists the folder and downloads what is not stored yet. It runs only when
//!   asked. Messages already stored are still kept current by the Inbox's incremental sync.

use super::{Error, api::Api, folder::Folder};
use crate::db::{self, Db, key};
use log::{info, warn};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

/// Messages stored per transaction. Small enough that an interruption (or a rate-limit stall) loses
/// little work and progress shows up quickly, large enough to keep transactions cheap.
const BATCH_SIZE: usize = 100;
const STATE_IN_PROGRESS: &str = "in_progress";
const STATE_DONE: &str = "done";

/// Brings the local copy of `folder` up to date.
/// `on_progress` receives the number of stored messages after each batch.
pub async fn sync(
    api: &Api,
    db: &Db,
    account_id: i64,
    folder: &Folder,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    // Labels first, so the messages stored below can link to them.
    let labels = api.labels().await?;
    db.run(move |c| db::sync_labels(c, account_id, &labels))
        .await?;

    if *folder == Folder::inbox() {
        sync_inbox(api, db, account_id, on_progress).await
    } else {
        sync_folder(api, db, account_id, folder, on_progress).await
    }
}

async fn sync_inbox(
    api: &Api,
    db: &Db,
    account_id: i64,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    let inbox = Folder::inbox();
    let state = folder_state(db, account_id, &inbox).await?;
    if state.as_deref() != Some(STATE_DONE) {
        sync_folder(api, db, account_id, &inbox, on_progress).await?;
    }

    // The first sync always stores a history id. If it is missing, the state is damaged: repair.
    let start = db
        .run(move |c| db::get_state(c, account_id, key::HISTORY_ID))
        .await?;
    let result = match start {
        Some(start) => incremental(api, db, account_id, start).await,
        None => Err(Error::NotFound),
    };
    match result {
        Err(Error::NotFound) => {
            warn!("account {account_id}: history is gone, running a repair");
            repair(api, db, account_id, on_progress).await
        }
        other => other,
    }
}

/// Downloads the headers of the messages in `folder` that are not stored yet.
///
/// - First run: newest first, one saved page token per page, so an interruption resumes there.
///   The stored messages in a repeated page are skipped.
/// - Later runs (state `done`) start from the first page. They also re-read the stored messages
///   of the folder that Gmail did not list: those moved to another folder or were deleted.
async fn sync_folder(
    api: &Api,
    db: &Db,
    account_id: i64,
    folder: &Folder,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    let state = folder_state(db, account_id, folder).await?;
    let first_run = state.as_deref() != Some(STATE_DONE);
    match state {
        None => info!("account {account_id}: starting sync of {}", folder.name()),
        Some(_) if first_run => info!("account {account_id}: resuming sync of {}", folder.name()),
        Some(_) => info!("account {account_id}: refreshing {}", folder.name()),
    }

    // Read the history id BEFORE listing. Changes made while we list are then replayed by the
    // next incremental sync, instead of being missed.
    let known = db
        .run(move |c| db::get_state(c, account_id, key::HISTORY_ID))
        .await?;
    if known.is_none() {
        let profile = api.profile().await?;
        db.run(move |c| db::set_state(c, account_id, key::HISTORY_ID, &profile.history_id))
            .await?;
    }
    if state.is_none() {
        let state_key = folder.state_key();
        db.run(move |c| db::set_state(c, account_id, &state_key, STATE_IN_PROGRESS))
            .await?;
    }

    let token_key = folder.page_token_key();
    let mut page_token = match first_run {
        true => {
            let key = token_key.clone();
            db.run(move |c| db::get_state(c, account_id, &key)).await?
        }
        false => None,
    };
    let mut listed = HashSet::new();
    // True while `page_token` is the one saved by an earlier run (not one from this run).
    let mut resumed_token = page_token.is_some();
    loop {
        let page = match api.list_message_ids(folder, page_token.as_deref()).await {
            // The saved token is no longer valid: forget it and list from the first page.
            // Stored messages are skipped, so the repeat is cheap.
            Err(Error::InvalidPageToken) if resumed_token => {
                warn!(
                    "account {account_id}: saved page token for {} was rejected, listing from the start",
                    folder.name()
                );
                let key = token_key.clone();
                db.run(move |c| db::delete_state(c, account_id, &key))
                    .await?;
                page_token = None;
                resumed_token = false;
                continue;
            }
            other => other?,
        };
        resumed_token = false;
        listed.extend(page.ids.iter().cloned());
        let ids = page.ids.clone();
        let stored = db
            .run(move |c| db::stored_remote_ids(c, account_id, &ids))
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
        if first_run {
            // The page is complete: remember where the next one starts. A crash before this
            // point only repeats the current page.
            let (key, saved) = (token_key.clone(), token.clone());
            db.run(move |c| db::set_state(c, account_id, &key, &saved))
                .await?;
        }
        page_token = Some(token);
    }

    if !first_run {
        let membership = folder.clone();
        let members = db
            .run(move |c| db::folder_remote_ids(c, account_id, &membership.membership()))
            .await?;
        let left: Vec<String> = members
            .into_iter()
            .filter(|id| !listed.contains(id))
            .collect();
        store_batches(api, db, account_id, &left, on_progress).await?;
    }

    let state_key = folder.state_key();
    db.run(move |c| {
        sweep_orphans(c)?;
        db::set_state(c, account_id, &state_key, STATE_DONE)?;
        db::delete_state(c, account_id, &token_key)
    })
    .await?;
    info!("account {account_id}: {} is synced", folder.name());
    Ok(())
}

/// Applies the changes Gmail recorded since the stored history id.
/// Returns `Error::NotFound` when Gmail has dropped that history.
///
/// Only the Inbox gets new messages here. Everything else is applied to what is already stored:
/// other folders are synced on request, so a new message there is not fetched.
async fn incremental(api: &Api, db: &Db, account_id: i64, start: String) -> Result<(), Error> {
    let inbox = Folder::inbox();
    let mut changes: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut deleted = HashSet::new();
    let mut page_token: Option<String> = None;
    let latest = loop {
        let page = api.history(&start, page_token.as_deref()).await?;
        // Events come oldest first, so the last one for a message says what its labels are now.
        changes.extend(page.changed.into_iter().map(|c| (c.id, c.label_ids)));
        deleted.extend(page.deleted);
        match page.next_page_token {
            Some(token) => page_token = Some(token),
            None => break page.history_id,
        }
    };

    // A message added and then deleted inside the window needs no fetch.
    changes.retain(|id, _| !deleted.contains(id));
    // Fetch stored messages (to refresh them) and unknown ones that are, or may be, in the Inbox.
    // When Gmail did not say what labels a change left, fetching is the only way to find out.
    let ids: Vec<String> = changes.keys().cloned().collect();
    let stored = db
        .run(move |c| db::stored_remote_ids(c, account_id, &ids))
        .await?;
    let wanted: Vec<String> = changes
        .into_iter()
        .filter(|(id, labels)| {
            stored.contains(id) || labels.as_ref().is_none_or(|l| inbox.contains(l))
        })
        .map(|(id, _)| id)
        .collect();
    let fetched = api.fetch_metadata(&wanted).await;
    // All or nothing: on an error nothing is written and `history_id` stays, so the same
    // changes are replayed next time (upserts are idempotent).
    if let Some(e) = fetched.error {
        return Err(e);
    }
    let mut gone: Vec<String> = deleted.into_iter().collect();
    gone.extend(fetched.missing);

    // Spam and trash are kept only if the user asked for that folder (see `folder_requested`).
    // Otherwise a message that moved there is dropped from the local copy, and one that arrived
    // there is not stored.
    let spam_requested = folder_requested(db, account_id, "SPAM").await?;
    let trash_requested = folder_requested(db, account_id, "TRASH").await?;
    let has = |m: &db::NewMessage, label: &str| m.label_ids.iter().any(|l| l == label);
    let (found, dropped): (Vec<_>, Vec<_>) = fetched.found.into_iter().partition(|m| {
        let hidden = (has(m, "SPAM") && !spam_requested) || (has(m, "TRASH") && !trash_requested);
        !hidden && (stored.contains(&m.remote_id) || inbox.contains(&m.label_ids))
    });
    gone.extend(dropped.into_iter().map(|m| m.remote_id));
    info!(
        "account {account_id}: incremental sync, {} updated, {} removed",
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

/// Full repair after Gmail dropped the history: re-reads every stored message and every Inbox
/// message to refresh labels and flags, and removes the ones Gmail no longer has. Not resumable:
/// a crash starts over. Expensive on a big mailbox, but only needed after a long absence.
async fn repair(
    api: &Api,
    db: &Db,
    account_id: i64,
    on_progress: &impl Fn(i64),
) -> Result<(), Error> {
    // As in the first sync, read the history id before listing.
    let profile = api.profile().await?;

    let inbox = Folder::inbox();
    let mut ids = db.run(move |c| db::all_remote_ids(c, account_id)).await?;
    let mut page_token: Option<String> = None;
    loop {
        let page = api.list_message_ids(&inbox, page_token.as_deref()).await?;
        ids.extend(page.ids);
        match page.next_page_token {
            Some(token) => page_token = Some(token),
            None => break,
        }
    }
    let ids: Vec<String> = ids.into_iter().collect();
    store_batches(api, db, account_id, &ids, on_progress).await?;

    db.run(move |c| {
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
        let fetched = api.fetch_metadata(batch).await;
        // Store what was fetched even if a later call failed, then report the error.
        let error = fetched.error;
        let stored_total = db
            .run(move |c| {
                db::upsert_messages(c, account_id, &fetched.found)?;
                db::delete_messages(c, account_id, &fetched.missing)?;
                db::count_messages(c, account_id)
            })
            .await?;
        info!("account {account_id}: {stored_total} messages stored");
        on_progress(stored_total);
        if let Some(e) = error {
            return Err(e);
        }
    }
    Ok(())
}

/// `None` if the folder was never synced, else `in_progress` or `done`.
async fn folder_state(db: &Db, account_id: i64, folder: &Folder) -> Result<Option<String>, Error> {
    let key = folder.state_key();
    Ok(db.run(move |c| db::get_state(c, account_id, &key)).await?)
}

/// Whether the user has asked for the folder: its sync was started (`in_progress`) or finished
/// (`done`). The Inbox sync uses this for Spam and Trash, which it otherwise keeps out.
///
/// Started counts, not only finished, on purpose. If a half-synced folder dropped a message it
/// had already stored (say after a label change), the resumed sync would continue from its saved
/// page and never list that message again, so the folder would end up `done` without it.
pub(super) async fn folder_requested(db: &Db, account_id: i64, label: &str) -> Result<bool, Error> {
    let folder = Folder::Label(label.into());
    Ok(folder_state(db, account_id, &folder).await?.is_some())
}

/// Deletes dangling label links. Any found means a delete path skipped its cleanup: a bug.
fn sweep_orphans(conn: &Connection) -> rusqlite::Result<()> {
    let orphans = db::sweep_orphans(conn)?;
    if orphans > 0 {
        warn!(
            "removed {orphans} orphaned rows (links, bodies, index, outbox): a delete path skipped its cleanup"
        );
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
        } else if id.starts_with("trash") {
            "TRASH"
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

    const PROFILE: &str = r#"{"emailAddress":"me@example.com","historyId":"100"}"#;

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

    async fn state(db: &Db, account: i64, key: String) -> Option<String> {
        db.run(move |c| db::get_state(c, account, &key))
            .await
            .unwrap()
    }

    /// Marks the Inbox as fully synced, with this history id.
    async fn inbox_done(db: &Db, account: i64, history_id: &'static str) {
        db.run(move |c| {
            db::set_state(c, account, key::HISTORY_ID, history_id)?;
            db::set_state(c, account, &Folder::inbox().state_key(), STATE_DONE)
        })
        .await
        .unwrap();
    }

    async fn store(db: &Db, account: i64, id: &'static str) {
        db.run(move |c| db::upsert_messages(c, account, &[mock::stored_message(id)]))
            .await
            .unwrap();
    }

    fn requests(server: &mock::Server) -> Vec<String> {
        server.requests.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn initial_inbox_sync_pages_through_the_inbox_then_goes_incremental() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/profile") {
                return (200, PROFILE.into());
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
        let inbox = Folder::inbox();

        sync(&api, &db, account, &inbox, &|n| {
            progress.store(n, Ordering::Relaxed)
        })
        .await
        .unwrap();

        assert_eq!(ids(&db, account).await, ["m1", "m2", "m3"]);
        assert_eq!(progress.load(Ordering::Relaxed), 3);
        assert!(
            requests(&server)
                .iter()
                .any(|t| t.starts_with("/messages?") && t.contains("labelIds=INBOX")),
            "only the Inbox is listed"
        );
        assert_eq!(
            state(&db, account, key::HISTORY_ID.into()).await.as_deref(),
            Some("105")
        );
        assert_eq!(
            state(&db, account, inbox.state_key()).await.as_deref(),
            Some("done")
        );
        assert_eq!(state(&db, account, inbox.page_token_key()).await, None);

        // A second run does no initial sync: no profile call, no listing.
        server.requests.lock().unwrap().clear();
        sync(&api, &db, account, &inbox, &|_| {}).await.unwrap();
        let again = requests(&server);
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
        let inbox = Folder::inbox();
        db.run({
            let inbox = inbox.clone();
            move |c| {
                db::set_state(c, account, key::HISTORY_ID, "100")?;
                db::set_state(c, account, &inbox.state_key(), "in_progress")?;
                db::set_state(c, account, &inbox.page_token_key(), "p2")
            }
        })
        .await
        .unwrap();
        // m2 was stored just before the interruption.
        store(&db, account, "m2").await;

        sync(&api, &db, account, &inbox, &|_| {}).await.unwrap();

        assert_eq!(ids(&db, account).await, ["m2", "m3"]);
        let requests = requests(&server);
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
        inbox_done(&db, account, "100").await;
        for id in ["m1", "m2"] {
            db.run(move |c| {
                let mut m = mock::stored_message(id);
                m.subject = Some("old".into());
                db::upsert_messages(c, account, &[m])
            })
            .await
            .unwrap();
        }

        sync(&api, &db, account, &Folder::inbox(), &|_| {})
            .await
            .unwrap();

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
            state(&db, account, key::HISTORY_ID.into()).await.as_deref(),
            Some("120")
        );
    }

    #[tokio::test]
    async fn incremental_sync_only_adds_new_messages_that_are_in_the_inbox() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/history?startHistoryId=100") {
                return (
                    200,
                    r#"{"history":[
                        {"messagesAdded":[{"message":{"id":"sent-1","labelIds":["SENT"]}},
                                          {"message":{"id":"inbox-1","labelIds":["INBOX","UNREAD"]}}]},
                        {"labelsAdded":[{"message":{"id":"m1","labelIds":["IMPORTANT"]}}]}],
                       "historyId":"120"}"#
                        .into(),
                );
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        inbox_done(&db, account, "100").await;
        store(&db, account, "m1").await;

        sync(&api, &db, account, &Folder::inbox(), &|_| {})
            .await
            .unwrap();

        assert_eq!(ids(&db, account).await, ["inbox-1", "m1"]);
        let requests = requests(&server);
        assert!(
            !requests.iter().any(|t| t.starts_with("/messages/sent-1")),
            "a new message outside the Inbox is not fetched: {requests:?}"
        );
        assert!(requests.iter().any(|t| t.starts_with("/messages/m1")));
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
        inbox_done(&db, account, "100").await;
        store(&db, account, "spam-moved").await;

        sync(&api, &db, account, &Folder::inbox(), &|_| {})
            .await
            .unwrap();

        assert_eq!(ids(&db, account).await, ["m4"]);
    }

    #[tokio::test]
    async fn incremental_sync_keeps_spam_once_the_spam_folder_was_synced() {
        let (_server, api, db, account) = setup(|t| {
            if t.starts_with("/history?startHistoryId=100") {
                return (
                    200,
                    r#"{"history":[{"labelsAdded":[{"message":{"id":"spam-moved"}}]}],
                       "historyId":"120"}"#
                        .into(),
                );
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        inbox_done(&db, account, "100").await;
        store(&db, account, "spam-moved").await;
        let spam = Folder::Label("SPAM".into());
        db.run(move |c| db::set_state(c, account, &spam.state_key(), STATE_DONE))
            .await
            .unwrap();

        sync(&api, &db, account, &Folder::inbox(), &|_| {})
            .await
            .unwrap();

        assert_eq!(ids(&db, account).await, ["spam-moved"]);
    }

    /// An Inbox sync whose history says `labels_added_to` got a label change. The message is
    /// stored beforehand, so the test shows whether it survives.
    async fn sync_with_a_label_change_on(
        stored_id: &'static str,
        states: &[(&'static str, &'static str)],
    ) -> Vec<String> {
        let history = format!(
            r#"{{"history":[{{"labelsAdded":[{{"message":{{"id":"{stored_id}"}}}}]}}],"historyId":"120"}}"#
        );
        let (_server, api, db, account) = setup(move |t| {
            if t.starts_with("/history?startHistoryId=100") {
                return (200, history.clone());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        inbox_done(&db, account, "100").await;
        store(&db, account, stored_id).await;
        for (label, value) in states {
            let folder = Folder::Label((*label).into());
            let value = *value;
            db.run(move |c| db::set_state(c, account, &folder.state_key(), value))
                .await
                .unwrap();
        }

        sync(&api, &db, account, &Folder::inbox(), &|_| {})
            .await
            .unwrap();
        ids(&db, account).await
    }

    #[tokio::test]
    async fn incremental_sync_keeps_spam_while_the_spam_folder_is_in_progress() {
        // A half-synced Spam folder still counts: dropping the message would lose it for good,
        // because the resumed sync continues from its saved page (see `folder_requested`).
        let kept = sync_with_a_label_change_on("spam-moved", &[("SPAM", STATE_IN_PROGRESS)]).await;
        assert_eq!(kept, ["spam-moved"]);
    }

    #[tokio::test]
    async fn incremental_sync_keeps_trash_once_the_trash_folder_was_synced() {
        let kept = sync_with_a_label_change_on("trash-moved", &[("TRASH", STATE_DONE)]).await;
        assert_eq!(kept, ["trash-moved"]);
    }

    #[tokio::test]
    async fn incremental_sync_keeps_trash_out_until_the_trash_folder_is_requested() {
        // No Trash state: the stored message that moved to trash is dropped. Asking for Spam
        // does not open the gate for Trash.
        let kept = sync_with_a_label_change_on("trash-moved", &[("SPAM", STATE_DONE)]).await;
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[tokio::test]
    async fn expired_history_triggers_a_repair() {
        let (_server, api, db, account) = setup(|t| {
            if t.starts_with("/history?") {
                return (404, r#"{"error":{"code":404}}"#.into());
            }
            if t.starts_with("/profile") {
                return (
                    200,
                    r#"{"emailAddress":"me@example.com","historyId":"900"}"#.into(),
                );
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"m1"},{"id":"gone-1"}]}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        inbox_done(&db, account, "1").await;
        for id in ["m1", "gone-stale", "elsewhere"] {
            store(&db, account, id).await;
        }

        sync(&api, &db, account, &Folder::inbox(), &|_| {})
            .await
            .unwrap();

        assert_eq!(
            ids(&db, account).await,
            ["elsewhere", "m1"],
            "deleted messages are removed, stored messages outside the Inbox are kept"
        );
        assert_eq!(
            state(&db, account, key::HISTORY_ID.into()).await.as_deref(),
            Some("900")
        );
    }

    #[tokio::test]
    async fn archive_is_listed_by_search_and_syncing_it_leaves_the_inbox_alone() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/profile") {
                return (200, PROFILE.into());
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"a1"},{"id":"a2"}]}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;

        sync(&api, &db, account, &Folder::Archive, &|_| {})
            .await
            .unwrap();

        assert_eq!(ids(&db, account).await, ["a1", "a2"]);
        let list = requests(&server)
            .into_iter()
            .find(|t| t.starts_with("/messages?"))
            .unwrap();
        assert!(list.contains("q=-in%3Ainbox"), "{list}");
        assert!(!list.contains("labelIds"), "{list}");
        assert_eq!(
            state(&db, account, Folder::Archive.state_key())
                .await
                .as_deref(),
            Some("done")
        );
        assert_eq!(state(&db, account, Folder::inbox().state_key()).await, None);
        assert_eq!(
            state(&db, account, key::HISTORY_ID.into()).await.as_deref(),
            Some("100"),
            "the history id is set before the first listing"
        );
    }

    #[tokio::test]
    async fn refreshing_a_folder_updates_members_that_left_it_and_removes_deleted_ones() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"a1"}]}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        inbox_done(&db, account, "100").await;
        db.run(move |c| db::set_state(c, account, &Folder::Archive.state_key(), STATE_DONE))
            .await
            .unwrap();
        // All three have no labels, so they are in the Archive. Gmail lists only a1: a-moved is now
        // in the Inbox (its fetched labels say so) and gone-a was deleted.
        for id in ["a1", "a-moved", "gone-a"] {
            store(&db, account, id).await;
        }

        sync(&api, &db, account, &Folder::Archive, &|_| {})
            .await
            .unwrap();

        assert_eq!(ids(&db, account).await, ["a-moved", "a1"]);
        let archived = db
            .run(move |c| db::count_folder(c, account, &Folder::Archive.membership()))
            .await
            .unwrap();
        assert_eq!(archived, 1, "a-moved left the Archive");
        assert!(
            !requests(&server)
                .iter()
                .any(|t| t.starts_with("/messages/a1")),
            "a listed, stored message is not fetched again"
        );
    }

    #[tokio::test]
    async fn spam_is_listed_with_spam_and_trash_included() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/profile") {
                return (200, PROFILE.into());
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"spam-1"}]}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        let spam = Folder::Label("SPAM".into());

        sync(&api, &db, account, &spam, &|_| {}).await.unwrap();

        let list = requests(&server)
            .into_iter()
            .find(|t| t.starts_with("/messages?"))
            .unwrap();
        assert!(
            list.contains("labelIds=SPAM") && list.contains("includeSpamTrash=true"),
            "{list}"
        );
        assert_eq!(ids(&db, account).await, ["spam-1"]);
        assert_eq!(
            state(&db, account, spam.state_key()).await.as_deref(),
            Some("done")
        );
    }

    #[tokio::test]
    async fn a_rejected_page_token_restarts_the_listing_from_the_first_page() {
        let (server, api, db, account) = setup(|t| {
            if t.starts_with("/messages?") && t.contains("pageToken=stale") {
                return (400, r#"{"error":{"message":"Invalid pageToken"}}"#.into());
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"m1"},{"id":"m2"}]}"#.into());
            }
            if t.starts_with("/history?") {
                return (200, r#"{"historyId":"105"}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        let inbox = Folder::inbox();
        db.run({
            let inbox = inbox.clone();
            move |c| {
                db::set_state(c, account, key::HISTORY_ID, "100")?;
                db::set_state(c, account, &inbox.state_key(), "in_progress")?;
                db::set_state(c, account, &inbox.page_token_key(), "stale")
            }
        })
        .await
        .unwrap();

        sync(&api, &db, account, &inbox, &|_| {}).await.unwrap();

        assert_eq!(ids(&db, account).await, ["m1", "m2"]);
        assert_eq!(state(&db, account, inbox.page_token_key()).await, None);
        assert_eq!(
            state(&db, account, inbox.state_key()).await.as_deref(),
            Some("done")
        );
        let lists: Vec<String> = requests(&server)
            .into_iter()
            .filter(|t| t.starts_with("/messages?"))
            .collect();
        assert!(lists[0].contains("pageToken=stale"), "{lists:?}");
        assert!(!lists[1].contains("pageToken"), "{lists:?}");
    }

    #[tokio::test]
    async fn two_accounts_sync_in_parallel_into_one_database() {
        let (server, api_a, db, a) = setup(|t| {
            if t.starts_with("/profile") {
                return (200, PROFILE.into());
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"m1"},{"id":"m2"}]}"#.into());
            }
            if t.starts_with("/history?") {
                return (200, r#"{"historyId":"105"}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        let b = db
            .run(|c| db::upsert_account(c, "gmail", "other@example.com"))
            .await
            .unwrap();
        let api_b = mock::api(&server);
        let inbox = Folder::inbox();
        let progress_a = AtomicI64::new(0);
        let report_a = |n| progress_a.store(n, Ordering::Relaxed);
        let report_b = |_| {};

        let (ra, rb) = tokio::join!(
            sync(&api_a, &db, a, &inbox, &report_a),
            sync(&api_b, &db, b, &inbox, &report_b)
        );
        ra.unwrap();
        rb.unwrap();

        for account in [a, b] {
            assert_eq!(ids(&db, account).await, ["m1", "m2"]);
            assert_eq!(
                state(&db, account, inbox.state_key()).await.as_deref(),
                Some("done"),
                "account {account}"
            );
            assert_eq!(
                state(&db, account, key::HISTORY_ID.into()).await.as_deref(),
                Some("105")
            );
        }
        assert_eq!(
            progress_a.load(Ordering::Relaxed),
            2,
            "progress counts the account's own messages"
        );
    }

    #[tokio::test]
    async fn a_failed_fetch_keeps_the_messages_fetched_before_it() {
        let (_server, api, db, account) = setup(|t| {
            if t.starts_with("/profile") {
                return (200, PROFILE.into());
            }
            if t.starts_with("/messages?") {
                return (200, r#"{"messages":[{"id":"ok1"},{"id":"boom"}]}"#.into());
            }
            if t.starts_with("/messages/boom") {
                return (500, r#"{"error":{"message":"backend error"}}"#.into());
            }
            common(t).unwrap_or((500, String::new()))
        })
        .await;
        // One at a time, so `ok1` is fetched before `boom` fails.
        let api = api.with_concurrency(1);
        let inbox = Folder::inbox();

        let result = sync(&api, &db, account, &inbox, &|_| {}).await;

        assert!(result.is_err());
        assert_eq!(
            ids(&db, account).await,
            ["ok1"],
            "the fetched message is kept"
        );
        assert_eq!(
            state(&db, account, inbox.state_key()).await.as_deref(),
            Some("in_progress"),
            "the folder is not marked done"
        );
    }
}
