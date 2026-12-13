// Builds the page shown inside the message iframe and reads what that page reports back.
//
// The HTML given here is already sanitized by Rust (see docs/low-level-design.md, 13b): no
// scripts, frames or forms, and remote images carry `data-patra-src` instead of `src`. This
// module adds defence in depth around it:
//
// - The iframe is sandboxed without `allow-same-origin`, so its page cannot reach the app.
// - The page carries its own CSP. Only one script may run: `LINK_SCRIPT`, pinned by hash. It
//   reports link clicks to the app, which asks Rust to open them (Rust checks the scheme).
// - Remote images stay blocked until the user asks (`loadImages`).
//
// Keep `LINK_SCRIPT_HASH` equal to the hash of `LINK_SCRIPT` and listed in the `script-src` of
// `src-tauri/tauri.conf.json`: a page inside an iframe also obeys the CSP of the app page. The
// test in messageDocument.test.ts fails when they differ.

/** Type of the message the iframe page posts when a link is clicked. */
export const LINK_MESSAGE_TYPE = "patra-open-link";

/** Longest link accepted from the page. Rust applies the same limit. */
export const MAX_LINK_LENGTH = 4096;

/**
 * The only script that runs in the message page. It sends the clicked link to the app and
 * stops the iframe from navigating. The target origin is "*" because a sandboxed page has an
 * opaque origin; the receiver is always the parent window, and the app checks `event.source`.
 */
export const LINK_SCRIPT = `document.addEventListener("click",function(e){var t=e.target;var a=t&&t.closest?t.closest("a[href]"):null;if(!a)return;e.preventDefault();parent.postMessage({type:"${LINK_MESSAGE_TYPE}",url:a.href},"*")});`;

/** `sha256-` plus the base64 SHA-256 of `LINK_SCRIPT`. */
export const LINK_SCRIPT_HASH = "sha256-T5EEnFFJXQqq9cjshuKuLFxFm2L/u5kofdLZb/1wgDM=";

const PAGE_STYLE = [
  "html{background:#fff;color:#1f1f1f}",
  "body{margin:0;padding:.75rem;font:14px/1.5 system-ui,sans-serif;overflow-wrap:anywhere}",
  "img{max-inline-size:100%;block-size:auto}",
  "table{max-inline-size:100%}",
  "pre{white-space:pre-wrap}",
  "a{color:#0b57d0}",
  // A blocked remote image: keep its place and alt text visible.
  "img[data-patra-src]{display:inline-block;min-inline-size:1.5em;min-block-size:1.5em;background:#eee;outline:1px dashed #aaa}",
].join("");

/** The CSP of the message page. Images from the web only when the user asked for them. */
export function documentCsp(loadImages: boolean): string {
  const images = loadImages ? "img-src data: http: https:" : "img-src data:";
  return [
    "default-src 'none'",
    images,
    "style-src 'unsafe-inline'",
    `script-src '${LINK_SCRIPT_HASH}'`,
    "base-uri 'none'",
    "form-action 'none'",
  ].join("; ");
}

/**
 * Turns the blocked remote images back into real ones: `data-patra-src="https://…"` becomes
 * `src="https://…"`. Only `http` and `https` addresses are restored. The sanitizer writes every
 * attribute as `name="value"` with quotes escaped, so a value can never contain a quote.
 */
export function restoreRemoteImages(html: string): string {
  return html.replace(/ data-patra-src="(https?:\/\/[^"]*)"/gi, ' src="$1"');
}

/** The complete document for the iframe's `srcdoc`. */
export function buildDocument(sanitizedHtml: string, loadImages: boolean): string {
  const body = loadImages ? restoreRemoteImages(sanitizedHtml) : sanitizedHtml;
  return (
    '<!doctype html><html><head><meta charset="utf-8">' +
    `<meta http-equiv="Content-Security-Policy" content="${documentCsp(loadImages)}">` +
    `<style>${PAGE_STYLE}</style><script>${LINK_SCRIPT}</script></head><body>${body}</body></html>`
  );
}

/**
 * Reads a message from the iframe page. Returns the link, or `null` when the message is not a
 * well-formed link report. The caller must also check that it came from the iframe window.
 */
export function parseLinkMessage(data: unknown): string | null {
  if (typeof data !== "object" || data === null) return null;
  const { type, url } = data as { type?: unknown; url?: unknown };
  if (type !== LINK_MESSAGE_TYPE) return null;
  if (typeof url !== "string" || url.length === 0 || url.length > MAX_LINK_LENGTH) return null;
  return url;
}
