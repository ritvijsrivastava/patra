import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { MAX_LINKS, linkify } from "./linkify.ts";
import { MAX_LINK_LENGTH } from "./messageDocument.ts";

const links = (text: string) =>
  linkify(text)
    .filter((s) => s.url !== undefined)
    .map((s) => s.url);

/** Whatever the input, the pieces must give it back unchanged. */
function assertLossless(text: string) {
  assert.equal(
    linkify(text)
      .map((s) => s.text)
      .join(""),
    text,
  );
}

describe("linkify", () => {
  it("finds a link in a sentence and keeps the text around it", () => {
    assert.deepEqual(linkify("See https://example.com/a?b=1&c=2#top now"), [
      { text: "See " },
      { text: "https://example.com/a?b=1&c=2#top", url: "https://example.com/a?b=1&c=2#top" },
      { text: " now" },
    ]);
  });

  it("handles http, several links, line breaks and a link at either end", () => {
    const text = "http://a.example\nand https://b.example/x\n\nhttps://c.example";
    assert.deepEqual(links(text), [
      "http://a.example/",
      "https://b.example/x",
      "https://c.example/",
    ]);
    assertLossless(text);
  });

  it("shows the text as written and links the normalized address", () => {
    const [link] = linkify("HTTPS://EXAMPLE.com");
    assert.equal(link.text, "HTTPS://EXAMPLE.com");
    assert.equal(link.url, "https://example.com/");
  });

  it("leaves sentence punctuation out of the link", () => {
    for (const end of [".", ",", ";", ":", "!", "?", "?!", ".)", "...", ")."]) {
      const text = `Go to (https://example.com/page${end}`;
      const found = linkify(text).find((s) => s.url);
      assert.equal(found?.text, "https://example.com/page", text);
    }
  });

  it("keeps brackets that belong to the address and drops the ones that do not", () => {
    assert.equal(
      linkify("https://en.example/wiki/Foo_(bar)").at(-1)?.url,
      "https://en.example/wiki/Foo_(bar)",
    );
    assert.equal(
      linkify("(https://example.com/x)").find((s) => s.url)?.text,
      "https://example.com/x",
    );
    assert.equal(
      linkify("[a](https://example.com/x)").find((s) => s.url)?.text,
      "https://example.com/x",
    );
    assert.equal(
      linkify("{https://example.com/x}").find((s) => s.url)?.text,
      "https://example.com/x",
    );
    assert.equal(
      linkify("https://example.com/a[1]").find((s) => s.url)?.text,
      "https://example.com/a[1]",
    );
  });

  it("stops at quotes and angle brackets", () => {
    assert.deepEqual(
      links("\"https://a.example\" and <https://b.example/x> and 'https://c.example'"),
      ["https://a.example/", "https://b.example/x", "https://c.example/"],
    );
  });

  it("does not link anything but http and https", () => {
    for (const text of [
      "javascript:alert(1)",
      "ftp://example.com",
      "file:///etc/passwd",
      "mailto:a@example.com",
      "data:text/html,x",
      "www.example.com",
      "example.com",
      "a@example.com",
    ]) {
      assert.deepEqual(links(text), [], text);
    }
  });

  it("does not link a scheme without a real address", () => {
    for (const text of [
      "http://",
      "https://.",
      "https:// example.com",
      "http://:80",
      "https://?x",
    ]) {
      assert.deepEqual(links(text), [], text);
    }
  });

  it("does not link an address that carries a name and password", () => {
    // `https://trusted.example@evil.example` is a classic way to hide the real host.
    assert.deepEqual(links("https://trusted.example@evil.example/login"), []);
    assert.deepEqual(links("https://user:pass@example.com"), []);
  });

  it("does not link an address longer than the limit, and shorter ones still work", () => {
    const long = "https://example.com/" + "a".repeat(MAX_LINK_LENGTH);
    assert.deepEqual(links(long), []);
    const ok = "https://example.com/" + "a".repeat(1000);
    assert.equal(links(ok).length, 1);
  });

  it("links at most MAX_LINKS and leaves the rest as text", () => {
    const text = Array.from({ length: MAX_LINKS + 5 }, (_, i) => `https://e.example/${i}`).join(
      " ",
    );
    assert.equal(links(text).length, MAX_LINKS);
    assertLossless(text);
  });

  it("gives back text without links as one piece, and empty text as nothing", () => {
    assert.deepEqual(linkify("just words"), [{ text: "just words" }]);
    assert.deepEqual(linkify(""), []);
  });

  it("never loses or changes text", () => {
    for (const text of [
      "plain",
      "https://a.example",
      "x https://a.example/a. y (https://b.example) https://",
      "tab\thttps://a.example\r\nnext",
      "emoji \u{1F600} https://a.example/\u00e9 \u4e2d\u6587",
      "<script>alert(1)</script> https://a.example",
      "https://a.example/\u00a0after nbsp",
      "A".repeat(100_000),
    ]) {
      assertLossless(text);
    }
  });

  it("is fast on a large text", () => {
    const text = "word https://example.com/x, ".repeat(100_000);
    const started = performance.now();
    linkify(text);
    assert.ok(performance.now() - started < 2000);
  });
});
