import assert from "node:assert/strict";
import { afterEach, beforeEach, describe, it, mock } from "node:test";
import { debounce } from "./debounce.ts";

describe("debounce", () => {
  beforeEach(() => mock.timers.enable({ apis: ["setTimeout"] }));
  afterEach(() => mock.timers.reset());

  it("runs once, after the wait, with the last arguments", () => {
    const calls: string[] = [];
    const run = debounce((value: string) => calls.push(value), 300);
    run.call("a");
    mock.timers.tick(100);
    run.call("ab");
    mock.timers.tick(100);
    run.call("abc");
    mock.timers.tick(299);
    assert.deepEqual(calls, [], "not before 300 ms after the last call");
    mock.timers.tick(1);
    assert.deepEqual(calls, ["abc"]);
    mock.timers.tick(5000);
    assert.deepEqual(calls, ["abc"], "only once");
  });

  it("runs again for a later call", () => {
    const calls: number[] = [];
    const run = debounce((n: number) => calls.push(n), 300);
    run.call(1);
    mock.timers.tick(300);
    run.call(2);
    mock.timers.tick(300);
    assert.deepEqual(calls, [1, 2]);
  });

  it("flush runs a waiting call now and not again later", () => {
    const calls: string[] = [];
    const run = debounce((value: string) => calls.push(value), 300);
    run.call("x");
    run.flush();
    assert.deepEqual(calls, ["x"]);
    mock.timers.tick(1000);
    assert.deepEqual(calls, ["x"]);
  });

  it("flush with nothing waiting does nothing", () => {
    const calls: string[] = [];
    const run = debounce((value: string) => calls.push(value), 300);
    run.flush();
    run.call("x");
    mock.timers.tick(300);
    run.flush();
    assert.deepEqual(calls, ["x"]);
  });

  it("cancel drops a waiting call", () => {
    const calls: string[] = [];
    const run = debounce((value: string) => calls.push(value), 300);
    run.call("x");
    run.cancel();
    mock.timers.tick(1000);
    assert.deepEqual(calls, []);
    run.cancel();
    run.call("y");
    mock.timers.tick(300);
    assert.deepEqual(calls, ["y"]);
  });

  it("passes several arguments and allows an empty string", () => {
    const calls: [string, number][] = [];
    const run = debounce((text: string, n: number) => calls.push([text, n]), 10);
    run.call("", 0);
    mock.timers.tick(10);
    assert.deepEqual(calls, [["", 0]]);
  });
});
