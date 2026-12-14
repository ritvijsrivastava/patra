// Selecting many messages: which ones, and which actions the selection allows. Pure, no Tauri,
// so `node --test` can run it. The plan is `docs/plans/phase-6-multiselect-attachments.md`,
// part A. The state is a `Set` of message ids; select mode is "the set is not empty".
import { FOLDER_ACTIONS, labelOf, leavesList, type ActionButton } from "./actions.ts";
import type { Action, MessageRow } from "./api";

/** The most messages one action may change (the backend refuses more). */
export const MAX_SELECTED = 500;

/** What the list on screen is: a folder, or the results of a search (which have no folder). */
export type ListContext = { folderId: string; searching: boolean };

/**
 * The actions valid for every search result. Search results carry no folder, so Archive, Mark as
 * spam and Move to Inbox are left out.
 */
const SEARCH_ACTIONS: Action[] = ["trash", "star", "mark_unread"];

type Flags = Pick<MessageRow, "is_read" | "is_starred">;

/**
 * The buttons of the selection bar for the selected rows. Every selected row is in the same
 * folder, so these are the buttons that folder has for one message, with the toggles resolved
 * over the whole selection:
 * - "Star" while any selected message is unstarred; "Unstar" only when all are starred.
 * - "Mark read" while any selected message is unread; "Mark unread" only when all are read.
 *
 * Nothing selected gives no buttons.
 */
export function bulkButtons(context: ListContext, selected: Flags[]): ActionButton[] {
  if (selected.length === 0) return [];
  const base = context.searching ? SEARCH_ACTIONS : (FOLDER_ACTIONS[context.folderId] ?? []);
  const allStarred = selected.every((r) => r.is_starred);
  const allRead = selected.every((r) => r.is_read);
  return base.map((action) => {
    const shown: Action =
      action === "star" && allStarred
        ? "unstar"
        : action === "mark_unread" && !allRead
          ? "mark_read"
          : action;
    return { action: shown, label: labelOf(shown) };
  });
}

/** The selected rows, in list order. Ids that are not in `rows` are ignored. */
export function selectedRows<T extends { id: number }>(
  rows: T[],
  selected: ReadonlySet<number>,
): T[] {
  return rows.filter((r) => selected.has(r.id));
}

/** A selection after a change, and whether the limit cut it short. */
export type Selection = { selected: Set<number>; limited: boolean };

/** Adds ids, up to [`MAX_SELECTED`]. Ids already selected do not count against the limit. */
function addUpTo(selected: ReadonlySet<number>, ids: number[], max: number): Selection {
  const next = new Set(selected);
  let limited = false;
  for (const id of ids) {
    if (next.has(id)) continue;
    if (next.size >= max) {
      limited = true;
      break;
    }
    next.add(id);
  }
  return { selected: next, limited };
}

/** Ticks or unticks one row. Ticking past the limit changes nothing and says so. */
export function toggle(selected: ReadonlySet<number>, id: number, max = MAX_SELECTED): Selection {
  if (selected.has(id)) {
    const next = new Set(selected);
    next.delete(id);
    return { selected: next, limited: false };
  }
  return addUpTo(selected, [id], max);
}

/** The ids from `fromId` to `toId` in list order, both included, whichever comes first. */
export function rangeIds(rows: { id: number }[], fromId: number, toId: number): number[] {
  const from = rows.findIndex((r) => r.id === fromId);
  const to = rows.findIndex((r) => r.id === toId);
  if (to < 0) return [];
  if (from < 0) return [toId];
  const [start, end] = from <= to ? [from, to] : [to, from];
  return rows.slice(start, end + 1).map((r) => r.id);
}

/**
 * Shift+click: adds the rows from the last clicked row (`anchorId`) to this one. With no anchor
 * (or one that left the list) it adds just this row.
 */
export function selectRange(
  selected: ReadonlySet<number>,
  rows: { id: number }[],
  anchorId: number | null,
  toId: number,
  max = MAX_SELECTED,
): Selection {
  const ids = anchorId === null ? rangeIds(rows, toId, toId) : rangeIds(rows, anchorId, toId);
  return addUpTo(selected, ids, max);
}

/**
 * "Select all loaded": every row on screen, in list order, up to the limit. It never reaches
 * past the loaded rows.
 */
export function selectAllLoaded(rows: { id: number }[], max = MAX_SELECTED): Selection {
  return addUpTo(
    new Set(),
    rows.map((r) => r.id),
    max,
  );
}

/** Drops ids that are no longer in the list (a sync or a reload changed it). */
export function prune(selected: ReadonlySet<number>, rows: { id: number }[]): Set<number> {
  const present = new Set(rows.map((r) => r.id));
  return new Set([...selected].filter((id) => present.has(id)));
}

/**
 * The selection after an action: a move (the rows leave the list) clears it and ends select
 * mode; a star or read change keeps it, so actions can be chained.
 */
export function selectionAfter(
  selected: ReadonlySet<number>,
  action: Action,
  searching: boolean,
): Set<number> {
  return leavesList(action, searching) ? new Set() : new Set(selected);
}

const messages = (n: number) => (n === 1 ? "1 message" : `${n.toLocaleString()} messages`);

/** The count shown in the selection bar, announced politely. */
export function countText(n: number): string {
  return `${n.toLocaleString()} selected`;
}

/** What "Select all loaded" did: it says that only the loaded rows were selected. */
export function selectAllText(n: number, limited: boolean): string {
  if (limited) return `Selected the first ${messages(n)} of the loaded messages.`;
  return `Selected ${n === 1 ? "1 loaded message" : `${n.toLocaleString()} loaded messages`}.`;
}

/** Shown when ticking another row would pass the limit. */
export function limitText(max = MAX_SELECTED): string {
  return `You can select at most ${max.toLocaleString()} messages at once.`;
}
