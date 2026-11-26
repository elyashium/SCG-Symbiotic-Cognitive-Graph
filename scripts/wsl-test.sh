#!/usr/bin/env bash
# Run the workspace test suite from WSL, where Windows Smart App Control does
# not block freshly compiled executables.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
cargo test --workspace > /tmp/test.log 2>&1
code=$?
echo "EXIT=$code"
grep -E '^(running|test result)|FAILED|panicked' /tmp/test.log
exit "$code"
