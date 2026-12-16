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

Each crate with integration tests has one target, `tests/it/main.rs`. Register new test files there with `mod` and load shared helpers once at the root. To run one module, use `--test it -- <module>::`, for example `--test it -- agent_attention::` for the daemon.

Tests in a crate run concurrently in the same process. Use child-only environment overrides and temporary directories. The config mode test changes the process umask, the provider diagnostic needs a login shell with a custom home, and rendering a headless scene fixes timestamp formatting for the rest of the process. These tests use `tests/support/isolated.rs` to run in child processes of the same test binary.

## Test homes and isolation

Tests must never read or write the developer's real `~/.paseo`.

- Daemon, CLI, desktop, and persistence tests create their state home with `tempfile::tempdir()` and pass it explicitly (for example as `DaemonConfig::paseo_home`, `BridgeOptions::home`, or `--home`).
- CLI integration tests clear inherited `PASEO_HOST` and select a temporary home through `--home` or a child-only `PASEO_HOME`. Tests of default-home behavior use a temporary working directory.
- Listen-precedence tests never mutate the test process environment: `paseo_core::config::resolve_listen_address` takes the environment lookup as a function, and `crates/cli/tests/it/daemon_listen.rs` also removes `PASEO_LISTEN` and `PORT` from the child, sets overrides on the child only, and uses listen values that are rejected before the pid lock or any socket is touched.
- Test daemons listen on port `0` (`listen: "0"`) so the OS picks a free loopback port. Desktop bridge tests run without a Rune window and use bounded waits.
- Worktree tests (`crates/daemon/tests/it/worktree_sessions.rs`, `crates/cli/tests/it/worktree_cli.rs`) run `git init` in a temporary directory, so worktrees are created only under the temporary home.
- Never write to `tests/fixtures/upstream/**`. Tests that install the plugin fixture copy `tests/fixtures/upstream/plugin-examples/local-plugin` into a temporary directory first.
- Tests never use the real `claude` binary or a paid API. Tests exercise explicit permission answers and automatic decisions under a configured tool policy against the fake CLI.
- `crates/cli/tests/it/daemon_lifecycle.rs` launches the real managed child with Claude disabled, a temporary home and a conflicting `PASEO_LISTEN`. It checks that the saved listener wins.
- Tests that inject a daemon or desktop bridge backend use offline integrations, so they never reach the developer's forge logins, the Claude Code Keychain item or credentials file, or the network: `paseo_daemon::start_daemon_with_integrations` (or `BridgeOptions::daemon_integrations`) with fake or nonexistent `gh`, `glab` and SSH programs and a `ClaudeUsageBackend` with no login or with fake credentials and canned OAuth profile and usage responses, as `crates/desktop/tests/support/offline_daemon.rs` and `crates/daemon/tests/it/sidebar_git.rs` do. `start_daemon` and `BridgeOptions::default` (and `for_home`) use the real integrations. A bridge connected to a daemon it did not start (the upstream interop test) sets `BridgeOptions::usage_reports` to `false`, so that daemon is never asked for usage reports, which would read the user's Claude login.

For reload regressions, see `crates/cli/tests/it/daemon_config.rs` and `crates/daemon/tests/it/daemon_config_rpc.rs`. Check the first save on a fresh home, malformed listener rejection and repeated reloads. Pending restart paths should repeat until reverted or restarted. A live `pluginsEnabled` change should appear once. See `crates/daemon/tests/it/plugin_management.rs` for the restart check after plugin operations.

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
- For daemon, CLI, and desktop integration tests, use `fake_claude::find()` from `crates/desktop/tests/support/fake_claude.rs` to look for the binary in the enclosing `debug` or `release` directory (including nested mbx builds), then in the workspace’s `target/debug/`. Some older tests look only two directories above the test executable and can miss a nested build. If the binary is missing (for example after `cargo test -p paseo-daemon` on a clean tree), those tests print a `skipping ...` message and return without failing.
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

The fake emits partial `stream_event` frames according to the script and `PASEO_FAKE_CLAUDE_PARTIAL`, whether or not `--include-partial-messages` was passed, so streaming output alone does not prove a launch flag. Tests that check launch arguments read the recorded `argv.json`; `crates/daemon/tests/it/agent_resume.rs` does this for `--include-partial-messages` and for `--resume <saved session id>` after a daemon restart on the same temporary home. It also checks that a stopped agent loads before a mode change and that load failure preserves the stored mode. `agent_config.rs` checks that steering defers a pending relaunch until the next idle send. The same `agent_resume.rs` file uses the fake’s `missing-resume` script to reproduce Claude's `No conversation found with session ID` result and check that the old process sees EOF and the next send launches without `--resume`.

The fake implements only the scripted cases the tests need. Running against a real Claude CLI is a manual, opt-in check outside the automated suite.

## Headless desktop scenes

`paseo-desktop` registers these deterministic scenes with Rune's headless tooling (`crates/desktop/src/scenes.rs`):

- `default`
- `session-streaming` (a reply streaming, with the composer's Fast and Ultracode toggles on)
- `timeline-thinking` (expanded reasoning) and `turn-stats` (the footer hover card)
- `sidebar-row-menu`, `sidebar-label-create`, `sidebar-selection` and `archive-confirm`
- `timeline-tools` (the top of the default turn, a tool-call summary expanded with an edit's diff open)
- `pending-permission`
- `plugin-counter`
- `live-plugin-panel`
- `disconnected`
- `visible-error`
- `settings` (Settings on 一般)
- `settings-plugins` (Settings → プラグイン, with a failed plugin and a log tail)
- `history` (履歴 beside the sidebar)
- `command-center` (the 検索 overlay, ⌘K)
- `composer-attachments` (the composer with a typed prompt, an image thumbnail and an uploaded file)
- `model-menu` (the composer's model selector open above it)

List them:

```sh
cargo run -p paseo-desktop -- --list-scenes
```

Write a scene's element tree as JSON:

```sh
cargo run -p paseo-desktop -- --scene default --tree /tmp/paseo-tree.json
```

Render a scene to a PNG without opening a window:

```sh
cargo run -p paseo-desktop -- --scene pending-permission --snap /tmp/paseo-permission.png
```

These flags belong to Rune, not to `paseo-desktop`. `cargo run -p paseo-desktop -- --help` prints Rune's full tooling flag list (for example `--size`, `--theme`, `--at`, `--script`, `--frames`, `--out`, `--video`, `--strip`, `--tree-at`). The pinned Rune revision enables these flags in debug builds. Desktop tests also enable Rune's `tooling` feature through a dev-dependency. Ordinary release builds exclude that dev-dependency and ship without headless flags.


The `commit-dialog` scene shows file selection on a host advertising `checkoutCommitPaths`. Git success captions expire after one second in both headless and live runs.
Headless runs use the mock scene state only: the live bridge is not installed, so no network connection, daemon, agent, or plugin runtime is started and `PASEO_HOME` is not touched. `plugin-counter` and `live-plugin-panel` are UI fixtures, not evidence of the live plugin RPC path; that path is covered by the desktop integration tests described in [`compatibility.md`](compatibility.md#verified-fixture-behavior).

### Automated headless tests

`cargo test -p paseo-desktop --locked` drives the same Rune tooling in-process through `rune::App::args(..).try_run()`, so no manual step is needed:

- **Element tree and accessibility**: unit tests in `crates/desktop/src/tests.rs` render every scene with `rune::Runtime` and check keys, roles, labels, and accessibility state.
- **Scripted input** (`tests::script_replay` in `crates/desktop/src/tests.rs`): Rune's `--script` runner replays the JSON fixtures in `crates/desktop/tests/fixtures/scripts/` and `tests/fixtures/ui/primary_flow.json` against a scene. Rune does the hit testing, focus, and key routing; the tests do not call handlers directly. Each test checks the `--tree` and `--tree-at mark:NAME` element dumps, plus a copy of the final state taken by an observing `AppSpec::poll` hook that wraps the real `live::poll`. The scripts cover typing and pressing Enter in the composer, approving and denying a permission card, the primary navigation → prompt → interrupt → counter flow, pressing the `live-plugin-panel` counter, and reloading a plugin from the Settings page. For the live-mode scripts, an in-memory channel stands in for the bridge, so no thread or daemon is started. For the counter, a later panel render (revision 2, handler 2) is delivered mid-script. The test then asserts that each press sends `DispatchPluginUiEvent` with the revision and handler id of the tree on screen at that moment. For the reload (`plugin_settings_reload.json`), the script opens Settings from the sidebar footer, goes to ホスト → プラグイン, selects `local-example` and taps its Reload control. The test asserts that the UI sends one `ReloadPlugin` for that id and shows the reload as in progress with the plugin's controls disabled. It then feeds the bridge's reload result, a refreshed plugin list, and the restarted runtime's panel through the channel. At the `reloaded` mark the Settings page must show `Local example を再読み込みしました` and the refreshed version; the script then taps 戻る, and the plugin panel tab, still open, must show the restarted runtime's first render. The Settings page does not show whether the previous runtime's cleanup ran, so that is not checked in the tree.
- **Live end to end** (`crates/desktop/src/live_e2e_tests.rs`): starts the paseo-rs daemon in a temporary `PASEO_HOME` on a free port with the fake Claude (script `interrupt`, a Markdown `PASEO_FAKE_CLAUDE_REPLY`), creates a workspace for a git checkout on a feature branch with uncommitted changes, and drives the real view, `live::poll` and the bridge with Rune's hit testing: the sidebar row's branch and diff stat, selecting the workspace, a new 新しいエージェント tab whose model, effort, mode and Fast choices create an agent (checked in the fake's `argv.json` and `controls.jsonl`), the prompt's user row, interrupt, live effort, mode, Ultracode, Fast and model changes (the exact `controls.jsonl` sequence), a dropped PNG sent with a message (an image block in `stdin.jsonl`), the streamed Markdown reply drawn as heading, list, table and code, Thinking, the statistics button and a fork into a draft tab with chat history. It needs `git` and the fake binary and skips without the fake.
- **PNG snapshots** (`crates/desktop/tests/it/headless_snapshots.rs`): every registered scene (including `commit-dialog`) is rendered offscreen with `--snap --scale 1` (1280×800) in the dark theme (Rune's headless default), with the app's titlebar and `--chrome` drawing the macOS traffic lights; `default`, `timeline-tools` and `settings-plugins` are also rendered with `--theme light` as `<scene>-light.png`. The test checks the PNG signature and IHDR by hand, decodes the image, and checks that it is not blank. It then compares the image against `crates/desktop/tests/golden/<scene>.png`. A pixel counts as different when any RGBA channel differs by more than 16. The pixelmatch-style anti-aliasing check looks for a pixel in either image with both darker and brighter neighbors and at most two equal-luma neighbors in its 3×3 neighborhood. The darkest or brightest neighbor must have enough identical RGBA neighbors in both images (three, or two at the image boundary). Luma is computed over white. At most 0.5% of all pixels may have anti-aliasing differences and at most 0.02% may have unexplained differences. A failing render is written to `$CARGO_TARGET_TMPDIR/paseo-desktop-snapshots/`.

Rune renders headless frames on a virtual clock. The scenes use the app's own font setup (`paseo_desktop::spec()` and `paseo_desktop::app()`): Inter for Latin text, Hiragino Kaku Gothic ProN for Japanese, and on macOS CoreText with font smoothing off (upstream's `-webkit-font-smoothing: antialiased`). On the machine that produced the goldens repeated runs are byte-identical. The anti-aliasing check allows small variations in edge coverage across GPUs and drivers. The scene distinctness check uses the raw difference count before that adjustment. After an intentional UI change, or on a machine whose GPU renders outside the tolerance, regenerate the goldens and look at every changed PNG before committing it:

```sh
PASEO_UPDATE_GOLDEN=1 cargo test -p paseo-desktop --locked --test it -- headless_snapshots::
```

These tests need a GPU adapter for Rune's offscreen renderer (Metal on macOS). When Rune's `try_run` fails because the host has no wgpu adapter at all (its error starts with `no GPU adapter:`), the scripted-input and PNG snapshot tests print a `skipping ...: Rune found no GPU adapter ...` line and pass, like the daemon tests that skip without the fake Claude binary. Any other Rune error, including a `WGPU_ADAPTER_NAME` that matches no adapter, still fails. On a machine or CI runner that has a GPU, set `PASEO_REQUIRE_GPU_TESTS=1` to turn that skip into a failure. Both test suites support `cargo test` and `cargo test --release`.

## Upstream daemon interop check (opt-in)

The CLI composer, desktop bridge and live Rune tests run against an offline Rust daemon. Set `PASEO_RS_UPSTREAM_PASEO_HOME` to repeat their assertions against a disposable upstream `0.20.3` daemon. The shared guard in `crates/desktop/tests/support/interop.rs` requires a numeric loopback address, a non-default port and the fake Claude command. The tests modify workspaces, agents and labels. Never use the default home or port 6767.

- `upstream_interop` exercises the directory, plugin list, owned subscriptions and release, rename, pin/unpin, label snapshot and delta, assignment and `workspace.label.update`, unread/read, archive/undo, a live reply and permission resolution.
- `composer_interop` subscribes before agent creation, compares live metrics with fetched history, checks reasoning, forks at the assistant reply’s `seqEnd` and creates a workspace with the forked agent. The fake must receive chat history before the new prompt.
- `live_e2e_tests` drives the desktop through a reply, checks the Thinking and statistics controls, and opens a forked draft with the source tabs still in place.

To run agents without the real Claude CLI or an account, write the temporary home's `config.json` before starting the daemon. Upstream starts the configured command through the Claude Agent SDK, and the fake answers that launch, but two upstream behaviours need a setting:

- `daemon.tools.enabled: false`: otherwise upstream passes its own MCP tools in the `initialize` request, and the SDK ends the session because the fake's `initialize` reply has no `mcp_servers_applied` field (`This Claude Code (version 2.1.326) is too old to read MCP servers ...`).
- `PASEO_FAKE_CLAUDE_ALLOW_BYPASS_LAUNCH_FLAG=1` in the provider `env`: upstream launches every Claude query with `--allow-dangerously-skip-permissions`, which the fake otherwise rejects because paseo-rs must never pass it.

The other providers are disabled so that upstream does not start their CLIs, and `HOME`/`CLAUDE_CONFIG_DIR` keep the fake away from the real home. The fake binary lives in Cargo's target directory, which is not necessarily `./target` (see `target_directory` in `cargo metadata --format-version 1 --no-deps`). With upstream's app bundle installed:

```sh
cargo build -p paseo-agent --bins --locked
target_dir=$(cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
home=$(mktemp -d)
mkdir -p "$home/fakehome/claude"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
cat > "$home/config.json" <<EOF
{
  "daemon": { "tools": { "enabled": false } },
  "agents": { "providers": {
    "claude": {
      "command": ["$target_dir/debug/paseo-agent-fake-claude"],
      "env": { "PASEO_FAKE_CLAUDE_SCRIPT": "stream", "PASEO_FAKE_CLAUDE_ALLOW_BYPASS_LAUNCH_FLAG": "1",
               "HOME": "$home/fakehome", "CLAUDE_CONFIG_DIR": "$home/fakehome/claude" }
    },
    "codex": { "enabled": false }, "copilot": { "enabled": false }, "opencode": { "enabled": false },
    "pi": { "enabled": false }, "omp": { "enabled": false }
  } }
}
EOF
HOME=$home/fakehome PASEO_HOME=$home PASEO_LISTEN=127.0.0.1:$port PASEO_RELAY_ENABLED=false \
  PASEO_WEB_UI_ENABLED=false PASEO_DICTATION_ENABLED=false PASEO_VOICE_MODE_ENABLED=false \
  /Applications/Paseo.app/Contents/Resources/bin/paseo daemon run --home "$home"
# In another terminal, use the same value of home.
PASEO_RS_UPSTREAM_PASEO_HOME=$home cargo test -p paseo-desktop --locked --test it -- upstream_interop::
PASEO_RS_UPSTREAM_PASEO_HOME=$home cargo test -p paseo-cli --locked --test it -- composer_interop::
PASEO_RS_UPSTREAM_PASEO_HOME=$home cargo test -p paseo-desktop --locked --lib live_e2e_tests::live_desktop_drives_an_upstream_daemon
```

`live_desktop_drives_an_upstream_daemon` runs the desktop's live end-to-end scenario (see [Automated headless tests](#automated-headless-tests)) against that daemon. An explicit upstream home with a missing or non-fake provider fails the isolation check. To check everything it checks against our daemon, add these to the Claude provider's `env`: `"PASEO_FAKE_CLAUDE_SCRIPT": "interrupt"` (the first turn stays open until the desktop interrupts it), `"PASEO_FAKE_CLAUDE_RECORD_DIR": "$home/record"` (the recorded argv, controls and prompts) and `"PASEO_FAKE_CLAUDE_REPLY"` set to the test's `MARKDOWN_REPLY` text (the Markdown checks); without them those parts are skipped. Agents of the other two tests set their own script and reply through `agent.create`'s `env`. Upstream reports the Claude provider as `loading` for a few seconds after it starts; the desktop subscribes to `providers_snapshot_update` and retries while the catalogue is loading. The separate `crates/desktop/tests/it/composer_bridge.rs` test checks conditional retrieval across connections and `notModified` against the Rust daemon.

`composer_interop` runs the composer flow (provider snapshot and model list, option controls, a file upload, an agent created with a model, mode, thinking option and an uploaded image, then `set_agent_mode`/`set_agent_model`/`set_agent_thinking` and `agent.config.apply`) against that daemon and the paseo-rs daemon, and checks the fake's recorded argv, content blocks and `controls.jsonl` are the same for both. With the configuration above, upstream’s discovery probe lacks the stdio permission flag the fake requires. The Rust probe succeeds with an empty model list. Neither adds Mythos to the manifest catalogue in this test.

The bridge and composer tests set `PASEO_FAKE_CLAUDE_SCRIPT` per agent through `agent.create`'s `env`, which upstream layers over the provider `env`. To exercise the CLI permission path, add `--env PASEO_FAKE_CLAUDE_SCRIPT=permission-allow` to `agent run`.

The upstream tests find the running daemon through `$home/paseo.pid`. Check the CLI against the same daemon with its own temporary home, for example:

```sh
export PASEO_HOME=$(mktemp -d)
paseo-rs --host 127.0.0.1:<free port> daemon status
paseo-rs --host 127.0.0.1:<free port> daemon status --json
paseo-rs --host 127.0.0.1:<free port> daemon reload --json
paseo-rs --host 127.0.0.1:<free port> workspace create && paseo-rs --host 127.0.0.1:<free port> workspace ls
paseo-rs --host 127.0.0.1:<free port> agent run --wait-timeout 30s "say hello"   # prints the agent result
paseo-rs --host 127.0.0.1:<free port> agent send --timeout 30 <id> "again"
paseo-rs --host 127.0.0.1:<free port> agent wait --timeout 30 <id>
paseo-rs --host 127.0.0.1:<free port> agent ls
paseo-rs --host 127.0.0.1:<free port> inspect <id>
paseo-rs --host 127.0.0.1:<free port> logs <id> --tail 5 --json
```

With the `permission-allow` script, `agent run` and `agent wait` end with status `permission` (exit code 0). On the same host, use `permit ls` and `permit allow <id> <request-id>` to continue, or `agent stop <id>` to interrupt. Expected warnings in the upstream 0.20.3 daemon log include `Claude model discovery failed` (upstream’s probe starts the fake without `--permission-prompt-tool=stdio`, so it exits with code 2), `Structured branch name generation failed` (the fake answers `Hello world` instead of JSON), and, when a test's temporary workspace directory has been removed, `Failed to observe paseo.json`. On shutdown every live fake process logs `Claude runtime exited unexpectedly ... SIGTERM`. Upstream's log should contain no `unknown_schema`, `handler_error`, `access_denied` or `Invalid message` entries for paseo-rs's requests. After all checks, run `paseo-rs --host 127.0.0.1:<free port> daemon stop` and verify the upstream process exits separately. The CLI returns as soon as it receives `shutdown_requested`.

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
| `Contents/Resources/AppIcon.icns` | original Paseo.rs icon (`CFBundleIconFile` set to `AppIcon`) |

Both builds copy `crates/desktop/assets/AppIcon.icns` before signing. Regenerate it on macOS with `python3 scripts/gen_app_icon.py` (Python standard library, `sips` and `iconutil`). Building the bundle does not require Python.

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
