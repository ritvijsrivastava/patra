import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { MARK_END, MARK_START, splitExcerpt } from "./excerpt.ts";

const S = MARK_START;
const E = MARK_END;

describe("splitExcerpt", () => {
  it("gives plain text as one piece", () => {
    assert.deepEqual(splitExcerpt("just some text"), [{ text: "just some text", match: false }]);
  });

  it("splits at the marks into plain and matching pieces", () => {
    assert.deepEqual(splitExcerpt(`your ${S}invoice${E} is ready`), [
      { text: "your ", match: false },
      { text: "invoice", match: true },
      { text: " is ready", match: false },
    ]);
  });

  it("handles a match at the start and at the end", () => {
    assert.deepEqual(splitExcerpt(`${S}start${E} middle ${S}end${E}`), [
      { text: "start", match: true },
      { text: " middle ", match: false },
      { text: "end", match: true },
    ]);
  });

  it("keeps adjacent matches as separate pieces", () => {
    assert.deepEqual(splitExcerpt(`${S}forty${E}${S}two${E}`), [
      { text: "forty", match: true },
      { text: "two", match: true },
    ]);
  });

  it("gives nothing for an empty excerpt or for marks alone", () => {
    assert.deepEqual(splitExcerpt(""), []);
    assert.deepEqual(splitExcerpt(`${S}${E}`), []);
    assert.deepEqual(splitExcerpt(`${S}${S}${E}${E}`), []);
  });

  it("tolerates marks that are not balanced", () => {
    assert.deepEqual(splitExcerpt(`a ${S}never closed`), [
      { text: "a ", match: false },
      { text: "never closed", match: true },
    ]);
    assert.deepEqual(splitExcerpt(`stray ${E}end`), [{ text: "stray end", match: false }]);
    assert.deepEqual(splitExcerpt(`${S}one ${S}nested${E} out`), [
      { text: "one nested", match: true },
      { text: " out", match: false },
    ]);
  });

  it("never puts a mark character in the text", () => {
    for (const excerpt of [`a${S}b${E}c`, `${S}${S}x${E}${E}`, `${E}${S}${E}y`, `${S}`, `${E}`]) {
      for (const piece of splitExcerpt(excerpt)) {
        assert.ok(!piece.text.includes(S) && !piece.text.includes(E), JSON.stringify(excerpt));
      }
    }
  });

  it("keeps HTML-looking text as plain text", () => {
    assert.deepEqual(splitExcerpt(`<b>${S}<script>alert(1)</script>${E}</b> &amp;`), [
      { text: "<b>", match: false },
      { text: "<script>alert(1)</script>", match: true },
      { text: "</b> &amp;", match: false },
    ]);
  });

  it("keeps Unicode intact, including characters outside the basic plane", () => {
    assert.deepEqual(splitExcerpt(`caf\u00e9 ${S}\u{1f600}\u4e2d\u6587${E} \u2026`), [
      { text: "caf\u00e9 ", match: false },
      { text: "\u{1f600}\u4e2d\u6587", match: true },
      { text: " \u2026", match: false },
    ]);
  });

  it("joins back to the text without marks", () => {
    const excerpt = `\u2026and ${S}pay${E} the ${S}invoice${E} now\u2026`;
    const joined = splitExcerpt(excerpt)
      .map((p) => p.text)
      .join("");
    assert.equal(joined, excerpt.replace(S, "").replace(E, "").replace(S, "").replace(E, ""));
  });
});
