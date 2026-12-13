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
};

export type MessagePage = { rows: MessageRow[]; next: Cursor | null };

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
