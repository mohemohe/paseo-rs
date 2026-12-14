#!/bin/bash
# Paseo.rs.app launcher. scripts/lib/macos_app.sh copies this file to
# Contents/MacOS/Paseo.rs and makes it the bundle's CFBundleExecutable.
#
# Apps opened from Finder or the Dock inherit launchd's minimal PATH
# (/usr/bin:/bin:/usr/sbin:/sbin), so a `claude` CLI installed in ~/.local/bin,
# /opt/homebrew/bin, an npm global prefix, etc. would not be found by the daemon.
# Upstream Paseo's desktop app resolves the login shell environment at startup
# (packages/desktop/src/login-shell-env.ts, adapted from VS Code). This launcher
# does the same for PATH only: it asks the user's login shell for its PATH, first
# as an interactive login shell and then as a non-interactive one, within a
# bounded time (PASEO_SHELL_ENV_TIMEOUT_MS, default 30000, like upstream).
#
# The shell's own stdout and stderr are discarded, so output from shell startup
# files is never stored. The probe command run by the shell writes PATH between
# random markers into a per-attempt file in a private temporary directory, and
# only the file of an attempt that exited successfully is read. Each attempt runs
# in a new session (its own process group, no controlling terminal); on timeout
# the whole group gets SIGTERM and then SIGKILL, so commands started by startup
# files do not outlive the attempt. On any failure the inherited PATH is kept. It
# then execs the real paseo-desktop binary with all arguments unchanged.
set -u

paseo_launcher_dir=$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P) || exit 1
paseo_launcher_exe="$paseo_launcher_dir/paseo-desktop"

# Upper bound for a probe result file; a PATH is far smaller.
paseo_launcher_max_bytes=262144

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

# Prints the command the login shell runs: /bin/sh writes the PATH it inherited
# from the login shell between two markers into the file $1. It is a plain
# single-quoted external command, so the same text is valid in sh, bash, zsh,
# fish, csh/tcsh and PowerShell ($1 is checked to need no quoting).
paseo_launcher_probe_command() {
  printf "/bin/sh -c 'printf \"%%s%%s%%s\" %s \"\$PATH\" %s >%s'" "$2" "$2" "$1"
}

# Prints the value between the markers $2 in the result file $1, or returns
# non-zero. Only called for attempts that exited successfully.
paseo_launcher_read_result() {
  local file=$1 mark=$2 size content rest
  [ -f "$file" ] && [ ! -L "$file" ] || return 1
  size=$(/usr/bin/stat -f %z "$file" 2>/dev/null) || return 1
  case $size in
    '' | *[!0-9]*) return 1 ;;
  esac
  [ "$size" -le "$paseo_launcher_max_bytes" ] || return 1
  content=$(/bin/cat "$file" 2>/dev/null) || return 1
  case $content in
    *"$mark"*"$mark"*)
      rest=${content#*"$mark"}
      printf '%s' "${rest%%"$mark"*}"
      ;;
    *) return 1 ;;
  esac
}

# Prints the login shell's PATH, or returns non-zero.
paseo_launcher_login_path() {
  local shell name timeout_ms mark tmp_dir value status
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

  value=''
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
        value=$(paseo_launcher_read_result "$tmp_dir/interactive" "$mark") || value=''
      fi
      if [ -z "$value" ]; then
        paseo_launcher_warn "interactive login shell attempt failed (shell=$shell status=$status); retrying non-interactive"
      fi
      ;;
  esac

  if [ -z "$value" ] && [ "$remaining" -gt 0 ]; then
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
      value=$(paseo_launcher_read_result "$tmp_dir/login" "$mark") || value=''
    fi
    if [ -z "$value" ]; then
      paseo_launcher_warn "non-interactive login shell attempt failed (shell=$shell status=$status)"
    fi
  fi

  /bin/rm -rf -- "$tmp_dir"

  case $value in
    '' | *"
"*) return 1 ;;
  esac
  printf '%s\n' "$value"
}

if paseo_launcher_path=$(paseo_launcher_login_path); then
  PATH=$paseo_launcher_path
  export PATH
else
  paseo_launcher_warn "could not resolve the login shell PATH; keeping inherited PATH=$PATH"
fi

exec "$paseo_launcher_exe" "$@"
