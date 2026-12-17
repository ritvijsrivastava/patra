# Instructions for coding agents

Patra: local-first email client. Tauri (Rust, `src-tauri/`) + SvelteKit SPA (`src/`). Gmail first.

## Docs are part of the code

Design docs live in `docs/`. Start at `docs/README.md` (index plus a table of which doc covers what).

**A change is not done until the matching docs are updated in the same change.** Use the table in `docs/README.md` ("Keep the docs true"). Short form:

| You changed | Update |
|---|---|
| Schema, SQL in `db.rs` | `docs/database.md`, `docs/CHANGELOG.md` |
| A Tauri command, event, or payload | `docs/ipc-contract.md`, `docs/data-flow.md` |
| Sync, rate limits, `sync_state` keys | `docs/sync-design.md`, `docs/database.md` |
| Modules, files, dependencies | `docs/architecture.md`, `docs/low-level-design.md`, `docs/codebase-walkthrough.md` |
| Auth, keystore, logging of secrets | `docs/security.md` |
| A design choice | `docs/decisions.md` (new ADR or mark one Superseded) and `PLAN.md` |
| Tests | `docs/testing.md` |
| A bug found or fixed | `docs/known-issues.md` |

Always add one dated line to `docs/CHANGELOG.md`.

Rules for the docs:
- Never delete an ADR. Supersede it with a new one.
- Name real files, functions, and keys in backticks.
- Mark anything not verified against a real service `UNVERIFIED`.
- If code and docs disagree, fix whichever is wrong and say which in the changelog.

## Code rules (from `docs/decisions.md`)

- Accounts: never assume one account. Use `list_accounts` / `get_account(id)`, not a "first" account. Per-account state (session, lock, pacing, `sync_state`) is keyed by account id.
- Reads for the UI go through `src-tauri/src/mail.rs` (SQLite only). `gmail/` writes.
- Errors reach the UI as `{kind, message}` (`gmail::Error`). Network failures that mean "no connection" must become `Error::Offline`.
- Frontend: call Rust only through `src/lib/api.ts`. Use relative imports (`$lib` does not resolve here). Run `npm run check`.

- All SQL lives in `src-tauri/src/db.rs`. No SQL elsewhere.
- No foreign keys. Never run `DELETE` outside `delete_account`, `delete_messages`, `delete_labels` (and `sweep_orphans` for dangling links). The outbox (`pending_actions`) adds `finish_pending` and `drop_pending`, and `enqueue_actions` and `enqueue_changes` delete a row when a change cancels out. `upsert_messages`, `enqueue_actions`, `enqueue_changes` and `finish_pending` also replace or remove the label links of one message.
- Mail actions (archive, trash, star, read, spam) are local first: `mail::act_on_messages` (`messages_act`) calls `db::enqueue_actions`, and only `gmail/outbox.rs` sends them to Gmail, 5 seconds after the last change to the message (the undo hold, ADR-042). A command never calls Gmail for an action.
- Never edit `SCHEMA_V1`. Add a new `M::up(...)` migration.
- Gmail JSON stays in `gmail/api.rs`. Sync code uses `db` types.
- `gmail/sync.rs` must not import Tauri. Report progress through the `on_progress` closure.
- New commands must be added to `generate_handler!` in `src-tauri/src/lib.rs`.
- Run blocking work (SQLite, keystore) through `Db::run` / `gmail::blocking`.
- Never log tokens, the client secret, or full request URLs.
- Files from mail: write them only with `downloads::save_new_file` (cleaned names, never overwrites) and never open or run them. `attachments.data` (inline picture bytes) is read only by `db::inline_images`; other queries name their columns. Log counts and sizes of attachments, never names.

## Commands

| Task | Command |
|---|---|
| Run app | `npm run tauri dev` |
| Rust tests | `cd src-tauri && cargo test` |
| Frontend check | `npm run check` |
| Frontend tests | `npm test` |
| Rust format and lint | `cd src-tauri && cargo fmt && cargo clippy --all-targets` (no warnings) |
| Frontend format | `npm run format` (Prettier, print width 100); `npm run format:check` to verify |

Tests must never hit Google (test builds use unresolvable base URLs; use `gmail/test_support.rs`).
