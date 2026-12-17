# shellcheck shell=bash
# Shared implementation for scripts/build_macos.sh (release) and
# scripts/build_macos_debug.sh (debug). Source this file and call
# `paseo_macos_app_main <release|debug>`; sourcing alone runs nothing.
#
# Builds paseo-desktop, paseo-rs and paseo-plugin-host with Cargo and assembles
# dist/macos/<profile>/Paseo.rs.app:
#
#   Contents/Info.plist
#   Contents/PkgInfo
#   Contents/MacOS/Paseo.rs        launcher (CFBundleExecutable), see macos_app_launcher.sh
#   Contents/MacOS/paseo-desktop   Rune desktop app
#   Contents/MacOS/paseo-rs        CLI
#   Contents/MacOS/paseo-plugin-host   supervised plugin worker
#   Contents/Resources/AppIcon.icns
#
# The bundle is ad-hoc signed unless PASEO_RS_CODESIGN_IDENTITY names a signing
# identity.

# Matches the LSMinimumSystemVersion Rune's own bundler writes for the pinned
# revision (rune scripts/mac-app.md).
PASEO_APP_MIN_MACOS=13.0
PASEO_APP_BUNDLE_NAME=Paseo.rs.app
PASEO_APP_EXECUTABLE=Paseo.rs
# Upstream Paseo's desktop app is sh.paseo.desktop; keep a distinct identifier so
# macOS (LaunchServices, TCC, defaults) never confuses the two apps.
PASEO_APP_BUNDLE_ID_BASE=dev.paseo-rs.desktop

paseo_app_die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

paseo_app_log() {
  printf '==> %s\n' "$*" >&2
}

paseo_app_require_macos() {
  if [ "$(uname -s)" != Darwin ]; then
    paseo_app_die "this script builds a macOS .app bundle and only runs on macOS (uname -s: $(uname -s))"
  fi
}

paseo_app_require_tool() {
  command -v "$1" >/dev/null 2>&1 || paseo_app_die "required tool not found on PATH: $1"
}

# Prints the value at a key path of the JSON document in $1 (cargo metadata),
# using plutil from stock macOS so no extra dependency is needed.
paseo_app_json_get() {
  printf '%s' "$1" | plutil -extract "$2" raw -o - - 2>/dev/null
}

# Prints the version of the named workspace package from cargo metadata JSON.
paseo_app_package_version() {
  local metadata=$1 package=$2 index=0 name
  while name=$(paseo_app_json_get "$metadata" "packages.$index.name"); do
    if [ "$name" = "$package" ]; then
      paseo_app_json_get "$metadata" "packages.$index.version"
      return
    fi
    index=$((index + 1))
  done
  return 1
}

# Fails unless the output tree is made of real directories: if dist/,
# dist/macos/, dist/macos/<profile>/ or the bundle itself were a symlink,
# `mkdir -p` and `rm -rf` would follow it and could create or delete a
# Paseo.rs.app outside the repository (for example in /Applications). Any
# other existing non-directory (a regular file, fifo, socket or device) is
# refused too: only a previous bundle directory is ever replaced, and nothing
# else at these paths is deleted.
paseo_app_check_output_tree() {
  local repo_root=$1 profile=$2 path
  for path in "$repo_root/dist" "$repo_root/dist/macos" "$repo_root/dist/macos/$profile" \
    "$repo_root/dist/macos/$profile/$PASEO_APP_BUNDLE_NAME"; do
    if [ -L "$path" ]; then
      paseo_app_die "refusing to use output path $path: it is a symbolic link (dist/, dist/macos/, dist/macos/$profile/ and $PASEO_APP_BUNDLE_NAME must be real directories); remove the link and retry"
    fi
    if [ -e "$path" ] && [ ! -d "$path" ]; then
      paseo_app_die "refusing to use output path $path: it exists and is not a directory (dist/, dist/macos/, dist/macos/$profile/ and $PASEO_APP_BUNDLE_NAME must be real directories); it was left untouched, move or remove it and retry"
    fi
  done
}

# Prints the host target triple of the toolchain selected for the workspace.
paseo_app_host_triple() {
  rustc -vV | /usr/bin/sed -n 's/^host: //p'
}

# Prints the executable path Cargo reported for the bin target $2 in the
# `--message-format=json-render-diagnostics` output file $1. grep only narrows
# the lines down (Cargo writes one compact JSON object per line); each
# candidate line is then parsed as a JSON document with plutil.
paseo_app_artifact_executable() {
  local messages=$1 name=$2 candidates line found='' exe
  candidates=$(/usr/bin/grep -F '"reason":"compiler-artifact"' "$messages" |
    /usr/bin/grep -F "\"name\":\"$name\"" | /usr/bin/grep -F '"executable":"' || true)
  [ -n "$candidates" ] || return 1
  while IFS= read -r line; do
    [ "$(paseo_app_json_get "$line" reason)" = compiler-artifact ] || continue
    [ "$(paseo_app_json_get "$line" target.name)" = "$name" ] || continue
    [ "$(paseo_app_json_get "$line" target.kind.0)" = bin ] || continue
    exe=$(paseo_app_json_get "$line" executable) || continue
    [ -n "$exe" ] || continue
    if [ -n "$found" ] && [ "$found" != "$exe" ]; then
      paseo_app_die "cargo reported more than one executable for $name ($found, $exe); building for several targets is not supported"
    fi
    found=$exe
  done <<<"$candidates"
  [ -n "$found" ] || return 1
  printf '%s\n' "$found"
}

paseo_app_write_info_plist() {
  local path=$1 name=$2 bundle_id=$3 version=$4
  cat >"$path" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>${name}</string>
	<key>CFBundleExecutable</key>
	<string>${PASEO_APP_EXECUTABLE}</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>CFBundleIdentifier</key>
	<string>${bundle_id}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>${name}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${version}</string>
	<key>CFBundleSignature</key>
	<string>????</string>
	<key>CFBundleURLTypes</key>
	<array>
		<dict>
			<key>CFBundleURLName</key>
			<string>Paseo agent link</string>
			<key>CFBundleURLSchemes</key>
			<array>
				<string>paseo</string>
			</array>
		</dict>
	</array>
	<key>CFBundleVersion</key>
	<string>${version}</string>
	<key>LSMinimumSystemVersion</key>
	<string>${PASEO_APP_MIN_MACOS}</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
EOF
}

paseo_macos_app_main() {
  local profile=${1:-}
  shift || true
  if [ "$#" -gt 0 ]; then
    paseo_app_die "unexpected arguments: $* (these scripts take no arguments)"
  fi

  paseo_app_require_macos

  local display_name bundle_id
  local -a cargo_args=(build --locked --message-format=json-render-diagnostics
    -p paseo-desktop-app -p paseo-cli -p paseo-plugin-runtime
    --bin paseo-desktop --bin paseo-rs --bin paseo-plugin-host)
  case $profile in
    release)
      cargo_args+=(--release)
      display_name='Paseo.rs'
      bundle_id=$PASEO_APP_BUNDLE_ID_BASE
      ;;
    debug)
      display_name='Paseo.rs Debug'
      bundle_id="$PASEO_APP_BUNDLE_ID_BASE.debug"
      ;;
    *)
      paseo_app_die "unknown profile '$profile' (expected release or debug)"
      ;;
  esac

  # Cargo runs through mbx so the bundle build shares the build cache.
  paseo_app_require_tool mbx
  paseo_app_require_tool rustc
  paseo_app_require_tool plutil
  paseo_app_require_tool codesign

  local lib_dir repo_root
  lib_dir=$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
  repo_root=$(CDPATH='' cd -P -- "$lib_dir/../.." && pwd -P)
  [ -f "$repo_root/Cargo.toml" ] || paseo_app_die "workspace Cargo.toml not found at $repo_root"
  [ -f "$lib_dir/macos_app_launcher.sh" ] || paseo_app_die "launcher template missing: $lib_dir/macos_app_launcher.sh"
  local icon="$repo_root/crates/desktop/assets/AppIcon.icns"
  [ -f "$icon" ] || paseo_app_die "missing app icon: $icon (run python3 scripts/gen_app_icon.py)"
  # Fail before the (long) build; checked again right before assembling.
  paseo_app_check_output_tree "$repo_root" "$profile"

  # Run Cargo from the workspace root so rust-toolchain.toml applies.
  CDPATH='' cd -- "$repo_root"

  # The bundle must contain binaries that run on this Mac. An explicit target
  # other than the host's is rejected here when it comes from
  # CARGO_BUILD_TARGET, and after the build from the artifact paths otherwise
  # (build.target in a Cargo config file).
  local host_triple
  host_triple=$(paseo_app_host_triple) && [ -n "$host_triple" ] ||
    paseo_app_die "could not read the host target triple from rustc -vV"
  if [ -n "${CARGO_BUILD_TARGET:-}" ] && [ "$CARGO_BUILD_TARGET" != "$host_triple" ]; then
    paseo_app_die "CARGO_BUILD_TARGET=$CARGO_BUILD_TARGET is not the host target ($host_triple); the app bundle needs binaries that run on this Mac, so unset it or set it to $host_triple"
  fi

  paseo_app_log "Reading cargo metadata"
  local metadata target_dir raw_version version
  metadata=$(mbx metadata --format-version 1 --no-deps --locked)
  target_dir=$(paseo_app_json_get "$metadata" target_directory) ||
    paseo_app_die "could not read target_directory from cargo metadata"
  raw_version=$(paseo_app_package_version "$metadata" paseo-desktop-app) ||
    paseo_app_die "could not find package paseo-desktop-app in cargo metadata"
  # CFBundleVersion / CFBundleShortVersionString must be dotted numbers: drop
  # any semver pre-release or build suffix.
  version=${raw_version%%[-+]*}
  local version_re='^[0-9]+(\.[0-9]+){0,2}$'
  [[ $version =~ $version_re ]] || paseo_app_die "unsupported package version for Info.plist: $raw_version"

  paseo_app_log "Building paseo-desktop, paseo-rs and paseo-plugin-host ($profile)"
  # Cargo's JSON messages (stdout) name the executables this build produced;
  # progress and rendered diagnostics still go to stderr.
  PASEO_APP_CARGO_MESSAGES=$(/usr/bin/mktemp -t paseo-rs-cargo-messages) ||
    paseo_app_die "could not create a temporary file"
  trap '/bin/rm -f -- "$PASEO_APP_CARGO_MESSAGES"' EXIT
  MBX_DISPLAY=plain mbx "${cargo_args[@]}" >"$PASEO_APP_CARGO_MESSAGES" ||
    paseo_app_die "mbx build failed"

  local desktop_exe cli_exe host_exe name exe
  for name in paseo-desktop paseo-rs paseo-plugin-host; do
    exe=$(paseo_app_artifact_executable "$PASEO_APP_CARGO_MESSAGES" "$name") ||
      paseo_app_die "could not determine the executable cargo built for $name"
    case $exe in
      "$target_dir/$profile/$name" | "$target_dir/$host_triple/$profile/$name") ;;
      *)
        paseo_app_die "cargo built $name at $exe, not under $target_dir/$profile or $target_dir/$host_triple/$profile; an explicit non-host target (build.target or CARGO_BUILD_TARGET) is not supported"
        ;;
    esac
    [ -f "$exe" ] && [ -x "$exe" ] || paseo_app_die "built executable not found: $exe"
    case $name in
      paseo-desktop) desktop_exe=$exe ;;
      paseo-rs) cli_exe=$exe ;;
      paseo-plugin-host) host_exe=$exe ;;
    esac
  done

  local out_dir="$repo_root/dist/macos/$profile"
  local app="$out_dir/$PASEO_APP_BUNDLE_NAME"
  paseo_app_log "Assembling $app"
  paseo_app_check_output_tree "$repo_root" "$profile"
  mkdir -p "$out_dir"
  # Replace only the previous bundle of this profile: after the check above the
  # destination is either absent or a real directory, and only a real
  # directory is ever removed.
  if [ -d "$app" ] && [ ! -L "$app" ]; then
    /bin/rm -rf -- "$app"
  elif [ -e "$app" ] || [ -L "$app" ]; then
    paseo_app_die "refusing to replace $app: it is not a bundle directory; it was left untouched"
  fi
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

  /bin/cp -f "$icon" "$app/Contents/Resources/AppIcon.icns"
  /bin/cp -f "$desktop_exe" "$app/Contents/MacOS/paseo-desktop"
  /bin/cp -f "$cli_exe" "$app/Contents/MacOS/paseo-rs"
  /bin/cp -f "$host_exe" "$app/Contents/MacOS/paseo-plugin-host"
  /bin/cp -f "$lib_dir/macos_app_launcher.sh" "$app/Contents/MacOS/$PASEO_APP_EXECUTABLE"
  chmod 755 "$app/Contents/MacOS/paseo-desktop" "$app/Contents/MacOS/paseo-rs" \
    "$app/Contents/MacOS/paseo-plugin-host" "$app/Contents/MacOS/$PASEO_APP_EXECUTABLE"

  paseo_app_write_info_plist "$app/Contents/Info.plist" "$display_name" "$bundle_id" "$version"
  printf 'APPL????' >"$app/Contents/PkgInfo"
  plutil -lint "$app/Contents/Info.plist" >/dev/null ||
    paseo_app_die "generated Info.plist failed plutil -lint"

  local identity=${PASEO_RS_CODESIGN_IDENTITY:--}
  if [ "$identity" = - ]; then
    paseo_app_log "Signing (ad hoc)"
  else
    paseo_app_log "Signing with identity: $identity"
  fi
  # Nested executables first, then the bundle (which signs the launcher as the
  # main executable and seals Info.plist and resources).
  codesign --force --sign "$identity" "$app/Contents/MacOS/paseo-desktop"
  codesign --force --sign "$identity" "$app/Contents/MacOS/paseo-rs"
  codesign --force --sign "$identity" "$app/Contents/MacOS/paseo-plugin-host"
  codesign --force --sign "$identity" "$app"
  codesign --verify --deep --strict "$app" ||
    paseo_app_die "codesign verification failed for $app"

  printf '\nBuilt %s (%s, version %s)\n' "$app" "$profile" "$version"
  printf 'Try it: open "%s"\n' "$app"
}
