import assert from "node:assert/strict";
import { describe, it } from "node:test";
import type { AppError, SavedAll, StoredAttachment } from "./api.ts";
import {
  saveAllLabel,
  saveAllText,
  saveErrorText,
  saveable,
  savedText,
  showSaveAll,
} from "./attachments.ts";

const file = (id: number, is_inline = false): StoredAttachment => ({
  id,
  filename: `f${id}`,
  mime_type: is_inline ? "image/png" : "application/pdf",
  size: 10,
  content_id: is_inline ? `c${id}` : null,
  is_inline,
});

const error = (kind: AppError["kind"], message = "m"): AppError => ({ kind, message });

describe("which attachments Save all covers", () => {
  it("leaves out the inline images the message shows", () => {
    const files = [file(1), file(2, true), file(3)];
    assert.deepEqual(
      saveable(files).map((f) => f.id),
      [1, 3],
    );
  });

  it("is offered from two files, not for one or none", () => {
    assert.equal(showSaveAll([]), false);
    assert.equal(showSaveAll([file(1)]), false);
    assert.equal(showSaveAll([file(1), file(2, true)]), false, "one file and one inline image");
    assert.equal(showSaveAll([file(1), file(2)]), true);
  });

  it("counts the files it will save on the button", () => {
    assert.equal(saveAllLabel([file(1), file(2), file(3, true), file(4)]), "Save all (3)");
    assert.equal(saveAllLabel([]), "Save all (0)");
  });
});

describe("saveErrorText", () => {
  it("says that saving needs a connection when offline", () => {
    assert.equal(saveErrorText(error("offline")), "Saving needs a connection.");
  });

  it("asks for a new sign-in when Google rejects it or lacks permission", () => {
    assert.equal(saveErrorText(error("needs_login")), "Sign in again to save attachments.");
    assert.equal(saveErrorText(error("needs_scope")), "Sign in again to save attachments.");
  });

  it("says Gmail no longer has the file", () => {
    assert.equal(saveErrorText(error("not_found")), "Gmail no longer has this file.");
  });

  it("passes any other message on", () => {
    assert.equal(
      saveErrorText(error("other", "This attachment is larger than 50 MB and is not downloaded.")),
      "This attachment is larger than 50 MB and is not downloaded.",
    );
  });
});

describe("savedText", () => {
  it("shows where the file went", () => {
    const text = savedText({ path: "/home/me/Downloads/a (1).pdf", name: "a (1).pdf", size: 5 });
    assert.equal(text, "Saved to /home/me/Downloads/a (1).pdf");
  });
});

describe("saveAllText", () => {
  const saved = (n: number) =>
    Array.from({ length: n }, (_, i) => ({ path: `/d/f${i}`, name: `f${i}`, size: 1 }));

  it("says all were saved", () => {
    const result: SavedAll = { folder: "/d", saved: saved(3), failed: [] };
    assert.equal(saveAllText(result, 3), "Saved 3 of 3.");
  });

  it("names the reason of one failure", () => {
    const result: SavedAll = {
      folder: "/d",
      saved: saved(2),
      failed: [{ name: "x", reason: "Gmail no longer has it." }],
    };
    assert.equal(saveAllText(result, 3), "Saved 2 of 3. 1 failed: Gmail no longer has it.");
  });

  it("gives the first reason and says there are more failures", () => {
    const result: SavedAll = {
      folder: "/d",
      saved: saved(1),
      failed: [
        { name: "a", reason: "Gmail no longer has it." },
        { name: "b", reason: "There is no connection." },
      ],
    };
    assert.equal(
      saveAllText(result, 3),
      "Saved 1 of 3. 2 failed: Gmail no longer has it. (and others)",
    );
  });

  it("works when nothing was saved", () => {
    const result: SavedAll = {
      folder: null,
      saved: [],
      failed: [{ name: "a", reason: "Gmail no longer has it." }],
    };
    assert.equal(saveAllText(result, 1), "Saved 0 of 1. 1 failed: Gmail no longer has it.");
  });
});
