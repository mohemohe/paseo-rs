// Run by the ignored node_evaluates_client_factories test.
const assert = require("node:assert/strict");
const jsx = (type, props) => ({ type, props });
const react = { useMemo: fn => fn(), useCallback: fn => fn };
const hosts = {
    react,
    "react-native": { Text: "Text", View: "View", Pressable: "Pressable" },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    "@getpaseo/plugin": { defineRpc: def => def },
    "@getpaseo/plugin/client": { useWorkspace: () => ({}), useRpc: () => () => {} },
    "@getpaseo/plugin/client/ui": { Markdown: "Markdown", ExternalLink: "ExternalLink" },
    "@tanstack/react-query": { useMutation: () => ({}) },
    zod: { __esModule: true, default: "default-zod", z: { object() {}, number() {}, string() {} } },
};

function evaluate(source) {
    const factory = new Function("return (\n" + source + "\n);")();
    const entry = factory(name => {
        assert.ok(Object.hasOwn(hosts, name), "unexpected external " + name);
        return hosts[name];
    });
    assert.equal(entry.__esModule, true);
    assert.equal(typeof entry.default, "function");
    return entry;
}

async function main() {
    const opened = [];
    hosts["react-native"].Platform = { OS: "ios" };
    hosts["react-native"].Linking = { openURL: url => opened.push(url) };
    const lowered = evaluate(process.argv[4]);
    assert.equal(await lowered.default(), 5);
    await lowered.openExternal("https://example.org/");
    assert.deepEqual(opened, ["https://example.org/"]);
    const entry = evaluate(process.argv[2]);
    let panel;
    const client = {
        addWorkspacePanel: contribution => { panel = contribution; },
        check: result => assert.deepEqual(result, {
            before: 1, current: 2, shadow: { current: 42 }, local: "local",
            react, zod: "default-zod", bare: undefined, live: 2,
            box: 2, empty: 3, example: 4,
        }),
    };
    const cleanup = entry.default(client);
    assert.equal(panel.title, "Counter");
    assert.deepEqual(panel.Component(), jsx("Text", { children: 2 }));
    assert.equal(entry.counter, 2);
    cleanup();
    assert.equal(entry.counter, 3);
    assert.equal(entry.state.renamed, 3);
    const pending = entry.lazy();
    assert.equal(globalThis.lazyRuns, undefined);
    const lazy = await pending;
    assert.equal(lazy, await entry.lazyAgain());
    assert.equal(lazy.default(), 1);
    await assert.rejects(entry.broken(), /evaluation failed/);
    await assert.rejects(entry.broken(), /evaluation failed/);

    const setup = evaluate(process.argv[3]).default;
    const stop = setup({
        ...client,
        addCommandCenterItem() {},
        paseo: { agents: { list: async () => ({ subscription: { subscribe() {} } }) } },
    });
    assert.equal(panel.id, "counter");
    const tree = panel.Component({ layout: {}, theme: { colors: {} } });
    assert.equal(tree.type, "View");
    assert.match(JSON.stringify(tree), /RPC counter/);
    stop();
    console.log("Node: module interop, live bindings, lazy imports and upstream counter panel passed");
}

main().catch(error => { console.error(error); process.exitCode = 1; });
