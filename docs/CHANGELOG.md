# Docs and design changelog

One line per change that affects design, behaviour, or these docs. Newest first. Format: `YYYY-MM-DD: what changed (files, ADR/KI ids)`.

Rule: every code change that touches something described in `docs/` adds a line here. See [README.md](README.md#keep-the-docs-true).

- 2026-12-13: Phase 4 search tested by the user in the built app.
- 2026-12-13: Search revised (ADR-037): the whole typed text ranks first and messages with only some of the words are shown below the full matches (flagged partial, with a dividing line); excerpts pick the window and column that show the most words and use two windows when the words are far apart (fixes 'individual remitt' highlighting only one word). 377 Rust tests, 81 frontend tests.
- 2026-12-13: Phase 4 step 7: docs swept. ADR-036 (trigram index, supersedes the PLAN.md tokenizer line), security notes, known issues KI-22 and KI-23, README, PLAN, architecture. Phase 4 complete pending a manual test of the built app.
- 2026-12-13: Phase 4 step 6: search UI. SearchBox (300 ms debounce, Enter, Escape, sort select, / and Ctrl+K), excerpt marks, status lines, folder select disabled while searching; 41 new frontend tests (npm test 80) and a Chromium run of the real components (30 checks).
- 2026-12-13: Phase 4 step 5: db::search_messages and search_coverage (three orders, keyset and offset paging, 500 cap), search_page and the messages_search command. 337 Rust tests plus a 20,000-message check (27 to 140 ms per search, debug build).
- 2026-12-13: Phase 4 step 4: src-tauri/src/excerpt.rs (excerpt with marked matches, folding with position mapping), 23 tests. Not wired to a command yet.
- 2026-12-13: Phase 4 step 3: src-tauri/src/search_query.rs (parse the typed text, build a safe FTS5 query, report ignored terms), 26 tests including a 4,000-input fuzz through SQLite. Not wired to a command yet.
- 2026-12-13: Phase 4 step 2: schema V4 (message_search, trigram), index kept current by upsert_messages, save_body, delete_messages, delete_account and sweep_orphans; migration hook indexes existing bodies. 254 Rust tests. Index size about 11 KB per opened message (measured).
- 2026-12-13: Phase 4 step 1: src-tauri/src/text.rs (plain text from stored HTML for the search index, 16 tests); added unicode-normalization. Not wired in yet.
- 2026-12-13: Phase 4 plan: terms under 3 characters are ignored and reported (no slow scan). Still plan only.
- 2026-12-13: Phase 4 plan changed to substring matching (trigram index, Rust excerpts) instead of typo tolerance, as requested. Still plan only.
- 2026-12-13: Phase 4 plan updated with decisions: selectable order (best match default, newest, oldest), fuzzy matching, / and Ctrl+K shortcuts. Still plan only.
- 2026-12-13: Added docs/plans/phase-4-search.md (plan only, no code).
- 2026-12-13: KI-18 and KI-19 tested by the user in the built app.
- 2026-12-13: KI-18 fixed: <style> blocks in mail are kept after filtering (sanitize_css::filter_stylesheet, repeat-until-stable sanitizing, class and id attributes kept). 221 Rust tests.
- 2026-12-13: KI-19 fixed: links in plain-text mail (src/lib/linkify.ts, PlainText.svelte; http/https only; 14 tests). npm test 39.
- 2026-12-13: Dropped KI-11, KI-15, KI-16, KI-17 from the open list (kept under 'Dropped for now' in known-issues.md). KI-18 and KI-19 raised to P0.
- 2026-12-13: Phase 3 tested by the user in the built app; closed KI-20. Marking messages read is deferred to the actions phase.
- 2026-12-13: Removed the "Saved" pill from the message list (requested). has_body is still returned by messages_list but not shown.
- 2026-12-13: Phase 3 step 7: docs swept (architecture, README, PLAN, walkthrough pointer, known issues KI-20 and KI-21, plan marked implemented). Phase 3 complete pending a manual test of the built app.
- 2026-12-13: Phase 3 step 6: strict CSP in tauri.conf.json (closes KI-12), guarded by src/lib/csp.test.ts. ADR-035 (supersedes ADR-025). The CSP applies to the built app, not tauri dev.
- 2026-12-13: Phase 3 step 5: reading pane. Two-pane layout (container query), clickable rows with roving focus, MessagePane with sandboxed iframe, Load images, attachments, link clicks via open_link; frontend unit tests (npm test, 19) for the iframe page builder and helpers; added @types/node. Found in Chromium: the app CSP must also allow the link script hash and web images (applied in step 6).
- 2026-12-13: Added Prettier (prettier, prettier-plugin-svelte; print width 100) with npm run format and format:check; formatted the 4 frontend files that differed by a few lines. Documented fmt and clippy commands.
- 2026-12-13: Phase 3 step 5a: added src-tauri/src/links.rs and the open_link command (http, https, mailto only; Linux). gmail::open_browser now uses it. 191 tests.
- 2026-12-13: Phase 3 plan status updated: backend steps 1 to 4 done, frontend paused on two open questions (link clicks in the sandboxed iframe, TS/Svelte formatter).
- 2026-12-13: Phase 3 step 4: Api::fetch_full, gmail::download_body, mail::open_message and the message_get command (stored bodies open offline; sanitizing and storing happen on first open). 186 tests.
- 2026-12-13: Phase 3 step 3: schema V3 (message_bodies, attachments), DB functions save_body/get_body/get_message_header, delete and sweep paths cover the new tables, list rows carry has_body. 170 tests. Plan clarification: message_bodies also has a truncated column (the plan asked for a flag, section 4).
- 2026-12-13: Phase 3 step 2: added src-tauri/src/gmail/mime.rs (MIME part walker: bodies, attachments, charsets, caps) with 29 tests. Not wired into the app yet.
- 2026-12-13: Phase 3 step 1b: added src-tauri/src/sanitize_css.rs (allow-list filter for style attributes) and wired it into the sanitizer. 129 tests. Not wired into the app yet.
- 2026-12-13: Phase 3 step 1: added src-tauri/src/sanitize.rs (ammonia allow-list, remote images renamed to data-patra-src) with 21 tests; new crates ammonia, encoding_rs, cssparser. Not wired into the app yet. Cleaned 4 clippy warnings and formatting in sign-in code.
- 2026-12-13: Deferred two Phase 3 extras to after Phase 3: <style> blocks (KI-18) and links in plain-text mail (KI-19).
- 2026-12-13: Phase 3 plan updated with decisions (two-pane layout, Load images button, CSS subset, offline after first open). Still plan only.
- 2026-12-13: Added docs/plans/phase-3-message-view.md (plan only, no code).
- 2026-12-13: KI-15 mostly fixed: 10 s connect timeout (CONNECT_TIMEOUT) so an unreachable network is reported as offline after 10 s, not 30 s; request timeout stays 30 s. KI-15 stays open only for the slow-network-looks-offline caveat. 89 tests.
- 2026-12-13: KI-14 verified manually with two real Google accounts. Added KI-17 (one unexplained early rejected token after revoke, not reproduced). Added to testing.md and the plan's as-built table.
- 2026-12-13: Fixed a stale red sync error that stayed after signing in again: the account's last sync report is now cleared after sign-in or sign-out (src/lib/app.svelte.ts). Found in the manual KI-14 test.
- 2026-12-13: Added logging for sign-in and refresh failures (sign-in failure with kind, keystore save, Google's invalid_grant reason, per-account sync failure, needs-login flag). No behaviour change. Added to find why a renewed sign-in was still rejected.
- 2026-12-13: KI-14 fixed: "Sign in again" passes the account id, asks Google to preselect it (login_hint) and rejects a different account (error kind wrong_account) before saving anything. New ADR-034. 87 tests.
- 2026-12-13: KI-06 resolved as by design: spam/trash retention helper renamed to `folder_requested`, documented, 3 tests added (84 total). New ADR-033.
- 2026-12-13: Fixed KI-04: page title and window title are now `Patra`. `productName` and `identifier` unchanged.
- 2026-12-13: Added plan `docs/plans/small-fixes-ki04-ki06-ki14.md` (page title, spam/trash retention rule, sign-in-again account check). Not implemented.
- 2026-12-13: Multi-account change verified manually in the real app with real Gmail accounts (user-reported: all checks passed). KI-13 resolved. KI-14, KI-15, KI-16 stay open: the user did not report specific results for them.
- 2026-12-12: Implemented the multi-account plan (phases A to F). Multi-account with unified or per-account scope (ADR-028), structured errors and offline detection (ADR-029), shared sessions and per-account locks (ADR-030), local-first account list and last-known totals (ADR-031), minimal read-only message list (ADR-032). Fixed KI-01, 02, 03, 05, 07, 08, 09. Added KI-13 to KI-16. New: `gmail/session.rs`, `mail.rs`, `src/lib/*`, schema V2 (index). Removed: `gmail_status`, `first_account`. Verified with cargo test (81), npm run check, npm run build; not run against real Gmail.
- 2026-12-12: Added plan `docs/plans/multi-account-and-fixes.md` (multi-account, unified inbox, offline, KI-01/02/03/05/07/08). Not implemented.
- 2026-12-12: Created `docs/` (architecture, decisions, database, data-flow, sync-design, ipc-contract, low-level-design, security, testing, how-to, known-issues). Moved `CODEBASE.md` to `docs/codebase-walkthrough.md`. Added `AGENTS.md` with the doc-update rule. Baseline: Phase 2 (Gmail sign-in and read-only header sync). Recorded KI-01 to KI-12 and ADR-001 to ADR-027 from reading the code and `PLAN.md`.
