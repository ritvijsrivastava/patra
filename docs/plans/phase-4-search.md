# Plan: Phase 4, search

Status: **PLAN ONLY. Nothing implemented.** Waiting for the answers in section 9.
Builds on: Phase 3 (stored bodies, `message_bodies`, `attachments`). Unblocks: nothing else; actions are independent.

## 0. Goal and scope

Type in a search box, get the matching messages from this device, newest first, with the matching words highlighted. Works offline. Results open in the reading pane as usual.

| In | Out (later) |
|---|---|
| Full-text search over subject, sender, recipients, attachment names, Gmail snippet, and the body of messages that were opened | Searching Gmail itself for mail not on this device |
| Words, "exact phrases", prefix matching on the last word, `from:` `to:` `subject:` filters | `OR`, `NOT`, dates, `is:unread`, labels, `has:attachment` |
| Respects the account scope (all accounts, or one) | Saved searches, search history |
| Match excerpts with highlights in the result rows | Relevance ranking (newest first in v1) |
| A line that says how much of the mail is searchable in full | Downloading all bodies so everything is searchable |

Size: about 12 hours of agent work (1.5 days), in 6 commits, plus a manual test.

## 1. The limit to know first

Bodies are downloaded **when a message is opened** (Phase 3, decision 4). So full-text search only covers messages you have opened. Subject, sender, recipients and the Gmail snippet (the first ~100 characters) cover **every** message that is synced.

Today in your database: 9 messages, 9 bodies (you just tested), so it looks complete. On a real mailbox with 1,000 messages and 30 opened, a word that appears only deep in an unopened message will not be found. The UI says so (section 6) and question 3 asks whether to do something about it.

## 2. Facts checked

- The bundled SQLite (3.53.2, via `rusqlite` with `bundled`) is compiled with `SQLITE_ENABLE_FTS5`. Phase 0 proved it (ADR-003); the build flag is in `libsqlite3-sys`.
- Existing data: 8 of 9 bodies are HTML only (no `text` part). So the index needs plain text **extracted from the stored sanitized HTML**.
- `rusqlite_migration` 2.6 has `M::up_with_hook(sql, hook)`: a migration can run Rust code in the same transaction. That fills the index for bodies that already exist.
- `PLAN.md` decided: tokenizer `unicode61`, diacritics removed, prefix indexes, no trigram.
- All SQL lives in `db.rs`; deletes go through three functions (`delete_account`, `delete_messages`, `delete_labels`) plus `sweep_orphans`. The index must follow the same rule.
- `Membership::HasNoneOf(&[..])` already expresses "everything except Spam and Trash" for the folder filter.
- KI-11 (one SQLite connection) was dropped, but it still applies: a search waits while a sync batch is being written.

## 3. Design

```
search box ──(debounce 300 ms, or Enter)──> api.searchMessages(accountId?, query, cursor?)
  Rust `messages_search` (mail.rs)
    1. build_match(query)         pure: user text -> safe FTS5 MATCH string, or None
    2. db::search_messages(...)   FTS5 MATCH joined to messages, scope and folder filter, keyset page by (date, id)
    3. db::search_coverage(...)   how many messages in scope have a stored body
  <- SearchPage { rows (MessageRow + excerpt), next, coverage }
```

### 3.1 Schema V4

```sql
CREATE VIRTUAL TABLE message_search USING fts5(
    subject, sender, recipients, attachments, snippet, body,
    tokenize = 'unicode61 remove_diacritics 2',
    prefix = '2 3 4'
);
```

- `rowid` = `messages.id`. No foreign key; the delete paths remove the rows (below).
- `sender` = from name + address. `recipients` = the raw `To` and `Cc` headers. `attachments` = file names. `snippet` = Gmail's snippet. `body` = plain text.
- A normal (not contentless) FTS5 table: the text is stored again inside the index so `snippet()` and `highlight()` work and single columns can be updated. Cost: the plain text exists twice (HTML in `message_bodies`, text in the index). About 2 KB per opened message.
- The migration creates the table, fills the header columns from `messages` with plain SQL, then a hook fills `body` for existing bodies (text extraction in Rust).

### 3.2 Keeping the index in step (code, not triggers, like the rest of the app)

| Event | Index change | Where |
|---|---|---|
| Messages inserted or updated by sync | insert or update the header columns of that row | `db::upsert_messages` |
| Body saved (message opened) | set `body` and `attachments` | `db::save_body` |
| Messages deleted | delete the rows | `db::delete_messages` |
| Account removed | delete the rows of its messages | `db::delete_account` |
| Safety net | delete rows whose message is gone | `db::sweep_orphans` (counts toward its warning) |

Tests: every path above, plus "delete leaves no orphan in the index". UNVERIFIED until step 2: whether `INSERT OR REPLACE` works on an FTS5 rowid; the fallback is `DELETE` then `INSERT`.

### 3.3 Plain text from stored HTML (`text.rs`, pure)

`plain_text(html) -> String`, used for the body column:
- Walks the sanitized HTML with the same tag scanner as `sanitize.rs` (output of ammonia is canonical, so this is safe).
- Block tags (`p`, `div`, `br`, `li`, `tr`, `td`, `th`, `h1` to `h6`, `blockquote`, `pre`, `hr`, `table`) become a space; other tags are removed; `<style>` content is skipped (stored HTML can now contain filtered style blocks).
- Decodes the few entities ammonia writes (`&amp; &lt; &gt; &nbsp;`), collapses whitespace, caps at 200,000 characters.
- If the message has a plain-text part, that is indexed instead (cleaner than extracted HTML).

### 3.4 Turning what the user typed into a safe query (`search_query.rs`, pure)

FTS5 has its own syntax (`AND`, `NOT`, `-`, `:`, `*`, quotes, `NEAR`). Passing user text through would let a stray `"` or `-` break the search, and allows odd column filters. So the text is **parsed by us** and the MATCH string is **built** from tokens:
- Whitespace separates terms. `"quoted words"` is one phrase. Each term becomes `"term"` with any `"` doubled, so FTS5 operators typed by the user are plain words.
- The last term (if it is not a closed phrase) gets a trailing `*`: search-as-you-type finds `invo` -> invoice.
- `from:x`, `to:x`, `subject:x` limit that term to the `sender`, `recipients`, `subject` columns. Anything else with a colon (`foo:bar`) is plain text.
- All terms are AND-ed. At most 12 terms, each at most 64 characters; the rest is ignored. Nothing searchable (empty, only punctuation) gives no search and no error.
- Tests: normal words, phrases, filters, unbalanced quotes, every FTS5 operator and special character typed as text, very long input, non-Latin text, a fuzz loop that feeds random strings through `build_match` and then through SQLite and asserts it never errors.

### 3.5 The search query

- `MATCH` on `message_search`, joined to `messages` and `accounts` (for the email) and left-joined to `message_bodies` (`has_body`).
- Account scope: the same filter as the list (`all` or one account).
- Folder: default "all mail except Spam and Trash" (question 1), through `Membership::HasNoneOf(&["SPAM", "TRASH"])`.
- Order: `date DESC, id DESC`, paged with the same `(date, id)` cursor as the list. No new paging code.
- Each row also carries `excerpt`: `snippet(message_search, -1, <start>, <end>, '…', 12)` with two private-use characters (U+E000, U+E001) as markers, so the UI can bold matches **without any HTML from the database**.
- `coverage`: messages in scope, and how many of them have a stored body.

### 3.6 IPC

New command `messages_search { accountId: number | null, query: string, cursor: Cursor | null, limit?: number }` returning `SearchPage { rows: SearchRow[], next: Cursor | null, coverage: { messages, with_body } }`. `SearchRow` is `MessageRow` plus `excerpt: string | null`. Local only, works offline, no side effects. The query text is never logged.

## 4. Frontend

| Piece | Plan |
|---|---|
| `SearchBox.svelte` (new) | `<form role="search">`, a labelled `type="search"` input, debounce 300 ms, Enter searches now, Esc clears, `/` focuses it (not while typing elsewhere). A status line (`aria-live="polite"`): "12 results", "No results", and the coverage note |
| `app.svelte.ts` | `query` state. `reloadList` and `loadMore` use `searchMessages` when the query has searchable text, else the normal list. Same sequence-number guard against stale answers. Changing scope re-runs the search. Clearing the box restores the folder list |
| `MessageList.svelte` | In search mode the snippet line shows the excerpt with matches in `<mark>` (built from pieces, never from HTML). Empty states: "No matches", "Type to search" |
| Folder picker | Disabled with the text "Searching all mail" while a search is active (question 1) |
| `excerpt.ts` (new, pure) | Splits an excerpt at the two marker characters into `{text, match}` pieces. Tested with `npm test` |
| Reading pane | Unchanged. Opening a result works as today |
| Coverage note | "Full text covers 30 of 1,003 messages (the ones you opened). Subject, sender and preview cover all." Shown when coverage is partial |

## 5. Steps, each its own commit, each leaves tests green

| # | Step | Size |
|---|---|---|
| 1 | `text.rs`: `plain_text` with tests (blocks, entities, style skip, big input, Unicode) | 1.5 h |
| 2 | Migration V4, index maintenance in the five db paths, sweep, tests (V3 to V4 upgrade with data, every path, no orphans) | 3 h |
| 3 | `search_query.rs`: `build_match` with the tests and fuzz in 3.4 | 1.5 h |
| 4 | `db::search_messages`, `search_coverage`, the `messages_search` command, tests (scope, folder, paging, excerpts, filters, deleted messages disappear, performance check on 20,000 synthetic messages) | 2.5 h |
| 5 | Frontend: `SearchBox`, state, list changes, `excerpt.ts` and its tests | 3 h |
| 6 | Docs: ADR-036, database, ipc-contract, data-flow, low-level-design, testing, security note, known issues, changelog; marks PLAN.md phase 4 | 1 h |

Total about 12.5 hours. Mutation checks on the query builder, the delete paths and the excerpt splitter, as in Phase 3. Formatter, clippy, `cargo test`, `npm run check`, `npm test`, Prettier and a build before every commit.

## 6. Manual test (you, about 10 minutes, built app)

1. Search a word from a subject: found, highlighted, newest first.
2. Search a word from the body of a message you opened, then one from a message you never opened: the first is found, the second is not, and the coverage line explains why. Open that message, search again: now found.
3. Type `from:` plus part of a sender, then `"two words"`, then half a word: filters, phrase and prefix work.
4. Type `"` alone, `AND`, `-`, `*`, `foo:bar`: no error, no crash.
5. Switch account tabs while a search is shown: results follow the scope.
6. Turn off Wi-Fi: search still works.
7. Remove an account: its messages disappear from the results.

## 7. Risks

| Risk | Mitigation |
|---|---|
| Users expect to find unopened bodies | The coverage line; question 3 |
| The index drifts from the messages | One place per event, tests for each, `sweep_orphans` safety net; a later "rebuild index" is a one-line migration hook |
| FTS5 syntax injection | The query is built from tokens, never passed through; fuzz test |
| Search blocks during a big sync batch | Known (KI-11). Searches are short; revisit if it is felt |
| Index size | About 2 KB per opened message; 20,000-message synthetic test measures query time |
| Plain-text extraction mangles words | Block tags become spaces, inline tags do not; tests with real-looking newsletter markup |

## 8. Not in this phase

Gmail-side search, relevance sorting, saved searches, an `is:`/date/label syntax, indexing attachment contents.

## 9. Questions (defaults are my recommendation)

1. **Which mail is searched?** (a) All mail except Spam and Trash, whatever folder is selected, like Gmail (default). (b) Only the selected folder.
2. **Order of results?** (a) Newest first (default; simple and predictable). (b) Best match first. (c) A toggle for both (costs about 2 more hours).
3. **Bodies you never opened?** (a) Nothing in v1; the coverage line says what is covered (default). (b) A "Download mail for search" button that fetches bodies for the selected scope in the background, paced, with progress and cancel (about 1 day more; uses Gmail quota and about 7 KB per message). (c) Fetch the newest 200 bodies per account automatically after each sync (about 0.5 day more).
4. **Query syntax?** (a) Words, "phrases", `from:`, `to:`, `subject:`, prefix on the last word (default). (b) Words and phrases only. (c) Also `is:unread`, `has:attachment`, `before:`/`after:` (about 0.5 day more).
5. **When does it search?** (a) As you type after 300 ms, and on Enter (default). (b) Only on Enter.
6. **Highlighted excerpts in the rows?** (a) Yes (default). (b) No, keep Gmail's snippet.
7. **Search Gmail for mail not on this device?** (a) Not in v1; this is a local-first search (default). (b) A "Search Gmail" button (needs the network; fetches matches' headers into the local store).
8. **Attachment file names searchable?** (a) Yes (default; they are a column). (b) No.
9. **Keyboard shortcut to focus the box?** (a) `/` (default). (b) `Ctrl+K`. (c) Both. (d) None.
10. **Existing stored bodies?** (a) The migration indexes them automatically (default). (b) Index only bodies opened after the update.
