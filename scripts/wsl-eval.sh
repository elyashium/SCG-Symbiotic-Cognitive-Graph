#!/usr/bin/env bash
# Build the evaluation report in release mode from WSL.
set -uo pipefail
cd /mnt/c/Users/techn/Desktop/SCG || exit 1
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/scg-target}"
mkdir -p reports
cargo run --release -p scg-eval -- --out reports/heldout.txt --json reports/heldout.json "$@" > /tmp/eval.log 2>&1
code=$?
echo "EXIT=$code"
cat /tmp/eval.log
exit "$code"
