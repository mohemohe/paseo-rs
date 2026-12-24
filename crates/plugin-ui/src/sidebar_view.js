// Upstream `plugins/sidebar-view/selection.ts` and the props of `plugins/sidebar-view/index.tsx`.
((pluginId, { find, reference }, isRegistered, isStopped, emit, warn) => {
    /** `default` or `<plugin>/<view>`; null until the host has told it. */
    let selection = null;
    const listeners = new Set();
    let loaded;
    const ready = new Promise((resolve) => { loaded = resolve; });

    function publish(next) {
        if (next === selection) return;
        selection = next;
        loaded();
        for (const listener of [...listeners]) {
            if (!listeners.has(listener) || isStopped()) continue;
            try {
                listener();
            } catch (error) {
                warn(`[Plugins] Sidebar view listener failed for ${pluginId}`, error);
            }
        }
    }

    function known(viewId) {
        if (typeof viewId !== "string") return null;
        const id = viewId.trim();
        if (id === "default") return id;
        return id && isRegistered(id) ? `${pluginId}/${id}` : null;
    }

    function assertActive() {
        if (isStopped()) throw new Error("Plugin has stopped");
    }

    async function commit(viewId, next) {
        assertActive();
        if (typeof viewId !== "string") throw new Error("Sidebar view id must be a string");
        const target = known(viewId);
        if (!target) throw new Error(`Sidebar view "${viewId}" is not registered by this plugin`);
        await ready;
        assertActive();
        const value = next(target);
        if (value === selection) return;
        emit("select", value);
        publish(value);
    }

    const select = (viewId) => commit(viewId, (target) => target);
    const controller = Object.freeze({
        isActive(viewId) {
            const target = known(viewId);
            return !isStopped() && target !== null && selection === target;
        },
        select,
        selectDefault: () => select("default"),
        toggle: (viewId) =>
            commit(viewId, (target) => (selection === target ? "default" : target)),
        subscribe(listener) {
            if (typeof listener !== "function")
                throw new Error("sidebarView.subscribe takes a listener function");
            if (isStopped()) return () => {};
            // The same function can be subscribed twice.
            const own = () => listener();
            listeners.add(own);
            return () => { listeners.delete(own); };
        },
    });

    function entity(kind, ref) {
        let found = null;
        try {
            found = find(`${kind}s`, ref);
        } catch {
            // The host cannot list its terminals.
        }
        if (!found) emit("unavailable", kind);
        return found;
    }
    const navigation = Object.freeze({
        openWorkspace: (ref) => emit("workspace", ref.id, ref.hostId),
        openAgent(ref) {
            if (entity("agent", ref)) emit("agent", ref.id, ref.hostId);
        },
        openTerminal(ref) {
            const terminal = entity("terminal", ref);
            if (terminal) emit("terminal", ref.id, ref.hostId, terminal.workspace.id);
        },
        openProject(ref) {
            if (entity("project", ref)) emit("project", ref.id, ref.hostId);
        },
    });
    // It closes the drawer that small screens show the sidebar in; here it is always docked.
    const dismiss = () => {};

    let active = Object.freeze({ workspace: null, agent: null });
    function props(hostId, workspaceId, agentId) {
        const refer = (kind, id) => (id ? reference([kind, hostId, id]) : null);
        const workspace = refer("workspace", workspaceId);
        const agent = workspace && refer("agent", agentId);
        if (active.workspace !== workspace || active.agent !== agent)
            active = Object.freeze({ workspace, agent });
        return { active, navigation, dismiss };
    }

    return { controller, publish, props };
})
