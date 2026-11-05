# Patra: design plan

Email client. Tauri (Rust) + SvelteKit (SPA mode, `adapter-static`, SSR off).
Targets: Linux desktop, Android. Providers: Gmail REST API first, Fastmail JMAP later.
Status: design only. No implementation yet.

## Decisions

### Architecture
- Local-first. SQLite (`rusqlite`, `bundled`, WAL, one writer, many readers) with FTS5 search.
- UI reads only from SQLite. Provider code only writes to SQLite. The schema is the abstraction.
- No generic `Provider` trait yet. Gmail lives in its own module. Extract a trait when JMAP is added.
- Sync window is configurable per account. Default: about 6 months on Android, "all" on desktop. Headers are always synced. Bodies sync only inside the window.

### Schema (sketch)
- `accounts`: id, provider, email, sync window, sync state (Gmail `historyId`).
- `labels`: id, account_id, remote_id, name, role.
- `messages`: id, account_id, remote_id, thread_id, subject, from, to, date, snippet, `is_read`, `is_starred`, `body_state` (`none` | `text_only` | `full`).
- `message_labels`: message_id, label_id (many-to-many).
- `message_bodies`: message_id, text, html (zstd-compressed). Separate table so list queries stay fast.
- Later: `attachments` (metadata only), `sync_state` (key/value), `message_search` (FTS5 external-content).
- Local integer PKs, unique `(account_id, remote_id)`.
- `thread_id` is a column on `messages`. No `threads` table yet.
- `UNREAD` and `STARRED` are columns, translated from Gmail labels (and JMAP keywords later).
- FTS5 tokenizer: `unicode61`, diacritics removed, prefix indexes. No trigram for now.
- Attachments are never stored locally. Fetch on demand.

### Sync
- Initial sync is newest-first, resumable, one SQLite transaction per batch, upserts.
- Initial sync is a reconcile against an empty DB. Same code path for resets and repair.
- Reconcile: list all remote IDs, delete local rows missing remotely, fetch only missing IDs, refresh labels and flags.
- Incremental: Gmail `history.list` from the stored `historyId`. Expired `historyId` (404) triggers reconcile.
- Rate limits (429, 403 `rateLimitExceeded`): exponential backoff with jitter, cap about 60 s, honor `Retry-After`.

### Auth
- Bring-your-own Google Cloud OAuth client. No credentials in the repo.
- Desktop: "Desktop app" client type, loopback redirect, PKCE. Tokens in OS keystore.
- Scope: `gmail.readonly` first. Adding `gmail.modify` and `gmail.send` later needs re-consent.
- Users publish their own consent screen as "In production" (unverified) to avoid 7-day token expiry.
- README needs a step-by-step Google Cloud setup guide (phase 1).
- UNVERIFIED: Android OAuth flow (Android client type with custom scheme and signing SHA-1, versus loopback). Test in phase 0/1.

### Rendering and security
- Store raw HTML. Sanitize at render time with `ammonia`.
- Render in a sandboxed iframe (`srcdoc`, `sandbox` without `allow-scripts`), CSP `default-src 'none'`, `style-src 'unsafe-inline'`.
- Remote images blocked by default. Per-sender "always load" allow list.
- Links open in the system browser. Show the real URL if it differs from the link text.
- `cid:` images resolved locally from attachments.
- Plain-text fallback if sanitizing fails or HTML is empty.

### Android
- v1: sync on app open and while in foreground only.
- Later phase: WorkManager polling (15 min minimum) and notifications, via a custom Tauri Kotlin plugin.
- Gmail push is out (needs Pub/Sub). Revisit with JMAP EventSource.

## Phases (Gmail only)

0. Skeleton spike: Tauri + SvelteKit builds and runs on Linux and a real Android phone. Test the Android OAuth question here. (0.5 to 1 day)
1. Gmail login: OAuth PKCE, keystore, README setup guide. (1 to 2 days)
2. Read-only sync: labels and headers into SQLite. (2 to 3 days)
3. Reading: message list and view, sanitized HTML, images blocked. (3 to 4 days)
4. Search: bodies in window, FTS5 index, search box. (2 days)

Estimates assume one developer working full days.

## Later (not designed yet)
- Actions: archive, delete, star, mark read.
- Compose and send (`mail-builder` or `lettre`; Gmail `messages.send`).
- Fastmail JMAP (extract provider trait here).
- Outbox and offline compose.
- Android background sync and notifications.
- Multi-account polish, threading view details, dark mode for email HTML.

## Open questions
- Android OAuth approach (phase 0/1).
- Threaded list view or flat list for the first UI.
- Multi-account in the first release, or one account first.
