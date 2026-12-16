// Installed before plugin evaluation. Only the worker retains the dispatcher.
(controller => (server, changed, unsupported) => {
  const hooks = new Map();
  let manager;
  const { parse, stringify } = JSON;
  const clone = value => parse(stringify(value));
  const before = "worktree.create.before";
  const after = "worktree.create.after";
  const open = "agent.open.before";
  const agentTools = new Map();
  function publish() {
    changed(hooks.has(before), hooks.has(after), !!manager,
            !!manager?.remove, !!manager?.restore, hooks.has(open));
  }
  server.addHook = (name, handler) => {
    if (name !== before && name !== after && name !== open) return unsupported();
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
      pending.get(id)?.cancel(input);
      pending.delete(id);
      return;
    }
    if (name === "tools.detach") {
      agentTools.delete(input.agentId);
      for (const call of pending.values()) {
        if (call.agentId === input.agentId) call.cancel(false);
      }
      return;
    }
    const { signal, abort } = controller();
    context.signal = signal;
    const managerCall = name.startsWith("worktree.") && name !== before && name !== after;
    pending.set(id, {
      agentId: name === "tool.call" ? input.agent.id : undefined,
      cancel: stopping => abort(managerCall ?
        new Error(stopping ? "Plugin is stopping" : "Worktree request canceled") : undefined),
    });
    try {
      return await invoke(input, context, name, signal);
    } finally {
      pending.delete(id);
    }
  };

  async function openAgent(input, context) {
    let request = { ...input, env: {}, mcpServers: {}, tools: [] };
    for (const handler of hooks.get(open) ?? []) {
      context.signal.throwIfAborted();
      // Clone the wire fields independently so executable tools survive the chain.
      const { tools, ...fields } = request;
      const result = await handler({ request: { ...clone(fields), tools: [...tools] } }, context);
      if (result === undefined) continue;
      if (!Array.isArray(result?.tools))
        throw new Error("Invalid agent.open.before request");
      request = result;
    }
    context.signal.throwIfAborted();
    // This port applies only tools, ignoring env, mcpServers, appendSystemPrompt and wrap.
    const definitions = new Map();
    const tools = [];
    if (input.purpose !== "history") {
      for (const tool of request.tools) {
        const { name, title, description } = tool;
        if (typeof name !== "string" || !/^[a-z][a-z0-9_]*$/.test(name) || name.length > 64)
          throw new Error("Invalid agent tool name: " + name);
        if (definitions.has(name)) throw new Error("Duplicate agent tool: " + name);
        definitions.set(name, tool);
        tools.push({ name, title, description, inputSchema: tool.input.toJSONSchema() });
      }
    }
    agentTools.set(input.agentId, definitions);
    return { tools };
  }

  async function callAgentTool({ agent, name, input }, { paseo, signal }) {
    try {
      const tool = agentTools.get(agent.id)?.get(name);
      if (!tool) throw new Error("Agent tool not attached: " + name);
      const parsed = await tool.input.parseAsync(input);
      signal.throwIfAborted();
      const result = await tool.execute(parsed, { agent, paseo, signal });
      signal.throwIfAborted();
      const { text, structuredContent, isError } = result;
      return { text, structuredContent, isError };
    } catch (error) {
      return { isError: true, text: error instanceof Error ? error.message : String(error) };
    }
  }

  async function invoke(input, context, name, signal) {
    switch (name) {
      case open: return openAgent(input, context);
      case "tool.call": return callAgentTool(input, context);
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
