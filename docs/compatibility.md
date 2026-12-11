# Compatibility

This document pins the compatibility references for the Rust MVP and records the status of the host API surface used by the representative upstream plugin.

Each status covers only the fixture-facing subset named in its row. `implemented` does **not** mean full upstream Paseo, npm, Node, React, React Native, or community-plugin compatibility. `partial` means the runtime supports the surface but the desktop is missing, or only approximates, part of the user-visible behavior.

## Fixed references

| Reference | Fixed pin | Purpose |
| --- | --- | --- |
| Paseo upstream | `becf09459737a086d8af4b8d5e6e009317ccb101` | Protocol, state, plugin behavior, and fixture source |
| Rune upstream | `3884ddc3da28702fd2fb3eb5b737c866e07c69f8` | Native desktop UI |
| Rust toolchain | `1.99.1` | Implementation toolchain |
| Boa | `0.22.0` | JavaScript execution engine |
| Oxc crates | `0.161.0` | TypeScript/TSX/JSX transformation |
| Claude provider protocol | Claude Agent SDK `0.3.326` / Claude Code `2.1.326` | stream-json/control protocol implemented by `paseo-agent` |
| Representative plugin | `plugin-examples/local-plugin` at the fixed Paseo revision | MVP plugin compatibility target |

The daemon checks a plugin's `requirements.paseo` range against compatibility version `0.19.3` (the fixture requires `>=0.8.0`). A manifest without `requirements.paseo` targets pre-0.8 Paseo and is rejected rather than executed.

## MVP host API surface for `local-plugin`

| Surface | Subset used by the fixture | Status |
| --- | --- | --- |
| Plugin manifest | Parse `paseo-plugin.json` with `id` and `requirements.paseo` | `implemented` |
| Runtime entries | Discover `index.server.ts` and `index.client.tsx`; call each default-exported contribution function | `implemented` |
| Module graph | Recursively load relative TS/TSX modules under `client/`, `server/`, and `shared/` while enforcing client/server boundaries | `implemented` |
| JSX transform | Oxc automatic JSX runtime with the paseo-rs import source `@paseo/plugin-jsx`, served by a synthetic Boa JSX runtime | `implemented` |
| Shared RPC definition | `@getpaseo/plugin` `defineRpc`, with type-only imports (`RpcInput`, `PluginServerContext`, `PluginClientContext`, `PluginButtonRegistration`, `PluginWorkspacePanelProps`) erased | `implemented` |
| Validation schemas | The fixture's Zod subset: `z.object`, `z.number`, and `z.string` for RPC input/output contracts | `implemented` |
| Server RPC registration | `PluginServerContext.handle(incrementRpc, increment)` | `implemented` |
| Server lifecycle | Cleanup function returned by the server contribution | `implemented` |
| Workspace panels | `PluginClientContext.addWorkspacePanel` with `id`, `title`, `icon`, `context`, `locations`, and `Component` | `partial`: registration and rendering in the desktop workspace view work; the `explorer` location and the panel icon are not presented |
| Command Center | `PluginClientContext.addCommandCenterItem` and `onSelect({ openPanel })` | `partial`: registration and selection work in the runtime; the desktop only lists item titles as text and cannot select them |
| Composer pills | `PluginClientContext.addComposerPill`, removal, and press behavior | `partial`: registration, removal, and press work in the runtime; the desktop only lists pill titles as text and does not render them in the composer |
| Panel opening | `PluginClientContext.openPanel("counter", { workspaceId })` | `partial`: the runtime emits an owned open-panel event; the desktop ignores it |
| Agent observation | `client.paseo.agents.list({ subscribe: {}, signal })`, snapshots, `agent_update` messages, and abort | `implemented` |
| Client lifecycle | Cleanup function returned by the client contribution, including aborting observation and removing pills | `implemented` |
| Workspace hook | `useWorkspace(workspaceId, selector)` | `implemented` |
| RPC hook | `useRpc(incrementRpc)` | `implemented` |
| Mutation hook | The fixture's `@tanstack/react-query` `useMutation({ mutationFn })` subset (`data`, `error`, `isPending`, `mutate`) | `implemented` |
| React hooks | The fixture's `react` `useMemo` and `useCallback` | `implemented` |
| React Native primitives | `react-native` `View`, `Text`, and `Pressable`, including `style`, `accessibilityRole`, `accessibilityLabel`, and `onPress` | `partial`: events and accessibility metadata work; style conversion to Rune covers a subset and is approximate |
| Host UI components | `@getpaseo/plugin/client/ui` `Markdown` and `ExternalLink` | `partial`: Markdown is shown as plain text with simple markers stripped; `ExternalLink` is shown as text and never opens the URL |
| Panel props | `theme.colors`, `layout.compact`, `workspaceId`, and optional `navigation.openBrowser` | `partial`: theme, layout, and workspace props are supplied; the desktop does not offer `navigation.openBrowser` |
| Icons | Inline SVG via `{ svg: counterIcon }` and the host icon name `"Blocks"` | `partial`: registered and validated by the runtime; the desktop does not draw them |
| Console | `console.error` on agent observation failure | `partial`: captured by the runtime as owned console events; the desktop discards them |
| Runtime intrinsics | `Map`, promise continuations, and a host-provided `AbortController` subset | `implemented` |

## Verified fixture behavior

- **Compiler**: an integration test compiles the unchanged upstream fixture and checks the output is deterministic.
- **Server runtime**: an integration test calls `increment` with `{ "value": 1 }` and gets `{ "value": 2, "handledBy": "plugin subprocess" }`. Invalid input and unknown methods produce structured errors. The worker validates input; output validation is a separate caller-side check (`PluginRuntime::validate_output`).
- **Client runtime**: tests cover contribution registration, workspace-panel rendering, command-center selection, composer-pill add/update/remove/press, RPC pending/success/validation-error rendering, agent-subscription cleanup and abort, stale-revision rejection, inline SVG validation, `useWorkspace`, and `navigation.openBrowser` producing a neutral event with no external side effect.
- **Desktop live path**: an integration test with a temporary home and a loopback daemon on port 0 installs a copy of the fixture, receives the catalog through the bridge, starts the client runtime, renders the workspace panel, presses the increment button, completes the daemon/server RPC, sees the updated panel (`RPC counter: 1`), and reloads the plugin.

## Compatibility boundaries

Full Node.js, CommonJS, npm, React, and React Native compatibility is out of scope. The MVP provides only the narrow host-owned subsets the pinned `local-plugin` fixture needs. Arbitrary npm packages, community plugins, Node built-ins, CommonJS semantics, a complete React renderer, and the complete React Native API are not targets.

The compiler allows only these host imports:

- shared: `@getpaseo/plugin`, `zod`
- client-only: `@getpaseo/plugin/client`, `@getpaseo/plugin/client/ui`, `react`, `react-native`, `@tanstack/react-query`
- server-only: `@getpaseo/plugin/server`

Client modules cannot import server modules and vice versa. Relative modules must be `.ts`, `.tsx`, `.js`, or `.jsx` files under `client/`, `server/`, or `shared/`. CommonJS (`require`, `module.exports`), dynamic `import()`, Node built-ins, and unknown packages are rejected with compile-time diagnostics.

TypeScript type-only imports are erased during transformation; there is no type checking. APIs outside the table above are not emulated.

The client bundle served to the Rust desktop is the JSON module-graph envelope `paseo-rs.module-graph.v1`, not upstream's esbuild bundle. Binary plugin/terminal frames, plugin RPC subscriptions, remote plugin sources, and manifest build-command execution are not implemented.

This MVP does not claim full Paseo compatibility. Update a status here only when the behavior is implemented and tested.
