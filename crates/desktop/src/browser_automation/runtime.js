(() => {
  if (window.__PASEO_BROWSER_AUTOMATION__) return;
  const nativeDowns = new Map();
  const pendingHovers = new Map();
  if (window === window.top) {
    let lastFocus = -Infinity;
    window.addEventListener("pointerdown", event => {
      if (!event.isTrusted) return;
      const now = performance.now();
      // Native automation is trusted too. Consume it before throttling user clicks.
      for (const [id, marker] of nativeDowns) {
        if (now >= marker.until) {
          nativeDowns.delete(id);
          continue;
        }
        if (--marker.remaining === 0) nativeDowns.delete(id);
        return;
      }
      if (now - lastFocus < 250) return;
      lastFocus = now;
      window.ipc.postMessage(JSON.stringify({ paseoFocus: 1 }));
    }, { capture: true, passive: true });
    let lastHref = location.href;
    function reportLocation() {
      if (location.href === lastHref) return;
      lastHref = location.href;
      window.ipc.postMessage(JSON.stringify({ paseoLocation: 1, href: location.href }));
    }
    for (const method of ["pushState", "replaceState"]) {
      const original = history[method];
      history[method] = function (...args) {
        const result = original.apply(this, args);
        reportLocation();
        return result;
      };
    }
    window.addEventListener("popstate", reportLocation);
    window.addEventListener("hashchange", reportLocation);
  }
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

  if (window.__paseoNativeDialogs !== true) {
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
  }

  const runtime = {
    nativeDowns,
    watchHover(callId, { ref, x, y }, deadline) {
      const element = runtime.resolve(ref);
      function stop() {
        window.removeEventListener("pointermove", moved, true);
        window.removeEventListener("mousemove", moved, true);
        clearTimeout(timer);
        pendingHovers.delete(callId);
      }
      function moved(event) {
        if (!event.isTrusted || !event.composedPath().includes(element) ||
            Math.abs(event.clientX - x) > 1 || Math.abs(event.clientY - y) > 1) return;
        stop();
        runtime.reply(callId, { hoverDelivered: true });
      }
      pendingHovers.get(callId)?.();
      // The host decides when to fall back. This only cleans up abandoned calls.
      const timer = setTimeout(stop, deadline - Date.now());
      pendingHovers.set(callId, stop);
      window.addEventListener("pointermove", moved, true);
      window.addEventListener("mousemove", moved, true);
    },
    takeHover(callId) {
      const stop = pendingHovers.get(callId);
      if (!stop) return false;
      stop();
      return true;
    },
    preparePointer(callId, command, args) {
      if (command !== "click" && command !== "drag") return;
      const marker = {
        remaining: command === "click" && args.doubleClick ? 2 : 1,
        until: performance.now() + 1000
      };
      nativeDowns.set(callId, marker);
      setTimeout(() => {
        if (nativeDowns.get(callId) === marker) nativeDowns.delete(callId);
      }, 1000);
    },
    waits: new Set(),
    started: Object.create(null),
    // A synchronous result may arrive before WebKit runs the watchdog.
    awaitingWatchdog: new Set(),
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
      clearTimeout(captures.get(callId)?.timer);
      const timer = setTimeout(() => runtime.end(callId), duration);
      captures.set(callId, { dialogs: [], timer });
    },
    end(callId) {
      delete runtime.started[callId];
      clearTimeout(captures.get(callId)?.timer);
      captures.delete(callId);
    },
    reply(callId, payload) {
      delete runtime.started[callId];
      const dialogs = captures.get(callId)?.dialogs ?? [];
      window.ipc.postMessage(JSON.stringify({ paseoAutomation: 1, callId, ...payload, dialogs }));
    }
  };
  Object.defineProperty(window, "__PASEO_BROWSER_AUTOMATION__", { value: runtime });
})();
