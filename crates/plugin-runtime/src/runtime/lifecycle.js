// Installed before plugin evaluation. Only the worker retains the dispatcher.
(controller => (server, changed, unsupported) => {
  const hooks = new Map();
  const authenticators = new Map();
  let manager;
  const { parse, stringify } = JSON;
  const clone = value => parse(stringify(value));
  const before = "worktree.create.before";
  const after = "worktree.create.after";
  const open = "agent.open.before";
  const hookNames = new Set([
    "workspace.create.before",
    "workspace.create.after",
    "workspace.archive.before",
    "workspace.archive.after",
    "worktree.create.before",
    "worktree.create.after",
    "agent.create.before",
    "agent.create.after",
    "agent.open.before",
    "agent.close.after",
    "agent.archive.after",
    "agent.turn.before",
    "agent.turn.after",
    "agent.permission.before",
    "agent.permission.after",
    "agent.message.before",
    "terminal.create.before",
    "command.run.before",
    "access.admit.before",
    "access.admit.after",
    "access.session.close.after",
    "access.denied.after",
    "access.policy.before",
    "access.policy.change.after",
    "access.invitation.before",
    "access.invitation.change.after",
    "access.account.change.after",
  ]);
  const beforeHooks = new Set([
    "worktree.create.before",
    "workspace.create.before",
    "agent.create.before",
    "agent.open.before",
    "terminal.create.before",
    "command.run.before",
  ]);
  // Hooks whose handlers decide instead of replacing the input.
  const decisionHooks = {
    "agent.permission.before": ["passthrough", "allow", "deny"],
    "agent.message.before": ["allow", "deny"],
    "access.policy.before": ["allow", "deny"],
    "access.invitation.before": ["allow", "deny"],
  };
  // What a handler leaves out stays as it was. The first handler that selects a wrap owns it, so
  // a later one cannot silently drop a sandbox.
  function keepOmitted(name, previous, next) {
    if (name === "workspace.create.before" || name === "agent.create.before") {
      if (next.metadata === undefined && previous.metadata !== undefined)
        next.metadata = previous.metadata;
    } else if (previous.wrap !== undefined &&
               (name === "terminal.create.before" || name === "command.run.before")) {
      if (next.wrap === undefined) next.wrap = previous.wrap;
      else if (stringify(next.wrap) !== stringify(previous.wrap))
        throw new Error(name + " hooks cannot change a wrap an earlier hook selected");
    }
    return next;
  }
  function parseDecision(name, raw) {
    const { type, message, ...rest } = Object(raw);
    if (!decisionHooks[name].includes(type) || Object.keys(rest).length ||
        (message !== undefined &&
          (type !== "deny" || typeof message !== "string" || message.length > 400)))
      throw new Error("Invalid " + name + " decision");
    return { type, message };
  }
  // The daemon only reads ISO 8601 times; plugins may use whatever `Date.parse` takes. It refuses
  // the ones that are left.
  function isoExpiry(decision) {
    const at = typeof decision.expiresAt === "string" ? Date.parse(decision.expiresAt) : NaN;
    return Number.isNaN(at) ? decision : { ...decision, expiresAt: new Date(at).toISOString() };
  }
  // What both scopes reach. The daemon resolves the paths, so here they only compare as they are.
  function commonScope(own, next) {
    const within = (root, path) => path === root || path.startsWith(root.replace(/\/?$/, "/"));
    const common = {
      projectIds: (a, b) => a.filter((id) => b.includes(id)),
      workspaceIds: (a, b) => a.filter((id) => b.includes(id)),
      pathPrefixes: (a, b) => [
        ...a.filter((path) => b.some((root) => within(root, path))),
        ...b.filter((path) => a.some((root) => root !== path && within(root, path))),
      ],
    };
    const scope = { ...own, ...next };
    for (const [name, both] of Object.entries(common))
      if (own?.[name] && next[name]) scope[name] = both(own[name], next[name]);
    return scope;
  }
  // What the next `access.admit.before` handler of a plugin sees once one allowed `limits`. The
  // daemon checks every decision and combines them.
  function nextAdmission(request, limits) {
    const { permissions, scope, expiresAt, sessionMetadata } = limits;
    const next = { ...request };
    if (permissions !== undefined)
      next.permissions = request.permissions.filter((own) => permissions.includes(own));
    if (scope !== undefined) next.scope = commonScope(request.scope, scope);
    if (expiresAt !== undefined &&
        !(Date.parse(request.expiresAt) <= Date.parse(expiresAt))) next.expiresAt = expiresAt;
    if (sessionMetadata !== undefined)
      next.sessionMetadata = { ...request.sessionMetadata, ...sessionMetadata };
    return next;
  }
  function archiveWarnings(result) {
    if (result === undefined) return [];
    const invalid = issue =>
      new Error("workspace.archive.before returned an invalid result (" + issue + ")");
    if (!Array.isArray(result?.warnings)) throw invalid("warnings: Expected array");
    return result.warnings.map((warning, index) => {
      const { message, code } = Object(warning);
      if (typeof message !== "string" || !message.trim())
        throw invalid("warnings." + index + ".message: Expected a message");
      if (code !== undefined && typeof code !== "string")
        throw invalid("warnings." + index + ".code: Expected string");
      return { message, code };
    });
  }
  const legacyEvents = {
    "workspace.created": "workspace.create.after",
    "workspace.archived": "workspace.archive.after",
    "agent.created": "agent.create.after",
    "agent.closed": "agent.close.after",
    "agent.archived": "agent.archive.after",
    "agent.turn_started": "agent.turn.before",
    "agent.turn_ended": "agent.turn.after",
    "agent.permission_requested": "agent.permission.before",
    "agent.permission_resolved": "agent.permission.after",
  };
  const legacyRequests = {
    "workspace.create": "workspace.create.before",
    "agent.create": "agent.create.before",
    "agent.session_open": "agent.open.before",
  };
  const agentTools = new Map();
  function publish() {
    changed([...hooks.keys()], !!manager,
            !!manager?.remove, !!manager?.restore, [...authenticators.keys()].sort());
  }
  function registerHook(name, handler) {
    if (!hookNames.has(name)) throw new Error("Unknown lifecycle hook: " + name);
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
  }
  server.addHook = registerHook;
  server.on = (name, handler) => {
    if (!Object.hasOwn(legacyEvents, name)) throw new Error("Unknown lifecycle event: " + name);
    return registerHook(legacyEvents[name], handler);
  };
  server.before = (name, handler) => {
    if (!Object.hasOwn(legacyRequests, name)) throw new Error("Unknown before hook: " + name);
    if (typeof handler !== "function") throw new Error("Invalid plugin hook handler");
    return registerHook(legacyRequests[name], async (input, context) => {
      const result = await handler(input, context);
      if (result === undefined) return undefined;
      return result.request ?? result;
    });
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
  server.registerAccessAuthenticator = value => {
    const id = typeof value?.id === "string" ? value.id.trim() : "";
    if (!id || typeof value.authenticate !== "function")
      throw new Error("Access authenticator must define an id and authenticate()");
    if (authenticators.has(id)) throw new Error("Duplicate access authenticator: " + id);
    authenticators.set(id, value);
    publish();
    return () => {
      if (authenticators.get(id) !== value) return;
      authenticators.delete(id);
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

  // What an agent.open.before handler may change. What it leaves out stays as it was, and the first
  // handler that selects a wrap owns it, so a later one cannot silently drop a sandbox.
  function nextOpen(previous, result) {
    const hook = "agent.open.before";
    const changeable = ["env", "tools", "mcpServers", "appendSystemPrompt", "wrap"];
    const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
    const strings = (value) => Array.isArray(value) && value.every((item) => typeof item === "string");
    const same = (a, b) => {
      if (a === b) return true;
      if (!a || !b || typeof a !== "object" || typeof b !== "object") return false;
      if (Array.isArray(a) !== Array.isArray(b)) return false;
      const keys = (value) => Object.keys(value).filter((key) => value[key] !== undefined);
      return keys(a).length === keys(b).length && keys(a).every((key) => same(a[key], b[key]));
    };
    if (!record(result)) throw new Error("Invalid " + hook + " request");
    const { env, tools, mcpServers, appendSystemPrompt, wrap } = result;
    const valid = {
      env: record(env) && strings(Object.values(env)),
      tools: Array.isArray(tools),
      mcpServers: record(mcpServers) && Object.values(mcpServers).every(record),
      appendSystemPrompt: appendSystemPrompt === undefined || strings(appendSystemPrompt),
      wrap: wrap === undefined || (strings(wrap) && wrap.length > 0),
    };
    const invalid = changeable.find((field) => !valid[field]);
    if (invalid) throw new Error("Invalid " + hook + " request (" + invalid + ")");
    for (const field of Object.keys(previous)) {
      if (changeable.includes(field)) continue;
      if (result[field] === undefined && ["background", "metadata", "capabilities"].includes(field)) continue;
      if (!same(previous[field], result[field]))
        throw new Error(
          hook + " hooks can only change env, tools, mcpServers, appendSystemPrompt, and wrap");
    }
    if (previous.wrap !== undefined && wrap !== undefined && !same(previous.wrap, wrap))
      throw new Error(hook + " hooks cannot change a wrap an earlier hook selected");
    return {
      ...previous,
      env,
      tools,
      mcpServers,
      appendSystemPrompt: appendSystemPrompt ?? previous.appendSystemPrompt,
      wrap: previous.wrap ?? wrap,
    };
  }

  async function openAgent(input, context) {
    let request = { ...input, env: input.env ?? {}, mcpServers: {}, tools: [] };
    for (const handler of hooks.get(open) ?? []) {
      context.signal.throwIfAborted();
      // Clone the wire fields independently so executable tools survive the chain.
      const { tools, ...fields } = request;
      const result = await handler({ request: { ...clone(fields), tools: [...tools] } }, context);
      if (result === undefined) continue;
      request = nextOpen(request, result);
    }
    context.signal.throwIfAborted();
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
    const { env, mcpServers, appendSystemPrompt, wrap } = request;
    return clone({ tools, env, mcpServers, appendSystemPrompt, wrap });
  }

  async function callAgentTool({ agent, name, input }, { paseo, signal, account, origin }) {
    try {
      const tool = agentTools.get(agent.id)?.get(name);
      if (!tool) throw new Error("Agent tool not attached: " + name);
      const parsed = await tool.input.parseAsync(input);
      signal.throwIfAborted();
      const result = await tool.execute(parsed, { agent, paseo, signal, account, origin });
      signal.throwIfAborted();
      const { text, structuredContent, isError } = result;
      return { text, structuredContent, isError };
    } catch (error) {
      return { isError: true, text: error instanceof Error ? error.message : String(error) };
    }
  }

  // Upstream `checkArchive`. Checks only add warnings, so they run together. One failure
  // fails them all and stops the others.
  async function checkArchive(input, context) {
    const failed = controller();
    const { signal } = context;
    const cancel = () => failed.abort(signal.reason);
    if (signal.aborted) cancel();
    signal.addEventListener("abort", cancel);
    const results = await Promise.allSettled(
      [...(hooks.get("workspace.archive.before") ?? [])].map(async handler => {
        try {
          return archiveWarnings(await handler(clone(input), { ...context, signal: failed.signal }));
        } catch (error) {
          failed.abort(error);
          throw error;
        }
      }));
    signal.removeEventListener("abort", cancel);
    if (results.some(result => result.status === "rejected")) throw failed.signal.reason;
    return { warnings: results.flatMap(result => result.value) };
  }

  async function authenticate({ authenticatorId, connection }, { paseo, signal }) {
    const authenticator = authenticators.get(authenticatorId);
    if (!authenticator) throw new Error("Unknown access authenticator: " + authenticatorId);
    return clone(isoExpiry(await authenticator.authenticate(clone(connection), { paseo, signal })));
  }

  async function invoke(input, context, name, signal) {
    switch (name) {
      case "access.authenticate": return authenticate(input, context);
      case open: return openAgent(input, context);
      case "tool.call": return callAgentTool(input, context);
      case "worktree.create": return manager?.create(input, context);
      case "worktree.remove": return manager?.remove?.(input, context);
      case "worktree.restore": return manager?.restore?.(input, context);
    }
    if (!hookNames.has(name)) return unsupported();
    if (name === "workspace.archive.before") return checkArchive(input, context);
    if (name === "access.admit.before") {
      let { request } = input;
      const decisions = [];
      for (const handler of hooks.get(name) ?? []) {
        signal.throwIfAborted();
        const raw = await handler({ request: clone(request) }, context);
        if (raw === undefined || raw === null) continue;
        decisions.push(isoExpiry(raw));
        if (raw.type !== "allow") break;
        request = nextAdmission(request, raw);
      }
      return clone(decisions);
    }
    if (Object.hasOwn(decisionHooks, name)) {
      const decisions = [];
      for (const handler of hooks.get(name) ?? []) {
        signal.throwIfAborted();
        const raw = await handler(clone(input), context);
        if (raw !== undefined && raw !== null) decisions.push(parseDecision(name, raw));
      }
      return decisions;
    }
    let replacement;
    for (const handler of hooks.get(name) ?? []) {
      signal.throwIfAborted();
      if (beforeHooks.has(name)) {
        const result = await handler({ request: clone(input) }, context);
        if (result === undefined) continue;
        if (result === null || typeof result !== "object" || Array.isArray(result))
          throw new Error("Invalid " + name + " request");
        const next = keepOmitted(name, input, clone(result));
        if (name === before) {
          // Keep read-only fields intact between handlers of this same plugin.
          // The daemon also validates the complete replacement on receipt.
          if (input.repoRoot !== next.repoRoot || input.sourceCheckout !== next.sourceCheckout)
            throw new Error("worktree.create.before hooks cannot change repoRoot or sourceCheckout");
          if (next.kind === "branch-off") {
            const start = input.kind === "branch-off" ? input.startPoint : undefined;
            if (next.startPoint !== undefined && next.startPoint !== start)
              throw new Error("worktree.create.before hooks cannot change startPoint");
            if (start !== undefined) next.startPoint = start;
          }
        }
        input = replacement = next;
      } else {
        await handler(clone(input), context);
      }
    }
    return replacement;
  }
})
