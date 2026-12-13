# Testing

## Run

```
cd src-tauri && cargo test
```

Frontend: `npm run check` (types and Svelte checks), `npm test` (Node's built-in test runner on `src/lib/*.test.ts`, no extra packages; modules a test imports use `.ts` in the import path; TypeScript is run by Node's type stripping, Node 22.18+), `npm run format:check` (Prettier).

Safety: no test reaches Google. In test builds `api.rs::BASE` is `http://gmail.invalid/...` and `oauth.rs::REVOKE_URL` is `http://oauth.invalid/revoke`. A test that forgets to point at the fake server fails on DNS instead of using quota (ADR-024).

## Test tools

| Tool | File | Use |
|---|---|---|
| In-memory DB | `db.rs` (`Db::open_in_memory`, `memory()`) | Fast, isolated SQLite with migrations applied |
| Fake Gmail | `gmail/test_support.rs` | `serve(handler)` starts a local TCP server. `handler(target) -> (status, body)` where `target` is path + query. Records every target in `server.requests`. Every reply has `Retry-After: 0`. |
| Test `Api` | `test_support::api(&server)` | `Api::new(...).for_test(base)` points at the fake and sets pacing to zero |
| Seed message | `test_support::stored_message(id)` | Minimal `NewMessage` |
| Async tests | `#[tokio::test]` | Needs the `macros` and `rt` tokio features (dev-dependency) |

Pattern for a sync test (`sync.rs`):
1. `setup(handler)`: fake server, `Api`, in-memory `Db`, an account.
2. Seed state (`inbox_done`, `store`, `set_state`).
3. Call `sync(...)`.
4. Assert on stored ids, `sync_state`, and `server.requests`.

## Inventory

| Module | What is covered |
|---|---|
| `db.rs` | Search index (V4): pieces of words, case and accents both ways, phrases, column filters, under 3 characters finds nothing; every message has a row with the right header text; sender and recipients joined and trimmed; a changed header updates the row and keeps body and attachment names; an unchanged message leaves it alone; a saved body is indexed as plain text (block tags, inline tags, css skipped) with attachment names; the plain-text part wins; a re-save replaces; a missing row is created; a failed save changes nothing; `delete_messages`, `delete_account` and `sweep_orphans` remove index rows; a V3 database upgrades with headers, attachment names and bodies indexed (a V2 one still keeps its messages); an empty one upgrades; the index size is measured. Checked by mutation (each delete path, sweep, save, upsert, the hook, trimming, update). Migrations valid (V1 to V4); a V2 database upgrades keeping its messages; bodies: never-opened is `None`, round trip with attachments in order, empty body, replace on save, missing message fails and writes nothing, body survives a message update, delete paths (`delete_messages`, `delete_account`, orphan sweep) remove bodies and attachments of the right messages only, `has_body` in single-account and unified lists (checked by mutation), `get_message_header`; foreign keys stay off; account upsert idempotent and case-insensitive; `list_accounts` order, `get_account`; V2 index exists; upsert updates in place and replaces labels; unknown label skipped; unknown account rejected; deletes leave no orphans; label removal; `delete_account` only touches its account; folder membership queries; unified vs single-account lists, Archive in the unified list, keyset paging with equal dates; orphan sweep; per-account `sync_state`; `stored_remote_ids`; `Db::run` |
| `mail.rs` | Unified list pages through all accounts with a cursor; single-account list; empty folder; limit clamped |
| `gmail/mod.rs` (opening a message) | Download stores sanitized HTML, the remote-image flag, text, attachments, milliseconds `fetched_at`; plain text without HTML; HTML that sanitizes to nothing falls back to text; message deleted while downloading is `NotFound` and stores nothing; unreachable server is `Offline` and stores nothing; opening twice sends one request and the second open works with the server gone; never-opened message offline fails. Mutations checked: skip sanitizer, lose remote flag, unmapped deletion, empty HTML kept, always download. |
| `mail.rs` (`open_message`) | Stored body never calls the provider; missing body downloads once and is read back; failures pass through (`offline`, `needs_login`, `not_found`) and store nothing; unknown id; download that stores nothing; the view's JSON shape |
| `gmail/api.rs` (`fetch_full`) | One request with `format=full` and the fields mask; body read from the part tree; 404 is `NotFound`; no payload is empty |
| `gmail/mod.rs` | A connect to a reserved, never-routed address (TEST-NET-1, 192.0.2.1) fails as `Offline` within 5 s using a 300 ms connect timeout (checked: without the connect timeout it takes 30 s and fails); the production connect timeout is 10 s and below the request timeout; errors serialize as `{kind, message}` (including `wrong_account`); `account_view` works with no network (flag, totals, folders); `check_signed_in_as` accepts the same account (any case) and rejects another; any account is accepted when none is expected |
| `sanitize.rs` | 35 tests (21 below plus `<style>` blocks: kept after filtering with classes and ids, in head and between content, media and pseudo-classes, nothing loads a resource, empty blocks removed, a block cannot end itself to smuggle markup, nine known mutation-XSS payloads come out inert and stable, sanitizing twice gives the same result, text in a block is not mistaken for an image, a huge block dropped next to a normal one, a 2 MB document with styles, the tag scanner). The first 21: scripts, event handlers, `javascript:`/`data:`/`file:`/relative links in many spellings, frames/forms/meta/base, `<style>` and `<title>` dropped with content, SVG/math, remote images blocked and reported (`data-patra-src`), inline raster images kept, SVG/cid/relative image sources removed, `srcset`, attribute smuggling, text that looks like a tag, mixed images, allowed markup kept, malformed input, a 2 MB document, and `style` attributes going through the whole sanitizer (3 tests; total 24). Checked by mutation: removing the image rewrite, the link/image filters, or the script removal each fails tests. |
| `sanitize_css.rs` | 60 tests: the 37 below for `style` attributes, plus 23 for `<style>` blocks (`filter_stylesheet`): rules normalized, selectors (classes, ids, combinators, pseudo-classes, `:not` depth, attribute tests, underscores and Unicode in names), rejected selectors drop only their own rule, media queries normalized and bad ones dropped, every other at-rule dropped with its block, nothing that loads a resource, never a `<`, comment markers, malformed and adversarial input, size and rule limits (found by test: hitting the limit inside `@media` must drain the block). Checked by mutation (no `<` check, at-rules not skipped, no drain, no size limit, any selector token, unfiltered content). The 37: every kept property with normalized output; color functions; font families and quoting; `!important`; `url()` in any spelling (case, escapes, comments, `image-set`); properties outside the list (`position`, `float`, `z-index`, `background*`, `border-image`, `filter`, `animation`, custom properties); `display` limited; non-color functions (`calc`, `var`, `expression`, `attr`) rejected; sizes over 2000 and units outside the list dropped; bad hex colors; malformed input (empty declarations, unterminated strings, stray braces, comments); a 1 MB value, an 8 KB+ attribute and a 32+ token value dropped. Checked by mutation (allow `position`, no number bound, accept any function). |
| `gmail/mime.rs` | 29 tests: plain, HTML, alternative, mixed, nested, several text parts joined; attachments (names, fallback name, size, id), inline images with `Content-ID`; attached messages not read as body; empty and calendar parts; bodies too large for Gmail to inline; charsets (ISO-8859-1, Shift_JIS, unknown, wrong, BOM); padded and unpadded base64url; invalid base64; non-ASCII data; size cap (cut, shared across parts, exact fit); depth cap; attachment cap; case-insensitive names; the wire JSON. Checked by mutation (rfc822, charset, cut flag, depth, size cap). |
| `text.rs` | 16 tests: block tags separate words (each tag, each heading level), inline tags do not, tags in any case and with `>` inside attribute values, entities decoded once (`&amp;lt;` becomes `&lt;`), whitespace and non-breaking spaces collapse, style blocks skipped (also unclosed), lone `<` is text, unterminated tag dropped, Unicode kept, empty input, newsletter markup, character limit on a boundary, a 5.7 MB document in under 5 s, text part preferred. Checked by mutation (blocks, style skip, limit, lone `<`, text part); one equivalent mutant (entity order) cannot be killed. |
| `links.rs` | Web and mail links accepted (case, spaces); `javascript:`, `data:`, `file:`, `ftp:`, `tel:`, `about:`, relative, option-like (`--help`), empty refused; long links refused; extra slashes normalized. Checked by mutation (allowing `javascript`/`file`). |
| `lib/messageDocument.ts` (`npm test`) | The link script: has the hash the CSP lists, cannot end its script element, reports a clicked link and prevents navigation, ignores other clicks (run against a fake page). `documentCsp`: default deny, data images only, pinned script, no eval, web images only when asked. `restoreRemoteImages`: http and https only, other schemes untouched. `buildDocument`: policy before the mail, one script, images blocked by default and restored on request. `parseLinkMessage`: shape, type, empty, over-long. Checked by mutation (any scheme restored, images always allowed, no `preventDefault`, any message type). |
| `lib/csp.test.ts` (`npm test`) | The CSP in `tauri.conf.json`: set, lists `LINK_SCRIPT_HASH`, no `unsafe-inline`/`unsafe-eval`/wildcards in `script-src`, web images allowed, `object-src`/`base-uri`/`form-action` `'none'`, `frame-src about:`, default deny, IPC kept open. It does not prove WebKitGTK enforces it: run the built app. |
| `lib/linkify.ts` (`npm test`) | 14 tests: a link in a sentence, several links and line breaks, normalized address, trailing punctuation and brackets, quotes and angle brackets, only http/https, no address after the scheme, name-and-password addresses refused, length and count limits, text never lost, speed on 100,000 links. Checked by mutation (userinfo, trimming, link cap) |
| `lib/format.ts` (`npm test`) | `formatSize` units, rounding, limits, nonsense input |
| `gmail/session.rs` | Busy account refuses a second operation while others are free; one sign-in at a time; a cached session keeps its slowed pace |
| `gmail/config.rs` | Desktop client parses; web client rejected |
| `gmail/oauth.rs` | `auth_url` adds `login_hint` only when given (and keeps the other parameters); PKCE vector from RFC 7636; verifier length and uniqueness; callback parsing (success, denied, favicon, garbage); loopback server accepts right state and rejects wrong one |
| `gmail/folder.rs` | Label folder membership; Archive membership for each excluded label; id round trip and unknown id rejected; sync keys |
| `gmail/rate_limit.rs` | Rate-limit detection; backoff doubling, cap, `Retry-After`; jitter range; only the first failure of a pause is new; slow-down once per cooldown and capped |
| `gmail/api.rs` | Address forms; quota note; roles; error message fallback; message conversion (with and without headers); 401 refresh once and retry; second 401 gives `NeedsLogin`; rate-limit retry; other 403 not retried; per-folder list queries; history parsing; label total; missing messages; partial results kept when a fetch fails; a bad date skips one message; 400 on a page token gives `InvalidPageToken`; a closed port gives `Offline`; pause affects other requests; pacing |
| `gmail/sync.rs` | Initial Inbox sync pages then goes incremental, second run skips listing; interrupted sync resumes and skips stored; incremental adds and deletions; only Inbox additions fetched; spam kept out; spam kept once its folder was synced; expired history triggers repair; Archive listed by search and leaves Inbox alone; refresh updates members that left and removes deleted; Spam listed with spam/trash included; a rejected page token restarts from page one; a failed fetch keeps earlier messages and leaves the folder `in_progress`; two accounts sync in parallel into one DB; Spam kept while its folder is `in_progress`; Trash kept once synced; Trash dropped until requested (and not opened by Spam) |

## Not covered

| Gap | Risk |
|---|---|
| `gmail_login` renewing a specific account (Google hint, browser, mismatch end to end) | Only the pure parts are unit tested. Verified manually with two real accounts (revoke, sync flags the account, sign in again clears it, wrong account rejected). Rerun after changes to sign-in. |
| Tauri commands (`accounts_list`, `gmail_refresh`, `gmail_login`, `gmail_sync`, `gmail_logout`, `messages_list`) | Wiring, `State` injection, and event emission untested (no `AppHandle` in tests). Their logic is in tested functions (`account_view`, `list_page`, `sync::sync`, `AccountLocks`); the glue (`sync_account`, `sync_one`, `open_session`) is not. |
| Keystore (`secrets.rs`) | Needs a Secret Service. Not run in tests. |
| `config_dir`, `open_browser`, startup `setup` | Untested glue. |
| Frontend components | No component or e2e tests; `npm run check`, `npm run build`, and the pure helpers below. The reading pane, list focus and the iframe in the real app are manual only (see the Phase 3 plan, section 11). The manual checklist (accounts and unified view, sync, offline, failure cases) was run by the user against the real app and Gmail and reported as all working. It is not automated; rerun it after changes to accounts, sync, or offline handling. |
| Real Gmail | Verified manually (1,003 messages once). No automated run. |
| Concurrent commands | The lock itself is tested; an end-to-end overlapping `gmail_sync` is not. |
| Page token expiry after hours | UNVERIFIED. |

## Adding tests

- DB behaviour: add to `db.rs` tests, use `seeded()` or `memory()`.
- Gmail behaviour: use `mock::serve` with a handler that matches on path prefixes (`/messages?`, `/history?`, `/profile`, `/labels`). Use the `common` helper pattern in `sync.rs` for the shared parts.
- A new `sync` branch needs a test asserting both state and the requests made (to prove what was and was not fetched).
- Update the inventory table above.
