// Typed wrappers around the Rust commands and events. The contract is documented in
// docs/ipc-contract.md: change both together.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** Rust sends every error as `{ kind, message }`. */
export type AppError = {
  kind: "offline" | "needs_login" | "busy" | "not_found" | "wrong_account" | "other";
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

export type MessageView = { header: MessageHeader; body: StoredBody };

export type SyncProgress = { account_id: number; stored: number };

/** Turns whatever a rejected `invoke` carries into an `AppError`. */
export function toAppError(e: unknown): AppError {
  if (typeof e === "object" && e !== null && "kind" in e && "message" in e) {
    return e as AppError;
  }
  return { kind: "other", message: String(e) };
}

// Local only (SQLite and keystore): works offline.
export const accountsList = () => invoke<Account[]>("accounts_list");

export const listMessages = (
  accountId: number | null,
  folder: string,
  cursor: Cursor | null,
  limit?: number,
) => invoke<MessagePage>("messages_list", { accountId, folder, cursor, limit });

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

// Deletes the account and its local mail.
export const logout = (accountId: number) => invoke<void>("gmail_logout", { accountId });

// Events pushed by Rust.
export const onAuthUrl = (handler: (url: string) => void): Promise<UnlistenFn> =>
  listen<string>("gmail-auth-url", (e) => handler(e.payload));
export const onSyncProgress = (handler: (p: SyncProgress) => void): Promise<UnlistenFn> =>
  listen<SyncProgress>("gmail-sync-progress", (e) => handler(e.payload));
