// Composers: what `useComposer`, `useComposers` and `useNewWorkspace` return, and the controls
// that plugins draw in a composer's toolbar and on the New workspace screen, after upstream's
// `composer-items/model.ts`, `halves-model.ts`, `setup-model.ts` and `composer-control.tsx`.
((useRef, useState, useEffect, createElement, read, mounted, request, sourceTitle, failed) => {
    const COMPOSER_LOCKED = "The composer is locked while the agent is being created.";
    const SCREEN_LOCKED =
        "The New workspace screen is locked while the workspace is being created.";
    const SCREEN_MOVED = "The New workspace screen moved to another project or host; "
        + "this item belongs to the previous one.";
    const NO_COMPOSERS = Object.freeze([]);

    const freeze = (value) => {
        if (value !== null && typeof value === "object" && !Object.isFrozen(value))
            Object.values(Object.freeze(value)).forEach(freeze);
        return value;
    };
    const state = (kind, id) => {
        const text = read(kind, id);
        return text === null ? null : JSON.parse(text);
    };

    // `| 0` also makes it an integer in the engine, which the host's JSON needs.
    const offset = (value) => Math.max(0, Math.min(Number(value) || 0, 0x7fffffff)) | 0;
    const textSelection = (range) =>
        range ? { start: offset(range.start), end: offset(range.end) } : null;

    /** Sends one command; the host answers a refused one with its message. */
    async function send(composer, command) {
        const reply = await request({ composer, command });
        if (typeof reply?.error === "string") throw new Error(reply.error);
    }

    function createComposer(id, { locked, ...shown }) {
        const assertUnlocked = () => {
            if (state("composer", id)?.locked) throw new Error(COMPOSER_LOCKED);
        };
        const tell = (command) => {
            assertUnlocked();
            send(id, command).catch((error) => console.error(error));
        };
        const change = async (command) => {
            assertUnlocked();
            await send(id, command);
        };
        return Object.freeze({
            ...freeze(shown),
            setPrompt: (text) => tell({ kind: "setPrompt", text: String(text) }),
            insertText: (text) => tell({ kind: "insertText", text: String(text) }),
            focus: (options) =>
                send(id, { kind: "focus", selection: textSelection(options?.selection) }),
            addAttachment({ sourceId, item }) {
                const sourceName = sourceTitle(sourceId);
                if (sourceName === null) throw new Error(`Unknown attachment source: ${sourceId}`);
                tell({ kind: "addAttachment", sourceId, sourceTitle: sourceName, item });
            },
            removeAttachment: ({ sourceId, itemId }) =>
                tell({ kind: "removeAttachment", sourceId, itemId }),
            setProvider: (provider) => change({ kind: "setProvider", provider }),
            setModel: (model) => change({ kind: "setModel", model }),
            setMode: (mode) => change({ kind: "setMode", mode }),
            setThinking: (thinking) => change({ kind: "setThinking", thinking }),
            setOptions: (patch) => change({ kind: "setOptions", patch }),
            setMetadata: (patch) => change({ kind: "setMetadata", patch }),
        });
    }

    // A plugin gets one handle for each state of a composer, wherever it reads it from.
    const composers = new Map();
    function composer(id) {
        const text = read("composer", id);
        if (text === null) {
            composers.delete(id);
            return null;
        }
        let known = composers.get(id);
        if (known?.text !== text) {
            const handle = createComposer(id, JSON.parse(text));
            known = { text, handle, list: Object.freeze([handle]) };
            composers.set(id, known);
        }
        return known;
    }

    function resolve(selector) {
        const id = "agentId" in selector ? `agent:${selector.agentId}` : read("focused", "");
        return (id === null ? null : composer(id))?.list ?? NO_COMPOSERS;
    }

    function createNewWorkspace({ target, locked, ...shown }) {
        const change = async (command) => {
            const now = state("newWorkspace", "");
            if (now?.target !== target) throw new Error(SCREEN_MOVED);
            if (now.locked) throw new Error(SCREEN_LOCKED);
            await send(target, command);
        };
        return Object.freeze({
            ...freeze(shown),
            setIsolation: (isolation) => change({ kind: "setIsolation", isolation }),
            setBaseRef: (ref) => change({ kind: "setBaseRef", name: String(ref.name) }),
            setBranch: (name) => change({ kind: "setBranch", name }),
            setMetadata: (patch) => change({ kind: "setWorkspaceMetadata", patch }),
        });
    }

    let screen = null;
    function newWorkspace() {
        const text = read("newWorkspace", "");
        if (text === null) return null;
        if (screen?.text !== text)
            screen = { text, value: createNewWorkspace(JSON.parse(text)) };
        return screen.value;
    }

    /** What the item is mounted in. The last state stays while the item is being taken down. */
    function useMounted(kind, value, message) {
        const held = useRef(null);
        const id = mounted(kind);
        if (id === null) throw new Error(message);
        held.current = value(id) ?? held.current;
        if (held.current === null) throw new Error(message);
        return held.current;
    }

    /** A command that returns a promise keeps the control pending until it settles. */
    function useRun() {
        const pending = useState(false);
        const run = (invoke) => {
            try {
                const result = invoke();
                if (typeof result?.then !== "function") return;
                pending[1](true);
                Promise.resolve(result).catch(failed).finally(() => pending[1](false));
            } catch (error) {
                failed(error);
            }
        };
        return { pending: pending[0], run };
    }

    function Toggle({ title, icon, disabled = false, value, onValueChange }) {
        const { pending, run } = useRun();
        return createElement("ComposerControl", {
            control: "toggle",
            title,
            icon,
            disabled: disabled || pending,
            on: value === true,
            onPress: () => run(() => onValueChange({ value: !value })),
        });
    }

    function Action({ title, icon, disabled = false, onPress }) {
        const { pending, run } = useRun();
        return createElement("ComposerControl", {
            control: "action",
            title,
            icon,
            disabled: disabled || pending,
            onPress: () => run(() => onPress({})),
        });
    }

    const choice = ({ value, label, description }) => ({ value, label, description });

    function Select({ title, icon, disabled = false, value, options, onValueChange }) {
        const { pending, run } = useRun();
        return createElement("ComposerControl", {
            control: "select",
            title,
            icon,
            disabled: disabled || pending,
            value,
            options: options.map(choice),
            onSelect: (next) => run(() => onValueChange({ value: next })),
        });
    }

    const SEARCH_DEBOUNCE_MS = 200;

    /**
     * Searches while the list is open, once per settled query. The previous results stay while the
     * next ones load, and a search a newer one replaced is dropped.
     */
    function Combobox({ title, icon, disabled = false, value, search, onSelect }) {
        const { pending, run } = useRun();
        // Counts the openings, so opening again searches anew. 0 while closed.
        const opened = useState(0);
        const typed = useState("");
        const answer = useState({ query: null, items: [], error: null });
        const open = opened[0];
        const query = typed[0];
        useEffect(() => {
            if (!open) return undefined;
            let current = true;
            const settle = (next) => {
                if (current) answer[1]((shown) => ({ query, items: shown.items, error: null, ...next }));
            };
            const start = async () => {
                try {
                    settle({ items: await search({ query }) });
                } catch (error) {
                    settle({ items: [], error: String(error?.message ?? error) });
                }
            };
            const timer = query === "" ? void start() : setTimeout(start, SEARCH_DEBOUNCE_MS);
            return () => {
                current = false;
                if (timer !== undefined) clearTimeout(timer);
            };
        }, [open, query]);
        const { items, error } = answer[0];
        const show = (next) => {
            opened[1]((times) => (next ? times + 1 : 0));
            typed[1]("");
            answer[1]({ query: null, items: [], error: null });
        };
        return createElement("ComposerControl", {
            control: "combobox",
            title,
            icon,
            disabled: disabled || pending,
            value: value?.id ?? null,
            valueLabel: value?.label ?? null,
            options: items.map(({ id, label, description }) =>
                choice({ value: id, label, description })),
            searching: answer[0].query !== query,
            error,
            onOpenChange: show,
            onQueryChange: (next) => typed[1](next),
            onSelect: (id) => {
                const picked = items.find((item) => item.id === id);
                show(false);
                if (picked) run(() => onSelect({ item: picked }));
            },
        });
    }

    return {
        resolve,
        useComposers: resolve,
        useComposer: () => useMounted("composer", (id) => composer(id)?.handle,
            "useComposer must run inside a composer item"),
        useNewWorkspace: () => useMounted("newWorkspace", newWorkspace,
            "useNewWorkspace must run inside a New workspace item"),
        Toggle,
        Action,
        Select,
        Combobox,
    };
})
