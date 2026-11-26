#!/usr/bin/env bash
# Build the runnable binaries the demo needs.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
cargo build --release -p scg-cli -p scg-server -p scg-eval
