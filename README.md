# paseo-rs

`paseo-rs` is a native Rust reimplementation of a narrow vertical slice of [Paseo](https://github.com/getpaseo/paseo), targeting macOS first. It uses Rune for the native desktop UI, Oxc for TypeScript/TSX/JSX transformation, and Boa plus an embedded Node-compatible host for JavaScript plugin execution. It supports the built-in providers (`claude`, `codex`, `copilot`, `opencode`, `pi`, `omp`, `antigravity`, `muse`), opt-in bundled ACP providers (`fx`, `goose`, `hermes`, `hoplite`), and custom/catalog ACP providers.

This is not a drop-in replacement for upstream Paseo. Compatibility is limited to the documented protocol, state, and plugin host-API subset; see [`docs/compatibility.md`](docs/compatibility.md) and the [open issues](https://github.com/mohemohe/paseo-rs/issues) (#154–#179 list the known differences from upstream).

## Current status

The MVP vertical slice for macOS contains:

- a WebSocket daemon (`paseo-daemon`) with TCP and Unix socket listeners, a `paseo.pid` singleton lock per `PASEO_HOME`, a subset of protocol-v1 workspace/agent/plugin requests, subscription fan-out, and persisted local state. It also fills each workspace's git, PR and CI state, and serves usage reports for the local Claude Code login, including live agents using that login (see [External tools and accounts](#external-tools-and-accounts));
- connected hosts with routed WebSocket sessions, ticket-based TCP tunnels, and public tunnels for services and workspace scripts through `cloudflared` or Tailscale Funnel;
- the `paseo-rs` CLI for daemon, project, workspace, agent, permission, provider, usage, plugin, and Hub operations;
- a Rune desktop app (`paseo-desktop`) that connects to a running daemon or starts an in-process one, with an upstream-style sidebar (検索 and 新しいワークスペース buttons at the top, a 固定済み section, project groups with workspace rows showing status, branch, diff, PR and CI state, labels, and a footer with usage meters above the add-project, hosts, スケジュール, アーカイブ済み, help and settings icons), header split buttons for open-in-editor and Git actions, a searchable timeline with a prompt outline, Markdown replies, collapsible turns, Thinking and tool rows, and turn statistics, an upstream-style composer (model, effort, permission-mode, Fast and Ultracode controls, image and file attachments, a context ring, send/stop) that also creates Claude agents from a draft tab, interrupt, permission responses, a Settings page (一般, 外観 with a light/dark/system theme choice, チャットとペイン with timeline preferences, a host picker, connected host management under デーモン, プロバイダー with model and provider controls, and プラグイン with plugin enable/disable/reload controls, runtime state and logs), and plugin panels in workspace tabs and the explorer;
- daemon RPCs to check, select, install, update and uninstall bundled Paseo agent skills;
- a Claude Code CLI provider that builds its model list from the manifest, CLI discovery, Claude settings and provider overrides, spawns the configured executable directly and speaks the stream-json/control protocol verified for Claude Agent SDK `0.3.326` / Claude Code `2.1.326`;
- multi-provider support matching upstream Paseo defaults (`claude`, `codex`, `copilot`, `opencode`, `pi`, `omp` disabled by default, `antigravity`, `muse`), opt-in bundled ACP providers (`fx`, `goose`, `hermes`, `hoplite`), adding/removing catalog ACP providers via Settings → プロバイダー, and custom providers via `config.json` or `paseo-rs provider add` / `paseo-rs provider remove`;
- an in-memory Oxc compiler that emits CommonJS client factories, a desktop Boa runtime, and a supervised `paseo-plugin-host` process per server plugin. Plugins that register a provider or a usage source, or use Node.js built-ins or the Node-side SDK run in an embedded Node-compatible host. Plugin RPCs support subscriptions and binary results and events; the host API covers the upstream lifecycle hooks, settings, providers, usage sources, tunnel providers, React hooks and components, React Native primitives, React Query `useMutation`, AbortController/AbortSignal, and a broad Zod subset. `paseo-harness` and the upstream bundled server plugins compile and load.

Not implemented: computed dynamic imports, full React/React Native parity, and daemon-side TLS.

## Dependency pins

- Rust `1.99.1` (`rust-toolchain.toml`, with `clippy` and `rustfmt`), edition 2024, workspace resolver 3
- Rune from git `https://github.com/anomalyco/rune` at `3884ddc3da28702fd2fb3eb5b737c866e07c69f8`
- All nine Rune `[patch.crates-io]` entries (`wgpu-hal`, `naga`, `winit`, `sctk-adwaita`, `parley_engine`, `accesskit_windows`, `accesskit_atspi_common`, `accesskit_unix`, `accesskit_macos`) use that same URL and revision
- Boa (`boa_engine`) `=0.22.0`
- `oxc_allocator`, `oxc_parser`, `oxc_semantic`, `oxc_transformer`, `oxc_span`, and `oxc_codegen` at `=0.161.0` (workspace pins), plus `oxc_ast`, `oxc_ast_visit`, and `oxc_diagnostics` at `=0.161.0` pinned directly by `paseo-plugin-compiler`

The unrelated crates.io `rune` scripting-language package is not used.

## Icon assets

Agent provider and usage-source icons in the desktop app use SVG assets from [Dashboard Icons](https://github.com/homarr-labs/dashboard-icons), including its LobeHub Icons and Simple Icons entries (for example, ChatGPT (Codex) uses LobeHub's OpenAI icon, while Claude and Kimi use Simple Icons). The icons are embedded as SVG, not as a font file. Providers without a matching Dashboard Icons asset use the upstream Paseo artwork. See [`docs/third-party-notices.md`](docs/third-party-notices.md) for attribution and licences.

## Quick start

The commands below use a throwaway home so they never touch a real upstream `~/.paseo`. Binary paths assume Cargo's default target directory (`target/`); adjust them if you configured a different `build.target-dir`.

### 1. Build

```sh
cargo build --workspace --locked
```

This produces `target/debug/paseo-rs` (package `paseo-cli`) and `target/debug/paseo-desktop` (package `paseo-desktop-app`).

### 2. Create an isolated home

```sh
export PASEO_HOME=/tmp/paseo-rs-demo
mkdir -p "$PASEO_HOME"
```

Server plugins require `paseo-plugin-host` beside the daemon executable or at `PASEO_PLUGIN_HOST_BIN`. Plugin runtimes only start when `pluginsEnabled` is `true` in `config.json`. To try the plugin fixture, write this before starting the daemon:

```sh
printf '%s\n' '{"version":1,"pluginsEnabled":true}' > "$PASEO_HOME/config.json"
```

### 3. Run the daemon

In one terminal:

```sh
export PASEO_HOME=/tmp/paseo-rs-demo
target/debug/paseo-rs daemon run
```

`daemon run` stays in the foreground until Ctrl-C, SIGTERM or a shutdown request. `daemon run`, `daemon start` and `daemon restart` reject `--listen` and `--port` with `REMOVED_LAUNCH_OPTION`. Save an address with `target/debug/paseo-rs daemon config set daemon.listen 127.0.0.1:6768`. Foreground `daemon run` uses this precedence:

1. the `PASEO_LISTEN` environment variable;
2. `daemon.listen` in `config.json`;
3. `127.0.0.1:${PORT:-6767}`.

`PORT` therefore only matters when `config.json` exists but has no `daemon.listen`; a missing `config.json` resolves to `127.0.0.1:6767`. An empty `PASEO_LISTEN` or `PORT` is not treated as unset and is rejected. `config.json` is always read, so an invalid file fails with `CONFIG_INVALID` even when `PASEO_LISTEN` is set.

Listen on TCP (including non-loopback addresses) or a Unix socket (`/path`, `~/path`, `unix:///path`). Use a dedicated socket path because the daemon removes any existing file there before binding. For multiple TCP listeners, separate addresses with commas, for example `127.0.0.1:6768,[::1]:6768`. The first address goes in `paseo.pid`. Port `0` asks the OS to choose the main TCP port. You can enable or disable a Tailscale listener at runtime through the daemon API. All TCP listeners apply the same Host, Origin and authentication checks.

Use `target/debug/paseo-rs daemon set-password` to protect the selected home, or add `--remove` to clear the password. Enter it twice at the terminal or pipe one line (1–72 UTF-8 bytes). The command prefers the local credential for live changes and saves a bcrypt hash in `daemon.auth.password` when stopped. A nonempty `PASEO_PASSWORD` overrides the saved hash for foreground launches and prevents live changes.

A password turns access control on, and clearing it does not turn access control off. `target/debug/paseo-rs access` manages who may connect: `access enable` and `access disable` switch access control, `access invite --account <name>` creates a single-use invitation for a new person, `access invite --add-device <accountId>` invites one more device, and `access ls` and `access revoke <id>` list and revoke accounts, devices and invitations. An invited client connects once with `tcp://host:port?invite=<token>`; from then on the key in `<home>/client-keypair.json` signs it in. The command also works while the daemon is stopped. Settings → Devices in the desktop app does the same for the connected host, and when a host refuses the desktop app it asks for the password or an invitation link.

Clients elsewhere can reach the daemon through a relay, which forwards end-to-end encrypted traffic it cannot read. `paseo-rs daemon pair --relay` turns `daemon.relay.enabled` on and prints a QR code, a pairing link and a `relay://` address. `--host` and the host form of the desktop accept both. The relay is `relay.paseo.sh:443` unless `daemon.relay.endpoint` names another. New homes start with the relay off; a `config.json` without the setting means on, as in upstream. Treat the link like a password: anyone with it can connect to a daemon without access control.

Direct TCP connections are unencrypted and the daemon does not throttle password attempts. For remote access, keep the listener on loopback and pair over the relay, or use SSH, for example `target/debug/paseo-rs --host 'ssh://user@host?daemonPort=6768' daemon status`.

To run in the background, use `target/debug/paseo-rs daemon start`. It appends output to `<home>/daemon.log` and waits up to 600 seconds for the child to publish its listener. Managed launches use `daemon.listen` or `127.0.0.1:6767` and ignore `PASEO_LISTEN` and `PORT`.

Use `target/debug/paseo-rs daemon status` to compare `configuredListen` with the published `listen`, inspect `tailscale` and `extraListeners`, and check provider availability. Local process state (`stopped`, `not_ready` or `running`) is separate from connectivity. A stopped daemon is a successful observation. If the status RPC fails after the handshake, status keeps the handshake details and adds a `note`.

`target/debug/paseo-rs daemon stop` waits up to 15 seconds after SIGTERM. With `--force`, it then sends SIGKILL and waits another 3 seconds by default. Stopping an already stopped home succeeds. With `--host`, stop waits only for the shutdown acknowledgement. For an in-process desktop daemon, local stop returns `DESKTOP_MANAGED_DAEMON` and the daemon rejects `shutdown_server_request`. Quit the app to stop it.

#### Daemon configuration

`daemon config get [path]` prints only the redacted local value. Add `--json` for `source`, `path`, `set` and `value`. Use canonical paths for legacy keys in `daemon config get/set/unset` (for example, `daemon.hostnames` for stored `daemon.allowedHosts`). Use dot paths such as `daemon config set daemon.usage.enabled false` or `daemon config unset daemon.usage.enabled`. Values parse as JSON or fall back to text (`--string` forces text). Edits cannot change `daemon.auth`.

Both edits save atomically and request a reload if the local daemon is reachable. Otherwise check `nextCommand` in the saved result. The first save in a fresh home seeds defaults without restart warnings for those defaults. Both `daemon config set` and reload reject malformed `daemon.listen` values. After manual edits, run `daemon reload`.

After editing the file yourself, run `daemon reload --json`:

- `appliedPaths` includes live changes to usage, skills, the worktree root and the global `pluginsEnabled` switch. All provider edits, including mixed changes, appear under `agents.providers`. Changes to extra TCP listeners, including reordering alone, appear under `daemon.listen`.
- `restartRequiredPaths` repeats pending changes, including main listener changes and direct edits to individual plugin entries, until reverted or restarted. Plugin install, enable and disable operations apply their own changes without leaving restart warnings.
- `overrideControlledPaths` reports a change to `daemon.listen` when `PASEO_LISTEN` controls the listener. Start without the override to use the saved address.

Config edit hints suggest `paseo-rs daemon restart`. It sends the restart RPC and waits up to 600 seconds for readiness. The daemon restarts in process with the same PID and applies the saved `daemon.listen` unless a foreground launch set a `PASEO_LISTEN` override. Restart hints preserve routing options such as `daemonPort` and `ssl` and redact credentials.

### 4. Use the CLI

In another terminal:

```sh
export PASEO_HOME=/tmp/paseo-rs-demo

target/debug/paseo-rs daemon status
target/debug/paseo-rs workspace create .
target/debug/paseo-rs workspace ls
```

Agent commands need a Claude Code CLI that you have installed and authenticated yourself: `claude` on `PATH`, or an `agents.providers.claude.command` array in `config.json` with the executable first and any fixed arguments after it. The daemon uses the same command for version checks, prompt-free model discovery and agent sessions.

```sh
target/debug/paseo-rs agent run "Summarize this repository" --cwd .
target/debug/paseo-rs agent ls
target/debug/paseo-rs agent send <agent-id> "Continue with more detail"
target/debug/paseo-rs agent wait <agent-id>
target/debug/paseo-rs agent stop <agent-id>
```

The daemon launches Claude with `--include-partial-messages`, so assistant text streams as it is generated. `agent run` prints only the result when it returns. It does not stream assistant text to stdout. Its JSON fields are `agentId`, `status`, `provider`, `cwd` and `title`.

Sending a message to an agent with no live Claude session (stopped, exited, or after a daemon restart) resumes it: the daemon relaunches Claude with `--resume <saved session id>` in the agent's stored working directory, with its stored model, effort, permission mode, tool policy, appended system prompt and provider options (including Fast/Ultracode), then delivers the message. On resume, the agent's saved environment overrides the current `agents.providers.claude.env` in `config.json`. New agents save only caller-supplied variables. Older records may also override changes to provider variables saved at creation. An agent with no saved session id starts a fresh Claude session from its stored config. If Claude reports that the saved session no longer exists, the daemon clears the saved id and closes the old Claude process so the next message starts a new session.

Changing a stopped, unarchived agent’s settings also loads its session. If loading fails, the daemon rejects the change and leaves the stored settings intact.

Use `paseo-rs agent reload <id>` to resume a stopped agent without sending a prompt. This requires a saved Claude session id. For a live agent, reload interrupts any running turn and restarts Claude on the same session, keeping the agent id and timeline. Queued prompts wait until the restart finishes.

Install the pinned local plugin fixture and inspect it:

```sh
target/debug/paseo-rs plugin install ./tests/fixtures/upstream/plugin-examples/local-plugin
target/debug/paseo-rs plugin ls
target/debug/paseo-rs plugin logs local-example
```

Write a relative directory with a leading `./` or `../`; the daemon loads the plugin from that directory in place. Other sources are fetched by the daemon host: `owner/slug` or `host/owner/slug` from a plugin registry, `git:owner/repo` or a Git URL (`--ref` picks a branch, tag or commit), and `npm:package`. `plugin update <id>` or `--all` shows what would change and asks before installing it. Installation prints a trust warning: plugin server code runs unsandboxed on the daemon host, so only install plugins you trust.

`plugin require <id>` makes the daemon depend on a plugin: the daemon does not start without it, and stops when it exits unexpectedly or fails to restart. Disabling or removing the plugin clears the requirement. When the daemon is stopped, `plugin unrequire <id> --offline` edits `config.json` directly.

### 5. Launch the desktop app

```sh
PASEO_HOME=/tmp/paseo-rs-demo target/debug/paseo-desktop
```

The desktop uses `--home <path>` or `--home=<path>` first, then `PASEO_HOME`, then `~/.paseo`. Both forms use the same `~` expansion as `PASEO_HOME` and resolve relative paths from the working directory. If a daemon is already running for that home, the desktop connects to it. Otherwise it starts an in-process daemon for that home, which stops when the desktop quits; like upstream's managed launch, that daemon ignores `PASEO_LISTEN` and `PORT` and listens on `config.json` `daemon.listen`, or `127.0.0.1:6767`. When the connection fails, the reason appears in the tooltip of the server icon in the sidebar footer and under Settings → ホスト → デーモン, for example `Disconnected · daemon unreachable: ...`; frames from the daemon that the client cannot use show as `Disconnected · daemon protocol error: ...`.

Choose プロジェクトを追加 to pick a folder or enter a path. Depending on the daemon, you can also select a recent project, create a folder, or search GitHub and clone a repository. The new project appears in the sidebar, and the new workspace form opens for it. Older daemons create a directory workspace when you add a project.

A project's "+" opens the new workspace form with that project chosen. The "+" at the top of the sidebar (⌘N) and 新しいワークスペース in 検索 open the same form, where you can choose the shared directory or, in a Git project, a new worktree. Choose a registered project, then select a base and optionally name the new branch, or choose チェックアウト to work on an existing branch. Leave the name empty for automatic naming.

Open ⋯ → セットアップを表示 in a worktree header to follow setup progress. Expand a command to read its log. On supported hosts, you can rerun setup and use the header’s スクリプト menu to start or stop scripts defined in `paseo.json`.

To start a Claude agent, type into the composer of a draft 新しいエージェント tab (the tab bar's "+") or of a workspace without agents, pick the model, effort and permission mode below it, and send. Allow the fixture plugin to run on this device under Settings → ホスト → プラグイン. With a workspace selected and the fixture plugin running, the tab bar's "+" menu opens the plugin's workspace panel as a tab, and its counter button calls the plugin's server RPC through the daemon.

Right-click a tab and choose 右にペインを分割 (`⌘+\`) or 下にペインを分割 (`⌘+Shift+\`) to open a new draft beside or below it. Drag the divider to resize. Click a pane to focus it, or use ⌘Shift with an arrow key when no text field has focus. Add Option to move the active tab in that direction. ⌘ShiftW closes a pane and moves its tabs to a neighbour. Visible agent timelines stay live. Only the focused pane shows the composer.

The desktop saves the split layout, proportions and durable tabs in `desktop-layout.json` (version 2) under the desktop home. It reads version 1 layouts as one pane per workspace. Draft-only panes disappear on restart.

Choose 新しいウィンドウで開く from a project's ⋮ menu to open its first workspace in a separate window with the full sidebar. Each window connects to the same daemon. Only the original window saves its layout, preferences and drafts. Closing the original window quits the app.

The same menu lets you open the folder, rename the project, change or reset its icon, or remove the project. Confirming removal archives its workspaces and agents and leaves the project files on disk.

Right-click a workspace or open its ⋮ menu to rename it, pin it, change its read state, assign or create labels, copy the path or branch, or open the folder in the file manager on a local host. The daemon also supports renaming, recoloring and deleting labels through its API. Choose 選択 to archive multiple rows. Shift-click selects a range. The desktop checks worktrees for uncommitted changes and unpushed commits before archiving. The 元に戻す action lasts six seconds on supported hosts. After it expires, open アーカイブ済み at the bottom of the sidebar and choose アーカイブを解除 beside an archived workspace or session. It opens the アーカイブ済み tab of 検索, which lists the open workspace’s archived sessions above the archived workspaces and searches both. Selecting a row opens its session read-only without restoring it. Hosts with archive listing also show workspaces without sessions; selecting one of those restores it. The Rust daemon leaves checkouts it doesn’t own and those containing nested linked worktrees in place. If archive removes a Paseo-owned worktree, undo recreates it from the saved branch or pinned commit and verifies the checkout’s identity. **Undo cannot recover discarded edits or deleted ignored files.**

Click a PR or merge request number in the sidebar to open it in your browser. The header’s Git menu offers commit, pull, push, pull-and-push, local merge and update from base as applicable. Choose ワークスペースをアーカイブ at the bottom of that menu to archive the current workspace. On hosts that support them, you can also refresh status manually and choose which files to commit. Leave the message blank to ask the Rust daemon to generate one.

Scroll up to load older messages without losing your place. Choose 再試行 if history fails to load or 下にスクロール to return to the latest message. With two or more prompts, hover over the outline rail to preview a prompt and click to jump to it. Press ⌘F to find text in the conversation, Enter or Shift+Enter to move between matches and Escape to close Find.

Expand Thinking to read reasoning supplied by the provider. By default, a finished turn folds the work before its final answer into one expandable line. In Settings → チャットとペイン, you can show all rows, collapse only tool calls, expand Thinking automatically or hide the outline. Hover over a prompt for its local timestamp or over a turn's duration for its completion time. Hover over the chart for statistics when the provider supplies them.

Choose もっと見る to expand a long prompt. In Markdown replies, hover over a quote to copy it. Mermaid diagrams have a source view, and inline and display math render as formulas.

Choose メッセージをフォーク to start a draft in a new tab or workspace with a chat history attachment. Sending creates the new agent. Drafts become agent tabs in place, and title changes and completed turns preserve tab order.

### External tools and accounts

The daemon, including the in-process daemon the desktop starts, uses tools and logins already on your machine:

- The daemon watches checkouts for changes and polls as a fallback. It uses `git` to read status and diffs and to run checkout actions. With a blank commit message, it sends file names and diff context to Claude Code and falls back to `Update files` if generation fails. Enter a message to skip generation.
- The daemon uses `ssh -G` to resolve SSH aliases and your host’s `gh` or `glab` login to show GitHub pull requests and checks or GitLab merge requests and pipelines. This includes GitHub Enterprise and self-managed GitLab.
- For the usage meters it reads the Claude Code login, from the macOS Keychain item `Claude Code-credentials` or from `~/.claude/.credentials.json`, and Pi’s Anthropic login from `~/.pi/agent/auth.json`, and sends each token with `curl` to `https://api.anthropic.com/api/oauth/profile` for the account email, identity and plan and to `https://api.anthropic.com/api/oauth/usage` for the usage windows. The Keychain read can raise a macOS permission prompt. To turn usage off, set `daemon.usage.enabled` to `false` in `config.json`.

See [`docs/compatibility.md`](docs/compatibility.md) for the details.

### App updates

The desktop asks `https://mohemohe.github.io/paseo-rs/update.json` for a newer release at most every 6 hours. A new release reaches the apps that check by themselves gradually within 18 hours, and not within a day of their last update; 確認 in the settings offers it at once. A line `<!-- rollout-hours: 0 -->` in the release notes changes the 18 hours. The released macOS app downloads that release with `curl` to `~/Library/Caches/dev.paseo-rs.desktop/updates`, checks its SHA-256 digest and that the same Developer ID team signed it, and replaces itself when you choose 更新して再起動 in the sidebar. Restarting stops running agents and closes terminals. An unpacked Linux or Windows archive is updated the same way: the new archive goes to `.paseo-update` beside the app and is checked against the digest in the feed only, because the archives are not signed. In the automatic mode, a downloaded release is also installed when you quit, if the feed still names it. An app it cannot replace, such as a local build, programs moved out of their archive folder, or an app opened from its disk image, links to the release page instead. In Settings → アプリ情報, choose whether to download automatically, only be notified, or turn the checks off.

### 6. Optional: build a macOS app bundle

```sh
scripts/build_macos.sh        # release → dist/macos/release/Paseo.rs.app
scripts/build_macos_debug.sh  # debug   → dist/macos/debug/Paseo.rs.app ("Paseo.rs Debug")
```

Each script builds `paseo-desktop` and `paseo-rs`, assembles an ad-hoc signed `Paseo.rs.app` (replacing only the previous bundle of the same profile), and prints an `open` command for it. They work from any directory, package the binaries Cargo reports for that build (custom target directories work; a non-host `CARGO_BUILD_TARGET`/`build.target` is rejected), and refuse to run if `dist/`, `dist/macos/`, `dist/macos/<profile>/` or the bundle is a symlink. The bundle also contains the CLI at `Paseo.rs.app/Contents/MacOS/paseo-rs`.

- Both bundles include the Paseo.rs icon generated from `assets/icon.png`. Regenerate `crates/desktop/assets/AppIcon.{icns,ico,png}` with `python3 scripts/gen_app_icon.py` (Python 3 standard library only, no macOS tools required). Building uses the checked-in icons and needs no Python.
- The default home is shared with upstream Paseo. To use a separate home, quit the app and run `open -a Paseo.rs --args --home /tmp/paseo-rs-demo`.
- Like upstream, the launcher imports the login shell's full environment, including `PATH` and `PASEO_HOME`. Inherited variables the shell omits survive. Shell bookkeeping, `XDG_RUNTIME_DIR`, `PASEO_NODE_ENV`, `PASEO_DESKTOP_MANAGED` and `PASEO_SUPERVISED` are excluded (see [development](docs/development.md#login-shell-environment)). An already-running daemon keeps its own environment.
- If lookup fails, the launcher warns and appends existing directories missing from `PATH` in order (`~/.local/bin`, `/opt/homebrew/bin`, `/opt/homebrew/sbin`, `/usr/local/bin`). If `claude` is still missing, set `agents.providers.claude.command` in `config.json` to its absolute path.
- Rune's headless flags (`--scene`, `--tree`, `--snap`, ...) are available only in the debug bundle. Desktop tests enable Rune’s tooling separately in both debug and release builds.

See [`docs/development.md`](docs/development.md#macos-app-bundles) for details.

## CLI command map

Global options (accepted at any subcommand level):

- `--home <dir>`: local daemon home (otherwise `PASEO_HOME`, then `~/.paseo`)
- `--host <target>` or `PASEO_HOST` selects a daemon endpoint such as `host:port`, `tcp://host:port`, `ws://host/ws`, `unix:///path` or `ssh://[user@]host[:port]?daemonPort=N`. Choose either a home or a host. A target password (`?password=…`) takes precedence over `PASEO_PASSWORD`. If neither is set, clients use the local credential for a matching home endpoint.
- `-o` / `--format table|json|yaml` selects the output format. Tables (the default) widen to fit cells without truncation, as upstream does.
- `--json` overrides `--format`.
- `-q` / `--quiet` prints only IDs for commands with ID output, one per line (`agent ls` uses the first seven characters), regardless of format.
- `--no-headers` hides table headers.

Subcommands (you can omit `agent` before `ls`, `run`, `import`, `send`, `wait`, `stop`, `inspect`, `logs`, `attach`, `archive` and `delete`, and `daemon` before `start`, `status`, `restart`, `reload` and `pair`):

- `onboard [--listen <address> | --port <port>] [--relay | --no-relay] [--no-mcp] [--hostnames <hosts>] [--timeout <seconds>] [--voice ask|enable|disable]` saves these choices, starts the daemon of the local home and prints how to connect. `paseo-rs` without a command does the same
- `daemon start [--timeout <seconds>]`, `daemon stop [--timeout <seconds>] [--force] [--kill-timeout <seconds>]`
- `daemon run`, `daemon restart [--timeout <seconds>]`, `daemon status`
- `daemon pair [--relay]`
- `daemon set-password [--remove]` (local home only, rejects `--host`)
- `access status|enable|disable|require-relay-invites|ls`, `access invite (--account <name> [--role collaborator|owner] | --add-device <accountId>) [--expires <duration>]`, `access revoke <id>`
- `daemon config get [path]`, `daemon config set <path> <value> [--string]`, `daemon config unset <path>`, `daemon reload`
- `project ls`, `project create [path]`, `project rename <project-id> (<name> | --reset)`, `project delete <project-id> [--force]` (archives the workspaces of the project and keeps its directory; without `--force`, warnings stop it before anything changes)
- `clone <repo> --dir <path> [--protocol https|ssh]`
- `schedule create <prompt> --provider <provider[/model]> (--every <duration> | --cron <expr>)`, `schedule ls [--all]`, and `schedule inspect|logs|pause|resume|run-once|update|delete <id>`
- `heartbeat create <prompt> --cron <expr> [--timezone <iana>] [--name <name>] [--max-runs <n>] [--expires-in <duration>]`, `heartbeat update <id> --cron <expr> [--timezone <iana>]`, `heartbeat delete <id>` (only inside a Paseo agent, for that agent)
- `terminal ls [--all | --workspace <id> | --cwd <path>]`, `terminal create [--workspace <id>] [--cwd <path>] [--name <name>]`, `terminal kill <terminal>`, `terminal capture <terminal> [--start <n>] [--end <n>] [-S|--scrollback] [--ansi]`, `terminal send-keys <terminal> <keys>… [-l|--literal]`; `<terminal>` is an ID, an ID prefix, or a name
- `script ls`, `script start <name>`, `script stop <name>`, each with `[--cwd <path>] [--workspace <id>]`
- `host ls`, `host add <connection> [--label <name>] [--meta <key=value>]`, `host update <id> [--label <name>] [--connection <connection>] [--replace-identity] [--meta <key=value>] [--remove-meta <key>]`, `host inspect|enable|disable|rm <id>`
- `workspace create [path]` (also `--path`, `--title`, `--project`, `--background`/`--no-background`, and `--isolation local|worktree` with the worktree options `--mode`, `--worktree-slug`, `--new-branch`, `--base`, `--branch`, `--pr-number`, `--forge`), `workspace ls [--background]`, `workspace rename <workspace-id> <title>`, `workspace rename <workspace-id> --reset` (restore the derived name), `workspace archive <workspace-id> [--force]` (keeps dirty worktrees unless forced), `workspace setup <workspace-id>` (allows and runs its setup)
- `agent ls [-g|--global] [-a|--all] [--background] [--label <key=value>] [--thinking <id>]`
- `agent run <prompt> [--cwd <path>] [--title <title>] [--mode <mode>] [--provider claude] [--model <model>] [--thinking <id>] [--env <key=value>] [--label <key=value>] [--image <path>] [--workspace <id>] [--no-wait] [--wait-timeout <duration>]`, plus `--new-workspace local|worktree` with `--worktree-mode`, `--worktree-slug`, `--new-branch`, `--base`, `--branch`, `--pr-number`, `--forge` to create a workspace first and start the agent in it
- `agent send <id> (<prompt> | --prompt <text> | --prompt-file <path>) [--image <path>] [--behavior queue|steer|interrupt] [--no-wait] [--timeout <duration>]`
- `agent reload <id>`
- `agent inspect <id>`, `agent open <id> [--server <server-id>]`
- `agent logs <id> [-f|--follow] [--tail <n>] [--filter tools|text|errors|permissions] [--since <timestamp>]`, `agent attach <id>`
- `agent mode <id> (<mode> | --list)`, `agent update <id> [--name <name>] [--thinking <id>] [--label <key=value>]`
- `agent archive <id> [--force]`, `agent delete (<id> | --all | --cwd <path>)`, `agent detach <id>`
- `agent stop (<id> | --all | --cwd <path>)`, `agent wait <id> [--timeout <duration>]`
- `permit ls`, `permit allow <agent> (<request-id> | --all) [--input <json>]`, `permit deny <agent> (<request-id> | --all) [--message <text>] [--interrupt]`
- `provider ls`, `provider models <provider> [--thinking]`, `provider diagnostic <provider>`
- `hub login [origin]`, `hub logout [--disconnect-daemon] [--force]`, `hub connect [origin] [--api-key <secret>] [--permission <permission>…]`, `hub status`, `hub disconnect [--force]`, `hub permissions list|grant <permission>|revoke <permission>`
- `hub init`, `hub projects`, `hub export [directory] [--force]`, `hub deploy [-p <project>] [--dry-run]`, `hub run [trigger] [prompt] [-i <name=value>…] [--prompt-file <path>] [--actor <name>] [--delivery-key <key>] [-p <project>]`; except for `init`, they take `--hub <origin>` and `--api-key <secret>`
- `auth ls`, `auth login|start <source-id> [--method <id>] [--no-open]`, `auth observe <attempt-id> [--wait] [--no-open]`, `auth input <attempt-id> --prompt <id> (--stdin | --file <path>)`, `auth cancel <attempt-id>`, `auth disconnect <source-id>`, `auth revoke <source-id>`
- `usage [ls] [--agent <id>] [--refresh]`
- `usage inspect <report-id> [--refresh]`
- `plugin ls [id]`, `plugin logs <id>`, `plugin init <dir> [--id <id>] [--server-only]`, `plugin install <source>[:<subpath>] [--path <subpath>] [--id <id>] [--ref <ref>]`, `plugin update <id>|--all [--check] [--yes] [--ref <ref>|--version <version>]`, `plugin enable <id>`, `plugin disable <id>`, `plugin reload <id>`, `plugin remove <id>`, `plugin require <id> [--offline]`, `plugin unrequire <id> [--offline]`

`agent ls` lists active agents across directories without filtering by the current directory. `--global` drops the active scope. `--background` includes background agents and agents in background workspaces. `--all` also includes archived agents. Both inclusion flags require the host feature `backgroundWorkspaces`. JSON rows include `background` and, when supplied, `backgroundWork` and `waitingOn`.

`agent stop --all` interrupts running, unarchived agents. `--cwd <path>` targets that directory and its descendants. Check `stoppedCount` and `agentIds` in JSON output. Individual interrupt failures print warnings and can still yield exit 0.

`agent logs --json` returns `agentId` and `items`. With `--follow` it emits one JSON item per line. `agent attach` streams text. Ctrl-C detaches without stopping the agent. `agent open` launches a Paseo Desktop link. With `--server`, supply the full agent ID because the CLI skips daemon lookup.

`permit ls` lists pending requests. `--all` on allow or deny applies only to the named agent. `provider diagnostic --json` returns `provider` and `diagnostic`. On Unix the diagnostic shows both `which -a` and the login shell’s `type -a` lookup. Both checks honor the provider’s configured `PATH`. Agent launches do not inherit the login shell’s environment.

`usage` defaults to `usage ls`. Use `--agent <id>` to list reports for a live agent, then pass a report ID to `usage inspect` for details. A live agent returns no reports if it uses a different `HOME` or `CLAUDE_CONFIG_DIR`, a wrapper, `--settings`, `--setting-sources` or `--bare`. Both commands accept `--refresh` to request fresh usage. The daemon still observes rate limits.

`plugin ls` (even with an ID) and `plugin logs` return JSON arrays. Plugin changes return a single plugin object. `plugin remove` returns the removed plugin with `enabled: false` and `status: "disabled"`.

You can repeat `--env`, `--label` and `--image`. For `agent run`, choose either an existing workspace with `--workspace <id>` or a new one with `--new-workspace`. The hidden `--worktree <name>` creates a worktree workspace. Other hidden aliases are `--name` for `--title`, `--timeout` for `--wait-timeout`, and `--detach` or the deprecated `-d` / `--background` for `--no-wait`.

Wait limits accept positive durations such as `30` (seconds), `30s`, `5m`, `2h30m` or `1d`. For `idle` and `timeout`, `agent wait` includes `Last 5 activity items:` in its message when recent activity is available.

**Check the result status in scripts.** `run`, `send` and `wait` exit 0 even when the daemon returns a final result of `timeout`, `permission` or `error`. Command failures such as invalid durations, connection failures and RPC deadlines exit 1.

Run `paseo-rs <group> <command> --help` for details. A worktree workspace (`--isolation worktree` or `--new-workspace worktree`) is a git worktree that paseo-rs creates under `$PASEO_HOME/worktrees/<repo hash>/<slug>` by default (configure `worktrees.root` to change the base), in `branch-off` mode (the default: a new branch from `--base`, or from upstream's default base ref when omitted) or `checkout-branch` mode (an existing `--branch`). Worktree options require a worktree workspace. `checkout-pr` (`--pr-number`, `--forge`) and providers other than `claude` are rejected with an explicit error.

### Error codes

Errors are printed to stderr as `Error [CODE]: message`, or as an `error` object with `code`, `message` and optional `details` in JSON or YAML. Codes worth knowing:

- `DAEMON_UNREACHABLE`: the daemon could not be reached or closed the connection.
- `DAEMON_REQUEST_TIMEOUT`: the daemon did not answer a request in time.
- `DAEMON_CONNECTION_LOST` occurs after two consecutive silent probes while waiting. The CLI pings after 10 seconds and again 10 seconds after each probe finishes, with a 15-second deadline per probe. Any incoming frame counts as activity.
- `WAIT_FAILED` covers wait RPC errors, RPC deadline expiry, and heartbeat expiry after `agent wait` connects. Target selection and initial connection failures keep their original codes, such as `TARGET_AMBIGUOUS` and `DAEMON_UNREACHABLE`. Validation errors and `AGENT_NOT_FOUND` also keep their own codes.
- `DAEMON_PROTOCOL_ERROR`: the daemon sent an unexpected reload response or a response to this request that does not decode, reported as `Response validation failed for <type>: ...`. The request fails at once instead of timing out. Frames that name no request, such as invalid JSON, are skipped.
- `INVALID_TIMEOUT` means a start or stop timeout is not a positive, finite number of seconds.
- `LOCAL_OPERATION` requires a local target for run, start or config. `INVALID_OPTIONS` rejects `stop --force` with an endpoint.
- `ALREADY_RUNNING` means another daemon owns the home when `daemon run` starts. `daemon start` reports an existing daemon as a success.
- `DAEMON_NOT_RUNNING` means a command such as `daemon reload` needs a running local daemon.
- `DAEMON_START_FAILED` means the child could not start or exited early. `DAEMON_NOT_READY` means it was still running without a published address at the deadline. Check `<home>/daemon.log`.
- `INVALID_PID` rejects an invalid supervisor PID. `DESKTOP_MANAGED_DAEMON` means you must quit the desktop app to stop its in-process daemon locally.
- `DAEMON_STATE_READ_FAILED` means the PID lock could not be read. `DAEMON_REPLACED` means the observed daemon exited or changed during status, or the lock changed owners during stop. `STOP_NOT_CONFIRMED` means signalling failed or the process did not exit in time.
- `UNKNOWN_ERROR` includes local config path, validation and write failures and unexpected shutdown replies. `CONFIG_SAVED_RELOAD_FAILED` means the edit was saved but the reload request failed. Fix the reported error and retry `daemon reload`. An invalid file on explicit reload returns the daemon's `handler_error`.
- `CONFIG_INVALID` (`daemon run` or local `daemon status`): `config.json` could not be read or parsed.
- `LISTEN_INVALID` (`daemon run`): a malformed listen value, such as a bad or out-of-range port, an invalid extra listener, or an unparseable string.
- `LISTEN_UNSUPPORTED` (`daemon run`): Windows named pipes on other platforms, or Unix sockets on platforms without Unix socket support.
- `AGENT_RESUME_FAILED` (`agent send`): the daemon could not resume the agent. The CLI checks `errorCode: "agent_resume_failed"` first and falls back to the `Failed to resume agent:` prefix for upstream and older daemons. Other rejected sends use `SEND_FAILED`.
- `MISSING_AGENT_ID` (`agent reload`): the id is missing or blank.
- `AGENT_NOT_FOUND` (`agent reload`): the id, prefix or title did not match an agent.
- `RELOAD_FAILED` (`agent reload`): other failures, including connection errors and rejected refresh requests.

## State and coexistence with upstream Paseo

`paseo-rs` uses the same state-root convention as upstream Paseo: `PASEO_HOME` when set, otherwise `~/.paseo`. Only an exact `~` or a leading `~/` is expanded, and the path is resolved lexically without canonicalization. In that directory the daemon reads and writes upstream-shaped `config.json`, the `paseo.pid` lock, project/workspace registries, workspace label definitions, agent records, and the `paseo.db` SQLite timeline and queued-prompt tables.

Sharing state with upstream is a compatibility goal for this slice only. It does not mean every upstream feature or state consumer is implemented. When experimenting, use a separate temporary `PASEO_HOME` as shown above.

The CLI binary is named `paseo-rs` and the desktop binary is named `paseo-desktop`. Nothing in this repository builds or installs a `paseo` executable, so an existing upstream `paseo` command is not overwritten or shadowed.

## Documentation

- [`docs/architecture.md`](docs/architecture.md): crate responsibilities and the process/thread model
- [`docs/compatibility.md`](docs/compatibility.md): pinned references and per-surface host-API status
- [`docs/development.md`](docs/development.md): verification gates, the fake Claude CLI, headless desktop scenes, test-home rules, and macOS app bundles

## License and attribution

This project is licensed under Apache-2.0 (`license = "Apache-2.0"` in the workspace manifest). The root [`LICENSE`](LICENSE) keeps the upstream Paseo copyright notice and Apache-2.0 text. The plugin fixture under `tests/fixtures/upstream/plugin-examples/local-plugin` is an unmodified copy of upstream `plugin-examples/local-plugin`; its upstream repository, revision, and license source are recorded in [`tests/fixtures/upstream/PROVENANCE.md`](tests/fixtures/upstream/PROVENANCE.md).

Third-party dependencies keep their own licenses:

- Rune (`rune` and `rune-kit`, from the pinned git revision): MIT, `Copyright (c) 2026 Anomaly`, per the checkout's `LICENSE`. The Rune repository also vendors the patched crates listed above; see the Rune repository and its `THIRD_PARTY_NOTICES.md` for their licenses.
- Boa (`boa_engine` 0.22.0): `Unlicense OR MIT`, as declared in its crate metadata.
- Oxc (the `oxc_*` 0.161.0 crates listed above): MIT, as declared in their crate metadata.
- Lucide icons (SVG bodies embedded in `crates/desktop/src/icons.rs`): ISC, with the Feather-derived icons also under MIT; the notice is in [`docs/third-party-notices.md`](docs/third-party-notices.md).
- Dashboard Icons (SVG provider icons in `crates/desktop/assets/provider-icons`, including LobeHub Icons and Simple Icons entries): Apache-2.0, MIT and CC0-1.0; the notices are in [`docs/third-party-notices.md`](docs/third-party-notices.md).

For license texts not shipped in those packages, and for all other transitive dependencies, see the corresponding upstream project.
