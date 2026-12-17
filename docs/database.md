# Database design

Engine: SQLite through `rusqlite` 0.43 (`bundled`). File: `~/.local/share/dev.patra.app/patra.db` (plus `-wal` and `-shm`). All SQL is in `src-tauri/src/db.rs`.

Why these choices: [decisions.md](decisions.md) ADR-002 to ADR-007.

## 1. Connection setup

`Db::init` runs, in order:

| Step | Setting | Reason |
|---|---|---|
| 1 | `PRAGMA foreign_keys = OFF` | Bundled SQLite defaults to ON. No FKs by design (ADR-005). Tested. |
| 2 | `PRAGMA synchronous = NORMAL` | Safe with WAL, avoids an fsync per commit. |
| 3 | `PRAGMA busy_timeout = 5000` | Wait up to 5 s on a locked DB instead of failing. |
| 4 | `PRAGMA journal_mode = WAL` | Readers do not block the writer. |
| 5 | `migrations().to_latest()` | Apply pending schema versions. |

Access model: one `Connection` in `Arc<Mutex<_>>`. `Db::run(closure)` runs the closure on a blocking thread with the lock held. So all DB work is serialized, including syncs of several accounts running in parallel and message-list queries. (The plan says "one writer, many readers": separate reader connections are not built yet, see KI-11.)

## 2. Entity relationship

Relations are enforced by code, not by SQLite.

```mermaid
erDiagram
    accounts ||--o{ labels : "labels.account_id"
    accounts ||--o{ messages : "messages.account_id"
    accounts ||--o{ sync_state : "sync_state.account_id"
    accounts ||--o{ pending_actions : "pending_actions.account_id"
    messages ||--o| pending_actions : "account_id + remote_id"
    messages ||--o{ message_labels : "message_labels.message_id"
    messages ||--o| message_bodies : "message_bodies.message_id"
    messages ||--o{ attachments : "attachments.message_id"
    messages ||--o| message_search : "message_search.rowid"
    labels   ||--o{ message_labels : "message_labels.label_id"

    accounts {
        INTEGER id PK
        TEXT provider
        TEXT email UK
        INTEGER created_at
    }
    labels {
        INTEGER id PK
        INTEGER account_id
        TEXT remote_id
        TEXT name
        TEXT role
    }
    messages {
        INTEGER id PK
        INTEGER account_id
        TEXT remote_id
        TEXT thread_id
        TEXT subject
        TEXT from_name
        TEXT from_addr
        TEXT to_addrs
        TEXT cc_addrs
        TEXT bcc_addrs
        INTEGER date
        TEXT snippet
        INTEGER is_read
        INTEGER is_starred
    }
    message_labels {
        INTEGER message_id PK
        INTEGER label_id PK
    }
    message_bodies {
        INTEGER message_id PK
        TEXT html
        TEXT text
        INTEGER had_remote_content
        INTEGER truncated
        INTEGER fetched_at
    }
    message_search {
        INTEGER rowid PK
        TEXT subject
        TEXT sender
        TEXT recipients
        TEXT attachments
        TEXT snippet
        TEXT body
    }
    attachments {
        INTEGER id PK
        INTEGER message_id
        TEXT remote_part_id
        TEXT filename
        TEXT mime_type
        INTEGER size
        TEXT content_id
        INTEGER is_inline
        TEXT part_id
        BLOB data
    }
    sync_state {
        INTEGER account_id PK
        TEXT key PK
        TEXT value
    }
```

## 3. Tables

### `accounts`
| Column | Type | Meaning |
|---|---|---|
| `id` | INTEGER PK | Local id. Also names the keystore entry `gmail:<id>`. |
| `provider` | TEXT NOT NULL | `'gmail'`. |
| `email` | TEXT NOT NULL UNIQUE | Signed-in address, stored lower-case. The same email again reuses the row (`upsert_account` lower-cases it first). |
| `created_at` | INTEGER NOT NULL | Seconds since Unix epoch (`unixepoch()`). |

### `labels`
| Column | Type | Meaning |
|---|---|---|
| `id` | INTEGER PK | Local id. |
| `account_id` | INTEGER NOT NULL | Owner. |
| `remote_id` | TEXT NOT NULL | Gmail label id: `INBOX`, `SENT`, `Label_12`... |
| `name` | TEXT NOT NULL | Display name from Gmail. |
| `role` | TEXT NULL | `inbox`, `sent`, `trash`, `spam`, `drafts` or NULL. Mapped by `api.rs::role_for`. User labels and other system labels are NULL. |

Unique: `(account_id, remote_id)`.

### `messages`
| Column | Type | Meaning |
|---|---|---|
| `id` | INTEGER PK | Local id. |
| `account_id` | INTEGER NOT NULL | Owner. |
| `remote_id` | TEXT NOT NULL | Gmail message id. |
| `thread_id` | TEXT NOT NULL | Gmail thread id (no `threads` table). |
| `subject` | TEXT | `Subject` header, NULL if empty. |
| `from_name`, `from_addr` | TEXT | Split from the `From` header by `parse_address`. |
| `to_addrs`, `cc_addrs`, `bcc_addrs` | TEXT | Raw header values. `bcc` is mostly present only on sent mail. |
| `date` | INTEGER NOT NULL | Gmail `internalDate`, ms since epoch. |
| `snippet` | TEXT | Gmail's short preview. |
| `is_read` | INTEGER NOT NULL | 1 unless the message has label `UNREAD`. |
| `is_starred` | INTEGER NOT NULL | 1 if it has label `STARRED`. |

Unique: `(account_id, remote_id)`.
Indexes: `messages_by_date (account_id, date DESC)`, `messages_by_thread (account_id, thread_id)`, and (migration V2) `messages_by_date_all (date DESC, id DESC)` for lists that span accounts.

### `message_labels`
Many-to-many link. `PRIMARY KEY (message_id, label_id)`. Index `message_labels_by_label (label_id, message_id)`.
`UNREAD` and `STARRED` are also stored here as ordinary labels.

### `message_bodies` (migration V3)
One row per message that has been opened. **The row is the "readable offline" state**: there is no separate `body_state` column. Lists show it as `has_body`.

| Column | Type | Meaning |
|---|---|---|
| `message_id` | INTEGER PK | `messages.id`. |
| `html` | TEXT | Sanitized HTML (see [low-level-design.md](low-level-design.md) 13b). NULL when the message has no HTML part. Remote images carry `data-patra-src`. The raw HTML is never stored. |
| `text` | TEXT | Plain text part. NULL when none. |
| `had_remote_content` | INTEGER NOT NULL | 1 when the sanitizer blocked remote images (enables the "Load images" button). |
| `truncated` | INTEGER NOT NULL | 1 when part of the message was left out (size, depth or attachment caps, or a body Gmail did not inline). |
| `fetched_at` | INTEGER NOT NULL | ms since the Unix epoch. |

A re-synced message keeps its row id (`upsert_messages` updates in place), so the body survives flag changes.

### `attachments` (migration V3, columns `part_id` and `data` added by V7)
Names and sizes of every attachment, plus the bytes of the inline pictures a message shows (Phase 6 part B, ADR-043). Other attachments are downloaded when the user saves them and are never stored.

| Column | Type | Meaning |
|---|---|---|
| `id` | INTEGER PK | Order of insertion is the display order. |
| `message_id` | INTEGER NOT NULL | `messages.id`. |
| `remote_part_id` | TEXT | Gmail `attachmentId` (the name is older than the column `part_id`), for a download. May change between fetches (UNVERIFIED). |
| `part_id` | TEXT | Gmail `partId`: the part's place in the message tree (V7). Finds the attachment again when `remote_part_id` is missing (small attachments arrive inline) or refused (404). NULL for rows saved before V7; those are matched by file name and size. |
| `filename` | TEXT NOT NULL | `attachment` when the part had no name. |
| `mime_type` | TEXT NOT NULL | Lower-case. |
| `size` | INTEGER NOT NULL | Bytes. |
| `content_id` | TEXT | Without angle brackets, for `cid:` references. |
| `is_inline` | INTEGER NOT NULL | `Content-Disposition: inline` with a `Content-ID`. |
| `data` | BLOB | Bytes of an inline raster image that the message's HTML shows with `cid:` (V7). NULL for every other row. At most 1 MB each and 20 per message. The type is not stored: it is read from the bytes when the message is opened (`sanitize::image_data_uri`) |

Index: `attachments_by_message (message_id)`.

- One table, not two: `save_body` deletes and re-inserts the rows of a message, so the bytes are replaced with them and cannot be orphaned. Row ids are not kept: after a new save an old `id` is gone or, when the table was emptied, names another attachment.
- Only `db::inline_images` reads `data`. Every other query names its columns (test `no_sql_reads_the_bytes_of_attachments_by_accident`).
- Deleted with the row by `delete_messages`, `delete_account` and `sweep_orphans`.

### `message_search` (migration V4)
The full-text search index (Phase 4): an FTS5 virtual table with the **trigram** tokenizer (`trigram case_sensitive 0 remove_diacritics 1`). Every term matches anywhere inside words, ignoring case and accents. Terms must be at least 3 characters (the search code drops shorter ones; verified: a 2-character `MATCH` finds nothing).

| Column | Content |
|---|---|
| `rowid` | `messages.id`. No foreign key: the delete paths remove the row. |
| `subject` | The subject (empty when none). |
| `sender` | From name and address joined by one space, trimmed of spaces. |
| `recipients` | The `To` and `Cc` headers joined by one space, trimmed of spaces. |
| `attachments` | File names joined by a space; set when the body is saved. |
| `snippet` | Gmail's snippet. |
| `body` | Plain text of the body (`text.rs`): the plain-text part if it has content, else text taken from the stored HTML. Empty until the message is opened. |

- A normal FTS5 table (not contentless): the text is stored in it, so one column can be updated and excerpts can be built from it. The plain text therefore exists twice (HTML in `message_bodies`, text here).
- Size, measured on 1,000 synthetic messages (repetitive text, so real mail is likely larger): headers about 0.75 KB per message; a 2 KB body about 11 KB (the trigram index is about 5 times the text). Plan for 10 to 20 KB per opened message.
- Written by `upsert_messages` (header columns), `save_body` (body and attachments), the migration (both, for existing data). Removed by `delete_messages`, `delete_account` and `sweep_orphans`.
- Verified in SQLite 3.53.2: `INSERT OR REPLACE` works on the rowid but replaces the whole row, so the code does not use it: it reads the stored header columns and updates or inserts, and does nothing when nothing changed (an `UPDATE` re-indexes the whole row, body included).

### `pending_actions` (migration V5, column `updated_at_ms` added by V6)
The outbox (Phase 5, `docs/plans/phase-5-actions.md`; the hold in Phase 6, `docs/plans/phase-6-multiselect-attachments.md` part A): label changes that Gmail has not confirmed yet. One row per message, never several. `PRIMARY KEY (account_id, remote_id)`. No foreign key: the row names the message by its Gmail id.

| Column | Meaning |
|---|---|
| `account_id`, `remote_id` | The message, by Gmail id |
| `add_labels`, `remove_labels` | The net change, JSON arrays of Gmail label ids (sorted, no label in both) |
| `seq` | 1 for a new row, plus 1 on every merge. A send deletes the row only if `seq` is unchanged since it picked the row |
| `created_at` | Seconds since the Unix epoch, of the first action; kept on merges |
| `attempts`, `last_error` | Failed sends in a row and the reason. A new action resets both |
| `sending` | 1 while a sender has picked the row (`claim_pending`). Added to the plan's columns, see ADR-039 |
| `updated_at_ms` | Milliseconds since the Unix epoch, set when the row is created and on every merge (V6, `NOT NULL DEFAULT 0`). `claim_pending` picks only rows with `updated_at_ms <= ready_before_ms`, so a row younger than the 5-second undo hold is not sent (ADR-042). Rows that V5 left get 0: ready at once |

- Written by `enqueue_actions` and `enqueue_changes` (insert or merge, or delete when the merge leaves nothing; `enqueue_action` is the test-only single-message form), `claim_pending`, `release_pending`, `release_all_pending`, `fail_pending`, `finish_pending`. Removed by `enqueue_actions` and `enqueue_changes` (a merge that cancels), `finish_pending` (seq unchanged), `drop_pending`, `delete_messages`, `delete_account` and `sweep_orphans`.
- Merge rule: a new action that undoes a label the waiting change set removes that label from the change (star then unstar: nothing left, row deleted). If the row is `sending`, the undo is recorded instead, because Gmail is about to have the first change.
- `upsert_messages` applies the waiting change on top of the labels and flags it is given (`LabelChange::applied_to`), so a sync cannot undo it.

### `sync_state`
Per-account progress, not user data. `PRIMARY KEY (account_id, key)`.

| key | value | Written by | Read by |
|---|---|---|---|
| `history_id` | Gmail `historyId` | `sync_folder` (if absent, before listing), `incremental` (last step), `repair` | `sync_inbox` to start `incremental` |
| `folder:<ID>:state` | absent / `in_progress` / `done` | `sync_folder` start and end | `sync_inbox`, `sync_folder`, `folder_infos`, spam/trash check in `incremental` |
| `folder:<ID>:page_token` | `nextPageToken` of `messages.list` | `sync_folder`, after each completed page of a first run | `sync_folder` on resume. Deleted at the end, or at once if Gmail rejects it (`InvalidPageToken`). |
| `inbox_total` | last known Gmail `messagesTotal` of the Inbox | `gmail_refresh`, `gmail_login` (`record_inbox_total`) | `accounts_list` (`account_view`) |
| `inbox_total_at` | seconds since epoch when `inbox_total` was read | same | `accounts_list`, shown as "as of" while offline |
| `needs_login` | `1` when Google rejected the sign-in; absent otherwise | `mark_needs_login` (on `invalid_grant`) | `accounts_list`, `sync_account` (skips the account). Cleared by a successful sign-in or refresh. |

`<ID>` is a Gmail label id (`INBOX`, `SENT`, `DRAFT`, `SPAM`, `TRASH`) or `ARCHIVE`. Key builders: `Folder::state_key`, `Folder::page_token_key`.

State machine for `folder:<ID>:state`:

```mermaid
stateDiagram-v2
    [*] --> absent
    absent --> in_progress: sync_folder starts
    in_progress --> in_progress: crash / resume (page_token kept)
    in_progress --> done: all pages stored, orphans swept
    done --> done: refresh (state stays done)
```

Wiping an account's `sync_state` rows forces a full reconcile (the repair path).

Two accounts example (independent rows):

| account_id | key | value |
|---|---|---|
| 1 | `history_id` | `918273` |
| 1 | `folder:INBOX:state` | `done` |
| 2 | `history_id` | `55120` |
| 2 | `folder:INBOX:state` | `in_progress` |
| 2 | `folder:INBOX:page_token` | `CAEQ...` |

## 4. Integrity rules

Because there are no foreign keys:

| # | Rule | Implemented in |
|---|---|---|
| 1 | Every delete goes through one function in `db.rs`. | `delete_account`, `delete_messages`, `delete_labels`, and for the outbox `finish_pending`, `drop_pending`. `upsert_messages`, `enqueue_actions`, `enqueue_changes` and `finish_pending` also replace or remove `message_labels` links of one message |
| 2 | `delete_messages` removes `message_labels`, `message_bodies`, `attachments`, the `message_search` row and the `pending_actions` row of the message first, then `messages`, in one transaction. | `db::delete_messages` |
| 3 | `delete_labels` removes links for those labels, then the labels, in one transaction (inside the caller's). | `db::delete_labels`, called by `sync_labels` |
| 4 | `delete_account` removes `message_labels`, `message_bodies`, `attachments`, the `message_search` rows, `messages`, `labels`, `sync_state`, `pending_actions`, then the account, in one transaction. The caller also clears the keystore entry. | `db::delete_account`, `gmail_logout` |
| 5 | Inserts check the parent exists in the same transaction: the account for labels and messages, the message for a body. A body for a message deleted meanwhile fails with `QueryReturnedNoRows`. | `ensure_account` in `sync_labels`, `upsert_messages`; the check in `save_body` |
| 6 | Folder syncs and repair end with an orphan sweep that logs a warning if it removes anything. It also removes `pending_actions` rows whose message is gone. | `sync::sweep_orphans` → `db::sweep_orphans` |
| 7 | Tests create data, run each delete, assert no orphans. | `db.rs` tests |

Known deviation: for `message_labels` inserts the code does not re-check that message and label exist (both ids come from the same transaction). Unknown label ids are skipped with a warning.

## 5. Function catalog

Everything `db.rs` exposes, and who calls it.

| Function | What it does | Called from |
|---|---|---|
| `Db::open(path)` | Open file, pragmas, migrations | `lib.rs::run` |
| `Db::run(f)` | Run closure on connection, blocking thread, locked | every `db.run(...)` call |
| `upsert_account(conn, provider, email) -> id` | Insert or reuse by (lower-cased) email | `gmail_login` |
| `list_accounts(conn) -> Vec<Account>` | Every account, oldest first | `accounts_list` |
| `get_account(conn, id) -> Option<Account>` | One account | `gmail_refresh`, `gmail_sync`, `gmail_logout` |
| `delete_account(conn, id)` | Remove account and all its rows | `gmail_logout` |
| `sync_labels(conn, account, labels)` | Make local labels equal remote | `sync::sync` |
| `upsert_messages(conn, account, msgs)` | Insert/update messages, replace their links | `store_batches`, `incremental` |
| `delete_messages(conn, account, ids)` | Remove messages and links | `store_batches`, `incremental` |
| `stored_remote_ids(conn, account, ids)` | Which ids exist locally | `sync_folder`, `incremental` |
| `all_remote_ids(conn, account)` | Every stored id | `repair` |
| `folder_remote_ids(conn, account, &Membership)` | Ids in a folder | `sync_folder` (refresh step) |
| `count_folder(conn, account, &Membership)` | Count in a folder | `folder_infos` |
| `count_messages(conn, account)` | Count all | `store_batches` (progress) |
| `search_messages(conn, account?, &Membership, &MatchPlan, order, next?, limit) -> Vec<SearchHit>` | FTS5 `MATCH` on `message_search` joined to `messages`, `accounts` and `message_bodies`, in the folder and account scope. Finds messages with any plain word (when the plan has a partial tier) and puts the ones that also match the whole-text query first (`tier` 0, the rest 1, computed with a sub-select). Newest and oldest: `ORDER BY tier, date, id` with a `(tier, date, id)` keyset. Best: `ORDER BY tier, bm25(weights 10, 5, 2, 3, 1, 1 for subject, sender, recipients, attachments, snippet, body), date DESC, id DESC` with `LIMIT/OFFSET`, never past 500 results in total. Returns one extra row for next-page detection, the indexed text and the `partial` flag of each row | `mail::search_page` |
| `search_coverage(conn, account?, &Membership) -> (messages, with_body)` | Messages in scope and how many have a stored body | `mail::search_page` |
| `list_messages(conn, account?, &Membership, after?, limit) -> Vec<MessageRow>` | One page of a folder (rows carry `has_body`, from a `LEFT JOIN` on `message_bodies`' primary key), newest first, one account or all (keyset paging by `(date, id)`) | `mail::list_page` (`messages_list`) |
| `get_message_header(conn, message_id) -> Option<MessageHeader>` | One message's header, account email and provider id | step 4 (`message_get`) |
| `save_body(conn, message_id, &NewBody, &[NewAttachment], fetched_at)` | Store or replace a body and its attachments, one transaction | step 4 (`message_get`) |
| `get_body(conn, message_id) -> Option<StoredBody>` | The stored body with attachments (each with its row `id`, never the bytes); `None` if never opened | step 4 (`message_get`) |
| `get_attachment(conn, id) -> Option<AttachmentRef>`, `list_attachments(conn, message_id)` | An attachment (or all of a message) with what is needed to download it again: the account, the message's Gmail id, `remote_part_id`, `part_id`, name, size | `attachment_save`, `attachments_save_all` |
| `inline_images(conn, message_id) -> Vec<InlineImage>` | The stored picture bytes with their Content-ID. The only read of `attachments.data` | `mail::with_inline_images` |
| `needs_inline_refresh(conn, message_id) -> bool` | True for a body saved before V7 that lists a picture with a Content-ID and no `part_id` | `mail::open_message` |
| `sweep_orphans(conn)` | Delete dangling links, bodies, attachments, search index rows and waiting changes | `sync::sweep_orphans` |
| `enqueue_actions(conn, ids, add, remove, now_ms) -> Result<Vec<Applied>, UnknownMessage>` | Apply one action's label change to many messages and merge each into its `pending_actions` row, **in one transaction** (an unknown id rolls everything back and is returned). Only what really changes is applied and recorded (a star on a starred message does nothing); `Applied { row, made }` carries the updated list row and the `made` change, whose `reversed()` is the undo. Duplicate ids count once. `now_ms` is stored as `updated_at_ms` | `mail::act_on_messages` (`messages_act`) |
| `enqueue_changes(conn, &[MessageChange], now_ms)` | The same with a label change of its own per message: the undo of an action | `mail::undo_action` (`message_undo`) |
| `enqueue_action(conn, message_id, add, remove, now_ms) -> MessageRow` | Test only (`#[cfg(test)]`): one message, without the "only what changes" filter. Same merge (`enqueue_within`) | tests |
| `pending_for_account(conn, account)`, `count_pending(conn, account?)` | The waiting changes, oldest first; how many wait | steps 4 and 6 |
| `claim_pending(conn, account, ready_before_ms) -> Vec<PendingAction>` | Pick the rows nobody is sending whose `updated_at_ms <= ready_before_ms` and mark them `sending`. `now - UNDO_HOLD` for a normal send, `i64::MAX` for Send now | `outbox::send_pending` |
| `count_pending_ready(conn, account, ready_before_ms)` | How many rows a send could pick now; `send_account` skips the session and the network when it is 0 | `outbox::send_account`, `send_all` |
| `release_pending(conn, account, ids)`, `release_all_pending(conn)` | Give picked rows back without counting a failure (offline; app start) | step 4 |
| `fail_pending(conn, account, id, error) -> attempts` | Count a failed send, keep the reason, give the row back | step 4 |
| `finish_pending(conn, account, id, seq, labels?) -> bool` | Gmail accepted the change picked at `seq`: delete the row if `seq` is unchanged (else keep it, no longer `sending`); optionally store the labels Gmail reported, with a newer waiting change on top | step 4 |
| `drop_pending(conn, account, id)` | Delete a row without sending it (message gone, or too many failures) | step 4 |
| `message_row(conn, id) -> Option<MessageRow>` | One list row by id | `enqueue_within`, step 4 |
| `list_messages_by_star(conn, account?, &Membership, after?, limit, StarFilter)` | `list_messages` with `AND m.is_starred = 1` (`Only`) or `= 0` (`Without`). The cursor does not depend on the filter | step 4 |
| `list_starred(conn, account?, &Membership, limit) -> (rows, total)` | The Starred section: the newest `limit` starred messages of the folder, and how many there are | step 4 |
| `get_state` / `set_state` / `delete_state` | `sync_state` access | `sync.rs`, `folder_infos` |

### `Membership` and folder queries

`Membership::filter(account_id)` returns a `WHERE` fragment plus parameters:

```sql
m.account_id = ?1 AND [NOT ]EXISTS (
  SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id
  WHERE ml.message_id = m.id AND l.remote_id IN (?2, ?3, ...))
```

`HasLabel(x)` uses `EXISTS` with one label. `HasNoneOf([...])` uses `NOT EXISTS` with the Archive exclusion list (`INBOX`, `SENT`, `DRAFT`, `SPAM`, `TRASH`). `Membership::matches` is the same rule over an in-memory label list.

`filter(account: Option<i64>)`: with `Some(id)` the fragment starts with `m.account_id = ?1 AND` and label placeholders start at `?2`; with `None` (unified view) the account condition is omitted and labels start at `?1`. Callers continue numbering after `params.len()` (see `list_messages`).

`list_messages` appends `AND (m.date < ?n OR (m.date = ?n AND m.id < ?m))` when a cursor is given, then `ORDER BY m.date DESC, m.id DESC LIMIT ?k`, and joins `accounts` for the email. Keyset paging (not `OFFSET`) keeps pages stable while a sync inserts rows.

### Upsert patterns used
- `INSERT ... ON CONFLICT (...) DO UPDATE SET ... RETURNING id` for accounts and messages.
- `INSERT OR IGNORE` for `message_labels`.
- A message's links are deleted and re-inserted on every upsert (replace wholesale), so label changes need no diffing. A waiting change (`pending_actions`) is applied to the labels first.

## 6. Transactions

| Operation | Transaction scope |
|---|---|
| `sync_labels` | whole function |
| `upsert_messages` | whole batch (100 from `store_batches`) |
| `delete_messages` | whole list |
| `delete_account` | whole function |
| `store_batches` per batch | `upsert_messages`, `delete_messages`, `count_messages` in one `db.run` (the first two each open their own transaction, one after the other) |
| `incremental` final write | `upsert_messages`, `delete_messages`, `set_state(history_id)` in one `db.run`, three separate transactions in order |

Note: functions that take `&mut Connection` open their own transaction. Composing them inside one `db.run` gives ordered steps under the lock, not one atomic transaction. Ordering (history id last) is what makes a crash safe. See [sync-design.md](sync-design.md#crash-safety).

## 7. Migrations

- `migrations()` returns `Migrations::new(vec![M::up(SCHEMA_V1), M::up(SCHEMA_V2), M::up(SCHEMA_V3), M::up_with_hook(SCHEMA_V4, index_existing_bodies), M::up(SCHEMA_V5), M::up(SCHEMA_V6), M::up(SCHEMA_V7)])`. V7 adds `attachments.part_id` and `attachments.data` (test `upgrading_a_version_6_database_keeps_its_attachments_with_empty_new_columns`). V6 adds `pending_actions.updated_at_ms` (tests `upgrading_a_version_5_database_keeps_its_waiting_changes_ready_to_send`). V5 only creates `pending_actions` (test `upgrading_a_version_4_database_adds_the_outbox_and_keeps_its_messages`). V4 creates `message_search`, fills the header and attachment columns with SQL, then the hook fills `body` from the bodies already stored (Rust extracts the text; tested by `upgrading_a_version_3_database_indexes_headers_attachments_and_bodies`). V2 only adds the index `messages_by_date_all`. V3 adds `message_bodies`, `attachments` and `attachments_by_message`. Neither touches existing data (test `upgrading_a_version_2_database_keeps_its_messages`).
- Version lives in `PRAGMA user_version`. `to_latest` runs on every start.
- Test `migrations_are_valid` calls `validate()`.
- Add a change: append `M::up("...")`. Never edit an earlier entry. See [how-to.md](how-to.md#add-a-migration).

## 8. Planned schema (not built)

| Change | Phase |
|---|---|
| `accounts.sync_window_days` | 3 |
| `app_settings` (global settings) | later |

## 9. Performance notes

- `stored_remote_ids` runs one prepared `SELECT 1` per id (up to 500 per page). Fine at this scale. A single `IN (...)` query could replace it if profiling says so.
- Folder membership uses `EXISTS` over `message_labels` with the `(label_id, message_id)` index. Archive (`NOT EXISTS ... IN (5 labels)`) scans more; revisit when lists are built.
- `delete_messages` and `delete_labels` loop per id inside one transaction.
