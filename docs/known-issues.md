# Known issues and gaps

Behaviour that is surprising, missing, or where code and `PLAN.md` disagree. Remove an entry (and add a changelog line) when it is fixed. Fixed entries are listed at the bottom so their IDs stay meaningful.

Severity: **High** loses data or blocks use, **Medium** wrong or confusing result, **Low** cosmetic or rare.

| ID | Severity | Title |
|---|---|---|
| KI-10 | Low | Android and non-Linux sign-in not implemented |
| KI-11 | Low | Plan says "many readers"; code has one connection |
| KI-15 | Low | A very slow network can be reported as offline |
| KI-16 | Low | Page-token rejection is detected by "HTTP 400 on a request with a token" (UNVERIFIED) |
| KI-17 | Low | One early "Sign in again" right after revoking ended with a token Google rejected (not reproduced) |
| KI-18 | Low | `<style>` blocks in HTML mail are dropped, so some newsletters look plain (planned for after Phase 3) |
| KI-19 | Low | Links in plain-text mail are not clickable (planned for after Phase 3) |
| KI-20 | Medium | The reading pane and CSP are not yet verified in the built app (WebKitGTK); the CSP is not enforced by `tauri dev` |
| KI-21 | Low | `cid:` inline images in mail are not shown (the sanitizer drops them) |

## KI-10
**Android and non-Linux sign-in not implemented.** `secrets::init` returns an error off Linux; `open_browser` does nothing off Linux, and `open_link` (links in messages) returns an error off Linux; Android OAuth approach is open (ADR-027).

## KI-11
**Plan says "many readers"; code has one connection.** `PLAN.md` says "one writer, many readers". `Db` is one `Mutex<Connection>`. Reads (message lists) and writes (sync) share it. Syncing several accounts in parallel serializes their writes, and a list query waits for the current batch transaction (short). Revisit with a read-only second connection if the UI stutters during a big sync.

## KI-15
**A very slow network can be reported as offline.** `Error::Offline` comes from `reqwest::Error::is_connect() || is_timeout()`. The connect timeout is 10 s and the whole-request timeout is 30 s (`CONNECT_TIMEOUT`, `REQUEST_TIMEOUT` in `gmail/mod.rs`). A connection slower than that is reported as "not connected to the internet" even though some network exists. `navigator.onLine` is only a hint. (The earlier part of this issue, up to 30 s before an unreachable network was detected, is fixed: a connect that never completes now fails as `Offline` after 10 s. UNVERIFIED whether reqwest's connect timeout also covers DNS lookup; a failing lookup normally fails fast anyway.) Possible later refinement: tell a slow network apart from no network in the message.

## KI-16
**Page-token rejection is detected by "HTTP 400 on a request with a token" (UNVERIFIED).** Gmail's exact status for a stale `pageToken` has not been observed. If it is not 400, the recovery (`Error::InvalidPageToken`, restart from page one) will not trigger and the old symptom (every sync of that folder fails) remains. Workaround: delete `folder:<ID>:page_token` from `sync_state`.

## KI-17
**One early "Sign in again" right after revoking ended with a token Google rejected (not reproduced).** During the first manual test of KI-14 the keystore entry was rewritten (08:52:27 UTC) but there was no "signed in account" log line, and Google then answered `invalid_grant: Token has been expired or revoked.` for the stored token. Checked and ruled out: keystore reads and overwrites (also across processes), the DB flag logic, network. A second attempt a few minutes later worked, and so did every later attempt. Suspected: Google's revoke had not fully taken effect when the new consent was granted (UNVERIFIED). Logging added (`1531788`) so a repeat leaves a trace. If it happens again: look in `patra.log` for `sign-in failed`, `new sign-in saved`, and Google's `invalid_grant` reason.

## KI-18
**`<style>` blocks in HTML mail are dropped.** Only `style=` attributes are kept, filtered by an allow-list (plan section 5a). Mail that relies on `<style>` looks plainer. Not built yet: Phase 3 is not started. Planned follow-up: parse the blocks and inline the safe rules into elements. Decided to do this after Phase 3.

## KI-19
**Links in plain-text mail are not clickable.** Plain text is shown in a `<pre>`. Planned follow-up: turn `http`/`https` URLs into links opened in the system browser. Decided to do this after Phase 3.

---

## KI-20
**The reading pane and CSP are not yet verified in the built app.** Everything was verified with automated tests and, for the iframe and CSP, in Chromium 158 with a throwaway harness. Tauri on Linux uses WebKitGTK, and `tauri dev` does not enforce the CSP (Tauri adds it to assets it serves itself; UNVERIFIED, from reading its source). Manual test: `npm run tauri build -- --no-bundle`, run `src-tauri/target/release/patra`, then the checklist in docs/plans/phase-3-message-view.md section 11. If a message shows no colours, see ADR-035 (style nonce).

## KI-21
**`cid:` inline images are not shown.** Mail that embeds images from its own attachments (`<img src="cid:...">`) shows a blank spot, because the sanitizer drops any image source that is not a `data:` raster or a remote URL. The attachment list records `content_id` and `is_inline`, so a later change can resolve them after attachment download exists.

## Fixed

| ID | Was | Fixed by |
|---|---|---|
| KI-01 | Pacing reset on every command | `gmail::session::Sessions`: one `Api` per account for the app's lifetime (ADR-030) |
| KI-02 | Offline start showed an error instead of local state | Local-first `accounts_list`; `Error::Offline`; last-known totals in `sync_state` (ADR-031) |
| KI-03 | Overlapping syncs not prevented in Rust | `AccountLocks` + `Error::Busy` (ADR-030) |
| KI-05 | A second Google account was unreachable after sign-in | Multi-account UI, no more `first_account` (ADR-028) |
| KI-07 | A rejected page token had no recovery | `Error::InvalidPageToken`, restart from page one in `sync_folder` (see KI-16 for the open caveat) |
| KI-08 | One failed fetch aborted the whole batch | `Fetched.error`: partial results are stored first; bad messages skipped |
| KI-13 | Multi-account change not run in a Tauri window or against real Gmail | Manual run of the checklist (plans/multi-account-and-fixes.md section 7 and the extended list): reported by the user as all working as expected |
| KI-14 | "Sign in again" could add a different account instead of renewing the flagged one | `login_hint` plus an email check; a different account is rejected with `wrong_account` before anything is saved (ADR-034). Verified manually with two real Google accounts (renew, wrong account, stale error cleared) |
| KI-06 | Spam/trash "synced" rule counted `in_progress` | By design, made explicit: renamed to `folder_requested`, documented, tested (ADR-033). Requiring `done` would lose data |
| KI-12 | `csp` was null | Strict CSP in `tauri.conf.json` (ADR-035), guarded by `src/lib/csp.test.ts`. Only applies to the built app, not `tauri dev` (see security.md). Verified in Chromium, not yet in WebKitGTK |
| KI-04 | Page title was the template text | `src/app.html` title is `Patra`; window title in `tauri.conf.json` is `Patra` (`productName` and `identifier` unchanged so data paths stay) |
| KI-09 | `gmail_status` needed the network | Replaced by `accounts_list` (local) and `gmail_refresh` (network) |
