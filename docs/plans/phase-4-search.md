# Plan: Phase 4, search

Status: **PLAN ONLY. Nothing implemented.** Decisions in section 9 are settled, except the one confirmation at the end of it. Waiting for your go.
Builds on: Phase 3 (stored bodies, `message_bodies`, `attachments`). Unblocks: nothing else; actions are independent.

## 0. Goal and scope

Type in a search box, get the matching messages from this device, best match first (or newest or oldest first, your choice), with the matching words highlighted. Words with a typo still find their match. Works offline. Results open in the reading pane as usual.

| In | Out (later) |
|---|---|
| Full-text search over subject, sender, recipients, attachment names, Gmail snippet, and the body of messages that were opened | Searching Gmail itself for mail not on this device |
| Words, "exact phrases", prefix matching on the last word, `from:` `to:` `subject:` filters | `OR`, `NOT`, dates, `is:unread`, labels, `has:attachment` |
| **Fuzzy matching**: a word that is not found as typed is matched to similar words (typos) | Fuzzy matching inside quoted phrases |
| Order picker: **Best match**, **Newest first**, **Oldest first** (default Best match, remembered) | Saved searches, search history |
| Respects the account scope (all accounts, or one); searches all mail except Spam and Trash | Searching only the selected folder |
| Match excerpts with highlights in the result rows | |
| A line that says how much of the mail is searchable in full | Downloading all bodies so everything is searchable |
| Focus the box with `/` or `Ctrl+K` | |

Size: about 17 hours of agent work (2 days), in 7 commits, plus a manual test.

## 1. The limit to know first

Bodies are downloaded **when a message is opened** (Phase 3, decision 4). So full-text search only covers messages you have opened. Subject, sender, recipients and the Gmail snippet (the first ~100 characters) cover **every** message that is synced.

Today in your database: 9 messages, 9 bodies (you just tested), so it looks complete. On a real mailbox with 1,000 messages and 30 opened, a word that appears only deep in an unopened message will not be found. The UI says so (section 4). You chose to leave it at that for v1.

## 2. Facts checked

- The bundled SQLite (3.53.2, via `rusqlite` with `bundled`) is compiled with `SQLITE_ENABLE_FTS5`. Phase 0 proved it (ADR-003).
- Existing data: 8 of 9 bodies are HTML only (no `text` part). So the index needs plain text **extracted from the stored sanitized HTML**.
- `rusqlite_migration` 2.6 has `M::up_with_hook(sql, hook)`: a migration can run Rust code in the same transaction. That fills the index for bodies that already exist.
- `PLAN.md` decided: tokenizer `unicode61`, diacritics removed, prefix indexes, no trigram.
- FTS5 has **no fuzzy matching of its own**. It does have `fts5vocab`, a read-only view of every word in the index with its frequency. Fuzzy matching is built on that (3.4).
- All SQL lives in `db.rs`; deletes go through three functions (`delete_account`, `delete_messages`, `delete_labels`) plus `sweep_orphans`. The index must follow the same rule.
- `Membership::HasNoneOf(&[..])` already expresses "everything except Spam and Trash".
- A search waits while a sync batch is being written (one SQLite connection; dropped KI-11 still applies).
- New dependency: `unicode-normalization` (small, already in the local crate cache) to fold diacritics the same way the index does. Edit distance is about 20 lines, written in-house. UNVERIFIED that the cache has what the build needs offline; step 1 finds out.

## 3. Design

```
search box ──(300 ms after typing, or Enter)──> api.searchMessages(accountId?, query, order, next?)
  Rust `messages_search` (mail.rs)
    1. parse_query(text)           pure: words, phrases, filters
    2. fuzzy_expand(terms)         reads the word list (fts5vocab); typo'd words get similar words
    3. build_match(...)            pure: safe FTS5 MATCH string
    4. db::search_messages(...)    MATCH joined to messages, scope filter, ordered and paged
    5. db::search_coverage(...)    how many messages in scope have a stored body
  <- SearchPage { rows (MessageRow + excerpt), next, coverage, fuzzy }
```

### 3.1 Schema V4

```sql
CREATE VIRTUAL TABLE message_search USING fts5(
    subject, sender, recipients, attachments, snippet, body,
    tokenize = 'unicode61 remove_diacritics 2',
    prefix = '2 3 4'
);
CREATE VIRTUAL TABLE message_search_terms USING fts5vocab(message_search, 'row');
```

- `rowid` = `messages.id`. No foreign key; the delete paths remove the rows (below).
- `sender` = from name + address. `recipients` = the raw `To` and `Cc` headers. `attachments` = file names. `snippet` = Gmail's snippet. `body` = plain text.
- A normal (not contentless) FTS5 table: the text is stored again inside the index so `snippet()` works and single columns can be updated. Cost: the plain text exists twice (HTML in `message_bodies`, text in the index), about 2 KB per opened message.
- `message_search_terms` stores nothing; it reads the index's word list.
- The migration creates both tables, fills the header columns from `messages` with plain SQL, then a hook fills `body` for existing bodies (text extraction in Rust).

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
- Walks the sanitized HTML with the same tag scanner as `sanitize.rs` (ammonia's output is canonical, so this is safe).
- Block tags (`p`, `div`, `br`, `li`, `tr`, `td`, `th`, `h1` to `h6`, `blockquote`, `pre`, `hr`, `table`) become a space; other tags are removed; `<style>` content is skipped (stored HTML can contain filtered style blocks).
- Decodes the few entities ammonia writes (`&amp; &lt; &gt; &nbsp;`), collapses whitespace, caps at 200,000 characters.
- If the message has a plain-text part, that is indexed instead (cleaner than extracted HTML).

### 3.4 What the user typed: parse, fuzzy-expand, build

FTS5 has its own syntax (`AND`, `NOT`, `-`, `:`, `*`, quotes, `NEAR`). Passing user text through would let a stray `"` or `-` break the search. So the text is **parsed by us** and the MATCH string is **built** from tokens.

**Parse (`search_query.rs`, pure):**
- Whitespace separates terms. `"quoted words"` is one phrase.
- `from:x`, `to:x`, `subject:x` limit that term to the `sender`, `recipients`, `subject` columns. Anything else with a colon (`foo:bar`) is plain text.
- All terms are AND-ed. At most 12 terms, each at most 64 characters; the rest is ignored. Nothing searchable (empty, only punctuation) gives no search and no error.
- Words are folded like the index folds them: lower case, diacritics removed.

**Fuzzy expansion (`search_fuzzy.rs`, reads the word list):**
- Applies to plain words and filter words, **not** to quoted phrases.
- The last word is a prefix (`invo` matches invoice) as before. A word is **known** if the word list has an entry equal to it (or, for the last word, starting with it). Known words are left alone, so a correct search behaves exactly like an exact search.
- An **unknown** word of at least 4 letters is a probable typo. It is replaced by an OR of up to 3 similar words from the list: edit distance at most 1 for 4 to 7 letters, at most 2 for 8 or more, same first letter (so the scan is a range query), ordered by how often the word occurs. Shorter words and numbers are never fuzzed.
- If the list has no similar word either, the word stays as typed (no result for it, same as a plain search).
- The UI is told what was replaced (`fuzzy: [{ typed: "invoce", similar: ["invoice"] }]`) and shows "Also matched similar words: invoice (for invoce)", so a surprising result is explainable.
- Cost: one range query on the word list per unknown word, edit distance on at most a few thousand candidates.

**Build (`search_query.rs`):** each term becomes `"term"` (any `"` doubled, so typed operators are plain words), the last plain word gets `*`, fuzzy words become `("a" OR "b")`, filters become `subject : "x"`.

**Tests:** normal words, phrases, filters, unbalanced quotes, every FTS5 operator and special character typed as text, very long input, non-Latin text, diacritics (`resume` finds `résumé`), a fuzz loop that feeds random strings through the whole chain and through SQLite and asserts it never errors. Fuzzy: a one-letter typo is found, a transposition is found, a correct word is not expanded, a short word is not expanded, a word with no similar word stays, expansion is capped at 3, the first letter is not fuzzed.

### 3.5 The search query, order and paging

- `MATCH` on `message_search`, joined to `messages` and `accounts` (for the email) and left-joined to `message_bodies` (`has_body`).
- Account scope: the same filter as the list (`all` or one account). Folder: `Membership::HasNoneOf(&["SPAM", "TRASH"])`.
- Each row also carries `excerpt`: `snippet(message_search, -1, <start>, <end>, '…', 12)` with two private-use characters (U+E000, U+E001) as markers, so the UI can bold matches **without any HTML from the database**.
- Three orders, one query shape:

| Order | SQL order | Paging |
|---|---|---|
| Newest first | `date DESC, id DESC` | Keyset by `(date, id)`, like the list. No limit on depth |
| Oldest first | `date ASC, id ASC` | Keyset by `(date, id)`, comparison reversed |
| Best match (default) | `bm25(...)` ascending, then `date DESC, id DESC`. Weights: subject 10, sender 5, attachments 3, recipients 2, snippet 1, body 1 | `LIMIT/OFFSET`. A score is a float and a poor keyset, so this order is capped at the **500 best matches** (the UI says "Showing the 500 best matches; narrow the search or sort by date to see more"). The UI skips ids it already has if the index changed between pages |

- `coverage`: messages in scope, and how many of them have a stored body.

### 3.6 IPC

New command `messages_search { accountId: number | null, query: string, order: "best" | "newest" | "oldest", next?: SearchNext, limit?: number }` returning `SearchPage { rows: SearchRow[], next: SearchNext | null, coverage: { messages, with_body }, fuzzy: { typed, similar[] }[] }`.
- `SearchRow` is `MessageRow` plus `excerpt: string | null`.
- `SearchNext` is `{ after: Cursor }` (date orders) or `{ offset: number }` (best match). The UI passes it back unchanged.
- Local only, works offline, no side effects. The query text is never logged.

## 4. Frontend

| Piece | Plan |
|---|---|
| `SearchBox.svelte` (new) | `<form role="search">`, a labelled `type="search"` input, a **Sort by** select (Best match, Newest first, Oldest first; remembered in `localStorage` like the scope). Debounce 300 ms after typing; Enter searches now; Esc clears. A status line (`aria-live="polite"`): "12 results", "No results", the fuzzy note, the 500-cap note, the coverage note |
| Shortcuts | `/` and `Ctrl+K` focus the box, except while typing in another field |
| `app.svelte.ts` | `query` and `searchOrder` state. `reloadList` and `loadMore` use `searchMessages` when the query has searchable text, else the normal list. Same sequence-number guard against stale answers. Changing scope or order re-runs the search. Clearing the box restores the folder list |
| `MessageList.svelte` | In search mode the snippet line shows the excerpt with matches in `<mark>` (built from pieces, never from HTML). Empty states: "No matches", "Type to search" |
| Folder picker | Disabled with the text "Searching all mail except Spam and Trash" while a search is active |
| `excerpt.ts` (new, pure) | Splits an excerpt at the two marker characters into `{text, match}` pieces. Tested with `npm test` |
| Reading pane | Unchanged. Opening a result works as today |
| Coverage note | "Full text covers 30 of 1,003 messages (the ones you opened). Subject, sender and preview cover all." Shown when coverage is partial |

## 5. Steps, each its own commit, each leaves tests green

| # | Step | Size |
|---|---|---|
| 1 | `text.rs`: `plain_text` with tests (blocks, entities, style skip, big input, Unicode). Adds `unicode-normalization` and checks the offline build | 2 h |
| 2 | Migration V4 (both tables), index maintenance in the five db paths, sweep, tests (V3 to V4 upgrade with data, every path, no orphans) | 3 h |
| 3 | `search_query.rs`: `parse_query`, `build_match`, the tests and fuzz in 3.4 (without fuzzy expansion yet) | 2 h |
| 4 | `search_fuzzy.rs`: the word-list query, edit distance, expansion, tests | 3 h |
| 5 | `db::search_messages` (three orders, both paging kinds), `search_coverage`, the `messages_search` command, tests (scope, folder, each order and its paging, the 500 cap, excerpts, filters, fuzzy end to end, deleted messages disappear, performance check on 20,000 synthetic messages) | 3.5 h |
| 6 | Frontend: `SearchBox`, sort select, shortcuts, state, list changes, `excerpt.ts` and its tests | 3.5 h |
| 7 | Docs: ADR-036, database, ipc-contract, data-flow, low-level-design, testing, security note, known issues, changelog; marks PLAN.md phase 4 | 1 h |

Total about 18 hours. Mutation checks on the query builder, fuzzy expansion, the delete paths, the paging and the excerpt splitter, as in Phase 3. Formatter, clippy, `cargo test`, `npm run check`, `npm test`, Prettier and a build before every commit.

## 6. Manual test (you, about 15 minutes, built app)

1. Search a word from a subject: found, highlighted, best match first. Switch the sort to Newest first and Oldest first: the order changes and the choice survives a restart.
2. Search a word from the body of a message you opened, then one from a message you never opened: the first is found, the second is not, and the coverage line explains why. Open that message, search again: now found.
3. Type `from:` plus part of a sender, then `"two words"`, then half a word: filters, phrase and prefix work.
4. Misspell a word by one letter (`invoce`), then swap two letters (`ivnoice`): the right messages are found and the "similar words" note appears. A correctly spelled word shows no note.
5. Type `"` alone, `AND`, `-`, `*`, `foo:bar`: no error, no crash.
6. Press `/` and `Ctrl+K` with the focus elsewhere: the box takes focus. Press `/` inside a text field: it types a slash.
7. Switch account tabs while a search is shown: results follow the scope.
8. Turn off Wi-Fi: search still works.
9. Remove an account: its messages disappear from the results.

## 7. Risks

| Risk | Mitigation |
|---|---|
| Users expect to find unopened bodies | The coverage line |
| The index drifts from the messages | One place per event, tests for each, `sweep_orphans` safety net; a later "rebuild index" is a one-line migration hook |
| FTS5 syntax injection | The query is built from tokens, never passed through; fuzz test |
| Fuzzy matching surprises the user | Only unknown words are expanded, at most 3 similar words, and the UI says which words were used |
| Fuzzy is slow on a big word list | Range query on the first letter plus a length window; measured on 20,000 synthetic messages in step 5 |
| Best-match paging is unstable while the index changes | Capped at 500, the UI skips repeated ids; date orders use keyset paging |
| Search blocks during a big sync batch | Known (KI-11, dropped). Searches are short; revisit if it is felt |
| Index size | About 2 KB per opened message; synthetic test measures query time |
| Plain-text extraction mangles words | Block tags become spaces, inline tags do not; tests with real-looking newsletter markup |

## 8. Not in this phase

Gmail-side search, saved searches, an `is:`/date/label syntax, fuzzy matching inside phrases, indexing attachment contents, downloading bodies for search.

## 9. Decisions (settled)

| # | Question | Decision |
|---|---|---|
| 1 | Which mail is searched | All mail except Spam and Trash, whatever folder is selected |
| 2 | Order | The user picks: Best match, Newest first, Oldest first. Default Best match |
| 3 | Bodies never opened | Nothing in v1; the coverage line says what is covered |
| 4 | Query syntax | Words, "phrases", `from:` `to:` `subject:`, prefix on the last word, **plus fuzzy matching**. Richer filters later |
| 5 | When it searches | 300 ms after typing, and on Enter |
| 6 | Highlighted excerpts | Yes |
| 7 | Gmail-side search | No; local only |
| 8 | Attachment names searchable | Yes |
| 9 | Shortcut | Both `/` and `Ctrl+K` |
| 10 | Existing stored bodies | The migration indexes them automatically |

**One thing to confirm: what "fuzzy" means.** I read it as *typo tolerance*: a word that is not in your mail as typed is matched to a similar word that is (3.4). Plain prefix matching and ignoring accents (`resume` finds `résumé`) come with it. If you meant something looser, such as finding any piece inside a word (`voic` inside `invoice`), say so: that needs a different index (about 1 more hour, and a larger index).
