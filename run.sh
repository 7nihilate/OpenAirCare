#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
source "${CARGO_HOME:-$HOME/.cargo}/env" 2>/dev/null || true
exec cargo run -p openaircare --release "$@"
