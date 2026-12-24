// `HtmlFrame`: HTML in a page of its own (upstream `packages/app/src/html-frame`). The page is a
// native view the host lays over the "HtmlFrame" element. Everything it sends is untrusted: it can
// forge the private marker too, so internal messages only carry values that are clamped, cut, or
// checked against the token of the document.
((useState, useRef, useEffect, useLayoutEffect, createElement, post, listen, byteLength) => {
    const MARKER = "__paseoHtmlFrame";
    const MAX_BYTES = 4 * 1024 * 1024;
    const MAX_QUEUED = 50;
    const MAX_REPORTED_HEIGHT = 100000;
    const MAX_PAGE_ERRORS = 20;
    const MAX_ENTRIES = 32;

    const LABEL = "[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?";
    const ENTRY = new RegExp(
        `^(https|wss)://((?:\\*\\.)?${LABEL}(?:\\.${LABEL})+)(?::([0-9]{1,5}))?((?:/[A-Za-z0-9._~-]+)*/)?$`,
        "i",
    );

    function parseDomain(entry, kind) {
        const refused = (reason) => ({ reason });
        if (typeof entry !== "string") return refused("not a string");
        if (entry.length > 256) return refused("too long");
        const match = ENTRY.exec(entry);
        if (!match) {
            return refused('expected "https://host[:port][/path/]" with no other characters');
        }
        const [, rawScheme, rawHost, rawPort, path] = match;
        const scheme = rawScheme.toLowerCase();
        if (scheme === "wss" && kind === "resourceDomains") {
            return refused("resources load over https only");
        }
        const host = rawHost.toLowerCase();
        // A URL whose host ends in a number, hexadecimal included, is an IPv4 address.
        if (/^(?:[0-9]+|0x[0-9a-f]*)$/.test(host.slice(host.lastIndexOf(".") + 1))) {
            return refused("IP addresses are not allowed");
        }
        const port = rawPort === undefined ? undefined : Number(rawPort);
        if (port !== undefined && (port < 1 || port > 65535)) return refused("invalid port");
        if (path && path.split("/").some((segment) => segment === "." || segment === "..")) {
            return refused("path segments must not be . or ..");
        }
        return { source: `${scheme}://${host}${port ? `:${port}` : ""}${path ?? ""}` };
    }

    function parseList(entries, kind, dropped) {
        const accepted = [];
        if (entries === undefined) return accepted;
        if (!Array.isArray(entries)) {
            dropped.push({ list: kind, message: `${kind}: expected an array` });
            return accepted;
        }
        for (const entry of entries) {
            const { source, reason } = parseDomain(entry, kind);
            if (source !== undefined && accepted.includes(source)) continue;
            if (source !== undefined && accepted.length < MAX_ENTRIES) {
                accepted.push(source);
                continue;
            }
            const text = typeof entry === "string";
            const shown = text && entry.length > 80 ? `${entry.slice(0, 80)}…` : entry;
            const named = text ? JSON.stringify(shown) : `a ${typeof entry} value`;
            dropped.push({
                list: kind,
                ...(text ? { entry } : {}),
                message: `${kind}: dropped ${named} (${reason ?? `more than ${MAX_ENTRIES} entries`})`,
            });
        }
        return accepted;
    }

    const finite = (value) => (typeof value === "number" && Number.isFinite(value) ? value : undefined);

    // `measured` is the page's content height, or null before the first measure.
    function resolveSizing({ autoHeight, height, fill, scrollEnabled }, measured) {
        if (fill) return { fill: true, height: null, scrollEnabled: scrollEnabled ?? true };
        const explicit = finite(height);
        if (autoHeight === false || (autoHeight === undefined && explicit !== undefined)) {
            return { height: Math.max(0, explicit ?? 240), scrollEnabled: scrollEnabled ?? true };
        }
        const upper = Math.max(0, finite(autoHeight?.max) ?? 1400);
        const lower = finite(autoHeight?.min);
        const min = lower === undefined ? Math.min(80, upper) : Math.max(0, lower);
        const max = Math.max(min, upper);
        const content = measured ?? explicit ?? min;
        return {
            height: Math.min(max, Math.max(min, content)),
            // The frame does not scroll inside itself, unless its end would be cut off.
            scrollEnabled: scrollEnabled ?? (measured !== null && measured > max),
        };
    }

    const randomId = () =>
        Array.from({ length: 4 }, () =>
            Math.floor(Math.random() * 0x100000000).toString(16).padStart(8, "0"),
        ).join("");

    const report = (frame, error) => frame.props.onError?.(error);
    const refuse = (frame, direction, message) => report(frame, { type: "message", direction, message });

    // Messages posted before the page loaded wait for it: earlier it cannot have a listener.
    function postToPage(frame, value) {
        let text;
        try {
            text = JSON.stringify(value);
        } catch {}
        const refused = (reason) => refuse(frame, "outbound", `postMessage: ${reason}`);
        if (text === undefined) return refused("message is not JSON-serializable");
        if (byteLength(text) > MAX_BYTES) return refused("message is larger than 4 MB");
        if (frame.ready) return post(frame.id, text);
        if (frame.queue.length >= MAX_QUEUED) return refused("too many messages before the page loaded");
        frame.queue.push(text);
    }

    function receiveInternal(frame, message) {
        const { type } = message ?? {};
        if (type === "ready" && typeof message.token === "string") {
            if (message.token !== frame.token) return;
            frame.ready = true;
            for (const text of frame.queue.splice(0)) post(frame.id, text);
            frame.props.onLoad?.();
        } else if (type === "height" && finite(message.height) >= 0) {
            const height = Math.min(Math.ceil(message.height), MAX_REPORTED_HEIGHT);
            frame.setMeasured({ source: frame.source, height });
            frame.props.onContentHeight?.({ height });
        } else if (type === "error" && typeof message.message === "string") {
            if (frame.errors >= MAX_PAGE_ERRORS) return;
            frame.errors += 1;
            report(frame, { type: "script", message: message.message.slice(0, 500) });
        } else {
            refuse(frame, "inbound", "malformed internal message");
        }
    }

    // `kind` is what the host saw of the view: "message" with its text, "oversize" or "unload".
    function receive(frame, kind, text) {
        if (kind === "unload") {
            frame.ready = false;
            return;
        }
        if (kind === "oversize") return refuse(frame, "inbound", "page message is larger than 4 MB");
        let value;
        try {
            value = JSON.parse(text);
        } catch {
            return refuse(frame, "inbound", "page message is not JSON");
        }
        if (typeof value === "object" && value !== null && !Array.isArray(value) && MARKER in value) {
            receiveInternal(frame, value[MARKER]);
        } else {
            frame.props.onMessage?.(value);
        }
    }

    function HtmlFrame(props, ref) {
        const holder = useRef(null);
        const [measured, setMeasured] = useState(null);
        const frame = (holder.current ??= { id: randomId(), queue: [] });
        frame.props = props;
        frame.setMeasured = setMeasured;
        const html = String(props.html ?? "");
        // `csp` is usually a new object in each render; its content decides.
        const csp = JSON.stringify(props.csp ?? null);
        const source = `${html}\0${csp}`;
        if (frame.source !== source) {
            const domains = JSON.parse(csp) ?? {};
            frame.source = source;
            frame.token = randomId();
            frame.ready = false;
            frame.errors = 0;
            frame.dropped = [];
            frame.resources = parseList(domains.resourceDomains, "resourceDomains", frame.dropped);
            frame.connects = parseList(domains.connectDomains, "connectDomains", frame.dropped);
        }
        useLayoutEffect(() => {
            const set = (handle) => {
                if (typeof ref === "function") ref(handle);
                else if (ref) ref.current = handle;
            };
            set({ postMessage: (message) => postToPage(frame, message) });
            return () => set(null);
        }, [ref]);
        useEffect(() => {
            listen(frame.id, (kind, text) => receive(frame, kind, text));
            return () => listen(frame.id, null);
        }, []);
        useEffect(() => {
            for (const item of frame.dropped) report(frame, { type: "csp", ...item });
        }, [source]);
        const sizing = resolveSizing(props, measured?.source === source ? measured.height : null);
        const active = props.active !== false;
        if (active || frame.height === undefined) frame.height = sizing.height;
        const style = sizing.fill ? { flex: 1 } : { height: active ? sizing.height : frame.height };
        if (!active) return createElement("View", { testID: props.testID, style });
        return createElement("HtmlFrame", {
            testID: props.testID,
            style,
            frame: frame.id,
            token: frame.token,
            html,
            resourceSources: frame.resources,
            connectSources: frame.connects,
            scroll: sizing.scrollEnabled,
        });
    }
    return { $$typeof: "paseo.react.forwardRef", render: HtmlFrame };
})
