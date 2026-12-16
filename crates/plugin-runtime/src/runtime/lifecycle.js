// Installed before plugin evaluation. Only the worker retains the dispatcher.
(controller => (server, changed, unsupported) => {
  const hooks = new Map();
  let manager;
  const { parse, stringify } = JSON;
  const clone = value => parse(stringify(value));
  const before = "worktree.create.before";
  const after = "worktree.create.after";
  function publish() {
    changed(hooks.has(before), hooks.has(after), !!manager,
            !!manager?.remove, !!manager?.restore);
  }
  server.addHook = (name, handler) => {
    if (name !== before && name !== after) return unsupported();
    if (typeof handler !== "function") throw new Error("Invalid plugin hook handler");
    const handlers = hooks.get(name) ?? new Set();
    handlers.add(handler);
    hooks.set(name, handlers);
    publish();
    return () => {
      if (!handlers.delete(handler)) return;
      if (!handlers.size) hooks.delete(name);
      publish();
    };
  };
  server.registerWorktreeManager = value => {
    if (typeof value?.create !== "function")
      throw new Error("Plugin worktree manager must implement create()");
    for (const method of ["remove", "restore"]) {
      if (value[method] !== undefined && typeof value[method] !== "function")
        throw new Error("Invalid " + method + " callback for plugin worktree manager");
    }
    if (manager) throw new Error("Plugin already registered a worktree manager");
    manager = value;
    publish();
    return () => {
      if (manager !== value) return;
      manager = undefined;
      publish();
    };
  };
  const pending = new Map();
  return async (input, context, name, id) => {
    if (name === undefined) {
      pending.get(id)?.(input);
      pending.delete(id);
      return;
    }
    const { signal, abort } = controller();
    context.signal = signal;
    const hook = name === before || name === after;
    pending.set(id, stopping => abort(hook ? undefined :
      new Error(stopping ? "Plugin is stopping" : "Worktree request canceled")));
    try {
      return await invoke(input, context, name, signal);
    } finally {
      pending.delete(id);
    }
  };

  async function invoke(input, context, name, signal) {
    switch (name) {
      case "worktree.create": return manager?.create(input, context);
      case "worktree.remove": return manager?.remove?.(input, context);
      case "worktree.restore": return manager?.restore?.(input, context);
    }
    if (name !== before && name !== after) return unsupported();
    let replacement;
    for (const handler of hooks.get(name) ?? []) {
      signal.throwIfAborted();
      if (name === before) {
        const result = await handler({ request: clone(input) }, context);
        if (result === undefined) continue;
        // Null would otherwise cross the lifecycle transport as a decline.
        if (result === null || typeof result !== "object" || Array.isArray(result))
          throw new Error("Invalid worktree.create.before request");
        // Keep read-only fields intact between handlers of this same plugin.
        // The daemon also validates the complete replacement on receipt.
        const next = clone(result);
        if (input.repoRoot !== next.repoRoot || input.sourceCheckout !== next.sourceCheckout)
          throw new Error("worktree.create.before hooks cannot change repoRoot or sourceCheckout");
        if (next.kind === "branch-off") {
          const start = input.kind === "branch-off" ? input.startPoint : undefined;
          if (next.startPoint !== undefined && next.startPoint !== start)
            throw new Error("worktree.create.before hooks cannot change startPoint");
          if (start !== undefined) next.startPoint = start;
        }
        input = replacement = next;
      } else {
        await handler(clone(input), context);
      }
    }
    return replacement;
  }
})
