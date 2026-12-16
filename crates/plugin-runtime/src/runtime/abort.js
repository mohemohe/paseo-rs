(() => {
  let aborted = false;
  let reason;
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

  function abort(abortReason) {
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
        console.error("Plugin abort failed", String(error));
      }
    }
    listeners.clear();
  }
  return { signal, abort };
})
