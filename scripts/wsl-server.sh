#!/usr/bin/env bash
# Run the demo server from WSL. Arguments are forwarded to scg-server.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
exec "$CARGO_TARGET_DIR/release/scg-server" "$@"
