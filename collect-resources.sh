#!/usr/bin/env bash
# Copy the files the app loads at run time (Makepad's fonts and icons) into
# DIR, laid out the way the app looks for them:
#
#   DIR/makepad_widgets/resources/IBMPlexSans-Text.ttf ...
#
# Ship DIR as "resources" beside the openaircare program. Without it a
# binary copied to another computer opens with no text (see
# app/src/resources.rs). The files come from the Makepad checkout in
# Cargo's cache, so run this where the app was built.
if [ -z "${BASH_VERSION:-}" ]; then
  echo "Run this script with bash: ./collect-resources.sh DIR" >&2
  exit 1
fi
set -euo pipefail

die() { printf 'collect-resources.sh: %s\n' "$*" >&2; exit 1; }

[[ $# -eq 1 && "$1" != -* ]] || die "usage: ./collect-resources.sh DIR"
DEST=$1
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "${CARGO_HOME:-$HOME/.cargo}/env" 2>/dev/null || true
command -v cargo >/dev/null || die "cargo is not installed"

# makepad-widgets' Cargo.toml, as Cargo resolved it for this workspace.
manifest=$(cd "$ROOT" && cargo metadata --format-version 1 --locked 2>/dev/null \
  | tr ',' '\n' \
  | sed -n 's/^"manifest_path":"\(.*[\\/]widgets[\\/]Cargo\.toml\)"$/\1/p' \
  | head -1)
[[ -n "$manifest" ]] || die "cannot find makepad-widgets in 'cargo metadata' (build the app first)"
manifest=${manifest//\\\\/\/}
src=$(dirname "$manifest")/resources
[[ -f "$src/IBMPlexSans-Text.ttf" ]] || die "no fonts in $src"

mkdir -p "$DEST/makepad_widgets"
rm -rf "$DEST/makepad_widgets/resources"
cp -R "$src" "$DEST/makepad_widgets/resources"
printf 'Copied %s of fonts and icons to %s\n' "$(du -sh "$DEST/makepad_widgets/resources" | cut -f1)" "$DEST"
