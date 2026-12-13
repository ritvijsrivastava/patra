// Splits the excerpt of a search result into plain and matching pieces.
//
// Rust marks each match in an excerpt with two private-use characters (see
// src-tauri/src/excerpt.rs). The page shows the matches in <mark> elements built from these
// pieces. The text is only ever shown as text, never inserted as HTML.

/** Put before a match. */
export const MARK_START = "\ue000";
/** Put after a match. */
export const MARK_END = "\ue001";

/** A piece of an excerpt. `match` pieces are the ones to highlight. */
export type Piece = { text: string; match: boolean };

/**
 * The pieces of `excerpt` in order. The mark characters are never part of the text. Marks that
 * are not balanced (a start without an end, an end without a start) are tolerated: an unclosed
 * match runs to the end, a stray end is ignored. Empty pieces are left out.
 */
export function splitExcerpt(excerpt: string): Piece[] {
  const pieces: Piece[] = [];
  let text = "";
  let match = false;
  const flush = () => {
    if (text !== "") pieces.push({ text, match });
    text = "";
  };
  for (const char of excerpt) {
    if (char === MARK_START) {
      if (!match) {
        flush();
        match = true;
      }
    } else if (char === MARK_END) {
      if (match) {
        flush();
        match = false;
      }
    } else {
      text += char;
    }
  }
  flush();
  return pieces;
}
