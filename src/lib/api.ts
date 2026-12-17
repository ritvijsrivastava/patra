// Typed wrappers around the Rust commands and events. The contract is documented in
// docs/ipc-contract.md: change both together.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** Rust sends every error as `{ kind, message }`. */
export type AppError = {
  kind:
    | "offline"
    | "needs_login"
    | "needs_scope"
    | "busy"
    | "not_found"
    | "wrong_account"
    | "expired"
    | "other";
  message: string;
};

export type Folder = { id: string; name: string; synced: boolean; stored: number };

export type AuthState = "ok" | "needs_login" | "keystore_unavailable";

export type Account = {
  id: number;
  email: string;
  auth: AuthState;
  /** Inbox size according to Gmail, as last read. `null` before the first read. */
  inbox_total: number | null;
  /** Seconds since the Unix epoch. */
  inbox_total_at: number | null;
  folders: Folder[];
};

export type SyncReport = {
  account_id: number;
  ok: boolean;
  error?: AppError;
  folders: Folder[];
};

export type Cursor = { date: number; id: number };

export type MessageRow = {
  id: number;
  account_id: number;
  account_email: string;
  subject: string | null;
  from_name: string | null;
  from_addr: string | null;
  /** Milliseconds since the Unix epoch. */
  date: number;
  snippet: string;
  is_read: boolean;
  is_starred: boolean;
  /** The body is stored, so the message opens without a connection. */
  has_body: boolean;
  /** Search results only: the matching text, with U+E000 before and U+E001 after each match. */
  excerpt?: string | null;
  /** Search results only: only some of the typed words match. These come after the full matches. */
  partial?: boolean;
};

export type MessagePage = { rows: MessageRow[]; next: Cursor | null };

/** The Starred section: the newest starred messages of a folder, and how many there are in all. */
export type StarredSection = { rows: MessageRow[]; total: number };

/** What the user can do to a message. Each is a label change that Gmail hears of later. */
export type Action =
  | "archive"
  | "move_to_inbox"
  | "trash"
  | "restore"
  | "spam"
  | "not_spam"
  | "star"
  | "unstar"
  | "mark_read"
  | "mark_unread";

export type MessageHeader = {
  id: number;
  account_id: number;
  account_email: string;
  /** The provider's id for the message. */
  remote_id: string;
  subject: string | null;
  from_name: string | null;
  from_addr: string | null;
  /** Raw header values. */
  to_addrs: string | null;
  cc_addrs: string | null;
  bcc_addrs: string | null;
  /** Milliseconds since the Unix epoch. */
  date: number;
  snippet: string;
  is_read: boolean;
  is_starred: boolean;
};

export type StoredAttachment = {
  /** For `saveAttachment`. Changes when the message's body is saved again. */
  id: number;
  filename: string;
  mime_type: string;
  size: number;
  content_id: string | null;
  is_inline: boolean;
};

export type StoredBody = {
  /** Sanitized by Rust. Remote images carry `data-patra-src` instead of `src`. */
  html: string | null;
  text: string | null;
  /** Remote images were blocked: offer "Load images". */
  had_remote_content: boolean;
  /** Part of the message was left out (size or depth limits). */
  truncated: boolean;
  /** Milliseconds since the Unix epoch. */
  fetched_at: number;
  /** Names and sizes only; downloading is not supported yet. */
  attachments: StoredAttachment[];
};

export type MessageView = {
  header: MessageHeader;
  body: StoredBody;
  /** Ids of the folders the message is in now (`INBOX`, `ARCHIVE`, `SENT`, `DRAFT`, `SPAM`, `TRASH`). */
  folders: string[];
};

export type SyncProgress = { account_id: number; stored: number };

/**
 * One account's outbox: label changes (archive, trash, star, ...) that Gmail has not confirmed
 * yet. Also the payload of the `gmail-outbox` event.
 */
export type OutboxStatus = {
  account_id: number;
  /** Changes waiting to be sent. */
  pending: number;
  /** A send is running. */
  sending: boolean;
  /** Why the last send stopped. The changes stay in the outbox. */
  error: { kind: AppError["kind"]; message: string } | null;
  /** Reasons of the changes the last send gave up on. */
  dropped: string[];
};

/** Turns whatever a rejected `invoke` carries into an `AppError`. */
export function toAppError(e: unknown): AppError {
  if (typeof e === "object" && e !== null && "kind" in e && "message" in e) {
    return e as AppError;
  }
  return { kind: "other", message: String(e) };
}

// Local only (SQLite and keystore): works offline.
export const accountsList = () => invoke<Account[]>("accounts_list");

// `excludeStarred` leaves starred messages out: it is the list under the Starred section.
export const listMessages = (
  accountId: number | null,
  folder: string,
  cursor: Cursor | null,
  limit?: number,
  excludeStarred?: boolean,
) => invoke<MessagePage>("messages_list", { accountId, folder, cursor, limit, excludeStarred });

// Local only. Empty for Trash and Spam. At most 100 rows; `total` counts them all.
export const listStarred = (accountId: number | null, folder: string) =>
  invoke<StarredSection>("messages_starred", { accountId, folder });

/** Valid for `expires_in_ms` (5 seconds): the time the change is held back from Gmail. */
export type UndoToken = { id: number; expires_in_ms: number };

/** What an action did. `undo` is null when no message changed, so there is nothing to undo. */
export type ActResult = { rows: MessageRow[]; undo: UndoToken | null };

// Local only, and never waits for Gmail: the labels change in SQLite at once and the change is
// sent about 5 seconds later. At most 500 messages. All of them change, or none (a message that
// no longer exists rejects with `{ kind: "other" }`).
export const actOnMessages = (messageIds: number[], action: Action) =>
  invoke<ActResult>("messages_act", { messageIds, action });

// Reverses an action with the token it returned. Rejects with `{ kind: "expired" }` ("Too late
// to undo.") when the 5 seconds are over or the token was used. Resolves with the updated rows.
export const undoAction = (id: number) => invoke<MessageRow[]>("message_undo", { id });

// Local for a message opened before. The first time it needs the network and can reject with
// `{ kind: "offline" }` or `{ kind: "needs_login" }`.
export type SearchOrder = "best" | "newest" | "oldest";

/** Where the next page of search results starts. Pass the previous page's value back unchanged. */
export type SearchNext = { after: Cursor & { tier: number } } | { offset: number };

export type SearchPage = {
  rows: MessageRow[];
  /** `null` on the last page. */
  next: SearchNext | null;
  /** Messages in the searched scope, and how many of them have a stored body. */
  coverage: { messages: number; with_body: number };
  /** Typed terms left out of the search, as typed. */
  ignored: string[];
};

// Local only (SQLite): works offline. Searches all mail except Spam and Trash. `next` is the
// previous page's `next`, with the same query, order and account.
export const searchMessages = (
  accountId: number | null,
  query: string,
  order: SearchOrder,
  next: SearchNext | null,
  limit?: number,
) => invoke<SearchPage>("messages_search", { accountId, query, order, next, limit });

export const getMessage = (messageId: number) => invoke<MessageView>("message_get", { messageId });

// Opens a link from a message in the system browser. Rust refuses anything but http, https and
// mailto.
export const openLink = (url: string) => invoke<void>("open_link", { url });

// Need the network. They reject with `{ kind: "offline" }` when Google cannot be reached.
export const refreshAccount = (accountId: number) =>
  invoke<Account>("gmail_refresh", { accountId });
// With `accountId` the sign-in renews that account: Google preselects it, and a different
// account is rejected with `{ kind: "wrong_account" }`. Without it any account is accepted.
export const login = (accountId?: number) => invoke<Account>("gmail_login", { accountId });
export const syncAccounts = (accountIds: number[], folder: string) =>
  invoke<SyncReport[]>("gmail_sync", { accountIds, folder });

// Local only (SQLite and memory): how many changes wait, and what the last send did.
export const outboxStatus = () => invoke<OutboxStatus[]>("outbox_status");

/**
 * Sends the waiting changes of these accounts now and resolves when the sends have finished. A
 * failure is in the returned status, not a rejection. `skipHold` is for the Send now button:
 * changes still in the 5-second undo hold go too. Without it they stay until the hold has passed
 * (the network came back).
 */
export const outboxSendNow = (accountIds: number[], skipHold: boolean) =>
  invoke<OutboxStatus[]>("outbox_send_now", { accountIds, skipHold });

/** A file saved in the Downloads folder. */
export type SavedFile = {
  /** Full path, for `showFolder`. */
  path: string;
  /** The name it got: cleaned, or "a (1).pdf" when a file of that name existed. */
  name: string;
  size: number;
};

/** What Save all did. `folder` is null when no file was saved (no folder is made then). */
export type SavedAll = {
  folder: string | null;
  saved: SavedFile[];
  failed: { name: string; reason: string }[];
};

// Download one attachment (Gmail, so it needs the network) and save it in the Downloads folder
// without a dialog. A file is never overwritten. Rejects with `{ kind: "offline" }`,
// `needs_login`, `needs_scope`, `not_found` or `other` (too large, cannot write, or the
// attachment is no longer stored: open the message again).
export const saveAttachment = (attachmentId: number) =>
  invoke<SavedFile>("attachment_save", { attachmentId });

// Save every attachment of a message except the inline images it shows, into a new folder in
// Downloads named after the subject. A failure for one file does not stop the others. Rejects
// with `offline`, `needs_login` or `needs_scope` when nothing was saved, and `other` when the
// sizes add up to more than 100 MB or there is nothing to save.
export const saveAllAttachments = (messageId: number) =>
  invoke<SavedAll>("attachments_save_all", { messageId });

// Opens a folder (or the folder of a file) in the file manager. Only inside Downloads.
export const showFolder = (path: string) => invoke<void>("show_folder", { path });

// Deletes the account and its local mail.
export const logout = (accountId: number) => invoke<void>("gmail_logout", { accountId });

// Events pushed by Rust.
export const onAuthUrl = (handler: (url: string) => void): Promise<UnlistenFn> =>
  listen<string>("gmail-auth-url", (e) => handler(e.payload));
export const onOutbox = (handler: (s: OutboxStatus) => void): Promise<UnlistenFn> =>
  listen<OutboxStatus>("gmail-outbox", (e) => handler(e.payload));
export const onSyncProgress = (handler: (p: SyncProgress) => void): Promise<UnlistenFn> =>
  listen<SyncProgress>("gmail-sync-progress", (e) => handler(e.payload));
