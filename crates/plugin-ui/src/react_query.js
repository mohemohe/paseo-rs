// The part of @tanstack/react-query 5 plugins read data with: `useQuery` and `useQueryClient`.
// One client serves the whole plugin, as the host app provides it.
((useReducer, useRef, useEffect) => {
    const GC_TIME = 5 * 60 * 1000;
    const queries = new Map();
    const noop = () => {};
    const resolve = (value, query) => typeof value === "function" ? value(query) : value;

    function hashKey(key) {
        return JSON.stringify(key, (_, value) =>
            value !== null && typeof value === "object" && !Array.isArray(value)
                ? Object.fromEntries(Object.keys(value).sort().map((name) => [name, value[name]]))
                : value);
    }

    function partialMatch(key, filter) {
        if (key === filter) return true;
        if (!key || !filter || typeof key !== "object" || typeof filter !== "object") return false;
        return Object.keys(filter).every((name) => partialMatch(key[name], filter[name]));
    }

    function sameData(previous, next) {
        if (previous === next) return true;
        if (!previous || !next || typeof previous !== "object" || typeof next !== "object")
            return false;
        try {
            // Class instances such as Map print as `{}`, so only plain data is compared.
            return isPlain(previous) && isPlain(next) && hashKey(previous) === hashKey(next);
        } catch {
            return false;
        }
    }

    function isPlain(value) {
        if (value === undefined) return false;
        if (value === null || typeof value !== "object") return typeof value !== "function";
        if (Array.isArray(value)) return value.every(isPlain);
        const prototype = Object.getPrototypeOf(value);
        return (prototype === Object.prototype || prototype === null)
            && Object.values(value).every(isPlain);
    }

    class Query {
        constructor(queryKey, queryHash) {
            this.queryKey = queryKey;
            this.queryHash = queryHash;
            this.options = {};
            this.observers = new Set();
            this.run = null;
            this.state = {
                data: undefined, dataUpdatedAt: 0, error: null, errorUpdatedAt: 0,
                fetchFailureCount: 0, fetchFailureReason: null,
                status: "pending", fetchStatus: "idle", isInvalidated: false,
            };
        }

        update(patch) {
            this.state = { ...this.state, ...patch };
            for (const observer of [...this.observers]) observer.render();
        }

        setData(data, updatedAt) {
            this.update({
                data: sameData(this.state.data, data) ? this.state.data : data,
                dataUpdatedAt: updatedAt ?? Date.now(),
                error: null, status: "success", isInvalidated: false,
            });
            return this.state.data;
        }

        isStale(staleTime) {
            const { data, dataUpdatedAt, isInvalidated } = this.state;
            const time = resolve(staleTime, this) ?? 0;
            if (data === undefined) return true;
            if (time === "static") return false;
            return isInvalidated || Date.now() - dataUpdatedAt >= time;
        }

        isActive() {
            return [...this.observers].some((observer) => observer.enabled());
        }

        cancel() {
            const run = this.run;
            if (!run) return;
            this.run = null;
            run.controller.abort();
            run.reject(new Error("CancelledError"));
        }

        fetch(options, cancelRefetch) {
            if (this.run) {
                if (!cancelRefetch || this.state.data === undefined) return this.run.promise;
                this.cancel();
            }
            if (options) this.options = options;
            const { queryFn, retry = 3, retryDelay, meta } = this.options;
            const run = { controller: new AbortController() };
            run.promise = new Promise((resolve, reject) => Object.assign(run, { resolve, reject }));
            run.promise.catch(noop);
            this.run = run;
            this.update({
                fetchStatus: "fetching", fetchFailureCount: 0, fetchFailureReason: null,
                ...(this.state.data === undefined ? { error: null, status: "pending" } : {}),
            });
            const attempt = async (failures) => {
                try {
                    if (typeof queryFn !== "function")
                        throw new Error(`Missing queryFn: '${this.queryHash}'`);
                    const data = await queryFn({
                        client, meta, queryKey: this.queryKey, signal: run.controller.signal,
                    });
                    if (this.run !== run) return;
                    if (data === undefined) throw new Error(`${this.queryHash} data is undefined`);
                    this.run = null;
                    this.state = {
                        ...this.state,
                        fetchStatus: "idle", fetchFailureCount: 0, fetchFailureReason: null,
                    };
                    run.resolve(this.setData(data));
                } catch (error) {
                    if (this.run !== run) return;
                    const again = typeof retry === "function"
                        ? retry(failures, error)
                        : retry === true || failures < retry;
                    if (!again || run.retryCancelled) return this.fail(run, failures + 1, error);
                    const delay = typeof retryDelay === "function"
                        ? retryDelay(failures, error)
                        : retryDelay ?? Math.min(1000 * 2 ** failures, 30000);
                    this.update({ fetchFailureCount: failures + 1, fetchFailureReason: error });
                    setTimeout(() => {
                        if (this.run !== run) return;
                        if (run.retryCancelled) this.fail(run, failures + 1, error);
                        else attempt(failures + 1);
                    }, delay);
                }
            };
            attempt(0);
            return run.promise;
        }

        fail(run, failures, error) {
            this.run = null;
            this.update({
                error, errorUpdatedAt: Date.now(), status: "error", fetchStatus: "idle",
                fetchFailureCount: failures, fetchFailureReason: error, isInvalidated: true,
            });
            run.reject(error);
        }

        observe(observer) {
            clearTimeout(this.gc);
            if (this.run) this.run.retryCancelled = false;
            this.observers.add(observer);
            return () => {
                this.observers.delete(observer);
                if (this.observers.size > 0) return;
                if (this.run) this.run.retryCancelled = true;
                this.collectLater();
            };
        }

        collectLater() {
            clearTimeout(this.gc);
            const time = this.options.gcTime ?? GC_TIME;
            if (time === Infinity) return;
            this.gc = setTimeout(() => {
                if (this.observers.size > 0) return;
                if (this.run) this.collectLater();
                else if (queries.get(this.queryHash) === this) queries.delete(this.queryHash);
            }, time);
        }
    }

    function build(queryKey) {
        const hash = hashKey(queryKey);
        let query = queries.get(hash);
        if (!query) {
            query = new Query(queryKey, hash);
            queries.set(hash, query);
            query.collectLater();
        }
        return query;
    }

    function findAll({ queryKey, exact, type = "all", predicate } = {}) {
        return [...queries.values()].filter((query) =>
            (!queryKey || (exact
                ? query.queryHash === hashKey(queryKey)
                : partialMatch(query.queryKey, queryKey)))
            && (type === "all" || query.isActive() === (type === "active"))
            && (!predicate || predicate(query)));
    }

    const client = {
        getQueryData: (queryKey) => queries.get(hashKey(queryKey))?.state.data,
        getQueryState: (queryKey) => queries.get(hashKey(queryKey))?.state,
        setQueryData(queryKey, updater, options) {
            const data = resolve(updater, client.getQueryData(queryKey));
            return data === undefined ? undefined : build(queryKey).setData(data, options?.updatedAt);
        },
        async fetchQuery(options) {
            const query = build(options.queryKey);
            if (!query.isStale(options.staleTime)) return query.state.data;
            return query.fetch({ retry: false, ...options });
        },
        prefetchQuery: (options) => client.fetchQuery(options).then(noop, noop),
        async refetchQueries(filters, options) {
            const found = findAll(filters).filter((query) =>
                query.observers.size === 0 ? query.options.queryFn : query.isActive());
            await Promise.all(found.map((query) => {
                const fetched = query.fetch(undefined, options?.cancelRefetch ?? true);
                return options?.throwOnError ? fetched : fetched.catch(noop);
            }));
        },
        async invalidateQueries(filters, options) {
            for (const query of findAll(filters)) query.update({ isInvalidated: true });
            if (filters?.refetchType === "none") return;
            const type = filters?.refetchType ?? filters?.type ?? "active";
            await client.refetchQueries({ ...filters, type }, options);
        },
        async cancelQueries(filters) {
            for (const query of findAll(filters)) {
                if (!query.run) continue;
                query.cancel();
                query.update({ fetchStatus: "idle" });
            }
        },
        removeQueries(filters) {
            for (const query of findAll(filters)) {
                clearTimeout(query.gc);
                query.cancel();
                queries.delete(query.queryHash);
            }
        },
    };

    function useQueryClient() {
        return client;
    }

    function useQuery(options) {
        const [, render] = useReducer((count) => count + 1, 0);
        const ref = useRef(null);
        const query = build(options.queryKey);
        if (query.state.data === undefined && !query.run && options.initialData !== undefined) {
            const data = resolve(options.initialData);
            if (data !== undefined) {
                Object.assign(query.state, {
                    data, status: "success",
                    dataUpdatedAt: resolve(options.initialDataUpdatedAt) ?? Date.now(),
                });
            }
        }
        const enabled = resolve(options.enabled, query) !== false;
        if (!ref.current) {
            const observer = {
                render,
                enabled: () => observer.isEnabled,
                refetch: async (settings) => {
                    const fetched = observer.query.fetch(
                        observer.options, settings?.cancelRefetch ?? true);
                    if (settings?.throwOnError) await fetched;
                    else await fetched.catch(noop);
                    return observer.result();
                },
            };
            ref.current = observer;
        }
        const observer = ref.current;
        observer.query = query;
        observer.options = options;
        observer.isEnabled = enabled;
        // Fetch options such as `queryFn` close over the latest render.
        query.options = { ...query.options, ...options };

        // The first render already reports the fetch its effect is about to start.
        const mounting = observer.mounted !== query || observer.wasEnabled !== enabled;
        const onMount = resolve(options.refetchOnMount, query) ?? true;
        const starts = enabled && mounting && (query.state.data === undefined
            || onMount === "always" || (onMount !== false && query.isStale(options.staleTime)));

        observer.result = () => createResult(observer, false);

        useEffect(() => {
            observer.mounted = query;
            observer.wasEnabled = enabled;
            const release = query.observe(observer);
            if (starts) query.fetch(observer.options).catch(noop);
            // The query may have changed between the render and this effect.
            else render();
            return () => {
                observer.mounted = null;
                release();
            };
        }, [query, enabled]);

        const interval = enabled ? resolve(options.refetchInterval, query) : false;
        useEffect(() => {
            if (!(interval > 0) || interval === Infinity) return;
            const timer = setInterval(
                () => { query.fetch(observer.options).catch(noop); }, interval);
            return () => clearInterval(timer);
        }, [query, interval]);

        return createResult(observer, starts);
    }

    function createResult(observer, starts) {
        const { query, options } = observer;
        const { state } = query;
        let { data, status, error } = state;
        let isPlaceholderData = false;
        if (starts && data === undefined) [status, error] = ["pending", null];
        if (data === undefined && status === "pending" && options.placeholderData !== undefined) {
            data = typeof options.placeholderData === "function"
                ? options.placeholderData(observer.lastData, observer.lastQuery)
                : options.placeholderData;
            isPlaceholderData = data !== undefined;
            if (isPlaceholderData) status = "success";
        } else if (data !== undefined) {
            observer.lastData = data;
            observer.lastQuery = query;
        }
        if (options.select && data !== undefined) {
            const last = observer.selected;
            if (last && last.source === data && last.select === options.select) {
                data = last.data;
            } else {
                try {
                    const selected = options.select(data);
                    observer.selected = {
                        source: data, select: options.select,
                        data: last && sameData(last.data, selected) ? last.data : selected,
                    };
                    data = observer.selected.data;
                } catch (selectError) {
                    [data, status, error] = [last?.data, "error", selectError];
                }
            }
        }
        const fetchStatus = starts ? "fetching" : state.fetchStatus;
        const isFetching = fetchStatus === "fetching";
        const isPending = status === "pending";
        const isError = status === "error";
        return {
            data, error, status, fetchStatus, isFetching, isPending, isError, isPlaceholderData,
            isSuccess: status === "success",
            isLoading: isFetching && isPending,
            isInitialLoading: isFetching && isPending,
            isRefetching: isFetching && !isPending,
            isLoadingError: isError && data === undefined,
            isRefetchError: isError && data !== undefined,
            isPaused: false,
            isStale: observer.isEnabled && query.isStale(options.staleTime),
            isFetched: state.dataUpdatedAt > 0 || state.errorUpdatedAt > 0,
            isEnabled: observer.isEnabled,
            dataUpdatedAt: state.dataUpdatedAt,
            errorUpdatedAt: state.errorUpdatedAt,
            failureCount: state.fetchFailureCount,
            failureReason: state.fetchFailureReason,
            refetch: observer.refetch,
        };
    }

    return { useQuery, useQueryClient };
})
