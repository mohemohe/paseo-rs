#!/usr/bin/env bash
# Builds a release macOS app bundle: dist/macos/release/Paseo.rs.app
# Usage: scripts/build_macos.sh   (runnable from any directory)
set -euo pipefail

script_dir=$(CDPATH='' cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
# shellcheck source=lib/macos_app.sh
. "$script_dir/lib/macos_app.sh"

paseo_macos_app_main release "$@"
