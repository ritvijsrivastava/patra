# Sync design

How Gmail mail gets into SQLite, what survives a crash, and how Gmail's quota is respected. Code: `gmail/sync.rs`, `gmail/api.rs`, `gmail/rate_limit.rs`. Flow diagrams: [data-flow.md](data-flow.md). Reasons: [decisions.md](decisions.md) ADR-008 to ADR-014.

## 1. Scope

- Read-only. Labels and message headers only (sender, recipients, subject, date, snippet, labels). No bodies, no attachments.
- Inbox is kept current. Other folders sync only on request.
- Entry point: `sync::sync(api, db, account_id, folder, on_progress)`. Safe to call at any time. It syncs **one account**.
- Several accounts: the `gmail_sync` command calls `sync::sync` once per account, in parallel (`join_all`). Each account has its own `Api` (own pacing and token) and its own lock (`AccountLocks`), so a second sync of the same account gets `Busy`, while different accounts run side by side. One account failing never stops the others (`SyncReport` per account). An account flagged `needs_login` is not contacted.

## 2. Folder model

| Folder (UI id) | Gmail listing | Local membership |
|---|---|---|
| Inbox `INBOX` | `messages.list?labelIds=INBOX` | has label `INBOX` |
| Sent `SENT` | `labelIds=SENT` | has `SENT` |
| Drafts `DRAFT` | `labelIds=DRAFT` | has `DRAFT` |
| Spam `SPAM` | `labelIds=SPAM&includeSpamTrash=true` | has `SPAM` |
| Trash `TRASH` | `labelIds=TRASH&includeSpamTrash=true` | has `TRASH` |
| Archive `ARCHIVE` | `q=-in:inbox -in:sent -in:drafts` (searches leave out spam/trash) | has none of `INBOX`, `SENT`, `DRAFT`, `SPAM`, `TRASH` |

Defined once in `gmail/folder.rs`. The UI offers these six (`Folder::defaults`). The UI sends the id; `Folder::parse` rejects unknown ids.

## 3. Algorithms

### 3.1 Every run starts with labels
`GET /labels`, then `db::sync_labels`. Labels are current before any message links to them. A label created later than this call is skipped with a warning when linking and picked up next sync.

### 3.2 Inbox
1. State `folder:INBOX:state` not `done`: run `sync_folder(Inbox)` (first run or resume).
2. Read `history_id`. Present: `incremental`. Missing: treat as expired.
3. `incremental` returns `NotFound` (Gmail 404 on history): `repair`.

### 3.3 `sync_folder`
Used for the first sync, a resumed sync, and a refresh of any folder.
1. Mode: `first_run = state != done`. Absent state is a fresh start, `in_progress` a resume, `done` a refresh.
2. No `history_id` stored: read it from `users.getProfile` **before** listing and store it (ADR-013).
3. Fresh start: write `in_progress`.
4. First run: continue from the saved `page_token`. Refresh: start at page one.
5. Per page (up to 500 ids, newest first): drop ids already stored, `store_batches` for the rest, then (first run only) save the next page token. If Gmail rejects the **saved** token (`Error::InvalidPageToken`: HTTP 400 on a request that carried a token), delete the token and restart from page one, once. See KI-16 (UNVERIFIED which status Gmail uses).
6. Refresh only: stored members of the folder that Gmail did not list were moved or deleted. Fetch them again: labels update, or a 404 deletes them.
7. In one `db.run`: orphan sweep, state `done`, delete the page token.

### 3.4 `store_batches`
Chunks of `BATCH_SIZE = 100`. For each chunk: `fetch_metadata`, then upsert found, delete missing (404), count; emit progress. `fetch_metadata` never fails as a whole: messages fetched before an error come back with `Fetched.error`. `store_batches` stores them first, **then** returns the error, so progress is kept. A message that cannot be converted (bad `internalDate`) is logged and skipped.

### 3.5 `incremental`
1. Read `history.list` from the stored id across all pages. Later events overwrite earlier ones per message, so the final label set wins. Collect deletions. Keep the last `historyId`.
2. Drop changes for messages that were also deleted.
3. A change is fetched when: the message is already stored (refresh it), or its labels are unknown (must fetch to find out), or its labels include `INBOX`.
4. 404s on fetch count as deleted. Any other fetch error aborts `incremental` before anything is written, so `history_id` stays and the same changes replay next time (all or nothing).
5. Spam and trash rule: a fetched message with `SPAM` is dropped unless the user has **requested** the Spam folder, meaning its `folder:SPAM:state` exists (`in_progress` or `done`, see `folder_requested`); likewise `TRASH`, independently. A kept message must be already stored or in the Inbox. `in_progress` counts on purpose (ADR-033): if a half-synced folder dropped a message it had stored, the resumed sync would continue from its saved page, never list that message again, and finish `done` without it.
6. Write: upsert kept, delete gone, **then** save the new `history_id`.

Effect: a new message in Sent or Archive is **not** fetched until that folder is synced; a message already stored in any folder is always refreshed.

### 3.6 `repair`
Triggered when Gmail's history is gone (404) or missing.
1. `GET profile` for a fresh `history_id` first.
2. ids = every stored message id + every Inbox id (paged listing).
3. `store_batches` over all of them: refresh labels and flags; 404s are deleted.
4. Orphan sweep, save the `history_id`.

Not resumable. Cost: one `messages.get` per stored message.

## 4. Crash safety

| Interrupted at | Result on next run |
|---|---|
| During a page's fetching, before the first batch is stored | The page is listed again, stored ids are skipped. Nothing lost. |
| Between batches of a page | At most 100 messages of work lost. Page listed again, stored ids skipped. |
| After a page, before its token is saved | Same page repeats; skip-stored makes it cheap. |
| After token saved | Resumes at the next page. |
| `incremental` before the final write (including a failed fetch) | Nothing changed, `history_id` unchanged, same changes replayed. Upserts are idempotent. |
| A fetch fails in the middle of a batch (`store_batches`) | The messages fetched so far are stored, then the error is returned. The folder stays `in_progress`; the next run skips stored ids. |
| `incremental` inside the final `db.run` (between upsert, delete, state) | `history_id` not yet advanced, same changes replayed. Replay is idempotent. |
| `repair` | Starts over. Stored data is only refreshed, never lost. |
| App closed with state `in_progress` | UI shows "Not synced yet"; the next Sync resumes. |

UNVERIFIED: whether a stored `nextPageToken` stays valid after the app is closed for hours. If Gmail rejects it (assumed HTTP 400), `sync_folder` restarts from page one automatically. If Gmail uses another status, that recovery does not trigger. See [known-issues.md](known-issues.md#ki-16).

## 5. Rate limits and pacing

### 5.1 What was observed (real mailbox)
- The 403 body reported 6,000 units per user per minute. `messages.get` costs 5, so 20 per second would be allowed.
- In practice: 403 after about 340 gets in a minute (5.7 per second). A 1,003 message sync at 10 per second ran about 35 s before the first 403; 4.4 per second ran clean. 14 and 7 per second were both rejected.
- A 50,000 message mailbox needs at least 2.5 hours at the practical ceiling.
- The batch endpoint does not help: each call inside a batch still costs its units.

### 5.2 Client behaviour (`rate_limit.rs`, `Api::get`)

| Mechanism | Value | Code |
|---|---|---|
| Start pace | one request start per 200 ms (5 per second) | `MIN_REQUEST_INTERVAL` |
| Slowest pace | one per second | `MAX_REQUEST_INTERVAL` |
| Slow-down step | x1.5, at most once per 60 s | `Pacing::slow_down`, `SLOW_DOWN_COOLDOWN` |
| Concurrency | 4 requests in flight | `CONCURRENCY` in `api.rs` |
| Rate-limit detection | 429, or 403 containing `rateLimitExceeded` / `userRateLimitExceeded` | `is_rate_limited` |
| Global pause | all requests wait until the pause ends | `Pacing::hold_off` |
| Backoff | `Retry-After` if present, else 4 s doubling to 60 s, x(0.5 to 1.0) jitter | `backoff_delay` |
| Max retries | 8 per request (about 5 minutes) | `MAX_RETRIES` |
| Logging | warn once per pause (first failure), debug for the rest; warn on pace change | `Api::get` |
| Diagnostic | `quota_limit_value` from the 403 body is logged to learn the true limit | `quota_limit_note` |

Why a global pause: quota is per user, so the other requests in flight would be rejected too. Why the 60 s cooldown on slowing: once a minute's budget is spent, every request fails until the minute ends, so slowing again for those failures would only crawl.

Slot reservation: `pace()` calls `Pacing::reserve()`, which hands each caller a start time `interval` after the previous one, then sleeps until it. The pacing lock is released before sleeping.

Scope of a `Pacing`: one per account, living in the account's cached `Api` (`Sessions`). It persists across commands until the app restarts or the account signs out, so a slowed pace is not forgotten between syncs. Accounts do not share pacing (the quota is per user).

A `400` from Gmail becomes `Error::BadRequest` (logged with Gmail's message). It is not retried.

### 5.3 Other HTTP handling in `Api::get`
- 401 once: refresh the access token and retry. 401 twice: `NeedsLogin`.
- 404: `Error::NotFound` (the caller decides).
- Any other error: logged with Gmail's message, returned as `Other` with a hint to check the Gmail API is enabled.
- Client timeouts: 10 s to connect (`CONNECT_TIMEOUT`), 30 s for a whole request (`REQUEST_TIMEOUT`). A failed connect or a timeout becomes `Error::Offline`.

## 6. Invariants

1. A folder state is `done` only after all its pages were listed and stored.
2. `history_id` never moves forward before the changes it covers are written.
3. A message's links in `message_labels` always reflect its latest fetched labels (replaced wholesale).
4. `sync.rs` writes to SQLite only through `db` functions.
5. Re-running any sync is safe (idempotent upserts, deletes of missing rows are no-ops).
6. A change waiting in `pending_actions` is applied on top of the labels a sync stores (`upsert_messages`), so a sync cannot undo an action Gmail has not confirmed yet. A successful sync triggers a send of the waiting changes (`outbox::send_in_background`), which skips changes younger than the 5-second undo hold (`UNDO_HOLD`, ADR-042): they stay in `pending_actions` until a later send, and a sync never sends them early. The outbox is described in `docs/plans/phase-5-actions.md` section 4 and ADR-039.

## 7. Limits and future work

- Header fetch speed is capped by the quota (ADR-011). A real fix for huge mailboxes is a different strategy (bodies and headers only inside a window), not more speed.
- No automatic recovery from a rejected page token.
- No cancellation: a running sync cannot be stopped from the UI.
- Overlapping syncs of one account are refused with `Busy` (fail fast, no queue). A sign-out holds the same lock.
