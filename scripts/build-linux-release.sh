#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: VERSION=0.1.0 bash scripts/build-linux-release.sh

Build the Linux x86_64 release binaries (paseo-desktop, paseo-rs, paseo-plugin-host)
and package them as a tar.gz archive together with SHA256SUMS.txt.

Optional environment variables:
  OUTPUT_DIR    Output directory (default: dist/release/linux)
EOF
}

fail() {
  printf 'Error: %s\n' "$*" >&2
  exit 1
}

log() {
  printf '==> %s\n' "$*" >&2
}

case "${1:-}" in
  '') ;;
  --help|-h) usage; exit 0 ;;
  *) usage >&2; exit 1 ;;
esac
[[ $# -le 1 ]] || fail 'Expected at most one argument.'

VERSION="${VERSION:-}"
[[ -n "$VERSION" ]] || fail 'VERSION is required (for example, 0.1.0, 0.1.0-rc.1, or 20261218163000).'
[[ "$VERSION" =~ ^[0-9A-Za-z._-]+$ ]] || fail "VERSION contains unsupported characters: $VERSION"

for TOOL in cargo python3 tar sha256sum; do
  command -v "$TOOL" >/dev/null 2>&1 || fail "Required tool not found on PATH: $TOOL"
done

PROJECT_ROOT="$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
OUTPUT_DIR="${OUTPUT_DIR:-${PROJECT_ROOT}/dist/release/linux}"
TARGET_TRIPLE='x86_64-unknown-linux-gnu'
APP_NAME='Paseo.rs'

LICENSE_PATH="${PROJECT_ROOT}/LICENSE"
NOTICES_PATH="${PROJECT_ROOT}/docs/third-party-notices.md"
[[ -f "$LICENSE_PATH" ]] || fail "Missing license file: ${LICENSE_PATH}"
[[ -f "$NOTICES_PATH" ]] || fail "Missing third-party notices: ${NOTICES_PATH}"

CDPATH='' cd -- "$PROJECT_ROOT"

log 'Reading Cargo metadata'
TARGET_DIR="$(cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
[[ -n "$TARGET_DIR" ]] || fail 'Could not read target_directory from cargo metadata.'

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

STAGING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/paseo-linux-release.XXXXXX")"
cleanup() {
  rm -rf "$STAGING_DIR"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

ARCHIVE_STEM="${APP_NAME}-${VERSION}-linux-x86_64"
ARCHIVE_NAME="${ARCHIVE_STEM}.tar.gz"
PACKAGE_DIR="${STAGING_DIR}/${ARCHIVE_STEM}"
mkdir -p "$PACKAGE_DIR"

log "Packaging ${ARCHIVE_NAME}"
install -m 755 "${BIN_DIR}/paseo-desktop" "${PACKAGE_DIR}/paseo-desktop"
install -m 755 "${BIN_DIR}/paseo-rs" "${PACKAGE_DIR}/paseo-rs"
install -m 755 "${BIN_DIR}/paseo-plugin-host" "${PACKAGE_DIR}/paseo-plugin-host"
install -m 644 "$LICENSE_PATH" "${PACKAGE_DIR}/LICENSE"
install -m 644 "$NOTICES_PATH" "${PACKAGE_DIR}/third-party-notices.md"

tar -C "$STAGING_DIR" -czf "${STAGING_DIR}/${ARCHIVE_NAME}" "$ARCHIVE_STEM"

(
  cd "$STAGING_DIR"
  sha256sum "$ARCHIVE_NAME" >SHA256SUMS.txt
)

mkdir -p "$OUTPUT_DIR"
cp -f "${STAGING_DIR}/${ARCHIVE_NAME}" "${STAGING_DIR}/SHA256SUMS.txt" "$OUTPUT_DIR/"
printf '\nRelease artifacts: %s\n' "$OUTPUT_DIR"
