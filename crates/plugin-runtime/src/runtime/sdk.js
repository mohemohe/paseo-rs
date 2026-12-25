// The `paseo` of client plugins: upstream's `createPaseoApi` over one session, with the displayed
// host or with one of `paseo.hosts.client`. The host sends the messages, matches the answers and
// restores subscriptions. `paseo.js` takes the handles of server plugins from it, whose agent
// updates come from `shared`, and whose `connection` names the host it talks to instead.
(function createApi(native, shared = {}) {
    if (shared.connection) native = over(native, shared.connection);
    /// The session with another host, over the `id` of its connection.
    function over(session, { id, serverId }) {
        return {
            serverId: () => serverId,
            request: (text, timeout) => session.request(text, timeout, id),
            send: (text) => session.send(text, NO_TIMEOUT, id),
            open: (text, timeout, handler, closed) => session.open(text, timeout, handler, closed, id),
            info: () => session.info(id),
            fetchTimeline: (agentId, options) => session.fetchTimeline(agentId, options, id),
            openTimeline: (agentId, handler, closed) => session.openTimeline(agentId, handler, closed, id),
        };
    }

    const RPC_TIMEOUT = 60_000;
    const PROVIDER_TIMEOUT = 90_000;
    const SEND_TIMEOUT = 150_000;
    const WAIT_FOR_FINISH = 10 * 60_000;
    const NO_TIMEOUT = 0;
    const MAX_BUFFERED_UPDATES = 128;
    const EVENT_OVERFLOW = "RPC subscription event queue overflow";

    class DaemonRpcError extends Error {
        constructor({ message, requestId, requestType, code }) {
            const parts = [message];
            if (requestType) parts.push(`requestType=${requestType}`);
            if (code) parts.push(`code=${code}`);
            super(parts.join(" "));
            this.name = "DaemonRpcError";
            this.requestId = requestId;
            this.requestType = requestType;
            this.code = code;
            this.userMessage = message;
        }
    }
    const coded = (error, code) => code === undefined ? error : Object.assign(error, { code });
    const failure = (error) =>
        error.requestId === undefined ? coded(new Error(error.message), error.code) : new DaemonRpcError(error);
    const report = (label) => (error) => console.error(label, error);

    async function request(type, fields, { requestId, timeout } = {}) {
        const message = { ...fields, type, requestId };
        const { payload, error } = await native.request(JSON.stringify(message), timeout ?? RPC_TIMEOUT);
        if (error) throw failure(error);
        return payload;
    }
    async function accepted(type, fields, fallback, options) {
        const payload = await request(type, fields, options);
        if (!payload.accepted) throw new Error(payload.error ?? fallback);
        return payload;
    }
    const send = (message) => native.send(JSON.stringify(message));

    /// Refuses what the host does not offer yet, else returns its id, features and whether it is local.
    const UNSUPPORTED = "unsupported_capability";
    async function requires(feature, message, code) {
        const { info, error } = await native.info();
        if (error) throw failure(error);
        if (info.features?.[feature] !== true) throw coded(new Error(message), code);
        return info;
    }
    const requiresMetadata = () => requires("entityMetadata", "Update the host to use metadata.");
    const requiresBackgroundWorkspaces = () =>
        requires("backgroundWorkspaces", "Update the host to use background workspaces.");
    const requiresBackgroundWork = () =>
        requires("agentBackgroundWork", "Update the host to see an agent's background work.");
    const requiresQueue = () =>
        requires("agentMessageQueue", "Update the host to view or manage an agent's message queue.");
    async function requiresHosts() {
        if (disposal) throw new Error("Paseo API is disposed");
        return requires("connectedHosts", "Update the managing daemon to use connected hosts", UNSUPPORTED);
    }
    const requiresAccounts = () =>
        requires("daemonAccounts", "Update the host to use daemon accounts and access control.", UNSUPPORTED);
    /// What to do with a running turn, as this host understands it, once it takes such a message.
    async function activeTurnBehavior({ activeTurnBehavior: behavior, sourceAgentId, sourceAgentServerId }) {
        if (sourceAgentId)
            await requires("agentMessageProvenance", "Update the Paseo host to send messages with agent provenance.");
        if (sourceAgentServerId) await requires(
            "agentMessageBatching", "Update the Paseo host to send messages with a qualified agent address.",
        );
        if (!sourceAgentId) {
            if (behavior === "queue") await requires(
                "nonAgentMessageQueue",
                "Update the Paseo host to queue a message behind a running turn without an agent sender.",
            );
            return behavior;
        }
        if (behavior === undefined || behavior === "interrupt") return behavior;
        const steer = "Update the Paseo host to steer a running turn from an agent. "
            + "Leave the behavior out to queue the message, or use interrupt.";
        try {
            await requires("agentActiveTurnBehaviors", steer, UNSUPPORTED);
            return behavior;
        } catch (error) {
            // An older host queues the messages of agents by itself.
            if (behavior === "queue" && error.code === UNSUPPORTED) return undefined;
            throw error;
        }
    }
    /// An older host drops `unmatched` and leaves the agent waiting for someone.
    async function requiresToolPolicy(policy) {
        const evaluated = policy?.unmatched !== undefined || policy?.denyMessage !== undefined
            || policy?.preapproved.some(({ kind }) => kind === "tool");
        if (evaluated) await requires("toolPolicyEvaluation", "Update the host to use this tool policy.");
    }

    const handles = new Set();
    let disposal = null;
    const own = (handle) => {
        if (disposal) throw new Error("Paseo API is disposed");
        const release = handle.release;
        handles.add(handle);
        handle.release = async () => {
            await release();
            handles.delete(handle);
        };
        return handle;
    };

    /// Upstream's `OwnedSubscription`: a snapshot, again after each reconnect, and its updates.
    /// `support` rejects when the host does not offer it, `read` makes the snapshot of the answer.
    function observe(message, { signal, timeout, support, read = (answer) => answer } = {}) {
        if (disposal) throw new Error("Paseo API is disposed");
        const text = JSON.stringify(message);
        const observers = new Set();
        const buffered = [];
        let run = null, snapshot, overflow = false, teardown = null;
        let resolve, reject;
        const ready = new Promise((accept, fail) => { resolve = accept; reject = fail; });
        ready.catch(() => {});
        const deliver = (observer, name, value) => {
            try {
                observer[name]?.(value);
            } catch (error) {
                console.error("Paseo subscription listener failed", error);
            }
        };
        const fail = (error) => {
            if (teardown) return;
            reject(error);
            for (const observer of [...observers]) deliver(observer, "error", error);
            handle.release().catch(report("Paseo subscription cleanup failed"));
        };
        const receive = (update) => {
            if (buffered.length < MAX_BUFFERED_UPDATES && !overflow) buffered.push(update);
            else {
                buffered.length = 0;
                overflow = true;
            }
            for (const observer of [...observers]) deliver(observer, "update", update);
        };
        // The host announces changed providers by hash; read them, once for changes in between.
        const announced = new Map();
        const readProviders = async (update) => {
            const { cwd } = update.payload;
            const running = announced.has(cwd);
            announced.set(cwd, update);
            if (running) return;
            try {
                for (;;) {
                    const { payload } = announced.get(cwd);
                    const latest = await providers.snapshot({ cwd });
                    if (teardown) return;
                    const { subscriptionId, snapshotHash } = announced.get(cwd).payload;
                    if (snapshotHash !== payload.snapshotHash && snapshotHash !== latest.snapshotHash) continue;
                    receive({ type: update.type, payload: { ...latest, subscriptionId } });
                    return;
                }
            } catch (error) {
                console.error("Failed to resolve provider snapshot", error);
            } finally {
                announced.delete(cwd);
            }
        };
        const start = () => {
            if (support) {
                const supported = support();
                support = undefined;
                supported.then(() => { if (!teardown) start(); }, fail);
                return;
            }
            const current = native.open(text, timeout ?? RPC_TIMEOUT, (event) => {
                if (run !== current || teardown) return;
                if (event.error) return fail(failure(event.error));
                if (event.update) {
                    const { type, payload } = event.update;
                    if (type === "providers_snapshot_update" && payload.snapshotHash && !payload.entries.length)
                        void readProviders(event.update);
                    else receive(event.update);
                    return;
                }
                const { error, requestId, subscriptionId } = event.snapshot;
                if (typeof error === "string")
                    return fail(new DaemonRpcError({ message: error, requestId, requestType: message.type }));
                if (!subscriptionId) return fail(new Error("The host omitted its subscription ID"));
                snapshot = read(event.snapshot);
                buffered.length = 0;
                overflow = false;
                resolve(snapshot);
                for (const observer of [...observers]) deliver(observer, "snapshot", snapshot);
            }, ({ error }) => {
                if (run !== current || teardown) return;
                // Updates were lost: read the current state again.
                if (error?.message === EVENT_OVERFLOW) start();
                else fail(error ?? new Error("Subscription closed"));
            });
            run = current;
            current.ready.catch(() => {});
        };
        const abort = () => { handle.release().catch(report("Paseo subscription cleanup failed")); };
        const handle = own({
            get subscriptionId() { return teardown ? null : snapshot?.subscriptionId ?? null; },
            ready,
            subscribe(observer) {
                if (teardown) throw new Error("Subscription released");
                observers.add(observer);
                if (overflow) {
                    const previous = run;
                    snapshot = undefined;
                    overflow = false;
                    start();
                    previous.release().catch(report("Paseo subscription cleanup failed"));
                } else if (snapshot) {
                    deliver(observer, "snapshot", snapshot);
                    for (const update of [...buffered]) deliver(observer, "update", update);
                }
                return () => { observers.delete(observer); };
            },
            release() {
                if (teardown) return teardown;
                teardown = Promise.resolve(run?.release());
                signal?.removeEventListener("abort", abort);
                observers.clear();
                buffered.length = 0;
                reject(new Error("Subscription released"));
                return teardown;
            },
        });
        if (signal?.aborted) abort();
        else {
            signal?.addEventListener("abort", abort, { once: true });
            start();
        }
        return handle;
    }

    const observeEvents = (events, { signal, notifications, support } = {}) =>
        observe({ type: "session.events.set_subscription.request", events, notifications }, { signal, support });
    function subscribeEvent(event, handler) {
        const observation = observeEvents([event]);
        observation.subscribe({ update: ({ type, payload }) => { if (type === event) handler(payload); } });
        return () => { observation.release().catch(report("Event subscription cleanup failed")); };
    }

    /// Creates an agent or a workspace. `onEvent` hears each step until the creation is answered,
    /// which can be after a new connection.
    function create(kind, input, onEvent, requestId) {
        const type = `${kind}.create.request`;
        return new Promise((resolve, reject) => {
            let revision = -1;
            const deliver = (snapshot) => {
                if (snapshot?.kind !== kind || snapshot.revision <= revision) return;
                revision = snapshot.revision;
                try {
                    onEvent?.(snapshot);
                } catch (error) {
                    console.error("Creation listener failed", error);
                }
            };
            const message = JSON.stringify({ ...input, type, requestId, subscribe: true });
            const run = native.open(message, NO_TIMEOUT, ({ snapshot, update, error }) => {
                if (update) return deliver(update.payload);
                run.release().catch(() => {});
                if (error) return reject(failure(error));
                deliver(snapshot.creation);
                resolve(snapshot);
            }, ({ error }) => reject(error ?? new Error("Subscription closed")));
            run.ready.catch(() => {});
        });
    }

    function parseProviderModel(selection) {
        const separator = selection.indexOf("/");
        if (separator <= 0 || separator === selection.length - 1)
            throw new Error('Expected config.provider in "provider/model" format');
        return { provider: selection.slice(0, separator), model: selection.slice(separator + 1) };
    }
    const draftConfig = ({ provider, ...rest }) => ({ ...rest, ...parseProviderModel(provider) });

    function encodeParent(parent) {
        if (typeof parent === "string") return { callerAgentId: parent };
        const address = "address" in parent ? parent.address : parent;
        const serverId = native.serverId();
        if (!serverId) throw new Error("Connect to a host before creating a child");
        const labels = {
            "paseo.parent-agent-id": address.agentId,
            "paseo.parent-server-id": address.serverId,
        };
        return address.serverId === serverId ? { callerAgentId: address.agentId, labels } : { labels };
    }
    function creationInput(options, placement) {
        const { config, cwd, parent, title, prompt, onEvent, requestId, ...rest } = options;
        const { provider, options: own, featureValues, ...runtime } = config;
        const providerOptions = featureValues ? { ...featureValues, ...own } : own;
        const relationship = parent ? encodeParent(parent) : {};
        return {
            ...rest,
            config: { ...runtime, ...parseProviderModel(provider), cwd: placement?.cwd ?? cwd, title, providerOptions },
            ...(placement ? { workspaceId: placement.workspaceId } : {}),
            ...relationship,
            ...(relationship.labels ? { labels: { ...rest.labels, ...relationship.labels } } : {}),
            ...(prompt !== undefined ? { initialPrompt: prompt } : {}),
        };
    }
    async function createAgent(options, placement) {
        let resolved = options;
        const { parent } = options;
        // A host sees the background of a parent of its own only.
        if (options.background === undefined && parent && typeof parent !== "string" && "address" in parent
            && parent.address.serverId !== native.serverId()) {
            const snapshot = parent.current() ?? (await parent.refresh())?.agent;
            if (snapshot?.background) resolved = { ...options, background: true };
        }
        const input = creationInput(resolved, placement);
        if (!input.config.cwd) throw new Error("createAgent requires provider and cwd");
        if (input.background !== undefined) {
            if (input.workspaceId === undefined && input.callerAgentId === undefined)
                await requiresBackgroundWorkspaces();
            else await requires("backgroundAgents", "Update the host to use background agents.");
        }
        if (input.metadata !== undefined) await requiresMetadata();
        await requiresToolPolicy(input.config.toolPolicy);
        const { agent, error } = await create("agent", input, options.onEvent, options.requestId);
        if (error || !agent) throw new Error(error ?? "Agent creation failed");
        return agentRef(agent);
    }

    const agentListeners = new Set();
    const workspaceListeners = new Set();
    const listen = (listeners) => (handler) => {
        if (disposal) throw new Error("Paseo API is disposed");
        listeners.add(handler);
        return () => { listeners.delete(handler); };
    };
    const listenAgents = shared.listenAgents ?? listen(agentListeners);
    const listenWorkspaces = listen(workspaceListeners);
    const list = (type, updateType, listeners) => async (options = {}) => {
        const { signal, timeout, requestId, subscribe, ...query } = options;
        if (query.includeBackground || query.filter?.includeBackground) await requiresBackgroundWorkspaces();
        if (!subscribe) return request(type, query, { requestId, timeout });
        if (subscribe.subscriptionId !== undefined) throw new Error("Subscription IDs are assigned by the host");
        const subscription = observe({ ...query, type, requestId, subscribe: {} }, { signal, timeout });
        subscription.subscribe({
            update: (message) => {
                if (message.type !== updateType) return;
                for (const listener of [...listeners]) listener(message.payload);
            },
        });
        return { ...(await subscription.ready), subscription };
    };

    async function fetchAgent(agentId, requestId) {
        const { agent, project, error } = await request("fetch_agent_request", { agentId }, { requestId });
        if (error) throw new Error(error);
        return agent ? { agent, project: project ?? null } : null;
    }

    function backgroundWork(agentId) {
        const list = async (options) => {
            await requiresBackgroundWork();
            const { items, error } = await request("agent.background_work.list.request", { agentId }, options);
            if (error) throw new Error(error);
            return items;
        };
        return {
            list,
            async stop(item, options) {
                await requires("agentBackgroundWorkStop", "Update the host to stop background work.");
                if (!item.canStop || !item.stopToken) throw new Error("Background work cannot be stopped.");
                const fields = { agentId, itemId: item.id, stopToken: item.stopToken };
                const { error } = await request(
                    "agent.background_work.stop.request", fields, { timeout: 30_000, ...options },
                );
                if (error) throw new Error(error);
            },
            subscribe(listener, { onError } = {}) {
                const observation = observeEvents(
                    ["agent.background_work.update"], { support: requiresBackgroundWork },
                );
                let sequence = 0, released = false;
                const failed = (error) => {
                    if (released) return;
                    (onError ?? report("Background work subscription failed"))(error);
                };
                observation.subscribe({
                    error: failed,
                    snapshot() {
                        const listed = ++sequence;
                        list().then((items) => {
                            if (!released && listed === sequence) listener(items);
                        }).catch(failed);
                    },
                    update({ type, payload }) {
                        if (type !== "agent.background_work.update" || payload.agentId !== agentId) return;
                        sequence++;
                        listener(payload.items);
                    },
                });
                return () => {
                    released = true;
                    observation.release().catch(report("Background work subscription cleanup failed"));
                };
            },
        };
    }

    function queue(agentId) {
        const type = "agent.queue.sync.request";
        const state = (items, held) => ({ held, items: [...items].sort((left, right) => left.seq - right.seq) });
        const values = (snapshot) => snapshot.items.map(({ value }) => value);
        return {
            async list(options) {
                await requiresQueue();
                const { snapshot, error } = await request(type, { args: { agentId } }, options);
                if (error) throw new Error(error);
                return state(values(snapshot), snapshot.meta.held);
            },
            async withdraw(messageId, options) {
                await requiresQueue();
                const payload = await request("agent.queue.withdraw.request", { agentId, messageId }, options);
                if (payload.error) throw new Error(payload.error);
                const { withdrawn, item, reason } = payload;
                return withdrawn ? { withdrawn, item } : { withdrawn, reason };
            },
            async promote(messageId, activeTurnBehavior, options) {
                await requiresQueue();
                const fields = { agentId, messageId, activeTurnBehavior };
                const payload = await request(
                    "agent.queue.promote.request", fields, { timeout: SEND_TIMEOUT, ...options },
                );
                if (payload.error) throw new Error(payload.error);
                const { promoted, dispatchedIds, reason } = payload;
                if (!promoted) return { promoted, reason };
                return dispatchedIds ? { promoted, dispatchedIds } : { promoted };
            },
            subscribe(listener, { onError } = {}) {
                const observation = observe({ type, args: { agentId }, subscribe: {} }, { support: requiresQueue });
                const items = new Map();
                let held = false;
                const publish = () => listener(state(items.values(), held));
                observation.subscribe({
                    error: onError ?? report("Agent queue subscription failed"),
                    snapshot({ snapshot }) {
                        items.clear();
                        for (const item of values(snapshot)) items.set(item.id, item);
                        held = snapshot.meta.held;
                        publish();
                    },
                    update({ payload: { event } }) {
                        for (const { id } of event.removals) items.delete(id);
                        for (const { value } of event.upserts) items.set(value.id, value);
                        if (event.meta) held = event.meta.held;
                        publish();
                    },
                });
                return () => { observation.release().catch(report("Agent queue subscription cleanup failed")); };
            },
        };
    }

    /// Getters over the last snapshot of a handle; what it lacks reads as null.
    const mirror = (handle, current, names) => {
        for (const [name, field] of names)
            Object.defineProperty(handle, name, { enumerable: true, get: () => current()?.[field] ?? null });
        return handle;
    };
    const AGENT_FIELDS = [
        "workspaceId", "cwd", "status", "capabilities", "availableModes", "pendingPermissions", "activeTurn",
        "lastUsage", "lastError", "features", "options", "controls", "metadata", "runtimeInfo", "archivedAt",
    ].map((name) => [name, name]);
    const WORKSPACE_FIELDS = [
        ["projectId", "projectId"], ["directory", "workspaceDirectory"], ["name", "name"], ["status", "status"],
        ["metadata", "metadata"],
    ];

    function agentRef(agent) {
        const id = typeof agent === "string" ? agent : agent.id;
        let current = typeof agent === "string" ? null : agent;
        const refresh = async (requestId) => {
            const result = await fetchAgent(id, requestId);
            current = result?.agent ?? null;
            return result;
        };
        const waitForFinish = async (timeoutMs = WAIT_FOR_FINISH) => {
            const limited = Number.isFinite(timeoutMs) && timeoutMs > 0;
            const fields = limited ? { agentId: id, timeoutMs } : { agentId: id };
            const { status, final, error, lastMessage } = await request(
                "wait_for_finish_request", fields, { timeout: limited ? timeoutMs + 5000 : NO_TIMEOUT },
            );
            if (final) current = final;
            return { status, final, error, lastMessage };
        };
        const sendMessage = async (text, options = {}) => accepted("send_agent_message_request", {
            agentId: id,
            text,
            messageId: options.messageId,
            activeTurnBehavior: await activeTurnBehavior(options),
            sourceAgentId: options.sourceAgentId,
            sourceAgentServerId: options.sourceAgentServerId,
            sessionMode: options.sessionMode,
            images: options.images,
            attachments: options.attachments,
        }, "sendAgentMessage rejected", { timeout: SEND_TIMEOUT });
        const handle = {
            id,
            get address() {
                const serverId = native.serverId();
                if (!serverId) throw new Error("Connect to a host before obtaining an agent address");
                return { serverId, agentId: id };
            },
            timeline: {
                async append(item) {
                    const { seq, epoch } = await request("agent.timeline.append.request", { agentId: id, item });
                    return { seq, epoch };
                },
                async refetch(options) {
                    const page = await native.fetchTimeline(id, options ?? {});
                    if (page.agent) current = page.agent;
                    return page;
                },
                subscribe(handler) {
                    let stream, subscriptionId = null;
                    const stop = () => {
                        stop.release().catch(report("Agent timeline subscription cleanup failed"));
                    };
                    stop.release = () => {
                        subscriptionId = null;
                        return stream.release();
                    };
                    own(stop);
                    // The host says which subscription it is before it is ready.
                    const receive = (update) => {
                        subscriptionId = update.subscriptionId ?? subscriptionId;
                        if (update.event.type !== "$subscribed") handler(update);
                    };
                    stream = native.openTimeline(id, receive, (closed) => {
                        subscriptionId = null;
                        handles.delete(stop);
                        if (!closed.error) return;
                        const error = String(closed.error.message ?? closed.error);
                        handler({ agentId: id, event: { type: "error", error } });
                    });
                    stop.ready = stream.ready;
                    return Object.defineProperty(stop, "subscriptionId", {
                        enumerable: true,
                        get: () => subscriptionId,
                    });
                },
            },
            backgroundWork: backgroundWork(id),
            queue: queue(id),
            current: () => current,
            refresh,
            async reload({ requestId } = {}) {
                await request("refresh_agent_request", { agentId: id }, { requestId });
                return refresh();
            },
            async send(text, options) {
                await sendMessage(text, options);
            },
            async run(text, { timeoutMs, ...options } = {}) {
                await sendMessage(text, options);
                return waitForFinish(timeoutMs);
            },
            waitForFinish,
            async respondToPermission({ requestId, response }) {
                await send({ type: "agent_permission_response", agentId: id, requestId, response });
            },
            async setOptions(patch) {
                await accepted(
                    "agent.config.apply.request", { agentId: id, config: { options: patch } }, "setAgentOptions rejected",
                );
            },
            async setMetadata(patch) {
                await requiresMetadata();
                const { metadata } = await accepted(
                    "agent.metadata.update.request", { agentId: id, patch }, "setAgentMetadata rejected",
                );
                if (current) current = { ...current, metadata };
            },
            commands: (options) => request("list_commands_request", { agentId: id }, options),
            async archive() {
                const { archivedAt } = await request("archive_agent_request", { agentId: id });
                if (current) current = { ...current, archivedAt };
                return { archivedAt };
            },
            async detach() {
                await accepted("agent.detach.request", { agentId: id }, "detachAgent rejected");
            },
            subscribe: (handler) => listenAgents((update) => {
                if (update.kind === "upsert" && update.agent.id === id) {
                    current = update.agent;
                    handler(update);
                }
                if (update.kind === "remove" && update.agentId === id) handler(update);
            }),
        };
        return mirror(handle, () => current, AGENT_FIELDS);
    }

    async function findWorkspace(id, { requestId } = {}) {
        const { info } = await native.info();
        const includeBackground = info?.features?.backgroundWorkspaces === true || undefined;
        let cursor;
        do {
            const { entries, pageInfo } = await request("fetch_workspaces_request", {
                filter: { query: id, includeBackground },
                page: { limit: 200, cursor },
            }, { requestId });
            const found = entries.find((entry) => entry.id === id);
            if (found) return found;
            cursor = pageInfo.nextCursor ?? undefined;
            requestId = undefined;
        } while (cursor);
        return null;
    }
    const archiveWorkspace = (workspaceId, options) => {
        const { requestId, force } = typeof options === "string" ? { requestId: options } : options ?? {};
        const fields = force === true ? { workspaceId, force } : { workspaceId };
        return request("archive_workspace_request", fields, { requestId, timeout: NO_TIMEOUT });
    };
    const labelKey = (name) => name.replace(/\s+/g, " ").trim().toLowerCase();

    function workspaceRef(workspace) {
        const id = typeof workspace === "string" ? workspace : workspace.id;
        let current = typeof workspace === "string" ? null : workspace;
        const refresh = async (options) => {
            current = await findWorkspace(id, options);
            return current;
        };
        const handle = {
            id,
            agents: {
                async create(options) {
                    const cwd = (current ?? await refresh())?.workspaceDirectory;
                    if (!cwd) throw new Error(`Workspace ${id} has no available directory`);
                    return createAgent({ ...options, cwd }, { workspaceId: id, cwd });
                },
            },
            terminals: {
                create: (options) => terminals.create({ ...options, workspaceId: id }),
                list: (options) => terminals.list({ ...options, workspaceId: id }),
            },
            current: () => current,
            refresh,
            async setTitle(title, requestId) {
                const payload = await accepted(
                    "workspace.title.set.request", { workspaceId: id, title }, "setWorkspaceTitle rejected", { requestId },
                );
                return { title: payload.title };
            },
            async setMetadata(patch) {
                await requiresMetadata();
                const { metadata } = await accepted(
                    "workspace.metadata.update.request", { workspaceId: id, patch }, "setWorkspaceMetadata rejected",
                );
                if (current) current = { ...current, metadata };
            },
            async setPinned(pinned) {
                const { pinnedAt } = await accepted(
                    "workspace.pin.set.request", { workspaceId: id, pinned }, "setWorkspacePinned rejected",
                );
                return { pinnedAt };
            },
            async setLabel(name, { assigned }) {
                await requires("workspaceLabels", "Update the host to assign workspace labels.");
                const { labels } = await request("workspace.label.list.request", {});
                const known = labels.find((label) => labelKey(label.name) === labelKey(name));
                const label = known ?? { name, color: "violet" };
                const fields = { workspaceId: id, label, assigned };
                const { workspaceLabels } = await request("workspace.label.assignment.set.request", fields);
                return { labels: workspaceLabels };
            },
            async setBaseBranch({ baseRef, requestId }) {
                const payload = await accepted(
                    "workspace.base_branch.set.request", { workspaceId: id, baseRef },
                    "Changing the workspace base branch failed", { requestId },
                );
                return { baseRef: payload.baseRef };
            },
            async archive(options) {
                const result = await archiveWorkspace(id, options);
                if (current) current = { ...current, archivingAt: result.archivedAt };
                return result;
            },
            subscribe: (handler) => listenWorkspaces((update) => {
                if (update.kind === "upsert" && update.workspace.id === id) {
                    current = update.workspace;
                    handler(update);
                }
                if (update.kind === "remove" && update.id === id) handler(update);
            }),
        };
        return mirror(handle, () => current, WORKSPACE_FIELDS);
    }

    const KEYS = {
        Enter: "\r", Tab: "\t", Escape: "\u001b", Space: " ", BSpace: "\u007f", "C-c": "\u0003", "C-d": "\u0004",
        "C-z": "\u001a", "C-l": "\u000c", "C-a": "\u0001", "C-e": "\u0005",
    };
    const terminalOf = ({ id, workspaceId, cwd, name }) => ({ id, workspaceId, cwd, name });
    function terminalRef(terminal) {
        const id = typeof terminal === "string" ? terminal : terminal.id;
        let current = typeof terminal === "string" ? null : terminal;
        const write = (data) => {
            send({ type: "terminal_input", terminalId: id, message: { type: "input", data } })
                .catch(report("Terminal input failed"));
            return data.length;
        };
        return {
            id,
            current: () => current,
            async refresh(options) {
                const { entries } = await terminals.list(options);
                current = entries.find((entry) => entry.id === id) ?? null;
                return current;
            },
            write,
            sendKeys: (keys) => write(keys.map((key) => Object.hasOwn(KEYS, key) ? KEYS[key] : key).join("")),
            capture: ({ requestId, start, end, stripAnsi } = {}) =>
                request("capture_terminal_request", { terminalId: id, start, end, stripAnsi }, { requestId }),
            async kill(requestId) {
                const { success } = await request("kill_terminal_request", { terminalId: id }, { requestId });
                if (!success) throw new Error(`Failed to kill terminal ${id}`);
                current = null;
            },
        };
    }
    const terminals = {
        async create({ workspaceId, cwd, name, requestId, command, args, size }) {
            if (!workspaceId) throw new Error("workspaceId is required");
            const directory = cwd ?? (await findWorkspace(workspaceId))?.workspaceDirectory;
            if (!directory) throw new Error(`Workspace ${workspaceId} is not active or has no available directory`);
            const fields = { workspaceId, cwd: directory, name, command, args, size };
            const { terminal, error } = await request("create_terminal_request", fields, { requestId });
            if (error || !terminal) throw new Error(error ?? "The daemon did not create a terminal");
            return terminalRef(terminalOf(terminal));
        },
        async list({ cwd, workspaceId, requestId } = {}) {
            const payload = await request("list_terminals_request", { cwd, workspaceId }, { requestId });
            // Only a workspace's terminals are the SDK's.
            const owned = payload.terminals.filter((terminal) => terminal.workspaceId);
            return { entries: owned.map(terminalOf), requestId: payload.requestId };
        },
        ref: terminalRef,
    };

    const loading = (entries) => entries.filter((entry) => entry.status === "loading");
    const providers = {
        listModels: (provider, { cwd, requestId } = {}) =>
            request("list_provider_models_request", { provider, cwd }, { requestId, timeout: PROVIDER_TIMEOUT }),
        listModes: (provider, { cwd, requestId } = {}) =>
            request("list_provider_modes_request", { provider, cwd }, { requestId, timeout: PROVIDER_TIMEOUT }),
        listControls: async (draft, { requestId } = {}) => request(
            "provider.controls.list.request", { draftConfig: draftConfig(draft) }, { requestId, timeout: PROVIDER_TIMEOUT },
        ),
        listFeatures: async (draft, { requestId } = {}) => request(
            "list_provider_features_request", { draftConfig: draftConfig(draft) }, { requestId, timeout: PROVIDER_TIMEOUT },
        ),
        listAvailable: (options) => request("list_available_providers_request", {}, options),
        snapshot: ({ cwd, requestId } = {}) => request("get_providers_snapshot_request", { cwd }, { requestId }),
        async waitForReady({ timeoutMs = 60_000, ...options } = {}) {
            const observation = observeEvents(["providers_snapshot_update"]);
            let timer;
            try {
                await observation.ready;
                return await new Promise((resolve, reject) => {
                    const updates = new Map();
                    let snapshot, entries = [];
                    const settle = (update) => {
                        entries = update.entries;
                        if (loading(entries).length) return;
                        resolve({ ...update, requestId: snapshot.requestId });
                    };
                    observation.subscribe({
                        error: reject,
                        update({ type, payload }) {
                            if (type !== "providers_snapshot_update") return;
                            if (!snapshot) updates.set(payload.cwd, payload);
                            else if (payload.cwd === snapshot.cwd) settle(payload);
                        },
                    });
                    timer = setTimeout(() => {
                        const names = loading(entries).map((entry) => entry.provider).join(", ");
                        reject(new Error(names
                            ? `Timed out waiting for providers: ${names}`
                            : "Timed out waiting for provider discovery"));
                    }, timeoutMs);
                    providers.snapshot(options).then((current) => {
                        snapshot = current;
                        settle(current);
                        const update = updates.get(current.cwd);
                        if (update) settle(update);
                    }).catch(reject);
                });
            } finally {
                clearTimeout(timer);
                await observation.release();
            }
        },
        refresh: ({ cwd, providers, requestId } = {}) => request(
            "refresh_providers_snapshot_request", { cwd, providers }, { requestId, timeout: 120_000 },
        ),
        diagnostic: (provider, { requestId } = {}) =>
            request("provider_diagnostic_request", { provider }, { requestId, timeout: 180_000 }),
        async listUsage(options) {
            await requires("providerUsageList", "Update the host to list provider usage.");
            return request("provider.usage.list.request", {}, options);
        },
        subscribe: (handler) => subscribeEvent("providers_snapshot_update", handler),
    };

    const requiresAuthentication = () =>
        requires("pluginAuthentication", "Update the host to use plugin authentication.");
    const authenticate = async (operation, fields) => {
        await requiresAuthentication();
        return request(`authentication.${operation}.request`, fields);
    };
    const authentication = {
        listSources: () => authenticate("list_sources", {}),
        start: async (sourceId, methodId, { isLocalClient } = {}) => {
            // Over a tunnel only we know that this is another computer.
            if ((await requiresAuthentication()).local === false) isLocalClient = false;
            return request("authentication.start.request", { sourceId, methodId, isLocalClient });
        },
        input: (attemptId, promptId, value) => authenticate("input", { attemptId, promptId, value }),
        cancel: (attemptId) => authenticate("cancel", { attemptId }),
        disconnect: (sourceId) => authenticate("disconnect", { sourceId }),
        revoke: (sourceId) => authenticate("revoke", { sourceId }),
        observeSources: ({ signal } = {}) => observe(
            { type: "authentication.list_sources.request", subscribe: true },
            { signal, support: requiresAuthentication },
        ),
        observeAttempt: (attemptId, { signal } = {}) => observe(
            { type: "authentication.observe_attempt.request", attemptId },
            { signal, support: requiresAuthentication },
        ),
    };

    const revoked = async (type, fields) => {
        await requiresAccounts();
        const { revoked } = await request(type, fields);
        return { revoked };
    };
    const access = {
        async status() {
            await requiresAccounts();
            const { policy, currentAccount } = await request("access.status.get.request", {});
            return { policy, currentAccount };
        },
        async setPolicy({ mode, relayRequiresAuth }) {
            await requiresAccounts();
            const { policy } = await request("access.policy.set.request", { mode, relayRequiresAuth });
            return policy;
        },
        accounts: {
            async list() {
                await requiresAccounts();
                return accountsOf(await request("access.accounts.list.request", {}));
            },
            observe(listener) {
                const observation = observe({ type: "access.accounts.list.request", observe: true }, {
                    async support() {
                        await requiresAccounts();
                        await requires("ownedSubscriptions", "Update the host to watch daemon accounts.", UNSUPPORTED);
                    },
                });
                observation.subscribe({
                    snapshot: (payload) => listener(accountsOf(payload)),
                    update({ type, payload }) {
                        if (type === "access.accounts.changed") listener(accountsOf(payload));
                    },
                });
                return () => {
                    observation.release().catch(report("Access accounts subscription cleanup failed"));
                };
            },
            async upsertExternal(input) {
                await requiresAccounts();
                return (await request("access.account.upsert_external.request", input)).account;
            },
            async update(accountId, patch) {
                await requiresAccounts();
                return (await request("access.account.update.request", { accountId, ...patch })).account;
            },
            revoke: (accountId) => revoked("access.account.revoke.request", { accountId }),
        },
        credentials: {
            revoke: (credentialId) => revoked("access.credential.revoke.request", { credentialId }),
        },
        invitations: {
            async create(input) {
                await requiresAccounts();
                const { targetKind, targetAccountId, targetLabel, targetPermissions, expiresInMs } = input;
                const fields = { targetKind, targetAccountId, targetLabel, targetPermissions, expiresInMs };
                const { invitation, token } = await request("access.invitation.create.request", fields);
                return { invitation, token };
            },
            async list() {
                await requiresAccounts();
                return (await request("access.invitation.list.request", {})).invitations;
            },
            revoke: (invitationId) => revoked("access.invitation.revoke.request", { invitationId }),
        },
        sessions: {
            async list({ includeInternal } = {}) {
                const fields = includeInternal ? { includeInternal } : {};
                return (await request("daemon.clients.list.request", fields)).sessions;
            },
            async evict({ sessionId, accountId }) {
                await requiresAccounts();
                const fields = sessionId === undefined ? { accountId } : { sessionId };
                const { evicted } = await request("access.session.evict.request", fields);
                return { evicted };
            },
            async setScope(sessionId, scope) {
                await requiresAccounts();
                const result = await request("access.session.set_scope.request", { sessionId, scope });
                return { sessionId: result.sessionId, updated: result.updated, scope: result.scope };
            },
        },
    };
    const accountsOf = ({ accounts, invitations }) =>
        invitations === undefined ? { accounts } : { accounts, invitations };

    const hosts = {
        async list() {
            await requiresHosts();
            return (await request("hosts.list.request", {})).directory;
        },
        observe: () => observe({ type: "hosts.list.request", observe: true }, {
            support: requiresHosts,
            read: ({ directory, subscriptionId }) => ({ ...directory, subscriptionId }),
        }),
        async add(input) {
            await requiresHosts();
            return (await request("hosts.add.request", { input })).host;
        },
        async update(registrationId, patch) {
            await requiresHosts();
            return (await request("hosts.update.request", { registrationId, patch })).host;
        },
        async remove(registrationId) {
            await requiresHosts();
            await request("hosts.remove.request", { registrationId });
        },
        /// The SDK of a connected host. This one's `dispose` ends it too.
        async client(serverId) {
            const { serverId: here } = await requiresHosts();
            let api = null, link = null;
            const scope = own({
                async release() {
                    try {
                        await api?.dispose();
                    } finally {
                        await link?.release();
                    }
                },
            });
            if (serverId === here) api = createApi(native);
            else try {
                if (!native.connect) throw coded(new Error(
                    "Connected hosts support one hop. Connect to the managing daemon to select a host.",
                ), UNSUPPORTED);
                await new Promise((resolve, reject) => {
                    const opened = ({ error }) => error ? reject(failure(error)) : resolve();
                    link = native.connect(serverId, opened, ({ error }) => { if (error) reject(error); });
                    link.ready.catch(reject);
                });
                api = createApi(native, { connection: { id: link.id, serverId } });
            } catch (error) {
                await scope.release();
                throw Object.assign(error, { code: error.code ?? "host_offline", serverId });
            }
            return { ...api, dispose: () => scope.release() };
        },
    };

    return {
        agents: {
            list: list("fetch_agents_request", "agent_update", agentListeners),
            ref: agentRef,
            create: (options) => createAgent(options),
            subscribe: listenAgents,
        },
        workspaces: {
            list: list("fetch_workspaces_request", "workspace_update", workspaceListeners),
            ref: workspaceRef,
            async open(input, requestId) {
                const options = typeof input === "string" ? { cwd: input, requestId } : input;
                const { workspace, error } = await request(
                    "open_project_request", { cwd: options.cwd }, { requestId: options.requestId, timeout: NO_TIMEOUT },
                );
                if (error || !workspace)
                    throw new Error(error ?? `The daemon did not open a workspace for ${options.cwd}`);
                return workspaceRef(workspace);
            },
            async create({ requestId, onEvent, agent, ...options }) {
                const input = agent ? { ...options, agent: creationInput(agent) } : options;
                if (input.source.kind === "managed_directory")
                    await requires("projectlessWorkspaces", "Update the host to use projectless workspaces.");
                if (input.background !== undefined || input.callerAgentId) await requiresBackgroundWorkspaces();
                if (agent?.background !== undefined)
                    throw new Error("Configure background on the workspace, not its initial agent.");
                if (input.metadata !== undefined || agent?.metadata !== undefined) await requiresMetadata();
                await requiresToolPolicy(input.agent?.config.toolPolicy);
                const { workspace, error } = await create("workspace", input, onEvent, requestId);
                if (error || !workspace) throw new Error(error ?? "The daemon did not create a workspace");
                return workspaceRef(workspace);
            },
            archive: (workspace, options) =>
                archiveWorkspace(typeof workspace === "string" ? workspace : workspace.id, options),
            subscribe: listenWorkspaces,
        },
        projects: {
            list: ({ sync, requestId } = {}) => request("project.list.request", { sync }, { requestId }),
            subscribe: (handler) => subscribeEvent("project.update", handler),
        },
        terminals,
        providers,
        config: {
            get: (requestId) => request("get_daemon_config_request", {}, { requestId }),
            patch: (config, requestId) => request("set_daemon_config_request", { config }, { requestId }),
        },
        access,
        authentication,
        hosts,
        observeEvents,
        dispose() {
            if (disposal) return disposal;
            const releases = [...handles].map((handle) => handle.release());
            agentListeners.clear();
            workspaceListeners.clear();
            disposal = Promise.all(releases).then(() => undefined);
            return disposal;
        },
    };
})
