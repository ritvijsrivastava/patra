//! SQLite storage. The schema is the abstraction: provider code writes here, the UI reads from here.
//! All SQL in the app lives in this module.
//!
//! There are no foreign keys, on purpose (see PLAN.md, "Integrity rules"). Relations are kept
//! by the delete functions below, which remove child rows in the same transaction as their
//! parents. `PRAGMA foreign_keys` is never turned on. Do not run `DELETE` anywhere else.

use crate::search_query::MatchPlan;
use crate::text;
use log::warn;
use rusqlite::{
    Connection, OptionalExtension, Transaction, params, params_from_iter, types::Value,
};
use rusqlite_migration::{M, Migrations};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    error::Error,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

/// Key in the `sync_state` table for the mailbox-wide sync position. See PLAN.md, "`sync_state`".
/// Per-folder keys are built by the provider module that knows its folders.
pub mod key {
    /// Gmail `historyId`: the point incremental sync continues from.
    pub const HISTORY_ID: &str = "history_id";
    /// Last known number of messages in the Inbox according to the provider.
    pub const INBOX_TOTAL: &str = "inbox_total";
    /// When `INBOX_TOTAL` was read, in seconds since the Unix epoch.
    pub const INBOX_TOTAL_AT: &str = "inbox_total_at";
    /// `1` once the provider rejected the saved sign-in. Cleared by a successful sign-in.
    pub const NEEDS_LOGIN: &str = "needs_login";
}

/// Schema version 1. Add later changes as new `M::up` entries in [`migrations`]; never edit this one.
const SCHEMA_V1: &str = "
CREATE TABLE accounts (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL         -- seconds since the Unix epoch
);

CREATE TABLE labels (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL,
    remote_id TEXT NOT NULL,
    name TEXT NOT NULL,
    role TEXT,                          -- inbox, sent, trash, spam, drafts, or NULL
    UNIQUE (account_id, remote_id)
);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL,
    remote_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    subject TEXT,
    from_name TEXT,
    from_addr TEXT,
    to_addrs TEXT,                      -- raw header values for to, cc and bcc
    cc_addrs TEXT,
    bcc_addrs TEXT,
    date INTEGER NOT NULL,              -- ms since the Unix epoch
    snippet TEXT,
    is_read INTEGER NOT NULL,
    is_starred INTEGER NOT NULL,
    UNIQUE (account_id, remote_id)
);
CREATE INDEX messages_by_date ON messages (account_id, date DESC);
CREATE INDEX messages_by_thread ON messages (account_id, thread_id);

CREATE TABLE message_labels (
    message_id INTEGER NOT NULL,
    label_id INTEGER NOT NULL,
    PRIMARY KEY (message_id, label_id)
);
CREATE INDEX message_labels_by_label ON message_labels (label_id, message_id);

CREATE TABLE sync_state (
    account_id INTEGER NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (account_id, key)
);
";

/// Schema version 2: an index for lists that span accounts (the unified view sorts by date only).
const SCHEMA_V2: &str = "
CREATE INDEX messages_by_date_all ON messages (date DESC, id DESC);
";

/// Schema version 3: message bodies and attachment lists, filled when a message is opened.
/// A message has a body row once it has been opened; that row is what makes it readable offline.
const SCHEMA_V3: &str = "
CREATE TABLE message_bodies (
    message_id INTEGER PRIMARY KEY,       -- messages.id
    html TEXT,                            -- already sanitized; NULL if the message has no HTML part
    text TEXT,                            -- plain text; NULL if none
    had_remote_content INTEGER NOT NULL,  -- the sanitizer blocked remote images
    truncated INTEGER NOT NULL,           -- part of the message was left out (size or depth caps)
    fetched_at INTEGER NOT NULL           -- ms since the Unix epoch
);

CREATE TABLE attachments (
    id INTEGER PRIMARY KEY,
    message_id INTEGER NOT NULL,
    remote_part_id TEXT,                  -- provider attachment id, for a later download
    filename TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    content_id TEXT,                      -- for inline images (cid:)
    is_inline INTEGER NOT NULL
);
CREATE INDEX attachments_by_message ON attachments (message_id);
";

/// The statement that writes the header columns of the search index from `messages`. A macro so
/// the same text is used by the migration (every message) and by `index_body` (one message,
/// with ` WHERE m.id = ?1` appended). The Rust side that keeps these columns current
/// (`header_columns`) must produce the same text: sender is the name and address joined by one
/// space, recipients are the `To` and `Cc` headers joined by one space, both trimmed of spaces.
macro_rules! index_headers_sql {
    () => {
        "INSERT INTO message_search (rowid, subject, sender, recipients, attachments, snippet, body)
         SELECT m.id,
                coalesce(m.subject, ''),
                trim(coalesce(m.from_name, '') || ' ' || coalesce(m.from_addr, '')),
                trim(coalesce(m.to_addrs, '') || ' ' || coalesce(m.cc_addrs, '')),
                coalesce((SELECT group_concat(a.filename, ' ') FROM attachments a
                          WHERE a.message_id = m.id), ''),
                coalesce(m.snippet, ''),
                ''
         FROM messages m"
    };
}

/// Schema version 4: the full-text search index (Phase 4). A trigram index: every term matches
/// anywhere inside words, ignoring case and accents. Terms need at least 3 characters (the
/// search code drops shorter ones). `rowid` is `messages.id`; the text is stored in the table so
/// single columns can be updated and excerpts built from it. The header columns are filled here
/// with SQL, the body column by [`index_existing_bodies`] (it needs Rust to extract text).
const SCHEMA_V4: &str = concat!(
    "CREATE VIRTUAL TABLE message_search USING fts5(
        subject, sender, recipients, attachments, snippet, body,
        tokenize = 'trigram case_sensitive 0 remove_diacritics 1'
    );\n",
    index_headers_sql!(),
    ";"
);

/// Migration hook for V4: indexes the body of every message that was opened before the index
/// existed.
fn index_existing_bodies(tx: &Transaction) -> rusqlite_migration::HookResult {
    let mut bodies = tx.prepare("SELECT message_id, html, text FROM message_bodies")?;
    let mut rows = bodies.query([])?;
    while let Some(row) = rows.next()? {
        let (id, html, text): (i64, Option<String>, Option<String>) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        tx.execute(
            "UPDATE message_search SET body = ?1 WHERE rowid = ?2",
            params![text::indexable_body(html.as_deref(), text.as_deref()), id],
        )?;
    }
    Ok(())
}

/// Schema version 5: the outbox for mail actions (Phase 5). One row per message with the net
/// label change that Gmail has not confirmed yet. No foreign keys: rows are removed by
/// `delete_account`, `delete_messages`, `sweep_orphans`, `finish_pending` and `drop_pending`.
const SCHEMA_V5: &str = "
CREATE TABLE pending_actions (
    account_id INTEGER NOT NULL,
    remote_id TEXT NOT NULL,              -- the provider's message id
    add_labels TEXT NOT NULL,             -- JSON array of provider label ids: the net change
    remove_labels TEXT NOT NULL,
    seq INTEGER NOT NULL,                 -- bumped on every merge
    created_at INTEGER NOT NULL,          -- seconds since the Unix epoch
    attempts INTEGER NOT NULL DEFAULT 0,  -- failed sends in a row
    last_error TEXT,
    sending INTEGER NOT NULL DEFAULT 0,   -- 1 while a sender has picked the row
    PRIMARY KEY (account_id, remote_id)
);
";

/// Schema version 6: the 5-second hold before a change is sent (Phase 6, part A). `updated_at_ms`
/// is the time of the last change to the row, in milliseconds since the Unix epoch; a row is sent
/// only when it is older than the hold (`claim_pending`). Rows from version 5 get 0: they are old
/// enough to send at once.
const SCHEMA_V6: &str = "
ALTER TABLE pending_actions ADD COLUMN updated_at_ms INTEGER NOT NULL DEFAULT 0;
";

/// Schema version 7: what attachments need (Phase 6, part B). `part_id` is Gmail's `partId`, the
/// place of the part in the message tree: it finds an attachment again when its `attachmentId`
/// (`remote_part_id`) is missing or no longer works. `data` holds the bytes of an inline raster
/// image that a `cid:` reference shows in the body; it is NULL for every other attachment, which
/// is downloaded when the user saves it. One table, not two: `save_body` replaces the rows of a
/// message, and the bytes go with them. Rows from before V7 have NULL in both.
const SCHEMA_V7: &str = "
ALTER TABLE attachments ADD COLUMN part_id TEXT;
ALTER TABLE attachments ADD COLUMN data BLOB;
";

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(SCHEMA_V1),
        M::up(SCHEMA_V2),
        M::up(SCHEMA_V3),
        M::up_with_hook(SCHEMA_V4, index_existing_bodies),
        M::up(SCHEMA_V5),
        M::up(SCHEMA_V6),
        M::up(SCHEMA_V7),
    ])
}

/// Handle to the database. Cheap to clone. All access goes through one connection, which
/// matches the "one writer" rule. Readers get their own connections when the UI needs them.
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    /// Opens (or creates) the database file and brings the schema up to date.
    pub fn open(path: &Path) -> Result<Self, Box<dyn Error>> {
        Self::init(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Self {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(mut conn: Connection) -> Result<Self, Box<dyn Error>> {
        // WAL lets readers run while sync writes. NORMAL is safe with WAL and avoids an fsync per commit.
        // The bundled SQLite is compiled with foreign keys ON by default, so turn them off explicitly.
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        migrations().to_latest(&mut conn)?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    /// Runs `f` on the connection on a blocking thread, so SQLite never stalls the async runtime.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let conn = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            // A poisoned lock only means an earlier closure panicked. SQLite rolled that transaction back.
            f(&mut conn.lock().unwrap_or_else(PoisonError::into_inner))
        })
        .await
        .expect("database task panicked")
    }
}

pub struct Account {
    pub id: i64,
    pub email: String,
}

/// Position in a message list: the last row of the previous page. Lists are ordered by
/// `(date, id)` descending, so a page continues strictly after this pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub date: i64,
    pub id: i64,
}

/// One row of a message list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MessageRow {
    pub id: i64,
    pub account_id: i64,
    pub account_email: String,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_addr: Option<String>,
    pub date: i64,
    pub snippet: String,
    pub is_read: bool,
    pub is_starred: bool,
    /// The body is stored, so the message opens without a connection.
    pub has_body: bool,
}

/// How search results are ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOrder {
    /// Best match first (`bm25`, then newest first). Limited to [`MAX_BEST_MATCHES`] results.
    Best,
    Newest,
    Oldest,
}

/// The last row of a page of search results in a date order. Results come in two tiers (0: every
/// word matched, 1: only some words matched), each ordered by date, so the cursor needs the tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCursor {
    pub tier: i64,
    pub date: i64,
    pub id: i64,
}

/// Where the next page of search results starts. Date orders continue after the last row
/// (keyset, like the message list); best match continues at an offset, because a score is a
/// poor keyset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchNext {
    After(SearchCursor),
    Offset(i64),
}

/// Most results the best-match order returns in total. The UI says so when it is reached.
pub const MAX_BEST_MATCHES: i64 = 500;

/// Column weights for `bm25`, in the column order of `message_search`: subject, sender,
/// recipients, attachments, snippet, body. A match in the subject or sender outranks one in the
/// body.
const BM25_WEIGHTS: &str = "10.0, 5.0, 2.0, 3.0, 1.0, 1.0";

/// The text of a result row as the index holds it, for building the excerpt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchText {
    pub subject: String,
    pub sender: String,
    pub recipients: String,
    pub attachments: String,
    pub snippet: String,
    pub body: String,
}

/// One search result: the list row and the text that matched.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub row: MessageRow,
    pub text: SearchText,
    /// Only some of the words matched (the full matches come first).
    pub partial: bool,
}

/// A stored message header with everything the reader needs, plus the ids to fetch its body.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MessageHeader {
    pub id: i64,
    pub account_id: i64,
    pub account_email: String,
    /// The provider's id for this message.
    pub remote_id: String,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Option<String>,
    pub cc_addrs: Option<String>,
    pub bcc_addrs: Option<String>,
    pub date: i64,
    pub snippet: String,
    pub is_read: bool,
    pub is_starred: bool,
}

/// A body as the provider module hands it over. `html` is already sanitized.
pub struct NewBody {
    pub html: Option<String>,
    pub text: Option<String>,
    pub had_remote_content: bool,
    pub truncated: bool,
}

pub struct NewAttachment {
    /// Gmail's `attachmentId`.
    pub remote_part_id: Option<String>,
    /// Gmail's `partId`.
    pub part_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    /// The bytes of an inline raster image (see `SCHEMA_V7`). Not sent to the UI.
    pub data: Option<Vec<u8>>,
}

/// A stored body with its attachments.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredBody {
    pub html: Option<String>,
    pub text: Option<String>,
    pub had_remote_content: bool,
    pub truncated: bool,
    /// ms since the Unix epoch.
    pub fetched_at: i64,
    pub attachments: Vec<StoredAttachment>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredAttachment {
    /// The row id. `save_body` replaces a message's rows, so after a new save an old id is gone or
    /// (when the table was emptied) names a different attachment: a view must be read again.
    pub id: i64,
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
}

pub struct NewLabel {
    pub remote_id: String,
    pub name: String,
    pub role: Option<String>,
}

/// A message header row as the provider reports it. `label_ids` are provider ids, not local ids.
pub struct NewMessage {
    pub remote_id: String,
    pub thread_id: String,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Option<String>,
    pub cc_addrs: Option<String>,
    pub bcc_addrs: Option<String>,
    pub date: i64,
    pub snippet: String,
    pub is_read: bool,
    pub is_starred: bool,
    pub label_ids: Vec<String>,
}

/// Which stored messages a folder holds, described by label remote ids.
#[allow(clippy::enum_variant_names)] // the names read as the rule: has this label, has none of these
pub enum Membership<'a> {
    /// Carries this label.
    HasLabel(&'a str),
    /// Carries none of these labels.
    HasNoneOf(&'a [&'a str]),
    /// Carries the first label and none of the others (a mailbox folder without the messages
    /// that were trashed or marked as spam, which Gmail's own listing leaves out).
    HasLabelButNone(&'a str, &'a [&'a str]),
}

impl Membership<'_> {
    /// Whether a message with these labels is in the folder.
    pub fn matches(&self, labels: &[String]) -> bool {
        let has = |label: &str| labels.iter().any(|l| l == label);
        match self {
            Membership::HasLabel(label) => has(label),
            Membership::HasNoneOf(excluded) => !excluded.iter().any(|l| has(l)),
            Membership::HasLabelButNone(label, excluded) => {
                has(label) && !excluded.iter().any(|l| has(l))
            }
        }
    }

    /// The `WHERE` condition on `messages m` that selects the folder's messages, with its parameters.
    /// `account` limits it to one account; `None` spans all accounts (the unified view). Label
    /// remote ids such as `INBOX` are the same strings in every Gmail account.
    /// Placeholders are numbered from `?1`; the caller continues after `params.len()`.
    fn filter(&self, account: Option<i64>) -> (String, Vec<Value>) {
        let (required, excluded): (Vec<&str>, Vec<&str>) = match self {
            Membership::HasLabel(label) => (vec![*label], vec![]),
            Membership::HasNoneOf(labels) => (vec![], labels.to_vec()),
            Membership::HasLabelButNone(label, labels) => (vec![*label], labels.to_vec()),
        };
        let mut params: Vec<Value> = Vec::new();
        let mut conditions: Vec<String> = Vec::new();
        if let Some(id) = account {
            params.push(Value::Integer(id));
            conditions.push("m.account_id = ?1".to_string());
        }
        for (negate, labels) in [("", required), ("NOT ", excluded)] {
            if labels.is_empty() {
                continue;
            }
            let first = params.len() + 1;
            let marks: Vec<String> = (first..first + labels.len())
                .map(|i| format!("?{i}"))
                .collect();
            conditions.push(format!(
                "{negate}EXISTS (
                SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id
                WHERE ml.message_id = m.id AND l.remote_id IN ({}))",
                marks.join(", ")
            ));
            params.extend(labels.into_iter().map(|l| Value::Text(l.to_string())));
        }
        (conditions.join(" AND "), params)
    }
}

// ---- accounts -------------------------------------------------------------------------------

/// Creates the account, or returns the id of the existing one with this email.
/// The email is stored in lower case, so `Me@x.com` and `me@x.com` are one account.
pub fn upsert_account(conn: &Connection, provider: &str, email: &str) -> rusqlite::Result<i64> {
    let email = email.to_lowercase();
    conn.query_row(
        "INSERT INTO accounts (provider, email, created_at) VALUES (?1, ?2, unixepoch())
         ON CONFLICT (email) DO UPDATE SET provider = excluded.provider
         RETURNING id",
        params![provider, email],
        |r| r.get(0),
    )
}

/// Every account, oldest first.
pub fn list_accounts(conn: &Connection) -> rusqlite::Result<Vec<Account>> {
    let mut stmt = conn.prepare("SELECT id, email FROM accounts ORDER BY id")?;
    stmt.query_map([], |r| {
        Ok(Account {
            id: r.get(0)?,
            email: r.get(1)?,
        })
    })?
    .collect()
}

/// One account by its local id.
pub fn get_account(conn: &Connection, account_id: i64) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT id, email FROM accounts WHERE id = ?1",
        [account_id],
        |r| {
            Ok(Account {
                id: r.get(0)?,
                email: r.get(1)?,
            })
        },
    )
    .optional()
}

/// Removes the account and everything that belongs to it, in one transaction.
/// The caller also removes the keystore entry.
pub fn delete_account(conn: &mut Connection, account_id: i64) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for child in ["message_labels", "message_bodies", "attachments"] {
        tx.execute(
            &format!(
                "DELETE FROM {child} WHERE message_id IN (SELECT id FROM messages WHERE account_id = ?1)"
            ),
            [account_id],
        )?;
    }
    tx.execute(
        "DELETE FROM message_search WHERE rowid IN (SELECT id FROM messages WHERE account_id = ?1)",
        [account_id],
    )?;
    for table in ["messages", "labels", "sync_state", "pending_actions"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE account_id = ?1"),
            [account_id],
        )?;
    }
    tx.execute("DELETE FROM accounts WHERE id = ?1", [account_id])?;
    tx.commit()
}

/// Parent check for inserts. Fails with `QueryReturnedNoRows` when the account does not exist.
fn ensure_account(tx: &Transaction, account_id: i64) -> rusqlite::Result<()> {
    tx.query_row("SELECT 1 FROM accounts WHERE id = ?1", [account_id], |_| {
        Ok(())
    })
}

// ---- labels ---------------------------------------------------------------------------------

/// Makes the account's labels match `labels`: upserts those given, deletes the rest.
pub fn sync_labels(
    conn: &mut Connection,
    account_id: i64,
    labels: &[NewLabel],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    ensure_account(&tx, account_id)?;
    for l in labels {
        tx.execute(
            "INSERT INTO labels (account_id, remote_id, name, role) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (account_id, remote_id) DO UPDATE SET name = excluded.name, role = excluded.role",
            params![account_id, l.remote_id, l.name, l.role],
        )?;
    }
    let keep: HashSet<&str> = labels.iter().map(|l| l.remote_id.as_str()).collect();
    let gone: Vec<String> = {
        let mut stmt = tx.prepare("SELECT remote_id FROM labels WHERE account_id = ?1")?;
        let all = stmt.query_map([account_id], |r| r.get::<_, String>(0))?;
        all.filter(|id| id.as_ref().map_or(true, |id| !keep.contains(id.as_str())))
            .collect::<Result<_, _>>()?
    };
    delete_labels(&tx, account_id, &gone)?;
    tx.commit()
}

/// Removes labels and their message links. Runs inside the caller's transaction.
fn delete_labels(tx: &Transaction, account_id: i64, remote_ids: &[String]) -> rusqlite::Result<()> {
    for remote_id in remote_ids {
        tx.execute(
            "DELETE FROM message_labels WHERE label_id IN
               (SELECT id FROM labels WHERE account_id = ?1 AND remote_id = ?2)",
            params![account_id, remote_id],
        )?;
        tx.execute(
            "DELETE FROM labels WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
    }
    Ok(())
}

// ---- messages -------------------------------------------------------------------------------

/// Inserts or updates messages and replaces their label links, in one transaction. A message
/// with a waiting change (`pending_actions`) keeps that change on top of the labels given.
pub fn upsert_messages(
    conn: &mut Connection,
    account_id: i64,
    messages: &[NewMessage],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    ensure_account(&tx, account_id)?;
    let label_ids: HashMap<String, i64> = {
        let mut stmt = tx.prepare("SELECT remote_id, id FROM labels WHERE account_id = ?1")?;
        stmt.query_map([account_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    for m in messages {
        // A change that Gmail has not confirmed yet is applied on top of what Gmail sent, so a
        // sync cannot undo it.
        let (label_remote_ids, is_read, is_starred) =
            match pending_change(&tx, account_id, &m.remote_id)? {
                Some(change) => change.applied_to(&m.label_ids, m.is_read, m.is_starred),
                None => (m.label_ids.clone(), m.is_read, m.is_starred),
            };
        let message_id: i64 = tx.query_row(
            "INSERT INTO messages (account_id, remote_id, thread_id, subject, from_name, from_addr,
                                   to_addrs, cc_addrs, bcc_addrs, date, snippet, is_read, is_starred)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (account_id, remote_id) DO UPDATE SET
                thread_id = excluded.thread_id, subject = excluded.subject,
                from_name = excluded.from_name, from_addr = excluded.from_addr,
                to_addrs = excluded.to_addrs, cc_addrs = excluded.cc_addrs, bcc_addrs = excluded.bcc_addrs,
                date = excluded.date, snippet = excluded.snippet,
                is_read = excluded.is_read, is_starred = excluded.is_starred
             RETURNING id",
            params![
                account_id, m.remote_id, m.thread_id, m.subject, m.from_name, m.from_addr,
                m.to_addrs, m.cc_addrs, m.bcc_addrs, m.date, m.snippet, is_read, is_starred
            ],
            |r| r.get(0),
        )?;
        index_headers(&tx, message_id, &header_columns(m))?;
        tx.execute(
            "DELETE FROM message_labels WHERE message_id = ?1",
            [message_id],
        )?;
        for remote_label in &label_remote_ids {
            match label_ids.get(remote_label) {
                Some(label_id) => {
                    tx.execute(
                        "INSERT OR IGNORE INTO message_labels (message_id, label_id) VALUES (?1, ?2)",
                        [message_id, *label_id],
                    )?;
                }
                // A label created after the last label sync. The next sync picks the link up.
                None => warn!(
                    "message {} has unknown label {remote_label}, link skipped",
                    m.remote_id
                ),
            }
        }
    }
    tx.commit()
}

/// Removes messages with their label links, body, attachments, search index row and waiting
/// changes (`pending_actions`), in one transaction. Unknown ids are ignored.
pub fn delete_messages(
    conn: &mut Connection,
    account_id: i64,
    remote_ids: &[String],
) -> rusqlite::Result<()> {
    if remote_ids.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for remote_id in remote_ids {
        for child in ["message_labels", "message_bodies", "attachments"] {
            tx.execute(
                &format!(
                    "DELETE FROM {child} WHERE message_id IN
                       (SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2)"
                ),
                params![account_id, remote_id],
            )?;
        }
        tx.execute(
            "DELETE FROM message_search WHERE rowid IN
               (SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2)",
            params![account_id, remote_id],
        )?;
        tx.execute(
            "DELETE FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
    }
    tx.commit()
}

// ---- pending actions (the outbox) -----------------------------------------------------------

/// A net change to a message's labels, by provider label id. Both lists are sorted and hold no
/// duplicates, and no label is in both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelChange {
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

impl LabelChange {
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }

    /// This change followed by one more (`add` and `remove` are the new action's labels).
    ///
    /// With `cancel`, undoing a label this change had set removes it from the change: it was
    /// absent (or present) before the first action, so nothing is left to send. Star then unstar
    /// leaves an empty change. Without `cancel` (the change is being sent right now, so Gmail
    /// will have it) the undo is recorded instead, and the next send reverses it.
    pub fn then(&self, add: &[&str], remove: &[&str], cancel: bool) -> LabelChange {
        let mut adds: BTreeSet<String> = self.add.iter().cloned().collect();
        let mut removes: BTreeSet<String> = self.remove.iter().cloned().collect();
        for label in add {
            let undone = removes.remove(*label);
            if !(undone && cancel) {
                adds.insert(label.to_string());
            }
        }
        for label in remove {
            let undone = adds.remove(*label);
            if !(undone && cancel) {
                removes.insert(label.to_string());
            }
        }
        LabelChange {
            add: adds.into_iter().collect(),
            remove: removes.into_iter().collect(),
        }
    }

    /// The labels and flags a message ends up with when this change is applied to `labels`.
    /// Returns (labels, is_read, is_starred).
    pub fn applied_to(
        &self,
        labels: &[String],
        is_read: bool,
        is_starred: bool,
    ) -> (Vec<String>, bool, bool) {
        let mut result: Vec<String> = labels
            .iter()
            .filter(|l| !self.remove.contains(l))
            .cloned()
            .collect();
        for label in &self.add {
            if !result.contains(label) {
                result.push(label.clone());
            }
        }
        let (is_read, is_starred) = self.flags(is_read, is_starred);
        (result, is_read, is_starred)
    }

    /// `is_read` and `is_starred` after this change: they follow `UNREAD` and `STARRED`.
    fn flags(&self, is_read: bool, is_starred: bool) -> (bool, bool) {
        let touched = |list: &[String], label: &str| list.iter().any(|l| l == label);
        let is_read = if touched(&self.remove, "UNREAD") {
            true
        } else if touched(&self.add, "UNREAD") {
            false
        } else {
            is_read
        };
        let is_starred = if touched(&self.add, "STARRED") {
            true
        } else if touched(&self.remove, "STARRED") {
            false
        } else {
            is_starred
        };
        (is_read, is_starred)
    }
}

/// One row of `pending_actions`: a change Gmail has not confirmed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAction {
    pub account_id: i64,
    pub remote_id: String,
    pub change: LabelChange,
    /// Bumped on every merge. A send only removes the row if this is unchanged.
    pub seq: i64,
    pub created_at: i64,
    /// Failed sends in a row.
    pub attempts: i64,
    pub last_error: Option<String>,
    /// When the row was created or last merged, in milliseconds since the Unix epoch. The row is
    /// held back from sending until it is older than the undo hold.
    pub updated_at_ms: i64,
}

const PENDING_COLUMNS: &str = "account_id, remote_id, add_labels, remove_labels, seq, created_at, attempts, last_error, updated_at_ms";

fn pending_from_row(r: &rusqlite::Row) -> rusqlite::Result<PendingAction> {
    let labels = |i: usize| -> rusqlite::Result<Vec<String>> {
        let json: String = r.get(i)?;
        serde_json::from_str(&json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
        })
    };
    Ok(PendingAction {
        account_id: r.get(0)?,
        remote_id: r.get(1)?,
        change: LabelChange {
            add: labels(2)?,
            remove: labels(3)?,
        },
        seq: r.get(4)?,
        created_at: r.get(5)?,
        attempts: r.get(6)?,
        last_error: r.get(7)?,
        updated_at_ms: r.get(8)?,
    })
}

fn labels_json(labels: &[String]) -> String {
    serde_json::to_string(labels).expect("strings always serialize")
}

/// The waiting change of one message, if any.
fn pending_change(
    conn: &Connection,
    account_id: i64,
    remote_id: &str,
) -> rusqlite::Result<Option<LabelChange>> {
    Ok(conn
        .query_row(
            &format!("SELECT {PENDING_COLUMNS} FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2"),
            params![account_id, remote_id],
            pending_from_row,
        )
        .optional()?
        .map(|p| p.change))
}

/// Adds and removes label links on a message and keeps `is_read` and `is_starred` in step.
/// Labels this account does not have are skipped (the flags still follow).
fn apply_labels(
    tx: &Transaction,
    account_id: i64,
    message_id: i64,
    change: &LabelChange,
) -> rusqlite::Result<()> {
    let label_id = |remote_id: &str| -> rusqlite::Result<Option<i64>> {
        tx.query_row(
            "SELECT id FROM labels WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
            |r| r.get(0),
        )
        .optional()
    };
    for remote_id in &change.add {
        if let Some(id) = label_id(remote_id)? {
            tx.execute(
                "INSERT OR IGNORE INTO message_labels (message_id, label_id) VALUES (?1, ?2)",
                [message_id, id],
            )?;
        }
    }
    for remote_id in &change.remove {
        if let Some(id) = label_id(remote_id)? {
            tx.execute(
                "DELETE FROM message_labels WHERE message_id = ?1 AND label_id = ?2",
                [message_id, id],
            )?;
        }
    }
    let (is_read, is_starred): (bool, bool) = tx.query_row(
        "SELECT is_read, is_starred FROM messages WHERE id = ?1",
        [message_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (is_read, is_starred) = change.flags(is_read, is_starred);
    tx.execute(
        "UPDATE messages SET is_read = ?2, is_starred = ?3 WHERE id = ?1",
        params![message_id, is_read, is_starred],
    )?;
    Ok(())
}

/// Makes a message carry exactly these labels, as Gmail reported them after a change.
fn set_message_labels(
    tx: &Transaction,
    account_id: i64,
    message_id: i64,
    labels: &[String],
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM message_labels WHERE message_id = ?1",
        [message_id],
    )?;
    for remote_id in labels {
        tx.execute(
            "INSERT OR IGNORE INTO message_labels (message_id, label_id)
             SELECT ?1, id FROM labels WHERE account_id = ?2 AND remote_id = ?3",
            params![message_id, account_id, remote_id],
        )?;
    }
    let has = |label: &str| labels.iter().any(|l| l == label);
    tx.execute(
        "UPDATE messages SET is_read = ?2, is_starred = ?3 WHERE id = ?1",
        params![message_id, !has("UNREAD"), has("STARRED")],
    )?;
    Ok(())
}

/// Applies an action to one message and records it for sending, in one transaction. The
/// single-message form of [`enqueue_actions`], without its "only what really changes" filter;
/// the app calls [`enqueue_actions`]. See [`enqueue_within`] for what is recorded.
/// Fails with `QueryReturnedNoRows` when the message does not exist.
#[cfg(test)]
pub fn enqueue_action(
    conn: &mut Connection,
    message_id: i64,
    add: &[&str],
    remove: &[&str],
    now_ms: i64,
) -> rusqlite::Result<MessageRow> {
    let tx = conn.transaction()?;
    let located = locate(&tx, message_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let row = enqueue_within(&tx, message_id, &located, add, remove, now_ms)?;
    tx.commit()?;
    Ok(row)
}

/// The account and provider id of a stored message.
fn locate(tx: &Transaction, message_id: i64) -> rusqlite::Result<Option<(i64, String)>> {
    tx.query_row(
        "SELECT account_id, remote_id FROM messages WHERE id = ?1",
        [message_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Changes the labels of a message at once and merges the change into its `pending_actions` row.
///
/// The labels change locally (`message_labels`, `is_read`, `is_starred`). The change is merged
/// into the message's row: a change that undoes the waiting one removes it (the row is deleted
/// when nothing is left), unless a sender has picked the row (`sending`), in which case the undo
/// is recorded and sent. `now_ms` (milliseconds since the Unix epoch) is stored as the row's
/// `updated_at_ms` on creation and on every merge, which restarts the hold before the row is
/// sent. Returns the updated list row.
fn enqueue_within(
    tx: &Transaction,
    message_id: i64,
    located: &(i64, String),
    add: &[&str],
    remove: &[&str],
    now_ms: i64,
) -> rusqlite::Result<MessageRow> {
    let (account_id, remote_id) = (located.0, located.1.as_str());
    let action = LabelChange::default().then(add, remove, false);
    apply_labels(tx, account_id, message_id, &action)?;

    let waiting: Option<(PendingAction, bool)> = tx
        .query_row(
            &format!("SELECT {PENDING_COLUMNS}, sending FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2"),
            params![account_id, remote_id],
            |r| Ok((pending_from_row(r)?, r.get(9)?)),
        )
        .optional()?;
    let (before, sending) = match &waiting {
        Some((p, sending)) => (p.change.clone(), *sending),
        None => (LabelChange::default(), false),
    };
    let merged = before.then(add, remove, !sending);
    if merged.is_empty() {
        tx.execute(
            "DELETE FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
    } else {
        tx.execute(
            "INSERT INTO pending_actions
                (account_id, remote_id, add_labels, remove_labels, seq, created_at, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)
             ON CONFLICT (account_id, remote_id) DO UPDATE SET
                add_labels = excluded.add_labels, remove_labels = excluded.remove_labels,
                seq = seq + 1, attempts = 0, last_error = NULL,
                updated_at_ms = excluded.updated_at_ms",
            params![
                account_id,
                remote_id,
                labels_json(&merged.add),
                labels_json(&merged.remove),
                now_ms / 1000,
                now_ms
            ],
        )?;
    }
    message_row(tx, message_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// A label change for one message, by its row id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageChange {
    pub message_id: i64,
    pub change: LabelChange,
}

/// One message after [`enqueue_actions`] or [`enqueue_changes`].
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    /// The updated list row.
    pub row: MessageRow,
    /// What really changed on the message: the labels added that it did not have and the labels
    /// removed that it had. Empty when the message already was as asked (a star on a starred
    /// message). The reverse of this is the undo.
    pub made: LabelChange,
}

/// A message id that no stored message has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownMessage(pub i64);

impl LabelChange {
    /// The part of `add` and `remove` that would really change a message with these `labels` and
    /// flags: labels to add that it lacks, labels to remove that it has. `STARRED` and `UNREAD`
    /// follow the flags. Pure.
    fn really_changing(
        add: &[&str],
        remove: &[&str],
        labels: &[String],
        is_read: bool,
        is_starred: bool,
    ) -> LabelChange {
        let has = |label: &str| match label {
            "STARRED" => is_starred,
            "UNREAD" => !is_read,
            other => labels.iter().any(|l| l == other),
        };
        let pick = |wanted: &[&str], keep_if_present: bool| -> Vec<String> {
            let set: BTreeSet<&str> = wanted
                .iter()
                .copied()
                .filter(|l| has(l) == keep_if_present)
                .collect();
            set.into_iter().map(str::to_string).collect()
        };
        LabelChange {
            add: pick(add, false),
            remove: pick(remove, true),
        }
    }

    /// The change that undoes this one.
    pub fn reversed(&self) -> LabelChange {
        LabelChange {
            add: self.remove.clone(),
            remove: self.add.clone(),
        }
    }
}

/// Applies one action's label change to many messages and records each for sending, in one
/// transaction: all of them change or none does. Only what really changes is applied and
/// recorded: a message that already is as asked is left alone and has an empty `made`.
/// Duplicate ids are applied once. An unknown id changes nothing and is reported.
/// Returns the messages in the order of `ids`.
pub fn enqueue_actions(
    conn: &mut Connection,
    ids: &[i64],
    add: &[&str],
    remove: &[&str],
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Applied>, UnknownMessage>> {
    let wanted = LabelChange {
        add: add.iter().map(|s| s.to_string()).collect(),
        remove: remove.iter().map(|s| s.to_string()).collect(),
    };
    let changes: Vec<MessageChange> = ids
        .iter()
        .map(|&message_id| MessageChange {
            message_id,
            change: wanted.clone(),
        })
        .collect();
    enqueue_changes(conn, &changes, now_ms)
}

/// [`enqueue_actions`] with a label change of its own for each message (the undo of an action
/// is one). The same rules: one transaction, only what really changes, duplicates once.
pub fn enqueue_changes(
    conn: &mut Connection,
    changes: &[MessageChange],
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Applied>, UnknownMessage>> {
    let tx = conn.transaction()?;
    let mut seen = HashSet::new();
    let mut applied = Vec::with_capacity(changes.len());
    for item in changes.iter().filter(|c| seen.insert(c.message_id)) {
        let message_id = item.message_id;
        let Some(located) = locate(&tx, message_id)? else {
            return Ok(Err(UnknownMessage(message_id)));
        };
        let (is_read, is_starred): (bool, bool) = tx.query_row(
            "SELECT is_read, is_starred FROM messages WHERE id = ?1",
            [message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let labels = message_label_ids(&tx, located.0, &located.1)?.unwrap_or_default();
        let add: Vec<&str> = item.change.add.iter().map(String::as_str).collect();
        let remove: Vec<&str> = item.change.remove.iter().map(String::as_str).collect();
        let made = LabelChange::really_changing(&add, &remove, &labels, is_read, is_starred);
        let row = if made.is_empty() {
            message_row(&tx, message_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?
        } else {
            let add: Vec<&str> = made.add.iter().map(String::as_str).collect();
            let remove: Vec<&str> = made.remove.iter().map(String::as_str).collect();
            enqueue_within(&tx, message_id, &located, &add, &remove, now_ms)?
        };
        applied.push(Applied { row, made });
    }
    tx.commit()?;
    Ok(Ok(applied))
}

/// Every waiting change of the account, oldest first. The UI shows counts only; tests and
/// diagnostics read the rows.
#[allow(dead_code)]
pub fn pending_for_account(
    conn: &Connection,
    account_id: i64,
) -> rusqlite::Result<Vec<PendingAction>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PENDING_COLUMNS} FROM pending_actions WHERE account_id = ?1
         ORDER BY created_at, remote_id"
    ))?;
    stmt.query_map([account_id], pending_from_row)?.collect()
}

/// How many changes wait to be sent: for one account, or for all accounts with `None`.
pub fn count_pending(conn: &Connection, account: Option<i64>) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM pending_actions WHERE ?1 IS NULL OR account_id = ?1",
        [account],
        |r| r.get(0),
    )
}

/// How many of the account's changes a send could pick now: not being sent, and last changed at
/// or before `ready_before_ms` (see [`claim_pending`]).
pub fn count_pending_ready(
    conn: &Connection,
    account_id: i64,
    ready_before_ms: i64,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM pending_actions
         WHERE account_id = ?1 AND sending = 0 AND updated_at_ms <= ?2",
        params![account_id, ready_before_ms],
        |r| r.get(0),
    )
}

/// Picks the account's changes that no sender has picked yet and marks them as being sent.
/// Only rows last changed at or before `ready_before_ms` are picked: a younger row is still in
/// the undo hold. Pass `now_ms` minus `UNDO_HOLD` in milliseconds for a normal send and `i64::MAX` to send
/// everything (Send now). Returns the rows with the `seq` they had. Give them back with
/// [`release_pending`], [`finish_pending`], [`fail_pending`] or [`drop_pending`].
pub fn claim_pending(
    conn: &mut Connection,
    account_id: i64,
    ready_before_ms: i64,
) -> rusqlite::Result<Vec<PendingAction>> {
    let tx = conn.transaction()?;
    let rows = {
        let mut stmt = tx.prepare(&format!(
            "SELECT {PENDING_COLUMNS} FROM pending_actions
             WHERE account_id = ?1 AND sending = 0 AND updated_at_ms <= ?2
             ORDER BY created_at, remote_id"
        ))?;
        stmt.query_map(params![account_id, ready_before_ms], pending_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    tx.execute(
        "UPDATE pending_actions SET sending = 1
         WHERE account_id = ?1 AND sending = 0 AND updated_at_ms <= ?2",
        params![account_id, ready_before_ms],
    )?;
    tx.commit()?;
    Ok(rows)
}

/// Gives picked changes back without counting a failure (for example: offline).
pub fn release_pending(
    conn: &mut Connection,
    account_id: i64,
    remote_ids: &[String],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for remote_id in remote_ids {
        tx.execute(
            "UPDATE pending_actions SET sending = 0 WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
    }
    tx.commit()
}

/// Gives every picked change back. Run at start: a sender that died left its picks marked.
pub fn release_all_pending(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE pending_actions SET sending = 0 WHERE sending = 1",
        [],
    )?;
    Ok(())
}

/// Records that a send of this message's change failed: counts it, keeps the reason and gives the
/// row back. Returns the failed sends in a row.
pub fn fail_pending(
    conn: &Connection,
    account_id: i64,
    remote_id: &str,
    error: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "UPDATE pending_actions SET attempts = attempts + 1, last_error = ?3, sending = 0
         WHERE account_id = ?1 AND remote_id = ?2
         RETURNING attempts",
        params![account_id, remote_id, error],
        |r| r.get(0),
    )
    .optional()
    .map(|attempts| attempts.unwrap_or(0))
}

/// Gmail accepted the change that had `seq` when it was picked.
///
/// - `seq` unchanged: the row is deleted.
/// - `seq` changed (the user acted again meanwhile): the row stays, no longer marked as being sent,
///   and will be sent again. Repeating a label change is harmless.
///
/// `labels` are the labels Gmail reports for the message after a single `modify`, `trash` or
/// `untrash`; they replace the local ones, with any change still waiting applied on top. A batch
/// answers with nothing, so pass `None`: the labels set at click time stand.
/// Returns whether the row was deleted.
pub fn finish_pending(
    conn: &mut Connection,
    account_id: i64,
    remote_id: &str,
    seq: i64,
    labels: Option<&[String]>,
) -> rusqlite::Result<bool> {
    let tx = conn.transaction()?;
    let row = tx
        .query_row(
            &format!("SELECT {PENDING_COLUMNS} FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2"),
            params![account_id, remote_id],
            pending_from_row,
        )
        .optional()?;
    let Some(row) = row else {
        return Ok(false);
    };
    let done = row.seq == seq;
    if done {
        tx.execute(
            "DELETE FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2 AND seq = ?3",
            params![account_id, remote_id, seq],
        )?;
    } else {
        tx.execute(
            "UPDATE pending_actions SET sending = 0, attempts = 0, last_error = NULL
             WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
    }
    if let Some(labels) = labels {
        let message_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                params![account_id, remote_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(message_id) = message_id {
            set_message_labels(&tx, account_id, message_id, labels)?;
            if !done {
                apply_labels(&tx, account_id, message_id, &row.change)?;
            }
        }
    }
    tx.commit()?;
    Ok(done)
}

/// Removes a waiting change without sending it (Gmail no longer has the message, or the change
/// failed too often). The local labels stay as they are: the caller fetches the message again to
/// show Gmail's real ones.
pub fn drop_pending(conn: &Connection, account_id: i64, remote_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM pending_actions WHERE account_id = ?1 AND remote_id = ?2",
        params![account_id, remote_id],
    )?;
    Ok(())
}

/// Which of `remote_ids` are already stored.
pub fn stored_remote_ids(
    conn: &Connection,
    account_id: i64,
    remote_ids: &[String],
) -> rusqlite::Result<HashSet<String>> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM messages WHERE account_id = ?1 AND remote_id = ?2")?;
    let mut found = HashSet::new();
    for id in remote_ids {
        if stmt.exists(params![account_id, id])? {
            found.insert(id.clone());
        }
    }
    Ok(found)
}

/// Every stored message id of the account.
pub fn all_remote_ids(conn: &Connection, account_id: i64) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT remote_id FROM messages WHERE account_id = ?1")?;
    stmt.query_map([account_id], |r| r.get(0))?.collect()
}

/// Remote ids of the stored messages that are in the folder.
pub fn folder_remote_ids(
    conn: &Connection,
    account_id: i64,
    folder: &Membership,
) -> rusqlite::Result<HashSet<String>> {
    let (filter, params) = folder.filter(Some(account_id));
    let mut stmt = conn.prepare(&format!(
        "SELECT m.remote_id FROM messages m WHERE {filter}"
    ))?;
    stmt.query_map(params_from_iter(params), |r| r.get(0))?
        .collect()
}

/// The labels (provider ids) a stored message carries, or `None` when it is not stored.
pub fn message_label_ids(
    conn: &Connection,
    account_id: i64,
    remote_id: &str,
) -> rusqlite::Result<Option<Vec<String>>> {
    let message: Option<i64> = conn
        .query_row(
            "SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(message) = message else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT l.remote_id FROM message_labels ml JOIN labels l ON l.id = ml.label_id
         WHERE ml.message_id = ?1 ORDER BY l.remote_id",
    )?;
    let labels = stmt
        .query_map([message], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(Some(labels))
}

/// How many stored messages are in the folder.
pub fn count_folder(
    conn: &Connection,
    account_id: i64,
    folder: &Membership,
) -> rusqlite::Result<i64> {
    let (filter, params) = folder.filter(Some(account_id));
    conn.query_row(
        &format!("SELECT count(*) FROM messages m WHERE {filter}"),
        params_from_iter(params),
        |r| r.get(0),
    )
}

/// Which messages a list keeps, by star.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StarFilter {
    All,
    /// Only starred messages.
    Only,
    /// Everything except starred messages (the Starred section shows those).
    Without,
}

/// The columns of a list row, in the order [`row_from`] reads them.
const ROW_COLUMNS: &str = "m.id, m.account_id, a.email, m.subject, m.from_name, m.from_addr,
                m.date, m.snippet, m.is_read, m.is_starred, b.message_id IS NOT NULL";
const ROW_TABLES: &str = "messages m JOIN accounts a ON a.id = m.account_id
              LEFT JOIN message_bodies b ON b.message_id = m.id";

fn row_from(r: &rusqlite::Row) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        account_id: r.get(1)?,
        account_email: r.get(2)?,
        subject: r.get(3)?,
        from_name: r.get(4)?,
        from_addr: r.get(5)?,
        date: r.get(6)?,
        snippet: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        is_read: r.get(8)?,
        is_starred: r.get(9)?,
        has_body: r.get(10)?,
    })
}

/// One list row by message id, or `None` when there is no such message.
pub fn message_row(conn: &Connection, message_id: i64) -> rusqlite::Result<Option<MessageRow>> {
    conn.query_row(
        &format!("SELECT {ROW_COLUMNS} FROM {ROW_TABLES} WHERE m.id = ?1"),
        [message_id],
        row_from,
    )
    .optional()
}

/// One page of messages in the folder, newest first. `account` limits the list to one account;
/// `None` merges all accounts. `after` is the last row of the previous page (keyset paging,
/// so the pages stay stable while a sync inserts rows). The short form of
/// [`list_messages_by_star`] without a star filter; the app calls that one.
#[cfg(test)]
pub fn list_messages(
    conn: &Connection,
    account: Option<i64>,
    folder: &Membership,
    after: Option<Cursor>,
    limit: i64,
) -> rusqlite::Result<Vec<MessageRow>> {
    list_messages_by_star(conn, account, folder, after, limit, StarFilter::All)
}

/// [`list_messages`] with a filter on the star. The paging cursor does not depend on the filter.
pub fn list_messages_by_star(
    conn: &Connection,
    account: Option<i64>,
    folder: &Membership,
    after: Option<Cursor>,
    limit: i64,
    star: StarFilter,
) -> rusqlite::Result<Vec<MessageRow>> {
    let (filter, mut params) = folder.filter(account);
    let mut sql = format!("SELECT {ROW_COLUMNS} FROM {ROW_TABLES} WHERE {filter}");
    match star {
        StarFilter::All => {}
        StarFilter::Only => sql.push_str(" AND m.is_starred = 1"),
        StarFilter::Without => sql.push_str(" AND m.is_starred = 0"),
    }
    if let Some(c) = after {
        let n = params.len();
        sql.push_str(&format!(
            " AND (m.date < ?{} OR (m.date = ?{} AND m.id < ?{}))",
            n + 1,
            n + 1,
            n + 2
        ));
        params.push(Value::Integer(c.date));
        params.push(Value::Integer(c.id));
    }
    sql.push_str(&format!(
        " ORDER BY m.date DESC, m.id DESC LIMIT ?{}",
        params.len() + 1
    ));
    params.push(Value::Integer(limit));
    let mut stmt = conn.prepare(&sql)?;
    stmt.query_map(params_from_iter(params), row_from)?
        .collect()
}

/// The starred messages of the folder for the Starred section: the newest `limit`, and how many
/// there are in all.
pub fn list_starred(
    conn: &Connection,
    account: Option<i64>,
    folder: &Membership,
    limit: i64,
) -> rusqlite::Result<(Vec<MessageRow>, i64)> {
    let rows = list_messages_by_star(conn, account, folder, None, limit, StarFilter::Only)?;
    let (filter, params) = folder.filter(account);
    let total = conn.query_row(
        &format!("SELECT count(*) FROM messages m WHERE {filter} AND m.is_starred = 1"),
        params_from_iter(params),
        |r| r.get(0),
    )?;
    Ok((rows, total))
}

/// One stored message header, or `None` when there is no such message.
pub fn get_message_header(
    conn: &Connection,
    message_id: i64,
) -> rusqlite::Result<Option<MessageHeader>> {
    conn.query_row(
        "SELECT m.id, m.account_id, a.email, m.remote_id, m.subject, m.from_name, m.from_addr,
                m.to_addrs, m.cc_addrs, m.bcc_addrs, m.date, m.snippet, m.is_read, m.is_starred
         FROM messages m JOIN accounts a ON a.id = m.account_id
         WHERE m.id = ?1",
        [message_id],
        |r| {
            Ok(MessageHeader {
                id: r.get(0)?,
                account_id: r.get(1)?,
                account_email: r.get(2)?,
                remote_id: r.get(3)?,
                subject: r.get(4)?,
                from_name: r.get(5)?,
                from_addr: r.get(6)?,
                to_addrs: r.get(7)?,
                cc_addrs: r.get(8)?,
                bcc_addrs: r.get(9)?,
                date: r.get(10)?,
                snippet: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
                is_read: r.get(12)?,
                is_starred: r.get(13)?,
            })
        },
    )
    .optional()
}

// ---- bodies ---------------------------------------------------------------------------------

/// Stores the body and attachment list of a message, replacing any earlier ones, in one
/// transaction. Fails with `QueryReturnedNoRows` when the message no longer exists (it was
/// deleted by a sync while its body was downloading).
pub fn save_body(
    conn: &mut Connection,
    message_id: i64,
    body: &NewBody,
    attachments: &[NewAttachment],
    fetched_at: i64,
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.query_row("SELECT 1 FROM messages WHERE id = ?1", [message_id], |_| {
        Ok(())
    })?;
    tx.execute(
        "INSERT INTO message_bodies (message_id, html, text, had_remote_content, truncated, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (message_id) DO UPDATE SET
            html = excluded.html, text = excluded.text,
            had_remote_content = excluded.had_remote_content,
            truncated = excluded.truncated, fetched_at = excluded.fetched_at",
        params![
            message_id,
            body.html,
            body.text,
            body.had_remote_content,
            body.truncated,
            fetched_at
        ],
    )?;
    tx.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        [message_id],
    )?;
    for a in attachments {
        tx.execute(
            "INSERT INTO attachments (message_id, remote_part_id, part_id, filename, mime_type,
                                      size, content_id, is_inline, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                message_id,
                a.remote_part_id,
                a.part_id,
                a.filename,
                a.mime_type,
                a.size,
                a.content_id,
                a.is_inline,
                a.data
            ],
        )?;
    }
    let names: Vec<&str> = attachments.iter().map(|a| a.filename.as_str()).collect();
    index_body(
        &tx,
        message_id,
        &text::indexable_body(body.html.as_deref(), body.text.as_deref()),
        &names.join(" "),
    )?;
    tx.commit()
}

/// The stored body of a message with its attachments, or `None` when it was never opened.
pub fn get_body(conn: &Connection, message_id: i64) -> rusqlite::Result<Option<StoredBody>> {
    let stored = conn
        .query_row(
            "SELECT html, text, had_remote_content, truncated, fetched_at
             FROM message_bodies WHERE message_id = ?1",
            [message_id],
            |r| {
                Ok(StoredBody {
                    html: r.get(0)?,
                    text: r.get(1)?,
                    had_remote_content: r.get(2)?,
                    truncated: r.get(3)?,
                    fetched_at: r.get(4)?,
                    attachments: Vec::new(),
                })
            },
        )
        .optional()?;
    let Some(mut body) = stored else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT id, filename, mime_type, size, content_id, is_inline
         FROM attachments WHERE message_id = ?1 ORDER BY id",
    )?;
    body.attachments = stmt
        .query_map([message_id], |r| {
            Ok(StoredAttachment {
                id: r.get(0)?,
                filename: r.get(1)?,
                mime_type: r.get(2)?,
                size: r.get(3)?,
                content_id: r.get(4)?,
                is_inline: r.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Some(body))
}

/// An attachment with what is needed to download it again from the provider. Never carries the
/// stored bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    pub id: i64,
    pub message_id: i64,
    pub account_id: i64,
    /// The provider's id of the message the attachment belongs to.
    pub message_remote_id: String,
    /// Gmail's `attachmentId`, if the part has one.
    pub remote_part_id: Option<String>,
    /// Gmail's `partId`. `None` for rows saved before schema V7.
    pub part_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
}

const ATTACHMENT_REF_COLUMNS: &str =
    "a.id, a.message_id, m.account_id, m.remote_id, a.remote_part_id, a.part_id,
     a.filename, a.mime_type, a.size, a.content_id, a.is_inline";

fn attachment_ref_from_row(r: &rusqlite::Row) -> rusqlite::Result<AttachmentRef> {
    Ok(AttachmentRef {
        id: r.get(0)?,
        message_id: r.get(1)?,
        account_id: r.get(2)?,
        message_remote_id: r.get(3)?,
        remote_part_id: r.get(4)?,
        part_id: r.get(5)?,
        filename: r.get(6)?,
        mime_type: r.get(7)?,
        size: r.get(8)?,
        content_id: r.get(9)?,
        is_inline: r.get(10)?,
    })
}

/// One attachment by row id, or `None` when it is gone (the message was deleted, or its body was
/// saved again and the rows got new ids).
pub fn get_attachment(conn: &Connection, id: i64) -> rusqlite::Result<Option<AttachmentRef>> {
    conn.query_row(
        &format!(
            "SELECT {ATTACHMENT_REF_COLUMNS}
             FROM attachments a JOIN messages m ON m.id = a.message_id WHERE a.id = ?1"
        ),
        [id],
        attachment_ref_from_row,
    )
    .optional()
}

/// Every attachment of a message, in the order they were listed. Empty when the message has no
/// stored body.
pub fn list_attachments(
    conn: &Connection,
    message_id: i64,
) -> rusqlite::Result<Vec<AttachmentRef>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ATTACHMENT_REF_COLUMNS}
         FROM attachments a JOIN messages m ON m.id = a.message_id
         WHERE a.message_id = ?1 ORDER BY a.id"
    ))?;
    stmt.query_map([message_id], attachment_ref_from_row)?
        .collect()
}

/// Whether a stored body is older than the inline images and should be downloaded once more
/// when the message is opened online: it lists an image with a Content-ID (a `cid:` picture
/// may be in the message) that has no `part_id`, which every body saved since schema V7 has.
/// After the new download the `part_id` is there, so this is true only once.
pub fn needs_inline_refresh(conn: &Connection, message_id: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM attachments
            WHERE message_id = ?1 AND part_id IS NULL AND content_id IS NOT NULL
              AND lower(mime_type) IN ('image/png', 'image/jpeg', 'image/gif', 'image/webp'))",
        [message_id],
        |r| r.get(0),
    )
}

/// The bytes of an inline image a `cid:` reference can name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// `Content-ID` without the angle brackets.
    pub content_id: String,
    pub data: Vec<u8>,
}

/// The inline images stored for a message. This is the only read of `attachments.data`.
pub fn inline_images(conn: &Connection, message_id: i64) -> rusqlite::Result<Vec<InlineImage>> {
    let mut stmt = conn.prepare(
        "SELECT content_id, data FROM attachments
         WHERE message_id = ?1 AND content_id IS NOT NULL AND data IS NOT NULL ORDER BY id",
    )?;
    stmt.query_map([message_id], |r| {
        Ok(InlineImage {
            content_id: r.get(0)?,
            data: r.get(1)?,
        })
    })?
    .collect()
}

/// One page of messages found by the plan (see `search_query::MatchPlan`), in the folder and
/// account scope, in the given order.
///
/// Results come in two tiers: the messages with every word first, then (when the plan has a
/// partial tier) the ones with only some of the words. Within a tier:
/// - newest and oldest order by date, id, and continue after `SearchNext::After`;
/// - best match orders by `bm25` (a message that has the words in a row ranks above one that has
///   them apart), then newest first, and continues at `SearchNext::Offset`.
///
/// `next` must fit the order, and `limit` is the page size; one extra row is read so the caller
/// can tell whether there is a next page. Best match never goes past [`MAX_BEST_MATCHES`] results
/// in total, partial matches included.
pub fn search_messages(
    conn: &Connection,
    account: Option<i64>,
    folder: &Membership,
    plan: &MatchPlan,
    order: SearchOrder,
    next: Option<SearchNext>,
    limit: i64,
) -> rusqlite::Result<Vec<SearchHit>> {
    let (filter, mut params) = folder.filter(account);
    let match_at = params.len() + 1;
    params.push(Value::Text(plan.retrieve().to_string()));
    // 0 for a message that has every word, 1 for one that has only some. The whole-text query is
    // run once as a sub-select; without a partial tier every found message is a full match.
    let tier = if plan.has_partial_tier() {
        params.push(Value::Text(plan.all.clone()));
        format!(
            "CASE WHEN message_search.rowid IN
                (SELECT rowid FROM message_search WHERE message_search MATCH ?{}) THEN 0 ELSE 1 END",
            match_at + 1
        )
    } else {
        "0".to_string()
    };
    // `ORDER BY 0` would mean "the 0th column", so without a partial tier the tier is left out.
    let tier_first = if plan.has_partial_tier() {
        format!("{tier}, ")
    } else {
        String::new()
    };
    let mut sql = format!(
        "SELECT m.id, m.account_id, a.email, m.subject, m.from_name, m.from_addr,
                m.date, m.snippet, m.is_read, m.is_starred, b.message_id IS NOT NULL,
                message_search.subject, message_search.sender, message_search.recipients,
                message_search.attachments, message_search.snippet, message_search.body,
                {tier}
         FROM message_search
              JOIN messages m ON m.id = message_search.rowid
              JOIN accounts a ON a.id = m.account_id
              LEFT JOIN message_bodies b ON b.message_id = m.id
         WHERE {filter} AND message_search MATCH ?{match_at}"
    );
    match (order, next) {
        (SearchOrder::Best, next) => {
            let offset = match next {
                None => 0,
                Some(SearchNext::Offset(offset)) if offset >= 0 => offset,
                Some(_) => {
                    return Err(rusqlite::Error::InvalidParameterName(
                        "search position".into(),
                    ));
                }
            };
            let room = (MAX_BEST_MATCHES - offset).min(limit + 1);
            if room <= 0 {
                return Ok(Vec::new());
            }
            sql.push_str(&format!(
                " ORDER BY {tier_first}bm25(message_search, {BM25_WEIGHTS}), m.date DESC, m.id DESC
                  LIMIT ?{} OFFSET ?{}",
                params.len() + 1,
                params.len() + 2
            ));
            params.push(Value::Integer(room));
            params.push(Value::Integer(offset));
        }
        (date_order, next) => {
            let (compare, direction) = match date_order {
                SearchOrder::Newest => ("<", "DESC"),
                _ => (">", "ASC"),
            };
            match next {
                None => {}
                Some(SearchNext::After(cursor)) => {
                    let n = params.len();
                    sql.push_str(&format!(
                        " AND ({tier} > ?{t} OR ({tier} = ?{t}
                                AND (m.date {compare} ?{d} OR (m.date = ?{d} AND m.id {compare} ?{i}))))",
                        t = n + 1,
                        d = n + 2,
                        i = n + 3
                    ));
                    params.push(Value::Integer(cursor.tier));
                    params.push(Value::Integer(cursor.date));
                    params.push(Value::Integer(cursor.id));
                }
                Some(SearchNext::Offset(_)) => {
                    return Err(rusqlite::Error::InvalidParameterName(
                        "search position".into(),
                    ));
                }
            }
            sql.push_str(&format!(
                " ORDER BY {tier_first}m.date {direction}, m.id {direction} LIMIT ?{}",
                params.len() + 1
            ));
            params.push(Value::Integer(limit + 1));
        }
    }
    let mut stmt = conn.prepare(&sql)?;
    stmt.query_map(params_from_iter(params), |r| {
        let text = |i: usize| -> rusqlite::Result<String> {
            Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default())
        };
        Ok(SearchHit {
            row: MessageRow {
                id: r.get(0)?,
                account_id: r.get(1)?,
                account_email: r.get(2)?,
                subject: r.get(3)?,
                from_name: r.get(4)?,
                from_addr: r.get(5)?,
                date: r.get(6)?,
                snippet: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                is_read: r.get(8)?,
                is_starred: r.get(9)?,
                has_body: r.get(10)?,
            },
            text: SearchText {
                subject: text(11)?,
                sender: text(12)?,
                recipients: text(13)?,
                attachments: text(14)?,
                snippet: text(15)?,
                body: text(16)?,
            },
            partial: r.get::<_, i64>(17)? != 0,
        })
    })?
    .collect()
}

/// How many messages are in the search scope, and how many of them have a stored body (so their
/// full text is searchable).
pub fn search_coverage(
    conn: &Connection,
    account: Option<i64>,
    folder: &Membership,
) -> rusqlite::Result<(i64, i64)> {
    let (filter, params) = folder.filter(account);
    conn.query_row(
        &format!(
            "SELECT count(*), count(b.message_id)
             FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
             WHERE {filter}"
        ),
        params_from_iter(params),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

pub fn count_messages(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM messages WHERE account_id = ?1",
        [account_id],
        |r| r.get(0),
    )
}

/// Deletes rows whose message or label no longer exists: label links, bodies, attachments,
/// search index rows and waiting changes.
/// Returns how many it removed. Anything above zero means a delete path skipped its cleanup,
/// which is a bug.
pub fn sweep_orphans(conn: &Connection) -> rusqlite::Result<usize> {
    let mut removed = conn.execute(
        "DELETE FROM message_labels
         WHERE message_id NOT IN (SELECT id FROM messages) OR label_id NOT IN (SELECT id FROM labels)",
        [],
    )?;
    for child in ["message_bodies", "attachments"] {
        removed += conn.execute(
            &format!("DELETE FROM {child} WHERE message_id NOT IN (SELECT id FROM messages)"),
            [],
        )?;
    }
    removed += conn.execute(
        "DELETE FROM message_search WHERE rowid NOT IN (SELECT id FROM messages)",
        [],
    )?;
    removed += conn.execute(
        "DELETE FROM pending_actions WHERE NOT EXISTS
           (SELECT 1 FROM messages m
            WHERE m.account_id = pending_actions.account_id AND m.remote_id = pending_actions.remote_id)",
        [],
    )?;
    Ok(removed)
}

// ---- search index ---------------------------------------------------------------------------

/// The header columns of one message in the search index.
#[derive(Debug, PartialEq, Eq)]
struct HeaderColumns {
    subject: String,
    sender: String,
    recipients: String,
    snippet: String,
}

/// The two strings joined by one space, with spaces trimmed from both ends. Matches the SQL in
/// [`index_headers_sql`].
fn join_trimmed(first: Option<&str>, second: Option<&str>) -> String {
    format!("{} {}", first.unwrap_or(""), second.unwrap_or(""))
        .trim_matches(' ')
        .to_string()
}

fn header_columns(m: &NewMessage) -> HeaderColumns {
    HeaderColumns {
        subject: m.subject.clone().unwrap_or_default(),
        sender: join_trimmed(m.from_name.as_deref(), m.from_addr.as_deref()),
        recipients: join_trimmed(m.to_addrs.as_deref(), m.cc_addrs.as_deref()),
        snippet: m.snippet.clone(),
    }
}

/// Makes the header columns of a message's index row equal to `columns`. Inserts the row when
/// there is none. Does nothing when the row already has these values: an update re-indexes the
/// whole row, body included, and sync often rewrites messages whose text did not change (a flag
/// changed).
fn index_headers(
    tx: &Transaction,
    message_id: i64,
    columns: &HeaderColumns,
) -> rusqlite::Result<()> {
    let stored = tx
        .query_row(
            "SELECT subject, sender, recipients, snippet FROM message_search WHERE rowid = ?1",
            [message_id],
            |r| {
                Ok(HeaderColumns {
                    subject: r.get(0)?,
                    sender: r.get(1)?,
                    recipients: r.get(2)?,
                    snippet: r.get(3)?,
                })
            },
        )
        .optional()?;
    match stored {
        Some(old) if old == *columns => Ok(()),
        Some(_) => tx
            .execute(
                "UPDATE message_search SET subject = ?1, sender = ?2, recipients = ?3, snippet = ?4
                 WHERE rowid = ?5",
                params![
                    columns.subject,
                    columns.sender,
                    columns.recipients,
                    columns.snippet,
                    message_id
                ],
            )
            .map(drop),
        None => tx
            .execute(
                "INSERT INTO message_search (rowid, subject, sender, recipients, attachments, snippet, body)
                 VALUES (?1, ?2, ?3, ?4, '', ?5, '')",
                params![
                    message_id,
                    columns.subject,
                    columns.sender,
                    columns.recipients,
                    columns.snippet
                ],
            )
            .map(drop),
    }
}

/// Sets the body text and attachment names of a message's index row. If the row is missing (the
/// index was not filled for this message) it is created from the `messages` row first.
fn index_body(
    tx: &Transaction,
    message_id: i64,
    body: &str,
    attachment_names: &str,
) -> rusqlite::Result<()> {
    let update = "UPDATE message_search SET body = ?1, attachments = ?2 WHERE rowid = ?3";
    let params = params![body, attachment_names, message_id];
    if tx.execute(update, params)? == 0 {
        tx.execute(
            concat!(index_headers_sql!(), " WHERE m.id = ?1"),
            [message_id],
        )?;
        tx.execute(update, params)?;
    }
    Ok(())
}

// ---- sync_state -----------------------------------------------------------------------------

pub fn get_state(
    conn: &Connection,
    account_id: i64,
    key: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM sync_state WHERE account_id = ?1 AND key = ?2",
        params![account_id, key],
        |r| r.get(0),
    )
    .optional()
}

pub fn set_state(
    conn: &Connection,
    account_id: i64,
    key: &str,
    value: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sync_state (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id, key) DO UPDATE SET value = excluded.value",
        params![account_id, key, value],
    )?;
    Ok(())
}

pub fn delete_state(conn: &Connection, account_id: i64, key: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM sync_state WHERE account_id = ?1 AND key = ?2",
        params![account_id, key],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_latest(&mut conn).unwrap();
        conn
    }

    fn label(remote_id: &str) -> NewLabel {
        NewLabel {
            remote_id: remote_id.into(),
            name: remote_id.into(),
            role: None,
        }
    }

    fn message(remote_id: &str, labels: &[&str]) -> NewMessage {
        NewMessage {
            remote_id: remote_id.into(),
            thread_id: "t".into(),
            subject: Some("hi".into()),
            from_name: None,
            from_addr: Some("a@example.com".into()),
            to_addrs: None,
            cc_addrs: Some("c@example.com".into()),
            bcc_addrs: None,
            date: 1,
            snippet: String::new(),
            is_read: false,
            is_starred: false,
            label_ids: labels.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    /// An account with labels INBOX and STARRED and messages m1 (both labels) and m2 (INBOX).
    fn seeded() -> (Connection, i64) {
        let mut conn = memory();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX"), label("STARRED")]).unwrap();
        upsert_messages(
            &mut conn,
            account,
            &[
                message("m1", &["INBOX", "STARRED"]),
                message("m2", &["INBOX"]),
            ],
        )
        .unwrap();
        (conn, account)
    }

    #[test]
    fn migrations_are_valid() {
        migrations().validate().unwrap();
    }

    #[test]
    fn foreign_keys_stay_off() {
        let db = Db::open_in_memory();
        let on: i64 =
            db.0.lock()
                .unwrap()
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
        assert_eq!(on, 0);
    }

    #[test]
    fn upsert_account_is_idempotent() {
        let conn = memory();
        let a = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        assert_eq!(upsert_account(&conn, "gmail", "me@example.com").unwrap(), a);
        assert_eq!(
            get_account(&conn, a).unwrap().unwrap().email,
            "me@example.com"
        );
        assert!(get_account(&conn, a + 1).unwrap().is_none());
    }

    #[test]
    fn emails_differing_only_in_case_are_one_account() {
        let conn = memory();
        let a = upsert_account(&conn, "gmail", "Me@Example.com").unwrap();
        assert_eq!(upsert_account(&conn, "gmail", "me@example.com").unwrap(), a);
        let accounts = list_accounts(&conn).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "me@example.com");
    }

    #[test]
    fn accounts_are_listed_oldest_first() {
        let conn = memory();
        let a = upsert_account(&conn, "gmail", "a@example.com").unwrap();
        let b = upsert_account(&conn, "gmail", "b@example.com").unwrap();
        let ids: Vec<i64> = list_accounts(&conn).unwrap().iter().map(|x| x.id).collect();
        assert_eq!(ids, [a, b]);
    }

    #[test]
    fn schema_v2_adds_the_cross_account_date_index() {
        let conn = memory();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'messages_by_date_all'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    fn dated(remote_id: &str, labels: &[&str], date: i64) -> NewMessage {
        let mut m = message(remote_id, labels);
        m.subject = Some(remote_id.into());
        m.date = date;
        m
    }

    /// Account a: a1 INBOX 10, a2 INBOX 30, a3 SENT 20, a4 no labels 5.
    /// Account b: b1 INBOX 20, b2 INBOX 30, b3 no labels 15.
    fn two_accounts() -> (Connection, i64, i64) {
        let mut conn = memory();
        let a = upsert_account(&conn, "gmail", "a@example.com").unwrap();
        let b = upsert_account(&conn, "gmail", "b@example.com").unwrap();
        for account in [a, b] {
            sync_labels(&mut conn, account, &[label("INBOX"), label("SENT")]).unwrap();
        }
        let batch_a = [
            dated("a1", &["INBOX"], 10),
            dated("a2", &["INBOX"], 30),
            dated("a3", &["SENT"], 20),
            dated("a4", &[], 5),
        ];
        upsert_messages(&mut conn, a, &batch_a).unwrap();
        let batch_b = [
            dated("b1", &["INBOX"], 20),
            dated("b2", &["INBOX"], 30),
            dated("b3", &[], 15),
        ];
        upsert_messages(&mut conn, b, &batch_b).unwrap();
        (conn, a, b)
    }

    fn subjects(rows: &[MessageRow]) -> Vec<String> {
        rows.iter().filter_map(|r| r.subject.clone()).collect()
    }

    #[test]
    fn the_unified_list_merges_accounts_newest_first() {
        let (conn, _, _) = two_accounts();
        let rows = list_messages(&conn, None, &Membership::HasLabel("INBOX"), None, 50).unwrap();
        // b2 and a2 share a date: the higher id (b2) comes first.
        assert_eq!(subjects(&rows), ["b2", "a2", "b1", "a1"]);
        assert_eq!(rows[0].account_email, "b@example.com");
        assert_eq!(rows[1].account_email, "a@example.com");
    }

    #[test]
    fn a_single_account_list_only_has_that_account() {
        let (conn, a, b) = two_accounts();
        let inbox = Membership::HasLabel("INBOX");
        let of_a = list_messages(&conn, Some(a), &inbox, None, 50).unwrap();
        assert_eq!(subjects(&of_a), ["a2", "a1"]);
        let of_b = list_messages(&conn, Some(b), &inbox, None, 50).unwrap();
        assert_eq!(subjects(&of_b), ["b2", "b1"]);
        let sent = list_messages(&conn, None, &Membership::HasLabel("SENT"), None, 50).unwrap();
        assert_eq!(subjects(&sent), ["a3"]);
    }

    #[test]
    fn the_unified_archive_holds_messages_without_mailbox_labels() {
        let (conn, _, _) = two_accounts();
        let archive = Membership::HasNoneOf(&["INBOX", "SENT", "DRAFT", "SPAM", "TRASH"]);
        let rows = list_messages(&conn, None, &archive, None, 50).unwrap();
        assert_eq!(subjects(&rows), ["b3", "a4"]);
    }

    #[test]
    fn paging_continues_after_the_cursor_even_with_equal_dates() {
        let (conn, _, _) = two_accounts();
        let inbox = Membership::HasLabel("INBOX");
        let first = list_messages(&conn, None, &inbox, None, 2).unwrap();
        assert_eq!(subjects(&first), ["b2", "a2"]);

        let last = first.last().unwrap();
        let cursor = Cursor {
            date: last.date,
            id: last.id,
        };
        let second = list_messages(&conn, None, &inbox, Some(cursor), 2).unwrap();
        assert_eq!(subjects(&second), ["b1", "a1"]);

        // The cursor is exclusive and ties are broken by id: after b2, a2 (same date) follows.
        let after_b2 = Cursor {
            date: first[0].date,
            id: first[0].id,
        };
        let rows = list_messages(&conn, None, &inbox, Some(after_b2), 1).unwrap();
        assert_eq!(subjects(&rows), ["a2"]);

        let end = Cursor {
            date: second[1].date,
            id: second[1].id,
        };
        assert!(
            list_messages(&conn, None, &inbox, Some(end), 5)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn upsert_messages_updates_in_place_and_replaces_labels() {
        let (mut conn, account) = seeded();
        assert_eq!(count(&conn, "message_labels"), 3);
        let mut changed = message("m1", &["INBOX"]);
        changed.is_read = true;
        upsert_messages(&mut conn, account, &[changed]).unwrap();

        assert_eq!(count_messages(&conn, account).unwrap(), 2);
        assert_eq!(count(&conn, "message_labels"), 2);
        let is_read: bool = conn
            .query_row(
                "SELECT is_read FROM messages WHERE remote_id = 'm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(is_read);
    }

    #[test]
    fn unknown_label_is_skipped_not_fatal() {
        let (mut conn, account) = seeded();
        upsert_messages(&mut conn, account, &[message("m3", &["NEW_LABEL"])]).unwrap();
        assert_eq!(count_messages(&conn, account).unwrap(), 3);
        assert_eq!(count(&conn, "message_labels"), 3);
    }

    #[test]
    fn inserts_reject_unknown_account() {
        let mut conn = memory();
        assert!(upsert_messages(&mut conn, 99, &[message("m1", &[])]).is_err());
        assert!(sync_labels(&mut conn, 99, &[label("INBOX")]).is_err());
        assert_eq!(count(&conn, "messages"), 0);
    }

    #[test]
    fn delete_messages_leaves_no_orphans() {
        let (mut conn, account) = seeded();
        delete_messages(&mut conn, account, &["m1".into(), "unknown".into()]).unwrap();
        assert_eq!(count_messages(&conn, account).unwrap(), 1);
        assert_eq!(count(&conn, "message_labels"), 1);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn sync_labels_removes_labels_missing_remotely_with_their_links() {
        let (mut conn, account) = seeded();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        assert_eq!(count(&conn, "labels"), 1);
        assert_eq!(count(&conn, "message_labels"), 2);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn delete_account_removes_everything_of_that_account_only() {
        let (mut conn, account) = seeded();
        let other = upsert_account(&conn, "gmail", "other@example.com").unwrap();
        set_state(&conn, account, key::HISTORY_ID, "1").unwrap();
        set_state(&conn, other, key::HISTORY_ID, "2").unwrap();
        sync_labels(&mut conn, other, &[label("INBOX")]).unwrap();
        upsert_messages(&mut conn, other, &[message("m1", &["INBOX"])]).unwrap();

        delete_account(&mut conn, account).unwrap();

        assert_eq!(count(&conn, "accounts"), 1);
        assert_eq!(count(&conn, "labels"), 1);
        assert_eq!(count(&conn, "messages"), 1);
        assert_eq!(count(&conn, "message_labels"), 1);
        assert_eq!(count(&conn, "sync_state"), 1);
        assert_eq!(
            get_state(&conn, other, key::HISTORY_ID).unwrap().as_deref(),
            Some("2")
        );
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn folder_queries_follow_the_membership_rule() {
        let (mut conn, account) = seeded(); // m1: INBOX, STARRED. m2: INBOX.
        upsert_messages(
            &mut conn,
            account,
            &[message("m3", &[]), message("m4", &["STARRED"])],
        )
        .unwrap();
        let ids = |m: Membership| folder_remote_ids(&conn, account, &m).unwrap();
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<HashSet<_>>();

        assert_eq!(ids(Membership::HasLabel("STARRED")), set(&["m1", "m4"]));
        assert_eq!(
            ids(Membership::HasNoneOf(&["INBOX", "SENT"])),
            set(&["m3", "m4"])
        );
        assert_eq!(
            count_folder(&conn, account, &Membership::HasNoneOf(&["INBOX"])).unwrap(),
            2
        );
        assert!(ids(Membership::HasLabel("NOPE")).is_empty());
        assert_eq!(
            count_folder(&conn, account + 1, &Membership::HasLabel("INBOX")).unwrap(),
            0,
            "other accounts are not counted"
        );
    }

    #[test]
    fn sweep_orphans_removes_dangling_links() {
        let (conn, _) = seeded();
        conn.execute("DELETE FROM messages WHERE remote_id = 'm2'", [])
            .unwrap();
        // One label link and the message's search index row.
        assert_eq!(sweep_orphans(&conn).unwrap(), 2);
    }

    #[test]
    fn sync_state_is_per_account() {
        let conn = memory();
        set_state(&conn, 1, key::HISTORY_ID, "10").unwrap();
        set_state(&conn, 2, key::HISTORY_ID, "20").unwrap();
        set_state(&conn, 1, key::HISTORY_ID, "11").unwrap();
        assert_eq!(
            get_state(&conn, 1, key::HISTORY_ID).unwrap().as_deref(),
            Some("11")
        );
        assert_eq!(
            get_state(&conn, 2, key::HISTORY_ID).unwrap().as_deref(),
            Some("20")
        );
        delete_state(&conn, 1, key::HISTORY_ID).unwrap();
        assert_eq!(get_state(&conn, 1, key::HISTORY_ID).unwrap(), None);
        assert_eq!(
            get_state(&conn, 2, key::HISTORY_ID).unwrap().as_deref(),
            Some("20")
        );
    }

    #[test]
    fn stored_remote_ids_reports_only_known_ids() {
        let (conn, account) = seeded();
        let found = stored_remote_ids(&conn, account, &["m1".into(), "nope".into()]).unwrap();
        assert_eq!(found, HashSet::from(["m1".to_string()]));
        assert_eq!(all_remote_ids(&conn, account).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn run_executes_on_the_shared_connection() {
        let db = Db::open_in_memory();
        let id = db
            .run(|c| upsert_account(c, "gmail", "me@example.com"))
            .await
            .unwrap();
        let found = db.run(move |c| get_account(c, id)).await.unwrap().unwrap();
        assert_eq!(found.id, id);
    }

    // ---- bodies (schema V3) -----------------------------------------------------------------

    fn id_of(conn: &Connection, account: i64, remote_id: &str) -> i64 {
        conn.query_row(
            "SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![account, remote_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn body(html: Option<&str>, text: Option<&str>) -> NewBody {
        NewBody {
            html: html.map(Into::into),
            text: text.map(Into::into),
            had_remote_content: false,
            truncated: false,
        }
    }

    fn attachment(name: &str) -> NewAttachment {
        NewAttachment {
            remote_part_id: Some(format!("id-{name}")),
            part_id: Some("1".into()),
            filename: name.into(),
            mime_type: "application/pdf".into(),
            size: 10,
            content_id: None,
            is_inline: false,
            data: None,
        }
    }

    // ---- attachments: part_id and inline image bytes (schema V7) ---------------------------

    fn inline_image(cid: &str, bytes: &[u8]) -> NewAttachment {
        NewAttachment {
            remote_part_id: None,
            part_id: Some("2".into()),
            filename: format!("{cid}.png"),
            mime_type: "image/png".into(),
            size: bytes.len() as i64,
            content_id: Some(cid.into()),
            is_inline: true,
            data: Some(bytes.to_vec()),
        }
    }

    fn attachment_ids(conn: &Connection, message_id: i64) -> Vec<i64> {
        get_body(conn, message_id)
            .unwrap()
            .unwrap()
            .attachments
            .iter()
            .map(|a| a.id)
            .collect()
    }

    #[test]
    fn upgrading_a_version_6_database_keeps_its_attachments_with_empty_new_columns() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 6).unwrap();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        conn.execute(
            "INSERT INTO messages (account_id, remote_id, thread_id, date, is_read, is_starred)
             VALUES (?1, 'm1', 't', 1, 1, 0)",
            [account],
        )
        .unwrap();
        // The way a version 6 database stored an attachment: no `part_id` and no `data` column.
        conn.execute(
            "INSERT INTO attachments (message_id, remote_part_id, filename, mime_type, size, content_id, is_inline)
             VALUES (1, 'ATT', 'a.pdf', 'application/pdf', 7, NULL, 0)",
            [],
        )
        .unwrap();

        migrations().to_latest(&mut conn).unwrap();

        let (part_id, data, remote): (Option<String>, Option<Vec<u8>>, Option<String>) = conn
            .query_row(
                "SELECT part_id, data, remote_part_id FROM attachments WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (part_id, data, remote.as_deref()),
            (None, None, Some("ATT"))
        );
        assert_eq!(get_attachment(&conn, 1).unwrap().unwrap().part_id, None);
    }

    #[test]
    fn save_body_stores_the_part_id_and_the_bytes_of_an_inline_image() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let png = [0x89, b'P', b'N', b'G', 0, 1, 2];
        let files = [attachment("a.pdf"), inline_image("logo@x", &png)];
        save_body(&mut conn, id, &body(Some("<p>x</p>"), None), &files, 5).unwrap();

        let images = inline_images(&conn, id).unwrap();
        assert_eq!(
            images,
            [InlineImage {
                content_id: "logo@x".into(),
                data: png.to_vec()
            }]
        );
        let stored = get_body(&conn, id).unwrap().unwrap();
        assert_eq!(stored.attachments.len(), 2, "the image is also listed");
        let found = get_attachment(&conn, stored.attachments[1].id)
            .unwrap()
            .unwrap();
        assert_eq!(found.part_id.as_deref(), Some("2"));
        assert_eq!(found.content_id.as_deref(), Some("logo@x"));
    }

    #[test]
    fn saving_the_body_again_replaces_the_rows_and_the_bytes_together() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[inline_image("a@x", b"one")],
            5,
        )
        .unwrap();
        let first = attachment_ids(&conn, id);

        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[inline_image("b@x", b"two")],
            6,
        )
        .unwrap();

        let second = attachment_ids(&conn, id);
        assert_eq!(second.len(), 1);
        let images = inline_images(&conn, id).unwrap();
        assert_eq!(images.len(), 1, "no bytes are left behind");
        assert_eq!(
            (images[0].content_id.as_str(), images[0].data.as_slice()),
            ("b@x", &b"two"[..])
        );
        // An old id is not kept for the old attachment: if it is still used, it is the new row.
        if let Some(row) = get_attachment(&conn, first[0]).unwrap() {
            assert_eq!(row.content_id.as_deref(), Some("b@x"));
        }

        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[attachment("c.pdf")],
            7,
        )
        .unwrap();
        assert!(inline_images(&conn, id).unwrap().is_empty());
    }

    #[test]
    fn only_rows_with_bytes_and_a_content_id_are_inline_images() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let mut no_cid = inline_image("x@x", b"bytes");
        no_cid.content_id = None;
        let mut no_data = inline_image("y@x", b"bytes");
        no_data.data = None;
        let files = [
            attachment("a.pdf"),
            no_cid,
            no_data,
            inline_image("z@x", b"ok"),
        ];
        save_body(&mut conn, id, &body(None, Some("t")), &files, 5).unwrap();

        let images = inline_images(&conn, id).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].content_id, "z@x");
        assert!(inline_images(&conn, 9999).unwrap().is_empty());
    }

    #[test]
    fn an_attachment_is_looked_up_with_what_is_needed_to_download_it() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[attachment("a.pdf")],
            5,
        )
        .unwrap();
        let attachment_id = attachment_ids(&conn, id)[0];

        let found = get_attachment(&conn, attachment_id).unwrap().unwrap();

        assert_eq!(
            found,
            AttachmentRef {
                id: attachment_id,
                message_id: id,
                account_id: account,
                message_remote_id: "m1".into(),
                remote_part_id: Some("id-a.pdf".into()),
                part_id: Some("1".into()),
                filename: "a.pdf".into(),
                mime_type: "application/pdf".into(),
                size: 10,
                content_id: None,
                is_inline: false,
            }
        );
        assert_eq!(get_attachment(&conn, 424242).unwrap(), None);
    }

    #[test]
    fn the_attachments_of_a_message_are_listed_in_order_with_their_download_details() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let files = [
            attachment("a.pdf"),
            inline_image("logo@x", b"png"),
            attachment("b.pdf"),
        ];
        save_body(&mut conn, id, &body(None, Some("t")), &files, 5).unwrap();

        let listed = list_attachments(&conn, id).unwrap();

        let names: Vec<_> = listed.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, ["a.pdf", "logo@x.png", "b.pdf"]);
        assert!(
            listed
                .iter()
                .all(|a| a.message_id == id && a.message_remote_id == "m1")
        );
        assert!(listed[1].is_inline);
        assert_eq!(
            listed[0],
            get_attachment(&conn, listed[0].id).unwrap().unwrap()
        );
        assert!(list_attachments(&conn, 9999).unwrap().is_empty());
    }

    #[test]
    fn only_a_body_with_a_picture_and_no_part_id_needs_a_refresh() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let refresh = |conn: &Connection| needs_inline_refresh(conn, id).unwrap();
        let old = |mime: &str, cid: Option<&str>, part_id: Option<&str>| NewAttachment {
            remote_part_id: Some("A".into()),
            part_id: part_id.map(Into::into),
            filename: "f".into(),
            mime_type: mime.into(),
            size: 5,
            content_id: cid.map(Into::into),
            is_inline: true,
            data: None,
        };
        let save = |conn: &mut Connection, file: NewAttachment| {
            save_body(conn, id, &body(None, Some("t")), &[file], 5).unwrap();
        };

        assert!(!refresh(&conn), "no body at all");
        save(&mut conn, old("image/png", Some("a@x"), None));
        assert!(refresh(&conn), "a picture saved before V7");
        save(&mut conn, old("IMAGE/JPEG", Some("a@x"), None));
        assert!(refresh(&conn), "the type is compared without case");
        save(&mut conn, old("image/png", Some("a@x"), Some("2")));
        assert!(!refresh(&conn), "saved since V7: the part id is there");
        save(&mut conn, old("image/svg+xml", Some("a@x"), None));
        assert!(!refresh(&conn), "SVG is never shown");
        save(&mut conn, old("application/pdf", Some("a@x"), None));
        assert!(!refresh(&conn), "not a picture");
        save(&mut conn, old("image/png", None, None));
        assert!(
            !refresh(&conn),
            "no Content-ID: no cid reference can name it"
        );
    }

    #[test]
    fn deleting_a_message_deletes_its_inline_image_bytes() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[inline_image("a@x", b"bytes")],
            5,
        )
        .unwrap();
        assert_eq!(count(&conn, "attachments"), 1);

        delete_messages(&mut conn, account, &["m1".to_string()]).unwrap();

        assert_eq!(
            count(&conn, "attachments"),
            0,
            "the bytes went with the row"
        );
        assert!(inline_images(&conn, id).unwrap().is_empty());
    }

    #[test]
    fn deleting_an_account_deletes_its_inline_image_bytes() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[inline_image("a@x", b"bytes")],
            5,
        )
        .unwrap();

        delete_account(&mut conn, account).unwrap();

        assert_eq!(count(&conn, "attachments"), 0);
    }

    #[test]
    fn the_sweep_removes_the_bytes_of_a_message_that_is_gone() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(None, Some("t")),
            &[inline_image("a@x", b"bytes")],
            5,
        )
        .unwrap();
        // A message row that vanished without `delete_messages`: the sweep cleans up after it.
        conn.execute("DELETE FROM messages WHERE id = ?1", [id])
            .unwrap();

        sweep_orphans(&conn).unwrap();

        assert_eq!(count(&conn, "attachments"), 0);
    }

    #[test]
    fn no_sql_reads_the_bytes_of_attachments_by_accident() {
        // `data` can be a megabyte per row. Production code names the columns it needs and
        // reads `data` only in `inline_images`, so a list of attachments stays cheap.
        let source = include_str!("db.rs");
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        let star = ["SELECT", " *"].concat();
        let alias_star = ["a", ".*"].concat();
        for (at, _) in production.match_indices("attachments") {
            let start = at.saturating_sub(200);
            let nearby = &production[start..(at + 100).min(production.len())];
            assert!(
                !nearby.contains(&alias_star),
                "attachments.* near: {nearby}"
            );
            if let Some(select) = nearby.rfind("SELECT") {
                let statement = &nearby[select..];
                assert!(!statement.starts_with(&star), "SELECT * near: {nearby}");
            }
        }
        let reads_data: Vec<_> = production
            .lines()
            .filter(|l| l.contains("SELECT") && l.contains(" data"))
            .collect();
        assert_eq!(
            reads_data.len(),
            1,
            "only inline_images reads data: {reads_data:?}"
        );
    }

    #[test]
    fn a_message_never_opened_has_no_body() {
        let (conn, account) = seeded();
        assert_eq!(get_body(&conn, id_of(&conn, account, "m1")).unwrap(), None);
        assert_eq!(get_body(&conn, 9999).unwrap(), None);
    }

    #[test]
    fn a_saved_body_comes_back_with_its_attachments_in_order() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let new_body = NewBody {
            html: Some("<p>hi</p>".into()),
            text: Some("hi".into()),
            had_remote_content: true,
            truncated: true,
        };
        let mut inline = attachment("logo.png");
        inline.content_id = Some("logo@x".into());
        inline.is_inline = true;
        save_body(
            &mut conn,
            id,
            &new_body,
            &[attachment("b.pdf"), inline, attachment("a.pdf")],
            1234,
        )
        .unwrap();

        let stored = get_body(&conn, id).unwrap().unwrap();
        assert_eq!(stored.html.as_deref(), Some("<p>hi</p>"));
        assert_eq!(stored.text.as_deref(), Some("hi"));
        assert!(stored.had_remote_content && stored.truncated);
        assert_eq!(stored.fetched_at, 1234);
        let names: Vec<_> = stored
            .attachments
            .iter()
            .map(|a| a.filename.as_str())
            .collect();
        assert_eq!(names, ["b.pdf", "logo.png", "a.pdf"]);
        assert!(stored.attachments[1].is_inline);
        assert_eq!(stored.attachments[1].content_id.as_deref(), Some("logo@x"));
        assert_eq!(stored.attachments[0].size, 10);
    }

    #[test]
    fn a_body_with_neither_html_nor_text_is_stored_as_empty() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(&mut conn, id, &body(None, None), &[], 1).unwrap();
        let stored = get_body(&conn, id).unwrap().unwrap();
        assert_eq!((stored.html, stored.text), (None, None));
        assert!(stored.attachments.is_empty());
    }

    #[test]
    fn saving_again_replaces_the_body_and_the_attachments() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(Some("old"), None),
            &[attachment("x"), attachment("y")],
            1,
        )
        .unwrap();
        save_body(
            &mut conn,
            id,
            &body(None, Some("new")),
            &[attachment("z")],
            2,
        )
        .unwrap();

        let stored = get_body(&conn, id).unwrap().unwrap();
        assert_eq!(
            (stored.html.as_deref(), stored.text.as_deref()),
            (None, Some("new"))
        );
        assert_eq!(stored.fetched_at, 2);
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(count(&conn, "message_bodies"), 1);
        assert_eq!(count(&conn, "attachments"), 1);
    }

    #[test]
    fn saving_a_body_for_a_missing_message_fails_and_writes_nothing() {
        let (mut conn, _) = seeded();
        let result = save_body(
            &mut conn,
            9999,
            &body(Some("x"), None),
            &[attachment("a")],
            1,
        );
        assert!(matches!(result, Err(rusqlite::Error::QueryReturnedNoRows)));
        assert_eq!(count(&conn, "message_bodies"), 0);
        assert_eq!(count(&conn, "attachments"), 0);
    }

    #[test]
    fn updating_a_message_keeps_its_stored_body() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(Some("kept"), None),
            &[attachment("a")],
            1,
        )
        .unwrap();
        let mut changed = message("m1", &["INBOX"]);
        changed.is_read = true;
        upsert_messages(&mut conn, account, &[changed]).unwrap();

        assert_eq!(
            id_of(&conn, account, "m1"),
            id,
            "the row id must not change"
        );
        let stored = get_body(&conn, id).unwrap().unwrap();
        assert_eq!(stored.html.as_deref(), Some("kept"));
        assert_eq!(stored.attachments.len(), 1);
    }

    #[test]
    fn delete_messages_removes_the_body_and_attachments_of_those_messages_only() {
        let (mut conn, account) = seeded();
        let (m1, m2) = (id_of(&conn, account, "m1"), id_of(&conn, account, "m2"));
        save_body(
            &mut conn,
            m1,
            &body(Some("one"), None),
            &[attachment("a"), attachment("b")],
            1,
        )
        .unwrap();
        save_body(
            &mut conn,
            m2,
            &body(Some("two"), None),
            &[attachment("c")],
            1,
        )
        .unwrap();

        delete_messages(&mut conn, account, &["m1".into()]).unwrap();

        assert_eq!(get_body(&conn, m1).unwrap(), None);
        assert!(get_body(&conn, m2).unwrap().is_some());
        assert_eq!(count(&conn, "message_bodies"), 1);
        assert_eq!(count(&conn, "attachments"), 1);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn delete_account_removes_its_bodies_and_attachments_only() {
        let (mut conn, account) = seeded();
        let other = upsert_account(&conn, "gmail", "other@example.com").unwrap();
        sync_labels(&mut conn, other, &[label("INBOX")]).unwrap();
        upsert_messages(&mut conn, other, &[message("m1", &["INBOX"])]).unwrap();
        let mine = id_of(&conn, account, "m1");
        let theirs = id_of(&conn, other, "m1");
        save_body(
            &mut conn,
            mine,
            &body(Some("mine"), None),
            &[attachment("a")],
            1,
        )
        .unwrap();
        save_body(
            &mut conn,
            theirs,
            &body(Some("theirs"), None),
            &[attachment("b")],
            1,
        )
        .unwrap();

        delete_account(&mut conn, account).unwrap();

        assert_eq!(count(&conn, "message_bodies"), 1);
        assert_eq!(count(&conn, "attachments"), 1);
        assert_eq!(
            get_body(&conn, theirs).unwrap().unwrap().html.as_deref(),
            Some("theirs")
        );
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn sweep_orphans_removes_dangling_bodies_and_attachments() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(Some("x"), None),
            &[attachment("a"), attachment("b")],
            1,
        )
        .unwrap();
        conn.execute("DELETE FROM messages WHERE id = ?1", [id])
            .unwrap();
        // One body, two attachments, m1's two label links and its search index row.
        assert_eq!(sweep_orphans(&conn).unwrap(), 6);
        assert_eq!(count(&conn, "message_bodies"), 0);
        assert_eq!(count(&conn, "attachments"), 0);
    }

    #[test]
    fn lists_say_which_messages_can_be_read_offline() {
        let (mut conn, account) = seeded();
        let other = upsert_account(&conn, "gmail", "other@example.com").unwrap();
        sync_labels(&mut conn, other, &[label("INBOX")]).unwrap();
        upsert_messages(&mut conn, other, &[message("m3", &["INBOX"])]).unwrap();
        let (m2, m3) = (id_of(&conn, account, "m2"), id_of(&conn, other, "m3"));
        save_body(&mut conn, m2, &body(Some("x"), None), &[], 1).unwrap();
        save_body(&mut conn, m3, &body(None, Some("y")), &[], 1).unwrap();

        let inbox = Membership::HasLabel("INBOX");
        let has_body =
            |rows: Vec<MessageRow>| -> Vec<bool> { rows.iter().map(|r| r.has_body).collect() };
        let single = list_messages(&conn, Some(account), &inbox, None, 10).unwrap();
        assert_eq!(single.len(), 2, "the join must not add or drop rows");
        let flags: HashMap<_, _> = single.iter().map(|r| (r.id, r.has_body)).collect();
        assert!(!flags[&id_of(&conn, account, "m1")]);
        assert!(flags[&id_of(&conn, account, "m2")]);
        assert_eq!(
            has_body(list_messages(&conn, None, &inbox, None, 10).unwrap())
                .iter()
                .filter(|b| **b)
                .count(),
            2
        );
    }

    #[test]
    fn the_header_of_one_message_can_be_read() {
        let (conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let header = get_message_header(&conn, id).unwrap().unwrap();
        assert_eq!(header.id, id);
        assert_eq!(header.account_id, account);
        assert_eq!(header.account_email, "me@example.com");
        assert_eq!(header.remote_id, "m1");
        assert_eq!(header.subject.as_deref(), Some("hi"));
        assert_eq!(header.cc_addrs.as_deref(), Some("c@example.com"));
        assert_eq!(get_message_header(&conn, 9999).unwrap(), None);
    }

    #[test]
    fn upgrading_a_version_2_database_keeps_its_messages() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 2).unwrap();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        insert_message_without_index(&conn, account, "m1", "hi", true);
        let before = conn
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap();
        assert_eq!(before, 2);

        migrations().to_latest(&mut conn).unwrap();

        assert_eq!(count_messages(&conn, account).unwrap(), 1);
        assert_eq!(count(&conn, "message_bodies"), 0);
        assert_eq!(count(&conn, "attachments"), 0);
        let rows = list_messages(&conn, None, &Membership::HasLabel("INBOX"), None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].has_body);
        let after = conn
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap();
        assert_eq!(after, 7);
    }

    // ---- search index (schema V4) -----------------------------------------------------------

    /// Adds a message the way schema V1 to V3 databases did: no search index exists yet.
    fn insert_message_without_index(
        conn: &Connection,
        account: i64,
        remote_id: &str,
        subject: &str,
        link_to_inbox: bool,
    ) -> i64 {
        conn.execute(
            "INSERT INTO messages (account_id, remote_id, thread_id, subject, from_name, from_addr,
                                   to_addrs, cc_addrs, bcc_addrs, date, snippet, is_read, is_starred)
             VALUES (?1, ?2, 't', ?3, 'Ada Lovelace', 'ada@example.com', 'me@example.com', 'cc@example.com',
                     NULL, 1, 'the snippet', 1, 0)",
            params![account, remote_id, subject],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        if link_to_inbox {
            conn.execute(
                "INSERT INTO message_labels (message_id, label_id)
                 SELECT ?1, id FROM labels WHERE account_id = ?2 AND remote_id = 'INBOX'",
                params![id, account],
            )
            .unwrap();
        }
        id
    }

    /// The message ids the index finds for a FTS5 query, in id order.
    fn found(conn: &Connection, query: &str) -> Vec<i64> {
        let mut stmt = conn
            .prepare(
                "SELECT rowid FROM message_search WHERE message_search MATCH ?1 ORDER BY rowid",
            )
            .unwrap();
        stmt.query_map([query], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// The six index columns of one message: subject, sender, recipients, attachments, snippet, body.
    fn index_row(conn: &Connection, id: i64) -> Option<[String; 6]> {
        conn.query_row(
            "SELECT subject, sender, recipients, attachments, snippet, body FROM message_search WHERE rowid = ?1",
            [id],
            |r| {
                Ok([
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ])
            },
        )
        .optional()
        .unwrap()
    }

    #[test]
    fn the_index_matches_pieces_of_words_ignoring_case_and_accents() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let mut m = message("m1", &["INBOX"]);
        m.subject = Some("Your Invoice is ready".into());
        m.from_name = Some("Jörg Müller".into());
        upsert_messages(&mut conn, account, &[m]).unwrap();

        assert_eq!(found(&conn, "\"voic\""), [id], "the middle of a word");
        assert_eq!(found(&conn, "\"INVOICE\""), [id], "case");
        assert_eq!(found(&conn, "\"your inv\""), [id], "a phrase across words");
        assert_eq!(
            found(&conn, "\"jorg\""),
            [id],
            "accents ignored in the text"
        );
        assert_eq!(
            found(&conn, "\"JÖRG\""),
            [id],
            "accents ignored in the query"
        );
        assert_eq!(found(&conn, "\"muller\""), [id]);
        assert_eq!(found(&conn, "subject : \"nvoi\""), [id], "a column filter");
        assert_eq!(found(&conn, "sender : \"nvoi\""), Vec::<i64>::new());
        assert_eq!(
            found(&conn, "\"vo\""),
            Vec::<i64>::new(),
            "under 3 characters finds nothing"
        );
        assert_eq!(found(&conn, "\"zzzzz\""), Vec::<i64>::new());
    }

    #[test]
    fn every_stored_message_has_an_index_row_with_its_header_text() {
        let (conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        assert_eq!(count(&conn, "message_search"), count(&conn, "messages"));
        assert_eq!(
            index_row(&conn, id).unwrap(),
            ["hi", "a@example.com", "c@example.com", "", "", ""].map(String::from),
            "no name: just the address; recipients: the Cc header (To is empty); no body yet"
        );
    }

    #[test]
    fn sender_and_recipients_join_name_and_address_and_to_and_cc() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let mut m = message("m1", &["INBOX"]);
        m.from_name = Some("Ada Lovelace".into());
        m.to_addrs = Some("me@example.com".into());
        m.snippet = "the snippet".into();
        upsert_messages(&mut conn, account, &[m]).unwrap();
        let row = index_row(&conn, id).unwrap();
        assert_eq!(row[1], "Ada Lovelace a@example.com");
        assert_eq!(row[2], "me@example.com c@example.com");
        assert_eq!(row[4], "the snippet");
        assert_eq!(found(&conn, "sender : \"ace a@\""), [id]);
        assert_eq!(found(&conn, "recipients : \"com c@\""), [id]);
    }

    #[test]
    fn a_changed_header_updates_the_row_and_keeps_the_body() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(Some("<p>kept body</p>"), None),
            &[attachment("keep.pdf")],
            1,
        )
        .unwrap();
        let mut m = message("m1", &["INBOX"]);
        m.subject = Some("a new subject".into());
        m.snippet = "a new snippet".into();
        upsert_messages(&mut conn, account, &[m]).unwrap();

        let row = index_row(&conn, id).unwrap();
        assert_eq!(
            (row[0].as_str(), row[4].as_str()),
            ("a new subject", "a new snippet")
        );
        assert_eq!(
            (row[3].as_str(), row[5].as_str()),
            ("keep.pdf", "kept body"),
            "body and attachments stay"
        );
        assert_eq!(found(&conn, "\"new subj\""), [id]);
        assert_eq!(
            found(&conn, "subject : \"hi\""),
            Vec::<i64>::new(),
            "the old subject is gone"
        );
        assert_eq!(count(&conn, "message_search"), count(&conn, "messages"));
    }

    #[test]
    fn syncing_an_unchanged_message_leaves_the_index_alone() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        let before = index_row(&conn, id);
        upsert_messages(&mut conn, account, &[message("m1", &["INBOX", "STARRED"])]).unwrap();
        assert_eq!(index_row(&conn, id), before);
        assert_eq!(count(&conn, "message_search"), 2);
    }

    #[test]
    fn a_saved_body_is_indexed_as_plain_text_with_the_attachment_names() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(
                Some("<p>first para</p><p>second <b>bold</b>word</p><style>p{color:red}</style>"),
                None,
            ),
            &[attachment("report-2026.pdf"), attachment("photo.png")],
            1,
        )
        .unwrap();
        let row = index_row(&conn, id).unwrap();
        assert_eq!(row[5], "first para second boldword");
        assert_eq!(row[3], "report-2026.pdf photo.png");
        assert_eq!(
            found(&conn, "body : \"para second\""),
            [id],
            "block tags became a space"
        );
        assert_eq!(
            found(&conn, "body : \"boldword\""),
            [id],
            "inline tags did not split the word"
        );
        assert_eq!(
            found(&conn, "body : \"color\""),
            Vec::<i64>::new(),
            "css is not text"
        );
        assert_eq!(found(&conn, "attachments : \"port-20\""), [id]);
    }

    #[test]
    fn the_plain_text_part_is_indexed_in_preference_to_the_html() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(Some("<p>from html</p>"), Some("from  the\ntext part")),
            &[],
            1,
        )
        .unwrap();
        assert_eq!(index_row(&conn, id).unwrap()[5], "from the text part");
    }

    #[test]
    fn saving_a_body_again_replaces_the_indexed_text_and_names() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        save_body(
            &mut conn,
            id,
            &body(Some("<p>old words</p>"), None),
            &[attachment("old.txt")],
            1,
        )
        .unwrap();
        save_body(&mut conn, id, &body(None, Some("new words")), &[], 2).unwrap();
        let row = index_row(&conn, id).unwrap();
        assert_eq!((row[3].as_str(), row[5].as_str()), ("", "new words"));
        assert_eq!(found(&conn, "\"old words\""), Vec::<i64>::new());
        assert_eq!(found(&conn, "\"new words\""), [id]);
    }

    #[test]
    fn saving_a_body_creates_a_missing_index_row_from_the_message() {
        let (mut conn, account) = seeded();
        let id = id_of(&conn, account, "m1");
        conn.execute("DELETE FROM message_search WHERE rowid = ?1", [id])
            .unwrap();
        save_body(&mut conn, id, &body(None, Some("late body")), &[], 1).unwrap();
        let row = index_row(&conn, id).unwrap();
        assert_eq!(row[0], "hi");
        assert_eq!(row[5], "late body");
    }

    #[test]
    fn a_failed_body_save_leaves_no_index_change() {
        let (mut conn, _) = seeded();
        assert!(save_body(&mut conn, 9999, &body(None, Some("x")), &[], 1).is_err());
        assert_eq!(count(&conn, "message_search"), 2);
        assert_eq!(found(&conn, "\"x\""), Vec::<i64>::new());
    }

    #[test]
    fn delete_messages_removes_their_index_rows_only() {
        let (mut conn, account) = seeded();
        let (m1, m2) = (id_of(&conn, account, "m1"), id_of(&conn, account, "m2"));
        delete_messages(&mut conn, account, &["m1".into(), "unknown".into()]).unwrap();
        assert_eq!(index_row(&conn, m1), None);
        assert!(index_row(&conn, m2).is_some());
        assert_eq!(count(&conn, "message_search"), 1);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn delete_account_removes_its_index_rows_only() {
        let (mut conn, account) = seeded();
        let other = upsert_account(&conn, "gmail", "other@example.com").unwrap();
        sync_labels(&mut conn, other, &[label("INBOX")]).unwrap();
        upsert_messages(&mut conn, other, &[message("o1", &["INBOX"])]).unwrap();
        let theirs = id_of(&conn, other, "o1");
        delete_account(&mut conn, account).unwrap();
        assert_eq!(count(&conn, "message_search"), 1);
        assert!(index_row(&conn, theirs).is_some());
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn sweep_orphans_removes_index_rows_of_missing_messages() {
        let (conn, account) = seeded();
        let id = id_of(&conn, account, "m2");
        conn.execute("DELETE FROM messages WHERE id = ?1", [id])
            .unwrap();
        conn.execute("DELETE FROM message_labels WHERE message_id = ?1", [id])
            .unwrap();
        assert_eq!(sweep_orphans(&conn).unwrap(), 1);
        assert_eq!(count(&conn, "message_search"), 1);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn upgrading_a_version_3_database_indexes_headers_attachments_and_bodies() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 3).unwrap();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        let opened = insert_message_without_index(&conn, account, "m1", "Quarterly Invoice", true);
        let html_only = insert_message_without_index(&conn, account, "m2", "No body", true);
        let both = insert_message_without_index(&conn, account, "m3", "Two parts", true);
        let unopened = insert_message_without_index(&conn, account, "m4", "Never opened", true);
        for (id, html, text) in [
            (
                opened,
                Some("<p>please pay <b>today</b></p><style>p{color:red}</style>"),
                None,
            ),
            (html_only, Some("<div>only&nbsp;html</div>"), None),
            (both, Some("<p>html version</p>"), Some("text  version")),
        ] {
            conn.execute(
                "INSERT INTO message_bodies (message_id, html, text, had_remote_content, truncated, fetched_at)
                 VALUES (?1, ?2, ?3, 0, 0, 1)",
                params![id, html, text],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO attachments (message_id, remote_part_id, filename, mime_type, size, content_id, is_inline)
             VALUES (?1, NULL, 'contract.pdf', 'application/pdf', 5, NULL, 0), (?1, NULL, 'scan.png', 'image/png', 5, NULL, 0)",
            [opened],
        )
        .unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );

        migrations().to_latest(&mut conn).unwrap();

        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            7
        );
        assert_eq!(
            count(&conn, "message_search"),
            4,
            "every message is indexed"
        );
        let row = index_row(&conn, opened).unwrap();
        assert_eq!(row[0], "Quarterly Invoice");
        assert_eq!(row[1], "Ada Lovelace ada@example.com");
        assert_eq!(row[2], "me@example.com cc@example.com");
        assert_eq!(row[4], "the snippet");
        assert_eq!(row[5], "please pay today", "html text, css skipped");
        assert!(
            row[3] == "contract.pdf scan.png" || row[3] == "scan.png contract.pdf",
            "{}",
            row[3]
        );
        assert_eq!(index_row(&conn, html_only).unwrap()[5], "only html");
        assert_eq!(
            index_row(&conn, both).unwrap()[5],
            "text version",
            "the text part wins"
        );
        assert_eq!(
            index_row(&conn, unopened).unwrap()[5],
            "",
            "no body, nothing to index"
        );
        assert_eq!(found(&conn, "\"voice\""), [opened]);
        assert_eq!(found(&conn, "\"se pay to\""), [opened]);
        assert_eq!(found(&conn, "\"ract.p\""), [opened]);
        assert_eq!(
            found(&conn, "\"Lovelace\""),
            [opened, html_only, both, unopened]
        );
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn upgrading_an_empty_version_3_database_works() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 3).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        assert_eq!(count(&conn, "message_search"), 0);
    }

    #[test]
    fn a_new_database_has_the_index_and_it_is_empty() {
        let db = Db::open_in_memory();
        let conn = db.0.lock().unwrap();
        assert_eq!(count(&conn, "message_search"), 0);
    }

    /// Records how big the index gets, so the plan's size estimate can be checked (run with
    /// `--nocapture` to see the numbers).
    #[test]
    fn the_index_size_is_measured() {
        let mut conn = memory();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        let size = |c: &Connection| -> i64 {
            c.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))
                .unwrap()
                * c.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
                    .unwrap()
        };
        let start = size(&conn);
        let words = [
            "invoice", "meeting", "tomorrow", "project", "update", "payment", "report", "thanks",
            "schedule", "review",
        ];
        let messages: Vec<NewMessage> = (0..1000)
            .map(|i| {
                let mut m = message(&format!("m{i}"), &["INBOX"]);
                m.subject = Some(format!(
                    "{} {} number {i}",
                    words[i % 10],
                    words[(i / 10) % 10]
                ));
                m.snippet = "a short preview of the message text goes here".into();
                m
            })
            .collect();
        upsert_messages(&mut conn, account, &messages).unwrap();
        let headers = size(&conn) - start;
        let text: String = (0..300)
            .map(|i| words[i % 10])
            .collect::<Vec<_>>()
            .join(" "); // about 2 KB
        for i in 0..1000i64 {
            let id = id_of(&conn, account, &format!("m{i}"));
            save_body(&mut conn, id, &body(None, Some(&text)), &[], 1).unwrap();
        }
        let with_bodies = size(&conn) - start - headers;
        println!(
            "index size for 1,000 messages: headers {} KB, bodies of 2 KB each {} KB",
            headers / 1024,
            with_bodies / 1024
        );
        assert!(headers < 30 * 1024 * 1024, "headers: {headers}");
        assert!(with_bodies < 60 * 1024 * 1024, "bodies: {with_bodies}");
    }

    // ---- searching (Phase 4, step 5) --------------------------------------------------------

    fn titled(remote_id: &str, labels: &[&str], date: i64, subject: &str) -> NewMessage {
        let mut m = message(remote_id, labels);
        m.date = date;
        m.subject = Some(subject.into());
        m
    }

    fn ids(hits: &[SearchHit]) -> Vec<i64> {
        hits.iter().map(|h| h.row.id).collect()
    }

    fn all_mail() -> Membership<'static> {
        Membership::HasNoneOf(&["SPAM", "TRASH"])
    }

    fn run(
        conn: &Connection,
        account: Option<i64>,
        expression: &str,
        order: SearchOrder,
        next: Option<SearchNext>,
        limit: i64,
    ) -> Vec<SearchHit> {
        let plan = MatchPlan {
            all: expression.to_string(),
            any: None,
        };
        search_messages(conn, account, &all_mail(), &plan, order, next, limit).unwrap()
    }

    /// An account with labels INBOX, SPAM, TRASH and messages about invoices on dates 10 to 14.
    fn searchable() -> (Connection, i64) {
        let mut conn = memory();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(
            &mut conn,
            account,
            &[label("INBOX"), label("SPAM"), label("TRASH")],
        )
        .unwrap();
        upsert_messages(
            &mut conn,
            account,
            &[
                titled("a", &["INBOX"], 10, "Invoice one"),
                titled("b", &["INBOX"], 12, "Invoice two"),
                titled("c", &["INBOX"], 12, "Invoice three"),
                titled("d", &["INBOX"], 14, "Meeting notes"),
                titled("e", &[], 11, "Invoice archived"),
            ],
        )
        .unwrap();
        (conn, account)
    }

    #[test]
    fn a_search_finds_messages_by_header_text() {
        let (conn, account) = searchable();
        let hits = run(&conn, None, "\"voic\"", SearchOrder::Newest, None, 10);
        let want: Vec<i64> = ["b", "c", "e", "a"]
            .iter()
            .map(|r| id_of(&conn, account, r))
            .collect();
        // Dates 12, 12, 11, 10; the tie between b and c goes to the higher id first.
        assert_eq!(ids(&hits), [want[1], want[0], want[2], want[3]]);
        assert_eq!(
            run(&conn, None, "\"meeting\"", SearchOrder::Newest, None, 10).len(),
            1
        );
        assert!(run(&conn, None, "\"nothing\"", SearchOrder::Newest, None, 10).is_empty());
    }

    #[test]
    fn a_search_is_limited_to_the_account_in_scope() {
        let (mut conn, account) = searchable();
        let other = upsert_account(&conn, "gmail", "other@example.com").unwrap();
        sync_labels(&mut conn, other, &[label("INBOX")]).unwrap();
        upsert_messages(
            &mut conn,
            other,
            &[titled("o", &["INBOX"], 20, "Invoice other")],
        )
        .unwrap();
        assert_eq!(
            run(&conn, None, "\"invoice\"", SearchOrder::Newest, None, 10).len(),
            5
        );
        let mine = run(
            &conn,
            Some(account),
            "\"invoice\"",
            SearchOrder::Newest,
            None,
            10,
        );
        assert_eq!(mine.len(), 4);
        assert!(mine.iter().all(|h| h.row.account_id == account));
        let theirs = run(
            &conn,
            Some(other),
            "\"invoice\"",
            SearchOrder::Newest,
            None,
            10,
        );
        assert_eq!(theirs.len(), 1);
        assert_eq!(theirs[0].row.account_email, "other@example.com");
    }

    #[test]
    fn spam_and_trash_are_not_searched() {
        let (mut conn, account) = searchable();
        upsert_messages(
            &mut conn,
            account,
            &[
                titled("s", &["SPAM"], 30, "Invoice spam"),
                titled("t", &["TRASH", "INBOX"], 31, "Invoice trash"),
            ],
        )
        .unwrap();
        let hits = run(&conn, None, "\"invoice\"", SearchOrder::Newest, None, 10);
        assert_eq!(
            hits.len(),
            4,
            "spam and trash excluded, archived mail (no label) included"
        );
        let subjects: Vec<_> = hits
            .iter()
            .map(|h| h.row.subject.clone().unwrap())
            .collect();
        assert!(
            !subjects
                .iter()
                .any(|s| s.contains("spam") || s.contains("trash")),
            "{subjects:?}"
        );
    }

    #[test]
    fn newest_and_oldest_first_order_by_date_then_id() {
        let (conn, account) = searchable();
        let id = |r: &str| id_of(&conn, account, r);
        let newest = ids(&run(
            &conn,
            None,
            "\"invoice\"",
            SearchOrder::Newest,
            None,
            10,
        ));
        assert_eq!(newest, [id("c"), id("b"), id("e"), id("a")]);
        let oldest = ids(&run(
            &conn,
            None,
            "\"invoice\"",
            SearchOrder::Oldest,
            None,
            10,
        ));
        assert_eq!(oldest, [id("a"), id("e"), id("b"), id("c")]);
    }

    #[test]
    fn date_orders_page_by_keyset_without_repeats_or_gaps() {
        let (mut conn, account) = searchable();
        let batch: Vec<NewMessage> = (0..23)
            .map(|i| {
                titled(
                    &format!("p{i}"),
                    &["INBOX"],
                    100 + i % 5,
                    &format!("Invoice page {i}"),
                )
            })
            .collect();
        upsert_messages(&mut conn, account, &batch).unwrap();
        for order in [SearchOrder::Newest, SearchOrder::Oldest] {
            let everything = ids(&run(&conn, None, "\"invoice\"", order, None, 1000));
            assert_eq!(everything.len(), 27);
            let mut paged = Vec::new();
            let mut next = None;
            let mut paging_ended = false;
            for _page in 0..300 {
                let hits = run(&conn, None, "\"invoice\"", order, next, 7);
                let more = hits.len() > 7;
                paged.extend(ids(&hits[..hits.len().min(7)]));
                if !more {
                    paging_ended = true;
                    break;
                }
                let last = &hits[6].row;
                next = Some(SearchNext::After(SearchCursor {
                    tier: 0,
                    date: last.date,
                    id: last.id,
                }));
            }
            assert!(
                paging_ended,
                "paging never ended: the cursor does not advance"
            );
            assert_eq!(paged, everything, "{order:?}");
        }
    }

    #[test]
    fn a_new_message_between_pages_does_not_disturb_keyset_paging() {
        let (mut conn, account) = searchable();
        let first = run(&conn, None, "\"invoice\"", SearchOrder::Newest, None, 2);
        let last = &first[1].row;
        upsert_messages(
            &mut conn,
            account,
            &[titled("late", &["INBOX"], 1000, "Invoice late")],
        )
        .unwrap();
        let second = run(
            &conn,
            None,
            "\"invoice\"",
            SearchOrder::Newest,
            Some(SearchNext::After(SearchCursor {
                tier: 0,
                date: last.date,
                id: last.id,
            })),
            10,
        );
        let seen: Vec<i64> = ids(&first[..2]).into_iter().chain(ids(&second)).collect();
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(seen.len(), unique.len(), "no repeats");
        assert_eq!(
            seen.len(),
            4,
            "the four older messages, the new one is not in the middle"
        );
    }

    #[test]
    fn best_match_ranks_subject_and_sender_above_the_body() {
        let (mut conn, account) = searchable();
        let mut in_body = titled("in-body", &["INBOX"], 99, "Plain subject");
        in_body.snippet = String::new();
        let mut in_sender = titled("in-sender", &["INBOX"], 1, "Another plain subject");
        in_sender.from_name = Some("Zoltan Quokka".into());
        let mut in_subject = titled("in-subject", &["INBOX"], 1, "A quokka appears");
        in_subject.snippet = String::new();
        upsert_messages(&mut conn, account, &[in_body, in_sender, in_subject]).unwrap();
        let body_id = id_of(&conn, account, "in-body");
        save_body(
            &mut conn,
            body_id,
            &body(None, Some("the quokka is mentioned here only in the body")),
            &[],
            1,
        )
        .unwrap();
        let id = |r: &str| id_of(&conn, account, r);

        let hits = run(&conn, None, "\"quokka\"", SearchOrder::Best, None, 10);
        assert_eq!(
            ids(&hits),
            [id("in-subject"), id("in-sender"), id("in-body")],
            "subject, then sender, then body"
        );
    }

    #[test]
    fn the_column_weights_decide_between_one_subject_match_and_many_body_matches() {
        let (mut conn, account) = searchable();
        let mut once_in_subject = titled("subject-once", &["INBOX"], 1, "A zebra crossing");
        once_in_subject.snippet = String::new();
        let mut many_in_body = titled("body-many", &["INBOX"], 2, "Plain");
        many_in_body.snippet = String::new();
        upsert_messages(&mut conn, account, &[once_in_subject, many_in_body]).unwrap();
        let body_id = id_of(&conn, account, "body-many");
        save_body(
            &mut conn,
            body_id,
            &body(None, Some(&"zebra ".repeat(40))),
            &[],
            1,
        )
        .unwrap();
        let hits = run(&conn, None, "\"zebra\"", SearchOrder::Best, None, 10);
        let subjects: Vec<_> = hits
            .iter()
            .map(|h| h.row.subject.clone().unwrap())
            .collect();
        assert_eq!(
            subjects,
            ["A zebra crossing", "Plain"],
            "one match in the subject beats forty in the body"
        );
    }

    #[test]
    fn best_match_breaks_ties_by_newest_first() {
        let (mut conn, account) = searchable();
        let same: Vec<NewMessage> = (0..5)
            .map(|i| titled(&format!("t{i}"), &["INBOX"], 200 + i, "Tied words"))
            .collect();
        upsert_messages(&mut conn, account, &same).unwrap();
        let hits = run(&conn, None, "\"tied words\"", SearchOrder::Best, None, 10);
        let dates: Vec<i64> = hits.iter().map(|h| h.row.date).collect();
        assert_eq!(dates, [204, 203, 202, 201, 200]);
    }

    #[test]
    fn best_match_pages_by_offset_without_repeats() {
        let (mut conn, account) = searchable();
        let batch: Vec<NewMessage> = (0..17)
            .map(|i| titled(&format!("q{i}"), &["INBOX"], 300 + i, "Invoice offset"))
            .collect();
        upsert_messages(&mut conn, account, &batch).unwrap();
        let everything = ids(&run(
            &conn,
            None,
            "\"invoice\"",
            SearchOrder::Best,
            None,
            1000,
        ));
        let mut paged = Vec::new();
        let mut offset = 0;
        let mut paging_ended = false;
        for _page in 0..300 {
            let hits = run(
                &conn,
                None,
                "\"invoice\"",
                SearchOrder::Best,
                Some(SearchNext::Offset(offset)),
                6,
            );
            let more = hits.len() > 6;
            paged.extend(ids(&hits[..hits.len().min(6)]));
            if !more {
                paging_ended = true;
                break;
            }
            offset += 6;
        }
        assert!(
            paging_ended,
            "paging never ended: the cursor does not advance"
        );
        assert_eq!(paged, everything);
        assert_eq!(paged.len(), 21);
    }

    #[test]
    fn best_match_never_returns_more_than_the_cap() {
        let (mut conn, account) = searchable();
        let batch: Vec<NewMessage> = (0..520)
            .map(|i| titled(&format!("w{i}"), &["INBOX"], 1000 + i, "Capped words"))
            .collect();
        upsert_messages(&mut conn, account, &batch).unwrap();
        let expression = "\"capped words\"";
        let all = run(&conn, None, expression, SearchOrder::Best, None, 1000);
        assert_eq!(
            all.len() as i64,
            MAX_BEST_MATCHES,
            "one request cannot pass the cap"
        );
        let page = run(
            &conn,
            None,
            expression,
            SearchOrder::Best,
            Some(SearchNext::Offset(400)),
            200,
        );
        assert_eq!(page.len(), 100, "the last page is cut at the cap");
        assert!(
            run(
                &conn,
                None,
                expression,
                SearchOrder::Best,
                Some(SearchNext::Offset(MAX_BEST_MATCHES)),
                10
            )
            .is_empty()
        );
        assert!(
            run(
                &conn,
                None,
                expression,
                SearchOrder::Best,
                Some(SearchNext::Offset(900)),
                10
            )
            .is_empty()
        );
        assert_eq!(
            run(&conn, None, expression, SearchOrder::Newest, None, 1000).len(),
            520,
            "date orders have no cap"
        );
    }

    #[test]
    fn a_position_that_does_not_fit_the_order_is_an_error() {
        let (conn, _) = searchable();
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
            (SearchOrder::Best, Some(SearchNext::Offset(-1))),
        ] {
            let plan = MatchPlan {
                all: "\"invoice\"".into(),
                any: None,
            };
            let result = search_messages(&conn, None, &all_mail(), &plan, order, next, 5);
            assert!(result.is_err(), "{order:?} {next:?}");
        }
    }

    #[test]
    fn a_hit_carries_the_row_and_the_indexed_text() {
        let (mut conn, account) = searchable();
        let id = id_of(&conn, account, "d");
        save_body(
            &mut conn,
            id,
            &body(Some("<p>agenda <b>items</b></p>"), None),
            &[attachment("notes.pdf")],
            1,
        )
        .unwrap();
        let hits = run(&conn, None, "\"meeting\"", SearchOrder::Newest, None, 5);
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!(hit.row.id, id);
        assert_eq!(hit.row.account_email, "me@example.com");
        assert_eq!(hit.row.date, 14);
        assert!(hit.row.has_body);
        assert_eq!(hit.text.subject, "Meeting notes");
        assert_eq!(hit.text.sender, "a@example.com");
        assert_eq!(hit.text.attachments, "notes.pdf");
        assert_eq!(hit.text.body, "agenda items");
        let other = run(&conn, None, "\"invoice one\"", SearchOrder::Newest, None, 5);
        assert!(!other[0].row.has_body);
    }

    #[test]
    fn a_column_filter_in_the_expression_limits_the_match() {
        let (conn, _) = searchable();
        assert_eq!(
            run(
                &conn,
                None,
                "subject : \"meeting\"",
                SearchOrder::Newest,
                None,
                5
            )
            .len(),
            1
        );
        assert!(
            run(
                &conn,
                None,
                "sender : \"meeting\"",
                SearchOrder::Newest,
                None,
                5
            )
            .is_empty()
        );
        assert_eq!(
            run(
                &conn,
                None,
                "sender : \"a@exam\" AND \"meeting\"",
                SearchOrder::Newest,
                None,
                5
            )
            .len(),
            1
        );
    }

    #[test]
    fn a_message_opened_later_becomes_searchable_and_a_deleted_one_disappears() {
        let (mut conn, account) = searchable();
        let id = id_of(&conn, account, "a");
        assert!(run(&conn, None, "\"unicorn\"", SearchOrder::Newest, None, 5).is_empty());
        save_body(
            &mut conn,
            id,
            &body(None, Some("a unicorn appears")),
            &[],
            1,
        )
        .unwrap();
        assert_eq!(
            ids(&run(
                &conn,
                None,
                "\"unicorn\"",
                SearchOrder::Newest,
                None,
                5
            )),
            [id]
        );
        delete_messages(&mut conn, account, &["a".into()]).unwrap();
        assert!(run(&conn, None, "\"unicorn\"", SearchOrder::Newest, None, 5).is_empty());
        assert!(run(&conn, None, "\"invoice one\"", SearchOrder::Newest, None, 5).is_empty());
    }

    #[test]
    fn coverage_counts_the_messages_in_scope_and_those_with_a_body() {
        let (mut conn, account) = searchable();
        upsert_messages(&mut conn, account, &[titled("spam", &["SPAM"], 50, "Spam")]).unwrap();
        assert_eq!(
            search_coverage(&conn, None, &all_mail()).unwrap(),
            (5, 0),
            "spam is not in scope"
        );
        let id = id_of(&conn, account, "a");
        save_body(&mut conn, id, &body(None, Some("text")), &[], 1).unwrap();
        let spam = id_of(&conn, account, "spam");
        save_body(&mut conn, spam, &body(None, Some("text")), &[], 1).unwrap();
        assert_eq!(search_coverage(&conn, None, &all_mail()).unwrap(), (5, 1));
        let other = upsert_account(&conn, "gmail", "other@example.com").unwrap();
        assert_eq!(
            search_coverage(&conn, Some(other), &all_mail()).unwrap(),
            (0, 0)
        );
        assert_eq!(
            search_coverage(&conn, Some(account), &all_mail()).unwrap(),
            (5, 1)
        );
    }

    #[test]
    fn the_search_enums_use_the_names_the_ui_sends() {
        for (json, order) in [
            ("\"best\"", SearchOrder::Best),
            ("\"newest\"", SearchOrder::Newest),
            ("\"oldest\"", SearchOrder::Oldest),
        ] {
            assert_eq!(serde_json::from_str::<SearchOrder>(json).unwrap(), order);
            assert_eq!(serde_json::to_string(&order).unwrap(), json);
        }
        assert!(serde_json::from_str::<SearchOrder>("\"relevance\"").is_err());
        let after: SearchNext =
            serde_json::from_str(r#"{"after":{"tier":1,"date":5,"id":9}}"#).unwrap();
        assert_eq!(
            after,
            SearchNext::After(SearchCursor {
                tier: 1,
                date: 5,
                id: 9
            })
        );
        let offset: SearchNext = serde_json::from_str(r#"{"offset":40}"#).unwrap();
        assert_eq!(offset, SearchNext::Offset(40));
        assert_eq!(serde_json::to_string(&offset).unwrap(), r#"{"offset":40}"#);
        assert!(serde_json::from_str::<SearchNext>(r#"{"other":1}"#).is_err());
    }

    // ---- full and partial matches, phrase first ---------------------------------------------

    /// Searches with typed text, the way `mail::search_page` does.
    fn typed(
        conn: &Connection,
        query: &str,
        order: SearchOrder,
        next: Option<SearchNext>,
        limit: i64,
    ) -> Vec<SearchHit> {
        let plan = crate::search_query::build_plan(&crate::search_query::parse_query(query).terms)
            .expect("something searchable");
        search_messages(conn, None, &all_mail(), &plan, order, next, limit).unwrap()
    }

    fn subjects_of(hits: &[SearchHit]) -> Vec<String> {
        hits.iter()
            .map(|h| h.row.subject.clone().unwrap())
            .collect()
    }

    /// Mail about remittances: two with both words, two with one, one with neither.
    fn remittances() -> (Connection, i64) {
        let mut conn = memory();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        let mut mail = vec![
            titled(
                "apart",
                &["INBOX"],
                50,
                "Remittances arrived for one individual",
            ),
            titled("phrase", &["INBOX"], 10, "Your individual remittances"),
            titled("only-ind", &["INBOX"], 90, "An individual account"),
            titled("only-rem", &["INBOX"], 70, "Remittance report"),
            titled("none", &["INBOX"], 80, "Weekly newsletter"),
        ];
        for m in &mut mail {
            m.snippet = String::new();
        }
        upsert_messages(&mut conn, account, &mail).unwrap();
        (conn, account)
    }

    #[test]
    fn full_matches_come_before_partial_matches_and_are_flagged() {
        let (conn, _) = remittances();
        let hits = typed(&conn, "individual remitt", SearchOrder::Best, None, 20);
        let flags: Vec<(String, bool)> = hits
            .iter()
            .map(|h| (h.row.subject.clone().unwrap(), h.partial))
            .collect();
        assert_eq!(flags.len(), 4, "the newsletter has neither word");
        assert!(!flags[0].1 && !flags[1].1, "{flags:?}");
        assert!(flags[2].1 && flags[3].1, "{flags:?}");
        assert!(!flags.iter().any(|(s, _)| s == "Weekly newsletter"));
    }

    #[test]
    fn the_whole_text_in_a_row_ranks_above_the_words_apart() {
        let (conn, _) = remittances();
        let hits = typed(&conn, "individual remitt", SearchOrder::Best, None, 20);
        assert_eq!(
            subjects_of(&hits)[..2],
            [
                "Your individual remittances",
                "Remittances arrived for one individual"
            ],
            "the phrase first, then the words apart (the newer message does not win)"
        );
    }

    #[test]
    fn a_partial_match_never_outranks_a_full_match_whatever_its_score_or_date() {
        let (mut conn, account) = remittances();
        let mut loud = titled(
            "loud",
            &["INBOX"],
            999,
            "individual individual individual individual",
        );
        loud.snippet = "individual individual individual".into();
        upsert_messages(&mut conn, account, &[loud]).unwrap();
        for order in [SearchOrder::Best, SearchOrder::Newest, SearchOrder::Oldest] {
            let hits = typed(&conn, "individual remitt", order, None, 20);
            let first_partial = hits.iter().position(|h| h.partial).unwrap();
            assert!(
                hits[..first_partial].iter().all(|h| !h.partial),
                "{order:?}"
            );
            assert!(hits[first_partial..].iter().all(|h| h.partial), "{order:?}");
            assert_eq!(first_partial, 2, "{order:?}: two full matches first");
        }
    }

    #[test]
    fn date_orders_sort_each_tier_by_date() {
        let (conn, _) = remittances();
        let newest = typed(&conn, "individual remitt", SearchOrder::Newest, None, 20);
        assert_eq!(
            subjects_of(&newest),
            [
                "Remittances arrived for one individual", // full, date 50
                "Your individual remittances",            // full, date 10
                "An individual account",                  // partial, date 90
                "Remittance report",                      // partial, date 70
            ]
        );
        let oldest = typed(&conn, "individual remitt", SearchOrder::Oldest, None, 20);
        assert_eq!(
            subjects_of(&oldest),
            [
                "Your individual remittances",
                "Remittances arrived for one individual",
                "Remittance report",
                "An individual account",
            ]
        );
    }

    #[test]
    fn keyset_paging_crosses_the_tier_boundary_without_repeats_or_gaps() {
        let (mut conn, account) = remittances();
        let more: Vec<NewMessage> = (0..6)
            .map(|i| {
                let mut m = titled(
                    &format!("x{i}"),
                    &["INBOX"],
                    200 + i,
                    &format!("individual only {i}"),
                );
                m.snippet = String::new();
                m
            })
            .collect();
        upsert_messages(&mut conn, account, &more).unwrap();
        for order in [SearchOrder::Newest, SearchOrder::Oldest] {
            let all = ids(&typed(&conn, "individual remitt", order, None, 100));
            assert_eq!(all.len(), 10);
            for size in [1, 2, 3, 4] {
                let mut paged = Vec::new();
                let mut next = None;
                let mut paging_ended = false;
                for _page in 0..300 {
                    let hits = typed(&conn, "individual remitt", order, next, size);
                    let more = hits.len() as i64 > size;
                    let page = &hits[..hits.len().min(size as usize)];
                    paged.extend(ids(page));
                    if !more {
                        paging_ended = true;
                        break;
                    }
                    let last = page.last().unwrap();
                    next = Some(SearchNext::After(SearchCursor {
                        tier: i64::from(last.partial),
                        date: last.row.date,
                        id: last.row.id,
                    }));
                }
                assert!(
                    paging_ended,
                    "paging never ended: the cursor does not advance"
                );
                assert_eq!(paged, all, "{order:?} pages of {size}");
            }
        }
    }

    #[test]
    fn best_match_offset_paging_continues_into_the_partial_matches() {
        let (conn, _) = remittances();
        let all = ids(&typed(
            &conn,
            "individual remitt",
            SearchOrder::Best,
            None,
            100,
        ));
        let first = typed(&conn, "individual remitt", SearchOrder::Best, None, 3);
        assert_eq!(first.len(), 4, "one extra row says there is more");
        let second = typed(
            &conn,
            "individual remitt",
            SearchOrder::Best,
            Some(SearchNext::Offset(3)),
            3,
        );
        let paged: Vec<i64> = ids(&first[..3]).into_iter().chain(ids(&second)).collect();
        assert_eq!(paged, all);
        assert!(
            second[0].partial,
            "the third result is already a partial match"
        );
    }

    #[test]
    fn one_plain_word_has_no_partial_matches() {
        let (conn, _) = remittances();
        let hits = typed(&conn, "individual", SearchOrder::Best, None, 20);
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|h| !h.partial));
    }

    #[test]
    fn filtered_terms_stay_required_and_only_plain_words_are_relaxed() {
        let (mut conn, account) = remittances();
        let mut from_ada = titled("ada-one", &["INBOX"], 60, "individual remittances");
        from_ada.from_name = Some("Ada Lovelace".into());
        let mut ada_partial = titled("ada-two", &["INBOX"], 61, "just individual");
        ada_partial.from_name = Some("Ada Lovelace".into());
        upsert_messages(&mut conn, account, &[from_ada, ada_partial]).unwrap();
        let hits = typed(
            &conn,
            "from:ada individual remitt",
            SearchOrder::Newest,
            None,
            20,
        );
        assert_eq!(
            subjects_of(&hits),
            ["individual remittances", "just individual"]
        );
        assert_eq!(
            hits.iter().map(|h| h.partial).collect::<Vec<_>>(),
            [false, true]
        );
        let only_filter_and_one_word =
            typed(&conn, "from:ada individual", SearchOrder::Newest, None, 20);
        assert!(
            only_filter_and_one_word.iter().all(|h| !h.partial),
            "one plain word: nothing to relax"
        );
        assert_eq!(only_filter_and_one_word.len(), 2);
    }

    #[test]
    fn neighbouring_words_in_a_row_rank_above_words_scattered() {
        let (mut conn, account) = remittances();
        let mut pair = titled("pair", &["INBOX"], 1, "aaa bbb then ccc somewhere");
        pair.snippet = String::new();
        let mut scattered = titled("scattered", &["INBOX"], 2, "aaa then ccc then bbb");
        scattered.snippet = String::new();
        let mut other_pair = titled("other-pair", &["INBOX"], 3, "ccc and aaa with bbb");
        other_pair.snippet = String::new();
        upsert_messages(&mut conn, account, &[pair, scattered, other_pair]).unwrap();
        let hits = typed(&conn, "aaa bbb ccc", SearchOrder::Best, None, 20);
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|h| !h.partial), "all three have every word");
        assert_eq!(
            hits[0].row.subject.as_deref(),
            Some("aaa bbb then ccc somewhere"),
            "aaa bbb in a row ranks first"
        );
    }

    #[test]
    fn the_tier_is_part_of_the_cursor_json() {
        let cursor = SearchCursor {
            tier: 1,
            date: 5,
            id: 9,
        };
        assert_eq!(
            serde_json::to_string(&SearchNext::After(cursor)).unwrap(),
            r#"{"after":{"tier":1,"date":5,"id":9}}"#
        );
    }

    // ---- actions and the outbox (schema V5, Phase 5) ----------------------------------------

    /// An account with the labels actions use, and a message with flags that follow its labels.
    fn acting() -> (Connection, i64) {
        let mut conn = memory();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        let labels = ["INBOX", "STARRED", "UNREAD", "TRASH", "SPAM"].map(label);
        sync_labels(&mut conn, account, &labels).unwrap();
        (conn, account)
    }

    /// A message whose `is_read` and `is_starred` follow its labels, as Gmail's do.
    fn flagged(remote_id: &str, labels: &[&str]) -> NewMessage {
        let mut m = message(remote_id, labels);
        m.is_read = !labels.contains(&"UNREAD");
        m.is_starred = labels.contains(&"STARRED");
        m
    }

    fn stored(conn: &mut Connection, account: i64, remote_id: &str, labels: &[&str]) -> i64 {
        upsert_messages(conn, account, &[flagged(remote_id, labels)]).unwrap();
        conn.query_row(
            "SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![account, remote_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The labels a message carries locally, sorted.
    fn labels_of(conn: &Connection, id: i64) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT l.remote_id FROM message_labels ml JOIN labels l ON l.id = ml.label_id
                 WHERE ml.message_id = ?1 ORDER BY l.remote_id",
            )
            .unwrap();
        stmt.query_map([id], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn change(add: &[&str], remove: &[&str]) -> LabelChange {
        LabelChange {
            add: add.iter().map(|s| s.to_string()).collect(),
            remove: remove.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn waiting(conn: &Connection, account: i64) -> Vec<PendingAction> {
        pending_for_account(conn, account).unwrap()
    }

    #[test]
    fn schema_v5_creates_the_outbox_table_without_foreign_keys() {
        let conn = memory();
        assert_eq!(count(&conn, "pending_actions"), 0);
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 7);
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'pending_actions'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!sql.to_uppercase().contains("REFERENCES"), "{sql}");
    }

    #[test]
    fn upgrading_a_version_4_database_adds_the_outbox_and_keeps_its_messages() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 4).unwrap();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        // The way a version 4 database stored it: the outbox table does not exist yet.
        conn.execute(
            "INSERT INTO messages (account_id, remote_id, thread_id, date, is_read, is_starred)
             VALUES (?1, 'm1', 't', 1, 1, 0)",
            [account],
        )
        .unwrap();

        migrations().to_latest(&mut conn).unwrap();

        assert_eq!(count_messages(&conn, account).unwrap(), 1);
        assert_eq!(count(&conn, "pending_actions"), 0);
    }

    #[test]
    fn upgrading_a_version_5_database_keeps_its_waiting_changes_ready_to_send() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 5).unwrap();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        // The way a version 5 database stored a waiting change: no `updated_at_ms` column yet.
        conn.execute(
            "INSERT INTO pending_actions (account_id, remote_id, add_labels, remove_labels, seq, created_at)
             VALUES (?1, 'm1', '[]', '[\"INBOX\"]', 1, 50)",
            [account],
        )
        .unwrap();

        migrations().to_latest(&mut conn).unwrap();

        let rows = waiting(&conn, account);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].created_at, rows[0].updated_at_ms), (50, 0));
        assert_eq!(
            claim_pending(&mut conn, account, 0).unwrap().len(),
            1,
            "old rows are past any hold"
        );
    }

    // The merge rules, without a database.

    #[test]
    fn a_change_that_undoes_the_waiting_one_cancels_it() {
        let star = change(&["STARRED"], &[]);
        assert!(
            star.then(&[], &["STARRED"], true).is_empty(),
            "star, unstar"
        );
        let archive = change(&[], &["INBOX"]);
        assert!(
            archive.then(&["INBOX"], &[], true).is_empty(),
            "archive, move to Inbox"
        );
        let spam = change(&["SPAM"], &["INBOX"]);
        assert!(
            spam.then(&["INBOX"], &["SPAM"], true).is_empty(),
            "spam, not spam"
        );
        let trash = change(&["TRASH"], &[]);
        assert!(
            trash.then(&[], &["TRASH"], true).is_empty(),
            "trash, restore"
        );
        let read = change(&[], &["UNREAD"]);
        assert!(read.then(&["UNREAD"], &[], true).is_empty(), "read, unread");
    }

    #[test]
    fn changes_to_different_labels_add_up() {
        let archive = change(&[], &["INBOX"]);
        assert_eq!(
            archive.then(&["TRASH"], &[], true),
            change(&["TRASH"], &["INBOX"])
        );
        let starred = archive.then(&["STARRED"], &["UNREAD"], true);
        assert_eq!(starred, change(&["STARRED"], &["INBOX", "UNREAD"]));
        assert_eq!(
            starred.then(&[], &["STARRED"], true),
            change(&[], &["INBOX", "UNREAD"]),
            "only the star is undone"
        );
    }

    #[test]
    fn repeating_a_change_changes_nothing() {
        let star = change(&["STARRED"], &[]);
        assert_eq!(star.then(&["STARRED"], &[], true), star);
        assert_eq!(star.then(&["STARRED"], &[], false), star);
    }

    #[test]
    fn an_undo_while_the_change_is_being_sent_is_recorded_not_cancelled() {
        let star = change(&["STARRED"], &[]);
        assert_eq!(
            star.then(&[], &["STARRED"], false),
            change(&[], &["STARRED"])
        );
        let archive = change(&[], &["INBOX"]);
        assert_eq!(
            archive.then(&["INBOX"], &[], false),
            change(&["INBOX"], &[])
        );
    }

    #[test]
    fn a_change_applies_to_labels_and_flags() {
        let (labels, is_read, is_starred) = change(&["STARRED", "TRASH"], &["INBOX", "UNREAD"])
            .applied_to(&strings(&["INBOX", "UNREAD"]), false, false);
        assert_eq!(labels, ["STARRED", "TRASH"]);
        assert!(is_read && is_starred);
        let (labels, is_read, is_starred) =
            change(&["UNREAD"], &["STARRED"]).applied_to(&strings(&["STARRED"]), true, true);
        assert_eq!(labels, ["UNREAD"]);
        assert!(!is_read && !is_starred);
        let untouched = change(&["TRASH"], &[]).applied_to(&strings(&["INBOX"]), true, true);
        assert_eq!(untouched, (strings(&["INBOX", "TRASH"]), true, true));
    }

    // Actions in the database.

    #[test]
    fn an_action_changes_labels_and_flags_at_once_and_returns_the_row() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX", "UNREAD"]);

        let row = enqueue_action(&mut conn, id, &["STARRED"], &["UNREAD"], 100000).unwrap();

        assert!(row.is_read && row.is_starred);
        assert_eq!(row.id, id);
        assert_eq!(labels_of(&conn, id), ["INBOX", "STARRED"]);
        let header = get_message_header(&conn, id).unwrap().unwrap();
        assert!(header.is_read && header.is_starred);
        let listed = list_messages(&conn, None, &Membership::HasLabel("INBOX"), None, 10).unwrap();
        assert_eq!(listed, [row]);
    }

    #[test]
    fn an_action_leaves_the_net_change_in_the_outbox() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);

        enqueue_action(&mut conn, id, &[], &["INBOX"], 100000).unwrap();

        let rows = waiting(&conn, account);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!((row.account_id, row.remote_id.as_str()), (account, "m1"));
        assert_eq!(row.change, change(&[], &["INBOX"]));
        assert_eq!((row.seq, row.created_at, row.attempts), (1, 100, 0));
        assert_eq!(row.last_error, None);
        assert_eq!(count_pending(&conn, Some(account)).unwrap(), 1);
        assert_eq!(count_pending(&conn, None).unwrap(), 1);
    }

    #[test]
    fn there_is_one_row_per_message_and_every_merge_bumps_seq() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        let other = stored(&mut conn, account, "m2", &["INBOX"]);

        enqueue_action(&mut conn, id, &[], &["INBOX"], 100000).unwrap();
        enqueue_action(&mut conn, id, &["TRASH"], &[], 200000).unwrap();
        enqueue_action(&mut conn, other, &["STARRED"], &[], 300000).unwrap();

        let rows = waiting(&conn, account);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].change,
            change(&["TRASH"], &["INBOX"]),
            "archive then trash"
        );
        assert_eq!(rows[0].seq, 2);
        assert_eq!(rows[0].created_at, 100, "the row keeps its first time");
        assert_eq!(rows[1].remote_id, "m2");
        assert_eq!(rows[1].seq, 1);
        assert_eq!(labels_of(&conn, id), ["TRASH"]);
    }

    #[test]
    fn star_then_unstar_leaves_nothing_to_send_and_the_message_as_it_was() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);

        enqueue_action(&mut conn, id, &["STARRED"], &[], 100000).unwrap();
        assert_eq!(count_pending(&conn, None).unwrap(), 1);
        let row = enqueue_action(&mut conn, id, &[], &["STARRED"], 101000).unwrap();

        assert_eq!(count_pending(&conn, None).unwrap(), 0);
        assert!(!row.is_starred);
        assert_eq!(labels_of(&conn, id), ["INBOX"]);
    }

    #[test]
    fn archive_then_move_to_inbox_and_spam_then_not_spam_cancel_out() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();
        enqueue_action(&mut conn, id, &["INBOX"], &[], 2000).unwrap();
        assert_eq!(count_pending(&conn, None).unwrap(), 0);

        enqueue_action(&mut conn, id, &["SPAM"], &["INBOX"], 3000).unwrap();
        assert_eq!(labels_of(&conn, id), ["SPAM"]);
        enqueue_action(&mut conn, id, &["INBOX"], &["SPAM"], 4000).unwrap();
        assert_eq!(count_pending(&conn, None).unwrap(), 0);
        assert_eq!(labels_of(&conn, id), ["INBOX"]);
    }

    #[test]
    fn an_action_with_no_labels_creates_no_row() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &[], 1000).unwrap();
        assert_eq!(count_pending(&conn, None).unwrap(), 0);
    }

    #[test]
    fn an_action_on_an_unknown_message_fails_and_writes_nothing() {
        let (mut conn, _) = acting();
        let result = enqueue_action(&mut conn, 999, &["STARRED"], &[], 1000);
        assert!(matches!(result, Err(rusqlite::Error::QueryReturnedNoRows)));
        assert_eq!(count(&conn, "pending_actions"), 0);
    }

    #[test]
    fn flags_follow_the_change_even_when_the_account_lacks_the_label() {
        let mut conn = memory();
        let account = upsert_account(&conn, "gmail", "me@example.com").unwrap();
        sync_labels(&mut conn, account, &[label("INBOX")]).unwrap();
        let id = stored(&mut conn, account, "m1", &["INBOX", "UNREAD"]);
        assert!(!message_row(&conn, id).unwrap().unwrap().is_read);

        let row = enqueue_action(&mut conn, id, &["STARRED"], &["UNREAD"], 1000).unwrap();

        assert!(row.is_read && row.is_starred);
        assert_eq!(labels_of(&conn, id), ["INBOX"], "no STARRED label to link");
    }

    #[test]
    fn a_new_action_resets_the_failure_count() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();
        assert_eq!(fail_pending(&conn, account, "m1", "boom").unwrap(), 1);
        assert_eq!(fail_pending(&conn, account, "m1", "boom again").unwrap(), 2);
        let row = &waiting(&conn, account)[0];
        assert_eq!(
            (row.attempts, row.last_error.as_deref()),
            (2, Some("boom again"))
        );

        enqueue_action(&mut conn, id, &["STARRED"], &[], 2000).unwrap();

        let row = &waiting(&conn, account)[0];
        assert_eq!((row.attempts, row.last_error.clone()), (0, None));
        assert_eq!(fail_pending(&conn, account, "nobody", "x").unwrap(), 0);
    }

    // The undo hold.

    #[test]
    fn an_action_stores_its_time_in_milliseconds() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);

        enqueue_action(&mut conn, id, &[], &["INBOX"], 12_345).unwrap();

        let row = &waiting(&conn, account)[0];
        assert_eq!((row.created_at, row.updated_at_ms), (12, 12_345));
    }

    #[test]
    fn a_young_change_is_not_picked_and_an_old_one_is() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 10_000).unwrap();

        // Ready means: last changed at or before the given time.
        assert!(claim_pending(&mut conn, account, 9_999).unwrap().is_empty());
        assert_eq!(count_pending(&conn, None).unwrap(), 1, "it still waits");
        assert!(
            !waiting(&conn, account).is_empty(),
            "a refused pick marks nothing as sent"
        );
        let picked = claim_pending(&mut conn, account, 10_000).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].updated_at_ms, 10_000);
    }

    #[test]
    fn the_ready_count_follows_the_hold_and_the_picks() {
        let (mut conn, account) = acting();
        let old = stored(&mut conn, account, "old", &["INBOX"]);
        let young = stored(&mut conn, account, "young", &["INBOX"]);
        enqueue_action(&mut conn, old, &[], &["INBOX"], 1_000).unwrap();
        enqueue_action(&mut conn, young, &[], &["INBOX"], 9_000).unwrap();

        assert_eq!(count_pending_ready(&conn, account, 500).unwrap(), 0);
        assert_eq!(count_pending_ready(&conn, account, 5_000).unwrap(), 1);
        assert_eq!(count_pending_ready(&conn, account, i64::MAX).unwrap(), 2);
        assert_eq!(count_pending(&conn, Some(account)).unwrap(), 2, "both wait");

        claim_pending(&mut conn, account, 5_000).unwrap();
        assert_eq!(
            count_pending_ready(&conn, account, 5_000).unwrap(),
            0,
            "a picked row is being sent"
        );
    }

    #[test]
    fn only_the_old_rows_are_picked_and_marked_as_sent() {
        let (mut conn, account) = acting();
        let old = stored(&mut conn, account, "old", &["INBOX"]);
        let young = stored(&mut conn, account, "young", &["INBOX"]);
        enqueue_action(&mut conn, old, &[], &["INBOX"], 1_000).unwrap();
        enqueue_action(&mut conn, young, &[], &["INBOX"], 9_000).unwrap();

        let picked = claim_pending(&mut conn, account, 5_000).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].remote_id, "old");

        // The young row was not marked: it is picked once it is old enough.
        let later = claim_pending(&mut conn, account, 9_000).unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].remote_id, "young");
    }

    #[test]
    fn a_merge_makes_the_row_young_again() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1_000).unwrap();
        enqueue_action(&mut conn, id, &["STARRED"], &[], 8_000).unwrap();

        let row = &waiting(&conn, account)[0];
        assert_eq!((row.seq, row.updated_at_ms), (2, 8_000));
        assert_eq!(row.created_at, 1, "the row keeps its first time");
        assert!(
            claim_pending(&mut conn, account, 5_000).unwrap().is_empty(),
            "the first change was old enough, the merged row is not"
        );
        assert_eq!(claim_pending(&mut conn, account, 8_000).unwrap().len(), 1);
    }

    // Sending: picking, finishing, giving back.

    #[test]
    fn a_picked_change_is_not_picked_again_until_it_is_given_back() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();

        let first = claim_pending(&mut conn, account, i64::MAX).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].remote_id.as_str(), first[0].seq), ("m1", 1));
        assert!(
            claim_pending(&mut conn, account, i64::MAX)
                .unwrap()
                .is_empty()
        );
        assert_eq!(count_pending(&conn, None).unwrap(), 1, "still waiting");

        release_pending(&mut conn, account, &strings(&["m1"])).unwrap();
        assert_eq!(
            claim_pending(&mut conn, account, i64::MAX).unwrap().len(),
            1
        );
        release_all_pending(&conn).unwrap();
        assert_eq!(
            claim_pending(&mut conn, account, i64::MAX).unwrap().len(),
            1
        );
    }

    #[test]
    fn picking_covers_one_account_only() {
        let (mut conn, a) = acting();
        let b = upsert_account(&conn, "gmail", "b@example.com").unwrap();
        sync_labels(&mut conn, b, &[label("INBOX")]).unwrap();
        let ma = stored(&mut conn, a, "m1", &["INBOX"]);
        let mb = stored(&mut conn, b, "m1", &["INBOX"]);
        enqueue_action(&mut conn, ma, &[], &["INBOX"], 1000).unwrap();
        enqueue_action(&mut conn, mb, &[], &["INBOX"], 1000).unwrap();

        assert_eq!(claim_pending(&mut conn, a, i64::MAX).unwrap().len(), 1);
        assert_eq!(claim_pending(&mut conn, b, i64::MAX).unwrap().len(), 1);
        assert_eq!(count_pending(&conn, Some(a)).unwrap(), 1);
        assert_eq!(count_pending(&conn, Some(b)).unwrap(), 1);
    }

    #[test]
    fn finishing_with_the_same_seq_deletes_the_row() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();
        let picked = claim_pending(&mut conn, account, i64::MAX).unwrap();

        let removed = finish_pending(&mut conn, account, "m1", picked[0].seq, None).unwrap();

        assert!(removed);
        assert_eq!(count_pending(&conn, None).unwrap(), 0);
        assert_eq!(
            labels_of(&conn, id),
            Vec::<String>::new(),
            "click-time labels stand"
        );
    }

    #[test]
    fn finishing_after_a_newer_action_keeps_the_new_row() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();
        let picked = claim_pending(&mut conn, account, i64::MAX).unwrap();
        // The user acts again while the first change is on its way.
        enqueue_action(&mut conn, id, &["STARRED"], &[], 2000).unwrap();

        let removed = finish_pending(&mut conn, account, "m1", picked[0].seq, None).unwrap();

        assert!(!removed);
        let rows = waiting(&conn, account);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seq, 2);
        assert_eq!(rows[0].change, change(&["STARRED"], &["INBOX"]));
        assert_eq!(
            claim_pending(&mut conn, account, i64::MAX).unwrap().len(),
            1,
            "given back, so it is sent again"
        );
    }

    #[test]
    fn an_undo_while_sending_is_not_lost() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap(); // archive
        let picked = claim_pending(&mut conn, account, i64::MAX).unwrap(); // on its way to Gmail
        enqueue_action(&mut conn, id, &["INBOX"], &[], 2000).unwrap(); // move to Inbox again

        assert_eq!(
            count_pending(&conn, None).unwrap(),
            1,
            "Gmail still has to hear of it"
        );
        assert!(!finish_pending(&mut conn, account, "m1", picked[0].seq, None).unwrap());

        let again = claim_pending(&mut conn, account, i64::MAX).unwrap();
        assert_eq!(again[0].change, change(&["INBOX"], &[]));
        assert_eq!(labels_of(&conn, id), ["INBOX"]);
    }

    #[test]
    fn finishing_stores_the_labels_gmail_reports() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX", "UNREAD"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();
        let picked = claim_pending(&mut conn, account, i64::MAX).unwrap();

        // Gmail says the message also got starred on the web.
        let reported = strings(&["STARRED", "UNREAD"]);
        finish_pending(&mut conn, account, "m1", picked[0].seq, Some(&reported)).unwrap();

        assert_eq!(labels_of(&conn, id), ["STARRED", "UNREAD"]);
        let row = message_row(&conn, id).unwrap().unwrap();
        assert!(row.is_starred && !row.is_read);
        assert_eq!(count_pending(&conn, None).unwrap(), 0);
    }

    #[test]
    fn reported_labels_keep_a_newer_waiting_change_on_top() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX", "UNREAD"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();
        let picked = claim_pending(&mut conn, account, i64::MAX).unwrap();
        enqueue_action(&mut conn, id, &["STARRED"], &["UNREAD"], 2000).unwrap();

        let reported = strings(&["UNREAD"]); // Gmail's answer to the first change
        finish_pending(&mut conn, account, "m1", picked[0].seq, Some(&reported)).unwrap();

        assert_eq!(labels_of(&conn, id), ["STARRED"]);
        let row = message_row(&conn, id).unwrap().unwrap();
        assert!(row.is_starred && row.is_read);
    }

    #[test]
    fn finishing_a_row_that_is_gone_does_nothing() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        assert!(!finish_pending(&mut conn, account, "m1", 1, Some(&strings(&["TRASH"]))).unwrap());
        assert_eq!(
            labels_of(&conn, id),
            ["INBOX"],
            "labels untouched without a row"
        );
    }

    #[test]
    fn a_dropped_change_leaves_the_local_labels_alone() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &[], &["INBOX"], 1000).unwrap();

        drop_pending(&conn, account, "m1").unwrap();

        assert_eq!(count_pending(&conn, None).unwrap(), 0);
        assert_eq!(labels_of(&conn, id), Vec::<String>::new());
    }

    // Many messages at once.

    #[test]
    fn only_a_real_change_is_made() {
        let labels = strings(&["INBOX", "STARRED"]);
        let real = |add: &[&str], remove: &[&str], is_read, is_starred| {
            LabelChange::really_changing(add, remove, &labels, is_read, is_starred)
        };
        assert_eq!(real(&["STARRED"], &[], true, true), change(&[], &[]));
        assert_eq!(
            real(&["STARRED"], &[], true, false),
            change(&["STARRED"], &[])
        );
        assert_eq!(real(&[], &["UNREAD"], true, true), change(&[], &[]), "read");
        assert_eq!(
            real(&[], &["UNREAD"], false, true),
            change(&[], &["UNREAD"])
        );
        assert_eq!(
            real(&["TRASH"], &["INBOX"], true, true),
            change(&["TRASH"], &["INBOX"])
        );
        assert_eq!(
            real(&["TRASH"], &["SPAM"], true, true),
            change(&["TRASH"], &[]),
            "SPAM was not there to remove"
        );
        assert_eq!(
            change(&["TRASH"], &["INBOX"]).reversed(),
            change(&["INBOX"], &["TRASH"])
        );
    }

    #[test]
    fn many_messages_change_in_one_transaction_and_report_what_changed() {
        let (mut conn, account) = acting();
        let one = stored(&mut conn, account, "m1", &["INBOX"]);
        let two = stored(&mut conn, account, "m2", &["INBOX", "STARRED"]);

        let applied = enqueue_actions(&mut conn, &[one, two], &["STARRED"], &[], 5000)
            .unwrap()
            .unwrap();

        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].row.id, one);
        assert_eq!(applied[0].made, change(&["STARRED"], &[]));
        assert_eq!(applied[1].made, change(&[], &[]), "already starred");
        assert!(applied[0].row.is_starred && applied[1].row.is_starred);
        let rows = waiting(&conn, account);
        assert_eq!(rows.len(), 1, "only the message that changed has a row");
        assert_eq!(rows[0].remote_id, "m1");
    }

    #[test]
    fn an_unknown_id_rolls_everything_back() {
        let (mut conn, account) = acting();
        let one = stored(&mut conn, account, "m1", &["INBOX"]);

        let result = enqueue_actions(&mut conn, &[one, 4242], &[], &["INBOX"], 5000).unwrap();

        assert_eq!(result, Err(UnknownMessage(4242)));
        assert_eq!(labels_of(&conn, one), ["INBOX"], "m1 kept its label");
        assert_eq!(count_pending(&conn, None).unwrap(), 0);
    }

    #[test]
    fn the_same_id_twice_is_applied_once() {
        let (mut conn, account) = acting();
        let one = stored(&mut conn, account, "m1", &["INBOX"]);

        let applied = enqueue_actions(&mut conn, &[one, one], &[], &["INBOX"], 5000)
            .unwrap()
            .unwrap();

        assert_eq!(applied.len(), 1);
        assert_eq!(waiting(&conn, account)[0].seq, 1);
    }

    #[test]
    fn a_change_per_message_is_applied_through_the_same_path() {
        let (mut conn, account) = acting();
        let one = stored(&mut conn, account, "m1", &["INBOX"]);
        let two = stored(&mut conn, account, "m2", &["INBOX"]);
        let changes = [
            MessageChange {
                message_id: one,
                change: change(&["STARRED"], &[]),
            },
            MessageChange {
                message_id: two,
                change: change(&[], &["INBOX"]),
            },
        ];

        let applied = enqueue_changes(&mut conn, &changes, 5000).unwrap().unwrap();

        assert_eq!(applied.len(), 2);
        assert_eq!(labels_of(&conn, one), ["INBOX", "STARRED"]);
        assert_eq!(labels_of(&conn, two), Vec::<String>::new());
        assert_eq!(waiting(&conn, account).len(), 2);
    }

    // The outbox and sync.

    #[test]
    fn a_sync_cannot_undo_a_waiting_change() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX", "UNREAD"]);
        enqueue_action(
            &mut conn,
            id,
            &["STARRED", "TRASH"],
            &["INBOX", "UNREAD"],
            1000,
        )
        .unwrap();

        // Gmail still reports the old labels.
        upsert_messages(&mut conn, account, &[flagged("m1", &["INBOX", "UNREAD"])]).unwrap();

        assert_eq!(labels_of(&conn, id), ["STARRED", "TRASH"]);
        let row = message_row(&conn, id).unwrap().unwrap();
        assert!(row.is_starred && row.is_read);
        assert_eq!(count_pending(&conn, None).unwrap(), 1, "still waiting");
    }

    #[test]
    fn a_sync_keeps_what_gmail_says_about_labels_the_change_does_not_touch() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &["STARRED"], &[], 1000).unwrap();

        // Meanwhile Gmail's web UI marked the message unread.
        upsert_messages(&mut conn, account, &[flagged("m1", &["INBOX", "UNREAD"])]).unwrap();

        assert_eq!(labels_of(&conn, id), ["INBOX", "STARRED", "UNREAD"]);
        let row = message_row(&conn, id).unwrap().unwrap();
        assert!(row.is_starred && !row.is_read);
    }

    #[test]
    fn once_the_change_is_sent_a_sync_is_believed_again() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &["STARRED"], &[], 1000).unwrap();
        let picked = claim_pending(&mut conn, account, i64::MAX).unwrap();
        finish_pending(&mut conn, account, "m1", picked[0].seq, None).unwrap();

        upsert_messages(&mut conn, account, &[flagged("m1", &["INBOX"])]).unwrap();

        assert!(!message_row(&conn, id).unwrap().unwrap().is_starred);
    }

    #[test]
    fn a_sync_only_touches_the_message_that_has_a_waiting_change() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        let other = stored(&mut conn, account, "m2", &["INBOX"]);
        enqueue_action(&mut conn, id, &["STARRED"], &[], 1000).unwrap();

        upsert_messages(&mut conn, account, &[flagged("m2", &["INBOX"])]).unwrap();

        assert!(!message_row(&conn, other).unwrap().unwrap().is_starred);
    }

    #[test]
    fn a_waiting_change_belongs_to_its_account() {
        let (mut conn, a) = acting();
        let b = upsert_account(&conn, "gmail", "b@example.com").unwrap();
        sync_labels(&mut conn, b, &["INBOX", "STARRED"].map(label)).unwrap();
        let ma = stored(&mut conn, a, "same", &["INBOX"]);
        enqueue_action(&mut conn, ma, &["STARRED"], &[], 1000).unwrap();

        upsert_messages(&mut conn, b, &[flagged("same", &["INBOX"])]).unwrap();

        let in_b: bool = conn
            .query_row(
                "SELECT is_starred FROM messages WHERE account_id = ?1 AND remote_id = 'same'",
                [b],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!in_b, "account a's waiting star does not reach account b");
    }

    // Integrity: no orphan rows.

    #[test]
    fn deleting_a_message_removes_its_waiting_change_only() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        let other = stored(&mut conn, account, "m2", &["INBOX"]);
        enqueue_action(&mut conn, id, &["STARRED"], &[], 1000).unwrap();
        enqueue_action(&mut conn, other, &["STARRED"], &[], 1000).unwrap();

        delete_messages(&mut conn, account, &strings(&["m1"])).unwrap();

        let rows = waiting(&conn, account);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remote_id, "m2");
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn deleting_an_account_removes_its_waiting_changes_only() {
        let (mut conn, a) = acting();
        let b = upsert_account(&conn, "gmail", "b@example.com").unwrap();
        sync_labels(&mut conn, b, &["INBOX", "STARRED"].map(label)).unwrap();
        let ma = stored(&mut conn, a, "m1", &["INBOX"]);
        let mb = stored(&mut conn, b, "m1", &["INBOX"]);
        enqueue_action(&mut conn, ma, &["STARRED"], &[], 1000).unwrap();
        enqueue_action(&mut conn, mb, &["STARRED"], &[], 1000).unwrap();

        delete_account(&mut conn, a).unwrap();

        assert_eq!(count_pending(&conn, Some(a)).unwrap(), 0);
        assert_eq!(count_pending(&conn, Some(b)).unwrap(), 1);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    #[test]
    fn the_sweep_removes_waiting_changes_whose_message_is_gone() {
        let (mut conn, account) = acting();
        let id = stored(&mut conn, account, "m1", &["INBOX"]);
        enqueue_action(&mut conn, id, &["STARRED"], &[], 1000).unwrap();
        // A delete path that forgot its cleanup.
        conn.execute("DELETE FROM messages WHERE id = ?1", [id])
            .unwrap();

        assert_eq!(
            sweep_orphans(&conn).unwrap(),
            4,
            "two links, the index row and the waiting change"
        );
        assert_eq!(count(&conn, "pending_actions"), 0);
        assert_eq!(sweep_orphans(&conn).unwrap(), 0);
    }

    // The Starred section.

    /// m1 to m5, newest first by number: m1 (date 50) is the newest. m1, m3 and m5 are starred.
    fn with_stars() -> (Connection, i64) {
        let (mut conn, account) = acting();
        for (n, starred) in [(1, true), (2, false), (3, true), (4, false), (5, true)] {
            let mut m = flagged(
                &format!("m{n}"),
                if starred {
                    &["INBOX", "STARRED"]
                } else {
                    &["INBOX"]
                },
            );
            m.date = 60 - n * 10;
            m.subject = Some(format!("m{n}"));
            upsert_messages(&mut conn, account, &[m]).unwrap();
        }
        (conn, account)
    }

    #[test]
    fn the_starred_section_lists_the_starred_messages_newest_first_with_their_number() {
        let (conn, account) = with_stars();
        let inbox = Membership::HasLabel("INBOX");

        let (rows, total) = list_starred(&conn, Some(account), &inbox, 100).unwrap();

        assert_eq!(subjects(&rows), ["m1", "m3", "m5"]);
        assert_eq!(total, 3);
        let (capped, total) = list_starred(&conn, None, &inbox, 2).unwrap();
        assert_eq!(subjects(&capped), ["m1", "m3"], "the newest ones");
        assert_eq!(total, 3, "the number counts all of them");
    }

    #[test]
    fn a_starred_message_is_in_the_section_or_the_list_never_both() {
        let (conn, _) = with_stars();
        let inbox = Membership::HasLabel("INBOX");

        let (starred, _) = list_starred(&conn, None, &inbox, 100).unwrap();
        let rest =
            list_messages_by_star(&conn, None, &inbox, None, 100, StarFilter::Without).unwrap();
        let all = list_messages(&conn, None, &inbox, None, 100).unwrap();

        assert_eq!(subjects(&rest), ["m2", "m4"]);
        let mut both: Vec<i64> = starred.iter().chain(&rest).map(|r| r.id).collect();
        both.sort_unstable();
        let mut every: Vec<i64> = all.iter().map(|r| r.id).collect();
        every.sort_unstable();
        assert_eq!(
            both, every,
            "together they are the whole folder, with no repeats"
        );
    }

    #[test]
    fn paging_the_list_without_stars_uses_the_same_cursor() {
        let (conn, _) = with_stars();
        let inbox = Membership::HasLabel("INBOX");
        let first =
            list_messages_by_star(&conn, None, &inbox, None, 1, StarFilter::Without).unwrap();
        let cursor = Cursor {
            date: first[0].date,
            id: first[0].id,
        };
        let second =
            list_messages_by_star(&conn, None, &inbox, Some(cursor), 1, StarFilter::Without)
                .unwrap();
        assert_eq!(
            (subjects(&first), subjects(&second)),
            (vec!["m2".to_string()], vec!["m4".to_string()])
        );
        let all = list_messages(&conn, None, &inbox, None, 100).unwrap();
        assert_eq!(all.len(), 5, "the plain list is unchanged");
    }

    #[test]
    fn starring_moves_a_message_into_the_section_and_unstarring_moves_it_back() {
        let (mut conn, _) = with_stars();
        let inbox = Membership::HasLabel("INBOX");
        let id: i64 = conn
            .query_row("SELECT id FROM messages WHERE remote_id = 'm2'", [], |r| {
                r.get(0)
            })
            .unwrap();

        enqueue_action(&mut conn, id, &["STARRED"], &[], 1000).unwrap();
        let (starred, total) = list_starred(&conn, None, &inbox, 100).unwrap();
        assert_eq!(
            (subjects(&starred), total),
            (strings(&["m1", "m2", "m3", "m5"]), 4)
        );

        enqueue_action(&mut conn, id, &[], &["STARRED"], 2000).unwrap();
        let rest =
            list_messages_by_star(&conn, None, &inbox, None, 100, StarFilter::Without).unwrap();
        assert_eq!(subjects(&rest), ["m2", "m4"], "back at its date position");
    }

    #[test]
    fn the_starred_section_follows_the_folder_and_account() {
        let (mut conn, a) = with_stars();
        let b = upsert_account(&conn, "gmail", "b@example.com").unwrap();
        sync_labels(&mut conn, b, &["INBOX", "STARRED"].map(label)).unwrap();
        upsert_messages(&mut conn, b, &[flagged("b1", &["INBOX", "STARRED"])]).unwrap();
        let archive = Membership::HasNoneOf(&["INBOX", "SENT"]);
        upsert_messages(&mut conn, a, &[flagged("old", &["STARRED"])]).unwrap();

        let inbox = Membership::HasLabel("INBOX");
        assert_eq!(list_starred(&conn, Some(a), &inbox, 100).unwrap().1, 3);
        assert_eq!(list_starred(&conn, Some(b), &inbox, 100).unwrap().1, 1);
        assert_eq!(list_starred(&conn, None, &inbox, 100).unwrap().1, 4);
        let (rows, total) = list_starred(&conn, Some(a), &archive, 100).unwrap();
        assert_eq!(
            (subjects(&rows), total),
            (strings(&["hi"]), 1),
            "Archive holds `old`"
        );
    }

    #[test]
    fn a_label_folder_without_trashed_and_spam_leaves_them_out_in_sql_too() {
        let (mut conn, account) = acting();
        // `acting()` has no SENT label: add it.
        sync_labels(
            &mut conn,
            account,
            &["INBOX", "STARRED", "UNREAD", "TRASH", "SPAM", "SENT"].map(label),
        )
        .unwrap();
        for (id, labels) in [
            ("s1", vec!["SENT"]),
            ("s2", vec!["SENT", "TRASH"]),
            ("s3", vec!["SENT", "SPAM"]),
        ] {
            let mut m = flagged(id, &[]);
            m.label_ids = labels.iter().map(|s| s.to_string()).collect();
            m.subject = Some(id.into());
            upsert_messages(&mut conn, account, &[m]).unwrap();
        }
        let sent = Membership::HasLabelButNone("SENT", &["SPAM", "TRASH"]);

        let rows = list_messages(&conn, Some(account), &sent, None, 10).unwrap();
        assert_eq!(subjects(&rows), ["s1"]);
        assert_eq!(count_folder(&conn, account, &sent).unwrap(), 1);
        assert_eq!(
            folder_remote_ids(&conn, account, &sent).unwrap(),
            HashSet::from(["s1".to_string()])
        );
        let all = list_messages(&conn, None, &sent, None, 10).unwrap();
        assert_eq!(subjects(&all), ["s1"], "the unified view too");
        assert!(sent.matches(&strings(&["SENT"])));
        assert!(!sent.matches(&strings(&["SENT", "TRASH"])));
        assert!(!sent.matches(&strings(&["INBOX"])));
    }
}
