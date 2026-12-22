((options) => {
  const opts = options || {};
  let nextId = 0;
  const createId =
    typeof opts.createId === "function"
      ? opts.createId
      : () => {
          nextId += 1;
          return nextId;
        };
  const notifyAbort =
    typeof opts.notifyAbort === "function" ? opts.notifyAbort : null;

  function abortError(name, message) {
    const error = new Error(message);
    error.name = name;
    return error;
  }

  function defaultAbortReason() {
    return abortError("AbortError", "This operation was aborted");
  }

  function makeEvent(target) {
    return {
      type: "abort",
      target,
      currentTarget: target,
      timeStamp: Date.now(),
      defaultPrevented: false,
      preventDefault() {
        this.defaultPrevented = true;
      },
      stopImmediatePropagation() {},
      stopPropagation() {},
    };
  }

  class AbortSignal {
    constructor(id) {
      Object.defineProperty(this, "__paseoAbortId", {
        value: id,
        enumerable: false,
        configurable: true,
      });
      this._aborted = false;
      this._reason = undefined;
      this._listeners = [];
      this.onabort = null;
    }

    get aborted() {
      return this._aborted;
    }

    get reason() {
      return this._reason;
    }

    throwIfAborted() {
      if (this._aborted) throw this._reason;
    }

    addEventListener(type, listener, eventOptions) {
      if (type !== "abort" || listener === null || listener === undefined) return;
      if (typeof listener !== "function" && typeof listener.handleEvent !== "function")
        return;
      if (this._aborted) return;
      const once = !!(eventOptions && typeof eventOptions === "object" && eventOptions.once);
      const exists = this._listeners.some((entry) => entry.listener === listener);
      if (!exists) this._listeners.push({ listener, once });
    }

    removeEventListener(type, listener) {
      if (type !== "abort") return;
      this._listeners = this._listeners.filter((entry) => entry.listener !== listener);
    }

    dispatchEvent(event) {
      if (!event || event.type !== "abort") return true;
      const listeners = this._listeners.slice();
      const onabort = this.onabort;
      if (typeof onabort === "function") {
        try {
          onabort.call(this, event);
        } catch (error) {
          console.error("Plugin abort failed", String(error));
        }
      }
      for (const entry of listeners) {
        if (entry.once)
          this._listeners = this._listeners.filter((item) => item !== entry);
        try {
          if (typeof entry.listener === "function")
            entry.listener.call(this, event);
          else entry.listener.handleEvent(event);
        } catch (error) {
          console.error("Plugin abort failed", String(error));
        }
      }
      return !event.defaultPrevented;
    }

    _abort(reason) {
      if (this._aborted) return;
      this._aborted = true;
      this._reason = reason === undefined ? defaultAbortReason() : reason;
      const event = makeEvent(this);
      this.dispatchEvent(event);
      this._listeners = [];
    }

    static abort(reason) {
      const signal = new AbortSignal(createId());
      const resolved = reason === undefined ? defaultAbortReason() : reason;
      signal._aborted = true;
      signal._reason = resolved;
      if (notifyAbort) {
        try {
          notifyAbort(signal.__paseoAbortId, resolved);
        } catch (error) {
          console.error("Plugin abort notification failed", String(error));
        }
      }
      return signal;
    }

    static timeout(milliseconds) {
      const delay =
        typeof milliseconds === "number" && Number.isFinite(milliseconds)
          ? Math.max(0, milliseconds)
          : 0;
      const controller = new AbortController();
      const timer = setTimeout(() => {
        controller.abort(
          abortError(
            "TimeoutError",
            "The operation was aborted due to timeout",
          ),
        );
      }, delay);
      if (timer && typeof timer.unref === "function") timer.unref();
      return controller.signal;
    }

    static any(signals) {
      const controller = new AbortController();
      if (!signals || typeof signals[Symbol.iterator] !== "function")
        return controller.signal;
      const list = Array.from(signals);
      for (const signal of list) {
        if (signal && signal.aborted) {
          controller.abort(signal.reason);
          return controller.signal;
        }
      }
      for (const signal of list) {
        if (!signal || typeof signal.addEventListener !== "function") continue;
        signal.addEventListener(
          "abort",
          () => controller.abort(signal.reason),
          { once: true },
        );
      }
      return controller.signal;
    }
  }

  class AbortController {
    constructor() {
      this.signal = new AbortSignal(createId());
    }

    abort(reason) {
      const resolved = reason === undefined ? defaultAbortReason() : reason;
      if (this.signal._aborted) return;
      this.signal._abort(resolved);
      if (notifyAbort) {
        try {
          notifyAbort(this.signal.__paseoAbortId, resolved);
        } catch (error) {
          console.error("Plugin abort notification failed", String(error));
        }
      }
    }
  }

  function controller() {
    const instance = new AbortController();
    return {
      signal: instance.signal,
      abort(reason) {
        instance.abort(reason);
      },
    };
  }
  controller.AbortController = AbortController;
  controller.AbortSignal = AbortSignal;
  return controller;
})
