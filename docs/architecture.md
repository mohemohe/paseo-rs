# Architecture

This document describes the Rust MVP workspace as implemented under `crates/`. It is not a plan for the full upstream Paseo product.

## Crate responsibilities

| Crate (package) | Responsibility | Boundary |
| --- | --- | --- |
| `crates/protocol` (`paseo-protocol`) | Serde wire types for the implemented protocol-v1 subset: hello/server info, ping/pong, request/response envelopes, workspace and agent operations, subscriptions, plugin lifecycle/RPC messages, the plugin catalog, the providers snapshot and agent config messages (`provider.rs`: models, modes, controls, `set_agent_model/mode/thinking`, `agent.config.apply`, `provider.controls.list`, `file.upload`), and the file-transfer binary frames (`file_transfer.rs`: `FileBegin`/`FileChunk`/`FileEnd`). | No transport or daemon state. Plugin frame codecs live in `binary_frames.rs`. Terminal frames, relay messages, password hashing, and the full upstream catalog are omitted. Messages outside the subset fail decoding instead of being silently accepted; some readers drop unknown/invalid elements of nested arrays. |
| `crates/core` (`paseo-core`) | Synchronous local persistence: `PASEO_HOME` resolution, private and atomic files, `config.json`, listen-target parsing, the `paseo.pid` lock lifecycle, project/workspace registries, agent JSON records, git worktree placement primitives, the SQLite timeline and queued-prompt stores in `paseo.db`, and a bounded child-process runner (`bounded_command`: the command runs in its own process group, which is killed at the deadline). | No network service, JavaScript, or UI; the only process control is that bounded runner. APIs are synchronous; pid-lock process/clock/host dependencies are injectable for tests. |
| `crates/agent` (`paseo-agent`) | Claude Code CLI provider. Locates and probes the executable, spawns it directly, implements the stream-json/control protocol verified for Claude Agent SDK `0.3.326` / Claude Code `2.1.326`, handles prompts (text, base64 image and rendered attachment blocks), steering, interrupts, permission responses, and live `set_permission_mode`/`set_model`/`apply_flag_settings` requests, discovers model ids through a prompt-free initialize handshake, maps agent and provider options to launch flags, translates output into `paseo_protocol` events, and owns process cleanup. Also contains the test-only `paseo-agent-fake-claude` binary. | No Anthropic SDK or model API, no shell or Node sidecar, no non-Claude provider, and `bypassPermissions` is never enabled. CLI control requests follow the SDK defaults when no host callback is registered. |
| `crates/client` (`paseo-client`) | Shared daemon WebSocket client (`DaemonClient`, `ClientIdentity`) and target resolution (`DaemonTarget`, home/host selection, lock reading) used by the CLI and desktop, including `DaemonClient::upload_file` (a `file.upload.request` plus its binary frames) and per-request deadlines (`request_with_timeout`). | No UI or service ownership. `wss://` (TLS) targets are rejected; only direct `ws://`/`tcp://`/`host:port` targets are accepted. A pending request fails at once with a protocol error when a frame cannot be tied to a request or its correlated response does not decode; events and answers to other requests are skipped. |
| `crates/daemon` (`paseo-daemon`) | Loopback WebSocket daemon library (`start_daemon`). Acquires the home's pid lock, negotiates protocol-v1 sessions, routes workspace/agent/plugin requests, fans out subscriptions, drives Claude sessions through `paseo-agent`, persists state through `paseo-core`, runs plugin server runtimes, and serves plugin catalog entries. Also watches checkouts, runs Git actions and polls GitHub and GitLab through `gh` and `glab` (`services/git`), and serves Claude Code usage reports from the Keychain or credentials file through `curl` (`services/usage`). Stores uploaded files under `PASEO_HOME/uploads` (`services/upload.rs`), and serves the provider catalogue and agent config changes (`services/agent/{catalog,config}.rs`). The `gh` program, the git poll interval and the Claude usage backend are injectable (`integrations::DaemonIntegrations`, `start_daemon_with_integrations`), so tests stay offline. | No UI, relay/E2EE/pairing/Hub, or provider-specific agent process logic. It runs on the caller's Tokio runtime. |
| `crates/plugin-compiler` (`paseo-plugin-compiler`) | Validates `paseo-plugin.json` and discovers `index.client.ts[x]` and `index.server.ts[x]`. Builds in-memory module graphs from relative JS, JSX, TS and TSX files with Oxc. Enforces client/server boundaries and the host-module allowlist. Emits the client graph as a CommonJS factory for the catalog. | Never executes plugin code or manifest `build` commands. Source modules must use ESM and cannot import arbitrary npm packages or Node built-ins. The compiler keeps its module graphs in memory. |
| `crates/plugin-runtime` (`paseo-plugin-runtime`) | Server-side Boa runtime (`PluginRuntime`). One dedicated thread per plugin runs RPC handlers and subscriptions, validates inputs and pushed events, captures logs and runs cleanup. The daemon supervises the `paseo-plugin-host` JSONL executable. | The host exposes a subset of the plugin SDK and Zod. Only unit tests can select an in-process worker. |
| `crates/plugin-ui` (`paseo-plugin-ui`) | Client-side Boa runtime (`PluginUiRuntime`) for the fixture's host-UI subset: workspace panels, command-center items, composer pills, hooks, host components, accessibility metadata, inline SVG registration, event routing, agent observation, RPC calls with output validation, subscriptions, cleanup, and conversion to owned neutral UI trees. | No raw Boa value crosses its public API. Not a general React, React Native, npm, Node, or community-plugin runtime. |
| `crates/desktop` (`paseo-desktop`) | Native Rune app. Owns UI state, views, and headless scenes; connects to or starts a daemon through a bridge thread; projects workspaces, agents, timeline, permissions, and plugins into Rune; renders plugin neutral trees and sends panel presses back to the plugin UI runtime. | Network, daemon, blocking, and Boa work stay off the Rune UI thread. Headless scenes never start live work. Several upstream desktop features are limited; see [`known-limitations.md`](known-limitations.md). |
| `crates/cli` (`paseo-cli`) | `paseo-rs` executable with `daemon`, `workspace`, `agent`, `permit`, `provider`, and `plugin` commands and global `--home`, `--host`, and `--json` options. | Implements only that command subset. It is named `paseo-rs` and does not replace a `paseo` executable. |

## Process and thread model

### CLI

Every `paseo-rs` invocation creates a Tokio multi-thread runtime in its own process.

- `paseo-rs daemon run` starts `paseo-daemon` on that runtime and stays in the foreground until Ctrl-C or SIGTERM. This process owns the WebSocket listener and service tasks, and Claude sessions are its child processes (the native `claude` executable, spawned directly).
- Other commands normally connect to the selected daemon. `agent logs --follow` and `agent attach` keep subscriptions open. `agent open` launches a `paseo://` link and skips the daemon lookup when given `--server`.

### Desktop

The Rune UI thread only renders and drains in-memory channels in its `poll` hook. Live work runs elsewhere:

1. `paseo-desktop-bridge`: an OS thread that owns a two-worker Tokio runtime (workers named `paseo-desktop-bridge-tokio`). It resolves the endpoint, optionally starts an in-process daemon, and keeps the daemon connections: one for subscriptions and events, one for control requests (agent and timeline fetches, interrupts, permission answers, the provider catalogue, plugin catalog/RPC traffic), and composer connections for sends, uploads, sent-image downloads, agent creation and config changes (up to four requests at once, in order per agent, per draft, among uploads and separately among image downloads).
2. `paseo-desktop-plugin-panels`: an OS thread that supervises plugin client runtimes and decodes catalog bundles.
3. `paseo-plugin-ui-<id>`: one Boa thread per plugin client runtime. Bounded runtime shutdown may use a short-lived `paseo-plugin-ui-shutdown` helper thread.
4. `paseo-file-picker`: a short-lived thread per opened file dialog (the composer's 画像を追加 / ファイルをアップロード), which hands the picked paths back to the UI thread.

The UI thread and bridge exchange owned messages over standard channels, with a Rune waker to schedule redraws. Plugin trees reach the UI as owned values; presses go back as handler IDs plus a tree revision, and stale revisions are rejected. When the desktop starts its own in-process daemon, that daemon's service tasks and any Claude child processes belong to the desktop process, and the daemon is shut down when the desktop quits.

The daemon warms active checkout snapshots at startup. While observed, each checkout has a debounced filesystem watcher and a periodic status check. Both feed the same snapshot and event path. Forge resolution uses `ssh -G` for aliases and host-specific CLI probes. GitHub polls share GraphQL batches and rate limits per host. GitLab polls use `glab`.

The bridge fills missing sidebar PR data from checkout PR status and passes file summaries to the commit dialog. When the message is blank, the daemon asks a one-shot Claude Code process to draft a commit message from the selected changes.

Each composer send shares an atomic state with its pending row. Stop can withdraw it until the bridge claims dispatch immediately before issuing the message request. The bridge finishes an upload already in progress, retains completed image references for an unchanged retry, and reports withdrawals in lane order. The interrupt travels independently on the control connection.

The live bridge is installed only in the non-headless startup path (`paseo_desktop::start`). The headless scene spec has no setup hook, so scene snapshots and tree dumps do no network, daemon, agent, or plugin work.

### Plugin threads

Each server host process runs Boa on a `paseo-plugin-<id>` thread. Client UI runtimes use `paseo-plugin-ui-<id>` threads. Boa contexts, modules, values, promises, and job queues are created, used, and dropped on the single thread that owns that runtime. **Boa values never cross threads.** Other threads exchange serialized JSON, byte buffers, owned neutral UI trees, or control messages with it.

Daemon shutdown shares one 5-second deadline across running and previously timed-out workers. The daemon requests cleanup, then kills and reaps any host still running at the deadline. It tracks timed-out workers by plugin ID until exit.

An agent creation runs as a daemon task rather than on the connection that asked for it, so a client that disconnects never leaves it half done. Daemon shutdown refuses new creations, gives those under way 1 second to finish and aborts the rest before it releases the home, so none persists an agent or starts its prompt once another daemon may own that home.

### Blocking work

Oxc compilation and `paseo-core` persistence are synchronous. The daemon runs them on Tokio blocking tasks (`spawn_blocking`), never on the desktop UI thread.

## Runtime data flow

### Agents

1. The CLI (`agent run/send/reload/stop/wait`) or the desktop (agent creation from a draft, send with uploaded files and images, interrupt, permission response, model/effort/mode/Fast/Ultracode changes) sends an agent request to the daemon; files and images are uploaded first with `file.upload.request`.
2. The daemon checks the request against the supported subset, persists agent records, timeline rows, and queued prompts, and drives a Claude session. Every session, new or resumed, is launched with `--include-partial-messages`. When a message (direct or queued) targets an agent with no live session, the daemon first resumes it from the stored record (upstream `ensureAgentLoaded`): `--resume <saved session id>` when one is stored, otherwise a fresh session, in the stored working directory with the stored model, effort, last permission mode, appended system prompt, tool policy and agent-specific provider options merged with the current provider defaults. Concurrent sends share one relaunch. A failed resume on send is answered with `accepted: false`, `errorCode: "agent_resume_failed"` and `Failed to resume agent: ...`, plus an `activity_log` error, and logged as one `code=agent_resume_failed reason=<reason>` line without provider stderr.
   - Each launch layers the agent's saved environment over the current provider `env` from `config.json`. New records store only caller-supplied variables. Legacy records retain the merged environment from creation. Provider options supply defaults beneath the agent's own options and are not persisted with the agent.
   - On `No conversation found with session ID: <saved id>`, the daemon clears the saved id, closes Claude and drops the live session actor. The next send starts fresh.
   - `resume_agent_request` matches the handle's provider and session id against current stored persistence (session id or native handle). The most recently updated match wins, then the most recently created. The daemon uses the same loading path, reuses a live session and returns `agent_resumed` with the existing agent id, live snapshot and root timeline size.
   - `agent reload` resolves the agent and sends `refresh_agent_request`. A stopped agent needs a saved session id to resume. Refresh can also reopen an archived agent without persistence, leaving it stopped. For a live agent the session actor interrupts any running turn, waits for it to settle and restarts Claude even if it was idle. It resumes the same Claude session when possible and starts fresh if there is no session id. The actor holds queued prompts until the restart completes, then applies the usual queue rules. The CLI waits for `agent_refreshed` with the matching request id and reports the agent id and timeline size.
3. `paseo-agent` translates Claude stream-json/control frames into provider-neutral events, including compaction markers and notifications. The stream codec skips non-UTF-8 lines and decodes a final unterminated record at EOF. The daemon checks tool requests against the stored policy before forwarding unresolved requests to clients.
4. The daemon fans snapshots and public stream events out to subscribed clients. The desktop keys permission cards and answer drafts by agent and request ID. Cards render question choices, option and edit previews, Markdown plans and the available actions. Claude control requests such as elicitation and hook callbacks are handled inside the provider, separately from tool approvals.

`services/agent/provider_work.rs` consumes internal events before `agent_stream` delivery. Streaming token counts, post-compaction counts and the active model’s context window from `modelUsage` feed `lastUsage`. The daemon keeps it in memory by agent ID across session shutdowns until daemon restart. Claude status changes produce internal `mode_changed` events that update the live permission mode. Clients see these changes in agent snapshots.

The Claude `initialize` request sets `forwardSubagentText` and `perTaskStopAffordance` to `true`. The translator correlates Claude tasks with tool calls and routes sidechain output to the corresponding child. `children.rs` maintains provider descriptors and sequenced timelines in memory. `background.rs` tracks the live task inventory and checks stop tokens before sending `stop_task`. Success acknowledges the control request. Subsequent inventory updates show when the task leaves the list. Both services publish changes through session event subscriptions. Detaching a Paseo child updates its stored parent and tab labels independently of Claude's task inventory.

### Provider catalogue and agent skills

The daemon shares model discovery across concurrent catalogue requests and default-model resolution. `services/agent/catalog.rs` combines the discovered ids with the versioned manifest, Claude settings and provider overrides. A non-empty replacement model list skips discovery.

`services/agent_skills.rs` serializes skill operations and runs filesystem work on a blocking thread. Selection writes share a config lock with plugin changes. The six bundled skills are compiled into the daemon from `crates/daemon/assets/agent-skills`. Their installation roots are under the user’s home, while the selection lives in `PASEO_HOME/config.json`.

### Provider session discovery and import

`services/agent/recent.rs` runs Claude discovery on the blocking pool. `paseo-agent` reads project JSONL files under `CLAUDE_CONFIG_DIR/projects` (by default `~/.claude/projects`). The daemon compares handles with stored agents and filters the results before returning the requested page.

`services/agent/import.rs` resolves the target through `workspace/import_workspace.rs`, registers a stored agent or restores an archived one and rolls back workspace provisioning if registration fails. Import reads history without launching Claude. Loading a saved Claude session also checks for a missing root timeline before starting the session monitor. Explicit resume checks even when reusing a live session. `resume.rs` replays the transcript only if the scope is absent. The SQLite backend's `import_if_absent` checks again in the write transaction so concurrent writes win.

### Agent attention

`services/agent/attention.rs` selects recipients for live foreground root agents. Among eligible connections with `client_heartbeat.lastActivityAt` within 180 seconds, a visible client focused on the agent suppresses notification. Otherwise the most recently active connection gets one frame with `shouldNotify: true`. The daemon deduplicates notifications for the same unread finish. With no eligible client present, `services/push` filters tokens by preferences and expiry. It stores 48-hour leases in `PASEO_HOME/push-tokens.json`. The injectable sender uses Expo through `curl` in production.

The desktop opts into notifications on the event connection and sends heartbeats every 15 seconds and on focus or visibility changes. It checks `shouldNotify`, local preferences and duplicate timestamps before showing an OS notification. Agent focus, composer focus and submission can clear attention for that agent through `clear_agent_attention`. Automatic clearing skips permission attention. The daemon persists changes for live or stored agents and publishes updated state.

### Timeline synchronization and navigation

The desktop bridge sends the last applied cursor for each subscribed agent when the host supports freshness checks. A `current` verdict updates the agent from the subscription snapshot and skips catch-up. A `behind` verdict or a host without freshness checks follows the fetch path. The desktop requests whole turns when supported, with limits of 200 for the tail and 40 for older pages.

For rewind, the session actor resolves the prompt to its Claude UUID in the active provider segment and settles any running turn. Conversation rewind forks the transcript before the prompt and binds the next launch to the shortened history (a fresh session if nothing remains). File rewind uses Claude's `rewind_files` checkpoint control. In `both` mode Claude must acknowledge file restoration before the fork is persisted. The daemon saves the new handle, retires the SQLite timeline suffix and affected child timelines, then publishes the cut.

The desktop offers the agent's supported modes on eligible user prompts. It applies ordered rewind deltas and page retirements by removing rows anchored in `[retireFromSeq, seq)` without refetching the timeline. After a successful conversation or combined rewind it restores the prompt text only if the composer's text is empty.

Each agent keeps its own paging cursors, pending requests and scroll position. Near the top or when the viewport is underfilled, the desktop fetches a `before` page, preserves the reading position and grows the retention budget for loaded history. Find and the outline rail use daemon search and the prompt index. A jump outside loaded history fetches a 40-row `mergeWindow` page with its own cursors. The desktop keeps the live tail, lets the reader fill gaps and joins adjacent windows.

### Turns, forks and tabs

Claude's submitted UUID identifies a user message when the sender supplies no client ID. The daemon records the prompt before processing the reply. The translator emits reasoning separately from assistant text. `ClaudeResultMeter` formats the result's timings, steps, tokens, cache ratio and cost delta. The daemon sends the rows on `turn_completed` and stamps the last assistant reply or final tool call in SQLite. The desktop merges live and fetched metrics on the same turn and leaves statistics absent when the provider supplied none. The timeline groups work before the final answer according to `chatDisplay` (`collapseTurns` by default, `full` or `collapseToolCalls`). Thinking starts collapsed unless `autoExpandReasoning` is enabled. Find expands folded work to reveal a match.

Peer messages arrive as tool calls with `agentMessage.event` set to `message`. The desktop renders them as prompt rows labelled with the sender's live title, supplied title or agent ID, in that order. Assistant replies use rune-kit Markdown with copyable blockquotes, inline code chips, Mermaid diagrams and typeset math. Diagrams and formulas fall back to source on rendering failure.

A projected row keeps its first sequence for display identity and its last sequence for an inclusive fork cursor. The daemon curates the projected history through that boundary, leaving out reasoning. An in-flight fork has no boundary. The desktop captures the source settings and attaches the returned `chat_history` to a draft. Submission uses `agent.create.request` in the current workspace or `workspace.create.request` with an initial agent in the source checkout. The latter resolves attachments before provisioning and tracks both resources in the workspace creation receipt.

Each workspace has one ordered list of `WorkspaceTabSlot` values. Initial agent order follows creation time and then ID. Directory updates append new agents and reconcile pending creations by ID so a draft keeps its slot among agent and plugin tabs regardless of response order.

### Workspace directory and actions

The bridge correlates sidebar requests by request ID while directory events update the visible rows independently. Title, pin and label assignments live in `projects/workspaces.json`. Read state comes from agent attention. The label catalog in `projects/workspace-labels.json` has its own subscription and generation/sequence cursor. The desktop refreshes a gap from the last applied cursor and accepts a new snapshot if the journal cannot cover it.

Bulk archive checks worktree status, combines warnings and issues parallel per-workspace requests. The UI tracks optimistic removals and undo per batch. The daemon serializes archive and undo per workspace, closes and archives its agents, publishes directory removal and checks ownership and remaining references before removing any worktree. Archive leaves non-owned checkouts and checkouts containing nested linked worktrees in place. Undo can cancel an archive or restore the workspace and its agents. Before reusing an existing worktree, the daemon verifies its Git registration, HEAD and, for Paseo-owned worktrees, ownership marker. For a removed Paseo-owned worktree, it validates the recorded path, recreates the checkout from the saved local branch or detached commit pinned at `refs/paseo/kept-commits/<sha>`, then checks the restored HEAD and working directory.

### Worktree workspaces

1. A `create_paseo_worktree_request`, a `workspace.create.request` with a `worktree` source (`branch-off` or `checkout-branch`), or an agent create with a `worktree` target, makes the daemon create a git worktree through `paseo-core` under `<worktrees.root>/<repo hash>/<slug>` (default root `$PASEO_HOME/worktrees`, with `~` expanded and relative roots resolved against Paseo home) and register it as a Paseo-owned `worktree` workspace in the source checkout's project.
2. For an agent create, Claude is then launched with the worktree as its working directory. If the agent cannot be created, the worktree is removed and its workspace archived. If registration fails, the worktree is removed.
3. Archive runs the sequential `paseo.json` teardown commands in the worktree before removal. A failed or timed-out command leaves the directory on disk and the workspace archived.

### Plugin server

1. `plugin install` compiles a local directory in memory, checks `requirements.paseo` against daemon compatibility version `0.20.3`, and records the directory path in `config.json`.
2. The daemon compiles plugins and maintains the client catalog. Each enabled server plugin runs in a separate `paseo-plugin-host` process. Both the CLI and desktop embed the daemon. Ship the host beside each executable. An explicit `PASEO_PLUGIN_HOST_BIN` overrides discovery. Otherwise the daemon searches the executable directory, its parent, and the profile directory for nested mbx tests. A missing host fails server plugin startup and leaves client-only plugins available.
3. The internal `paseo-rs/plugin-host-jsonl/1` protocol carries the bundle, readiness, logs and RPCs over stdin/stdout. The host validates inputs and replies by request ID. Omitted invoke input reaches JavaScript as `undefined` and JSON null as `null`. At 30 seconds the daemon returns `Plugin RPC timed out: <plugin>.<method>` and kills the host. It logs exit status and the stderr tail before rejecting other calls with `Plugin process exited: <plugin>`. Unexpected exits and timeout kills share three restart attempts per rolling minute after 0.5, 1 and 2 seconds. A ready host restores running status. Exhausting retries leaves the plugin failed. Intentional stops cancel restarts.
4. Cleanup runs during bounded shutdown. A start, reload, or reinstall for the same ID waits up to 5 seconds for a previously timed-out worker to exit. If it is still running, the start fails and the daemon records the error in the plugin log. A later attempt checks again.
5. For `plugin.rpc.subscribe.request`, the daemon maps a worker request ID to a session-owned subscription ID. The Rust client omits input for `None` (JavaScript `undefined`) and sends JSON null for `Some(Value::Null)`. The daemon buffers pushes until the response enters the same outbound queue used by events. The daemon accepts the first event in an empty subscription queue even if it exceeds 16 MiB. Additional events must keep the queue within 16 MiB and 1,024 events. Overflow releases the worker subscription immediately and queues a close error after the accepted events. Setup errors fail the request. Later failure, completion, or worker exit sends `plugin.rpc.closed`. Release, disconnect and graceful shutdown abort the handler signal and run cleanup. A crashed worker loses its subscriptions even when the supervisor restarts it.
6. The Rust client applies a separate limit of 16 MiB of wire data or 1,024 events per subscription. On overflow it discards that queue, reports a single `Closed` error and requests release. `recv_plugin_rpc_event` drains the oldest pending event across subscriptions and shares queues with individual receivers.
7. Top-level `Uint8Array` results and events travel as base64 inside JSONL. The daemon requires `plugin_binary_payloads` for binary invocation results keyed by request ID (`0x21`). It sends binary subscription events keyed by subscription ID (`0x20`) regardless of that capability. A binary result completes the RPC without a second JSON response.

### Plugin client

1. The compiler converts the client graph into one ES2020 CommonJS factory expression. Local modules use canonical graph paths and cached exports with live getters. Literal dynamic imports load on demand. Failed module evaluations leave no cached exports, so the next import retries. The factory delegates host imports, including `react/jsx-runtime`, to the app. The daemon hashes the exact UTF-8 source with SHA-256 and omits the bundle on a matching catalog cache hit. The server worker keeps its internal module graph.
2. `ClientPluginBundle::from_catalog_source` accepts a factory or the legacy `paseo-rs.module-graph.v1` JSON envelope. For a factory it builds a single Boa entry module that links the synthetic host namespaces and calls the factory with a synchronous `require`. The off-thread `PluginUiRuntime` calls the default export with the client context and retains the returned cleanup function.
3. The runtime registers contributions and renders owned neutral trees. The desktop routes panels to workspace tabs or the explorer according to their registered locations and handles `openPanel` requests.
4. The desktop maps the trees to Rune elements. A press sends the handler ID and revision back to the runtime.
5. `useRpc` calls go from the plugin UI runtime through the desktop bridge to the daemon and the server worker; the client runtime validates the RPC output against the declared schema before settling.

## Transport and state boundaries

- The daemon binds a single loopback TCP address (`localhost`, `127.0.0.1`, or another loopback IP). Malformed listen values are rejected as invalid; Unix sockets, Windows pipes, multiple listeners, and non-loopback hosts are rejected as unsupported. Both checks run before the pid lock is taken or any socket is bound.
- `paseo-rs daemon run` resolves its listen address with upstream's `resolveListenAddress` precedence (`paseo_core::config::resolve_listen_address`): `--listen`, `PASEO_LISTEN`, `config.json` `daemon.listen`, then `127.0.0.1:${PORT:-6767}`. The desktop's in-process daemon follows upstream's managed launch instead: it ignores `PASEO_LISTEN` and `PORT` and uses `config.json` `daemon.listen`, or `127.0.0.1:6767`. Clients (CLI and desktop) connect to the listen address published in the home's `paseo.pid` lock, or to `--host`/`PASEO_HOST`.
- WebSocket sessions start with protocol-v1 hello negotiation (15-second hello timeout) and allow messages up to 100 MiB, matching upstream.
- One daemon per `PASEO_HOME` is enforced by `paseo.pid` lock ownership with a heartbeat. The same lock is used whether the daemon runs under `paseo-rs daemon run` or inside the desktop.
- `PASEO_HOME` defaults to `~/.paseo`; only an exact `~` or a leading `~/` is expanded, and resolution is lexical (no canonicalization).
- The state root convention is shared with upstream Paseo, but only the formats and consumers listed above are implemented.

## Oxc output rule

The desktop caches client bundles per server under `PASEO_HOME/desktop/cache/plugin-client-bundles` and checks their SHA-256 hashes before reuse. The compiler does not write to upstream caches, reference checkouts or fixture directories.

## Headless desktop scenes

`paseo-desktop` registers deterministic scenes with Rune's headless tooling. See [`development.md`](development.md#headless-desktop-scenes) for the scene list and commands.
