// Finds web links in plain text so they can be shown as links (KI-19).
//
// Only `http://` and `https://` addresses count. Text such as "www.example.com" or a bare email
// address is left alone: guessing wrong would make a link to something the sender did not mean.
// The result always joins back to the exact input, so nothing in the text is lost or changed.

import { MAX_LINK_LENGTH } from "./messageDocument.ts";

/** A piece of the text. `url` is set when the piece is a link. */
export type Segment = { text: string; url?: string };

/** Links beyond this many stay plain text: a huge number of links would make a huge page. */
export const MAX_LINKS = 1000;

/** A run of characters that can be part of an address, starting at the scheme. */
const CANDIDATE = /https?:\/\/[^\s<>"'`\u00a0]+/giu;

/** Characters that end a sentence or a quote and are not part of the address before them. */
const TRAILING = new Set([".", ",", ";", ":", "!", "?", "*"]);

const PAIRS: Record<string, string> = { ")": "(", "]": "[", "}": "{" };

/** Removes trailing punctuation and closing brackets that have no opening bracket in the link. */
function trimEnd(candidate: string): string {
  let end = candidate.length;
  while (end > 0) {
    const last = candidate[end - 1];
    if (TRAILING.has(last)) {
      end -= 1;
      continue;
    }
    const opener = PAIRS[last];
    if (opener !== undefined) {
      const body = candidate.slice(0, end);
      const opens = body.split(opener).length - 1;
      const closes = body.split(last).length - 1;
      if (closes > opens) {
        end -= 1;
        continue;
      }
    }
    break;
  }
  return candidate.slice(0, end);
}

/** The normalized address when `text` is a usable web link, else `null`. */
function usable(text: string): string | null {
  if (text.length > MAX_LINK_LENGTH) return null;
  try {
    const url = new URL(text);
    if (url.protocol !== "http:" && url.protocol !== "https:") return null;
    if (url.hostname === "" || url.username !== "" || url.password !== "") return null;
    return url.href;
  } catch {
    return null;
  }
}

/** Splits `text` into plain pieces and links, in order. Joining the pieces gives `text` back. */
export function linkify(text: string): Segment[] {
  const segments: Segment[] = [];
  let from = 0;
  let links = 0;
  for (const match of text.matchAll(CANDIDATE)) {
    if (links >= MAX_LINKS) break;
    const start = match.index;
    const shown = trimEnd(match[0]);
    const href = usable(shown);
    if (href === null) continue;
    if (start > from) segments.push({ text: text.slice(from, start) });
    segments.push({ text: shown, url: href });
    from = start + shown.length;
    links += 1;
  }
  if (from < text.length) segments.push({ text: text.slice(from) });
  return segments;
}
