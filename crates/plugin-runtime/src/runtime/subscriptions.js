// Each subscription gets a private abort signal and cleanup. Promise jobs
// run on the same Boa thread as handler invocation and release.
(controller => (handler, input, context, emit, closed) => {
  const { signal, abort } = controller();
  let cleanup;

  async function runCleanup(fn) {
    try {
      await fn();
    } catch (error) {
      console.error("Plugin subscription cleanup failed", String(error));
    }
  }

  function release(abortReason) {
    if (signal.aborted) return;
    abort(abortReason);
    if (cleanup) void runCleanup(cleanup);
    cleanup = undefined;
  }

  context.signal = signal;
  context.push = async (event) => {
    // Let synchronous setup finish first. A throw aborts all early pushes.
    await undefined;
    if (!signal.aborted) emit(event);
  };
  try {
    const result = handler(input, context);
    if (typeof result === "function") {
      cleanup = result;
    } else if (result && typeof result.then === "function") {
      Promise.resolve(result).then(
        (fn) => {
          if (typeof fn === "function") {
            if (signal.aborted) void runCleanup(fn);
            else cleanup = fn;
          } else if (!signal.aborted) {
            release();
            closed();
          }
        },
        (error) => {
          if (!signal.aborted) {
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
