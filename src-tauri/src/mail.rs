//! Read side for the UI: message lists straight from SQLite. No network, so it works offline.
//! Provider code (`gmail/`) only writes; this module only reads (PLAN.md, "Architecture").

use crate::db::{self, Cursor, Db, MessageRow};
use crate::gmail::{Error, folder::Folder};
use serde::Serialize;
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
}
