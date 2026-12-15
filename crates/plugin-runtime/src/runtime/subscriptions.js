// Each subscription gets a private abort signal and cleanup. Promise jobs
// run on the same Boa thread as handler invocation and release.
((handler, input, context, emit, closed) => {
  let aborted = false;
  let reason;
  let cleanup;
  const listeners = new Set();
  const signal = {
    get aborted() { return aborted; },
    get reason() { return reason; },
    throwIfAborted() {
      if (aborted) throw reason;
    },
    onabort: null,
    addEventListener(type, callback) {
      if (type === "abort" && !aborted && callback) listeners.add(callback);
    },
    removeEventListener(type, callback) {
      if (type === "abort") listeners.delete(callback);
    },
  };

  async function runCleanup(fn) {
    try {
      await fn();
    } catch (error) {
      console.error("Plugin subscription cleanup failed", String(error));
    }
  }

  function release(abortReason) {
    if (aborted) return;
    reason = abortReason;
    if (reason === undefined) {
      reason = new Error("This operation was aborted");
      reason.name = "AbortError";
    }
    aborted = true;
    const event = { type: "abort", target: signal, currentTarget: signal };
    if (signal.onabort) listeners.add(signal.onabort);
    for (const listener of listeners) {
      try {
        if (typeof listener === "function") listener.call(signal, event);
        else listener.handleEvent(event);
      } catch (error) {
        console.error("Plugin subscription abort failed", String(error));
      }
    }
    listeners.clear();
    if (cleanup) void runCleanup(cleanup);
    cleanup = undefined;
  }

  context.signal = signal;
  context.push = async (event) => {
    // Let synchronous setup finish first. A throw aborts all early pushes.
    await undefined;
    if (!aborted) emit(event);
  };
  try {
    const result = handler(input, context);
    if (typeof result === "function") {
      cleanup = result;
    } else if (result && typeof result.then === "function") {
      Promise.resolve(result).then(
        (fn) => {
          if (typeof fn === "function") {
            if (aborted) void runCleanup(fn);
            else cleanup = fn;
          } else if (!aborted) {
            release();
            closed();
          }
        },
        (error) => {
          if (!aborted) {
            release();
            closed(error);
          }
        },
      );
    }
    return release;
  } catch (error) {
    release();
    throw error;
  }
})
