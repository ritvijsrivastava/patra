# Known issues and gaps

Behaviour that is surprising, missing, or where code and `PLAN.md` disagree. Remove an entry (and add a changelog line) when it is fixed. Fixed entries are listed at the bottom so their IDs stay meaningful.

Severity: **High** loses data or blocks use, **Medium** wrong or confusing result, **Low** cosmetic or rare.

| ID | Severity | Title |
|---|---|---|
| KI-04 | Low | Page title still the template text |
| KI-06 | Low | Any spam/trash folder state counts as "synced" for filtering |
| KI-10 | Low | Android and non-Linux sign-in not implemented |
| KI-11 | Low | Plan says "many readers"; code has one connection |
| KI-12 | Low | `csp` is null |
| KI-14 | Low | "Sign in again" can add a different account instead of renewing the flagged one |
| KI-15 | Low | Offline detection can take up to 30 s and may misclassify a slow network |
| KI-16 | Low | Page-token rejection is detected by "HTTP 400 on a request with a token" (UNVERIFIED) |

## KI-04
**Page title still the template text.** `src/app.html` has `<title>Tauri + SvelteKit + Typescript App</title>`. The window title is `patra` (from `tauri.conf.json`), so the page title is mostly invisible.

## KI-06
**Any spam/trash folder state counts as "synced" for filtering.** `incremental` uses `folder_state(...).is_some()`. A folder in state `in_progress` (started, not finished) also stops spam/trash messages being dropped. Probably intended (user asked for it), but it is not the same as `done`.

## KI-10
**Android and non-Linux sign-in not implemented.** `secrets::init` returns an error off Linux; `open_browser` does nothing off Linux; Android OAuth approach is open (ADR-027).

## KI-11
**Plan says "many readers"; code has one connection.** `PLAN.md` says "one writer, many readers". `Db` is one `Mutex<Connection>`. Reads (message lists) and writes (sync) share it. Syncing several accounts in parallel serializes their writes, and a list query waits for the current batch transaction (short). Revisit with a read-only second connection if the UI stutters during a big sync.

## KI-12
**`csp` is null.** `tauri.conf.json` sets no Content Security Policy. Fix before rendering mail. See [security.md](security.md).

## KI-14
**"Sign in again" can add a different account instead of renewing the flagged one.** The button runs the generic browser sign-in. If the user picks another Google account, a new account row is created and the flagged one stays flagged. There is no check that the email matches. Fix: pass the expected email as Google's `login_hint`, and warn when the returned email differs.

## KI-15
**Offline detection can take up to 30 s and may misclassify a slow network.** `Error::Offline` comes from `reqwest::Error::is_connect() || is_timeout()`. When the route silently drops packets, the 30 s client timeout must pass first. A very slow connection that times out is reported as "offline". `navigator.onLine` is only a hint.

## KI-16
**Page-token rejection is detected by "HTTP 400 on a request with a token" (UNVERIFIED).** Gmail's exact status for a stale `pageToken` has not been observed. If it is not 400, the recovery (`Error::InvalidPageToken`, restart from page one) will not trigger and the old symptom (every sync of that folder fails) remains. Workaround: delete `folder:<ID>:page_token` from `sync_state`.

---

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
| KI-09 | `gmail_status` needed the network | Replaced by `accounts_list` (local) and `gmail_refresh` (network) |
