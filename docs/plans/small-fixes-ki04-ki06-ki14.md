# Plan: KI-14, KI-04, KI-06

Status: **IMPLEMENTED.** KI-04 (commit `dd5c259`), KI-06 (`c6b4f83`), KI-14 (this change). Section 7 lists deviations. KI-14 was verified manually with two real Google accounts.
Issues: see [../known-issues.md](../known-issues.md).

| Order | Issue | One-line change | Size |
|---|---|---|---|
| 1 | KI-04 page title | `<title>Patra</title>`, window title `Patra` | about 10 min |
| 2 | KI-06 spam/trash "synced" rule | Keep the rule, make it explicit, test it, document why (see section 3: the "fix" would lose data) | about 40 min |
| 3 | KI-14 "Sign in again" can add a different account | `login_hint` plus an email check; reject a mismatch | about 1.5 h |
| | Docs, changelog, 3 commits | | about 30 min |

Total: about 3 hours of agent work, plus your review and a short manual test for KI-14.

Suggested order is easiest first. Each issue is its own commit, so any one can be dropped or reverted alone.

---

## 1. KI-04: page title

### Problem
`src/app.html` has `<title>Tauri + SvelteKit + Typescript App</title>`. The native window title is `patra` (lower case) from `tauri.conf.json`.

### Facts checked
- The native window title comes from `tauri.conf.json` (`app.windows[0].title`). Tauri does not copy `document.title` into the native window (UNVERIFIED in this app; the manual check below settles it). So `app.html` matters mainly for browser-based dev (`npm run dev`) and any future web view of the page.
- `productName: "patra"` and `identifier: "dev.patra.app"` also name the bundle and data folders (`~/.local/share/dev.patra.app`). **Do not change them.**

### Changes
| File | Change |
|---|---|
| `src/app.html` | `<title>Patra</title>` |
| `src-tauri/tauri.conf.json` | `app.windows[0].title`: `"patra"` to `"Patra"` |

### Not in this change (optional, say if you want it)
- Leftover template files in `static/`: `svelte.svg`, `tauri.svg`, `vite.svg` (only `favicon.png` is referenced). Safe to delete, but unrelated to the title.
- A dynamic title (for example the active scope). Not needed now.

### Verify
1. `npm run check` and `npm run build` pass.
2. `npm run tauri dev`: the window title reads `Patra`.

### Docs
`known-issues.md` (move KI-04 to Fixed), `CHANGELOG.md`.

---

## 2. KI-06: spam/trash "synced" rule

### What the code does today (`gmail/sync.rs`, `incremental`)
```rust
let spam_synced  = folder_state(db, account_id, &Folder::Label("SPAM".into())).await?.is_some();
let trash_synced = folder_state(db, account_id, &Folder::Label("TRASH".into())).await?.is_some();
// ...
let hidden = (has(m, "SPAM") && !spam_synced) || (has(m, "TRASH") && !trash_synced);
```
`is_some()` is true for `in_progress` as well as `done`. KI-06 asks whether that is wrong.

### Why requiring `done` would lose data
Rule if changed to `done` only. Scenario:
1. The user starts syncing Spam. Page 1 is stored (message X is in it). The state is `in_progress`, the saved page token points at page 2. The app closes.
2. Later the Inbox sync runs `incremental`. A change event touches X (a label change). X is already stored, so it is fetched, carries `SPAM`, and `spam_synced` is false (not `done`). X is dropped from SQLite.
3. The user resumes the Spam sync. It continues at page 2. X was on page 1 and is never listed again.
4. Spam is marked `done` **without X**. X stays missing until the user presses Sync on Spam again (a refresh lists from page one).

With `is_some()` that cannot happen: once the user has asked for the folder, its messages are kept.

### Conclusion
The current behaviour is the safer one and matches the intent ("the user asked to see this folder"). KI-06 is a naming and documentation problem, not a bug: the variable is called `*_synced` but means "the user has started syncing this folder".

### Options
| Option | What | Verdict |
|---|---|---|
| **A (recommended)** | Keep the behaviour. Rename, document, add tests, record the reason as an ADR. Mark KI-06 "by design". | Safe, small. |
| B | Require `done`. | Loses data in the scenario above unless a new repair step is added (re-list folders left `in_progress` after dropping). Extra complexity for no user benefit. Not recommended. |
| C | Add a distinct "started" marker in `sync_state`. | Same behaviour as A with more state. Not needed: `folder:<ID>:state` already says it. |

### Changes (option A)
| File | Change |
|---|---|
| `gmail/sync.rs` | Add a helper `folder_requested(db, account_id, label) -> Result<bool, Error>`: true if the folder's state exists (`in_progress` or `done`). Use it for SPAM and TRASH in `incremental`. Rename the locals to `spam_requested`, `trash_requested`. Doc comment: why `in_progress` counts (the scenario above). |
| `gmail/sync.rs` tests | New tests listed below. |
| `docs/decisions.md` | New ADR-033: "Spam and Trash are kept once the user started syncing them". |
| `docs/sync-design.md` | Section 3.5 step 5 and a note on the data-loss scenario. |
| `docs/known-issues.md` | Move KI-06 to Fixed with "by design, made explicit". |

### Tests (all in `sync.rs`, fake Gmail server, same setup as the existing spam test)
| Test | Setup | Expect |
|---|---|---|
| `incremental_sync_keeps_spam_while_the_spam_folder_is_in_progress` | Spam state `in_progress`, a stored message that moved to spam | message kept |
| `incremental_sync_keeps_trash_once_the_trash_folder_was_synced` | Trash state `done`, stored message moved to trash | message kept |
| `incremental_sync_keeps_trash_out` | No Trash state, a new message that arrives in trash and a stored one that moved there | not stored, stored one removed |
| (existing) `incremental_sync_keeps_spam_out`, `..._once_the_spam_folder_was_synced` | | still pass unchanged |

### Verify
`cargo test` (all existing plus 3 new). No UI change, no manual test needed.

---

## 3. KI-14: "Sign in again" can add a different account

### Problem
The "Sign in again" button for a flagged account runs the generic browser sign-in. If the user chooses another Google account, a new account row is created and the flagged one stays flagged. Nothing compares the email.

### Facts checked
- Google's `login_hint` query parameter takes an email address and preselects or prefills that account. It is a **hint only**: the user can still pick another account. So the app must also **verify** the email it gets back.
- Today `gmail_login` takes no arguments, calls `profile()` after the token exchange, lower-cases the email, then `upsert_account`, saves the token, replaces the session, clears `needs_login`.
- Accounts are keyed by lower-case email (`upsert_account`). The stored email came from the same `profile()` call, so a lower-case string comparison is exact.
- "Sign in again" appears once, in `AccountBar.svelte`. The other entry points (`+ Add account`, "Sign in with Google" on the empty screen) must keep accepting any account.

### Design
`gmail_login` gets an optional account id: `gmail_login(accountId?: number)`.

| Case | Behaviour |
|---|---|
| `accountId` absent (+ Add account, first sign-in) | As today. No hint, any account accepted. |
| `accountId` present | Look up the account (`require_account`). Add `login_hint=<its email>` to the Google URL. After `profile()`: if the returned email (lower-cased) differs, **stop**: return `Error::WrongAccount { expected, got }`. Nothing is written: no account row, no keystore entry, no session change, flag unchanged. If equal, continue as today. |

Decisions inside this design:
1. **Reject, do not add as a new account** (default; see question 1). The button says "Sign in again" for a specific account, so a different account is a mistake. The error message tells the user how to add one deliberately.
2. **Do not revoke the wrong token.** It exists only in memory and is dropped. Revoking at Google might revoke the whole grant for that user and client, which could break an already added healthy account with the same email (UNVERIFIED how Google scopes revocation). Leaving an unused grant at Google is harmless and the user can remove it in their Google account settings.
3. **Verification is a pure function** `check_signed_in_as(expected: Option<&str>, got: &str) -> Result<(), Error>`, so it is unit tested without a Tauri `AppHandle`.
4. **A new error kind**, `wrong_account`, so the UI can show a precise message. Extends ADR-029.
5. The login still takes `LoginLock`; it does not need the account lock (a flagged account is skipped by sync).

### Backend changes
| File | Change |
|---|---|
| `gmail/oauth.rs` | `auth_url(cfg, redirect_uri, state, challenge, login_hint: Option<&str>)`. Appends `login_hint` only when given. Update the one caller. |
| `gmail/mod.rs` | `Error::WrongAccount { expected: String, got: String }`; `kind()` returns `"wrong_account"`; `Display`: "You signed in as {got}, but this account is {expected}. Choose {expected} in the Google sign-in, or use + Add account to add {got}." |
| `gmail/mod.rs` | `gmail_login(app, db, sessions, login, account_id: Option<i64>)`. When `Some`: `require_account` first (unknown id → existing "unknown account" error), pass its email as the hint, and call `check_signed_in_as` right after `profile()` and before `upsert_account`. |
| `gmail/mod.rs` | New private `check_signed_in_as`. Log the mismatch at info level with both emails (emails are not secrets; no tokens). |

### Frontend changes
| File | Change |
|---|---|
| `src/lib/api.ts` | `AppError.kind` gains `"wrong_account"`. `login(accountId?: number)` sends `{ accountId }`. |
| `src/lib/app.svelte.ts` | New action `signInAgain(accountId: number)` using `#run("login", ...)` with `api.login(accountId)`. `addAccount()` stays unchanged. |
| `src/lib/AccountBar.svelte` | "Sign in again" calls `app.signInAgain(account.id)`. |
| Error display | No change needed: `error.message` already renders the new text in the red line. |

### Tests
| Test | Where | Expect |
|---|---|---|
| `check_signed_in_as` accepts a matching email, ignoring case | `gmail/mod.rs` tests | `Ok` |
| `check_signed_in_as` rejects a different email | same | `Err(WrongAccount)` with both emails in the message |
| `check_signed_in_as(None, ..)` accepts anything | same | `Ok` |
| `WrongAccount` serializes with kind `wrong_account` | same (extend `errors_serialize_as_kind_and_message`) | kind and message |
| `auth_url` adds `login_hint` only when given, and encodes `@` | `gmail/oauth.rs` tests (none exist for `auth_url` today; also assert the existing parameters stay) | query contains `login_hint=me%40example.com`, absent when `None` |
| `npm run check`, `npm run build` | frontend | pass |

Not unit-testable here: the full `gmail_login` (needs an `AppHandle`, the browser, and Google). Covered by the manual test.

### Manual test (about 10 minutes, needs two Google accounts A and B, both added)
1. Revoke A's access in Google's security settings, press Sync: A shows "sign in needed".
2. Click **Sign in again** on A. Expect Google to open with A prefilled.
3. Choose **B** instead. Expect a red message "You signed in as B, but this account is A...". Expect: no new tab, A still flagged, B still works (press Sync on B to confirm the token for B is untouched).
4. Click **Sign in again** on A and sign in as A. Expect the flag to clear and Sync to work.
5. Click **+ Add account** and sign in as B again (already added). Expect no error (renews B, as today) and no duplicate tab.

### Docs
| Doc | Change |
|---|---|
| `decisions.md` | ADR-034: sign-in verifies the expected account. Extend ADR-029 with the new kind. |
| `ipc-contract.md` | `gmail_login` args (`accountId?`), new error kind and message. |
| `security.md` | Add the mismatch check to the sign-in protections; note the unrevoked wrong grant. Remove the "does not check the email" gap. |
| `data-flow.md` | Sign-in diagram: the optional hint and the email check. |
| `low-level-design.md`, `codebase-walkthrough.md` | `gmail_login`, `auth_url`, error table. |
| `testing.md` | New tests. |
| `known-issues.md` | Move KI-14 to Fixed. |

---

## 4. Order of work and commits

| Step | Commit message (plain imperative, repo style) |
|---|---|
| 1 | `Fix page and window title` (KI-04) |
| 2 | `Make the spam and trash retention rule explicit and tested` (KI-06) |
| 3 | `Verify the account on sign-in again` (KI-14) |

Each step ends with `cargo test` and `npm run check` green, its docs updated, and its `CHANGELOG.md` line added. Per `AGENTS.md`, docs ship in the same commit as the code.

## 5. Risks
| Risk | Mitigation |
|---|---|
| Google ignores `login_hint` in some account-chooser states | The email check is the real guard; the hint is only convenience |
| Email forms differ (for example `googlemail.com`) between hint and profile | The stored email came from `profile()` itself, so it matches what `profile()` returns next time |
| A user wants to switch a flagged account to a different Google account | The error text points to **+ Add account**; they can then sign out the old one |
| Not verifying the `done`-only alternative for KI-06 against real Gmail | Option A does not change behaviour, so there is nothing new to verify |

## 6. Questions (defaults in brackets)

1. **Mismatch on "Sign in again": reject, or offer to add it as a new account?** [Reject with the message above. Adding stays a separate, deliberate action.]
2. **KI-06: option A (keep the rule, make it explicit) or option B (require `done`)?** [A, because B loses data; see section 2.]
3. **Window title casing: `Patra`?** [Yes. The lower-case `patra` stays in `productName` and `identifier` so data paths do not change.]

## 7. As built

| Plan said | As built |
|---|---|
| Three commits | KI-04 and the plan file shared the first commit (`dd5c259`); KI-06 and KI-14 each have their own. |
| KI-06: 3 new tests | 3 new tests (`sync.rs`), via one helper `sync_with_a_label_change_on`. The test fake labels ids starting with `trash` as `TRASH`. A temporary strict rule made the in-progress test fail, then was reverted. |
| KI-14: `check_signed_in_as` plus `auth_url` tests | Both done. Also extended the error serialization test. 87 Rust tests in total (was 81). |
| KI-14: new action `signInAgain` | Done; the button shows "Waiting for browser…" while the sign-in runs. |
| Manual test for KI-14 | Run with two real accounts; all passed. It also found a stale red sync error after signing in again (fixed in `2da11fa`) and one unexplained early failure (KI-17). |
| Questions 1 to 3 | Answered with the defaults: reject a mismatch, keep the KI-06 rule and make it explicit, window title `Patra`. |
