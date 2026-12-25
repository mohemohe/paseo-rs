// The directory a plugin reads with `useWorkspaces`, `useAgent` and so on, after upstream's
// `client-state.tsx`, `query.ts` and `refs.ts`.
((useRef, revision, read, readHost, watch, shallowEqual) => {
    const references = new Map();
    const reference = ([kind, hostId, id]) => {
        const key = JSON.stringify([hostId, id]);
        const known = `${kind}:${key}`;
        let ref = references.get(known);
        if (!ref) references.set(known, ref = Object.freeze({ kind, key, hostId, id }));
        return ref;
    };
    const freeze = (value) => {
        if (value !== null && typeof value === "object" && !Object.isFrozen(value))
            Object.values(Object.freeze(value)).forEach(freeze);
        return value;
    };
    const REFERENCES = ["ref", "project", "workspace", "parentAgent", "parentWorkspace"];
    const parse = (text) => {
        const entity = JSON.parse(text);
        for (const name of REFERENCES) if (entity[name]) entity[name] = reference(entity[name]);
        return freeze(entity);
    };
    const sameSequence = (left, right) =>
        left.length === right.length && left.every((item, index) => item === right[index]);

    let seen;
    let ownHost = "";
    let terminalErrors = new Map();
    const kinds = {};
    /** The entities of `kind`; one the host did not change stays the same object. */
    function list(kind) {
        const now = revision(kind);
        if (seen !== now) {
            seen = now;
            // By index: a plugin may have hooked the array iterator.
            const published = read();
            const texts = published[0];
            terminalErrors = new Map(JSON.parse(published[1]));
            ownHost = published[2];
            for (const name of Object.keys(texts)) {
                const old = kinds[name] ?? { byText: new Map(), items: Object.freeze([]) };
                const byText = new Map(
                    texts[name].map((text) => [text, old.byText.get(text) ?? parse(text)]));
                const items = Object.freeze([...byText.values()]);
                kinds[name] = {
                    byText,
                    items: sameSequence(old.items, items) ? old.items : items,
                };
            }
        }
        return kinds[kind]?.items ?? [];
    }

    /** `target` is a ref, or the id of an entity of this host. */
    function find(kind, target) {
        const entities = list(kind);
        const id = typeof target === "string" ? target : target?.id;
        const host = typeof target === "string" ? ownHost || undefined : target?.hostId;
        if (kind === "terminals" && terminalErrors.has(host))
            throw new Error(terminalErrors.get(host));
        return entities.find((entity) =>
            entity.ref.id === id && (host === undefined || entity.hostId === host)) ?? null;
    }

    /** The component that renders draws again once `selected`, of the `seen` entity, is old. */
    function watchEntity(kind, target, seen, selected, selector, equals) {
        watch(kind, () => {
            const entity = find(kind, target);
            if (entity === seen) return false;
            const next = entity && typeof selector === "function" ? selector(entity) : entity;
            return !(typeof equals === "function" ? equals : shallowEqual)(selected, next);
        });
    }

    const groupKeys = (value) => typeof value === "string" || "key" in value ? [value] : value;

    function compareValues(left, right, direction) {
        if (Object.is(left, right)) return 0;
        if (left === null || left === undefined) return 1;
        if (right === null || right === undefined) return -1;
        if (typeof left === "number" && typeof right === "number")
            return (left - right) * direction;
        return String(left).localeCompare(String(right)) * direction;
    }

    function createCollectionQuery() {
        let previousItems = Object.freeze([]);
        let previousGroups = Object.freeze([]);
        return (snapshots, query) => {
            const items = snapshots.filter((item) =>
                (!query.hosts || query.hosts.includes(item.hostId))
                && (!query.where || query.where(item)));
            const order = query.orderBy;
            if (typeof order === "function") items.sort(order);
            else if (order !== undefined) {
                const field = typeof order === "object" ? order[0] : order;
                const direction = typeof order === "object" && order[1] === "desc" ? -1 : 1;
                items.sort((a, b) => compareValues(a[field], b[field], direction));
            }
            if (!query.groupBy) {
                const refs = items.map((item) => item.ref);
                if (!sameSequence(previousItems, refs)) previousItems = Object.freeze(refs);
                return previousItems;
            }
            const groups = new Map();
            for (const item of items) {
                const seenKeys = new Set();
                for (const value of groupKeys(query.groupBy(item))) {
                    const { key, title = null, color = null } =
                        typeof value === "string" ? { key: value } : value;
                    if (seenKeys.has(key)) continue;
                    seenKeys.add(key);
                    if (!groups.has(key)) groups.set(key, { key, title, color, items: [] });
                    groups.get(key).items.push(item.ref);
                }
            }
            const old = new Map(previousGroups.map((group) => [group.key, group]));
            const next = [...groups.values()].map((group) => {
                const previous = old.get(group.key);
                return previous && previous.title === group.title
                    && previous.color === group.color && sameSequence(previous.items, group.items)
                    ? previous
                    : Object.freeze({ ...group, items: Object.freeze(group.items) });
            });
            if (!sameSequence(previousGroups, next)) previousGroups = Object.freeze(next);
            return previousGroups;
        };
    }

    /** The entities a query is about, unless one of its hosts cannot list them. */
    function queried(kind, { hosts }) {
        const entities = list(kind);
        if (kind === "terminals")
            for (const [host, error] of terminalErrors)
                if (!hosts || hosts.includes(host)) throw new Error(error);
        return entities;
    }

    const collection = (kind) => (query = {}) => {
        const project = useRef(null);
        project.current ??= createCollectionQuery();
        const select = project.current;
        const selected = select(queried(kind, query), query);
        watch(kind, () => select(queried(kind, query), query) !== selected);
        return selected;
    };

    let own = Object.freeze([]);
    return {
        find,
        watchEntity,
        reference,
        useWorkspaces: collection("workspaces"),
        useAgents: collection("agents"),
        useProjects: collection("projects"),
        useTerminals: collection("terminals"),
        /** Until the hosts are known, the one of the plugin, which its components show. */
        useHosts() {
            const hosts = list("hosts");
            watch("hosts", () => list("hosts") !== hosts);
            if (hosts.length) return hosts;
            const [serverId, label] = readHost();
            if (own[0]?.serverId !== serverId || own[0]?.label !== label) {
                own = Object.freeze(
                    serverId ? [Object.freeze({ serverId, label, status: "online" })] : []);
            }
            return own;
        },
    };
})
