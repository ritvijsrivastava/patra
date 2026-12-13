# Plan: Phase 5, mail actions

Status: **BUILT (steps 1 to 8), see section 10 "As built".** Tested with a fake Gmail server and in Chromium; **not yet run against real Gmail** (section 7 is the manual test). Revised to add an offline outbox (sections 3, 3b, 4). The decisions in section 8 were confirmed by the user, with the changes noted there.

Builds on: Phase 3 (reading pane, `message_get`), Phase 2 (labels in `message_labels`, `Membership`, ADR-033 for Spam and Trash). Supersedes ADR-018 (scope `gmail.readonly`) once built.

## 0. Goal and scope

Change the state of a message from Patra and have Gmail agree: archive, trash, star, read and unread, and the reverse of each. Plus a **Starred** section at the top of the list.

| In | Out (later) |
|---|---|
| Archive (remove `INBOX`) and Move to Inbox (add `INBOX`) | Permanent delete, Empty trash |
| Move to Trash (`messages.trash`) and Restore from Trash (`messages.untrash`) | Reporting spam to Google to train its filter (Gmail's API has no separate call; moving to Spam is all this does) |
| Star and Unstar (`STARRED`) | Applying or removing user labels |
| Mark as read and Mark as unread (`UNREAD`) | Select many messages and act on all of them |
| Mark as read automatically when a message is opened (not in Trash or Spam) | Undo toast |
| **An outbox**: every action works offline and is sent to Gmail later, in batches when there are many | Offline compose (the outbox here is for label changes only) |
| Mark as spam (add `SPAM`, remove `INBOX`) and Not spam (remove `SPAM`, add `INBOX`) | Keyboard shortcuts for actions (planned after Phase 5, together with multi-select) |
| A **Starred** section at the top of the list, hidden when nothing is starred | Compose, send, reply |

## 1. Actions and their Gmail calls

Every action is a label change on one message. Patra applies it locally at once and records it in an outbox; the outbox sends it to Gmail (sections 3 and 4).

| Action | Gmail call | Label effect | Offered in |
|---|---|---|---|
| Archive | `messages.modify` | remove `INBOX` | Inbox |
| Move to Inbox | `messages.modify` | add `INBOX` | Archive |
| Move to Trash | `messages.trash` | add `TRASH` (Gmail also drops `INBOX`, UNVERIFIED) | every folder except Trash |
| Restore from Trash | `messages.untrash` | remove `TRASH` | Trash |
| Mark as spam | `messages.modify` | add `SPAM`, remove `INBOX` | Inbox, Archive |
| Not spam | `messages.modify` | remove `SPAM`, add `INBOX` | Spam |
| Star | `messages.modify` | add `STARRED` | every folder |
| Unstar | `messages.modify` | remove `STARRED` | every folder |
| Mark as read | `messages.modify` | remove `UNREAD` | every folder |
| Mark as unread | `messages.modify` | add `UNREAD` | every folder |

Rules:
- The code has one `Action` enum and one pure function `Action -> (labels to add, labels to remove)`, so the table above is testable without a network. Trash and untrash are the two exceptions that use their own endpoints.
- Quota: `messages.modify`, `trash`, `untrash` cost 5 units each, like `messages.get`. `messages.batchModify` costs 50 units per call for up to 1,000 messages (section 4).
- Mark as spam and Not spam are inverses. Spam is offered only in Inbox and Archive (where Gmail's own UI offers it), not in Sent, Drafts or Trash.
- Only Gmail label ids are touched: `INBOX`, `TRASH`, `SPAM`, `STARRED`, `UNREAD`. `Folder` in `gmail/folder.rs` stays the one place that defines folder membership.

## 2. Permission change (do first, it blocks everything)

- `SCOPE` in `gmail/oauth.rs` changes from `gmail.readonly` to `gmail.modify` (a superset: reading still works).
- **Every existing account must sign in again.** Their stored token only has the read scope, so Gmail answers 403 to the first action. UNVERIFIED: the exact 403 reason (expected `insufficientPermissions`). The code maps it to a new `Error` kind that the UI shows as "Patra needs permission to change mail. Sign in again", and the existing "Sign in again" flow (ADR-034) renews the token. No new sign-in screen.
- **Google Cloud first (user confirmed):** `gmail.modify` is not yet on the consent screen. Add it under Data Access before step 1's manual test, then sign in again for every account.
- `README.md` step 4 must say to add `gmail.modify` on the consent screen (Data Access), not only `gmail.readonly`.
- `gmail.modify` is a restricted scope. An unverified app with the owner as a test user or "In production" (unverified) still works for personal use, same as today. UNVERIFIED for the account used here; step 1 finds out.
- `docs/security.md` line "cannot send, delete, or modify mail" becomes "cannot send mail or delete it permanently; it can change labels". ADR-018 is marked Superseded by the new ADR.

## 3. How an action runs (local first, with an outbox)

This reverses the first draft ("Gmail first, then store"). Reason: you asked for actions to work offline, and the app is local-first already (the UI reads only SQLite).

1. UI calls one command, `message_act(message_id, action)`.
2. `db::enqueue_action` runs **one transaction** that (a) changes the message locally (`message_labels`, `is_read`, `is_starred`) and (b) merges the change into that message's row in `pending_actions` (section 4).
3. The command returns the updated row at once. The UI shows it with no network wait.
4. In the background, Rust then tries to send that account's pending rows (section 4). Online: a second or less and the row is gone. Offline: the row waits.

Behaviour:
- **What the user sees is local state**, including while a change waits. A small marker says how many changes are waiting (section 4).
- If the removed-from-list rule applies (Trash or Spam, ADR-033), the local row **stays until Gmail confirms**, so the outbox can still find it. It is hidden from the folder lists by its labels (it no longer has `INBOX`), and deleted with `delete_messages` after the send succeeds if that folder was never requested.
- Actions do not take the per-account sync lock, so they never return `Busy`. The single connection serializes writes.
- Errors reach the UI as `{kind, message}`. New kind: `NeedsScope` (section 2). `Offline` is not shown as an error for an action: the action succeeded locally.

## 3b. Where the outbox hurts (read this before approving)

- A second source of truth can drift. Rules in section 4 keep a pending change from being overwritten by a sync.
- Last write wins. If you archive offline and Gmail's web UI starred the same message meanwhile, both end up applied (different labels). If you star offline and unstar on the web, the later send wins (yours).
- It is new schema (V5), a background task, and a new place that must obey the no-foreign-keys integrity rules. That is why the estimate grew by about 9 hours (section 6).

## 4. The outbox

**Table `pending_actions`** (schema V5, no foreign keys). One row per message, never several:

| Column | Meaning |
|---|---|
| `account_id`, `remote_id` | The message, by Gmail id (the local row may be deleted before the send) |
| `add_labels`, `remove_labels` | The **net** change, as JSON arrays of Gmail label ids |
| `seq` | Bumped on every merge |
| `created_at`, `attempts`, `last_error` | Bookkeeping |
| `sending` | Added in step 3 (ADR-039): 1 while a sender has picked the row. A merge into a row being sent records an undo instead of cancelling it, so Gmail still hears of it |

Primary key `(account_id, remote_id)`.

**Merging.** A new action is folded into the existing row for that message. Star then unstar leaves no net change and the row is deleted. Archive then Move to Inbox: same. Archive then Trash: adds `TRASH`, removes `INBOX`. The last action wins on each label.

**When it is sent** (per account, never two at once):
1. Right after each action, if online. Nothing waits on a timer, so a click reaches Gmail like it would in the web UI.
2. When the app starts.
3. After every sync run.
4. When the window reports it is back online (a hint only, like `navigator.onLine`).
5. Every 60 seconds while any row is pending (the timer stops when the table is empty). After 5 failed tries in a row it slows to every 5 minutes.

**Batches or single calls? Both, by size.** Facts: `messages.batchModify` takes up to 1,000 ids, but one add/remove set for all of them, answers with an empty body, and costs 50 quota units (about 10 single `modify` calls).

| Pending rows with the same change | Sent as |
|---|---|
| 1 to 9 | one `messages.modify` each (5 units each, returns `labelIds`) |
| 10 or more | `messages.batchModify`, chunks of 500 ids (50 units per call) |

**The choice is made by cost, not by habit.** One pure function, `plan_sends(rows) -> Vec<Send>`, groups the pending rows by identical change, then per group picks the cheaper call: `n` single calls cost `5 * n` units, one batch costs `50`, so a group of fewer than 10 goes single and a group of 10 or more goes batch (and a group over 500 is split into chunks). Different changes never share a batch, so 3 archives, 2 stars and 1 mark-read are 6 single calls (30 units), never a batch. A lone pending row is always one `modify`. Because it is a pure function, tests cover it without a network. `BATCH_MIN` (10) is the only tunable; the real quota ceiling was lower than documented for `messages.get` (see `PLAN.md`, header fetching), so tune it from `patra.log` after real use.

The worth of batching is the **catch-up after being offline** (30 archived messages become 1 call instead of 30), not the single click. For a single click, one `modify` is cheaper in quota and gives back the real labels. The threshold (10) is one constant. Rows are grouped by their exact `(add_labels, remove_labels)`.

**After a send**
- Success: delete the row **only if its `seq` is unchanged** since it was picked (the user may have acted again meanwhile; then the new row stays). A single `modify` also stores Gmail's returned `labelIds`. A batch returns nothing, so the local state that was applied at click time stands, and the next incremental sync (history events from our own change) confirms it.
- `Offline`: stop, keep every row, try later. No `attempts` increase.
- `NeedsScope` or `NeedsLogin`: stop, keep rows, show "Sign in again to send N changes". Rows are sent after the renew.
- 404 (message gone): drop the row; the sync removes the message.
- Rate limit (429, 403 `rateLimitExceeded`): the shared pacing and backoff of the account's `Api` (ADR-030) applies, so the outbox cannot overload the quota the sync also uses.
- Any other 4xx or a failed batch: retry the rows of that batch **one by one** to find the bad one. A row that fails alone 5 times is dropped, the message is re-fetched so it shows Gmail's real labels, and the UI says "1 change could not be saved".

**Sync interplay** (the risky part):
- `upsert_messages` and the incremental sync's re-fetch **re-apply the pending change on top of the labels Gmail sent**, for any message that has a row. A sync cannot undo a waiting change.
- Remote deletion (404) of a message deletes its row.
- `delete_account`, `delete_messages` also remove the rows for those messages (same transaction), and `sweep_orphans` removes rows whose message is gone. This adds `pending_actions` to the integrity rules in `PLAN.md` and `docs/database.md`. A new `db` function removes sent rows (`finish_pending`); **`AGENTS.md` lists the only places that may run `DELETE`, so this plan amends that rule and the ADR records it.**

**UI**
- A line in the sync bar: "3 changes waiting to send" with **Send now**. It shows "Sending…" while a send runs, and "1 change could not be saved" with the reason after a drop.
- No per-row marker in v1.
- Undo = do the reverse action; merging cancels the pending change if it has not been sent.

## 4b. Where the buttons are

Reading pane toolbar (all actions for the open message, only the ones that apply):

| Folder of the open list | Buttons, in this order |
|---|---|
| Inbox | Archive, Trash, Mark as spam, Star, Mark unread |
| Archive | Move to Inbox, Trash, Mark as spam, Star, Mark unread |
| Sent, Drafts | Trash, Star, Mark unread |
| Spam | Not spam, Trash, Star, Mark unread |
| Trash | Restore, Star, Mark unread |

"Mark unread" shows "Mark read" when the message is already unread. "Star" shows "Unstar" when starred. In a search result or the unified view, the buttons follow the folder the message is in (a message in several folders offers the union, in the order above).

List row: a star button at the left of each row (click toggles). Unread rows keep their current style.

After Archive, Trash, Mark as spam, Not spam, Move to Inbox, Restore: the row leaves the list and the pane shows the next message below it, or closes if there is none.

Opening an unread message marks it read, except in Trash and Spam, where it stays unread (section 8, decision 5).

## 5. The Starred section

- A section titled **Starred (N)** above the normal list. It lists starred messages **in the current folder and account scope**, newest first. With none, no section and no heading.
- A starred message appears **only in the section**, not again in the list below. The normal list query gets `is_starred = 0` added when the section is shown; its paging cursor does not change.
- The section is capped at 100 rows. Past that: "Showing 100 of N starred. Search to find others." (Keeps the screen short; the rest are still in the database.)
- Starring a message moves its row into the section at once (optimistic); unstarring moves it back to its date position.
- Not shown while searching (search keeps its own order and "best match" ranking) and not shown in Trash or Spam (starred mail there is not worth pinning).
- New `db::list_starred(scope, folder)`. It reuses the folder `Membership`, so Archive (the "has none of" rule) works the same way.
- The section collapses with one click (remembered per session only).

## 6. Steps

| # | Step | Size | Verified by |
|---|---|---|---|
| 1 | Scope change, `NeedsScope` error, README, `security.md`, ADR (supersedes ADR-018) | 2 h | Rust tests with the fake server (403 maps to `NeedsScope`); manual re-consent |
| 2 | `gmail/api.rs`: `modify_labels` (also spam), `batch_modify_labels`, `trash`, `untrash`. First check against real Gmail whether `batchModify` accepts `TRASH`; if not, trash rows are sent one by one with `messages.trash` | 3.5 h | fake-server tests: request body, returned `labelIds`, empty batch answer, 404, 429 backoff |
| 3 | `db.rs`: schema V5 `pending_actions`; `enqueue_action` (merge rules); `apply_labels`; `pending_for_account`; `finish_pending(seq)`; pending changes re-applied in `upsert_messages`; integrity updates (`delete_account`, `delete_messages`, `sweep_orphans`); `list_starred`; `is_starred = 0` on the main list | 6 h | tests: every merge case, `seq` guard, flags follow labels, sync cannot undo a pending change, no orphan rows, section and list never share a row, paging unaffected |
| 4 | `Action` enum and mapping, `message_act` in `mail.rs`, the sender (`plan_sends` grouping and cost rule, failure rules, triggers: click, start, after sync, 60 s timer, back online), register in `generate_handler!`, ADR-033 rule after a confirmed send | 6 h | tests: every action in section 1, offline then online, 25 rows become one batch, bad row isolated, Trash kept or dropped by `folder_requested`, two sends never overlap |
| 5 | Frontend: `api.ts`, toolbar in `MessagePane`, row star, Starred section | 5 h | `npm run check`, `npm test`, Chromium run of the real components |
| 6 | Pending line in the sync bar: count, Send now, "could not be saved" notice, Sign in again prompt | 1.5 h | frontend tests |
| 7 | Mark read on open (skipped in Trash and Spam), Mark unread | 1.5 h | tests plus manual |
| 8 | Docs sweep: `ipc-contract.md`, `data-flow.md`, `database.md` (V5, integrity rules), `sync-design.md`, `testing.md`, `architecture.md`, `low-level-design.md`, `codebase-walkthrough.md`, `known-issues.md`, `AGENTS.md` (the DELETE rule), `CHANGELOG.md`, `PLAN.md` | 3 h | read-through |

Total: about 29 hours of agent work (about 4 days) in 8 commits, plus a manual test. History: 1 to 2 days (first guess), 20 hours (with Starred and reverses), 29 hours (with the outbox).

## 7. Manual test (real Gmail, after step 7)

1. Sign in again for each account (new scope). Both accounts.
2. Archive an Inbox message. It leaves the Inbox, shows in Archive, and in Gmail's web UI it is out of the Inbox.
3. Move it to Inbox. Back in both places.
4. Trash it. Sync the Trash folder: it is there. Restore it. Check where it lands (settles the `trash` and `untrash` UNVERIFIED lines).
5. Star two messages. The Starred section appears with both, and they are not in the list below. Unstar both. The section disappears.
6. Open an unread message: it turns read, and Gmail shows it read. Mark unread: back.
7. Mark an Inbox message as spam: it leaves the Inbox and is in Gmail's Spam. Sync Spam, open it, press Not spam: it is back in the Inbox.
8. Turn the network off. Archive 3 messages and star 1. The list changes at once, and the bar says "4 changes waiting to send". Turn the network on: within a minute (or press Send now) the line goes, and Gmail's web UI shows the same. Check `patra.log` for how many calls were made.
9. Offline, archive a message and then Move it back to Inbox: the waiting count goes back down (merge). Star offline, then run a sync from another device that changes labels: the star is still there.
10. Offline, archive 12 messages, go online: `patra.log` shows one batch call (threshold is 10).
11. Search for a word: no Starred section, actions still work from the pane.

## 8. Decisions (confirmed by the user unless marked otherwise)

1. **Mark as spam is included**, with Not spam as its reverse. It is offered in Inbox and Archive only. A message marked as spam leaves the list; it stays on this device only if you have synced the Spam folder (ADR-033). It is not reported to Google separately.
2. **Starred section is per folder view**, hidden in search, Trash and Spam, capped at 100.
3. **Trash means "move to Trash".** No permanent delete and no Empty trash. Gmail empties Trash itself after 30 days.
4. **There is an outbox, local first.** Actions apply locally at once and are sent later (section 4): immediately when online, otherwise at start, after a sync, on reconnect, or every 60 seconds. Batches (`batchModify`) are used when 10 or more messages share the same change; fewer are sent one by one, because that is cheaper in quota and returns real labels. Not delayed on purpose: a click online is sent at once.
5. **Opening a message marks it read**, except in Trash and Spam (decided by the user: opening there leaves it unread). Mark as unread and Mark as read buttons still work there by hand. Offline it goes through the outbox like any other action.
6. **One message at a time.** `messages.batchModify` (up to 1,000 ids) is the upgrade path for multi-select.

## 9. Facts checked, and what is still unverified

- Checked: `gmail/oauth.rs` has `SCOPE = ".../gmail.readonly"`; `messages.is_starred` and `is_read` exist and are derived from `STARRED` and `UNREAD`, which are also stored in `message_labels` (`PLAN.md`, schema); ADR-033 already defines what happens to Spam and Trash messages.
- UNVERIFIED: whether Gmail removes `INBOX` itself when `SPAM` is added (the code removes it explicitly and stores whatever labels Gmail returns).
- UNVERIFIED: whether `messages.trash` removes `INBOX`, and where `untrash` leaves a message (step 4 of section 7 settles it; the code stores whatever labels Gmail returns, so the answer does not change the code).
- UNVERIFIED: the exact error Gmail returns for a token without the new scope.
- UNVERIFIED: that `messages.batchModify` accepts `TRASH` and `SPAM` as added labels (step 2 checks first; fallback is `messages.trash` one by one).
- UNVERIFIED: how `batchModify` fails when one id in the batch is bad (all rejected, or the rest applied). The plan assumes the worst (all rejected) and retries one by one.
- UNVERIFIED: the quota cost of `batchModify` (documented as 50 units; the 403 body's `quota_limit_value` is logged as for header fetching).
- UNVERIFIED: that an unverified app can request `gmail.modify` for the accounts in use.
- UNVERIFIED: that a Gmail `messages.modify` response always includes `labelIds` (documented, but not yet seen against the real service).

## 10. As built

Built in order, one step at a time, with the Rust tests, `cargo fmt`, `cargo clippy --all-targets`, `npm run check`, `npm test` and `npm run format:check` run after each. Not committed yet (the project signs commits; commit when ready).

| Step | Done | Where |
|---|---|---|
| 1 | Scope `gmail.modify`, `Error::NeedsScope`, README, `security.md`, ADR-038 | `gmail/oauth.rs`, `gmail/api.rs`, `gmail/mod.rs` |
| 2 | `modify_labels`, `batch_modify_labels`, `trash`, `untrash`; one `send` loop for GET and POST | `gmail/api.rs`, `gmail/test_support.rs` |
| 3 | Schema V5 `pending_actions`, `enqueue_action` and the merge rules, claim and finish, re-apply in `upsert_messages`, integrity, `list_starred` | `db.rs`, ADR-039 |
| 4 | `Action`, `plan_sends`, the sender, timer, commands, `message_act` | `gmail/action.rs`, `gmail/outbox.rs`, `mail.rs`, ADR-040 |
| 5 | `api.ts`, `actions.ts`, `app.act`, toolbar, row star, Starred section; `messages_starred`; `MessageView.folders` | `src/lib/*`, `mail.rs` |
| 6 | The outbox line in the sync bar: count, Send now, Sending…, sign-in prompt, dropped notice | `lib/outbox.ts`, `lib/SyncBar.svelte`, `lib/app.svelte.ts` |
| 7 | Mark read on open (not in Trash or Spam) | `lib/actions.ts` (`marksReadOnOpen`), `lib/app.svelte.ts` |
| 8 | Docs sweep, including the `AGENTS.md` DELETE rule | this commit's docs |

Deviations from the plan, and why:
- **Column `sending` in `pending_actions`** (ADR-039). Without it a cancelling merge could delete a change that is already on its way to Gmail.
- **Trash and Spam rows are never batched** (`NOT_BATCHED` in `gmail/outbox.rs`) because `batchModify` with those labels could not be checked from here (section 9, step 2). They go one by one with `messages.trash`, `untrash` and `modify`. Empty the list after checking.
- **Trash adds `TRASH` and removes `INBOX` locally** so the message leaves the Inbox at once. A trash send is `messages.trash` alone; a removed `INBOX` needs no call of its own.
- **Inbox, Sent and Drafts leave out messages that carry `SPAM` or `TRASH`** (`Membership::HasLabelButNone`, ADR-040), so a message trashed from Sent leaves the Sent list.
- **`NeedsScope` marks the account `needs_login`** so the existing "Sign in again" renews it (no new screen). Cost: KI-25.
- **A failed row is not retried inside the same send call**, so one call does not burn its five attempts.
- **The timer does nothing when no change waits**, instead of being stopped and started.
- **A cancelled change publishes the count too**: `send_account` emits `gmail-outbox` also when nothing is left to send, so the line in the sync bar goes.
- **Search results**: Archive and Move to Inbox keep the row in the list (search covers all mail except Spam and Trash); only Trash and Spam remove it.
- **Mark read on open** uses `message_act` like any action, so offline it goes through the outbox (the first draft of decision 5 said failures were silent).
- **Buttons follow the folders the message is in** (`MessageView.folders`, computed in Rust), also in a plain folder list.
- Unverified items are collected in KI-24.

