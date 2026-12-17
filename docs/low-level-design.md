# Low-level design

Per module: what it owns, its public API, invariants, error handling, and concurrency. For snippets of the code itself see [codebase-walkthrough.md](codebase-walkthrough.md). For the big picture see [architecture.md](architecture.md).

Rust paths are under `src-tauri/src/`. Frontend paths are under `src/`.

## 1. Errors (`gmail/mod.rs`)

```rust
pub enum Error { NeedsLogin, NeedsScope, NotFound, Offline, Busy, BadRequest, InvalidPageToken, WrongAccount { expected, got }, Other(String) }
```

| Variant | `kind()` | Raised when | Handled by |
|---|---|---|---|
| `NeedsLogin` | `needs_login` | No keystore entry; Google `invalid_grant`; second 401 from Gmail | `mark_needs_login` (flag + drop session); UI shows "sign in needed" |
| `NeedsScope` | `needs_scope` | Gmail 403 whose body says the token lacks the scope (`is_insufficient_scope`); not retried | UI shows "Sign in again" (ADR-038) |
| `NotFound` | `not_found` | Gmail HTTP 404 | `fetch_metadata` (message gone), `sync_inbox` (history expired → repair) |
| `Offline` | `offline` | `reqwest` `is_connect()` or `is_timeout()` | UI offline banner; local data stays |
| `Busy` | `busy` | `AccountLocks::try_lock` / `LoginLock::try_lock` fail | Reported to the UI |
| `BadRequest` | `other` | Gmail HTTP 400 (internal) | `list_message_ids` turns it into `InvalidPageToken` when a token was sent |
| `InvalidPageToken` | `other` | 400 on a request carrying a page token (internal) | `sync_folder` restarts from page one |
| `WrongAccount { expected, got }` | `wrong_account` | `check_signed_in_as` when renewing an account | Shown as text; nothing was saved |
| `Other(String)` | `other` | Everything else | Shown as text |

Automatic conversions (`From`): `tauri::Error`, `reqwest::Error` (connect/timeout → `Offline`, else URL stripped), `std::io::Error`, `rusqlite::Error`. `Serialize` writes `{ kind, message }` (`message` = `Display`).

## 2. `lib.rs`

| Item | Detail |
|---|---|
| `run()` | Builds the Tauri app: log plugin (Info), `setup`, handler table, `generate_context!`. `#[cfg_attr(mobile, tauri::mobile_entry_point)]`. |
| `setup` | `secrets::init()` (warn on failure), create app data dir, `Db::open(patra.db)`, `manage(db)`, `manage(Sessions)`, `manage(AccountLocks)`, `manage(LoginLock)`. A failure of `create_dir_all` or `Db::open` aborts startup (`?`). |
| Handlers | `accounts_list`, `gmail_refresh`, `gmail_login`, `gmail_sync`, `gmail_logout` (in `gmail`), `messages_list` (in `mail`) |

## 3. `db.rs`

Public API and semantics: see [database.md](database.md) section 5. Extra notes:

| Item | Detail |
|---|---|
| `Db` | `Clone`, wraps `Arc<Mutex<Connection>>`. |
| `Db::run` | Generic over the closure's return type. Panics in the closure poison the mutex; poisoning is ignored on next lock (`PoisonError::into_inner`) since SQLite rolled back. `spawn_blocking` join failure panics (`expect`). |
| Closure type | `FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static`. Hence owned values (`move`) and cloned ids at call sites. |
| `Membership<'a>` | Borrowed label ids. `filter(Option<i64>)` builds numbered placeholders from `?1` (no account) or `?2` (account). |
| Search index helpers | `header_columns(&NewMessage)`, `join_trimmed`, `index_headers(tx, id, &HeaderColumns)` (insert, update, or nothing when unchanged), `index_body(tx, id, text, names)` (creates the row from `messages` when missing). The migration and `index_body` share one SQL text through the `index_headers_sql!` macro, so migrated rows and live rows are built the same way |
| `Cursor`, `MessageRow` | Serializable list types (`serde`). `Cursor {date, id}` is the last row of the previous page. `MessageRow.has_body` says the body is stored. |
| `MessageHeader`, `StoredBody`, `StoredAttachment` (with the row `id`; never the bytes) | Serializable reader types. `AttachmentRef`, `InlineImage`, `MessageChange`, `Applied` are internal. `NewAttachment` also has `part_id` and `data`. `NewBody`, `NewAttachment` are what the provider module hands over (`html` already sanitized). Marked `allow(dead_code)` until step 4 uses them |
| Key constants | `key::HISTORY_ID`, `key::INBOX_TOTAL`, `key::INBOX_TOTAL_AT`, `key::NEEDS_LOGIN`. Per-folder keys are built in `folder.rs`. |
| `upsert_account` | Lower-cases the email. |
| Test hook | `Db::open_in_memory` (`#[cfg(test)]`). |

## 4. `mail.rs`

| API | Behaviour |
|---|---|
| `list_page(db, account_id?, &Folder, cursor?, limit)` | Clamps `limit` to 1..200, asks `db::list_messages` for `limit + 1` rows, trims to `limit`, and returns `next` (the last kept row's `(date, id)`) only if the extra row existed. |
| `messages_list` (command) | `Folder::parse` then `list_page`. Default limit 50. `account_id: null` merges all accounts. |
| `open_message(db, id, can_refresh, download) -> MessageView` | Reads header, body and `db::needs_inline_refresh`. A stored body is returned and `download` is not called, except for a body saved before V7 that lists a picture with a Content-ID: when `can_refresh(&header)` is true (the app has a session for the account) it is downloaded once more, and any failure keeps the stored body. Otherwise `download(header)` runs, then the body is read back (`NotFound` if it is still missing). Then `with_inline_images` puts the stored pictures into the HTML (`db::inline_images`, `sanitize::image_data_uri`, `sanitize::fill_inline_images`; nothing is read when the HTML has no marker). Unknown id is `Other("unknown message N")`. Generic over `download` so tests need no Tauri |
| `message_get` (command) | `open_message` with `gmail::download_body`; `can_refresh` is `sessions.get(account).is_some()` |
| `search_page(db, account?, query, order, next?, limit) -> SearchPage` | Builds the plan (`build_plan`). Rows carry `partial`. For the date orders the next cursor is `After { tier, date, id }` of the last row. Refuses a `next` that does not fit the order (`Error::Other`). Clamps `limit` to 1..200. `parse_query`, `build_match`, then in one `db.run`: `db::search_messages` (only when there is a query) and `db::search_coverage`, always over "everything except Spam and Trash" (`Membership::HasNoneOf`). Reads one extra row to know whether there is a next page; the excerpt of each row comes from `excerpt::make`. `next` is `After(last date, id)` for the date orders and `Offset(offset + rows)` for best match, `None` at 500 |
| `messages_search` (command) | `search_page` with the default limit 50 |
| `SearchRow`, `Coverage`, `SearchPage` | Serializable. `SearchRow` flattens `MessageRow` next to `excerpt` |

Lists and stored messages are SQLite only and work offline. Only a never-opened message uses the network, through `download`.

## 4b. Actions (Phase 5) and undo (Phase 6 part A): `mail.rs`, `undo.rs`, `gmail/action.rs`, `gmail/outbox.rs`

| API | Behaviour |
|---|---|
| `Action` (`gmail/action.rs`) | Ten actions, `snake_case` on the wire. `Action::labels()` is the pure table: archive removes `INBOX`; trash adds `TRASH` and removes `INBOX`; spam adds `SPAM` and removes `INBOX`; not spam and move to Inbox add `INBOX`; star, unstar, read and unread touch `STARRED` and `UNREAD` |
| `act_on_messages(db, undo, ids, action) -> Acted` (`mail.rs`) | More than `MAX_ACT` (500) ids is `other`. `db::enqueue_actions` with the action's labels (one transaction; unknown id is `other` "unknown message N" and nothing changes). Keeps the reverse of each real change in the `UndoStore` and returns `Acted { rows, undo }`; `undo` is `None` when nothing changed. No network, no account lock. `act_on_message` is the single-message form for tests |
| `undo_action(db, undo, id) -> Vec<MessageRow>` (`mail.rs`) | `UndoStore::take` (once; `Error::Expired` when unknown, used or older than 5 s), then `db::enqueue_changes` with the reverse changes: the merge cancels a waiting row, or records the undo when a sender has picked it |
| `messages_act`, `message_undo` (commands) | `act_on_messages` / `undo_action`, then `outbox::send_after_hold` for each account touched. They replace `message_act` |
| `UndoStore`, `UndoToken { id, expires_in_ms }` (`undo.rs`) | In memory, `Mutex<HashMap>`: `insert(changes, now)` and `take(id, now)` with the clock passed in, life `UNDO_HOLD`, expired entries dropped on every call. Registered in `lib.rs` |
| `LabelChange::really_changing`, `reversed` (`db.rs`) | Pure. The part of an action that changes a message with these labels and flags (`STARRED` and `UNREAD` follow the flags); the change that undoes it |
| `plan_sends(rows) -> Vec<Dispatch>` | Pure. Groups rows by exact change; 10 or more go in `batchModify` chunks of 500 (a leftover chunk under 10 goes single); the rest are single; rows touching a label in `NOT_BATCHED` are never batched (the list is empty: real Gmail accepted `TRASH` and `SPAM` in batches, step A7) |
| `UNDO_HOLD`, `Hold { Respect, Skip }`, `ready_before_ms(now_ms, hold)`, `now_ms()` (`outbox.rs`) | The 5-second hold. `Respect`: only rows last changed at or before `now - 5 s`. `Skip`: `i64::MAX`, everything (Send now). Pure, so tests give the clock |
| `send_pending(db, api, account, ready_before_ms) -> SendReport` | Claims rows ready by that time, runs the plan, gives back what it did not finish, repeats while it makes progress. A row that failed is not tried again in the same call (unless its `seq` changed). Single send: `send_one` (trash or untrash call, then one `modify` for the rest). Failure rules in ADR-040 |
| `Outbox` (managed state) | One `AccountLocks` (two sends of an account never overlap) and the last run of each account (`sending`, `error`, `dropped`) |
| `send_account(app, db, sessions, outbox, account, hold)` | Skips when no row is ready (`db::count_pending_ready`) or a send is running. Opens the session (a needs-login flag short-circuits without network), runs `send_pending`, marks the account `needs_login` on `NeedsLogin` or `NeedsScope`, emits `gmail-outbox` when the status changed |
| `send_after_hold(app, account)`, `send_in_background(app, account)` | The first sleeps `UNDO_HOLD` plus 250 ms, then sends (`Respect`); several actions schedule several sends and one that finds nothing ready does nothing. The second sends at once (`Respect`): after a sync |
| `start(app)` | At app start: send for every account with ready changes, then a round every 60 s (300 s after 5 failed rounds in a row) |
| `outbox_status`, `outbox_send_now` (commands) | See `ipc-contract.md`. `outbox_send_now(accountIds, skipHold)` |

## 5. `gmail/session.rs`

| Type | API | Behaviour |
|---|---|---|
| `Sessions` | `get(id)`, `insert_if_absent(id, Arc<Api>)`, `replace(id, api)`, `remove(id)` | `Mutex<HashMap<i64, Arc<Api>>>`; never held across `.await`. `insert_if_absent` keeps the existing session when two callers connect at once. |
| `AccountLocks` | `try_lock(id) -> Result<OwnedMutexGuard<()>, Error>` | One `tokio::sync::Mutex<()>` per account (created on demand). Fails fast with `Error::Busy`. The guard is held for the whole sync or sign-out. |
| `LoginLock` | `try_lock() -> Result<MutexGuard<()>, Error>` | One browser sign-in at a time. |

## 6. `gmail/config.rs`

| API | Behaviour |
|---|---|
| `load(dir) -> ClientConfig` | Reads `dir/google_client.json`; error text names the path. |
| `parse(json)` | Requires an `installed` section (Desktop client); a `web` client is rejected with guidance. |

`ClientConfig` has no `Debug` on purpose (holds the secret).

## 7. `gmail/secrets.rs`

| API | Behaviour |
|---|---|
| `init()` | Linux: create Secret Service store, set as default store. Other OS: error. Called once at startup. |
| `load(id) -> Option<Stored>` | `None` when no entry (not an error). Corrupt JSON is an error. |
| `save(id, &Stored)` | Writes JSON `{email, refresh_token}`. |
| `clear(id)` | Deletes; missing entry is success. |

All calls block. Always invoke through `gmail::blocking`.

## 8. `gmail/oauth.rs`

| API | Behaviour |
|---|---|
| `new_state()` | 16 random bytes, base64url. |
| `Pkce::new()` | 32 random bytes verifier (43 chars); challenge = base64url(SHA-256). Verified with the RFC 7636 appendix B vector. |
| `auth_url(cfg, redirect, state, challenge, login_hint?)` | Builds the Google URL with S256, `access_type=offline`, `prompt=consent`, and `login_hint` when renewing an account (a hint only). |
| `wait_for_code(listener, state)` | Accept loop. Per connection: read the first request line (8 KB cap, 5 s timeout), parse, reply with a small HTML page. Returns the code on a matching state. Errors on state mismatch or `?error=`. Ignores other paths (404). |
| `exchange_code(...)` | POST `authorization_code` grant. |
| `refresh_access_token(...)` | POST `refresh_token` grant. Returns only the access token. |
| `revoke(http, refresh_token)` | Best effort; errors ignored. URL differs in tests. |

`post_token` maps Google's `invalid_grant` to `NeedsLogin`; other errors include Google's `error` and `error_description`. Security details: [security.md](security.md).

## 9. `gmail/folder.rs`

| API | Behaviour |
|---|---|
| `Folder::{Label(String), Archive}` | `Clone, Debug, PartialEq, Eq`. |
| `inbox()`, `defaults()`, `parse(id)` | `defaults` order is the UI order. `parse` accepts only defaults. |
| `id()`, `name()` | Stable id and display name. |
| `membership()`, `contains(labels)` | Local rule (ADR-009). Spam and Trash hold what carries their label; every other label folder leaves out messages that also carry `SPAM` or `TRASH` (`Membership::HasLabelButNone`), so a message trashed from Sent leaves the Sent list. Archive already excluded both |
| `state_key()`, `page_token_key()` | `sync_state` key builders. |
| Consts | `ARCHIVE_QUERY`, `NOT_ARCHIVED`. |

## 10. `gmail/rate_limit.rs`

Pure logic, no I/O. API and numbers: [sync-design.md](sync-design.md) section 5.

| Item | Detail |
|---|---|
| `Pacing` | Fields: `next_start`, `interval`, `last_slow_down`, `paused_until`. Methods `reserve`, `hold_off`, `slow_down`, `set_interval` (tests). Uses `tokio::time::Instant`. |
| `is_rate_limited(status, body)` | Substring check on the body for 403. |
| `backoff_delay(retry, retry_after, jitter)` | `Retry-After` wins. `4 << min(retry,4)` seconds capped at 60, times `0.5 + jitter/2`. |
| `jitter()` | Random in `[0,1)` from `getrandom`; zero bytes on failure (shortest wait). |

## 11. `gmail/api.rs`

| Item | Detail |
|---|---|
| `Api` | Holds `base`, `reqwest::Client`, `ClientConfig`, refresh token, `Mutex<String>` access token, `Mutex<Pacing>`, `concurrency`. One per account, shared as `Arc<Api>` through `Sessions`. |
| `Api::connect` | Exchanges the refresh token for an access token. `Api::new` takes both tokens (used by login). |
| `send(method, path, query, body)` | Central request loop (see sync-design 5.3), for GET and POST. Paces before every attempt. 401 refreshes once, 403 for a missing scope → `NeedsScope`, 400 → `BadRequest`, rate limits retried. `get<T>` and `post<T>` decode the JSON answer. |
| `modify_labels(id, add, remove) -> labels` | `POST messages/{id}/modify` (5 units) with `{addLabelIds, removeLabelIds}`; returns the labels the message has now (empty when Gmail leaves the field out). Not used yet: the outbox sender (step 4) calls it. |
| `batch_modify_labels(ids, add, remove)` | `POST messages/batchModify` (50 units), at most `BATCH_MODIFY_MAX_IDS` (1,000) ids, one change for all; empty body answer. An empty list sends nothing, an oversized one is refused. UNVERIFIED how one bad id fails. |
| `trash(id)`, `untrash(id)` | `POST messages/{id}/trash` and `/untrash` without a body, but with `Content-Length: 0` (reqwest leaves it out and Google answers 411; found in the first real run, KI-28); return the labels afterwards. UNVERIFIED where `untrash` leaves a message. |
| `profile`, `label_total`, `labels` | Small typed wrappers. |
| `list_message_ids(folder, token)` | Builds the query per `Folder`; page size 500. A 400 with a token → `InvalidPageToken`. |
| `history(start, token)` | Flattens `messagesAdded`, `labelsAdded`, `labelsRemoved` into `changed`; `messagesDeleted` into `deleted`. |
| `fetch_full(remote_id) -> ParsedBody` | One `GET messages/{id}?format=full&fields=id,payload`, then `mime::parse_body`. `NotFound` when Gmail no longer has it. No payload gives an empty body. Uses the same `get` loop (pacing, 401 refresh, retries). Built on the private `fetch_payload` (the raw part tree) |
| `attachment_bytes(message_remote_id, attachment_id) -> Vec<u8>` (Phase 6 B) | `GET messages/{id}/attachments/{attachmentId}?fields=size,data` (5 units). Refuses by the announced `size` before decoding, decodes base64url (padded or not) up to `MAX_ATTACHMENT_BYTES` (50 MB), `NotFound` on 404, `Other` for too large or unreadable data |
| `download_attachment(&AttachmentRef) -> Vec<u8>` (Phase 6 B) | Tries the stored `attachmentId` (only if it is made of letters, digits and `- _ . =`); on a 404, or when there is none, fetches the message again and finds the part by `part_id` (rows from before V7: by file name and size, `mime::find_part_by_id` and `find_part_by_name_and_size`), then takes its inline bytes or its fresh `attachmentId` (never the one just refused). `NotFound` when the message or part is gone. Other errors pass on without a second look |
| `fetch_metadata(ids) -> Fetched` | `buffer_unordered(concurrency)` over `fetch_one`. Never fails as a whole: stops at the first non-404 error and returns it in `Fetched.error` together with what was fetched. A message that cannot be converted is logged and skipped. Results are unordered. |
| Wire types | `WireMessage`, `Payload`, `Header` are private; only `NewMessage`/`NewLabel` leave the module. |
| Helpers | `parse_address`, `role_for`, `quota_limit_note`, `error_message`. |

Constraints worth knowing:
- `fetch_one` takes an owned `String` because borrowed items in the stream trip a compiler limitation with `Send` futures.
- `MESSAGE_FIELDS` trims the response to `id,threadId,labelIds,snippet,internalDate,payload/headers`.
- `date` comes from `internalDate`; the `Date` header is not requested.
- Test-only helpers: `for_test(base)`, `with_concurrency(n)`, `slow_down_for_test()`.

## 12. `gmail/sync.rs`

| Function | Role |
|---|---|
| `sync` | Labels, then Inbox or folder path. The only public item. One account. |
| `sync_inbox` | Orchestrates folder sync, incremental, repair. |
| `sync_folder` | Paged listing, resume, refresh, page-token recovery. |
| `incremental` | Apply `history.list` changes; all or nothing. |
| `repair` | Full refresh after lost history. |
| `store_batches` | Fetch + store in chunks of 100, store partial results before returning an error; emits progress. |
| `folder_state`, `folder_requested`, `sweep_orphans` | Small helpers. `folder_requested(db, account, label)` is true once a folder's sync was started (`in_progress` or `done`); used for the Spam/Trash rule (ADR-033). |

`on_progress: &impl Fn(i64)` keeps the module free of Tauri.

## 13. `gmail/mod.rs` (commands and helpers)

| Function | Role |
|---|---|
| `accounts_list` | Local only: `list_accounts` + `account_view` for each. |
| `gmail_refresh` | `open_session`, `record_inbox_total`, clear `needs_login`; a `NeedsLogin` becomes a flag, not an error. Returns the `AccountView`. |
| `gmail_login(account_id?)` | Takes `LoginLock`; with an id, looks up the expected email; browser flow (with `login_hint` when renewing); `check_signed_in_as` right after `profile()`; upserts the account (lower-case email); saves the token; replaces the session; clears `needs_login`; best-effort Inbox total. |
| `check_signed_in_as(expected?, got)` | Pure. `Ok` if no account is expected or the emails match ignoring case; else `WrongAccount`. |
| `gmail_sync` | Sorts and dedups ids, runs `sync_one` for each with `join_all`, returns `SyncReport[]`. |
| `sync_one` / `sync_account` | `try_lock` the account, skip if `needs_login`, `open_session`, `sync::sync` with a progress closure; flags the account on `NeedsLogin`. `sync_one` always yields a report (also on failure). |
| `gmail_logout` | Takes the account lock; revoke, clear keystore, `delete_account`, drop session. |
| `open_session(app, sessions, account)` | Cached `Arc<Api>`, else keystore → `Api::connect` → `insert_if_absent`. |
| `account_view(db, account)` | Local view: `needs_login` flag, last-known totals, keystore check, folder infos. |
| `folder_infos(db, id)` | Per default folder: state and stored count, in one `db.run`. |
| `mark_needs_login`, `record_inbox_total`, `require_account` | Small helpers. |
| `http()`, `client(connect_timeout)` | `reqwest::Client` with a 10 s connect timeout and a 30 s request timeout (`CONNECT_TIMEOUT`, `REQUEST_TIMEOUT`). `client` takes the connect timeout so a test can use a short one. |
| `blocking(f)`, `open_browser(url)`, `config_dir(app)` | As before. |

## 13b. `sanitize.rs` and `sanitize_css.rs` (used by `fetch_and_store_body`)

| Item | Detail |
|---|---|
| `sanitize_html(untrusted) -> Sanitized { html, had_remote_content }` | Stage 1: `ammonia` allow-list. Removed with content: `script style iframe object embed form noscript template title`. Schemes: `http https mailto data cid` (`cid` only gets through for `img src`; `cite` with `cid:` is dropped); relative URLs denied; `rel="noopener noreferrer"` on links; comments stripped. Stage 2: `mark_images` |
| Attribute filter | `a href` only `http://`, `https://`, `mailto:`. `img src` only `http(s)` (blocked in stage 2), `data:image/{png,jpeg,gif,webp}` or `cid:` (turned into a marker in stage 2); SVG, relative and everything else removed |
| `mark_images(clean)` | Scans ammonia's output. Safe because ammonia always writes `name="value"` and escapes `<` in text. Renames `src` to `data-patra-src` on `<img>` with an `http(s)` source and reports it; renames `src="cid:<id>"` to `data-patra-cid="<id>"`, or removes it when the id is not kept (`cid_marker_value`: at most 256 bytes of letters, digits and `@ . _ - + = ~ %`, valid percent-encoding). `srcset` and `data-*` input attributes never survive ammonia, so only the sanitizer writes the marker. All of it goes through one attribute walker, `rewrite_images(html, edit)` with `Edit::{Keep, Rename, Set, Remove}` |
| `cid_references(html) -> Vec<String>` (Phase 6 B) | The Content-IDs the markers name, decoded (`decode_content_id`: `%40` becomes `@`), in order, each once. Decides which picture bytes are fetched and stored |
| `fill_inline_images(html, find) -> String` (Phase 6 B) | Run when a message is opened: each marker becomes `src=<find(id)>`; an id `find` does not know keeps no source; the marker is always removed |
| `image_data_uri(bytes) -> Option<String>` (Phase 6 B) | `data:image/<type>;base64,...` for bytes that start like a PNG, JPEG, GIF or WebP, whatever the mail called them; `None` for anything else (SVG, HTML, truncated headers) |
| Why a scan and not a DOM walk | ammonia's DOM type is private (`ammonia_unstable` cfg only). Adding a second HTML parser only for one rename was worse |
| `style` attributes | Allowed on every element and passed through `sanitize_css::filter_style`; removed when nothing safe is left |
| `class`, `id` attributes | Kept (generic attributes), so the selectors of `<style>` blocks match. They only affect styling inside the iframe |
| `<style>` blocks (KI-18) | Allowed through ammonia, then `filter_style_blocks` replaces each block's content with `sanitize_css::filter_stylesheet` (the element is removed when nothing safe is left; attributes such as `media` are dropped). `sanitize_stable` repeats ammonia plus the filter until the output stops changing, else falls back to a build that drops every `<style>` with its content (precaution against mutation XSS; no tested payload needed it). The filter runs before `mark_remote_images`, so text inside a block is never mistaken for an `<img>` |
| `sanitize_css::filter_stylesheet(css) -> Option<String>` | Reads rules with `cssparser`. Kept: qualified rules whose selector uses only identifiers, `#id`, `.class`, `*`, the combinators space, `>`, `+`, `~`, commas, attribute tests (`[a]`, `[a=b]`, `^= $= *= ~= |=`), and the pseudo-classes `hover active focus link first-child last-child only-child first-of-type last-of-type empty root`, `:not(...)` (nesting up to 3) and `:nth-*(...)`; declarations through the same allow-list as `filter_style`; `@media` with simple feature tests (not nested). Dropped: all other at-rules with their blocks (`@import @font-face @keyframes @charset @supports @page`...), pseudo-elements, `:visited`, `:has`, any rule that would put a `<` in the output. Limits: 64 KB per block, 500 rules, 500 characters of selector. Output has no `<`, so it cannot end the `<style>` element |
| `sanitize_css::filter_style(value) -> Option<String>` | Tokenizes with `cssparser` and checks every token against a per-property rule (`Rule`: color, lengths, border, font family, keyword list, keywords or numbers). Output is re-serialized from tokens, never copied. Allowed: `color background-color font-size font-weight font-style font-family text-align text-decoration line-height letter-spacing margin* padding* border* width max-width height min-height vertical-align white-space display(block, inline, inline-block, table*, none)`. Rejected tokens: any `url()`, `image-set()`, other functions (`calc var attr expression`), at-keywords, braces, bad strings. Limits: attribute 8 KB, 32 tokens per value, words 100 chars, numbers at most 2000 in any unit, units `px em rem pt pc cm mm in ex ch %`. `!important` accepted and dropped |
| Plan deviation | The plan allowed "calc limited or dropped": dropped. `cssparser` 0.38 has no `new_custom_error`, so rejections use `ParseErrorKind::Custom(())` |
| Deviation from the plan | Also drops `noscript`, `template`, `title` with content (same policy, text would otherwise show in the page) |

## 13c. `gmail/mime.rs` (used by `Api::fetch_full`)

Pure: no network, no database. Input is Gmail's `payload` as `Part` (`mimeType`, `filename`, `headers`, `body{attachmentId,size,data}`, `parts`). Output is `ParsedBody { html, text, attachments, truncated }` from `parse_body`. HTML is not sanitized here. `find_part_by_id` and `find_part_by_name_and_size` find one part again in a fresh tree (Phase 6 B).

| Rule | Detail |
|---|---|
| Body parts | Leaf `text/html` or `text/plain` with no filename and inline `data`. All of each kind are joined in order (HTML by `\n`, text by a blank line). `multipart/alternative` therefore keeps both |
| Attachments | Any other leaf, or any leaf with a filename. `message/rfc822` is one attachment and is not entered. Empty leaf with no name, data or id is ignored. Name falls back to `attachment` |
| Inline | `Content-Disposition: inline` and a `Content-ID` (angle brackets removed) |
| Part id (Phase 6 B) | `Attachment.part_id` is Gmail's `partId` (`None` when empty). `Attachment.data` holds the decoded bytes of a part Gmail sent inline when it is a raster image (`is_raster_image`: png, jpeg, gif, webp; never SVG) with a `Content-ID`, at most `MAX_INLINE_IMAGE_BYTES` (1 MB, a cut image is not kept) and `MAX_INLINE_IMAGES` (20) per message. Other inline data is dropped |
| Body without inline data | A text part with an `attachmentId` and no filename (too large for Gmail to inline) sets `truncated`; nothing is fetched for it |
| Charset | `charset` from the part's `Content-Type`, via `encoding_rs`; unknown or missing means UTF-8; invalid bytes become U+FFFD; BOM removed. Gmail already removed the transfer encoding |
| Caps | Depth 20, body 5 MB decoded (shared by all body parts, only what fits is decoded), 500 attachments. Hitting any, or invalid base64, sets `truncated` |
| Decoding | base64url, padded or not (`URL_SAFE_NO_PAD_INDIFFERENT`) |
| Plan deviation | None in behaviour. Added: the `truncated` handling of un-inlined text parts (the plan listed such parts as attachments) |

## 13f. `text.rs` (used by `save_body` and the V4 migration)

| Item | Detail |
|---|---|
| `plain_text(html) -> String` | Text of stored (sanitized) HTML for the search index. Scans with `sanitize::tag_end`. Block tags (`p div br li tr td th h1`-`h6 blockquote pre hr table`) become a space, other tags vanish (so `he<b>llo</b>` stays one word), `<style>` content is skipped, a `<` not followed by a letter or `/` is text, entities decoded in one pass (`&amp; &lt; &gt; &quot; &#39; &#x27; &nbsp;`), whitespace collapsed to single spaces, at most 200,000 characters |
| `indexable_body(html, text)` | The plain-text part when it has content, else `plain_text(html)`, else empty. Both collapsed and limited |
| `collapse_whitespace` | Public: reused by the index for header columns if needed |
| Dependency | `unicode-normalization` added in step 1 for `excerpt.rs` (step 4). The offline build works with it |

## 13g. `search_query.rs` (used by `search_page`)

Pure. `parse_query(typed) -> ParsedQuery { terms, ignored }`, `build_match(&[Term]) -> Option<String>` (every term required) and `build_plan(&[Term]) -> Option<MatchPlan>`.

| Rule | Detail |
|---|---|
| Terms | Whitespace separates terms. `"quoted words"` is one term with single spaces (runs of whitespace collapsed, so it matches the index text). An unclosed quote runs to the end of the input |
| Filters | `from:` (sender), `to:` (recipients), `subject:`, in any letter case, also with a quoted value (`from:"two words"`). Any other `word:x` is plain text. A filter with no value is left out and reported |
| Left out and reported (`ignored`, as typed, in order, at most 20) | Terms under 3 characters (counted in characters after dropping control characters; a phrase counts its inner spaces); every term after the 12th |
| Cut, not reported | A term over 64 characters is cut to 64 (a piece of a long word still finds it). Interpretation of the plan's "each at most 64 characters" |
| Control characters | Dropped before counting and before building (a NUL cannot reach the query) |
| Build | Each term becomes `"term"` with `"` doubled, a filtered one `column : "term"`, all joined by ` AND `. FTS5 operators typed by the user are plain text. No terms gives `None` (no search, no error). Checked against SQLite: a column filter applies to its own term only |
| Not here | Folding case and accents: the trigram index does that on both sides |

### The match plan (revision: whole text first, then some of the words)

`MatchPlan { all, any }`. `all` is `build_match`: every term required. `any` is present when at least two plain (unfiltered) words were typed; it is what finds the messages: every filtered term required, `AND` (any plain word `OR` the whole plain text as a phrase `OR` every run of neighbouring plain words as a phrase). The phrases do not widen the set (a phrase is inside a message that has its words); they make `bm25` score a message with the words in a row above one with them apart. A message that also matches `all` is a **full match** (tier 0), the others **partial** (tier 1). Filtered terms are never relaxed. One plain word, or only filters: no partial tier. A quoted phrase is one word. Adjacent means adjacent in the list of plain words (a filter typed between two words is not noticed).

## 13h. `excerpt.rs` (used by `search_page`)

Pure. `make(&RowText, &[Term]) -> Option<String>` builds the text shown under a result, with matches wrapped in `MARK_START` (U+E000) and `MARK_END` (U+E001). The page splits at the two characters and shows `<mark>` pieces, so no HTML comes from the database.

| Rule | Detail |
|---|---|
| Columns | Every column is scored; the best window wins, the order subject, sender, recipients, attachments, snippet, body breaks ties. A filtered term (`from:`) is only looked for in its own column; plain terms in every column |
| Folding | Case and accents ignored, character by character (`to_lowercase`, then NFD with combining marks removed), keeping where each folded character came from, so a match maps back to the **original** text (`Résumé` is marked as written). Accents after the last matched letter are included in the mark |
| Window (revised) | About 120 characters, starting 30 characters before an anchor (the start of a match or of a phrase). The best window is the one with the longest run of neighbouring typed words in a row inside it (the whole text, then pairs...), then the most different words, then the earliest. When the words stand too far apart for one window, two windows of about 60 characters are joined with ` … ` (used only when together they show more different words). `…` at a cut end. Whitespace collapsed. At most 400 match starts and 400 phrase starts are tried |
| Marks | Every occurrence of every term inside the window, overlapping or touching ones merged, a match cut by the window edge is marked up to the edge (marks are always balanced) |
| Nothing found in the text | The Gmail snippet, unmarked (the row can be found through a difference between SQLite's accent folding and the Rust one). Empty snippet: `None` |
| Safety | Mark characters in the data are removed first, so they can only come from here |
| Cost | A naive scan with a first-character test; a 190,000-character body with three terms takes milliseconds (test bound 2 s) |

## 13e. `links.rs`

| Item | Detail |
|---|---|
| `validate(link) -> Url` | Trims, parses with `url`, accepts `http`/`https` with a host and `mailto`; refuses everything else and links over 4096 bytes (`Error::BadRequest`) |
| `open_external(url)` | `xdg-open` on Linux, spawned and not awaited; elsewhere an error. `gmail::open_browser` (sign-in page) calls it and ignores the result |
| `open_link` (command) | `validate` then `open_external` with the normalized URL (never starts with `-`) |
| `show_folder(path)` (command, Phase 6 B) | `downloads::downloads_dir`, `downloads::folder_to_show` (absolute, resolved, inside Downloads), then `open_external` with the folder. Never opens a file |

## 13d. `gmail/mod.rs`: reading a message

| Item | Detail |
|---|---|
| `download_body(app, db, sessions, &header)` | `open_session`, then `fetch_and_store_body`. Takes no account lock. `NeedsLogin` also calls `mark_needs_login` |
| `fetch_and_store_body(db, api, header)` | `api.fetch_full`; sanitizes the HTML on a blocking thread; HTML that sanitizes to nothing counts as no HTML (the text is shown); `sanitize::cid_references`, then `inline::collect` (below) fills `NewAttachment.data`; `save_body`. Logs `N inline images stored` when there are any. A message gone from SQLite meanwhile is `NotFound` |
| `inline::collect(api, message_remote_id, &mut [NewAttachment], referenced) -> kept` (`gmail/inline.rs`, Phase 6 B) | Clears `data` of attachments the HTML does not show; fetches the shown raster images that have an `attachmentId` and no bytes (declared size 1 byte to 1 MB, 4 at a time, only up to the 20 minus those already kept); keeps fetched bytes only if non-empty and at most 1 MB. `Error::stops_a_run` errors (`offline`, `needs_login`, `needs_scope`) are returned so the body is not stored half done; other failures lose that one picture |
| `Error::stops_a_run()` | True for `Offline`, `NeedsLogin`, `NeedsScope`: errors that would repeat for every call that follows. Used by Save all and `inline::collect` |
| `now_ms()` | Milliseconds since the epoch, for `fetched_at` (`now()` is seconds) |

## 13i. Saving attachments (Phase 6 part B): `downloads.rs`, `gmail/attachments.rs`

| Item | Detail |
|---|---|
| `downloads::downloads_dir(app)` | The Downloads folder from Tauri's path API, created if missing. The only function here that needs Tauri |
| `clean_file_name(name) -> String` | A base name only; no control, direction or `: * ? " < > \| ` characters; no leading dot; at most 200 bytes cut at a character boundary with an extension of up to 20 bytes kept (a longer "extension" is cut with the name); `attachment` when nothing is left. Idempotent |
| `save_new_file(dir, name, bytes) -> PathBuf` | Cleans the name, claims the first free name (`name`, `name (1).ext`, ... up to 1000) with `create_new`, writes `.patra-<pid>-<n>.part`, `sync_all`, renames it over the claimed file; on any failure removes both. Mode `0o644` on Unix |
| `create_unique_dir(parent, name, fallback)` | `fs::create_dir` under the cleaned name or `name (1)`, ... (a dot in a folder name is not an extension) |
| `folder_to_show(downloads, path) -> PathBuf` | Absolute paths only; both are resolved with `canonicalize`; a file gives its folder; accepted when the folder is `downloads` or under it (component-wise). Anything else is `other` |
| `gmail::attachments::attachment_save(attachmentId)` (command) | `get_attachment`, `require_account`, `open_session`, `save_from_gmail(api, attachment, dir)` (download, then `save_new_file` on a blocking thread), `note_rejected_sign_in` (a rejected sign-in marks the account like `download_body` does). Returns `SavedFile` |
| `attachments_save_all(messageId)` (command) | `get_message_header`, `list_attachments`, `saveable` (drops `is_inline`), then `save_all_from_gmail(api, list, parent, subject, max_bytes)`: refuses an empty list and announced sizes over the cap before any call; `stream::iter(...).map(download).buffered(2)` keeps the order; the folder is made when the first file arrives; a file that would push the written total over the cap is a failure; `Error::stops_a_run` ends the run (nothing saved: that error and no folder; else the untried files are failed); a folder left empty is removed. Returns `SavedAll` |
| `reason(error)` | The words the UI shows for a failed file: `NotFound` is "Gmail no longer has it.", `Offline` is "There is no connection.", others their message |

## 14. Concurrency map

| Resource | Protection | Held across `.await`? |
|---|---|---|
| SQLite connection | `Mutex<Connection>`, via `Db::run` on a blocking thread | No (lock taken inside `spawn_blocking`) |
| `Sessions` map | `std::sync::Mutex` | No |
| `AccountLocks` map | `std::sync::Mutex` (guards the map only) | No |
| Account lock | `tokio::sync::Mutex<()>` per account, `try_lock_owned` | Yes, on purpose: it spans the operation |
| `LoginLock` | `tokio::sync::Mutex<()>`, `try_lock` | Yes, on purpose |
| `Api.access_token` | `std::sync::Mutex<String>`, cloned on read | No |
| `Api.pacing` | `std::sync::Mutex<Pacing>`, `reserve()` returns an `Instant`, guard dropped, then sleep | No |
| Outbox send lock | `AccountLocks` inside `Outbox`, `try_lock` (a second send of the account is skipped) | Yes, on purpose: it spans the send |
| `Outbox.runs` | `std::sync::Mutex<HashMap>` | No |
| `pending_actions.sending` | Set by `claim_pending`, so two senders never pick one row | n/a |
| `UndoStore.inner` | `std::sync::Mutex`, held only to read or change the map | No |
| Keystore | Blocking thread (`gmail::blocking`) | n/a |
| Loopback listener | Single task in `gmail_login` | n/a |

## 15. Logging

`log` macros, `tauri-plugin-log` at Info. Notable lines: sync start/resume/refresh, "N messages stored", incremental summary, rate-limit pause (warn, once per pause), pace change (warn), orphan sweep (warn), unknown label (warn), rejected page token (warn), skipped message (warn), needs-login flag write failure (warn), sign-in rejected and flagged (warn), Google's `invalid_grant` reason text (warn, from `oauth::post_token`), sign-in failure with its error kind (warn), new sign-in saved to the keystore (info), refresh failure (info), sync failure per account (warn), `N inline images stored` (info), a skipped inline image (warn, kind only), a stored picture that is not an image (warn), an old body downloaded again for its pictures and why it was not (info), `saved an attachment, N bytes` and `Save all saved N of M, N bytes, N failed` (info, counts and sizes only), a refused attachment id (warn). Never logged: file names, attachment ids, tokens, client secret, full URLs from reqwest errors. Gmail error bodies are logged (they may name the cause) but not returned to the UI.

## 16. Frontend

| File | Detail |
|---|---|
| `lib/api.ts` | Types (`AppError`, `Account`, `Folder`, `SyncReport`, `Cursor`, `MessageRow`, `MessagePage`, `MessageHeader`, `StoredBody`, `StoredAttachment`, `MessageView`), `getMessage`, `openLink`, `toAppError`, one wrapper per command, `onAuthUrl`, `onSyncProgress`. |
| `lib/app.svelte.ts` | `class App` with `$state` fields and `$derived` values (`inScope`, `folders`, `folderName`, `summary`, `showOffline`). Singleton `app`. Actions: `start`, `sync`, `addAccount`, `signInAgain`, `removeAccount`, `refreshAll`, `setScope`, `setFolder`, `reloadList`, `loadMore`, `fail`. `#listSeq` drops stale list responses. |
| `lib/AccountBar.svelte` | Scope tabs, add account, sign-in-needed notes, two-step sign out (local `confirming` state). |
| `lib/outbox.ts` (Phase 5) | Pure. `summarizeOutbox(statuses)`: changes waiting (offline accounts count as waiting), a running send, accounts that need a new sign-in with their waiting changes (`needs_login`, `needs_scope`), the dropped reasons. `waitingText`, `signInText`, `droppedText` |
| `lib/app.svelte.ts` (outbox) | `outbox` per account, derived `outboxSummary` for the accounts in scope. `loadOutbox` at start, `gmail-outbox` events update it (`#outboxChanged`: an offline error sets the offline banner, a sign-in error reloads the accounts, the end of a send reloads the stored counts and, after a drop, the list). `sendNow(all?, skipHold = true)` calls `outbox_send_now` and hides the undo toast when it skips the hold; the browser `online` event calls `sendNow(true, false)` for every account with waiting changes. Opening an unread message marks it read (`marksReadOnOpen`: not in Trash or Spam), without an undo toast |
| `lib/SyncBar.svelte` (outbox) | A `role="status"` line: "Sending…", or "N changes waiting to send." with **Send now**; "Sign in again to send N changes." with a button for each account that needs it; a red "N changes could not be saved." with the reason |
| `lib/SyncBar.svelte` | Folder select (disabled while a search is shown, with the text "Searching all mail except Spam and Trash"), Sync button, summary line, per-account progress and failures. |
| `lib/app.svelte.ts` (search) | `query` (the applied text; empty means the folder list), `searchOrder` (remembered in `localStorage` key `patra.searchOrder`), `searchNext`, `searchInfo` (coverage and ignored terms), derived `searchActive` and `hasMore`. `setQuery(text)` trims, skips when unchanged, reloads. `setSearchOrder(order)` saves and reloads when searching. `reloadList` and `loadMore` use `messages_search` when `query` is set (same stale-answer guard; best-match pages skip rows already shown), else `messages_list`. Scope changes re-run the search because they reload the list |
| `lib/MessageList.svelte` | Rows are `<button>`s (open on click or Enter; unread bold, star, account label in unified view, selected row has `aria-current`). Roving tab stop: Tab reaches one row, arrow keys, Home and End move between rows. "Load more" (`app.hasMore`), empty states ("No matches.", "Type at least 3 characters to search." in search mode). In search mode the line under the subject is the excerpt with matches in `<mark>` (up to two lines), and a line "Only some of the words match" separates the full matches from the partial ones (`row.partial`). |
| `lib/actions.ts` (Phase 5) | Pure. `buttonsFor(folders, {is_starred, is_read})`: the toolbar buttons of the plan per folder (Inbox: Archive, Trash, Mark as spam, Star, Mark unread; Archive: Move to Inbox first; Sent and Drafts: no spam; Spam: Not spam first; Trash: Restore first), the union in folder order for a message in several folders, Star becomes Unstar and Mark unread becomes Mark read. `leavesList(action, searching)`: every move leaves a folder list, only Trash and Spam leave search results. `insertByDate`, `isNewer`, `idAfter` keep list order |
| `lib/app.svelte.ts` (actions) | `starred`, `starredTotal`, `starredCollapsed`, derived `starredApplies` (not in search, Trash or Spam) and `navRows` (section, unless folded, then list). `reloadList` loads the section with the first page and asks for the list without starred messages. `act(id, action, announce = true)`: `messages_act` with one id, shows the undo toast (not when `announce` is false: the automatic mark read), then the row leaves (and the pane shows the next row below, or closes) or is updated in place; starring moves a row into the section at once (no reload) and unstarring puts it back at its date position; the open message is read again from SQLite so its buttons follow. A failed action shows the error and reloads the list |
| `lib/selection.ts` (Phase 6) | Pure. `bulkButtons({folderId, searching}, selectedRows)`: the buttons of a selection from `FOLDER_ACTIONS` (search results: Trash, Star, Mark read or unread only), Star becomes Unstar only when all are starred, Mark unread becomes Mark read when any is unread. `toggle`, `rangeIds`, `selectRange` (Shift+click), `selectAllLoaded`, each up to `MAX_SELECTED` (500) and returning `{ selected, limited }` without changing its input; `prune`, `selectedRows`, `selectionAfter` (a move clears the selection, a star or read change keeps it); the texts `countText`, `selectAllText`, `limitText` |
| `lib/undoToast.ts` (Phase 6) | Pure. `toastText(action, count)`: the ten actions, one and several ("Archived.", "Archived 3 messages.", "Starred."). `class UndoToast`: one toast, `show(text, token)` (replaces, restarts the timer; a `null` token shows nothing), `dismiss()`, `take()` (for the Undo button), hides itself after `token.expires_in_ms` |
| `lib/app.svelte.ts` (selection and undo) | `selected` (a `Set` that is replaced, never changed), derived `selectMode`, `selection` (rows in list order, from `loadedRows`: the Starred section and the list), `bulkActions`; `selectionNote` (the limit, "Selected N loaded messages."). `toggleSelected(id, extend)`, `selectAllLoaded`, `clearSelection`, `actOnSelection(action)` (one `messages_act`; a move removes the rows and clears the selection, a star or read change keeps both). The first tick closes the reading pane. The folder, the scope and the search clear the selection; a reload drops ticked rows that left the list. `undoToast`, `undo()` (`message_undo`, then `reloadList`), `dismissUndo()` |
| `lib/SelectionBar.svelte`, `lib/UndoToast.svelte` (Phase 6) | The bar above the list in select mode: `role="toolbar"`, a polite count, the bulk buttons, **Select all loaded**, **Clear**, a polite note; Escape leaves select mode unless the user is typing. The toast: an always-present `role="status"` region at the bottom of the window with the text, **Undo** and a dismiss button (`aria-label="Dismiss"`); it never takes the focus |
| `lib/Mailbox.svelte` | Layout. A container query on its own width: at 56rem and up the list (left, 18 to 24rem, scrolls on its own) and the reading pane sit side by side; narrower, one column that shows the list or, when a message is open, the pane with a Back button. In the narrow layout focus moves to the pane when a message opens and back to its row on Back |
| `lib/MessagePane.svelte` (actions) | A toolbar (`role="toolbar"`) between the header and the attachments with the buttons from `buttonsFor(view.folders, view.header)` |
| `lib/MessageList.svelte` (Phase 5 and 6) | Each row has a checkbox (always visible, `aria-label` "Select <subject>", roving tab stop like the star; a click ticks it, Shift+click ticks a range) and a star button before the row button (click toggles, `aria-pressed`; only the tab-stop row's button is tabbable). The **Starred (N)** section above the list folds with a button (`aria-expanded`), shows "Showing 100 of N starred. Search to find others." past the cap, and is left out when nothing is starred |
| `lib/attachments.ts` (Phase 6 B) | Pure. `saveable` (drops inline images), `showSaveAll` (two or more), `saveAllLabel` ("Save all (N)"), `saveErrorText` (offline: "Saving needs a connection."; sign-in kinds: "Sign in again to save attachments."; `not_found`; others their message), `savedText` ("Saved to <path>"), `saveAllText` ("Saved 2 of 3. 1 failed: Gmail no longer has it." with "(and others)"); the `SaveState` and `SaveAllState` types |
| `lib/app.svelte.ts` (attachments) | `saves` (by attachment id) and `saveAllState`, cleared when a message opens or closes. `saveAttachment(id)` (ignores a click while saving, drops an answer that arrives after another message opened), `saveAllAttachments()`, `showFolder(path)`; an `offline` error sets the offline banner, a sign-in error reloads the accounts |
| `lib/MessagePane.svelte` | The reading pane: header (subject, from, to, cc, date, account in the unified view), attachments with a **Save** button each (`aria-label="Save <file>"`, "Saving…", then "Saved to <path>" with **Show folder**, or the error; per-row `role="status"`), **Save all (N)** from two files with its own status line and **Show folder**, "Remote images are blocked" bar with **Load images** (disabled offline; says the sender will see the message was opened), the body, the "very large" note when truncated. HTML goes in a sandboxed iframe; plain text in `PlainText` (with links); neither: the snippet. Errors say what to do (offline: open it once while online; sign-in: sign in again) with Try again. Receives link reports from the iframe |
| `lib/messageDocument.ts` | Pure functions: `buildDocument(html, loadImages)` makes the iframe page (own CSP before the mail, one hash-pinned script, base styles); `restoreRemoteImages` turns `data-patra-src` into `src` for http(s) only; `documentCsp`; `parseLinkMessage`. `LINK_SCRIPT` and its hash `LINK_SCRIPT_HASH` must stay equal (test) |
| `lib/linkify.ts` | `linkify(text)` splits plain text into pieces and `http`/`https` links (joined back gives the input exactly). Trims sentence punctuation and unbalanced closing brackets, refuses addresses with a name or password, over 4096 bytes, or beyond 1000 links per message |
| `lib/PlainText.svelte` | Plain-text body in a `<pre>`; links are real `<a>` elements whose click and middle-click are cancelled and sent to `app.openLink` (the app page must never navigate) |
| `lib/SearchBox.svelte` | `<form role="search">` with a labelled `type="search"` input and a **Sort by** select (Best match, Newest first, Oldest first). Typing applies the search 300 ms after the last key (`debounce`), Enter at once, Escape or an empty box ends it at once. A polite live region lists `statusLines`. Global `keydown` for `/` and Ctrl+K through `searchShortcut` |
| `lib/excerpt.ts` | `splitExcerpt(excerpt)` splits at U+E000 and U+E001 into `{text, match}` pieces; marks never reach the text; unbalanced marks tolerated; shown as text (`<mark>` elements built by Svelte), never as HTML |
| `lib/debounce.ts` | `debounce(fn, ms)` with `call`, `flush`, `cancel` |
| `lib/shortcuts.ts` | `searchShortcut(key, target)` returns `"focus"`, `"select"` (Ctrl+K inside the box) or `null`. `/` and Ctrl+K do nothing while typing in another field, and not with extra modifiers, during composition or when already handled |
| `lib/searchStatus.ts` | `statusLines(state)`: the count (`12 results.`, `50+ results.`, `No results.`, `Type at least 3 characters to search.`), the ignored terms (split into under 3 characters and beyond the 12th by `splitIgnored`), a line about partial matches ("The messages below the line match only some of the words.", or "No message has all the words. These match some of them." when none is a full match), the 500-cap note (best match only, and only when no more pages), the coverage note when not all bodies are stored. `everythingIgnored(typed, ignored)` removes the ignored terms from the typed text to see whether anything was searched. `BEST_MATCH_LIMIT` (500) and `MIN_TERM_CHARS` (3) mirror the Rust constants |
| `lib/format.ts` | `formatSize`. |
| `lib/OfflineBanner.svelte` | Banner with "Try again" (`refreshAll`). |
| `routes/+page.svelte` | Composition and `onMount` (`app.start()` plus cleanup). |

### Reading a message (frontend)

- State in `app`: `selectedId`, `current` (`MessageView`), `messageLoading`, `messageError`, `loadImages`. `openMessage(id)` ignores a click on the open message, drops a stale response (sequence number), marks the row `has_body` when done, sets the offline flag on `offline` and reloads the accounts on `needs_login`. `closeMessage()` also runs on scope, folder and sign-out of the open message's account. `loadImages` resets for every message and is never saved.
- The iframe: `sandbox="allow-scripts"` (no `allow-same-origin`, no popups, no top navigation), `referrerpolicy="no-referrer"`, `srcdoc` from `buildDocument`. Its page runs only `LINK_SCRIPT`, which posts `{type: "patra-open-link", url}` to the parent. `MessagePane` accepts it only when `event.source` is the iframe's window and `parseLinkMessage` accepts the shape, then calls `open_link` (Rust checks the scheme again).
- Why `allow-scripts` (decision Q1, option A): a script-less sandbox cannot report clicks. The mail HTML still cannot run script: the sanitizer removes it, and the page CSP allows only the hash-pinned script.
- Plan deviation, checked in Chromium 158 (throwaway harness, not in the repo): a `srcdoc` page also obeys the CSP of the app page. With the plan's app CSP (`script-src 'self'`, `img-src 'self' data:`) the link script is blocked (a click then navigates the frame) and **Load images** loads nothing. So the app CSP must also list `LINK_SCRIPT_HASH` in `script-src` and `http: https:` in `img-src` (step 6).
- With the corrected app CSP, in Chromium: images blocked means no request to the image host; markup that bypasses the sanitizer (script, `onerror`, `@import`, CSS `url()`) does not run or load; a click on a link reaches the app as a message from the frame and the frame does not navigate.
- Not verified: WebKitGTK (the engine Tauri uses on Linux); CSP semantics are standard, but run the manual test.

State machine and contract: [ipc-contract.md](ipc-contract.md) section 5.
