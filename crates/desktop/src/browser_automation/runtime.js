(() => {
  if (window.__PASEO_BROWSER_AUTOMATION__) return;
  const entries = [];
  const captures = new Map();
  function record(level, message) {
    entries.push({ level, message, timestamp: Date.now() });
    if (entries.length > 200) entries.shift();
  }
  for (const level of ["log", "info", "warn", "error", "debug"]) {
    const original = console[level];
    console[level] = function (...values) {
      try { record(level, values.map(String).join(" ")); } catch {}
      return original.apply(console, values);
    };
  }
  window.addEventListener("error", event => record("error", String(event.message ?? "")));

  for (const type of ["alert", "confirm", "prompt"]) {
    const original = window[type];
    window[type] = function (...values) {
      if (!captures.size) return original.apply(window, values);
      // Attribute dialogs to the most recently started outstanding command.
      const { dialogs } = Array.from(captures.values()).at(-1);
      if (dialogs.length < 20) {
        dialogs.push({
          type, message: String(values[0] ?? ""),
          ...(type === "prompt" ? { defaultValue: String(values[1] ?? "") } : {}),
          action: type === "alert" ? "accepted" : "dismissed",
          timestamp: Date.now()
        });
      }
      return type === "confirm" ? false : type === "prompt" ? null : undefined;
    };
  }

  const runtime = {
    refs: new Map(),
    entries,
    resolve(ref) {
      const element = runtime.refs.get(ref);
      if (!element?.isConnected || !runtime.fingerprintMatches(ref, element)) {
        throw Object.assign(new Error(
          "Browser element reference " + ref + " is stale. Take a new snapshot and try again."
        ), { code: "browser_stale_ref" });
      }
      return element;
    },
    begin(callId, duration) {
      // An unresolved user promise must not suppress dialogs forever.
      const timer = setTimeout(() => runtime.end(callId), duration);
      captures.set(callId, { dialogs: [], timer });
    },
    end(callId) {
      clearTimeout(captures.get(callId)?.timer);
      captures.delete(callId);
    },
    reply(callId, payload) {
      const dialogs = captures.get(callId)?.dialogs ?? [];
      window.ipc.postMessage(JSON.stringify({ paseoAutomation: 1, callId, ...payload, dialogs }));
    }
  };
  Object.defineProperty(window, "__PASEO_BROWSER_AUTOMATION__", { value: runtime });
})();
