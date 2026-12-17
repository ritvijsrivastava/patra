# Decision log

One entry per design decision: what was decided, why, what else was considered, and what it costs. Append new entries; never delete. To reverse a decision, add a new entry and mark the old one `Superseded by ADR-0xx`.

Status values: **Accepted** (built), **Planned** (decided, not built yet), **Superseded**, **Open** (undecided).

Source of most of these: `../PLAN.md`. Where the code differs from the plan, the entry says so.

| ID | Title | Status |
|---|---|---|
| ADR-001 | Tauri + SvelteKit SPA | Accepted |
| ADR-002 | Local-first; UI reads only SQLite | Accepted (UI read side not built) |
| ADR-003 | `rusqlite` with `spawn_blocking`, not `sqlx` | Accepted |
| ADR-004 | `rusqlite_migration`, `rusqlite` pinned to 0.40 | Superseded by ADR-041 (pin only) |
| ADR-005 | No foreign keys | Accepted |
| ADR-006 | Integrity by single delete paths and orphan sweep | Accepted |
| ADR-007 | `sync_state` as per-account key/value | Accepted |
| ADR-008 | Folders are a label or a search; only Inbox auto-syncs | Accepted |
| ADR-009 | A message is stored once; folder membership is a query | Accepted |
| ADR-010 | Header storage choices | Accepted |
| ADR-011 | Header fetch: single `messages.get`, 4 in flight, paced | Accepted |
| ADR-012 | Shared, adaptive rate limiting | Accepted (pace now persists, see ADR-030) |
| ADR-013 | Read `historyId` before listing | Accepted |
| ADR-014 | Save `historyId` last | Accepted |
| ADR-015 | Hand-rolled OAuth (PKCE, loopback) | Accepted |
| ADR-016 | Bring-your-own Google credentials | Accepted |
| ADR-017 | Refresh token in OS keystore, keyed `gmail:<account_id>` | Accepted |
| ADR-018 | Scope `gmail.readonly` | Superseded by ADR-038 |
| ADR-019 | No `Provider` trait yet | Accepted |
| ADR-020 | Errors reach the UI as plain strings | Superseded by ADR-029 |
| ADR-021 | Progress via closure; sync code is Tauri-free | Accepted |
| ADR-022 | Single account in the UI (`first_account`) | Superseded by ADR-028 |
| ADR-023 | Library crate plus stub `main.rs` | Accepted |
| ADR-024 | Tests use a fake Gmail server and unresolvable base URLs | Accepted |
| ADR-025 | Render mail: sanitize, sandboxed iframe, images blocked | Superseded by ADR-035 |
| ADR-026 | Bodies: window and attachments on demand | Planned |
| ADR-027 | Android: foreground sync first, OAuth approach open | Open |
| ADR-028 | Multi-account with a unified scope | Accepted |
| ADR-029 | Structured errors `{kind, message}` | Accepted |
| ADR-030 | Shared session per account, per-account locks | Accepted |
| ADR-031 | Local-first account list, last-known totals in `sync_state` | Accepted |
| ADR-032 | Minimal read-only message list pulled forward from Phase 3 | Accepted |
| ADR-033 | Spam and Trash are kept once the user started syncing them | Accepted |
| ADR-034 | "Sign in again" verifies the account that signs in | Accepted |
| ADR-035 | Rendering mail: sanitize on write, sandboxed iframe with one pinned script, strict app CSP | Accepted |
| ADR-036 | Search: a trigram full-text index, terms under 3 characters ignored | Accepted |
| ADR-037 | Search: the whole typed text first, then some of the words; excerpts that show the words together | Accepted |
| ADR-038 | Scope `gmail.modify`; a token without it is `needs_scope` | Accepted (Phase 5 step 1) |
| ADR-039 | Outbox: local-first label changes in `pending_actions` | Accepted (Phase 5 step 3) |
| ADR-040 | Actions: label table, how the outbox sends, failure rules | Accepted (Phase 5 step 4); point 7 (when a send starts) superseded by ADR-042 |
| ADR-041 | `rusqlite` pinned to 0.43 (bundled SQLite security fix) | Accepted |
| ADR-042 | A 5-second hold before a change is sent, and undo | Accepted (Phase 6 part A) |
| ADR-043 | Attachments: save to Downloads, `cid:` pictures stored in `attachments.data` | Accepted (Phase 6 part B) |

---

## ADR-001: Tauri + SvelteKit SPA
- **Context:** Needs Linux and Android from one codebase, Rust for the heavy work, a web UI for speed of iteration.
- **Decision:** Tauri 2 with SvelteKit in SPA mode (`adapter-static`, `fallback: "index.html"`, `ssr = false`).
- **Why:** Tauri has no Node server, so server rendering is impossible. Static output loads from disk.
- **Consequences:** The UI is a thin client. All logic and I/O are in Rust. The CSP is currently `null` (see [security.md](security.md)).
- **Where:** `vite.config.js`, `src/routes/+layout.ts`, `src-tauri/tauri.conf.json`.

## ADR-002: Local-first; UI reads only SQLite
- **Decision:** Provider code writes to SQLite. The UI reads from SQLite. The schema is the abstraction between them.
- **Why:** Offline reading, fast UI, and a provider-neutral boundary.
- **Status note (as of Phase 2, before ADR-032):** there was no message list, so the UI reads only counts and folder state (through `gmail_status` / `gmail_sync` results), plus Gmail's Inbox total, which does come from the network (`label_total`).

## ADR-003: `rusqlite` with `spawn_blocking`, not `sqlx`
- **Decision:** Synchronous `rusqlite`, bundled SQLite. DB work runs in `tokio::task::spawn_blocking` via `Db::run`.
- **Rejected:** `sqlx`. Its main benefits (async, compile-time checked queries) need a build-time database or an offline query cache. FTS5 support in its bundled SQLite was unverified. Phase 0 proved FTS5 on bundled `rusqlite`.
- **Consequences:** Hand-written SQL, all in `db.rs`. Revisit only if the data layer outgrows that.
- **Where:** `db.rs::Db::run`.

## ADR-004: `rusqlite_migration`, `rusqlite` pinned to 0.40
- **Decision:** Ordered list of SQL strings applied by `rusqlite_migration`. The schema version is stored in `PRAGMA user_version`.
- **Why:** No migration files, no async requirement.
- **Constraint:** `rusqlite_migration` 2.6 does not support `rusqlite` 0.41, so 0.40 is pinned.
- **Rule:** Never edit an existing `M::up`. Add a new one.
- **Where:** `db.rs::migrations`, `SCHEMA_V1`.

## ADR-005: No foreign keys
- **Context:** The schema should move to another store easily.
- **Decision:** No `REFERENCES`, no `ON DELETE CASCADE`. `PRAGMA foreign_keys` is never turned on. The bundled SQLite defaults to ON, so connection setup sets it OFF explicitly (tested: `foreign_keys_stay_off`).
- **Consequences:** Relations are enforced in code, and indexes are declared by hand (nothing creates them implicitly). See ADR-006.

## ADR-006: Integrity by single delete paths and orphan sweep
- **Decision:**
  1. Every delete goes through `delete_account`, `delete_messages`, `delete_labels` in `db.rs`.
  2. Each removes child rows first, in the same transaction as the parent.
  3. Inserts check that the account exists in the same transaction (`ensure_account`).
  4. Folder syncs and repair end with `sweep_orphans`, which logs a warning if it removes anything (that means a bug).
- **Deviation from PLAN.md:** The plan says inserts also check the message and label exist for `message_labels`. The code checks only the account. Message and label ids for links come from the same transaction, so the extra check was not needed.
- **Also:** `sweep_orphans` is the only `DELETE` outside the three functions (it removes dangling links only).
- **Where:** `db.rs`; tests `delete_messages_leaves_no_orphans`, `delete_account_removes_everything_of_that_account_only`, `sweep_orphans_removes_dangling_links`.

## ADR-007: `sync_state` as per-account key/value
- **Decision:** `sync_state(account_id, key, value)` with primary key `(account_id, key)`.
- **Why:** JMAP will need different keys (state strings per object type). New keys need no migration. Wiping an account's rows forces a full reconcile, which is the repair path.
- **Rules:** Every read and write takes an `account_id`. No global keys. Global app settings go in a separate `app_settings` table later.
- **Keys today:** `history_id`, `folder:<id>:state`, `folder:<id>:page_token`. See [database.md](database.md#sync_state).

## ADR-008: Folders are a label or a search; only Inbox auto-syncs
- **Decision:** A folder is a Gmail label (`Folder::Label`) or Archive (`Folder::Archive`, a search: `-in:inbox -in:sent -in:drafts`). Six folders are offered. Only the Inbox is kept current by incremental sync. Other folders sync when the user picks one and presses Sync.
- **Why:** Gmail has no Archive label. Syncing every folder automatically on a 50,000 message mailbox is too slow at the quota ceiling (see ADR-012).
- **Consequences:** A new message that arrives outside the Inbox is not fetched until its folder is synced. Messages already stored are always refreshed by the Inbox sync, whatever folder they are in.
- **Where:** `gmail/folder.rs`, `sync.rs::incremental`.

## ADR-009: A message is stored once; folder membership is a query
- **Decision:** One `messages` row per `(account_id, remote_id)`. Membership is computed from `message_labels` (`Membership::HasLabel` / `HasNoneOf`), not a stored column.
- **Why:** A message can be in several folders. Archive is "none of these labels", which a stored folder column cannot express.
- **Where:** `db.rs::Membership::filter`, `folder.rs::membership`.

## ADR-010: Header storage choices
- `messages.date` comes from Gmail `internalDate` (ms epoch). The `Date` header is not requested.
- `to_addrs`, `cc_addrs`, `bcc_addrs` keep the raw header string. Structured parsing later. `from` is split into name and address by `parse_address`.
- `is_read` and `is_starred` are columns derived from the `UNREAD` and `STARRED` labels. Those labels are also kept in `message_labels`.
- No `threads` table: `thread_id` is a column.
- Remote deletions are hard-deleted locally.

## ADR-011: Header fetch: single `messages.get`, 4 in flight, paced
- **Decision:** `Api::fetch_metadata` calls `messages.get?format=metadata` once per id, `CONCURRENCY = 4` at a time, started at the shared pace.
- **Why:** Simple, no multipart parsing. The batch endpoint does not reduce quota cost (each call inside a batch costs its units).
- **Measured:** Gmail returned 403 after about 340 gets in a minute (5.7 per second) on a real account, below the documented 20 per second. 1,003 messages synced at 4.4 per second without errors. A 50,000 message mailbox needs at least 2.5 hours at that ceiling.
- **Upgrade path:** Gmail batch endpoint (`POST https://www.googleapis.com/batch/gmail/v1`, up to 100 calls, Google advises about 50) to cut round trips. `fetch_metadata` is the only function to change.
- **Where:** `api.rs::fetch_metadata`.

## ADR-012: Shared, adaptive rate limiting
- **Decision:**
  - One `Pacing` per `Api`: start interval 200 ms (5 per second), slowed by 50% at most once per minute down to 1 second.
  - A rate-limit response (429, or 403 with `rateLimitExceeded` / `userRateLimitExceeded`) pauses all requests, not just the failing one, because the quota is per user.
  - Backoff doubles from 4 s up to 60 s, randomized to 50 to 100%. A server `Retry-After` wins. At most 8 retries.
  - Only the first failure of a pause is logged as a warning.
- **Why:** On a real account 14 and then 7 requests per second were both rejected even though the documented quota allows 20, so the client adapts instead of trusting the number. Once a minute's budget is spent every request fails until the minute ends, hence the 4 s starting wait and once-per-minute slow-down.
- **Pace lifetime:** the slower pace lasts until the app restarts, as PLAN.md says. (Until ADR-030 it did not: `Pacing` belongs to the `Api`, and a new `Api` was created per command call. Fixed, KI-01.) With several accounts, each account has its own `Pacing`, because the quota is per user.
- **Where:** `rate_limit.rs`, `api.rs::get`.

## ADR-013: Read `historyId` before listing
- **Decision:** If no `history_id` is stored, `sync_folder` reads `users.getProfile` first, stores it, and only then lists messages. `repair` does the same.
- **Why:** Changes made while a long listing runs are then replayed by the next incremental sync, not missed.

## ADR-014: Save `historyId` last
- **Decision:** `incremental` writes messages, deletions, and then the new `history_id` in one `db.run`; `repair` saves it after storing.
- **Why:** If anything fails earlier, the same changes are replayed next time. Replays are safe because upserts are idempotent.

## ADR-015: Hand-rolled OAuth (PKCE, loopback)
- **Decision:** Authorization code flow with PKCE (RFC 7636) and a loopback redirect (RFC 8252), implemented in `oauth.rs` (about 100 lines of logic).
- **Rejected:** the `oauth2` crate: it still pulls an older `reqwest` and `rand`.
- **Details:** random `state` checked on return; `access_type=offline` and `prompt=consent` so Google returns a refresh token every time; loopback listener on `127.0.0.1:0` (OS-chosen port), 5-minute overall timeout.

## ADR-016: Bring-your-own Google credentials
- **Decision:** Patra ships no client id or secret. The user creates a "Desktop app" OAuth client and saves its JSON as `~/.config/dev.patra.app/google_client.json` (`config.rs`).
- **Why:** No shared secret in the repo; no verification burden for the project.
- **Consequence:** Users should publish their consent screen "In production" (unverified) to avoid 7-day token expiry. The README has the walkthrough.

## ADR-017: Refresh token in OS keystore, keyed `gmail:<account_id>`
- **Decision:** One keystore entry per account, service `dev.patra.app`, user `gmail:<account_id>`, value is JSON `{email, refresh_token}`.
- **Order:** The account row is created first, because its id names the entry.
- **Why:** Tokens never go in SQLite or on disk. Account ids make multi-account possible later.
- **Gap:** Only Linux (Secret Service) is implemented.

## ADR-018: Scope `gmail.readonly`
- **Status:** Superseded by ADR-038.
- **Decision:** Request only read access. Adding `gmail.modify` and `gmail.send` later needs re-consent.

## ADR-019: No `Provider` trait yet
- **Decision:** Gmail lives in its own module `gmail/`. Extract a trait when JMAP is added.
- **Why:** A trait designed from one implementation is guesswork.

## ADR-020: Errors reach the UI as plain strings
- **Status:** Superseded by ADR-029 (errors are now `{kind, message}`).
- **Decision:** `gmail::Error` implements `Serialize` by writing its `Display` text. The JS Promise rejects with that string.
- **Variants:** `NeedsLogin`, `NotFound`, `Other(String)`. `NeedsLogin` and `NotFound` are also used internally for control flow (sign-in prompt; history expired).
- **Consequence:** The UI cannot branch on error kind from a rejection. It gets `NeedsLogin` only through `Status::NeedsLogin` from `gmail_status` / on sync via the message text.
- **Privacy:** `From<reqwest::Error>` strips the URL (`without_url`). Gmail error bodies are logged, not returned.

## ADR-021: Progress via closure; sync code is Tauri-free
- **Decision:** `sync::sync(..., on_progress: &impl Fn(i64))`. The command passes a closure that emits `gmail-sync-progress`.
- **Why:** `sync.rs` can be tested without Tauri.

## ADR-022: Single account in the UI
- **Status:** Superseded by ADR-028. `first_account` no longer exists.
- **Decision:** `db::first_account` (oldest by id) is the account for every command.
- **Why:** Multi-account is later work. The schema is already multi-account (every table has `account_id`; `sync_state` is keyed per account).
- **Consequence:** See [known-issues.md](known-issues.md#ki-05).

## ADR-023: Library crate plus stub `main.rs`
- **Decision:** All logic in `patra_lib` (`lib.rs`); `main.rs` only calls `run()`. The library name differs from the binary name (`patra_lib`) to avoid a Windows clash (cargo issue 8519).
- **Why:** Android needs a library entry point (`#[tauri::mobile_entry_point]`).

## ADR-024: Tests use a fake Gmail server and unresolvable base URLs
- **Decision:** `test_support::serve` runs a local TCP server with a handler closure. In test builds `BASE` is `http://gmail.invalid/...` and `REVOKE_URL` is `http://oauth.invalid/revoke`; tests must call `for_test(base)` to point at the fake.
- **Why:** A test that forgets the fake fails instead of spending quota or touching a real account.

## ADR-025: Render mail: sanitize, sandboxed iframe, images blocked (Superseded by ADR-035)
- Store raw HTML. Sanitize at render time with `ammonia`.
- Render in a sandboxed iframe (`srcdoc`, `sandbox` without `allow-scripts`), CSP `default-src 'none'`, `style-src 'unsafe-inline'`.
- Remote images blocked by default, per-sender allow list. Links open in the system browser and show the real URL if it differs from the text. `cid:` images resolved locally. Plain-text fallback.

## ADR-026: Bodies: window and attachments on demand (Planned)
- Sync window configurable per account (default about 6 months on Android, all on desktop). Headers always sync; bodies only inside the window.
- Attachments never stored locally; fetched on demand.
- Update (Phase 3): `message_bodies` and `attachments` (metadata) exist since schema V3; the `messages.body_state` column was not added (a body row is the state). Still future: `message_search` (FTS5, `unicode61`, diacritics removed, prefix indexes), `attachments` (metadata). Future columns: `accounts.sync_window_days`, `messages.body_state`.

## ADR-027: Android: foreground sync first, OAuth approach open (Open)
- v1: sync on app open and in the foreground only. Later: WorkManager polling (15 minute minimum) and notifications via a custom Tauri Kotlin plugin. Gmail push is out (needs Pub/Sub); revisit with JMAP EventSource.
- **Open:** Android OAuth flow (Android client type with custom scheme and signing SHA-1, versus loopback). Test after Phase 3. UNVERIFIED.

## ADR-028: Multi-account with a unified scope
- **Context:** The UI used `first_account`, so a second sign-in was unreachable (KI-05). The user wants a unified inbox by default, switchable to one account and back.
- **Decision:** The UI has a **scope**: `"all"` (default) or one account id, kept in `localStorage` key `patra.scope`. The scope decides what the list shows (`messages_list.accountId` is `null` for all) and what Sync covers (`gmail_sync.accountIds`). The folder dropdown works in both. Unified sync runs the selected folder for every account that is not flagged `needs_login`, in parallel. A single account's view syncs only that account.
- **Why:** Matches how mail is used; the schema was already multi-account (`account_id` everywhere, `sync_state` per account).
- **Details:**
  - Unified lists merge rows ordered by `(date, id)` descending with keyset paging. `Membership::filter(None)` drops the account condition. Label remote ids (`INBOX`, ...) are the same strings in every Gmail account.
  - Migration V2 adds `messages_by_date_all (date DESC, id DESC)` because the existing index starts with `account_id`.
  - Emails are lower-cased in `upsert_account`; signing in with an existing email reuses its row.
  - One shared `google_client.json` for all accounts.
  - Removing an account deletes only that account (`gmail_logout(accountId)`); if it was the scope, the UI falls back to "all".
- **Consequences:** `first_account` was removed (`list_accounts`, `get_account` replace it). A failing account never stops the others: each gets a `SyncReport`.

## ADR-029: Structured errors `{kind, message}`
- **Supersedes:** ADR-020.
- **Decision:** `gmail::Error` serializes as `{ "kind": "...", "message": "..." }`. Kinds: `offline`, `needs_login`, `busy`, `not_found`, `other`. New variants: `Offline`, `Busy`, plus internal `BadRequest` and `InvalidPageToken` (both report as `other`).
- **Why:** The UI must tell "no internet" from other failures to show a banner and keep local data visible. Plain strings forced string matching.
- **Offline detection:** `From<reqwest::Error>`: `is_connect() || is_timeout()` becomes `Error::Offline`. The browser's `navigator.onLine` is only a hint (unreliable in Linux WebViews). Timeouts: connect 10 s (`CONNECT_TIMEOUT`), whole request 30 s (`REQUEST_TIMEOUT`), so a network that silently drops packets is reported as offline after 10 s, not 30 s. See KI-15.
- **Privacy rules from ADR-020 stay:** URLs are stripped from network errors; Gmail error bodies are logged, not returned.
- **Added later:** kind `wrong_account` (`Error::WrongAccount { expected, got }`), see ADR-034.

## ADR-030: Shared session per account, per-account locks
- **Context:** `open_session` built a new `Api` for every command, so rate-limit pacing reset each time (KI-01), and nothing stopped two operations running on one account (KI-03).
- **Decision:** Tauri-managed state in `gmail/session.rs`:
  - `Sessions`: `Mutex<HashMap<i64, Arc<Api>>>`. `open_session` returns the cached `Api` or connects and inserts (`insert_if_absent`). Dropped on sign-out or when Google rejects the sign-in. A fresh sign-in replaces it.
  - `AccountLocks`: one `tokio::sync::Mutex<()>` per account, taken with `try_lock_owned`. Sync and sign-out hold it for their whole run. A second caller gets `Error::Busy` immediately (no queue).
  - `LoginLock`: one browser sign-in at a time.
- **Why:** Pacing and a slowed pace now last until restart (as PLAN.md says); Gmail's quota is per user, so each account has its own `Pacing`. Fail-fast `Busy` is simpler and clearer than queueing.
- **Constraints:** std mutexes are never held across `.await`. Requires tokio feature `sync`.

## ADR-031: Local-first account list, last-known totals in `sync_state`
- **Decision:** `gmail_status` is replaced by `accounts_list` (SQLite + keystore only, works offline) and `gmail_refresh(accountId)` (network). Per-account `sync_state` keys: `inbox_total`, `inbox_total_at`, `needs_login`.
- **Why:** The app must start and show stored mail with no connection (fixes KI-02, KI-09). `needs_login` is stored so the UI can show "sign in needed" offline; it is set when Google answers `invalid_grant` and cleared by a successful sign-in or refresh.
- **Consequences:** `Account.auth` is a local guess, not proof the token works. Startup refreshes each account in the background; an offline result only raises the banner.

## ADR-032: Minimal read-only message list pulled forward from Phase 3
- **Context:** A unified inbox and "read stored mail offline" need a list. PLAN.md had the list in Phase 3 with bodies.
- **Decision:** Add `messages_list` (new `mail.rs`, SQLite only) and a read-only list in the UI: sender, subject, date, snippet, read/star state, account label in the unified view, "Load more". Rows are not clickable. No bodies, no search.
- **Why:** Smallest thing that makes the scope switch and offline reading real. `mail.rs` is the provider-neutral read side (ADR-002); `gmail/` stays write-only.
- **Consequences:** Phase 3 now starts from "open a message" rather than "build a list". PLAN.md is updated.

## ADR-033: Spam and Trash are kept once the user started syncing them
- **Context:** The Inbox sync (`incremental`) keeps Spam and Trash mail out unless the user asked for that folder (ADR-008). The check was `folder state exists`, which is true for `in_progress` as well as `done`. KI-06 asked whether it should require `done`.
- **Decision:** Keep the rule: **started counts**. It is now an explicit helper, `sync::folder_requested(db, account_id, label)`, with a doc comment, and Spam and Trash are decided independently.
- **Why:** Requiring `done` loses data. Scenario: Spam is half synced (`in_progress`, saved page token at page 2), message X from page 1 is stored, then a label change on X reaches the Inbox sync. With a `done`-only rule X is dropped. The resumed Spam sync continues at page 2, never lists X again, and finishes `done` without it, until the user syncs Spam again (a refresh lists from page one).
- **Rejected:** (B) require `done` plus a repair step that re-lists folders left `in_progress`: more code and state for no user benefit. (C) a separate "started" marker: `folder:<ID>:state` already says it.
- **Tests:** `incremental_sync_keeps_spam_while_the_spam_folder_is_in_progress`, `..._keeps_trash_once_the_trash_folder_was_synced`, `..._keeps_trash_out_until_the_trash_folder_is_requested` (asking for Spam does not open Trash), plus the existing spam tests. Checked by temporarily making the rule strict: the in-progress test fails.
- **Where:** `gmail/sync.rs`.

## ADR-034: "Sign in again" verifies the account that signs in
- **Context:** KI-14. The "Sign in again" button ran the generic sign-in. Choosing another Google account created a new account and left the flagged one flagged.
- **Decision:** `gmail_login(accountId?)`. With an id, the sign-in renews that account:
  1. Google is asked to preselect it (`login_hint=<email>` in the auth URL, `oauth::auth_url`). This is only a hint; the user can still choose another account.
  2. After `profile()` and **before anything is saved**, `check_signed_in_as(expected, got)` compares the emails (lower-cased). A different account fails with `Error::WrongAccount { expected, got }` (kind `wrong_account`). No account row, keystore entry, or session is written, and the `needs_login` flag is unchanged.
  3. Without an id (`+ Add account`, the empty-state button) any account is accepted, as before. Signing in with an already added email silently renews it (unchanged).
- **Rejected:** offering to add the other account as a new one from this button. The button names a specific account, so a different one is a mistake; **+ Add account** stays the deliberate way.
- **Wrong token is not revoked.** It exists only in memory and is dropped. Revoking at Google might revoke the whole grant for that user and client, which could break an account already added with that email (UNVERIFIED how Google scopes it). An unused grant at Google is harmless; the user can remove it in their Google account settings.
- **Why a pure check function:** `gmail_login` needs an `AppHandle`, the browser, and Google, so it cannot be unit tested. `check_signed_in_as` and `auth_url` are tested directly.
- **Where:** `gmail/oauth.rs` (`auth_url`), `gmail/mod.rs` (`check_signed_in_as`, `gmail_login`, `Error::WrongAccount`), `src/lib/app.svelte.ts` (`signInAgain`), `src/lib/AccountBar.svelte`.

## ADR-035: Rendering mail: sanitize on write, sandboxed iframe with one pinned script, strict app CSP
- **Context:** Phase 3 shows mail HTML, which is hostile input. Supersedes ADR-025, which planned sanitizing at render time, a script-less sandbox, and a per-sender image allow list.
- **Decision:**
  1. **Sanitize once, when the body is downloaded** (`sanitize.rs`, `ammonia` allow-list, plus the CSS filter in `sanitize_css.rs`), and store only the sanitized HTML. The raw HTML is never stored, so it is never one bug away from being shown. Cost: a better sanitizer later does not improve old rows. A later migration can delete the rows to force a download.
  2. **Remote images are blocked by default.** The sanitizer renames a remote image's `src` to `data-patra-src`. A per-message **Load images** button turns them back (in memory, never saved) and widens the iframe's CSP for that message. No per-sender list yet.
  3. **Display in an iframe**: `srcdoc`, `sandbox="allow-scripts"` (no `allow-same-origin`, popups or top navigation), `referrerpolicy="no-referrer"`, its own CSP (`default-src 'none'`, images only from `data:` until asked, inline styles, one script pinned by SHA-256 hash). That script only reports link clicks to the app with `postMessage`; the app accepts the message only from the iframe's window, and Rust opens only `http`, `https` and `mailto` (`open_link`). The sandbox differs from ADR-025 (no scripts) because a script-less page cannot report clicks. The mail itself still cannot run script: the sanitizer removes it and the page CSP allows only the hash.
  4. **The app CSP** (`tauri.conf.json`) is strict and also lists the link script's hash in `script-src` and `http:`/`https:` in `img-src`. Reason, found in Chromium: an `srcdoc` page obeys the CSP of the page that contains it, so without these two entries the link script is blocked and **Load images** loads nothing. The app page itself still renders no remote content.
  5. Plain-text mail goes in a `<pre>` (text interpolation, no iframe). Links in it are made by `linkify` (KI-19, fixed). `<style>` blocks are kept after filtering (KI-18, fixed): `sanitize_css::filter_stylesheet` rebuilds them, `class` and `id` attributes are kept. The KI suggested inlining the rules into elements; keeping the filtered block gives the same safety (the iframe isolates it and its CSP still allows only inline styles) and also keeps `@media` and `:hover`.
- **Rejected:** keeping the raw HTML to re-sanitize later (more risk, more space); a sandbox with no scripts (cannot open links); a client-side sanitizer (Safari-class engines lack the Sanitizer API; WebKitGTK is one).
- **Consequences:** `tauri.conf.json` and `LINK_SCRIPT_HASH` in `messageDocument.ts` must change together (`csp.test.ts` fails if they differ). If an inline `<style>` ever appears in the built `index.html`, Tauri adds a style nonce and `'unsafe-inline'` stops applying, which would also strip message colours; the fix is `dangerousDisableAssetCspModification: ["style-src"]`.
- **Where:** `src-tauri/src/{sanitize,sanitize_css,links}.rs`, `gmail/mime.rs`, `src/lib/{messageDocument,MessagePane,Mailbox}`, `tauri.conf.json`.

## ADR-036: Search: a trigram full-text index, terms under 3 characters ignored
- **Context:** Phase 4. `PLAN.md` had planned an FTS5 index with the word tokenizer (`unicode61`, diacritics removed, prefix indexes) and said "no trigram for now". The user asked for matches **anywhere inside words** (`voic` finds `invoice`).
- **Decision:**
  1. **One FTS5 table, `message_search`, with the `trigram` tokenizer** (`case_sensitive 0 remove_diacritics 1`). Columns: subject, sender, recipients, attachments, snippet, body. `rowid` is `messages.id`. This supersedes the `PLAN.md` tokenizer line (now updated).
  2. **Terms under 3 characters are ignored** and reported to the UI (`ignored`). A trigram index cannot answer them; a scan with `LIKE` was designed and rejected as not worth it for v1.
  3. **The index is kept in step by code** (`upsert_messages`, `save_body`, `delete_messages`, `delete_account`, `sweep_orphans`), not by triggers, like every other relation here. The migration fills it, including bodies stored before it existed (`M::up_with_hook`).
  4. **Typed text is parsed, never passed to FTS5** (`search_query.rs`): every term becomes a quoted string, quotes doubled; only `from:` `to:` `subject:` are recognized.
  5. **Searches cover all mail except Spam and Trash**, in the chosen account scope, in three orders (best match, newest, oldest). Newest and oldest page by keyset; best match by offset and stops at 500 results.
  6. **Excerpts and highlights are built in Rust** (`excerpt.rs`), because SQLite's `snippet()` is unreliable with a trigram tokenizer. The marks are two private-use characters; the page turns them into `<mark>` elements; no HTML comes from the database.
  7. **Only bodies of opened messages are searchable in full**; header text and the Gmail snippet cover every synced message. The UI says how much is covered (`coverage`).
- **Rejected:** typo tolerance (the user chose substring matching; can be added later); downloading bodies for search; searching Gmail itself; a word-based index plus a separate substring index.
- **Consequences:** the index is about 5 times the size of the indexed text (measured about 11 KB per opened message, 0.75 KB per message for headers); ranking by `bm25` over trigrams is less sharp than word-based ranking (column weights make subject and sender matches win); Chinese and Japanese words of 1 or 2 characters cannot be searched (KI-22).
- **Where:** `src-tauri/src/{text,search_query,excerpt}.rs`, `db.rs` (schema V4, `search_messages`, `search_coverage`), `mail.rs` (`messages_search`), `src/lib/{SearchBox.svelte,excerpt.ts,debounce.ts,shortcuts.ts,searchStatus.ts}`.

## ADR-037: Search: the whole typed text first, then some of the words; excerpts that show the words together
- **Context:** after the first manual use of search: typing `individual remitt` found the right message but highlighted only `remitt`, and the user asked that the complete text be considered first, then sub-phrases and words. The cause of the highlight was the excerpt window (it opened at the first match of any word, 360 characters before the other word); the search itself had required both words.
- **Decision (amends ADR-036):**
  1. **Two tiers.** With at least two plain words, messages that have **all** the words come first and messages that have **some** of them follow (flagged `partial`, with a line in the list: "Only some of the words match"). This holds in every order. Filtered terms (`from:` `to:` `subject:`) stay required. One plain word: no partial tier.
  2. **Phrase first in best match.** The query also lists the whole typed text and every run of neighbouring words as phrases. They do not widen the result set, but `bm25` scores a message with the words in a row above one with them apart, then pairs, then separate words.
  3. **Excerpts follow the search.** The window with the words in a row (longest run first), else the most different words; the best column, not the first; two short windows joined by `…` when the words are too far apart for one. Excerpts may use two lines in the list.
  4. The date cursor carries the tier: `{ after: { tier, date, id } }`.
- **Rejected:** matching any word as the only rule (noisy, and no sense of "best"); relaxing filtered terms; boosting by a second query per tier (slower); showing a single window only (hid the second word in the reported case).
- **Consequences:** an OR-style query returns more rows, so multi-word searches cost more (measured 350 ms worst case, four common words over 20,000 messages, debug build). The 500 cap counts partial matches. KI-23 and KI-22 are unchanged.
- **Where:** `search_query.rs` (`MatchPlan`, `build_plan`), `db.rs` (`search_messages`, `SearchCursor`), `mail.rs`, `excerpt.rs`, `src/lib/{MessageList.svelte,searchStatus.ts}`.

## ADR-038: Scope `gmail.modify`; a token without it is `needs_scope`
- **Context:** Phase 5 (mail actions, `docs/plans/phase-5-actions.md`) changes labels, trashes and untrashes. `gmail.readonly` cannot do that. Supersedes ADR-018.
- **Decision:**
  1. `SCOPE` in `gmail/oauth.rs` is `https://www.googleapis.com/auth/gmail.modify`. It is a superset, so reading still works. It cannot send mail or delete it permanently.
  2. Accounts signed in before this change hold a read-only token. Gmail answers their first change with 403. `Api::get` (and the write calls added in step 2) map a 403 whose body names `insufficientPermissions` or `ACCESS_TOKEN_SCOPE_INSUFFICIENT` to `Error::NeedsScope` (kind `needs_scope`, message "Patra needs permission to change mail. Sign in again."). It is not retried.
  3. The existing "Sign in again" flow (ADR-034) renews the token and asks for the new scope (`prompt=consent` is already set). No new sign-in screen.
- **Why:** The scope is the least that allows labels and trash. `gmail.send` comes with compose.
- **Rejected:** keeping `gmail.readonly` and asking for `gmail.modify` only when the first action is tried (a second consent flow and a state that the account is half-permitted); `https://mail.google.com/` (full access, includes permanent delete).
- **UNVERIFIED:** the exact 403 body for a missing scope (both known spellings are matched); that an unverified app may request `gmail.modify` for the account in use (the README now says to add it on the consent screen).
- **Where:** `gmail/oauth.rs` (`SCOPE`), `gmail/api.rs` (`is_insufficient_scope`, `get`), `gmail/mod.rs` (`Error::NeedsScope`), `src/lib/api.ts` (`AppError`).

## ADR-039: Outbox: local-first label changes in `pending_actions`
- **Context:** Phase 5 actions (archive, trash, star, read, spam) must work offline, and the UI reads only SQLite (`docs/plans/phase-5-actions.md`, sections 3 and 4). This reverses the first draft ("Gmail first, then store").
- **Decision:**
  1. `db::enqueue_action` changes the message locally and merges the change into one `pending_actions` row per message, in one transaction (schema V5). A sender (step 4) sends the rows to Gmail later.
  2. A change that undoes the waiting one cancels it (star, unstar: nothing to send). The row's `seq` is bumped on every merge; a send deletes the row only if `seq` is unchanged.
  3. `upsert_messages` applies a waiting change on top of what Gmail reports, so a sync cannot undo it.
  4. **Added column `sending` (not in the plan's table).** Without it, a cancel could delete a row whose change is already on its way to Gmail: archive, picked for sending, move to Inbox cancels the row, the send succeeds, and Gmail has the message archived while Patra shows it in the Inbox. With `sending = 1` (set by `claim_pending`, cleared by `finish_pending`, `release_pending`, `fail_pending` and at start), a merge records the undo instead of cancelling, and the row is sent again.
  5. New delete paths join the integrity rules (`docs/database.md` section 4): `finish_pending`, `drop_pending`, and the outbox rows in `delete_account`, `delete_messages`, `sweep_orphans`. `AGENTS.md` lists them (step 8).
- **Rejected:** deleting a row on cancel even while it is being sent (loses the undo, above); keeping the cancelled row with an empty change (the sender would delete it without telling Gmail about the undo).
- **Where:** `db.rs` (`SCHEMA_V5`, `LabelChange`, `enqueue_action` (now test-only, see ADR-042), `claim_pending`, `finish_pending`, ...).

## ADR-040: Actions: label table, how the outbox sends, failure rules
- **Context:** `docs/plans/phase-5-actions.md` sections 1 and 4. ADR-039 stores the changes; this is how they are sent.
- **Decision:**
  1. `gmail/action.rs` has one `Action` enum and one pure `Action::labels()`. Trash adds `TRASH` and removes `INBOX` locally, so the message leaves the Inbox at once.
  2. `outbox::plan_sends` (pure) groups waiting rows by exact change. A group of 10 or more goes in `messages.batchModify` (chunks of 500); smaller groups and lone rows go in single calls. Rows that touch `TRASH` or `SPAM` were **never batched** until a real batch with those labels was checked. **Checked 2026-12-14 (Phase 6 step A7):** real Gmail accepted batches of 10 and 14 Trash changes (no "batch failed" warning in `patra.log`) and, as the user reported, Spam; `NOT_BATCHED` in `outbox.rs` is now empty but kept, so one label can be put back if Gmail ever rejects it.
  3. A single send: a change that adds `TRASH` is `messages.trash` (a removed `INBOX` needs no call of its own), one that removes `TRASH` is `messages.untrash`, and what is left is one `messages.modify`. The labels Gmail reports replace the local ones.
  4. Failure rules: `Offline`, `NeedsLogin`, `NeedsScope` stop the send and keep every row with no failure counted; 404 drops the row; a failed batch is retried one by one; any other error counts an attempt, and 5 in a row drop the row and fetch the message again. A row that failed is not tried again within the same call. Rate limits use the `Api` pacing and backoff.
  5. `NeedsLogin` and `NeedsScope` mark the account `needs_login` (ADR-038), so the existing "Sign in again" renews it. The cost: unified sync skips the account until then.
  6. After a send is confirmed, a message that carries `SPAM` or `TRASH` is deleted locally if that folder was never requested (ADR-033), unless a newer change is waiting for it.
  7. A send starts after each action, at start, after every sync, from `outbox_send_now`, and from a timer (60 s; 300 s after 5 failed rounds). Two sends of one account never overlap (`Outbox` lock); a trigger that finds a send running is skipped and the timer catches anything it missed. **Superseded by ADR-042:** a send after an action starts 5 seconds later, and no trigger but Send now sends a change younger than 5 seconds.
  8. `Membership::HasLabelButNone`: Inbox, Sent and Drafts leave out messages that carry `SPAM` or `TRASH`, as Gmail's own listing does. Without it a message trashed from Sent stayed in the Sent list.
- **Rejected:** one `modify` for every trash (the plan names `messages.trash`); batching trash and spam now (unverified).
- **Where:** `gmail/action.rs`, `gmail/outbox.rs`, `mail.rs` (`act_on_message`, `message_act`; now `act_on_messages`, `messages_act`, see ADR-042), `gmail/folder.rs`, `db.rs` (`Membership`).

## ADR-041: `rusqlite` pinned to 0.43
- **Context:** `cargo audit` reported RUSTSEC-2026-0459 (`libsqlite3-sys` 0.38, bundled C SQLite CVE-2026-119375), fixed from `libsqlite3-sys` 0.39. `rusqlite` 0.40 uses 0.38.
- **Decision:** Pin `rusqlite` 0.43 (`libsqlite3-sys` 0.40) and `rusqlite_migration` 2.9. This supersedes the pin in ADR-004; the rest of ADR-004 still holds.
- **Constraint:** `rusqlite_migration` 2.9 needs `rusqlite` 0.43, so 0.44 cannot be used (two `libsqlite3-sys` copies are not allowed, `links = "sqlite3"`).
- **Where:** `src-tauri/Cargo.toml`.

## ADR-042: A 5-second hold before a change is sent, and undo
- **Context:** `docs/plans/phase-6-multiselect-attachments.md` part A. With bulk actions a wrong click changes up to 500 messages. The outbox (ADR-039) already holds every change locally, so a short delay before sending makes an undo cheap: nothing has reached Gmail yet.
- **Decision:**
  1. **The hold.** `pending_actions.updated_at_ms` (schema V6, milliseconds, set on creation and on every merge). `db::claim_pending(conn, account, ready_before_ms)` picks only rows with `updated_at_ms <= ready_before_ms`. `outbox::UNDO_HOLD` is 5 seconds; `Hold::Respect` passes `now - UNDO_HOLD`, `Hold::Skip` passes `i64::MAX`. Respect: the delayed send after an action (`send_after_hold`: `UNDO_HOLD` plus a 250 ms margin), the send after a sync, app start, the timer, and `outbox_send_now(skipHold: false)` (the browser `online` event). Skip: the **Send now** button (`skipHold: true`), which also hides the toast. A new action on a message restarts its hold. This supersedes point 7 of ADR-040 (a send "after each action").
  2. **The token.** `messages_act(ids, action)` (one message or up to 500, one transaction) replaces `message_act` and returns `{ rows, undo }`. `UndoStore` (`undo.rs`) keeps, in memory for `UNDO_HOLD`, the reverse of what each message **really** changed (`LabelChange::really_changing`): a star on a starred message changes nothing, is not recorded, and is not undone.
  3. **Undo.** `message_undo(id)` applies the reverse through the same merge (`db::enqueue_changes`). A waiting row is cancelled: nothing is sent. If a sender picked the row at the 5-second mark (`sending = 1`), ADR-039 point 4 records the undo instead and it is sent, so Gmail ends up right. An unknown, used or older token is `Error::Expired` (kind `expired`, "Too late to undo."). A token works once.
  4. **What the user sees.** The list changes at once as in Phase 5; only the sending waits. One toast at a time, 5 seconds, **Undo** and dismiss; a newer action replaces it. Every action shows it, also a single star. The automatic mark read on opening a message does not (it is still held 5 seconds like any change). A change made just before the app closes is saved and sent at the next start; its undo is gone (KI-29).
- **Rejected:** an undo that sends the opposite change to Gmail (two calls, and quota for nothing); a longer hold (the user waits longer to see the change in Gmail); keeping tokens in SQLite (an undo after a restart is not wanted).
- **Where:** `db.rs` (`SCHEMA_V6`, `enqueue_actions`, `enqueue_changes`, `claim_pending`, `count_pending_ready`), `gmail/outbox.rs` (`UNDO_HOLD`, `Hold`, `send_after_hold`), `undo.rs`, `mail.rs` (`act_on_messages`, `undo_action`, `messages_act`, `message_undo`), `gmail/mod.rs` (`Error::Expired`), `src/lib/undoToast.ts`, `src/lib/app.svelte.ts`.

## ADR-043: Attachments: save to Downloads, `cid:` pictures stored in `attachments.data`
- **Context:** `docs/plans/phase-6-multiselect-attachments.md` part B. Until now attachments were names and sizes, and mail that shows its own pictures (`<img src="cid:...">`) showed blank spots (KI-21). `PLAN.md` said "Attachments are never stored locally".
- **Decision:**
  1. **Schema V7:** `attachments.part_id` (Gmail's `partId`) and `attachments.data` (a BLOB). **One table, not two** (decision 15 of the plan): `save_body` deletes and re-inserts the rows of a message, so a second table keyed by `attachment_id` would be orphaned or point at another attachment. `data` holds only the bytes of inline raster pictures the HTML shows; every other attachment is downloaded when the user saves it and is not stored. Only `db::inline_images` reads `data`.
  2. **Saving:** `Api::download_attachment` tries the stored `attachmentId`, and after a 404 (or without one) fetches the message again and finds the part by `part_id` (old rows: by file name and size). Files go straight to Downloads, no dialog, no **Open** button, never overwritten, atomically written, never executable (`downloads.rs`). **Show folder** accepts only folders inside Downloads, resolved first. **Save all** writes every attachment except inline images into a new folder named after the subject, two downloads at a time, 100 MB cap, partial failures listed. Rules and tests: `docs/security.md` section 4c.
  3. **`cid:` pictures:** the sanitizer lets `cid:` through ammonia for `img src` only and turns it into a marker `data-patra-cid` (ammonia removes a marker that mail brings itself); `cid_references` lists what the HTML shows; at body download `inline::collect` keeps bytes Gmail sent inline and fetches the others (raster only, 1 MB each, 20 per message, 4 at a time); when a message is opened `fill_inline_images` turns each marker into a `data:` image **after reading the type from the bytes** (SVG is never shown, whatever it was called). The stored HTML stays small and never holds the bytes. No **Load images** click: they are part of the message. This extends layer 1 of ADR-035.
  4. **Old bodies:** a body saved before V7 that lists a picture with a Content-ID and no `part_id` is downloaded once more when it is opened and the app has a session for the account; any failure keeps the stored body. If fetching a picture fails with `offline`, `needs_login` or `needs_scope`, the body is not stored at all, so it is retried at the next open; any other failure loses that one picture.
- **Rejected:** a second table `inline_images` (above); a file dialog plugin (the plan chose Downloads); opening the saved file (a file from mail is never run by the app); storing every attachment (disk space, and `PLAN.md` kept "fetch on demand"); showing `cid:` images by a custom URL scheme (more code in Tauri for no gain).
- **Cost:** a body with pictures is larger in SQLite (up to 20 MB) and in the `message_get` answer; the first open of such a message costs up to 20 more requests (5 units each); UNVERIFIED against real Gmail (KI-30).
- **Where:** `db.rs` (`SCHEMA_V7`, `get_attachment`, `list_attachments`, `inline_images`, `needs_inline_refresh`), `gmail/mime.rs`, `gmail/api.rs` (`attachment_bytes`, `download_attachment`), `gmail/inline.rs`, `gmail/attachments.rs`, `downloads.rs`, `sanitize.rs`, `mail.rs` (`open_message`, `with_inline_images`), `links.rs` (`show_folder`), `src/lib/attachments.ts`, `MessagePane.svelte`.

