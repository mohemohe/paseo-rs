// `useActionScope` and `useActionHandler`, after upstream's `plugins/shortcuts/hooks.tsx`. A render
// lists the scopes and handlers of its component again, so the newest closures always answer.
((useRef, activate, handle) => {
    let activations = 0;
    return {
        useActionScope(name, options = {}) {
            const held = useRef(null);
            if (!(options.active ?? true)) held.current = null;
            else if (held.current?.name !== name) held.current = { name, order: ++activations };
            activate(name, held.current?.order ?? 0);
            return held.current;
        },
        useActionHandler(action, handler, options = {}) {
            const enabled = Boolean(options.enabled ?? true) && options.scope !== null;
            handle(action, handler, enabled, options.scope?.order ?? 0);
        },
    };
})
