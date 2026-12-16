#!/bin/bash
# Paseo.rs.app launcher. scripts/lib/macos_app.sh copies this file to
# Contents/MacOS/Paseo.rs and makes it the bundle's CFBundleExecutable.
#
# Apps opened from Finder or the Dock inherit launchd's minimal PATH
# (/usr/bin:/bin:/usr/sbin:/sbin), so a `claude` CLI installed in ~/.local/bin,
# /opt/homebrew/bin, an npm global prefix, etc. would not be found by the daemon.
# Upstream Paseo's desktop app resolves the login shell environment at startup
# (packages/desktop/src/login-shell-env.ts, adapted from VS Code). This launcher
# overlays the login shell's environment on the inherited environment, first
# as an interactive login shell and then as a non-interactive one, within a
# bounded time (PASEO_SHELL_ENV_TIMEOUT_MS, default 30000, like upstream).
#
# The shell's own stdout and stderr are discarded, so output from shell startup
# files is never stored. The probe command run by the shell writes NUL-separated entries between
# random markers into a per-attempt file in a private temporary directory, and
# only the file of an attempt that exited successfully is read. Each attempt runs
# in a new session (its own process group, no controlling terminal); on timeout
# the whole group gets SIGTERM and then SIGKILL, so commands started by startup
# files do not outlive the attempt. If lookup fails, it appends common CLI directories to PATH and
# then execs the real paseo-desktop binary with all arguments unchanged.
set -u

paseo_launcher_dir=$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P) || exit 1
paseo_launcher_exe="$paseo_launcher_dir/paseo-desktop"

# Upper bound for a probe result file; allow up to 1 MiB.
paseo_launcher_max_bytes=1048576

paseo_launcher_warn() {
  printf '[paseo-rs launcher] %s\n' "$*" >&2
}

# Same lookup order as upstream: $SHELL, the account's login shell, /bin/zsh.
paseo_launcher_shell() {
  local user shell
  if [ -n "${SHELL:-}" ] && [ -x "$SHELL" ]; then
    printf '%s\n' "$SHELL"
    return
  fi
  user=${USER:-$(/usr/bin/id -un 2>/dev/null || true)}
  if [ -n "$user" ]; then
    shell=$(/usr/bin/dscl . -read "/Users/$user" UserShell 2>/dev/null | /usr/bin/sed -n 's/^UserShell: //p')
    case $shell in
      '' | /bin/false | /usr/bin/false) ;;
      *)
        if [ -x "$shell" ]; then
          printf '%s\n' "$shell"
          return
        fi
        ;;
    esac
  fi
  printf '%s\n' /bin/zsh
}

# Sends SIGTERM and then SIGKILL to the process group led by $1 (and to $1
# itself, in case it was signalled before it had created its own session).
paseo_launcher_kill_attempt() {
  local pid=$1
  kill -TERM -- "-$pid" 2>/dev/null
  kill -TERM "$pid" 2>/dev/null
  /bin/sleep 0.2
  kill -KILL -- "-$pid" 2>/dev/null
  kill -KILL "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
}

# Runs one shell attempt with stdin from /dev/null, stdout and stderr discarded,
# and a deadline. Arguments: limit_ms argv0 command... (argv0 empty = keep the
# default). Sets paseo_launcher_waited_ms. Returns the shell's exit status, or
# 124 on timeout.
#
# The attempt gets its own process group so that a timeout can signal the
# shell together with everything its startup files started. Stock macOS has no
# setsid(1) and Bash 3.2 has no builtin for it, so the stock /usr/bin/perl calls
# setsid(2) and then execs the shell (same pid, which becomes the process group
# id); a new session also detaches the shell from any controlling terminal, so
# an interactive shell cannot turn on job control (which would move commands
# into other process groups) or take over the terminal of a user who started
# the launcher from Terminal. PERL5OPT/PERL5LIB/PERLLIB are cleared so a user's
# Perl settings cannot break that one-liner. Without /usr/bin/perl, `set -m`
# still puts the background job into its own process group.
paseo_launcher_waited_ms=0
paseo_launcher_attempt() {
  local limit_ms=$1 argv0=$2 pid status=0
  shift 2
  if [ -z "$argv0" ]; then
    argv0=$1
  fi
  if [ -x /usr/bin/perl ]; then
    /usr/bin/env -u PERL5OPT -u PERL5LIB -u PERLLIB /usr/bin/perl -MPOSIX -e '
      POSIX::setsid() or exit 126;
      my $prog = shift;
      my $argv0 = shift;
      exec { $prog } $argv0, @ARGV;
      exit 127;
    ' -- "$1" "$argv0" "${@:2}" </dev/null >/dev/null 2>&1 &
    pid=$!
  else
    set -m
    (exec -a "$argv0" "$@") </dev/null >/dev/null 2>&1 &
    pid=$!
    set +m
  fi
  paseo_launcher_waited_ms=0
  local started=$SECONDS elapsed_ms
  while kill -0 "$pid" 2>/dev/null; do
    # The sum of the sleeps undercounts (each loop also forks); $SECONDS gives
    # a whole-second wall clock, of which (difference - 1) s surely elapsed.
    elapsed_ms=$(((SECONDS - started - 1) * 1000))
    if [ "$elapsed_ms" -gt "$paseo_launcher_waited_ms" ]; then
      paseo_launcher_waited_ms=$elapsed_ms
    fi
    if [ "$paseo_launcher_waited_ms" -ge "$limit_ms" ]; then
      paseo_launcher_kill_attempt "$pid"
      return 124
    fi
    /bin/sleep 0.05
    paseo_launcher_waited_ms=$((paseo_launcher_waited_ms + 50))
  done
  wait "$pid" || status=$?
  return "$status"
}

# Prints the command the login shell runs: /bin/sh writes the environment it inherited
# from the login shell between two markers into the file $1. It is a plain
# single-quoted external command, so the same text is valid in sh, bash, zsh,
# fish, csh/tcsh and PowerShell ($1 is checked to need no quoting).
paseo_launcher_probe_command() {
  printf "/bin/sh -c '{ printf \"%%s\\\\000\" %s && /usr/bin/env -0 && printf \"%%s\\\\000\" %s; } >%s'" "$2" "$2" "$1"
}

# Stage records until both markers are present. Export only after cleanup,
# outside these functions so names like "shell" cannot shadow local variables.
paseo_launcher_read_result() {
  local file=$1 mark=$2 size entry key LC_ALL=C
  local -a entries=()
  [ -f "$file" ] && [ ! -L "$file" ] || return 1
  size=$(/usr/bin/stat -f %z "$file" 2>/dev/null) || return 1
  case $size in
    '' | *[!0-9]*) return 1 ;;
  esac
  [ "$size" -le "$paseo_launcher_max_bytes" ] || return 1
  {
    IFS= read -r -d '' entry && [ "$entry" = "$mark" ] || return 1
    while IFS= read -r -d '' entry; do
      if [ "$entry" = "$mark" ]; then
        [ "${#entries[@]}" -gt 0 ] || return 1
        paseo_launcher_env=("${entries[@]}")
        return 0
      fi
      case $entry in
        *=*) key=${entry%%=*} ;;
        *) return 1 ;;
      esac
      case $key in
        '' | [0-9]* | *[!a-zA-Z0-9_]*) continue ;;
        _ | SHLVL | PWD | OLDPWD | XDG_RUNTIME_DIR | PASEO_NODE_ENV | PASEO_DESKTOP_MANAGED | PASEO_SUPERVISED) continue ;;
        BASHOPTS | BASH_* | EUID | PPID | SHELLOPTS | UID | RANDOM | SECONDS | LINENO | OPTIND) continue ;;
      esac
      entries+=("$entry")
    done
  } <"$file"
  return 1
}

paseo_launcher_login_env() {
  local shell name timeout_ms mark tmp_dir resolved=1 status
  local first_limit remaining command
  shell=$(paseo_launcher_shell)
  name=${shell##*/}

  timeout_ms=${PASEO_SHELL_ENV_TIMEOUT_MS:-30000}
  case $timeout_ms in
    '' | *[!0-9]*) timeout_ms=30000 ;;
  esac
  if [ "$timeout_ms" -le 0 ]; then
    timeout_ms=30000
  fi

  mark="PASEO$(printf '%04x%04x%04x' "$RANDOM" "$RANDOM" "$RANDOM")"

  tmp_dir=$(/usr/bin/mktemp -d -t paseo-rs-launcher) || return 1
  # The result paths are embedded unquoted in the probe command.
  case $tmp_dir in
    /*[!A-Za-z0-9/._-]* | '' | [!/]*)
      /bin/rm -rf -- "$tmp_dir"
      paseo_launcher_warn "unsupported temporary directory path: $tmp_dir"
      return 1
      ;;
  esac

  remaining=$timeout_ms
  # Attempt order mirrors upstream's shellEnvCommand(): interactive first (so
  # PATH set in ~/.zshrc / ~/.bashrc is seen), then non-interactive login.
  case $name in
    pwsh | pwsh-preview | powershell | powershell-preview) ;;
    *)
      first_limit=$((timeout_ms / 2))
      if [ "$first_limit" -lt 1 ]; then
        first_limit=1
      fi
      command=$(paseo_launcher_probe_command "$tmp_dir/interactive" "$mark")
      status=0
      case $name in
        csh | tcsh) paseo_launcher_attempt "$first_limit" '' "$shell" -ic "$command" || status=$? ;;
        *) paseo_launcher_attempt "$first_limit" '' "$shell" -i -l -c "$command" || status=$? ;;
      esac
      remaining=$((timeout_ms - paseo_launcher_waited_ms))
      if [ "$status" -eq 0 ]; then
        paseo_launcher_read_result "$tmp_dir/interactive" "$mark" && resolved=0
      fi
      if [ "$resolved" -ne 0 ]; then
        paseo_launcher_warn "interactive login shell attempt failed (shell=$shell status=$status); retrying non-interactive"
      fi
      ;;
  esac

  if [ "$resolved" -ne 0 ] && [ "$remaining" -gt 0 ]; then
    command=$(paseo_launcher_probe_command "$tmp_dir/login" "$mark")
    status=0
    case $name in
      pwsh | pwsh-preview | powershell | powershell-preview)
        paseo_launcher_attempt "$remaining" '' "$shell" -Login -Command "$command" || status=$?
        ;;
      csh | tcsh)
        paseo_launcher_attempt "$remaining" "-$name" "$shell" -c "$command" || status=$?
        ;;
      *)
        paseo_launcher_attempt "$remaining" '' "$shell" -l -c "$command" || status=$?
        ;;
    esac
    if [ "$status" -eq 0 ]; then
      paseo_launcher_read_result "$tmp_dir/login" "$mark" && resolved=0
    fi
    if [ "$resolved" -ne 0 ]; then
      paseo_launcher_warn "non-interactive login shell attempt failed (shell=$shell status=$status)"
    fi
  fi

  /bin/rm -rf -- "$tmp_dir"

  return "$resolved"
}

# Keep the executable and its arguments in positional parameters so an
# imported variable cannot redirect exec or collide with a loop variable.
paseo_launcher_export() {
  while [ "$#" -gt 0 ]; do
    export "$1" 2>/dev/null || true
    shift
  done
}

paseo_launcher_start() {
  local arg
  if [ "${PASEO_SKIP_SHELL_ENV:-}" = 1 ]; then
    exec "$@"
  fi
  for arg in "$@"; do
    case $arg in
      --snap | --snap=*) exec "$@" ;;
    esac
  done

  if paseo_launcher_login_env; then
    paseo_launcher_export "${paseo_launcher_env[@]}"
  else
    paseo_launcher_warn "could not resolve the login shell environment; keeping inherited PATH=${PATH:-}"
    for paseo_launcher_dir in "${HOME:-}/.local/bin" /opt/homebrew/bin /opt/homebrew/sbin /usr/local/bin; do
      [ -d "$paseo_launcher_dir" ] || continue
      case ":${PATH:-}:" in
        *":$paseo_launcher_dir:"*) continue ;;
      esac
      PATH=${PATH:+$PATH:}$paseo_launcher_dir
    done
    export PATH
  fi
  # A failed probe also spent the launcher's timeout budget.
  export PASEO_SHELL_ENV_IMPORTED=1
  exec "$@"
}

paseo_launcher_start "$paseo_launcher_exe" "$@"
