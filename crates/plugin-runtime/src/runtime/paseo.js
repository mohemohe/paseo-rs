((agentsRef, request) => {
  const UNSUPPORTED = " is not supported by the paseo-rs plugin runtime";
  function rejected(name) {
    return () => Promise.reject(new Error(name + UNSUPPORTED));
  }
  function unsupported(name) {
    return () => {
      throw new Error(name + UNSUPPORTED);
    };
  }
  function optionsObject(options) {
    if (options === undefined || options === null) return {};
    if (typeof options !== "object" || Array.isArray(options))
      throw new Error("Expected an options object");
    return options;
  }
  function compact(object) {
    const output = {};
    for (const key of Object.keys(object)) {
      const value = object[key];
      if (value !== undefined && value !== null) output[key] = value;
    }
    return output;
  }
  function wireOptions(options) {
    const { signal, timeout, ...rest } = optionsObject(options);
    return compact(rest);
  }
  function hasSubscription(options) {
    return options.subscribe !== undefined && options.subscribe !== null;
  }
  function requestIdOption(options) {
    return options.requestId !== undefined && options.requestId !== null
      ? { requestId: options.requestId }
      : {};
  }
  function parseProviderModel(selection) {
    if (typeof selection !== "string")
      throw new Error('Expected config.provider in "provider/model" format');
    const separator = selection.indexOf("/");
    if (separator <= 0 || separator === selection.length - 1)
      throw new Error('Expected config.provider in "provider/model" format');
    return {
      provider: selection.slice(0, separator),
      model: selection.slice(separator + 1),
    };
  }
  const PARENT_AGENT_ID_LABEL = "paseo.parent-agent-id";
  const PARENT_SERVER_ID_LABEL = "paseo.parent-server-id";
  function parentAddressLabels(parent) {
    return {
      [PARENT_AGENT_ID_LABEL]: parent.agentId,
      [PARENT_SERVER_ID_LABEL]: parent.serverId,
    };
  }
  function encodeParent(parent, serverId) {
    if (typeof parent === "string") return { callerAgentId: parent };
    const address = "address" in parent ? parent.address : parent;
    if (!serverId) throw new Error("Connect to a host before creating a child");
    return address.serverId === serverId
      ? { callerAgentId: address.agentId, labels: parentAddressLabels(address) }
      : { labels: parentAddressLabels(address) };
  }
  let serverIdPromise = null;
  function currentServerId() {
    if (!serverIdPromise) {
      serverIdPromise = request("hosts.list", {}).then((result) => {
        const serverId = result?.directory?.self?.serverId;
        return typeof serverId === "string" ? serverId : null;
      });
      serverIdPromise.catch(() => {
        serverIdPromise = null;
      });
    }
    return serverIdPromise;
  }
  async function resolveParentAddress(parent) {
    if (typeof parent === "string") return parent;
    if (parent && typeof parent === "object") {
      if ("address" in parent) return parent;
      if (typeof parent.id === "string")
        return { serverId: await currentServerId(), agentId: parent.id };
    }
    return parent;
  }
  async function toDaemonAgentCreateOptions(agent, source) {
    const { config, cwd, parent, prompt, title, ...requestOptions } = agent;
    const {
      provider: providerModel,
      options: ownOptions,
      featureValues,
      ...runtimeConfig
    } = config || {};
    const parsed = parseProviderModel(providerModel);
    const providerOptions = featureValues
      ? { ...featureValues, ...(ownOptions || {}) }
      : ownOptions;
    let resolvedCwd = cwd;
    if (resolvedCwd === undefined || resolvedCwd === null)
      resolvedCwd = runtimeConfig.cwd;
    if (resolvedCwd === undefined || resolvedCwd === null) {
      if (source && source.kind === "directory") resolvedCwd = source.path;
      else if (source && source.kind === "worktree" && source.cwd)
        resolvedCwd = source.cwd;
    }
    let relationship = {};
    if (parent) {
      const resolvedParent = await resolveParentAddress(parent);
      const serverId =
        typeof resolvedParent === "string"
          ? undefined
          : resolvedParent && typeof resolvedParent === "object"
            ? await currentServerId()
            : undefined;
      relationship = encodeParent(resolvedParent, serverId);
    }
    return {
      ...requestOptions,
      config: {
        ...runtimeConfig,
        provider: parsed.provider,
        model: parsed.model,
        ...(resolvedCwd !== undefined && resolvedCwd !== null
          ? { cwd: resolvedCwd }
          : {}),
        ...(title !== undefined ? { title } : {}),
        ...(providerOptions !== undefined ? { providerOptions } : {}),
      },
      ...(parent
        ? {
            ...relationship,
            labels: { ...requestOptions.labels, ...relationship.labels },
          }
        : {}),
      ...(prompt !== undefined ? { initialPrompt: prompt } : {}),
    };
  }
  function withRequestTimeout(promise, timeout, requestType) {
    const limit = timeout === undefined || timeout === null ? 60000 : timeout;
    if (typeof limit !== "number" || !Number.isFinite(limit)) return promise;
    return new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        reject(new Error(`No response to ${requestType} after ${limit}ms`));
      }, Math.max(0, limit));
      promise.then(
        (value) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve(value);
        },
        (error) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          reject(error);
        },
      );
    });
  }

  const agents = {
    ref: (agent) => agentsRef(agent),
    async list(options) {
      const raw = optionsObject(options);
      const opts = wireOptions(raw);
      if (hasSubscription(opts))
        throw new Error("agents.list subscriptions" + UNSUPPORTED);
      delete opts.subscribe;
      return withRequestTimeout(
        request("agents.list", opts),
        raw.timeout,
        "fetch_agents_request",
      );
    },
    create: rejected("agents.create"),
    subscribe: unsupported("agents.subscribe"),
  };

  function createWorkspaceHandle(input) {
    let id;
    let current;
    if (typeof input === "string") {
      id = input;
      current = null;
    } else if (input && typeof input === "object") {
      id = input.id;
      current =
        "workspaceDirectory" in input || "projectId" in input || "name" in input
          ? input
          : null;
    } else {
      id = input;
      current = null;
    }
    if (typeof id !== "string") throw new Error("Expected a workspace id");
    return {
      id,
      get projectId() {
        return current?.projectId ?? null;
      },
      get directory() {
        return current?.workspaceDirectory ?? null;
      },
      get name() {
        return current?.name ?? null;
      },
      get status() {
        return current?.status ?? null;
      },
      get metadata() {
        return current?.metadata ?? null;
      },
      current() {
        return current;
      },
      async refresh(options) {
        const opts = optionsObject(options);
        current = await request(
          "workspaces.find",
          compact({ workspaceId: id, ...requestIdOption(opts) }),
        );
        return current;
      },
      setTitle: rejected("workspaces.setTitle"),
      setMetadata: rejected("workspaces.setMetadata"),
      setPinned: rejected("workspaces.setPinned"),
      setLabel: rejected("workspaces.setLabel"),
      setBaseBranch: rejected("workspaces.setBaseBranch"),
      archive: rejected("workspaces.archive"),
      subscribe: unsupported("workspaces.subscribe"),
      agents: {
        create: rejected("workspaces.agents.create"),
      },
    };
  }

  const workspaces = {
    async list(options) {
      const opts = wireOptions(options);
      if (hasSubscription(opts))
        throw new Error("workspaces.list subscriptions" + UNSUPPORTED);
      delete opts.subscribe;
      return request("workspaces.list", opts);
    },
    ref(workspace) {
      return createWorkspaceHandle(workspace);
    },
    async open() {
      throw new Error("workspaces.open" + UNSUPPORTED);
    },
    async create(options) {
      const opts = optionsObject(options);
      if (opts.onEvent !== undefined && opts.onEvent !== null)
        throw new Error("workspaces.create onEvent" + UNSUPPORTED);
      const payload = wireOptions(opts);
      if (opts.agent) {
        payload.agent = await toDaemonAgentCreateOptions(opts.agent, opts.source);
      }
      const result = await request("workspaces.create", payload);
      if (!result || result.error || !result.workspace)
        throw new Error(
          (result && result.error) || "The daemon did not create a workspace",
        );
      return createWorkspaceHandle(result.workspace);
    },
    async archive() {
      throw new Error("workspaces.archive" + UNSUPPORTED);
    },
    subscribe: unsupported("workspaces.subscribe"),
  };

  const projects = {
    async list(options) {
      const opts =
        typeof options === "string"
          ? { requestId: options }
          : wireOptions(options);
      return request("projects.list", opts);
    },
    subscribe: unsupported("projects.subscribe"),
  };

  const providers = {
    async listModels(provider, options) {
      const opts = optionsObject(options);
      return request(
        "providers.listModels",
        compact({ provider, ...wireOptions(opts) }),
      );
    },
    async listModes(provider, options) {
      const opts = optionsObject(options);
      return request(
        "providers.listModes",
        compact({ provider, ...wireOptions(opts) }),
      );
    },
    async listControls(draftConfig, options) {
      const opts = optionsObject(options);
      const { provider: providerModel, ...rest } = draftConfig || {};
      const { provider, model } = parseProviderModel(providerModel);
      return request(
        "providers.listControls",
        compact({
          draftConfig: { ...rest, provider, model },
          ...requestIdOption(opts),
        }),
      );
    },
    async listFeatures(draftConfig, options) {
      const opts = optionsObject(options);
      const { provider: providerModel, ...rest } = draftConfig || {};
      const { provider, model } = parseProviderModel(providerModel);
      return request(
        "providers.listFeatures",
        compact({
          draftConfig: { ...rest, provider, model },
          ...requestIdOption(opts),
        }),
      );
    },
    async listAvailable(options) {
      const opts = optionsObject(options);
      return request("providers.listAvailable", compact(requestIdOption(opts)));
    },
    async snapshot(options) {
      const opts = optionsObject(options);
      return request("providers.snapshot", wireOptions(opts));
    },
    async waitForReady(options) {
      const opts = optionsObject(options);
      const { timeoutMs = 60000, ...snapshotOptions } = opts;
      const started = Date.now();
      let latestEntries = [];
      const timeoutError = () => {
        const loading = latestEntries.filter(
          (entry) => entry && entry.status === "loading",
        );
        const names = loading.map((entry) => entry.provider).join(", ");
        return new Error(
          names
            ? `Timed out waiting for providers: ${names}`
            : "Timed out waiting for provider discovery",
        );
      };
      for (;;) {
        const remaining = timeoutMs - (Date.now() - started);
        if (remaining <= 0) throw timeoutError();
        let timer;
        let timedOut = false;
        const deadline = new Promise((_, reject) => {
          timer = setTimeout(() => {
            timedOut = true;
            reject(timeoutError());
          }, remaining);
        });
        let snapshot;
        try {
          snapshot = await Promise.race([
            providers.snapshot(snapshotOptions),
            deadline,
          ]);
        } catch (error) {
          throw timedOut ? timeoutError() : error;
        } finally {
          clearTimeout(timer);
        }
        if (Date.now() - started >= timeoutMs) throw timeoutError();
        const entries = Array.isArray(snapshot.entries) ? snapshot.entries : [];
        latestEntries = entries;
        const loading = entries.filter(
          (entry) => entry && entry.status === "loading",
        );
        if (!loading.length) return snapshot;
        await new Promise((resolve) =>
          setTimeout(
            resolve,
            Math.min(50, Math.max(0, timeoutMs - (Date.now() - started))),
          ),
        );
      }
    },
    async refresh(options) {
      return request("providers.refresh", wireOptions(options));
    },
    async diagnostic(provider, options) {
      const opts = optionsObject(options);
      return request(
        "providers.diagnostic",
        compact({ provider, ...requestIdOption(opts) }),
      );
    },
    listUsage: rejected("providers.listUsage"),
    subscribe: unsupported("providers.subscribe"),
  };

  const config = {
    async get(requestId) {
      return request(
        "config.get",
        requestId === undefined || requestId === null ? {} : { requestId },
      );
    },
    async patch(patch, requestId) {
      return request(
        "config.patch",
        compact({
          config: patch,
          ...(requestId === undefined || requestId === null
            ? {}
            : { requestId }),
        }),
      );
    },
  };

  const hosts = {
    async list() {
      const result = await request("hosts.list", {});
      return result.directory;
    },
    observe() {
      return Promise.reject(new Error("hosts.observe" + UNSUPPORTED));
    },
    async add(input) {
      const result = await request("hosts.add", { input });
      return result.host;
    },
    async update(registrationId, patch) {
      const result = await request("hosts.update", {
        registrationId,
        patch,
      });
      return result.host;
    },
    async remove(registrationId) {
      await request("hosts.remove", { registrationId });
    },
    async client() {
      throw new Error("hosts.client" + UNSUPPORTED);
    },
  };

  return {
    agents,
    workspaces,
    projects,
    providers,
    config,
    hosts,
    async dispose() {},
    observeEvents: unsupported("observeEvents"),
  };
})
