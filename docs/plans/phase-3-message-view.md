# Plan: Phase 3, open a message

Status: **IMPLEMENTED and tested by the user in the built app (section 11).** Marking messages read is not part of Phase 3 (needs the `gmail.modify` scope); it comes with the actions phase.

| Step | State | Commit |
|---|---|---|
| 1 sanitizer | Done | `4b0b064` |
| 1b CSS filter | Done | `352351a` |
| 2 MIME parser | Done | `0bd24f5` |
| 3 migration V3, DB | Done | `20e09a8` |
| 4 `fetch_full`, `message_get` | Done | `787ef66` |
| 5 frontend | Done (this commit). Deviation: see below | see git log |
| 6 CSP | Done (this commit); needs your manual test of the built app | see git log |
| 7 final docs | Done (this commit) | see git log |

Decisions taken at step 5:
1. **Links inside the message: option A.** `sandbox="allow-scripts"` with a hash-pinned script that reports clicks; Rust opens only `http`, `https` and `mailto`.
2. **Formatter: Prettier added** (`prettier`, `prettier-plugin-svelte`, print width 100). Also added `@types/node` (for the frontend unit tests, which use Node's built-in runner) and an `npm test` script.

Deviation found in a real browser (Chromium 158): an `srcdoc` iframe also obeys the CSP of the app page, so the CSP in section 7 must change: `script-src` must also list the hash of the link script, and `img-src` must allow `http:` and `https:` (otherwise **Load images** loads nothing). The page of the app itself still never renders remote images. Step 6 applies this.

## 0. Goal and scope

Click a row in the list. See the message: headers, body, attachment names. Works offline for any message opened before. Read-only.

| In | Out (later) |
|---|---|
| Open a message from the list | Mark read on open (needs write scope, see 8) |
| Download the body on demand, store it | Attachment download and save |
| Plain text and HTML bodies, sanitized (safe subset of CSS kept) | Remote images are blocked by default; a per-message "Load images" button loads them |
| List and reading pane side by side | Remembering "always load images" per sender |
| A body fetched once stays readable offline | Background prefetch of bodies |
| Show attachment names and sizes | Threads/conversation view (list stays flat) |
| Strict CSP | Reply, compose, search |

Size: about 1.5 days of agent work, plus a manual test with real mail.

## 1. Facts checked in the repo

- `messages` has metadata only (subject, from, to/cc/bcc raw, date, snippet, flags). No body, no attachments info. Schema is at V2 (`db.rs`), migrations via `rusqlite_migration`.
- `fetch_metadata` uses `format=metadata` with a `fields` mask. A new call is needed for `format=full`.
- Sign-in scope is `gmail.readonly`. `format=full` is allowed with it.
- `PRAGMA foreign_keys` is OFF; the code deletes children by hand. A new table must be cleaned up the same way (see 3).
- `tauri.conf.json` has `"csp": null` (KI-12). The UI currently renders only text via Svelte, which escapes it.
- `ammonia` is **not** in the offline cargo cache (only `html5ever` is). Adding it needs one online `cargo fetch`. `cargo test --offline` works after that.

## 2. Design in one picture

```
click row
  -> api.messageGet(messageId)                       (src/lib/api.ts)
  -> Rust `message_get(message_id)`                  (new, mail.rs)
       1. read messages row + message_bodies row from SQLite
       2. body stored?  yes -> return it (works offline)
          no  -> Gmail GET messages/{id}?format=full
                 -> walk MIME tree -> pick text/html and text/plain, list attachments
                 -> sanitize HTML (ammonia)
                 -> store in message_bodies -> return it
  <- MessageView { headers, body_html | body_text, attachments, remote_content_blocked }
  -> MessageView.svelte renders it
```

The network call lives in `gmail/` (it knows Gmail). `mail.rs` stays provider-neutral. The sanitizer and MIME walker are pure functions, so they are unit-testable with no network.

## 3. Database: migration V3

```sql
CREATE TABLE message_bodies (
    message_id INTEGER PRIMARY KEY,       -- messages.id
    html TEXT,                            -- already sanitized; NULL if the message has no HTML part
    text TEXT,                            -- plain text; NULL if none
    had_remote_content INTEGER NOT NULL,  -- sanitizer removed remote images/styles
    fetched_at INTEGER NOT NULL           -- ms since epoch
);
CREATE TABLE attachments (
    id INTEGER PRIMARY KEY,
    message_id INTEGER NOT NULL,
    remote_part_id TEXT,                  -- Gmail attachmentId, for a later download feature
    filename TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    content_id TEXT,                      -- for inline images (cid:), later
    is_inline INTEGER NOT NULL
);
CREATE INDEX attachments_by_message ON attachments (message_id);
```

Decisions inside the schema:
- **Store sanitized HTML only, not the raw HTML.** Smaller, and a raw copy is never one bug away from being rendered. Cost: if the sanitizer rules improve, old stored bodies keep the old output. Mitigation: a `sanitizer_version` is not needed now; a later migration can simply delete rows to force a re-fetch. Say so in the ADR.
- `messages.body_state` from PLAN.md is **not** added: "has a `message_bodies` row" is the state. One fewer thing to keep in sync.
- Cleanup by hand wherever messages are deleted (`db.rs`: sync deletions, sign-out). Add `message_bodies` and `attachments` to those delete paths. Test: delete a message, its body and attachments are gone.

## 4. Gmail: fetching and parsing the body

New in `gmail/api.rs`: `fetch_full(remote_id) -> Result<FullMessage, Error>`, one request, `format=full`, same retry/rate-limit path as `fetch_one`, `Error::NotFound` when the message is gone.

New file `gmail/mime.rs` (pure, no I/O): walks `payload` (a tree of `parts`, each with `mimeType`, `filename`, `body.data` as base64url, `body.attachmentId`, `headers`).

Rules:
1. `text/html` and `text/plain` parts with no filename are body candidates. Decode base64url, then decode the charset from the part's `Content-Type` header (default UTF-8; unknown charset: lossy UTF-8, never fail).
2. In `multipart/alternative` prefer HTML but keep both. In `multipart/mixed` join several text parts in order.
3. A part with a filename or an `attachmentId` is an attachment (not shown inline). `Content-Disposition: inline` plus `Content-ID` is recorded as inline.
4. Depth limit (say 20) and a total decoded size cap (say 5 MB per message). Over the cap: store a truncated body plus a flag. Protects against hostile mail.
5. No part found: body empty, view shows the snippet.

Needs an extra crate only for charsets other than UTF-8: `encoding_rs` (small, widely used). UNVERIFIED that it is in the offline cache; part of the one online fetch.

## 5. Sanitizing HTML (security core)

Crate `ammonia` (allow-list sanitizer on html5ever). Policy, as code in `src-tauri/src/sanitize.rs`:

| Element | Policy |
|---|---|
| `script`, `iframe`, `object`, `embed`, `form`, `input`, `meta`, `link`, `base` | Removed with content |
| `style=` attribute | Kept, but filtered property by property (see 5a) |
| `<style>` block | Removed in v1 (see 5a for why). Newsletters that rely on it look plainer |
| `img` | `data:image/*` kept as is. A remote `http(s)` `src` is moved to `data-patra-src` and `src` is removed, `had_remote_content = 1` (see 5b) |
| `a` | `href` only `http`, `https`, `mailto`. Add `rel="noopener noreferrer"` and `target` removed; the app opens links in the system browser (see 6) |
| Event handlers (`onclick`...), `javascript:` URLs | Removed (ammonia default) |
| Tables, lists, headings, `p`, `br`, `blockquote`, `pre`, `b/i/u`, `span/div` | Kept |

Tests (unit, no network), each as a fixture string in and out:
- `<script>`, `onerror=`, `javascript:` href, `<iframe>`, `<img src=http://...>` (tracking pixel), `<a href=file:///>`, CSS `url()` in `style`, nested/malformed tags, a 2 MB input.
- Allowed markup survives (a table, a link).

### 5a. CSS subset (decision 3)

ammonia does not understand CSS, so a small filter in `src-tauri/src/sanitize_css.rs` handles every `style=` value. It parses declarations with the `cssparser` crate (do not hand-split on `;`; `url(a;b)` and comments break that) and keeps only an allow-list:

| Kept | Rule |
|---|---|
| `color`, `background-color`, `font-size`, `font-weight`, `font-style`, `font-family`, `text-align`, `text-decoration`, `line-height`, `letter-spacing` | Value must be a plain color, length, number or keyword. No `var()`, `calc()` limited to simple math or dropped |
| `margin*`, `padding*`, `border*`, `width`, `max-width`, `height`, `min-height`, `vertical-align`, `white-space`, `display` (only `block`, `inline`, `inline-block`, `table*`, `none`) | Lengths clamped: width/height values over 2000px are dropped |

Always dropped: any value containing `url(`, `image-set(`, `expression(`, `@import`, `\` escapes, `javascript:`; and all of `position`, `float` (layout escape), `z-index`, `content`, `behavior`, `-moz-binding`, `filter`, `animation*`, `transition*`, `background` / `background-image` (shorthand can hide a `url()`; `background-color` stays).

Why `<style>` blocks are out in v1: they need selector handling (a rule like `body * {display:none}` or `a {position:fixed}`) and can match elements outside the message. Inline-only is a safe, testable first step. If plain-looking newsletters bother you after real use, a follow-up can parse `<style>` blocks and inline them (what email clients like Gmail do). Not planned now.

Tests: each dropped item above, each kept item, malformed input (`color:red;;`, unterminated strings, a 1 MB value), and `url()` hidden with comments or escapes (`u\72l(`).

### 5b. Remote images (decision 2)

One stored copy, no raw HTML kept:
- At sanitize time a remote image `<img src="https://x/y.png">` becomes `<img data-patra-src="https://x/y.png" alt=...>`. Only `http`/`https` URLs are carried over; anything else is dropped. `srcset` is dropped.
- Default view: the iframe has no network access (`img-src data:`), so nothing is requested.
- "Load images" button (shown only when `had_remote_content = 1`): the frontend rebuilds the iframe `srcdoc` with `data-patra-src` swapped back to `src` and the iframe CSP widened to `img-src data: https: http:`. This is per message, in memory, and is not saved. Closing and reopening the message blocks again.
- Offline: the button is disabled with the text "Images need a connection". Images are not cached in v1.
- Test: the swap happens only in the frontend function that builds the srcdoc; a unit test (frontend, plain function) checks that `data-patra-src` becomes `src` only for http/https.
- The only remaining leak is the user pressing the button. Say that plainly in the UI ("This sender will see that you opened the message").

This is the most security-sensitive piece in the app. Tests are written before the code.

## 6. Frontend

| Piece | Plan |
|---|---|
| `api.ts` | `messageGet(id): Promise<MessageView>`, plus the type (mirrors Rust, snake_case like the others) |
| `app.svelte.ts` | `openMessage(id)`, `closeMessage()`, state `selectedId`, `current: MessageView | null`, `messageLoading`, `messageError`, `loadImages` (per message, reset on open). A stale response (user clicked another row meanwhile) is dropped by comparing ids |
| `MessageList.svelte` | Rows become `<button>` items (keyboard reachable, Enter opens, arrow keys move). The selected row is highlighted. Unread style stays. (A marker on stored rows was dropped, see 6a.) |
| `MessageView.svelte` (new) | Header block (subject, from, to, cc, date, account in unified mode), attachment list (names, sizes, no download yet), body, "Back" |
| Body rendering | Sanitized HTML inside a **sandboxed iframe** `srcdoc` with `sandbox=""` (no scripts, no same-origin) and its own CSP meta. Defence in depth on top of ammonia: a sanitizer bug alone must not be enough to run script. Plain text: `<pre>` with wrapping, links not auto-linked in v1 |
| Links | Click in the iframe is intercepted; the parent opens the URL with the system browser. This needs the Tauri opener (`open_browser` already exists in Rust; add a small command `open_link(url)` that allows only http/https/mailto) |
| Offline | Body stored: opens offline. Not stored: error `offline` and the existing banner, plus the message text "Open this message once while online to read it offline" |

### 6a. Layout (decision 1) and offline marker (decision 4)

- Wide window (about 900 px and up): list on the left (fixed width, scrolls on its own), reading pane on the right, empty-state text "Select a message" when nothing is open.
- Narrow window: single column. Selecting a row shows the pane full width with a **Back** button. One CSS media query plus the same `selectedId` state; no second code path.
- Offline availability (decision 4): `messages_list` rows get `has_body: bool` (a `LEFT JOIN` on `message_bodies`, covered by its primary key, no new index). **Changed after the first build: the list shows no marker** (you asked for none); the field is kept for a later use. A stored body is never refetched; it lives until the message is deleted (sync deletion or sign-out). Unified view and per-account view both use the same field.
- Opening a stored message makes no network call (test in step 4).

## 7. CSP (closes KI-12)

> **As built** (differs from the first draft below, see the deviation note under Status): `default-src 'self'; script-src 'self' '<hash of the link script>'; style-src 'self' 'unsafe-inline'; img-src 'self' data: http: https:; connect-src ipc: http://ipc.localhost; frame-src about:; object-src 'none'; base-uri 'none'; form-action 'none'`. The CSP applies to the built app only, not to `tauri dev`. See ADR-035 and security.md.

In `tauri.conf.json`, first version (to be tightened while testing):

```
default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src ipc: http://ipc.localhost; frame-src 'self' about: data:; object-src 'none'; base-uri 'none'; form-action 'none'
```

- `'unsafe-inline'` for styles is probably needed by Svelte scoped styles. UNVERIFIED; test in `tauri dev` and in a `tauri build` bundle (dev and release can differ).
- The iframe gets its own stricter policy: `default-src 'none'; img-src data:; style-src 'unsafe-inline'`.
- Check that Vite dev (HMR websocket) still works; Tauri adds the dev URL itself, but verify.
- Update `security.md`: remove the "must be fixed before rendering mail" row.

## 8. Not done here, on purpose

- **Mark as read on open.** Needs `gmail.modify` scope, a re-consent for every account, and an outbox. Belongs with Phase 5 actions. Local-only "mark read" would drift from Gmail, so it is skipped.
- **Attachment download.** The `attachments` table already keeps the Gmail ids.
- **Remote images.** Blocked in v1 (privacy: tracking pixels).

## 9. Decisions (settled)

| # | Question | Decision |
|---|---|---|
| 1 | Layout | List plus reading pane; single column with Back when narrow (6a) |
| 2 | Remote images | Blocked by default, per-message "Load images" button, not saved (5b) |
| 3 | CSS | Sanitized subset: `style=` attributes through an allow-list; `<style>` blocks dropped in v1 (5a) |
| 4 | Prefetch | On click only; once fetched it is stored and readable offline (no list marker, changed after the first build) |
| 5 | New crates | OK: `ammonia`, `encoding_rs`, `cssparser`. One online `cargo fetch` at the start of step 1 |

Deferred until after Phase 3 (your decision; tracked as KI-18 and KI-19 in known-issues.md):
- `<style>` blocks in HTML mail. Out of v1, so some newsletters look plainer.
- Clickable links in plain-text mail. Out of v1.
- Phase 3 does not design for either; the sanitizer and the pane render what is stored.

## 10. Steps, each its own commit, each leaves tests green

| # | Step | Size |
|---|---|---|
| 1 | Online `cargo fetch` for the new crates. `sanitize.rs` with the test list from section 5 written first, including the `data-patra-src` rewrite | 2.5 h |
| 1b | `sanitize_css.rs` with its tests (5a) | 2 h |
| 2 | `gmail/mime.rs` with fixtures (alternative, mixed, nested, attachment, bad charset, over the cap) | 2 h |
| 3 | Migration V3, DB functions, delete paths, tests | 1.5 h |
| 4 | `Api::fetch_full`, `message_get` command, fake-server tests (found, missing, offline, stored second time costs no request) | 2 h |
| 5 | Frontend: two-pane layout, clickable rows, `has_body` marker, `MessageView.svelte`, iframe, Load images button, `open_link` | 4.5 h |
| 6 | CSP, check dev and bundled build | 1 h |
| 7 | Docs: ADR (sanitize on write, iframe sandbox, CSP), database, ipc-contract, security (KI-12 fixed), data-flow, low-level-design, testing, known-issues, changelog, walkthrough | 1.5 h |

Total: about 17 hours of agent work (2 to 2.5 days). Step 5 is the largest; if you want smaller commits it splits into layout first, then iframe and images.

## 11. Manual test (you, about 15 minutes)

Use the **built** app, not `tauri dev`: the CSP is not enforced in dev. `npm run tauri build -- --no-bundle`, then run `src-tauri/target/release/patra` (about 5 minutes to build the first time). The extra checks below the numbered list were added after the build.


1. Open a plain-text mail, a newsletter, and a mail with an attachment. Names and sizes show; no download button.
2. Turn off Wi-Fi: reopen the same mails (works); open a never-opened one (offline message, no crash).
3. Send yourself an HTML mail with `<script>alert(1)</script>` and a remote `<img>`. No alert, no request to the image host (check with `ss -tn` or a local `python -m http.server` as the image host). Press **Load images**: now the request appears. Reopen the message: blocked again.
3b. A mail with inline colors and a `style="background:url(http://...)"`: colors show, the background URL is never requested.
4. Click a link: it opens in the system browser, not inside Patra.
5. Unified view: header shows the right account.
6. Narrow the window below about 900 px: one column, opening a message shows it with a **Back to list** button; widen it: two panes.
7. Keyboard: Tab to the list, arrow keys move between rows, Enter opens, Tab reaches the message.
8. Colours and layout in a newsletter look right (if everything is plain black on white, see ADR-035, style nonce).

## 12. Risks

| Risk | Mitigation |
|---|---|
| Sanitizer bypass | Allow-list library, sandboxed iframe with no scripts, CSP: three layers. Tests first |
| Huge or hostile messages | Depth and size caps (section 4) |
| Strict CSP breaks the app in the release bundle only | Test the bundle (step 6), not only `tauri dev` |
| Charset edge cases show garbled text | Lossy fallback; fixtures for UTF-8, latin-1, a wrong declaration |
| Gmail `format=full` quota is higher than metadata (UNVERIFIED) | On-demand only, one message per click |
