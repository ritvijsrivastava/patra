# Architecture (high-level design)

## 1. What Patra is

A local-first email client for Linux and Android. Tauri (Rust backend) plus a SvelteKit single-page UI. Gmail first (REST API), Fastmail (JMAP) later.

Goals:
- Mail is readable offline: everything the UI shows comes from a local SQLite file.
- Several accounts, shown together (unified view) or one at a time.
- Sync survives crashes, restarts, and Gmail rate limits.
- No credentials ship in the repo. The user brings their own Google Cloud OAuth client.
- Provider-specific code is isolated so a second provider can be added.

Non-goals (for now): sending mail, permanent delete, selecting many messages, push notifications, secure storage outside Linux.

## 2. System context

```mermaid
flowchart LR
    user([User])
    subgraph device[User's device]
        patra[Patra app]
        browser[System browser]
        keystore[(OS keystore<br/>Secret Service)]
        files[(Files<br/>patra.db<br/>google_client.json)]
    end
    gauth[Google OAuth<br/>accounts.google.com / oauth2.googleapis.com]
    gmail[Gmail REST API<br/>gmail.googleapis.com]

    user --> patra
    patra -- opens sign-in URL --> browser
    browser -- redirect to 127.0.0.1:port --> patra
    browser <--> gauth
    patra -- code and refresh token exchange --> gauth
    patra -- HTTPS, bearer token, one session per account --> gmail
    patra <--> keystore
    patra <--> files
```

Only the Rust side talks to the network. The WebView never calls Google.

## 3. Components

```mermaid
flowchart TB
    subgraph webview[WebView: src/]
        page[routes/+page.svelte<br/>composes the parts]
        comps[lib/ AccountBar, SyncBar, SearchBox, Mailbox,<br/>MessageList, MessagePane, OfflineBanner]
        doc[lib/messageDocument.ts<br/>iframe page, link messages]
        state[lib/app.svelte.ts<br/>shared state and actions]
        apits[lib/api.ts<br/>typed invoke and listen]
    end

    subgraph rust[Rust process: src-tauri/src/]
        lib[lib.rs<br/>run, setup, handler table]
        cmds[gmail/mod.rs<br/>accounts_list, gmail_refresh,<br/>gmail_login, gmail_sync, gmail_logout<br/>Error, AccountView]
        mail[mail.rs<br/>messages_list, messages_search, message_get]
        links[links.rs<br/>open_link]
        srch[search_query.rs, excerpt.rs, text.rs<br/>typed text to FTS5 query, excerpts, plain text]
        san[sanitize.rs, sanitize_css.rs<br/>mail HTML to safe HTML]
        mime[gmail/mime.rs<br/>MIME parts to bodies]
        sess[gmail/session.rs<br/>Sessions, AccountLocks, LoginLock]
        sync[gmail/sync.rs<br/>sync algorithms]
        api[gmail/api.rs<br/>HTTP client, retry, wire format]
        rl[gmail/rate_limit.rs<br/>Pacing, backoff]
        oauth[gmail/oauth.rs<br/>PKCE, loopback, tokens]
        cfg[gmail/config.rs<br/>google_client.json]
        sec[gmail/secrets.rs<br/>keystore]
        folder[gmail/folder.rs<br/>Folder enum]
        db[db.rs<br/>SQLite, all SQL]
    end

    page --> comps --> state --> apits
    comps --> doc
    apits -- "invoke(name,args)" --> lib
    lib --> cmds
    lib --> mail
    lib --> links
    cmds -- "emit(event)" --> apits
    cmds --> sess
    cmds --> sync
    cmds --> oauth
    cmds --> sec
    cmds --> cfg
    cmds --> db
    mail --> db
    mail --> srch
    db --> srch
    mail --> folder
    mail -- "first open only" --> cmds
    cmds --> san
    api --> mime
    sync --> api
    sync --> db
    sync --> folder
    api --> rl
    api --> oauth
    api --> folder
    folder --> db
```

| Component | Responsibility | Knows about |
|---|---|---|
| `lib/api.ts` | The only place that calls `invoke`/`listen`; types for payloads and errors | Command names and payload shapes |
| `lib/app.svelte.ts` | Shared UI state (accounts, scope, folder, list, offline, busy) and actions | `api.ts` |
| `lib/*.svelte`, `routes/+page.svelte` | Render and call actions on `app` | `app` only |
| `lib.rs` | Build the app, open the DB, manage shared state, register commands | Everything at wiring level |
| `gmail/mod.rs` | Commands the UI calls for accounts and sync; session setup; error and view types | Tauri, `Db`, `Api`, `sync`, `session` |
| `mail.rs` | Read side: message lists and opened messages from SQLite; asks `gmail::download_body` only for a message never opened | `Db`, `Folder`, `gmail` |
| `search_query.rs`, `excerpt.rs`, `text.rs` | Search helpers, pure: parse the typed text and build a safe FTS5 query; build the excerpt with marked matches; plain text from stored HTML for the index | `unicode-normalization`, `sanitize` (tag scanner) |
| `lib/SearchBox.svelte`, `lib/excerpt.ts`, `lib/searchStatus.ts`, `lib/shortcuts.ts`, `lib/debounce.ts` | The search UI and its pure helpers | `app`, `api` |
| `links.rs` | Opens `http`, `https`, `mailto` links in the system browser | `url` |
| `sanitize.rs`, `sanitize_css.rs` | Turn untrusted mail HTML into safe HTML (allow-list, CSS filter, remote images blocked). Pure | `ammonia`, `cssparser` |
| `gmail/mime.rs` | Read Gmail's part tree into bodies and attachments. Pure | `base64`, `encoding_rs` |
| `lib/messageDocument.ts`, `lib/Mailbox.svelte`, `lib/MessagePane.svelte` | The reading pane: layout, sandboxed iframe, link and image handling | `app`, `api` |
| `gmail/action.rs` | The ten mail actions and the label change each one is (pure) | nothing |
| `gmail/outbox.rs` | Sends the label changes waiting in `pending_actions` to Gmail: `plan_sends` (single calls or batches), failure rules, the 5-second undo hold (`UNDO_HOLD`, `Hold`), the delayed send after an action, the timer, `outbox_status`, `outbox_send_now`, event `gmail-outbox`. The sending logic is not Tauri | `Api`, `Db`, `sync::folder_requested`, `Sessions` |
| `downloads.rs` | Writes downloaded attachments to the Downloads folder: cleaned file names, never overwrites, atomic write, not executable; which folder **Show folder** may open. Only `downloads_dir` needs Tauri | `std` |
| `gmail/attachments.rs`, `gmail/inline.rs` | The commands `attachment_save` and `attachments_save_all`, and the preparation of `cid:` picture bytes when a body is downloaded | `Api`, `Db`, `downloads`, `Sessions` |
| `undo.rs` | The undo tokens of recent actions, in memory for 5 seconds (`UndoStore`). Pure: the clock is passed in | `db::MessageChange`, `outbox::UNDO_HOLD` |
| `lib/actions.ts`, `lib/outbox.ts` | Which buttons a message gets, what an action does to the list, the outbox lines in the sync bar (pure) | `api` types |
| `lib/attachments.ts` | What Save all covers and the texts after a save (pure) | `api` types |
| `lib/selection.ts`, `lib/undoToast.ts`, `lib/SelectionBar.svelte`, `lib/UndoToast.svelte` | Selecting many messages (the actions a selection allows, range, limit), the undo toast (text, 5-second life), and the two components | `actions`, `api`, `app` |
| `gmail/session.rs` | One `Api` per account, per-account locks, login lock | `Api`, `Error` |
| `gmail/sync.rs` | Decide what to fetch and store for one account; resume and repair | `Api`, `Db`, `Folder`. **Not Tauri.** |
| `gmail/api.rs` | The only code that knows Gmail's wire format and HTTP behaviour | `reqwest`, `rate_limit`, `oauth` (token refresh), `db` types |
| `gmail/rate_limit.rs` | Pacing and backoff arithmetic | Nothing else (pure logic) |
| `gmail/oauth.rs` | Auth URL, PKCE, loopback server, token calls | `reqwest`, `ClientConfig` |
| `gmail/secrets.rs` | Read/write the refresh token in the keystore | `keyring-core` |
| `gmail/folder.rs` | Single definition of "what is in a folder" (Gmail query and local rule) | `db::Membership` |
| `db.rs` | Schema, migrations, every SQL statement | `rusqlite` only. **No Gmail knowledge.** |

## 4. Dependency rules

These keep the provider swappable and the code testable.

1. `db.rs` imports nothing from `gmail/`. It defines `NewMessage`, `NewLabel`, `MessageRow`, `Membership` in neutral terms.
2. `gmail/api.rs` is the only place with Gmail JSON. It hands the rest of the app `db` types. Sync code never sees raw Gmail JSON.
3. `gmail/sync.rs` does not import Tauri. Progress leaves through a closure (`on_progress: &impl Fn(i64)`).
4. All SQL lives in `db.rs`. No SQL in sync, command, or mail code.
5. All deletes go through `delete_account`, `delete_messages`, `delete_labels` (see [database.md](database.md#integrity-rules)).
6. Provider code (`gmail/`) writes to SQLite. The UI reads mail through `mail.rs` (SQLite). Network commands never return message lists. The one exception to "no network in `mail.rs`": opening a message never opened before downloads its body through `gmail::download_body`, which stores it; later opens read SQLite only.
8. Mail HTML is shown only after `sanitize.rs`, and only inside the sandboxed iframe (ADR-035). Never put mail HTML into the app page itself.
7. The frontend calls Rust only through `lib/api.ts`.

## 5. Runtime and threading

```mermaid
flowchart LR
    ui[UI thread<br/>WebView JS] -- IPC --> rt
    subgraph rt[Tauri async runtime: tokio]
        cmd[command futures<br/>async fn]
    end
    cmd -- "spawn_blocking" --> dbthread[blocking pool<br/>SQLite closure<br/>holds Mutex of Connection]
    cmd -- "spawn_blocking" --> ksthread[blocking pool<br/>keystore D-Bus call]
    cmd -- "reqwest async" --> net[(network)]
```

- Commands are `async fn` and run on Tauri's tokio runtime, so the UI never blocks.
- **SQLite is synchronous.** `Db::run` moves each closure to `tokio::task::spawn_blocking`, locks the single `Mutex<Connection>`, runs it, and awaits the result.
- **Keystore calls block** (D-Bus, maybe an unlock prompt). `gmail::blocking` wraps them in `spawn_blocking`.
- One connection, one mutex: DB work is serialized. Each `db.run` is short (one transaction), so the lock is not held across network waits. Parallel account syncs only contend on these short writes.
- **Several accounts sync at once** (`gmail_sync` uses `join_all`). Each account has its own `Api` and `Pacing`; network fetching inside one account is concurrent (`concurrency` = 4 in flight).
- **Shared state** managed by Tauri (`lib.rs`): `Db`, `Sessions` (one `Arc<Api>` per account), `AccountLocks` (one async mutex per account, `try_lock_owned`, so a second operation gets `Busy`), `LoginLock`.
- Std mutexes (`Sessions`, `AccountLocks` map, `Api.access_token`, `Api.pacing`) are never held across an `.await`. Async mutex guards (account locks, login lock) are held for the whole operation by design.

## 6. Technology stack

| Layer | Choice | Why (details in [decisions.md](decisions.md)) |
|---|---|---|
| Shell | Tauri 2 | Rust backend, small footprint, Linux and Android targets (ADR-001) |
| UI | SvelteKit + Svelte 5 (runes), `adapter-static`, SSR off | Tauri has no Node server (ADR-001) |
| Storage | SQLite via `rusqlite` 0.43 (`bundled`), WAL | Local-first, FTS5 available later (ADR-003) |
| Migrations | `rusqlite_migration` | Version in `PRAGMA user_version` (ADR-004) |
| HTTP | `reqwest` 0.13, rustls | Async, no OpenSSL (ADR-015) |
| Async | `tokio` (net, io-util, time, rt, sync) | Same runtime Tauri uses; `sync` for per-account locks |
| Auth | Hand-rolled OAuth2 PKCE, loopback redirect | `oauth2` crate pulls older deps (ADR-015) |
| Secrets | `keyring-core` + Secret Service (Linux) | Tokens never touch disk (ADR-017) |
| Parallel fetch | `futures-util` (`buffer_unordered`, `join_all`) | Bounded concurrency, parallel accounts (ADR-011, ADR-028) |
| Logging | `log` + `tauri-plugin-log` | Terminal and file |
| Search | SQLite FTS5 with the `trigram` tokenizer; `unicode-normalization` for folding accents in excerpts | Substring matching, fast, case and accents ignored (ADR-036) |
| Mail HTML | `ammonia` (allow-list sanitizer), `cssparser` (inline CSS), `encoding_rs` (charsets) | Sanitize in Rust once, store only the safe result (ADR-035) |
| Frontend tooling | Prettier (`prettier-plugin-svelte`), Node's built-in test runner, `svelte-check` | `npm run format`, `npm test`, `npm run check` |

## 7. Build and run

```mermaid
flowchart LR
    dev["npm run tauri dev"] --> vite["beforeDevCommand: npm run dev<br/>Vite on 127.0.0.1:1420"]
    dev --> cargo["cargo build src-tauri<br/>binary patra"]
    cargo --> win["window loads devUrl<br/>http://localhost:1420"]
    vite --> win
    rel["npm run tauri build"] --> bld["beforeBuildCommand: npm run build<br/>static files in ../build"]
    bld --> rwin["window loads frontendDist"]
```

- The Content Security Policy in `tauri.conf.json` applies to the built app only (Tauri adds it to assets it serves); `tauri dev` loads from Vite without it. Test security changes with `npm run tauri build -- --no-bundle`.
- Crate layout: library `patra_lib` (`lib.rs`) plus a one-line binary (`main.rs`). Android has no `main()`; `#[tauri::mobile_entry_point]` exports `run`.
- `crate-type = ["staticlib", "cdylib", "rlib"]`: `rlib` for desktop, the others for mobile.
- Frontend imports use relative paths (`../lib/...`). The `$lib` alias does not resolve with this SvelteKit/tsconfig setup.

## 8. Platforms

| Platform | State |
|---|---|
| Linux desktop | Works: sign-in, keystore, multi-account sync, message list. |
| Android | Project generated under `src-tauri/gen/android`. **Not functional for sign-in**: `secrets::init` returns an error on non-Linux, `open_browser` is a no-op off Linux, OAuth approach for Android is undecided (PLAN.md open question). |
| macOS / Windows | Not targeted. `secrets::init` returns "not implemented". |

## 9. Quality attributes

| Attribute | How it is met |
|---|---|
| Offline use | `accounts_list` and `messages_list` read only SQLite and the keystore. Network failures become `Error::Offline`; the UI keeps local data and shows a banner. |
| Crash safety | Sync stores in transactions of 100, saves page tokens per page, saves `history_id` last, keeps partial fetch results. See [sync-design.md](sync-design.md). |
| Rate-limit tolerance | Per-account shared pacing (persists for the app run), global pause, exponential backoff, adaptive slow-down. |
| Isolation between accounts | Own `Api`, pacing, token, lock, and `sync_state` rows per account. One account failing does not affect the others. |
| Data integrity without FKs | Single delete paths, same-transaction cleanup, orphan sweep, parent checks on insert. |
| Security | PKCE, `state` check, keystore, no secret in logs. See [security.md](security.md). |
| Testability | Fake Gmail server, in-memory DB, test-only unresolvable base URLs. See [testing.md](testing.md). |
| Provider portability | Neutral `db` types, `Folder` isolates provider rules, all Gmail JSON in `api.rs`. |

## 10. Extension points

| To add | Touch |
|---|---|
| A new UI action | New `#[tauri::command]` + handler table + `lib/api.ts` + `ipc-contract.md` ([how-to.md](how-to.md)) |
| A schema change | New `M::up(...)` in `db.rs::migrations()` ([how-to.md](how-to.md)) |
| A new folder | `Folder::defaults`, `Folder::name` in `folder.rs` |
| Faster header fetch | Replace the body of `Api::fetch_metadata`; keep the signature |
| A second provider | Extract a trait from `gmail/` when JMAP is added (ADR-019) |
| Message bodies, search | New tables by migration; fetch code beside `fetch_metadata`; open-message UI on top of `MessageList` (PLAN.md phases 3 and 4) |
