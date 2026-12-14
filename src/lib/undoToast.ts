// The undo toast: the text after an action, and its life (5 seconds, replaced by a newer action,
// dismissed by the user). Pure, no Tauri and no DOM, so `node --test` can run it with fake
// timers. The plan is `docs/plans/phase-6-multiselect-attachments.md`, part A, "undo".
import type { Action, UndoToken } from "./api";

/** How the toast reads for one message and for several, for each of the ten actions. */
const TEXTS: Record<Action, { one: string; many: (n: string) => string }> = {
  archive: { one: "Archived.", many: (n) => `Archived ${n}.` },
  move_to_inbox: { one: "Moved to Inbox.", many: (n) => `Moved ${n} to Inbox.` },
  trash: { one: "Moved to Trash.", many: (n) => `Moved ${n} to Trash.` },
  restore: { one: "Restored.", many: (n) => `Restored ${n}.` },
  spam: { one: "Marked as spam.", many: (n) => `Marked ${n} as spam.` },
  not_spam: { one: "Marked as not spam.", many: (n) => `Marked ${n} as not spam.` },
  star: { one: "Starred.", many: (n) => `Starred ${n}.` },
  unstar: { one: "Unstarred.", many: (n) => `Unstarred ${n}.` },
  mark_read: { one: "Marked as read.", many: (n) => `Marked ${n} as read.` },
  mark_unread: { one: "Marked as unread.", many: (n) => `Marked ${n} as unread.` },
};

/** "Archived.", "Archived 3 messages.", "Starred.": names the action and the count. */
export function toastText(action: Action, count: number): string {
  const texts = TEXTS[action];
  return count === 1 ? texts.one : texts.many(`${count.toLocaleString()} messages`);
}

/** What the toast shows: the text and the token that `message_undo` needs. */
export type ToastState = { text: string; undoId: number };

/**
 * One toast at a time. `onChange` is called with the toast to show, or `null` to hide it.
 *
 * - `show` replaces the toast on screen and starts its life again. The earlier action can no
 *   longer be undone from the screen. A result with no token (nothing changed, so nothing to
 *   undo) shows nothing and leaves the toast on screen alone.
 * - The toast hides itself when the token's time is over.
 * - `dismiss` hides it at once (the × button, and Send now). The change is still sent.
 * - `take` is for the Undo button: it hides the toast and returns the token to use, or `null`
 *   when there is no toast.
 */
export class UndoToast {
  #timer: ReturnType<typeof setTimeout> | undefined;
  #current: ToastState | null = null;
  readonly #onChange: (toast: ToastState | null) => void;

  constructor(onChange: (toast: ToastState | null) => void) {
    this.#onChange = onChange;
  }

  get current(): ToastState | null {
    return this.#current;
  }

  show(text: string, token: UndoToken | null) {
    if (!token) return;
    this.#clearTimer();
    this.#current = { text, undoId: token.id };
    this.#timer = setTimeout(() => this.dismiss(), token.expires_in_ms);
    this.#onChange(this.#current);
  }

  dismiss() {
    this.#clearTimer();
    if (this.#current === null) return;
    this.#current = null;
    this.#onChange(null);
  }

  take(): number | null {
    const toast = this.#current;
    if (toast === null) return null;
    this.dismiss();
    return toast.undoId;
  }

  #clearTimer() {
    if (this.#timer !== undefined) clearTimeout(this.#timer);
    this.#timer = undefined;
  }
}
