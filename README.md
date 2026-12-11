# paseo-rs

`paseo-rs` is a native Rust reimplementation of a narrow vertical slice of [Paseo](https://github.com/getpaseo/paseo), targeting macOS first. It uses Rune for the native desktop UI, Oxc for TypeScript/TSX/JSX transformation, and Boa for JavaScript plugin execution. The external Claude Code CLI is the only agent provider.

This is not a drop-in replacement for upstream Paseo. Compatibility is limited to the documented protocol, state, and plugin host-API subset; see [`docs/compatibility.md`](docs/compatibility.md) and [`docs/known-limitations.md`](docs/known-limitations.md).

## Current status

The MVP vertical slice for macOS contains:

- a loopback WebSocket daemon (`paseo-daemon`) with a `paseo.pid` singleton lock per `PASEO_HOME`, a subset of protocol-v1 workspace/agent/plugin requests, subscription fan-out, and persisted local state;
- the `paseo-rs` CLI for daemon, workspace, agent, and plugin operations;
- a Rune desktop app (`paseo-desktop`) that connects to a running daemon or starts an in-process one, with workspace/agent navigation, a simplified timeline, a text composer, interrupt, permission responses, plugin enable/disable/reload controls, plugin logs, and plugin workspace panels;
- a Claude Code CLI provider that spawns the native `claude` executable directly and speaks the stream-json/control protocol verified for Claude Agent SDK `0.3.326` / Claude Code `2.1.326`;
- an in-memory Oxc plugin compiler plus dedicated-thread Boa runtimes for the server and client parts of the pinned upstream `plugin-examples/local-plugin` fixture.

Not implemented: arbitrary npm packages, Node/CommonJS semantics, general React/React Native compatibility, community plugins, remote plugin sources, relay/Hub/pairing, SSH or TLS transport, and non-Claude providers.

## Dependency pins

- Rust `1.99.1` (`rust-toolchain.toml`, with `clippy` and `rustfmt`), edition 2024, workspace resolver 3
- Rune from git `https://github.com/anomalyco/rune` at `3884ddc3da28702fd2fb3eb5b737c866e07c69f8`
- All nine Rune `[patch.crates-io]` entries (`wgpu-hal`, `naga`, `winit`, `sctk-adwaita`, `parley_engine`, `accesskit_windows`, `accesskit_atspi_common`, `accesskit_unix`, `accesskit_macos`) use that same URL and revision
- Boa (`boa_engine`) `=0.22.0`
- `oxc_allocator`, `oxc_parser`, `oxc_semantic`, `oxc_transformer`, `oxc_span`, and `oxc_codegen` at `=0.161.0` (workspace pins), plus `oxc_ast`, `oxc_ast_visit`, and `oxc_diagnostics` at `=0.161.0` pinned directly by `paseo-plugin-compiler`

The unrelated crates.io `rune` scripting-language package is not used.

## Quick start

The commands below use a throwaway home so they never touch a real upstream `~/.paseo`. Binary paths assume Cargo's default target directory (`target/`); adjust them if you configured a different `build.target-dir`.

### 1. Build

```sh
cargo build --workspace --locked
```

This produces `target/debug/paseo-rs` (package `paseo-cli`) and `target/debug/paseo-desktop` (package `paseo-desktop`).

### 2. Create an isolated home

```sh
export PASEO_HOME=/tmp/paseo-rs-demo
mkdir -p "$PASEO_HOME"
```

Plugin runtimes only start when `pluginsEnabled` is `true` in `config.json`. To try the plugin fixture, write this before starting the daemon:

```sh
printf '%s\n' '{"version":1,"pluginsEnabled":true}' > "$PASEO_HOME/config.json"
```

### 3. Run the daemon

In one terminal:

```sh
export PASEO_HOME=/tmp/paseo-rs-demo
target/debug/paseo-rs daemon run
```

`daemon run` stays in the foreground until Ctrl-C/SIGTERM. It picks its listen address with upstream's precedence:

1. `--listen`, for example `target/debug/paseo-rs daemon run --listen 127.0.0.1:6768`;
2. the `PASEO_LISTEN` environment variable;
3. `daemon.listen` in `config.json`;
4. `127.0.0.1:${PORT:-6767}`.

`PORT` therefore only matters when `config.json` exists but has no `daemon.listen`; a missing `config.json` resolves to `127.0.0.1:6767`. An empty `PASEO_LISTEN` or `PORT` is not treated as unset and is rejected. `config.json` is always read, so an invalid file fails with `CONFIG_INVALID` even when `--listen` or `PASEO_LISTEN` is set. Only a single loopback TCP `host:port` is accepted (see [Error codes](#error-codes)).

### 4. Use the CLI

In another terminal:

```sh
export PASEO_HOME=/tmp/paseo-rs-demo

target/debug/paseo-rs daemon status
target/debug/paseo-rs workspace create .
target/debug/paseo-rs workspace ls
```

Agent commands need a Claude Code CLI that you have installed and authenticated yourself: `claude` on `PATH`, or a single-element `agents.providers.claude.command` array in `config.json`.

```sh
target/debug/paseo-rs agent run "Summarize this repository" --cwd .
target/debug/paseo-rs agent ls
target/debug/paseo-rs agent send <agent-id> "Continue with more detail"
target/debug/paseo-rs agent wait <agent-id>
target/debug/paseo-rs agent stop <agent-id>
```

The daemon launches Claude with `--include-partial-messages`, so assistant text streams as it is generated. Sending a message to an agent with no live Claude session (stopped, exited, or after a daemon restart) resumes it: the daemon relaunches Claude with `--resume <saved session id>` in the agent's stored working directory, with its stored model, mode, and launch environment, and then delivers the message. An agent with no saved session id starts a fresh Claude session from its stored config. If Claude reports that the saved session no longer exists, the daemon clears the saved id so the next message starts a new session.

Install the pinned local plugin fixture and inspect it:

```sh
target/debug/paseo-rs plugin install ./tests/fixtures/upstream/plugin-examples/local-plugin
target/debug/paseo-rs plugin ls
target/debug/paseo-rs plugin logs local-example
```

Only local directory sources are accepted; write relative paths with a leading `./` or `../` (a bare `tests/...` is treated as a remote source and rejected). The daemon loads the plugin from that directory in place. Installation prints a trust warning: plugin server code runs unsandboxed on the daemon host, so only install directories you trust.

### 5. Launch the desktop app

```sh
PASEO_HOME=/tmp/paseo-rs-demo target/debug/paseo-desktop
```

The desktop has no `--home` flag; it uses `PASEO_HOME`, or `~/.paseo` when that is unset. If a daemon is already running for that home, the desktop connects to it. Otherwise it starts an in-process daemon for that home, which stops when the desktop quits; like upstream's managed launch, that daemon ignores `PASEO_LISTEN` and `PORT` and listens on `config.json` `daemon.listen`, or `127.0.0.1:6767`. When the connection fails, the connection status gives the reason, for example `Disconnected · daemon unreachable: ...`; frames from the daemon that the client cannot use show as `Disconnected · daemon protocol error: ...`. The desktop cannot create workspaces or agents; create them with the CLI, then select them in the desktop. With a workspace selected and the fixture plugin running, the plugin's workspace panel is rendered and its counter button calls the plugin's server RPC through the daemon.

## CLI command map

Global options (accepted at any subcommand level):

- `--home <dir>`: local daemon home (otherwise `PASEO_HOME`, then `~/.paseo`)
- `--host <host:port>`: connect directly to a daemon endpoint (`PASEO_HOST` is also read; `--home`/`--host` and `PASEO_HOME`/`PASEO_HOST` cannot be combined)
- `--json`: JSON output

Subcommands:

- `daemon run [--listen <host:port>]` (`--listen` overrides `PASEO_LISTEN`, `config.json` `daemon.listen`, and `127.0.0.1:${PORT:-6767}`), `daemon status`
- `workspace create [path]` (also `--path`, `--title`, `--project`, `--background`/`--no-background`, and `--isolation local|worktree` with the worktree options `--mode`, `--worktree-slug`, `--new-branch`, `--base`, `--branch`, `--pr-number`, `--forge`), `workspace ls [--background]`
- `agent ls [-g|--global]`
- `agent run <prompt> [--cwd <path>] [--title <title>] [--mode <mode>] [--provider claude] [--no-wait] [--timeout <seconds>]`, plus `--new-workspace local|worktree` with `--worktree-mode`, `--worktree-slug`, `--new-branch`, `--base`, `--branch`, `--pr-number`, `--forge` to create a workspace first and start the agent in it
- `agent send <id> [prompt] [--prompt-file <path>] [--no-wait] [--timeout <seconds>]`
- `agent stop <id>`, `agent wait <id> [--timeout <seconds>]`
- `plugin ls [id]`, `plugin logs <id>`, `plugin install <source> [--id <id>]`, `plugin enable <id>`, `plugin disable <id>`, `plugin reload <id>`, `plugin remove <id>`

Run `paseo-rs <group> <command> --help` for details. A worktree workspace (`--isolation worktree` or `--new-workspace worktree`) is a git worktree that paseo-rs creates under `$PASEO_HOME/worktrees/<repo hash>/<slug>`, in `branch-off` mode (the default: a new branch from `--base`, or from upstream's default base ref when omitted) or `checkout-branch` mode (an existing `--branch`). Worktree options without `--isolation worktree` / `--new-workspace worktree` are rejected. `checkout-pr` (`--pr-number`, `--forge`) and providers other than `claude` are rejected with an explicit error.

### Error codes

Errors are printed to stderr as `Error [CODE]: message`, or with `--json` as `{"error":{"code":...,"message":...}}`. Codes worth knowing:

- `DAEMON_UNREACHABLE`: the daemon could not be reached or closed the connection.
- `DAEMON_REQUEST_TIMEOUT`: the daemon did not answer a request in time.
- `DAEMON_PROTOCOL_ERROR`: the daemon sent a frame the client cannot use (invalid JSON, no envelope or message type, a response without a request id that does not decode, or a response to this request that does not decode, reported as `Response validation failed for <type>: ...`). The request fails at once instead of timing out.
- `CONFIG_INVALID` (`daemon run`): `config.json` could not be read or parsed.
- `LISTEN_INVALID` (`daemon run`): a malformed listen value, such as a bad or out-of-range port, an invalid extra listener, or an unparseable string.
- `LISTEN_UNSUPPORTED` (`daemon run`): a listen value upstream accepts but paseo-rs does not: multiple addresses, Unix sockets, Windows named pipes, or non-loopback hosts. The message names the loopback `host:port` alternative.
- `AGENT_RESUME_FAILED` (`agent send`): the agent had no live session and could not be resumed; the message starts with `Failed to resume agent:`. Other rejected sends use `SEND_FAILED`.

## State and coexistence with upstream Paseo

`paseo-rs` uses the same state-root convention as upstream Paseo: `PASEO_HOME` when set, otherwise `~/.paseo`. Only an exact `~` or a leading `~/` is expanded, and the path is resolved lexically without canonicalization. In that directory the daemon reads and writes upstream-shaped `config.json`, the `paseo.pid` lock, project/workspace registries, agent records, and the `paseo.db` SQLite timeline and queued-prompt tables.

Sharing state with upstream is a compatibility goal for this slice only. It does not mean every upstream feature or state consumer is implemented. When experimenting, use a separate temporary `PASEO_HOME` as shown above.

The CLI binary is named `paseo-rs` and the desktop binary is named `paseo-desktop`. Nothing in this repository builds or installs a `paseo` executable, so an existing upstream `paseo` command is not overwritten or shadowed.

## Documentation

- [`docs/architecture.md`](docs/architecture.md): crate responsibilities and the process/thread model
- [`docs/compatibility.md`](docs/compatibility.md): pinned references and per-surface host-API status
- [`docs/known-limitations.md`](docs/known-limitations.md): accepted deviations and user-facing limits
- [`docs/development.md`](docs/development.md): verification gates, the fake Claude CLI, headless desktop scenes, and test-home rules

## License and attribution

This project is licensed under Apache-2.0 (`license = "Apache-2.0"` in the workspace manifest). The root [`LICENSE`](LICENSE) keeps the upstream Paseo copyright notice and Apache-2.0 text. The plugin fixture under `tests/fixtures/upstream/plugin-examples/local-plugin` is an unmodified copy of upstream `plugin-examples/local-plugin`; its upstream repository, revision, and license source are recorded in [`tests/fixtures/upstream/PROVENANCE.md`](tests/fixtures/upstream/PROVENANCE.md).

Third-party dependencies keep their own licenses:

- Rune (`rune`, from the pinned git revision): MIT, `Copyright (c) 2026 Anomaly`, per the checkout's `LICENSE`. The Rune repository also vendors the patched crates listed above; see the Rune repository and its `THIRD_PARTY_NOTICES.md` for their licenses.
- Boa (`boa_engine` 0.22.0): `Unlicense OR MIT`, as declared in its crate metadata.
- Oxc (the `oxc_*` 0.161.0 crates listed above): MIT, as declared in their crate metadata.

For license texts not shipped in those packages, and for all other transitive dependencies, see the corresponding upstream project.
