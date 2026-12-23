#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: VERSION=0.1.0 [ARCH=arm64] [APP_VERSION=0.1.0] [BUILD_NUMBER=1] bash scripts/build-macos-release.sh [--signed]

Build the macOS Paseo.rs.app bundle for one architecture and package it as a DMG
together with SHA256SUMS.txt.

By default, the app uses an ad-hoc hardened-runtime signature for local verification.
--signed requires SIGN_IDENTITY, KEYCHAIN_PATH, and NOTARY_PROFILE, and signs,
notarizes, and staples both Paseo.rs.app and the DMG for distribution.

Optional environment variables:
  ARCH          arm64 (Apple Silicon, default) or x86_64 (Intel). Its Rust target
                must be installed.
  APP_VERSION   Dotted numeric version for CFBundleShortVersionString (defaults to
                the SemVer core of VERSION, or the workspace version from Cargo.toml)
  BUILD_NUMBER  Positive integer for CFBundleVersion (default: 1)
  OUTPUT_DIR    Output directory (default: dist/release/macos)
EOF
}

fail() {
  printf 'Error: %s\n' "$*" >&2
  exit 1
}

log() {
  printf '==> %s\n' "$*" >&2
}

SIGNED=false
case "${1:-}" in
  '') ;;
  --signed) SIGNED=true ;;
  --help|-h) usage; exit 0 ;;
  *) usage >&2; exit 1 ;;
esac
[[ $# -le 1 ]] || fail 'Expected at most one argument.'

[[ "$(uname -s)" == Darwin ]] || fail "This script only runs on macOS (uname -s: $(uname -s))."

VERSION="${VERSION:-}"
[[ -n "$VERSION" ]] || fail 'VERSION is required (for example, 0.1.0, 0.1.0-rc.1, or 20261218163000).'
[[ "$VERSION" =~ ^[0-9A-Za-z._-]+$ ]] || fail "VERSION contains unsupported characters: $VERSION"

ARCH="${ARCH:-arm64}"
case "$ARCH" in
  arm64) TARGET_TRIPLE='aarch64-apple-darwin' ;;
  x86_64) TARGET_TRIPLE='x86_64-apple-darwin' ;;
  *) fail "ARCH must be arm64 or x86_64: $ARCH" ;;
esac

BUILD_NUMBER="${BUILD_NUMBER:-1}"
[[ "$BUILD_NUMBER" =~ ^[1-9][0-9]*$ ]] || fail 'BUILD_NUMBER must be a positive integer without leading zeros.'

for TOOL in cargo plutil codesign ditto hdiutil shasum xcrun; do
  command -v "$TOOL" >/dev/null 2>&1 || fail "Required tool not found on PATH: $TOOL"
done

if [[ "$SIGNED" == true ]]; then
  [[ "${SIGN_IDENTITY:-}" == 'Developer ID Application: '* ]] || fail 'SIGN_IDENTITY must name a Developer ID Application identity.'
  [[ -n "${KEYCHAIN_PATH:-}" && -f "$KEYCHAIN_PATH" ]] || fail 'KEYCHAIN_PATH must name the keychain containing the signing identity and notary profile.'
  [[ -n "${NOTARY_PROFILE:-}" ]] || fail 'NOTARY_PROFILE is required for --signed.'
fi

PROJECT_ROOT="$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
OUTPUT_DIR="${OUTPUT_DIR:-${PROJECT_ROOT}/dist/release/macos}"
APP_NAME='Paseo.rs'
BUNDLE_NAME="${APP_NAME}.app"
BUNDLE_ID='dev.paseo-rs.desktop'
MIN_MACOS='13.0'

ICON_PATH="${PROJECT_ROOT}/crates/desktop/assets/AppIcon.icns"
LICENSE_PATH="${PROJECT_ROOT}/LICENSE"
NOTICES_PATH="${PROJECT_ROOT}/docs/third-party-notices.md"
[[ -f "$ICON_PATH" ]] || fail "Missing app icon: ${ICON_PATH}"
[[ -f "$LICENSE_PATH" ]] || fail "Missing license file: ${LICENSE_PATH}"
[[ -f "$NOTICES_PATH" ]] || fail "Missing third-party notices: ${NOTICES_PATH}"

json_get() {
  printf '%s' "$1" | plutil -extract "$2" raw -o - - 2>/dev/null
}

package_version() {
  local metadata="$1" package="$2" index=0 name
  while name="$(json_get "$metadata" "packages.${index}.name")"; do
    if [[ "$name" == "$package" ]]; then
      json_get "$metadata" "packages.${index}.version"
      return 0
    fi
    index=$((index + 1))
  done
  return 1
}

CDPATH='' cd -- "$PROJECT_ROOT"

log 'Reading Cargo metadata'
METADATA="$(cargo metadata --format-version 1 --no-deps --locked)"
TARGET_DIR="$(json_get "$METADATA" target_directory)" || fail 'Could not read target_directory from cargo metadata.'

DOTTED_VERSION_RE='^[0-9]+(\.[0-9]+){0,2}$'
if [[ -n "${APP_VERSION:-}" ]]; then
  MARKETING_VERSION="$APP_VERSION"
elif [[ "${VERSION%%-*}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  MARKETING_VERSION="${VERSION%%-*}"
else
  RAW_PKG_VERSION="$(package_version "$METADATA" paseo-desktop-app)" || fail 'Could not read paseo-desktop-app version from cargo metadata.'
  MARKETING_VERSION="${RAW_PKG_VERSION%%[-+]*}"
fi
[[ "$MARKETING_VERSION" =~ $DOTTED_VERSION_RE ]] || fail "Unsupported CFBundleShortVersionString: ${MARKETING_VERSION}"

log "Building release binaries for ${TARGET_TRIPLE}"
cargo build \
  --locked \
  --release \
  --target "$TARGET_TRIPLE" \
  -p paseo-desktop-app \
  -p paseo-cli \
  -p paseo-plugin-runtime \
  --bin paseo-desktop \
  --bin paseo-rs \
  --bin paseo-plugin-host

BIN_DIR="${TARGET_DIR}/${TARGET_TRIPLE}/release"
for BIN in paseo-desktop paseo-rs paseo-plugin-host; do
  [[ -f "${BIN_DIR}/${BIN}" && -x "${BIN_DIR}/${BIN}" ]] || fail "Built executable not found: ${BIN_DIR}/${BIN}"
done

STAGING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/paseo-macos-release.XXXXXX")"
cleanup() {
  rm -rf "$STAGING_DIR"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

DMG_ROOT="${STAGING_DIR}/dmg"
APP_PATH="${DMG_ROOT}/${BUNDLE_NAME}"
mkdir -p "${APP_PATH}/Contents/MacOS" "${APP_PATH}/Contents/Resources"

log "Assembling ${BUNDLE_NAME} (version ${MARKETING_VERSION}, build ${BUILD_NUMBER})"
cp -f "${BIN_DIR}/paseo-desktop" "${APP_PATH}/Contents/MacOS/paseo-desktop"
cp -f "${BIN_DIR}/paseo-rs" "${APP_PATH}/Contents/MacOS/paseo-rs"
cp -f "${BIN_DIR}/paseo-plugin-host" "${APP_PATH}/Contents/MacOS/paseo-plugin-host"
chmod 755 \
  "${APP_PATH}/Contents/MacOS/paseo-desktop" \
  "${APP_PATH}/Contents/MacOS/paseo-rs" \
  "${APP_PATH}/Contents/MacOS/paseo-plugin-host"

cp -f "$ICON_PATH" "${APP_PATH}/Contents/Resources/AppIcon.icns"
cp -f "$LICENSE_PATH" "${APP_PATH}/Contents/Resources/LICENSE"
cp -f "$NOTICES_PATH" "${APP_PATH}/Contents/Resources/third-party-notices.md"

INFO_PLIST="${APP_PATH}/Contents/Info.plist"
cat >"$INFO_PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>${APP_NAME}</string>
	<key>CFBundleExecutable</key>
	<string>paseo-desktop</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>CFBundleIdentifier</key>
	<string>${BUNDLE_ID}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>${APP_NAME}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${MARKETING_VERSION}</string>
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
	<string>${BUILD_NUMBER}</string>
	<key>LSMinimumSystemVersion</key>
	<string>${MIN_MACOS}</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
EOF
printf 'APPL????' >"${APP_PATH}/Contents/PkgInfo"

plutil -lint "$INFO_PLIST" >/dev/null || fail 'Generated Info.plist failed plutil -lint.'
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$INFO_PLIST")" == "$MARKETING_VERSION" ]] || fail 'Built app CFBundleShortVersionString mismatch.'
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$INFO_PLIST")" == "$BUILD_NUMBER" ]] || fail 'Built app CFBundleVersion mismatch.'

SIGN_ARGS=(--force --sign - --options runtime --timestamp=none)
if [[ "$SIGNED" == true ]]; then
  SIGN_ARGS=(--force --sign "$SIGN_IDENTITY" --keychain "$KEYCHAIN_PATH" --options runtime --timestamp)
  log "Signing with identity: ${SIGN_IDENTITY}"
else
  log 'Signing (ad-hoc with hardened runtime)'
fi

# Sign nested binaries from inside out before sealing the bundle.
codesign "${SIGN_ARGS[@]}" "${APP_PATH}/Contents/MacOS/paseo-rs"
codesign "${SIGN_ARGS[@]}" "${APP_PATH}/Contents/MacOS/paseo-plugin-host"
codesign "${SIGN_ARGS[@]}" "${APP_PATH}/Contents/MacOS/paseo-desktop"
codesign "${SIGN_ARGS[@]}" "$APP_PATH"
codesign --verify --deep --strict --verbose=2 "$APP_PATH"

for BIN in paseo-desktop paseo-rs paseo-plugin-host; do
  xcrun lipo "${APP_PATH}/Contents/MacOS/${BIN}" -verify_arch "$ARCH"
  BIN_SIG="$(codesign --display --verbose=4 "${APP_PATH}/Contents/MacOS/${BIN}" 2>&1)"
  [[ "$BIN_SIG" =~ flags=[^[:space:]]*runtime ]] || fail "${BIN} does not enable the hardened runtime."
  if [[ "$SIGNED" == true ]]; then
    [[ "$BIN_SIG" == *"Authority=${SIGN_IDENTITY}"* ]] || fail "${BIN} is not signed with the requested Developer ID identity."
    [[ "$BIN_SIG" == *'Timestamp='* ]] || fail "${BIN} is missing a secure signing timestamp."
  fi
done

APP_SIG="$(codesign --display --verbose=4 "$APP_PATH" 2>&1)"
[[ "$APP_SIG" =~ flags=[^[:space:]]*runtime ]] || fail 'Built app does not enable the hardened runtime.'
if [[ "$SIGNED" == true ]]; then
  [[ "$APP_SIG" == *"Authority=${SIGN_IDENTITY}"* ]] || fail 'Built app is not signed with the requested Developer ID identity.'
  [[ "$APP_SIG" == *'Timestamp='* ]] || fail 'Built app is missing a secure signing timestamp.'
fi

notarize() {
  local artifact="$1"
  local label="$2"
  local result_file="${STAGING_DIR}/notary-${label}.json"
  local submit_exit=0
  local status
  local submission_id

  log "Submitting ${label} for Apple notarization"
  xcrun notarytool submit "$artifact" \
    --keychain-profile "$NOTARY_PROFILE" \
    --keychain "$KEYCHAIN_PATH" \
    --wait --output-format json >"$result_file" || submit_exit=$?
  cat "$result_file"
  status="$(plutil -extract status raw -o - "$result_file" 2>/dev/null || true)"
  if [[ "$submit_exit" -ne 0 || "$status" != Accepted ]]; then
    submission_id="$(plutil -extract id raw -o - "$result_file" 2>/dev/null || true)"
    if [[ -n "$submission_id" ]]; then
      xcrun notarytool log "$submission_id" \
        --keychain-profile "$NOTARY_PROFILE" \
        --keychain "$KEYCHAIN_PATH" || true
    fi
    fail "Notarization of ${label} was not accepted (status: ${status:-unknown})."
  fi
}

if [[ "$SIGNED" == true ]]; then
  ditto -c -k --sequesterRsrc --keepParent "$APP_PATH" "${STAGING_DIR}/app-notary.zip"
  notarize "${STAGING_DIR}/app-notary.zip" app
  xcrun stapler staple "$APP_PATH"
  xcrun stapler validate "$APP_PATH"
  codesign --verify --deep --strict --verbose=2 "$APP_PATH"
fi

DMG_NAME="${APP_NAME}-${VERSION}-macos-${ARCH}.dmg"
DMG_PATH="${STAGING_DIR}/${DMG_NAME}"

log "Creating ${DMG_NAME}"
ln -s /Applications "${DMG_ROOT}/Applications"
hdiutil create \
  -volname "$APP_NAME" \
  -srcfolder "$DMG_ROOT" \
  -ov \
  -format UDZO \
  -fs HFS+ \
  "$DMG_PATH"

if [[ "$SIGNED" == true ]]; then
  codesign --force --sign "$SIGN_IDENTITY" --keychain "$KEYCHAIN_PATH" --timestamp "$DMG_PATH"
  codesign --verify --strict --verbose=2 "$DMG_PATH"
  notarize "$DMG_PATH" dmg
  xcrun stapler staple "$DMG_PATH"
  xcrun stapler validate "$DMG_PATH"
  codesign --verify --strict --verbose=2 "$DMG_PATH"
fi

(
  cd "$STAGING_DIR"
  shasum -a 256 "$DMG_NAME" >SHA256SUMS.txt
)

mkdir -p "$OUTPUT_DIR"
cp -f "$DMG_PATH" "${STAGING_DIR}/SHA256SUMS.txt" "$OUTPUT_DIR/"
printf '\nRelease artifacts: %s\n' "$OUTPUT_DIR"
