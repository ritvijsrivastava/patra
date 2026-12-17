# Patra: how the code works

Snapshot of the code as it is now: Gmail sign-in and read-only header sync (Phase 2), multi-account with a unified view, offline-safe start, and a minimal read-only message list.
Design reasons live in `../PLAN.md`. This file explains what the code does and how it is wired.

How to read the snippets: code is copied from the repo. `// ...` means lines were left out. Comments starting with `// <-` are added by this document to point at what a line does. They are not in the source.

Contents:
1. Big picture
2. File map
3. How a button click becomes a Rust function (the handler question)
4. Startup, step by step
5. Flow: app start, `accounts_list`, `gmail_refresh`
6. Flow: `gmail_login`
7. Flow: `gmail_sync` (one or many accounts)
8. Flow: `gmail_logout`, and `messages_list`
9. File walkthroughs with code
10. Data in SQLite and in the keystore
11. Tests
12. Not built yet

---

## 1. Big picture

Patra is a Tauri app: a Rust process that opens a window, and a web page (SvelteKit) shown inside that window.

```
┌────────────── one OS process ──────────────┐
│  Rust (src-tauri)         WebView (src/)   │
│  ─ OAuth, Gmail HTTP      ─ Svelte page    │
│  ─ SQLite                 ─ buttons, text  │
│  ─ keystore               │                │
│        ▲                  │                │
│        └──── IPC bridge ──┘                │
│   invoke("name", args)  →  Rust function   │
│   app.emit("event", x)  →  JS listen()     │
└────────────────────────────────────────────┘
```

Rules the code follows:
- The UI never talks to Google. Only Rust does.
- Provider code (`gmail/`) writes to SQLite. The UI will read from SQLite (no message list yet).
- All SQL is in `db.rs`.
- No foreign keys. Child rows are deleted by hand, in the same transaction as the parent.
- Refresh token lives in the OS keystore, never in SQLite or on disk.

Two directions of communication:
1. **JS → Rust, request/response:** `invoke("gmail_sync", {folder})`. Returns a Promise.
2. **Rust → JS, push:** `app.emit("gmail-sync-progress", n)`. JS has `listen(...)` for it.

---

## 2. File map

| Path | Role |
|---|---|
| `package.json` | Node deps and scripts (`npm run tauri dev`). |
| `vite.config.js` | Vite dev server on port 1420, SvelteKit with `adapter-static` (SPA). |
| `src/app.html` | HTML shell SvelteKit injects the page into. |
| `src/routes/+layout.ts` | `ssr = false`: no server-side rendering. |
| `src/routes/+page.svelte` | Composes the UI and starts the app. |
| `src/lib/api.ts` | Typed wrappers for every command and event, error types. |
| `src/lib/app.svelte.ts` | Shared UI state and actions (scope, accounts, list, sync, offline). |
| `src/lib/AccountBar.svelte`, `SyncBar.svelte`, `MessageList.svelte`, `OfflineBanner.svelte` | The UI parts. |
| `src-tauri/Cargo.toml` | Rust deps, crate names (`patra_lib`), release profile. |
| `src-tauri/build.rs` | Calls `tauri_build::build()`: generates Tauri glue at compile time. |
| `src-tauri/tauri.conf.json` | App name, window size, dev URL, where the built frontend is. |
| `src-tauri/capabilities/default.json` | Permissions of the `main` window (`core:default`). |
| `src-tauri/src/main.rs` | Desktop entry. Calls `patra_lib::run()`. |
| `src-tauri/src/lib.rs` | `run()`: builds the app, opens the DB, manages shared state, **registers command handlers**. |
| `src-tauri/src/db.rs` | SQLite: schema, connection, every query. |
| `src-tauri/src/gmail/mod.rs` | Five Tauri commands (accounts, refresh, login, sync, logout), `Error`, `AccountView`, helpers. |
| `src-tauri/src/gmail/session.rs` | `Sessions` (one `Api` per account), `AccountLocks`, `LoginLock`. |
| `src-tauri/src/mail.rs` | `messages_list`: message lists from SQLite (read side). Later phases add `message_get`, `messages_search`, `messages_starred`, `messages_act` (Phase 5 had `message_act`) and `message_undo`. |
| `src-tauri/src/downloads.rs`, `gmail/attachments.rs`, `gmail/inline.rs` | Phase 6 part B: saving attachments to Downloads and storing `cid:` picture bytes. Not walked through here: see [low-level-design.md](low-level-design.md) section 13i and ADR-043. |
| `src-tauri/src/undo.rs` | Phase 6 part A: the in-memory undo tokens (`UndoStore`). Not walked through here: see [low-level-design.md](low-level-design.md) section 4b and ADR-042. |
| `src-tauri/src/gmail/action.rs`, `gmail/outbox.rs` | Phase 5: the mail actions and the sender of the outbox (Phase 6 adds the 5-second hold). Not walked through here: see [low-level-design.md](low-level-design.md) section 4b and ADR-039, ADR-040. |
| `src-tauri/src/gmail/config.rs` | Reads `google_client.json` (your OAuth client). |
| `src-tauri/src/gmail/oauth.rs` | PKCE, auth URL, loopback server, token exchange/refresh/revoke. |
| `src-tauri/src/gmail/secrets.rs` | Keystore read/write of the refresh token. |
| `src-tauri/src/gmail/api.rs` | Gmail HTTP client: auth, retry, pacing, JSON → `db` types. |
| `src-tauri/src/gmail/rate_limit.rs` | Pacing and backoff rules (pure logic, no HTTP). |
| `src-tauri/src/gmail/folder.rs` | `Folder` enum: Inbox, Archive, Sent, Drafts, Spam, Trash. |
| `src-tauri/src/gmail/sync.rs` | The sync algorithms (first sync, incremental, repair). |
| `src-tauri/src/gmail/test_support.rs` | Fake Gmail server for tests only. |
| `src-tauri/gen/android/**` | Generated Android project. Not touched by app logic. |
| `src-tauri/icons/**` | App icons. |

Module tree:

```
patra_lib (lib.rs)
├── db
├── mail
└── gmail (mod.rs)
    ├── api
    ├── config
    ├── folder
    ├── oauth
    ├── rate_limit   (private)
    ├── secrets
    ├── session
    ├── sync
    └── test_support (tests only)
```

---

## 3. How a button click becomes a Rust function

This answers "how does the app know which handler to invoke".

### The short version

**By name, as a string.** The JS side sends the function name. Rust looks the name up in a table built by `generate_handler!`.

### The three pieces, side by side

**A. The caller** (`src/lib/api.ts`, used by `app.svelte.ts`):

```ts
export const syncAccounts = (accountIds: number[], folder: string) =>
  invoke<SyncReport[]>("gmail_sync", { accountIds, folder });
//       ^^^^^^^^^^^   ^^^^^^^^^^^^^^^^^^^^^^^^^^
//       command name  arguments (JSON object; camelCase keys)
```

**B. The registration table** (`src-tauri/src/lib.rs`):

```rust
.invoke_handler(tauri::generate_handler![
    gmail::accounts_list,
    gmail::gmail_refresh,
    gmail::gmail_login,
    gmail::gmail_sync,      // <- matches the string "gmail_sync"
    gmail::gmail_logout,
    mail::messages_list
])
```

**C. The target function** (`src-tauri/src/gmail/mod.rs`):

```rust
#[tauri::command]                      // <- makes it usable in generate_handler!
pub async fn gmail_sync(
    app: tauri::AppHandle,             // <- injected by Tauri
    db: State<'_, Db>,                 // <- injected: the value stored by app.manage(db)
    sessions: State<'_, Sessions>,     // <- injected: found by TYPE, like Db
    locks: State<'_, AccountLocks>,    // <- injected
    account_ids: Vec<i64>,             // <- read from the JSON args: { accountIds: [1, 2] }
    folder: String,                    // <- read from the JSON args: { folder: "INBOX" }
) -> Result<Vec<SyncReport>, Error> {  // <- Ok → Promise resolves, Err → Promise rejects
    // ...
}
```

### Step by step

1. `invoke("gmail_sync", { accountIds, folder })` sends a message through the WebView's IPC channel. The message holds the command name and a JSON object of arguments.

2. Tauri core (inside the Rust process) hands the message to the function you registered with `.invoke_handler(...)`.

3. `tauri::generate_handler![a, b, c, d]` is a macro. It expands to one closure that reads the command name and does a `match`. Conceptually:
   ```rust
   match command_name {
       "accounts_list"  => /* run gmail::accounts_list  */,
       "gmail_refresh"  => /* run gmail::gmail_refresh  */,
       "gmail_login"    => /* run gmail::gmail_login    */,
       "gmail_sync"     => /* run gmail::gmail_sync     */,
       "gmail_logout"   => /* run gmail::gmail_logout   */,
       "messages_list"  => /* run mail::messages_list   */,
       _                => /* reject: command not found */,
   }
   ```
   (Simplified: the real expansion is generated code, not literally this text.) The string is the **last segment of the path**. `gmail::gmail_sync` registers as `"gmail_sync"`. The `gmail::` prefix only tells the compiler where the function is.

4. `#[tauri::command]` generates extra hidden code next to each annotated function (a helper macro named like `__cmd__gmail_sync`). `generate_handler!` calls that helper. It reads each parameter from the request, calls your function, and turns the return value into JSON. A function without `#[tauri::command]` cannot be listed in `generate_handler!` (compile error).

5. **Argument filling.** For each parameter:

   | Parameter | Source |
   |---|---|
   | `app: tauri::AppHandle` | Injected by Tauri: handle to the running app. |
   | `db: State<'_, Db>` | Injected by Tauri: looked up **by type** (`Db`) from what `app.manage(db)` stored at startup. |
   | `sessions: State<'_, Sessions>`, `locks: State<'_, AccountLocks>` | Same: found by type from `app.manage(...)` in `lib.rs`. |
   | `account_ids: Vec<i64>`, `folder: String` | Read from the JSON args by name (`"accountIds"` → `account_ids`, `"folder"`). |

   Naming rule: JS sends **camelCase** keys, Rust parameters are **snake_case**. `{ folderId }` in JS fills `folder_id` in Rust.

6. **Return value.** `Ok(T)`: `T` is serialized to JSON and the JS Promise resolves. `Err(Error)`: `Error` must implement `Serialize`. Patra does this in `gmail/mod.rs`:
   ```rust
   /// Tauri commands send errors to the UI as plain text.
   impl Serialize for Error {
       fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
           serializer.collect_str(self)     // <- writes the Display text as a JSON string
       }
   }
   ```
   The Promise rejects with that object. `app.svelte.ts` handles it:
   ```ts
   fail(e: unknown) {
     const error = api.toAppError(e);       // <- { kind, message }
     if (error.kind === "offline") this.offline = true;   // <- banner, keep local data
     else this.error = error;               // <- shown in red under the buttons
   }
   ```

7. **Async.** The commands are `async fn`. Tauri runs them on its async runtime (tokio), so the UI does not freeze while a sync runs.

### Gotchas
- Add a new command = 2 edits: write `#[tauri::command] fn`, and add it to `generate_handler!`. Forget the second and JS gets "command not found".
- Two commands with the same function name in different modules clash (both would be the same string).
- The command must be `pub` when it lives in another module than the `generate_handler!` call (it does: `gmail::`).
- Events (`emit` / `listen`) are separate: matched by event-name string (`"gmail-sync-progress"`, `"gmail-auth-url"`), no registration table.
- Permissions: Tauri v2 uses capability files. `capabilities/default.json` gives the `main` window `core:default`. App-defined commands are allowed by default, so no extra entry is needed (this changes only if you add an app manifest in `build.rs`).

---

## 4. Startup, step by step

From `npm run tauri dev`:

1. Tauri CLI runs `beforeDevCommand` (`npm run dev`): Vite starts on `127.0.0.1:1420`.
2. Tauri CLI runs `cargo build` for `src-tauri` and starts the binary.
3. **`main.rs`** runs:

   ```rust
   // Prevents additional console window on Windows in release, DO NOT REMOVE!!
   #![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

   fn main() {
       patra_lib::run()      // <- "patra_lib" is [lib] name in Cargo.toml
   }
   ```

4. **`lib.rs::run()`**, top to bottom:

   ```rust
   mod db;                      // <- declares src/db.rs as a module
   mod gmail;                   // <- declares src/gmail/mod.rs as a module
   mod mail;                    // <- declares src/mail.rs as a module

   use tauri::Manager;          // <- needed for app.path() and app.manage()

   #[cfg_attr(mobile, tauri::mobile_entry_point)]   // <- on Android/iOS this is the entry point
   pub fn run() {
       tauri::Builder::default()
           .plugin(
               tauri_plugin_log::Builder::new()
                   .level(log::LevelFilter::Info)   // <- log info and above
                   .build(),
           )
   ```

   ```rust
           .setup(|app| {       // <- runs once, before the window shows
               // A missing keystore is reported when the user tries to sign in, not at startup.
               if let Err(e) = gmail::secrets::init() {
                   log::warn!("{e}");                // <- only a warning at startup
               }

               let dir = app.path().app_data_dir()?;       // <- ~/.local/share/dev.patra.app
               std::fs::create_dir_all(&dir)?;
               let db = db::Db::open(&dir.join("patra.db"))?;   // <- open + pragmas + migrations
               log::info!("database ready in {}", dir.display());

               app.manage(db);   // <- THIS is what makes `State<'_, Db>` work in commands
               // Shared by all commands: one Gmail session and one lock per account.
               app.manage(gmail::session::Sessions::default());
               app.manage(gmail::session::AccountLocks::default());
               app.manage(gmail::session::LoginLock::default());
               Ok(())
           })
   ```

   ```rust
           .invoke_handler(tauri::generate_handler![   // <- the registration table (section 3)
               gmail::accounts_list,
               gmail::gmail_refresh,
               gmail::gmail_login,
               gmail::gmail_sync,
               gmail::gmail_logout,
               mail::messages_list
           ])
           .run(tauri::generate_context!())   // <- reads tauri.conf.json at compile time; opens the window; blocks until quit
           .expect("error while running tauri application");
   }
   ```

5. The window loads `http://localhost:1420` (dev) or `../build` (release). SvelteKit boots `+page.svelte`.
6. `onMount` in the page calls `app.start()`, which calls `invoke("accounts_list")` (local only), then `messages_list`, and later `gmail_refresh` in the background. See section 5.

Why the crate is a library plus a stub `main.rs`: Android has no `main()`. `#[tauri::mobile_entry_point]` exports `run` from the `cdylib` build, and the generated `MainActivity.kt` loads it.

---

## 5. Flow: app start and `accounts_list` (local first)

Nothing before the first render waits for the network.

```
page onMount → app.start()                        (src/lib/app.svelte.ts)
  ├─ scope = localStorage "patra.scope"  (default "all")
  ├─ listen("gmail-auth-url"), listen("gmail-sync-progress")
  ├─ invoke("accounts_list")                       SQLite + keystore only
  │     per account: needs_login flag, last inbox_total, keystore entry?, folder counts
  ├─ invoke("messages_list", {accountId|null, folder, cursor:null})   SQLite only
  ├─ ready = true                                  screen is usable offline
  └─ background: invoke("gmail_refresh", {accountId}) for each account   network
```

`accounts_list` (`gmail/mod.rs`):

```rust
#[tauri::command]
pub async fn accounts_list(db: State<'_, Db>) -> Result<Vec<AccountView>, Error> {
    let accounts = db.run(|c| db::list_accounts(c)).await?;     // <- every account, oldest first
    let mut views = Vec::with_capacity(accounts.len());
    for account in accounts {
        views.push(account_view(&db, account).await?);          // <- local data only
    }
    Ok(views)
}
```

`account_view` builds the view without the network:

```rust
async fn account_view(db: &Db, account: Account) -> Result<AccountView, Error> {
    let id = account.id;
    let (flag, total, at) = db
        .run(move |c| {
            Ok((
                db::get_state(c, id, key::NEEDS_LOGIN)?,        // <- "1" if Google rejected the sign-in
                db::get_state(c, id, key::INBOX_TOTAL)?,        // <- last known Gmail Inbox size
                db::get_state(c, id, key::INBOX_TOTAL_AT)?,     // <- when it was read
            ))
        })
        .await?;
    let auth = if flag.as_deref() == Some("1") {
        AuthState::NeedsLogin
    } else {
        match blocking(move || secrets::load(id)).await {
            Ok(Some(_)) => AuthState::Ok,                       // <- a token is saved
            Ok(None) => AuthState::NeedsLogin,                  // <- nothing saved
            Err(_) => AuthState::KeystoreUnavailable,           // <- keystore could not be read
        }
    };
    Ok(AccountView { id, email: account.email, auth,
        inbox_total: total.and_then(|v| v.parse().ok()),
        inbox_total_at: at.and_then(|v| v.parse().ok()),
        folders: folder_infos(db, id).await? })
}
```

`gmail_refresh` is the network half. A rejected sign-in becomes a flag, not an error; offline stays an error:

```rust
let checked = async {
    let api = open_session(&app, &sessions, &account).await?;        // <- cached Api, or connect
    record_inbox_total(&db, &api, account_id).await?;                // <- GET labels/INBOX → sync_state
    db.run(move |c| db::delete_state(c, account_id, key::NEEDS_LOGIN)).await?;
    Ok::<(), Error>(())
}.await;
match checked {
    Ok(()) => {}
    Err(Error::NeedsLogin) => mark_needs_login(&db, &sessions, account_id).await,   // <- flag + drop session
    Err(e) => return Err(e),                                                        // <- includes Offline
}
account_view(&db, account).await
```

`open_session` reuses the shared session, so pacing persists:

```rust
async fn open_session(app: &tauri::AppHandle, sessions: &Sessions, account: &Account) -> Result<Arc<Api>, Error> {
    if let Some(api) = sessions.get(account.id) {
        return Ok(api);                                              // <- same Api (and Pacing) as last time
    }
    let id = account.id;
    let stored = blocking(move || secrets::load(id)).await?.ok_or(Error::NeedsLogin)?;
    let api = Api::connect(http()?, config::load(&config_dir(app)?)?, stored.refresh_token).await?;
    Ok(sessions.insert_if_absent(id, Arc::new(api)))                 // <- keep the first if two raced
}
```

---

## 6. Flow: `gmail_login` (add or renew an account)

```
click "+ Add account" / "Sign in again" → app.addAccount() → invoke("gmail_login")
  0. LoginLock.try_lock()               second sign-in at once → Error::Busy
     account_id given (Sign in again)?  look up its email = `expected`
  1. config::load                       client_id, secret, auth_uri, token_uri
  2. http()                             reqwest client, 10 s connect timeout, 30 s request timeout, user agent patra/0.1.0
  3. Pkce::new() / new_state()
  4. TcpListener::bind(127.0.0.1:0)     OS picks a free port
  5. auth_url(... , expected as login_hint), emit "gmail-auth-url", open the browser
  6. wait_for_code(listener, state)     (5 min timeout) tiny HTTP server
  7. exchange_code(...)                 POST token endpoint with code + verifier
  8. Api::new(...) + api.profile()      GET /profile → email
     check_signed_in_as(expected, email) different account → Error::WrongAccount, nothing saved
  9. upsert_account(lowercase email)    same email reuses the row; gives the id
 10. secrets::save(id, ...)             keystore entry "gmail:<id>"
 11. sessions.replace(id, api)          new session for this account
 12. clear needs_login; best-effort record_inbox_total
 13. return account_view
```

The part that changed for multi-account:

```rust
let _only_one_login = login.try_lock()?;                  // <- LoginLock: one browser sign-in at a time
// ... same OAuth steps as before ...
let api = Arc::new(Api::new(http, cfg, refresh_token.clone(), tokens.access_token));
let profile = api.profile().await?;
// Renewing an account? A different Google account stops here, before anything is saved.
check_signed_in_as(expected.as_deref(), &profile.email_address)?;

let email = profile.email_address.to_lowercase();          // <- Me@x.com and me@x.com are one account
let id = db.run({ let email = email.clone(); move |c| db::upsert_account(c, "gmail", &email) }).await?;
let stored = secrets::Stored { email: email.clone(), refresh_token };
blocking(move || secrets::save(id, &stored)).await?;
sessions.replace(id, Arc::clone(&api));                    // <- later commands reuse this Api
db.run(move |c| db::delete_state(c, id, key::NEEDS_LOGIN)).await?;   // <- a fresh sign-in clears the flag

// The Inbox size is only a nicety: the sign-in already worked.
if let Err(e) = record_inbox_total(&db, &api, id).await {
    warn!("account {id}: cannot read the Inbox size: {e}");
}
account_view(&db, Account { id, email }).await             // <- the UI then re-reads accounts_list
```

Why each security piece exists:
- **PKCE**: proves the app that started the sign-in is the one finishing it, without a secret in the code.
- **`state`**: stops another page from feeding a foreign code into your loopback server.
- **`prompt=consent` + `access_type=offline`**: forces Google to return a refresh token every time.

---

## 7. Flow: `gmail_sync` (one or many accounts)

```
click "Sync X (all accounts)" or "Sync X (me@example.com)" → app.sync() → invoke("gmail_sync", {accountIds, folder})
  gmail_sync(app, db, sessions, locks, account_ids, folder)
  ├─ Folder::parse(folder)              string id → Folder (error if unknown)
  ├─ sort + dedup the ids
  └─ join_all( sync_one(id) for each id )              ← accounts run in parallel
        sync_account(id):
        ├─ locks.try_lock(id)           busy → Error::Busy
        ├─ require_account(id)
        ├─ needs_login flag? → Error::NeedsLogin       no network call
        ├─ open_session                 cached Api or connect
        ├─ report = |n| app.emit("gmail-sync-progress", {account_id, stored: n})
        └─ sync::sync(api, db, id, folder, report)
        sync_one → SyncReport { account_id, ok, error?, folders }   (also when it failed)
```

### 7.1 The command (`gmail/mod.rs`)

```rust
#[tauri::command]
pub async fn gmail_sync(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    locks: State<'_, AccountLocks>,
    account_ids: Vec<i64>,                         // <- JS: accountIds
    folder: String,
) -> Result<Vec<SyncReport>, Error> {
    let folder = Folder::parse(&folder)?;
    let mut ids = account_ids;
    ids.sort_unstable();
    ids.dedup();                                   // <- the same id twice would get Busy
    let tasks = ids.into_iter().map(|id| sync_one(&app, &db, &sessions, &locks, id, &folder));
    Ok(futures_util::future::join_all(tasks).await)   // <- all accounts at once; one failing does not stop the rest
}
```

```rust
async fn sync_account(app: &tauri::AppHandle, db: &Db, sessions: &Sessions, locks: &AccountLocks,
                      account_id: i64, folder: &Folder) -> Result<(), Error> {
    let _guard = locks.try_lock(account_id)?;                 // <- held until the function returns
    let account = require_account(db, account_id).await?;
    let flagged = db.run(move |c| db::get_state(c, account_id, key::NEEDS_LOGIN)).await?;
    if flagged.as_deref() == Some("1") {
        return Err(Error::NeedsLogin);                        // <- skip: Google rejected this account earlier
    }
    let result = async {
        let api = open_session(app, sessions, &account).await?;
        let report = |stored: i64| {
            let _ = app.emit("gmail-sync-progress", Progress { account_id, stored });
        };
        sync::sync(&api, db, account_id, folder, &report).await
    }.await;
    if matches!(result, Err(Error::NeedsLogin)) {
        mark_needs_login(db, sessions, account_id).await;     // <- flag it so the UI and later syncs know
    }
    result
}
```

`report` is the only link between sync code and the UI. `sync.rs` never imports Tauri. It just calls `on_progress(n)`.

### 7.2 `sync::sync` (the router)

```rust
pub async fn sync(api: &Api, db: &Db, account_id: i64, folder: &Folder, on_progress: &impl Fn(i64)) -> Result<(), Error> {
    // Labels first, so the messages stored below can link to them.
    let labels = api.labels().await?;                                     // <- GET /labels
    db.run(move |c| db::sync_labels(c, account_id, &labels)).await?;      // <- make local labels match

    if *folder == Folder::inbox() {
        sync_inbox(api, db, account_id, on_progress).await                // <- Inbox: full + incremental
    } else {
        sync_folder(api, db, account_id, folder, on_progress).await       // <- any other: full listing only
    }
}
```

### 7.3 `sync_inbox`

```rust
let inbox = Folder::inbox();
let state = folder_state(db, account_id, &inbox).await?;
if state.as_deref() != Some(STATE_DONE) {
    sync_folder(api, db, account_id, &inbox, on_progress).await?;   // <- first/resumed full download
}
let start = db.run(move |c| db::get_state(c, account_id, key::HISTORY_ID)).await?;
let result = match start {
    Some(start) => incremental(api, db, account_id, start).await,   // <- normal path
    None => Err(Error::NotFound),                                   // <- no history id → repair
};
match result {
    Err(Error::NotFound) => {                                       // <- Gmail 404 on history, or none stored
        warn!("account {account_id}: history is gone, running a repair");
        repair(api, db, account_id, on_progress).await
    }
    other => other,
}
```

### 7.4 `sync_folder` (first run, resume, refresh)

Part 1, work out which mode this is and fix the history id:

```rust
let state = folder_state(db, account_id, folder).await?;
let first_run = state.as_deref() != Some(STATE_DONE);   // <- None or in_progress = first run
// ... log starting / resuming / refreshing ...

// Read the history id BEFORE listing. Changes made while we list are then replayed by the
// next incremental sync, instead of being missed.
let known = db.run(move |c| db::get_state(c, account_id, key::HISTORY_ID)).await?;
if known.is_none() {
    let profile = api.profile().await?;                  // <- GET /profile
    db.run(move |c| db::set_state(c, account_id, key::HISTORY_ID, &profile.history_id)).await?;
}
if state.is_none() {
    // write state `in_progress`
}
```

Part 2, pick the starting page (resume the saved token on a first run, else page one):

```rust
let token_key = folder.page_token_key();
let mut page_token = match first_run {
    true => { let key = token_key.clone(); db.run(move |c| db::get_state(c, account_id, &key)).await? }
    false => None,
};
```

Part 3, the page loop, now with page-token recovery (KI-07):

```rust
let mut listed = HashSet::new();
// True while `page_token` is the one saved by an earlier run (not one from this run).
let mut resumed_token = page_token.is_some();
loop {
    let page = match api.list_message_ids(folder, page_token.as_deref()).await {
        // The saved token is no longer valid: forget it and list from the first page.
        // Stored messages are skipped, so the repeat is cheap.
        Err(Error::InvalidPageToken) if resumed_token => {
            warn!("account {account_id}: saved page token for {} was rejected, listing from the start", folder.name());
            let key = token_key.clone();
            db.run(move |c| db::delete_state(c, account_id, &key)).await?;
            page_token = None;
            resumed_token = false;
            continue;                                        // <- try again from page one, once
        }
        other => other?,
    };
    resumed_token = false;
    listed.extend(page.ids.iter().cloned());                 // <- remember for the refresh step
    // wanted = ids not stored yet
    store_batches(api, db, account_id, &wanted, on_progress).await?;   // <- download + store

    let Some(token) = page.next_page_token else { break; };   // <- last page
    if first_run {
        // save the next token: a crash before this point only repeats the current page
    }
    page_token = Some(token);
}
```

Part 4, refresh-only cleanup (members Gmail did not list):

```rust
if !first_run {
    // members = stored ids in this folder; left = members not in `listed`
    store_batches(api, db, account_id, &left, on_progress).await?;   // <- re-fetch: labels updated, or 404 → deleted
}
```

Part 5, finish:

```rust
db.run(move |c| {
    sweep_orphans(c)?;                                       // <- remove dangling message_labels
    db::set_state(c, account_id, &state_key, STATE_DONE)?;   // <- mark the folder done
    db::delete_state(c, account_id, &token_key)              // <- page token no longer needed
}).await?;
```

### 7.5 `store_batches` (now keeps partial results, KI-08)

```rust
for batch in ids.chunks(BATCH_SIZE) {                    // <- 100 at a time
    let fetched = api.fetch_metadata(batch).await;       // <- never fails as a whole
    // Store what was fetched even if a later call failed, then report the error.
    let error = fetched.error;
    let stored_total = db.run(move |c| {
        db::upsert_messages(c, account_id, &fetched.found)?;      // <- one transaction each:
        db::delete_messages(c, account_id, &fetched.missing)?;    //    insert/update, delete 404s,
        db::count_messages(c, account_id)                         //    count
    }).await?;
    info!("account {account_id}: {stored_total} messages stored");
    on_progress(stored_total);                           // <- → app.emit → UI counter
    if let Some(e) = error {
        return Err(e);                                   // <- after storing the partial result
    }
}
```

### 7.6 `incremental`

Collection of changes, the decision of what to fetch, and the spam/trash rule are unchanged (see `docs/sync-design.md` 3.5). The fetch step changed:

```rust
let fetched = api.fetch_metadata(&wanted).await;
// All or nothing: on an error nothing is written and `history_id` stays, so the same
// changes are replayed next time (upserts are idempotent).
if let Some(e) = fetched.error {
    return Err(e);
}
```

The write is still last:

```rust
// The history id is saved last. If anything above fails, the same changes are replayed next time.
db.run(move |c| {
    db::upsert_messages(c, account_id, &found)?;
    db::delete_messages(c, account_id, &gone)?;
    db::set_state(c, account_id, key::HISTORY_ID, &latest)   // <- only after the rest succeeded
}).await?;
```

### 7.7 `repair`

Unchanged: `GET /profile` first, ids = all stored + all Inbox, `store_batches`, sweep orphans, then save the new `history_id`.

---

## 8. Flow: `gmail_logout` (one account)

```rust
#[tauri::command]
pub async fn gmail_logout(db: State<'_, Db>, sessions: State<'_, Sessions>, locks: State<'_, AccountLocks>,
                          account_id: i64) -> Result<(), Error> {
    let _guard = locks.try_lock(account_id)?;                // <- cannot overlap a sync of this account
    let Some(account) = db.run(move |c| db::get_account(c, account_id)).await? else {
        return Ok(());                                       // <- already gone
    };
    let id = account.id;
    if let Some(stored) = blocking(move || secrets::load(id)).await? {
        oauth::revoke(&http()?, &stored.refresh_token).await;    // <- tell Google; errors ignored
    }
    blocking(move || secrets::clear(id)).await?;             // <- remove the keystore entry
    db.run(move |c| db::delete_account(c, id)).await?;       // <- delete all local rows, one transaction
    sessions.remove(id);                                     // <- drop the cached Api
    info!("signed out account {id}");
    Ok(())
}
```

Then JS: if this was the scope, `scope = "all"`; `accounts_list` and `messages_list` are re-read.

---

## 8a. Flow: `messages_list`

```
MessageList renders app.rows ← app.reloadList() ← invoke("messages_list", {accountId|null, folder, cursor, limit})
  list_page(db, account_id, folder, cursor, limit)
  └─ db::list_messages(conn, account?, &folder.membership(), cursor, limit + 1)
       WHERE <membership> [AND account] [AND (date,id) < cursor] ORDER BY date DESC, id DESC LIMIT n
```

See section 9.14 for the code.

---

## 9. File walkthroughs with code

### 9.1 Frontend

#### `src/app.html`

```html
<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <link rel="icon" href="%sveltekit.assets%/favicon.png" />   <!-- SvelteKit fills the placeholder -->
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Tauri + SvelteKit + Typescript App</title>           <!-- still the template title -->
    %sveltekit.head%                                            <!-- SvelteKit injects head tags here -->
  </head>
  <body data-sveltekit-preload-data="hover">                    <!-- prefetch link targets on hover -->
    <div style="display: contents">%sveltekit.body%</div>       <!-- the page renders here -->
  </body>
</html>
```

#### `src/routes/+layout.ts`

```ts
export const ssr = false;   // <- render only in the WebView. Tauri has no Node server.
```

#### `vite.config.js`

```js
const host = process.env.TAURI_DEV_HOST;     // <- set by Tauri when developing on a phone

export default defineConfig(() => ({
  plugins: [sveltekit({ adapter: adapter({ fallback: "index.html" }) })],   // <- SPA build

  clearScreen: false,                        // <- keep Rust errors visible in the terminal
  server: {
    port: 1420,                              // <- must equal devUrl in tauri.conf.json
    strictPort: true,                        // <- fail instead of picking another port
    host: host || "127.0.0.1",
    hmr: host ? { protocol: "ws", host, port: 1421 } : undefined,   // <- hot reload over websocket, phone only
    watch: {
      ignored: ["**/src-tauri/**"],          // <- Rust changes must not reload the page
    },
  },
}));
```

#### `src/lib/api.ts` (the only place that calls `invoke` / `listen`)

```ts
/** Rust sends every error as `{ kind, message }`. */
export type AppError = { kind: "offline" | "needs_login" | "busy" | "not_found" | "other"; message: string };

export function toAppError(e: unknown): AppError {
  if (typeof e === "object" && e !== null && "kind" in e && "message" in e) return e as AppError;
  return { kind: "other", message: String(e) };           // <- anything else becomes "other"
}

// Local only (SQLite and keystore): works offline.
export const accountsList = () => invoke<Account[]>("accounts_list");
export const listMessages = (accountId: number | null, folder: string, cursor: Cursor | null, limit?: number) =>
  invoke<MessagePage>("messages_list", { accountId, folder, cursor, limit });

// Need the network. They reject with `{ kind: "offline" }` when Google cannot be reached.
export const refreshAccount = (accountId: number) => invoke<Account>("gmail_refresh", { accountId });
export const login = (accountId?: number) => invoke<Account>("gmail_login", { accountId });   // <- with an id: renew that account
export const syncAccounts = (accountIds: number[], folder: string) =>
  invoke<SyncReport[]>("gmail_sync", { accountIds, folder });
export const logout = (accountId: number) => invoke<void>("gmail_logout", { accountId });

// Events pushed by Rust.
export const onSyncProgress = (handler: (p: SyncProgress) => void) =>
  listen<SyncProgress>("gmail-sync-progress", (e) => handler(e.payload));
```

All the types (`Account`, `Folder`, `SyncReport`, `MessageRow`, ...) mirror the Rust structs. See `docs/ipc-contract.md`.

#### `src/lib/app.svelte.ts` (shared state and actions)

The `.svelte.ts` extension allows runes outside a component. One class, one exported instance.

```ts
export type Scope = "all" | number;            // <- every account, or one account id
const SCOPE_KEY = "patra.scope";               // <- localStorage key; default is "all"

class App {
  accounts = $state<api.Account[]>([]);
  scope = $state<Scope>("all");
  folderId = $state("INBOX");
  rows = $state<api.MessageRow[]>([]);         // <- the message list
  next = $state<api.Cursor | null>(null);      // <- cursor for "Load more"
  busy = $state<Busy>("");                     // <- "", "login", "sync", "logout"
  error = $state<api.AppError | null>(null);
  offline = $state(false);                     // <- the last network action could not reach Google
  progress = $state<Record<number, number>>({});   // <- stored count per account while syncing
  reports = $state<api.SyncReport[]>([]);

  /** The accounts the current scope covers. */
  inScope = $derived(this.scope === "all" ? this.accounts : this.accounts.filter((a) => a.id === this.scope));
```

Start: local first, network in the background.

```ts
async start(): Promise<() => void> {
  this.scope = loadScope();                    // <- from localStorage
  this.browserOffline = !navigator.onLine;     // <- only a hint
  // ... window online/offline listeners, api.onAuthUrl, api.onSyncProgress ...
  try {
    await this.loadAccounts();                 // <- accounts_list: SQLite + keystore
    await this.reloadList();                   // <- messages_list: SQLite
  } catch (e) { this.fail(e); }
  this.ready = true;                           // <- usable now, even offline
  void this.refreshAll();                      // <- gmail_refresh per account, in the background
  return () => { /* remove listeners */ };
}
```

Error handling: an `offline` error raises the banner instead of the red error line.

```ts
fail(e: unknown) {
  const error = api.toAppError(e);
  if (error.kind === "offline") this.offline = true;
  else this.error = error;
}
```

Sync: all accounts in the unified view (except those needing sign-in), else the one account.

```ts
async sync() {
  const targets = this.scope === "all" ? this.inScope.filter((a) => a.auth !== "needs_login") : this.inScope;
  if (targets.length === 0) { this.error = { kind: "other", message: "No account can sync. Sign in first." }; return; }
  await this.#run("sync", async () => {
    this.reports = await api.syncAccounts(targets.map((a) => a.id), this.folderId);   // <- one report per account
    // offline banner on / off from the reports ...
    await this.loadAccounts();                 // <- counts and sign-in state, from SQLite
    await this.reloadList();
  });
}
```

List loading drops stale responses with a sequence number, so switching scope quickly cannot show old rows:

```ts
async reloadList() {
  const seq = ++this.#listSeq;
  // ... await api.listMessages(this.#accountFilter(), this.folderId, null, PAGE_SIZE)
  if (seq !== this.#listSeq) return;            // <- a newer request replaced this one
}
```

`setScope(scope)` saves it to `localStorage` and reloads the list. `addAccount`, `removeAccount`, `refreshAll`, `loadMore`, `setFolder` follow the same `#run` / `fail` pattern.

#### Components in `src/lib/`

| File | What it renders |
|---|---|
| `AccountBar.svelte` | Tabs: "All accounts" and one per account (`aria-pressed`), "+ Add account", a red note for accounts needing sign-in ("Sign in again"), and a two-step "Sign out" in the single-account view. |
| `SyncBar.svelte` | Folder `<select>`, the Sync button (label shows the scope), "Stored on this device: N of M in Gmail (as of ...)", per-account progress while syncing, per-account failures. |
| `MessageList.svelte` | Read-only rows: sender, date, subject, snippet; unread in bold, star mark, account email in the unified view; "Load more". |
| `OfflineBanner.svelte` | Yellow banner with "Try again" while `app.showOffline`. |

#### `src/routes/+page.svelte`

```svelte
<script lang="ts">
  import { onMount } from "svelte";
  import { app } from "../lib/app.svelte";          // <- relative: the $lib alias does not resolve here
  // ... AccountBar, MessageList, OfflineBanner, SyncBar

  onMount(() => {
    // `start` is async, but onMount needs a plain cleanup function back.
    let stop = () => {};
    let cancelled = false;
    app.start().then((cleanup) => { if (cancelled) cleanup(); else stop = cleanup; });
    return () => { cancelled = true; stop(); };
  });
</script>

<main>
  <OfflineBanner />
  {#if !app.ready}<p>Loading…</p>
  {:else if app.accounts.length === 0} <!-- "Sign in with Google" button -->
  {:else}<AccountBar /><SyncBar /><MessageList />{/if}
  {#if app.authUrl}<!-- fallback link textarea -->{/if}
  {#if app.error}<p class="error">{app.error.message}</p>{/if}
</main>
```

### 9.2 Config files

#### `src-tauri/Cargo.toml` (key parts)

```toml
[lib]
name = "patra_lib"                              # <- what main.rs calls: patra_lib::run()
crate-type = ["staticlib", "cdylib", "rlib"]    # <- rlib: desktop binary. cdylib/staticlib: mobile

[dependencies]
tauri = { version = "2", features = [] }                       # app framework
serde = { version = "1", features = ["derive"] }               # (de)serialize structs
rusqlite = { version = "0.43.0", features = ["bundled"] }      # SQLite compiled in
rusqlite_migration = "2.6.0"                                   # schema versions
reqwest = { version = "0.13.5", default-features = false, features = ["rustls", "json", "form", "query"] }   # HTTP
tokio = { version = "1.54.1", features = ["net", "io-util", "time", "rt"] }   # TCP, timers, spawn_blocking
sha2 = "0.11.1"                                                # PKCE hash
base64 = "0.23.1"                                              # PKCE encoding
getrandom = "0.4.3"                                            # random bytes
keyring-core = "1.0.1"                                         # keystore API
futures-util = "0.3.34"                                        # buffer_unordered (parallel fetch)

[target.'cfg(target_os = "linux")'.dependencies]
dbus-secret-service-keyring-store = { ... }                    # <- the Linux keystore backend
```

#### `src-tauri/tauri.conf.json`

```json
"identifier": "dev.patra.app",          // <- names ~/.local/share/dev.patra.app and the keystore service
"build": {
  "beforeDevCommand": "npm run dev",    // <- starts Vite
  "devUrl": "http://localhost:1420",    // <- the window loads this in dev
  "frontendDist": "../build"            // <- the window loads this in release
},
"app": {
  "windows": [{ "title": "patra", "width": 800, "height": 600 }],
  "security": { "csp": null }           // <- no Content Security Policy yet
}
```

#### `src-tauri/capabilities/default.json`

```json
"windows": ["main"],                    // <- applies to the window labelled "main"
"permissions": ["core:default"]         // <- Tauri's default core permissions
```

#### `src-tauri/build.rs`

```rust
fn main() {
    tauri_build::build()                // <- generates the data that generate_context!() reads
}
```

### 9.3 `db.rs`

**Rules in the header:**

```rust
//! There are no foreign keys, on purpose (see PLAN.md, "Integrity rules"). ...
//! `PRAGMA foreign_keys` is never turned on. Do not run `DELETE` anywhere else.
```

**Key constant:**

```rust
pub mod key {
    /// Gmail `historyId`: the point incremental sync continues from.
    pub const HISTORY_ID: &str = "history_id";      // <- the sync_state key used by sync.rs
    pub const INBOX_TOTAL: &str = "inbox_total";            // <- last known Gmail Inbox size
    pub const INBOX_TOTAL_AT: &str = "inbox_total_at";      // <- when it was read (epoch seconds)
    pub const NEEDS_LOGIN: &str = "needs_login";            // <- "1" once Google rejected the sign-in
}
```

**Schema** (`SCHEMA_V1`):

```sql
CREATE TABLE accounts (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL         -- seconds since the Unix epoch
);

CREATE TABLE labels (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL,        -- no REFERENCES: enforced in code
    remote_id TEXT NOT NULL,            -- Gmail's id: INBOX, Label_12, ...
    name TEXT NOT NULL,
    role TEXT,                          -- inbox, sent, trash, spam, drafts, or NULL
    UNIQUE (account_id, remote_id)
);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL,
    remote_id TEXT NOT NULL,            -- Gmail message id
    thread_id TEXT NOT NULL,
    subject TEXT, from_name TEXT, from_addr TEXT,
    to_addrs TEXT, cc_addrs TEXT, bcc_addrs TEXT,    -- raw header values
    date INTEGER NOT NULL,              -- ms since the Unix epoch
    snippet TEXT,
    is_read INTEGER NOT NULL,
    is_starred INTEGER NOT NULL,
    UNIQUE (account_id, remote_id)
);
CREATE INDEX messages_by_date ON messages (account_id, date DESC);
CREATE INDEX messages_by_thread ON messages (account_id, thread_id);

CREATE TABLE message_labels (           -- many-to-many link
    message_id INTEGER NOT NULL,
    label_id INTEGER NOT NULL,
    PRIMARY KEY (message_id, label_id)
);
CREATE INDEX message_labels_by_label ON message_labels (label_id, message_id);

CREATE TABLE sync_state (               -- per-account key/value progress
    account_id INTEGER NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (account_id, key)
);
```

(Shown condensed: the source writes `subject`, `from_name`, ... one per line.)

```rust
/// Schema version 2: an index for lists that span accounts (the unified view sorts by date only).
const SCHEMA_V2: &str = "CREATE INDEX messages_by_date_all ON messages (date DESC, id DESC);";

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![M::up(SCHEMA_V1), M::up(SCHEMA_V2)])   // <- later changes: add another M::up(...). Never edit V1 or V2.
}
```

**The `Db` handle and connection setup:**

```rust
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);           // <- cloneable handle to ONE shared connection

impl Db {
    pub fn open(path: &Path) -> Result<Self, Box<dyn Error>> {
        Self::init(Connection::open(path)?)      // <- open or create the file
    }

    fn init(mut conn: Connection) -> Result<Self, Box<dyn Error>> {
        conn.pragma_update(None, "foreign_keys", "OFF")?;     // <- bundled SQLite defaults to ON
        conn.pragma_update(None, "synchronous", "NORMAL")?;   // <- safe with WAL, fewer fsyncs
        conn.pragma_update(None, "busy_timeout", 5000)?;      // <- wait up to 5 s on a locked DB
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;   // <- readers do not block the writer
        migrations().to_latest(&mut conn)?;                   // <- apply pending migrations (PRAGMA user_version)
        Ok(Self(Arc::new(Mutex::new(conn))))
    }
```

**`Db::run`: how every command touches SQLite:**

```rust
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let conn = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {         // <- run on a thread where blocking is OK
            // A poisoned lock only means an earlier closure panicked. SQLite rolled that transaction back.
            f(&mut conn.lock().unwrap_or_else(PoisonError::into_inner))   // <- lock, run closure
        })
        .await
        .expect("database task panicked")
    }
```

Usage pattern seen all over `mod.rs` and `sync.rs`: `db.run(move |c| db::some_function(c, ...)).await?`. The closure gets the connection `c`.

**Plain data types:**

```rust
pub struct Account { pub id: i64, pub email: String }
pub struct NewLabel { pub remote_id: String, pub name: String, pub role: Option<String> }

/// A message header row as the provider reports it. `label_ids` are provider ids, not local ids.
pub struct NewMessage {
    pub remote_id: String, pub thread_id: String,
    pub subject: Option<String>, pub from_name: Option<String>, pub from_addr: Option<String>,
    pub to_addrs: Option<String>, pub cc_addrs: Option<String>, pub bcc_addrs: Option<String>,
    pub date: i64, pub snippet: String, pub is_read: bool, pub is_starred: bool,
    pub label_ids: Vec<String>,                  // <- Gmail ids like "INBOX"; mapped to local ids on insert
}
```

(Shown condensed.)

**`Membership` (what is "in a folder"):**

```rust
pub enum Membership<'a> {
    HasLabel(&'a str),               // <- carries this label
    HasNoneOf(&'a [&'a str]),        // <- carries none of these (Archive)
}

impl Membership<'_> {
    pub fn matches(&self, labels: &[String]) -> bool {         // <- same rule, in Rust, for a message in memory
        match self {
            Membership::HasLabel(label) => labels.iter().any(|l| l == label),
            Membership::HasNoneOf(excluded) => !labels.iter().any(|l| excluded.contains(&l.as_str())),
        }
    }

    /// `account: None` spans all accounts (the unified view).
    fn filter(&self, account: Option<i64>) -> (String, Vec<Value>) {   // <- same rule, as SQL
        // with Some(id):  m.account_id = ?1 AND [NOT ]EXISTS (
        //                   SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id
        //                   WHERE ml.message_id = m.id AND l.remote_id IN (?2, ?3, ...))
        // with None:      the same without the account condition; labels start at ?1
        // ...
    }
}
```

**Accounts:**

```rust
pub fn upsert_account(conn: &Connection, provider: &str, email: &str) -> rusqlite::Result<i64> {
    let email = email.to_lowercase();                                      // <- Me@x.com and me@x.com are one account
    conn.query_row(
        "INSERT INTO accounts (provider, email, created_at) VALUES (?1, ?2, unixepoch())
         ON CONFLICT (email) DO UPDATE SET provider = excluded.provider   -- <- same email: no duplicate row
         RETURNING id",                                                     // <- give back the id either way
        params![provider, email],
        |r| r.get(0),
    )
}

pub fn list_accounts(conn: &Connection) -> rusqlite::Result<Vec<Account>> {
    let mut stmt = conn.prepare("SELECT id, email FROM accounts ORDER BY id")?;   // <- oldest first
    stmt.query_map([], |r| Ok(Account { id: r.get(0)?, email: r.get(1)? }))?.collect()
}

pub fn get_account(conn: &Connection, account_id: i64) -> rusqlite::Result<Option<Account>> {
    conn.query_row("SELECT id, email FROM accounts WHERE id = ?1", [account_id], |r| { ... }).optional()
    //                                                                               ^ no row → Ok(None)
}
```

```rust
pub fn delete_account(conn: &mut Connection, account_id: i64) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;                                  // <- all or nothing
    tx.execute(
        "DELETE FROM message_labels WHERE message_id IN (SELECT id FROM messages WHERE account_id = ?1)",
        [account_id],
    )?;                                                            // <- children first
    for table in ["messages", "labels", "sync_state"] {
        tx.execute(&format!("DELETE FROM {table} WHERE account_id = ?1"), [account_id])?;
    }
    tx.execute("DELETE FROM accounts WHERE id = ?1", [account_id])?;   // <- parent last
    tx.commit()
}

fn ensure_account(tx: &Transaction, account_id: i64) -> rusqlite::Result<()> {
    tx.query_row("SELECT 1 FROM accounts WHERE id = ?1", [account_id], |_| Ok(()))
    // ^ replaces the foreign key check: errors with QueryReturnedNoRows if the account is missing
}
```

**Labels:**

```rust
pub fn sync_labels(conn: &mut Connection, account_id: i64, labels: &[NewLabel]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    ensure_account(&tx, account_id)?;
    for l in labels {
        tx.execute(
            "INSERT INTO labels (account_id, remote_id, name, role) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (account_id, remote_id) DO UPDATE SET name = excluded.name, role = excluded.role",
            params![account_id, l.remote_id, l.name, l.role],
        )?;                                                         // <- upsert every label Gmail reports
    }
    let keep: HashSet<&str> = labels.iter().map(|l| l.remote_id.as_str()).collect();
    let gone: Vec<String> = { /* SELECT stored remote_ids not in `keep` */ };
    delete_labels(&tx, account_id, &gone)?;                         // <- drop labels Gmail no longer has
    tx.commit()
}
```

`delete_labels` removes each label's `message_labels` rows first, then the label.

**Messages: `upsert_messages` (the main write):**

```rust
pub fn upsert_messages(conn: &mut Connection, account_id: i64, messages: &[NewMessage]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    ensure_account(&tx, account_id)?;
    let label_ids: HashMap<String, i64> = { /* SELECT remote_id, id FROM labels ... */ };   // <- "INBOX" → local id
    for m in messages {
        let message_id: i64 = tx.query_row(
            "INSERT INTO messages (...) VALUES (?1, ... ?13)
             ON CONFLICT (account_id, remote_id) DO UPDATE SET
                thread_id = excluded.thread_id, subject = excluded.subject, ...
             RETURNING id",                          // <- insert OR update, and get the local id
            params![...],
            |r| r.get(0),
        )?;
        tx.execute("DELETE FROM message_labels WHERE message_id = ?1", [message_id])?;   // <- replace links wholesale
        for remote_label in &m.label_ids {
            match label_ids.get(remote_label) {
                Some(label_id) => {
                    tx.execute(
                        "INSERT OR IGNORE INTO message_labels (message_id, label_id) VALUES (?1, ?2)",
                        [message_id, *label_id],
                    )?;
                }
                // A label created after the last label sync. The next sync picks the link up.
                None => warn!("message {} has unknown label {remote_label}, link skipped", m.remote_id),
            }
        }
    }
    tx.commit()
}
```

**Messages: deletes and lookups:**

```rust
pub fn delete_messages(conn: &mut Connection, account_id: i64, remote_ids: &[String]) -> rusqlite::Result<()> {
    if remote_ids.is_empty() { return Ok(()); }
    let tx = conn.transaction()?;
    for remote_id in remote_ids {
        tx.execute("DELETE FROM message_labels WHERE message_id IN
                      (SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2)",
                   params![account_id, remote_id])?;      // <- links first
        tx.execute("DELETE FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                   params![account_id, remote_id])?;      // <- then the message
    }
    tx.commit()
}

pub fn stored_remote_ids(conn: &Connection, account_id: i64, remote_ids: &[String]) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT 1 FROM messages WHERE account_id = ?1 AND remote_id = ?2")?;
    let mut found = HashSet::new();
    for id in remote_ids {
        if stmt.exists(params![account_id, id])? { found.insert(id.clone()); }   // <- which ids we already have
    }
    Ok(found)
}
```

Others:
- `all_remote_ids(conn, account_id)`: every stored id (used by `repair`).
- `folder_remote_ids(conn, account_id, &Membership)`: ids in a folder (`SELECT m.remote_id FROM messages m WHERE {filter}`).
- `count_folder(...)`: same with `count(*)`.
- `count_messages(conn, account_id)`: total.

```rust
pub fn sweep_orphans(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM message_labels
         WHERE message_id NOT IN (SELECT id FROM messages) OR label_id NOT IN (SELECT id FROM labels)",
        [],
    )                                                  // <- returns rows removed; above 0 means a bug
}
```

**sync_state helpers:**

```rust
pub fn get_state(conn: &Connection, account_id: i64, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM sync_state WHERE account_id = ?1 AND key = ?2",
                   params![account_id, key], |r| r.get(0)).optional()     // <- None if no row
}

pub fn set_state(conn: &Connection, account_id: i64, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sync_state (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id, key) DO UPDATE SET value = excluded.value",    // <- upsert
        params![account_id, key, value],
    )?;
    Ok(())
}
```

`delete_state` is a plain `DELETE ... WHERE account_id = ?1 AND key = ?2`.

### 9.4 `gmail/mod.rs`

Module declarations:

```rust
pub mod api;  pub mod config;  pub mod folder;  pub mod oauth;
mod rate_limit;                      // <- private
pub mod secrets;
pub mod session;                     // <- Sessions, AccountLocks, LoginLock
pub mod sync;
#[cfg(test)] mod test_support;       // <- only compiled for tests

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);   // <- 5 minutes to finish browser sign-in
```

The error type, now with kinds:

```rust
#[derive(Debug)]
pub enum Error {
    NeedsLogin,          // <- refresh token rejected or missing: sign in again
    NotFound,            // <- Gmail answered 404
    Offline,             // <- connect failure or timeout
    WrongAccount { expected: String, got: String },   // <- "Sign in again" finished with another account
    Busy,                // <- a sync or sign-out already runs for this account
    BadRequest,          // <- Gmail 400 (internal)
    InvalidPageToken,    // <- 400 on a request with a page token (internal)
    Other(String),       // <- everything else, with a message
}

impl Error {
    pub fn kind(&self) -> &'static str {        // <- what the UI branches on
        match self {
            Error::NeedsLogin => "needs_login", Error::NotFound => "not_found",
            Error::Offline => "offline", Error::Busy => "busy",
            Error::NeedsScope => "needs_scope",
            Error::WrongAccount { .. } => "wrong_account",
            Error::BadRequest | Error::InvalidPageToken | Error::Other(_) => "other",
        }
    }
}

/// Tauri commands send errors to the UI as `{ kind, message }`.
impl Serialize for Error {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("Error", 2)?;
        s.serialize_field("kind", self.kind())?;
        s.serialize_field("message", &self.to_string())?;
        s.end()
    }
}
```

Automatic conversions, so `?` works on foreign errors. Network failures that mean "no connection" become `Offline`:

```rust
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // A failed connection (no route, DNS failure, refused) or a timeout: treat as offline.
        if e.is_connect() || e.is_timeout() {
            return Error::Offline;
        }
        Error::Other(format!("network error: {}", e.without_url()))   // <- strips the URL so tokens never leak
    }
}
// Same idea: From<tauri::Error>, From<std::io::Error>, From<rusqlite::Error> ("database error: ...")
```

What the UI receives:

```rust
#[derive(Serialize)] #[serde(rename_all = "snake_case")]
pub enum AuthState { Ok, NeedsLogin, KeystoreUnavailable }

#[derive(Serialize)]
pub struct AccountView {
    id: i64, email: String, auth: AuthState,
    inbox_total: Option<u64>,          // <- last known, from sync_state
    inbox_total_at: Option<i64>,       // <- seconds since the Unix epoch
    folders: Vec<FolderInfo>,
}

#[derive(Serialize)]
pub struct SyncReport {                // <- one per account in a sync
    account_id: i64, ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")] error: Option<Error>,
    folders: Vec<FolderInfo>,          // <- current counts, also after a failure
}

#[derive(Serialize)]
pub struct FolderInfo { id: String, name: String, synced: bool, stored: i64 }
```

Helpers:

```rust
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);   // <- a connect that never completes → Offline after 10 s
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);   // <- a whole request, including the response

fn http() -> Result<reqwest::Client, Error> { client(CONNECT_TIMEOUT) }

fn client(connect_timeout: Duration) -> Result<reqwest::Client, Error> {   // <- the parameter lets a test use 300 ms
    Ok(reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("patra/", env!("CARGO_PKG_VERSION"))).build()?)
}

/// Keystore calls block (D-Bus, and possibly an unlock prompt), so keep them off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    tauri::async_runtime::spawn_blocking(f).await
        .map_err(|e| Error::Other(format!("background task failed: {e}")))?
}

async fn require_account(db: &Db, account_id: i64) -> Result<Account, Error> {
    db.run(move |c| db::get_account(c, account_id)).await?
        .ok_or_else(|| Error::Other(format!("unknown account {account_id}")))
}

async fn mark_needs_login(db: &Db, sessions: &Sessions, account_id: i64) {
    sessions.remove(account_id);                                   // <- drop the cached Api
    // then write sync_state needs_login = "1" (a failure is only logged)
}

async fn record_inbox_total(db: &Db, api: &Api, account_id: i64) -> Result<(), Error> {
    let total = api.label_total("INBOX").await?;                   // <- GET labels/INBOX
    // then write sync_state inbox_total and inbox_total_at (now)
}
```

`open_browser`, `config_dir`, `folder_infos`, `account_view`, `open_session` and the six commands are shown in sections 5 to 8.

Tests at the bottom: errors serialize as `{kind, message}`; `account_view` works with no network.

### 9.5 `gmail/config.rs`

```rust
const FILE_NAME: &str = "google_client.json";

/// Intentionally no `Debug`: it holds the client secret.
#[derive(Deserialize)]
pub struct ClientConfig {
    pub client_id: String,
    pub client_secret: String,
    pub auth_uri: String,     // <- Google's authorize URL
    pub token_uri: String,    // <- Google's token URL
}

#[derive(Deserialize)]
struct File { installed: Option<ClientConfig> }   // <- Desktop-app JSON nests everything under "installed"

fn parse(json: &str) -> Result<ClientConfig, Error> {
    let file: File = serde_json::from_str(json)
        .map_err(|e| Error::Other(format!("{FILE_NAME} is not valid JSON: {e}")))?;
    file.installed.ok_or_else(|| Error::Other(format!(
        "{FILE_NAME} has no \"installed\" section. Create an OAuth client of type \"Desktop app\"."
    )))                        // <- a "web" client would fail here with a clear message
}

pub fn load(config_dir: &Path) -> Result<ClientConfig, Error> {
    let path = config_dir.join(FILE_NAME);
    let json = std::fs::read_to_string(&path)
        .map_err(|e| Error::Other(format!("cannot read {}: {e}", path.display())))?;
    parse(&json)
}
```

### 9.6 `gmail/secrets.rs`

```rust
const SERVICE: &str = "dev.patra.app";

#[derive(Serialize, Deserialize)]
pub struct Stored { pub email: String, pub refresh_token: String }   // <- saved as one JSON string

#[cfg(target_os = "linux")]
pub fn init() -> Result<(), Error> {
    let store = dbus_secret_service_keyring_store::Store::new()
        .map_err(|e| Error::Other(format!("cannot open the Secret Service keystore: {e}")))?;
    keyring_core::set_default_store(store);       // <- all Entry::new calls now use this store
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn init() -> Result<(), Error> {
    Err(Error::Other("secure token storage is not implemented on this platform yet".into()))
}

fn entry(account_id: i64) -> Result<keyring_core::Entry, Error> {
    keyring_core::Entry::new(SERVICE, &format!("gmail:{account_id}")).map_err(keystore)
    //                       ^ service     ^ user name, e.g. "gmail:1"
}

pub fn load(account_id: i64) -> Result<Option<Stored>, Error> {
    match entry(account_id)?.get_password() {
        Ok(json) => serde_json::from_str(&json).map(Some)
            .map_err(|e| Error::Other(format!("stored credentials are corrupt: {e}"))),
        Err(keyring_core::Error::NoEntry) => Ok(None),     // <- not an error: just not signed in
        Err(e) => Err(keystore(e)),
    }
}

pub fn save(account_id: i64, stored: &Stored) -> Result<(), Error> { /* to JSON, set_password */ }

pub fn clear(account_id: i64) -> Result<(), Error> {
    match entry(account_id)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),   // <- already gone counts as success
        Err(e) => Err(keystore(e)),
    }
}
```

### 9.7 `gmail/oauth.rs`

Random values and PKCE:

```rust
const SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";   // <- read and change labels (ADR-038)

fn random_b64(bytes: usize) -> Result<String, Error> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(...)?;           // <- OS random bytes
    Ok(URL_SAFE_NO_PAD.encode(buf))                    // <- URL-safe base64 text
}

pub fn new_state() -> Result<String, Error> { random_b64(16) }

fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))   // <- challenge = base64url(sha256(verifier))
}

impl Pkce {
    pub fn new() -> Result<Self, Error> {
        let verifier = random_b64(32)?;                // <- 43 chars, inside RFC 7636's 43..=128
        let challenge = challenge_for(&verifier);
        Ok(Self { verifier, challenge })
    }
}
```

The sign-in URL:

```rust
pub fn auth_url(cfg: &ClientConfig, redirect_uri: &str, state: &str, challenge: &str) -> Result<String, Error> {
    let mut url = url::Url::parse(&cfg.auth_uri).map_err(...)?;
    url.query_pairs_mut()
        .append_pair("client_id", &cfg.client_id)
        .append_pair("redirect_uri", redirect_uri)         // <- http://127.0.0.1:<port>
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("state", state)                       // <- anti-forgery
        .append_pair("code_challenge", challenge)          // <- PKCE
        .append_pair("code_challenge_method", "S256")
        // offline + consent: make Google return a refresh token every time.
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    Ok(url.into())
}
```

Parsing the browser's callback request line:

```rust
enum Callback {
    Code { code: String, state: String },   // <- success
    Denied(String),                         // <- user clicked cancel (?error=...)
    Other,                                  // <- favicon, garbage, wrong method
}

fn parse_request_line(line: &str) -> Callback {
    let mut parts = line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else { return Callback::Other; };   // <- "GET /?code=.. HTTP/1.1"
    let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else { return Callback::Other; };
    if url.path() != "/" { return Callback::Other; }       // <- ignores /favicon.ico
    // read code, state, error from the query string ...
    match (error, code, state) {
        (Some(e), _, _) => Callback::Denied(e),            // <- error wins
        (None, Some(code), Some(state)) => Callback::Code { code, state },
        _ => Callback::Other,
    }
}
```

The loopback server loop:

```rust
pub async fn wait_for_code(listener: &TcpListener, expected_state: &str) -> Result<String, Error> {
    loop {
        let (mut sock, _) = listener.accept().await?;                  // <- wait for the browser
        let Some(line) = read_request_line(&mut sock).await else { continue; };   // <- first line only, 5 s timeout
        match parse_request_line(&line) {
            Callback::Code { code, state } if state == expected_state => {
                respond(sock, "200 OK", &format!("{PAGE}Signed in. You can close this tab.</p>")).await;
                return Ok(code);                                       // <- done
            }
            Callback::Code { .. } => {                                 // <- state differs
                respond(sock, "400 Bad Request", &format!("{PAGE}Sign-in failed: state mismatch.</p>")).await;
                return Err(Error::Other("state mismatch in OAuth redirect".into()));
            }
            Callback::Denied(reason) => { /* reply "cancelled", return Err */ }
            Callback::Other => respond(sock, "404 Not Found", "").await,   // <- keep waiting
        }
    }
}
```

Token calls:

```rust
async fn post_token(http: &reqwest::Client, cfg: &ClientConfig, params: &[(&str, &str)]) -> Result<TokenResponse, Error> {
    let resp = http.post(&cfg.token_uri).form(params).send().await?;
    let status = resp.status();
    if status.is_success() { return Ok(resp.json().await?); }
    let body = resp.text().await.unwrap_or_default();
    match serde_json::from_str::<TokenError>(&body) {
        Ok(e) if e.error == "invalid_grant" => Err(Error::NeedsLogin),   // <- refresh token dead → sign in again
        Ok(e) => Err(Error::Other(format!("Google token endpoint: {} {}", e.error, e.error_description.unwrap_or_default()))),
        Err(_) => Err(Error::Other(format!("Google token endpoint returned {status}"))),
    }
}

pub async fn exchange_code(...) -> Result<TokenResponse, Error> {
    post_token(http, cfg, &[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", verifier),        // <- proves we started this sign-in
        ("redirect_uri", redirect_uri),
        ("client_id", &cfg.client_id),
        ("client_secret", &cfg.client_secret),
    ]).await
}

pub async fn refresh_access_token(...) -> Result<String, Error> {
    Ok(post_token(http, cfg, &[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", &cfg.client_id),
        ("client_secret", &cfg.client_secret),
    ]).await?.access_token)                 // <- only the short-lived access token is returned
}

pub async fn revoke(http: &reqwest::Client, refresh_token: &str) {
    let _ = http.post(REVOKE_URL).form(&[("token", refresh_token)]).send().await;   // <- best effort
}
```

### 9.8 `gmail/api.rs`

Constants and types:

```rust
#[cfg(not(test))]
const BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
#[cfg(test)]
const BASE: &str = "http://gmail.invalid/gmail/v1/users/me";   // <- tests cannot reach Google by accident

const PAGE_SIZE: &str = "500";          // <- Gmail's max for list calls
const CONCURRENCY: usize = 4;           // <- messages.get calls in flight at once
const HEADERS: [&str; 5] = ["From", "To", "Cc", "Bcc", "Subject"];   // <- only these headers are requested
const MESSAGE_FIELDS: &str = "id,threadId,labelIds,snippet,internalDate,payload/headers";   // <- trims the response

pub struct Api {
    base: String,                       // <- BASE, or the fake server in tests
    http: reqwest::Client,
    cfg: ClientConfig,
    refresh_token: String,
    access_token: Mutex<String>,        // <- replaced when refreshed
    pacing: Mutex<Pacing>,              // <- shared pacer (quota is per user); lives as long as the cached session
    concurrency: usize,                 // <- messages.get calls in flight (CONCURRENCY outside tests)
}
```

Creating a client:

```rust
pub async fn connect(http: reqwest::Client, cfg: ClientConfig, refresh_token: String) -> Result<Self, Error> {
    let access_token = oauth::refresh_access_token(&http, &cfg, &refresh_token).await?;   // <- NeedsLogin if rejected
    Ok(Self::new(http, cfg, refresh_token, access_token))
}
```

Pacing helpers:

```rust
async fn pace(&self) {
    let start_at = self.pacing().reserve();           // <- claim the next start slot
    tokio::time::sleep_until(start_at).await;         // <- wait for it
}
```

**`get`: every Gmail request goes through here:**

```rust
async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, Error> {
    let url = format!("{}/{path}", self.base);
    let mut retries = 0;
    let mut refreshed = false;
    loop {
        self.pace().await;                            // <- respect the shared pace and any pause
        let resp = self.http.get(&url).query(query).bearer_auth(self.token()).send().await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp.json().await?);            // <- decode JSON into T
        }
        let retry_after = /* Retry-After header, seconds */;
        let body = resp.text().await.unwrap_or_default();
        match status.as_u16() {
            401 if !refreshed => { self.refresh().await?; refreshed = true; }   // <- token expired: refresh once, loop
            401 => return Err(Error::NeedsLogin),                               // <- still 401: give up
            404 => return Err(Error::NotFound),                                 // <- caller decides what it means
            400 => {                                                            // <- e.g. a stale page token
                warn!("Gmail API 400 on {path}: {}", error_message(&body));
                return Err(Error::BadRequest);
            }
            _ if rate_limit::is_rate_limited(status.as_u16(), &body) && retries < MAX_RETRIES => {
                let wait = rate_limit::backoff_delay(retries, retry_after, rate_limit::jitter());
                // Pause every request, not just this one: the quota is per user...
                let (new_pause, slower) = {
                    let mut pacing = self.pacing();
                    (pacing.hold_off(wait), pacing.slow_down())    // <- global pause, maybe slower pace
                };
                // ... log once per pause, not per request ...
                retries += 1;                                      // <- loop: pace() will wait out the pause
            }
            _ => {
                warn!("Gmail API {status} on {path}: {}", error_message(&body));
                return Err(Error::Other(format!(
                    "Gmail API returned {status} for {path}. Is the Gmail API enabled in your Google Cloud project?"
                )));
            }
        }
    }
}
```

Simple endpoints built on `get`:

```rust
pub async fn profile(&self) -> Result<Profile, Error> {
    self.get("profile", &[]).await                       // <- GET /profile → email + historyId
}

pub async fn label_total(&self, label_id: &str) -> Result<u64, Error> {
    // GET /labels/{id} → messagesTotal
}

pub async fn labels(&self) -> Result<Vec<NewLabel>, Error> {
    let list: List = self.get("labels", &[]).await?;
    Ok(list.labels.into_iter().map(|l| NewLabel {
        role: role_for(&l.id),                            // <- INBOX → "inbox", etc.
        remote_id: l.id,
        name: l.name,
    }).collect())
}
```

Listing a folder:

```rust
// A 400 on a request that carries a page token becomes Error::InvalidPageToken (sync restarts from page one).
pub async fn list_message_ids(&self, folder: &Folder, page_token: Option<&str>) -> Result<IdPage, Error> {
    let mut query = vec![("maxResults", PAGE_SIZE)];
    match folder {
        Folder::Label(id) => {
            query.push(("labelIds", id));                       // <- list by label
            if id == "SPAM" || id == "TRASH" {
                query.push(("includeSpamTrash", "true"));       // <- Gmail hides these unless asked
            }
        }
        Folder::Archive => query.push(("q", ARCHIVE_QUERY)),    // <- Archive is a search
    }
    query.extend(page_token.map(|t| ("pageToken", t)));
    let list: List = self.get("messages", &query).await?;
    Ok(IdPage { ids: list.messages.into_iter().map(|m| m.id).collect(), next_page_token: list.next_page_token })
}
```

History:

```rust
// inside Api::history
let mut query = vec![("startHistoryId", start_history_id), ("maxResults", PAGE_SIZE)];
query.extend(page_token.map(|t| ("pageToken", t)));
let list: List = self.get("history", &query).await?;     // <- 404 here means "history expired"

let (mut changed, mut deleted) = (Vec::new(), Vec::new());
for r in list.history {
    let touched = [r.messages_added, r.labels_added, r.labels_removed].into_iter().flatten();
    changed.extend(touched.map(|c| Changed { id: c.message.id, label_ids: c.message.label_ids }));
    deleted.extend(r.messages_deleted.into_iter().map(|c| c.message.id));
}
```

Fetching headers (the one function to change if batching is added later):

```rust
pub async fn fetch_metadata(&self, ids: &[String]) -> Fetched {          // <- never fails as a whole
    let mut query: Vec<(&str, &str)> = vec![("format", "metadata"), ("fields", MESSAGE_FIELDS)];
    query.extend(HEADERS.iter().map(|h| ("metadataHeaders", *h)));   // <- repeated param, one per header
    let query = &query;

    let mut results = stream::iter(ids.to_vec())
        .map(|id| self.fetch_one(id, query))             // <- one GET /messages/{id} per id
        .buffer_unordered(self.concurrency);             // <- 4 at a time, any order

    let mut fetched = Fetched { found: Vec::with_capacity(ids.len()), missing: Vec::new(), error: None };
    while let Some((id, result)) = results.next().await {
        match result {
            Ok(wire) => match wire.into_new_message() {                 // <- Gmail JSON → db type
                Ok(message) => fetched.found.push(message),
                Err(e) => warn!("skipping message {id}: {e}"),          // <- one bad message is skipped, not fatal
            },
            Err(Error::NotFound) => fetched.missing.push(id),           // <- deleted since listing
            Err(e) => { fetched.error = Some(e); break; }               // <- stop, but keep what we have
        }
    }
    fetched
}
```

Converting Gmail JSON to the DB type:

```rust
fn into_new_message(self) -> Result<NewMessage, Error> {
    let date = self.internal_date.parse()
        .map_err(|_| Error::Other(format!("message {} has a bad internalDate", self.id)))?;   // <- ms epoch, string → i64
    let (from_name, from_addr) = self.header("From").map_or((None, None), |raw| parse_address(&raw));
    Ok(NewMessage {
        subject: self.header("Subject"),
        from_name, from_addr,
        to_addrs: self.header("To"),
        cc_addrs: self.header("Cc"),
        bcc_addrs: self.header("Bcc"),
        date,
        snippet: self.snippet,
        is_read: !self.label_ids.iter().any(|l| l == "UNREAD"),      // <- read = no UNREAD label
        is_starred: self.label_ids.iter().any(|l| l == "STARRED"),
        label_ids: self.label_ids,
        remote_id: self.id,
        thread_id: self.thread_id,
    })
}
```

Address parser and role map:

```rust
fn parse_address(raw: &str) -> (Option<String>, Option<String>) {
    let (name, addr) = match (raw.rfind('<'), raw.rfind('>')) {
        (Some(open), Some(close)) if open < close => (
            raw[..open].trim().trim_matches('"').trim(),     // <- text before <...> is the name
            raw[open + 1..close].trim(),                     // <- inside <...> is the address
        ),
        _ => ("", raw.trim()),                               // <- bare address
    };
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
    (non_empty(name), non_empty(addr))
}

fn role_for(label_id: &str) -> Option<String> {
    let role = match label_id {
        "INBOX" => "inbox", "SENT" => "sent", "TRASH" => "trash", "SPAM" => "spam", "DRAFT" => "drafts",
        _ => return None,                                    // <- user labels have no role
    };
    Some(role.to_string())
}
```

### 9.9 `gmail/rate_limit.rs`

Constants:

```rust
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(200);   // <- start: 5 requests/second
const MAX_REQUEST_INTERVAL: Duration = Duration::from_secs(1);       // <- slowest: 1 request/second
const SLOW_DOWN_COOLDOWN: Duration = Duration::from_secs(60);        // <- slow down at most once a minute
pub const MAX_RETRIES: u32 = 8;                                      // <- ~5 minutes of waiting in total
const MAX_BACKOFF: Duration = Duration::from_secs(60);
```

The pacer:

```rust
pub struct Pacing {
    next_start: Instant,              // <- earliest time the next request may start
    interval: Duration,               // <- gap between starts; only grows
    last_slow_down: Option<Instant>,
    paused_until: Instant,            // <- global pause after a rate-limit response
}

pub fn reserve(&mut self) -> Instant {
    let at = self.next_start.max(Instant::now());
    self.next_start = at + self.interval;       // <- next caller gets the slot after this one
    at
}

pub fn hold_off(&mut self, wait: Duration) -> bool {
    let now = Instant::now();
    let new_pause = self.paused_until <= now;                        // <- is this the first failure of this pause?
    self.paused_until = self.paused_until.max(now + wait);
    self.next_start = self.next_start.max(self.paused_until);        // <- nothing starts before the pause ends
    new_pause
}

pub fn slow_down(&mut self) -> Option<Duration> {
    let cooling_down = self.last_slow_down.is_some_and(|t| t.elapsed() < SLOW_DOWN_COOLDOWN);
    if cooling_down || self.interval >= MAX_REQUEST_INTERVAL { return None; }
    self.interval = (self.interval * 3 / 2).min(MAX_REQUEST_INTERVAL);   // <- 200 → 300 → 450 → 675 → 1000 ms
    self.last_slow_down = Some(Instant::now());
    Some(self.interval)
}
```

Detection and backoff:

```rust
pub fn is_rate_limited(status: u16, body: &str) -> bool {
    status == 429
        || (status == 403 && (body.contains("rateLimitExceeded") || body.contains("userRateLimitExceeded")))
}

pub fn backoff_delay(retry: u32, retry_after: Option<Duration>, jitter: f64) -> Duration {
    if let Some(wait) = retry_after { return wait; }                        // <- server's word wins
    let ceiling = Duration::from_secs(4 << retry.min(4)).min(MAX_BACKOFF);  // <- 4, 8, 16, 32, 60 s
    ceiling.mul_f64(0.5 + jitter / 2.0)                                     // <- randomised to 50 to 100%
}
```

### 9.10 `gmail/folder.rs`

```rust
const ARCHIVE_ID: &str = "ARCHIVE";
pub const ARCHIVE_QUERY: &str = "-in:inbox -in:sent -in:drafts";             // <- what Gmail lists for Archive
const NOT_ARCHIVED: [&str; 5] = ["INBOX", "SENT", "DRAFT", "SPAM", "TRASH"];  // <- local rule for Archive

pub enum Folder {
    Label(String),     // <- messages carrying this Gmail label id
    Archive,           // <- messages in none of the mailbox views
}

pub fn defaults() -> Vec<Folder> {                       // <- the six folders in the dropdown, in order
    let label = |id: &str| Folder::Label(id.into());
    vec![Folder::inbox(), Folder::Archive, label("SENT"), label("DRAFT"), label("SPAM"), label("TRASH")]
}

pub fn parse(id: &str) -> Result<Self, Error> {          // <- UI string → Folder; unknown ids rejected
    Self::defaults().into_iter().find(|f| f.id() == id)
        .ok_or_else(|| Error::Other(format!("unknown folder {id}")))
}

pub fn membership(&self) -> Membership<'_> {             // <- local DB rule for this folder
    match self {
        Folder::Label(id) => Membership::HasLabel(id),
        Folder::Archive => Membership::HasNoneOf(&NOT_ARCHIVED),
    }
}

pub fn state_key(&self) -> String      { format!("folder:{}:state", self.id()) }        // <- sync_state key
pub fn page_token_key(&self) -> String { format!("folder:{}:page_token", self.id()) }   // <- sync_state key
```

Two places consume `Folder`: `api.rs` (what to ask Gmail for) and `db.rs` via `membership()` (what is stored locally).

### 9.11 `gmail/sync.rs`

Shown in section 7. Constants at the top:

```rust
const BATCH_SIZE: usize = 100;                 // <- messages per DB transaction
const STATE_IN_PROGRESS: &str = "in_progress";
const STATE_DONE: &str = "done";
```

Two small helpers at the bottom:

```rust
async fn folder_state(db: &Db, account_id: i64, folder: &Folder) -> Result<Option<String>, Error> {
    let key = folder.state_key();
    Ok(db.run(move |c| db::get_state(c, account_id, &key)).await?)   // <- None / in_progress / done
}

fn sweep_orphans(conn: &Connection) -> rusqlite::Result<()> {
    let orphans = db::sweep_orphans(conn)?;
    if orphans > 0 {
        warn!("removed {orphans} orphaned message_labels rows: a delete path skipped its cleanup");
    }
    Ok(())
}
```

Changes since the single-account version (code in section 7):
- `sync_folder`: recovers from a rejected saved page token (`InvalidPageToken`): delete the token, restart from page one, once (KI-07).
- `store_batches`: stores the messages `fetch_metadata` returned even when it also returned an error, then returns the error (KI-08).
- `incremental`: returns the fetch error before writing anything, so `history_id` does not move.
- `incremental`: the spam/trash gate is the helper `folder_requested(db, account_id, label)`: true once the folder's sync was *started* (`in_progress` or `done`), because dropping a half-synced folder's stored message would lose it for good (ADR-033).
- Tests added: rejected token restarts the listing; a failed fetch keeps earlier messages; two accounts sync in parallel into one DB.

### 9.12 `gmail/test_support.rs` (tests only)

```rust
pub async fn serve(handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();    // <- local fake Gmail
    // for each connection: read the request line, record the target in `requests`,
    // call handler(target) → (status, body), write an HTTP response with `Retry-After: 0`
}

pub fn api(server: &Server) -> Api {
    Api::new(reqwest::Client::new(), config(server), "refresh".into(), "access".into())
        .for_test(server.base.clone())       // <- point the client at the fake; pacing delay set to zero
}
```

A test then looks like this (from `sync.rs`): handler closure returns canned JSON per URL, the test runs `sync(...)`, then asserts on the DB and on `server.requests`.

---

### 9.13 `gmail/session.rs`

Shared state the commands use (registered with `app.manage` in `lib.rs`).

```rust
/// The connected Api of each account. Never held across an `.await`.
#[derive(Default)]
pub struct Sessions(Mutex<HashMap<i64, Arc<Api>>>);

impl Sessions {
    pub fn get(&self, account_id: i64) -> Option<Arc<Api>> { lock(&self.0).get(&account_id).cloned() }

    /// Stores `api` unless a session was stored meanwhile (two callers connecting at once).
    pub fn insert_if_absent(&self, account_id: i64, api: Arc<Api>) -> Arc<Api> {
        Arc::clone(lock(&self.0).entry(account_id).or_insert(api))
    }
    pub fn replace(&self, account_id: i64, api: Arc<Api>) { lock(&self.0).insert(account_id, api); }   // <- fresh sign-in
    pub fn remove(&self, account_id: i64) { lock(&self.0).remove(&account_id); }                      // <- sign-out / rejected
}
```

Why: an `Api` owns the request pacing. Keeping it alive between commands keeps a slowed pace until restart (KI-01).

```rust
/// One async lock per account.
#[derive(Default)]
pub struct AccountLocks(Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>);

impl AccountLocks {
    pub fn try_lock(&self, account_id: i64) -> Result<OwnedMutexGuard<()>, Error> {
        let account_lock = Arc::clone(lock(&self.0).entry(account_id).or_default());   // <- map lock released at the `;`
        account_lock.try_lock_owned().map_err(|_| Error::Busy)                         // <- fail fast, no queue
    }
}

/// Allows one browser sign-in at a time.
#[derive(Default)]
pub struct LoginLock(AsyncMutex<()>);
```

The guard from `try_lock` is held for the whole sync or sign-out. Dropping it releases the account (KI-03).

### 9.14 `mail.rs`

The read side for the UI: SQLite only.

```rust
#[derive(Serialize)]
pub struct MessagePage { pub rows: Vec<MessageRow>, pub next: Option<Cursor> }

pub async fn list_page(db: &Db, account_id: Option<i64>, folder: &Folder, cursor: Option<Cursor>, limit: i64)
    -> Result<MessagePage, Error>
{
    let limit = limit.clamp(1, MAX_LIMIT);
    let folder = folder.clone();
    // Ask for one more row than the page holds: its presence says there is a next page.
    let mut rows = db.run(move |c| {
        let membership = folder.membership();
        db::list_messages(c, account_id, &membership, cursor, limit + 1)
    }).await?;
    let next = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(|r| Cursor { date: r.date, id: r.id })     // <- the last kept row
    } else { None };
    Ok(MessagePage { rows, next })
}

#[tauri::command]
pub async fn messages_list(db: State<'_, Db>, account_id: Option<i64>, folder: String,
                           cursor: Option<Cursor>, limit: Option<i64>) -> Result<MessagePage, Error> {
    let folder = Folder::parse(&folder)?;
    list_page(&db, account_id, &folder, cursor, limit.unwrap_or(DEFAULT_LIMIT)).await
}
```

`account_id: null` from JS is `None`: the unified view.

In `db.rs` the query is (see section 9.3 additions):

```rust
pub fn list_messages(conn: &Connection, account: Option<i64>, folder: &Membership,
                     after: Option<Cursor>, limit: i64) -> rusqlite::Result<Vec<MessageRow>> {
    let (filter, mut params) = folder.filter(account);      // <- `None` drops the account condition
    let mut sql = format!("SELECT m.id, m.account_id, a.email, m.subject, ... FROM messages m
                           JOIN accounts a ON a.id = m.account_id WHERE {filter}");
    if let Some(c) = after {                                // <- keyset paging: strictly after (date, id)
        let n = params.len();
        sql.push_str(&format!(" AND (m.date < ?{} OR (m.date = ?{} AND m.id < ?{}))", n + 1, n + 1, n + 2));
        params.push(Value::Integer(c.date));
        params.push(Value::Integer(c.id));
    }
    sql.push_str(&format!(" ORDER BY m.date DESC, m.id DESC LIMIT ?{}", params.len() + 1));
    params.push(Value::Integer(limit));
    // prepare, query_map into MessageRow
}
```

---

## 10. Where data lives

| What | Where (Linux) |
|---|---|
| SQLite DB | `~/.local/share/dev.patra.app/patra.db` (+ `-wal`, `-shm`) |
| Selected scope (UI) | WebView `localStorage` key `patra.scope` (`all` or an account id) |
| OAuth client JSON | `~/.config/dev.patra.app/google_client.json` |
| Refresh token | Secret Service entry: service `dev.patra.app`, user `gmail:<account_id>` |
| Logs | terminal in dev; app log dir |

`sync_state` keys per account:

| Key | Value | Meaning |
|---|---|---|
| `history_id` | Gmail historyId | where incremental sync continues |
| `folder:<ID>:state` | absent / `in_progress` / `done` | first-sync progress of that folder |
| `folder:<ID>:page_token` | page token | resume point during a first sync |
| `inbox_total` | number | last known Gmail Inbox size (shown offline) |
| `inbox_total_at` | seconds since epoch | when `inbox_total` was read |
| `needs_login` | `1` | Google rejected the sign-in; cleared by a new sign-in |

Row relations (kept by code, not by SQLite):
`accounts 1─* labels`, `accounts 1─* messages`, `messages *─* labels` via `message_labels`, `accounts 1─* sync_state`.

---

## 11. Tests

Run: `cd src-tauri && cargo test` (191 tests at the end of Phase 3). Frontend: `npm run check`, `npm test` (25), `npm run format:check` and `npm run build`.
No test calls Google. The API base URL and revoke URL point to unresolvable hosts in test builds, and tests use the local fake server in `test_support.rs`.
The frontend has unit tests only for pure helpers (`src/lib/*.test.ts`); components are checked by hand.

---

## 12. Not built yet (from ../PLAN.md)

- Done after this walkthrough was written (Phase 3): opening a message, body download, HTML sanitizing, the reading pane, the CSP. They are described in [low-level-design.md](low-level-design.md) sections 13b to 13e and 16, [data-flow.md](data-flow.md) section 10b and ADR-035 in [decisions.md](decisions.md), not line by line here. The sections above predate them.
- Done after this walkthrough was written (Phase 4): search (the index, query parser, excerpts, the search box). See [low-level-design.md](low-level-design.md) sections 13f to 13h and 16, [data-flow.md](data-flow.md) section 10c and ADR-036.
- Done after this walkthrough was written (Phase 6 part B): attachments are saved to Downloads (`downloads.rs`, `gmail/attachments.rs`, `show_folder`), pictures that mail shows with `cid:` are fetched, stored in `attachments.data` and shown (`gmail/inline.rs`, `sanitize.rs`, `mail::with_inline_images`), schema V7. See ADR-043.
- Done after this walkthrough was written (Phase 6 part A): multi-select (`lib/selection.ts`, `SelectionBar.svelte`), a 5-second hold before changes are sent and an undo toast (`undo.rs`, `lib/undoToast.ts`, `UndoToast.svelte`, `messages_act`, `message_undo`, schema V6). See ADR-042.
- Done after this walkthrough was written (Phase 5): mail actions with an offline outbox (`gmail/action.rs`, `gmail/outbox.rs`, `pending_actions`, the Starred section, `lib/actions.ts`, `lib/outbox.ts`). See [low-level-design.md](low-level-design.md) section 4b, [data-flow.md](data-flow.md) section 10d, [plans/phase-5-actions.md](plans/phase-5-actions.md) and ADR-038 to ADR-040.
- Permanent delete, selecting many messages, keyboard shortcuts for actions, compose and send.
- Android OAuth and keystore (`secrets::init` errors on non-Linux).
- Fastmail JMAP and a provider trait.
- Gmail batch endpoint for faster header fetching.
