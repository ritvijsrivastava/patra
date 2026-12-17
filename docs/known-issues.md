# Known issues and gaps

Behaviour that is surprising, missing, or where code and `PLAN.md` disagree. Remove an entry (and add a changelog line) when it is fixed. Fixed entries are listed at the bottom so their IDs stay meaningful.

Severity: **High** loses data or blocks use, **Medium** wrong or confusing result, **Low** cosmetic or rare.

| ID | Severity | Title |
|---|---|---|
| KI-10 | Low | Android and non-Linux sign-in not implemented |
| KI-22 | Low | Search ignores terms under 3 characters (2-character Chinese or Japanese words, short names) |
| KI-23 | Medium | Full-text search only covers messages that were opened |
| KI-24 | Medium | Phase 5 has not been run against real Gmail: several behaviours are UNVERIFIED |
| KI-25 | Low | A send that needs a new sign-in pauses sync for that account until it signs in again |
| KI-26 | Low | A send trigger that finds a send already running is skipped; the timer catches the change within 60 seconds. The delayed send after an action is such a trigger |
| KI-27 | Low | A message that goes to Trash or Spam and is not kept locally is deleted right after Gmail confirms, even if the user acts on it in that instant |
| KI-29 | Low | Undo lives in memory for 5 seconds: a restart loses it, and the sync bar's "waiting" line shows only after the hold |
| KI-30 | Low | Phase 6 part B limits (by design); it was tested against real Gmail and works |

## KI-10
**Android and non-Linux sign-in not implemented.** `secrets::init` returns an error off Linux; `open_browser` does nothing off Linux, and `open_link` (links in messages) returns an error off Linux; Android OAuth approach is open (ADR-027).

## KI-22
**Search ignores terms under 3 characters.** The search index is a trigram index, which cannot answer terms of 1 or 2 characters. Such terms are left out and the UI lists them ("Ignored (under 3 characters): cv"). This hurts for names like `Jo`, for `cv` or `ai`, and especially for Chinese and Japanese, where words are often 1 or 2 characters. Decided in ADR-036. A scan with `LIKE` for short terms was designed (about 4 hours, in git history of `docs/plans/phase-4-search.md`, commit `d4bc776`) and can be added if it is felt.

## KI-23
**Full-text search only covers messages that were opened.** Bodies are downloaded when a message is opened (ADR-035 and Phase 3 decision 4). Subject, sender, recipients and the Gmail snippet (the first ~100 characters) are searched for every synced message, but text deeper in an unopened message is not found. The search status says "Full text covers 30 of 1,003 messages (the ones you opened)". Options when it is felt: a "download mail for search" button, or fetching the newest bodies after each sync (see the Phase 4 plan, question 3).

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
| KI-20 | The reading pane and CSP were not verified in the built app | Tested by the user in the built app (WebKitGTK) and reported as working. The CSP still applies only to the built app, not `tauri dev` |
| KI-18 | `<style>` blocks in HTML mail were dropped, so newsletters looked plain | Tested by the user in the built app. `sanitize_css::filter_stylesheet` rebuilds each `<style>` from tokens: same property allow-list as inline styles, selectors limited to types, classes, ids, attribute tests, combinators and a few pseudo-classes, `@media` kept, every other at-rule dropped, no `url()`, never a `<`. `class` and `id` attributes are now kept so the selectors match. Differs from the KI's idea (inline the rules into elements): the iframe already isolates the message, so the filtered block is kept as is, which also keeps `@media` and `:hover` |
| KI-19 | Links in plain-text mail were not clickable | Tested by the user in the built app. `lib/linkify.ts` finds `http`/`https` addresses; `PlainText.svelte` shows them as links that open in the system browser through `open_link`. Not linked: `www.` names, bare emails, addresses with a name and password (`https://trusted@evil`) |
| KI-12 | `csp` was null | Strict CSP in `tauri.conf.json` (ADR-035), guarded by `src/lib/csp.test.ts`. Only applies to the built app, not `tauri dev` (see security.md). Verified in Chromium and, by the user, in the built app |
| KI-04 | Page title was the template text | `src/app.html` title is `Patra`; window title in `tauri.conf.json` is `Patra` (`productName` and `identifier` unchanged so data paths stay) |
| KI-09 | `gmail_status` needed the network | Replaced by `accounts_list` (local) and `gmail_refresh` (network) |

## Dropped for now

Not fixed and not tracked as open (decision: 2026-12-13). Reintroduce an entry in the table above if one starts to matter. The text is kept so nothing is lost; other docs still mention these IDs.

### KI-11
**Plan says "many readers"; code has one connection.** `PLAN.md` says "one writer, many readers". `Db` is one `Mutex<Connection>`. Reads (message lists) and writes (sync) share it. Syncing several accounts in parallel serializes their writes, and a list query waits for the current batch transaction (short). Revisit with a read-only second connection if the UI stutters during a big sync.

### KI-15
**A very slow network can be reported as offline.** `Error::Offline` comes from `reqwest::Error::is_connect() || is_timeout()`. The connect timeout is 10 s and the whole-request timeout is 30 s (`CONNECT_TIMEOUT`, `REQUEST_TIMEOUT` in `gmail/mod.rs`). A connection slower than that is reported as "not connected to the internet" even though some network exists. `navigator.onLine` is only a hint. (The earlier part of this issue, up to 30 s before an unreachable network was detected, is fixed: a connect that never completes now fails as `Offline` after 10 s. UNVERIFIED whether reqwest's connect timeout also covers DNS lookup; a failing lookup normally fails fast anyway.) Possible later refinement: tell a slow network apart from no network in the message.

### KI-16
**Page-token rejection is detected by "HTTP 400 on a request with a token" (UNVERIFIED).** Gmail's exact status for a stale `pageToken` has not been observed. If it is not 400, the recovery (`Error::InvalidPageToken`, restart from page one) will not trigger and the old symptom (every sync of that folder fails) remains. Workaround: delete `folder:<ID>:page_token` from `sync_state`.

### KI-17
**One early "Sign in again" right after revoking ended with a token Google rejected (not reproduced).** During the first manual test of KI-14 the keystore entry was rewritten (08:52:27 UTC) but there was no "signed in account" log line, and Google then answered `invalid_grant: Token has been expired or revoked.` for the stored token. Checked and ruled out: keystore reads and overwrites (also across processes), the DB flag logic, network. A second attempt a few minutes later worked, and so did every later attempt. Suspected: Google's revoke had not fully taken effect when the new consent was granted (UNVERIFIED). Logging added (`1531788`) so a repeat leaves a trace. If it happens again: look in `patra.log` for `sign-in failed`, `new sign-in saved`, and Google's `invalid_grant` reason.

## KI-24
**Phase 5 has not been run against real Gmail.** Everything is tested with a fake Gmail server and the UI in Chromium with a mocked `invoke`. UNVERIFIED against the real service: (1) ~~that `messages.batchModify` accepts `TRASH` and `SPAM` as added labels~~ **verified 2026-12-14** (step A7 of `docs/plans/phase-6-multiselect-attachments.md`): batches of 10 and 14 Trash changes went through with no failure, and Spam worked as the user reported; `NOT_BATCHED` in `gmail/outbox.rs` is empty; (2) how `batchModify` fails when one id is bad (the sender assumes the whole call is rejected and retries one by one); (3) whether `messages.trash` removes `INBOX` and which labels `untrash` leaves (the sender takes the labels Gmail reports, so the local copy corrects itself after a send); (4) the exact 403 body for a missing scope (both known spellings are matched); (5) that `modify` answers with `labelIds` every time; (6) the cost of `batchModify` (documented as 50 units); (7) that an unverified app may request `gmail.modify` for the account in use. Settle them with the manual test in `docs/plans/phase-5-actions.md` section 7 and `patra.log`.

## KI-25
**A send that needs a new sign-in pauses sync for that account.** `NeedsLogin` and `NeedsScope` from the outbox mark the account `needs_login` (ADR-040), which is what the existing "Sign in again" renews. Until then unified sync skips the account, although reading would still work with the old read-only token. Waiting changes stay in the outbox and go out after the sign-in.

## KI-26
**A trigger can be skipped.** A send for an account takes a lock without waiting. A trigger (the delayed send after an action, a finished sync) that finds a send running does nothing: the running send loops while it makes progress, and the 60-second timer sends anything it missed. The window is small (a change enqueued just after the running send's last check). Since Phase 6 a change also has to be older than the 5-second undo hold (ADR-042): a running send decides what is ready when it starts, so a change that becomes ready during it waits for the next trigger, at most 60 seconds.

## KI-27
**A trashed message is forgotten right after Gmail confirms.** When Trash or Spam was never synced, the local copy of a message that now carries that label is deleted after the send is confirmed (ADR-033), unless a newer change is waiting. An action on it in the instant between the confirmation and the delete is lost with it (the sync would have removed the message anyway).

## KI-29
**Undo is short-lived.** (1) The undo token is kept in memory for 5 seconds (`UndoStore`). A change made in the last seconds before the app closes is already saved and goes out at the next start, but its undo is gone (a decision, plan part A, decision 12). (2) The toast text counts the messages asked for, not those that changed: "Starred 3 messages." for a selection where one was already starred. Undo reverses only what changed. (3) An action reaches the outbox count (`gmail-outbox`, "N changes waiting to send") only when the delayed send runs, about 5.25 seconds later, so the line and **Send now** do not appear during the hold. (4) Undo of a message whose waiting row a sender has just picked (the 5-second mark) is recorded and sent, so Gmail may briefly show the changed state before the undo. Found while building Phase 6 part A; nothing to fix before use.

## KI-30
**Phase 6 part B was tested by the user against real Gmail (2026-12-14) and works.** Before that it was tested with a fake Gmail and the UI in Chromium with a mocked `invoke`. These assumptions were made without a log to confirm them, so keep them in mind if something breaks: (1) that `messages.attachments.get?fields=size,data` answers `{size, data}` with base64url data; (2) that a stale `attachmentId` answers 404 (and that the id really can change between fetches, as the docs say); the sender then finds the part again by `partId`; (3) that `partId` is always present in `format=full` (a message without it would give no `part_id`, and an old body with such a picture would be downloaded again at every open); (4) which small attachments Gmail sends inline in the message. Settle them with the manual test in `docs/plans/phase-6-multiselect-attachments.md` (section 4, part B) and `patra.log`.

Limits that are by design, not bugs:
- **Save all** leaves out every attachment that is `is_inline` (a `Content-ID` with `Content-Disposition: inline`), also one the HTML does not show; its own **Save** button still saves it.
- A `cid:` picture is not shown when its Content-ID has characters outside letters, digits and `@ . _ - + = ~ %`, is over 1 MB, is beyond the 20th, is not a PNG, JPEG, GIF or WebP, or Gmail refused it; it shows its alt text.
- An old body (saved before V7) gets its `cid:` pictures only when it is opened while the app has talked to Google since it started; offline it opens as before, without them.
- A row saved before V7 has no `part_id` and is found again by file name and size, which can pick the wrong file when a message has two with the same name and size.
- An attachment id in the UI (`StoredAttachment.id`) can name another attachment after the body is saved again; the UI clears its save state whenever a message opens.
- A message whose pictures cannot be fetched because of `offline`, `needs_login` or `needs_scope` is not stored; it opens again once the cause is gone.

## KI-21 (fixed)
**`cid:` inline images were not shown.** Mail that embeds images from its own attachments (`<img src="cid:...">`) showed a blank spot, because the sanitizer dropped the image source. Fixed in Phase 6 part B (ADR-043): the sanitizer keeps a marker, the bytes are fetched and stored in `attachments.data` when the body is downloaded, and each marker becomes a `data:` image when the message is opened. Messages opened before are downloaded once more when opened online.

## KI-28 (fixed)
**`messages.trash` and `untrash` failed with 411 Length Required against real Gmail.** A POST without a body was sent without `Content-Length`, and Google refuses that. The fake server did not check it, so the tests passed. Fixed in `Api::send` (`Content-Length: 0` for a bodiless POST); the fake server now records the header and a test requires it. Changes that failed five times before the fix were dropped and their messages refetched, so they showed their Gmail labels again: do those actions again. The log also printed the whole HTML error page; `error_message` now cuts a non-JSON body to 200 characters.

