# Patra docs

Where to look, and how to keep these files true.

Status of the code these docs describe: Gmail sign-in and sync of labels and headers into SQLite (Phase 2), the message view (Phase 3), search (Phase 4), and mail actions with an offline outbox (Phase 5, built and tested with a fake Gmail server and in Chromium; not yet run by hand against real Gmail), plus multi-account with a unified view and an offline-safe start (both run by hand against real Gmail), and Phase 3: opening a message (body downloaded on first open, stored, readable offline), HTML sanitizing, a sandboxed reading pane with images blocked until asked, and a strict CSP. Phase 3 passed automated tests (Rust, frontend helpers, a real-browser check of the iframe in Chromium) and the user ran it in the built app and reported it working. Phase 4: search (a trigram full-text index over headers and opened bodies, a search box with three sort orders and highlighted excerpts), tested by automated tests, a Chromium run of the UI, and by the user in the built app. No actions or attachment download yet.

## Index

| File | Answers | Read when |
|---|---|---|
| [architecture.md](architecture.md) | What are the parts, how do they connect, what runs where? (high-level design) | First. Orientation. |
| [decisions.md](decisions.md) | Why was it built this way? What was rejected? (decision log) | Before changing a design choice. |
| [database.md](database.md) | Tables, columns, relations, integrity rules, every query. | Touching `db.rs` or the schema. |
| [data-flow.md](data-flow.md) | What happens, step by step, for each user action? (diagrams) | Debugging a flow. |
| [sync-design.md](sync-design.md) | How does sync work, what survives a crash, how are rate limits handled? | Touching `gmail/sync.rs`, `api.rs`, `rate_limit.rs`. |
| [ipc-contract.md](ipc-contract.md) | Exact commands, events, payloads between UI and Rust. | Touching `+page.svelte` or a `#[tauri::command]`. |
| [low-level-design.md](low-level-design.md) | Per module: types, functions, invariants, errors, concurrency. | Reading or editing any Rust file. |
| [security.md](security.md) | Secrets, OAuth, what is logged, what is planned. | Touching auth, storage, or rendering. |
| [testing.md](testing.md) | How tests work, what is covered, what is not. | Adding or running tests. |
| [how-to.md](how-to.md) | Recipes: add a command, a folder, a migration, a provider. | Making a common change. |
| [known-issues.md](known-issues.md) | Gaps, quirks, and places where code and plan disagree. | Before trusting an edge case. |
| [codebase-walkthrough.md](codebase-walkthrough.md) | Code-level tour with snippets of every file. | Learning the code line by line. |
| [plans/](plans/multi-account-and-fixes.md) | Implementation plans, with an "as built" section once done (current: multi-account, unified inbox, Medium fixes). | Before starting similar work. |
| [CHANGELOG.md](CHANGELOG.md) | Dated log of doc-relevant changes. | Seeing what changed and why. |

Related files outside `docs/`:
- [`../PLAN.md`](../PLAN.md): forward-looking plan and phases. `decisions.md` records the decisions as built. When a plan decision changes, update both.
- [`../README.md`](../README.md): user-facing setup (Google credentials, running the app).
- [`../AGENTS.md`](../AGENTS.md): instructions for coding agents, including the rule to update these docs.

## Keep the docs true

A doc that is wrong is worse than no doc. Rule: **a change to code is not done until the matching docs are updated in the same commit.**

| If you change... | Update... |
|---|---|
| A table, column, index, migration, or any SQL in `db.rs` | `database.md`, `decisions.md` if it changes a rule, `CHANGELOG.md` |
| A `#[tauri::command]`, an event name, or a payload shape | `ipc-contract.md`, `data-flow.md` if the flow changes |
| Sync logic, page tokens, `sync_state` keys, rate-limit numbers | `sync-design.md`, `database.md` (sync_state table), `data-flow.md` |
| Module layout, a new file, a new dependency, threading | `architecture.md`, `low-level-design.md`, `codebase-walkthrough.md` |
| OAuth, keystore, scopes, logging of sensitive data | `security.md` |
| A design choice (new or reversed) | `decisions.md` (add or supersede an entry), and `../PLAN.md` |
| Tests added, removed, or the test setup | `testing.md` |
| A bug found, or a known limitation fixed | `known-issues.md` |
| Any of the above | `CHANGELOG.md` (one line, dated) |

Conventions:
- Every decision gets an ID (`ADR-007`). Never delete one. Mark it `Superseded by ADR-0xx` and add the new one.
- Name real files, functions, and keys in backticks, so `grep` finds them.
- Diagrams are Mermaid (render on GitHub and in most editors). Keep them small.
- Say `UNVERIFIED` when something has not been tested against a real service.
- Prefer a table over a paragraph when listing facts.
