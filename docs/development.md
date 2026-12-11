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

## Test homes and isolation

Tests must never read or write the developer's real `~/.paseo`.

- Daemon, CLI, desktop, and persistence tests create their state home with `tempfile::tempdir()` and pass it explicitly (for example as `DaemonConfig::paseo_home`, `BridgeOptions::home`, or `--home`).
- CLI integration tests remove inherited `PASEO_HOME` and `PASEO_HOST` from the child process environment and pass `--home` with a temporary directory. Tests of default-home behavior use a temporary working directory.
- Listen-precedence tests never mutate the test process environment: `paseo_core::config::resolve_listen_address` takes the environment lookup as a function, and `crates/cli/tests/daemon_listen.rs` also removes `PASEO_LISTEN` and `PORT` from the child, sets overrides on the child only, and uses listen values that are rejected before the pid lock or any socket is touched.
- Test daemons listen on port `0` (`listen: "0"`) so the OS picks a free loopback port. Desktop bridge tests run without a Rune window and use bounded waits.
- Worktree tests (`crates/daemon/tests/worktree_sessions.rs`, `crates/cli/tests/worktree_cli.rs`) run `git init` in a temporary directory, so worktrees are created only under the temporary home.
- Never write to `tests/fixtures/upstream/**`. Tests that install the plugin fixture copy `tests/fixtures/upstream/plugin-examples/local-plugin` into a temporary directory first.
- Tests never use the real `claude` binary or a paid API, and never allow a permission request automatically; an allow sent by a test stands in for a user action.

When adding an integration test, create the temporary home explicitly; do not rely on ambient environment variables.

## Fake Claude CLI

Claude provider tests use the test-only binary `paseo-agent-fake-claude` (`crates/agent/src/bin/paseo-agent-fake-claude.rs`). No real Claude installation or account is needed.

It is built by `cargo build --workspace --locked` and by `cargo test --workspace --locked` (as part of `paseo-agent`'s integration tests). To build it on its own:

```sh
cargo build -p paseo-agent --bin paseo-agent-fake-claude --locked
```

How tests find and use it:

- `crates/agent` integration tests use Cargo's `CARGO_BIN_EXE_paseo-agent-fake-claude` path.
- Daemon, CLI, and desktop integration tests look for `paseo-agent-fake-claude` in the target profile directory that contains the test executable (for example `target/debug/`). If it is missing (for example after `cargo test -p paseo-daemon` on a clean tree), those tests print a `skipping ...` message and return without failing.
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

- `PASEO_FAKE_CLAUDE_SCRIPT` selects a scripted scenario (for example `stream`, `permission-allow`, `interrupt`, `early-eof`, `malformed`, `nonzero-exit`).
- `PASEO_FAKE_CLAUDE_RECORD_DIR` makes the fake write what it received (`argv.json`, `cwd.txt`, `env.json`, `stdin.jsonl`) for assertions.
- `PASEO_FAKE_CLAUDE_CANCEL_SYNC_DIR`, `PASEO_FAKE_CLAUDE_CHUNK_MODE`, `PASEO_FAKE_CLAUDE_HOLD_MS`, `PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS`, `PASEO_FAKE_CLAUDE_INITIALIZE_ID`, and `PASEO_FAKE_CLAUDE_PARTIAL` control timing, output chunking, cancellation synchronization, and initialization edge cases. The fake's source is the authoritative reference.

The fake emits partial `stream_event` frames according to the script and `PASEO_FAKE_CLAUDE_PARTIAL`, whether or not `--include-partial-messages` was passed, so streaming output alone does not prove a launch flag. Tests that check launch arguments read the recorded `argv.json`; `crates/daemon/tests/agent_resume.rs` does this for `--include-partial-messages` and for `--resume <saved session id>` after a daemon restart on the same temporary home. The fake cannot produce Claude's `No conversation found with session ID` result, so that path has unit tests only.

The fake implements only the scripted cases the tests need. Running against a real Claude CLI is a manual, opt-in check outside the automated suite.

## Headless desktop scenes

`paseo-desktop` registers these deterministic scenes with Rune's headless tooling (`crates/desktop/src/scenes.rs`):

- `default`
- `session-streaming`
- `pending-permission`
- `plugin-counter`
- `live-plugin-panel`
- `disconnected`
- `visible-error`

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

These flags belong to Rune, not to `paseo-desktop`. `cargo run -p paseo-desktop -- --help` prints Rune's full tooling flag list (for example `--size`, `--theme`, `--at`, `--script`, `--frames`, `--out`, `--video`, `--strip`, `--tree-at`). In the pinned Rune revision these flags are always available in debug builds; release builds need Rune's `tooling` or `hot` feature, which this workspace does not enable.

Headless runs use the mock scene state only: the live bridge is not installed, so no network connection, daemon, agent, or plugin runtime is started and `PASEO_HOME` is not touched. `plugin-counter` and `live-plugin-panel` are UI fixtures, not evidence of the live plugin RPC path; that path is covered by the desktop integration tests described in [`compatibility.md`](compatibility.md#verified-fixture-behavior).

### Automated headless tests

`cargo test -p paseo-desktop --locked` drives the same Rune tooling in-process through `rune::App::args(..).try_run()`, so no manual step is needed:

- **Element tree and accessibility**: unit tests in `crates/desktop/src/tests.rs` render every scene with `rune::Runtime` and check keys, roles, labels, and accessibility state.
- **Scripted input** (`tests::script_replay` in `crates/desktop/src/tests.rs`): Rune's `--script` runner replays the JSON fixtures in `crates/desktop/tests/fixtures/scripts/` and `tests/fixtures/ui/primary_flow.json` against a scene. Rune does the hit testing, focus, and key routing; the tests do not call handlers directly. Each test checks the `--tree` and `--tree-at mark:NAME` element dumps, plus a copy of the final state taken by an observing `AppSpec::poll` hook that wraps the real `live::poll`. The scripts cover typing and pressing Enter in the composer, approving and denying a permission card, the primary navigation → prompt → interrupt → counter flow, pressing the `live-plugin-panel` counter, and reloading a plugin from the plugin settings pane. For the live-mode scripts, an in-memory channel stands in for the bridge, so no thread or daemon is started. For the counter, a later panel render (revision 2, handler 2) is delivered mid-script. The test then asserts that each press sends `DispatchPluginUiEvent` with the revision and handler id of the tree on screen at that moment. For the reload (`plugin_settings_reload.json`), the script selects `local-example` in the settings pane and taps its Reload control. The test asserts that the UI sends one `ReloadPlugin` for that id and shows the reload as in progress with the plugin's controls disabled. It then feeds the bridge's reload result, a refreshed plugin list, and the restarted runtime's panel through the channel. The final tree must show `Reload succeeded`, the refreshed version, and the panel's first render. The settings pane does not show whether the previous runtime's cleanup ran, so that is not checked in the tree.
- **PNG snapshots** (`crates/desktop/tests/headless_snapshots.rs`): every registered scene is rendered offscreen with `--snap --scale 1` (1280×800). The test checks the PNG signature and IHDR by hand, decodes the image, and checks that it is not blank. It then compares the image against `crates/desktop/tests/golden/<scene>.png`. A pixel counts as different when a channel differs by more than 16; at most 0.02% of pixels may differ. A failing render is written to `$CARGO_TARGET_TMPDIR/paseo-desktop-snapshots/`.

Rune renders headless frames on a virtual clock with its bundled Inter font, and on the machine that produced the goldens repeated runs are byte-identical. Another GPU or driver may anti-alias differently. After an intentional UI change, or on a machine whose GPU renders outside the tolerance, regenerate the goldens and look at every changed PNG before committing it:

```sh
PASEO_UPDATE_GOLDEN=1 cargo test -p paseo-desktop --locked --test headless_snapshots
```

These tests need a GPU adapter for Rune's offscreen renderer (Metal on macOS). When Rune's `try_run` fails because the host has no wgpu adapter at all (its error starts with `no GPU adapter:`), the scripted-input and PNG snapshot tests print a `skipping ...: Rune found no GPU adapter ...` line and pass, like the daemon tests that skip without the fake Claude binary. Any other Rune error, including a `WGPU_ADAPTER_NAME` that matches no adapter, still fails. On a machine or CI runner that has a GPU, set `PASEO_REQUIRE_GPU_TESTS=1` to turn that skip into a failure. They also need Rune's tooling, which only debug-assertion builds have here, so they fail under `cargo test --release`.
