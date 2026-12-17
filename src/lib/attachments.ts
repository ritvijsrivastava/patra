// Saving attachments: which ones Save all covers, and what the UI says about a save. Pure, no
// Tauri, so `node --test` can run it. The plan is `docs/plans/phase-6-multiselect-attachments.md`,
// part B.
import type { AppError, SavedAll, SavedFile, StoredAttachment } from "./api";

/** What one attachment's Save button is doing. Nothing is stored for an attachment never saved. */
export type SaveState =
  { kind: "saving" } | { kind: "saved"; file: SavedFile } | { kind: "failed"; message: string };

/** What the Save all button did. */
export type SaveAllState =
  | { kind: "saving" }
  | { kind: "done"; text: string; folder: string | null; partial: boolean }
  | { kind: "failed"; message: string };

/**
 * The attachments Save all saves: everything except the inline images the message shows in its
 * body. The backend applies the same rule, so the count on the button is what gets saved.
 */
export function saveable(files: StoredAttachment[]): StoredAttachment[] {
  return files.filter((file) => !file.is_inline);
}

/** Save all is offered from two files; for one file its own Save button is enough. */
export function showSaveAll(files: StoredAttachment[]): boolean {
  return saveable(files).length >= 2;
}

export function saveAllLabel(files: StoredAttachment[]): string {
  return `Save all (${saveable(files).length})`;
}

/** Why a save failed, in words that say what to do. */
export function saveErrorText(error: AppError): string {
  switch (error.kind) {
    case "offline":
      return "Saving needs a connection.";
    case "needs_login":
    case "needs_scope":
      return "Sign in again to save attachments.";
    case "not_found":
      return "Gmail no longer has this file.";
    default:
      return error.message;
  }
}

/** After a save: where the file went. The name can differ from the attachment's ("a (1).pdf"). */
export function savedText(file: SavedFile): string {
  return `Saved to ${file.path}`;
}

/**
 * The line after Save all: "Saved 3 of 3." or "Saved 2 of 3. 1 failed: Gmail no longer has it."
 * It gives the reason of the first failure and says when there are others.
 */
export function saveAllText(result: SavedAll, total: number): string {
  const saved = `Saved ${result.saved.length} of ${total}.`;
  const [first] = result.failed;
  if (!first) return saved;
  const more = result.failed.length > 1 ? " (and others)" : "";
  return `${saved} ${result.failed.length} failed: ${first.reason}${more}`;
}
