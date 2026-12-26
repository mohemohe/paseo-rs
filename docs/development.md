# Development

Verification gates and test-only infrastructure for this repository.

## Required gates

Run all four before considering a change complete:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

`Cargo.lock`, the dependency pins in `Cargo.toml`, and `rust-toolchain.toml` (Rust `1.99.1` with `clippy` and `rustfmt`) are part of the compatibility contract. Do not change them in unrelated work. All crates inherit the workspace lint `unsafe_code = "deny"`. Fix lint findings in code instead of adding `#[allow(...)]`.

## Plugin host

Before running daemon, CLI, or desktop tests with server plugins, build the worker in the same profile with `mbxl build -j 3 -p paseo-plugin-runtime --bin paseo-plugin-host`. Ship `paseo-plugin-host` beside the CLI and desktop executables or set `PASEO_PLUGIN_HOST_BIN` to its absolute path. If the worker is missing, the server plugin reports a failed status with the paths searched. Install the worker and reload the plugin to retry. Only daemon unit tests can select an in-process worker.

## Integration tests

Each crate with integration tests has one target, `tests/it/main.rs`. The `paseo-desktop-app` package builds `crates/desktop/tests/it/main.rs`. Register new test files there with `mod` and load shared helpers once at the root. To run one module, use `--test it -- <module>::`, for example `--test it -- agent_attention::` for the daemon.

Tests in a crate run concurrently in the same process. Use child-only environment overrides and temporary directories. The config mode test changes the process umask, the provider diagnostic needs a login shell with a custom home, and rendering a headless scene fixes timestamp formatting for the rest of the process. These tests use `tests/support/isolated.rs` to run in child processes of the same test binary.

## Test homes and isolation

Tests must never read or write the developer's real `~/.paseo`.

- Daemon, CLI, desktop, and persistence tests create their state home with `tempfile::tempdir()` and pass it explicitly (for example as `DaemonConfig::paseo_home`, `BridgeOptions::home`, or `--home`).
- CLI integration tests clear inherited `PASEO_HOST` and select a temporary home through `--home` or a child-only `PASEO_HOME`. Tests of default-home behavior use a temporary working directory.
- Listen-precedence tests never mutate the test process environment: `paseo_core::config::resolve_listen_address` takes the environment lookup as a function, and `crates/cli/tests/it/daemon_listen.rs` also removes `PASEO_LISTEN` and `PORT` from the child, sets overrides on the child only, and uses listen values that are rejected before the pid lock or any socket is touched.
- In `crates/daemon/tests/it/`, `connected_hosts.rs` covers host management and routing. `tunnels.rs` and `workspace_scripts.rs` use a fake tunnel provider. `network_tunnel.rs` uses simulated interfaces and loopback sockets for Tailscale listener changes and direct and routed TCP echo tests. These tests need no Cloudflare or Tailscale account.
- Test daemons listen on port `0` (`listen: "0"`) so the OS picks a free loopback port. Desktop bridge tests run without a Rune window and use bounded waits.
- Worktree tests (`crates/daemon/tests/it/worktree_sessions.rs`, `crates/cli/tests/it/worktree_cli.rs`) run `git init` in a temporary directory, so worktrees are created only under the temporary home.
- Never write to `tests/fixtures/upstream/**`. Tests that install the plugin fixture copy `tests/fixtures/upstream/plugin-examples/local-plugin` into a temporary directory first.
- Tests never use the real `claude` binary or a paid API. Tests exercise explicit permission answers and automatic decisions under a configured tool policy against the fake CLI.
- `crates/cli/tests/it/daemon_lifecycle.rs` launches the real managed child with Claude disabled, a temporary home and a conflicting `PASEO_LISTEN`. It checks that the saved listener wins, that removed launch flags return `REMOVED_LAUNCH_OPTION` and that `daemon restart` preserves the PID.
- Tests that inject a daemon or desktop bridge backend use offline integrations, so they never reach the developer's forge logins, the Claude Code Keychain item or credentials file, or the network: `paseo_daemon::start_daemon_with_integrations` (or `BridgeOptions::daemon_launcher`) with fake or nonexistent `gh`, `glab` and SSH programs and a `ClaudeUsageBackend` with no login or with fake credentials and canned OAuth profile and usage responses, as `crates/desktop/tests/support/offline_daemon.rs` and `crates/daemon/tests/it/sidebar_git.rs` do. `start_daemon` uses real integrations. Default bridge options use the installed host launcher and cannot start a daemon without one. A bridge connected to a daemon it did not start (the upstream interop test) sets `BridgeOptions::usage_reports` to `false`, so that daemon is never asked for usage reports, which would read the user's Claude login.

For reload regressions, see `crates/cli/tests/it/daemon_config.rs` and `crates/daemon/tests/it/daemon_config_rpc.rs`. Check the first save on a fresh home, malformed listener rejection and repeated reloads. Pending restart paths should repeat until reverted or restarted. Check `appliedPaths` for mixed provider edits (`agents.providers`) and reordered extra listeners (`daemon.listen`). A live `pluginsEnabled` change should appear once. See `crates/daemon/tests/it/plugin_management.rs` for the restart check after plugin operations.

With `PASEO_FAKE_CLAUDE_RECORD_DIR` set, each fake `--version` probe appends its PID to `versions.log`. See `crates/daemon/tests/it/provider_snapshot.rs` for probe reuse, all-target refresh, first-result delivery and mode icon fallback. Desktop tests in `crates/desktop/src/composer_tests.rs` cover explicit disable, transient failures and hash-only updates to inactive targets. The fake’s `PASEO_FAKE_CLAUDE_SCRIPT=rate-limit-observation` emits a `rate_limit_event` for `crates/daemon/tests/it/usage_observations.rs`. That test also checks credential changes, profile conflicts and expiry. The CLI report tests are in `crates/cli/tests/it/usage_cli.rs`.

When adding an integration test, create the temporary home explicitly; do not rely on ambient environment variables.

## Fake Claude CLI

Claude provider tests use the test-only binary `paseo-agent-fake-claude` (`crates/agent/src/bin/paseo-agent-fake-claude.rs`). No real Claude installation or account is needed.

It is built by `cargo build --workspace --locked` and by `cargo test --workspace --locked` (as part of `paseo-agent`'s integration tests). To build it on its own:

```sh
cargo build -p paseo-agent --bin paseo-agent-fake-claude --locked
```

How tests find and use it:

- `crates/agent` integration tests use Cargo's `CARGO_BIN_EXE_paseo-agent-fake-claude` path.
- For daemon, CLI, and desktop integration tests, use `fake_claude::find()` from `crates/desktop/tests/support/fake_claude.rs` to look for the binary in the enclosing `debug` or `release` directory (including nested mbx builds), then in the workspace’s `target/debug/`. If the binary is missing (for example when running only daemon tests on a clean tree), those tests fail with the command that builds it.
- Tests point the daemon at the fake through the temporary home's `config.json`. The `command` array may contain only the executable path:

```json
{
  "agents": {
    "providers": {
      "claude": {
        "command": ["/absolute/path/to/paseo-agent-fake-claude"],
        "env": { "PASEO_FAKE_CLAUDE_SCRIPT": "stream" }
      }
    }
  }
}
```

- `PASEO_FAKE_CLAUDE_SCRIPT` selects a scripted scenario (for example `stream`, `metrics` (timings, token and cache counts, steps and cumulative cost), `permission-allow`, `interrupt`, `early-eof`, `malformed`, `nonzero-exit`, or `controls-unsupported` / `controls-silent`, which reject or never answer `set_model`, `set_permission_mode` and `apply_flag_settings`).
- `PASEO_FAKE_CLAUDE_RECORD_DIR` makes the fake write what it received (`argv.json`, `cwd.txt`, `env.json`, `stdin.jsonl`, and `controls.jsonl` with each session-configuration request and the resulting model, permission mode and flag settings) for assertions. Discovery processes also append their PIDs to `discoveries.log`.
- The fake advertises an empty model list by default. Set `PASEO_FAKE_CLAUDE_MYTHOS=1` in the provider environment to advertise Mythos 5.2 during initialization.
- `PASEO_FAKE_CLAUDE_REPLY` replaces the streamed reply's text ("Hello world" by default; an empty value keeps it). It is streamed as two `text_delta` chunks split after its first line, so a test can stream a Markdown reply.
- `PASEO_FAKE_CLAUDE_CANCEL_SYNC_DIR`, `PASEO_FAKE_CLAUDE_CHUNK_MODE`, `PASEO_FAKE_CLAUDE_HOLD_MS`, `PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS`, `PASEO_FAKE_CLAUDE_INITIALIZE_ID`, and `PASEO_FAKE_CLAUDE_PARTIAL` control timing, output chunking, cancellation synchronization, and initialization edge cases. The fake's source is the authoritative reference.

In scenarios that support partial replies, the fake emits `stream_event` only when launched with `--include-partial-messages` and `PASEO_FAKE_CLAUDE_PARTIAL` is unset or has a value other than `0`. `crates/agent/tests/it/claude_provider.rs` checks both conditions.

`crates/daemon/tests/it/agent_resume.rs` restarts the daemon with the same temporary home and checks `argv.json` for the partial-message flag and `--resume <saved session id>`. It also checks that a stopped session is loaded before a mode change and that a failed change preserves the saved mode. `agent_config.rs` checks that a restart requested during steering waits until the next send while idle.

- `missing-resume` reports `No conversation found with session ID` for the saved ID. The test checks that the old process receives EOF and the next send omits `--resume`. With `missing-resume-mismatch`, the error names a different ID and the saved ID is retained.
- `resume-startup-error` exits with status 7 only when launched with `--resume`.
- `interrupt-exit` exits after the first interrupt. `crates/desktop/tests/it/vertical_slice.rs` checks that the next send restarts Claude with the saved session ID.

`crates/agent/tests/it/fake_upstream_shapes.rs` checks model discovery, schema-compliant JSON replies to branch naming prompts and the response to upstream’s `initialize` request. Discovery processes append their PIDs to `discoveries.log` without overwriting interactive session records. The fake acknowledges MCP configuration with `mcp_servers_applied: true`.

With `PASEO_FAKE_CLAUDE_SCRIPT=mcp`, the fake discovers SDK servers from `mcpServers` entries with `type: "sdk"` and from `sdkMcpServers` names or objects with a `name`. It sends `initialize`, `notifications/initialized` and `tools/list` over `mcp_message` in server name order. Send `mcp:demo:echo {"text":"hello"}` to call the discovered server via `tools/call`. Other prompts use the normal stream reply. HTTP, stdio and SSE servers do not trigger SDK requests. The SDK host lives in `crates/agent/tests/it/fake_mcp.rs` only.

The fake implements only the scripted cases the tests need. Running against a real Claude CLI is a manual, opt-in check outside the automated suite.

## Headless desktop scenes

`paseo-desktop` registers these deterministic scenes with Rune's headless tooling (`crates/desktop/src/scenes.rs`):

- `default`
- `session-streaming` (a reply streaming, with the composer's Fast and Ultracode toggles on)
- `timeline-thinking` (expanded reasoning) and `turn-stats` (the footer hover card)
- `context-details` (the hover card of the composer's context ring, with plugin usage)
- `sidebar-row-menu`, `sidebar-label-create`, `sidebar-selection` and `archive-confirm`
- `timeline-tools` (the top of the default turn, a tool-call summary expanded with an edit's diff open)
- `pending-permission`
- `plugin-counter`
- `live-plugin-panel`
- `disconnected`
- `visible-error`
- `settings` (Settings on 一般)
- `settings-plugins` (Settings → プラグイン, with a failed plugin and a log tail)
- `settings-host-picker` and `settings-connected-hosts` (host selection and management)
- `settings-add-host`, `settings-add-host-direct` and `settings-add-host-link` (the steps of adding a host)
- `settings-remote-daemon` and `settings-remote-plugins` (a selected remote host)
- `provider-detail` (provider and model controls)
- `history` (履歴 beside the sidebar)
- `command-center` (the 検索 overlay, ⌘K)
- `composer-attachments` (the composer with a typed prompt, an image thumbnail and an uploaded file)
- `model-menu` (the composer's model selector open above it)

List them:

```sh
cargo run -p paseo-desktop-app -- --list-scenes
```

Write a scene's element tree as JSON:

```sh
cargo run -p paseo-desktop-app -- --scene default --tree /tmp/paseo-tree.json
```

Render a scene to a PNG without opening a window:

```sh
cargo run -p paseo-desktop-app -- --scene pending-permission --snap /tmp/paseo-permission.png
```

These flags belong to Rune, not to `paseo-desktop`. `cargo run -p paseo-desktop-app -- --help` prints Rune's full tooling flag list (for example `--size`, `--theme`, `--at`, `--script`, `--frames`, `--out`, `--video`, `--strip`, `--tree-at`). The pinned Rune revision enables these flags in debug builds. Desktop tests also enable Rune's `tooling` feature through a dev-dependency. Ordinary release builds exclude that dev-dependency and ship without headless flags.


Git success captions expire after one second in both headless and live runs.
Headless runs use the mock scene state only: the live bridge is not installed, so no network connection, daemon, agent, or plugin runtime is started and `PASEO_HOME` is not touched. `plugin-counter` and `live-plugin-panel` are UI fixtures, not evidence of the live plugin RPC path; that path is covered by the desktop integration tests described in [`compatibility.md`](compatibility.md#verified-fixture-behavior).

### Automated headless tests

The desktop tests drive Rune in process through `rune::App::args(..).try_run()`. Run individual suites from the repository root.

```sh
MBX_DISPLAY=plain mbx test -j 3 --workspace --locked --lib -- tests::script_replay --test-threads=4
MBX_DISPLAY=plain mbx test -j 3 --workspace --locked --test it -- plugin_e2e_tests:: --test-threads=4
MBX_DISPLAY=plain mbx test -j 3 --workspace --locked --test it -- live_e2e_tests:: --test-threads=4
MBX_DISPLAY=plain mbx test -j 3 --workspace --locked --test it -- headless_snapshots:: --test-threads=4
```

- **Element tree and accessibility**: unit tests in `crates/desktop/src/tests.rs` render every scene with `rune::Runtime` and check keys, roles, labels, and accessibility state.
- **Scripted input** (`tests::script_replay` in `crates/desktop/src/tests.rs`): Rune's `--script` runner replays the JSON fixtures in `crates/desktop/tests/fixtures/scripts/` and `tests/fixtures/ui/primary_flow.json` against a scene. Rune does the hit testing, focus, and key routing; the tests do not call handlers directly. Each test checks the `--tree` and `--tree-at mark:NAME` element dumps, plus a copy of the final state taken by an observing `AppSpec::poll` hook that wraps the real `live::poll`. The scripts cover typing and pressing Enter in the composer, approving and denying a permission card, the primary navigation → prompt → interrupt → counter flow, pressing the `live-plugin-panel` counter, and reloading a plugin from the Settings page. For the live-mode scripts, an in-memory channel stands in for the bridge, so no thread or daemon is started. For the counter, a later panel render (revision 2, handler 2) is delivered mid-script. The test then asserts that each press sends `DispatchPluginUiEvent` with the revision and handler id of the tree on screen at that moment. For the reload (`plugin_settings_reload.json`), the script opens Settings from the sidebar footer, goes to ホスト → プラグイン, selects `local-example` and taps its Reload control. The test asserts that the UI sends one `ReloadPlugin` for that id and shows the reload as in progress with the plugin's controls disabled. It then feeds the bridge's reload result, a refreshed plugin list, and the restarted runtime's panel through the channel. At the `reloaded` mark the Settings page must show `Local example を再読み込みしました` and the refreshed version; the script then taps 戻る, and the plugin panel tab, still open, must show the restarted runtime's first render. The element tree after reload must also show `Previous runtime cleanup: completed`.
- **Plugin end-to-end test** (`crates/desktop/tests/it/plugin_e2e_tests.rs`) clicks the counter through Rune and updates it via RPC through a real daemon. After a reload from 設定 → プラグイン, the test checks that the previous runtime ran its cleanup callback, the client console output is still visible and the counter responds to another click. The console keeps up to 200 entries and 16 KiB of message text in total.
- **Desktop end-to-end tests** (`crates/desktop/tests/it/live_e2e_tests.rs`) use the Rust daemon in a temporary `PASEO_HOME` with the fake Claude CLI configured for `interrupt` and a Markdown reply. The local test requires Git and skips if the fake is missing. Rune input passes through the views, `live::poll` and the bridge. The tests check the sidebar branch and diff, draft model, effort, mode and Fast settings, the first prompt, interruption and live control changes including Ultracode. They compare launch arguments, control request order and input including attachments against `argv.json`, `controls.jsonl` and `stdin.jsonl`. They also check Markdown headings, lists, tables and code, expanding and collapsing Thinking, Tokens and Cache in the statistics popover and forking to a draft with history. See the manual checklist below for attachment input methods.
- **PNG snapshots** (`crates/desktop/tests/it/headless_snapshots.rs`) use `--snap` with `--chrome` to include the title bar. At 1280×800 with `--scale 1`, the dark theme covers every scene and the light theme (`-light.png`) covers eight scenes (`default`, `composer-attachments`, `pending-permission`, `model-menu`, `schedules-list`, `explorer-files`, `timeline-tools` and `settings-plugins`). Only `default` and `composer-attachments` also run in the dark theme at 2× (2560×1600, `-2x.png`) and at 960×640 (`-960x640.png`). The tests share `crates/desktop/tests/support/png_decode.rs` with the tests in `src/view/session/markdown.rs`. They check dimensions, reject blank images and compare the renders with `crates/desktop/tests/golden/`.

  A pixel counts as different when any RGBA channel differs by more than 16. The pixelmatch-style anti-aliasing check looks for a pixel in either image with both darker and brighter neighbors and at most two equal-luma neighbors in its 3×3 neighborhood. The darkest or brightest neighbor must have enough identical RGBA neighbors in both images (three, or two at the image boundary). Luma is computed over white. At most 0.5% of all pixels may have anti-aliasing differences and at most 0.02% may have unexplained differences. A failing render is written to `$CARGO_TARGET_TMPDIR/paseo-desktop-snapshots/`.

Rune renders headless frames on a virtual clock. The scenes use the app's own font setup (`paseo_desktop::spec()` and `paseo_desktop::app()`): Inter for Latin text, Hiragino Kaku Gothic ProN for Japanese, and on macOS CoreText with font smoothing off (upstream's `-webkit-font-smoothing: antialiased`). On the machine that produced the goldens repeated runs are byte-identical. The anti-aliasing check allows small variations in edge coverage across GPUs and drivers. The scene distinctness check uses the raw difference count before that adjustment. After an intentional UI change, or on a machine whose GPU renders outside the tolerance, regenerate the goldens and look at every changed PNG before committing it:

```sh
PASEO_UPDATE_GOLDEN=1 MBX_DISPLAY=plain mbx test -j 3 --workspace --locked --test it -- headless_snapshots:: --test-threads=4
```

These tests need a GPU adapter for Rune's offscreen renderer (Metal on macOS). When Rune's `try_run` fails because the host has no wgpu adapter at all (its error starts with `no GPU adapter:`), the scripted-input and PNG snapshot tests print a `skipping ...: Rune found no GPU adapter ...` line and pass. Any other Rune error, including a `WGPU_ADAPTER_NAME` that matches no adapter, still fails. On a machine or CI runner that has a GPU, set `PASEO_REQUIRE_GPU_TESTS=1` to turn that skip into a failure. Both test suites support `cargo test` and `cargo test --release`.

### Manual macOS desktop checks

Use an authenticated Claude CLI and a test workspace. The tests in parentheses cover the corresponding behavior with Rune or the fake Claude CLI. Check real Claude replies and native macOS interactions manually.

- [ ] Rename a workspace in the sidebar. Create, assign and edit a label. Mark the workspace unread and then read. Archive it and undo the archive, checking that its agents return (`upstream_interop.rs` covers the bridge).
- [ ] Fork a completed turn. Check that a draft opens with the conversation history and the original tab stays open (`live_e2e_tests.rs`, `composer_interop.rs`).
- [ ] Open turn statistics and compare Tokens and Cache with the usage reported by Claude (`live_e2e_tests.rs`, `composer_interop.rs`).
- [ ] Expand and collapse Thinking in a reply that includes it (`live_e2e_tests.rs`).
- [ ] Use + to select and send an image and an ordinary file separately through the macOS Open panel. Check that cancelling adds no attachment (`live_e2e_tests.rs` overrides picker results through a test hook in `composer.rs`).
- [ ] Drag an image, one ordinary file and then multiple ordinary files from Finder into the conversation. Check the attachments and send each time (`live_e2e_tests.rs` passes paths to Rune).
- [ ] Copy an image and then a file to the system pasteboard. Attach each with ⌘V and send it (`live_e2e_tests.rs` uses an in-memory clipboard).

## Upstream daemon interop check (opt-in)

Install Git, Python 3 and upstream Paseo 0.20.3. Run these commands from the repository root. The launcher looks for `target/debug/paseo-agent-fake-claude`.

```sh
MBX_DISPLAY=plain mbx build -j 3 -p paseo-agent --bin paseo-agent-fake-claude --locked
scripts/test_upstream_interop.sh run
```

`run` uses a temporary home and a loopback port other than 6767. It disables the other providers and writes `daemon.tools.enabled` as `false` in `config.json`. The fake accepts `--allow-dangerously-skip-permissions` without an environment override. The tests modify workspaces, labels and agents. Keep them separate from your usual home and daemon.

The default run without filters proceeds in this order.

1. `upstream_interop.rs` checks desktop directory and plugin listings, subscription and release, renaming, pinning and unpinning, label snapshots, assignment, updates and deltas, unread and read state, archive and undo, replies and permission resolution.
2. `composer_interop.rs` checks model lists, attachment uploads, controls at creation and afterward, and the fake’s launch arguments, input and control requests against both daemons. It compares live statistics with history and forks at the reply’s `seqEnd`, checking that history precedes the new prompt. Upstream checks also cover Mythos 5.2 discovery and worktree name and branch generation.
3. `cli_interop.rs` checks JSON output for `agent run/ls/send/wait/logs/inspect` with the Rust CLI against the upstream daemon and the upstream CLI against the Rust daemon. The Rust CLI also checks `daemon status` and `agent stop` while idle.
4. `relay.rs` connects the upstream CLI to this daemon, and the Rust client to an upstream daemon it starts itself, through a relay that runs inside the test. It needs only `PASEO_RS_UPSTREAM_BIN`.
5. `hosts_interop.rs` checks connected host routing in both directions, typed host and tunnel RPCs, and a ticket-based TCP echo over loopback. Run it alone with `scripts/test_upstream_interop.sh run -- hosts_interop::`.
6. The launcher uses `daemon stop --home <isolated-home> --keep-terminals` to request shutdown over RPC, waits up to 20 seconds from the start of shutdown for the recorded PID to exit, then runs `run --profile live` with a fresh temporary home. `live_e2e_tests.rs` exercises the desktop flow above, including interruption, recorded launch arguments, controls, prompts and attachments, and Markdown rendering. The reply must match `crates/desktop/tests/fixtures/live_markdown_reply.md` including its final newline.

```sh
scripts/test_upstream_interop.sh run -- composer_interop:: cli_interop::
scripts/test_upstream_interop.sh run --profile live
scripts/test_upstream_interop.sh run --profile live -- live_desktop_drives_an_upstream_daemon
scripts/test_upstream_interop.sh start --profile markdown
# After inspection, set scratch to the root printed after "Scratch:".
scripts/test_upstream_interop.sh stop "$scratch"
```

`stream` (the default) uses a plain reply. `markdown` uses a Markdown reply. `interrupt` and `live` use Markdown and wait for an interrupt on the first turn.

With `run --profile live`, the launcher sets `PASEO_RS_UPSTREAM_REQUIRE_FULL_LIVE=1` and runs each filter after `--` against `--test it -- <filter>`. Without filters it uses `live_e2e`. All other profiles run supplied filters against `--test it -- <filter>` and skip the follow-up live run.

`PASEO_RS_UPSTREAM_BIN` defaults to `/Applications/Paseo.app/Contents/Resources/bin/paseo`. `PASEO_RS_UPSTREAM_ALLOW_VERSION` specifies an accepted version output prefix. `PASEO_RS_TEST_WRAPPER` selects an executable in place of `MBX_DISPLAY=plain mbx`. Set `PASEO_RS_TEST_LOCK` to a lock file path to run the default command or wrapper under `lockf -k "$PASEO_RS_TEST_LOCK"`. If the variable is unset or empty, the launcher runs the command directly.

`start` leaves the daemon running and prints export commands for `PASEO_RS_UPSTREAM_PASEO_HOME`, `PASEO_RS_UPSTREAM_SCRATCH` and `PASEO_RS_UPSTREAM_BIN` for individual runs. Pass the parent of `PASEO_RS_UPSTREAM_SCRATCH` (the `workspaces` directory) to `stop <scratch>`. Shutdown normally removes the temporary directory.

At shutdown, `None` under `Daemon teardown warnings (PID …)` means the daemon log contained neither `exited unexpectedly` nor `Failed to observe`. A match causes a nonzero exit even if the tests passed and prevents later phases from running. This check can miss other protocol errors. For a closer look, use `start` and inspect `<scratch>/logs/daemon.log` before stopping. If the launcher prints `retained`, check the indicated directory and process state.

Check `daemon reload`, `daemon stop`, `agent send --no-wait` and the display of pending permission requests manually with the Rust CLI. For the real Claude CLI and native interactions, see [Manual macOS desktop checks](#manual-macos-desktop-checks).

## macOS app bundles

To try the desktop app like a normal Mac app, build a bundle:

```sh
scripts/build_macos.sh        # release
scripts/build_macos_debug.sh  # debug
```

Both scripts are thin wrappers around `scripts/lib/macos_app.sh`. They run only on macOS, can be started from any directory, and take no arguments. Each one:

1. refuses to run if `dist/`, `dist/macos/`, `dist/macos/<profile>/` or the bundle path is a symlink, so it never creates or deletes a bundle outside the repository;
2. reads the target directory and workspace version with `mbx metadata --format-version 1 --no-deps --locked` and parses the output with macOS's `plutil`.
3. runs `mbx build -j 3 --locked --message-format=json-render-diagnostics` for all three binaries from the workspace root. The release script adds `--release`. Both scripts use `plutil` to read executable paths from Cargo's `compiler-artifact` messages, so only binaries from this build are packaged, including when using a custom `build.target-dir` or `CARGO_TARGET_DIR`. An explicit target (`CARGO_BUILD_TARGET` or `build.target`) must match the host triple from `rustc -vV`.
4. deletes the previous bundle of the same profile only, then assembles `dist/macos/<profile>/Paseo.rs.app` (`dist/` is git-ignored).
5. signs the three binaries before signing the bundle and verifies the result with `codesign --verify --deep --strict`. Signing uses `PASEO_RS_CODESIGN_IDENTITY` when set and ad-hoc signing otherwise.
6. prints the bundle path and an `open` command.

Bundle contents:

| Path | Content |
| --- | --- |
| `Contents/Info.plist` | `CFBundleIdentifier` `dev.paseo-rs.desktop` (debug: `dev.paseo-rs.desktop.debug`), distinct from upstream Paseo's `sh.paseo.desktop`; name `Paseo.rs` (debug: `Paseo.rs Debug`); version from the workspace version; `LSMinimumSystemVersion` `13.0` (the value Rune's own bundler uses); `NSHighResolutionCapable` |
| `Contents/MacOS/Paseo.rs` | launcher script (`CFBundleExecutable`), copied from `scripts/lib/macos_app_launcher.sh` |
| `Contents/MacOS/paseo-desktop` | the Rune desktop binary |
| `Contents/MacOS/paseo-rs` | the CLI, usable as `Paseo.rs.app/Contents/MacOS/paseo-rs ...` |
| `Contents/MacOS/paseo-plugin-host` | supervised plugin worker discovered beside the desktop and CLI executables |
| `Contents/PkgInfo` | standard bundle signature |
| `Contents/Resources/AppIcon.icns` | Paseo.rs icon generated from `assets/icon.png` (`CFBundleIconFile` set to `AppIcon`) |

Both builds copy `crates/desktop/assets/AppIcon.icns` before signing. Regenerate `crates/desktop/assets/AppIcon.{icns,ico,png}` from `assets/icon.png` with `python3 scripts/gen_app_icon.py` (Python 3 standard library only). Building the bundle does not require Python.

The bundles are for local use: built for the host architecture, not notarized, and without the hardened runtime.

### State home

The desktop takes `--home <path>` or `--home=<path>` ahead of `PASEO_HOME` (including a value imported from the login shell). Both use the same resolver, expanding `~` and `~/` and resolving relative paths from the working directory. The default is `~/.paseo`, shared with upstream Paseo. The desktop connects to a daemon already running for that home or starts an in-process daemon there. Quit the app before launching it with a different home. For example, use either command:

```sh
open -a Paseo.rs --args --home /tmp/paseo-rs-demo
dist/macos/debug/Paseo.rs.app/Contents/MacOS/Paseo.rs --home=/tmp/paseo-rs-demo
```

### Login shell environment

On Unix, `provider diagnostic claude` compares `which -a` with `$SHELL -lc 'type -a …'`. Both lookups honor the configured provider `PATH`, including after shell startup. Each lookup has a 3 s timeout and a 32 KiB limit per output stream. The daemon uses these rows only for diagnostics.

Finder gives apps a minimal `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`). Like upstream's desktop app (`packages/desktop/src/login-shell-env.ts`), the launcher overlays the login shell's full environment on the inherited one. Variables absent from the shell's output keep their inherited values.

- Only shell identifiers are imported. The launcher skips `_`, `SHLVL`, `PWD`, `OLDPWD`, `XDG_RUNTIME_DIR`, `PASEO_NODE_ENV`, `PASEO_DESKTOP_MANAGED`, `PASEO_SUPERVISED` and Bash special variables (`BASHOPTS`, `BASH_*`, `EUID`, `PPID`, `SHELLOPTS`, `UID`, `RANDOM`, `SECONDS`, `LINENO`, `OPTIND`).
- The shell is `$SHELL`, else the account's login shell from `dscl`, else `/bin/zsh`.
- It runs the shell as an interactive login shell (`-i -l -c`), so `PATH` set in `~/.zshrc` or `~/.bashrc` is seen, and if that fails, as a non-interactive login shell (`-l -c`). This is the same order as upstream. csh/tcsh and PowerShell get upstream's argument forms.
- stdin is `/dev/null`, and the shell's stdout and stderr are discarded, so output from shell startup files is never stored. The probe command run by the shell writes NUL-separated environment entries (up to 1 MiB total) between random markers into a per-attempt file in a private temporary directory; only the file of an attempt that exited successfully is read.
- The whole lookup is bounded by `PASEO_SHELL_ENV_TIMEOUT_MS` (default `30000`, the same variable and default as upstream); the first attempt gets half of it.
- Each attempt runs in a new session (the stock `/usr/bin/perl` calls `setsid` and then execs the shell; without it, Bash job control still gives the attempt its own process group). On timeout the whole process group gets `SIGTERM` and then `SIGKILL`, so commands started by startup files do not outlive the attempt.
- If all attempts fail, the launcher prints a `[paseo-rs launcher]` warning to stderr and keeps the inherited environment. It appends `$HOME/.local/bin`, `/opt/homebrew/bin`, `/opt/homebrew/sbin` and `/usr/local/bin` to `PATH` in that order, skipping missing directories and duplicates. The launcher then `exec`s `paseo-desktop` with all arguments unchanged.
- An in-process daemon inherits the resulting environment. If the app connects to a daemon that was already running for the same home, that daemon keeps its own environment, as upstream does.

If `claude` is still not found, set `agents.providers.claude.command` in `$PASEO_HOME/config.json` to an array starting with the absolute path of `claude`, followed by any fixed arguments (see [Fake Claude CLI](#fake-claude-cli) for the format).

### Headless flags

The debug bundle includes Rune's headless tooling (`--list-scenes`, `--scene`, `--tree`, `--snap`, `--script`, ...). It works through the launcher too, for example:

```sh
dist/macos/debug/Paseo.rs.app/Contents/MacOS/Paseo.rs --scene default --snap /tmp/paseo-default.png
```

The release bundle excludes the test-only tooling feature. Use the debug bundle for headless scenes.

### Desktop login shell

On macOS and Linux, the desktop app reads the login shell environment once before
starting the live bridge. This lets the managed daemon find Claude on the shell's
PATH when launched from Finder. Provider and launch overrides take precedence.
The packaged macOS launcher exports `PASEO_SHELL_ENV_IMPORTED=1` after its
probe, even on failure, so the desktop binary skips a second attempt. Direct
launches without this marker run the probe in process.
Set `PASEO_SKIP_SHELL_ENV=1` to skip the probe or `PASEO_SHELL_ENV_TIMEOUT_MS` to
a positive total timeout in milliseconds (default 30000). Failure leaves the
inherited environment in use. Headless snapshots, the standalone daemon and
the CLI skip the probe.
