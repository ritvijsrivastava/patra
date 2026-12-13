import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { describe, it } from "node:test";
import {
  LINK_MESSAGE_TYPE,
  LINK_SCRIPT,
  LINK_SCRIPT_HASH,
  MAX_LINK_LENGTH,
  buildDocument,
  documentCsp,
  parseLinkMessage,
  restoreRemoteImages,
} from "./messageDocument.ts";

describe("the link script", () => {
  it("has the hash the CSP lists", () => {
    const hash = "sha256-" + createHash("sha256").update(LINK_SCRIPT).digest("base64");
    assert.equal(LINK_SCRIPT_HASH, hash);
  });

  it("cannot end the script element it is embedded in", () => {
    assert.ok(!/<\/script/i.test(LINK_SCRIPT));
    assert.ok(!LINK_SCRIPT.includes("<!--"));
  });

  /** Runs the script against a fake page and returns the click handler it registered. */
  function load() {
    const posted: { message: unknown; origin: string }[] = [];
    let handler: ((event: unknown) => void) | undefined;
    const fakeDocument = {
      addEventListener: (type: string, fn: (event: unknown) => void) => {
        assert.equal(type, "click");
        handler = fn;
      },
    };
    const fakeParent = {
      postMessage: (message: unknown, origin: string) => posted.push({ message, origin }),
    };
    new Function("document", "parent", LINK_SCRIPT)(fakeDocument, fakeParent);
    assert.ok(handler, "the script registers a click handler");
    return { click: handler, posted };
  }

  it("reports a clicked link and stops the navigation", () => {
    const { click, posted } = load();
    let prevented = false;
    click({
      target: {
        closest: (selector: string) =>
          selector === "a[href]" ? { href: "https://example.com/x" } : null,
      },
      preventDefault: () => (prevented = true),
    });
    assert.ok(prevented);
    assert.deepEqual(posted, [
      { message: { type: LINK_MESSAGE_TYPE, url: "https://example.com/x" }, origin: "*" },
    ]);
  });

  it("ignores clicks that are not on a link", () => {
    const { click, posted } = load();
    let prevented = false;
    click({ target: { closest: () => null }, preventDefault: () => (prevented = true) });
    click({ target: null, preventDefault: () => (prevented = true) });
    click({ target: {}, preventDefault: () => (prevented = true) });
    assert.ok(!prevented);
    assert.deepEqual(posted, []);
  });
});

describe("documentCsp", () => {
  it("blocks everything but inline styles, data images and the pinned script", () => {
    const csp = documentCsp(false);
    assert.match(csp, /^default-src 'none'; /);
    assert.ok(csp.includes("img-src data:;"), csp);
    assert.ok(!csp.includes("http"), csp);
    assert.ok(csp.includes(`script-src '${LINK_SCRIPT_HASH}'`), csp);
    assert.ok(csp.includes("style-src 'unsafe-inline'"), csp);
    assert.ok(csp.includes("base-uri 'none'") && csp.includes("form-action 'none'"), csp);
    for (const bad of [
      "unsafe-eval",
      "unsafe-hashes",
      "connect-src *",
      "frame-src",
      "script-src *",
    ]) {
      assert.ok(!csp.includes(bad), `${bad} in ${csp}`);
    }
    assert.ok(!/script-src[^;]*unsafe-inline/.test(csp), "no inline script besides the hash");
  });

  it("allows web images only after the user asked", () => {
    assert.ok(documentCsp(true).includes("img-src data: http: https:;"));
    assert.ok(!documentCsp(false).includes("https:"));
  });
});

describe("restoreRemoteImages", () => {
  it("turns blocked http and https images back into real ones", () => {
    const html =
      '<img alt="a" data-patra-src="https://x.example/a.png?id=1&amp;u=2"><img data-patra-src="http://y.example/b.gif">';
    assert.equal(
      restoreRemoteImages(html),
      '<img alt="a" src="https://x.example/a.png?id=1&amp;u=2"><img src="http://y.example/b.gif">',
    );
  });

  it("restores nothing but http and https addresses", () => {
    for (const url of [
      "javascript:alert(1)",
      "file:///etc/passwd",
      "data:text/html,x",
      "//x.example/a.png",
      "x.png",
      "ftp://x/y",
    ]) {
      const html = `<img data-patra-src="${url}">`;
      assert.equal(restoreRemoteImages(html), html, url);
    }
  });

  it("leaves other markup alone", () => {
    const html = '<p>hi</p><img src="data:image/png;base64,AAAA"><a href="https://x.example">l</a>';
    assert.equal(restoreRemoteImages(html), html);
  });
});

describe("buildDocument", () => {
  const sanitized = '<p>Hi</p><img data-patra-src="https://track.example/p.gif">';

  it("puts the policy before the mail and carries the pinned script once", () => {
    const page = buildDocument(sanitized, false);
    const policy = page.indexOf('http-equiv="Content-Security-Policy"');
    assert.ok(policy > 0 && policy < page.indexOf("<p>Hi</p>"));
    assert.equal(page.split("<script>").length - 1, 1);
    assert.ok(page.includes(`<script>${LINK_SCRIPT}</script>`));
    assert.ok(page.startsWith("<!doctype html>"));
  });

  it("keeps remote images blocked by default", () => {
    const page = buildDocument(sanitized, false);
    assert.ok(page.includes('data-patra-src="https://track.example/p.gif"'));
    assert.ok(!page.includes(' src="https'));
    assert.ok(page.includes(documentCsp(false)));
  });

  it("loads remote images only when asked, and widens the policy with it", () => {
    const page = buildDocument(sanitized, true);
    assert.ok(page.includes(' src="https://track.example/p.gif"'));
    assert.ok(!page.includes('data-patra-src="https://track.example/p.gif"'));
    assert.ok(page.includes(documentCsp(true)));
  });

  it("does not alter the sanitized markup otherwise", () => {
    const page = buildDocument("<table><tr><td>x</td></tr></table>", false);
    assert.ok(page.endsWith("<body><table><tr><td>x</td></tr></table></body></html>"));
  });
});

describe("parseLinkMessage", () => {
  it("accepts a well-formed report", () => {
    assert.equal(
      parseLinkMessage({ type: LINK_MESSAGE_TYPE, url: "https://example.com" }),
      "https://example.com",
    );
  });

  it("refuses anything else", () => {
    const refused: unknown[] = [
      null,
      undefined,
      "https://example.com",
      42,
      [],
      {},
      { type: LINK_MESSAGE_TYPE },
      { type: LINK_MESSAGE_TYPE, url: 5 },
      { type: LINK_MESSAGE_TYPE, url: "" },
      { type: "other", url: "https://example.com" },
      { url: "https://example.com" },
      { type: LINK_MESSAGE_TYPE, url: "x".repeat(MAX_LINK_LENGTH + 1) },
    ];
    for (const data of refused) assert.equal(parseLinkMessage(data), null, JSON.stringify(data));
  });

  it("accepts a link at the length limit", () => {
    const url = "https://e.example/" + "a".repeat(MAX_LINK_LENGTH - 18);
    assert.equal(parseLinkMessage({ type: LINK_MESSAGE_TYPE, url }), url);
  });
});
