import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";
import { LINK_SCRIPT_HASH } from "./messageDocument.ts";

const config = JSON.parse(
  readFileSync(new URL("../../src-tauri/tauri.conf.json", import.meta.url), "utf8"),
);
const csp: string | null = config.app.security.csp;

/** The sources listed for one directive, or `undefined` when it is not set. */
function directive(name: string): string[] | undefined {
  const entry = csp
    ?.split(";")
    .map((part) => part.trim())
    .find((part) => part === name || part.startsWith(`${name} `));
  return entry?.split(/\s+/).slice(1);
}

describe("the app's Content Security Policy (tauri.conf.json)", () => {
  it("is set", () => {
    assert.equal(typeof csp, "string");
  });

  it("lists the hash of the message page's link script, which the iframe inherits", () => {
    assert.ok(directive("script-src")?.includes(`'${LINK_SCRIPT_HASH}'`));
  });

  it("runs only its own scripts, plus the pinned one", () => {
    const sources = directive("script-src") ?? [];
    assert.ok(sources.includes("'self'"));
    for (const bad of ["'unsafe-inline'", "'unsafe-eval'", "*", "http:", "https:", "data:"]) {
      assert.ok(!sources.includes(bad), `${bad} in script-src`);
    }
  });

  it("allows web images, which the Load images button needs", () => {
    const sources = directive("img-src") ?? [];
    assert.ok(sources.includes("http:") && sources.includes("https:"));
  });

  it("blocks plugins, base tags and form posts, and allows only about:srcdoc frames", () => {
    assert.deepEqual(directive("object-src"), ["'none'"]);
    assert.deepEqual(directive("base-uri"), ["'none'"]);
    assert.deepEqual(directive("form-action"), ["'none'"]);
    assert.deepEqual(directive("frame-src"), ["about:"]);
  });

  it("denies everything else by default and keeps the app's own channels open", () => {
    assert.deepEqual(directive("default-src"), ["'self'"]);
    const connect = directive("connect-src") ?? [];
    assert.ok(connect.includes("ipc:") && connect.includes("http://ipc.localhost"));
    assert.ok(!connect.includes("*") && !connect.includes("https:"));
  });
});
