// Keyboard shortcuts that move the focus to the search box: `/` and Ctrl+K (Cmd+K on a Mac).
// Pure: the component describes the key and the element that has the focus, and this decides.

/** The parts of a keyboard event the decision needs. */
export type KeyInfo = {
  key: string;
  ctrlKey: boolean;
  metaKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  isComposing?: boolean;
  defaultPrevented?: boolean;
};

/** What is known about the element that has the focus. */
export type TargetInfo = {
  tagName: string;
  /** The `type` of an `<input>`. */
  type?: string;
  isContentEditable: boolean;
  /** It is the search box itself. */
  isSearchBox: boolean;
};

/** Input types that do not take typed text, so a shortcut key is not "typing" there. */
const NON_TEXT_INPUTS = new Set([
  "button",
  "checkbox",
  "color",
  "file",
  "image",
  "radio",
  "range",
  "reset",
  "submit",
]);

/** Whether the user is typing (or choosing from a list) in this element. */
export function isEditable(target: TargetInfo | null): boolean {
  if (!target) return false;
  if (target.isContentEditable) return true;
  const tag = target.tagName.toUpperCase();
  if (tag === "TEXTAREA" || tag === "SELECT") return true;
  if (tag === "INPUT") return !NON_TEXT_INPUTS.has((target.type ?? "text").toLowerCase());
  return false;
}

/**
 * What a key press should do for the search box:
 * - `"focus"`: move the focus to the search box.
 * - `"select"`: the focus is already there (Ctrl+K): select its text.
 * - `null`: nothing; the key is for someone else.
 *
 * `/` and Ctrl+K do nothing while the user is typing in another field (so a slash can be typed).
 */
export function searchShortcut(key: KeyInfo, target: TargetInfo | null): "focus" | "select" | null {
  if (key.defaultPrevented || key.isComposing) return null;
  const typing = isEditable(target);

  if (key.key === "/" && !key.ctrlKey && !key.metaKey && !key.altKey) {
    return typing ? null : "focus";
  }
  const isK = key.key.toLowerCase() === "k";
  if (isK && (key.ctrlKey || key.metaKey) && !key.altKey && !key.shiftKey) {
    if (target?.isSearchBox) return "select";
    return typing ? null : "focus";
  }
  return null;
}
