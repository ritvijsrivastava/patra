import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { type KeyInfo, type TargetInfo, isEditable, searchShortcut } from "./shortcuts.ts";

const key = (overrides: Partial<KeyInfo>): KeyInfo => ({
  key: "",
  ctrlKey: false,
  metaKey: false,
  altKey: false,
  shiftKey: false,
  ...overrides,
});

const target = (overrides: Partial<TargetInfo>): TargetInfo => ({
  tagName: "DIV",
  isContentEditable: false,
  isSearchBox: false,
  ...overrides,
});

const body = target({ tagName: "BODY" });
const button = target({ tagName: "BUTTON" });
const textField = target({ tagName: "INPUT", type: "text" });
const searchBox = target({ tagName: "INPUT", type: "search", isSearchBox: true });

describe("isEditable", () => {
  it("is true where the user types or chooses", () => {
    assert.ok(isEditable(textField));
    assert.ok(isEditable(target({ tagName: "input" })), "an input without a type is text");
    assert.ok(isEditable(target({ tagName: "INPUT", type: "search" })));
    assert.ok(isEditable(target({ tagName: "INPUT", type: "EMAIL" })));
    assert.ok(isEditable(target({ tagName: "TEXTAREA" })));
    assert.ok(isEditable(target({ tagName: "SELECT" })));
    assert.ok(isEditable(target({ tagName: "DIV", isContentEditable: true })));
  });

  it("is false elsewhere", () => {
    assert.ok(!isEditable(null));
    assert.ok(!isEditable(body));
    assert.ok(!isEditable(button));
    assert.ok(!isEditable(target({ tagName: "A" })));
    for (const type of ["checkbox", "radio", "button", "submit", "range", "file", "color"]) {
      assert.ok(!isEditable(target({ tagName: "INPUT", type })), type);
    }
  });
});

describe("searchShortcut: the slash key", () => {
  it("focuses the search box when nothing is being typed", () => {
    assert.equal(searchShortcut(key({ key: "/" }), body), "focus");
    assert.equal(searchShortcut(key({ key: "/" }), button), "focus");
    assert.equal(searchShortcut(key({ key: "/" }), null), "focus");
    assert.equal(
      searchShortcut(key({ key: "/", shiftKey: true }), body),
      "focus",
      "some layouts need shift",
    );
  });

  it("types a slash in any text field, including the search box", () => {
    assert.equal(searchShortcut(key({ key: "/" }), textField), null);
    assert.equal(searchShortcut(key({ key: "/" }), searchBox), null);
    assert.equal(searchShortcut(key({ key: "/" }), target({ tagName: "TEXTAREA" })), null);
    assert.equal(searchShortcut(key({ key: "/" }), target({ isContentEditable: true })), null);
  });

  it("leaves slash combined with Ctrl, Cmd or Alt alone", () => {
    assert.equal(searchShortcut(key({ key: "/", ctrlKey: true }), body), null);
    assert.equal(searchShortcut(key({ key: "/", metaKey: true }), body), null);
    assert.equal(searchShortcut(key({ key: "/", altKey: true }), body), null);
  });
});

describe("searchShortcut: Ctrl+K", () => {
  it("focuses the search box, with Ctrl or Cmd, in either letter case", () => {
    assert.equal(searchShortcut(key({ key: "k", ctrlKey: true }), body), "focus");
    assert.equal(searchShortcut(key({ key: "K", ctrlKey: true }), body), "focus");
    assert.equal(searchShortcut(key({ key: "k", metaKey: true }), button), "focus");
  });

  it("selects the text when the focus is already in the search box", () => {
    assert.equal(searchShortcut(key({ key: "k", ctrlKey: true }), searchBox), "select");
  });

  it("does nothing while typing in another field", () => {
    assert.equal(searchShortcut(key({ key: "k", ctrlKey: true }), textField), null);
    assert.equal(
      searchShortcut(key({ key: "k", ctrlKey: true }), target({ tagName: "TEXTAREA" })),
      null,
    );
  });

  it("ignores plain k, and k with Alt or Shift", () => {
    assert.equal(searchShortcut(key({ key: "k" }), body), null);
    assert.equal(searchShortcut(key({ key: "k", ctrlKey: true, altKey: true }), body), null);
    assert.equal(searchShortcut(key({ key: "k", ctrlKey: true, shiftKey: true }), body), null);
  });
});

describe("searchShortcut: other cases", () => {
  it("ignores other keys", () => {
    for (const k of ["a", "Enter", "Escape", "?", "\\", "Tab", "j"]) {
      assert.equal(searchShortcut(key({ key: k }), body), null, k);
      assert.equal(searchShortcut(key({ key: k, ctrlKey: true }), body), null, `ctrl+${k}`);
    }
  });

  it("ignores a key already handled or part of text composition", () => {
    assert.equal(searchShortcut(key({ key: "/", defaultPrevented: true }), body), null);
    assert.equal(searchShortcut(key({ key: "/", isComposing: true }), body), null);
    assert.equal(
      searchShortcut(key({ key: "k", ctrlKey: true, defaultPrevented: true }), body),
      null,
    );
  });
});
