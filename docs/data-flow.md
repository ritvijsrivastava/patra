# Data flow

What happens, in order, for each user action. Code-level detail with snippets: [codebase-walkthrough.md](codebase-walkthrough.md). Message shapes: [ipc-contract.md](ipc-contract.md).

## 1. App start (local first)

Nothing before the first render waits for the network.

```mermaid
sequenceDiagram
    autonumber
    participant UI as Svelte (app.start)
    participant L as lib.rs run()
    participant C as Rust commands
    participant DB as SQLite
    participant KS as Keystore
    participant GM as Google / Gmail

    L->>KS: secrets::init() (warn only on failure)
    L->>DB: Db::open (pragmas, migrations)
    L->>L: manage Db, Sessions, AccountLocks, LoginLock
    UI->>UI: scope = localStorage "patra.scope" (default "all")
    UI->>C: accounts_list
    C->>DB: list_accounts, sync_state, folder counts
    C->>KS: has an entry? (per account)
    C-->>UI: Account[] (auth, last inbox_total, folders)
    UI->>C: messages_list(accountId or null, folder, no cursor)
    C->>DB: list_messages
    C-->>UI: first page, rendered
    Note over UI: ready = true. The screen is usable offline.
    par for each account, in the background
        UI->>C: gmail_refresh(accountId)
        C->>GM: token refresh, GET labels/INBOX
        alt reachable
            C->>DB: save inbox_total, inbox_total_at, clear needs_login
            C-->>UI: Account (fresh)
        else invalid_grant
            C->>DB: needs_login = 1
            C-->>UI: Account with auth needs_login
        else offline
            C-->>UI: error kind offline, banner shown
        end
    end
```

## 2. Add an account (sign in)

```mermaid
sequenceDiagram
    autonumber
    participant UI as Svelte
    participant C as gmail_login
    participant LS as Loopback listener 127.0.0.1:port
    participant B as Browser
    participant G as Google
    participant GM as Gmail API
    participant DB as SQLite
    participant KS as Keystore

    UI->>C: invoke("gmail_login", accountId?)
    C->>C: take LoginLock (Busy if another sign-in is open)
    C->>DB: with accountId: look up its email (expected)
    C->>C: load google_client.json, PKCE verifier+challenge, state
    C->>LS: bind port 0 (OS picks the port)
    C-->>UI: event gmail-auth-url (fallback link)
    C->>B: xdg-open auth URL (with login_hint=expected when renewing)
    B->>G: user signs in and consents
    G-->>B: redirect to http://127.0.0.1:port/?code&state
    B->>LS: GET /?code=...&state=...
    LS->>LS: check state equals expected
    LS-->>B: "Signed in. You can close this tab."
    C->>G: POST token (code + verifier)
    G-->>C: access_token + refresh_token
    C->>GM: GET profile (email)
    C->>C: renewing? email must equal expected, else wrong_account and stop (nothing saved)
    C->>DB: upsert_account(lowercase email) gives id (same email reuses the row)
    C->>KS: save "gmail:id" = {email, refresh_token}
    C->>C: Sessions.replace(id, Api)
    C->>DB: clear needs_login
    C->>GM: GET labels/INBOX (best effort) then save inbox_total
    C-->>UI: Account
    UI->>C: accounts_list, messages_list (reload)
```

Failure exits: 5-minute timeout, state mismatch (400 page + error), user cancels (`?error=`), no refresh token returned, another sign-in already open (`busy`), no network (`offline`), a different account than the one being renewed (`wrong_account`).

## 3. Sync (one or many accounts)

The UI sends the account ids in scope. Unified view: every account except those flagged `needs_login`. Single view: just that account.

```mermaid
flowchart TD
    A[UI: Sync clicked] --> B[invoke gmail_sync accountIds, folder]
    B --> C[Folder::parse, sort and dedup ids]
    C --> P[join_all: one sync_one per account, in parallel]
    P --> L1{try_lock account}
    L1 -- busy --> RB[report: error busy]
    L1 -- got it --> L2{needs_login flag set?}
    L2 -- yes --> RN[report: error needs_login, no network call]
    L2 -- no --> S[open_session: cached Api or connect]
    S -- offline / error --> RE[report: that error]
    S --> Y[sync::sync]
    Y --> D[GET labels, db::sync_labels]
    D --> E{folder is Inbox?}
    E -- yes --> F[sync_inbox]
    E -- no --> G[sync_folder]
    F --> H{Inbox state done?}
    H -- no --> I[sync_folder Inbox]
    H -- yes --> J
    I --> J{history_id stored?}
    J -- yes --> K[incremental]
    J -- no --> R[repair]
    K -- NotFound 404 --> R
    K -- ok --> M[report: ok]
    R --> M
    G --> M
    Y -- NeedsLogin --> MK[mark needs_login, drop session]
    RB --> OUT[reports returned to UI]
    RN --> OUT
    RE --> OUT
    M --> OUT
    MK --> OUT
```

Each account has its own `Api` (own pacing, own token) and its own lock. They share one SQLite connection, so only the short DB writes serialize. Every `store_batches` call emits `gmail-sync-progress` `{account_id, stored}`. After the reports return, the UI re-reads `accounts_list` and `messages_list`.

## 4. `sync_folder` (first run, resume, refresh)

```mermaid
flowchart TD
    S[read folder state] --> M{state}
    M -- absent --> A[log starting]
    M -- in_progress --> R[log resuming]
    M -- done --> F[log refreshing]
    A --> H
    R --> H
    F --> H
    H{history_id stored?} -- no --> P[GET profile, store history_id]
    H -- yes --> I
    P --> I{state absent?}
    I -- yes --> W[state = in_progress]
    I -- no --> T
    W --> T{first run?}
    T -- yes --> TK[load saved page_token]
    T -- no --> P1[page_token = none]
    TK --> L
    P1 --> L[list_message_ids page 500]
    L -- InvalidPageToken on the saved token --> DT[delete page_token, restart from page one, once]
    DT --> L
    L --> X[ids not stored = wanted]
    X --> SB[store_batches: fetch 100, store what arrived, progress]
    SB -- fetch error --> ERR[return the error after storing the partial result]
    SB --> N{next_page_token?}
    N -- yes --> Y{first run?}
    Y -- yes --> SV[save page_token]
    Y -- no --> L
    SV --> L
    N -- no --> Z{first run?}
    Z -- no --> RF[refetch stored members Gmail did not list]
    Z -- yes --> END
    RF --> END[sweep orphans, state = done, delete page_token]
```

## 5. `incremental` (Inbox, after the first sync)

```mermaid
flowchart TD
    A[page through history.list from stored history_id] --> B[changes: id to latest labels<br/>deleted: ids]
    B --> C[drop changes that were also deleted]
    C --> D{for each changed id}
    D -- already stored --> W[wanted]
    D -- labels unknown --> W
    D -- labels known and include INBOX --> W
    D -- otherwise --> X[skip: not our folder]
    W --> E[fetch_metadata wanted]
    E -- error --> NO[return the error: nothing written, history_id unchanged, replay next time]
    E --> F[404s join deleted]
    F --> G{hidden?<br/>SPAM and spam never synced<br/>or TRASH and trash never synced}
    G -- yes --> DR[dropped: removed locally]
    G -- no --> H{stored or in Inbox?}
    H -- yes --> K[keep: upsert]
    H -- no --> DR
    K --> Z[one db.run: upsert, delete, save new history_id LAST]
    DR --> Z
    F --> Z
```

If `history.list` answers 404, or no `history_id` exists, the Inbox sync runs `repair`.

## 6. `repair`

```mermaid
flowchart LR
    A[GET profile: new history_id] --> B[ids = all stored ids + all Inbox ids via paged list]
    B --> C[store_batches: refetch all, 404s deleted]
    C --> D[sweep orphans]
    D --> E[save new history_id]
```

Not resumable: a crash starts over. Expensive on a large mailbox, but needed only after a long absence.

## 7. Sign out one account

```mermaid
sequenceDiagram
    participant UI
    participant C as gmail_logout
    participant KS as Keystore
    participant G as Google
    participant DB as SQLite

    UI->>C: invoke("gmail_logout", accountId) after a second confirming click
    C->>C: take the account lock (Busy if a sync runs)
    C->>DB: get_account (none: return Ok)
    C->>KS: load refresh token
    C->>G: POST revoke (errors ignored)
    C->>KS: clear entry
    C->>DB: delete_account (one transaction)
    C->>C: Sessions.remove
    C-->>UI: Ok
    UI->>UI: if this was the scope, scope = "all"; accounts_list, messages_list
```

## 8. Token and session lifecycle

```mermaid
flowchart LR
    R[refresh token<br/>keystore, long-lived] -->|first use in this run| A[access token<br/>memory, about 1 hour]
    A --> API[Api in Sessions<br/>one per account, kept for the app run]
    API -->|bearer on each GET| GM[Gmail API]
    GM -- 401 first time --> RF[refresh once, retry]
    RF --> API
    GM -- 401 again --> NL[NeedsLogin]
    R -- Google invalid_grant --> NL
    NL --> FL[needs_login flag in sync_state, session dropped]
```

The access token is never stored. Later commands reuse the cached `Api`, so pacing (including a slowed pace) persists until restart or sign-out.

## 9. Error propagation

```mermaid
flowchart LR
    E1[reqwest / io / rusqlite / tauri error] -->|From impl| ERR[gmail::Error]
    E0[connect failure or timeout] -->|From reqwest::Error| OFF[Error::Offline]
    E2[Gmail HTTP status] -->|Api::get| ERR
    OFF --> ERR
    ERR -->|"? in command"| CMD[command returns Err, or SyncReport.error]
    CMD -->|"Serialize: kind + message"| P[JS rejects / report with AppError]
    P --> UI[fail: offline sets the banner,<br/>others set the red error line]
```

Internal control flow also uses errors: `NotFound` from `history` triggers `repair`; `InvalidPageToken` triggers a restart from page one; `NeedsLogin` flags the account.

## 10. Offline behaviour

| Action | Offline result |
|---|---|
| App start, account tabs, folder counts, message list | Work (SQLite and keystore only). |
| Inbox total | Shown from `sync_state` with "as of <date>" while the banner is up. |
| `gmail_refresh` (automatic at start, "Try again") | Rejects with `offline`; banner stays. |
| Sync | Each account's report has `error.kind = "offline"`; banner shown; no red error. A network that drops packets is detected after the 10 s connect timeout. |
| Search | Works (SQLite only). Covers header text of every synced message and the body of messages opened before |
| Archive, trash, star, mark read, spam, one message or a selection (`messages_act`), and their undo (`message_undo`) | Work: the list changes at once and the change waits in `pending_actions`, held back for 5 seconds. The delayed send, the timer and `outbox_send_now` send it when the connection is back. |
| Open a message | Works if it was opened before (body stored). Otherwise `offline`; the list marks which messages are stored (`has_body`). |
| Add account | Rejects with `offline` (the token exchange needs Google). |
| Sign out | Works locally; the Google revoke fails silently. |

The banner clears on the next successful network action or when the browser fires `online`.

## 10b. Open a message (Phase 3)

```mermaid
sequenceDiagram
    participant UI
    participant M as mail::message_get
    participant DB as SQLite
    participant G as gmail::download_body
    participant API as Gmail API
    UI->>M: message_get(messageId)
    M->>DB: get_message_header + get_body + needs_inline_refresh
    alt body stored (and not older than the inline images)
        DB-->>M: body (no network)
    else never opened, or a stored body with a cid picture and no part_id, and the app is online
        M->>G: download_body(header)
        G->>API: GET messages/{id}?format=full (open_session, may refresh the token)
        API-->>G: part tree
        G->>G: mime::parse_body, then sanitize_html (blocking thread)
        G->>G: cid_references, then inline::collect (fetch the pictures the HTML shows, 4 at a time)
        G->>DB: save_body (one transaction: body, attachments, picture bytes)
        M->>DB: get_body
    end
    M->>DB: inline_images (only when the HTML has a data-patra-cid marker)
    M->>M: fill_inline_images: each marker becomes a data: image (bytes checked as PNG, JPEG, GIF or WebP)
    M-->>UI: MessageView { header, body }
```

- No account lock is taken: reading works while that account syncs.
- Errors: `offline` and `needs_login` (which also sets the needs-login flag) go to the UI as they are. A message deleted while downloading is `not_found`.
- A stored body is not refetched, with one exception (Phase 6 part B): a body saved before schema V7 that lists a picture with a Content-ID (`db::needs_inline_refresh`) is downloaded once more, so its `cid:` pictures appear. It happens only when the app has talked to Google since it started (`sessions.get(account)`), so opening an old message offline stays instant, and any failure keeps the stored body. After the new save the attachments have a `part_id`, so it happens once.
- If fetching a picture fails with `offline`, `needs_login` or `needs_scope`, the whole download fails and nothing is stored (opening again tries again). Any other failure only loses that picture. The stored HTML keeps the markers and never the bytes; the `data:` images exist only in the `MessageView` sent to the UI.
- `MessageView` also carries `folders`, the ids of the folders the message is in, so the UI offers the right actions (Phase 5).
- After the message shows, the UI marks an unread one read with `messages_act` (`mark_read`, see 10d), except in Trash and Spam. It works offline like any action and shows no undo toast.

## 10c. Search (Phase 4)

```mermaid
sequenceDiagram
    participant UI
    participant M as mail::messages_search
    participant Q as search_query
    participant DB as SQLite (message_search)
    participant X as excerpt
    UI->>M: messages_search(accountId, query, order, next)
    M->>Q: parse_query(query)
    Q-->>M: terms, ignored (under 3 characters, beyond 12)
    M->>Q: build_match(terms)
    alt no terms
        M->>DB: coverage only
    else terms
        M->>DB: search_messages (MATCH, scope, not Spam/Trash, order, page) and coverage
        DB-->>M: hits (row + indexed text)
        M->>X: make(text, terms) for each hit
    end
    M-->>UI: SearchPage { rows, next, coverage, ignored }
```

- Local only: no network, works offline. The index is kept current by sync (header text), by opening a message (body text) and by the delete paths.
- Tiers: with two or more plain words, `build_plan` gives a query for "any word" (which finds the messages) and one for "all words" (which marks the full matches, tier 0; the rest are tier 1). Filtered terms are required in both. Every order puts tier 0 first.
- Order: `newest` and `oldest` page with a `(tier, date, id)` cursor; `best` orders by tier, then `bm25` (the whole typed text and runs of neighbouring words are in the query as phrases, so a message with the words in a row scores above one with them apart), pages with an offset and stops at 500 results, partial matches included.
- Searching waits while a sync batch is being written (one SQLite connection).

## 10d. An action, the undo hold and the outbox (Phase 5 and Phase 6 part A)

```mermaid
sequenceDiagram
    participant UI
    participant M as mail::act_on_messages
    participant DB as SQLite
    participant U as UndoStore
    participant O as outbox::send_account
    participant G as Gmail
    UI->>M: messages_act(messageIds, action)  (one message or up to 500)
    M->>DB: enqueue_actions: only the real changes, merged into pending_actions, updated_at_ms = now (one transaction)
    M->>U: insert(the reverse of what was made) -> token
    M-->>UI: { rows, undo: token or null } (no network wait)
    M->>O: send_after_hold(account): wait 5.25 s, then send_account(Respect)
    alt Undo inside 5 s
        UI->>M: message_undo(token.id)
        M->>U: take(token) (once; Expired when older than 5 s)
        M->>DB: enqueue_changes(the reverse): the merge cancels the waiting row
        M-->>UI: the updated rows (UI reloads the first page)
    else nothing undone
        O->>DB: claim_pending(now - 5 s): rows older than the hold, marked sending
        O->>G: modify / trash / untrash per message, or batchModify for 10+ identical changes
        alt Gmail accepts
            O->>DB: finish_pending: delete the row if seq is unchanged, store the labels Gmail reports
        else offline, sign-in or scope rejected
            O->>DB: release_pending: rows stay, no failure counted
        else another error
            O->>DB: fail_pending (attempts + 1); a batch is retried one by one; 5 failures drop the row and refetch the message
        end
        O-->>UI: event gmail-outbox (status)
    end
```

- **The hold.** A change is sent only when its row is older than `UNDO_HOLD` (5 s); every merge restarts it. All triggers honor it (`Hold::Respect`): the delayed send after an action, after every sync, app start, the timer, and `outbox_send_now` without `skipHold` (the browser `online` event). Send now passes `skipHold: true` (`Hold::Skip`) and sends everything, held or not, and the UI hides the toast.
- **Undo.** The token holds what each message really changed (a star on a starred message is not in it). An undo that arrives while the row is still waiting is cancelled by the merge rules, so Gmail hears nothing. If a sender picked the row at the 5-second mark, the merge records the undo and it is sent (the row is `sending`), so Gmail ends up right. An expired or used token answers `expired` ("Too late to undo.").
- **After an app close** inside the 5 seconds the change is in SQLite and goes out at the next start (or the timer); the token is memory only, so the undo is gone.
- **The UI** (`lib/app.svelte.ts`): `act` and `actOnSelection` show the toast (`lib/undoToast.ts`) from the returned token, except the automatic mark read on open; `undo()` calls `message_undo` and reloads the list.

A send also starts at app start, after every sync, from `outbox_send_now` (Send now, browser `online`), 5.25 seconds after each action, and from a timer every 60 seconds (every 5 minutes after 5 failed rounds) while a change is ready. Rules: `docs/plans/phase-5-actions.md` sections 3 and 4, `docs/plans/phase-6-multiselect-attachments.md` part A, ADR-039, ADR-040 and ADR-042.

## 10e. Saving attachments (Phase 6 part B)

```mermaid
sequenceDiagram
    participant UI
    participant C as gmail::attachments
    participant DB as SQLite
    participant API as Gmail API
    participant FS as Downloads folder
    UI->>C: attachment_save(attachmentId)
    C->>DB: get_attachment (account, message id, remote_part_id, part_id)
    C->>API: GET messages/{id}/attachments/{attachmentId} (5 units)
    alt Gmail refuses the id (404) or the part has none
        C->>API: GET messages/{id}?format=full, find the part by part_id (or by name and size for old rows)
        API-->>C: the bytes inline, or a fresh attachmentId
    end
    C->>FS: save_new_file: claim a free name, write a temporary file, rename
    C-->>UI: SavedFile { path, name, size }
    UI->>C: show_folder(path): only inside Downloads, resolved first
```

- **Save all** (`attachments_save_all(messageId)`) does the same for every attachment except inline images, two at a time through the same paced `Api`, into a new folder in Downloads named after the subject. The folder is made when the first file arrives, so offline makes nothing. `offline`, `needs_login` and `needs_scope` stop the run: with nothing saved they are the error, otherwise the files not tried are listed as failed. Any other failure is listed and the rest go on. Over 100 MB announced: nothing is downloaded.
- Offline: `attachment_save` rejects with `offline` and the UI says "Saving needs a connection." Saving is the only attachment action that needs the network.
- The UI (`lib/app.svelte.ts`) keeps what each Save button did in `saves` (by attachment id) and `saveAllState`, cleared when another message opens; an answer that arrives after that is dropped.

## 11. Events (Rust to UI)

| Event | Emitted by | When | UI effect |
|---|---|---|---|
| `gmail-auth-url` | `gmail_login` | Before opening the browser | Shows a copy-paste link |
| `gmail-sync-progress` `{account_id, stored}` | `sync_account` closure, called by `store_batches` | After every stored batch | Updates that account's "N messages stored" line |
| `gmail-outbox` `OutboxStatus` | `outbox::send_account` | A send starts or ends | Updates the "N changes waiting" line (step 6) |

The UI clears both in `#run`'s `finally` block.
