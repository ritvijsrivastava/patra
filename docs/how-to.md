# How-to recipes

Step lists for common changes. Each ends with the docs you must update ([README.md](README.md#keep-the-docs-true)).

## Add a Tauri command

1. Write the function in `src-tauri/src/gmail/mod.rs` (provider work) or `src-tauri/src/mail.rs` (read-only, SQLite):
   ```rust
   #[tauri::command]
   pub async fn my_command(db: State<'_, Db>, arg: String) -> Result<MyResult, Error> { ... }
   ```
   Return type: `Result<T, Error>` with `T: Serialize`. Injected params: `AppHandle`, `State<'_, Db>`, `State<'_, Sessions>`, `State<'_, AccountLocks>`, `State<'_, LoginLock>`. Other params come from JS (camelCase key to snake_case param). An operation on one account should take `locks.try_lock(account_id)?` and get its `Api` from `open_session(&app, &sessions, &account)`.
2. Register it in `src-tauri/src/lib.rs`:
   ```rust
   .invoke_handler(tauri::generate_handler![
       gmail::accounts_list, /* ... */ gmail::my_command
   ])
   ```
3. Add a typed wrapper in `src/lib/api.ts` (`invoke<MyResult>("my_command", { arg })`) and the TypeScript type next to the others. Call it from an action in `src/lib/app.svelte.ts`, wrapped in `#run(...)` if it is a user action that should disable buttons.
4. New shared state (another `Mutex` or registry): add a type in `gmail/session.rs` (or a new module) and `app.manage(...)` it in `lib.rs`.
5. Docs: `ipc-contract.md` (commands table, types), `data-flow.md` if it is a new flow, `low-level-design.md`, `CHANGELOG.md`.

Forgot step 2: JS gets "command not found". Two commands with the same function name collide.

## Emit a new event

1. Rust: `app.emit("my-event", payload)` (needs `use tauri::Emitter`).
2. JS: add a wrapper in `src/lib/api.ts` (like `onSyncProgress`), subscribe in `app.start()`, and unsubscribe in its cleanup.
3. Docs: `ipc-contract.md` events table, `data-flow.md` events table.

## Add a migration

1. In `src-tauri/src/db.rs`, add a constant with the new SQL (for example `SCHEMA_V2`).
2. Append to `migrations()`: `Migrations::new(vec![M::up(SCHEMA_V1), M::up(SCHEMA_V2)])`. **Never edit `SCHEMA_V1`.**
3. Remember the rules: no `REFERENCES`; declare indexes by hand; add cleanup of any new child table to `delete_account` and to the relevant delete function; extend `sweep_orphans` if links can dangle.
4. Update `NewMessage` / queries as needed; keep all SQL in `db.rs`.
5. Tests: `migrations_are_valid` still passes; add a test for the new behaviour and an orphan check for new relations.
6. Docs: `database.md` (tables, ER diagram, function catalog, planned schema list), `decisions.md` if a rule changed, `CHANGELOG.md`.

## Add a mail action (Phase 5)

1. `gmail/action.rs`: add a variant to `Action` and its label change in `Action::labels()`. Add the inverse if it has one.
2. `lib/api.ts`: add the name to the `Action` type. `lib/actions.ts`: add it to `FOLDER_ACTIONS`, `LABELS` and (if the row leaves the list) `leavesList`.
3. Tests: `action.rs` (the table and the inverse pair), `actions.test.ts`. Nothing else changes: `messages_act`, the outbox and the merge rules work on label changes.
4. If it needs a Gmail endpoint other than `modify`, add it to `gmail/api.rs` and teach `outbox::send_one` and `plan_sends` about it.
5. Docs: `ipc-contract.md` (the `Action` type), `phase-5-actions.md` section 1, `CHANGELOG.md`.

## Add a folder

1. `gmail/folder.rs`: add to `Folder::defaults()` (order = UI order) and a display name in `Folder::name()`.
2. If it is a search (like Archive), add a variant to `Folder`, its `id()`, `membership()`, and a branch in `Api::list_message_ids`. If it is a plain label, only steps above are needed.
3. If its local membership rule is new, extend `db::Membership` and `filter`/`matches`.
4. Tests: `folder.rs` (ids round trip, membership), `api.rs` (list query), `sync.rs` (sync behaviour).
5. Docs: `sync-design.md` folder table, `ipc-contract.md` allowed values, `database.md` sync_state key note, `CHANGELOG.md`.

## Add a `sync_state` key

1. Build the key in one place (a method on `Folder`, or a constant in `db::key`).
2. Read/write only through `get_state` / `set_state` / `delete_state` with an `account_id`.
3. Docs: `database.md` sync_state table, `sync-design.md` if it affects crash behaviour.

## Add a Gmail endpoint

1. Add a method on `Api` that calls `self.get(path, &query)` (retry, pacing, 401 handling come free).
2. Define private wire structs inside the method or in the wire-format section. Convert to `db` types before returning.
3. Add a test with `mock::serve`.
4. Docs: `low-level-design.md` (api section), `security.md` if it needs a new scope.

## Change the rate-limit numbers

1. Edit constants in `rate_limit.rs` (and `CONCURRENCY` in `api.rs`).
2. Update tests that assume them (`backoff_doubles_and_caps`, `slowing_down...`).
3. Docs: `sync-design.md` section 5.2 table, `decisions.md` ADR-011 / ADR-012 with the evidence.

## Add a second provider (later)

1. Extract a trait from what `gmail/` exposes: profile, labels, list ids, changes since a state, fetch metadata.
2. Keep `db` neutral. Add provider keys to `sync_state` instead of new columns.
3. New `Folder`-like mapping for that provider.
4. Docs: new ADR superseding ADR-019, `architecture.md` components, `database.md` key table.

## Run and debug

| Task | Command |
|---|---|
| Run the app | `npm run tauri dev` |
| Rust tests | `cd src-tauri && cargo test` |
| Frontend check | `npm run check` (type-check), `npm test` (unit tests of the pure helpers) and `npm run build` (production build) |
| Format | `cd src-tauri && cargo fmt`; `npm run format` (Prettier, config in `.prettierrc`, ignores in `.prettierignore`: Markdown, docs, Rust, build output) |
| Lint Rust | `cd src-tauri && cargo clippy --all-targets` (keep at zero warnings) |
| Start over | delete `~/.local/share/dev.patra.app/patra.db` (recreated on start) |
| Force a repair | delete the account's `history_id` row from `sync_state` |
| Clear a stuck "sign in needed" flag | delete the account's `needs_login` row from `sync_state` (a fresh sign-in also clears it) |
| Reset the remembered scope | in the WebView devtools: `localStorage.removeItem("patra.scope")` |
| Force a full re-sync of a folder | delete its `folder:<ID>:state` and `folder:<ID>:page_token` rows |
| See sync logs | terminal output of `npm run tauri dev` (Info level), or the app log directory |
