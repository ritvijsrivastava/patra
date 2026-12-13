# Plan: multi-account, unified inbox, and the Medium fixes

Status: **IMPLEMENTED** (phases A to F) and verified with `cargo test` (81 tests), `npm run check`, and `npm run build`. **Manually verified** in the real app with real Gmail accounts: the user ran the checklist (accounts and unified view, sync, offline, failure cases) and reported everything working as expected.

Deviations from this plan are listed in section 11.
Fixes: KI-01, KI-02, KI-03, KI-05, KI-07, KI-08 (and KI-09 as a side effect). See [../known-issues.md](../known-issues.md).

Your answers that shaped this plan:

| # | Your answer | Effect |
|---|---|---|
| 1 | The multi-account issue is KI-05 | Multi-account is the core of this plan. KI-02 (offline) is fixed by making the account list local-first. |
| 2 | Unified inbox, switchable to one account and back | New "scope": `all` or one account. Needs a message list. |
| 3 | Unified view syncs all accounts at once; single view syncs one | `gmail_sync` takes a list of account ids and runs them in parallel. |
| 4 | Remember choice in `localStorage`, default is unified | No schema change for the setting. |
| 5 | Keep last known totals in `sync_state`; offline shows stored mail; online-only actions give a clear no-internet message | New `sync_state` keys, a new `Offline` error kind, an offline banner. |

## 1. Scope

### In
1. Many accounts in the UI. Add account, remove one account, switch scope.
2. Unified view (default): messages of all accounts, newest first, per folder.
3. Single-account view and a way back to unified.
4. Sync all accounts in parallel (unified) or one (single).
5. Local-first start: the account list, folder counts, and messages load from SQLite with no network.
6. Offline: stored mail stays visible; actions that need the internet fail with a clear message.
7. Fixes: shared pacing (KI-01), per-account sync lock (KI-03), recover from a rejected page token (KI-07), keep partial fetch results (KI-08).

### Out (not in this plan)
- Message bodies, message view, HTML rendering (Phase 3).
- Search (Phase 4), actions (archive, star, delete), compose.
- Android/keystore on other platforms.
- Unread badges, notifications, per-account colours beyond a simple label.

### Scope note (assumption, see questions at the end)
A unified inbox needs a message list, and offline reading needs one too. `PLAN.md` puts the list in Phase 3. This plan pulls a **minimal read-only list** forward: sender, subject, date, snippet, read/starred flags, account label. Clicking a row does nothing yet.

## 2. Target behaviour

```mermaid
flowchart TD
    start([App start]) --> local[accounts_list: read SQLite + keystore only]
    local --> view[Show scope from localStorage<br/>default: Unified]
    view --> list[messages_list: read SQLite]
    start -.-> bg[Background: gmail_refresh per account]
    bg -- online --> upd[Update inbox total, clear/set needs_login]
    bg -- offline --> banner[Show offline banner, keep local data]
```

- **Scope** is `all` or a single account id. It decides what the list shows and what Sync does.
- **Sync button** label: `Sync Inbox (all accounts)` in unified, `Sync Inbox (me@example.com)` in single view. The folder dropdown applies to both.
- **Accounts needing sign-in** are skipped by unified sync and listed in the result; their stored mail still shows.
- **Offline**: list and counts work. Sync, Add account, and refresh show: "You're not connected to the internet. Mail stored on this device is still available."

## 3. Design changes

### 3.1 Backend state (Tauri `manage`d)

| State | Type | Purpose | Fixes |
|---|---|---|---|
| `Db` | existing | SQLite | |
| `Sessions` | `Mutex<HashMap<i64, Arc<Api>>>` | One `Api` per account, kept for the app's lifetime, so pacing (and the slowed pace) persists | KI-01 |
| `AccountLocks` | `Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>` | One lock per account. Sync and sign-out take it with `try_lock_owned` | KI-03 |
| `LoginLock` | `tokio::sync::Mutex<()>` | Only one browser sign-in at a time | |

Details:
- `open_session(app, sessions, account) -> Arc<Api>`: return the cached `Api` if present; else `Api::connect` (outside the std mutex, never held across `.await`), then insert. If two callers race, keep the first.
- Drop the cached entry when `NeedsLogin` happens and on sign-out.
- `Api` is `Send + Sync` already (std mutexes, `reqwest::Client`, strings); confirm at compile time.
- `Cargo.toml`: add tokio feature `sync` (for `tokio::sync::Mutex`).
- A busy account returns `Error::Busy`: "A sync or sign-out is already running for this account." No waiting, no queue.

### 3.2 Errors become structured (supersedes ADR-020)

Today the UI gets a plain string and cannot tell offline from other errors. New shape:

```ts
type AppError = { kind: "offline" | "needs_login" | "busy" | "not_found" | "other"; message: string };
```

Rust `Error` gains `Offline` and `Busy`. `Serialize` writes `{kind, message}`. The page's `run()` stores the whole object; the banner and buttons branch on `kind`.

Offline detection: in `From<reqwest::Error>`, `e.is_connect() || e.is_timeout()` → `Error::Offline`. Message: "You're not connected to the internet. Mail stored on this device is still available."
Caveat: `is_connect` also covers DNS failure and a refused connection, which is what we want. A slow network can look like a timeout; it is reported as offline, which is acceptable. The browser's `navigator.onLine` is used only as a hint for instant feedback (it is unreliable on Linux WebViews); the Rust error is the truth.

### 3.3 Local-first account list (fixes KI-02, KI-09)

`gmail_status` is split in two:

| Command | Network? | Returns |
|---|---|---|
| `accounts_list()` | **No** (SQLite + keystore) | `AccountView[]` |
| `gmail_refresh(account_id)` | Yes | `AccountView` (also stores latest inbox total, sets or clears `needs_login`) |

```ts
type AccountView = {
  id: number;
  email: string;
  auth: "ok" | "needs_login" | "keystore_unavailable";
  inbox_total: number | null;      // last known, from sync_state
  inbox_total_at: number | null;   // seconds since epoch when it was read
  folders: Folder[];               // synced + stored counts, local
};
```

How `auth` is decided offline:
- No keystore entry → `needs_login`.
- `sync_state` key `needs_login` = `1` (set when Google answered `invalid_grant`) → `needs_login`.
- Keystore call fails → `keystore_unavailable` (UI shows a warning; mail is still readable).
- Else `ok`.

New `sync_state` keys (per account):

| Key | Value | Written | Read |
|---|---|---|---|
| `inbox_total` | last known `messagesTotal` | `gmail_refresh`, `gmail_login` | `accounts_list` |
| `inbox_total_at` | seconds since epoch | same | `accounts_list` (UI shows "as of ...") |
| `needs_login` | `1` or absent | set on `invalid_grant`, cleared on successful login/refresh | `accounts_list` |

### 3.4 Sync across accounts (fixes KI-03)

```ts
gmail_sync({ accountIds: number[], folder: string }) -> SyncReport[]
type SyncReport = { account_id: number; ok: boolean; error?: AppError; folders: Folder[] };
```

Algorithm:
1. Validate `folder` with `Folder::parse`.
2. For each id: look up the account; `try_lock_owned` its `AccountLock`. Busy → report `busy` for that account.
3. For the rest, run in parallel with `futures_util::future::join_all`:
   `open_session` → `sync::sync(...)` with its own progress closure → `folder_infos`.
4. One account's failure never stops the others. Each result is a `SyncReport`.
5. Return all reports. The command itself fails only on invalid arguments.

Parallelism notes:
- Each account has its own `Api` and `Pacing` (Gmail's quota is per user, so accounts do not share it).
- SQLite stays one connection; writes serialize on its mutex. Each `db.run` is short.
- Progress event payload changes to `{ account_id, stored }`.

### 3.5 Message list (new, read-only)

DB (`db.rs`, all SQL stays there):
- `Membership::filter` takes `Option<i64>` for the account: `Some(id)` keeps `m.account_id = ?1`; `None` (unified) omits it. Update numbering of placeholders and tests.
- New `list_messages(conn, scope, &Membership, cursor, limit) -> Vec<MessageRow>`:

```sql
SELECT m.id, m.account_id, a.email, m.subject, m.from_name, m.from_addr,
       m.date, m.snippet, m.is_read, m.is_starred
FROM messages m JOIN accounts a ON a.id = m.account_id
WHERE <scope + membership filter>
  AND (?cur_date IS NULL OR m.date < ?cur_date OR (m.date = ?cur_date AND m.id < ?cur_id))
ORDER BY m.date DESC, m.id DESC
LIMIT ?limit
```

- Keyset cursor `(date, id)`, not `OFFSET`, so paging stays stable while sync inserts rows.
- **Migration V2**: `CREATE INDEX messages_by_date_all ON messages (date DESC, id DESC);` (the existing index starts with `account_id`, so it cannot serve a cross-account sort). No other schema change.
- Unified folders reuse the same label rules (`INBOX`, `SENT`, ... and Archive as "none of"). Label remote ids are the same strings in every Gmail account.

Command (provider-neutral read side, new `src-tauri/src/mail.rs`, so `gmail/` stays write-only per ADR-002):

```ts
messages_list({ accountId: number | null, folder: string, cursor: {date:number,id:number} | null, limit: number })
  -> { rows: MessageRow[]; next: {date:number,id:number} | null }
type MessageRow = { id:number; account_id:number; account_email:string; subject:string|null;
  from_name:string|null; from_addr:string|null; date:number; snippet:string; is_read:boolean; is_starred:boolean };
```

`accountId: null` means unified. Default `limit` 50; the UI has a "Load more" button (no virtual scrolling yet).

### 3.6 Login, logout, add account

- `gmail_login()` returns the new `AccountView`. The UI re-reads `accounts_list()`; nothing relies on `first_account` any more (fixes KI-05). `first_account` is removed; `list_accounts` and `get_account(id)` replace it.
- Signing in with an email that already exists reuses its row (existing `upsert_account`), replaces the token, clears `needs_login`.
- Normalize the email to lowercase before `upsert_account` so `Me@x.com` and `me@x.com` are one account.
- `LoginLock` prevents two overlapping browser sign-ins.
- `gmail_logout(accountId)`: take that account's lock, revoke, clear keystore, `delete_account`, drop the cached session. Then the UI falls back to unified if that account was the active scope.
- One shared `google_client.json` for all accounts.

### 3.7 Fixes folded in

**KI-01 shared pacing**: done by `Sessions` (3.1). Result: a slowed pace now lasts until the app restarts, matching `PLAN.md`. Update ADR-012 text.

**KI-03 overlapping syncs**: done by `AccountLocks` (3.1, 3.4).

**KI-07 rejected page token** (UNVERIFIED which status Gmail returns, probably 400 "Invalid pageToken"):
- `Api::get`: map HTTP 400 to a new internal `Error::BadRequest`.
- `list_message_ids`: when a page token was sent and the call fails with `BadRequest`, return `Error::InvalidPageToken`.
- `sync_folder`: on `InvalidPageToken` for a **resumed** run, delete `folder:<id>:page_token`, log a warning, restart listing from page one once (skip-stored makes it cheap). A second failure is returned as an error.
- Test with the fake server: first request with `pageToken=bad` → 400; expect restart and success.

**KI-08 partial results**: `fetch_metadata` returns what it has plus the error:

```rust
pub struct Fetched { pub found: Vec<NewMessage>, pub missing: Vec<String>, pub error: Option<Error> }
```

- `store_batches`: store `found` and delete `missing` first, then `if let Some(e) = fetched.error { return Err(e) }`. Progress is kept.
- One message with a bad `internalDate` is skipped with a warning instead of aborting the call.
- `incremental` stays all-or-nothing: on a fetch error it does not write and does not advance `history_id`, so the same changes replay (idempotent).
- Tests: fake server returns 500 for one id; the others are stored; the error is returned; resume continues.

## 4. Frontend plan

Split the single 139-line `+page.svelte` into small parts. Svelte 5 runes, no new dependencies.

| File | Role |
|---|---|
| `src/lib/api.ts` | Typed wrappers for each `invoke`, event listeners, the `AppError` and view types. |
| `src/lib/scope.svelte.ts` | `scope` state (`"all"` or account id), persisted in `localStorage` key `patra.scope`. Falls back to `"all"` if the stored account no longer exists. |
| `src/lib/AccountBar.svelte` | Scope switcher: "All accounts" plus one entry per account; "Add account"; per-account "Sign out"; `needs_login` badge with a "Sign in again" action. |
| `src/lib/MessageList.svelte` | Rows (account label shown in unified), "Load more", empty state ("Not synced yet. Press Sync."). |
| `src/lib/SyncBar.svelte` | Folder dropdown, Sync button (label depends on scope), per-account progress and results. |
| `src/lib/OfflineBanner.svelte` | Shown when the last network action returned `kind: "offline"` or `navigator.onLine` is false. Clears on the next success or `online` event. |
| `src/routes/+page.svelte` | Composes the above; startup: `accounts_list` → render → `messages_list` → background `gmail_refresh` per account. |

Behaviour details:
- `run(task, action)` keeps its role but stores the whole `AppError`. `kind: "offline"` shows the banner with the friendly text; other errors show as today.
- Progress: a map `account_id → stored` from `gmail-sync-progress`, shown per account while syncing.
- After a sync, re-run `messages_list` from the top (keep the current folder and scope).
- Startup never blocks on the network. Failures of `gmail_refresh` are silent except the offline banner.
- Buttons are disabled per account while that account is busy; a `busy` error from Rust is shown as text.

## 5. Phases (each ends with a working app)

Estimates are agent working time for the implementation plus tests, not including your review.

| Phase | Work | Done when | About |
|---|---|---|---|
| A | Error kinds + offline detection; `Fetched.error` (KI-08); invalid page token recovery (KI-07) | `cargo test` green; offline error reproducible with a closed port | 3 h |
| B | `Sessions` + `AccountLocks` + `LoginLock`; `open_session` uses the registry (KI-01, KI-03) | Two parallel calls to one account: second gets `busy`; pacing persists across calls (test) | 2 h |
| C | DB: `list_accounts`, `get_account`, remove `first_account`, `Membership` scope refactor, `list_messages`, migration V2, new `sync_state` keys, email lowercase | DB tests green incl. unified queries | 3 h |
| D | Commands: `accounts_list`, `gmail_refresh`, `gmail_login`, `gmail_sync(accountIds, folder)`, `gmail_logout(accountId)`, `messages_list`; new event payload; handler table | Commands callable from devtools `invoke`; `gmail_status` removed | 3 h |
| E | Frontend split, scope persistence, unified list, sync bar, offline banner | Manual checklist in section 7 passes | 5 h |
| F | Docs, changelog, ADRs, `PLAN.md` update | Section 8 list done | 2 h |

Total about 18 hours, roughly 2 working days. Phases A and B are independent of multi-account and can ship first (they fix KI-01, 03, 07, 08).

## 6. Tests

Rust (extend existing patterns, no network):

| Area | Tests |
|---|---|
| Errors | closed local port → `Error::Offline`; 401 twice → `NeedsLogin`; `Serialize` gives `{kind, message}` |
| KI-08 | one id returns 500: others stored, error returned; bad `internalDate` skipped |
| KI-07 | `pageToken` 400 → token cleared, restart from page one, success; second failure returned |
| KI-01 | same `Api` used for two calls keeps a slowed interval (pacing test via cached session) |
| KI-03 | second `try_lock_owned` on one account fails with `Busy`; different accounts do not block each other |
| DB | `list_accounts`; `list_messages` unified vs single; ordering by `(date, id)`; keyset cursor paging with equal dates; Archive in unified; membership numbering with `None` scope; migration V2 applies and `migrations_are_valid` passes |
| Sync | two accounts sync in parallel into one DB with the fake server; each ends `done`; progress events carry the right `account_id` |
| Accounts | login with an existing email reuses the row and clears `needs_login`; lowercase normalization; `delete_account` for one leaves the other (exists) |
| Offline status | `accounts_list` returns folders and last-known totals with the network unreachable |

Frontend: only `npm run check` exists. Add the manual checklist below; add component tests later if wanted.

## 7. Manual verification checklist (after Phase E)

1. Start online with one account: unified view shows its Inbox.
2. Add a second account. Both appear in the switcher. Unified shows both, newest first, with account labels.
3. Reload the app: unified is still selected (`localStorage`).
4. Switch to account 2, reload: account 2 is still selected. Switch back to "All accounts".
5. In unified, press Sync Inbox: both accounts show progress at once. Press it again while running: busy message, no duplicate work.
6. In single view, Sync touches only that account.
7. Disconnect the network, restart: accounts, counts, and messages appear. Press Sync: friendly no-internet banner. Reconnect: banner clears on next success.
8. Sign out account 2 while in its view: falls back to unified; account 1 data intact.
9. Revoke account 1 in Google security settings, press Sync: account shows "Sign in again"; unified sync skips it and still shows its stored mail.

## 8. Documentation updates (part of Phase F)

| Doc | Change |
|---|---|
| `decisions.md` | New ADR-028 multi-account with unified scope (supersedes ADR-022). ADR-029 structured errors (supersedes ADR-020). ADR-030 session registry and per-account locks. ADR-031 local-first account list, last-known totals in `sync_state`. ADR-032 minimal message list pulled forward from Phase 3. Update ADR-012 (pacing now persists). |
| `ipc-contract.md` | Rewrite commands, types, events, error shape, UI state machine. |
| `database.md` | Migration V2 index; new `sync_state` keys; `list_messages`, `list_accounts`, `get_account`; remove `first_account`; `Membership` scope. |
| `sync-design.md` | Parallel multi-account sync; partial results (KI-08); page token recovery (KI-07); per-account lock. |
| `data-flow.md` | New start-up flow (local-first), unified sync, offline path. |
| `architecture.md` | New state (`Sessions`, `AccountLocks`), `mail.rs`, frontend structure, threading notes. |
| `low-level-design.md`, `codebase-walkthrough.md` | New modules and functions. |
| `security.md` | `needs_login` flag, one login at a time. |
| `testing.md` | New tests and the manual checklist. |
| `known-issues.md` | Remove KI-01, 02, 03, 05, 07, 08, 09. Add any new findings. |
| `how-to.md` | Update "add a command" (state injection). |
| `CHANGELOG.md`, `../PLAN.md`, `../AGENTS.md` | Dated entry; plan phases (list pulled forward); mention scope rules. |

## 9. Risks and mitigations

| Risk | Mitigation |
|---|---|
| `navigator.onLine` is wrong in the Linux WebView | Use only as a hint; Rust errors decide |
| `is_connect`/`is_timeout` misclassify a slow network as offline | Message says "not connected"; refine later if it annoys |
| Unified query slow with 50k+ messages | V2 index `(date DESC, id DESC)`; keyset paging; revisit with an `EXPLAIN` check |
| A sync holds the single DB mutex per batch while the list queries wait | Batches are short; if the UI stutters, add a read-only second connection (KI-11) |
| Parallel syncs double the request volume | Separate quota per account; pacing per account |
| Page token status code unknown | Treat any 400 on a request carrying a token as invalid; marked UNVERIFIED |
| Existing user data | No data migration. The existing account stays; V2 only adds an index |
| Big UI refactor at once | Phases A to D change no UI behaviour except removed `gmail_status`; the page is adapted in E |

## 10. Open questions (need your answer before Phase C/E)

1. **Minimal message list in this plan.** OK to pull a read-only list (no bodies, rows not clickable) forward from Phase 3? Without it, "unified inbox" and "see stored mail offline" have nothing to show. Default: yes.
2. **Unified applies to every folder.** The folder dropdown works in unified view too (Unified Sent, Unified Archive...), and Sync runs that folder for all accounts. Default: yes.
3. **Skipped accounts.** In unified sync, an account that needs sign-in is skipped and reported, not blocking the rest. Default: yes.

## 11. As built: deviations from this plan

| Plan said | As built |
|---|---|
| Frontend imports via `$lib/...` | Relative imports (`../lib/...`, `./...`): the `$lib` alias did not resolve with this SvelteKit tsconfig (`extends "$app/tsconfig"`). |
| Fixes in phases A and B independent of multi-account | Done in that order. Phase A also changed the frontend's error handling so the app stayed working between phases. |
| `Fetched` returns partial results | `fetch_metadata` now returns `Fetched` (no `Result`); `Fetched.error` carries the error. |
| Unified sync "skips" accounts needing sign-in | The UI leaves them out of the id list; Rust also refuses them without a network call (`needs_login` flag) if one is sent. |
| Open question 1 to 3 | Answered "defaults": minimal list pulled forward (ADR-032), unified applies to every folder, accounts needing sign-in are skipped and reported. |
| Manual checklist (section 7) | Run by the user; all passed as reported. Per-step notes were not recorded. |
| Test count | 81 Rust tests (was 58). New: errors, partial fetch, page-token recovery, offline, sessions and locks, `list_messages`, `mail`, `account_view`, parallel two-account sync. |
| New findings | KI-13 to KI-16 in known-issues.md. |
