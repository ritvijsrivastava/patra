# Plan: Phase 6, multi-select actions, undo, and attachments

Status: **Part A built, A7 done (checked against real Gmail), and tested by the user. Part B built (B1 to B7), tested with a fake Gmail and Chromium, and tested by the user on real Gmail: working (KI-30 closed).** See "As built" at the end. Revised after the user's answers (section 1). All open questions are answered (section 3).

Builds on: Phase 5 (`Action`, the outbox, `enqueue_action`, `plan_sends`), Phase 3 (bodies, sanitizer, `attachments` table), ADR-035 (rendering mail).

## 0. Goal and scope

| In | Out (later) |
|---|---|
| **A.** Select many messages and act on all of them (the same actions as for one message, per folder) | Keyboard shortcuts for actions (chosen later) |
| **A.** An **undo** toast for 5 seconds after an action. Changes are held back from Gmail for those 5 seconds | Undo after the 5 seconds |
| **B.** Save an attachment to disk, and **Save all** attachments of a message | Open an attachment from Patra |
| **B.** Show `cid:` inline images in mail (fixes KI-21) | Previewing attachments, thumbnails |
| | Select all messages beyond the loaded rows |
| | Sending attachments (compose) |

## 1. Decisions from the user

1. Attachments are saved straight to the Downloads folder, with no dialog.
2. After saving there is a **Show folder** button only, no **Open**.
3. Messages opened before this change are downloaded again once when opened online, so their `cid:` images appear.
4. Every row has a checkbox, always visible. Clicking even one checkbox switches the list to **select mode** ("Select mode" under A).
5. There is an undo, with a **5-second buffer before the change is synced to the server**. Undo is allowed and shown only during those 5 seconds. After that the change is sent and undo is gone. The undo message can be dismissed.
6. Inline image limits: 1 MB per image, 20 per message.
7. Order: A first, then B.
8. A **Save all** button downloads every attachment of a message at once.
9. **Every action shows the undo toast**, single or bulk, including a single Star or read change.
10. **Send now** skips the 5-second hold and hides the toast.
11. **Save all** saves every attachment except inline images shown in the body, into a new folder in Downloads named after the subject.
12. A change made just before the app is closed is saved locally and sent at the next start; the undo is gone.
13. Ticking the first checkbox closes the reading pane.
14. The automatic mark read when a message is opened shows **no undo toast** (the user did not take that action). It is still held for 5 seconds like any change.
15. **One table.** Inline image bytes live in a nullable `attachments.data` column, not in a second table (changed after the first draft: `save_body` deletes and re-inserts the `attachments` rows, so their ids change on every body save, and a second table keyed by `attachment_id` would be orphaned by the re-download in B5). No stored `mime_type` for the bytes: the type is taken from the magic bytes at read time.

## A. Multi-select, undo (about 20 hours)

### A: which actions a selection allows

Every selected row is in the same folder, so the bar offers the buttons that folder has for one message (Phase 5, `lib/actions.ts` `FOLDER_ACTIONS`).

| Folder | Bulk actions |
|---|---|
| Inbox | Archive, Trash, Mark as spam, Star, Mark read/unread |
| Archive | Move to Inbox, Trash, Mark as spam, Star, Mark read/unread |
| Sent, Drafts | Trash, Star, Mark read/unread |
| Spam | Not spam, Trash, Star, Mark read/unread |
| Trash | Restore, Star, Mark read/unread |
| Search results | Trash, Star, Mark read/unread only |

Rules:
- **Toggles.** The bar shows **Star** if any selected message is unstarred and **Unstar** only when all are starred. It shows **Mark read** if any is unread and **Mark unread** only when all are read. **Star** on a mixed selection changes only the messages that need it.
- **Search results** carry no folder, so only actions valid for every result are offered. Archive, Mark as spam and Move to Inbox are not.
- **After a move** (Archive, Trash, Mark as spam, Move to Inbox, Restore, Not spam): the rows leave the list, the selection clears, and select mode ends. In search results only Trash leaves the list.
- **After Star or read changes:** the rows stay and the selection stays, so actions can be chained.
- **The Starred section** counts as part of the list: its rows and the list's rows can be selected together.
- **Limit:** at most 500 messages per action. **Select all** selects the loaded rows only and says so ("Selected 50 loaded messages").
- Works offline like any action. The outbox groups 10 or more identical changes into one `messages.batchModify`.

### A: select mode

- Every row has a checkbox, always visible (next to the star).
- **Clicking a checkbox switches to select mode.** In select mode a click on a row toggles its checkbox and does not open the message. The selection bar shows above the list with the count, the actions in the table above, **Select all loaded** and **Clear**.
- Select mode ends when the selection is empty (last box unchecked, **Clear**, Escape, or after a move). It also ends and clears when the folder, the account scope or the search changes.
- **Entering select mode closes the reading pane.** Selecting many and reading one are separate modes.
- Shift+click on a checkbox selects the range from the last clicked row.
- Accessibility: the checkbox has a label ("Select <subject>"), the bar is `role="toolbar"`, the count is announced politely.

### A: undo and the 5-second hold

**What the user sees.** After an action a toast appears: "Archived 3 messages. **Undo** ×". It shows for 5 seconds, then disappears. **Undo** reverses the action. **×** dismisses the toast (undo is then no longer offered; the change is still sent when the 5 seconds are over). A new action replaces the toast. The list changes at once, as in Phase 5: only the sending is held back.

**How the hold works.**
1. `pending_actions` gets a column `updated_at_ms` (schema V6), set on creation and on every merge.
2. `claim_pending` takes a time and picks only rows older than the 5-second hold (`UNDO_HOLD`). A change younger than that is not sent by any trigger: the timer, a sync, app start and the browser `online` event all skip it.
3. After an action the app schedules one send for 5 seconds later (plus a small margin), instead of sending at once. Several actions schedule several sends; a send that finds nothing old enough does nothing, and the lock rule from Phase 5 still holds.
4. **Send now** sends everything, held or not, and hides the toast: the user asked for it.
5. If the app is closed in the 5 seconds, the change is already saved locally and is sent at the next start. The undo is gone.

**How undo works.**
1. `message_act` and the new bulk command return, besides the updated rows, an `undo` token `{ id, expires_in_ms }`. Rust keeps the token in memory for 5 seconds (`UndoStore`) with the changes that were **actually made** to each message (a star on an already starred message changed nothing and is not undone).
2. `message_undo(id)` applies the reverse change to each message through the same `enqueue` path. A change still waiting is cancelled by the merge rules: nothing was sent, nothing will be. If the token has expired Rust answers with the error kind `expired` ("Too late to undo"). If the send had just been picked up (a race at the 5-second mark), the merge records the undo and it is sent, so Gmail still ends up right.
3. After an undo the UI reloads the first page of the list, so the rows return to their place.

**Which actions show the toast:** every action, single or bulk: Archive, Trash, Mark as spam, Move to Inbox, Restore, Not spam, Star, Unstar, Mark read, Mark unread. The text names the action and the count: "Archived 3 messages.", "Starred.", "Marked as read." The one exception, decided by the user (decision 14), is the automatic mark read when a message is opened: it shows no toast and offers no undo (it is still held for 5 seconds like any change). With one toast at a time, a new action replaces the toast, and the earlier action can no longer be undone from the screen; it is sent when its 5 seconds are over.

**Phase 5 changes.** Phase 5 sent a change right after the action (ADR-040, point 7). That becomes "5 seconds after the last change to the message". A new ADR records it.

### A: steps

| # | Step | Size | Verified by |
|---|---|---|---|
| A1 | Schema V6: `pending_actions.updated_at_ms`. `claim_pending(conn, account, ready_before_ms)` skips younger rows. `enqueue_action` stores the time (it takes `now_ms`) | 2 h | db tests with a given clock: a young row is not claimed, an old one is, a merge makes it young again, V5 database upgrades |
| A2 | Outbox: `UNDO_HOLD` (5 s), the delayed send after an action, the timer, sync, start and `online` triggers honor the hold, **Send now** bypasses it | 2 h | tests with a given clock: nothing is sent inside the hold, one batch after it, Send now sends a held change, two actions inside the hold are one row |
| A3 | Rust: `db::enqueue_actions(conn, ids, add, remove, now_ms) -> changes made per message` (one transaction, up to 500), commands `messages_act(ids, action)` (also used for one message) and `message_undo(id)`, `UndoStore` with a 5-second life, `expired` error kind | 3 h | tests: all rows change in one transaction, a bad id changes nothing, 500 cap, two accounts, only the real changes are undone, undo cancels the waiting row so a send makes no call, undo after expiry fails, undo during a pick is sent, merge with earlier waiting changes |
| A4 | `lib/selection.ts` (pure): range select, the action set of a selection (the table above), toggle rules, cap; `lib/undoToast.ts` (pure): the text for each of the ten actions (single and plural: "Archived.", "Archived 3 messages.", "Starred."), the 5-second life, replace, dismiss; tests with fake timers | 3 h | `selection.test.ts`, `undoToast.test.ts` |
| A5 | Frontend: `api.ts`, `app.selection` and select mode, `actMany`, checkbox on each row, the selection bar | 4 h | `npm run check`, `npm test`, Chromium run of the real components |
| A6 | Frontend: the undo toast component (bottom of the window, `role="status"`, **Undo** and dismiss buttons, no focus stealing), `app.undo`, reload after undo | 3 h | Chromium run: every one of the ten actions shows the toast (also a single star), the automatic mark read on open does not, it shows for 5 s then goes, Undo brings the rows back and reverses a star or a read change, dismiss hides it, a new action replaces it, Send now hides it, expired undo shows the error |
| A7 | Verify `messages.batchModify` with `TRASH` and `SPAM` on real Gmail with throwaway messages (needs the user). If it works, empty `NOT_BATCHED` in `gmail/outbox.rs` and close that part of KI-24; if not, say so in the docs | 1 h + the user's time | manual, `patra.log` shows one batch call |
| A8 | Docs: `ipc-contract.md`, `data-flow.md`, `database.md`, `sync-design.md`, `low-level-design.md`, `testing.md`, `known-issues.md`, `decisions.md` (the hold and undo), `CHANGELOG.md`, `PLAN.md` | 2 h | read-through |

## B. Attachments and `cid:` images (about 24 hours)

### B: facts checked in the code

- `attachments` stores `remote_part_id` (Gmail's `attachmentId`), name, type, size, `content_id`, `is_inline`.
- Small attachments arrive **inline** in `format=full` with no `attachmentId`. `mime.rs` drops that data, so such an attachment has nothing to download later.
- The sanitizer removes `cid:` sources (KI-21). It keeps inline raster `data:` images.
- The app CSP already allows `data:` images (`csp.test.ts`).
- No file dialog plugin is installed; `links.rs` opens links with `xdg-open`. The Tauri capability file has only `core:default`.
- UNVERIFIED: that a Gmail `attachmentId` stays valid between fetches (the docs say it may change). The design does not rely on it.

### B: design

**Saving one attachment.**
1. `Api::attachment_bytes(message_remote_id, attachment_id)`: `GET messages/{id}/attachments/{attachmentId}`, 5 quota units, base64url decoded, with a size cap (50 MB; Gmail's own limit is 25 MB).
2. Attachments without an `attachmentId`, and ids Gmail answers 404 for, are found again by fetching the message (`format=full`) and taking the part by its `partId`. New column `attachments.part_id`. Rows saved before the change have none: match them by file name and size.
3. `attachment_save(attachmentId)` writes the file to `~/Downloads` (the Downloads folder from Tauri's path API): a sanitized file name (no path parts, no control characters, no leading dot, length limited), never overwrites (`name (1).ext`), written to a temporary file and renamed. It never opens, runs or marks the file executable. Returns the saved path.
4. Needs the network. Offline: error kind `offline`, "Saving needs a connection."

**Save all.**
1. A **Save all (N)** button in the attachment list, shown when the message has two or more saveable attachments. It saves every attachment except inline images that the message shows in its body (question 3.3).
2. `attachments_save_all(messageId)` saves into a new folder in Downloads, named after the subject (cleaned like a file name, with a fallback "message"), made unique like a file (`Invoice (1)`). Files inside get unique names too.
3. Two files at a time through the same paced `Api`. A total size cap of 100 MB per Save all.
4. One failure does not stop the rest. The answer lists what was saved and what failed with the reason ("Saved 2 of 3. 1 failed: Gmail no longer has it."). Offline: nothing is attempted.

**Show folder.** After saving, the UI shows the path and a **Show folder** button. `show_folder(path)` accepts only a folder inside the Downloads folder (or the folder of a file inside it), checks the path after resolving it, and opens it with `xdg-open` (the path starts with `/`, never `-`). There is no button that opens a file.

**`cid:` images.**
1. The sanitizer keeps a marker (`data-patra-cid="<id>"`) where it now drops a `cid:` image source. The stored HTML stays small and sanitized.
2. When a body is downloaded, inline raster images that the HTML refers to by `cid:` are fetched (png, jpeg, gif, webp; at most 1 MB each, 20 per message, 4 at a time through the same paced `Api`) and stored in the `data` column of their `attachments` row (decision 15), written by the same `save_body` call as the rest of the body: the images are fetched first, then passed in `NewAttachment.data`. SVG is never accepted.
3. At read time (`message_get`) each marker becomes a `data:` URI, after checking that the bytes really are the type they claim (magic bytes). A missing image keeps no source (the browser shows its alt text).
4. They need no "Load images" click: they are part of the message, not a request to a remote server. Offline they work.
5. Messages opened before this change: when such a message is opened online, its body is downloaded again once.

**Schema V7** (V6 is the outbox hold in part A): `ALTER TABLE attachments ADD COLUMN part_id TEXT` (Gmail's `partId`, the part's place in the message tree, used by B2 to find the attachment again) and `ALTER TABLE attachments ADD COLUMN data BLOB` (NULL except for the inline raster images fetched). No new table and no new delete path: `delete_account`, `delete_messages`, `sweep_orphans` and the replace in `save_body` already handle `attachments`. Every query on `attachments` names its columns and never reads `data` unless it needs the bytes (a test checks that no SQL uses `SELECT *` on it). `PLAN.md` says "Attachments are never stored locally"; this stores small inline images only, and the plan line is updated.

### B: steps

| # | Step | Size | Verified by |
|---|---|---|---|
| B1 | Schema V7 (`part_id`, `data`), `mime.rs` keeps `partId` and the bytes of inline parts, `NewAttachment` gets `part_id` and `data`, `save_body` stores them, `db` functions (attachment lookup, inline image read) | 3 h | tests: migration from V6, `part_id` and `data` stored and replaced together by `save_body`, old rows have NULL, the delete paths remove the bytes with the row, no query reads `data` by accident |
| B2 | `Api::attachment_bytes` and `fetch_part` (refetch by `partId`), size cap, 404 fallback | 3 h | fake-server tests: decode, cap, 404 then refetch, bad base64 |
| B3 | `attachment_save`: Downloads folder, safe name, no overwrite, atomic write, errors (`offline`, `needs_login`, `not_found`, `other`). `show_folder` | 3 h | tests for name cleaning (path tricks, dots, long and Unicode names), unique names, `show_folder` refusing paths outside Downloads and symlink tricks; fake-server end to end into a temp dir |
| B4 | `attachments_save_all`: the folder, two at a time, partial failures, the 100 MB cap, which attachments count | 3 h | fake-server tests: all saved into one folder, one failure among three, duplicate names, cap, nothing attempted offline, inline images left out |
| B5 | `cid:` images: sanitizer marker, fetch at body download (before `save_body`), store in `attachments.data`, rewrite at read time, magic-byte check, re-download of old messages | 6 h | tests: sanitizer keeps only the marker, hostile `cid` values, wrong magic bytes, SVG refused, caps, offline read, old message re-downloaded once; Chromium run |
| B6 | Frontend: **Save** per attachment with states (saving, saved to path, offline, error), **Save all (N)**, **Show folder**, `api.ts` types | 4 h | `npm run check`, `npm test`, Chromium run of the real components |
| B7 | Docs: `security.md` (file names, no auto-open, show folder rules, inline image bytes stored in `attachments.data`), `ipc-contract.md`, `database.md`, `data-flow.md`, `low-level-design.md`, `testing.md`, `known-issues.md` (KI-21 fixed), `decisions.md` (new ADR), `PLAN.md`, `architecture.md`, `codebase-walkthrough.md`, `CHANGELOG.md` | 2 h | read-through |

### B: security notes

- A file name from mail is untrusted: it is reduced to a base name, and the target path is checked to be inside the Downloads folder after joining.
- Saved files are not opened, executed or marked executable. **Show folder** opens a folder, never a file.
- Inline images are checked by content, not by the declared type. SVG, which can carry script, is never shown.
- Nothing about attachments is logged except counts and sizes.

## 2. Totals

| Part | Hours |
|---|---|
| A. Multi-select and undo | about 20 |
| B. Attachments, Save all and `cid:` images | about 24 |
| Both | about 44 (about 5 to 6 days), plus a manual test |

## 3. Open questions

None. Answered by the user, recorded in section 1 (decisions 9 to 14).

## 4. As built, part A

Done as planned: steps A1 to A6, A7 and A8. **A7 (2026-12-14):** with `NOT_BATCHED` emptied in a dev build, the user trashed 10 and then 14 messages: `outbox sent 10, failed 0` and `outbox sent 14, failed 0`, no "batch failed" warning, and the next sync showed the changes. The user reported that Mark as spam worked too (its log lines were not shown). So `NOT_BATCHED` stays empty (the constant and `batchable` stay, to put one label back if Gmail ever rejects it), the test `trash_and_spam_changes_are_batched_like_any_other_since_real_gmail_accepted_them` replaces the "never batched" test, and KI-24 item 1 is closed. The user also tested the rest of part A in the built app: all working.

Differences from the plan, with the reason:

| Plan | As built | Why |
|---|---|---|
| `message_act` stays for one message, `messages_act` for many | `message_act` is gone; `messages_act(messageIds, action)` serves both (the plan says "also used for one message") | One path, one token |
| `enqueue_action` takes `now_ms` | `enqueue_action` is `#[cfg(test)]`; the app calls `enqueue_actions` and `enqueue_changes` (the undo). `created_at` is `now_ms / 1000` | The merge code is shared (`enqueue_within`); the single-message form kept its Phase 5 tests |
| `claim_pending(conn, account, ready_before_ms)` | Same, plus `count_pending_ready` | `send_account` must not open a session or touch the network when every change is still held |
| The `online` event honors the hold, Send now bypasses it | `outbox_send_now(accountIds, skipHold)`, `Hold::{Respect, Skip}` | One command serves both, so it needs the flag |
| Only the changes actually made are undone | Also only they are **applied and recorded** (`LabelChange::really_changing`): a star on a starred message creates no outbox row | Avoids a useless call to Gmail and makes "Star changes only the messages that need it" true in the outbox |
| `message_undo(id)` returns "the updated rows" | `MessageRow[]`; the UI reloads the first page | As planned |
| The toast text names the action and the count | "Archived.", "Archived 3 messages.", "Moved 3 messages to Trash.", ... (`lib/undoToast.ts`); the count is the number of messages asked for | The API does not return how many changed (KI-29) |
| (not in the plan) | `FOLDER_ACTIONS` is exported from `lib/actions.ts`; `Error::Expired` (kind `expired`); `isEditable` from `lib/shortcuts.ts` guards Escape | Reuse |

Checks run: `cargo test` 506 passed, `cargo clippy --all-targets` and `cargo fmt --check` clean, `npm run check` 0 errors, `npm test` 142 passed, `npm run format:check` clean, and a Chromium run of the real components with a mocked backend (41 checks for selection, 42 for the toast). The real-Gmail check (A7) is done, see above.

## 5. As built, part B

Done as planned: steps B1 to B7. **The manual test on real Gmail was done by the user (2026-12-14): everything works** (KI-30 closed; the log lines were not pasted). It covered: save one attachment (and one twice, to see `name (1)`), use Save all on a message with two or more files, press Show folder, open a message with an inline image (a newsletter or a signature logo), and open a message that was already stored before this change while online (its pictures should appear once). Read `patra.log` for `inline images stored`, `saved an attachment` and `Save all saved`.

Differences from the plan, with the reason:

| Plan | As built | Why |
|---|---|---|
| `inline_images` table (first draft), then one table (decision 15) | `attachments.part_id` and `attachments.data` only | See decision 15: `save_body` re-creates the rows |
| B1 lookup functions | `get_attachment`, `list_attachments`, `inline_images`, `needs_inline_refresh`, and `StoredAttachment.id` (the UI needs an id to ask for a save) | Needed by B3 to B5 and B6 |
| `mime.rs` keeps the inline bytes | Only for a raster image with a Content-ID, at most 1 MB (a cut image is dropped) and 20 per message | The same limits as the fetch, so memory stays bounded |
| B2 `attachment_bytes` and `fetch_part` | `attachment_bytes` plus `download_attachment` (the whole strategy: id, then refetch by `part_id` or name and size), and `mime::find_part_by_id` / `find_part_by_name_and_size` | One function the commands call |
| B3 `attachment_save`, `show_folder` | Same. New modules `downloads.rs` (pure file rules) and `gmail/attachments.rs` (commands); `show_folder` is in `links.rs` next to `xdg-open`. The error text of `open_external` now says "cannot open it" (it opens folders too) | Keeps the file rules testable without Tauri |
| B4 Save all skips "inline images that the message shows in its body" | Skips every attachment with `is_inline` (Content-ID and `Content-Disposition: inline`), whether or not the HTML shows it; the same rule is used for the count on the button | One rule for Rust and the UI; the part that is not shown can still be saved with its own button (KI-30) |
| B4 offline: nothing is attempted | The folder is made when the first file arrives, so offline makes none; `offline`, `needs_login`, `needs_scope` end the run (`Error::stops_a_run`) | Those errors repeat for every file |
| B5 "Messages opened before: downloaded again once when opened online" | Done when the app has a session for the account (`can_refresh` in `open_message`); a failure keeps the stored body | Without that, opening an old message while offline would wait for the connect timeout every time |
| B5 a failed picture | `offline`, `needs_login`, `needs_scope` during the picture fetch fail the whole download (nothing stored); any other failure loses that picture | A half-done body would never be fetched again |
| Sanitizer keeps a marker | Also: `cid` is allowed through ammonia for `img src` only (`cite` with `cid:` is dropped); a Content-ID is kept only if it is 256 bytes or less of letters, digits and `@ . _ - + = ~ %` and decodes | A hostile value cannot leave the attribute |

Checks run: `cargo test` 626 passed, `cargo clippy --all-targets` and `cargo fmt --check` clean, `npm run check` 0 errors, `npm test` 154 passed, `npm run format:check` clean, and a Chromium run of the real components with a mocked backend (28 checks for saving, plus the earlier 41 and 42 for part A, which still pass; the inline picture was seen rendered in the sandboxed iframe). Real Gmail: tested by the user, working.

