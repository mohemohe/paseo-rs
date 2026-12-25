// The APIs that `getPaseoClient` lends of the hosts other than the plugin's own, after upstream's
// `createPluginHosts`: one per host, until the plugin disposes it or the host is removed.
((createApi, native, connected) => {
    const clients = new Map();
    return {
        client(serverId) {
            const lent = clients.get(serverId);
            if (lent) return lent;
            const link = native.connect(serverId, () => {}, () => {});
            link.ready.catch(() => {});
            // Upstream's `requireOnline`: what goes on keeps going when the host comes back.
            const online = Object.fromEntries(Object.entries(native).map(([name, call]) =>
                [name, (...args) => { connected(serverId); return call(...args); }]));
            const api = createApi(online, { connection: { id: link.id, serverId } });
            const client = {
                ...api,
                async dispose() {
                    if (clients.get(serverId) === client) clients.delete(serverId);
                    try {
                        await api.dispose();
                    } finally {
                        await link.release();
                    }
                },
            };
            clients.set(serverId, client);
            return client;
        },
        /** Lets go of the hosts that are not in `serverIds`. */
        keep(serverIds) {
            for (const [serverId, client] of [...clients])
                if (!serverIds.includes(serverId))
                    client.dispose().catch((error) => console.error("Paseo host cleanup failed", error));
        },
    };
})
