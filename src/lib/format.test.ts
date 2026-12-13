import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { formatSize } from "./format.ts";

describe("formatSize", () => {
  it("shows bytes below 1 KB", () => {
    assert.equal(formatSize(0), "0 B");
    assert.equal(formatSize(1), "1 B");
    assert.equal(formatSize(1023), "1023 B");
  });

  it("uses powers of 1024 with one decimal and no trailing .0", () => {
    assert.equal(formatSize(1024), "1 KB");
    assert.equal(formatSize(1536), "1.5 KB");
    assert.equal(formatSize(1024 * 1024), "1 MB");
    assert.equal(formatSize(5.25 * 1024 * 1024), "5.3 MB");
    assert.equal(formatSize(1024 ** 3), "1 GB");
    assert.equal(formatSize(1024 ** 4 * 3), "3 TB");
  });

  it("stops at TB and refuses nonsense", () => {
    assert.equal(formatSize(1024 ** 5), "1024 TB");
    assert.equal(formatSize(-1), "");
    assert.equal(formatSize(Number.NaN), "");
    assert.equal(formatSize(Number.POSITIVE_INFINITY), "");
  });
});
