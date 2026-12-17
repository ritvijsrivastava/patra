# Security

How secrets and mail data are handled today, and what is planned. Reasons: [decisions.md](decisions.md) ADR-015 to ADR-018, ADR-025.

## 1. Assets

| Asset | Where it lives | Sensitivity |
|---|---|---|
| Google OAuth client id and secret | `~/.config/dev.patra.app/google_client.json` (user-created) | Medium. The "secret" of a Desktop client is not truly secret, but keep it private. README says `chmod 600`. |
| Refresh token | OS keystore (Secret Service), entry `dev.patra.app` / `gmail:<account_id>` | High. Gives mailbox read access. |
| Access token | Process memory only (`Api.access_token`, inside the cached session per account) | High, short-lived (about 1 hour). |
| `needs_login` flag | `sync_state` (SQLite), per account | Low. Says only that Google rejected the sign-in. |
| Mail metadata | `patra.db` (SQLite, unencrypted) | High (privacy). |
| PKCE verifier, `state` | Process memory during login | Single use. |

## 2. Authentication flow protections

| Threat | Mitigation | Code |
|---|---|---|
| Authorization code intercepted | PKCE S256: code is useless without the verifier | `oauth::Pkce`, `exchange_code` |
| Forged redirect / CSRF | Random `state` compared on return; mismatch gives 400 and an error | `oauth::wait_for_code` |
| Other local processes reading the redirect | Loopback on `127.0.0.1` with an OS-chosen random port, accepted once | `gmail_login` |
| Hanging login | 5-minute overall timeout; 5 s read timeout per connection; 8 KB request cap | `LOGIN_TIMEOUT`, `READ_TIMEOUT` |
| Renewing the wrong account (a different Google account chosen in "Sign in again") | `login_hint` preselects the expected account; the returned email is checked before anything is saved; a mismatch is `wrong_account` and nothing is stored. The wrong token stays in memory only and is dropped, not revoked (revoking might hit an account added earlier with that email; UNVERIFIED). | `oauth::auth_url`, `check_signed_in_as` |
| Two sign-ins at once (two loopback listeners, mixed-up state) | `LoginLock`: a second `gmail_login` fails with `busy` | `gmail::session::LoginLock` |
| Lost refresh token | Always request `access_type=offline` + `prompt=consent` | `auth_url` |
| Token left behind on sign-out | Revoke at Google (best effort), delete keystore entry, delete local rows, drop the cached session. Sign-out holds the account lock, so it cannot overlap a sync. | `gmail_logout` |
| Rejected token keeps being retried | Google `invalid_grant` sets `needs_login`, drops the session, and unified sync skips the account until a new sign-in | `mark_needs_login`, `sync_account` |

`wait_for_code` serves only `GET /`. Other paths (favicon) get 404 without consuming the login.

## 3. Scope

`gmail.modify` (ADR-038, supersedes ADR-018's `gmail.readonly`). The app can read mail and change labels (archive, trash and untrash, star, read state, spam). It cannot send mail or delete it permanently. An account signed in with the old read-only scope gets 403 on its first change, which becomes the error `needs_scope`; "Sign in again" renews it. `gmail.send` needs re-consent when compose is built.

## 4. Secret handling in code

- `ClientConfig` has no `Debug` derive, so it cannot be printed by accident.
- `From<reqwest::Error>` uses `without_url()`, so URLs (which can carry codes or tokens in query strings) are not put into error text.
- Gmail error bodies are logged at warn/debug level for diagnosis and are not returned to the UI.
- Refresh token is serialized as JSON into the keystore only.
- Tests cannot reach Google: base and revoke URLs are unresolvable hosts in test builds (ADR-024).

## 4b. Mail actions (Phase 5)

- `pending_actions` holds a Gmail message id and label ids only: no subject, sender or body. It is local, in the same SQLite file as the mail.
- The outbox logs counts and error kinds (`outbox sent N, gone N, failed N, dropped N`), never message ids, subjects, tokens or request URLs. A failed change keeps its error text in `last_error` (Gmail's status and path, as in the existing API errors).
- The app can change labels and trash mail, which can hide mail from the user, but it cannot delete mail permanently or send it (scope `gmail.modify`, ADR-038). Trash is undone with Restore within Gmail's 30 days.

## 4c. Saving attachments (Phase 6 part B, ADR-043)

- **File names are untrusted** (they come from mail). `downloads::clean_file_name` keeps only a base name: everything before the last `/` or `\\` goes, as do control characters, characters other systems refuse (`: * ? " < > |`) and direction/invisible characters (U+202A to U+202E, U+2066 to U+2069, U+200B to U+200F, U+FEFF, which can fake an extension); leading dots (no hidden files), trailing dots and spaces are removed; the name is at most 200 bytes, cut at a character boundary with a short extension kept; an empty result is `attachment`. The folder Save all makes is named after the subject the same way (`message` when empty).
- **Never overwrites.** The name is claimed with `create_new` (atomic, so two saves never pick one name), the bytes go to a hidden temporary file in the same folder, and the temporary file is renamed over the claimed one. A file or folder that exists is never touched: the new one is `name (1).ext`. A failure removes both files.
- **Never opened, run or made executable.** Files are written with mode `0o644`. The app has no button that opens a file.
- **Show folder** (`show_folder`) accepts only a folder inside the Downloads folder, or the folder of a file inside it. The path must be absolute and is resolved first (`canonicalize`), so `..` and symbolic links cannot lead out; `Downloads-old` is not inside `Downloads` (paths are compared by component). The result is absolute, so `xdg-open` can never read it as an option.
- **Limits.** 50 MB per attachment, 100 MB per Save all (checked on the sizes Gmail announced before anything is downloaded, and again on the bytes that arrive). An id from Gmail is put into a request URL only if it is made of letters, digits and `- _ . =`.
- **Logging.** Counts and sizes only (`saved an attachment, N bytes`, `Save all saved N of M`): a file name can be private.
- The Downloads folder comes from Tauri's path API in Rust; no capability or file dialog plugin is needed.

## 5. Known gaps

| Gap | Impact | Plan |
|---|---|---|
| SQLite database not encrypted | Anyone with file access can read headers and snippets | Not planned; rely on disk encryption. Document if that changes. |
| Keystore only on Linux | No secure storage on Android, macOS, Windows | Needed before Android works. |
| A wrong-account sign-in leaves an unused grant at Google | The user authorized Patra for the other account; nothing is stored locally, but the grant remains until removed in their Google account settings | Accepted (ADR-034). |
| `google_client.json` permissions are advice only | A world-readable file leaks the client secret | Could check permissions at load. |
| `open_browser` uses `xdg-open` with the URL as an argument (no shell) | No injection, since arguments are not shell-parsed | none |

## 6. Rendering mail (ADR-035)

Layers, outermost first. Each one alone would stop most attacks; all of them are in place:

1. **Sanitizer** (Rust, when the body is downloaded). `ammonia` allow-list: no `script`, `style`, `iframe`, `object`, `embed`, `form`, `noscript`, `template`, `title`; links only `http`, `https`, `mailto`; images only `data:` rasters or remote ones that are blocked; inline `style` attributes and `<style>` blocks through `sanitize_css` (no `url()`, no `@import`, no functions but colours, a short property list, rules rebuilt from tokens with no `<` in the output). Only the sanitized HTML is stored. The `<style>` filter runs on a repeat-until-stable loop as a precaution against mutation XSS.
2. **Iframe sandbox.** `sandbox="allow-scripts"` without `allow-same-origin`: the page has an opaque origin and cannot reach the app. No popups, no top navigation, no forms. `referrerpolicy="no-referrer"`.
3. **Page CSP** (meta tag in the iframe document): `default-src 'none'`, images from `data:` only until the user presses **Load images**, inline styles, one script pinned by hash, `base-uri` and `form-action` `'none'`.
4. **App CSP** (`tauri.conf.json`): `default-src 'self'`, `script-src 'self'` plus the one hash, no `unsafe-eval`, `object-src 'none'`, `frame-src about:`, IPC only. `img-src` allows `http:` and `https:` because the iframe inherits it (needed for **Load images**).
5. **Links.** In plain text, `linkify` makes links from `http`/`https` addresses only and the click is cancelled and sent to `open_link`. In HTML, the pinned script posts `{type, url}` to the parent; the app checks `event.source` and the message shape; Rust `open_link` re-checks the scheme and length. Nothing in the iframe can navigate.
6. **Remote images** are blocked by default (tracking pixels). **Load images** is per message, in memory, and tells the user the sender can see the message was opened. Disabled offline.
7. **`cid:` images** (Phase 6 part B, ADR-043). The sanitizer turns `src="cid:<id>"` into a marker `data-patra-cid="<id>"` and keeps no source. A Content-ID is kept only if it is at most 256 bytes of letters, digits and `@ . _ - + = ~ %` (so it cannot end the attribute) and a valid percent-encoding; anything else loses the picture. Ammonia removes a `data-patra-cid` that mail brings itself, so only the sanitizer writes it. When a message is opened, a marker becomes a `data:` image only after the stored bytes are read as a PNG, JPEG, GIF or WebP **from the bytes**, not from the declared type: an SVG, or a web page labelled `image/png`, is refused. Only raster images of at most 1 MB, 20 per message, are fetched and stored. They are part of the message, so they need no **Load images** click and make no request to anyone's server.
8. Not done: a per-sender allow list, showing the real URL when it differs from the link text.

Checked in a real browser (Chromium 158, throwaway harness, not in the repo): hostile markup that bypasses the sanitizer (script, `onerror`, `@import`, CSS `url()`) did not run or load anything while images were blocked; a link click reached the app as a message from the iframe; inline colours applied under the inherited CSP. Not checked: WebKitGTK, the engine Tauri uses on Linux.

**The CSP only applies to the built app.** Tauri adds it to assets it serves itself; `tauri dev` loads the page from Vite, so it is not enforced there (UNVERIFIED, from reading Tauri's source). Test it with `npm run tauri build -- --no-bundle` and run `src-tauri/target/release/patra`.

### 6b. Search (ADR-036)

- The search index holds the plain text of every opened body (and the header text of every message) in `message_search`, next to the HTML in `message_bodies`. The exposure is the same as the stored bodies: anyone with the database file can read it. The index is removed with the messages (sign-out, sync deletions, `sweep_orphans`).
- **Typed text never reaches FTS5 as syntax.** `search_query.rs` parses it and builds the query from quoted terms (quotes doubled); control characters are dropped; at most 12 terms of 64 characters. Tested with a 4,000-input fuzz through SQLite and with SQL-injection text.
- **Excerpts are text.** Rust marks matches with two private-use characters (removed from the data first, so only Rust can create them); the page splits at them and Svelte renders `<mark>` elements and text. No search result is ever inserted as HTML.
- Queries are not logged. Search is local and needs no network.

## 7. Data deletion

Sign out removes: keystore entry, Google grant (revoke), and every row for that account (`delete_account`, including its waiting changes in `pending_actions`). To start over completely, delete `~/.local/share/dev.patra.app/patra.db`; Patra recreates it.

## 8. Reporting and review checklist

When touching auth, storage, logging, or rendering, check:
- [ ] No token, secret, or full URL is logged or returned in an error.
- [ ] New keystore entries are removed on sign-out (per account).
- [ ] New per-account secrets or flags are deleted by `delete_account` (they live in `sync_state` or the keystore).
- [ ] New network calls go through `Api::get` (retry, pacing, 401 handling).
- [ ] New files holding secrets are listed in section 1.
- [ ] Update this file.
