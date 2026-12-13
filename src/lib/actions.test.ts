import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  buttonsFor,
  idAfter,
  insertByDate,
  isNewer,
  labelOf,
  leavesList,
  marksReadOnOpen,
} from "./actions.ts";
import type { Action } from "./api.ts";

const fresh = { is_starred: false, is_read: true };
const names = (folders: string[], state = fresh) => buttonsFor(folders, state).map((b) => b.action);

describe("buttonsFor", () => {
  it("offers the buttons of the plan for each folder, in order", () => {
    assert.deepEqual(names(["INBOX"]), ["archive", "trash", "spam", "star", "mark_unread"]);
    assert.deepEqual(names(["ARCHIVE"]), ["move_to_inbox", "trash", "spam", "star", "mark_unread"]);
    assert.deepEqual(names(["SENT"]), ["trash", "star", "mark_unread"]);
    assert.deepEqual(names(["DRAFT"]), ["trash", "star", "mark_unread"]);
    assert.deepEqual(names(["SPAM"]), ["not_spam", "trash", "star", "mark_unread"]);
    assert.deepEqual(names(["TRASH"]), ["restore", "star", "mark_unread"]);
  });

  it("shows Unstar for a starred message and Mark read for an unread one", () => {
    const starred = buttonsFor(["INBOX"], { is_starred: true, is_read: true });
    assert.equal(starred.find((b) => b.action === "unstar")?.label, "Unstar");
    assert.ok(!starred.some((b) => b.action === "star"));
    const unread = buttonsFor(["INBOX"], { is_starred: false, is_read: false });
    assert.equal(unread.find((b) => b.action === "mark_read")?.label, "Mark read");
    assert.ok(!unread.some((b) => b.action === "mark_unread"));
  });

  it("offers the union, without repeats, for a message in several folders", () => {
    assert.deepEqual(names(["INBOX", "SENT"]), ["archive", "trash", "spam", "star", "mark_unread"]);
    assert.deepEqual(names(["SENT", "INBOX"]), ["archive", "trash", "spam", "star", "mark_unread"]);
  });

  it("offers nothing for a message in no known folder", () => {
    assert.deepEqual(names([]), []);
    assert.deepEqual(names(["OTHER"]), []);
  });

  it("offers Spam only in Inbox and Archive, and never in Sent, Drafts or Trash", () => {
    for (const folder of ["SENT", "DRAFT", "TRASH"]) {
      assert.ok(!names([folder]).includes("spam"), folder);
    }
    for (const folder of ["INBOX", "ARCHIVE"]) {
      assert.ok(names([folder]).includes("spam"), folder);
    }
  });

  it("gives every button a label", () => {
    const all: Action[] = [
      "archive",
      "move_to_inbox",
      "trash",
      "restore",
      "spam",
      "not_spam",
      "star",
      "unstar",
      "mark_read",
      "mark_unread",
    ];
    for (const action of all) assert.ok(labelOf(action).length > 0, action);
    assert.equal(labelOf("spam"), "Mark as spam");
    assert.equal(labelOf("move_to_inbox"), "Move to Inbox");
  });
});

describe("marksReadOnOpen", () => {
  const view = (is_read: boolean, folders: string[]) => ({ header: { is_read }, folders });

  it("marks an unread message read when it is opened", () => {
    for (const folder of ["INBOX", "ARCHIVE", "SENT", "DRAFT"]) {
      assert.equal(marksReadOnOpen(view(false, [folder])), true, folder);
    }
  });

  it("leaves an unread message in Trash or Spam unread", () => {
    assert.equal(marksReadOnOpen(view(false, ["TRASH"])), false);
    assert.equal(marksReadOnOpen(view(false, ["SPAM"])), false);
    assert.equal(marksReadOnOpen(view(false, ["INBOX", "TRASH"])), false);
  });

  it("does nothing for a message that is read already", () => {
    assert.equal(marksReadOnOpen(view(true, ["INBOX"])), false);
    assert.equal(marksReadOnOpen(view(true, [])), false);
  });
});

describe("leavesList", () => {
  it("removes the row after any move in a folder list", () => {
    for (const a of ["archive", "move_to_inbox", "trash", "restore", "spam", "not_spam"] as const) {
      assert.equal(leavesList(a, false), true, a);
    }
  });

  it("keeps the row after a star or a read change", () => {
    for (const a of ["star", "unstar", "mark_read", "mark_unread"] as const) {
      assert.equal(leavesList(a, false), false, a);
      assert.equal(leavesList(a, true), false, a);
    }
  });

  it("in search results only Trash and Spam remove the row", () => {
    assert.equal(leavesList("trash", true), true);
    assert.equal(leavesList("spam", true), true);
    assert.equal(leavesList("archive", true), false);
    assert.equal(leavesList("move_to_inbox", true), false);
  });
});

describe("list order helpers", () => {
  const row = (id: number, date: number) => ({ id, date });

  it("puts a row in its place by date, then id", () => {
    const rows = [row(5, 50), row(3, 30), row(1, 10)];
    assert.deepEqual(
      insertByDate(rows, row(4, 40)).map((r) => r.id),
      [5, 4, 3, 1],
    );
    assert.deepEqual(
      insertByDate(rows, row(9, 90)).map((r) => r.id),
      [9, 5, 3, 1],
    );
    assert.deepEqual(
      insertByDate(rows, row(0, 5)).map((r) => r.id),
      [5, 3, 1, 0],
    );
    assert.deepEqual(
      insertByDate(rows, row(8, 30)).map((r) => r.id),
      [5, 8, 3, 1],
      "same date: higher id first",
    );
    assert.deepEqual(
      insertByDate([], row(1, 1)).map((r) => r.id),
      [1],
    );
  });

  it("replaces a row that is already there and leaves the input alone", () => {
    const rows = [row(5, 50), row(3, 30)];
    const out = insertByDate(rows, row(3, 60));
    assert.deepEqual(
      out.map((r) => r.id),
      [3, 5],
    );
    assert.equal(rows.length, 2);
    assert.equal(rows[1].date, 30);
  });

  it("compares by date and then id", () => {
    assert.equal(isNewer(row(1, 2), row(9, 1)), true);
    assert.equal(isNewer(row(2, 1), row(1, 1)), true);
    assert.equal(isNewer(row(1, 1), row(1, 1)), false);
    assert.equal(isNewer(row(1, 1), row(2, 1)), false);
  });

  it("finds the row below, or none", () => {
    const rows = [row(5, 50), row(3, 30), row(1, 10)];
    assert.equal(idAfter(rows, 5), 3);
    assert.equal(idAfter(rows, 3), 1);
    assert.equal(idAfter(rows, 1), null, "the last row has none below");
    assert.equal(idAfter(rows, 99), null);
    assert.equal(idAfter([], 1), null);
  });
});
