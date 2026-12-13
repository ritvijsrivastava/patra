// The words shown about a search: how many results, what was left out, what is covered.

/** Most results the "best match" order returns in total. Keep equal to `MAX_BEST_MATCHES` in db.rs. */
export const BEST_MATCH_LIMIT = 500;
/** Shortest searchable term. Keep equal to `MIN_TERM_CHARS` in search_query.rs. */
export const MIN_TERM_CHARS = 3;

export type SearchOrder = "best" | "newest" | "oldest";

export type SearchState = {
  /** Results loaded so far. */
  count: number;
  /** Of those, the ones where only some of the words match. */
  partial: number;
  /** There is another page. */
  hasMore: boolean;
  order: SearchOrder;
  /** The text in the search box as applied. */
  typed: string;
  /** Typed terms the search left out, as typed. */
  ignored: string[];
  /** Messages in scope, and how many have a stored body. `null` before the first answer. */
  coverage: { messages: number; with_body: number } | null;
};

/** The number of characters of a typed term: without quotes and without a `from:`-style prefix. */
function termLength(term: string): number {
  const withoutFilter = term.replace(/^(from|to|subject):/i, "");
  const withoutQuotes = withoutFilter.replace(/"/g, "");
  return [...withoutQuotes.trim()].length;
}

/** The ignored terms split into too short ones and ones beyond the 12-term limit. */
export function splitIgnored(ignored: string[]): { short: string[]; extra: string[] } {
  const short: string[] = [];
  const extra: string[] = [];
  for (const term of ignored) (termLength(term) < MIN_TERM_CHARS ? short : extra).push(term);
  return { short, extra };
}

/**
 * Whether nothing was searched because every typed term was left out. The ignored terms are the
 * exact pieces of the typed text, so removing them in order must leave only spaces.
 */
export function everythingIgnored(typed: string, ignored: string[]): boolean {
  if (typed.trim() === "") return false;
  if (ignored.length === 0) return false;
  let rest = typed;
  for (const term of ignored) {
    const at = rest.indexOf(term);
    if (at < 0) return false;
    rest = rest.slice(0, at) + " " + rest.slice(at + term.length);
  }
  return rest.trim() === "";
}

/** "1 result", "12 results", "50+ results" (more pages exist). */
export function countText(count: number, hasMore: boolean): string {
  const n = count.toLocaleString("en-US");
  if (hasMore) return `${n}+ results`;
  return count === 1 ? "1 result" : `${n} results`;
}

/** The lines of the status under the search box, most important first. */
export function statusLines(state: SearchState): string[] {
  const lines: string[] = [];
  const { short, extra } = splitIgnored(state.ignored);
  const nothingSearched = everythingIgnored(state.typed, state.ignored);

  if (nothingSearched) {
    lines.push("Type at least 3 characters to search.");
  } else if (state.count === 0) {
    lines.push("No results.");
  } else {
    lines.push(countText(state.count, state.hasMore) + ".");
  }
  if (state.count > 0 && state.partial > 0) {
    lines.push(
      state.partial === state.count
        ? "No message has all the words. These match some of them."
        : "The messages below the line match only some of the words.",
    );
  }
  if (short.length > 0) lines.push(`Ignored (under 3 characters): ${short.join(", ")}`);
  if (extra.length > 0) lines.push(`Ignored (more than 12 words): ${extra.join(", ")}`);

  const capped = state.order === "best" && !state.hasMore && state.count >= BEST_MATCH_LIMIT;
  if (capped) {
    lines.push(
      `Showing the ${BEST_MATCH_LIMIT} best matches. Narrow the search or sort by date to see more.`,
    );
  }

  const { coverage } = state;
  if (coverage && coverage.with_body < coverage.messages) {
    const have = coverage.with_body.toLocaleString("en-US");
    const all = coverage.messages.toLocaleString("en-US");
    lines.push(
      `Full text covers ${have} of ${all} messages (the ones you opened). Subject, sender and preview cover all.`,
    );
  }
  return lines;
}
