# Patra: design plan

Email client. Tauri (Rust) + SvelteKit (SPA mode, `adapter-static`, SSR off).
Targets: Linux desktop, Android. Providers: Gmail REST API first, Fastmail JMAP later.
Status: Phase 0 and Phase 1 (Linux only) done. Phase 2 is implemented and tested against a fake Gmail server. It has run against a real mailbox (1,003 messages). After Phase 2: multi-account with a unified view, offline-safe start, and a minimal read-only message list were added (see docs/decisions.md ADR-028 to ADR-032). Those passed automated tests with the fake server and a manual run in the app against real Gmail.

## Decisions

### Architecture
- Local-first. SQLite (`rusqlite`, `bundled`, WAL, one writer, many readers) with FTS5 search.
- UI reads only from SQLite. Provider code only writes to SQLite. The schema is the abstraction.
- No generic `Provider` trait yet. Gmail lives in its own module. Extract a trait when JMAP is added.
- Sync window is configurable per account. Default: about 6 months on Android, "all" on desktop. Headers are always synced. Bodies sync only inside the window.

### Database access
- DECIDED: `rusqlite` (sync API) with `rusqlite_migration`. `rusqlite` is pinned to 0.43 because `rusqlite_migration` 2.9 does not support 0.44 yet (ADR-041; 0.40 was pinned before, ADR-004). The bundled SQLite turns foreign keys ON by default, so the connection setup turns them OFF explicitly (tested). Phase 0 already proved bundled SQLite with FTS5 on `rusqlite`. Run DB work inside `tokio::task::spawn_blocking`.
- `rusqlite_migration` handles migrations. It tracks the version in `PRAGMA user_version` and runs an ordered list of SQL strings. No migration files, no async runtime requirement.
- Not using `sqlx`. Its main gains (async, compile-time checked queries) cost a build-time DB or offline query cache, and FTS5 support in its bundled SQLite is UNVERIFIED. Revisit only if the data layer outgrows hand-written queries.
- All SQL lives in one `db` module. No SQL in sync or UI command code.

### Schema (Phase 2)
DECIDED: no foreign keys, on SQLite or any later store. No `REFERENCES`, no `ON DELETE CASCADE`, and `PRAGMA foreign_keys` is never turned on. Reason: keep the schema easy to move to another store. Relations are enforced in code (see "Integrity rules").

```sql
accounts(
  id INTEGER PRIMARY KEY,
  provider TEXT NOT NULL,            -- 'gmail'
  email TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL
)

labels(
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL,
  remote_id TEXT NOT NULL,
  name TEXT NOT NULL,
  role TEXT NULL,                    -- inbox|sent|trash|spam|drafts|...
  UNIQUE(account_id, remote_id)
)

messages(
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL,
  remote_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  subject TEXT,
  from_name TEXT, from_addr TEXT,
  to_addrs TEXT, cc_addrs TEXT, bcc_addrs TEXT,  -- raw header values
  date INTEGER NOT NULL,             -- Gmail internalDate, ms epoch
  snippet TEXT,
  is_read INTEGER NOT NULL,
  is_starred INTEGER NOT NULL,
  UNIQUE(account_id, remote_id)
)
-- INDEX (account_id, date DESC)
-- INDEX (account_id, thread_id)

message_labels(
  message_id INTEGER NOT NULL,
  label_id INTEGER NOT NULL,
  PRIMARY KEY(message_id, label_id)
)
-- INDEX (label_id, message_id)

sync_state(
  account_id INTEGER NOT NULL,
  key TEXT NOT NULL,
  value TEXT NOT NULL,
  PRIMARY KEY(account_id, key)
)
```

- Local integer PKs. Unique `(account_id, remote_id)`.
- `thread_id` is a column on `messages`. No `threads` table yet.
- `is_read` and `is_starred` are columns, derived from Gmail `UNREAD` and `STARRED` labels (JMAP keywords later). Those two labels are also kept in `message_labels`.
- `to_addrs`, `cc_addrs`, `bcc_addrs` store the raw header string. Parse into structured form later. `bcc` is mostly present only on sent mail.
- Remote deletions are hard-deleted locally during reconcile.
- Indexes are declared by hand. Without foreign keys nothing creates them implicitly.
- Not in Phase 2, added by a new migration when needed: `accounts.sync_window_days` (sync window setting), `message_search` FTS5 (Phase 4). Done in Phase 3 (schema V3): `message_bodies` and `attachments` (metadata); `messages.body_state` was not needed, a body row is the state.
- FTS5 tokenizer (Phase 4): changed to `trigram` (substring matching, case and accents ignored) at the user's request; terms under 3 characters are ignored. See ADR-036 (this line used to say `unicode61`, no trigram).
- Done in Phase 5 (schema V5): `pending_actions`, the outbox of label changes that Gmail has not confirmed yet (one row per message; no foreign keys). See docs/database.md and ADR-039.
- Done in Phase 6 part A (schema V6): `pending_actions.updated_at_ms`, the time of the last change, so a change is held back from Gmail for 5 seconds and can be undone. See docs/database.md and ADR-042.
- Attachments are fetched on demand and are not stored, with one exception (Phase 6 part B, schema V7): the bytes of inline pictures a message shows with `cid:` (at most 1 MB each, 20 per message) are stored in `attachments.data`, so the message shows them offline. See ADR-043.

### Integrity rules (replace foreign keys)
1. Every delete goes through one function in the `db` module. No ad-hoc `DELETE` elsewhere.
2. `delete_messages(account_id, ids)` removes `message_labels` rows first, then `messages` rows, in one transaction.
3. `delete_labels(account_id, ids)` removes `message_labels` rows for those labels, then the labels, in one transaction.
4. `delete_account(account_id)` removes `message_labels`, `messages`, `labels`, `sync_state`, then the account, in one transaction. It also removes the keystore entry.
5. Inserts check the parent exists inside the same transaction (account for labels and messages, message and label for `message_labels`).
6. Reconcile ends with an orphan sweep: delete `message_labels` rows whose message or label is missing, and `pending_actions` rows whose message is gone (Phase 5 outbox; `delete_account` and `delete_messages` remove them too). It logs a warning if it removes anything, since that means a bug.
7. A test creates data, runs each delete function, and asserts no orphan rows remain.

### `sync_state`
Per-account key/value store for sync progress. It is not user data. Wiping it forces a full reconcile, which is the repair path.

| key | value | written | read |
|---|---|---|---|
| `history_id` | Gmail `historyId` | before the first folder sync lists anything, then after each incremental sync | incremental sync: `history.list(startHistoryId)` |
| `folder:<id>:state` | absent / `in_progress` / `done` | when a folder sync starts and when it ends | decides to resume, refresh, or (Inbox only) go incremental |
| `folder:<id>:page_token` | `messages.list` `nextPageToken` | after each completed page of a first folder sync | on resume: continue listing from here |

`<id>` is a Gmail label id (`INBOX`, `SENT`, `SPAM`, ...) or `ARCHIVE`.

Why key/value instead of columns on `accounts`: JMAP will need different keys (state strings per object type). New keys need no migration.

Multiple accounts: the primary key is `(account_id, key)`, so every account has its own independent set of rows. Example with two accounts:

| account_id | key | value |
|---|---|---|
| 1 | `history_id` | `918273` |
| 1 | `folder:INBOX:state` | `done` |
| 2 | `history_id` | `55120` |
| 2 | `folder:INBOX:state` | `in_progress` |
| 2 | `folder:INBOX:page_token` | `CAEQ...` |

Rules:
- Every read and write of `sync_state` takes an `account_id`. There are no global keys.
- Each account syncs independently. One account failing or being mid-initial-sync does not affect the other.
- All writes still go through the single writer connection, so two accounts never write at the same moment. Network fetching can run in parallel per account. Only the DB write is serialized.
- Removing an account deletes its `sync_state` rows in `delete_account` (see Integrity rules).
- Any global app setting (not tied to an account) goes in a separate `app_settings` table later, not in `sync_state`.

### Folders
A folder is a Gmail label, or Archive, which is a search. Only the Inbox syncs on its own. Every other folder syncs when the user opens it and presses sync.

| Folder | Gmail listing | Local membership |
|---|---|---|
| Inbox, Sent, Drafts | `messages.list?labelIds=<id>` | has that label |
| Spam, Trash | same, plus `includeSpamTrash=true` | has that label |
| Archive | `messages.list?q=-in:inbox -in:sent -in:drafts` (searches leave out spam and trash) | has none of `INBOX`, `SENT`, `DRAFT`, `SPAM`, `TRASH` |

- `Folder` (`gmail/folder.rs`) is the one place that defines both columns. The UI offers these six. User labels can be added later as `Folder::Label`.
- Messages are stored once per account. A message can be in several folders. Folder membership is a query over `message_labels`, not a stored column.
- The UI shows, per folder, whether its first sync has finished and how many messages are stored. For the Inbox it also shows Gmail's count (`labels.get(INBOX).messagesTotal`).

### Sync
- Every sync run starts with `labels.list`, so labels are current before messages reference them.
- Progress: the `gmail-sync-progress` event carries the number of stored messages after each batch.
- The `Date` header is not requested. `messages.date` comes from `internalDate`.
- Rate limits (429, 403 `rateLimitExceeded`): exponential backoff with jitter, cap about 60 s, honor `Retry-After`.

Inbox (`sync` with the Inbox folder):
1. First run: folder sync of the Inbox (below), then incremental sync in the same run.
2. Later runs: incremental sync only.
3. Incremental: Gmail `history.list` from the stored `historyId`.
   - Messages already stored are always fetched again, so their labels and flags stay current in every folder.
   - A message not stored is fetched only if the event says it carries `INBOX`. If Gmail does not say which labels it has, it is fetched to find out. A new message in another folder is not fetched.
   - Deleted messages (and 404s) are removed locally.
   - A message that carries `SPAM` or `TRASH` is removed locally, unless that folder was synced on request.
4. Expired `historyId` (404) or a missing one triggers a repair: re-fetch every stored message and every Inbox message, remove those Gmail no longer has, then store the new `historyId`. Expensive on a big mailbox, but rare. Not resumable.

Folder sync (first run, and any other folder):
1. If there is no `history_id` yet, read it from `users.getProfile` BEFORE listing, so changes made during the listing are replayed by the next incremental sync, not missed.
2. List the folder newest-first, page size 500. Fetch headers for the ids not stored yet (see "Header fetching").
3. Store in batches of 100, one transaction each: upsert `messages`, replace `message_labels` for those messages. A rate-limit stall or a restart then loses at most 100 messages of work.
4. First run only: when a page is complete, save its `nextPageToken`. A crash before that only repeats the current page, and "skip stored IDs" makes that cheap.
5. Refresh (the folder is already `done`): start at the first page. After the last page, fetch again the stored messages of the folder that Gmail did not list. They moved to another folder (labels updated) or were deleted (404, removed).
6. Orphan sweep, then set `folder:<id>:state = done`.

Header fetching:
- v1 uses concurrent single `messages.get` calls (4 in flight), paced to start one request per 200 ms (5 per second). Simple, no multipart parsing.
- Quota: the 403 body on a real account reported 6,000 units per user per minute. `messages.get` costs 5, so that would allow 20 per second. In practice Gmail answered 403 after about 340 gets in a minute (5.7 per second): a 1,003-message sync at 10 per second ran about 35 s before the first 403, and 4.4 per second ran clean. A 50,000-message mailbox needs at least 2.5 hours at that ceiling. The batch endpoint does not help: each call inside a batch still costs its units. The 403 body's `quota_limit_value` is logged to settle the real number.
- A rate-limit response pauses all requests (shared cool-down), not only the one that failed. The quota is per user, so the other requests in flight would be rejected too.
- It also slows the pace by 50%, at most once per minute (the quota window), down to one request per second. On a real account, 14 requests per second and then 7 per second were both rejected even though 6,000 units per minute should allow 20, so the client adapts instead of trusting the documented number. Once a minute's budget is spent every request fails until the minute ends, so the retry wait starts at 4 s and doubles up to 60 s. The slower pace lasts until the app restarts. Only the first 403 of a pause is logged as a warning.
- Upgrade path: the Gmail batch endpoint (`POST https://www.googleapis.com/batch/gmail/v1`, `multipart/mixed`, up to 100 calls per request, but Google advises about 50). Fewer round trips, but needs a multipart request builder and response parser, and per-part error handling.
- Isolate fetching behind one function (`fetch_metadata(ids) -> Vec<MessageMeta>`) with a code comment pointing at this section, so switching to batch touches one function.
- UNVERIFIED: whether a stored `nextPageToken` stays valid after the app is closed for hours. If Gmail rejects it, restart listing from the top. The "skip stored IDs" step makes that cheap.

### Auth
- Bring-your-own Google Cloud OAuth client. No credentials in the repo.
- Desktop: "Desktop app" client type, loopback redirect, PKCE. Tokens in OS keystore.
- Keystore entry is keyed `gmail:<account_id>`. The account row is created right after OAuth succeeds, then tokens are stored under its id.
- Scope: `gmail.modify` since Phase 5 (it was `gmail.readonly` before; every account had to sign in again, see docs/plans/phase-5-actions.md and ADR-038). `gmail.send` comes with compose.
- Users publish their own consent screen as "In production" (unverified) to avoid 7-day token expiry.
- README has a step-by-step Google Cloud setup guide (done in phase 1).
- UNVERIFIED: Android OAuth flow (Android client type with custom scheme and signing SHA-1, versus loopback). Plan to test after Phase 3.

### Rendering and security
- Store raw HTML. Sanitize at render time with `ammonia`.
- Render in a sandboxed iframe (`srcdoc`, `sandbox` without `allow-scripts`), CSP `default-src 'none'`, `style-src 'unsafe-inline'`.
- Remote images blocked by default. Per-sender "always load" allow list.
- Links open in the system browser. Show the real URL if it differs from the link text.
- `cid:` images resolved locally from attachments.
- Plain-text fallback if sanitizing fails or HTML is empty.

### Android
- v1: sync on app open and while in foreground only.
- Later phase: WorkManager polling (15 min minimum) and notifications, via a custom Tauri Kotlin plugin.
- Gmail push is out (needs Pub/Sub). Revisit with JMAP EventSource.

## Phases (Gmail only)

0. DONE. Skeleton spike: Tauri + SvelteKit builds and runs on Linux. Android OAuth question moved to after Phase 3.
1. DONE (Linux). Gmail login: OAuth PKCE, keystore, README setup guide.
2. DONE, run on a real mailbox. Read-only sync: labels and headers into SQLite. (2 to 3 days)
   1. `db` module: connection setup (WAL), `rusqlite_migration`, schema above. (half a day)
   2. Integrity functions and their orphan test. (half a day)
   3. Account creation after OAuth, keystore key change to `gmail:<account_id>`. (1 to 2 hours)
   4. Gmail client: authenticated requests, token refresh, backoff. (half a day)
   5. Labels sync and initial header sync with resume. (half a day to 1 day)
   6. Incremental sync via `history.list`, reconcile on 404. (half a day)
3. DONE (tested by the user in the built app). Reading: message view, bodies, sanitized HTML, images blocked, strict CSP. See docs/plans/phase-3-message-view.md and ADR-035. Originally: message view, bodies, sanitized HTML, images blocked. (3 to 4 days) The read-only message list (flat, unified or per account, paged) was pulled forward earlier; rows were not clickable.
4. DONE (tested by the user in the built app). Search: FTS5 trigram index over header text and opened bodies, search box, three orders, excerpts. See docs/plans/phase-4-search.md and ADR-036. Originally: bodies in window, FTS5 index, search box. (2 days)

5. DONE (tested by the user in the built app, against real Gmail). Actions: archive and move to Inbox, move to Trash and restore, star and unstar, mark read and unread (also on open), mark as spam and not spam, and a Starred section at the top of the list. Needs `gmail.modify`. Works offline: actions apply locally and go through an outbox (`pending_actions`, schema V5) that sends them when online, in batches (`messages.batchModify`) when 10 or more share a change. Not included: permanent delete, multi-select. See docs/plans/phase-5-actions.md. (about 29 hours, 4 days)

6. DONE (both parts tested by the user in the built app against real Gmail). Part A is done and tested by the user (multi-select, the 5-second hold, undo; schema V6; `batchModify` with `TRASH` and `SPAM` verified on real Gmail, so they are now batched). Part B is built (schema V7; save an attachment or all of them to Downloads, Show folder, `cid:` pictures stored and shown; ADR-043) and tested with a fake Gmail, Chromium and by the user on real Gmail (KI-30 closed). Multi-select actions (same actions as for one message, per folder; no keyboard shortcuts yet), a 5-second undo for every action (changes are held back from Gmail for 5 seconds), and attachments: save, Save all, `cid:` inline images. See docs/plans/phase-6-multiselect-attachments.md. (about 44 hours, 5 to 6 days)

Estimates assume one developer working full days.

## Later (not designed yet)
- Compose and send (`mail-builder` or `lettre`; Gmail `messages.send`).
- Fastmail JMAP (extract provider trait here).
- Offline compose (the Phase 5 outbox covers label changes only).
- Android background sync and notifications.
- Multi-account polish, threading view details, dark mode for email HTML.
- Gmail batch endpoint for header fetching.

## Open questions
- Android OAuth approach (after Phase 3).
- Threaded list view or flat list for the first UI. (Decided for now: flat list. Revisit with Phase 3.)
- ~~Multi-account in the first release, or one account first.~~ Decided: multi-account, unified view by default (ADR-028).
