((agentsRef, request, subscribePaseo, releasePaseo) => {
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
  async function toDaemonAgentCreateOptions(agent, source, placement) {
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
    let resolvedCwd = placement?.cwd !== undefined ? placement.cwd : cwd;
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
      ...(placement && placement.workspaceId
        ? { workspaceId: placement.workspaceId }
        : {}),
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

  const handles = new Set();
  const agentListeners = new Set();
  const workspaceListeners = new Set();
  let lifetimeAborted = false;
  let disposal = null;

  function assertActive() {
    if (lifetimeAborted) throw new Error("Paseo API is disposed");
  }

  function own(handle) {
    assertActive();
    handles.add(handle);
    const release = handle.release;
    handle.release = async () => {
      try {
        return await release();
      } finally {
        handles.delete(handle);
      }
    };
    return handle;
  }

  function ownWithSignal(handle, signal) {
    const owned = own(handle);
    if (!signal) return owned;
    const abort = () => {
      void owned
        .release()
        .catch((error) =>
          console.error("Event subscription cleanup failed", String(error)),
        );
    };
    if (signal.aborted) {
      abort();
      return owned;
    }
    if (typeof signal.addEventListener === "function") {
      signal.addEventListener("abort", abort, { once: true });
      const release = owned.release;
      owned.release = async () => {
        if (typeof signal.removeEventListener === "function")
          signal.removeEventListener("abort", abort);
        return release();
      };
    }
    return owned;
  }

  function listenAgents(handler) {
    assertActive();
    agentListeners.add(handler);
    return () => {
      agentListeners.delete(handler);
    };
  }

  function listenWorkspaces(handler) {
    assertActive();
    workspaceListeners.add(handler);
    return () => {
      workspaceListeners.delete(handler);
    };
  }

  function observeSubscription(method, payload, transformSnapshot) {
    assertActive();
    let nativeId = null;
    let hostSubscriptionId = null;
    let snapshot;
    let disposed = false;
    let overflow = false;
    let teardown = null;
    const observers = new Set();
    const buffered = [];
    let resolveReady;
    let rejectReady;
    const ready = new Promise((resolve, reject) => {
      resolveReady = resolve;
      rejectReady = reject;
    });
    ready.catch(() => {});

    const deliverSnapshot = (observer) => {
      try {
        if (typeof observer.snapshot === "function") observer.snapshot(snapshot);
      } catch (error) {
        console.error("Paseo API subscription listener failed", String(error));
      }
    };
    const deliverUpdate = (observer, update) => {
      try {
        if (typeof observer.update === "function") observer.update(update);
      } catch (error) {
        console.error("Paseo API subscription listener failed", String(error));
      }
    };
    const deliverError = (observer, error) => {
      try {
        if (typeof observer.error === "function") observer.error(error);
      } catch (failure) {
        console.error("Paseo API subscription listener failed", String(failure));
      }
    };

    const emit = (message) => {
      if (disposed) return;
      if (snapshot !== undefined && message && message.payload === snapshot)
        return;
      if (buffered.length < 128 && !overflow) buffered.push(message);
      else {
        buffered.length = 0;
        overflow = true;
      }
      for (const observer of observers) deliverUpdate(observer, message);
    };

    const closed = (error) => {
      if (disposed) return;
      disposed = true;
      const reason =
        error instanceof Error
          ? error
          : new Error(
              typeof error === "string" && error ? error : "Subscription closed",
            );
      if (snapshot === undefined) rejectReady(reason);
      for (const observer of observers) deliverError(observer, reason);
    };

    const failSetup = (error) => {
      if (disposed) return;
      disposed = true;
      const reason = error instanceof Error ? error : new Error(String(error));
      rejectReady(reason);
      for (const observer of observers) deliverError(observer, reason);
      if (nativeId !== null) {
        try {
          releasePaseo(nativeId);
        } catch (failure) {
          console.error("Event subscription cleanup failed", String(failure));
        }
      }
    };

    const handle = {
      get subscriptionId() {
        return hostSubscriptionId;
      },
      ready,
      subscribe(observer) {
        if (disposed) throw new Error("Subscription released");
        observers.add(observer);
        if (snapshot !== undefined) {
          deliverSnapshot(observer);
          const pending = buffered.splice(0);
          for (const update of pending) deliverUpdate(observer, update);
          overflow = false;
        }
        return () => {
          observers.delete(observer);
        };
      },
      release() {
        if (teardown) return teardown;
        disposed = true;
        observers.clear();
        buffered.length = 0;
        if (snapshot !== undefined) resolveReady(snapshot);
        else rejectReady(new Error("Subscription released"));
        hostSubscriptionId = null;
        if (nativeId !== null) {
          try {
            releasePaseo(nativeId);
          } catch (error) {
            console.error("Event subscription cleanup failed", String(error));
          }
        }
        teardown = Promise.resolve();
        handles.delete(handle);
        return teardown;
      },
    };

    try {
      const started = subscribePaseo(method, payload || {}, emit, closed);
      nativeId = started.id;
      started.promise.then(
        (value) => {
          if (disposed) return;
          if (
            !value ||
            typeof value.subscriptionId !== "string" ||
            !value.subscriptionId
          ) {
            failSetup(new Error("The host omitted its subscription ID"));
            return;
          }
          hostSubscriptionId = value.subscriptionId;
          snapshot = transformSnapshot ? transformSnapshot(value) : value;
          resolveReady(snapshot);
          for (const observer of observers) deliverSnapshot(observer);
          const pending = buffered.splice(0);
          if (!overflow) {
            for (const update of pending)
              for (const observer of observers) deliverUpdate(observer, update);
          }
          overflow = false;
        },
        (error) => {
          failSetup(error);
        },
      );
    } catch (error) {
      failSetup(error);
    }
    return handle;
  }

  function subscribeEvent(event, update) {
    const observation = observeEvents([event]);
    observation.subscribe({ snapshot: () => {}, update });
    return () => {
      void observation
        .release()
        .catch((error) =>
          console.error("Event subscription cleanup failed", String(error)),
        );
    };
  }

  async function createAgent(options, placement) {
    const opts = optionsObject(options);
    if (opts.onEvent !== undefined && opts.onEvent !== null)
      throw new Error("agents.create onEvent" + UNSUPPORTED);
    const payload = await toDaemonAgentCreateOptions(opts, undefined, placement);
    const result = await request("agents.create", payload);
    if (!result || result.error || !result.agent)
      throw new Error((result && result.error) || "Agent creation failed");
    return agentsRef(result.agent);
  }

  const agents = {
    ref: (agent) => agentsRef(agent),
    async list(options) {
      const raw = optionsObject(options);
      const opts = wireOptions(raw);
      if (opts.subscribe) {
        if (
          typeof opts.subscribe === "object" &&
          opts.subscribe !== null &&
          opts.subscribe.subscriptionId !== undefined
        )
          throw new Error("Subscription IDs are assigned by the host");
        const subscription = ownWithSignal(
          observeSubscription("agents.list", opts),
          raw.signal,
        );
        subscription.subscribe({
          snapshot: () => {},
          update: (message) => {
            if (message && message.type === "agent_update") {
              for (const listener of agentListeners) {
                try {
                  listener(message.payload);
                } catch (error) {
                  console.error("Agent listener failed", String(error));
                }
              }
            }
          },
        });
        return { ...(await subscription.ready), subscription };
      }
      delete opts.subscribe;
      return withRequestTimeout(
        request("agents.list", opts),
        raw.timeout,
        "fetch_agents_request",
      );
    },
    create: (options) => createAgent(options),
    subscribe: (handler) => listenAgents(handler),
  };

  function workspaceLabelKey(name) {
    if (typeof name !== "string") throw new Error("Expected a label name");
    return name.replace(/\s+/g, " ").trim().toLowerCase();
  }

  function archiveWorkspace(workspaceId, requestId) {
    return request(
      "workspaces.archive",
      compact({
        workspaceId,
        ...requestIdOption({ requestId }),
      }),
    );
  }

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
    const refresh = async (options) => {
      const opts = optionsObject(options);
      current = await request(
        "workspaces.find",
        compact({ workspaceId: id, ...requestIdOption(opts) }),
      );
      return current;
    };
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
      refresh,
      async setTitle(title, requestId) {
        const payload = await request("workspaces.setTitle", {
          workspaceId: id,
          title,
          ...requestIdOption({ requestId }),
        });
        if (!payload.accepted)
          throw new Error(payload.error ?? "setWorkspaceTitle rejected");
        return { title: payload.title };
      },
      async setMetadata(patch) {
        const payload = await request("workspaces.setMetadata", {
          workspaceId: id,
          patch,
        });
        if (!payload.accepted || !payload.metadata)
          throw new Error(payload.error ?? "setWorkspaceMetadata rejected");
        const metadata = payload.metadata;
        if (current) current = { ...current, metadata };
      },
      async setPinned(pinned) {
        const payload = await request("workspaces.setPinned", {
          workspaceId: id,
          pinned,
        });
        if (!payload.accepted)
          throw new Error(payload.error ?? "setWorkspacePinned rejected");
        return { pinnedAt: payload.pinnedAt };
      },
      async setLabel(name, options) {
        const opts = optionsObject(options);
        const catalog = await request("workspaces.listLabels", {});
        const key = workspaceLabelKey(name);
        const labels = Array.isArray(catalog.labels) ? catalog.labels : [];
        const existing = labels.find(
          (label) => workspaceLabelKey(label.name) === key,
        );
        const label = existing ?? { name, color: "violet" };
        const result = await request("workspaces.setLabel", {
          workspaceId: id,
          label,
          assigned: opts.assigned,
        });
        return { labels: result.workspaceLabels };
      },
      async setBaseBranch(options) {
        const opts = optionsObject(options);
        const payload = await request("workspaces.setBaseBranch", {
          workspaceId: id,
          baseRef: opts.baseRef,
          ...requestIdOption(opts),
        });
        if (!payload.accepted)
          throw new Error(
            payload.error ?? "Changing the workspace base branch failed",
          );
        return { baseRef: payload.baseRef };
      },
      async archive(requestId) {
        const result = await archiveWorkspace(id, requestId);
        if (current) current = { ...current, archivingAt: result.archivedAt };
        return result;
      },
      subscribe(handler) {
        return listenWorkspaces((update) => {
          if (
            update &&
            update.kind === "upsert" &&
            update.workspace &&
            update.workspace.id === id
          ) {
            current = update.workspace;
            handler(update);
          }
          if (update && update.kind === "remove" && update.id === id) {
            handler(update);
          }
        });
      },
      agents: {
        async create(options) {
          const snapshot = current ?? (await refresh());
          if (!snapshot || !snapshot.workspaceDirectory)
            throw new Error(`Workspace ${id} has no available directory`);
          return createAgent(
            { ...options, cwd: snapshot.workspaceDirectory },
            { workspaceId: id, cwd: snapshot.workspaceDirectory },
          );
        },
      },
    };
  }

  const workspaces = {
    async list(options) {
      const raw = optionsObject(options);
      const opts = wireOptions(raw);
      if (opts.subscribe) {
        if (
          typeof opts.subscribe === "object" &&
          opts.subscribe !== null &&
          opts.subscribe.subscriptionId !== undefined
        )
          throw new Error("Subscription IDs are assigned by the host");
        const subscription = ownWithSignal(
          observeSubscription("workspaces.list", opts),
          raw.signal,
        );
        subscription.subscribe({
          snapshot: () => {},
          update: (message) => {
            if (message && message.type === "workspace_update") {
              for (const listener of workspaceListeners) {
                try {
                  listener(message.payload);
                } catch (error) {
                  console.error("Workspace listener failed", String(error));
                }
              }
            }
          },
        });
        return { ...(await subscription.ready), subscription };
      }
      delete opts.subscribe;
      return request("workspaces.list", opts);
    },
    ref(workspace) {
      return createWorkspaceHandle(workspace);
    },
    async open(input, requestId) {
      const options =
        typeof input === "string" ? { cwd: input, requestId } : optionsObject(input);
      const payload = await request(
        "workspaces.open",
        compact({
          cwd: options.cwd,
          ...requestIdOption(options),
        }),
      );
      if (!payload || payload.error || !payload.workspace)
        throw new Error(
          (payload && payload.error) ||
            `The daemon did not open a workspace for ${options.cwd}`,
        );
      return createWorkspaceHandle(payload.workspace);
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
    async archive(workspace, requestId) {
      const id = typeof workspace === "string" ? workspace : workspace?.id;
      return archiveWorkspace(id, requestId);
    },
    subscribe: (handler) => listenWorkspaces(handler),
  };

  const projects = {
    async list(options) {
      const opts =
        typeof options === "string"
          ? { requestId: options }
          : wireOptions(options);
      return request("projects.list", opts);
    },
    subscribe: (handler) =>
      subscribeEvent("project.update", (message) => {
        if (message.type === "project.update") handler(message.payload);
      }),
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
    async listUsage(options) {
      const opts = optionsObject(options);
      return request("providers.listUsage", compact(requestIdOption(opts)));
    },
    subscribe: (handler) =>
      subscribeEvent("providers_snapshot_update", (message) => {
        if (message.type === "providers_snapshot_update")
          handler(message.payload);
      }),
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
      return own(
        observeSubscription("hosts.observe", {}, (payload) => ({
          ...(payload.directory || {}),
          subscriptionId: payload.subscriptionId,
        })),
      );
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

  function observeEvents(events, options) {
    assertActive();
    const opts = optionsObject(options);
    const payload = compact({
      events,
      notifications: opts.notifications,
    });
    return ownWithSignal(
      observeSubscription("events.observe", payload),
      opts.signal,
    );
  }

  async function dispose() {
    if (disposal) return disposal;
    lifetimeAborted = true;
    agentListeners.clear();
    workspaceListeners.clear();
    const pending = [...handles];
    handles.clear();
    disposal = Promise.all(
      pending.map((handle) =>
        Promise.resolve()
          .then(() => handle.release())
          .catch((error) =>
            console.error("API subscription cleanup failed", String(error)),
          ),
      ),
    ).then(() => undefined);
    return disposal;
  }

  return {
    agents,
    workspaces,
    projects,
    providers,
    config,
    hosts,
    dispose,
    observeEvents,
  };
})
