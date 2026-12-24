// File panels: the `PluginFile` a panel reads and writes through, and the `useFile*` hooks, after
// upstream's `file-panels/file/handle.ts` and the SDK's `client/file.ts`.
((useRef, useState, useEffect, createElement, request, watch, decode, encode) => {
    class PluginFileConflictError extends Error {
        constructor(message = "The file changed on disk.") {
            super(message);
            this.name = "PluginFileConflictError";
        }
    }
    class PluginFileDeletedError extends Error {
        constructor(message = "The file was deleted.") {
            super(message);
            this.name = "PluginFileDeletedError";
        }
    }

    const versionKey = (version) => version.revision ?? `${version.size}:${version.modifiedAt}`;

    /** Sends one request; the host answers a failed one with its message. */
    async function call(input) {
        const reply = await request(input);
        if (typeof reply.error === "string") throw new Error(reply.error);
        return reply;
    }

    /**
     * The handle remembers the version it last read or wrote, and writes only over that version.
     * Watchers hear of each other version once. A deletion is reported only after a read confirms
     * it, so a program that removes the file and writes it back does not look like one.
     */
    class FileHandle {
        constructor({ cwd, path, absolutePath }) {
            const handle = this;
            this.target = { cwd, path };
            this.absolutePath = absolutePath;
            this.watchers = new Set();
            this.seen = new Set();
            this.stat = null;
            this.latest = null;
            this.base = null;
            this.deleted = false;
            this.confirming = false;
            this.hasBom = false;
            this.writes = Promise.resolve();
            this.writing = 0;
            this.held = null;
            this.resume = null;
            this.currentUrl = null;
            this.disposed = false;
            this.file = {
                get path() { return handle.absolutePath; },
                get name() { return handle.absolutePath.split(/[\\/]/).pop() ?? ""; },
                get extension() {
                    const dot = this.name.lastIndexOf(".");
                    return dot < 0 ? "" : this.name.slice(dot + 1).toLowerCase();
                },
                get size() { return handle.stat?.size ?? 0; },
                get modifiedAt() { return handle.stat?.modifiedAt ?? ""; },
                get mimeType() { return handle.stat?.mimeType ?? "application/octet-stream"; },
                readText: async () => {
                    const { bytes } = await handle.read();
                    handle.hasBom = bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf;
                    return decode(bytes);
                },
                readBytes: async () => (await handle.read()).bytes,
                url: () => handle.url(),
                writeText: (text, options) =>
                    handle.write(handle.hasBom ? `\uFEFF${text}` : String(text), options),
                writeBytes: (bytes, options) => handle.write(bytes, options),
                watch(listener) {
                    handle.watchers.add(listener);
                    return () => { handle.watchers.delete(listener); };
                },
            };
        }

        /** Follows the file on disk; `ready` runs once its stat, or why there is none, is known. */
        observe(ready) {
            const settle = (error) => {
                if (this.stat || this.disposed) return;
                this.error = error;
                ready();
            };
            const stop = watch(
                this.target,
                (observation) => {
                    if (this.disposed) return;
                    const first = this.stat === null;
                    if (observation.status !== "ready") {
                        settle(observation.status === "missing"
                            ? new PluginFileDeletedError() : new Error(observation.error));
                    }
                    this.receive(observation);
                    if (first && this.stat) ready();
                },
                (closed) => { if (closed.error) settle(closed.error); });
            stop.ready.catch(() => {});
            return () => { stop(); };
        }

        /** The tab was closed, and with it whatever the panel still wants to write. */
        dispose() {
            this.disposed = true;
            this.watchers.clear();
            this.hold(false);
        }

        /** Holds writes while the tab asks whether to discard unsaved changes. */
        hold(holding) {
            if (holding === (this.held !== null)) return;
            if (holding) {
                this.held = new Promise((resolve) => { this.resume = resolve; });
            } else {
                this.resume();
                this.held = this.resume = null;
            }
        }

        /**
         * The file was renamed. The tab and its panel follow it, edits included. The version it
         * last read stays, so a change made by another program still conflicts.
         */
        retarget({ cwd, path, absolutePath }) {
            if (cwd === this.target.cwd && path === this.target.path) return;
            this.target = { cwd, path };
            this.absolutePath = absolutePath;
            this.latest = null;
            this.currentUrl = null;
        }

        receive(observation) {
            this.latest = observation;
            if (observation.status === "ready") {
                this.stat = observation;
                if (!this.base) this.adopt(observation);
            }
            this.notifyChange(observation);
        }

        /** Tells watchers about a disk version this handle did not read or write itself. */
        notifyChange(observation) {
            if (this.writing > 0 || observation.status === "error") return;
            if (observation.status === "ready") this.notifyVersion(observation);
            else if (!this.deleted) void this.confirmDeletion();
        }

        notifyVersion(version) {
            const key = versionKey(version);
            const restored = this.deleted;
            this.deleted = false;
            if (this.seen.has(key) && !restored) return;
            this.seen.add(key);
            this.emit({ type: "changed" });
        }

        async confirmDeletion() {
            if (this.confirming) return;
            this.confirming = true;
            const contents = await call({ kind: "read", ...this.target }).catch(() => null);
            this.confirming = false;
            if (this.disposed || this.writing > 0 || this.deleted) return;
            if (contents) {
                this.notifyVersion(contents);
            } else if (this.latest?.status === "missing") {
                this.deleted = true;
                this.emit({ type: "deleted" });
            }
        }

        emit(event) {
            for (const watcher of [...this.watchers]) watcher(event);
        }

        async read() {
            this.assertOpen();
            await this.writes;
            const contents = await call({ kind: "read", ...this.target });
            this.assertOpen();
            this.adopt(contents);
            return contents;
        }

        async url() {
            if (this.currentUrl && this.stat && this.currentUrl.key === versionKey(this.stat))
                return this.currentUrl.url;
            const contents = await this.read();
            const url = `data:${this.file.mimeType};base64,${encode(contents.bytes)}`;
            this.currentUrl = { key: versionKey(contents), url };
            return url;
        }

        write(content, options) {
            const write = this.writes.then(() => this.performWrite(content, options?.force === true));
            this.writes = write.catch(() => undefined);
            return write;
        }

        async performWrite(content, force) {
            this.assertOpen();
            if (this.held) await this.held;
            this.assertOpen();
            this.writing += 1;
            try {
                const body = typeof content === "string"
                    ? { content } : { content: encode(content), contentEncoding: "base64" };
                let expected = force ? this.stat ?? this.base : this.base;
                for (let attempt = 0; ; attempt += 1) {
                    if (!expected) throw new PluginFileConflictError();
                    const result = await call({
                        kind: "write",
                        ...this.target,
                        ...body,
                        expectedModifiedAt: expected.modifiedAt,
                        expectedRevision: expected.revision,
                    });
                    if (result.status === "written") return this.adopt(result);
                    const disk = result.version;
                    if (force && attempt === 0 && disk.status === "ready") {
                        expected = disk;
                        continue;
                    }
                    if (disk.status === "missing") throw new PluginFileDeletedError();
                    throw new PluginFileConflictError();
                }
            } finally {
                this.writing -= 1;
                // What arrived during the write may be its own version, so it waited for it.
                if (this.latest && !this.disposed) this.notifyChange(this.latest);
            }
        }

        /** Records a version this handle read or wrote, so its observation does not notify. */
        adopt({ size, modifiedAt, revision }) {
            this.base = { size, modifiedAt, revision };
            this.seen.add(versionKey(this.base));
            if (this.stat && versionKey(this.stat) !== versionKey(this.base))
                this.stat = { ...this.stat, ...this.base };
        }

        assertOpen() {
            if (this.disposed) throw new Error("The file tab was closed.");
        }
    }

    /** The host's functions are not enumerable, so a spread would lose them. */
    const own = (object) =>
        Object.fromEntries(Object.getOwnPropertyNames(object).map((name) => [name, object[name]]));

    /**
     * The `tab` a panel gets. Panels list its functions as effect dependencies, so they never
     * change; the object does when its state does.
     */
    function usePanelTab(tab) {
        // Plugins may patch the iterators that a destructured pair goes through.
        const pair = useState(() => tab.state);
        const state = pair[0];
        const held = useRef(null);
        held.current ??= {
            ...own(tab),
            state,
            setState: (next) => {
                pair[1](() => next);
                tab.setState(next);
            },
        };
        if (held.current.state !== state) held.current = { ...held.current, state };
        return held.current;
    }

    /** The panel's persisted state, or the default while it is missing or does not parse. */
    function useTabState(tab, schema, defaultState) {
        const held = useRef(null);
        if (!held.current || held.current.schema !== schema || held.current.state !== tab.state) {
            const parsed = schema.safeParse(tab.state);
            held.current = { schema, state: tab.state, parsed };
        }
        const { parsed } = held.current;
        const setState = useRef((next) => tab.setState(next)).current;
        return [parsed.success ? parsed.data : defaultState, setState];
    }

    /**
     * What the host mounts for a workspace or agent panel. The panel is called rather than
     * nested, so that what it awaits at first can settle before its first tree is shown.
     */
    const workspacePanel = (Component) => (input) => {
        const props = own(input);
        // Without a workspace there is no tab.
        if (!props.tab) return Component(props);
        return Component({ ...props, tab: usePanelTab(props.tab) });
    };

    /** What the host mounts for a file panel: it hands `Component` the tab and the file. */
    const filePanel = (Component) => (input) => {
        const { target, tab: hostTab, closed, holdWrites, ...props } = own(input);
        const tab = usePanelTab(hostTab);
        const held = useRef(null);
        const [, refresh] = useState(0);
        held.current ??= new FileHandle(target);
        const handle = held.current;
        handle.retarget(target);
        handle.hold(holdWrites);
        useEffect(
            () => handle.observe(() => refresh((count) => count + 1)),
            [target.cwd, target.path],
        );
        // Another panel may take over the tab: what this one writes in its cleanup still counts.
        useEffect(() => () => {
            if (closed()) return handle.dispose();
            handle.watchers.clear();
            handle.hold(false);
        }, []);
        if (handle.stat)
            return createElement(Component, { ...props, file: handle.file, tab });
        return handle.error
            ? createElement("Text", { style: { padding: 16 } }, handle.error.message) : null;
    };

    function useFileRead(file, read) {
        const [state, setState] = useState(() => ({ file, read, state: { status: "loading" } }));
        useEffect(() => {
            let generation = 0;
            let active = true;
            const publish = (next) => setState({ file, read, state: next });
            const load = async () => {
                const current = ++generation;
                let next;
                try {
                    next = { status: "ready", value: await file[read]() };
                } catch (error) {
                    next = {
                        status: "error",
                        error: error instanceof Error ? error : new Error(String(error)),
                    };
                }
                if (active && current === generation) publish(next);
            };
            void load();
            const unwatch = file.watch((event) => {
                if (event.type === "changed") return void load();
                generation += 1;
                publish({ status: "error", error: new PluginFileDeletedError() });
            });
            return () => {
                active = false;
                unwatch();
            };
        }, [file, read]);
        return state.file === file && state.read === read ? state.state : { status: "loading" };
    }
    const fileHook = (read, field) => (file) => {
        const state = useFileRead(file, read);
        return state.status === "ready" ? { status: "ready", [field]: state.value } : state;
    };

    return {
        filePanel,
        workspacePanel,
        useTabState,
        PluginFileConflictError,
        PluginFileDeletedError,
        useFileText: fileHook("readText", "text"),
        useFileBytes: fileHook("readBytes", "bytes"),
        useFileUrl: fileHook("url", "url"),
    };
})
