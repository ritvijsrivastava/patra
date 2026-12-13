# Plan: Phase 4, search

Status: **PLAN ONLY. Nothing implemented.** Decisions in section 9 are settled. Waiting for your go.
Builds on: Phase 3 (stored bodies, `message_bodies`, `attachments`). Unblocks: nothing else; actions are independent.
Changed since the first draft: "fuzzy" now means **pieces inside words** (substring matching), not typo tolerance. This replaces the planned word-based index with a trigram index and supersedes the "no trigram for now" line in `PLAN.md`.

## 0. Goal and scope

Type in a search box, get the matching messages from this device, best match first (or newest or oldest first, your choice), with the matching text highlighted. A piece of a word is enough: `voic` finds `invoice`. Works offline. Results open in the reading pane as usual.

| In | Out (later) |
|---|---|
| Full-text search over subject, sender, recipients, attachment names, Gmail snippet, and the body of messages that were opened | Searching Gmail itself for mail not on this device |
| **Substring matching**: every term matches anywhere inside words; case and accents ignored (`resume` finds `Résumé`) | Typo tolerance (`invoce` finding `invoice`); can be added on top later |
| Words, "exact phrases" (as written, in a row), `from:` `to:` `subject:` filters | `OR`, `NOT`, dates, `is:unread`, labels, `has:attachment` |
| Terms of 1 or 2 characters work too (through a slower scan) | |
| Order picker: **Best match**, **Newest first**, **Oldest first** (default Best match, remembered) | Saved searches, search history |
| Respects the account scope (all accounts, or one); searches all mail except Spam and Trash | Searching only the selected folder |
| Excerpts with the matching text highlighted in the result rows | |
| A line that says how much of the mail is searchable in full | Downloading all bodies so everything is searchable |
| Focus the box with `/` or `Ctrl+K` | |

Size: about 17 hours of agent work (2 days), in 7 commits, plus a manual test.

## 1. The limit to know first

Bodies are downloaded **when a message is opened** (Phase 3, decision 4). So full-text search only covers messages you have opened. Subject, sender, recipients and the Gmail snippet (the first ~100 characters) cover **every** message that is synced.

Today in your database: 9 messages, 9 bodies (you just tested), so it looks complete. On a real mailbox with 1,000 messages and 30 opened, text that appears only deep in an unopened message will not be found. The UI says so (section 4). You chose to leave it at that for v1.

## 2. Facts checked, and what is still unverified

- The bundled SQLite (3.53.2, via `rusqlite` with `bundled`) is compiled with `SQLITE_ENABLE_FTS5`. Phase 0 proved it (ADR-003).
- FTS5's **trigram** tokenizer (SQLite 3.34 and later) indexes every 3-character sequence, which makes substring queries fast. Its options `case_sensitive 0` and `remove_diacritics 1` need SQLite 3.45 or later: the bundled 3.53.2 has them. UNVERIFIED until step 2: that the `remove_diacritics` option behaves as documented (a test settles it).
- A trigram index cannot answer terms shorter than 3 characters. Those use `LIKE` on the stored text (a scan). Fine for thousands of messages; step 5 measures it on 20,000.
- Existing data: 8 of 9 bodies are HTML only (no `text` part). So the index needs plain text **extracted from the stored sanitized HTML**.
- `rusqlite_migration` 2.6 has `M::up_with_hook(sql, hook)`: a migration can run Rust code in the same transaction. That fills the index for bodies that already exist.
- All SQL lives in `db.rs`; deletes go through three functions (`delete_account`, `delete_messages`, `delete_labels`) plus `sweep_orphans`. The index must follow the same rule.
- `Membership::HasNoneOf(&[..])` already expresses "everything except Spam and Trash".
- A search waits while a sync batch is being written (one SQLite connection; dropped KI-11 still applies).
- New dependency: `unicode-normalization` (small, in the local crate cache) so Rust can fold accents for highlighting the same way the index does. UNVERIFIED that the cache has what the offline build needs; step 1 finds out.
- UNVERIFIED: how closely SQLite's own accent folding matches the Rust folding on unusual characters. Effect if they differ: a result is found but a highlight is missing. Common Latin letters are tested.

## 3. Design

```
search box ──(300 ms after typing, or Enter)──> api.searchMessages(accountId?, query, order, next?)
  Rust `messages_search` (mail.rs)
    1. parse_query(text)        pure: words, phrases, filters; splits long terms (3+) from short ones
    2. build_match(...)         pure: safe FTS5 MATCH string for long terms; LIKE conditions for short ones
    3. db::search_messages(...) joined to messages, scope filter, ordered and paged; returns the matched text
    4. excerpt::make(...)       pure: picks a window of text and marks the matches
    5. db::search_coverage(...) how many messages in scope have a stored body
  <- SearchPage { rows (MessageRow + excerpt), next, coverage, notice }
```

### 3.1 Schema V4

```sql
CREATE VIRTUAL TABLE message_search USING fts5(
    subject, sender, recipients, attachments, snippet, body,
    tokenize = 'trigram case_sensitive 0 remove_diacritics 1'
);
```

- `rowid` = `messages.id`. No foreign key; the delete paths remove the rows (below).
- `sender` = from name + address. `recipients` = the raw `To` and `Cc` headers. `attachments` = file names. `snippet` = Gmail's snippet. `body` = plain text.
- A normal (not contentless) FTS5 table: the text is stored in it, so single columns can be updated and the excerpt can be built from it. Cost: the plain text exists twice (HTML in `message_bodies`, text in the table), about 2 KB per opened message, **plus the trigram index, which is several times the size of the text**. Step 2 measures it; the expected scale (hundreds to a few thousand opened messages) is a few MB.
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
- Walks the sanitized HTML with the same tag scanner as `sanitize.rs` (ammonia's output is canonical, so this is safe).
- Block tags (`p`, `div`, `br`, `li`, `tr`, `td`, `th`, `h1` to `h6`, `blockquote`, `pre`, `hr`, `table`) become a space; other tags are removed; `<style>` content is skipped (stored HTML can contain filtered style blocks).
- Decodes the few entities ammonia writes (`&amp; &lt; &gt; &nbsp;`), **collapses all whitespace to single spaces** (so a phrase typed with one space matches), caps at 200,000 characters.
- If the message has a plain-text part, that is indexed instead (cleaner than extracted HTML), with whitespace collapsed the same way.

### 3.4 What the user typed: parse and build

FTS5 has its own syntax (`AND`, `NOT`, `-`, `:`, `*`, quotes, `NEAR`). Passing user text through would let a stray `"` or `-` break the search. So the text is **parsed by us** and the query is **built** from tokens.

**Parse (`search_query.rs`, pure):**
- Whitespace separates terms. `"quoted words"` is one term that must appear exactly as written (one space between words).
- `from:x`, `to:x`, `subject:x` limit that term to the `sender`, `recipients`, `subject` columns. Anything else with a colon (`foo:bar`) is plain text.
- All terms are AND-ed. At most 12 terms, each at most 64 characters; the rest is ignored. Nothing searchable (empty, only punctuation) gives no search and no error.
- Each term is **long** (3 or more characters) or **short** (1 or 2).

**Build:**
- Long terms go to FTS5: each becomes `"term"` with any `"` doubled, so typed operators are plain text. A filtered term becomes `subject : "x"`. All are AND-ed. In a trigram index this is a substring match anywhere in the column.
- Short terms cannot use the index. Each becomes a `LIKE '%term%' ESCAPE '\'` condition on the filtered column, or an OR over all six columns when unfiltered, with `%`, `_` and `\` in the term escaped. They are AND-ed with the rest. (SQLite's `LIKE` ignores case only for ASCII and does not fold accents: a known small inconsistency for 1 to 2 character terms.)
- If **every** term is short there is no FTS5 query at all: the search is the `LIKE` conditions alone, and "best match" is not available. The results are shown newest first, with the notice "Best match needs a word of at least 3 characters".

**Tests:** substring in the middle, start and end of a word; case; accents both ways (`resume` finds `résumé`, `résumé` finds `resume`); a 3-character term at the boundary and a 2-character one; `cv`, `ai`, `50%`, `a_b`, a backslash; phrases containing punctuation and spaces; non-Latin text (CJK terms of 2 characters go through the `LIKE` path); filters; unbalanced quotes; every FTS5 operator and special character typed as text; very long input; a fuzz loop that feeds random strings through the whole chain and through SQLite and asserts it never errors.

### 3.5 The search query, order and paging

- `MATCH` (if there is a long term) on `message_search`, joined to `messages` and `accounts` (for the email) and left-joined to `message_bodies` (`has_body`).
- Account scope: the same filter as the list (`all` or one account). Folder: `Membership::HasNoneOf(&["SPAM", "TRASH"])`.
- Three orders, one query shape:

| Order | SQL order | Paging |
|---|---|---|
| Newest first | `date DESC, id DESC` | Keyset by `(date, id)`, like the list. No limit on depth |
| Oldest first | `date ASC, id ASC` | Keyset by `(date, id)`, comparison reversed |
| Best match (default) | `bm25(...)` ascending, then `date DESC, id DESC`. Weights: subject 10, sender 5, attachments 3, recipients 2, snippet 1, body 1 | `LIMIT/OFFSET`. A score is a float and a poor keyset, so this order is capped at the **500 best matches** (the UI says "Showing the 500 best matches; narrow the search or sort by date to see more"). The UI skips ids it already has if the index changed between pages |

- Ranking caveat: `bm25` over trigrams counts 3-letter pieces, so it rewards longer matches and several occurrences, but it is less sharp than word-based ranking. The column weights make a match in the subject or sender outrank one deep in a body. If it feels off in use, the weights are one line to change.
- `coverage`: messages in scope, and how many of them have a stored body.

### 3.6 Excerpts and highlighting (`excerpt.rs`, pure, in Rust)

SQLite's `snippet()` does not give reliable results with a trigram tokenizer and cannot cover the `LIKE` terms, so the excerpt is built in Rust from the matched row's text:
- Fold the text and the terms the same way (lower case, accents removed, character by character so positions map back to the original text).
- Look in the columns in this order: subject, sender, recipients, attachments, snippet, body. Take the first column that contains a term (a filtered term is only looked for in its own column).
- Cut a window of about 120 characters around the first match, with `…` at cut ends, and put two private-use characters (U+E000, U+E001) around **every** term occurrence in the window. The UI turns those into `<mark>` pieces **without any HTML from the database**.
- The result rows carry the matched columns' text only for the rows on the page (at most 50 rows).
- Tests: match at the start, middle and end; a window that has to be cut; accents; several terms; a term in a filter column only; no match found in the text (the row came from another column): fall back to the snippet; text with the marker characters in it (they are stripped first); a 200,000-character body.

### 3.7 IPC

New command `messages_search { accountId: number | null, query: string, order: "best" | "newest" | "oldest", next?: SearchNext, limit?: number }` returning `SearchPage { rows: SearchRow[], next: SearchNext | null, coverage: { messages, with_body }, notice: string | null }`.
- `SearchRow` is `MessageRow` plus `excerpt: string | null`.
- `SearchNext` is `{ after: Cursor }` (date orders) or `{ offset: number }` (best match). The UI passes it back unchanged.
- `notice` carries the one line to show about this search (for example, best match unavailable for short terms).
- Local only, works offline, no side effects. The query text is never logged.

## 4. Frontend

| Piece | Plan |
|---|---|
| `SearchBox.svelte` (new) | `<form role="search">`, a labelled `type="search"` input, a **Sort by** select (Best match, Newest first, Oldest first; remembered in `localStorage` like the scope). Debounce 300 ms after typing; Enter searches now; Esc clears. A status line (`aria-live="polite"`): "12 results", "No results", the notice, the 500-cap note, the coverage note |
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
| 1 | `text.rs`: `plain_text` with tests (blocks, entities, style skip, whitespace, big input, Unicode). Adds `unicode-normalization` and checks the offline build | 2 h |
| 2 | Migration V4 (trigram table), index maintenance in the five db paths, sweep, tests (V3 to V4 upgrade with data, every path, no orphans, accent option works). Measures the index size | 3 h |
| 3 | `search_query.rs`: `parse_query`, `build_match`, long and short terms, the tests and fuzz in 3.4 | 2.5 h |
| 4 | `excerpt.rs`: folding, window, markers, tests in 3.6 | 2 h |
| 5 | `db::search_messages` (three orders, both paging kinds, long and short terms), `search_coverage`, the `messages_search` command, tests (scope, folder, each order and its paging, the 500 cap, filters, all-short query, deleted messages disappear, performance check on 20,000 synthetic messages with both long and short terms) | 4 h |
| 6 | Frontend: `SearchBox`, sort select, shortcuts, state, list changes, `excerpt.ts` and its tests | 3.5 h |
| 7 | Docs: ADR-036 (trigram, supersedes the `PLAN.md` line), database, ipc-contract, data-flow, low-level-design, testing, security note, known issues, changelog; marks PLAN.md phase 4 | 1 h |

Total about 18 hours. Mutation checks on the query builder, the delete paths, the paging and the excerpt, as in Phase 3. Formatter, clippy, `cargo test`, `npm run check`, `npm test`, Prettier and a build before every commit.

## 6. Manual test (you, about 15 minutes, built app)

1. Search a word from a subject: found, highlighted, best match first. Switch the sort to Newest first and Oldest first: the order changes and the choice survives a restart.
2. Search the middle of a word (`voic` for `invoice`), the end of a word, and a word with capitals typed in lower case: found and highlighted.
3. Search an accented word without the accent and the reverse.
4. Search a word from the body of a message you opened, then one from a message you never opened: the first is found, the second is not, and the coverage line explains why. Open that message, search again: now found.
5. Type `from:` plus part of a sender, then `"two words"`: filters and phrase work.
6. Search a 2-letter term (`cv`) and a 1-letter one: results appear (a bit slower on a big mailbox). With only short terms, Best match shows the notice and sorts newest first.
7. Type `"` alone, `AND`, `-`, `*`, `%`, `_`, `foo:bar`: no error, no crash.
8. Press `/` and `Ctrl+K` with the focus elsewhere: the box takes focus. Press `/` inside a text field: it types a slash.
9. Switch account tabs while a search is shown: results follow the scope.
10. Turn off Wi-Fi: search still works. Remove an account: its messages disappear from the results.

## 7. Risks

| Risk | Mitigation |
|---|---|
| Users expect to find unopened bodies | The coverage line |
| The index drifts from the messages | One place per event, tests for each, `sweep_orphans` safety net; a later "rebuild index" is a one-line migration hook |
| FTS5 syntax injection | The query is built from tokens, never passed through; fuzz test |
| The trigram index is large | Measured in step 2; only opened bodies are indexed; scale is small. If it ever matters, index bodies with the word tokenizer and keep trigram for the header columns |
| Short terms scan the whole table | Measured on 20,000 messages in step 5; the scan reads stored text only; revisit if it is felt |
| Ranking is less sharp than with words | Column weights; weights are one line to tune; date orders are always available |
| Highlights miss on unusual accents | Result is still found; common Latin letters are tested |
| Best-match paging is unstable while the index changes | Capped at 500, the UI skips repeated ids; date orders use keyset paging |
| Search blocks during a big sync batch | Known (KI-11, dropped). Searches are short; revisit if it is felt |
| Plain-text extraction mangles words | Block tags become spaces, inline tags do not; tests with real-looking newsletter markup |

## 8. Not in this phase

Gmail-side search, typo tolerance, saved searches, an `is:`/date/label syntax, indexing attachment contents, downloading bodies for search.

## 9. Decisions (settled)

| # | Question | Decision |
|---|---|---|
| 1 | Which mail is searched | All mail except Spam and Trash, whatever folder is selected |
| 2 | Order | The user picks: Best match, Newest first, Oldest first. Default Best match |
| 3 | Bodies never opened | Nothing in v1; the coverage line says what is covered |
| 4 | Query syntax | Words, "phrases", `from:` `to:` `subject:`, and **matches anywhere inside words** (substring, trigram index). Richer filters and typo tolerance later |
| 5 | When it searches | 300 ms after typing, and on Enter |
| 6 | Highlighted excerpts | Yes |
| 7 | Gmail-side search | No; local only |
| 8 | Attachment names searchable | Yes |
| 9 | Shortcut | Both `/` and `Ctrl+K` |
| 10 | Existing stored bodies | The migration indexes them automatically |

**One default you can veto:** terms of 1 or 2 characters work through a slower scan (section 3.4). The alternative is to ignore them and say so, which is simpler and always fast but makes searches like `cv` or `ai` find nothing.
