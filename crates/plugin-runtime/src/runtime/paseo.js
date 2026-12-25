((agentsRef, request, subscribePaseo, releasePaseo, scoped, localServerId) => {
  const UNSUPPORTED = " is not supported by the paseo-rs plugin runtime";
  const SUBSCRIPTION_RESTORED = "$paseo.subscription.restored";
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
  function disposedError() {
    return new Error("Paseo API is disposed");
  }
  function connectedHostsUnsupportedError() {
    const error = new Error(
      "Update the managing daemon to use connected hosts",
    );
    error.code = "unsupported_capability";
    return error;
  }

  function hostClientOpenError(error, serverId) {
    const original = error instanceof Error ? error : new Error(String(error));
    let parsed = null;
    try {
      const value = JSON.parse(original.message);
      if (value && typeof value === "object" && !Array.isArray(value))
        parsed = value;
    } catch {
      parsed = null;
    }
    if (parsed) {
      const message =
        typeof parsed.message === "string" && parsed.message
          ? parsed.message
          : original.message;
      const failure = new Error(message);
      failure.code =
        typeof parsed.code === "string" && parsed.code
          ? parsed.code
          : "host_offline";
      failure.serverId = serverId;
      return failure;
    }
    original.code = "host_offline";
    original.serverId = serverId;
    return original;
  }

  function remoteAgentHandle(agent, request) {
    const id = agent && typeof agent === "object" ? agent.id : agent;
    if (typeof id !== "string") throw new Error("Expected an agent id");
    async function append(item) {
      if (!item || typeof item !== "object" || Array.isArray(item))
        throw new Error("Expected a plugin timeline item");
      return request("agents.timeline.append", { agentId: id, item });
    }
    async function refetch(options) {
      const payload = { agentId: id };
      if (options !== undefined) {
        if (!options || typeof options !== "object" || Array.isArray(options))
          throw new Error("Expected timeline refetch options");
        if (
          options.requestId !== undefined &&
          options.requestId !== null &&
          typeof options.requestId !== "string"
        )
          throw new Error("timeline refetch requestId must be a string");
        payload.options = options;
      }
      return request("agents.timeline.refetch", payload);
    }
    async function send(text, options) {
      if (typeof text !== "string")
        throw new Error("Expected a message text");
      const payload = { agentId: id, text };
      if (options !== undefined) {
        if (!options || typeof options !== "object" || Array.isArray(options))
          throw new Error("Expected send options");
        payload.options = options;
      }
      await request("agents.send", payload);
    }
    async function respondToPermission(input) {
      if (!input || typeof input !== "object" || Array.isArray(input))
        throw new Error("Expected permission response options");
      const { requestId, response } = input;
      if (typeof requestId !== "string")
        throw new Error("permission response requires a string requestId");
      if (response === undefined)
        throw new Error("permission response requires a response object");
      await request("agents.respondToPermission", {
        agentId: id,
        requestId,
        response,
      });
    }
    return {
      id,
      timeline: { append, refetch },
      send,
      respondToPermission,
    };
  }

  function hostScopedNative(native, hostId) {
    const withHost = (payload) =>
      payload && typeof payload === "object" && !Array.isArray(payload)
        ? { ...payload, $paseoHost: hostId }
        : { $paseoHost: hostId };
    const request = (method, payload) =>
      native.request(method, withHost(payload));
    return {
      remoteAgentRef: (agent, scopedRequest) =>
        remoteAgentHandle(agent, scopedRequest ?? request),
      request,
      subscribePaseo: (method, payload, emit, closed) =>
        native.subscribePaseo(method, withHost(payload), emit, closed),
      releasePaseo: native.releasePaseo,
      cleanupRequest: native.cleanupRequest,
    };
  }

  function createLifetime(parent) {
    const disposalWaiters = [];
    let aborted = false;
    let detachParent = null;

    function dispose() {
      if (aborted) return;
      aborted = true;
      const waiters = disposalWaiters.splice(0);
      for (const notify of waiters) {
        try {
          notify();
        } catch (error) {
          console.error("Paseo API dispose listener failed", String(error));
        }
      }
    }

    const lifetime = {
      get aborted() {
        return aborted || (parent ? parent.aborted : false);
      },
      assertActive() {
        if (lifetime.aborted) throw disposedError();
      },
      addDisposeWaiter(notify) {
        if (lifetime.aborted) throw disposedError();
        disposalWaiters.push(notify);
      },
      removeDisposeWaiter(notify) {
        const index = disposalWaiters.indexOf(notify);
        if (index !== -1) disposalWaiters.splice(index, 1);
      },
      abort() {
        if (detachParent) {
          const detach = detachParent;
          detachParent = null;
          parent.removeDisposeWaiter(detach);
        }
        dispose();
      },
    };
    if (parent) {
      const notifyParent = () => {
        detachParent = null;
        dispose();
      };
      detachParent = notifyParent;
      try {
        parent.addDisposeWaiter(notifyParent);
      } catch {
        detachParent = null;
        aborted = true;
      }
    }
    return lifetime;
  }

  function buildApi(native, lifetime, options) {
    const { agentsRef, request, subscribePaseo, releasePaseo } = native;
    const cleanupRequest =
      typeof native.cleanupRequest === "function"
        ? native.cleanupRequest
        : request;
    const settings = options || {};
    const connectedHosts = settings.connectedHosts !== false;
    const serverIdOverride =
      typeof settings.serverId === "string" ? settings.serverId : null;
    const finalize =
      typeof settings.finalize === "function" ? settings.finalize : null;
    function requireConnectedHosts() {
      if (!connectedHosts) throw connectedHostsUnsupportedError();
    }
    let learnedServerId = null;
    /// `null` until the daemon said it.
    const knownServerId = () =>
      serverIdOverride ?? localServerId?.() ?? learnedServerId;
    let serverIdPromise = null;
  function currentServerId() {
    if (knownServerId() !== null) return Promise.resolve(knownServerId());
    if (!serverIdPromise) {
      serverIdPromise = request("hosts.list", {}).then((result) => {
        const serverId = result?.directory?.self?.serverId;
        learnedServerId = typeof serverId === "string" ? serverId : null;
        return learnedServerId;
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
      if ("address" in parent) {
        // It names its host once that is known.
        await currentServerId();
        return parent;
      }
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
    if (typeof limit !== "number" || !Number.isFinite(limit) || limit <= 0)
      return promise;
    return new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        reject(new Error(`No response to ${requestType} after ${limit}ms`));
      }, limit);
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
  let disposal = null;

  function assertActive() {
    lifetime.assertActive();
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
    let generation = 0;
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
      if (snapshot === undefined) return;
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
      if (message && message.type === SUBSCRIPTION_RESTORED) {
        const value = message.payload;
        if (
          !value ||
          typeof value !== "object" ||
          typeof value.subscriptionId !== "string" ||
          !value.subscriptionId
        ) {
          closed(new Error("The host omitted its subscription ID"));
          return;
        }
        if (value.error) {
          closed(
            new Error(
              typeof value.error === "string" && value.error
                ? value.error
                : "Paseo API request failed",
            ),
          );
          return;
        }
        hostSubscriptionId = value.subscriptionId;
        snapshot = transformSnapshot ? transformSnapshot(value) : value;
        buffered.length = 0;
        overflow = false;
        for (const observer of observers) deliverSnapshot(observer);
        return;
      }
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
      generation++;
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
      generation++;
      const reason = error instanceof Error ? error : new Error(String(error));
      rejectReady(reason);
      for (const observer of [...observers]) deliverError(observer, reason);
      // Reuse the normal release teardown so a failed resubscription still
      // drops the shared handle and detaches its AbortSignal listener.
      handle.release();
    };

    const startNative = () => {
      const current = ++generation;
      try {
        const started = subscribePaseo(
          method,
          payload || {},
          (message) => {
            if (current === generation) emit(message);
          },
          (error) => {
            if (current === generation) closed(error);
          },
        );
        nativeId = started.id;
        started.promise.then(
          (value) => {
            if (disposed || current !== generation) return;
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
            overflow = false;
            // Updates delivered before the response stay buffered so observers
            // subscribed after `ready` can replay them after the snapshot.
            for (let index = buffered.length - 1; index >= 0; index--) {
              if (buffered[index] && buffered[index].payload === snapshot)
                buffered.splice(index, 1);
            }
            resolveReady(snapshot);
            for (const observer of observers) deliverSnapshot(observer);
          },
          (error) => {
            if (disposed || current !== generation) return;
            failSetup(error);
          },
        );
      } catch (error) {
        failSetup(error);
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
        if (overflow) {
          overflow = false;
          snapshot = undefined;
          hostSubscriptionId = null;
          const previous = nativeId;
          nativeId = null;
          if (previous !== null) {
            try {
              releasePaseo(previous);
            } catch (failure) {
              console.error(
                "Event subscription cleanup failed",
                String(failure),
              );
            }
          }
          startNative();
        } else {
          deliverSnapshot(observer);
          for (const update of buffered) deliverUpdate(observer, update);
        }
        return () => {
          observers.delete(observer);
        };
      },
      release() {
        if (teardown) return teardown;
        disposed = true;
        generation++;
        observers.clear();
        buffered.length = 0;
        overflow = false;
        if (snapshot !== undefined) resolveReady(snapshot);
        else rejectReady(new Error("Subscription released"));
        hostSubscriptionId = null;
        const previous = nativeId;
        nativeId = null;
        if (previous !== null) {
          try {
            releasePaseo(previous);
          } catch (error) {
            console.error("Event subscription cleanup failed", String(error));
          }
        }
        teardown = Promise.resolve();
        handles.delete(handle);
        return teardown;
      },
    };

    startNative();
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

  function observeCreation(method, payload, onEvent, kind, updateTypes) {
    return new Promise((resolve, reject) => {
      try {
        assertActive();
      } catch (error) {
        reject(error instanceof Error ? error : new Error(String(error)));
        return;
      }
      let settled = false;
      let released = false;
      let lastRevision = null;
      let nativeId = null;
      let owned = null;
      const releaseNative = () => {
        if (released) return;
        released = true;
        const id = nativeId;
        nativeId = null;
        if (id === null) return;
        try {
          releasePaseo(id);
        } catch (error) {
          console.error("Event subscription cleanup failed", String(error));
        }
      };
      const finish = () => {
        if (owned) {
          void Promise.resolve(owned.release()).catch((error) =>
            console.error("Event subscription cleanup failed", String(error)),
          );
        } else {
          releaseNative();
        }
      };
      const deliver = (snapshot) => {
        if (!snapshot || typeof snapshot !== "object") return;
        if (snapshot.kind !== undefined && snapshot.kind !== kind) return;
        const revision =
          typeof snapshot.revision === "number" ? snapshot.revision : null;
        if (
          revision !== null &&
          lastRevision !== null &&
          revision <= lastRevision
        )
          return;
        if (revision !== null) lastRevision = revision;
        try {
          onEvent(snapshot);
        } catch (error) {
          console.error("Paseo API creation listener failed", String(error));
        }
      };
      const emit = (message) => {
        if (settled) return;
        if (message && updateTypes.includes(message.type))
          deliver(message.payload);
      };
      const closed = (error) => {
        if (settled) return;
        settled = true;
        finish();
        reject(
          error instanceof Error
            ? error
            : new Error(
                typeof error === "string" && error
                  ? error
                  : "Subscription closed",
              ),
        );
      };
      let started;
      try {
        started = subscribePaseo(method, payload || {}, emit, closed);
      } catch (error) {
        settled = true;
        reject(error instanceof Error ? error : new Error(String(error)));
        return;
      }
      nativeId = started.id;
      try {
        owned = own({
          release: async () => {
            releaseNative();
          },
        });
      } catch (error) {
        releaseNative();
        settled = true;
        reject(error instanceof Error ? error : new Error(String(error)));
        return;
      }
      started.promise.then(
        (value) => {
          if (settled) return;
          settled = true;
          if (value && value.creation) deliver(value.creation);
          finish();
          resolve(value);
        },
        (error) => {
          if (settled) return;
          settled = true;
          finish();
          reject(error instanceof Error ? error : new Error(String(error)));
        },
      );
    });
  }

  /// The session of the SDK that client plugins have, over the requests of this API.
  function sdkSession() {
    function open(text, timeout, handler, closed) {
      const message = JSON.parse(text);
      const failed = (error) =>
        closed({ error: error instanceof Error ? error : new Error(String(error)) });
      const started = subscribePaseo(
        "session.observe",
        { message },
        (update) => {
          if (update && update.type === SUBSCRIPTION_RESTORED)
            handler({ snapshot: update.payload });
          else handler({ update });
        },
        failed,
      );
      let released = false;
      const ready = withRequestTimeout(
        started.promise,
        timeout,
        message.type,
      ).then((snapshot) => {
        if (!released) handler({ snapshot });
      });
      ready.catch((error) => {
        if (!released) failed(error);
      });
      return {
        ready,
        async release() {
          if (released) return;
          released = true;
          releasePaseo(started.id);
        },
      };
    }
    function openTimeline(agentId, handler, closed) {
      let established = false;
      let failure = null;
      let current = null;
      const notify = (event) => {
        try {
          handler(event);
        } catch (error) {
          console.error("Timeline observation failed", String(error));
        }
      };
      const message = {
        type: "agent.timeline.set_subscription.request",
        agentIds: [agentId],
      };
      const stream = open(
        JSON.stringify(message),
        60000,
        ({ snapshot, update }) => {
          if (snapshot) {
            if (typeof snapshot.error === "string") {
              failure = new Error(snapshot.error);
              void stream.release();
              closed({ error: failure });
              return;
            }
            const { subscriptionId } = snapshot;
            current = subscriptionId;
            if (established)
              notify({ agentId, subscriptionId, event: { type: "subscription_restored" } });
            established = true;
            return;
          }
          const { type, payload } = update;
          if (type === "agent_stream") notify(payload);
          else if (type === "agent.timeline.replacement")
            notify({ agentId, event: { type: "replacement", epoch: payload.epoch } });
          else if (type === "agent.timeline.rewind") {
            const { epoch, seq, retireFromSeq } = payload;
            notify({ agentId, event: { type: "rewind", epoch, seq, retireFromSeq } });
          }
        },
        closed,
      );
      const ready = stream.ready.then(() => {
        if (failure) throw failure;
      });
      ready.catch(() => {});
      return {
        ready,
        get subscriptionId() {
          return current;
        },
        release() {
          current = null;
          return stream.release();
        },
      };
    }
    return {
      serverId: knownServerId,
      info: () => request("session.info", {}),
      request(text, timeout) {
        const message = JSON.parse(text);
        return withRequestTimeout(
          request("session.request", { message }),
          timeout,
          message.type,
        );
      },
      send: (text) => request("session.send", { message: JSON.parse(text) }),
      open,
      openTimeline,
      fetchTimeline(agentId, options) {
        const none = options && Object.keys(options).length === 0;
        return agentsRef(agentId).timeline.refetch(none ? undefined : options);
      },
    };
  }

  let sdk = null;
  function getSdk() {
    if (!sdk) {
      sdk = createSdk(sdkSession(), { listenAgents });
      if (lifetime.aborted) void sdk.dispose();
      else own({ release: () => sdk.dispose() });
    }
    return sdk;
  }

  function agentHandle(agent) {
    const direct = agentsRef(agent);
    const handle = getSdk().agents.ref(agent);
    handle.timeline.append = direct.timeline.append;
    handle.send = direct.send;
    handle.respondToPermission = direct.respondToPermission;
    return handle;
  }

  /// A host sees whether a parent is a background agent only if it is its own.
  async function inheritBackground(agent) {
    const { background, parent } = agent;
    if (background !== undefined || !parent || typeof parent !== "object")
      return agent;
    if (!("address" in parent) || typeof parent.refresh !== "function")
      return agent;
    const serverId = await currentServerId();
    if (parent.address.serverId === serverId) return agent;
    const snapshot = parent.current() ?? (await parent.refresh())?.agent;
    return snapshot?.background ? { ...agent, background: true } : agent;
  }

  async function createAgent(options, placement) {
    const opts = await inheritBackground(optionsObject(options));
    const { onEvent, ...agentOptions } = opts;
    const payload = await toDaemonAgentCreateOptions(
      agentOptions,
      undefined,
      placement,
    );
    const result =
      onEvent !== undefined && onEvent !== null
        ? await observeCreation("agents.create", payload, onEvent, "agent", [
            "agent.create.update",
          ])
        : await request("agents.create", payload);
    if (!result || result.error || !result.agent)
      throw new Error((result && result.error) || "Agent creation failed");
    return agentHandle(result.agent);
  }

  const agents = {
    ref: agentHandle,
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
        try {
          const snapshot = await withRequestTimeout(
            subscription.ready,
            raw.timeout,
            "fetch_agents_request",
          );
          return { ...snapshot, subscription };
        } catch (error) {
          await subscription.release().catch((failure) =>
            console.error("Event subscription cleanup failed", String(failure)),
          );
          throw error;
        }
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

  /// A string is the request ID, as it once was.
  function archiveWorkspace(workspaceId, options) {
    const opts =
      typeof options === "string"
        ? { requestId: options }
        : optionsObject(options);
    return request("workspaces.archive", {
      workspaceId,
      ...(opts.force === true ? { force: true } : {}),
      ...requestIdOption(opts),
    });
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
      async archive(options) {
        const result = await archiveWorkspace(id, options);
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
      terminals: {
        create: (options) =>
          getSdk().terminals.create({ ...options, workspaceId: id }),
        list: (options) =>
          getSdk().terminals.list({ ...options, workspaceId: id }),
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
      const { onEvent, ...rest } = opts;
      const payload = wireOptions(rest);
      if (opts.agent) {
        payload.agent = await toDaemonAgentCreateOptions(opts.agent, opts.source);
      }
      const result =
        onEvent !== undefined && onEvent !== null
          ? await observeCreation(
              "workspaces.create",
              payload,
              onEvent,
              "workspace",
              ["workspace.create.update", "agent.create.update"],
            )
          : await request("workspaces.create", payload);
      if (!result || result.error || !result.workspace)
        throw new Error(
          (result && result.error) || "The daemon did not create a workspace",
        );
      return createWorkspaceHandle(result.workspace);
    },
    async archive(workspace, options) {
      const id = typeof workspace === "string" ? workspace : workspace?.id;
      return archiveWorkspace(id, options);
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

  function registerDisposalWaiter() {
    lifetime.assertActive();
    let onDispose;
    const disposed = new Promise((_, reject) => {
      onDispose = () => reject(disposedError());
      lifetime.addDisposeWaiter(onDispose);
    });
    disposed.catch(() => {});
    return {
      disposed,
      release() {
        lifetime.removeDisposeWaiter(onDispose);
      },
    };
  }

  async function sleepUnlessDisposed(milliseconds, disposed) {
    let timer;
    try {
      await Promise.race([
        new Promise((resolve) => {
          timer = setTimeout(resolve, milliseconds);
        }),
        disposed,
      ]);
    } finally {
      clearTimeout(timer);
    }
  }

  function providerTimeoutError(latestEntries) {
    const loading = latestEntries.filter(
      (entry) => entry && entry.status === "loading",
    );
    const names = loading.map((entry) => entry.provider).join(", ");
    return new Error(
      names
        ? `Timed out waiting for providers: ${names}`
        : "Timed out waiting for provider discovery",
    );
  }

  async function waitForProvidersReady(snapshotOptions, timeoutMs, disposed) {
    const started = Date.now();
    let latestEntries = [];
    for (;;) {
      if (lifetime.aborted) throw disposedError();
      const remaining = timeoutMs - (Date.now() - started);
      if (remaining <= 0) throw providerTimeoutError(latestEntries);
      let timer;
      let timedOut = false;
      const deadline = new Promise((_, reject) => {
        timer = setTimeout(() => {
          timedOut = true;
          reject(providerTimeoutError(latestEntries));
        }, remaining);
      });
      let snapshot;
      try {
        snapshot = await Promise.race([
          providers.snapshot(snapshotOptions),
          deadline,
          disposed,
        ]);
      } catch (error) {
        throw timedOut ? providerTimeoutError(latestEntries) : error;
      } finally {
        clearTimeout(timer);
      }
      if (lifetime.aborted) throw disposedError();
      if (Date.now() - started >= timeoutMs)
        throw providerTimeoutError(latestEntries);
      const entries = Array.isArray(snapshot.entries) ? snapshot.entries : [];
      latestEntries = entries;
      const loading = entries.filter(
        (entry) => entry && entry.status === "loading",
      );
      if (!loading.length) return snapshot;
      await sleepUnlessDisposed(
        Math.min(50, Math.max(0, timeoutMs - (Date.now() - started))),
        disposed,
      );
    }
  }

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
      const waiter = registerDisposalWaiter();
      try {
        return await waitForProvidersReady(
          snapshotOptions,
          timeoutMs,
          waiter.disposed,
        );
      } finally {
        waiter.release();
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

  function buildScopedApi(scopeNative, scopeOptions) {
    const scopeLifetime = createLifetime(lifetime);
    const request = (method, payload) => {
      scopeLifetime.assertActive();
      return scopeNative.request(method, payload);
    };
    const guardedNative = {
      agentsRef:
        typeof scopeNative.remoteAgentRef === "function"
          ? (agent) => scopeNative.remoteAgentRef(agent, request)
          : scopeNative.agentsRef,
      remoteAgentRef:
        typeof scopeNative.remoteAgentRef === "function"
          ? (agent, scopedRequest) =>
              scopeNative.remoteAgentRef(agent, scopedRequest ?? request)
          : undefined,
      request,
      subscribePaseo: (method, payload, emit, closed) => {
        scopeLifetime.assertActive();
        return scopeNative.subscribePaseo(method, payload, emit, closed);
      },
      releasePaseo: scopeNative.releasePaseo,
      cleanupRequest: scopeNative.cleanupRequest,
    };
    const scopeApi = buildApi(guardedNative, scopeLifetime, scopeOptions);
    const disposeScope = scopeApi.dispose;
    const handle = own({ release: () => disposeScope() });
    scopeApi.dispose = () => handle.release();
    return scopeApi;
  }

  async function openHostClient(serverId) {
    assertActive();
    const localServerId = await currentServerId();
    assertActive();
    if (typeof serverId === "string" && localServerId === serverId) {
      return buildScopedApi(native, { serverId, connectedHosts });
    }
    let opened;
    try {
      opened = await request("hosts.client.open", { serverId });
    } catch (error) {
      throw hostClientOpenError(error, serverId);
    }
    const hostId =
      opened && typeof opened.hostId === "string" && opened.hostId
        ? opened.hostId
        : null;
    if (hostId === null) {
      throw hostClientOpenError(
        new Error("The daemon did not open a host client"),
        serverId,
      );
    }
    const openedConnectedHosts =
      opened && typeof opened.connectedHosts === "boolean"
        ? opened.connectedHosts
        : true;
    let closeRequested = false;
    const closeHost = async () => {
      if (closeRequested) return;
      closeRequested = true;
      try {
        await cleanupRequest("hosts.client.close", { hostId });
      } catch (error) {
        console.error("Paseo host client cleanup failed", String(error));
      }
    };
    if (lifetime.aborted) {
      await closeHost();
      throw disposedError();
    }
    try {
      return buildScopedApi(hostScopedNative(native, hostId), {
        serverId,
        finalize: closeHost,
        connectedHosts: openedConnectedHosts,
      });
    } catch (error) {
      await closeHost();
      throw error;
    }
  }

  const hosts = {
    async list() {
      assertActive();
      requireConnectedHosts();
      const result = await request("hosts.list", {});
      return result.directory;
    },
    observe() {
      assertActive();
      requireConnectedHosts();
      return own(
        observeSubscription("hosts.observe", {}, (payload) => ({
          ...(payload.directory || {}),
          subscriptionId: payload.subscriptionId,
        })),
      );
    },
    async add(input) {
      assertActive();
      requireConnectedHosts();
      const result = await request("hosts.add", { input });
      return result.host;
    },
    async update(registrationId, patch) {
      assertActive();
      requireConnectedHosts();
      const result = await request("hosts.update", {
        registrationId,
        patch,
      });
      return result.host;
    },
    async remove(registrationId) {
      assertActive();
      requireConnectedHosts();
      await request("hosts.remove", { registrationId });
    },
    async client(serverId) {
      assertActive();
      requireConnectedHosts();
      return openHostClient(serverId);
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

  function dispose() {
    if (disposal) return disposal;
    lifetime.abort();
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
    )
      .then(async () => {
        if (!finalize) return;
        try {
          await finalize();
        } catch (error) {
          console.error("API cleanup failed", String(error));
        }
      })
      .then(() => undefined);
    return disposal;
  }

  return {
    agents,
    workspaces,
    projects,
    providers,
    config,
    hosts,
    get terminals() {
      return getSdk().terminals;
    },
    get access() {
      return getSdk().access;
    },
    get authentication() {
      return getSdk().authentication;
    },
    dispose,
    observeEvents,
  };
  }

  // The API of one call sends everything the same way, so the daemon knows whom it is for.
  const scopedRef = (agent) => ({
    ...agentsRef(agent, request),
    ...remoteAgentHandle(agent, request),
  });
  return buildApi(
    {
      agentsRef: scoped ? scopedRef : agentsRef,
      request,
      subscribePaseo,
      releasePaseo,
      cleanupRequest: request,
    },
    createLifetime(),
    {},
  );
})
