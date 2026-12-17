//! Read side for the UI: message lists, search results and opened messages, straight from SQLite. A message
//! that was opened before works offline. Only a message never opened asks the provider
//! (`gmail/`) for its body, which then writes it to SQLite (PLAN.md, "Architecture").

use crate::db::{
    self, Cursor, Db, MAX_BEST_MATCHES, MessageChange, MessageHeader, MessageRow, SearchCursor,
    SearchNext, SearchOrder, StarFilter, StoredBody,
};
use crate::excerpt::{self, RowText};
use crate::gmail::{self, Error, action::Action, folder::Folder, session::Sessions};
use crate::sanitize;
use crate::search_query;
use crate::undo::{UndoStore, UndoToken};
use log::{info, warn};
use serde::Serialize;
use std::{collections::HashMap, future::Future, time::Instant};
use tauri::State;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;
/// Most rows the Starred section shows. The rest are counted, and found by searching.
const STARRED_LIMIT: i64 = 100;

/// One page of a message list.
#[derive(Serialize)]
pub struct MessagePage {
    pub rows: Vec<MessageRow>,
    /// Pass this back as `cursor` to get the next page. `None` on the last page.
    pub next: Option<Cursor>,
}

/// The messages of `folder`, newest first. `account_id: None` merges all accounts (unified view).
/// The short form of [`list_page_by_star`] without a star filter.
#[cfg(test)]
pub async fn list_page(
    db: &Db,
    account_id: Option<i64>,
    folder: &Folder,
    cursor: Option<Cursor>,
    limit: i64,
) -> Result<MessagePage, Error> {
    list_page_by_star(db, account_id, folder, cursor, limit, StarFilter::All).await
}

/// [`list_page`] with a filter on the star. `StarFilter::Without` is the list under the Starred
/// section: the same cursor, with the starred messages left out.
pub async fn list_page_by_star(
    db: &Db,
    account_id: Option<i64>,
    folder: &Folder,
    cursor: Option<Cursor>,
    limit: i64,
    star: StarFilter,
) -> Result<MessagePage, Error> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let folder = folder.clone();
    // Ask for one more row than the page holds: its presence says there is a next page.
    let mut rows = db
        .run(move |c| {
            let membership = folder.membership();
            db::list_messages_by_star(c, account_id, &membership, cursor, limit + 1, star)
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
    /// The ids of the folders the message is in now (`INBOX`, `ARCHIVE`, ...). The UI offers the
    /// actions that fit them.
    pub folders: Vec<String>,
}

/// The Starred section: the newest starred messages of a folder, and how many there are.
#[derive(Serialize, Debug, PartialEq)]
pub struct StarredSection {
    pub rows: Vec<MessageRow>,
    /// All starred messages in the folder and scope, also those past the cap.
    pub total: i64,
}

/// The Starred section for `folder`. Empty for Trash and Spam: starred mail there is not worth
/// pinning. Capped at [`STARRED_LIMIT`] rows.
pub async fn starred_section(
    db: &Db,
    account_id: Option<i64>,
    folder: &Folder,
) -> Result<StarredSection, Error> {
    if matches!(folder.id(), "TRASH" | "SPAM") {
        return Ok(StarredSection {
            rows: Vec::new(),
            total: 0,
        });
    }
    let folder = folder.clone();
    let (rows, total) = db
        .run(move |c| db::list_starred(c, account_id, &folder.membership(), STARRED_LIMIT))
        .await?;
    Ok(StarredSection { rows, total })
}

/// The starred messages of a folder, for the section above the list. Not used while searching.
#[tauri::command]
pub async fn messages_starred(
    db: State<'_, Db>,
    account_id: Option<i64>,
    folder: String,
) -> Result<StarredSection, Error> {
    starred_section(&db, account_id, &Folder::parse(&folder)?).await
}

/// Opens a message. Reads the stored body; when there is none, `download` fetches and stores it
/// first. A stored body never causes a download, so opening works offline, with one exception:
/// a body saved before inline images existed (`db::needs_inline_refresh`) is downloaded once more
/// so its `cid:` pictures appear. That only happens when `can_refresh` says a connection is
/// likely (the app has talked to Google since it started), and any failure keeps the stored body.
///
/// The `cid:` markers in the HTML are replaced by the stored images (`with_inline_images`).
pub async fn open_message<D, F>(
    db: &Db,
    message_id: i64,
    can_refresh: impl Fn(&MessageHeader) -> bool,
    download: D,
) -> Result<MessageView, Error>
where
    D: FnOnce(MessageHeader) -> F,
    F: Future<Output = Result<(), Error>>,
{
    let (header, stored, stale) = db
        .run(move |c| {
            Ok((
                db::get_message_header(c, message_id)?,
                db::get_body(c, message_id)?,
                db::needs_inline_refresh(c, message_id)?,
            ))
        })
        .await?;
    let header = header.ok_or_else(|| Error::Other(format!("unknown message {message_id}")))?;
    let folders = folders_of(db, &header).await?;
    let mut downloaded = false;
    let body = match stored {
        Some(body) if !(stale && can_refresh(&header)) => body,
        Some(body) => {
            info!("message {message_id}: downloading an old body again for its inline images");
            match download(header.clone()).await {
                Ok(()) => {
                    downloaded = true;
                    db.run(move |c| db::get_body(c, message_id))
                        .await?
                        .ok_or(Error::NotFound)?
                }
                Err(e) => {
                    info!(
                        "message {message_id}: not refreshed ({}), showing the stored body",
                        e.kind()
                    );
                    body
                }
            }
        }
        None => {
            download(header.clone()).await?;
            downloaded = true;
            db.run(move |c| db::get_body(c, message_id))
                .await?
                .ok_or(Error::NotFound)?
        }
    };
    // The labels may have changed while the body downloaded: read them last.
    let folders = if downloaded {
        folders_of(db, &header).await?
    } else {
        folders
    };
    let body = with_inline_images(db, message_id, body).await?;
    Ok(MessageView {
        header,
        body,
        folders,
    })
}

/// Puts the stored inline images into the body's HTML: each `data-patra-cid` marker becomes a
/// `data:` image, after the bytes are checked to be a PNG, JPEG, GIF or WebP whatever they were
/// called (anything else is not shown). An image that is not stored, or fails the check, keeps no
/// source and the browser shows its alt text. Nothing is read when the HTML has no marker.
async fn with_inline_images(
    db: &Db,
    message_id: i64,
    mut body: StoredBody,
) -> Result<StoredBody, Error> {
    let Some(html) = body.html.take() else {
        return Ok(body);
    };
    if !html.contains(sanitize::CID_ATTRIBUTE) {
        body.html = Some(html);
        return Ok(body);
    }
    let stored = db.run(move |c| db::inline_images(c, message_id)).await?;
    let mut uris: HashMap<String, String> = HashMap::new();
    for image in stored {
        match sanitize::image_data_uri(&image.data) {
            Some(uri) => {
                uris.insert(image.content_id, uri);
            }
            None => warn!("message {message_id}: a stored inline image is not a raster image"),
        }
    }
    body.html = Some(sanitize::fill_inline_images(&html, |id| {
        uris.get(id).cloned()
    }));
    Ok(body)
}

/// The ids of the folders the stored message is in.
async fn folders_of(db: &Db, header: &MessageHeader) -> Result<Vec<String>, Error> {
    let (account_id, remote_id) = (header.account_id, header.remote_id.clone());
    let labels = db
        .run(move |c| db::message_label_ids(c, account_id, &remote_id))
        .await?
        .unwrap_or_default();
    Ok(Folder::defaults()
        .into_iter()
        .filter(|f| f.contains(&labels))
        .map(|f| f.id().to_string())
        .collect())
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
    open_message(
        db,
        message_id,
        |header| sessions.get(header.account_id).is_some(),
        |header| async move { gmail::download_body(app, db, sessions, &header).await },
    )
    .await
}

/// The most messages one action may change.
pub const MAX_ACT: usize = 500;

/// What an action did: the updated list rows, and the token that undoes it.
#[derive(Serialize, Debug)]
pub struct Acted {
    /// The messages after the action, in the order asked (a message asked for twice is once).
    pub rows: Vec<MessageRow>,
    /// Pass `undo.id` to `message_undo` within `undo.expires_in_ms`. `None` when no message
    /// changed (they all were as asked already): there is nothing to undo.
    pub undo: Option<UndoToken>,
}

fn unknown_message(id: i64) -> Error {
    Error::Other(format!("unknown message {id}"))
}

/// Applies an action to one or many messages: the labels change in SQLite at once, each change is
/// recorded in the outbox, and the changes that were really made (not those that already were
/// so) are kept for an undo. All messages change or none does. Works offline and never waits for
/// Gmail: the change reaches Gmail when it can, after the undo hold (see `gmail/outbox.rs`).
/// Takes no account lock, so it is never `busy`. At most [`MAX_ACT`] messages.
pub async fn act_on_messages(
    db: &Db,
    undo: &UndoStore,
    ids: Vec<i64>,
    action: Action,
) -> Result<Acted, Error> {
    if ids.len() > MAX_ACT {
        return Err(Error::Other(format!(
            "You can change at most {MAX_ACT} messages at once."
        )));
    }
    let labels = action.labels();
    let now_ms = gmail::outbox::now_ms();
    let applied = db
        .run(move |c| db::enqueue_actions(c, &ids, labels.add, labels.remove, now_ms))
        .await?
        .map_err(|db::UnknownMessage(id)| unknown_message(id))?;
    let reverse: Vec<MessageChange> = applied
        .iter()
        .filter(|a| !a.made.is_empty())
        .map(|a| MessageChange {
            message_id: a.row.id,
            change: a.made.reversed(),
        })
        .collect();
    let undo = (!reverse.is_empty()).then(|| undo.insert(reverse, Instant::now()));
    Ok(Acted {
        rows: applied.into_iter().map(|a| a.row).collect(),
        undo,
    })
}

/// One message, for the tests of the single-message path.
#[cfg(test)]
pub async fn act_on_message(db: &Db, message_id: i64, action: Action) -> Result<MessageRow, Error> {
    let acted = act_on_messages(db, &UndoStore::default(), vec![message_id], action).await?;
    Ok(acted.rows.into_iter().next().expect("one message asked"))
}

/// Reverses an action: applies the opposite of what it really changed, through the same path as
/// any action. A change still waiting in the outbox is cancelled by the merge, so nothing was
/// sent and nothing will be; one a sender has just picked is sent with its undo. Fails with
/// `Error::Expired` when the token is unknown, was used, or is older than the undo hold. Returns
/// the updated rows.
pub async fn undo_action(db: &Db, undo: &UndoStore, id: u64) -> Result<Vec<MessageRow>, Error> {
    let changes = undo.take(id, Instant::now()).ok_or(Error::Expired)?;
    let now_ms = gmail::outbox::now_ms();
    let applied = db
        .run(move |c| db::enqueue_changes(c, &changes, now_ms))
        .await?
        .map_err(|db::UnknownMessage(id)| unknown_message(id))?;
    Ok(applied.into_iter().map(|a| a.row).collect())
}

/// The accounts of these rows, each once.
fn accounts_of(rows: &[MessageRow]) -> Vec<i64> {
    let mut ids: Vec<i64> = rows.iter().map(|r| r.account_id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Archive, trash, star, mark read or unread, spam and their reverses, for one message or many.
/// See [`act_on_messages`]. Schedules a send to Gmail for after the undo hold.
#[tauri::command]
pub async fn messages_act(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    undo: State<'_, UndoStore>,
    message_ids: Vec<i64>,
    action: Action,
) -> Result<Acted, Error> {
    let acted = act_on_messages(&db, &undo, message_ids, action).await?;
    for account_id in accounts_of(&acted.rows) {
        gmail::outbox::send_after_hold(&app, account_id);
    }
    Ok(acted)
}

/// Undoes the action that returned this token. See [`undo_action`]. Schedules a send after the
/// hold, for the case where an undo reached a change that was just picked for sending.
#[tauri::command]
pub async fn message_undo(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    undo: State<'_, UndoStore>,
    id: u64,
) -> Result<Vec<MessageRow>, Error> {
    let rows = undo_action(&db, &undo, id).await?;
    for account_id in accounts_of(&rows) {
        gmail::outbox::send_after_hold(&app, account_id);
    }
    Ok(rows)
}

/// One search result: the list row and the excerpt to show under it.
#[derive(Serialize)]
pub struct SearchRow {
    #[serde(flatten)]
    pub row: MessageRow,
    /// The matching text with `U+E000` before and `U+E001` after each match (see `excerpt.rs`),
    /// or the Gmail snippet when the text itself has no match. `None` when there is nothing.
    pub excerpt: Option<String>,
    /// Only some of the words matched. These come after every row that has all the words.
    pub partial: bool,
}

/// How much of the searched mail can be searched in full text.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Coverage {
    /// Messages in the search scope.
    pub messages: i64,
    /// Of those, the ones with a stored body (opened before).
    pub with_body: i64,
}

/// One page of search results.
#[derive(Serialize)]
pub struct SearchPage {
    pub rows: Vec<SearchRow>,
    /// Pass this back as `next` for the following page. `None` on the last page.
    pub next: Option<SearchNext>,
    pub coverage: Coverage,
    /// What was typed but left out of the search (terms under 3 characters, terms beyond the
    /// twelfth), as typed.
    pub ignored: Vec<String>,
}

/// Searches the stored mail of one account, or of all accounts (`account_id: None`), except
/// Spam and Trash. Local only: it works offline.
///
/// `query` is the text typed in the search box (see `search_query.rs`). When nothing in it can be
/// searched the page has no rows, and `ignored` says what was left out. `next` is the value of
/// the previous page's `next`; it must fit `order`.
pub async fn search_page(
    db: &Db,
    account_id: Option<i64>,
    query: &str,
    order: SearchOrder,
    next: Option<SearchNext>,
    limit: i64,
) -> Result<SearchPage, Error> {
    match (order, next) {
        (SearchOrder::Best, Some(SearchNext::After(_)))
        | (SearchOrder::Newest | SearchOrder::Oldest, Some(SearchNext::Offset(_))) => {
            return Err(Error::Other(
                "That search position does not fit this order.".into(),
            ));
        }
        (SearchOrder::Best, Some(SearchNext::Offset(offset))) if offset < 0 => {
            return Err(Error::Other("That search position is not valid.".into()));
        }
        _ => {}
    }
    let limit = limit.clamp(1, MAX_LIMIT);
    let parsed = search_query::parse_query(query);
    let plan = search_query::build_plan(&parsed.terms);
    let terms = parsed.terms;
    let (hits, (messages, with_body)) = db
        .run(move |c| {
            let membership = db::Membership::HasNoneOf(&["SPAM", "TRASH"]);
            let hits = match &plan {
                Some(plan) => {
                    db::search_messages(c, account_id, &membership, plan, order, next, limit)?
                }
                None => Vec::new(),
            };
            Ok((hits, db::search_coverage(c, account_id, &membership)?))
        })
        .await?;

    let mut rows: Vec<SearchRow> = Vec::with_capacity(hits.len());
    let mut hits = hits;
    // One more row than the page holds was read: its presence says there is a next page.
    let more = hits.len() as i64 > limit;
    hits.truncate(limit as usize);
    for hit in hits {
        let text = RowText {
            subject: &hit.text.subject,
            sender: &hit.text.sender,
            recipients: &hit.text.recipients,
            attachments: &hit.text.attachments,
            snippet: &hit.text.snippet,
            body: &hit.text.body,
        };
        let excerpt = excerpt::make(&text, &terms);
        rows.push(SearchRow {
            row: hit.row,
            excerpt,
            partial: hit.partial,
        });
    }
    let next = match (more, order, rows.last()) {
        (false, ..) | (true, _, None) => None,
        (true, SearchOrder::Best, _) => {
            let offset = match next {
                Some(SearchNext::Offset(offset)) => offset,
                _ => 0,
            };
            let following = offset + rows.len() as i64;
            (following < MAX_BEST_MATCHES).then_some(SearchNext::Offset(following))
        }
        (true, _, Some(last)) => Some(SearchNext::After(SearchCursor {
            tier: i64::from(last.partial),
            date: last.row.date,
            id: last.row.id,
        })),
    };
    Ok(SearchPage {
        rows,
        next,
        coverage: Coverage {
            messages,
            with_body,
        },
        ignored: parsed.ignored,
    })
}

/// Searches stored mail. `account_id: null` searches all accounts. `order` is `"best"`,
/// `"newest"` or `"oldest"`. `next` is the previous page's `next`, unchanged.
#[tauri::command]
pub async fn messages_search(
    db: State<'_, Db>,
    account_id: Option<i64>,
    query: String,
    order: SearchOrder,
    next: Option<SearchNext>,
    limit: Option<i64>,
) -> Result<SearchPage, Error> {
    search_page(
        &db,
        account_id,
        &query,
        order,
        next,
        limit.unwrap_or(DEFAULT_LIMIT),
    )
    .await
}

/// A page of messages from SQLite. `account_id: null` is the unified view of all accounts.
/// `exclude_starred: true` leaves out starred messages, for the list under the Starred section.
#[tauri::command]
pub async fn messages_list(
    db: State<'_, Db>,
    account_id: Option<i64>,
    folder: String,
    cursor: Option<Cursor>,
    limit: Option<i64>,
    exclude_starred: Option<bool>,
) -> Result<MessagePage, Error> {
    let folder = Folder::parse(&folder)?;
    let star = if exclude_starred == Some(true) {
        StarFilter::Without
    } else {
        StarFilter::All
    };
    list_page_by_star(
        &db,
        account_id,
        &folder,
        cursor,
        limit.unwrap_or(DEFAULT_LIMIT),
        star,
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
                part_id: None,
                filename: "f.txt".into(),
                mime_type: "text/plain".into(),
                size: 3,
                content_id: None,
                is_inline: false,
                data: None,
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

        let view = open_message(
            &db,
            id,
            |_| false,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(Error::Offline) }
            },
        )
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

        let view = open_message(
            &db,
            id,
            |_| false,
            |header| {
                calls.fetch_add(1, Ordering::SeqCst);
                let db = db.clone();
                async move {
                    assert_eq!(header.remote_id, "a4", "the download gets the header");
                    store_body(&db, header.id).await;
                    Ok(())
                }
            },
        )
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
            let result = open_message(&db, id, |_| false, |_| async { Err::<(), _>(error) }).await;
            assert_eq!(result.err().map(|e| e.kind()), Some(kind));
        }
        assert_eq!(db.run(move |c| db::get_body(c, id)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_unknown_message_is_an_error_and_never_downloads() {
        let (db, _, _) = seeded().await;
        let calls = AtomicUsize::new(0);
        let result = open_message(
            &db,
            9999,
            |_| false,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert!(matches!(&result, Err(Error::Other(m)) if m.contains("unknown message")));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    // ---- inline images (Phase 6, part B) ------------------------------------------------

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nIMAGEDATA";

    /// Stores a body whose HTML shows `cid:` images, with one attachment per `(cid, bytes)`.
    /// `part_id: None` is a body saved before schema V7.
    async fn store_cid_body(
        db: &Db,
        message_id: i64,
        images: &[(&str, Option<&[u8]>)],
        part_id: Option<&str>,
    ) {
        let files: Vec<NewAttachment> = images
            .iter()
            .map(|(cid, data)| NewAttachment {
                remote_part_id: Some(format!("ATT-{cid}")),
                part_id: part_id.map(Into::into),
                filename: format!("{cid}.png"),
                mime_type: "image/png".into(),
                size: 100,
                content_id: Some((*cid).into()),
                is_inline: true,
                data: data.map(<[u8]>::to_vec),
            })
            .collect();
        let tags: String = images
            .iter()
            .map(|(cid, _)| format!(r#"<img data-patra-cid="{cid}" alt="{cid}">"#))
            .collect();
        let body = NewBody {
            html: Some(format!("<p>hi</p>{tags}")),
            text: None,
            had_remote_content: false,
            truncated: false,
        };
        db.run(move |c| db::save_body(c, message_id, &body, &files, 5))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stored_inline_images_are_put_into_the_html_when_a_message_is_opened() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_cid_body(&db, id, &[("logo@x", Some(PNG))], Some("2")).await;

        let view = open_message(
            &db,
            id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await
        .unwrap();

        let html = view.body.html.unwrap();
        assert!(html.contains(r#"src="data:image/png;base64,"#), "{html}");
        assert!(!html.contains("data-patra-cid"), "{html}");
        assert!(html.contains(r#"alt="logo@x""#));
    }

    #[tokio::test]
    async fn inline_images_work_offline_and_do_not_change_what_is_stored() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_cid_body(&db, id, &[("logo@x", Some(PNG))], Some("2")).await;

        open_message(
            &db,
            id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await
        .unwrap();

        let stored = db.run(move |c| db::get_body(c, id)).await.unwrap().unwrap();
        let html = stored.html.unwrap();
        assert!(
            html.contains("data-patra-cid") && !html.contains("base64"),
            "{html}"
        );
    }

    #[tokio::test]
    async fn an_image_that_is_missing_or_not_really_an_image_keeps_no_source() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>";
        store_cid_body(
            &db,
            id,
            &[("none@x", None), ("svg@x", Some(svg)), ("ok@x", Some(PNG))],
            Some("2"),
        )
        .await;

        let view = open_message(
            &db,
            id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await
        .unwrap();

        let html = view.body.html.unwrap();
        assert_eq!(
            html.matches(r#" src=""#).count(),
            1,
            "only the PNG has a source: {html}"
        );
        assert!(
            !html.contains("svg+xml") && !html.contains("<svg"),
            "{html}"
        );
        assert!(html.contains(r#"alt="none@x""#) && html.contains(r#"alt="svg@x""#));
    }

    #[tokio::test]
    async fn a_body_without_markers_is_returned_as_it_is() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_body(&db, id).await;
        let view = open_message(
            &db,
            id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await
        .unwrap();
        assert_eq!(view.body.html.as_deref(), Some("<p>stored</p>"));
    }

    #[tokio::test]
    async fn an_old_body_with_a_picture_is_downloaded_again_once_when_online() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_cid_body(&db, id, &[("logo@x", None)], None).await; // saved before schema V7
        let calls = AtomicUsize::new(0);
        let download = |header: MessageHeader| {
            calls.fetch_add(1, Ordering::SeqCst);
            let db = db.clone();
            async move {
                store_cid_body(&db, header.id, &[("logo@x", Some(PNG))], Some("2")).await;
                Ok(())
            }
        };

        let first = open_message(&db, id, |_| true, download).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(first.body.html.unwrap().contains(r#"src="data:image/png"#));

        let second = open_message(
            &db,
            id,
            |_| true,
            |_| async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(Error::Offline)
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "once");
        assert!(second.body.html.unwrap().contains(r#"src="data:image/png"#));
    }

    #[tokio::test]
    async fn an_old_body_is_not_downloaded_again_when_no_connection_is_likely() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_cid_body(&db, id, &[("logo@x", None)], None).await;
        let calls = AtomicUsize::new(0);

        let view = open_message(
            &db,
            id,
            |_| false,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            view.body.html.unwrap().contains("<p>hi</p>"),
            "it still opens"
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_stored_body_and_is_not_an_error() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_cid_body(&db, id, &[("logo@x", None)], None).await;
        for error in [
            Error::Offline,
            Error::NeedsLogin,
            Error::NotFound,
            Error::Other("x".into()),
        ] {
            let view = open_message(&db, id, |_| true, |_| async { Err::<(), _>(error) })
                .await
                .unwrap();
            assert!(view.body.html.unwrap().contains("<p>hi</p>"));
        }
    }

    #[tokio::test]
    async fn a_body_with_current_attachments_or_no_picture_is_never_refreshed() {
        let (db, _, _) = seeded().await;
        let (current, plain) = (id_of(&db, "a5").await, id_of(&db, "a4").await);
        store_cid_body(&db, current, &[("logo@x", None)], Some("2")).await;
        store_body(&db, plain).await; // a PDF-less text file, no Content-ID
        let calls = AtomicUsize::new(0);
        for id in [current, plain] {
            open_message(
                &db,
                id,
                |_| true,
                |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_download_that_stores_nothing_is_reported_not_found() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        let result = open_message(&db, id, |_| false, |_| async { Ok(()) }).await;
        assert!(matches!(result, Err(Error::NotFound)));
    }

    #[tokio::test]
    async fn the_opened_message_serializes_for_the_ui() {
        let (db, _, _) = seeded().await;
        let id = id_of(&db, "a5").await;
        store_body(&db, id).await;
        let view = open_message(&db, id, |_| false, |_| async { Ok(()) })
            .await
            .unwrap();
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

    // ---- searching ----------------------------------------------------------------------------

    use crate::excerpt::{MARK_END, MARK_START};

    fn titled(remote_id: &str, labels: &[&str], date: i64, subject: &str) -> NewMessage {
        let mut m = message(remote_id, date);
        m.subject = Some(subject.into());
        m.label_ids = labels.iter().map(|l| l.to_string()).collect();
        m
    }

    /// Two accounts with mail about invoices, a résumé and a meeting, plus spam and trash.
    async fn search_db() -> (Db, i64, i64) {
        let db = Db::open_in_memory();
        let (a, b) = db
            .run(|c| {
                let a = db::upsert_account(c, "gmail", "a@example.com")?;
                let b = db::upsert_account(c, "gmail", "b@example.com")?;
                let labels = ["INBOX", "SPAM", "TRASH"].map(|l| NewLabel {
                    remote_id: l.into(),
                    name: l.into(),
                    role: None,
                });
                db::sync_labels(c, a, &labels)?;
                db::sync_labels(c, b, &labels)?;
                let mut invoice_march = titled("a-inv1", &["INBOX"], 10, "Invoice March");
                invoice_march.from_name = Some("Billing Team".into());
                invoice_march.from_addr = Some("billing@example.com".into());
                let mut resume = titled("a-resume", &["INBOX"], 40, "R\u{e9}sum\u{e9} attached");
                resume.snippet = "Please find my CV attached".into();
                db::upsert_messages(
                    c,
                    a,
                    &[
                        invoice_march,
                        titled("a-inv2", &["INBOX"], 30, "Invoice April"),
                        resume,
                        titled("a-meet", &["INBOX"], 20, "Team meeting"),
                        titled("a-spam", &["SPAM"], 50, "Invoice from a stranger"),
                        titled("a-trash", &["TRASH"], 60, "Invoice deleted"),
                    ],
                )?;
                db::upsert_messages(c, b, &[titled("b-inv", &["INBOX"], 25, "Invoice May")])?;
                Ok((a, b))
            })
            .await
            .unwrap();
        (db, a, b)
    }

    async fn search(db: &Db, account: Option<i64>, query: &str, order: SearchOrder) -> SearchPage {
        search_page(db, account, query, order, None, 50)
            .await
            .unwrap()
    }

    fn found_subjects(page: &SearchPage) -> Vec<String> {
        page.rows
            .iter()
            .map(|r| r.row.subject.clone().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_typed_query_finds_rows_with_a_marked_excerpt() {
        let (db, _, _) = search_db().await;
        let page = search(&db, None, "voic", SearchOrder::Newest).await;
        assert_eq!(
            found_subjects(&page),
            ["Invoice April", "Invoice May", "Invoice March"]
        );
        let excerpt = page.rows[0].excerpt.clone().unwrap();
        assert_eq!(excerpt, format!("In{MARK_START}voic{MARK_END}e April"));
        assert!(page.ignored.is_empty());
    }

    #[tokio::test]
    async fn spam_and_trash_are_left_out_and_the_scope_is_respected() {
        let (db, a, b) = search_db().await;
        let all = search(&db, None, "invoice", SearchOrder::Newest).await;
        assert_eq!(all.rows.len(), 3, "no spam, no trash");
        let mine = search(&db, Some(a), "invoice", SearchOrder::Newest).await;
        assert_eq!(found_subjects(&mine), ["Invoice April", "Invoice March"]);
        let theirs = search(&db, Some(b), "invoice", SearchOrder::Newest).await;
        assert_eq!(found_subjects(&theirs), ["Invoice May"]);
        assert_eq!(theirs.rows[0].row.account_email, "b@example.com");
    }

    #[tokio::test]
    async fn accents_and_case_do_not_matter_and_the_excerpt_keeps_the_original_text() {
        let (db, _, _) = search_db().await;
        let page = search(&db, None, "RESUME", SearchOrder::Newest).await;
        assert_eq!(page.rows.len(), 1);
        assert_eq!(
            page.rows[0].excerpt.clone().unwrap(),
            format!("{MARK_START}R\u{e9}sum\u{e9}{MARK_END} attached")
        );
    }

    #[tokio::test]
    async fn filters_limit_a_term_to_a_column() {
        let (db, _, _) = search_db().await;
        assert_eq!(
            search(&db, None, "subject:meeting", SearchOrder::Newest)
                .await
                .rows
                .len(),
            1
        );
        assert!(
            search(&db, None, "from:meeting", SearchOrder::Newest)
                .await
                .rows
                .is_empty()
        );
        let billing = search(&db, None, "from:billing", SearchOrder::Newest).await;
        assert_eq!(found_subjects(&billing), ["Invoice March"]);
        assert_eq!(
            found_subjects(&search(&db, None, "from:billing invoice", SearchOrder::Newest).await),
            ["Invoice March"],
            "a filter and a plain term together"
        );
        assert!(
            search(&db, None, "from:nobody invoice", SearchOrder::Newest)
                .await
                .rows
                .is_empty()
        );
    }

    #[tokio::test]
    async fn terms_under_three_characters_are_reported_and_not_searched() {
        let (db, _, _) = search_db().await;
        let page = search(&db, None, "cv invoice", SearchOrder::Newest).await;
        assert_eq!(page.ignored, ["cv"]);
        assert_eq!(page.rows.len(), 3, "the search ran on invoice alone");
    }

    #[tokio::test]
    async fn when_nothing_can_be_searched_there_are_no_rows_but_the_page_explains() {
        let (db, _, _) = search_db().await;
        for query in ["", "   ", "cv", "a b", "\"\"", "from:"] {
            let page = search(&db, None, query, SearchOrder::Best).await;
            assert!(page.rows.is_empty(), "{query:?}");
            assert!(page.next.is_none());
            assert_eq!(
                page.coverage.messages,
                4 + 1,
                "coverage is still reported: {query:?}"
            );
        }
        assert_eq!(
            search(&db, None, "cv ai", SearchOrder::Best).await.ignored,
            ["cv", "ai"]
        );
        assert!(
            search(&db, None, "", SearchOrder::Best)
                .await
                .ignored
                .is_empty()
        );
    }

    #[tokio::test]
    async fn coverage_says_how_much_mail_has_a_body() {
        let (db, a, _) = search_db().await;
        let page = search(&db, None, "invoice", SearchOrder::Newest).await;
        assert_eq!(
            page.coverage,
            Coverage {
                messages: 5,
                with_body: 0
            }
        );
        let id = db
            .run(move |c| {
                c.query_row(
                    "SELECT id FROM messages WHERE remote_id = 'a-inv1' AND account_id = ?1",
                    [a],
                    |r| r.get::<_, i64>(0),
                )
            })
            .await
            .unwrap();
        db.run(move |c| {
            let body = NewBody {
                html: None,
                text: Some("the amount is forty two".into()),
                had_remote_content: false,
                truncated: false,
            };
            db::save_body(c, id, &body, &[], 1)
        })
        .await
        .unwrap();
        let page = search(&db, None, "\"forty two\"", SearchOrder::Newest).await;
        assert_eq!(
            page.coverage,
            Coverage {
                messages: 5,
                with_body: 1
            }
        );
        assert_eq!(found_subjects(&page), ["Invoice March"]);
        assert_eq!(
            page.rows[0].excerpt.clone().unwrap(),
            format!("the amount is {MARK_START}forty two{MARK_END}"),
            "a quoted phrase is one mark"
        );
        assert!(page.rows[0].row.has_body);
        let separate = search(&db, None, "forty two", SearchOrder::Newest).await;
        assert_eq!(
            separate.rows[0].excerpt.clone().unwrap(),
            format!("the amount is {MARK_START}forty{MARK_END} {MARK_START}two{MARK_END}"),
            "two words are two terms, each marked"
        );
    }

    #[tokio::test]
    async fn the_excerpt_falls_back_to_the_snippet_when_the_match_is_in_no_text() {
        let (db, _, _) = search_db().await;
        // The phrase is only in the Gmail snippet of the r\u{e9}sum\u{e9} message.
        let page = search(&db, None, "\"find my\"", SearchOrder::Newest).await;
        assert_eq!(page.rows.len(), 1);
        assert_eq!(
            page.rows[0].excerpt.clone().unwrap(),
            format!("Please {MARK_START}find my{MARK_END} CV attached")
        );
    }

    #[tokio::test]
    async fn every_order_works_and_paging_follows_the_next_value() {
        let (db, a, _) = search_db().await;
        db.run(move |c| {
            let batch: Vec<NewMessage> = (0..30)
                .map(|i| {
                    titled(
                        &format!("x{i}"),
                        &["INBOX"],
                        100 + i,
                        &format!("Invoice bulk {i}"),
                    )
                })
                .collect();
            db::upsert_messages(c, a, &batch)
        })
        .await
        .unwrap();
        for order in [SearchOrder::Best, SearchOrder::Newest, SearchOrder::Oldest] {
            let everything = search_page(&db, None, "invoice", order, None, 200)
                .await
                .unwrap();
            assert_eq!(everything.rows.len(), 33, "{order:?}");
            assert!(everything.next.is_none());
            let mut seen = Vec::new();
            let mut next = None;
            let mut pages = 0;
            let mut paging_ended = false;
            for _page in 0..300 {
                let page = search_page(&db, None, "invoice", order, next, 10)
                    .await
                    .unwrap();
                seen.extend(page.rows.iter().map(|r| r.row.id));
                pages += 1;
                match page.next {
                    Some(n) => next = Some(n),
                    None => {
                        paging_ended = true;
                        break;
                    }
                }
            }
            assert!(
                paging_ended,
                "paging never ended: the cursor does not advance"
            );
            let expected: Vec<i64> = everything.rows.iter().map(|r| r.row.id).collect();
            assert_eq!(seen, expected, "{order:?}");
            assert_eq!(pages, 4, "33 results in pages of 10");
        }
        let newest = search_page(&db, None, "invoice", SearchOrder::Newest, None, 200)
            .await
            .unwrap();
        let dates: Vec<i64> = newest.rows.iter().map(|r| r.row.date).collect();
        assert!(dates.windows(2).all(|w| w[0] >= w[1]));
        let oldest = search_page(&db, None, "invoice", SearchOrder::Oldest, None, 200)
            .await
            .unwrap();
        let dates: Vec<i64> = oldest.rows.iter().map(|r| r.row.date).collect();
        assert!(dates.windows(2).all(|w| w[0] <= w[1]));
    }

    #[tokio::test]
    async fn the_next_value_has_the_shape_for_its_order() {
        let (db, _, _) = search_db().await;
        let newest = search_page(&db, None, "invoice", SearchOrder::Newest, None, 1)
            .await
            .unwrap();
        assert_eq!(
            newest.next,
            Some(SearchNext::After(SearchCursor {
                tier: 0,
                date: 30,
                id: newest.rows[0].row.id
            }))
        );
        let best = search_page(&db, None, "invoice", SearchOrder::Best, None, 1)
            .await
            .unwrap();
        assert_eq!(best.next, Some(SearchNext::Offset(1)));
        let second = search_page(&db, None, "invoice", SearchOrder::Best, best.next, 1)
            .await
            .unwrap();
        assert_eq!(second.next, Some(SearchNext::Offset(2)));
        let last = search_page(&db, None, "invoice", SearchOrder::Best, second.next, 1)
            .await
            .unwrap();
        assert_eq!(last.next, None);
    }

    #[tokio::test]
    async fn best_match_stops_at_the_cap_with_no_next_page() {
        let (db, a, _) = search_db().await;
        db.run(move |c| {
            let batch: Vec<NewMessage> = (0..520)
                .map(|i| titled(&format!("c{i}"), &["INBOX"], 1000 + i, "Capped words"))
                .collect();
            db::upsert_messages(c, a, &batch)
        })
        .await
        .unwrap();
        let mut total = 0;
        let mut pages = 0;
        let mut next = None;
        let mut paging_ended = false;
        for _page in 0..300 {
            let page = search_page(&db, None, "capped words", SearchOrder::Best, next, 200)
                .await
                .unwrap();
            total += page.rows.len();
            pages += 1;
            match page.next {
                Some(n) => next = Some(n),
                None => {
                    paging_ended = true;
                    break;
                }
            }
        }
        assert!(
            paging_ended,
            "paging never ended: the cursor does not advance"
        );
        assert_eq!(total as i64, MAX_BEST_MATCHES);
        assert_eq!(pages, 3, "200, 200 and 100: the third page has no next");
        let newest = search_page(&db, None, "capped words", SearchOrder::Newest, None, 200)
            .await
            .unwrap();
        assert!(newest.next.is_some(), "date orders go on past 500");
    }

    #[tokio::test]
    async fn a_position_for_another_order_is_refused() {
        let (db, _, _) = search_db().await;
        let after = Some(SearchNext::After(SearchCursor {
            tier: 0,
            date: 1,
            id: 1,
        }));
        let offset = Some(SearchNext::Offset(1));
        for (order, next) in [
            (SearchOrder::Best, after),
            (SearchOrder::Newest, offset),
            (SearchOrder::Oldest, offset),
            (SearchOrder::Best, Some(SearchNext::Offset(-5))),
        ] {
            let result = search_page(&db, None, "invoice", order, next, 10).await;
            let Err(Error::Other(message)) = result else {
                panic!("{order:?} {next:?}")
            };
            assert!(message.starts_with("That search position"), "{message}");
        }
    }

    #[tokio::test]
    async fn the_page_size_is_kept_between_one_and_the_maximum() {
        let (db, a, _) = search_db().await;
        db.run(move |c| {
            let batch: Vec<NewMessage> = (0..250)
                .map(|i| titled(&format!("l{i}"), &["INBOX"], 2000 + i, "Limit words"))
                .collect();
            db::upsert_messages(c, a, &batch)
        })
        .await
        .unwrap();
        let zero = search_page(&db, None, "limit words", SearchOrder::Newest, None, 0)
            .await
            .unwrap();
        assert_eq!(zero.rows.len(), 1);
        let huge = search_page(&db, None, "limit words", SearchOrder::Newest, None, 100_000)
            .await
            .unwrap();
        assert_eq!(huge.rows.len() as i64, MAX_LIMIT);
        assert!(huge.next.is_some());
    }

    #[tokio::test]
    async fn the_page_serializes_for_the_ui() {
        let (db, _, _) = search_db().await;
        let page = search_page(&db, None, "cv invoice", SearchOrder::Newest, None, 1)
            .await
            .unwrap();
        let json = serde_json::to_value(&page).unwrap();
        let row = &json["rows"][0];
        assert_eq!(
            row["subject"], "Invoice April",
            "the row fields sit beside the excerpt"
        );
        assert_eq!(row["account_email"], "a@example.com");
        assert_eq!(row["has_body"], false);
        assert!(row["excerpt"].as_str().unwrap().contains(MARK_START));
        assert_eq!(json["next"]["after"]["date"], 30);
        assert!(json["next"]["after"]["id"].is_i64());
        assert_eq!(json["next"]["after"]["tier"], 0);
        assert_eq!(row["partial"], false);
        assert_eq!(
            json["coverage"],
            serde_json::json!({"messages": 5, "with_body": 0})
        );
        assert_eq!(json["ignored"], serde_json::json!(["cv"]));
        let best = search_page(&db, None, "invoice", SearchOrder::Best, None, 1)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&best).unwrap()["next"],
            serde_json::json!({"offset": 1})
        );
        let last = search_page(&db, None, "march", SearchOrder::Best, None, 5)
            .await
            .unwrap();
        assert!(serde_json::to_value(&last).unwrap()["next"].is_null());
    }

    #[tokio::test]
    async fn special_characters_never_break_a_search() {
        let (db, _, _) = search_db().await;
        for query in [
            "\"",
            "AND",
            "NOT invoice",
            "-invoice",
            "invoice*",
            "(invoice",
            "'; DROP TABLE messages; --",
            "\u{0}",
            "invoice\u{0}march",
        ] {
            let result = search_page(&db, None, query, SearchOrder::Best, None, 10).await;
            assert!(result.is_ok(), "{query:?}");
        }
        assert_eq!(
            search(&db, None, "march", SearchOrder::Newest)
                .await
                .rows
                .len(),
            1,
            "the data is intact"
        );
    }

    #[tokio::test]
    async fn a_search_needs_no_network() {
        // `search_page` takes only the database: there is nothing to connect to.
        let (db, _, _) = search_db().await;
        assert!(
            !search(&db, None, "invoice", SearchOrder::Best)
                .await
                .rows
                .is_empty()
        );
    }

    /// Times searches on a mailbox of synthetic messages. The small run is part of the suite; the
    /// large one (20,000 messages, as the plan asks) is `--ignored` because it takes a while:
    /// `cargo test --offline --release synthetic -- --ignored --nocapture`.
    async fn timed_searches(messages: i64, with_bodies_every: i64, limit: std::time::Duration) {
        let db = Db::open_in_memory();
        let words = [
            "invoice", "meeting", "tomorrow", "project", "update", "payment", "report", "thanks",
            "schedule", "review", "travel", "budget", "contract", "holiday", "feedback", "release",
        ];
        let account = db
            .run(|c| {
                let a = db::upsert_account(c, "gmail", "me@example.com")?;
                let label = NewLabel {
                    remote_id: "INBOX".into(),
                    name: "INBOX".into(),
                    role: None,
                };
                db::sync_labels(c, a, &[label])?;
                Ok(a)
            })
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let mut seed = 7u64;
        let mut next_word = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            words[((seed >> 33) as usize) % words.len()]
        };
        for chunk in 0..(messages / 1000) {
            let batch: Vec<NewMessage> = (0..1000)
                .map(|i| {
                    let n = chunk * 1000 + i;
                    let mut m = message(&format!("m{n}"), n);
                    m.subject = Some(format!("{} {} {}", next_word(), next_word(), n));
                    m.from_name = Some(format!("Person{} Surname", n % 300));
                    m.from_addr = Some(format!("person{}@example.com", n % 300));
                    m.snippet = format!(
                        "{} {} {} {}",
                        next_word(),
                        next_word(),
                        next_word(),
                        next_word()
                    );
                    m
                })
                .collect();
            db.run(move |c| db::upsert_messages(c, account, &batch))
                .await
                .unwrap();
        }
        let ids: Vec<i64> = db
            .run(move |c| {
                let mut stmt = c.prepare("SELECT id FROM messages WHERE id % ?1 = 0")?;
                stmt.query_map([with_bodies_every], |r| r.get(0))?.collect()
            })
            .await
            .unwrap();
        for id in &ids {
            let text: String = (0..300).map(|_| next_word()).collect::<Vec<_>>().join(" ");
            let id = *id;
            db.run(move |c| {
                let body = NewBody {
                    html: None,
                    text: Some(text),
                    had_remote_content: false,
                    truncated: false,
                };
                db::save_body(c, id, &body, &[], 1)
            })
            .await
            .unwrap();
        }
        println!(
            "built {messages} messages, {} with bodies, in {:?}",
            ids.len(),
            started.elapsed()
        );
        for (query, order) in [
            ("invoice", SearchOrder::Best),
            ("invoice", SearchOrder::Newest),
            ("voic", SearchOrder::Oldest),
            ("from:person42 invoice", SearchOrder::Best),
            ("\"invoice meeting\"", SearchOrder::Best),
            ("budget holiday feedback", SearchOrder::Newest),
            ("invoice meeting", SearchOrder::Best),
            ("invoice meeting", SearchOrder::Newest),
            ("invoice meeting", SearchOrder::Oldest),
            ("budget holiday feedback travel", SearchOrder::Best),
            ("from:person42 invoice meeting", SearchOrder::Best),
            ("zzzzzz", SearchOrder::Best),
        ] {
            let t = std::time::Instant::now();
            let page = search_page(&db, None, query, order, None, 50)
                .await
                .unwrap();
            let elapsed = t.elapsed();
            println!(
                "  {query:>26} {order:?}: {} rows on the first page in {elapsed:?}",
                page.rows.len()
            );
            assert!(elapsed < limit, "{query:?} {order:?} took {elapsed:?}");
        }
    }

    #[tokio::test]
    async fn searching_two_thousand_synthetic_messages_is_fast() {
        timed_searches(2_000, 10, std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    #[ignore = "slow: 20,000 synthetic messages; run with --ignored"]
    async fn searching_twenty_thousand_synthetic_messages_is_fast() {
        timed_searches(20_000, 10, std::time::Duration::from_secs(5)).await;
    }

    // ---- full and partial matches -------------------------------------------------------------

    /// Mail like the one that showed the problem, plus mail that has only one of the words.
    async fn remittance_db() -> Db {
        let db = Db::open_in_memory();
        db.run(|c| {
            let a = db::upsert_account(c, "gmail", "me@example.com")?;
            db::sync_labels(
                c,
                a,
                &[NewLabel {
                    remote_id: "INBOX".into(),
                    name: "INBOX".into(),
                    role: None,
                }],
            )?;
            let mut phrase = titled("phrase", &["INBOX"], 10, "Your individual remittances");
            phrase.snippet = String::new();
            let mut apart = titled(
                "apart",
                &["INBOX"],
                50,
                "Remittances arrived for one individual",
            );
            apart.snippet = String::new();
            let mut only_individual = titled("only-ind", &["INBOX"], 90, "An individual account");
            only_individual.snippet = String::new();
            let mut only_remittance = titled("only-rem", &["INBOX"], 70, "Remittance report");
            only_remittance.snippet = String::new();
            db::upsert_messages(c, a, &[phrase, apart, only_individual, only_remittance])?;
            Ok(())
        })
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn individual_remitt_finds_both_words_first_and_then_either_word() {
        let db = remittance_db().await;
        let page = search_page(&db, None, "individual remitt", SearchOrder::Best, None, 50)
            .await
            .unwrap();
        let subjects = found_subjects(&page);
        assert_eq!(
            subjects[..2],
            [
                "Your individual remittances",            // the words in a row
                "Remittances arrived for one individual", // both words, apart
            ]
        );
        let mut partial = subjects[2..].to_vec();
        partial.sort();
        assert_eq!(
            partial,
            ["An individual account", "Remittance report"],
            "only some of the words"
        );
        assert_eq!(
            page.rows.iter().map(|r| r.partial).collect::<Vec<_>>(),
            [false, false, true, true]
        );
    }

    #[tokio::test]
    async fn every_word_is_highlighted_in_a_full_match_and_the_present_word_in_a_partial_one() {
        let db = remittance_db().await;
        let page = search_page(
            &db,
            None,
            "individual remitt",
            SearchOrder::Newest,
            None,
            50,
        )
        .await
        .unwrap();
        let marked = |row: &SearchRow| {
            row.excerpt
                .clone()
                .unwrap()
                .replace(MARK_START, "[")
                .replace(MARK_END, "]")
        };
        assert_eq!(
            marked(&page.rows[0]),
            "[Remitt]ances arrived for one [individual]"
        );
        assert_eq!(marked(&page.rows[1]), "Your [individual] [remitt]ances");
        assert_eq!(marked(&page.rows[2]), "An [individual] account");
        assert_eq!(marked(&page.rows[3]), "[Remitt]ance report");
    }

    #[tokio::test]
    async fn full_matches_come_first_in_every_order_and_paging_crosses_into_the_partial_ones() {
        let db = remittance_db().await;
        for order in [SearchOrder::Best, SearchOrder::Newest, SearchOrder::Oldest] {
            let everything = search_page(&db, None, "individual remitt", order, None, 50)
                .await
                .unwrap();
            assert_eq!(
                everything
                    .rows
                    .iter()
                    .map(|r| r.partial)
                    .collect::<Vec<_>>(),
                [false, false, true, true],
                "{order:?}"
            );
            assert!(everything.next.is_none());
            let mut seen = Vec::new();
            let mut next = None;
            let mut partial_flags = Vec::new();
            let mut paging_ended = false;
            for _page in 0..300 {
                let page = search_page(&db, None, "individual remitt", order, next, 1)
                    .await
                    .unwrap();
                seen.extend(page.rows.iter().map(|r| r.row.id));
                partial_flags.extend(page.rows.iter().map(|r| r.partial));
                match page.next {
                    Some(n) => next = Some(n),
                    None => {
                        paging_ended = true;
                        break;
                    }
                }
            }
            assert!(
                paging_ended,
                "paging never ended: the cursor does not advance"
            );
            let expected: Vec<i64> = everything.rows.iter().map(|r| r.row.id).collect();
            assert_eq!(seen, expected, "{order:?}: pages of one");
            assert_eq!(partial_flags, [false, false, true, true], "{order:?}");
        }
    }

    #[tokio::test]
    async fn the_cursor_carries_the_tier_across_the_boundary() {
        let db = remittance_db().await;
        let second = search_page(&db, None, "individual remitt", SearchOrder::Newest, None, 2)
            .await
            .unwrap();
        assert_eq!(second.rows.len(), 2);
        let Some(SearchNext::After(cursor)) = second.next else {
            panic!("{:?}", second.next)
        };
        assert_eq!(cursor.tier, 0, "the page ended in the full matches");
        let rest = search_page(
            &db,
            None,
            "individual remitt",
            SearchOrder::Newest,
            second.next,
            2,
        )
        .await
        .unwrap();
        assert_eq!(
            rest.rows.iter().map(|r| r.partial).collect::<Vec<_>>(),
            [true, true]
        );
        let json = serde_json::to_value(&rest).unwrap();
        assert_eq!(json["rows"][0]["partial"], true);
        assert_eq!(json["rows"][0]["subject"], "An individual account");
    }

    #[tokio::test]
    async fn one_word_never_gives_partial_matches_and_quoted_text_is_one_word() {
        let db = remittance_db().await;
        let one = search_page(&db, None, "individual", SearchOrder::Best, None, 50)
            .await
            .unwrap();
        assert!(one.rows.iter().all(|r| !r.partial));
        assert_eq!(one.rows.len(), 3);
        let quoted = search_page(
            &db,
            None,
            "\"individual remitt\"",
            SearchOrder::Best,
            None,
            50,
        )
        .await
        .unwrap();
        assert_eq!(
            found_subjects(&quoted),
            ["Your individual remittances"],
            "a quoted text must be there as written"
        );
        assert!(quoted.rows.iter().all(|r| !r.partial));
    }

    #[tokio::test]
    async fn a_filter_stays_required_when_words_are_relaxed() {
        let db = remittance_db().await;
        let page = search_page(
            &db,
            None,
            "from:nobody individual remitt",
            SearchOrder::Best,
            None,
            50,
        )
        .await
        .unwrap();
        assert!(
            page.rows.is_empty(),
            "no message is from nobody, so nothing matches"
        );
    }

    #[tokio::test]
    async fn partial_matches_count_towards_the_best_match_cap() {
        let (db, a, _) = search_db().await;
        db.run(move |c| {
            let mut batch = Vec::new();
            for i in 0..300 {
                batch.push(titled(
                    &format!("f{i}"),
                    &["INBOX"],
                    3000 + i,
                    "alpha beta words",
                ));
                batch.push(titled(
                    &format!("p{i}"),
                    &["INBOX"],
                    4000 + i,
                    "only alpha here",
                ));
            }
            db::upsert_messages(c, a, &batch)
        })
        .await
        .unwrap();
        let mut rows = Vec::new();
        let mut next = None;
        let mut paging_ended = false;
        for _page in 0..300 {
            let page = search_page(&db, None, "alpha beta", SearchOrder::Best, next, 200)
                .await
                .unwrap();
            rows.extend(page.rows.iter().map(|r| r.partial));
            match page.next {
                Some(n) => next = Some(n),
                None => {
                    paging_ended = true;
                    break;
                }
            }
        }
        assert!(
            paging_ended,
            "paging never ended: the cursor does not advance"
        );
        assert_eq!(rows.len() as i64, MAX_BEST_MATCHES);
        assert_eq!(
            rows.iter().filter(|p| !**p).count(),
            300,
            "every full match is in"
        );
        assert!(rows[..300].iter().all(|p| !*p) && rows[300..].iter().all(|p| *p));
    }

    // ---- actions (Phase 5) ------------------------------------------------------------------

    /// Account `a` with the labels actions use and Inbox messages `a5`, `a4`, `a3`.
    async fn with_action_labels() -> (Db, i64) {
        let (db, a, _) = seeded().await;
        db.run(move |c| {
            let labels: Vec<NewLabel> = ["STARRED", "UNREAD", "TRASH", "SPAM", "SENT"]
                .iter()
                .map(|id| NewLabel {
                    remote_id: id.to_string(),
                    name: id.to_string(),
                    role: None,
                })
                .collect();
            let mut all = vec![NewLabel {
                remote_id: "INBOX".into(),
                name: "INBOX".into(),
                role: None,
            }];
            all.extend(labels);
            db::sync_labels(c, a, &all)
        })
        .await
        .unwrap();
        (db, a)
    }

    #[tokio::test]
    async fn an_action_changes_the_list_at_once_and_needs_no_network() {
        let (db, _) = with_action_labels().await;
        let inbox = Folder::inbox();
        let id = id_of(&db, "a4").await;

        let row = act_on_message(&db, id, Action::Archive).await.unwrap();
        assert_eq!(row.id, id);
        let page = list_page(&db, None, &inbox, None, 10).await.unwrap();
        assert_eq!(
            subjects(&page),
            ["b6", "a5", "a3", "b2"],
            "a4 left the Inbox"
        );
        let archive = list_page(&db, None, &Folder::Archive, None, 10)
            .await
            .unwrap();
        assert_eq!(subjects(&archive), ["a4"]);

        let row = act_on_message(&db, id, Action::MoveToInbox).await.unwrap();
        assert_eq!(row.id, id);
        let page = list_page(&db, None, &inbox, None, 10).await.unwrap();
        assert_eq!(subjects(&page), ["b6", "a5", "a4", "a3", "b2"]);
        let waiting = db.run(|c| db::count_pending(c, None)).await.unwrap();
        assert_eq!(
            waiting, 0,
            "archive then move to Inbox leaves nothing to send"
        );
    }

    #[tokio::test]
    async fn every_action_leaves_the_message_in_the_state_the_plan_says() {
        let (db, _) = with_action_labels().await;
        let id = id_of(&db, "a5").await;

        let starred = act_on_message(&db, id, Action::Star).await.unwrap();
        assert!(starred.is_starred);
        let unstarred = act_on_message(&db, id, Action::Unstar).await.unwrap();
        assert!(!unstarred.is_starred);
        let unread = act_on_message(&db, id, Action::MarkUnread).await.unwrap();
        assert!(!unread.is_read);
        let read = act_on_message(&db, id, Action::MarkRead).await.unwrap();
        assert!(read.is_read);

        act_on_message(&db, id, Action::Trash).await.unwrap();
        let inbox = list_page(&db, None, &Folder::inbox(), None, 10)
            .await
            .unwrap();
        assert!(
            !subjects(&inbox).contains(&"a5"),
            "trashed: not in the Inbox"
        );
        let trash = list_page(&db, None, &Folder::Label("TRASH".into()), None, 10)
            .await
            .unwrap();
        assert_eq!(subjects(&trash), ["a5"]);
        act_on_message(&db, id, Action::Restore).await.unwrap();
        let trash = list_page(&db, None, &Folder::Label("TRASH".into()), None, 10)
            .await
            .unwrap();
        assert!(trash.rows.is_empty());
        let archive = list_page(&db, None, &Folder::Archive, None, 10)
            .await
            .unwrap();
        assert_eq!(
            subjects(&archive),
            ["a5"],
            "restored without INBOX: in Archive until Gmail says"
        );

        act_on_message(&db, id, Action::Spam).await.unwrap();
        let spam = list_page(&db, None, &Folder::Label("SPAM".into()), None, 10)
            .await
            .unwrap();
        assert_eq!(subjects(&spam), ["a5"]);
        act_on_message(&db, id, Action::NotSpam).await.unwrap();
        let inbox = list_page(&db, None, &Folder::inbox(), None, 10)
            .await
            .unwrap();
        assert!(
            subjects(&inbox).contains(&"a5"),
            "not spam: back in the Inbox"
        );
    }

    #[tokio::test]
    async fn a_message_trashed_from_sent_leaves_the_sent_list() {
        let (db, a) = with_action_labels().await;
        db.run(move |c| {
            let mut m = message("s1", 9);
            m.label_ids = vec!["SENT".into()];
            db::upsert_messages(c, a, &[m])
        })
        .await
        .unwrap();
        let sent = Folder::Label("SENT".into());
        assert_eq!(
            subjects(&list_page(&db, None, &sent, None, 10).await.unwrap()),
            ["s1"]
        );

        act_on_message(&db, id_of(&db, "s1").await, Action::Trash)
            .await
            .unwrap();

        assert!(
            list_page(&db, None, &sent, None, 10)
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        let trash = list_page(&db, None, &Folder::Label("TRASH".into()), None, 10)
            .await
            .unwrap();
        assert_eq!(subjects(&trash), ["s1"]);
    }

    #[tokio::test]
    async fn an_action_on_an_unknown_message_is_an_error_and_changes_nothing() {
        let (db, _) = with_action_labels().await;
        let result = act_on_message(&db, 9999, Action::Archive).await;
        assert!(matches!(result, Err(Error::Other(m)) if m.contains("9999")));
        assert_eq!(db.run(|c| db::count_pending(c, None)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn an_action_is_recorded_for_sending_with_its_net_change() {
        let (db, a) = with_action_labels().await;
        let id = id_of(&db, "a3").await;
        act_on_message(&db, id, Action::Star).await.unwrap();
        act_on_message(&db, id, Action::Archive).await.unwrap();

        let rows = db
            .run(move |c| db::pending_for_account(c, a))
            .await
            .unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remote_id, "a3");
        assert_eq!(rows[0].change.add, ["STARRED"]);
        assert_eq!(rows[0].change.remove, ["INBOX"]);
    }

    #[tokio::test]
    async fn the_returned_row_serializes_like_a_list_row() {
        let (db, _) = with_action_labels().await;
        let row = act_on_message(&db, id_of(&db, "a5").await, Action::Star)
            .await
            .unwrap();
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["is_starred"], true);
        assert_eq!(json["subject"], "a5");
        assert!(json["account_id"].is_i64() && json["has_body"].is_boolean());
    }

    // ---- the Starred section and the folders of an opened message (Phase 5) -----------------

    #[tokio::test]
    async fn the_starred_section_lists_starred_mail_and_the_list_below_leaves_it_out() {
        let (db, a) = with_action_labels().await;
        for remote in ["a5", "a3"] {
            act_on_message(&db, id_of(&db, remote).await, Action::Star)
                .await
                .unwrap();
        }
        let inbox = Folder::inbox();

        let section = starred_section(&db, Some(a), &inbox).await.unwrap();
        assert_eq!(
            section
                .rows
                .iter()
                .filter_map(|r| r.subject.as_deref())
                .collect::<Vec<_>>(),
            ["a5", "a3"]
        );
        assert_eq!(section.total, 2);
        let rest = list_page_by_star(&db, None, &inbox, None, 10, StarFilter::Without)
            .await
            .unwrap();
        assert_eq!(
            subjects(&rest),
            ["b6", "a4", "b2"],
            "the starred two are only in the section"
        );
        let whole = list_page(&db, None, &inbox, None, 10).await.unwrap();
        assert_eq!(whole.rows.len(), 5, "without the filter the list is whole");
    }

    #[tokio::test]
    async fn there_is_no_starred_section_in_trash_and_spam_or_when_nothing_is_starred() {
        let (db, a) = with_action_labels().await;
        let id = id_of(&db, "a5").await;
        act_on_message(&db, id, Action::Star).await.unwrap();
        act_on_message(&db, id, Action::Trash).await.unwrap();
        for label in ["TRASH", "SPAM"] {
            let section = starred_section(&db, Some(a), &Folder::Label(label.into()))
                .await
                .unwrap();
            assert_eq!(
                section,
                StarredSection {
                    rows: vec![],
                    total: 0
                },
                "{label}"
            );
        }
        let none = starred_section(&db, Some(a), &Folder::inbox())
            .await
            .unwrap();
        assert_eq!(none.total, 0);
    }

    #[tokio::test]
    async fn the_starred_section_is_capped_but_counts_them_all() {
        let (db, a) = with_action_labels().await;
        db.run(move |c| {
            let many: Vec<NewMessage> = (0..105)
                .map(|i| {
                    let mut m = message(&format!("s{i}"), 1000 + i);
                    m.is_starred = true;
                    m.label_ids = vec!["INBOX".into(), "STARRED".into()];
                    m
                })
                .collect();
            db::upsert_messages(c, a, &many)
        })
        .await
        .unwrap();

        let section = starred_section(&db, Some(a), &Folder::inbox())
            .await
            .unwrap();

        assert_eq!(
            (section.rows.len() as i64, section.total),
            (STARRED_LIMIT, 105)
        );
        assert_eq!(
            section.rows[0].subject.as_deref(),
            Some("s104"),
            "the newest first"
        );
    }

    #[tokio::test]
    async fn an_opened_message_says_which_folders_it_is_in() {
        let (db, _) = with_action_labels().await;
        let id = id_of(&db, "a4").await;
        store_body(&db, id).await;
        let opened = |db: &Db| {
            let db = db.clone();
            async move {
                open_message(
                    &db,
                    id,
                    |_| false,
                    |_| async { Err::<(), _>(Error::Offline) },
                )
                .await
                .unwrap()
            }
        };

        assert_eq!(opened(&db).await.folders, ["INBOX"]);
        act_on_message(&db, id, Action::Archive).await.unwrap();
        assert_eq!(opened(&db).await.folders, ["ARCHIVE"]);
        act_on_message(&db, id, Action::Trash).await.unwrap();
        assert_eq!(opened(&db).await.folders, ["TRASH"]);
        act_on_message(&db, id, Action::Restore).await.unwrap();
        act_on_message(&db, id, Action::Spam).await.unwrap();
        assert_eq!(opened(&db).await.folders, ["SPAM"]);
        let json = serde_json::to_value(opened(&db).await).unwrap();
        assert_eq!(json["folders"], serde_json::json!(["SPAM"]));
    }

    // ---- many messages and undo (Phase 6, part A) ---------------------------------------------

    async fn act_many(
        db: &Db,
        undo: &UndoStore,
        remote_ids: &[&'static str],
        action: Action,
    ) -> Result<Acted, Error> {
        let mut ids = Vec::new();
        for remote_id in remote_ids {
            ids.push(id_of(db, remote_id).await);
        }
        act_on_messages(db, undo, ids, action).await
    }

    async fn waiting_of(db: &Db, account: i64) -> Vec<db::PendingAction> {
        db.run(move |c| db::pending_for_account(c, account))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_action_on_many_messages_changes_all_of_them_in_one_go() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();

        let acted = act_many(&db, &undo, &["a5", "a4", "a3"], Action::Archive)
            .await
            .unwrap();

        assert_eq!(acted.rows.len(), 3);
        assert_eq!(
            acted.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            [
                id_of(&db, "a5").await,
                id_of(&db, "a4").await,
                id_of(&db, "a3").await
            ],
            "in the order asked"
        );
        let inbox = list_page(&db, Some(a), &Folder::inbox(), None, 10)
            .await
            .unwrap();
        assert!(inbox.rows.is_empty());
        let rows = waiting_of(&db, a).await;
        assert_eq!(rows.len(), 3, "one outbox row per message");
        assert!(rows.iter().all(|r| r.change.remove == ["INBOX"]));
        assert!(acted.undo.is_some());
    }

    #[tokio::test]
    async fn an_unknown_id_changes_nothing_at_all() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        let good = id_of(&db, "a5").await;

        let result = act_on_messages(&db, &undo, vec![good, 9999], Action::Archive).await;

        assert!(matches!(result, Err(Error::Other(m)) if m.contains("9999")));
        let inbox = list_page(&db, Some(a), &Folder::inbox(), None, 10)
            .await
            .unwrap();
        assert_eq!(inbox.rows.len(), 3, "a5 stayed in the Inbox");
        assert!(waiting_of(&db, a).await.is_empty());
        assert_eq!(undo.take(1, Instant::now()), None, "no token was made");
    }

    #[tokio::test]
    async fn at_most_five_hundred_messages_per_action() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        let real = id_of(&db, "a5").await;

        // 501 ids are refused before anything changes.
        let mut too_many = vec![real];
        too_many.extend(10_000..10_500);
        let result = act_on_messages(&db, &undo, too_many, Action::Archive).await;
        assert!(matches!(result, Err(Error::Other(m)) if m.contains("500")));
        assert!(waiting_of(&db, a).await.is_empty());

        // 500 are fine: the same message repeated is one change.
        let acted = act_on_messages(&db, &undo, vec![real; MAX_ACT], Action::Archive)
            .await
            .unwrap();
        assert_eq!(acted.rows.len(), 1);
    }

    #[tokio::test]
    async fn five_hundred_real_messages_change_in_one_call() {
        let db = Db::open_in_memory();
        let (account, ids) = db
            .run(|c| {
                let account = db::upsert_account(c, "gmail", "a@example.com")?;
                db::sync_labels(
                    c,
                    account,
                    &[NewLabel {
                        remote_id: "INBOX".into(),
                        name: "INBOX".into(),
                        role: Some("inbox".into()),
                    }],
                )?;
                let all: Vec<_> = (0..MAX_ACT as i64)
                    .map(|i| message(&format!("m{i}"), i + 1))
                    .collect();
                db::upsert_messages(c, account, &all)?;
                let ids = (0..MAX_ACT)
                    .map(|i| {
                        c.query_row(
                            "SELECT id FROM messages WHERE remote_id = ?1",
                            [format!("m{i}")],
                            |r| r.get(0),
                        )
                    })
                    .collect::<rusqlite::Result<Vec<i64>>>()?;
                Ok((account, ids))
            })
            .await
            .unwrap();

        let acted = act_on_messages(&db, &UndoStore::default(), ids, Action::Archive)
            .await
            .unwrap();

        assert_eq!(acted.rows.len(), MAX_ACT);
        assert_eq!(waiting_of(&db, account).await.len(), MAX_ACT);
    }

    #[tokio::test]
    async fn messages_of_two_accounts_change_together() {
        let (db, a, b) = {
            let (db, a) = with_action_labels().await;
            let b = db
                .run(|c| {
                    c.query_row(
                        "SELECT id FROM accounts WHERE email = 'b@example.com'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                })
                .await
                .unwrap();
            (db, a, b)
        };
        let undo = UndoStore::default();

        let acted = act_many(&db, &undo, &["a5", "b6", "b2"], Action::Archive)
            .await
            .unwrap();

        assert_eq!(acted.rows.len(), 3);
        assert_eq!(waiting_of(&db, a).await.len(), 1);
        assert_eq!(waiting_of(&db, b).await.len(), 2);
        assert_eq!(accounts_of(&acted.rows), [a, b]);
        let token = acted.undo.expect("something changed");

        // One undo reverses the messages of both accounts.
        undo_action(&db, &undo, token.id).await.unwrap();
        assert!(waiting_of(&db, a).await.is_empty());
        assert!(waiting_of(&db, b).await.is_empty());
    }

    #[tokio::test]
    async fn a_star_changes_only_the_messages_that_need_it() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        act_many(&db, &undo, &["a5"], Action::Star).await.unwrap();

        let acted = act_many(&db, &undo, &["a5", "a4"], Action::Star)
            .await
            .unwrap();

        assert!(acted.rows.iter().all(|r| r.is_starred));
        let rows = waiting_of(&db, a).await;
        assert_eq!(rows.len(), 2);
        // Undo of the second star reverses a4 only: a5 was starred by the first action.
        undo_action(&db, &undo, acted.undo.unwrap().id)
            .await
            .unwrap();
        let state = |remote_id: &'static str| {
            let db = db.clone();
            async move {
                let id = id_of(&db, remote_id).await;
                db.run(move |c| db::message_row(c, id))
                    .await
                    .unwrap()
                    .unwrap()
                    .is_starred
            }
        };
        assert!(state("a5").await, "still starred");
        assert!(!state("a4").await, "star undone");
    }

    #[tokio::test]
    async fn an_action_that_changes_nothing_offers_no_undo() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        act_many(&db, &undo, &["a5"], Action::Star).await.unwrap();
        let before = waiting_of(&db, a).await;

        let acted = act_many(&db, &undo, &["a5"], Action::Star).await.unwrap();

        assert!(acted.undo.is_none(), "nothing changed, nothing to undo");
        assert_eq!(acted.rows.len(), 1, "the row is still returned");
        assert_eq!(waiting_of(&db, a).await, before, "and nothing was recorded");
    }

    #[tokio::test]
    async fn trashing_an_archived_message_undoes_to_the_archive_not_the_inbox() {
        let (db, _) = with_action_labels().await;
        let undo = UndoStore::default();
        act_many(&db, &undo, &["a4"], Action::Archive)
            .await
            .unwrap();
        let trashed = act_many(&db, &undo, &["a4"], Action::Trash).await.unwrap();

        undo_action(&db, &undo, trashed.undo.unwrap().id)
            .await
            .unwrap();

        let archive = list_page(&db, None, &Folder::Archive, None, 10)
            .await
            .unwrap();
        assert_eq!(subjects(&archive), ["a4"], "it was not in the Inbox before");
    }

    #[tokio::test]
    async fn undo_brings_the_rows_back_and_cancels_the_waiting_change() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        let acted = act_many(&db, &undo, &["a5", "a4"], Action::Archive)
            .await
            .unwrap();
        assert_eq!(waiting_of(&db, a).await.len(), 2);

        let rows = undo_action(&db, &undo, acted.undo.unwrap().id)
            .await
            .unwrap();

        assert_eq!(rows.len(), 2);
        let inbox = list_page(&db, Some(a), &Folder::inbox(), None, 10)
            .await
            .unwrap();
        assert_eq!(subjects(&inbox), ["a5", "a4", "a3"]);
        assert!(
            waiting_of(&db, a).await.is_empty(),
            "nothing waits, so nothing is sent"
        );
    }

    #[tokio::test]
    async fn undo_keeps_the_changes_made_before_it() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        act_many(&db, &undo, &["a5"], Action::Archive)
            .await
            .unwrap();
        let starred = act_many(&db, &undo, &["a5"], Action::Star).await.unwrap();

        undo_action(&db, &undo, starred.undo.unwrap().id)
            .await
            .unwrap();

        let rows = waiting_of(&db, a).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].change.remove, ["INBOX"], "the archive still waits");
        assert!(rows[0].change.add.is_empty(), "the star is gone");
    }

    #[tokio::test]
    async fn an_undo_works_once_and_an_unknown_token_is_too_late() {
        let (db, _) = with_action_labels().await;
        let undo = UndoStore::default();
        let acted = act_many(&db, &undo, &["a5"], Action::Archive)
            .await
            .unwrap();
        let token = acted.undo.unwrap();

        undo_action(&db, &undo, token.id).await.unwrap();
        let again = undo_action(&db, &undo, token.id).await;
        assert!(matches!(again, Err(Error::Expired)));
        assert_eq!(again.err().map(|e| e.kind()), Some("expired"));
        assert!(matches!(
            undo_action(&db, &undo, 424_242).await,
            Err(Error::Expired)
        ));
    }

    #[tokio::test]
    async fn an_undo_after_the_change_was_just_picked_for_sending_is_sent_too() {
        let (db, a) = with_action_labels().await;
        let undo = UndoStore::default();
        let acted = act_many(&db, &undo, &["a5"], Action::Archive)
            .await
            .unwrap();
        // The 5-second mark: a sender picks the row just before the undo arrives.
        let picked = db
            .run(move |c| db::claim_pending(c, a, i64::MAX))
            .await
            .unwrap();
        assert_eq!(picked.len(), 1);

        undo_action(&db, &undo, acted.undo.unwrap().id)
            .await
            .unwrap();

        // Gmail may already have the archive, so the undo is recorded and sent.
        let rows = waiting_of(&db, a).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].change.add, ["INBOX"]);
        assert!(rows[0].change.remove.is_empty());
        let (seq, remote_id) = (picked[0].seq, picked[0].remote_id.clone());
        let finished = db
            .run(move |c| db::finish_pending(c, a, &remote_id, seq, None))
            .await
            .unwrap();
        assert!(!finished, "the row stays for the next send");
        assert_eq!(waiting_of(&db, a).await.len(), 1);
    }
}
