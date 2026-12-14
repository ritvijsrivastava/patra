import assert from "node:assert/strict";
import { afterEach, beforeEach, describe, it, mock } from "node:test";
import type { Action } from "./api.ts";
import { UndoToast, toastText, type ToastState } from "./undoToast.ts";

describe("toastText", () => {
  it("names the action for one message, for all ten actions", () => {
    const expected: Record<Action, string> = {
      archive: "Archived.",
      move_to_inbox: "Moved to Inbox.",
      trash: "Moved to Trash.",
      restore: "Restored.",
      spam: "Marked as spam.",
      not_spam: "Marked as not spam.",
      star: "Starred.",
      unstar: "Unstarred.",
      mark_read: "Marked as read.",
      mark_unread: "Marked as unread.",
    };
    for (const [action, text] of Object.entries(expected)) {
      assert.equal(toastText(action as Action, 1), text, action);
    }
  });

  it("names the action and the count for several messages, for all ten actions", () => {
    const expected: Record<Action, string> = {
      archive: "Archived 3 messages.",
      move_to_inbox: "Moved 3 messages to Inbox.",
      trash: "Moved 3 messages to Trash.",
      restore: "Restored 3 messages.",
      spam: "Marked 3 messages as spam.",
      not_spam: "Marked 3 messages as not spam.",
      star: "Starred 3 messages.",
      unstar: "Unstarred 3 messages.",
      mark_read: "Marked 3 messages as read.",
      mark_unread: "Marked 3 messages as unread.",
    };
    for (const [action, text] of Object.entries(expected)) {
      assert.equal(toastText(action as Action, 3), text, action);
    }
  });

  it("formats a large count", () => {
    assert.equal(toastText("archive", 500), "Archived 500 messages.");
  });
});

describe("UndoToast", () => {
  let shown: (ToastState | null)[];
  let toast: UndoToast;
  const token = (id: number, ms = 5000) => ({ id, expires_in_ms: ms });

  beforeEach(() => {
    mock.timers.enable({ apis: ["setTimeout"] });
    shown = [];
    toast = new UndoToast((t) => shown.push(t));
  });
  afterEach(() => mock.timers.reset());

  it("shows the text with its token", () => {
    toast.show("Archived.", token(7));
    assert.deepEqual(toast.current, { text: "Archived.", undoId: 7 });
    assert.deepEqual(shown, [{ text: "Archived.", undoId: 7 }]);
  });

  it("goes away after the 5 seconds of the token, not before", () => {
    toast.show("Archived.", token(7));
    mock.timers.tick(4999);
    assert.notEqual(toast.current, null);
    mock.timers.tick(1);
    assert.equal(toast.current, null);
    assert.deepEqual(shown.at(-1), null);
  });

  it("is replaced by a newer action and its time starts again", () => {
    toast.show("Archived.", token(1));
    mock.timers.tick(3000);
    toast.show("Starred.", token(2));
    assert.deepEqual(toast.current, { text: "Starred.", undoId: 2 });
    mock.timers.tick(3000); // 6 s after the first, 3 s after the second
    assert.equal(toast.current?.undoId, 2, "the first timer did not hide the new toast");
    mock.timers.tick(2000);
    assert.equal(toast.current, null);
  });

  it("is dismissed by the × button and is not shown again by the old timer", () => {
    toast.show("Archived.", token(1));
    toast.dismiss();
    assert.equal(toast.current, null);
    assert.deepEqual(shown, [{ text: "Archived.", undoId: 1 }, null]);
    mock.timers.tick(5000);
    assert.equal(shown.length, 2, "nothing more happens");
  });

  it("does nothing when dismissed with no toast", () => {
    toast.dismiss();
    assert.deepEqual(shown, []);
  });

  it("gives the token to the Undo button once and hides the toast", () => {
    toast.show("Archived.", token(9));
    assert.equal(toast.take(), 9);
    assert.equal(toast.current, null);
    assert.equal(toast.take(), null, "a second press finds nothing");
  });

  it("shows nothing for an action that changed nothing, and keeps the toast on screen", () => {
    toast.show("Archived.", token(1));
    toast.show("Starred.", null);
    assert.deepEqual(toast.current, { text: "Archived.", undoId: 1 });
    assert.equal(shown.length, 1);
  });

  it("uses the time the backend gives", () => {
    toast.show("Archived.", token(1, 1200));
    mock.timers.tick(1199);
    assert.notEqual(toast.current, null);
    mock.timers.tick(1);
    assert.equal(toast.current, null);
  });
});
