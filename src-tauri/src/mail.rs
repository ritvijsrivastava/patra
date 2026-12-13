//! Read side for the UI: message lists and opened messages, straight from SQLite. A message
//! that was opened before works offline. Only a message never opened asks the provider
//! (`gmail/`) for its body, which then writes it to SQLite (PLAN.md, "Architecture").

use crate::db::{self, Cursor, Db, MessageHeader, MessageRow, StoredBody};
use crate::gmail::{self, Error, folder::Folder, session::Sessions};
use serde::Serialize;
use std::future::Future;
use tauri::State;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;

/// One page of a message list.
#[derive(Serialize)]
pub struct MessagePage {
    pub rows: Vec<MessageRow>,
    /// Pass this back as `cursor` to get the next page. `None` on the last page.
    pub next: Option<Cursor>,
}

/// The messages of `folder`, newest first. `account_id: None` merges all accounts (unified view).
pub async fn list_page(
    db: &Db,
    account_id: Option<i64>,
    folder: &Folder,
    cursor: Option<Cursor>,
    limit: i64,
) -> Result<MessagePage, Error> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let folder = folder.clone();
    // Ask for one more row than the page holds: its presence says there is a next page.
    let mut rows = db
        .run(move |c| {
            let membership = folder.membership();
            db::list_messages(c, account_id, &membership, cursor, limit + 1)
        })
        .await?;
    let next = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(|r| Cursor {
            date: r.date,
            id: r.id,
        })
    } else {
        None
    };
    Ok(MessagePage { rows, next })
}

/// An opened message: the stored header and the stored body with its attachments.
#[derive(Serialize)]
pub struct MessageView {
    pub header: MessageHeader,
    pub body: StoredBody,
}

/// Opens a message. Reads the stored body; when there is none, `download` fetches and stores it
/// first. A stored body never causes a download, so opening works offline.
pub async fn open_message<D, F>(db: &Db, message_id: i64, download: D) -> Result<MessageView, Error>
where
    D: FnOnce(MessageHeader) -> F,
    F: Future<Output = Result<(), Error>>,
{
    let (header, stored) = db
        .run(move |c| {
            Ok((
                db::get_message_header(c, message_id)?,
                db::get_body(c, message_id)?,
            ))
        })
        .await?;
    let header = header.ok_or_else(|| Error::Other(format!("unknown message {message_id}")))?;
    let body = match stored {
        Some(body) => body,
        None => {
            download(header.clone()).await?;
            db.run(move |c| db::get_body(c, message_id))
                .await?
                .ok_or(Error::NotFound)?
        }
    };
    Ok(MessageView { header, body })
}

/// A message with its body. Downloads the body once if the message was never opened; after
/// that it is read from SQLite and needs no connection.
#[tauri::command]
pub async fn message_get(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    message_id: i64,
) -> Result<MessageView, Error> {
    let (db, sessions, app) = (&*db, &*sessions, &app);
    open_message(db, message_id, |header| async move {
        gmail::download_body(app, db, sessions, &header).await
    })
    .await
}

/// A page of messages from SQLite. `account_id: null` is the unified view of all accounts.
#[tauri::command]
pub async fn messages_list(
    db: State<'_, Db>,
    account_id: Option<i64>,
    folder: String,
    cursor: Option<Cursor>,
    limit: Option<i64>,
) -> Result<MessagePage, Error> {
    let folder = Folder::parse(&folder)?;
    list_page(
        &db,
        account_id,
        &folder,
        cursor,
        limit.unwrap_or(DEFAULT_LIMIT),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{NewLabel, NewMessage};

    fn message(remote_id: &str, date: i64) -> NewMessage {
        NewMessage {
            remote_id: remote_id.into(),
            thread_id: "t".into(),
            subject: Some(remote_id.into()),
            from_name: None,
            from_addr: None,
            to_addrs: None,
            cc_addrs: None,
            bcc_addrs: None,
            date,
            snippet: String::new(),
            is_read: true,
            is_starred: false,
            label_ids: vec!["INBOX".into()],
        }
    }

    /// Two accounts with Inbox messages dated 5, 4, 3 (account 1) and 6, 2 (account 2).
    async fn seeded() -> (Db, i64, i64) {
        let db = Db::open_in_memory();
        let (a, b) = db
            .run(|c| {
                let a = db::upsert_account(c, "gmail", "a@example.com")?;
                let b = db::upsert_account(c, "gmail", "b@example.com")?;
                Ok((a, b))
            })
            .await
            .unwrap();
        db.run(move |c| {
            let inbox = [NewLabel {
                remote_id: "INBOX".into(),
                name: "INBOX".into(),
                role: Some("inbox".into()),
            }];
            db::sync_labels(c, a, &inbox)?;
            db::sync_labels(c, b, &inbox)?;
            db::upsert_messages(
                c,
                a,
                &[message("a5", 5), message("a4", 4), message("a3", 3)],
            )?;
            db::upsert_messages(c, b, &[message("b6", 6), message("b2", 2)])
        })
        .await
        .unwrap();
        (db, a, b)
    }

    fn subjects(page: &MessagePage) -> Vec<&str> {
        page.rows
            .iter()
            .filter_map(|r| r.subject.as_deref())
            .collect()
    }

    #[tokio::test]
    async fn the_unified_list_pages_through_all_accounts() {
        let (db, _, _) = seeded().await;
        let inbox = Folder::inbox();

        let first = list_page(&db, None, &inbox, None, 2).await.unwrap();
        assert_eq!(subjects(&first), ["b6", "a5"]);
        assert!(first.next.is_some());

        let second = list_page(&db, None, &inbox, first.next, 2).await.unwrap();
        assert_eq!(subjects(&second), ["a4", "a3"]);

        let third = list_page(&db, None, &inbox, second.next, 2).await.unwrap();
        assert_eq!(subjects(&third), ["b2"]);
        assert!(third.next.is_none(), "the last page has no cursor");
    }

    #[tokio::test]
    async fn one_account_shows_only_its_own_messages() {
        let (db, a, b) = seeded().await;
        let inbox = Folder::inbox();
        let of_a = list_page(&db, Some(a), &inbox, None, 50).await.unwrap();
        assert_eq!(subjects(&of_a), ["a5", "a4", "a3"]);
        let of_b = list_page(&db, Some(b), &inbox, None, 50).await.unwrap();
        assert_eq!(subjects(&of_b), ["b6", "b2"]);
        assert!(of_b.rows.iter().all(|r| r.account_email == "b@example.com"));
    }

    #[tokio::test]
    async fn an_empty_folder_gives_an_empty_page() {
        let (db, _, _) = seeded().await;
        let page = list_page(&db, None, &Folder::Archive, None, 50)
            .await
            .unwrap();
        assert!(page.rows.is_empty() && page.next.is_none());
    }

    #[tokio::test]
    async fn the_limit_is_kept_in_range() {
        let (db, _, _) = seeded().await;
        let page = list_page(&db, None, &Folder::inbox(), None, 0)
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1, "a limit below 1 becomes 1");
        assert!(page.next.is_some());
    }

    // ---- opening a message ------------------------------------------------------------------

    use crate::db::{NewAttachment, NewBody};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn id_of(db: &Db, remote_id: &'static str) -> i64 {
        db.run(move |c| {
            c.query_row(
                "SELECT id FROM messages WHERE remote_id = ?1",
                [remote_id],
                |r| r.get(0),
            )
        })
        .await
        .unwrap()
    }

    async fn store_body(db: &Db, message_id: i64) {
        db.run(move |c| {
            let body = NewBody {
                html: Some("<p>stored</p>".into()),
                text: None,
                had_remote_content: true,
                truncated: false,
            };
            let file = NewAttachment {
                remote_part_id: None,
                filename: "f.txt".into(),
                mime_type: "text/plain".into(),
                size: 3,
                content_id: None,
                is_inline: false,
            };
            db::save_body(c, message_id, &body, &[file], 5)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_stored_body_opens_without_calling_the_provider() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_body(&db, id).await;
        let calls = AtomicUsize::new(0);

        let view = open_message(&db, id, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(Error::Offline) }
        })
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(view.header.remote_id, "a5");
        assert_eq!(view.header.account_email, "a@example.com");
        assert_eq!(view.body.html.as_deref(), Some("<p>stored</p>"));
        assert_eq!(view.body.attachments.len(), 1);
    }

    #[tokio::test]
    async fn a_message_without_a_body_is_downloaded_once_then_read_back() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a4").await;
        let calls = AtomicUsize::new(0);

        let view = open_message(&db, id, |header| {
            calls.fetch_add(1, Ordering::SeqCst);
            let db = db.clone();
            async move {
                assert_eq!(header.remote_id, "a4", "the download gets the header");
                store_body(&db, header.id).await;
                Ok(())
            }
        })
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(view.body.html.as_deref(), Some("<p>stored</p>"));
    }

    #[tokio::test]
    async fn a_failed_download_is_passed_on_and_stores_nothing() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a3").await;
        for error in [Error::Offline, Error::NeedsLogin, Error::NotFound] {
            let kind = error.kind();
            let result = open_message(&db, id, |_| async { Err::<(), _>(error) }).await;
            assert_eq!(result.err().map(|e| e.kind()), Some(kind));
        }
        assert_eq!(db.run(move |c| db::get_body(c, id)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_unknown_message_is_an_error_and_never_downloads() {
        let (db, _, _) = seeded().await;
        let calls = AtomicUsize::new(0);
        let result = open_message(&db, 9999, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .await;
        assert!(matches!(&result, Err(Error::Other(m)) if m.contains("unknown message")));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_download_that_stores_nothing_is_reported_not_found() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        let result = open_message(&db, id, |_| async { Ok(()) }).await;
        assert!(matches!(result, Err(Error::NotFound)));
    }

    #[tokio::test]
    async fn the_opened_message_serializes_for_the_ui() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_body(&db, id).await;
        let view = open_message(&db, id, |_| async { Ok(()) }).await.unwrap();
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["header"]["remote_id"], "a5");
        assert_eq!(json["header"]["account_email"], "a@example.com");
        assert_eq!(json["body"]["html"], "<p>stored</p>");
        assert_eq!(json["body"]["had_remote_content"], true);
        assert_eq!(json["body"]["attachments"][0]["filename"], "f.txt");
        assert!(
            json["body"]["attachments"][0]
                .get("remote_part_id")
                .is_none()
        );
    }
}
