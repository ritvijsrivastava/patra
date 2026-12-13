import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  BEST_MATCH_LIMIT,
  type SearchState,
  countText,
  everythingIgnored,
  splitIgnored,
  statusLines,
} from "./searchStatus.ts";

const state = (overrides: Partial<SearchState> = {}): SearchState => ({
  count: 12,
  partial: 0,
  hasMore: false,
  order: "newest",
  typed: "invoice",
  ignored: [],
  coverage: { messages: 30, with_body: 30 },
  ...overrides,
});

describe("countText", () => {
  it("says one, many and more", () => {
    assert.equal(countText(1, false), "1 result");
    assert.equal(countText(12, false), "12 results");
    assert.equal(countText(0, false), "0 results");
    assert.equal(countText(50, true), "50+ results");
    assert.equal(countText(1234, false), "1,234 results");
  });
});

describe("splitIgnored", () => {
  it("separates too-short terms from terms beyond the limit", () => {
    assert.deepEqual(splitIgnored(["cv", "ai", "from:jo", '"ab"', "a"]), {
      short: ["cv", "ai", "from:jo", '"ab"', "a"],
      extra: [],
    });
    assert.deepEqual(splitIgnored(["invoice", "report", "to:maria", '"two words"']), {
      short: [],
      extra: ["invoice", "report", "to:maria", '"two words"'],
    });
    assert.deepEqual(splitIgnored(["cv", "invoice", "FROM:"]), {
      short: ["cv", "FROM:"],
      extra: ["invoice"],
    });
  });

  it("counts characters, not bytes", () => {
    assert.deepEqual(splitIgnored(["\u4e2d\u6587"]).short, ["\u4e2d\u6587"]);
    assert.deepEqual(splitIgnored(["\u4e2d\u6587\u5b57"]).extra, ["\u4e2d\u6587\u5b57"]);
    assert.deepEqual(splitIgnored(["\u{1f600}\u{1f600}"]).short, ["\u{1f600}\u{1f600}"]);
  });
});

describe("everythingIgnored", () => {
  it("is true when every typed term was left out", () => {
    assert.ok(everythingIgnored("cv", ["cv"]));
    assert.ok(everythingIgnored("cv ai", ["cv", "ai"]));
    assert.ok(everythingIgnored('  cv   "ab" ', ["cv", '"ab"']));
    assert.ok(everythingIgnored("from:jo", ["from:jo"]));
  });

  it("is false when something was searched", () => {
    assert.ok(!everythingIgnored("cv invoice", ["cv"]));
    assert.ok(!everythingIgnored("invoice", []));
    assert.ok(!everythingIgnored("", []));
    assert.ok(!everythingIgnored("   ", ["x"]));
    assert.ok(!everythingIgnored("cv", []));
  });

  it("is false when the ignored terms do not match what was typed", () => {
    assert.ok(!everythingIgnored("cv", ["zz"]));
  });

  it("removes each term only once, in order", () => {
    assert.ok(everythingIgnored("ab ab", ["ab", "ab"]));
    assert.ok(!everythingIgnored("ab ab", ["ab"]));
  });
});

describe("statusLines", () => {
  it("shows the count", () => {
    assert.deepEqual(statusLines(state()), ["12 results."]);
    assert.deepEqual(statusLines(state({ count: 1 })), ["1 result."]);
    assert.deepEqual(statusLines(state({ count: 50, hasMore: true })), ["50+ results."]);
  });

  it("says when nothing was found", () => {
    assert.deepEqual(statusLines(state({ count: 0 })), ["No results."]);
  });

  it("says to type more when every term was left out", () => {
    assert.deepEqual(statusLines(state({ count: 0, typed: "cv", ignored: ["cv"] })), [
      "Type at least 3 characters to search.",
      "Ignored (under 3 characters): cv",
    ]);
  });

  it("lists ignored terms next to the results of the others", () => {
    assert.deepEqual(statusLines(state({ typed: "cv invoice", ignored: ["cv"] })), [
      "12 results.",
      "Ignored (under 3 characters): cv",
    ]);
    assert.deepEqual(
      statusLines(state({ typed: "a b c", ignored: ["a", "b"] }))[1],
      "Ignored (under 3 characters): a, b",
    );
  });

  it("explains partial matches", () => {
    const lines = statusLines(state({ count: 5, partial: 2 }));
    assert.deepEqual(lines, [
      "5 results.",
      "The messages below the line match only some of the words.",
    ]);
    assert.deepEqual(statusLines(state({ count: 3, partial: 3 })), [
      "3 results.",
      "No message has all the words. These match some of them.",
    ]);
    assert.deepEqual(statusLines(state({ count: 3, partial: 0 })), ["3 results."]);
    assert.deepEqual(statusLines(state({ count: 0, partial: 0 })), ["No results."]);
  });

  it("lists terms beyond the twelfth separately", () => {
    const lines = statusLines(state({ typed: "x", ignored: ["cv", "thirteenth"] }));
    assert.ok(lines.includes("Ignored (under 3 characters): cv"));
    assert.ok(lines.includes("Ignored (more than 12 words): thirteenth"));
  });

  it("notes the cap of the best match order, only when it is reached", () => {
    const capped = statusLines(state({ order: "best", count: BEST_MATCH_LIMIT }));
    assert.ok(
      capped.some((l) => l.startsWith("Showing the 500 best matches")),
      capped.join("|"),
    );
    const notYet = statusLines(state({ order: "best", count: BEST_MATCH_LIMIT - 1 }));
    assert.ok(!notYet.some((l) => l.includes("best matches")));
    const dateOrder = statusLines(state({ order: "newest", count: BEST_MATCH_LIMIT }));
    assert.ok(!dateOrder.some((l) => l.includes("best matches")), "date orders have no cap");
    const more = statusLines(state({ order: "best", count: BEST_MATCH_LIMIT, hasMore: true }));
    assert.ok(!more.some((l) => l.includes("best matches")), "more pages: not at the cap");
  });

  it("explains partial coverage and says nothing when all bodies are stored", () => {
    const partial = statusLines(state({ coverage: { messages: 1003, with_body: 30 } }));
    assert.equal(
      partial.at(-1),
      "Full text covers 30 of 1,003 messages (the ones you opened). Subject, sender and preview cover all.",
    );
    assert.deepEqual(statusLines(state({ coverage: { messages: 30, with_body: 30 } })), [
      "12 results.",
    ]);
    assert.deepEqual(statusLines(state({ coverage: null })), ["12 results."]);
    assert.equal(statusLines(state({ coverage: { messages: 5, with_body: 0 } })).length, 2);
  });
});
