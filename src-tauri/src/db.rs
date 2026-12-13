//! SQLite storage. The schema is the abstraction: provider code writes here, the UI reads from here.
//! All SQL in the app lives in this module.
//!
//! There are no foreign keys, on purpose (see PLAN.md, "Integrity rules"). Relations are kept
//! by the delete functions below, which remove child rows in the same transaction as their
//! parents. `PRAGMA foreign_keys` is never turned on. Do not run `DELETE` anywhere else.

use log::warn;
use rusqlite::{
    Connection, OptionalExtension, Transaction, params, params_from_iter, types::Value,
};
use rusqlite_migration::{M, Migrations};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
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

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![M::up(SCHEMA_V1), M::up(SCHEMA_V2), M::up(SCHEMA_V3)])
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

/// A stored message header with everything the reader needs, plus the ids to fetch its body.
#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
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
    pub is_read: bool,
    pub is_starred: bool,
}

/// A body as the provider module hands it over. `html` is already sanitized.
#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
pub struct NewBody {
    pub html: Option<String>,
    pub text: Option<String>,
    pub had_remote_content: bool,
    pub truncated: bool,
}

#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
pub struct NewAttachment {
    pub remote_part_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
}

/// A stored body with its attachments.
#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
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

#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredAttachment {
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
pub enum Membership<'a> {
    /// Carries this label.
    HasLabel(&'a str),
    /// Carries none of these labels.
    HasNoneOf(&'a [&'a str]),
}

impl Membership<'_> {
    /// Whether a message with these labels is in the folder.
    pub fn matches(&self, labels: &[String]) -> bool {
        match self {
            Membership::HasLabel(label) => labels.iter().any(|l| l == label),
            Membership::HasNoneOf(excluded) => {
                !labels.iter().any(|l| excluded.contains(&l.as_str()))
            }
        }
    }

    /// The `WHERE` condition on `messages m` that selects the folder's messages, with its parameters.
    /// `account` limits it to one account; `None` spans all accounts (the unified view). Label
    /// remote ids such as `INBOX` are the same strings in every Gmail account.
    /// Placeholders are numbered from `?1`; the caller continues after `params.len()`.
    fn filter(&self, account: Option<i64>) -> (String, Vec<Value>) {
        let (negate, labels) = match self {
            Membership::HasLabel(label) => ("", vec![*label]),
            Membership::HasNoneOf(labels) => ("NOT ", labels.to_vec()),
        };
        let mut params: Vec<Value> = Vec::new();
        let mut sql = String::new();
        if let Some(id) = account {
            params.push(Value::Integer(id));
            sql.push_str("m.account_id = ?1 AND ");
        }
        let first = params.len() + 1;
        let marks: Vec<String> = (first..first + labels.len())
            .map(|i| format!("?{i}"))
            .collect();
        sql.push_str(&format!(
            "{negate}EXISTS (
                SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id
                WHERE ml.message_id = m.id AND l.remote_id IN ({}))",
            marks.join(", ")
        ));
        params.extend(labels.into_iter().map(|l| Value::Text(l.to_string())));
        (sql, params)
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
    for table in ["messages", "labels", "sync_state"] {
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

/// Inserts or updates messages and replaces their label links, in one transaction.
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
                m.to_addrs, m.cc_addrs, m.bcc_addrs, m.date, m.snippet, m.is_read, m.is_starred
            ],
            |r| r.get(0),
        )?;
        tx.execute(
            "DELETE FROM message_labels WHERE message_id = ?1",
            [message_id],
        )?;
        for remote_label in &m.label_ids {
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

/// Removes messages with their label links, body and attachments, in one transaction. Unknown
/// ids are ignored.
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
            "DELETE FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
        )?;
    }
    tx.commit()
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

/// One page of messages in the folder, newest first. `account` limits the list to one account;
/// `None` merges all accounts. `after` is the last row of the previous page (keyset paging,
/// so the pages stay stable while a sync inserts rows).
pub fn list_messages(
    conn: &Connection,
    account: Option<i64>,
    folder: &Membership,
    after: Option<Cursor>,
    limit: i64,
) -> rusqlite::Result<Vec<MessageRow>> {
    let (filter, mut params) = folder.filter(account);
    let mut sql = format!(
        "SELECT m.id, m.account_id, a.email, m.subject, m.from_name, m.from_addr,
                m.date, m.snippet, m.is_read, m.is_starred, b.message_id IS NOT NULL
         FROM messages m JOIN accounts a ON a.id = m.account_id
              LEFT JOIN message_bodies b ON b.message_id = m.id
         WHERE {filter}"
    );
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
    stmt.query_map(params_from_iter(params), |r| {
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
    })?
    .collect()
}

/// One stored message header, or `None` when there is no such message.
#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
pub fn get_message_header(
    conn: &Connection,
    message_id: i64,
) -> rusqlite::Result<Option<MessageHeader>> {
    conn.query_row(
        "SELECT m.id, m.account_id, a.email, m.remote_id, m.subject, m.from_name, m.from_addr,
                m.to_addrs, m.cc_addrs, m.bcc_addrs, m.date, m.is_read, m.is_starred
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
                is_read: r.get(11)?,
                is_starred: r.get(12)?,
            })
        },
    )
    .optional()
}

// ---- bodies ---------------------------------------------------------------------------------

/// Stores the body and attachment list of a message, replacing any earlier ones, in one
/// transaction. Fails with `QueryReturnedNoRows` when the message no longer exists (it was
/// deleted by a sync while its body was downloading).
#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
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
            "INSERT INTO attachments (message_id, remote_part_id, filename, mime_type, size,
                                      content_id, is_inline)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_id,
                a.remote_part_id,
                a.filename,
                a.mime_type,
                a.size,
                a.content_id,
                a.is_inline
            ],
        )?;
    }
    tx.commit()
}

/// The stored body of a message with its attachments, or `None` when it was never opened.
#[cfg_attr(not(test), allow(dead_code))] // TEMPORARY: used from step 4 of the Phase 3 plan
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
        "SELECT filename, mime_type, size, content_id, is_inline
         FROM attachments WHERE message_id = ?1 ORDER BY id",
    )?;
    body.attachments = stmt
        .query_map([message_id], |r| {
            Ok(StoredAttachment {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                size: r.get(2)?,
                content_id: r.get(3)?,
                is_inline: r.get(4)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Some(body))
}

pub fn count_messages(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM messages WHERE account_id = ?1",
        [account_id],
        |r| r.get(0),
    )
}

/// Deletes rows whose message or label no longer exists: label links, bodies and attachments.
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
    Ok(removed)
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
        assert_eq!(sweep_orphans(&conn).unwrap(), 1);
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
            filename: name.into(),
            mime_type: "application/pdf".into(),
            size: 10,
            content_id: None,
            is_inline: false,
        }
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
        // One body, two attachments, and m1's two label links.
        assert_eq!(sweep_orphans(&conn).unwrap(), 5);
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
        upsert_messages(&mut conn, account, &[message("m1", &["INBOX"])]).unwrap();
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
        assert_eq!(after, 3);
    }
}
