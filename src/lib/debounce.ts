// Runs a function once, a short time after the last call. Used so the search starts when the
// user pauses typing, not at every key.

export type Debounced<A extends unknown[]> = {
  /** Schedules the function with these arguments, replacing any call still waiting. */
  call: (...args: A) => void;
  /** Runs a waiting call now. Does nothing when none is waiting. */
  flush: () => void;
  /** Drops a waiting call. */
  cancel: () => void;
};

export function debounce<A extends unknown[]>(
  action: (...args: A) => void,
  waitMs: number,
): Debounced<A> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let waiting: A | undefined;

  const run = () => {
    timer = undefined;
    const args = waiting;
    waiting = undefined;
    if (args) action(...args);
  };

  return {
    call(...args: A) {
      waiting = args;
      if (timer !== undefined) clearTimeout(timer);
      timer = setTimeout(run, waitMs);
    },
    flush() {
      if (timer !== undefined) clearTimeout(timer);
      run();
    },
    cancel() {
      if (timer !== undefined) clearTimeout(timer);
      timer = undefined;
      waiting = undefined;
    },
  };
}
