# Known limitations

This page lists the accepted deviations from upstream Paseo and the user-facing limits of the Rust MVP. It describes current behavior, not a compatibility promise.

## Platform, distribution, and networking

- macOS is the primary target. No operation guarantee is made for iOS, Android, Web, Windows, or Linux.
- There is no release packaging, distribution, or auto-update.
- The daemon binds a single loopback TCP address only (`127.0.0.0/8`, `::1`, or `localhost`). Multiple comma-separated listen addresses (upstream's extra TCP listeners), Unix socket targets (`unix:///path`, `/path`, `~/path`), Windows named pipes (`pipe://`, `\\.\pipe\`), and non-loopback hosts such as `0.0.0.0:6767` are valid upstream but make the daemon refuse to start with `LISTEN_UNSUPPORTED`.
- Clients connect over direct, unencrypted WebSocket. SSH transport, TLS (`wss://`) endpoints, password authentication, relay, pairing, E2EE, and Paseo Hub are not implemented. The client's connect target rejects host forms upstream clients accept (Unix socket, `wss://`, `ssh://`, and pairing-offer targets).
- There is no detached `daemon start` / `daemon stop`. `paseo-rs daemon run` runs in the foreground. The desktop can start an in-process daemon for its home, but it lives only as long as the desktop process. Upstream's managed-launch semantics (ignoring `PASEO_LISTEN` and `PORT`) exist only in that desktop auto-start, which resolves its listen address with its own copy of the default instead of the shared `resolve_listen_address`.
- `paseo-rs daemon run --listen` is kept as the highest-precedence listen override; upstream's `paseo daemon run/start/restart` reject `--listen`/`--port` with `REMOVED_LAUNCH_OPTION`.
- Upstream marks `daemon.listen` as override-controlled when `--listen` or `PASEO_LISTEN` is set; paseo-rs does not report that state.
- `daemon status` prints a short summary (status, pid, listen address, connection, server id/version), not upstream's full status output.
- Only the implemented protocol-v1 subset is available. Binary plugin/terminal frames, relay frames, and password-hashing messages are not implemented, so the CLI does not handle binary plugin frames.

## Shared daemon client

- While a request is pending, a frame that cannot be tied to a request (invalid JSON, no envelope type, a session frame with no message type, or a response-shaped message without a request id that does not decode) fails the request at once with a protocol error. Upstream only traces or logs such frames and lets the request time out; paseo-rs differs on purpose because it reads one connection with one request in flight.
- Well-formed frames that do not decode and are not responses (unknown event types, `status` frames whose payload is not `server_info`) are silently skipped while a request waits. Upstream's "Message validation failed" warning is not reproduced.
- Reading events (`next_session_message`) still returns a protocol error for any frame it cannot decode, including unknown event types, where upstream warns and skips. The desktop reports this as `daemon protocol error`, then disconnects and reconnects.
- An `activity_log` timestamp must be an ISO UTC string (what upstream's daemon sends); upstream clients also accept epoch numbers and other date strings.

## State

- `PASEO_HOME` sharing with upstream covers only the formats implemented by `paseo-core`: `config.json`, `paseo.pid`, project/workspace registries, agent records, and the `paseo.db` timeline and queued-prompt tables. Other upstream state consumers and features are not implemented.
- Sync cursors are not implemented. `fetch_agents_request` with `sync` is rejected; `fetch_workspaces_request` ignores `sync` and returns no sync state.

## Workspaces

- Worktree workspaces support only the local-git `branch-off` and `checkout-branch` modes. Change-request (pull request) sources (`checkoutSource`, `githubPrNumber`, the CLI `checkout-pr` mode, and the agent `checkout-pr` worktree mode) are rejected as unsupported (`workspace.create` answers with code `mvp_unsupported`).
- Worktrees are always placed under `$PASEO_HOME/worktrees/<repo hash>/<slug>`. The `worktreesRoot` setting, worktree-manager plugins, `worktree.create.before`/`after` hooks, and automatic branch naming from the first agent (metadata v2) are not implemented.
- A `branch-off` that names neither a slug nor a branch gets an adjective-noun name from a built-in word list instead of upstream's `createNameId` (mnemonic-id).
- `checkout-branch` with a branch that does not exist locally runs `git fetch origin <branch>:<branch>`, so it may contact the `origin` remote.
- A `workspace.create` whose provisioning fails (including a worktree failure) marks its creation receipt as outcome-unknown, as the existing receipt handling does for every source.
- `workspace.create` rejects an initial agent, `firstAgentContext`, and `callerAgentId` inheritance. Workspace creation-progress subscriptions are not implemented.

## Agents and the Claude provider

- Claude Code is the only provider. Other providers are rejected by the CLI and the daemon. You must install and authenticate the `claude` CLI yourself.
- Agent creation rejects: idempotency keys, legacy `git`/`worktreeName` placement (with upstream's message), `checkout-pr` worktree targets, output schemas, thinking options, provider/feature options, tool policies, system prompt overrides, MCP server configuration, image/file attachments, caller-agent inheritance, auto-archive, stream subscriptions on create, and the `bypassPermissions` mode. A custom `agents.providers.claude.command` may name only the executable; extra argv entries are rejected.
- Sending images, attachments, or a per-message session mode to an agent is rejected.
- An agent with no live Claude session is resumed only implicitly, when a message is sent to it. There is no `resume_agent_request` / `refresh_agent_request` handling, no `agent_resumed` / `agent_refreshed` status reply, and no `agent reload` CLI command: the protocol's `status` payload is only `server_info`, and the shared client reads every `status` frame as `server_info`.
- Cancel (interrupt) and permission-response requests for an agent with no live session still fail with `Agent <id> is not running`; they do not resume it.
- `send_agent_message_response` has no error-code field (as upstream), so on the wire a failed resume is recognized only by the `Failed to resume agent:` prefix of its error. The `agent_resume_failed` code and failure reason appear only in the daemon log.
- When Claude reports `No conversation found with session ID: <saved id>`, only the saved session id is cleared; the still-running Claude process is not stopped as upstream does. This path is covered by unit tests only, because the fake Claude CLI cannot produce that result.
- The launch environment saved when an agent is created already contains the provider `env` from `config.json` at that time, and on resume it is layered over the current provider `env`. Changing a provider `env` key in `config.json` later therefore does not affect agents created earlier.
- Resume does not import provider-side history missing from the stored timeline (upstream `importMissingHistory`) and does not unarchive agents; the daemon has no agent archive support.
- paseo-rs never answers a Claude permission request on your behalf. Each request stays pending until a client sends an explicit allow or deny.
- The Claude translator handles interrupt/result frame orderings that the pinned Claude Agent SDK `0.3.326` / Claude Code `2.1.326` can produce. Other orderings, or malformed provider streams, are not guaranteed to be reconciled correctly.
- The translator ignores unknown Claude output types and sidechain (`parent_tool_use_id`) frames and does not translate top-level non-tool system callbacks. Claude control requests other than `can_use_tool` are answered as unsupported.
- Automated tests use a fake Claude CLI and never call the real `claude` binary or a paid API. Running against a real Claude CLI is a manual, opt-in check and is not part of `cargo test`.
- Upstream's quiet-window coalescing and full attention/notification matrix are not implemented.
- If no Claude session takes a queued message, the daemon removes it from the queue and the send is not accepted. If another process keeps `paseo.db` locked past the SQLite busy timeout, that removal can fail: the send is still reported as not accepted, but the message stays queued and a later send can deliver it.
- When a retried queued message (same `messageId`) restarts a stopped agent in the background and that restart or dispatch fails, the failure is written only to the daemon log and the queue is held until the next prompt; unlike upstream, no activity-log entry is sent to clients.

## CLI differences from upstream

- `agent wait` waits on the client side: it subscribes to the agent directory, fetches the agent, and watches events until a terminal state. It does not use upstream's daemon-side `wait_for_finish_request`.
- `agent run` in human-readable mode streams assistant text to stdout as it arrives, while upstream prints only the final result.
- `agent run` does not accept upstream's hidden legacy aliases `--workspace` and `--worktree`; use `--new-workspace`.
- `agent ls --json` rows use paseo-rs's own key set, which may differ slightly from upstream.
- Table columns widen to fit their cells; long values are not truncated.

## Plugins

- Only local directory sources can be installed. GitHub/npm or other remote sources, refs, and updates are rejected.
- Plugin server code runs unsandboxed on the daemon host. Only install plugins you trust.
- Manifest `build` commands are parsed but never executed.
- Only the host API subset used by the pinned `local-plugin` fixture is implemented (see [`compatibility.md`](compatibility.md)). Arbitrary npm dependencies, Node built-ins, CommonJS, general React/React Native behavior, and arbitrary community or bundled upstream plugins are unsupported.
- Plugin runtimes start only when `pluginsEnabled: true` is set in `config.json`, in addition to the plugin being enabled. Installing a plugin does not set `pluginsEnabled`.
- `plugin.rpc.subscribe` is not supported: the daemon answers every `plugin.rpc.subscribe.request` with an unsupported error, and the Boa server runtime rejects subscription contracts.
- Plugin catalog entries use upstream's envelope, but the client bundle inside it is the paseo-rs-specific JSON module graph `paseo-rs.module-graph.v1`, not upstream's esbuild bundle. Upstream clients cannot consume these bundles.
- The desktop's client-bundle cache is held in memory by the desktop process only. It is not persisted and is not shared with upstream's persistent plugin cache.
- Server plugins run on dedicated threads inside the daemon process, not in separate worker processes. A Boa worker cannot be force-killed; if it is still stuck after the 5-second shutdown deadline, it is detached and logged.
- A plugin worker that crashes is not supervised or restarted automatically.
- An RPC invocation without `input` passes `null` to the JavaScript handler.

## Desktop

- The desktop cannot create workspaces or agents; use the CLI. It also cannot install or remove plugins (enable, disable, reload, and logs are available).
- The desktop has no `--home` option; it uses `PASEO_HOME`, or `~/.paseo` when unset.
- The timeline is a simplified projection of agent events, not upstream's full timeline, editor, diff, or terminal views.
- The composer is text-only and always sends with the `steer` active-turn behavior.
- The plugin list is refreshed on connect and after plugin actions; there is no catalog push subscription.
- Command-center items and composer pills are listed as text only; they cannot be selected or pressed from the desktop.
- `openPanel` events from plugins (including from command-center items and pills) are dropped and do not navigate. `navigation.openBrowser` is not offered, and `ExternalLink` never opens its URL.
- When a plugin is reloaded, the desktop waits only briefly (650 ms) for the old client runtime to stop and then starts the new one, without confirmation that the old one stopped; a timeout is only recorded as a cleanup issue on the plugin's runtime state.
- `activity_log` entries (for example `Failed to send agent message: ...`) are decoded but not shown.
- Markdown is shown as plain text with simple markers removed. React Native style conversion is a subset and approximate.
- Plugin icons (inline SVG and named icons) are not drawn. Only workspace-location panels are shown; the `explorer` location is ignored.
- Plugin `console` output is not shown in the desktop.
- Cancelling a plugin RPC from the desktop is best-effort: it can suppress the result, but JavaScript already running on the plugin thread is not aborted.

## Automated tests

- The headless PNG and scripted-input desktop tests need a GPU adapter for Rune's offscreen renderer (Metal on macOS). On a machine or CI runner without a wgpu adapter they skip with a `skipping ...: Rune found no GPU adapter ...` line, so the PNG goldens and scripted input are not verified there; set `PASEO_REQUIRE_GPU_TESTS=1` to make a missing adapter fail instead.
- The PNG goldens were rendered on one Apple GPU. Another GPU or driver may anti-alias beyond the tolerance (16 per channel, 0.02% of pixels); regenerate with `PASEO_UPDATE_GOLDEN=1` and review the PNGs. Only the default dark theme at `--scale 1` and 1280×800 is compared.
- These tests need Rune's tooling, which only debug-assertion builds have here (the workspace does not enable Rune's `tooling` feature), so they fail under `cargo test --release`.
- PNG decoding uses `rune::image::png_rgba_bytes`, which is public but `#[doc(hidden)]` in the pinned Rune and may move in a Rune update.
- The scripted live-plugin counter and plugin-settings reload tests replace the daemon bridge with in-memory channels: they check the UI-to-bridge command (`DispatchPluginUiEvent`, `ReloadPlugin`) and the tree after feeding the bridge's results. No single automated test drives a Rune press through a real daemon RPC and reload end to end; the bridge-to-daemon part is covered by the `vertical_slice` integration tests.
- The settings pane does not show whether the previous client runtime's cleanup ran, so the reload script cannot check cleanup in the element tree.
- In the `vertical_slice` test, the prompt after an interrupt continues on the same live Claude process. Relaunching with `--resume <saved session id>` is covered separately by `crates/daemon/tests/agent_resume.rs`.
- The resume-failure test for a Claude CLI that exits during startup edits the stored agent record's `launchEnv` while the daemon is stopped, because the fake Claude CLI has no resume-specific failure mode.

## Out of scope for the first MVP

The approved specification excludes:

- operation guarantees on iOS, Android, Web, Windows, and Linux; relay / E2EE pairing; Paseo Hub;
- real providers other than Claude, the ACP catalog, MCP servers, voice, and full editor, diff, PR, and terminal functionality;
- arbitrary npm packages, full Node/CommonJS compatibility, full React / React Native compatibility, and compatibility guarantees for all community and bundled plugins;
- fetching or updating plugins from GitHub, npm, or other remote sources, pixel-identical UI, auto-update, and release distribution.
