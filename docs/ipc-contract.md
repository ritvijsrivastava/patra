# IPC contract (UI and Rust)

The complete surface between the Svelte UI and Rust. If you change a command, an event, or a payload, update this file, `src/lib/api.ts` (the TypeScript types and wrappers), and the Rust types together.

Mechanism: `invoke(name, args)` for requests, `emit` / `listen` for pushes. How a name is routed to a function: [codebase-walkthrough.md](codebase-walkthrough.md) section 3.

## 1. Commands

Registered in `lib.rs` (`generate_handler!`). All are `async` and return a Promise. JS sends camelCase keys; Rust receives snake_case parameters.

| Command | Defined in | JS args | Resolves with | Network? | Side effects |
|---|---|---|---|---|---|
| `accounts_list` | `gmail/mod.rs` | none | `Account[]` | **No** (SQLite + keystore) | none |
| `messages_list` | `mail.rs` | `{ accountId: number \| null, folder: string, cursor: Cursor \| null, limit?: number, excludeStarred?: boolean }` | `MessagePage` | **No** (SQLite) | none. `excludeStarred: true` leaves starred messages out (the list under the Starred section); the cursor is unchanged |
| `messages_starred` | `mail.rs` | `{ accountId: number \| null, folder: string }` | `StarredSection` | **No** (SQLite) | none. The newest 100 starred messages of the folder and scope, and the total. Empty for `TRASH` and `SPAM` |
| `messages_search` | `mail.rs` | `{ accountId: number \| null, query: string, order: "best" \| "newest" \| "oldest", next?: SearchNext, limit?: number }` | `SearchPage` | **No** (SQLite) | none. The query text is never logged |
| `message_get` | `mail.rs` | `{ messageId: number }` | `MessageView` | **Only the first time** a message is opened | Downloads the body (`format=full`), sanitizes it, fetches the `cid:` pictures it shows (up to 20, 1 MB each, through `messages.attachments.get`) and stores all of it in `message_bodies`/`attachments`. A stored message needs no network, with one exception: a body saved before schema V7 that lists a picture with a Content-ID is downloaded once more when the app has talked to Google since it started (any failure keeps the stored body). In the returned `body.html` each `data-patra-cid` marker is replaced by a `data:` image made from the stored bytes (a picture that is missing or not really an image keeps no `src`). May set the needs-login flag. Takes no account lock, so it works while that account syncs |
| `messages_act` | `mail.rs` | `{ messageIds: number[], action: Action }` | `ActResult` | **No** | One message or up to 500 (more: `other`). Changes the labels in SQLite at once, **in one transaction** (an unknown id: `other` "unknown message N", nothing changes), and records each real change in `pending_actions`; a send to Gmail is scheduled 5.25 s later, after the undo hold (ADR-042). Only what really changes is applied (a star on a starred message does nothing). `undo` is the token for `message_undo`, or `null` when no message changed. Works offline. Never `busy`. Replaces `message_act` (Phase 6) |
| `message_undo` | `mail.rs` | `{ id: number }` | `MessageRow[]` (the updated rows) | **No** | Reverses the action that returned token `id`: applies the opposite of what it really changed through the same path, so a change still waiting is cancelled and Gmail never hears of it. A token works once and for 5 seconds (memory only, `UndoStore`). Errors: `expired` ("Too late to undo.": unknown, used, or older than 5 s), `other` |
| `attachment_save` | `gmail/attachments.rs` | `{ attachmentId: number }` | `SavedFile` | **Yes** | Downloads one stored attachment and writes it to the Downloads folder, no dialog, never overwriting (`name (1).ext`). The file is not opened, run or made executable. Takes no account lock. Errors: `offline`, `needs_login`, `needs_scope`, `not_found` (Gmail no longer has the message or the part), `other` (over 50 MB, cannot write, or the attachment is not stored any more: open the message again) |
| `attachments_save_all` | `gmail/attachments.rs` | `{ messageId: number }` | `SavedAll` | **Yes** | Saves every attachment of the message except its inline images into a new folder in Downloads named after the subject (`Subject (1)` if it exists), two downloads at a time. A failure for one file does not stop the others. Errors: `offline`, `needs_login`, `needs_scope` when nothing was saved (no folder is made; once something was saved, the rest are listed as failed), `other` (nothing to save, or the announced sizes add up to more than 100 MB) |
| `show_folder` | `links.rs` | `{ path: string }` | `void` | No | Opens a folder in the file manager (`xdg-open`). Only a folder inside Downloads, or the folder of a file inside it; anything else is `other`. A file is never opened |
| `outbox_status` | `gmail/outbox.rs` | none | `OutboxStatus[]` (one per account) | **No** | none |
| `outbox_send_now` | `gmail/outbox.rs` | `{ accountIds: number[], skipHold: boolean }` | `OutboxStatus[]` | Yes | Sends the waiting changes of those accounts and waits. A failure is in the status (`error`), not a rejection. `skipHold: true` (the Send now button) also sends changes younger than the 5-second undo hold; `false` (the browser says the network is back) leaves them until they are older |
| `open_link` | `links.rs` | `{ url: string }` | `void` | No | Opens the link in the system browser (`xdg-open` on Linux). Accepts only `http`, `https` (with a host) and `mailto`; anything else is `other` (HTTP 400 style `BadRequest`). Not supported off Linux yet (returns an error; see KI-10) |
| `gmail_refresh` | `gmail/mod.rs` | `{ accountId }` | `Account` | Yes | Stores the latest Inbox size; sets or clears the needs-login flag |
| `gmail_login` | `gmail/mod.rs` | `{ accountId?: number }` | `Account` | Yes | Opens the browser, listens on `127.0.0.1:<port>`, writes account row + keystore entry, caches the session. Emits `gmail-auth-url`. One at a time (`Busy` otherwise). With `accountId` it renews that account: Google preselects it and a different account is rejected with `wrong_account` before anything is saved. |
| `gmail_sync` | `gmail/mod.rs` | `{ accountIds: number[], folder: string }` | `SyncReport[]` | Yes | Syncs labels and the folder for each account **in parallel**. Emits `gmail-sync-progress`. |
| `gmail_logout` | `gmail/mod.rs` | `{ accountId }` | `void` | Yes (revoke, best effort) | Revokes the token, clears the keystore entry, deletes the account and all its local data, drops the session. |

Injected parameters (never sent by JS): `app: AppHandle`, `db: State<Db>`, `sessions: State<Sessions>`, `locks: State<AccountLocks>`, `login: State<LoginLock>`, `outbox: State<Outbox>`, `undo: State<UndoStore>`.

Removed: `gmail_status` (replaced by `accounts_list` for local state and `gmail_refresh` for network state).

### Argument rules
- `folder` must be one of `INBOX`, `ARCHIVE`, `SENT`, `DRAFT`, `SPAM`, `TRASH`. Otherwise the command rejects with `unknown folder <id>`.
- `messages_list.accountId`: `null` = unified view (all accounts); a number = one account.
- `messages_list.limit`: default 50, clamped to 1..200.
- `messages_search`: searches all mail except Spam and Trash, for one account or all. Terms match anywhere inside words, ignoring case and accents. Results come in two tiers, in every order: messages with **all** the typed words first, then (when at least two plain words were typed) messages with **some** of them, flagged `partial`. `from:` `to:` `subject:` terms are always required. In `best` order a message with the words in a row ranks above one with them apart. The `after` cursor carries the tier. `best` returns at most 500 results in total (`next` becomes `null` there; the UI shows the cap note when it has 500 rows); `newest` and `oldest` have no limit. `limit` is clamped to 1..200 (default 50). A `next` that does not fit the order, or a negative offset, is `other`. A query with nothing searchable returns no rows, `coverage`, and `ignored`.
- `message_get` errors: `offline` (never opened, no connection), `needs_login` (never opened, sign-in rejected), `not_found` (Gmail no longer has it, or it was deleted meanwhile), `other` (unknown id, bad response).
- `gmail_sync.accountIds`: duplicates are removed. An unknown id yields a failed `SyncReport` for it (`unknown account <id>`).

## 2. Types

TypeScript (`src/lib/api.ts`), mirroring Rust:

```ts
type Action = "archive" | "move_to_inbox" | "trash" | "restore" | "spam" | "not_spam" | "star" | "unstar" | "mark_read" | "mark_unread";

type UndoToken = { id: number; expires_in_ms: number };   // valid for expires_in_ms (5000)
type ActResult = { rows: MessageRow[]; undo: UndoToken | null }; // rows in the order asked; undo null when nothing changed

type OutboxStatus = {
  account_id: number;
  pending: number;                 // changes waiting to be sent
  sending: boolean;                // a send is running
  error: { kind: string; message: string } | null; // why the last send stopped: offline, needs_login, needs_scope, ...
  dropped: string[];               // reasons of changes the last send gave up on ("N changes could not be saved")
};

type AppError = { kind: "offline" | "needs_login" | "needs_scope" | "busy" | "not_found" | "wrong_account" | "expired" | "other"; message: string };

type Folder = { id: string; name: string; synced: boolean; stored: number };
type AuthState = "ok" | "needs_login" | "keystore_unavailable";
type Account = {
  id: number; email: string; auth: AuthState;
  inbox_total: number | null;      // last known, from sync_state
  inbox_total_at: number | null;   // seconds since epoch
  folders: Folder[];
};
type SyncReport = { account_id: number; ok: boolean; error?: AppError; folders: Folder[] };

type Cursor = { date: number; id: number };
type MessageRow = {
  id: number; account_id: number; account_email: string;
  subject: string | null; from_name: string | null; from_addr: string | null;
  date: number;                    // ms since epoch
  snippet: string; is_read: boolean; is_starred: boolean;
  has_body: boolean; // the body is stored: readable offline
};
type MessagePage = { rows: MessageRow[]; next: Cursor | null };

type MessageHeader = {
  id: number; account_id: number; account_email: string;
  remote_id: string;               // the provider's id
  subject: string | null; from_name: string | null; from_addr: string | null;
  to_addrs: string | null; cc_addrs: string | null; bcc_addrs: string | null; // raw header values
  date: number;                    // ms since epoch
  snippet: string; is_read: boolean; is_starred: boolean;
};
type StoredAttachment = {
  id: number;                      // for attachment_save; may name another attachment after the body is saved again
  filename: string; mime_type: string; size: number;
  content_id: string | null; is_inline: boolean;
};
type StoredBody = {
  html: string | null;             // sanitized; remote images carry data-patra-src instead of src; cid: pictures are data: images
  text: string | null;
  had_remote_content: boolean;     // remote images were blocked: offer "Load images"
  truncated: boolean;              // part of the message was left out (size/depth caps)
  fetched_at: number;              // ms since epoch
  attachments: StoredAttachment[]; // names and sizes only; the bytes are downloaded when the user saves one
};
type MessageView = {
  header: MessageHeader; body: StoredBody;
  folders: string[];               // ids of the folders the message is in now; the UI offers the actions that fit them
};

type SavedFile = { path: string; name: string; size: number };   // name can differ from the attachment's
type SavedAll = {
  folder: string | null;           // null when nothing was saved (no folder is made)
  saved: SavedFile[];
  failed: { name: string; reason: string }[];   // reason in words: "Gmail no longer has it."
};

type StarredSection = { rows: MessageRow[]; total: number }; // total counts all, also past the 100 rows

type SearchOrder = "best" | "newest" | "oldest";
// Where the next page starts. Pass the previous page's `next` back unchanged, with the same
// query, order and scope. `after` for newest/oldest (keyset), `offset` for best.
type SearchNext = { after: Cursor & { tier: number } } | { offset: number };
// A list row plus the text to show under it. U+E000 marks the start of a match and U+E001 the
// end (split on them; never insert as HTML). The Gmail snippet, unmarked, when the matching text
// itself has no match. null when there is nothing to show.
type SearchRow = MessageRow & {
  excerpt: string | null;
  partial: boolean;                // only some of the typed words match; these come after every full match
};
type SearchPage = {
  rows: SearchRow[];
  next: SearchNext | null;         // null on the last page
  coverage: { messages: number; with_body: number }; // messages in scope; of those, with a stored body
  ignored: string[];               // typed terms left out: under 3 characters, or beyond the 12th
};
```

Rust (search): `SearchPage`, `SearchRow`, `Coverage` in `mail.rs`; `SearchOrder`, `SearchNext` in `db.rs`.

Rust: `AuthState`, `AccountView` (sent as `Account`), `FolderInfo`, `SyncReport`, `Progress` in `gmail/mod.rs`; `Cursor`, `MessageRow`, `MessageHeader`, `StoredBody`, `StoredAttachment` in `db.rs`; `MessagePage`, `MessageView` in `mail.rs`; `SavedFile`, `SavedAll` in `gmail/attachments.rs`.

### Field meanings

| Field | Meaning |
|---|---|
| `Account.auth` | Known without the network. `needs_login`: no keystore entry, or `sync_state.needs_login = 1` (Google rejected the sign-in). `keystore_unavailable`: the keystore could not be read. `ok` otherwise. It does **not** prove the token still works; only a network call does. |
| `Account.inbox_total` / `_at` | Gmail's Inbox count as of the last successful `gmail_refresh` or sign-in. `null` until read once. Shown with "as of" when offline. |
| `Folder.synced` | `folder:<id>:state == done` for that account. |
| `Folder.stored` | Messages of that folder stored locally for that account. |
| `SyncReport.ok` | That account's sync finished. When false, `error` explains. `folders` is current either way. |
| `MessagePage.next` | Pass back as `cursor` for the next page. `null` on the last page. |
| `Cursor` | The last row of the previous page. Lists are ordered `(date, id)` descending. |

## 3. Events (Rust to JS)

| Event | Payload | Emitted from | Meaning |
|---|---|---|---|
| `gmail-auth-url` | `string` (URL) | `gmail_login` | Sign-in link, shown as fallback if the browser did not open. |
| `gmail-outbox` | `OutboxStatus` | `gmail/outbox.rs` (`send_account`) | A send started or ended, or an error was cleared. The status of one account |
| `gmail-sync-progress` | `{ account_id: number, stored: number }` | closure in `sync_account`, called by `sync::store_batches` | Messages of that account stored on this device (all folders), after each batch. With parallel syncs, events of different accounts interleave. |

JS: `onAuthUrl`, `onSyncProgress` and (step 5 and 6) `onOutbox` in `src/lib/api.ts`. Events need no registration on the Rust side.

## 4. Errors

A rejection is an object `{ kind, message }` (supersedes plain strings, ADR-029). Build with `toAppError(e)` in `api.ts`.

| `kind` | Meaning | Typical UI reaction |
|---|---|---|
| `offline` | Google could not be reached (connect failure, DNS, timeout). Message: "You're not connected to the internet. Mail stored on this device is still available." | Show the offline banner; keep local data. |
| `needs_login` | Sign-in missing or rejected. | Show "Sign in again" for that account. |
| `needs_scope` | Gmail refused a change because the saved sign-in has only the read-only permission (granted before Phase 5). Message: "Patra needs permission to change mail. Sign in again." | Show "Sign in again" for that account. |
| `busy` | A sync or sign-out is already running for the account, or a sign-in is already open. | Show the message. |
| `not_found` | Gmail no longer has the item. Rarely reaches the UI. | Show the message. |
| `expired` | `message_undo` came too late: the token is unknown, was used, or is older than the 5-second undo hold. Message: "Too late to undo." | Show the message and reload the list. |
| `wrong_account` | "Sign in again" was completed with a different Google account than the one being renewed. Nothing was saved. | Show the message (it says which account to choose, or to use + Add account). |
| `other` | Everything else. | Show the message. |

Known messages:

| Text (starts with) | Source |
|---|---|
| `You're not connected to the internet...` | `Error::Offline` |
| `A sync or sign-out is already running for this account.` | `Error::Busy` |
| `Google rejected the saved sign-in. Sign in again.` | `Error::NeedsLogin` |
| `Gmail rejected the request (HTTP 400)` | `Error::BadRequest` (rare; page-token case is handled inside sync) |
| `Too late to undo.` | `Error::Expired` from `message_undo` |
| `You signed in as <got>, but this account is <expected>. Choose <expected> in the Google sign-in, or use + Add account to add <got>.` | `Error::WrongAccount` from `gmail_login` |
| `cannot read <path>: ...` / `google_client.json is not valid JSON` / `... has no "installed" section...` | `config.rs` |
| `Timed out waiting for sign-in in the browser` | `gmail_login`, 5 minutes |
| `Sign-in was not completed (<reason>)` / `state mismatch in OAuth redirect` | `oauth::wait_for_code` |
| `Google did not return a refresh token` | `gmail_login` |
| `Gmail API returned <status> for <path>. Is the Gmail API enabled...` | `Api::get` |
| `network error: ...`, `io error: ...`, `database error: ...`, `keystore: ...` | `From` impls, `secrets.rs` |
| `unknown folder <id>` / `unknown account <id>` | `Folder::parse`, `require_account` |

`gmail_sync` itself fails only for invalid arguments. Per-account failures are inside `SyncReport.error`.

## 4a. `sync_state` keys the UI depends on (written by Rust)

| Key | Effect in the UI |
|---|---|
| `needs_login` | `Account.auth = "needs_login"`; unified sync skips the account |
| `inbox_total`, `inbox_total_at` | `Account.inbox_total`, `inbox_total_at` |

See [database.md](database.md#sync_state).

## 5. UI structure and state (`src/lib/`)

| File | Role |
|---|---|
| `api.ts` | Types, `toAppError`, one typed wrapper per command and event. |
| `app.svelte.ts` | The shared state (`app`): `accounts`, `scope`, `folderId`, `rows`, `next`, `busy`, `error`, `offline`, `progress`, `reports`, plus actions (`start`, `sync`, `addAccount`, `signInAgain`, `removeAccount`, `refreshAll`, `setScope`, `setFolder`, `reloadList`, `loadMore`). |
| `AccountBar.svelte` | Scope tabs ("All accounts" + each account), "+ Add account", sign-in-needed notes with "Sign in again" (`app.signInAgain(account.id)`), two-step sign out. |
| `SyncBar.svelte` | Folder dropdown, Sync button (label depends on scope), counts, per-account progress, per-account failures. |
| `MessageList.svelte` | Read-only message rows, "Load more". Rows are not clickable yet. |
| `OfflineBanner.svelte` | Shown when `offline` (a Rust error said so) or `browserOffline` (the browser's hint). |
| `routes/+page.svelte` | Composes the above; starts the app in `onMount`. |

`scope` is `"all"` or an account id. It is saved in `localStorage` key `patra.scope`. Default is `"all"`. If the saved account no longer exists, it falls back to `"all"`.

Startup order (nothing waits for the network): `accounts_list` → `messages_list` → render → `gmail_refresh` for each account in the background.

```mermaid
stateDiagram-v2
    [*] --> Loading: onMount, app.start()
    Loading --> NoAccounts: accounts_list is empty
    Loading --> Ready: accounts present
    NoAccounts --> Ready: addAccount()
    Ready --> Ready: setScope / setFolder / sync / refreshAll
    Ready --> NoAccounts: last account signed out
```

`busy` is one of `""`, `"login"`, `"sync"`, `"logout"`. `reports` (the last sync's per-account results, shown as red lines) is cleared per account after that account signs in again or out (`#clearReport`), and entirely on the next sync, scope change, or folder change. `#run(task, action)` ignores a new action while busy, clears `error`, routes failures through `fail(e)` (an `offline` error sets the banner instead of the red error line), and clears `busy`, `authUrl`, `progress` in `finally`.

## 6. Capabilities

`src-tauri/capabilities/default.json` grants the `main` window `core:default`. App commands above are allowed by default (no per-command permission file). If an app manifest is added to `build.rs`, each command will need an explicit permission.

## 7. Checklist when changing the contract

1. Rust: command signature and types.
2. `lib.rs`: handler table (and `app.manage(...)` for new state).
3. `src/lib/api.ts`: types and wrapper; `src/lib/app.svelte.ts` and components that use them.
4. This file: tables and examples.
5. `data-flow.md` if the sequence changed.
6. `npm run check` and `cargo test`.
