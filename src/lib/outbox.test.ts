import assert from "node:assert/strict";
import { describe, it } from "node:test";
import type { OutboxStatus } from "./api.ts";
import { droppedText, signInText, summarizeOutbox, waitingText } from "./outbox.ts";

const status = (over: Partial<OutboxStatus> = {}): OutboxStatus => ({
  account_id: 1,
  pending: 0,
  sending: false,
  error: null,
  dropped: [],
  ...over,
});

describe("summarizeOutbox", () => {
  it("says nothing when nothing waits", () => {
    assert.deepEqual(summarizeOutbox([]), { waiting: 0, sending: false, signIn: [], dropped: [] });
    assert.equal(summarizeOutbox([status(), status({ account_id: 2 })]).waiting, 0);
  });

  it("adds up the waiting changes of every account", () => {
    const summary = summarizeOutbox([
      status({ pending: 3 }),
      status({ account_id: 2, pending: 2 }),
    ]);
    assert.equal(summary.waiting, 5);
    assert.deepEqual(summary.signIn, []);
  });

  it("still counts the changes of an offline account as waiting", () => {
    const offline = status({ pending: 4, error: { kind: "offline", message: "offline" } });
    assert.equal(summarizeOutbox([offline]).waiting, 4);
  });

  it("asks for a sign-in instead of counting the changes of an account that cannot send", () => {
    for (const kind of ["needs_login", "needs_scope"] as const) {
      const stuck = status({ account_id: 7, pending: 2, error: { kind, message: "x" } });
      const summary = summarizeOutbox([stuck, status({ account_id: 8, pending: 1 })]);
      assert.deepEqual(summary.signIn, [{ accountId: 7, pending: 2 }], kind);
      assert.equal(summary.waiting, 1, kind);
    }
  });

  it("does not ask for a sign-in when nothing waits", () => {
    const stuck = status({ pending: 0, error: { kind: "needs_login", message: "x" } });
    assert.deepEqual(summarizeOutbox([stuck]).signIn, []);
  });

  it("reports a running send and the dropped changes of all accounts", () => {
    const summary = summarizeOutbox([
      status({ sending: true, pending: 1 }),
      status({ account_id: 2, dropped: ["a", "b"] }),
      status({ account_id: 3, dropped: ["c"] }),
    ]);
    assert.equal(summary.sending, true);
    assert.deepEqual(summary.dropped, ["a", "b", "c"]);
  });
});

describe("outbox texts", () => {
  it("counts changes in the singular and plural", () => {
    assert.equal(waitingText(1), "1 change waiting to send.");
    assert.equal(waitingText(3), "3 changes waiting to send.");
    assert.equal(signInText(1), "Sign in again to send 1 change.");
    assert.equal(signInText(12), "Sign in again to send 12 changes.");
  });

  it("names the reason a change could not be saved", () => {
    assert.equal(
      droppedText(["Gmail rejected the request (HTTP 400)"]),
      "1 change could not be saved. Gmail rejected the request (HTTP 400)",
    );
    assert.equal(droppedText(["a", "b"]), "2 changes could not be saved. a");
    assert.equal(droppedText([]), "0 changes could not be saved.");
  });
});
