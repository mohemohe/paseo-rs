# Paseo.rs

**English** | [日本語](README.ja.md)

Paseo.rs is a native Rust reimplementation of [Paseo](https://github.com/getpaseo/paseo), the development environment for running many coding agents side by side. It contains a daemon, a CLI (`paseo-rs`) and a desktop app (`paseo-desktop`) drawn with [Rune](https://github.com/anomalyco/rune) instead of Electron.

> [!WARNING]
> **Paseo.rs is experimental.** It is an unofficial project and not a drop-in replacement for Paseo. Most features are implemented, but many have only been checked by automated tests against stand-ins, and little has been tried outside macOS. Expect bugs and breaking changes.
>
> By default it uses the same home as Paseo (`~/.paseo`). Try it with a [separate home](#build-from-source) first, and back up anything you care about.

## Status

| Platform | Status |
| --- | --- |
| macOS 13 or later, Apple silicon | Main target. Developed and tested on this platform. |
| macOS 13 or later, Intel | Builds in CI. Not tried on a real machine. |
| Linux x86_64, Windows x86_64 | Builds in CI. Hardly tried on real machines, and [some features are missing](#not-implemented). |
| iOS, Android, web | Not planned. Use the clients of upstream Paseo. |

The wire protocol and the files in the home follow upstream Paseo. The CLI and the desktop app can also connect to an upstream daemon; this is tested against version `0.20.3`.

## Features

### Agents

- **Built-in providers:** Claude Code, Codex, GitHub Copilot, OpenCode, Pi, Oh My Pi (off by default), Antigravity and Muse Code
- **More providers:** fx, goose, Hermes and Hoplite, a catalog of other ACP agents such as Cursor, Gemini CLI and Mistral Vibe, custom commands, and providers from plugins
- Model, effort, permission mode and provider options, also while an agent runs, and switching a running agent to another provider
- Message queue, steering, interrupting, rewinding, forking, importing existing sessions, and resuming after a restart
- Permission requests, questions, plans, subagents and usage meters
- Tools that let agents start and message other agents, manage workspaces, terminals and schedules, and use the browser
- Management of the bundled agent skills

### Desktop app

- Projects and workspaces in a sidebar with status, labels, pins, archive and undo; several windows and split panes
- Timeline with Markdown, Mermaid diagrams, formulas, diffs, search and a prompt outline
- Composer with attachments, `@` mentions, slash commands, issue and pull request search, drafts and agent profiles
- File explorer and editor with syntax highlighting, find and replace, and optional Vim keys; previews of images, Markdown and HTML
- Terminals that survive a daemon restart, and a browser tab that agents can control (macOS)
- Command center, configurable shortcuts, themes, and an English and Japanese interface
- Updates inside the app

### Git

- Worktrees for each workspace, with setup commands, scripts and services from `paseo.json`
- Diffs with review comments, commit, pull, push, merge and stash
- Pull requests with checks, reviews and logs; GitHub, GitLab and Gitea are supported to different degrees

### Remote access and automation

- Connections over TCP, Unix sockets, Windows named pipes, SSH and an end-to-end encrypted relay
- Several hosts in one window, and agents that work across hosts
- Passwords, accounts, device keys, invitations and access scopes
- Public tunnels for services through `cloudflared` or Tailscale Funnel
- Schedules and heartbeats, an MCP server for other apps, and Paseo Hub

### Plugins

- Installation from a registry, Git, npm or a local directory
- Server plugins with lifecycle hooks, RPC, settings, providers, usage sources and sign-in
- Client plugins with panels, screens, sidebar items, commands, composer and timeline items, and themes

Client plugins run in [Boa](https://github.com/boa-dev/boa), and [Oxc](https://github.com/oxc-project/oxc) compiles their TypeScript and JSX. Server plugins run in a separate process, which uses your own Node.js when a plugin needs Node.js APIs. All upstream bundled plugins compile and their server parts load in tests; that does not mean every screen of theirs looks or works as it does upstream.

## Not implemented

**On every platform**

- Voice: dictation, voice mode and the `speak` tool. The settings can be saved but do nothing. Not planned.
- The web interface that the upstream daemon can serve, and a Docker image
- Updating the daemon by remote request
- A Nightly update channel ([#873](https://github.com/mohemohe/paseo-rs/issues/873))
- Interface languages other than English and Japanese
- Markdown details: separate styles for h5 and h6, bullets that change with depth, and striped tables ([#64](https://github.com/mohemohe/paseo-rs/issues/64))

**On Linux and Windows**

- Web pages inside the browser tab, which shows only the address bar, and therefore browser control by agents
- HTML file previews and the plugin components `DocumentFrame` and `HtmlFrame` ([#958](https://github.com/mohemohe/paseo-rs/issues/958))
- Desktop notifications
- Windows only: terminals that survive a daemon restart ([#896](https://github.com/mohemohe/paseo-rs/issues/896))

**In plugins**

- Full React and React Native compatibility. The common components and hooks are there, but some are approximations.
- Tunnel providers registered by plugins
- Dynamic `import()` with a computed path
- `Intl` in client plugins for languages other than English and Japanese, and `Intl.Segmenter`, `DisplayNames` and `DurationFormat` ([#958](https://github.com/mohemohe/paseo-rs/issues/958))

## Implemented but not verified

These exist in the code but have not been confirmed in real use. Reports are welcome in the [issues](https://github.com/mohemohe/paseo-rs/issues).

- **Linux and Windows as a whole.** In particular: in-app updates, the native file dialogs, Windows named pipes, and the check of who connects to the browser proxy on Windows ([#873](https://github.com/mohemohe/paseo-rs/issues/873))
- **The Intel build for macOS**
- **In-app updates from a published release.** v0.1.0 does not contain the updater, so no public release has been updated this way yet.
- **Real agents and services.** Automated tests use stand-ins for the agent CLIs, GitHub, GitLab, Gitea, the usage APIs, Paseo Hub, the relay server, public tunnels and push notifications. They do not show that the real ones work in every case.
- **Some native macOS actions.** Attaching files through the Open panel, dragging them from Finder, pasting from the system clipboard, and a full pass through the interface with the real Claude Code CLI still need a check by hand ([#30](https://github.com/mohemohe/paseo-rs/issues/30))
- **The upstream mobile and web apps with the Paseo.rs daemon.** Only the upstream CLI and daemon are part of the interoperability tests.

## Install

Agents need their own CLI, installed and signed in by you, for example [Claude Code](https://docs.anthropic.com/en/docs/claude-code) or [Codex](https://github.com/openai/codex). Server plugins that use Node.js APIs also need `node` on `PATH`.

Download a build from the [releases page](https://github.com/mohemohe/paseo-rs/releases):

- **macOS:** open the `.dmg` and drag `Paseo.rs.app` to Applications. It is signed and notarized. The CLI is at `Paseo.rs.app/Contents/MacOS/paseo-rs`.
- **Linux and Windows:** unpack the archive and run `paseo-desktop` or `paseo-rs`. The builds are not signed. Keep the programs together in one folder.

v0.1.0 is much older than this README and has no Intel build for macOS. Build from source to get the features listed here.

## Build from source

You need Git and [rustup](https://rustup.rs/); `rust-toolchain.toml` selects Rust 1.99.1. On Linux, also install the packages listed in the `build-linux` job of [`release.yml`](.github/workflows/release.yml).

```sh
git clone https://github.com/mohemohe/paseo-rs.git
cd paseo-rs
cargo build --workspace --locked
```

Start the desktop app with a separate home, so that it does not touch `~/.paseo`:

```sh
export PASEO_HOME=/tmp/paseo-rs-demo
mkdir -p "$PASEO_HOME"
printf '%s\n' '{"version":1,"pluginsEnabled":true,"daemon":{"listen":"127.0.0.1:6768","relay":{"enabled":false}}}' > "$PASEO_HOME/config.json"
target/debug/paseo-desktop
```

The app starts a daemon for that home, or connects to one that is already running. Port 6768 keeps it apart from an upstream daemon on the default port 6767. The relay is turned off here because a `config.json` without that setting turns it on, as in upstream.

To work without the app, run the daemon yourself:

```sh
target/debug/paseo-rs daemon start
target/debug/paseo-rs workspace create . --isolation local
target/debug/paseo-rs run "Summarize this repository" --cwd .
target/debug/paseo-rs ls
target/debug/paseo-rs daemon stop
```

On macOS, `scripts/build_macos.sh` builds `dist/macos/release/Paseo.rs.app`.

## Before you use it

- **Plugins are not sandboxed.** Their server code runs with your permissions on the daemon host. Install only plugins you trust.
- **Direct TCP connections are not encrypted.** Keep the daemon on loopback and use the relay or SSH for remote access.
- **The relay can be on.** With an existing `config.json` that does not mention it, the daemon connects to `relay.paseo.sh` so that paired devices can reach it. Set `daemon.relay.enabled` to `false` to turn it off.
- **Usage meters read your login.** The daemon reads the Claude Code login from the Keychain or `~/.claude`, and that of Pi, and sends the token to Anthropic's API. Set `daemon.usage.enabled` to `false` to turn this off.
- **The app checks for updates** at `mohemohe.github.io`. You can turn this off in the settings.
- **Archiving a worktree can delete ignored files** such as `.env`. Undo does not bring them back.

## Documentation

- [Usage](docs/usage.md): the daemon, the CLI commands, the desktop app, configuration and error codes
- [Compatibility](docs/compatibility.md): the protocol, the plugin API and differences from upstream
- [Architecture](docs/architecture.md): crates, processes and data flow
- [Development](docs/development.md): checks, tests and app bundles

## License

Apache-2.0. [`LICENSE`](LICENSE) keeps the copyright notice of upstream Paseo. The plugin fixture in `tests/fixtures/upstream` is copied from upstream; see its [provenance](tests/fixtures/upstream/PROVENANCE.md).

Third-party code keeps its own license: Rune (MIT, `Copyright (c) 2026 Anomaly`), Boa (Unlicense or MIT) and Oxc (MIT), among others. Rune comes from a pinned Git revision, which also supplies patched versions of several crates; it is unrelated to the `rune` package on crates.io. The icons come from Lucide, [Dashboard Icons](https://github.com/homarr-labs/dashboard-icons) and upstream Paseo. See the [third-party notices](docs/third-party-notices.md).
