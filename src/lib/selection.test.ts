import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  MAX_SELECTED,
  bulkButtons,
  countText,
  limitText,
  prune,
  rangeIds,
  selectAllLoaded,
  selectAllText,
  selectRange,
  selectedRows,
  selectionAfter,
  toggle,
} from "./selection.ts";

const row = (id: number, is_read = true, is_starred = false) => ({ id, is_read, is_starred });
const ids = (n: number) => Array.from({ length: n }, (_, i) => ({ id: i + 1 }));
const names = (folderId: string, rows = [row(1)], searching = false) =>
  bulkButtons({ folderId, searching }, rows).map((b) => b.action);

describe("bulkButtons: the actions a folder allows", () => {
  it("matches the table of the plan for each folder", () => {
    assert.deepEqual(names("INBOX"), ["archive", "trash", "spam", "star", "mark_unread"]);
    assert.deepEqual(names("ARCHIVE"), ["move_to_inbox", "trash", "spam", "star", "mark_unread"]);
    assert.deepEqual(names("SENT"), ["trash", "star", "mark_unread"]);
    assert.deepEqual(names("DRAFT"), ["trash", "star", "mark_unread"]);
    assert.deepEqual(names("SPAM"), ["not_spam", "trash", "star", "mark_unread"]);
    assert.deepEqual(names("TRASH"), ["restore", "star", "mark_unread"]);
  });

  it("offers only Trash, Star and Mark read or unread for search results", () => {
    for (const folderId of ["INBOX", "ARCHIVE", "SENT"]) {
      assert.deepEqual(names(folderId, [row(1)], true), ["trash", "star", "mark_unread"]);
    }
  });

  it("offers nothing for an empty selection or an unknown folder", () => {
    assert.deepEqual(names("INBOX", []), []);
    assert.deepEqual(names("NOPE"), []);
  });

  it("gives the buttons their labels", () => {
    const labels = bulkButtons({ folderId: "INBOX", searching: false }, [row(1)]).map(
      (b) => b.label,
    );
    assert.deepEqual(labels, ["Archive", "Trash", "Mark as spam", "Star", "Mark unread"]);
  });
});

describe("bulkButtons: the toggles", () => {
  it("shows Star while any message is unstarred, Unstar only when all are starred", () => {
    assert.ok(names("INBOX", [row(1, true, true), row(2, true, false)]).includes("star"));
    assert.ok(names("INBOX", [row(1, true, false)]).includes("star"));
    const allStarred = names("INBOX", [row(1, true, true), row(2, true, true)]);
    assert.ok(allStarred.includes("unstar"));
    assert.ok(!allStarred.includes("star"));
  });

  it("shows Mark read while any message is unread, Mark unread only when all are read", () => {
    const mixed = names("INBOX", [row(1, true), row(2, false)]);
    assert.ok(mixed.includes("mark_read"));
    assert.ok(!mixed.includes("mark_unread"));
    const allUnread = names("INBOX", [row(1, false), row(2, false)]);
    assert.ok(allUnread.includes("mark_read"));
    const allRead = names("INBOX", [row(1, true), row(2, true)]);
    assert.ok(allRead.includes("mark_unread"));
    assert.ok(!allRead.includes("mark_read"));
  });

  it("applies the toggles to search results too", () => {
    assert.deepEqual(names("INBOX", [row(1, false, true)], true), ["trash", "unstar", "mark_read"]);
  });
});

describe("toggle", () => {
  it("ticks and unticks without changing the set it was given", () => {
    const empty = new Set<number>();
    const one = toggle(empty, 5);
    assert.deepEqual([...one.selected], [5]);
    assert.equal(empty.size, 0);
    assert.equal(toggle(one.selected, 5).selected.size, 0);
    assert.equal(one.limited, false);
  });

  it("refuses a tick past the limit and says so, but still unticks", () => {
    const full = new Set(ids(MAX_SELECTED).map((r) => r.id));
    const over = toggle(full, 9999);
    assert.equal(over.limited, true);
    assert.equal(over.selected.size, MAX_SELECTED);
    assert.ok(!over.selected.has(9999));
    assert.equal(toggle(full, 1).selected.size, MAX_SELECTED - 1);
  });

  it("allows exactly the limit", () => {
    const almost = new Set(ids(MAX_SELECTED - 1).map((r) => r.id));
    const result = toggle(almost, 9999);
    assert.equal(result.selected.size, MAX_SELECTED);
    assert.equal(result.limited, false);
  });
});

describe("range select", () => {
  const rows = ids(10);

  it("lists the rows between two ids, whichever comes first", () => {
    assert.deepEqual(rangeIds(rows, 3, 6), [3, 4, 5, 6]);
    assert.deepEqual(rangeIds(rows, 6, 3), [3, 4, 5, 6]);
    assert.deepEqual(rangeIds(rows, 4, 4), [4]);
  });

  it("falls back to the one row when the anchor is gone, and to nothing when the target is", () => {
    assert.deepEqual(rangeIds(rows, 99, 4), [4]);
    assert.deepEqual(rangeIds(rows, 4, 99), []);
  });

  it("adds the range to what is already selected", () => {
    const result = selectRange(new Set([1]), rows, 4, 7);
    assert.deepEqual(
      [...result.selected].sort((a, b) => a - b),
      [1, 4, 5, 6, 7],
    );
  });

  it("selects just the row when there is no anchor", () => {
    assert.deepEqual([...selectRange(new Set(), rows, null, 7).selected], [7]);
  });

  it("stops at the limit and says so", () => {
    const result = selectRange(new Set(), ids(600), 1, 600);
    assert.equal(result.selected.size, MAX_SELECTED);
    assert.equal(result.limited, true);
    assert.ok(result.selected.has(1) && !result.selected.has(600));
  });
});

describe("selectAllLoaded", () => {
  it("selects the loaded rows only", () => {
    const result = selectAllLoaded(ids(50));
    assert.equal(result.selected.size, 50);
    assert.equal(result.limited, false);
  });

  it("stops at the limit", () => {
    const result = selectAllLoaded(ids(MAX_SELECTED + 20));
    assert.equal(result.selected.size, MAX_SELECTED);
    assert.equal(result.limited, true);
  });

  it("selects nothing for an empty list", () => {
    assert.equal(selectAllLoaded([]).selected.size, 0);
  });
});

describe("selectedRows and prune", () => {
  it("returns the selected rows in list order", () => {
    const rows = [row(3), row(1), row(2)];
    assert.deepEqual(
      selectedRows(rows, new Set([1, 3, 99])).map((r) => r.id),
      [3, 1],
    );
  });

  it("drops the ids that left the list", () => {
    assert.deepEqual([...prune(new Set([1, 2, 3]), [{ id: 2 }, { id: 3 }, { id: 4 }])], [2, 3]);
  });
});

describe("selectionAfter", () => {
  const some = new Set([1, 2]);

  it("clears the selection after a move, which ends select mode", () => {
    for (const action of [
      "archive",
      "move_to_inbox",
      "trash",
      "restore",
      "spam",
      "not_spam",
    ] as const) {
      assert.equal(selectionAfter(some, action, false).size, 0, action);
    }
  });

  it("keeps it after a star or a read change, so actions can be chained", () => {
    for (const action of ["star", "unstar", "mark_read", "mark_unread"] as const) {
      assert.deepEqual([...selectionAfter(some, action, false)], [1, 2], action);
    }
  });

  it("clears it in search results only for Trash", () => {
    assert.equal(selectionAfter(some, "trash", true).size, 0);
    assert.equal(selectionAfter(some, "star", true).size, 2);
    assert.equal(selectionAfter(some, "mark_read", true).size, 2);
  });
});

describe("texts", () => {
  it("counts the selection", () => {
    assert.equal(countText(1), "1 selected");
    assert.equal(countText(3), "3 selected");
  });

  it("says that Select all reached the loaded messages only", () => {
    assert.equal(selectAllText(50, false), "Selected 50 loaded messages.");
    assert.equal(selectAllText(1, false), "Selected 1 loaded message.");
    assert.match(selectAllText(500, true), /first 500 messages of the loaded/);
  });

  it("names the limit", () => {
    assert.equal(limitText(), "You can select at most 500 messages at once.");
  });
});
