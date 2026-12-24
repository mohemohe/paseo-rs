#!/bin/bash
set -euo pipefail

die() { echo "$*" >&2; exit 2; }
usage() { die "Usage: $0 [run|start] [--profile stream|interrupt|markdown|live] [-- filters...] | stop <scratch>
For run, live filters select --test it tests with PASEO_RS_UPSTREAM_REQUIRE_FULL_LIVE=1 (default filter: live_e2e).
Other profiles send filters to --test it. Without filters they also run the live suite afterward.
Set PASEO_RS_TEST_LOCK to a lock file path to run tests under lockf -k. Unset or empty disables locking."; }
bin=${PASEO_RS_UPSTREAM_BIN:-/Applications/Paseo.app/Contents/Resources/bin/paseo}
[[ -x "$bin" && -f "$bin" ]] || die "Missing upstream Paseo executable: $bin (set PASEO_RS_UPSTREAM_BIN)"
[[ "$bin" = /* ]] || bin="$PWD/$bin"
export PASEO_RS_UPSTREAM_BIN="$bin"
cd "$(dirname "$0")/.."
action=run
profile=stream
while (($#)); do
    case "$1" in
        run|start) action=$1; shift ;;
        stop) [[ $# == 2 ]] || usage; action=stop; root=$2; shift 2 ;;
        --profile) [[ $# -ge 2 ]] || usage; profile=$2; shift 2 ;;
        --) shift; break ;;
        *) usage ;;
    esac
done
case "$profile" in stream|interrupt|markdown|live) ;; *) usage ;; esac

upstream() {
    exec env -u PASEO_HOST -u PASEO_AGENT_ID -u PASEO_WORKSPACE_ID \
        HOME="$root/home" PASEO_HOME="$root/paseo-home" CLAUDE_CONFIG_DIR="$root/claude-config" \
        PASEO_LISTEN="127.0.0.1:$port" PASEO_RELAY_ENABLED=false PASEO_WEB_UI_ENABLED=false \
        PASEO_DICTATION_ENABLED=false PASEO_VOICE_MODE_ENABLED=false "$bin" "$@"
}

stop() {
    local deadline=$((SECONDS + 20))
    if ! ps -p "$$" >/dev/null; then
        echo "Cannot verify PID $pid; retained $root" >&2
        return 1
    fi
    if ps -p "$pid" >/dev/null; then
        (upstream daemon stop --home "$root/paseo-home" --keep-terminals --timeout 12) >&2 || true
        while ps -p "$pid" >/dev/null; do
            if ((SECONDS >= deadline)); then
                echo "PID $pid did not exit; retained $root" >&2
                return 1
            fi
            sleep 0.2
        done
    fi
    echo "Daemon teardown warnings (PID $pid):" >&2
    local status=0
    # composer_interop::upstream_refresh_rejects_an_unknown_agent expects this RPC error.
    if grep -E 'exited unexpectedly|Failed to observe|^\{"level":(50|60),|"msg":"WS inbound message validation failed"' "$root/logs/daemon.log" |
        grep -Ev '^\{"level":50,.*"message":"Agent not found: [^"]+".*"msg":"Failed to refresh agent [^"]+"' >&2; then
        status=1
    elif [[ ${PIPESTATUS[0]} -le 1 && ${PIPESTATUS[1]} == 1 ]]; then
        echo "None" >&2
    else
        echo "Could not read daemon log; retained $root" >&2
        return 1
    fi
    rm -rf -- "$root" || return 1
    return "$status"
}

if [[ $action == stop ]]; then
    root=$(cd "$root" && pwd -P)
    [[ $root == */paseo-interop.???????? && ! -L "$root/paseo-home" && -d "$root/paseo-home" ]] || die "Invalid scratch: $root"
    read -r pid port owner < "$root/launcher" || die "Missing launcher record"
    [[ $owner == "$root" && $pid =~ ^[1-9][0-9]*$ && $port =~ ^[1-9][0-9]*$ && $port != 6767 ]] || die "Invalid launcher record"
    [[ ! -L "$root/home" && ! -L "$root/paseo-home/paseo.pid" ]] || die "Invalid scratch links"
    stop
    exit
fi

root=$(mktemp -d "${TMPDIR:-/tmp}/paseo-interop.XXXXXXXX")
root=$(cd "$root" && pwd -P)
trap 'rm -rf -- "$root"' EXIT
mkdir "$root"/{home,paseo-home,claude-config,client-home,workspaces,records,logs}
port=$(python3 - <<'PY'
import socket
while True:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        if port != 6767:
            print(port)
            break
PY
)
version=$(upstream --version)
if [[ -n ${PASEO_RS_UPSTREAM_ALLOW_VERSION:-} ]]; then
    [[ $version == "$PASEO_RS_UPSTREAM_ALLOW_VERSION"* ]] || die "Unexpected upstream version: $version"
else
    [[ $version =~ (^|[[:space:]])v?0\.20\.3($|[[:space:]]) ]] || die "Expected upstream 0.20.3, got $version"
fi
fake="$(pwd -P)/target/debug/paseo-agent-fake-claude"
[[ -x "$fake" ]] || die "Missing $fake. Build with: MBX_DISPLAY=plain mbx build -j 3 -p paseo-agent --bin paseo-agent-fake-claude --locked"
python3 - "$root" "$fake" "$profile" > "$root/paseo-home/config.json" <<'PY'
import json, pathlib, sys
root, fake, profile = sys.argv[1:]
reply = "Hello world"
if profile != "stream":
    reply = pathlib.Path("crates/desktop/tests/fixtures/live_markdown_reply.md").read_bytes().decode("utf-8")
providers = {name: {"enabled": False} for name in ("codex", "copilot", "opencode", "pi", "omp")}
providers["claude"] = {"command": [fake], "env": {
    "HOME": root + "/home", "CLAUDE_CONFIG_DIR": root + "/claude-config",
    "PASEO_FAKE_CLAUDE_SCRIPT": "interrupt" if profile in ("interrupt", "live") else "stream",
    "PASEO_FAKE_CLAUDE_RECORD_DIR": root + "/records",
    "PASEO_FAKE_CLAUDE_MYTHOS": "1",
    "PASEO_FAKE_CLAUDE_REPLY": reply,
}}
json.dump({"daemon": {"tools": {"enabled": False}}, "agents": {"providers": providers}}, sys.stdout)
PY

export PASEO_RS_UPSTREAM_PASEO_HOME="$root/paseo-home" PASEO_RS_UPSTREAM_SCRATCH="$root/workspaces"
echo "Scratch: $root" >&2
(upstream daemon run --home "$root/paseo-home") > "$root/logs/daemon.log" 2>&1 </dev/null &
pid=$!
trap 'stop || exit 1' EXIT
trap 'exit 130' INT TERM HUP
echo "$pid $port $root" > "$root/launcher"
if ! python3 - "$root/paseo-home/paseo.pid" "$pid" "$port" <<'PY'
import json, pathlib, socket, subprocess, sys, time
path, pid, port = sys.argv[1:]
deadline = time.monotonic() + 55
while time.monotonic() < deadline:
    try:
        record = json.loads(pathlib.Path(path).read_text())
        # The bundled CLI launches a supervisor which owns paseo.pid.
        if record["listen"] != "127.0.0.1:" + port:
            time.sleep(.2)
            continue
        parent = subprocess.check_output(["ps", "-p", str(record["pid"]), "-o", "ppid="], text=True)
        if record["pid"] == int(pid) or parent.strip() == pid:
            with socket.create_connection(("127.0.0.1", int(port)), timeout=.5):
                sys.exit(0)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError):
        pass
    time.sleep(.2)
sys.exit("Upstream daemon was not ready in 55 seconds")
PY
then
    tail -40 "$root/logs/daemon.log" >&2
    exit 1
fi
if [[ $action == start ]]; then
    printf 'export PASEO_RS_UPSTREAM_PASEO_HOME=%q\nexport PASEO_RS_UPSTREAM_SCRATCH=%q\nexport PASEO_RS_UPSTREAM_BIN=%q\n' \
        "$PASEO_RS_UPSTREAM_PASEO_HOME" "$PASEO_RS_UPSTREAM_SCRATCH" "$bin"
    trap - EXIT
    exit
fi

runner=(env MBX_DISPLAY=plain mbx)
if [[ -n ${PASEO_RS_TEST_WRAPPER:-} ]]; then
    runner=("$PASEO_RS_TEST_WRAPPER")
fi
if [[ -n ${PASEO_RS_TEST_LOCK:-} ]]; then
    runner=(lockf -k "$PASEO_RS_TEST_LOCK" "${runner[@]}")
fi
run_live=false
target=(--test it)
if [[ $profile == live ]]; then
    export PASEO_RS_UPSTREAM_REQUIRE_FULL_LIVE=1
    if (($# == 0)); then
        set -- live_e2e
    fi
elif (($# == 0)); then
    run_live=true
    set -- upstream_interop:: composer_interop:: cli_interop:: hosts_interop:: relay::
fi
for filter in "$@"; do
    [[ -n $filter ]] || usage
    "${runner[@]}" test -j 3 --workspace --locked "${target[@]}" -- "$filter" --test-threads=4 --nocapture
done

if [[ $run_live == true ]]; then
    trap - EXIT
    stop
    exec scripts/test_upstream_interop.sh run --profile live
fi
