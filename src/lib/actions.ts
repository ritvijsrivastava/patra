// Which actions to offer for a message, and what an action does to the list on screen.
// Pure: no Tauri, so `node --test` can run it.
import type { Action, MessageRow } from "./api";

export type ActionButton = { action: Action; label: string };

/** The folders in the order their buttons are listed. */
const FOLDER_ORDER = ["INBOX", "ARCHIVE", "SENT", "DRAFT", "SPAM", "TRASH"];

/** The buttons of each folder, in order. */
export const FOLDER_ACTIONS: Record<string, Action[]> = {
  INBOX: ["archive", "trash", "spam", "star", "mark_unread"],
  ARCHIVE: ["move_to_inbox", "trash", "spam", "star", "mark_unread"],
  SENT: ["trash", "star", "mark_unread"],
  DRAFT: ["trash", "star", "mark_unread"],
  SPAM: ["not_spam", "trash", "star", "mark_unread"],
  TRASH: ["restore", "star", "mark_unread"],
};

const LABELS: Record<Action, string> = {
  archive: "Archive",
  move_to_inbox: "Move to Inbox",
  trash: "Trash",
  restore: "Restore",
  spam: "Mark as spam",
  not_spam: "Not spam",
  star: "Star",
  unstar: "Unstar",
  mark_read: "Mark read",
  mark_unread: "Mark unread",
};

export function labelOf(action: Action): string {
  return LABELS[action];
}

/**
 * The buttons for a message that is in `folders`. A message in several folders gets the union,
 * in the order of the folders. "Star" becomes "Unstar" for a starred message, and "Mark unread"
 * becomes "Mark read" for an unread one.
 */
export function buttonsFor(
  folders: string[],
  state: { is_starred: boolean; is_read: boolean },
): ActionButton[] {
  const actions: Action[] = [];
  for (const folder of FOLDER_ORDER) {
    if (!folders.includes(folder)) continue;
    for (const action of FOLDER_ACTIONS[folder]) {
      if (!actions.includes(action)) actions.push(action);
    }
  }
  return actions.map((action) => {
    const shown: Action =
      action === "star" && state.is_starred
        ? "unstar"
        : action === "mark_unread" && !state.is_read
          ? "mark_read"
          : action;
    return { action: shown, label: LABELS[shown] };
  });
}

/**
 * Whether the message leaves the list on screen after the action.
 * In a folder list: every action that changes where the message is. In search results
 * (everything except Spam and Trash): only moving it to Trash or Spam.
 */
export function leavesList(action: Action, searching: boolean): boolean {
  if (searching) return action === "trash" || action === "spam";
  return (
    action === "archive" ||
    action === "move_to_inbox" ||
    action === "trash" ||
    action === "restore" ||
    action === "spam" ||
    action === "not_spam"
  );
}

/**
 * Whether opening a message marks it read: it is unread, and it is not in Trash or Spam (there
 * it stays unread, and the user can still mark it by hand).
 */
export function marksReadOnOpen(view: {
  header: { is_read: boolean };
  folders: string[];
}): boolean {
  if (view.header.is_read) return false;
  return !view.folders.includes("TRASH") && !view.folders.includes("SPAM");
}

type Dated = Pick<MessageRow, "id" | "date">;

/** True when `a` is newer than `b` in list order (by date, then id, both descending). */
export function isNewer(a: Dated, b: Dated): boolean {
  return a.date > b.date || (a.date === b.date && a.id > b.id);
}

/** `rows` with `row` in its place by date. A row with the same id is replaced. */
export function insertByDate<T extends Dated>(rows: T[], row: T): T[] {
  const rest = rows.filter((r) => r.id !== row.id);
  const at = rest.findIndex((r) => isNewer(row, r));
  if (at < 0) return [...rest, row];
  return [...rest.slice(0, at), row, ...rest.slice(at)];
}

/** The id of the row after `id`, or `null` when it is the last one or is not there. */
export function idAfter(rows: Dated[], id: number): number | null {
  const at = rows.findIndex((r) => r.id === id);
  return at >= 0 && at + 1 < rows.length ? rows[at + 1].id : null;
}
