#!/usr/bin/env bash
# Builds a debug macOS app bundle: dist/macos/debug/Paseo.rs.app
# The debug build keeps Rune's headless tooling flags (--scene, --tree, --snap, ...).
# Usage: scripts/build_macos_debug.sh   (runnable from any directory)
set -euo pipefail

script_dir=$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
# shellcheck source=lib/macos_app.sh
. "$script_dir/lib/macos_app.sh"

paseo_macos_app_main debug "$@"
